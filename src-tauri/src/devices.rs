//! Settings › Devices: phones, emulators and simulators.
//!
//! Three ways a device gets its traffic to NovaProxy:
//!
//! * **LAN mode.** The proxy listens on every interface and devices on the
//!   network set it as their Wi-Fi proxy. Each device must be allowed first
//!   (see `nova_core::lan`).
//! * **Android over `adb`.** For an emulator or a phone on USB, `adb reverse`
//!   makes the device's own `127.0.0.1:<port>` reach this computer's, and the
//!   device's global proxy setting is pointed at it. No network, firewall or
//!   approval involved: the traffic arrives on loopback.
//! * **iOS Simulator.** It already uses the Mac's network settings, so the
//!   system proxy covers it; it only needs the certificate in its keychain.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use nova_core::oscmd;
use nova_core::source::AdbRoutes;
use nova_proto::{AndroidDevice, AndroidRoute, AndroidStatus, IosSimulator, LanAccessState, LanDevice, LanStatus};
use tauri::State;

use crate::commands::ensure_engine;
use crate::state::AppState;

const DEFAULT_PORT: u16 = 9090;

/* ------------------------------- LAN mode ------------------------------- */

fn engine_port(state: &AppState) -> Option<u16> {
    state.engine.lock().unwrap().as_ref().map(|h| h.addr.port())
}

fn status(state: &AppState) -> LanStatus {
    LanStatus {
        enabled: state.lan.enabled(),
        port: engine_port(state).unwrap_or(DEFAULT_PORT),
        addresses: nova_core::lan::local_addresses(),
        devices: state.lan.devices(),
    }
}

#[tauri::command]
pub fn lan_status(state: State<'_, Arc<AppState>>) -> LanStatus {
    status(&state)
}

/// Turn LAN mode on or off. A running engine is restarted on the new
/// address; one that is stopped picks it up when it next starts.
#[tauri::command]
pub async fn set_lan_mode(state: State<'_, Arc<AppState>>, enabled: bool) -> Result<LanStatus, String> {
    // The system-proxy toggle also starts the engine; one at a time.
    let _guard = state.sysproxy_lock.lock().await;
    if state.lan.enabled() == enabled {
        return Ok(status(&state));
    }
    // Off: refuse devices before the listener moves, not after.
    state.lan.set_enabled(enabled);
    let result = rebind(&state);
    let outcome = if result.is_ok() { "ok" } else { "fail" };
    tracing::info!(op = "lan.toggle", enabled, outcome, "LAN mode changed");
    crate::usage!("lan.toggle", enabled = enabled, result = outcome);
    if let Err(e) = result {
        if enabled {
            // Back to where we were: loopback, LAN mode off.
            state.lan.set_enabled(false);
            let _ = rebind(&state);
        }
        return Err(e);
    }
    Ok(status(&state))
}

/// Restart a running engine so it listens where LAN mode says.
fn rebind(state: &AppState) -> Result<(), String> {
    let Some(handle) = state.engine.lock().unwrap().take() else {
        return Ok(());
    };
    let port = handle.addr.port();
    handle.stop();
    ensure_engine(state, Some(port)).map(|_| ())
}

/// Allow or block a device LAN mode has seen.
#[tauri::command]
pub fn set_lan_device(
    state: State<'_, Arc<AppState>>,
    ip: String,
    access: LanAccessState,
) -> Result<Vec<LanDevice>, String> {
    let ip: IpAddr = ip.parse().map_err(|_| format!("not an IP address: {ip}"))?;
    if !state.lan.set_state(ip, access) {
        return Err("That device is no longer listed. Ask it to connect again.".into());
    }
    tracing::info!(op = "lan.device", ?access, "device access changed");
    Ok(state.lan.devices())
}

/// Forget a device: its next request puts it back on the pending list.
#[tauri::command]
pub fn forget_lan_device(state: State<'_, Arc<AppState>>, ip: String) -> Result<Vec<LanDevice>, String> {
    let ip: IpAddr = ip.parse().map_err(|_| format!("not an IP address: {ip}"))?;
    state.lan.forget(ip);
    Ok(state.lan.devices())
}

/// An SVG QR code for `text`: the setup page's address.
#[tauri::command]
pub fn qr_svg(text: String) -> Result<String, String> {
    let code = qrcode::QrCode::new(text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(176, 176)
        .dark_color(qrcode::render::svg::Color("#1b1a3d"))
        .light_color(qrcode::render::svg::Color("#ffffff"))
        .quiet_zone(true)
        .build())
}

