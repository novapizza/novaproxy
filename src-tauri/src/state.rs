//! App-wide state: the CA material, the running engine handle, and the sink that
//! bridges engine flow updates onto the frontend IPC channel.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use nova_core::bodystore::BodyStore;
use nova_core::breakpoint::{BreakpointSink, Breakpoints};
use nova_core::flowstore::FlowStore;
use nova_core::scripting::ScriptEngine;
use nova_core::timing::ConnectLog;
use nova_core::{ca::CaMaterial, EngineHandle, FlowSink, WsSink};

use crate::mcp::McpHandle;
use nova_proto::{Flow, InsightReport, Interception, NetworkConditions, Rule, TlsScope, WsMessage};

/// The snapshot of the OS proxy settings taken before NovaProxy changed them.
/// Named here because the sign-in restore reads it without an `AppState`.
pub const SYSPROXY_BACKUP_FILE: &str = "sysproxy_backup.json";
use tauri::ipc::{Channel, InvokeResponseBody};

/// Flows queued per message at most. A backlog (a resume, a burst) goes out as
/// several messages rather than one the webview has to parse in a single go.
const MAX_FLOWS_PER_MESSAGE: usize = 500;

/// How often queued snapshots go out. Ten a second is well past what a list
/// can usefully show, and each message costs the webview a parse whatever its
/// size, so coalescing here is most of the win under heavy capture.
const FLUSH_EVERY: Duration = Duration::from_millis(100);

/// How often the stream writes its perf line.
const PERF_EVERY: Duration = Duration::from_secs(30);

/// Frame payload sent per tick, at most. A busy socket otherwise turned every
/// tick into one message as large as everything it sent in 100 ms, parsed in
/// one go on the webview's main thread. What does not fit waits for the next
/// tick, in order.
const MAX_WS_BYTES_PER_TICK: usize = 2 * 1024 * 1024;

/// Frame payload waiting to go out, at most. Past it the oldest frames are
/// dropped and counted, and the UI shows the count against their socket: a
/// socket faster than `MAX_WS_BYTES_PER_TICK` drains would otherwise grow this
/// queue without bound.
const MAX_QUEUED_WS_BYTES: usize = 16 * 1024 * 1024;

/// What the UI receives each tick: the latest snapshot of every flow that
/// changed, then the WebSocket frames. One message for both, so a socket's
/// frames can never overtake the snapshot that introduces its flow.
#[derive(Serialize)]
pub struct StreamBatch {
    pub flows: Vec<Flow>,
    pub ws: Vec<WsMessage>,
    /// Frames dropped before they could be sent, per flow id. Left out when
    /// nothing was dropped, which is nearly always.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub ws_dropped: HashMap<String, u64>,
}

/// The engine's flow and WebSocket sink: coalesces updates and streams them to
/// the UI in batches.
///
/// Three things it does that a plain forward did not, each because the webview
/// paid for it:
///
/// - **No body bytes.** Snapshots go out without `text`/`base64`. A flow sends
///   three to five snapshots and every one after its body was captured used to
///   carry the whole preview again (up to 512 KB a body), which the UI parsed and
///   then dropped — it fetches the bytes of the flow actually open through
///   `read_body`. Without them a snapshot is a few KB and goes through Tauri's
///   direct path instead of its fetch queue, which nothing bounds.
/// - **Latest snapshot only.** Within a tick a flow is sent once, as it now is.
/// - **Paused while the UI is not recording.** The UI dropped what arrived then
///   anyway. Flows that already existed are still noted when they change, and
///   their current state is queued on resume; flows that start while paused are
///   left out, which is what pausing has always meant in the list. The engine
///   keeps capturing either way — the MCP server still sees everything.
#[derive(Default)]
pub struct UiStream {
    state: Mutex<StreamState>,
    /// Set once the flush thread is running; a reload rebinds, it does not respawn.
    flusher: AtomicBool,
    /// Wakes the flush thread when something is queued. It sleeps otherwise:
    /// a thread ticking ten times a second with nothing to send kept the
    /// process from ever looking idle to the OS (see `efficiency`).
    wake: std::sync::Condvar,
    /// Efficiency mode, told about every flow so traffic ends it at once.
    pub efficiency: Arc<crate::efficiency::Efficiency>,
    /// Every captured frame with its payload. The UI is sent previews and
    /// fetches the rest from here (`ws_frames`, `ws_frame`).
    pub frames: nova_core::wsstore::WsFrameStore,
}

