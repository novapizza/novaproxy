//! Launch an app, or open a terminal, already pointed at NovaProxy.
//!
//! The system proxy reaches only what honours it. An Electron app's renderer
//! does; its Node main process, Node CLIs, and the local HTTP MCP servers an
//! agent starts do not, and Node also ignores the OS trust store. Starting
//! them with the proxy variables and `NODE_EXTRA_CA_CERTS` set covers them.
//!
//! What is set, and what is not:
//!
//! * `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY`, upper and lower case (tools
//!   disagree on which they read), plus `NODE_USE_ENV_PROXY=1`, which makes
//!   Node's own `fetch` and `http` honour them (Node 24 and later).
//! * `NODE_EXTRA_CA_CERTS`, which *adds* NovaProxy's root to Node's.
//!   `SSL_CERT_FILE` and `REQUESTS_CA_BUNDLE` are deliberately not set: they
//!   *replace* the trust store, so every tunneled or bypassed host would fail
//!   certificate checks in that process.
//! * `NO_PROXY` is left as the user has it.
//!
//! For Chromium-based apps (Chrome, Edge, Electron) `--proxy-server` is
//! passed as well, since Chromium reads no environment variables, plus
//! `--disable-quic` so it cannot leave the capture over HTTP/3.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use tauri::State;

use crate::state::AppState;

/// The environment a launched process gets.
pub fn launch_env(proxy_url: &str, ca_path: &str) -> Vec<(String, String)> {
    let mut env = Vec::new();
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        env.push((name.to_string(), proxy_url.to_string()));
        env.push((name.to_ascii_lowercase(), proxy_url.to_string()));
    }
    env.push(("NODE_USE_ENV_PROXY".into(), "1".into()));
    env.push(("NODE_EXTRA_CA_CERTS".into(), ca_path.to_string()));
    env
}

/// Arguments that point a Chromium-based app at the proxy.
pub fn chromium_args(proxy_url: &str) -> Vec<String> {
    vec![format!("--proxy-server={proxy_url}"), "--disable-quic".into()]
}

/// The file to execute for what the user picked. A macOS `.app` bundle is a
/// folder; its executable is in `Contents/MacOS`, named after the bundle as a
/// rule, otherwise the only file there.
pub fn resolve_program(picked: &Path) -> Result<PathBuf, String> {
    if picked.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
        return Err("That is a shortcut. Pick the program's .exe instead.".into());
    }
    if !picked.is_dir() {
        return if picked.exists() || picked.components().count() == 1 {
            // A bare name (`code`, `node`) is looked up on PATH by the OS.
            Ok(picked.to_path_buf())
        } else {
            Err(format!("{} does not exist", picked.display()))
        };
    }
    let macos = picked.join("Contents").join("MacOS");
    if !macos.is_dir() {
        return Err(format!("{} is a folder, not a program", picked.display()));
    }
    if let Some(stem) = picked.file_stem() {
        let named = macos.join(stem);
        if named.is_file() {
            return Ok(named);
        }
    }
    let files: Vec<PathBuf> = std::fs::read_dir(&macos)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    match files.as_slice() {
        [only] => Ok(only.clone()),
        _ => Err(format!("cannot tell which program in {} to run", macos.display())),
    }
}

/// The proxy URL and CA path, or why there is nothing to launch against yet.
fn targets(state: &AppState) -> Result<(String, String), String> {
    let addr = state
        .engine
        .lock()
        .unwrap()
        .as_ref()
        .map(|h| h.addr)
        .ok_or("Start the proxy first, so there is something to connect to.")?;
    let ca = state.data_dir.join("ca.pem");
    Ok((format!("http://{addr}"), ca.display().to_string()))
}

