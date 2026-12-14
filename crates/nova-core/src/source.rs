//! Which device a request came from.
//!
//! The operating system names the app behind a connection from this computer
//! (see `procinfo`), but it knows nothing about the processes on a phone. Two
//! kinds of request come from somewhere else:
//!
//! * **LAN mode**: the connection's peer is another address on the network,
//!   named after the device `lan` has on record for it.
//! * **Android over `adb`**: `adb reverse` delivers the device's connections on
//!   loopback, from the `adb` server. Without this, every request from every
//!   Android device would be listed as the app "adb". One `adb` server carries
//!   every routed device, so with several routed at once the requests cannot be
//!   told apart by connection, and they are listed together.
//!
//! For both, the app is read from the request's `User-Agent` instead, which is
//! a guess, and flagged as one ([`FlowDevice::app_from_ua`]).

use std::net::IpAddr;
use std::sync::RwLock;

use nova_proto::{FlowDevice, FlowDeviceKind};

use crate::lan::LanAccess;

/// An Android device NovaProxy pointed at itself over `adb`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbRoute {
    pub serial: String,
    /// The model `adb devices -l` reported, or the serial.
    pub name: String,
}

/// The Android devices currently routed over `adb`. Owned by the app, which
/// adds and removes them; read on every request that arrives from `adb`.
#[derive(Default)]
pub struct AdbRoutes {
    routes: RwLock<Vec<AdbRoute>>,
}

impl AdbRoutes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a device, or rename one already routed.
    pub fn add(&self, route: AdbRoute) {
        let mut routes = self.routes.write().unwrap();
        routes.retain(|r| r.serial != route.serial);
        routes.push(route);
    }

    pub fn remove(&self, serial: &str) {
        self.routes.write().unwrap().retain(|r| r.serial != serial);
    }

    pub fn list(&self) -> Vec<AdbRoute> {
        self.routes.read().unwrap().clone()
    }
}

/// Whether `process` is the `adb` server, which is what a device's connection
/// through `adb reverse` comes from.
pub fn is_adb(process: &str) -> bool {
    process.eq_ignore_ascii_case("adb") || process.eq_ignore_ascii_case("adb.exe")
}

/// The device a connection from `peer`, owned by `process` on this computer,
/// came from; `None` for this computer's own apps. `app_from_ua` starts false.
pub fn device_for(lan: &LanAccess, adb: &AdbRoutes, peer: IpAddr, process: Option<&str>) -> Option<FlowDevice> {
    let peer = peer.to_canonical();
    if !peer.is_loopback() {
        let ip = peer.to_string();
        return Some(FlowDevice {
            id: format!("lan:{ip}"),
            name: lan.name_of(peer).unwrap_or_else(|| "Unknown device".into()),
            kind: FlowDeviceKind::Lan,
            detail: Some(ip),
            app_from_ua: false,
        });
    }
    if !process.is_some_and(is_adb) {
        return None;
    }
    let routes = adb.list();
    Some(match routes.as_slice() {
        [one] => FlowDevice {
            id: format!("adb:{}", one.serial),
            name: one.name.clone(),
            kind: FlowDeviceKind::Android,
            detail: Some(one.serial.clone()),
            app_from_ua: false,
        },
        // Routed by hand (`adb reverse` outside NovaProxy), or several at once.
        many => FlowDevice {
            id: "adb:*".into(),
            name: if many.is_empty() { "Android device".into() } else { format!("Android · {} devices", many.len()) },
            kind: FlowDeviceKind::Android,
            detail: None,
            app_from_ua: false,
        },
    })
}

/// What automatic passthrough tells clients apart by (see `passthrough`):
/// `(key, label)`. A device is one client, since its apps cannot be told apart
/// before a request is decrypted; this computer's apps are told apart by name.
pub fn client_of(device: Option<&FlowDevice>, process: Option<&str>) -> Option<(String, String)> {
    match device {
        Some(d) => {
            let label = match &d.detail {
                Some(detail) if d.kind == FlowDeviceKind::Lan => format!("{} · {detail}", d.name),
                _ => d.name.clone(),
            };
            Some((d.id.clone(), label))
        }
        None => process.map(|p| (p.to_string(), p.to_string())),
    }
}

/// The app behind a `User-Agent`, for a request from a device whose processes
/// this computer cannot see.
///
/// * `ShopApp/1.2 CFNetwork/1410 Darwin/22.6.0`: an iOS app names itself first
///   (percent-encoded when the name has spaces).
/// * `okhttp/4.12.0`, `Dart/3.3 (dart:io)`: an HTTP library, which is still a
///   better hint than nothing.
/// * Browsers say `Mozilla/5.0 (…)` and are told apart by their tokens; an
///   Android WebView says `; wv)`.
/// * `Dalvik/…` is the system's own agent, which names no app.
pub fn app_from_user_agent(ua: &str) -> Option<String> {
    let ua = ua.trim();
    if ua.is_empty() {
        return None;
    }
    if ua.starts_with("Mozilla/") {
        let browser = if ua.contains("; wv)") {
            "WebView"
        } else if ua.contains("CriOS/") || ua.contains("Chrome/") {
            "Chrome"
        } else if ua.contains("FxiOS/") || ua.contains("Firefox/") {
            "Firefox"
        } else if ua.contains("EdgiOS/") || ua.contains("EdgA/") {
            "Edge"
        } else if ua.contains("Safari/") || ua.contains("Version/") {
            "Safari"
        } else {
            return None;
        };
        return Some(browser.into());
    }
    let product = ua.split([' ', '/']).next()?;
    if product.is_empty() || product.eq_ignore_ascii_case("Dalvik") || product.eq_ignore_ascii_case("CFNetwork") {
        return None;
    }
    Some(percent_decode(product))
}