#[derive(Default)]
struct StreamState {
    channel: Option<Channel>,
    /// Queued snapshots, in the order their flows were first queued.
    flows: Vec<Flow>,
    /// Flow id → its slot in `flows`, so a newer snapshot replaces the queued one.
    slot: HashMap<String, usize>,
    ws: VecDeque<WsMessage>,
    /// Payload bytes of the frames in `ws`.
    ws_bytes: usize,
    /// Frames dropped from `ws` since the last flush, per flow id.
    ws_dropped: HashMap<String, u64>,
    /// Highest `seq` emitted so far: where "already existed" ends on a pause.
    last_seq: u64,
    paused: Option<Paused>,
    /// What went out since the last perf line.
    sent: Sent,
}

/// Counters for the periodic perf line: what the stream cost the webview.
#[derive(Default)]
struct Sent {
    messages: u64,
    flows: u64,
    frames: u64,
    /// Frames dropped because the queue was over `MAX_QUEUED_WS_BYTES`.
    frames_dropped: u64,
    bytes: u64,
    /// Largest number of flows queued at one flush: how far behind a tick ran.
    peak_flows: usize,
}

#[derive(Default)]
struct Paused {
    /// Flows with a `seq` up to this one existed when the UI paused.
    through_seq: u64,
    /// Those of them that changed since, in first-change order.
    changed: Vec<String>,
    seen: HashSet<String>,
}

impl StreamState {
    /// Queue a frame, dropping the oldest once the queue is over its budget.
    /// The newest frame always stays, whatever its size.
    fn queue_frame(&mut self, msg: WsMessage) {
        self.ws_bytes += frame_bytes(&msg);
        self.ws.push_back(msg);
        while self.ws_bytes > MAX_QUEUED_WS_BYTES && self.ws.len() > 1 {
            let old = self.ws.pop_front().expect("more than one frame queued");
            self.ws_bytes -= frame_bytes(&old);
            *self.ws_dropped.entry(old.flow_id).or_default() += 1;
            self.sent.frames_dropped += 1;
        }
    }

    /// Take frames from the front of the queue until `budget` bytes of payload
    /// are taken. At least one frame is taken, so a frame larger than the budget
    /// still goes out.
    fn take_frames(&mut self, budget: usize) -> Vec<WsMessage> {
        let mut out = Vec::new();
        let mut taken = 0;
        while let Some(next) = self.ws.front() {
            let size = frame_bytes(next);
            if !out.is_empty() && taken + size > budget {
                break;
            }
            taken += size;
            out.push(self.ws.pop_front().expect("front exists"));
        }
        self.ws_bytes -= taken;
        out
    }

    /// Something is waiting to go to the UI.
    fn has_pending(&self) -> bool {
        !self.flows.is_empty() || !self.ws.is_empty() || !self.ws_dropped.is_empty()
    }

    fn queue(&mut self, flow: Flow) {
        match self.slot.get(&flow.id) {
            Some(&i) => self.flows[i] = flow,
            None => {
                self.slot.insert(flow.id.clone(), self.flows.len());
                self.flows.push(flow);
            }
        }
    }
}

/// Payload bytes a frame carries to the webview.
fn frame_bytes(msg: &WsMessage) -> usize {
    msg.text.as_ref().map_or(0, String::len) + msg.base64.as_ref().map_or(0, String::len)
}

/// A snapshot without its body bytes; size, media type and the truncated and
/// spilled flags stay so the UI knows what there is to fetch.
fn without_bytes(mut flow: Flow) -> Flow {
    for body in [&mut flow.request_body, &mut flow.response_body].into_iter().flatten() {
        body.text = None;
        body.base64 = None;
    }
    flow
}

impl UiStream {
    /// Bind the UI's channel (again, after a reload) and start the flush loop.
    pub fn set_channel(self: &Arc<Self>, channel: Channel, store: Arc<FlowStore>) {
        self.bind(channel);
        if !self.flusher.swap(true, Ordering::SeqCst) {
            let me = Arc::clone(self);
            std::thread::Builder::new()
                .name("ui-stream".into())
                .spawn(move || {
                    let mut last_report = Instant::now();
                    loop {
                        // Sleep until something is queued, or the perf line is due.
                        let pending = {
                            let st = me.state.lock().unwrap();
                            let until_report = PERF_EVERY.saturating_sub(last_report.elapsed());
                            let (st, _) = me.wake.wait_timeout_while(st, until_report, |s| !s.has_pending()).unwrap();
                            st.has_pending()
                        };
                        if pending {
                            // Coalesce: whatever arrives within the tick goes out with it.
                            std::thread::sleep(FLUSH_EVERY);
                            me.flush();
                        }
                        if last_report.elapsed() >= PERF_EVERY {
                            last_report = Instant::now();
                            me.report(&store);
                        }
                    }
                })
                .expect("spawn ui-stream thread");
        }
    }

