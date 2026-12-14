//! Tauri commands: the frontend's entire surface onto the engine.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use nova_core::breakpoint::Resume;
use nova_core::{ca::CaMaterial, helper, oscmd, sysproxy, trust, EngineConfig};
use nova_proto::{
    CaStatus, Flow, Header, HelperStatus, InsightReport, Interception, McpStatus, NetworkConditions, ProxyStatus, Rule,
    TlsScope,
};
use tauri::ipc::Channel;
use tauri::State;

use crate::logging::redact;
use crate::state::AppState;

/// Record the outcome of an operation that changes something outside the app.
///
/// Every privileged path funnels through the commands in this file, so this is
/// the one place that can answer "what did the app do to this machine, and did
/// it work?" — the question a support log exists for.
///
/// Read-only commands are deliberately **not** wrapped. `proxy_status` is
/// polled every two seconds by the UI; a line per poll would bury every line
/// that matters and blow through the log budget in a day.
///
/// The error text goes to diagnostics only, and redacted: `security` and
/// `networksetup` quote the user's home path back on failure. The usage stream
/// gets the outcome and nothing else — free text there is a leak waiting to
/// happen, and counts are all it is for.
fn record<T>(op: &'static str, started: std::time::Instant, result: Result<T, String>) -> Result<T, String> {
    let ms = started.elapsed().as_millis() as u64;
    match &result {
        Ok(_) => {
            tracing::info!(op, ms, "ok");
            crate::usage!(op, result = "ok", ms = ms);
        }
        Err(e) => {
            tracing::error!(op, ms, "failed: {}", redact(e));
            crate::usage!(op, result = "fail", ms = ms);
        }
    }
    result
}

/// Marks the start of a recorded operation, so the call sites read as a pair.
fn started() -> std::time::Instant {
    std::time::Instant::now()
}

/// Register the frontend channel that receives flow snapshots and WebSocket
/// frames, batched (see [`crate::state::UiStream`]).
#[tauri::command]
pub fn subscribe_stream(state: State<'_, Arc<AppState>>, channel: Channel) {
    state.stream.set_channel(channel, state.flows.clone());
}

/// Pause or resume flow snapshots while the UI is not recording. Capture itself
/// carries on; resuming queues whatever changed on flows the list already holds.
#[tauri::command]
pub fn set_flow_stream(state: State<'_, Arc<AppState>>, live: bool) {
    if live {
        state.stream.resume(&state.flows);
    } else {
        state.stream.pause();
    }
}

#[tauri::command]
pub fn proxy_status(state: State<'_, Arc<AppState>>) -> ProxyStatus {
    // The UI asks for this as soon as it has loaded, so the first call marks
    // the end of start-up as the user sees it: the webview is up and running.
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| {
        tracing::info!(phase = "ui", at_ms = crate::since_boot_ms(), "start-up phase done");
    });
    make_status(&state)
}

#[tauri::command]
pub async fn start_proxy(state: State<'_, Arc<AppState>>, port: Option<u16>) -> Result<ProxyStatus, String> {
    let t = started();
    record("proxy.start", t, ensure_engine(&state, port).map(|_| ()))?;
    Ok(make_status(&state))
}

#[tauri::command]
pub fn stop_proxy(state: State<'_, Arc<AppState>>) -> ProxyStatus {
    // Only when something was actually running: the UI calls this on paths
    // where the engine may already be down, and "stopped nothing" is noise.
    if let Some(handle) = state.engine.lock().unwrap().take() {
        handle.stop();
        tracing::info!(op = "proxy.stop", "ok");
        crate::usage!("proxy.stop", result = "ok");
    }
    make_status(&state)
}

/* ------------------------------- rules ------------------------------- */

#[tauri::command]
pub fn get_rules(state: State<'_, Arc<AppState>>) -> Vec<Rule> {
    state.rules.read().unwrap().clone()
}

#[tauri::command]
pub fn set_rules(state: State<'_, Arc<AppState>>, rules: Vec<Rule>) -> Result<(), String> {
    // How many and of what kind — never the patterns. A rule's match pattern is
    // a URL from the traffic the user is debugging, which is theirs.
    let enabled = rules.iter().filter(|r| r.enabled).count();
    tracing::info!(total = rules.len(), enabled, "rule set changed");
    crate::usage!("rules.set", total = rules.len(), enabled = enabled);

    // Update the live set the engine reads, then persist.
    *state.rules.write().unwrap() = rules.clone();
    state.persist_rules(&rules)
}

/// How often each rule acted since the last reset.
#[tauri::command]
pub fn get_rule_hits(state: State<'_, Arc<AppState>>) -> Vec<nova_proto::RuleHit> {
    state.hits.snapshot()
}

/// Zero the counts of `ids` (every rule when absent); re-arms `times` limits.
#[tauri::command]
pub fn reset_rule_hits(state: State<'_, Arc<AppState>>, ids: Option<Vec<String>>) {
    state.hits.reset(ids.as_deref());
}

#[tauri::command]
pub fn get_fault_settings(state: State<'_, Arc<AppState>>) -> nova_proto::FaultSettings {
    state.fault.read().unwrap().clone()
}

#[tauri::command]
pub fn set_fault_settings(state: State<'_, Arc<AppState>>, settings: nova_proto::FaultSettings) -> Result<(), String> {
    // How many hosts, never which: they name the user's own environments.
    tracing::info!(hosts = settings.allow_hosts.len(), "fault allowlist changed");
    *state.fault.write().unwrap() = settings.clone();
    let json = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
    std::fs::write(state.fault_path(), json).map_err(|e| e.to_string())
}

/* --------------------------- session / export --------------------------- */

/// Write text to an absolute path chosen by the user via the save dialog.
#[tauri::command]
pub fn write_file(path: String, contents: String) -> Result<(), String> {
    std::fs::write(&path, contents).map_err(|e| e.to_string())
}

/// Read text from an absolute path chosen via the open dialog.
#[tauri::command]
pub fn read_file(path: String) -> Result<String, String> {
    std::fs::read_to_string(&path).map_err(|e| e.to_string())
}

/* ---------------------------- flows / capture ---------------------------- */

/// Drop every retained flow (and its spilled bodies). The UI's Clear action calls
/// this so the engine, the UI and the MCP server agree on what is still captured
/// — clearing only the frontend list would leave an agent reading flows the user
/// believes they discarded.
#[tauri::command]
pub fn clear_flows(state: State<'_, Arc<AppState>>) {
    // The count answers "where did my capture go?", which is a real support
    // question now that clearing also empties what the MCP server serves.
    let had = state.flows.retained();
    state.flows.clear();
    state.stream.discard_flows();
    state.stream.frames.clear();
    tracing::info!(cleared = had, "flows cleared");
    crate::usage!("flows.clear", n = had);
}

/* ------------------------------- insights ------------------------------- */

