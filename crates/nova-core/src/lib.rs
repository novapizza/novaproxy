//! NovaProxy engine: a hudsucker-based intercepting proxy that streams captured
//! [`Flow`](nova_proto::Flow)s to a [`FlowSink`]. Kept free of any Tauri
//! dependency so it can be tested and reused in isolation.

pub mod bodystore;
pub mod breakpoint;
pub mod ca;
pub mod fault;
pub mod fdlimit;
pub mod flow;
pub mod flowstore;
pub mod insights;
pub mod intercept;
pub mod lan;
pub mod mcp;
pub mod passthrough;
pub mod procinfo;
pub mod redact;
pub mod rules;
pub mod scripting;
pub mod setup;
pub mod source;
pub mod timing;
pub mod tlsscope;
pub mod trust;
pub mod upstream;
pub mod wsstore;

// OS plumbing lives in its own crate so the privileged helper — which runs as
// root — links none of the engine. Re-exported so callers still say
// `nova_core::sysproxy::…`.
pub use nova_os::{appicon, helper, oscmd, sysproxy, windows};

use std::net::SocketAddr;
use std::sync::atomic::AtomicU16;
use std::sync::{Arc, RwLock};

use anyhow::Result;
use hudsucker::hyper_util::client::legacy::Client;
use hudsucker::hyper_util::rt::{TokioExecutor, TokioTimer};
use hudsucker::hyper_util::server::conn::auto::Builder as ServerBuilder;
use hudsucker::rustls::crypto::aws_lc_rs;
use hudsucker::Proxy;
use nova_proto::{FaultSettings, NetworkConditions, Routing, Rule, TlsScope};

use crate::rules::RuleHits;
use tokio::sync::oneshot;

pub use flow::{FlowSink, NoopWsSink, Shared, WsSink};

use crate::bodystore::BodyStore;
use crate::breakpoint::Breakpoints;
use crate::ca::CaMaterial;
use crate::flowstore::FlowStore;
use crate::intercept::{NovaHandler, NovaWsHandler};
use crate::passthrough::TlsFailures;
use crate::scripting::ScriptEngine;
use crate::timing::ConnectLog;

/// The live, app-shared hook state threaded into the engine: traffic rules,
/// breakpoints, and the scripting sandbox. Held in `Arc`s so edits from the UI
/// take effect without restarting the proxy.
#[derive(Clone)]
pub struct EngineHooks {
    pub rules: Arc<RwLock<Vec<Rule>>>,
    pub breakpoints: Arc<Breakpoints>,
    pub scripts: Arc<ScriptEngine>,
    pub net: Arc<RwLock<NetworkConditions>>,
    pub tls_scope: Arc<RwLock<TlsScope>>,
    /// Body storage (inline preview cap + spill-to-disk). Owned by the app, not
    /// the engine, so stored bodies stay readable after the proxy is stopped.
    pub bodies: Arc<BodyStore>,
    /// Retained flows. Also owned by the app so the UI, the Tauri commands and
    /// the MCP server all read one truth, across proxy stop/start.
    pub flows: Arc<FlowStore>,
    /// Where the instrumented connector publishes real DNS/connect/TLS timings.
    pub connects: Arc<ConnectLog>,
    /// Port of NovaProxy's own MCP endpoint (0 when it is not running). Flows to
    /// it are marked internal so an agent inspecting traffic does not mostly see
    /// its own tool calls.
    pub internal_port: Arc<AtomicU16>,
    /// Keep apps on TCP: take HTTP/3 (`h3`, `h3-29`, `quic`) entries out of
    /// `Alt-Svc` response headers. QUIC runs over UDP, which an HTTP proxy
    /// never sees: browsers do not use it through a proxy, but an app that
    /// learns a host speaks HTTP/3 can connect to it directly later and drop
    /// out of the capture. On by default.
    pub keep_on_tcp: Arc<std::sync::atomic::AtomicBool>,
    /// Failed client handshakes and the hosts learned as passthrough from
    /// them (see `passthrough`). Owned by the app so the list outlives a
    /// proxy restart and the UI can read and clear it.
    pub tls_failures: Arc<TlsFailures>,
    /// Upstream proxy and bypass list, read on every new connection.
    pub routing: Arc<RwLock<Routing>>,
    /// LAN mode's device list. Owned by the app so allowing a device does not
    /// need the proxy restarted, and the list survives the restart that moves
    /// the listener onto the network.
    pub lan: Arc<lan::LanAccess>,
    /// Android devices routed over `adb`, so their requests are named after
    /// the device rather than the `adb` server (see `source`). Owned by the app.
    pub adb: Arc<source::AdbRoutes>,
    /// How often each rule acted (also what enforces a rule's `times`). Owned
    /// by the app so counts survive a proxy restart and the UI can reset them.
    pub hits: Arc<RuleHits>,
    /// Settings for Fault rules, chiefly the hosts they may act on.
    pub fault: Arc<RwLock<FaultSettings>>,
}