    fn bind(&self, channel: Channel) {
        let mut st = self.state.lock().unwrap();
        st.channel = Some(channel);
        // A reload starts from an empty list: whatever was paused for the
        // previous page has nobody to resume it.
        st.paused = None;
    }

    /// Stop sending flow snapshots, noting which existing flows change meanwhile.
    pub fn pause(&self) {
        let mut st = self.state.lock().unwrap();
        if st.paused.is_none() {
            let through_seq = st.last_seq;
            st.paused = Some(Paused { through_seq, ..Paused::default() });
        }
    }

    /// Resume, queueing the current state of every flow that changed while paused
    /// and is still retained.
    pub fn resume(&self, store: &FlowStore) {
        let mut st = self.state.lock().unwrap();
        let Some(paused) = st.paused.take() else { return };
        for id in paused.changed {
            if let Some(flow) = store.get(&id) {
                st.queue(without_bytes(flow));
            }
        }
        drop(st);
        self.wake.notify_one();
    }

    /// Drop queued snapshots: the capture they belong to was just cleared, and
    /// sending them would bring cleared flows back as new ones.
    pub fn discard_flows(&self) {
        let mut st = self.state.lock().unwrap();
        st.flows.clear();
        st.slot.clear();
        if let Some(p) = st.paused.as_mut() {
            p.changed.clear();
            p.seen.clear();
        }
    }

    fn flush(&self) {
        let (mut flows, mut ws, mut ws_dropped, channel) = {
            let mut st = self.state.lock().unwrap();
            if st.flows.is_empty() && st.ws.is_empty() && st.ws_dropped.is_empty() {
                return;
            }
            let Some(channel) = st.channel.clone() else { return };
            st.slot.clear();
            st.sent.peak_flows = st.sent.peak_flows.max(st.flows.len());
            let ws = st.take_frames(MAX_WS_BYTES_PER_TICK);
            (std::mem::take(&mut st.flows), ws, std::mem::take(&mut st.ws_dropped), channel)
        };
        loop {
            let rest = flows.split_off(flows.len().min(MAX_FLOWS_PER_MESSAGE));
            let last = rest.is_empty();
            let batch = StreamBatch {
                flows,
                ws: if last { std::mem::take(&mut ws) } else { Vec::new() },
                ws_dropped: if last { std::mem::take(&mut ws_dropped) } else { HashMap::new() },
            };
            // Serialized here rather than by the channel so the size can be counted.
            if let Ok(json) = serde_json::to_string(&batch) {
                let mut st = self.state.lock().unwrap();
                st.sent.messages += 1;
                st.sent.flows += batch.flows.len() as u64;
                st.sent.frames += batch.ws.len() as u64;
                st.sent.bytes += json.len() as u64;
                drop(st);
                let _ = channel.send(InvokeResponseBody::Json(json));
            }
            if last {
                break;
            }
            flows = rest;
        }
    }
}

impl UiStream {
    /// One line of what the stream and the store hold, every `PERF_EVERY`: the
    /// numbers to read when the app is said to slow down over a long capture.
    fn report(&self, store: &FlowStore) {
        let (sent, paused, queued, ws_queued_kb) = {
            let mut st = self.state.lock().unwrap();
            let ws_queued_kb = st.ws_bytes / 1024;
            (std::mem::take(&mut st.sent), st.paused.is_some(), st.flows.len(), ws_queued_kb)
        };
        tracing::info!(
            target: "novaproxy_perf",
            retained = store.retained(),
            captured = store.total_captured(),
            body_disk_mb = store.bodies().used_bytes() / (1024 * 1024),
            preview_kb = store.preview_bytes().0 / 1024,
            preview_raw_kb = store.preview_bytes().1 / 1024,
            messages = sent.messages,
            flows_sent = sent.flows,
            frames_sent = sent.frames,
            frames_dropped = sent.frames_dropped,
            ws_queued_kb,
            sent_kb = sent.bytes / 1024,
            peak_flows = sent.peak_flows,
            queued,
            paused,
            fds_open = nova_core::fdlimit::open_count(),
            "stream"
        );
    }
}

