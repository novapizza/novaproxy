//! End-to-end tests, over real sockets, of the listener changes LAN mode
//! depends on and of the device setup page:
//!
//! * a port that is taken fails `start` instead of only a log line;
//! * a stopped engine frees its port at once, even with a connection still
//!   open, so the engine can be restarted on another address (LAN mode);
//! * the proxy answers the setup page itself, directly and as `nova.proxy`.

use std::sync::Arc;
use std::time::Duration;

use nova_core::{ca::CaMaterial, EngineConfig, EngineHooks};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct NoopFlowSink;
impl nova_core::FlowSink for NoopFlowSink {
    fn emit(&self, _flow: nova_proto::Flow) {}
}

fn hooks() -> EngineHooks {
    EngineHooks::in_memory(Arc::new(nova_core::breakpoint::Breakpoints::new(Arc::new(
        nova_core::breakpoint::NoopBreakpointSink,
    ))))
}

fn ca(tag: &str) -> CaMaterial {
    let dir = std::env::temp_dir().join(format!("novaproxy-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    CaMaterial::load_or_create(&dir).unwrap()
}

async fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port()
}

fn start(ca: &CaMaterial, port: u16) -> anyhow::Result<nova_core::EngineHandle> {
    nova_core::start(
        EngineConfig { addr: ([127, 0, 0, 1], port).into() },
        ca,
        Arc::new(NoopFlowSink),
        Arc::new(nova_core::NoopWsSink),
        hooks(),
    )
}

/// Send `request` and read the whole response (the request asks to close).
async fn exchange(port: u16, request: &str) -> Vec<u8> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await.unwrap().unwrap();
    out
}

fn split(response: &[u8]) -> (String, Vec<u8>) {
    let at = response.windows(4).position(|w| w == b"\r\n\r\n").expect("a header block");
    (String::from_utf8_lossy(&response[..at]).into_owned(), response[at + 4..].to_vec())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_taken_port_fails_start() {
    let ca = ca("taken");
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();
    let err = start(&ca, port).err().expect("the port is taken");
    assert!(err.to_string().contains("already in use"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_engine_frees_its_port_while_a_connection_is_open() {
    let ca = ca("rebind");
    let port = free_port().await;
    let first = start(&ca, port).unwrap();
    // A client halfway through sending its request: the old engine waits for
    // the rest (up to its idle timeout). Upstream hudsucker held the port all
    // that time.
    let mut open = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    open.write_all(b"GET http://example.com/ HTTP/1.1\r\nHost: exa").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    first.stop();
    let second = start(&ca, port).expect("the port is free again");
    let (head, _) = split(&exchange(port, "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").await);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    second.stop();
    drop(open);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_setup_page_is_served_directly_and_as_nova_proxy() {
    let ca = ca("setup");
    let port = free_port().await;
    let engine = start(&ca, port).unwrap();

    // Directly at the proxy's address: the page.
    let (head, body) = split(&exchange(port, "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").await);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(String::from_utf8_lossy(&body).contains("NovaProxy setup"));

    // Through the proxy as nova.proxy: the certificate, byte for byte.
    let (head, body) = split(
        &exchange(port, "GET http://nova.proxy/ca.crt HTTP/1.1\r\nHost: nova.proxy\r\nConnection: close\r\n\r\n").await,
    );
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.to_ascii_lowercase().contains("application/x-x509-ca-cert"), "{head}");
    assert_eq!(body, ca.cert_der().unwrap());

    engine.stop();
}