/* -------------------------------- Android ------------------------------- */

/// Where an `adb` is, in the order tried: the SDK the environment names, the
/// SDK Android Studio installs by default, then `PATH`.
fn find_adb() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    let mut candidates: Vec<PathBuf> = Vec::new();
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(sdk) = std::env::var_os(var) {
            candidates.push(PathBuf::from(sdk).join("platform-tools").join(exe));
        }
    }
    if cfg!(windows) {
        if let Some(local) = dirs::data_local_dir() {
            candidates.push(local.join("Android").join("Sdk").join("platform-tools").join(exe));
        }
    } else if let Some(home) = dirs::home_dir() {
        candidates.push(home.join("Library/Android/sdk/platform-tools").join(exe));
        candidates.push(home.join("Android/Sdk/platform-tools").join(exe));
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|dir| dir.join(exe)));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Run `adb` and return its stdout, or its complaint as the error.
fn adb(adb: &Path, args: &[&str]) -> Result<String, String> {
    let out = oscmd::command(&adb.to_string_lossy()).args(args).output().map_err(|e| format!("cannot run adb: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let detail = if stderr.is_empty() { stdout } else { stderr };
    Err(format!("adb: {}", detail.lines().next().unwrap_or("failed")))
}

/// The devices in `adb devices -l` output.
fn parse_devices(text: &str) -> Vec<AndroidDevice> {
    text.lines()
        .filter(|l| !l.starts_with("List of devices") && !l.starts_with('*') && !l.trim().is_empty())
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let serial = parts.next()?.to_string();
            let adb_state = parts.next()?.to_string();
            let model = line.split_whitespace().find_map(|p| p.strip_prefix("model:")).map(|m| m.replace('_', " "));
            Some(AndroidDevice {
                name: model.unwrap_or_else(|| serial.clone()),
                emulator: serial.starts_with("emulator-"),
                serial,
                adb_state,
                proxy: None,
                reverse: false,
            })
        })
        .collect()
}

/// The proxy a device reports, or `None` for its ways of saying "none".
fn parse_proxy(value: &str) -> Option<String> {
    let v = value.trim();
    (!v.is_empty() && v != "null" && v != ":0").then(|| v.to_string())
}

/// The `adb reverse --list` output forwards the device's `port` here.
fn parse_reverse(text: &str, port: u16) -> bool {
    let want = format!("tcp:{port}");
    text.lines().any(|l| l.split_whitespace().nth(1) == Some(want.as_str()))
}