/// Anti-patterns in everything the engine retains.
///
/// The UI calls this every few seconds; passing back the `generation` it last
/// saw turns a call with nothing new into `None` rather than the same report
/// again.
///
/// Async, and analysed on a blocking thread: a synchronous command runs on the
/// main thread, and a full window of flows takes long enough to stall the UI.
#[tauri::command]
pub async fn get_insights(
    state: State<'_, Arc<AppState>>,
    known: Option<f64>,
) -> Result<Option<InsightReport>, String> {
    let state = state.inner().clone();
    let report = tauri::async_runtime::spawn_blocking(move || state.insights()).await.map_err(|e| e.to_string())?;
    Ok((known != Some(report.generation)).then_some(report))
}

/// Anti-patterns in flows the engine does not hold — an imported session,
/// which exists only in the UI. Sent without bodies; the checks never read them.
#[tauri::command]
pub async fn analyze_flows(flows: Vec<Flow>) -> Result<InsightReport, String> {
    tauri::async_runtime::spawn_blocking(move || nova_core::insights::analyze(&flows)).await.map_err(|e| e.to_string())
}

/* ------------------------------- WebSocket ------------------------------- */

/// Every frame the engine holds for one socket, as previews, and how many of
/// its frames were evicted. The Inspector loads this when a socket is opened:
/// it is how frames captured while the UI was paused (or before a reload)
/// reach the panel.
#[derive(serde::Serialize)]
pub struct WsFrames {
    pub frames: Vec<nova_proto::WsMessage>,
    pub dropped: u64,
}

#[tauri::command]
pub fn ws_frames(state: State<'_, Arc<AppState>>, flow_id: String) -> WsFrames {
    let (frames, dropped) = state.stream.frames.previews(&flow_id);
    WsFrames { frames, dropped }
}

/// One frame with its whole captured payload, for the frame someone expands.
#[tauri::command]
pub fn ws_frame(state: State<'_, Arc<AppState>>, flow_id: String, seq: u64) -> Result<nova_proto::WsMessage, String> {
    state
        .stream
        .frames
        .frame(&flow_id, seq)
        .ok_or_else(|| format!("frame {seq} of {flow_id} is no longer held (older frames are evicted)"))
}

/* --------------------------------- MCP --------------------------------- */

#[tauri::command]
pub fn mcp_status(state: State<'_, Arc<AppState>>) -> McpStatus {
    mcp_status_of(&state)
}

/// Start or stop the MCP endpoint, persisting the choice for next launch.
#[tauri::command]
pub async fn set_mcp_enabled(
    state: State<'_, Arc<AppState>>,
    enable: bool,
    port: Option<u16>,
) -> Result<McpStatus, String> {
    let app: Arc<AppState> = (*state).clone();
    if enable {
        // Restarting on a port change is the only way to move the listener.
        let running_port = app.mcp.lock().unwrap().as_ref().map(|h| h.addr.port());
        let wanted = port.unwrap_or(crate::mcp::DEFAULT_MCP_PORT);
        if running_port == Some(wanted) {
            return Ok(mcp_status_of(&app));
        }
        stop_mcp(&app);
        let handle = crate::mcp::start(app.clone(), wanted).await?;
        app.mcp_port.store(handle.addr.port(), Ordering::Relaxed);
        *app.mcp.lock().unwrap() = Some(handle);
    } else {
        stop_mcp(&app);
    }
    let status = mcp_status_of(&app);
    persist_mcp(&app, &status)?;
    Ok(status)
}

/// Turn hiding credentials in MCP results on or off, persisting the choice.
#[tauri::command]
pub fn set_mcp_redact(state: State<'_, Arc<AppState>>, redact: bool) -> Result<McpStatus, String> {
    state.mcp_redact.store(redact, Ordering::Relaxed);
    let status = mcp_status_of(&state);
    persist_mcp(&state, &status)?;
    Ok(status)
}

/// Issue a new MCP token. The running endpoint checks against the new one from
/// its next request; clients set up with the old one have to be updated.
#[tauri::command]
pub fn rotate_mcp_token(state: State<'_, Arc<AppState>>) -> Result<McpStatus, String> {
    state.rotate_mcp_token()?;
    Ok(mcp_status_of(&state))
}

/// Save the endpoint settings for next launch — without the token, which has a
/// user-only file of its own.
fn persist_mcp(app: &AppState, status: &McpStatus) -> Result<(), String> {
    let saved = McpStatus { token: None, ..status.clone() };
    let json = serde_json::to_string_pretty(&saved).map_err(|e| e.to_string())?;
    std::fs::write(app.mcp_path(), json).map_err(|e| e.to_string())
}

/// Stop the endpoint if it is running, and clear the port the engine sees.
pub fn stop_mcp(state: &AppState) {
    if let Some(handle) = state.mcp.lock().unwrap().take() {
        handle.stop();
    }
    state.mcp_port.store(0, Ordering::Relaxed);
}

fn mcp_status_of(state: &AppState) -> McpStatus {
    let redact = state.mcp_redact.load(Ordering::Relaxed);
    match state.mcp.lock().unwrap().as_ref() {
        Some(handle) => McpStatus {
            running: true,
            port: handle.addr.port(),
            url: Some(format!("http://{}/", handle.addr)),
            // Only while running: that is when the UI shows the setup command.
            token: state.mcp_token().ok(),
            redact,
        },
        None => McpStatus { running: false, port: crate::mcp::DEFAULT_MCP_PORT, url: None, token: None, redact },
    }
}

/* -------------------------------- bodies -------------------------------- */

/// Largest body the Inspector will pull back into the UI in one go. Bodies can
/// be far larger on disk; the returned preview reports the true size and flags
/// the truncation.
const MAX_READ_BODY: u64 = 16 * 1024 * 1024;

/// Most of a spilled body an export carries per side: the size previews were
/// held at before they shrank, so a session file or HAR keeps what it used to.
pub(crate) const EXPORT_BODY: u64 = 512 * 1024;

/// Fetch a body the UI is not holding: from the on-disk store when it spilled,
/// otherwise from the retained flow itself.
///
/// Two things ask for this. Large bodies keep only a capped preview on the
/// [`Flow`] with the complete bytes on disk, and the Inspector shows the rest on
/// demand. Smaller bodies never spill — but the UI does not keep every preview
/// in the webview either (that is what made a long capture exhaust its memory),
/// so it comes back here for those too. `media_type` and `encoding` come from
/// the flow's own preview, so stored bytes are decoded exactly as they were live.
#[tauri::command]
pub fn read_body(
    state: State<'_, Arc<AppState>>,
    flow_id: String,
    side: String,
    media_type: Option<String>,
    encoding: Option<String>,
) -> Result<nova_proto::BodyPreview, String> {
    read_body_from(&state, &flow_id, &side, media_type, encoding)
}