impl FlowSink for UiStream {
    fn emit(&self, flow: Flow) {
        self.efficiency.note_traffic();
        let mut st = self.state.lock().unwrap();
        // Nothing listening yet: nothing to queue for.
        if st.channel.is_none() {
            return;
        }
        st.last_seq = st.last_seq.max(flow.seq);
        if let Some(p) = st.paused.as_mut() {
            if flow.seq <= p.through_seq && p.seen.insert(flow.id.clone()) {
                p.changed.push(flow.id);
            }
            return;
        }
        st.queue(without_bytes(flow));
        drop(st);
        self.wake.notify_one();
    }
}

impl WsSink for UiStream {
    /// Keep the frame, and send the UI its preview — unless the UI is paused:
    /// the frame is still held here, and the panel backfills from the store
    /// when the socket is opened.
    fn emit(&self, msg: WsMessage) {
        let preview = nova_core::wsstore::preview(&msg);
        self.frames.push(msg);
        let mut st = self.state.lock().unwrap();
        if st.channel.is_some() && st.paused.is_none() {
            st.queue_frame(preview);
            drop(st);
            self.wake.notify_one();
        }
    }
}

/// Forwards paused-request notifications onto the frontend breakpoint channel.
#[derive(Default)]
pub struct BreakpointChannelSink {
    channel: Mutex<Option<Channel<Interception>>>,
}

impl BreakpointChannelSink {
    pub fn set_channel(&self, channel: Channel<Interception>) {
        *self.channel.lock().unwrap() = Some(channel);
    }
}

impl BreakpointSink for BreakpointChannelSink {
    fn paused(&self, interception: Interception) {
        if let Some(channel) = self.channel.lock().unwrap().as_ref() {
            let _ = channel.send(interception);
        }
    }
}

