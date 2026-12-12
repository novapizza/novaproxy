//! End-to-end tests, over real sockets, of the three ways NovaProxy decides
//! where a connection goes:
//!
//! * **automatic passthrough** — a client that rejects the minted certificate
//!   (pinning) gets that host tunneled from its next connection on, but only
//!   once it has shown it trusts NovaProxy's root at all;
//! * **the bypass list** — hosts that are neither decrypted nor recorded;
//! * **the upstream proxy** — HTTPS, tunnels and plain HTTP all go through it,
//!   with its credentials, while loopback goes direct.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nova_core::{ca::CaMaterial, EngineConfig, EngineHooks, FlowSink};
use nova_proto::{Flow, Routing, TlsFailureKind, UpstreamProxy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

#[derive(Clone, Default)]
struct VecSink(Arc<Mutex<Vec<Flow>>>);
impl FlowSink for VecSink {
    fn emit(&self, flow: Flow) {
        self.0.lock().unwrap().push(flow);
    }
}

impl VecSink {
    /// The latest snapshot of every flow, in first-seen order.
    fn flows(&self) -> Vec<Flow> {
        let all = self.0.lock().unwrap();
        let mut latest: Vec<Flow> = Vec::new();
        for f in all.iter() {
            match latest.iter_mut().find(|l| l.id == f.id) {
                Some(slot) => *slot = f.clone(),
                None => latest.push(f.clone()),
            }
        }
        latest
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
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

async fn start(ca: &CaMaterial, hooks: EngineHooks) -> (nova_core::EngineHandle, u16, VecSink) {
    // Bind to learn a free port, then hand it to the engine.
    let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let sink = VecSink::default();
    let handle = nova_core::start(
        EngineConfig { addr: ([127, 0, 0, 1], port).into() },
        ca,
        Arc::new(sink.clone()),
        Arc::new(nova_core::NoopWsSink),
        hooks,
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    (handle, port, sink)
}

/// An HTTPS origin with a self-signed certificate for `localhost`. Answers
/// every request with `200 ok`. Returns its port and its certificate, which a
/// "pinning" client trusts exclusively.
async fn spawn_tls_origin() -> (u16, CertificateDer<'static>) {
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert = key.cert.der().clone();
    let pkcs8 = PrivateKeyDer::Pkcs8(key.signing_key.serialize_der().into());
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], pkcs8)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else { return };
                let _ = read_head(&mut tls).await;
                let _ = tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                let _ = tls.shutdown().await;
            });
        }
    });
    (port, cert)
}

/// A plain-HTTP origin that answers `200 direct`.
async fn spawn_http_origin() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = read_head(&mut sock).await;
                let _ =
                    sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect").await;
            });
        }
    });
    port
}

