//! The connections we make *upstream*, to origin servers: which certificates
//! they trust, which route they take, and how their failures are described.
//!
//! **Routing.** A connection goes direct, or through the user's upstream HTTP
//! proxy (a corporate proxy, say) when one is configured: HTTPS and tunnels
//! with CONNECT, plain HTTP as absolute-form requests. Loopback and bypass-list
//! hosts always go direct. Only Basic authentication is supported; NTLM and
//! Kerberos proxies, PAC files and HTTPS-to-the-proxy are not.
//!
//! Trust is Mozilla's root set **plus** the operating system's store. The
//! Mozilla set alone failed on any machine whose security software re-signs
//! HTTPS — corporate firewalls, antivirus "web shields", Zscaler and the like
//! install their own root in the OS store, browsers trust it, and NovaProxy
//! answered every such site with a bare 502. NovaProxy's own CA is in that
//! store too (it has to be, for interception to work) and is left out: the
//! engine must never accept a certificate it could have minted itself.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Result;
use hudsucker::hyper;
use hudsucker::hyper::Uri;
use hudsucker::hyper_util::client::legacy::connect::{Connected, Connection};
use hudsucker::hyper_util::rt::TokioIo;
use hudsucker::rustls::crypto::aws_lc_rs;
use hudsucker::rustls::pki_types::CertificateDer;
use hudsucker::rustls::{ClientConfig, RootCertStore};
use nova_proto::{Routing, UpstreamProxy};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tower_service::Service;

use crate::ca::CaMaterial;
use crate::rules::glob_match;

/// Bytes every NovaProxy root carries in its subject. Older roots from a
/// regenerated CA can still sit in the OS store, and they are just as much
/// ours as the current one.
const OWN_CA_NAME: &[u8] = b"NovaProxy Root CA";

/// TLS configuration for upstream connections. Unrelated to the CA presented
/// downstream, except that this one must not trust it.
pub fn client_tls_config(ca: &CaMaterial) -> Result<Arc<ClientConfig>> {
    let roots = roots(ca.cert_der().as_deref(), native_roots());
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// The OS trust store, read once per process. Reading it is slow on some
/// machines (the macOS keychain, a large Windows store) and it does not change
/// between proxy restarts often enough to matter.
fn native_roots() -> &'static [CertificateDer<'static>] {
    static ROOTS: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let started = std::time::Instant::now();
        let loaded = rustls_native_certs::load_native_certs();
        if !loaded.errors.is_empty() {
            tracing::warn!(
                errors = loaded.errors.len(),
                first = %loaded.errors[0],
                "some OS trust store certificates could not be read"
            );
        }
        tracing::info!(
            certs = loaded.certs.len(),
            ms = started.elapsed().as_millis() as u64,
            "loaded OS trust store for upstream TLS"
        );
        loaded.certs
    })
}

/// Mozilla's roots plus `native`, minus anything that is a NovaProxy root.
fn roots(own_ca: Option<&[u8]>, native: &[CertificateDer<'static>]) -> RootCertStore {
    let mut store = RootCertStore::empty();
    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut skipped = 0;
    for cert in native {
        let der: &[u8] = cert.as_ref();
        if own_ca == Some(der) || contains(der, OWN_CA_NAME) {
            skipped += 1;
            continue;
        }
        // An OS store can hold certificates rustls cannot use as anchors
        // (unsupported keys, malformed entries); those are skipped, not fatal.
        let _ = store.add(cert.clone());
    }
    if skipped > 0 {
        tracing::debug!(skipped, "left NovaProxy's own CA out of upstream trust");
    }
    store
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// An error and every cause beneath it, as one line.
///
/// hyper's client error displays as `client error (Connect)` whatever went
/// wrong; the useful part — the DNS failure, the refused connection, the
/// certificate rustls rejected — is in its `source` chain.
pub fn describe(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![err.to_string()];
    let mut source = err.source();
    while let Some(e) = source {
        let s = e.to_string();
        // Some layers repeat their cause in their own message.
        if !parts.last().is_some_and(|p| p.contains(&s)) {
            parts.push(s);
        }
        source = e.source();
    }
    parts.join(": ")
}

/* ------------------------------ routing ------------------------------ */

/// Whether `host` is on the bypass list: never decrypted, never recorded,
/// always connected to directly.
pub fn is_bypassed(routing: &Routing, host: &str) -> bool {
    let host = bare_host(host);
    !host.is_empty() && routing.bypass.iter().any(|p| glob_match(p.trim(), host))
}

/// The upstream proxy a connection to `host` goes through, if any. Loopback
/// destinations never do: a corporate proxy cannot reach this machine's
/// `localhost`, and sending it there would leak local traffic.
pub fn proxy_for<'a>(routing: &'a Routing, host: &str) -> Option<&'a UpstreamProxy> {
    let p = &routing.upstream;
    if !p.enabled || p.host.trim().is_empty() || p.port == 0 {
        return None;
    }
    if is_loopback(host) || is_bypassed(routing, host) {
        return None;
    }
    Some(p)
}

