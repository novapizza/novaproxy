//! The device setup page: how a phone gets NovaProxy's certificate.
//!
//! The proxy answers it itself, at two kinds of address:
//!
//! * `http://nova.proxy`, through the proxy. A name no DNS knows, so it only
//!   works on a device that already uses NovaProxy, which makes it a check
//!   that the proxy setting took.
//! * The proxy's own address, such as `http://192.168.1.5:9090`, opened
//!   directly. This is what the QR code in the app points at: it works before
//!   the device uses the proxy, so the certificate can be installed first.
//!
//! The page offers the root certificate as PEM, as DER (`.crt`, which Android
//! installs) and as an unsigned iOS configuration profile. All three hold only
//! the public certificate; the key never leaves `ca.key`.

use std::net::IpAddr;

use base64::Engine;
use bytes::Bytes;
use hudsucker::hyper::{Response, Uri};
use hudsucker::Body;
use nova_proto::LanAccessState;
use sha2::{Digest, Sha256};

use crate::ca::CaMaterial;

/// The name the setup page answers to through the proxy.
pub const SETUP_HOST: &str = "nova.proxy";

/// What the page serves, prepared once when the engine starts.
pub struct SetupInfo {
    pem: String,
    der: Vec<u8>,
    fingerprint: String,
    /// The proxy's port, so a request to our own address is recognised.
    pub port: u16,
}

impl SetupInfo {
    pub fn new(ca: &CaMaterial, port: u16) -> Self {
        Self { pem: ca.cert_pem.clone(), der: ca.cert_der().unwrap_or_default(), fingerprint: ca.fingerprint(), port }
    }
}

/// Who asked, for the parts of the page that depend on it.
pub struct Visitor<'a> {
    pub ip: IpAddr,
    /// `None` for an address LAN mode has not seen.
    pub state: Option<LanAccessState>,
    pub user_agent: Option<&'a str>,
    /// The `Host` the device used. Opened directly, that is the proxy address
    /// it should be given.
    pub host: Option<&'a str>,
    /// Opened at the proxy's own address rather than through the proxy.
    pub direct: bool,
}

/// Whether a request is for the setup page rather than for a site.
///
/// `uri` is as hudsucker hands it over: requests inside a decrypted tunnel
/// already carry their authority, so one without is a request made to the
/// proxy's port directly.
pub fn is_setup_request(uri: &Uri, host_header: Option<&str>, port: u16) -> bool {
    if uri.authority().is_none() {
        return true;
    }
    let host = uri.host().or(host_header.map(strip_port)).unwrap_or_default();
    if host.eq_ignore_ascii_case(SETUP_HOST) {
        return true;
    }
    // Our own address through the proxy (a browser set to use it, opening the
    // QR link): forwarding that would be the proxy calling itself.
    let target_port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 });
    if target_port != port {
        return false;
    }
    match host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>() {
        Ok(ip) if ip.is_loopback() || ip.is_unspecified() => true,
        Ok(ip) => crate::lan::local_addresses().iter().any(|a| a.ip == ip.to_string()),
        Err(_) => false,
    }
}

/// Whether a `CONNECT` is to the setup page, which is let through for every
/// device so `https://nova.proxy` can check the certificate before approval.
pub fn is_setup_authority(uri: &Uri) -> bool {
    uri.host().is_some_and(|h| h.eq_ignore_ascii_case(SETUP_HOST))
}

fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        return host.split(']').next().map(|h| h.trim_start_matches('[')).unwrap_or(host);
    }
    host.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok()).map(|(h, _)| h).unwrap_or(host)
}