/// The body of `read_body`, taking `&AppState` so it is reachable from tests.
pub fn read_body_from(
    state: &AppState,
    flow_id: &str,
    side: &str,
    media_type: Option<String>,
    encoding: Option<String>,
) -> Result<nova_proto::BodyPreview, String> {
    let which = match side {
        "request" => nova_core::flow::Side::Request,
        "response" => nova_core::flow::Side::Response,
        other => return Err(format!("unknown body side {other:?}")),
    };
    match state.bodies.read(flow_id, which, MAX_READ_BODY) {
        Ok((bytes, total, truncated)) => {
            let mut preview = nova_core::flow::build_preview(bytes, total, truncated, media_type, encoding);
            // The body is still on disk; the UI can ask again.
            preview.spilled = true;
            Ok(preview)
        }
        // Nothing on disk: the body was small enough to stay inline, so the copy
        // the retained flow carries *is* the whole body. Reported as unspilled,
        // because it is — the UI must not offer to "load the full body" from a
        // store that does not have it.
        Err(disk_err) => {
            // Only "there is nothing on disk" may fall through to the inline
            // preview. A body that spilled but failed to read back must stay an
            // error: the preview is capped, and handing it out here would pass
            // off a truncated body as the whole thing.
            let nothing_stored =
                disk_err.downcast_ref::<std::io::Error>().is_none_or(|io| io.kind() == std::io::ErrorKind::NotFound);
            if !nothing_stored {
                return Err(format!("reading the stored {side} body of flow {flow_id}: {disk_err:#}"));
            }
            let flow =
                state.flows.get(flow_id).ok_or_else(|| format!("flow {flow_id} is no longer retained: {disk_err}"))?;
            let body = match which {
                nova_core::flow::Side::Request => flow.request_body,
                nova_core::flow::Side::Response => flow.response_body,
            };
            body.ok_or_else(|| format!("flow {flow_id} has no {side} body"))
        }
    }
}

/// Swap each truncated preview whose full body is on disk for that body, read
/// up to `max_bytes`. A side that cannot be read back keeps its preview.
pub(crate) fn fill_spilled(state: &AppState, flow: &mut Flow, max_bytes: u64) {
    use nova_core::flow::Side;
    for (side, body) in [(Side::Request, &mut flow.request_body), (Side::Response, &mut flow.response_body)] {
        let Some(preview) = body.as_ref().filter(|b| b.spilled && b.truncated) else {
            continue;
        };
        let (media, encoding) = (preview.media_type.clone(), preview.decoded_from.clone());
        if let Ok((bytes, total, truncated)) = state.bodies.read(&flow.id, side, max_bytes) {
            let mut full = nova_core::flow::build_preview(bytes, total, truncated, media, encoding);
            full.spilled = true;
            *body = Some(full);
        }
    }
}

/* ------------------------------- scripts ------------------------------- */

/// Return the persisted script source (empty string if none yet).
#[tauri::command]
pub fn get_script(state: State<'_, Arc<AppState>>) -> String {
    std::fs::read_to_string(state.script_path()).unwrap_or_default()
}

/// Set the script source and whether it runs against live traffic; persist it.
#[tauri::command]
pub fn set_script(state: State<'_, Arc<AppState>>, source: String, enabled: bool) -> Result<(), String> {
    // Its length, not its text: the script is the user's own code and can
    // easily contain a token they pasted in to reproduce something.
    tracing::info!(enabled, bytes = source.len(), "script changed");
    crate::usage!("script.set", enabled = enabled);

    state.scripts.set_script(source.clone());
    state.scripts.set_enabled(enabled);
    std::fs::write(state.script_path(), source).map_err(|e| e.to_string())?;
    Ok(())
}

/* -------------------------- network conditions -------------------------- */

/// Keep apps on TCP by taking HTTP/3 out of `Alt-Svc` (on by default).
#[tauri::command]
pub fn set_keep_on_tcp(state: State<'_, Arc<AppState>>, on: bool) {
    state.keep_on_tcp.store(on, Ordering::Relaxed);
}

#[tauri::command]
pub fn get_network_conditions(state: State<'_, Arc<AppState>>) -> NetworkConditions {
    *state.net.read().unwrap()
}

#[tauri::command]
pub fn set_network_conditions(state: State<'_, Arc<AppState>>, net: NetworkConditions) -> Result<(), String> {
    tracing::info!(
        enabled = net.enabled,
        latency_ms = net.latency_ms,
        down_kbps = net.down_kbps,
        "network conditions changed"
    );
    crate::usage!("network.set", enabled = net.enabled);

    *state.net.write().unwrap() = net;
    let json = serde_json::to_string_pretty(&net).map_err(|e| e.to_string())?;
    std::fs::write(state.net_path(), json).map_err(|e| e.to_string())?;
    Ok(())
}

/* ------------------------------ TLS scope ------------------------------ */

#[tauri::command]
pub fn get_tls_scope(state: State<'_, Arc<AppState>>) -> TlsScope {
    state.tls_scope.read().unwrap().clone()
}

#[tauri::command]
pub fn set_tls_scope(state: State<'_, Arc<AppState>>, scope: TlsScope) -> Result<(), String> {
    save_tls_scope(&state, scope)
}

fn save_tls_scope(state: &AppState, scope: TlsScope) -> Result<(), String> {
    // Hosts now excluded need no attention in the failure list.
    state.tls_failures.retain_unexcluded(&scope.exclude);
    *state.tls_scope.write().unwrap() = scope.clone();
    let json = serde_json::to_string_pretty(&scope).map_err(|e| e.to_string())?;
    std::fs::write(state.tls_scope_path(), json).map_err(|e| e.to_string())?;
    Ok(())
}

/// Hosts whose TLS handshake failed through NovaProxy, most recent first.
#[tauri::command]
pub fn tls_failures(state: State<'_, Arc<AppState>>) -> Vec<nova_proto::TlsFailure> {
    state.tls_failures.list()
}

/// Forget one failure; a learned host is decrypted again from its next
/// connection.
#[tauri::command]
pub fn forget_tls_failure(state: State<'_, Arc<AppState>>, host: String) {
    state.tls_failures.forget(&host);
}

#[tauri::command]
pub fn clear_tls_failures(state: State<'_, Arc<AppState>>) {
    state.tls_failures.clear();
}

/// Tunnel `host` without decrypting it from now on, and remember that: added
/// to the exclude list, which is persisted, unlike a learned host.
#[tauri::command]
pub fn passthrough_host(state: State<'_, Arc<AppState>>, host: String) -> Result<TlsScope, String> {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return Err("no host given".into());
    }
    let mut scope = state.tls_scope.read().unwrap().clone();
    if !scope.exclude.iter().any(|p| nova_core::rules::glob_match(p, &host)) {
        scope.exclude.push(host);
    }
    save_tls_scope(&state, scope.clone())?;
    Ok(scope)
}

/* ------------------------------- routing ------------------------------- */

#[tauri::command]
pub fn get_routing(state: State<'_, Arc<AppState>>) -> nova_proto::Routing {
    state.routing.read().unwrap().clone()
}

/// Replace the upstream proxy and bypass list. Takes effect for new
/// connections; ones already open keep the route they were opened with.
#[tauri::command]
pub fn set_routing(state: State<'_, Arc<AppState>>, routing: nova_proto::Routing) -> Result<(), String> {
    let routing = clean_routing(routing)?;
    let json = serde_json::to_string_pretty(&routing).map_err(|e| e.to_string())?;
    crate::state::write_private(&state.routing_path(), &json).map_err(|e| e.to_string())?;
    *state.routing.write().unwrap() = routing;
    Ok(())
}