/// `%20` and friends in an iOS app's name; anything malformed is kept as is.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(b) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_proto::LanAccessState;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn this_computers_apps_have_no_device() {
        let lan = LanAccess::new();
        let adb = AdbRoutes::new();
        assert_eq!(device_for(&lan, &adb, ip("127.0.0.1"), Some("Google Chrome")), None);
        assert_eq!(device_for(&lan, &adb, ip("::1"), None), None);
    }

    #[test]
    fn a_lan_peer_is_named_after_its_device() {
        let lan = LanAccess::new();
        lan.set_enabled(true);
        let phone = ip("192.168.1.20");
        lan.check(phone, Some("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)"));
        lan.set_state(phone, LanAccessState::Allowed);
        let d = device_for(&lan, &AdbRoutes::new(), ip("::ffff:192.168.1.20"), None).unwrap();
        assert_eq!(d.id, "lan:192.168.1.20");
        assert_eq!(d.name, "iPhone");
        assert_eq!(d.kind, FlowDeviceKind::Lan);
        assert_eq!(d.detail.as_deref(), Some("192.168.1.20"));
    }

    #[test]
    fn adb_traffic_belongs_to_the_routed_device() {
        let lan = LanAccess::new();
        let adb = AdbRoutes::new();
        let none = device_for(&lan, &adb, ip("127.0.0.1"), Some("adb")).unwrap();
        assert_eq!((none.id.as_str(), none.name.as_str()), ("adb:*", "Android device"));

        adb.add(AdbRoute { serial: "0A28".into(), name: "Pixel 7".into() });
        let one = device_for(&lan, &adb, ip("127.0.0.1"), Some("adb.exe")).unwrap();
        assert_eq!((one.id.as_str(), one.name.as_str()), ("adb:0A28", "Pixel 7"));
        assert_eq!(one.kind, FlowDeviceKind::Android);

        adb.add(AdbRoute { serial: "emulator-5554".into(), name: "sdk gphone64".into() });
        let two = device_for(&lan, &adb, ip("127.0.0.1"), Some("adb")).unwrap();
        assert_eq!((two.id.as_str(), two.name.as_str()), ("adb:*", "Android · 2 devices"));

        adb.remove("0A28");
        adb.remove("emulator-5554");
        assert!(adb.list().is_empty());
    }

    #[test]
    fn re_adding_a_route_replaces_it() {
        let adb = AdbRoutes::new();
        adb.add(AdbRoute { serial: "s".into(), name: "a".into() });
        adb.add(AdbRoute { serial: "s".into(), name: "b".into() });
        assert_eq!(adb.list(), vec![AdbRoute { serial: "s".into(), name: "b".into() }]);
    }

    #[test]
    fn passthrough_keys_a_device_by_id_and_an_app_by_name() {
        let lan_device = FlowDevice {
            id: "lan:10.0.0.5".into(),
            name: "iPhone".into(),
            kind: FlowDeviceKind::Lan,
            detail: Some("10.0.0.5".into()),
            app_from_ua: false,
        };
        assert_eq!(
            client_of(Some(&lan_device), Some("ignored")),
            Some(("lan:10.0.0.5".into(), "iPhone · 10.0.0.5".into()))
        );
        assert_eq!(client_of(None, Some("Safari")), Some(("Safari".into(), "Safari".into())));
        assert_eq!(client_of(None, None), None);
    }

    #[test]
    fn apps_from_common_user_agents() {
        let cases = [
            ("ShopApp/1.2 CFNetwork/1410.0.3 Darwin/22.6.0", Some("ShopApp")),
            ("My%20Shop/1.2 CFNetwork/1410.0.3 Darwin/22.6.0", Some("My Shop")),
            ("okhttp/4.12.0", Some("okhttp")),
            ("Dart/3.3 (dart:io)", Some("Dart")),
            ("Dalvik/2.1.0 (Linux; U; Android 13; SM-S918B Build/TP1A)", None),
            ("CFNetwork/1410.0.3 Darwin/22.6.0", None),
            ("Mozilla/5.0 (Linux; Android 14; Pixel 7) AppleWebKit/537.36 Chrome/120 Mobile Safari/537.36", Some("Chrome")),
            ("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 Version/17.0 Mobile/15E148 Safari/604.1", Some("Safari")),
            ("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 CriOS/120.0 Mobile/15E148 Safari/604.1", Some("Chrome")),
            ("Mozilla/5.0 (Linux; Android 13; Pixel 7; wv) AppleWebKit/537.36 Version/4.0 Chrome/120 Mobile Safari/537.36", Some("WebView")),
            ("Mozilla/5.0 (compatible)", None),
            ("", None),
            ("bad%zzname/1", Some("bad%zzname")),
            ("trailing%2", Some("trailing%2")),
        ];
        for (ua, want) in cases {
            assert_eq!(app_from_user_agent(ua).as_deref(), want, "{ua}");
        }
    }
}