/// Start `program` with `args`, routed through NovaProxy. Returns its pid.
#[tauri::command]
pub fn launch_app(
    state: State<'_, Arc<AppState>>,
    program: String,
    args: Vec<String>,
    chromium: bool,
) -> Result<u32, String> {
    let (proxy, ca) = targets(&state)?;
    let exe = resolve_program(Path::new(program.trim()))?;
    let mut cmd = Command::new(&exe);
    if chromium {
        cmd.args(chromium_args(&proxy));
    }
    cmd.args(args.iter().filter(|a| !a.is_empty()));
    cmd.envs(launch_env(&proxy, &ca));
    detach(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("could not start {}: {e}", exe.display()))?;
    let pid = child.id();
    tracing::info!(pid, chromium, "launched an app through NovaProxy");
    // Reap it when it exits, so it never lingers as a zombie on Unix.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

/// Open a terminal window whose shell has the launch environment set.
#[tauri::command]
pub fn open_proxied_terminal(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let (proxy, ca) = targets(&state)?;
    let env = launch_env(&proxy, &ca);
    open_terminal(&state.data_dir, &env)
}

#[cfg(windows)]
fn open_terminal(_data_dir: &Path, env: &[(String, String)]) -> Result<(), String> {
    // A new console inherits the environment it is given.
    let mut cmd = Command::new("cmd.exe");
    cmd.args(["/K", "echo Traffic from this window goes through NovaProxy."]);
    cmd.envs(env.iter().cloned());
    detach(&mut cmd);
    cmd.spawn().map(|_| ()).map_err(|e| format!("could not open a terminal: {e}"))
}

#[cfg(unix)]
fn open_terminal(data_dir: &Path, env: &[(String, String)]) -> Result<(), String> {
    // Terminal apps start shells from a server process, not from us, so the
    // environment travels in a script the terminal runs.
    let script = data_dir.join("launch").join("novaproxy-terminal.command");
    write_script(&script, &terminal_script(env)).map_err(|e| format!("could not write {}: {e}", script.display()))?;
    let script = script.display().to_string();

    #[cfg(target_os = "macos")]
    let candidates: Vec<Vec<String>> = vec![vec!["open".into(), "-a".into(), "Terminal".into(), script.clone()]];
    #[cfg(not(target_os = "macos"))]
    let candidates: Vec<Vec<String>> = vec![
        vec!["x-terminal-emulator".into(), "-e".into(), script.clone()],
        vec!["gnome-terminal".into(), "--".into(), script.clone()],
        vec!["konsole".into(), "-e".into(), script.clone()],
        vec!["xterm".into(), "-e".into(), script.clone()],
    ];
    let mut last = String::from("no terminal found");
    for argv in candidates {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        detach(&mut cmd);
        match cmd.spawn() {
            Ok(_) => return Ok(()),
            Err(e) => last = format!("{}: {e}", argv[0]),
        }
    }
    Err(format!("could not open a terminal ({last})"))
}

/// The shell script that sets the environment and hands over to the user's
/// shell.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn terminal_script(env: &[(String, String)]) -> String {
    let mut s = String::from("#!/bin/sh\n# Written by NovaProxy: a shell whose traffic goes through it.\n");
    for (k, v) in env {
        s.push_str(&format!("export {k}={}\n", sh_quote(v)));
    }
    s.push_str("echo 'Traffic from this window goes through NovaProxy.'\n");
    s.push_str("exec \"${SHELL:-/bin/sh}\" -i\n");
    s
}

/// Single-quote `v` for a POSIX shell.
#[cfg_attr(not(unix), allow(dead_code))]
fn sh_quote(v: &str) -> String {
    format!("'{}'", v.replace('\'', r"'\''"))
}

#[cfg(unix)]
fn write_script(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, contents)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

/// Run the child on its own: no shared console or stdio, and not in our
/// process group, so quitting NovaProxy does not take it down.
fn detach(cmd: &mut Command) {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // A console program gets a window of its own; a GUI program ignores it.
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd.creation_flags(CREATE_NEW_CONSOLE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_adds_our_root_and_never_replaces_the_trust_store() {
        let env = launch_env("http://127.0.0.1:9090", "/data/ca.pem");
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        for k in ["HTTP_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
            assert_eq!(get(k), Some("http://127.0.0.1:9090"), "{k}");
        }
        assert_eq!(get("NODE_EXTRA_CA_CERTS"), Some("/data/ca.pem"));
        assert_eq!(get("NODE_USE_ENV_PROXY"), Some("1"));
        for k in ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "NO_PROXY", "no_proxy"] {
            assert_eq!(get(k), None, "{k} must be left alone");
        }
    }

    #[test]
    fn chromium_gets_the_proxy_and_no_quic() {
        assert_eq!(chromium_args("http://127.0.0.1:9090"), ["--proxy-server=http://127.0.0.1:9090", "--disable-quic"]);
    }

    #[test]
    fn app_bundles_resolve_to_their_executable() {
        let root = std::env::temp_dir().join(format!("novaproxy-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let named = root.join("Slack.app");
        std::fs::create_dir_all(named.join("Contents/MacOS")).unwrap();
        std::fs::write(named.join("Contents/MacOS/Slack"), "").unwrap();
        std::fs::write(named.join("Contents/MacOS/helper"), "").unwrap();
        assert_eq!(resolve_program(&named).unwrap(), named.join("Contents/MacOS/Slack"));

        let single = root.join("Odd Name.app");
        std::fs::create_dir_all(single.join("Contents/MacOS")).unwrap();
        std::fs::write(single.join("Contents/MacOS/runner"), "").unwrap();
        assert_eq!(resolve_program(&single).unwrap(), single.join("Contents/MacOS/runner"));

        assert!(resolve_program(&root).is_err(), "a plain folder is not a program");
        assert!(resolve_program(&root.join("missing/thing.exe")).is_err());
        assert!(resolve_program(Path::new("C:/Users/me/Desktop/Slack.lnk")).is_err());
        assert_eq!(resolve_program(Path::new("node")).unwrap(), PathBuf::from("node"), "bare names use PATH");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_terminal_script_quotes_every_value() {
        let script = terminal_script(&[("NODE_EXTRA_CA_CERTS".into(), "/Users/o'neil/Library/ca.pem".into())]);
        assert!(script.contains(r"export NODE_EXTRA_CA_CERTS='/Users/o'\''neil/Library/ca.pem'"), "{script}");
        assert!(script.trim_end().ends_with(r#"exec "${SHELL:-/bin/sh}" -i"#));
    }
}