/// Trim what was typed and refuse an enabled upstream proxy with nowhere to go.
fn clean_routing(mut routing: nova_proto::Routing) -> Result<nova_proto::Routing, String> {
    let mut bypass: Vec<String> = Vec::new();
    for entry in routing.bypass.iter().map(|b| b.trim().to_ascii_lowercase()) {
        if !entry.is_empty() && !bypass.contains(&entry) {
            bypass.push(entry);
        }
    }
    routing.bypass = bypass;
    let up = &mut routing.upstream;
    up.host = up.host.trim().to_string();
    // Pasted as `http://proxy:8080`: keep only the host.
    if let Some(rest) = up.host.strip_prefix("http://") {
        up.host = rest.trim_end_matches('/').to_string();
    }
    if up.host.starts_with("https://") {
        return Err("HTTPS upstream proxies are not supported; use the proxy's HTTP port".into());
    }
    if let Some((host, port)) = up.host.rsplit_once(':').filter(|(h, p)| !h.contains(':') && p.parse::<u16>().is_ok()) {
        up.port = port.parse().unwrap_or(up.port);
        up.host = host.to_string();
    }
    up.username = up.username.trim().to_string();
    if up.enabled {
        if up.host.is_empty() {
            return Err("Enter the upstream proxy's host".into());
        }
        if up.port == 0 {
            return Err("Enter the upstream proxy's port".into());
        }
    }
    Ok(routing)
}

/* ----------------------------- breakpoints ----------------------------- */

/// Register the channel that receives paused-request notifications.
#[tauri::command]
pub fn subscribe_breakpoints(state: State<'_, Arc<AppState>>, channel: Channel<Interception>) {
    state.bp_sink.set_channel(channel);
}

/// Arm (with an optional URL glob) or disarm the breakpoint.
#[tauri::command]
pub fn set_breakpoint(state: State<'_, Arc<AppState>>, armed: bool, pattern: Option<String>) {
    if armed {
        state.breakpoints.arm(pattern.unwrap_or_else(|| "*".into()));
    } else {
        state.breakpoints.disarm();
    }
}

/// Resolve a paused request: continue (with edited headers) or abort.
#[tauri::command]
pub fn resume_breakpoint(state: State<'_, Arc<AppState>>, id: String, cont: bool, headers: Vec<Header>) {
    let resume = if cont { Resume::Continue(headers) } else { Resume::Abort };
    state.breakpoints.resume(&id, resume);
}

/* -------------------------- system proxy -------------------------- */

/// Where the seconds went in one system-proxy toggle.
///
/// A toggle is not one operation, it is five, and the user experiences only
/// their sum — "it hangs for a few seconds, but only on some machines". The
/// individual `record` lines already say how long each step took; this collects
/// them into the one line that answers *why*, because the answer is a ratio:
/// `snapshot` against `apply`, and `spawns` against `services`. macOS has no
/// API for setting a proxy, only `networksetup` invoked once per service per
/// setting, serially — so a machine with two VPNs pays three times what a
/// machine with one Ethernet does, and no single duration reveals that.
#[derive(Default)]
struct ToggleCost {
    engine_ms: u64,
    snapshot_ms: u64,
    probe_ms: u64,
    apply_ms: u64,
    services: usize,
    via_helper: bool,
}

impl ToggleCost {
    /// Emit the summary. `spawns` and `spawn_ms` are the child processes this
    /// *app* ran; the ones the privileged helper ran are on its own log, which
    /// the support bundle collects (see `logbundle`).
    fn report(&self, enable: bool, started: std::time::Instant, spawns_before: (u64, u64)) {
        let (spawns, spawn_ms) = {
            let now = oscmd::exec_stats();
            (now.0.saturating_sub(spawns_before.0), now.1.saturating_sub(spawns_before.1))
        };
        let ms = started.elapsed().as_millis() as u64;
        tracing::info!(
            op = "sysproxy.toggle",
            enable,
            ms,
            engine_ms = self.engine_ms,
            snapshot_ms = self.snapshot_ms,
            probe_ms = self.probe_ms,
            apply_ms = self.apply_ms,
            services = self.services,
            spawns,
            spawn_ms,
            via_helper = self.via_helper,
            "toggled system proxy"
        );
        crate::usage!(
            "sysproxy.toggle",
            enable = enable,
            ms = ms,
            engine_ms = self.engine_ms,
            snapshot_ms = self.snapshot_ms,
            probe_ms = self.probe_ms,
            apply_ms = self.apply_ms,
            services = self.services,
            spawns = spawns,
            spawn_ms = spawn_ms,
            via_helper = self.via_helper
        );
    }
}

/// Times a step and hands back its milliseconds alongside its result, for the
/// steps that feed [`ToggleCost`]. `record` already logs a line per step; this
/// is the same clock read twice rather than a second one.
fn timed<T>(op: &'static str, f: impl FnOnce() -> Result<T, String>) -> (Result<T, String>, u64) {
    let t = started();
    let result = record(op, t, f());
    (result, t.elapsed().as_millis() as u64)
}