#[tauri::command]
pub async fn android_status(state: State<'_, Arc<AppState>>) -> Result<AndroidStatus, String> {
    let port = engine_port(&state).unwrap_or(DEFAULT_PORT);
    let routes = state.android.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(path) = find_adb() else {
            return Ok(AndroidStatus { recovered: routes.recovered(), ..Default::default() });
        };
        let mut devices = parse_devices(&adb(&path, &["devices", "-l"])?);
        for d in devices.iter_mut().filter(|d| d.adb_state == "device") {
            // Left pointing here by a NovaProxy that crashed while it was
            // unplugged: put it back now that it is connected again.
            if let Some(left) = routes.pending_for(&d.serial) {
                if unroute(&path, &left.serial, left.port).is_ok() {
                    routes.recovered_one(left);
                }
            }
            d.proxy = adb(&path, &["-s", &d.serial, "shell", "settings", "get", "global", "http_proxy"])
                .ok()
                .and_then(|v| parse_proxy(&v));
            let routed_port = routes.get(&d.serial).map(|r| r.port).unwrap_or(port);
            d.reverse = adb(&path, &["-s", &d.serial, "reverse", "--list"])
                .map(|out| parse_reverse(&out, routed_port))
                .unwrap_or(false);
        }
        Ok(AndroidStatus { adb: Some(path.to_string_lossy().into_owned()), devices, recovered: routes.recovered() })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Point `serial` at NovaProxy on `port`: forward the port, set the proxy.
fn route(path: &Path, serial: &str, port: u16) -> Result<(), String> {
    let tcp = format!("tcp:{port}");
    adb(path, &["-s", serial, "reverse", &tcp, &tcp])?;
    adb(path, &["-s", serial, "shell", "settings", "put", "global", "http_proxy", &format!("127.0.0.1:{port}")])?;
    Ok(())
}

/// The name `adb devices -l` gives `serial`, or the serial itself.
fn device_name(path: &Path, serial: &str) -> String {
    adb(path, &["devices", "-l"])
        .ok()
        .and_then(|out| parse_devices(&out).into_iter().find(|d| d.serial == serial))
        .map(|d| d.name)
        .unwrap_or_else(|| serial.to_string())
}

/// Send a device's traffic through NovaProxy, starting the proxy if needed.
#[tauri::command]
pub async fn android_route(state: State<'_, Arc<AppState>>, serial: String) -> Result<(), String> {
    let port = ensure_engine(&state, None)?.port();
    let routes = state.android.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let path = find_adb().ok_or("adb was not found")?;
        route(&path, &serial, port)?;
        let name = device_name(&path, &serial);
        routes.add(AndroidRoute { serial, name, port });
        tracing::info!(op = "android.route", "ok");
        crate::usage!("android.route", result = "ok");
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Put a device's proxy setting back to none.
#[tauri::command]
pub async fn android_unroute(state: State<'_, Arc<AppState>>, serial: String) -> Result<(), String> {
    // The port it was routed on, which is not the proxy's if that moved since.
    let port =
        state.android.get(&serial).map(|r| r.port).unwrap_or_else(|| engine_port(&state).unwrap_or(DEFAULT_PORT));
    let routes = state.android.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let path = find_adb().ok_or("adb was not found")?;
        unroute(&path, &serial, port)?;
        routes.remove(&serial);
        tracing::info!(op = "android.unroute", "ok");
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn unroute(path: &Path, serial: &str, port: u16) -> Result<(), String> {
    adb(path, &["-s", serial, "shell", "settings", "put", "global", "http_proxy", ":0"])?;
    // Gone already if the cable was unplugged or adb restarted.
    let _ = adb(path, &["-s", serial, "reverse", "--remove", &format!("tcp:{port}")]);
    Ok(())
}

/// Clear the "put back after a crash" notice in Settings › Devices.
#[tauri::command]
pub fn android_dismiss_recovered(state: State<'_, Arc<AppState>>) {
    state.android.clear_recovered();
}

/// Copy the certificate to the device's Downloads, where Settings' "Install a
/// certificate" looks. Android no longer lets an app install a CA itself; the
/// last step is the user's.
#[tauri::command]
pub async fn android_push_cert(state: State<'_, Arc<AppState>>, serial: String) -> Result<String, String> {
    let der = state.ca.lock().unwrap().as_ref().and_then(|ca| ca.cert_der()).ok_or("The certificate is not ready")?;
    let file = state.data_dir.join("NovaProxy-CA.crt");
    std::fs::write(&file, der).map_err(|e| format!("cannot write the certificate: {e}"))?;
    tauri::async_runtime::spawn_blocking(move || {
        let path = find_adb().ok_or("adb was not found")?;
        let dest = "/sdcard/Download/NovaProxy-CA.crt";
        adb(&path, &["-s", &serial, "push", &file.to_string_lossy(), dest])?;
        tracing::info!(op = "android.push_cert", "ok");
        Ok(dest.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The proxy now listens on `port`: move every routed device to it, or each
/// is left pointing at a port nothing answers on. In the background, since
/// `adb` takes a moment per device.
pub fn follow_port(routes: &Arc<AndroidRoutes>, port: u16) {
    let moved: Vec<AndroidRoute> = routes.list().into_iter().filter(|r| r.port != port).collect();
    if moved.is_empty() {
        return;
    }
    let routes = routes.clone();
    std::thread::spawn(move || {
        let Some(path) = find_adb() else { return };
        for old in moved {
            let _ = adb(&path, &["-s", &old.serial, "reverse", "--remove", &format!("tcp:{}", old.port)]);
            let outcome = if route(&path, &old.serial, port).is_ok() { "ok" } else { "fail" };
            routes.add(AndroidRoute { port, ..old });
            tracing::info!(op = "android.follow_port", outcome, "device moved to the proxy's new port");
        }
    });
}

/// Quitting: put back every device this session pointed at NovaProxy, or it
/// is left with a proxy that no longer answers and no internet.
pub fn restore_android(state: &AppState) {
    let routed = state.android.take_all();
    if routed.is_empty() {
        return;
    }
    let Some(path) = find_adb() else { return };
    for r in routed {
        let ok = unroute(&path, &r.serial, r.port).is_ok();
        if !ok {
            // Unplugged: the next launch puts it back once it is connected.
            state.android.keep_pending(r);
        }
        let outcome = if ok { "ok" } else { "fail" };
        tracing::info!(op = "android.restore", outcome, "device proxy put back on quit");
    }
}

/// Launching: devices the last run left pointing here, because it crashed or
/// was killed before it could put them back. Their proxy answers nothing now,
/// so they have no internet: put each back, and say so in Settings › Devices.
/// One that is not connected stays saved, and is put back when it is.
pub fn recover_android(routes: &Arc<AndroidRoutes>) {
    let left = routes.load_left_over();
    if left.is_empty() {
        return;
    }
    let routes = routes.clone();
    std::thread::spawn(move || {
        let path = find_adb();
        for r in left {
            let ok = path.as_deref().is_some_and(|p| unroute(p, &r.serial, r.port).is_ok());
            let outcome = if ok { "ok" } else { "pending" };
            tracing::info!(op = "android.recover", outcome, "device left routed by the last run");
            if ok {
                routes.recovered_one(r);
            } else {
                routes.keep_pending(r);
            }
        }
    });
}

/// The Android devices NovaProxy routed, saved to `android-routes.json` as
/// they change so a crash cannot strand them (see [`recover_android`]).
pub struct AndroidRoutes {
    file: PathBuf,
    /// Routed this session.
    live: Mutex<Vec<AndroidRoute>>,
    /// Left routed by an earlier run and not put back yet: not connected.
    pending: Mutex<Vec<AndroidRoute>>,
    /// Put back after a crash, until the user dismisses the notice.
    recovered: Mutex<Vec<AndroidRoute>>,
    /// What the engine names `adb` traffic after (see `nova_core::source`).
    pub engine: Arc<AdbRoutes>,
}

impl AndroidRoutes {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            file: data_dir.join("android-routes.json"),
            live: Mutex::new(Vec::new()),
            pending: Mutex::new(Vec::new()),
            recovered: Mutex::new(Vec::new()),
            engine: Arc::new(AdbRoutes::new()),
        }
    }

    fn save(&self) {
        let mut all = self.live.lock().unwrap().clone();
        all.extend(self.pending.lock().unwrap().iter().cloned());
        let result = if all.is_empty() {
            match std::fs::remove_file(&self.file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            }
        } else {
            serde_json::to_string_pretty(&all)
                .map_err(|e| e.to_string())
                .and_then(|json| std::fs::write(&self.file, json).map_err(|e| e.to_string()))
        };
        if let Err(e) = result {
            tracing::warn!(op = "android.save", error = %e, "cannot save the routed Android devices");
        }
    }

    pub fn add(&self, route: AndroidRoute) {
        self.engine.add(nova_core::source::AdbRoute { serial: route.serial.clone(), name: route.name.clone() });
        {
            let mut live = self.live.lock().unwrap();
            live.retain(|r| r.serial != route.serial);
            live.push(route.clone());
        }
        self.pending.lock().unwrap().retain(|r| r.serial != route.serial);
        self.save();
    }

    pub fn remove(&self, serial: &str) {
        self.engine.remove(serial);
        self.live.lock().unwrap().retain(|r| r.serial != serial);
        self.pending.lock().unwrap().retain(|r| r.serial != serial);
        self.save();
    }

    pub fn get(&self, serial: &str) -> Option<AndroidRoute> {
        self.live.lock().unwrap().iter().find(|r| r.serial == serial).cloned()
    }

    pub fn list(&self) -> Vec<AndroidRoute> {
        self.live.lock().unwrap().clone()
    }

    /// Every device routed this session, now no longer counted as routed.
    pub fn take_all(&self) -> Vec<AndroidRoute> {
        let all = std::mem::take(&mut *self.live.lock().unwrap());
        for r in &all {
            self.engine.remove(&r.serial);
        }
        self.save();
        all
    }

    /// What the last run saved: devices it left routed.
    fn load_left_over(&self) -> Vec<AndroidRoute> {
        std::fs::read_to_string(&self.file).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    fn keep_pending(&self, route: AndroidRoute) {
        {
            let mut pending = self.pending.lock().unwrap();
            pending.retain(|r| r.serial != route.serial);
            pending.push(route);
        }
        self.save();
    }

    fn pending_for(&self, serial: &str) -> Option<AndroidRoute> {
        self.pending.lock().unwrap().iter().find(|r| r.serial == serial).cloned()
    }

    fn recovered_one(&self, route: AndroidRoute) {
        self.pending.lock().unwrap().retain(|r| r.serial != route.serial);
        {
            let mut recovered = self.recovered.lock().unwrap();
            recovered.retain(|r| r.serial != route.serial);
            recovered.push(route);
        }
        self.save();
    }

    pub fn recovered(&self) -> Vec<AndroidRoute> {
        self.recovered.lock().unwrap().clone()
    }

    fn clear_recovered(&self) {
        self.recovered.lock().unwrap().clear();
    }
}

/* ------------------------------ iOS Simulator --------------------------- */

/// Booted simulators, from `xcrun simctl list devices booted -j`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_simulators(json: &str) -> Vec<IosSimulator> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(runtimes) = v.get("devices").and_then(|d| d.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (runtime, list) in runtimes {
        // "com.apple.CoreSimulator.SimRuntime.iOS-17-0" → "iOS 17.0"
        let pretty = runtime.rsplit('.').next().unwrap_or(runtime).replacen('-', " ", 1).replace('-', ".");
        for d in list.as_array().into_iter().flatten() {
            if d.get("state").and_then(|s| s.as_str()) != Some("Booted") {
                continue;
            }
            if let (Some(udid), Some(name)) =
                (d.get("udid").and_then(|s| s.as_str()), d.get("name").and_then(|s| s.as_str()))
            {
                out.push(IosSimulator { udid: udid.into(), name: name.into(), runtime: pretty.clone() });
            }
        }
    }
    out
}

#[tauri::command]
pub async fn ios_simulators() -> Result<Vec<IosSimulator>, String> {
    #[cfg(target_os = "macos")]
    {
        tauri::async_runtime::spawn_blocking(|| {
            let out = oscmd::command("xcrun")
                .args(["simctl", "list", "devices", "booted", "-j"])
                .output()
                .map_err(|e| format!("cannot run xcrun: {e}"))?;
            Ok(parse_simulators(&String::from_utf8_lossy(&out.stdout)))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(not(target_os = "macos"))]
    Ok(Vec::new())
}

/// Add the root certificate to a booted simulator's trust store.
#[tauri::command]
pub async fn ios_simulator_install_cert(state: State<'_, Arc<AppState>>, udid: String) -> Result<(), String> {
    let cert =
        state.ca.lock().unwrap().as_ref().map(|ca| ca.cert_path.clone()).ok_or("The certificate is not ready")?;
    #[cfg(target_os = "macos")]
    {
        tauri::async_runtime::spawn_blocking(move || {
            let out = oscmd::command("xcrun")
                .args(["simctl", "keychain", &udid, "add-root-cert"])
                .arg(&cert)
                .output()
                .map_err(|e| format!("cannot run xcrun: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(format!("simctl: {}", err.lines().next().unwrap_or("failed")));
            }
            tracing::info!(op = "ios_sim.install_cert", "ok");
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (cert, udid);
        Err("The iOS Simulator only runs on macOS".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_device_lists() {
        let out = "* daemon not running; starting now at tcp:5037\n\
                   * daemon started successfully\n\
                   List of devices attached\n\
                   emulator-5554          device product:sdk_gphone64_x86_64 model:sdk_gphone64_x86_64 device:emu64xa transport_id:1\n\
                   R58M12345AB            unauthorized usb:1-1 transport_id:2\n\
                   0A281FDD4003XE         device usb:2-1 product:panther model:Pixel_7 device:panther transport_id:3\n";
        let d = parse_devices(out);
        assert_eq!(d.len(), 3);
        assert!(d[0].emulator);
        assert_eq!(d[0].name, "sdk gphone64 x86 64");
        assert_eq!(d[1].adb_state, "unauthorized");
        assert_eq!(d[1].name, "R58M12345AB");
        assert!(!d[2].emulator);
        assert_eq!(d[2].name, "Pixel 7");
    }

    #[test]
    fn reads_adb_reverse_lists() {
        let out = "UsbFfs tcp:9090 tcp:9090\nhost-19 tcp:8081 tcp:8081\n";
        assert!(parse_reverse(out, 9090));
        assert!(parse_reverse(out, 8081));
        assert!(!parse_reverse(out, 8888));
        assert!(!parse_reverse("", 9090));
    }

    fn route_of(serial: &str, port: u16) -> AndroidRoute {
        AndroidRoute { serial: serial.into(), name: format!("Phone {serial}"), port }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("novaproxy-android-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn routes_are_saved_as_they_change_and_the_file_goes_when_empty() {
        let dir = temp_dir("save");
        let routes = AndroidRoutes::new(&dir);
        routes.add(route_of("A", 9090));
        routes.add(route_of("B", 9090));
        // Read back as the next launch would, after a crash.
        assert_eq!(AndroidRoutes::new(&dir).load_left_over().len(), 2);
        assert_eq!(routes.engine.list().len(), 2, "the engine names adb traffic after them");
        routes.remove("A");
        assert_eq!(AndroidRoutes::new(&dir).load_left_over(), vec![route_of("B", 9090)]);
        // An orderly quit takes them all; nothing is left for the next launch.
        assert_eq!(routes.take_all(), vec![route_of("B", 9090)]);
        assert!(!dir.join("android-routes.json").exists());
        assert!(routes.engine.list().is_empty());
    }

    #[test]
    fn a_device_left_routed_stays_saved_until_it_is_put_back() {
        let dir = temp_dir("pending");
        let routes = AndroidRoutes::new(&dir);
        // Unplugged when the last run ended: it could not be put back yet.
        routes.keep_pending(route_of("A", 9090));
        assert_eq!(AndroidRoutes::new(&dir).load_left_over(), vec![route_of("A", 9090)]);
        assert!(routes.list().is_empty(), "not routed this session");
        assert_eq!(routes.pending_for("A"), Some(route_of("A", 9090)));
        // Connected again and put back: listed for the notice, no longer saved.
        routes.recovered_one(route_of("A", 9090));
        assert_eq!(routes.pending_for("A"), None);
        assert_eq!(routes.recovered(), vec![route_of("A", 9090)]);
        assert!(!dir.join("android-routes.json").exists());
        routes.clear_recovered();
        assert!(routes.recovered().is_empty());
    }

    #[test]
    fn routing_a_pending_device_again_makes_it_live() {
        let dir = temp_dir("again");
        let routes = AndroidRoutes::new(&dir);
        routes.keep_pending(route_of("A", 9090));
        routes.add(route_of("A", 8888));
        assert_eq!(routes.pending_for("A"), None);
        assert_eq!(routes.get("A").map(|r| r.port), Some(8888));
        assert_eq!(AndroidRoutes::new(&dir).load_left_over(), vec![route_of("A", 8888)]);
    }

    #[test]
    fn an_unreadable_file_is_nothing_left_over() {
        let dir = temp_dir("bad");
        std::fs::write(dir.join("android-routes.json"), "not json").unwrap();
        assert!(AndroidRoutes::new(&dir).load_left_over().is_empty());
    }

    #[test]
    fn reads_proxy_settings() {
        assert_eq!(parse_proxy("null"), None);
        assert_eq!(parse_proxy(":0\n"), None);
        assert_eq!(parse_proxy(""), None);
        assert_eq!(parse_proxy("127.0.0.1:9090\r\n"), Some("127.0.0.1:9090".into()));
    }

    #[test]
    fn parses_booted_simulators() {
        let json = r#"{"devices":{
            "com.apple.CoreSimulator.SimRuntime.iOS-17-0":[
                {"udid":"A1","name":"iPhone 15","state":"Booted"},
                {"udid":"A2","name":"iPhone SE","state":"Shutdown"}],
            "com.apple.CoreSimulator.SimRuntime.iOS-16-4":[]}}"#;
        let sims = parse_simulators(json);
        assert_eq!(
            sims,
            vec![IosSimulator { udid: "A1".into(), name: "iPhone 15".into(), runtime: "iOS 17.0".into() }]
        );
        assert!(parse_simulators("not json").is_empty());
    }

    #[test]
    fn qr_codes_render_as_svg() {
        let svg = qr_svg("http://192.168.1.5:9090/".into()).unwrap();
        assert!(svg.starts_with("<?xml") || svg.starts_with("<svg"));
    }
}