impl EngineHooks {
    /// Hooks with everything defaulted and no persistence — for tests, examples
    /// and any embedder that only wants capture.
    pub fn in_memory(breakpoints: Arc<Breakpoints>) -> Self {
        let bodies = Arc::new(BodyStore::memory_only(bodystore::DEFAULT_INLINE_CAP));
        Self {
            rules: Arc::new(RwLock::new(Vec::new())),
            breakpoints,
            scripts: ScriptEngine::new(),
            net: Arc::new(RwLock::new(NetworkConditions::default())),
            tls_scope: Arc::new(RwLock::new(TlsScope::default())),
            flows: Arc::new(FlowStore::new(bodies.clone(), DEFAULT_MAX_FLOWS)),
            bodies,
            connects: Arc::new(ConnectLog::default()),
            internal_port: Arc::new(AtomicU16::new(0)),
            keep_on_tcp: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            tls_failures: Arc::new(TlsFailures::new()),
            routing: Arc::new(RwLock::new(Routing::default())),
            lan: Arc::new(lan::LanAccess::new()),
            adb: Arc::new(source::AdbRoutes::new()),
            hits: Arc::new(RuleHits::default()),
            fault: Arc::new(RwLock::new(FaultSettings::default())),
        }
    }
}

/// Default cap on how many body bytes we retain *in memory* per message. Bodies
/// larger than this keep streaming to the client and are spilled to the on-disk
/// body store, so the Inspector can still show them in full on request.
pub const DEFAULT_BODY_CAP: usize = bodystore::DEFAULT_INLINE_CAP;

/// Bytes of each WebSocket frame kept. Frames have no spill file to fall back
/// on and every kept byte is streamed to the webview, so this matches the body
/// preview cap rather than the 512 KB previews used to have: at 512 KB a socket
/// sending ~100 KB frames filled the webview in minutes. `size` still reports
/// the real length and `truncated` says when the payload was cut.
pub const WS_FRAME_CAP: usize = 64 * 1024;

/// Default retention window: how many flows we keep before evicting the oldest
/// (together with their spilled bodies).
pub const DEFAULT_MAX_FLOWS: usize = 10_000;

pub struct EngineConfig {
    pub addr: SocketAddr,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self { addr: SocketAddr::from(([127, 0, 0, 1], 9090)) }
    }
}

/// A running engine. Dropping it (or calling [`EngineHandle::stop`]) triggers a
/// graceful shutdown of the proxy task.
pub struct EngineHandle {
    stop: Option<oneshot::Sender<()>>,
    pub addr: SocketAddr,
    shared: Arc<Shared>,
}

impl EngineHandle {
    pub fn stop(mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }

    pub fn flows_captured(&self) -> u64 {
        self.shared.flows.total_captured()
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }
}

/// How long a connection may sit idle, to the client or to an origin, before
/// the proxy closes it.
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Idle connections kept per origin for reuse; more are closed once released.
const MAX_IDLE_PER_HOST: usize = 4;

