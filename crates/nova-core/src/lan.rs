//! LAN mode: which devices on the local network may use the proxy.
//!
//! Listening on every interface turns NovaProxy into a proxy anyone on the
//! network can use, including to reach this computer's own `localhost`
//! services. So a device is refused until someone allows it in the app:
//! the first request from a new address puts it on the pending list, and
//! every request after that is refused until it is allowed.
//!
//! The decision is per IP address, which a network can hand to a different
//! device later. So nothing here is saved: turning LAN mode off, or quitting,
//! forgets every device, and LAN mode starts off at each launch.
//!
//! This computer's own clients (loopback) are never asked about.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use nova_proto::{LanAccessState, LanAddress, LanDevice};

use crate::flow::now_ms;

/// Pending devices kept at most. A busy or hostile network could otherwise
/// grow the list without bound; the oldest is dropped to make room.
const MAX_PENDING: usize = 32;

/// What the proxy should do with a request from `ip`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// This computer, or a device someone allowed.
    Allowed,
    /// A device on the network nobody has allowed yet.
    Pending,
    /// Blocked, or LAN mode is off.
    Refused,
}

#[derive(Default)]
pub struct LanAccess {
    enabled: AtomicBool,
    devices: Mutex<HashMap<IpAddr, LanDevice>>,
    /// Goes up whenever access is taken away (blocked, forgotten, LAN mode
    /// off), so open tunnels know to check again (see [`Revocable`]).
    revocations: AtomicU64,
}

impl LanAccess {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Turn LAN mode on or off. Either way every device is forgotten, so an
    /// address allowed on one network is not still allowed on the next.
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        self.devices.lock().unwrap().clear();
        self.revoked();
    }

    fn revoked(&self) {
        self.revocations.fetch_add(1, Ordering::SeqCst);
    }

    /// The revocation count, read before an access check so that anything
    /// revoked after the check is still seen (see [`Revocable::new`]).
    pub fn mark(&self) -> u64 {
        self.revocations.load(Ordering::SeqCst)
    }

    /// Whether `ip` may still use the proxy, without recording a request.
    pub fn is_allowed(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        ip.is_loopback() || (self.enabled() && self.state_of(ip) == Some(LanAccessState::Allowed))
    }

    /// Decide on a request from `ip`, recording the device as seen.
    /// `user_agent` improves its name when it says more than what we have.
    pub fn check(&self, ip: IpAddr, user_agent: Option<&str>) -> Access {
        let ip = ip.to_canonical();
        if ip.is_loopback() {
            return Access::Allowed;
        }
        if !self.enabled() {
            return Access::Refused;
        }
        let now = now_ms();
        let mut devices = self.devices.lock().unwrap();
        if !devices.contains_key(&ip) {
            let pending = devices.values().filter(|d| d.state == LanAccessState::Pending).count();
            if pending >= MAX_PENDING {
                let oldest = devices
                    .values()
                    .filter(|d| d.state == LanAccessState::Pending)
                    .min_by(|a, b| a.last_seen.total_cmp(&b.last_seen))
                    .and_then(|d| d.ip.parse::<IpAddr>().ok());
                if let Some(oldest) = oldest {
                    devices.remove(&oldest);
                }
            }
            tracing::info!(op = "lan.device_seen", "a new device asked to use the proxy");
            devices.insert(
                ip,
                LanDevice {
                    ip: ip.to_string(),
                    name: UNKNOWN_DEVICE.to_string(),
                    state: LanAccessState::Pending,
                    first_seen: now,
                    last_seen: now,
                    requests: 0,
                },
            );
        }
        let device = devices.get_mut(&ip).expect("inserted above");
        device.last_seen = now;
        device.requests = device.requests.saturating_add(1);
        if let Some(ua) = user_agent {
            let guess = device_name(ua);
            if name_rank(&guess) > name_rank(&device.name) {
                device.name = guess;
            }
        }
        match device.state {
            LanAccessState::Allowed => Access::Allowed,
            LanAccessState::Pending => Access::Pending,
            LanAccessState::Blocked => Access::Refused,
        }
    }

    /// The state `ip` is in without recording a request, for the setup page.
    pub fn state_of(&self, ip: IpAddr) -> Option<LanAccessState> {
        let ip = ip.to_canonical();
        if ip.is_loopback() {
            return Some(LanAccessState::Allowed);
        }
        self.devices.lock().unwrap().get(&ip).map(|d| d.state)
    }

    /// The name a device on the network goes by, if it has been seen.
    pub fn name_of(&self, ip: IpAddr) -> Option<String> {
        self.devices.lock().unwrap().get(&ip.to_canonical()).map(|d| d.name.clone())
    }

    /// Allow or block a device the proxy has seen. `false` when it has not
    /// (LAN mode was turned off since, say).
    pub fn set_state(&self, ip: IpAddr, state: LanAccessState) -> bool {
        let found = match self.devices.lock().unwrap().get_mut(&ip.to_canonical()) {
            Some(d) => {
                d.state = state;
                true
            }
            None => false,
        };
        if found && state != LanAccessState::Allowed {
            self.revoked();
        }
        found
    }

    /// Forget a device: its next request makes it pending again.
    pub fn forget(&self, ip: IpAddr) {
        self.devices.lock().unwrap().remove(&ip.to_canonical());
        self.revoked();
    }

    /// Every device seen, pending first, then most recently seen.
    pub fn devices(&self) -> Vec<LanDevice> {
        let mut list: Vec<LanDevice> = self.devices.lock().unwrap().values().cloned().collect();
        list.sort_by(|a, b| {
            let pending = |d: &LanDevice| d.state != LanAccessState::Pending;
            pending(a).cmp(&pending(b)).then(b.last_seen.total_cmp(&a.last_seen))
        });
        list
    }
}