/// `host` without the brackets an IPv6 literal carries in a URI or authority.
fn bare_host(host: &str) -> &str {
    host.trim().trim_start_matches('[').trim_end_matches(']')
}

fn is_loopback(host: &str) -> bool {
    let host = bare_host(host).to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// `Proxy-Authorization` value for `proxy`, when it has credentials.
pub fn proxy_authorization(proxy: &UpstreamProxy) -> Option<String> {
    use base64::Engine;
    if proxy.username.is_empty() {
        return None;
    }
    let raw = format!("{}:{}", proxy.username, proxy.password);
    Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(raw)))
}

/// How long opening a tunnel through the upstream proxy may take, including
/// its answer to CONNECT.
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest CONNECT response head we read from the upstream proxy.
const MAX_CONNECT_HEAD: usize = 16 * 1024;

/// Open a TCP connection to `target` (`host:port`) through `proxy` with HTTP
/// CONNECT. Once it returns, the stream carries the target's bytes.
pub async fn connect_via(proxy: &UpstreamProxy, target: &str) -> io::Result<TcpStream> {
    let addr = format!("{}:{}", proxy.host.trim(), proxy.port);
    let mut stream = tokio::time::timeout(TUNNEL_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("upstream proxy {addr} did not answer")))?
        .map_err(|e| io::Error::new(e.kind(), format!("upstream proxy {addr}: {e}")))?;
    let _ = stream.set_nodelay(true);
    tokio::time::timeout(TUNNEL_TIMEOUT, open_tunnel(&mut stream, proxy, target)).await.map_err(|_| {
        io::Error::new(io::ErrorKind::TimedOut, format!("upstream proxy {addr} did not answer CONNECT"))
    })??;
    Ok(stream)
}

/// Send CONNECT on `stream` and read the proxy's answer, leaving the stream
/// positioned at the first byte from `target`.
async fn open_tunnel<S>(stream: &mut S, proxy: &UpstreamProxy, target: &str) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut head = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(auth) = proxy_authorization(proxy) {
        head.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;

    // One byte at a time: a buffered read could swallow the start of the
    // target's own bytes (a server that speaks first), which belong to the
    // caller.
    let mut response = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !response.ends_with(b"\r\n\r\n") {
        if response.len() >= MAX_CONNECT_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "upstream proxy sent an oversized CONNECT response",
            ));
        }
        if stream.read(&mut byte).await? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "upstream proxy closed the connection on CONNECT",
            ));
        }
        response.push(byte[0]);
    }
    check_connect_response(&response, target)
}

/// Accept a 2xx answer to CONNECT; anything else becomes an error that says
/// what the proxy said.
fn check_connect_response(head: &[u8], target: &str) -> io::Result<()> {
    let text = String::from_utf8_lossy(head);
    let status_line = text.lines().next().unwrap_or("").trim().to_string();
    let code = status_line.split_whitespace().nth(1).and_then(|c| c.parse::<u16>().ok());
    match code {
        Some(c) if (200..300).contains(&c) => Ok(()),
        Some(407) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("upstream proxy needs credentials for {target} ({status_line})"),
        )),
        _ => Err(io::Error::other(format!("upstream proxy refused {target}: {status_line}"))),
    }
}

/// The stream the forwarding client gets: a plain TCP connection, marked as a
/// proxy connection when plain HTTP is sent through the upstream proxy, so
/// hyper writes absolute-form request targets (`GET http://host/path`).
pub struct UpstreamStream {
    io: TokioIo<TcpStream>,
    proxied_http: bool,
}

impl Connection for UpstreamStream {
    fn connected(&self) -> Connected {
        self.io.connected().proxy(self.proxied_http)
    }
}