/// Start the proxy on `config.addr`, signing leaf certs with `ca` and streaming
/// flows to `sink`. Returns immediately; the proxy runs as a tokio task.
pub fn start(
    config: EngineConfig,
    ca: &CaMaterial,
    sink: Arc<dyn FlowSink>,
    ws_sink: Arc<dyn WsSink>,
    hooks: EngineHooks,
) -> Result<EngineHandle> {
    // rustls 0.23 wants a process-default provider; explicit providers are also
    // passed below, but installing one keeps any internal defaults happy.
    let _ = aws_lc_rs::default_provider().install_default();

    let authority = ca.authority()?;
    let connects = hooks.connects.clone();
    let routing = hooks.routing.clone();
    // Bound here rather than inside the proxy task, so a port that is taken
    // fails this call instead of only a log line while the app shows the
    // proxy as running.
    let listener = bind(config.addr)?;
    let addr = listener.local_addr()?;
    let shared = Arc::new(Shared::new(sink, ws_sink, hooks).with_setup(setup::SetupInfo::new(ca, addr.port())));
    let handler = NovaHandler::new(shared.clone());
    let ws_handler = NovaWsHandler::new(shared.clone());
    let (stop_tx, stop_rx) = oneshot::channel::<()>();

    // Our own connector chain instead of `with_rustls_connector`: it is the only
    // place DNS / TCP / TLS timings can be measured (see `timing`). The same TLS
    // config is handed to the WebSocket connector, which `with_rustls_connector`
    // would otherwise have configured for us.
    let tls_config = upstream::client_tls_config(ca)?;
    let connector = timing::instrumented_connector(tls_config.clone(), connects, routing);

    // Idle connections are closed on both sides rather than held until the
    // peer gives up: each one is a file descriptor, and with the system proxy
    // on every app on the machine keeps its own (see `fdlimit`). hudsucker's
    // defaults set no timer, so neither the upstream pool nor the client
    // keep-alive ever expires. The header-case settings repeat its defaults.
    let mut client = Client::builder(TokioExecutor::new());
    client
        .http1_title_case_headers(true)
        .http1_preserve_header_case(true)
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(IDLE_TIMEOUT)
        .pool_max_idle_per_host(MAX_IDLE_PER_HOST);
    let mut server = ServerBuilder::new(TokioExecutor::new());
    server
        .http1()
        .title_case_headers(true)
        .preserve_header_case(true)
        .timer(TokioTimer::new())
        // Also runs while a kept-alive connection waits for its next request,
        // which is what closes an idle one.
        .header_read_timeout(IDLE_TIMEOUT);

    let proxy = Proxy::builder()
        .with_listener(listener)
        .with_ca(authority)
        .with_http_connector(connector)
        .with_client(client)
        .with_server(server)
        .with_websocket_connector(hudsucker::tokio_tungstenite::Connector::Rustls(tls_config))
        .with_http_handler(handler)
        .with_websocket_handler(ws_handler)
        .with_graceful_shutdown(async move {
            let _ = stop_rx.await;
        })
        .build()?;

    tokio::spawn(async move {
        if let Err(e) = proxy.start().await {
            tracing::error!("proxy engine stopped with error: {e}");
        }
    });

    Ok(EngineHandle { stop: Some(stop_tx), addr, shared })
}

/// Bind the proxy's listening socket.
///
/// A stopped engine releases its port as soon as it stops accepting (see the
/// vendored hudsucker's notes), but that happens on another task. Moving the
/// listener (LAN mode on or off) stops the old engine and starts the new one
/// straight away, so a port still in use is retried briefly before giving up.
fn bind(addr: SocketAddr) -> Result<tokio::net::TcpListener> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match std::net::TcpListener::bind(addr) {
            Ok(listener) => {
                listener.set_nonblocking(true)?;
                return Ok(tokio::net::TcpListener::from_std(listener)?);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                anyhow::bail!("port {} is already in use by another program", addr.port())
            }
            Err(e) => return Err(e.into()),
        }
    }
}