#[tauri::command]
pub async fn set_system_proxy(state: State<'_, Arc<AppState>>, enable: bool) -> Result<ProxyStatus, String> {
    // One change at a time; see `AppState::sysproxy_lock`. How long a toggle
    // queued behind another is logged, so "the switch was slow" can tell
    // waiting from working.
    let waited = started();
    let _guard = state.sysproxy_lock.lock().await;
    let wait_ms = waited.elapsed().as_millis() as u64;
    if wait_ms > 0 {
        tracing::info!(op = "sysproxy.toggle", enable, wait_ms, "waited for a toggle in progress");
    }
    // The second of two identical requests has nothing left to do.
    if *state.system_proxy.lock().unwrap() == enable && (enable || read_backup(&state)?.is_none()) {
        tracing::info!(op = "sysproxy.toggle", enable, "already in that state; nothing to do");
        return Ok(make_status(&state));
    }
    let total = started();
    let spawns_before = oscmd::exec_stats();
    let mut cost = ToggleCost::default();

    if enable {
        let (addr, ms) = timed("sysproxy.engine", || ensure_engine(&state, None));
        cost.engine_ms = ms;
        let addr = addr?;
        // A backup already on disk is a snapshot of the machine *before*
        // NovaProxy touched it, left behind by an unclean exit. Snapshotting
        // again would record "proxied to NovaProxy" as the state to return to,
        // so the user could never get their settings back — keep the old one.
        let existing = record("sysproxy.read_backup", started(), read_backup(&state))?;
        let backup = match existing {
            Some(existing) => existing.without_own(addr.port()),
            None => {
                // The expensive step, and until now the only one with no line
                // at all: on macOS it reads two settings per network service,
                // one `networksetup` process each, serially.
                let t = started();
                let fresh = record(
                    "sysproxy.snapshot",
                    t,
                    tauri::async_runtime::spawn_blocking(sysproxy::snapshot).await.map_err(|e| e.to_string()),
                )?
                .without_own(addr.port());
                cost.snapshot_ms = t.elapsed().as_millis() as u64;
                // Persist the snapshot BEFORE mutating, so a crash mid-session is
                // recoverable on next launch. Worth a line of its own: if this
                // write is the step that failed, the machine was never touched,
                // and that is a different support conversation.
                let backup_json = serde_json::to_string_pretty(&fresh).map_err(|e| e.to_string())?;
                let t = started();
                record(
                    "sysproxy.backup",
                    t,
                    std::fs::write(state.sysproxy_backup_path(), backup_json).map_err(|e| e.to_string()),
                )?;
                fresh
            }
        };

        cost.services = backup.services.len();
        let host = addr.ip().to_string();
        let port = addr.port();
        // Whether the helper is answering decides what this costs the user: a
        // silent apply, or an administrator password prompt. Support cannot
        // read a "it asked for my password again" report without it.
        //
        // Timed too, because it is a blocking socket round trip on the path of
        // a toggle: a helper that is installed but wedged spends the client's
        // whole `IO_TIMEOUT` here, which would otherwise be invisible.
        let (probe, ms) = timed("sysproxy.helper_probe", || Ok(helper::usable()));
        cost.probe_ms = ms;
        let via_helper = probe?;
        let t = started();
        let outcome = tauri::async_runtime::spawn_blocking(move || sysproxy::enable(&host, port, &backup))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
        record("sysproxy.enable", t, outcome)?;
        cost.apply_ms = t.elapsed().as_millis() as u64;
        cost.via_helper = via_helper;
        crate::usage!("sysproxy.enable.path", via_helper = via_helper);
        *state.system_proxy.lock().unwrap() = true;
        // Whatever was outstanding is now this session's business to undo.
        state.pending_restore.store(false, Ordering::Relaxed);
    } else {
        // Unreadable is not absent: fail here with the backup left on disk, so a
        // retry (or the next launch) can still put the user's settings back.
        let backup = record("sysproxy.read_backup", started(), read_backup(&state))?;
        let own_port = state.engine.lock().unwrap().as_ref().map(|h| h.addr.port());
        if let Some(backup) = backup.map(|b| match own_port {
            Some(port) => b.without_own(port),
            None => b,
        }) {
            cost.services = backup.services.len();
            cost.via_helper = helper::usable();
            let t = started();
            let outcome = tauri::async_runtime::spawn_blocking(move || sysproxy::disable(&backup))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            record("sysproxy.disable", t, outcome)?;
            cost.apply_ms = t.elapsed().as_millis() as u64;
        } else {
            // No backup means nothing to put back — either a clean no-op or
            // evidence the snapshot was lost. Say which.
            tracing::warn!(op = "sysproxy.disable", "no backup on disk; nothing to restore");
        }
        let _ = std::fs::remove_file(state.sysproxy_backup_path());
        *state.system_proxy.lock().unwrap() = false;
        state.pending_restore.store(false, Ordering::Relaxed);
        // Timed into `engine_ms` (starting on enable, stopping here): a disable
        // users call slow is either the restore (`apply_ms`) or this.
        let handle = state.engine.lock().unwrap().take();
        if let Some(handle) = handle {
            let t = started();
            handle.stop();
            cost.engine_ms = t.elapsed().as_millis() as u64;
        }
    }
    cost.report(enable, total, spawns_before);
    Ok(make_status(&state))
}

/// Put back proxy settings left over from a session that ended uncleanly.
///
/// Separate from `set_system_proxy(false)` because it is offered, not implied:
/// without a helper this raises the administrator prompt, and the app must never
/// do that on its own — least of all during launch, which is what it used to do.
#[tauri::command]
pub async fn restore_system_proxy(state: State<'_, Arc<AppState>>) -> Result<ProxyStatus, String> {
    let owned = (*state).clone();
    let t = started();
    let outcome = tauri::async_runtime::spawn_blocking(move || crate::restore_from_backup(&owned))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
    record("sysproxy.restore", t, outcome)?;
    *state.system_proxy.lock().unwrap() = false;
    Ok(make_status(&state))
}

/* ------------------------------ ui logging ------------------------------ */

/// Take a message the webview could not otherwise record.
///
/// The frontend has no file to write to and, in a bundled app, no console
/// anyone reads — a render crash or a rejected promise used to blank the window
/// and leave nothing behind. This is the one way those reach disk.
///
/// Everything here is untrusted text from a process that renders captured
/// traffic, so it is redacted and truncated before it is written, and it never
/// reaches the usage stream. `kind` is a fixed vocabulary from the caller, not
/// free text, which is what keeps it countable.
#[tauri::command]
pub fn log_from_ui(level: String, kind: String, message: String) {
    let text = sanitize_ui_message(&message);
    let kind = ui_kind(&kind);
    match level.as_str() {
        "error" => tracing::error!(target: "novaproxy_ui", kind, "{text}"),
        "warn" => tracing::warn!(target: "novaproxy_ui", kind, "{text}"),
        _ => tracing::info!(target: "novaproxy_ui", kind, "{text}"),
    }
    if level == "error" {
        crate::usage!("ui.error", kind = kind);
    }
}

/// Long enough for a React component stack, short enough that an error loop —
/// a component that throws on every render, say — cannot fill the disk before
/// anyone notices.
const MAX_UI_MESSAGE: usize = 4096;

/// Make a webview string safe to write down: home directory removed, length
/// bounded.
fn sanitize_ui_message(message: &str) -> String {
    let mut text = redact(message);
    if text.len() > MAX_UI_MESSAGE {
        // On a char boundary, or this panics on the multi-byte text that a
        // captured response body is full of.
        let mut cut = MAX_UI_MESSAGE;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str(" …[truncated]");
    }
    text
}

/// Fold an arbitrary string into the fixed vocabulary the usage counts use.
///
/// A closed set rather than free text: an open one makes the counts
/// unaggregatable, and lets a caller widen the schema by typo.
fn ui_kind(kind: &str) -> &'static str {
    match kind {
        "render" => "render",
        "unhandled-rejection" => "unhandled-rejection",
        "window-error" => "window-error",
        "command" => "command",
        "perf" => "perf",
        _ => "other",
    }
}

#[cfg(test)]
mod ui_log_tests {
    use super::*;

    #[test]
    fn unknown_kinds_fold_to_other() {
        assert_eq!(ui_kind("render"), "render");
        assert_eq!(ui_kind("command"), "command");
        assert_eq!(ui_kind("whatever-a-caller-invented"), "other");
        assert_eq!(ui_kind(""), "other");
    }

    #[test]
    fn long_messages_are_bounded() {
        let huge = "x".repeat(MAX_UI_MESSAGE * 3);
        let out = sanitize_ui_message(&huge);
        assert!(out.len() < MAX_UI_MESSAGE + 32, "{}", out.len());
        assert!(out.ends_with("[truncated]"));
    }

    #[test]
    fn truncation_does_not_split_a_character() {
        // The webview renders captured traffic, so its error text is full of
        // multi-byte characters; cutting one in half panics `truncate`.
        let multibyte = "é".repeat(MAX_UI_MESSAGE);
        let out = sanitize_ui_message(&multibyte);
        assert!(out.ends_with("[truncated]"));
        assert!(out.len() <= MAX_UI_MESSAGE + 32);
    }