impl hyper::rt::Read for UpstreamStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl hyper::rt::Write for UpstreamStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }
}

/// The TCP layer of the forwarding client's connector, routed: a direct
/// connection, or one to the upstream proxy (tunneled with CONNECT for HTTPS,
/// plain for HTTP). Sits under the TLS layer, so TLS to the origin runs inside
/// the tunnel, and reads [`Routing`] on every connect, so edits apply to the
/// next new connection without a restart.
#[derive(Clone)]
pub struct RoutedConnector<C> {
    inner: C,
    routing: Arc<RwLock<Routing>>,
}

impl<C> RoutedConnector<C> {
    pub fn new(inner: C, routing: Arc<RwLock<Routing>>) -> Self {
        Self { inner, routing }
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

impl<C> Service<Uri> for RoutedConnector<C>
where
    C: Service<Uri, Response = TokioIo<TcpStream>> + Clone + Send + 'static,
    C::Future: Send + 'static,
    C::Error: Into<BoxError>,
{
    type Response = UpstreamStream;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<UpstreamStream, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let mut inner = self.inner.clone();
        let host = uri.host().unwrap_or_default().to_string();
        let proxy = proxy_for(&self.routing.read().unwrap(), &host).cloned();
        Box::pin(async move {
            let Some(proxy) = proxy else {
                let io = inner.call(uri).await.map_err(Into::into)?;
                return Ok(UpstreamStream { io, proxied_http: false });
            };
            let https = uri.scheme_str() != Some("http");
            let proxy_uri: Uri = format!("http://{}:{}", proxy.host.trim(), proxy.port)
                .parse()
                .map_err(|e| format!("upstream proxy address is not valid: {e}"))?;
            let io = inner.call(proxy_uri).await.map_err(Into::into)?;
            if !https {
                return Ok(UpstreamStream { io, proxied_http: true });
            }
            let port = uri.port_u16().unwrap_or(443);
            let target = format!("{}:{port}", host_for_authority(&host));
            let mut tcp = io.into_inner();
            open_tunnel(&mut tcp, &proxy, &target).await?;
            Ok(UpstreamStream { io: TokioIo::new(tcp), proxied_http: false })
        })
    }
}

/// An IPv6 literal needs its brackets back in a `host:port`.
fn host_for_authority(host: &str) -> String {
    let bare = bare_host(host);
    if bare.contains(':') {
        format!("[{bare}]")
    } else {
        bare.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cert(name: &str) -> CertificateDer<'static> {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name.push(rcgen::DnType::CommonName, name);
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.self_signed(&key).unwrap().der().clone()
    }

    #[test]
    fn os_roots_are_trusted_alongside_mozillas() {
        let corporate = cert("Example Corp TLS Inspection CA");
        let base = roots(None, &[]).len();
        let store = roots(None, std::slice::from_ref(&corporate));
        assert!(base > 100, "Mozilla's roots are there: {base}");
        assert_eq!(store.len(), base + 1);
    }

    #[test]
    fn novaproxys_own_roots_are_never_trusted_upstream() {
        let ours = cert("NovaProxy Root CA");
        let older = cert("NovaProxy Root CA");
        let base = roots(None, &[]).len();
        let store = roots(Some(ours.as_ref()), &[ours.clone(), older]);
        assert_eq!(store.len(), base, "neither the current nor an older NovaProxy root");
    }

    #[test]
    fn the_machines_own_store_loads_and_builds_a_config() {
        let dir = std::env::temp_dir().join(format!("novaproxy-upstream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ca = CaMaterial::load_or_create(&dir).unwrap();
        client_tls_config(&ca).expect("upstream TLS config builds");
        eprintln!("os roots: {}", native_roots().len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<Layer>>);
    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|e| e as _)
        }
    }

    #[test]
    fn describe_walks_the_whole_cause_chain() {
        let err = Layer(
            "client error (Connect)",
            Some(Box::new(Layer(
                "invalid peer certificate: UnknownIssuer",
                Some(Box::new(Layer("UnknownIssuer", None))),
            ))),
        );
        assert_eq!(describe(&err), "client error (Connect): invalid peer certificate: UnknownIssuer");
    }

    fn routing(enabled: bool, bypass: &[&str]) -> Routing {
        Routing {
            bypass: bypass.iter().map(|s| s.to_string()).collect(),
            upstream: UpstreamProxy {
                enabled,
                host: "proxy.corp".into(),
                port: 8080,
                username: String::new(),
                password: String::new(),
            },
        }
    }

    #[test]
    fn upstream_applies_except_to_loopback_bypass_and_when_off() {
        let r = routing(true, &["*.internal.corp", "intranet"]);
        assert!(proxy_for(&r, "api.example.com").is_some());
        for host in ["localhost", "app.localhost", "127.0.0.1", "[::1]", "::1", "0.0.0.0"] {
            assert!(proxy_for(&r, host).is_none(), "{host} is loopback");
        }
        assert!(proxy_for(&r, "wiki.internal.corp").is_none());
        assert!(proxy_for(&r, "INTRANET").is_none(), "bypass is case-insensitive");
        assert!(proxy_for(&routing(false, &[]), "api.example.com").is_none());
        let mut blank = routing(true, &[]);
        blank.upstream.host = "  ".into();
        assert!(proxy_for(&blank, "api.example.com").is_none(), "no host configured");
    }

    #[test]
    fn bypass_matches_bare_hosts_and_ignores_empty_ones() {
        let r = routing(false, &["*.local", " printer "]);
        assert!(is_bypassed(&r, "nas.local"));
        assert!(is_bypassed(&r, "printer"), "entries are trimmed");
        assert!(!is_bypassed(&r, ""));
        assert!(!is_bypassed(&r, "example.com"));
    }

    #[test]
    fn basic_auth_only_with_a_username() {
        let mut p = routing(true, &[]).upstream;
        assert_eq!(proxy_authorization(&p), None);
        p.username = "alice".into();
        p.password = "s3cret".into();
        assert_eq!(proxy_authorization(&p).as_deref(), Some("Basic YWxpY2U6czNjcmV0"));
    }

    #[test]
    fn connect_answers_are_checked() {
        assert!(check_connect_response(b"HTTP/1.1 200 Connection established\r\n\r\n", "a:443").is_ok());
        assert!(check_connect_response(b"HTTP/1.0 200 OK\r\n\r\n", "a:443").is_ok());
        let auth = check_connect_response(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n", "a:443").unwrap_err();
        assert_eq!(auth.kind(), io::ErrorKind::PermissionDenied);
        let refused = check_connect_response(b"HTTP/1.1 403 Forbidden\r\n\r\n", "a:443").unwrap_err();
        assert!(refused.to_string().contains("403 Forbidden"), "{refused}");
        assert!(check_connect_response(b"garbage\r\n\r\n", "a:443").is_err());
    }

    #[test]
    fn ipv6_hosts_get_their_brackets_back() {
        assert_eq!(host_for_authority("[2001:db8::1]"), "[2001:db8::1]");
        assert_eq!(host_for_authority("2001:db8::1"), "[2001:db8::1]");
        assert_eq!(host_for_authority("example.com"), "example.com");
    }

    #[tokio::test]
    async fn the_tunnel_handshake_leaves_the_targets_bytes_alone() {
        let (mut ours, mut proxy) = tokio::io::duplex(1024);
        let mut p = routing(true, &[]).upstream;
        p.username = "u".into();
        let server = tokio::spawn(async move {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                proxy.read_exact(&mut byte).await.unwrap();
                head.push(byte[0]);
            }
            // The answer and the target's first bytes arrive together.
            proxy.write_all(b"HTTP/1.1 200 Connection established\r\n\r\nSSH-2.0-banner").await.unwrap();
            String::from_utf8(head).unwrap()
        });
        open_tunnel(&mut ours, &p, "git.example.com:22").await.unwrap();
        let mut banner = [0u8; 14];
        ours.read_exact(&mut banner).await.unwrap();
        assert_eq!(&banner, b"SSH-2.0-banner");
        let head = server.await.unwrap();
        assert!(head.starts_with("CONNECT git.example.com:22 HTTP/1.1\r\n"), "{head}");
        assert!(head.contains("Proxy-Authorization: Basic "), "{head}");
    }

    #[tokio::test]
    async fn a_proxy_that_hangs_up_on_connect_is_an_error() {
        let (mut ours, proxy) = tokio::io::duplex(64);
        drop(proxy);
        let err = open_tunnel(&mut ours, &routing(true, &[]).upstream, "a:443").await.unwrap_err();
        assert!(matches!(err.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe), "{err}");
    }
}