/// A tunnel's connection for a device on the network, cut off once that
/// device loses access.
///
/// Each request a device sends through a decrypted connection is checked on
/// its own, but a tunnel NovaProxy does not decrypt, or a WebSocket it relays,
/// is one long connection. Without this, blocking a device, forgetting it or
/// turning LAN mode off would leave those running. The check is a counter
/// read until something is revoked; then the device's state is looked up
/// once more, and the next read or write fails if it lost access.
pub struct Revocable<S> {
    inner: S,
    lan: Arc<LanAccess>,
    peer: IpAddr,
    seen: u64,
}

impl<S> Revocable<S> {
    /// `mark` is [`LanAccess::mark`] read *before* the access check that let
    /// this connection open. Taken any later, a device revoked while the
    /// connection was being made would keep it.
    pub fn new(inner: S, lan: Arc<LanAccess>, peer: IpAddr, mark: u64) -> Self {
        Self { inner, lan, peer, seen: mark }
    }

    fn check(&mut self) -> std::io::Result<()> {
        let now = self.lan.mark();
        if now == self.seen {
            return Ok(());
        }
        if self.lan.is_allowed(self.peer) {
            self.seen = now;
            return Ok(());
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "this device is no longer allowed to use NovaProxy",
        ))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Revocable<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        self.check()?;
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Revocable<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        self.check()?;
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

const UNKNOWN_DEVICE: &str = "Unknown device";

/// How much a name says, so a vague guess never replaces a better one: a
/// phone's first request may carry no `User-Agent` and its next an app's.
fn name_rank(name: &str) -> u8 {
    match name {
        UNKNOWN_DEVICE => 0,
        "Apple device" | "Android device" | "Windows PC" | "Mac" | "Linux PC" => 1,
        "iPhone" | "iPad" => 2,
        _ => 3,
    }
}

/// A short name for the device behind a `User-Agent`.
///
/// Browsers, system HTTP stacks and apps all phrase it differently, so this
/// recognises the common shapes and falls back to the platform:
///
/// * `Mozilla/5.0 (Linux; Android 14; Pixel 7) …` and Dalvik's
///   `Dalvik/2.1.0 (Linux; U; Android 13; SM-S918B Build/TP1A…)` name the model.
///   Chrome's reduced agent says `K` instead, which names nothing.
/// * `Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) …`
/// * `MyApp/1.0 CFNetwork/1410.0.3 Darwin/22.6.0`: an Apple app, model unknown.
/// * `okhttp/4.12.0`: an Android app, model unknown.
pub fn device_name(ua: &str) -> String {
    if ua.contains("iPhone") {
        return "iPhone".into();
    }
    if ua.contains("iPad") {
        return "iPad".into();
    }
    if let Some(i) = ua.find("Android") {
        let model = ua[i..]
            .split(';')
            .nth(1)
            .map(|m| m.split(')').next().unwrap_or("").split(" Build/").next().unwrap_or("").trim())
            .filter(|m| !m.is_empty() && *m != "K" && *m != "wv");
        return match model {
            Some(m) => format!("Android · {m}"),
            None => "Android device".into(),
        };
    }
    if ua.contains("CFNetwork") || ua.contains("Darwin/") {
        return "Apple device".into();
    }
    if ua.starts_with("okhttp/") || ua.starts_with("Dalvik/") {
        return "Android device".into();
    }
    if ua.contains("Windows NT") {
        return "Windows PC".into();
    }
    if ua.contains("Macintosh") {
        return "Mac".into();
    }
    if ua.contains("Linux") {
        return "Linux PC".into();
    }
    UNKNOWN_DEVICE.into()
}

/// The IPv4 addresses a device on the network could reach this computer on,
/// the default route's first. Loopback and link-local addresses are left out:
/// no other device can use them.
pub fn local_addresses() -> Vec<LanAddress> {
    let primary = primary_ipv4();
    let mut out: Vec<LanAddress> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|iface| match iface.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() => {
                Some(LanAddress { ip: ip.to_string(), interface: iface.name.clone(), primary: Some(ip) == primary })
            }
            _ => None,
        })
        .collect();
    out.sort_by_key(|a| !a.primary);
    out.dedup_by(|a, b| a.ip == b.ip);
    out
}