pub struct AppState {
    pub data_dir: PathBuf,
    pub ca: Mutex<Option<CaMaterial>>,
    pub engine: Mutex<Option<EngineHandle>>,
    /// Flow snapshots and WebSocket frames, batched toward the UI.
    pub stream: Arc<UiStream>,
    /// Shared with the engine so rule edits apply live, without a restart.
    pub rules: Arc<RwLock<Vec<Rule>>>,
    /// Whether we currently own the OS system-proxy setting.
    pub system_proxy: Mutex<bool>,
    /// Held for the whole of a system-proxy change. Two toggles at once (a
    /// double click, launch auto-enable racing the switch) used to snapshot and
    /// apply in parallel; and a quit that lands mid-toggle waits on this before
    /// restoring, so it never restores under a half-applied enable.
    pub sysproxy_lock: tokio::sync::Mutex<()>,
    /// Breakpoint engine + its channel sink (kept so we can bind a channel).
    pub bp_sink: Arc<BreakpointChannelSink>,
    pub breakpoints: Arc<Breakpoints>,
    /// JavaScript scripting sandbox.
    pub scripts: Arc<ScriptEngine>,
    /// Simulated network conditions (latency / throttle).
    pub net: Arc<RwLock<NetworkConditions>>,
    /// Per-host SSL-proxying scope (decrypt vs tunnel).
    pub tls_scope: Arc<RwLock<TlsScope>>,
    /// Failed client handshakes and the hosts learned as passthrough from
    /// them. In memory only (see `nova_core::passthrough`).
    pub tls_failures: Arc<nova_core::passthrough::TlsFailures>,
    /// Upstream proxy and bypass list, persisted in `routing.json`.
    pub routing: Arc<RwLock<nova_proto::Routing>>,
    /// LAN mode's device list. In memory only, and LAN mode starts off at each
    /// launch (see `nova_core::lan`).
    pub lan: Arc<nova_core::lan::LanAccess>,
    /// Android devices whose proxy setting NovaProxy changed, saved so that
    /// quitting, or the launch after a crash, can put them back (see `devices`).
    pub android: Arc<crate::devices::AndroidRoutes>,
    /// Body storage. Owned here rather than by the engine so spilled bodies stay
    /// readable across proxy stop/start within a session.
    pub bodies: Arc<BodyStore>,
    /// Captured flows, likewise owned here: the UI, the commands and the MCP
    /// server all read this one store, and it survives proxy stop/start.
    pub flows: Arc<FlowStore>,
    /// Real DNS/connect/TLS measurements published by the instrumented connector.
    pub connects: Arc<ConnectLog>,
    /// The running MCP endpoint, when enabled.
    pub mcp: Mutex<Option<McpHandle>>,
    /// Port of that endpoint (0 = not running), shared with the engine so traffic
    /// to it can be marked internal.
    pub mcp_port: Arc<AtomicU16>,
    /// A snapshot from a previous session is waiting to be restored, and doing it
    /// needs a privilege we cannot get without asking. Surfaced in `ProxyStatus`
    /// so the UI can offer the restore rather than the app raising a password
    /// dialog by itself during launch.
    pub pending_restore: AtomicBool,
    /// App name → icon `data:` URL, or `None` when that app has no bundle to
    /// read one from. Cached both ways: extracting an icon shells out to `sips`,
    /// and a row that mentions a CLI tool must not pay for that on every repaint.
    pub app_icons: Mutex<HashMap<String, Option<String>>>,
    /// The last insight report and the store generation it was computed
    /// from. The UI asks every few seconds and MCP on
    /// demand; between changes to the store, both get this copy.
    insights: Mutex<Option<(u64, InsightReport)>>,
    /// Strip HTTP/3 advertisements so apps stay on TCP (see
    /// `nova_core::EngineHooks::keep_on_tcp`). The UI sets it from its prefs.
    pub keep_on_tcp: Arc<AtomicBool>,
    /// How often each rule acted since the last reset (in memory only).
    pub hits: Arc<nova_core::rules::RuleHits>,
    /// Fault rule settings: the hosts Fault rules may act on. Changed only
    /// from the UI, never over MCP, so an agent cannot widen it.
    pub fault: Arc<RwLock<nova_proto::FaultSettings>>,
    /// Whether the MCP endpoint hides credentials (auth headers, cookies, secret
    /// query parameters and body fields) in what it returns. On by default.
    pub mcp_redact: AtomicBool,
    /// The bearer token MCP clients must send, read from (or first written to)
    /// `mcp-token` in the data directory. Cached after the first read.
    mcp_token: Mutex<Option<String>>,
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> Self {
        let bp_sink = Arc::new(BreakpointChannelSink::default());
        let breakpoints = Arc::new(Breakpoints::new(bp_sink.clone()));
        let bodies = Arc::new(BodyStore::new(
            data_dir.join("bodies"),
            nova_core::DEFAULT_BODY_CAP,
            nova_core::bodystore::DEFAULT_PER_BODY_CAP,
            nova_core::bodystore::DEFAULT_DISK_BUDGET,
        ));
        let flows = Arc::new(FlowStore::new(bodies.clone(), nova_core::DEFAULT_MAX_FLOWS));
        let android = Arc::new(crate::devices::AndroidRoutes::new(&data_dir));
        Self {
            data_dir,
            ca: Mutex::new(None),
            engine: Mutex::new(None),
            stream: Arc::new(UiStream::default()),
            rules: Arc::new(RwLock::new(Vec::new())),
            system_proxy: Mutex::new(false),
            sysproxy_lock: tokio::sync::Mutex::new(()),
            bp_sink,
            breakpoints,
            scripts: ScriptEngine::new(),
            net: Arc::new(RwLock::new(NetworkConditions::default())),
            tls_scope: Arc::new(RwLock::new(TlsScope::default())),
            tls_failures: Arc::new(nova_core::passthrough::TlsFailures::new()),
            routing: Arc::new(RwLock::new(nova_proto::Routing::default())),
            lan: Arc::new(nova_core::lan::LanAccess::new()),
            android,
            bodies,
            flows,
            connects: Arc::new(ConnectLog::default()),
            mcp: Mutex::new(None),
            mcp_port: Arc::new(AtomicU16::new(0)),
            pending_restore: AtomicBool::new(false),
            app_icons: Mutex::new(HashMap::new()),
            insights: Mutex::new(None),
            mcp_redact: AtomicBool::new(true),
            keep_on_tcp: Arc::new(AtomicBool::new(true)),
            hits: Arc::new(nova_core::rules::RuleHits::default()),
            fault: Arc::new(RwLock::new(nova_proto::FaultSettings::default())),
            mcp_token: Mutex::new(None),
        }
    }