    #[test]
    fn short_messages_pass_through_whole() {
        assert_eq!(sanitize_ui_message("boom"), "boom");
    }

    #[test]
    fn the_home_directory_is_stripped_from_ui_text() {
        let Some(home) = dirs::home_dir() else { return };
        let home = home.to_string_lossy().into_owned();
        let out = sanitize_ui_message(&format!("failed to read {home}/Documents/x.har"));
        assert!(!out.contains(&home), "{out}");
    }
}

/* ------------------------------ ui analytics ------------------------------ */

/// Count a thing the user did in the interface.
///
/// Separate from [`log_from_ui`] because it answers a different question: that
/// one records what broke, this one records what got used. It writes to the
/// usage stream only — a person reading the diagnostics log to work out why a
/// capture failed does not need a trail of panel switches in the way.
///
/// Both arguments are folded through fixed vocabularies, and anything unknown
/// becomes `"other"`. That is the whole safety property: the caller is a webview
/// rendering captured traffic, so **no string from it may reach the file
/// verbatim**. What the user types — the flow search box, the app filter, the
/// palette query — is not tracked at all, because what they type *is* the host
/// they are debugging.
#[tauri::command]
pub fn track_ui(ev: String, name: Option<String>) {
    let ev = ui_event(&ev);
    // `usage!` takes a literal field list, so the two shapes are spelled out
    // rather than built up.
    match name.as_deref().map(ui_event_name) {
        Some(name) => crate::usage!(ev, name = name),
        None => crate::usage!(ev),
    }
}

/// The events the interface may report.
///
/// A fixed list rather than a prefix check: `ui.` is easy to satisfy by
/// accident, and an event name invented at a call site is an event nobody can
/// count. Unknown folds to `ui.other` so a stale frontend still produces a
/// countable line instead of a silent hole.
fn ui_event(ev: &str) -> &'static str {
    match ev {
        "ui.section" => "ui.section",
        "ui.detail_tab" => "ui.detail_tab",
        "ui.settings.open" => "ui.settings.open",
        "ui.palette.open" => "ui.palette.open",
        "ui.flow.action" => "ui.flow.action",
        "ui.flow.chip" => "ui.flow.chip",
        "ui.flow.scope" => "ui.flow.scope",
        "ui.onboarding" => "ui.onboarding",
        "ui.insight.show" => "ui.insight.show",
        "ui.insight.mute" => "ui.insight.mute",
        "ui.insight.unmute" => "ui.insight.unmute",
        _ => "ui.other",
    }
}

/// The values those events may carry.
///
/// One vocabulary across every event rather than one per event: the sets do not
/// overlap, and a single list is the thing you can read top to bottom to answer
/// "what can end up in the file?". That question is asked far more often than
/// "is `overview` legal for `ui.section`?".
fn ui_event_name(name: &str) -> &'static str {
    match name {
        // Sections, from the left rail.
        "flows" => "flows",
        "rules" => "rules",
        "break" => "break",
        "scripts" => "scripts",
        "certs" => "certs",
        "insights" => "insights",
        // Panels in the two inspector panes.
        "header" => "header",
        "query" => "query",
        "body" => "body",
        "cookies" => "cookies",
        "raw" => "raw",
        "summary" => "summary",
        "treeview" => "treeview",
        "timing" => "timing",
        "messages" => "messages",
        // Flow actions.
        "resend" => "resend",
        "copy_curl" => "copy_curl",
        // Filter chips, all three groups: protocol, payload kind, status class.
        "http" => "http",
        "https" => "https",
        "ws" => "ws",
        "xhr" => "xhr",
        "json" => "json",
        "graphql" => "graphql",
        "mcp" => "mcp",
        "form" => "form",
        "xml" => "xml",
        "document" => "document",
        "media" => "media",
        "other" => "other",
        "1xx" => "1xx",
        "2xx" => "2xx",
        "3xx" => "3xx",
        "4xx" => "4xx",
        "5xx" => "5xx",
        "err" => "err",
        // Kinds of scope row in the tree — never the host or app itself, which
        // is the user's data.
        "all" => "all",
        "pinned" => "pinned",
        "app" => "app",
        "host" => "host",
        "set" => "set",
        "path" => "path",
        "insight" => "insight",
        // Insight rules (`nova_core::insights`), so the counts say which checks
        // people act on and which they mute as noise.
        "burst" => "burst",
        "polling" => "polling",
        "retry-storm" => "retry-storm",
        "rate-limited" => "rate-limited",
        "error-rate" => "error-rate",
        "uncompressed" => "uncompressed",
        "large-payload" => "large-payload",
        "static-uncacheable" => "static-uncacheable",
        "redirect-chain" => "redirect-chain",
        "redirect-loop" => "redirect-loop",
        "slow-endpoint" => "slow-endpoint",
        "cors-preflight" => "cors-preflight",
        "token-in-url" => "token-in-url",
        "insecure-cookie" => "insecure-cookie",
        "plaintext-credentials" => "plaintext-credentials",
        "image-unoptimized" => "image-unoptimized",
        "short-cache" => "short-cache",
        "mixed-content" => "mixed-content",
        "missing-security-headers" => "missing-security-headers",
        "broken-asset" => "broken-asset",
        "empty-response" => "empty-response",
        "slow-connect" => "slow-connect",
        "cdn-miss" => "cdn-miss",
        // Onboarding.
        "open" => "open",
        "done" => "done",
        "skip" => "skip",
        _ => "other",
    }
}

#[cfg(test)]
mod ui_track_tests {
    use super::*;

    #[test]
    fn unknown_events_and_names_fold_rather_than_pass_through() {
        assert_eq!(ui_event("ui.section"), "ui.section");
        assert_eq!(ui_event("ui.made.this.up"), "ui.other");
        assert_eq!(ui_event(""), "ui.other");
        assert_eq!(ui_event_name("flows"), "flows");
        assert_eq!(ui_event_name("resend"), "resend");
        assert_eq!(ui_event_name("other"), "other");
        assert_eq!(ui_event("ui.insight.mute"), "ui.insight.mute");
        assert_eq!(ui_event_name("token-in-url"), "token-in-url");
    }

    #[test]
    fn the_vocabulary_covers_every_name_the_frontend_can_send() {
        // Mirrors `UiEventName` in `src/api.ts`. A name added there and not here
        // becomes `other`, which is a silent hole in the counts rather than an
        // error — so the two lists are checked against each other by hand, here.
        for name in [
            "flows",
            "rules",
            "break",
            "scripts",
            "certs", // sections
            "header",
            "query",
            "body",
            "cookies",
            "raw",
            "summary",
            "treeview",
            "timing",
            "messages", // pane tabs
            "resend",
            "copy_curl", // flow actions
            "http",
            "https",
            "ws", // proto chips
            "xhr",
            "json",
            "graphql",
            "mcp",
            "form",
            "xml",
            "document",
            "media",
            "other", // type chips
            "1xx",
            "2xx",
            "3xx",
            "4xx",
            "5xx",
            "err", // status chips
            "all",
            "pinned",
            "app",
            "host",
            "path",
            "set", // scope kinds
            "open",
            "done",
            "skip", // onboarding
        ] {
            assert_eq!(ui_event_name(name), name, "{name} is not in the vocabulary");
        }
    }