/// Read an HTTP head, up to and including the blank line.
async fn read_head<S: tokio::io::AsyncRead + Unpin>(s: &mut S) -> String {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        match s.read(&mut byte).await {
            Ok(0) | Err(_) => break,
            Ok(_) => buf.push(byte[0]),
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Open a CONNECT tunnel through the proxy and return the socket after `200`.
async fn connect(proxy: u16, target: &str) -> TcpStream {
    let mut sock = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
    sock.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes()).await.unwrap();
    let head = read_head(&mut sock).await;
    assert!(head.contains(" 200"), "CONNECT {target} accepted, got:\n{head}");
    sock
}

fn client(trusted: &[CertificateDer<'static>]) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    for c in trusted {
        roots.add(c.clone()).unwrap();
    }
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

/// GET / over TLS on a tunnel to `localhost`; the response, or the handshake
/// error.
async fn https_get(sock: TcpStream, connector: &TlsConnector) -> Result<String, std::io::Error> {
    https_get_from(sock, connector, "localhost").await
}

async fn https_get_from(sock: TcpStream, connector: &TlsConnector, host: &str) -> Result<String, std::io::Error> {
    let mut tls = connector.connect(ServerName::try_from(host.to_string()).unwrap(), sock).await?;
    tls.write_all(format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
    let mut out = Vec::new();
    let _ = tls.read_to_end(&mut out).await;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Wait until `cond` holds, up to two seconds: the proxy records a failed
/// handshake after the client has already returned.
async fn eventually(mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..40 {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pinning_client_gets_its_host_tunneled_once_it_has_trusted_us() {
    let (origin, origin_cert) = spawn_tls_origin().await;
    let ca = ca("passthrough");
    let ca_cert = CertificateDer::from(ca.cert_der().unwrap());
    let hooks = hooks();
    let failures = hooks.tls_failures.clone();
    let (handle, proxy, sink) = start(&ca, hooks).await;
    let target = format!("localhost:{origin}");
    let pinning = client(std::slice::from_ref(&origin_cert));
    let trusting = client(std::slice::from_ref(&ca_cert));

    // 1. Before this app has ever accepted our certificate, a rejection could
    //    just as well mean it does not trust NovaProxy at all: listed, not
    //    learned.
    let err = https_get(connect(proxy, &target).await, &pinning).await.unwrap_err();
    assert!(err.to_string().to_lowercase().contains("unknown"), "client rejects the minted cert: {err}");
    assert!(eventually(|| !failures.list().is_empty()).await, "failure recorded");
    let first = &failures.list()[0];
    assert_eq!(first.host, "localhost");
    assert_eq!(first.kind, TlsFailureKind::CertRejected);
    assert!(first.app_untrusting && !first.passthrough, "{first:?}");

    // 2. The app completes a decrypted exchange: it trusts our root. (The
    //    origin's self-signed certificate makes the upstream leg fail; the
    //    request reaching NovaProxy decrypted is what counts.)
    let decrypted = https_get(connect(proxy, &target).await, &trusting).await.unwrap();
    assert!(decrypted.starts_with("HTTP/1.1 502"), "decrypted, then upstream refused: {decrypted}");

    // 3. Now a rejection is pinning: the host is learned...
    assert!(https_get(connect(proxy, &target).await, &pinning).await.is_err());
    assert!(eventually(|| failures.list().first().is_some_and(|f| f.passthrough)).await, "{:?}", failures.list());
    assert!(!failures.list()[0].app_untrusting);

    // 4. ...and the next connection is tunneled, so the pinned app works.
    let tunneled = https_get(connect(proxy, &target).await, &pinning).await.unwrap();
    assert!(tunneled.starts_with("HTTP/1.1 200") && tunneled.ends_with("ok"), "{tunneled}");
    assert!(sink.flows().iter().any(|f| f.tunneled && f.host == "localhost"), "tunnel is listed");

    // Forgetting the host puts it back to decryption.
    failures.forget("localhost");
    assert!(https_get(connect(proxy, &target).await, &pinning).await.is_err());

    handle.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_automatic_passthrough_off_keeps_decrypting() {
    let (origin, origin_cert) = spawn_tls_origin().await;
    let ca = ca("passthrough-off");
    let ca_cert = CertificateDer::from(ca.cert_der().unwrap());
    let hooks = hooks();
    hooks.tls_scope.write().unwrap().auto_passthrough = false;
    let failures = hooks.tls_failures.clone();
    let (handle, proxy, _sink) = start(&ca, hooks).await;
    let target = format!("localhost:{origin}");

    let _ = https_get(connect(proxy, &target).await, &client(&[ca_cert])).await.unwrap();
    for _ in 0..2 {
        assert!(https_get(connect(proxy, &target).await, &client(std::slice::from_ref(&origin_cert))).await.is_err());
    }
    assert!(eventually(|| failures.list().first().is_some_and(|f| f.count == 2)).await);
    assert!(!failures.list()[0].passthrough);

    handle.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bypassed_hosts_are_neither_decrypted_nor_recorded() {
    let (tls_origin, origin_cert) = spawn_tls_origin().await;
    let http_origin = spawn_http_origin().await;
    let ca = ca("bypass");
    let hooks = hooks();
    hooks.routing.write().unwrap().bypass = vec!["localhost".into()];
    let (handle, proxy, sink) = start(&ca, hooks).await;

    // HTTPS: the client sees the origin's own certificate, not one we minted.
    let res = https_get(connect(proxy, &format!("localhost:{tls_origin}")).await, &client(&[origin_cert])).await;
    assert!(res.unwrap().ends_with("ok"));

    // Plain HTTP: forwarded, not captured.
    let mut sock = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
    let req = format!("GET http://localhost:{http_origin}/x HTTP/1.1\r\nHost: localhost:{http_origin}\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let head = read_head(&mut sock).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(sink.flows().is_empty(), "nothing recorded: {:?}", sink.flows());

    handle.stop();
}

/// What the fake upstream proxy saw.
#[derive(Default)]
struct Seen {
    heads: Vec<String>,
}

/// A minimal upstream HTTP proxy. `CONNECT <any host>:<port>` is tunneled to
/// `127.0.0.1:<port>` (so only this proxy can resolve the test hosts); any
/// other request is answered `200 upstream` by the proxy itself. Every request
/// head is recorded, and requests without `Proxy-Authorization` get a 407.
async fn spawn_upstream_proxy() -> (u16, Arc<Mutex<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let head = read_head(&mut sock).await;
                log.lock().unwrap().heads.push(head.clone());
                if !head.contains("Proxy-Authorization: Basic ") && !head.contains("proxy-authorization: Basic ") {
                    let _ = sock
                        .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
                if let Some(target) = head.strip_prefix("CONNECT ").and_then(|r| r.split_whitespace().next()) {
                    let port = target.rsplit_once(':').unwrap().1;
                    let Ok(mut upstream) = TcpStream::connect(format!("127.0.0.1:{port}")).await else { return };
                    let _ = sock.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await;
                    let _ = tokio::io::copy_bidirectional(&mut sock, &mut upstream).await;
                } else {
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nupstream")
                        .await;
                }
            });
        }
    });
    (port, seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn everything_but_loopback_goes_through_the_upstream_proxy() {
    let (upstream_port, seen) = spawn_upstream_proxy().await;
    let (tls_origin, origin_cert) = spawn_tls_origin().await;
    let http_origin = spawn_http_origin().await;
    let ca = ca("upstream");
    let ca_cert = CertificateDer::from(ca.cert_der().unwrap());
    let hooks = hooks();
    *hooks.routing.write().unwrap() = Routing {
        bypass: Vec::new(),
        upstream: UpstreamProxy {
            enabled: true,
            host: "127.0.0.1".into(),
            port: upstream_port,
            username: "alice".into(),
            password: "s3cret".into(),
        },
    };
    // `origin.test` is tunneled undecrypted, to exercise the tunnel path.
    hooks.tls_scope.write().unwrap().exclude = vec!["origin.test".into()];
    let (handle, proxy, sink) = start(&ca, hooks).await;

    // 1. Plain HTTP: tunneled through the upstream proxy too, so its
    //    credentials only ever go to the proxy, on CONNECT, and never on a
    //    request that a pooled direct connection could carry to the origin.
    let mut sock = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
    let req =
        format!("GET http://api.corp.test:{http_origin}/v1 HTTP/1.1\r\nHost: api.corp.test:{http_origin}\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let head = read_head(&mut sock).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let mut body = [0u8; 6];
    sock.read_exact(&mut body).await.unwrap();
    assert_eq!(&body, b"direct", "reached the origin through the tunnel");
    {
        let seen = seen.lock().unwrap();
        let got = seen.heads.iter().find(|h| h.contains("api.corp.test")).expect("upstream saw the request");
        assert!(got.starts_with(&format!("CONNECT api.corp.test:{http_origin} HTTP/1.1")), "{got}");
        assert!(!seen.heads.iter().any(|h| h.starts_with("GET ")), "no request is sent to the proxy in the clear");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let flow = sink.flows().into_iter().find(|f| f.host.starts_with("api.corp.test")).expect("flow recorded");
    assert!(!flow.request_headers.iter().any(|h| h.name.eq_ignore_ascii_case("proxy-authorization")));

    // 2. A tunnel (undecrypted host): opened with CONNECT through the upstream
    //    proxy, which alone knows where `origin.test` is.
    let res = https_get(connect(proxy, &format!("origin.test:{tls_origin}")).await, &client(&[origin_cert])).await;
    assert!(res.unwrap().ends_with("ok"), "tunnel through upstream reached the origin");

    // 3. A decrypted HTTPS request: the forwarding client also tunnels through
    //    the upstream proxy. (The origin's self-signed cert then fails upstream
    //    verification; that the CONNECT reached the proxy is what is tested.)
    let res = https_get_from(connect(proxy, "secure.corp.test:443").await, &client(&[ca_cert]), "secure.corp.test")
        .await
        .unwrap();
    assert!(res.starts_with("HTTP/1.1 502"), "{res}");
    assert!(seen.lock().unwrap().heads.iter().any(|h| h.starts_with("CONNECT secure.corp.test:443 HTTP/1.1")));

    // 4. Loopback goes direct: the upstream proxy never hears of it.
    let before = seen.lock().unwrap().heads.len();
    let mut sock = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
    let req = format!("GET http://127.0.0.1:{http_origin}/ HTTP/1.1\r\nHost: 127.0.0.1:{http_origin}\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let head = read_head(&mut sock).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let mut body = [0u8; 6];
    sock.read_exact(&mut body).await.unwrap();
    assert_eq!(&body, b"direct");
    assert_eq!(seen.lock().unwrap().heads.len(), before);

    handle.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_upstream_credentials_are_reported_on_the_flow() {
    let (upstream_port, _seen) = spawn_upstream_proxy().await;
    let ca = ca("upstream-407");
    let ca_cert = CertificateDer::from(ca.cert_der().unwrap());
    let hooks = hooks();
    hooks.routing.write().unwrap().upstream =
        UpstreamProxy { enabled: true, host: "127.0.0.1".into(), port: upstream_port, ..Default::default() };
    let (handle, proxy, sink) = start(&ca, hooks).await;

    let res = https_get_from(connect(proxy, "secure.corp.test:443").await, &client(&[ca_cert]), "secure.corp.test")
        .await
        .unwrap();
    assert!(res.starts_with("HTTP/1.1 502"), "{res}");
    assert!(res.contains("needs credentials"), "the client sees why: {res}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let flow = sink.flows().into_iter().find(|f| f.host == "secure.corp.test").unwrap();
    assert!(flow.error.as_deref().unwrap_or("").contains("needs credentials"), "{:?}", flow.error);

    handle.stop();
}