    /// The MCP access token. Created on first use: 256 random bits, hex, in a
    /// file only this user can read — the same protection the CA key gets.
    pub fn mcp_token(&self) -> Result<String, String> {
        let mut cached = self.mcp_token.lock().unwrap();
        if let Some(t) = cached.as_ref() {
            return Ok(t.clone());
        }
        let path = self.mcp_token_path();
        let token = match std::fs::read_to_string(&path) {
            Ok(t) if t.trim().len() >= 32 => t.trim().to_string(),
            _ => {
                let token = new_token();
                write_private(&path, &token).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                token
            }
        };
        *cached = Some(token.clone());
        Ok(token)
    }

    /// Replace the MCP token; clients configured with the old one stop working.
    pub fn rotate_mcp_token(&self) -> Result<String, String> {
        let token = new_token();
        let path = self.mcp_token_path();
        write_private(&path, &token).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        *self.mcp_token.lock().unwrap() = Some(token.clone());
        Ok(token)
    }

    pub fn mcp_token_path(&self) -> PathBuf {
        self.data_dir.join("mcp-token")
    }

    /// Insights over every retained flow, recomputed only when the store
    /// changed since the last call.
    pub fn insights(&self) -> InsightReport {
        let key = self.flows.generation();
        let mut cache = self.insights.lock().unwrap();
        if let Some((k, report)) = cache.as_ref() {
            if *k == key {
                return report.clone();
            }
        }
        let mut report = nova_core::insights::analyze(&self.flows.shells());
        report.generation = key as f64;
        *cache = Some((key, report.clone()));
        report
    }

    /// The engine hooks assembled from this app state.
    pub fn hooks(&self) -> nova_core::EngineHooks {
        nova_core::EngineHooks {
            rules: self.rules.clone(),
            breakpoints: self.breakpoints.clone(),
            scripts: self.scripts.clone(),
            net: self.net.clone(),
            tls_scope: self.tls_scope.clone(),
            bodies: self.bodies.clone(),
            flows: self.flows.clone(),
            connects: self.connects.clone(),
            internal_port: self.mcp_port.clone(),
            keep_on_tcp: self.keep_on_tcp.clone(),
            tls_failures: self.tls_failures.clone(),
            routing: self.routing.clone(),
            lan: self.lan.clone(),
            adb: self.android.engine.clone(),
            hits: self.hits.clone(),
            fault: self.fault.clone(),
        }
    }

    /// Persist the rule set to the app data dir.
    pub fn persist_rules(&self, rules: &[Rule]) -> Result<(), String> {
        let json = serde_json::to_string_pretty(rules).map_err(|e| e.to_string())?;
        std::fs::write(self.rules_path(), json).map_err(|e| e.to_string())
    }

    pub fn script_path(&self) -> PathBuf {
        self.data_dir.join("script.js")
    }

    pub fn net_path(&self) -> PathBuf {
        self.data_dir.join("network.json")
    }

    pub fn tls_scope_path(&self) -> PathBuf {
        self.data_dir.join("tls_scope.json")
    }

    /// Holds the upstream proxy's password, so written with `write_private`.
    pub fn routing_path(&self) -> PathBuf {
        self.data_dir.join("routing.json")
    }

    pub fn fault_path(&self) -> PathBuf {
        self.data_dir.join("fault.json")
    }

    pub fn rules_path(&self) -> PathBuf {
        self.data_dir.join("rules.json")
    }

    pub fn sysproxy_backup_path(&self) -> PathBuf {
        self.data_dir.join(SYSPROXY_BACKUP_FILE)
    }

    pub fn mcp_path(&self) -> PathBuf {
        self.data_dir.join("mcp.json")
    }
}