    #[test]
    fn nothing_a_user_typed_can_survive_the_vocabulary() {
        // The actual threat: a call site that interpolates the search box, or a
        // compromised webview trying to exfiltrate through the usage stream.
        for hostile in [
            "api.internal.example",
            "https://bank.example/account?token=abc",
            "Authorization: Bearer sk-live-1",
            "Slack.app",
        ] {
            assert_eq!(ui_event(hostile), "ui.other");
            assert_eq!(ui_event_name(hostile), "other");
        }
    }
}

/* -------------------------- privileged helper -------------------------- */

#[tauri::command]
pub fn helper_status() -> HelperStatus {
    crate::helper_status_now()
}

/// Install the helper — one administrator prompt, and then no more.
#[tauri::command]
pub async fn install_helper(state: State<'_, Arc<AppState>>) -> Result<HelperStatus, String> {
    let source = helper::source_binary().ok_or_else(|| {
        "The helper binary was not found next to the app. Build it with \
         `cargo build -p nova-helper`, or set NOVAPROXY_HELPER_BIN."
            .to_string()
    })?;
    let staged = state.data_dir.clone();
    let t = started();
    let outcome =
        tauri::async_runtime::spawn_blocking(move || helper::install(&source, &staged, helper::current_uid()))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
    record("helper.install", t, outcome)?;
    Ok(crate::helper_status_now())
}

#[tauri::command]
pub async fn uninstall_helper() -> Result<HelperStatus, String> {
    let t = started();
    let outcome = tauri::async_runtime::spawn_blocking(helper::uninstall)
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
    record("helper.uninstall", t, outcome)?;
    Ok(crate::helper_status_now())
}

/* ------------------------------- resend ------------------------------- */

/// Replay a captured flow by re-issuing it *through* the proxy, so it is
/// recaptured as a fresh flow (tagged `resent` via the `x-nova-resend` header).
#[tauri::command]
pub async fn resend_flow(state: State<'_, Arc<AppState>>, flow: Flow) -> Result<(), String> {
    replay(&state, flow, false).await
}

/// Put the whole request body on a flow about to be replayed.
///
/// The UI sends the flow it holds, and it does not hold body previews for flows
/// it is not showing; a retained flow holds only a capped preview, with the rest
/// on disk. Replaying either must still send the body that was captured.
pub fn hydrate_request_body(state: &AppState, flow: &mut Flow) {
    let missing = match &flow.request_body {
        None => false, // no body was captured at all: nothing to put back
        Some(b) => (b.text.is_none() && b.base64.is_none() && b.size > 0) || (b.spilled && b.truncated),
    };
    if !missing {
        return;
    }
    let media = flow.request_body.as_ref().and_then(|b| b.media_type.clone());
    let encoding = flow.request_body.as_ref().and_then(|b| b.decoded_from.clone());
    if let Ok(body) = read_body_from(state, &flow.id, "request", media, encoding) {
        flow.request_body = Some(body);
    }
}

/// Re-issue `flow` through the proxy.
///
/// `internal` marks the replay as NovaProxy's own traffic — set when the MCP
/// server replays on an agent's behalf, so those flows stay out of unfiltered
/// listings instead of polluting the capture the agent is reading.
pub async fn replay(state: &AppState, mut flow: Flow, internal: bool) -> Result<(), String> {
    hydrate_request_body(state, &mut flow);
    let addr = ensure_engine(state, None)?;
    let proxy_url = format!("http://{}:{}", addr.ip(), addr.port());

    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(&proxy_url).map_err(|e| e.to_string())?)
        // The proxy presents our MITM leaf; trusting it here is expected.
        .danger_accept_invalid_certs(true)
        .build()
        .map_err(|e| e.to_string())?;

    let method = reqwest::Method::from_bytes(flow.method.as_bytes()).map_err(|e| e.to_string())?;
    let mut req = client.request(method, &flow.url).header("x-nova-resend", "1");
    if internal {
        req = req.header("x-nova-internal", "1");
    }

    for h in &flow.request_headers {
        let lname = h.name.to_ascii_lowercase();
        if matches!(lname.as_str(), "host" | "content-length" | "connection" | "transfer-encoding" | "accept-encoding")
            || lname.starts_with(':')
        {
            continue;
        }
        req = req.header(&h.name, &h.value);
    }

    if let Some(body) = &flow.request_body {
        if let Some(text) = &body.text {
            req = req.body(text.clone());
        } else if let Some(b64) = &body.base64 {
            use base64::Engine;
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                req = req.body(bytes);
            }
        }
    }

    req.send().await.map_err(|e| e.to_string())?;
    Ok(())
}

/* ----------------------------- certificate ----------------------------- */

#[tauri::command]
pub fn ca_status(state: State<'_, Arc<AppState>>) -> Result<CaStatus, String> {
    ca_status_inner(&state)
}

/// Install the CA and trust it. Defaults to the current user's trust domain,
/// which needs no administrator password; `all_users` opts into the machine-wide
/// system store (and its admin prompt) instead.
#[tauri::command]
pub async fn install_ca(state: State<'_, Arc<AppState>>, all_users: Option<bool>) -> Result<CaStatus, String> {
    let ca = ca_id(&state)?;
    let domain = if all_users.unwrap_or(false) { trust::TrustDomain::System } else { trust::TrustDomain::User };
    // The trust domain is the whole story of this operation: the user domain
    // needs no password, the system domain costs an admin prompt.
    let scope = if matches!(domain, trust::TrustDomain::System) { "system" } else { "user" };
    let t = started();
    let outcome = tauri::async_runtime::spawn_blocking(move || trust::install(&ca, domain))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
    record("cert.install", t, outcome)?;
    crate::usage!("cert.install.scope", scope = scope);
    // Apps that rejected the old state may accept the new one: what was
    // learned from them no longer holds.
    state.tls_failures.clear();
    ca_status_inner(&state)
}

/// The icon of the app a flow came from, as a `data:` URL.
///
/// Keyed by the process name the flow already carries, so the UI asks for what
/// it is displaying. Cached forever, and negatively too: a name with no bundle
/// (a CLI tool, a daemon) must not re-run `sips` on every repaint of every row
/// that mentions it.
///
/// Returns `Ok(None)` rather than an error when there is no icon — a missing
/// picture is a normal answer, and the table falls back to a glyph.
#[tauri::command]
pub async fn app_icon(state: State<'_, Arc<AppState>>, name: String) -> Result<Option<String>, String> {
    if let Some(hit) = state.app_icons.lock().unwrap().get(&name) {
        return Ok(hit.clone());
    }
    let bundle = nova_core::procinfo::global().bundle_for(&name);
    let icon = match bundle {
        // Off the async runtime: this shells out to `sips`, which is not instant.
        Some(path) => tauri::async_runtime::spawn_blocking(move || nova_core::appicon::icon_data_url(&path))
            .await
            .map_err(|e| e.to_string())?,
        None => None,
    };
    state.app_icons.lock().unwrap().insert(name, icon.clone());
    Ok(icon)
}