/// Answer a setup-page request.
pub fn respond(path: &str, info: &SetupInfo, visitor: &Visitor) -> Response<Body> {
    let path = path.split('?').next().unwrap_or("/");
    match path {
        "/" | "/index.html" => html(200, page(info, visitor)),
        "/ca.pem" => download("application/x-pem-file", "NovaProxy-CA.pem", info.pem.clone().into_bytes()),
        "/ca.crt" => download("application/x-x509-ca-cert", "NovaProxy-CA.crt", info.der.clone()),
        "/ca.mobileconfig" => download(
            "application/x-apple-aspen-config",
            "NovaProxy-CA.mobileconfig",
            mobileconfig(&info.der).into_bytes(),
        ),
        "/favicon.ico" => Response::builder().status(204).body(Body::empty()).expect("static response"),
        _ => html(
            404,
            "<!doctype html><title>Not found</title><p>Not found. <a href=\"/\">NovaProxy setup</a></p>".into(),
        ),
    }
}

fn html(status: u16, body: String) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "text/html; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Body::from(Bytes::from(body)))
        .expect("static response")
}

fn download(content_type: &str, file_name: &str, bytes: Vec<u8>) -> Response<Body> {
    Response::builder()
        .status(200)
        .header("content-type", content_type)
        .header("content-disposition", format!("attachment; filename=\"{file_name}\""))
        .header("cache-control", "no-store")
        .body(Body::from(Bytes::from(bytes)))
        .expect("static response")
}

/// An unsigned configuration profile holding the root certificate. iOS marks
/// it "Not Verified" but installs it; signing needs a certificate NovaProxy
/// does not have. The identifiers derive from the certificate, so installing
/// it again after a regenerated CA replaces the old profile's payload rather
/// than adding a second one with the same name.
pub fn mobileconfig(der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let wrapped: Vec<&str> =
        b64.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).expect("base64 is ASCII")).collect();
    let payload_uuid = uuid_from(der, b"payload");
    let profile_uuid = uuid_from(der, b"profile");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>PayloadContent</key>
  <array>
    <dict>
      <key>PayloadCertificateFileName</key>
      <string>NovaProxy-CA.cer</string>
      <key>PayloadContent</key>
      <data>
{data}
      </data>
      <key>PayloadDescription</key>
      <string>Adds the NovaProxy root certificate, so NovaProxy can show this device's HTTPS traffic.</string>
      <key>PayloadDisplayName</key>
      <string>NovaProxy Root CA</string>
      <key>PayloadIdentifier</key>
      <string>dev.novaproxy.ca.{payload_uuid}</string>
      <key>PayloadType</key>
      <string>com.apple.security.root</string>
      <key>PayloadUUID</key>
      <string>{payload_uuid}</string>
      <key>PayloadVersion</key>
      <integer>1</integer>
    </dict>
  </array>
  <key>PayloadDescription</key>
  <string>Lets NovaProxy decrypt this device's HTTPS traffic. Remove it in Settings › General › VPN &amp; Device Management when you are done.</string>
  <key>PayloadDisplayName</key>
  <string>NovaProxy CA</string>
  <key>PayloadIdentifier</key>
  <string>dev.novaproxy.profile</string>
  <key>PayloadRemovalDisallowed</key>
  <false/>
  <key>PayloadType</key>
  <string>Configuration</string>
  <key>PayloadUUID</key>
  <string>{profile_uuid}</string>
  <key>PayloadVersion</key>
  <integer>1</integer>
</dict>
</plist>
"#,
        data = wrapped.join("\n"),
    )
}