/// 256 random bits as hex, from two v4 UUIDs' worth of OS randomness each.
fn new_token() -> String {
    let mut bytes = Vec::with_capacity(32);
    while bytes.len() < 32 {
        bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Write `contents` to a file readable by this user only. On Windows the data
/// directory under the profile already carries a per-user ACL.
pub(crate) fn write_private(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        f.write_all(contents.as_bytes())?;
        // `mode` only applies on create; tighten a file that already existed.
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use nova_core::bodystore::BodyStore;
    use nova_proto::{BodyPreview, FlowState, WsDirection, WsOpcode};

    fn flow(id: &str, seq: u64) -> Flow {
        nova_core::flow::new_flow(
            id.into(),
            seq,
            "GET".into(),
            "https".into(),
            "api.example.com".into(),
            "/v1".into(),
            "https://api.example.com/v1".into(),
            "127.0.0.1:1".into(),
            "HTTP/1.1".into(),
            vec![],
        )
    }

    fn with_body(mut f: Flow) -> Flow {
        f.response_body = Some(BodyPreview {
            size: 5,
            truncated: false,
            media_type: Some("application/json".into()),
            decoded_from: None,
            text: Some("{\"a\"}".into()),
            base64: Some("eyJhIn0=".into()),
            spilled: false,
        });
        f
    }

    fn frame(flow_id: &str) -> WsMessage {
        WsMessage {
            flow_id: flow_id.into(),
            seq: 0,
            direction: WsDirection::Received,
            opcode: WsOpcode::Text,
            size: 2,
            truncated: false,
            text: Some("hi".into()),
            base64: None,
            at: 0.0,
        }
    }

    /// A text frame of `len` bytes, numbered so tests can tell which survived.
    fn sized_frame(flow_id: &str, seq: u64, len: usize) -> WsMessage {
        WsMessage { seq, size: len as u64, text: Some("x".repeat(len)), ..frame(flow_id) }
    }

    fn seqs(msg: &serde_json::Value) -> Vec<u64> {
        msg["ws"].as_array().unwrap().iter().map(|m| m["seq"].as_u64().unwrap()).collect()
    }

    /// A stream bound to a channel that records every message it is sent.
    fn bound() -> (UiStream, Arc<Mutex<Vec<serde_json::Value>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = sent.clone();
        let stream = UiStream::default();
        stream.bind(Channel::new(move |body| {
            if let InvokeResponseBody::Json(json) = body {
                sink.lock().unwrap().push(serde_json::from_str(&json).unwrap());
            }
            Ok(())
        }));
        (stream, sent)
    }

    fn ids(msg: &serde_json::Value) -> Vec<String> {
        msg["flows"].as_array().unwrap().iter().map(|f| f["id"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn nothing_is_queued_before_the_ui_subscribes() {
        let stream = UiStream::default();
        FlowSink::emit(&stream, flow("a", 1));
        WsSink::emit(&stream, frame("a"));
        let st = stream.state.lock().unwrap();
        assert!(st.flows.is_empty() && st.ws.is_empty());
    }

    #[test]
    fn snapshots_go_out_without_body_bytes_but_with_their_metadata() {
        let (stream, sent) = bound();
        FlowSink::emit(&stream, with_body(flow("a", 1)));
        stream.flush();
        let sent = sent.lock().unwrap();
        let body = &sent[0]["flows"][0]["response_body"];
        assert!(body["text"].is_null() && body["base64"].is_null());
        assert_eq!(body["size"], 5);
        assert_eq!(body["media_type"], "application/json");
    }

    #[test]
    fn a_flow_goes_out_once_per_tick_as_it_last_was_in_first_seen_order() {
        let (stream, sent) = bound();
        FlowSink::emit(&stream, flow("a", 1));
        FlowSink::emit(&stream, flow("b", 2));
        let mut done = flow("a", 1);
        done.state = FlowState::Completed;
        FlowSink::emit(&stream, done);
        stream.flush();
        stream.flush(); // an empty tick sends nothing
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(ids(&sent[0]), ["a", "b"]);
        assert_eq!(sent[0]["flows"][0]["state"], "Completed");
    }

    #[test]
    fn a_backlog_is_split_and_frames_ride_with_the_last_part() {
        let (stream, sent) = bound();
        for i in 0..(MAX_FLOWS_PER_MESSAGE as u64 + 3) {
            FlowSink::emit(&stream, flow(&format!("f{i}"), i + 1));
        }
        WsSink::emit(&stream, frame("f0"));
        stream.flush();
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(ids(&sent[0]).len(), MAX_FLOWS_PER_MESSAGE);
        assert!(sent[0]["ws"].as_array().unwrap().is_empty());
        assert_eq!(ids(&sent[1]).len(), 3);
        assert_eq!(sent[1]["ws"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn resume_sends_what_changed_on_existing_flows_and_skips_ones_born_while_paused() {
        let store = FlowStore::new(Arc::new(BodyStore::memory_only(1024)), 100);
        let (stream, sent) = bound();
        for (id, seq) in [("old", 1), ("idle", 2)] {
            store.insert(flow(id, seq));
            FlowSink::emit(&stream, flow(id, seq));
        }
        stream.flush();

        stream.pause();
        let done = store.update("old", |f| f.state = FlowState::Completed).unwrap();
        FlowSink::emit(&stream, done);
        store.insert(flow("new", 3));
        FlowSink::emit(&stream, flow("new", 3));
        stream.flush();
        assert_eq!(sent.lock().unwrap().len(), 1, "nothing goes out while paused");

        stream.resume(&store);
        stream.flush();
        let sent = sent.lock().unwrap();
        assert_eq!(ids(&sent[1]), ["old"]);
        assert_eq!(sent[1]["flows"][0]["state"], "Completed");
    }

    #[test]
    fn frames_wait_in_the_engine_while_paused() {
        let (stream, sent) = bound();
        stream.pause();
        WsSink::emit(&stream, frame("a"));
        stream.flush();
        assert!(sent.lock().unwrap().is_empty(), "nothing goes out while paused");
        assert_eq!(stream.frames.previews("a").0.len(), 1, "but the frame is kept");
    }

    #[test]
    fn the_ui_gets_a_preview_and_the_store_keeps_the_payload() {
        let (stream, sent) = bound();
        let long = sized_frame("a", 0, nova_core::wsstore::PREVIEW_CHARS * 10);
        WsSink::emit(&stream, long);
        stream.flush();
        let sent = sent.lock().unwrap();
        let shown = &sent[0]["ws"][0];
        assert_eq!(shown["text"].as_str().map(str::len), Some(nova_core::wsstore::PREVIEW_CHARS));
        assert_eq!(shown["truncated"], true);
        let full = stream.frames.frame("a", 0).unwrap();
        assert_eq!(full.text.map(|t| t.len()), Some(nova_core::wsstore::PREVIEW_CHARS * 10));
    }

    /// Queue a frame as is, past the preview cut: the queue's own limits are
    /// what these tests are about.
    fn queue_raw(stream: &UiStream, m: WsMessage) {
        stream.state.lock().unwrap().queue_frame(m);
    }

    #[test]
    fn a_tick_sends_at_most_its_frame_budget_and_the_rest_follows_in_order() {
        let (stream, sent) = bound();
        let size = MAX_WS_BYTES_PER_TICK / 2;
        for seq in 0..5 {
            queue_raw(&stream, sized_frame("a", seq, size));
        }
        stream.flush();
        stream.flush();
        stream.flush();
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(seqs(&sent[0]), [0, 1]);
        assert_eq!(seqs(&sent[1]), [2, 3]);
        assert_eq!(seqs(&sent[2]), [4]);
        assert_eq!(stream.state.lock().unwrap().ws_bytes, 0);
    }

    #[test]
    fn a_frame_larger_than_the_tick_budget_still_goes_out() {
        let (stream, sent) = bound();
        queue_raw(&stream, sized_frame("a", 0, MAX_WS_BYTES_PER_TICK + 1));
        stream.flush();
        assert_eq!(seqs(&sent.lock().unwrap()[0]), [0]);
    }

    #[test]
    fn past_its_byte_budget_the_queue_drops_the_oldest_frames_and_says_so() {
        let (stream, sent) = bound();
        let size = MAX_QUEUED_WS_BYTES / 4;
        queue_raw(&stream, sized_frame("a", 0, size));
        queue_raw(&stream, sized_frame("b", 0, size));
        for seq in 1..5 {
            queue_raw(&stream, sized_frame("a", seq, size));
        }
        {
            let st = stream.state.lock().unwrap();
            assert!(st.ws_bytes <= MAX_QUEUED_WS_BYTES);
            assert_eq!(st.ws.len(), 4);
            assert_eq!(st.sent.frames_dropped, 2);
        }
        stream.flush();
        let sent = sent.lock().unwrap();
        // a/0 and b/0 went; each frame is past the tick budget, so one per tick.
        assert_eq!(seqs(&sent[0]), [1]);
        assert_eq!(sent[0]["ws_dropped"]["a"], 1);
        assert_eq!(sent[0]["ws_dropped"]["b"], 1);
    }

    #[test]
    fn a_batch_names_no_drops_when_there_were_none() {
        let (stream, sent) = bound();
        WsSink::emit(&stream, frame("a"));
        stream.flush();
        assert!(sent.lock().unwrap()[0].get("ws_dropped").is_none());
    }

    #[test]
    fn clearing_drops_queued_snapshots() {
        let (stream, sent) = bound();
        FlowSink::emit(&stream, flow("a", 1));
        stream.discard_flows();
        stream.flush();
        assert!(sent.lock().unwrap().is_empty());
    }
}