#[tauri::command]
pub async fn uninstall_ca(state: State<'_, Arc<AppState>>) -> Result<CaStatus, String> {
    let ca = ca_id(&state)?;
    let t = started();
    let outcome = tauri::async_runtime::spawn_blocking(move || trust::uninstall(&ca))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
    record("cert.uninstall", t, outcome)?;
    state.tls_failures.clear();
    ca_status_inner(&state)
}

#[tauri::command]
pub async fn regenerate_ca(state: State<'_, Arc<AppState>>) -> Result<CaStatus, String> {
    let (data_dir, old) = {
        let guard = state.ca.lock().unwrap();
        (state.data_dir.clone(), guard.as_ref().map(trust::CaId::of))
    };
    if let Some(old) = old {
        let _ = tauri::async_runtime::spawn_blocking(move || trust::uninstall(&old)).await;
    }
    let _ = std::fs::remove_file(data_dir.join("ca.pem"));
    let _ = std::fs::remove_file(data_dir.join("ca.key"));
    let t = started();
    let fresh = record("cert.regenerate", t, CaMaterial::load_or_create(&data_dir).map_err(|e| e.to_string()))?;
    *state.ca.lock().unwrap() = Some(fresh);
    state.tls_failures.clear();
    ca_status_inner(&state)
}

/* ------------------------------- helpers ------------------------------- */

/// Start the engine if it isn't already running.
///
/// Returns the address this computer's own clients use: loopback, even when
/// LAN mode has the engine listening on every interface. The system proxy and
/// replays are pointed at it, and `0.0.0.0` is not an address to connect to.
pub(crate) fn ensure_engine(state: &AppState, port: Option<u16>) -> Result<SocketAddr, String> {
    if let Some(handle) = state.engine.lock().unwrap().as_ref() {
        return Ok(loopback(handle.addr));
    }
    let ip = if state.lan.enabled() { std::net::Ipv4Addr::UNSPECIFIED } else { std::net::Ipv4Addr::LOCALHOST };
    let addr = SocketAddr::from((ip, port.unwrap_or(9090)));
    let handle = {
        let ca_guard = state.ca.lock().unwrap();
        let ca = ca_guard.as_ref().ok_or_else(|| "Certificate authority not initialized".to_string())?;
        nova_core::start(EngineConfig { addr }, ca, state.stream.clone(), state.stream.clone(), state.hooks())
            .map_err(|e| format!("failed to start proxy: {e}"))?
    };
    let addr = loopback(handle.addr);
    *state.engine.lock().unwrap() = Some(handle);
    crate::devices::follow_port(&state.android, addr.port());
    Ok(addr)
}

/// The loopback address on the same port as `addr`.
fn loopback(addr: SocketAddr) -> SocketAddr {
    SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, addr.port()))
}

/// The persisted snapshot: `Ok(None)` only when there is no file.
///
/// Any other failure is an error, never "no backup". 0.7.0 treated them alike:
/// with every descriptor in use, opening the file failed, disable took that as
/// "nothing to restore", deleted the real backup and left the machine pointed
/// at a stopped NovaProxy — and the next enable snapshotted that as the
/// setting to return to.
fn read_backup(state: &AppState) -> Result<Option<sysproxy::Backup>, String> {
    let path = state.sysproxy_backup_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read the saved proxy settings: {e}")),
    };
    serde_json::from_str(&text).map(Some).map_err(|e| format!("the saved proxy settings are unreadable: {e}"))
}

fn make_status(state: &AppState) -> ProxyStatus {
    let system_proxy = *state.system_proxy.lock().unwrap();
    let flows_captured = state.flows.total_captured();
    let pending_restore = state.pending_restore.load(Ordering::Relaxed);
    match state.engine.lock().unwrap().as_ref() {
        Some(handle) => ProxyStatus {
            running: true,
            host: Some(loopback(handle.addr).ip().to_string()),
            port: Some(handle.addr.port()),
            flows_captured,
            system_proxy,
            pending_restore,
        },
        None => ProxyStatus { flows_captured, system_proxy, pending_restore, ..Default::default() },
    }
}

/// Identity of the loaded CA — the two digests plus the cert path that the
/// per-platform trust stores need.
fn ca_id(state: &AppState) -> Result<trust::CaId, String> {
    state
        .ca
        .lock()
        .unwrap()
        .as_ref()
        .map(trust::CaId::of)
        .ok_or_else(|| "Certificate authority not initialized".to_string())
}

fn ca_status_inner(state: &AppState) -> Result<CaStatus, String> {
    let guard = state.ca.lock().unwrap();
    let ca = guard.as_ref().ok_or_else(|| "Certificate authority not initialized".to_string())?;
    let id = trust::CaId::of(ca);
    let state = trust::trust_state(&id);
    Ok(CaStatus {
        cert_path: ca.cert_path.display().to_string(),
        fingerprint: id.sha256,
        trusted: state.any(),
        trusted_user: state.user,
        trusted_system: state.system,
        subject: ca.subject(),
        platform: std::env::consts::OS.to_string(),
    })
}

#[cfg(test)]
mod routing_tests {
    use super::*;
    use nova_proto::{Routing, UpstreamProxy};

    fn upstream(host: &str, port: u16, enabled: bool) -> Routing {
        Routing {
            bypass: Vec::new(),
            upstream: UpstreamProxy {
                enabled,
                host: host.into(),
                port,
                username: " bob ".into(),
                password: "pw".into(),
            },
        }
    }

    #[test]
    fn typed_addresses_are_tidied() {
        let r = clean_routing(upstream(" http://proxy.corp:3128/ ", 0, true)).unwrap();
        assert_eq!((r.upstream.host.as_str(), r.upstream.port), ("proxy.corp", 3128));
        assert_eq!(r.upstream.username, "bob");
        assert_eq!(r.upstream.password, "pw", "passwords are taken as typed");

        let r = clean_routing(upstream("10.0.0.5", 8080, true)).unwrap();
        assert_eq!((r.upstream.host.as_str(), r.upstream.port), ("10.0.0.5", 8080));
    }

    #[test]
    fn an_enabled_proxy_needs_somewhere_to_go() {
        assert!(clean_routing(upstream("", 8080, true)).is_err());
        assert!(clean_routing(upstream("proxy.corp", 0, true)).is_err());
        assert!(clean_routing(upstream("https://proxy.corp:443", 0, true)).is_err());
        // Switched off, half-filled settings are kept for later.
        assert!(clean_routing(upstream("", 0, false)).is_ok());
    }

    #[test]
    fn bypass_entries_are_trimmed_lowercased_and_deduplicated() {
        let mut r = upstream("", 0, false);
        r.bypass = vec![" *.Corp.Example ".into(), "".into(), "*.corp.example".into(), "localhost".into()];
        assert_eq!(clean_routing(r).unwrap().bypass, vec!["*.corp.example", "localhost"]);
    }
}