/// A stable UUID-shaped identifier from the certificate and a label.
fn uuid_from(der: &[u8], label: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(label);
    h.update(der);
    let hex: String = h.finalize().iter().take(16).map(|b| format!("{b:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    Ios,
    Android,
    Other,
}

fn platform(ua: Option<&str>) -> Platform {
    match ua {
        Some(ua) if ua.contains("iPhone") || ua.contains("iPad") => Platform::Ios,
        Some(ua) if ua.contains("Android") => Platform::Android,
        _ => Platform::Other,
    }
}

/// Escape text for HTML. The `Host` header and the `User-Agent` come from the
/// device, so nothing from the request goes into the page unescaped.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn page(info: &SetupInfo, v: &Visitor) -> String {
    let platform = platform(v.user_agent);
    let device = v.user_agent.map(crate::lan::device_name).unwrap_or_else(|| "this device".into());
    // The address to type into the Wi-Fi proxy settings: the one the device
    // just used to reach us, when it came directly.
    let proxy_addr = v.host.filter(|_| v.direct).map(esc);
    let (proxy_host, proxy_port) = match proxy_addr.as_deref().and_then(|h| h.rsplit_once(':')) {
        Some((h, p)) => (h.to_string(), p.to_string()),
        None => ("<i>your computer's address</i>".to_string(), info.port.to_string()),
    };

    let status = if v.ip.is_loopback() {
        "<div class=\"note\">You opened this on the computer NovaProxy runs on. Open it on the phone instead: scan the QR code in NovaProxy › Settings › Devices.</div>".to_string()
    } else if v.direct {
        format!(
            "<div class=\"note\">Opened directly at <b>{}</b>. This device does not use the proxy yet: install the certificate, then set the Wi-Fi proxy below.</div>",
            proxy_addr.as_deref().unwrap_or("the proxy's address")
        )
    } else {
        match v.state {
            Some(LanAccessState::Allowed) => {
                "<div class=\"ok\">✓ This device uses NovaProxy and is allowed. Its traffic shows up in the app.</div>".to_string()
            }
            Some(LanAccessState::Blocked) => {
                "<div class=\"warn\">This device is blocked in NovaProxy. Allow it in Settings › Devices on the computer.</div>".to_string()
            }
            _ => format!(
                "<div class=\"warn\">This device uses NovaProxy but is waiting for approval. On the computer, open NovaProxy › Settings › Devices and allow <b>{}</b> ({}).</div>",
                esc(&device),
                esc(&v.ip.to_string())
            ),
        }
    };

    let android = format!(
        r#"<section{open}>
<h2>Android</h2>
<ol>
<li><a class="btn" href="/ca.crt">Download certificate</a><br>If Chrome asks, keep the file.</li>
<li>Open <b>Settings</b> and search for <b>CA certificate</b>. Tap it, then <b>Install anyway</b>, and pick <b>NovaProxy-CA.crt</b> from Downloads.</li>
<li>Set the proxy: <b>Settings › Network &amp; internet › Internet</b>, tap the gear next to your Wi-Fi, then the pencil. Under <b>Advanced options</b>, set <b>Proxy</b> to <b>Manual</b>:<br>
Host name <code>{proxy_host}</code>, port <code>{proxy_port}</code>.</li>
<li>On the computer, allow this device in NovaProxy › Settings › Devices.</li>
<li>Check: open <a href="https://nova.proxy">https://nova.proxy</a>. It loads without a warning when the certificate works.</li>
</ol>
<p class="small">Chrome trusts the certificate. Apps don't, unless they opt in to user certificates, which in practice means your own debug builds. Add this as <code>res/xml/network_security_config.xml</code> and point <code>android:networkSecurityConfig</code> at it in the manifest:</p>
<pre>&lt;network-security-config&gt;
  &lt;debug-overrides&gt;
    &lt;trust-anchors&gt;
      &lt;certificates src="user" /&gt;
    &lt;/trust-anchors&gt;
  &lt;/debug-overrides&gt;
&lt;/network-security-config&gt;</pre>
</section>"#,
        open = if platform == Platform::Android { " class=\"first\"" } else { "" },
    );

    let ios = format!(
        r#"<section{open}>
<h2>iPhone and iPad</h2>
<ol>
<li>In <b>Safari</b>: <a class="btn" href="/ca.mobileconfig">Download profile</a><br>Tap <b>Allow</b>. Other browsers can't install profiles.</li>
<li>Open <b>Settings</b>, tap <b>Profile Downloaded</b> near the top (or <b>General › VPN &amp; Device Management</b>), then <b>Install</b>. iOS marks it "Not Verified"; that is expected.</li>
<li>Turn on trust: <b>Settings › General › About › Certificate Trust Settings</b>, switch on <b>NovaProxy Root CA</b>. Without this step HTTPS still fails.</li>
<li>Set the proxy: <b>Settings › Wi-Fi</b>, tap ⓘ next to your network, <b>Configure Proxy › Manual</b>:<br>
Server <code>{proxy_host}</code>, port <code>{proxy_port}</code>.</li>
<li>On the computer, allow this device in NovaProxy › Settings › Devices.</li>
<li>Check: open <a href="https://nova.proxy">https://nova.proxy</a>. It loads without a warning when the certificate works.</li>
</ol>
</section>"#,
        open = if platform == Platform::Ios { " class=\"first\"" } else { "" },
    );

    let other = r#"<section>
<h2>Other devices</h2>
<p>Download the certificate as <a href="/ca.pem">PEM</a> or <a href="/ca.crt">DER (.crt)</a> and add it to the device's trusted root certificates.</p>
</section>"#;

    let sections = match platform {
        Platform::Ios => format!("{ios}{android}{other}"),
        Platform::Android => format!("{android}{ios}{other}"),
        Platform::Other => format!("{android}{ios}{other}"),
    };

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>NovaProxy setup</title>
<style>
:root {{ color-scheme: light dark; --accent: #3eb56d; --text: #1b1a3d; --muted: #5d5c78; --bg: #f2f6f3; --card: #fff; --line: #dde5df; }}
@media (prefers-color-scheme: dark) {{ :root {{ --text: #eceaf6; --muted: #a3a1bd; --bg: #14131f; --card: #1d1c2b; --line: #2e2d40; }} }}
* {{ box-sizing: border-box; }}
body {{ margin: 0; padding: 20px 16px 40px; font: 16px/1.5 -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; color: var(--text); background: var(--bg); }}
main {{ max-width: 560px; margin: 0 auto; }}
h1 {{ font-size: 22px; margin: 0 0 4px; }}
h1 span {{ color: var(--accent); }}
h2 {{ font-size: 18px; margin: 0 0 8px; }}
p, li {{ color: var(--text); }}
.small {{ font-size: 14px; color: var(--muted); }}
section {{ background: var(--card); border: 1px solid var(--line); border-radius: 12px; padding: 16px; margin: 16px 0; }}
section.first {{ border-color: var(--accent); }}
ol {{ padding-left: 20px; margin: 0; }}
li {{ margin: 0 0 12px; }}
a {{ color: var(--accent); }}
.btn {{ display: inline-block; margin: 4px 0; padding: 10px 16px; border-radius: 8px; background: var(--accent); color: #fff; font-weight: 600; text-decoration: none; }}
code, pre {{ font: 14px ui-monospace, SFMono-Regular, Menlo, monospace; }}
code {{ background: var(--bg); padding: 1px 5px; border-radius: 4px; }}
pre {{ background: var(--bg); padding: 10px; border-radius: 8px; overflow-x: auto; font-size: 12.5px; }}
.note, .ok, .warn {{ padding: 12px 14px; border-radius: 10px; margin: 12px 0; font-size: 15px; }}
.note {{ background: var(--card); border: 1px solid var(--line); }}
.ok {{ background: rgba(62,181,109,.14); border: 1px solid rgba(62,181,109,.5); }}
.warn {{ background: rgba(230,160,40,.14); border: 1px solid rgba(230,160,40,.55); }}
.fp {{ word-break: break-all; font-size: 12px; color: var(--muted); }}
</style>
</head>
<body>
<main>
<h1><span>Nova</span>Proxy setup</h1>
<p class="small">Install NovaProxy's certificate on this device so its HTTPS traffic can be inspected.</p>
{status}
{sections}
<section>
<h2>When you are done</h2>
<p>Set the Wi-Fi proxy back to <b>None</b>. While it points at NovaProxy, this device has no internet whenever NovaProxy is closed or LAN mode is off. Remove the certificate too if you no longer need it.</p>
</section>
<p class="fp">Certificate SHA-256: {fp}</p>
</main>
</body>
</html>
"#,
        fp = esc(&info.fingerprint),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    fn info() -> SetupInfo {
        SetupInfo { pem: "PEM".into(), der: vec![1, 2, 3], fingerprint: "AA:BB".into(), port: 9090 }
    }

    fn visitor<'a>(ua: Option<&'a str>, direct: bool, host: Option<&'a str>) -> Visitor<'a> {
        Visitor {
            ip: "192.168.1.20".parse().unwrap(),
            state: Some(LanAccessState::Pending),
            user_agent: ua,
            host,
            direct,
        }
    }

    #[test]
    fn recognises_setup_requests() {
        // Directly at the proxy's port: no authority.
        assert!(is_setup_request(&uri("/"), Some("192.168.1.5:9090"), 9090));
        assert!(is_setup_request(&uri("/ca.crt"), None, 9090));
        // Through the proxy, by name, any case.
        assert!(is_setup_request(&uri("http://nova.proxy/"), None, 9090));
        assert!(is_setup_request(&uri("https://NOVA.PROXY/ca.pem"), None, 9090));
        // Our own loopback address through the proxy.
        assert!(is_setup_request(&uri("http://127.0.0.1:9090/"), None, 9090));
        // Sites are not.
        assert!(!is_setup_request(&uri("http://example.com/"), None, 9090));
        assert!(!is_setup_request(&uri("http://127.0.0.1:3000/"), None, 9090));
        assert!(!is_setup_request(&uri("http://nova.proxy.example.com/"), None, 9090));
    }

    #[test]
    fn connect_to_the_setup_host_is_recognised() {
        assert!(is_setup_authority(&uri("nova.proxy:443")));
        assert!(!is_setup_authority(&uri("example.com:443")));
    }

    #[test]
    fn strips_ports_from_host_headers() {
        assert_eq!(strip_port("nova.proxy:80"), "nova.proxy");
        assert_eq!(strip_port("nova.proxy"), "nova.proxy");
        assert_eq!(strip_port("[::1]:9090"), "::1");
    }

    #[test]
    fn serves_each_certificate_format() {
        let v = visitor(None, true, None);
        let r = respond("/ca.crt", &info(), &v);
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["content-type"], "application/x-x509-ca-cert");
        let r = respond("/ca.mobileconfig?x=1", &info(), &v);
        assert_eq!(r.headers()["content-type"], "application/x-apple-aspen-config");
        assert_eq!(respond("/ca.pem", &info(), &v).status(), 200);
        assert_eq!(respond("/nope", &info(), &v).status(), 404);
    }

    #[test]
    fn mobileconfig_carries_the_certificate_and_stable_ids() {
        let a = mobileconfig(&[1, 2, 3]);
        assert!(a.contains("<data>\nAQID\n      </data>"));
        assert!(a.contains("com.apple.security.root"));
        assert_eq!(a, mobileconfig(&[1, 2, 3]));
        assert_ne!(a, mobileconfig(&[1, 2, 4]));
    }

    #[test]
    fn page_puts_the_visitors_platform_first_and_escapes_its_input() {
        let android = page(&info(), &visitor(Some("Mozilla/5.0 (Linux; Android 14; Pixel 7)"), true, Some("<b>:9090")));
        assert!(android.find("<h2>Android").unwrap() < android.find("<h2>iPhone").unwrap());
        assert!(android.contains("&lt;b&gt;"));
        assert!(!android.contains("<b>:9090"));
        let ios = page(&info(), &visitor(Some("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0)"), true, None));
        assert!(ios.find("<h2>iPhone").unwrap() < ios.find("<h2>Android").unwrap());
    }

    #[test]
    fn page_gives_the_proxy_address_the_device_used() {
        let p = page(&info(), &visitor(None, true, Some("192.168.1.5:9090")));
        assert!(p.contains("<code>192.168.1.5</code>, port <code>9090</code>"));
    }

    #[test]
    fn page_says_when_a_device_waits_for_approval() {
        let p = page(&info(), &visitor(Some("Mozilla/5.0 (Linux; Android 14; Pixel 7)"), false, Some("nova.proxy")));
        assert!(p.contains("waiting for approval"));
        assert!(p.contains("Android · Pixel 7"));
    }
}