/// The address the default route leaves from. Connecting a UDP socket sends
/// nothing; it only makes the OS pick the route, whose source we read back.
fn primary_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn loopback_is_always_allowed_and_never_listed() {
        let lan = LanAccess::new();
        assert_eq!(lan.check(ip("127.0.0.1"), None), Access::Allowed);
        assert_eq!(lan.check(ip("::1"), None), Access::Allowed);
        assert_eq!(lan.check(ip("::ffff:127.0.0.1"), None), Access::Allowed);
        assert!(lan.devices().is_empty());
    }

    #[test]
    fn off_refuses_every_other_address_without_recording_it() {
        let lan = LanAccess::new();
        assert_eq!(lan.check(ip("192.168.1.20"), None), Access::Refused);
        assert!(lan.devices().is_empty());
    }

    #[test]
    fn a_new_device_waits_until_allowed() {
        let lan = LanAccess::new();
        lan.set_enabled(true);
        let phone = ip("192.168.1.20");
        assert_eq!(lan.check(phone, None), Access::Pending);
        assert_eq!(lan.check(phone, None), Access::Pending);
        assert_eq!(lan.devices()[0].requests, 2);
        assert!(lan.set_state(phone, LanAccessState::Allowed));
        assert_eq!(lan.check(phone, None), Access::Allowed);
        assert!(lan.set_state(phone, LanAccessState::Blocked));
        assert_eq!(lan.check(phone, None), Access::Refused);
        lan.forget(phone);
        assert_eq!(lan.check(phone, None), Access::Pending);
    }

    #[test]
    fn ipv4_mapped_addresses_are_the_same_device() {
        let lan = LanAccess::new();
        lan.set_enabled(true);
        lan.check(ip("::ffff:192.168.1.20"), None);
        assert!(lan.set_state(ip("192.168.1.20"), LanAccessState::Allowed));
        assert_eq!(lan.check(ip("::ffff:192.168.1.20"), None), Access::Allowed);
    }

    #[test]
    fn turning_off_forgets_every_device() {
        let lan = LanAccess::new();
        lan.set_enabled(true);
        let phone = ip("10.0.0.5");
        lan.check(phone, None);
        lan.set_state(phone, LanAccessState::Allowed);
        lan.set_enabled(false);
        lan.set_enabled(true);
        assert_eq!(lan.check(phone, None), Access::Pending);
    }

    #[test]
    fn allowing_an_unseen_device_fails() {
        let lan = LanAccess::new();
        lan.set_enabled(true);
        assert!(!lan.set_state(ip("10.0.0.9"), LanAccessState::Allowed));
    }

    #[test]
    fn pending_list_is_bounded() {
        let lan = LanAccess::new();
        lan.set_enabled(true);
        for i in 0..(MAX_PENDING as u8 + 10) {
            lan.check(IpAddr::V4(Ipv4Addr::new(10, 0, 1, i)), None);
        }
        assert_eq!(lan.devices().len(), MAX_PENDING);
    }

    #[test]
    fn a_better_name_replaces_a_vaguer_one_but_not_the_reverse() {
        let lan = LanAccess::new();
        lan.set_enabled(true);
        let phone = ip("10.0.0.5");
        lan.check(phone, None);
        assert_eq!(lan.devices()[0].name, "Unknown device");
        lan.check(phone, Some("okhttp/4.12.0"));
        assert_eq!(lan.devices()[0].name, "Android device");
        lan.check(phone, Some("Mozilla/5.0 (Linux; Android 14; Pixel 7) AppleWebKit/537.36"));
        assert_eq!(lan.devices()[0].name, "Android · Pixel 7");
        lan.check(phone, Some("okhttp/4.12.0"));
        assert_eq!(lan.devices()[0].name, "Android · Pixel 7");
    }

    #[test]
    fn names_from_common_user_agents() {
        let cases = [
            ("Mozilla/5.0 (Linux; Android 14; Pixel 7) AppleWebKit/537.36 Chrome/120 Mobile", "Android · Pixel 7"),
            ("Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 Chrome/131 Mobile", "Android device"),
            ("Dalvik/2.1.0 (Linux; U; Android 13; SM-S918B Build/TP1A.220624.014)", "Android · SM-S918B"),
            ("Mozilla/5.0 (Linux; Android 13; wv) AppleWebKit/537.36", "Android device"),
            ("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15", "iPhone"),
            ("Mozilla/5.0 (iPad; CPU OS 17_0 like Mac OS X)", "iPad"),
            ("MyApp/1.0 CFNetwork/1410.0.3 Darwin/22.6.0", "Apple device"),
            ("okhttp/4.12.0", "Android device"),
            ("Mozilla/5.0 (Windows NT 10.0; Win64; x64)", "Windows PC"),
            ("curl/8.4.0", "Unknown device"),
        ];
        for (ua, want) in cases {
            assert_eq!(device_name(ua), want, "{ua}");
        }
    }

    #[tokio::test]
    async fn a_tunnel_stops_once_its_device_loses_access() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let lan = Arc::new(LanAccess::new());
        lan.set_enabled(true);
        let phone = ip("192.168.1.20");
        lan.check(phone, None);
        lan.set_state(phone, LanAccessState::Allowed);

        let (a, mut b) = tokio::io::duplex(64);
        let mut tunnel = Revocable::new(a, lan.clone(), phone, lan.mark());
        tunnel.write_all(b"one").await.unwrap();
        let mut buf = [0u8; 3];
        b.read_exact(&mut buf).await.unwrap();
        // Another device being blocked does not touch this one.
        lan.check(ip("192.168.1.21"), None);
        lan.set_state(ip("192.168.1.21"), LanAccessState::Blocked);
        tunnel.write_all(b"two").await.unwrap();

        lan.set_state(phone, LanAccessState::Blocked);
        let err = tunnel.write_all(b"three").await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionAborted);
        assert!(tunnel.read(&mut buf).await.is_err());
    }

    #[tokio::test]
    async fn access_revoked_while_the_connection_was_opening_still_counts() {
        use tokio::io::AsyncWriteExt;
        let lan = Arc::new(LanAccess::new());
        lan.set_enabled(true);
        let phone = ip("192.168.1.20");
        lan.check(phone, None);
        lan.set_state(phone, LanAccessState::Allowed);
        // Checked and allowed; blocked while the upstream connection opens.
        let mark = lan.mark();
        assert!(lan.is_allowed(phone));
        lan.set_state(phone, LanAccessState::Blocked);
        let (a, _b) = tokio::io::duplex(64);
        let mut tunnel = Revocable::new(a, lan.clone(), phone, mark);
        assert!(tunnel.write_all(b"x").await.is_err());
    }

    #[tokio::test]
    async fn turning_lan_mode_off_stops_every_device_tunnel() {
        use tokio::io::AsyncWriteExt;
        let lan = Arc::new(LanAccess::new());
        lan.set_enabled(true);
        let phone = ip("192.168.1.20");
        lan.check(phone, None);
        lan.set_state(phone, LanAccessState::Allowed);
        let (a, _b) = tokio::io::duplex(64);
        let mut tunnel = Revocable::new(a, lan.clone(), phone, lan.mark());
        lan.set_enabled(false);
        assert!(tunnel.write_all(b"x").await.is_err());
    }

    #[test]
    fn local_addresses_skip_loopback() {
        for a in local_addresses() {
            assert!(!a.ip.starts_with("127."), "{a:?}");
        }
    }
}
