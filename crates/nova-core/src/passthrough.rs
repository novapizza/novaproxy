//! Automatic TLS passthrough.
//!
//! An app that pins its certificate, or wants mutual TLS, rejects the leaf
//! certificate NovaProxy mints for it, and through a decrypting proxy it simply
//! stops working. Asking the user to find the host and add it to the exclude
//! list is the moment most people uninstall a debugging proxy. So when a client
//! aborts the handshake, the host is recorded here, and when the evidence says
//! "this app pins this host" the next CONNECT to it is tunneled untouched. The
//! connection that failed is already gone; the app's retry gets through.
//!
//! **The hard case is a client that does not trust NovaProxy's root at all.**
//! It rejects every host, and learning from that would quietly turn off
//! decryption for everything it touches, which would look like NovaProxy is
//! broken. A host is therefore only learned from an app that has completed at
//! least one handshake with NovaProxy's certificate, which proves it trusts the
//! root. When the app cannot be identified (Linux has no per-process
//! attribution yet), the evidence is that any client has. Failures that do not
//! qualify are still listed, marked `app_untrusting`, so the user can decide.
//!
//! Learned hosts live in memory only. Certificate pinning does not change from
//! one session to the next, but a stale entry silently hides traffic, and the
//! user can make any entry permanent with "add to passthrough" (the exclude
//! list), which is persisted.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use hudsucker::rustls::{AlertDescription, Error as TlsError};
use nova_proto::{TlsFailure, TlsFailureKind};

use crate::flow::now_ms;
use crate::rules::glob_match;

/// Hosts kept in the failure list; the oldest go first past this.
const MAX_ENTRIES: usize = 500;

/// Unexplained hang-ups before a host is learned. One can be a user closing a
/// tab mid-handshake; a second from the same host is a pattern.
const CLOSED_THRESHOLD: u32 = 2;

#[derive(Default)]
pub struct TlsFailures {
    inner: Mutex<Inner>,
    /// Some client, any client, has completed a handshake with our certificate.
    any_trusting: AtomicBool,
}

#[derive(Default)]
struct Inner {
    failures: HashMap<String, TlsFailure>,
    learned: HashSet<String>,
    /// Apps (by process name) that have completed a handshake with our
    /// certificate, so they trust NovaProxy's root.
    trusting: HashSet<String>,
}

impl TlsFailures {
    pub fn new() -> Self {
        Self::default()
    }

    /// A decrypted request arrived, so its client accepted our certificate.
    /// `client` is the key [`crate::source::client_of`] gives: an app's name,
    /// or a device's id.
    pub fn record_success(&self, client: Option<&str>) {
        self.any_trusting.store(true, Ordering::Relaxed);
        if let Some(name) = client {
            let mut inner = self.inner.lock().unwrap();
            if !inner.trusting.contains(name) {
                inner.trusting.insert(name.to_string());
            }
        }
    }

    /// Record a failed handshake. `client` is `(key, label)` from
    /// [`crate::source::client_of`]: trust is looked up by key, the label is
    /// what the list shows. `learn` is whether automatic passthrough is on.
    /// Returns whether the host is now tunneled.
    pub fn record_failure(
        &self,
        host: &str,
        port: u16,
        client: Option<(&str, &str)>,
        err: &io::Error,
        learn: bool,
    ) -> bool {
        let process = client.map(|(_, label)| label);
        let host = host.to_ascii_lowercase();
        let kind = classify(err);
        let now = now_ms();
        let any_trusting = self.any_trusting.load(Ordering::Relaxed);
        let mut inner = self.inner.lock().unwrap();
        let app_trusts = match client {
            Some((key, _)) => inner.trusting.contains(key),
            None => any_trusting,
        };

        if !inner.failures.contains_key(&host) && inner.failures.len() >= MAX_ENTRIES {
            evict_oldest(&mut inner);
        }
        let entry = inner.failures.entry(host.clone()).or_insert_with(|| TlsFailure {
            host: host.clone(),
            port,
            process: None,
            kind,
            reason: String::new(),
            count: 0,
            first_at: now,
            last_at: now,
            passthrough: false,
            app_untrusting: false,
        });
        entry.port = port;
        entry.count += 1;
        entry.last_at = now;
        entry.kind = kind;
        entry.reason = describe(err);
        if let Some(name) = process {
            entry.process = Some(name.to_string());
        }
        entry.app_untrusting = !app_trusts;

        let learned = learn && should_learn(kind, entry.count, app_trusts);
        if learned {
            entry.passthrough = true;
        }
        let passthrough = entry.passthrough;
        if learned {
            inner.learned.insert(host.clone());
            tracing::info!(host = %host, ?kind, process = ?process, "TLS handshake rejected; tunneling host from now on");
        } else {
            tracing::debug!(host = %host, ?kind, process = ?process, "TLS handshake failed");
        }
        passthrough
    }

    /// Whether `host` was learned as passthrough.
    pub fn is_learned(&self, host: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        !inner.learned.is_empty() && inner.learned.contains(&host.to_ascii_lowercase())
    }

    /// Every recorded failure, most recent first.
    pub fn list(&self) -> Vec<TlsFailure> {
        let inner = self.inner.lock().unwrap();
        let mut out: Vec<TlsFailure> = inner.failures.values().cloned().collect();
        out.sort_by(|a, b| b.last_at.total_cmp(&a.last_at));
        out
    }

    /// Forget one host: its failure entry and, if it was learned, its
    /// passthrough. Its next handshake is decrypted again.
    pub fn forget(&self, host: &str) {
        let host = host.to_ascii_lowercase();
        let mut inner = self.inner.lock().unwrap();
        inner.failures.remove(&host);
        inner.learned.remove(&host);
    }

    /// Forget everything, including which apps trust the certificate: after a
    /// new root is installed that has to be proven again.
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap();
        *inner = Inner::default();
        self.any_trusting.store(false, Ordering::Relaxed);
    }

    /// Drop entries a user has since covered with an exclude glob: they are
    /// tunneled by the scope now and need no attention.
    pub fn retain_unexcluded(&self, exclude: &[String]) {
        let mut inner = self.inner.lock().unwrap();
        inner.failures.retain(|host, _| !exclude.iter().any(|p| glob_match(p, host)));
        inner.learned.retain(|host| !exclude.iter().any(|p| glob_match(p, host)));
    }
}

fn evict_oldest(inner: &mut Inner) {
    let oldest = inner.failures.values().min_by(|a, b| a.last_at.total_cmp(&b.last_at)).map(|f| f.host.clone());
    if let Some(host) = oldest {
        inner.failures.remove(&host);
        inner.learned.remove(&host);
    }
}

/// The learning rule, on its own so it can be tested.
fn should_learn(kind: TlsFailureKind, count: u32, app_trusts: bool) -> bool {
    if !app_trusts {
        return false;
    }
    match kind {
        TlsFailureKind::CertRejected => true,
        TlsFailureKind::Closed => count >= CLOSED_THRESHOLD,
        TlsFailureKind::Other => false,
    }
}

/// What the client did, read from the error the TLS acceptor returned.
pub fn classify(err: &io::Error) -> TlsFailureKind {
    if let Some(tls) = err.get_ref().and_then(|e| e.downcast_ref::<TlsError>()) {
        return match tls {
            TlsError::AlertReceived(alert) if is_certificate_alert(*alert) => TlsFailureKind::CertRejected,
            _ => TlsFailureKind::Other,
        };
    }
    match err.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe => TlsFailureKind::Closed,
        _ => TlsFailureKind::Other,
    }
}

/// Alerts a client sends when it will not accept the server's certificate.
fn is_certificate_alert(alert: AlertDescription) -> bool {
    matches!(
        alert,
        AlertDescription::BadCertificate
            | AlertDescription::UnsupportedCertificate
            | AlertDescription::CertificateRevoked
            | AlertDescription::CertificateExpired
            | AlertDescription::CertificateUnknown
            | AlertDescription::UnknownCA
            | AlertDescription::AccessDenied
    )
}

fn describe(err: &io::Error) -> String {
    match err.get_ref().and_then(|e| e.downcast_ref::<TlsError>()) {
        Some(tls) => tls.to_string(),
        None => err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(a: AlertDescription) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, TlsError::AlertReceived(a))
    }

    fn eof() -> io::Error {
        io::Error::new(io::ErrorKind::UnexpectedEof, "tls handshake eof")
    }

    #[test]
    fn classifies_certificate_alerts_hangups_and_the_rest() {
        assert_eq!(classify(&alert(AlertDescription::UnknownCA)), TlsFailureKind::CertRejected);
        assert_eq!(classify(&alert(AlertDescription::BadCertificate)), TlsFailureKind::CertRejected);
        assert_eq!(classify(&alert(AlertDescription::HandshakeFailure)), TlsFailureKind::Other);
        assert_eq!(classify(&eof()), TlsFailureKind::Closed);
        assert_eq!(classify(&io::Error::from(io::ErrorKind::ConnectionReset)), TlsFailureKind::Closed);
        assert_eq!(classify(&io::Error::other("weird")), TlsFailureKind::Other);
    }

    #[test]
    fn a_trusting_app_rejecting_a_certificate_is_pinning_and_is_learned() {
        let f = TlsFailures::new();
        f.record_success(Some("Slack"));
        assert!(f.record_failure(
            "api.pinned.com",
            443,
            Some(("Slack", "Slack")),
            &alert(AlertDescription::UnknownCA),
            true
        ));
        assert!(f.is_learned("api.pinned.com"));
        assert!(f.is_learned("API.Pinned.com"), "hosts compare case-insensitively");
        let entry = &f.list()[0];
        assert!(entry.passthrough && !entry.app_untrusting);
        assert_eq!(entry.kind, TlsFailureKind::CertRejected);
    }

    #[test]
    fn an_app_that_never_accepted_our_certificate_is_listed_but_not_learned() {
        // The CA is not trusted by this app at all: learning would switch off
        // decryption for every host it touches.
        let f = TlsFailures::new();
        f.record_success(Some("Chrome"));
        for host in ["a.com", "b.com", "c.com"] {
            assert!(!f.record_failure(host, 443, Some(("curl", "curl")), &alert(AlertDescription::UnknownCA), true));
        }
        assert!(!f.is_learned("a.com"));
        assert_eq!(f.list().len(), 3);
        assert!(f.list().iter().all(|e| e.app_untrusting && !e.passthrough));
    }

    #[test]
    fn unidentified_apps_fall_back_to_whether_anyone_trusts_us() {
        let f = TlsFailures::new();
        assert!(!f.record_failure("x.com", 443, None, &alert(AlertDescription::UnknownCA), true));
        f.record_success(None);
        assert!(f.record_failure("y.com", 443, None, &alert(AlertDescription::UnknownCA), true));
    }

    #[test]
    fn a_single_hangup_is_not_enough_but_a_second_is() {
        let f = TlsFailures::new();
        f.record_success(Some("App"));
        assert!(!f.record_failure("h.com", 443, Some(("App", "App")), &eof(), true));
        assert!(f.record_failure("h.com", 443, Some(("App", "App")), &eof(), true));
        assert_eq!(f.list()[0].count, 2);
    }

    #[test]
    fn other_failures_and_a_switched_off_setting_never_learn() {
        let f = TlsFailures::new();
        f.record_success(Some("App"));
        for _ in 0..3 {
            assert!(!f.record_failure(
                "o.com",
                443,
                Some(("App", "App")),
                &alert(AlertDescription::HandshakeFailure),
                true
            ));
        }
        assert!(!f.record_failure("p.com", 443, Some(("App", "App")), &alert(AlertDescription::UnknownCA), false));
        assert!(!f.is_learned("o.com") && !f.is_learned("p.com"));
    }

    #[test]
    fn forget_clear_and_exclude_globs_remove_entries() {
        let f = TlsFailures::new();
        f.record_success(Some("App"));
        for host in ["a.apple.com", "b.apple.com", "c.example.com"] {
            f.record_failure(host, 443, Some(("App", "App")), &alert(AlertDescription::UnknownCA), true);
        }
        f.retain_unexcluded(&["*.apple.com".to_string()]);
        assert_eq!(f.list().len(), 1);
        assert!(!f.is_learned("a.apple.com"));
        f.forget("c.example.com");
        assert!(f.list().is_empty() && !f.is_learned("c.example.com"));

        f.record_failure("d.com", 443, Some(("App", "App")), &alert(AlertDescription::UnknownCA), true);
        f.clear();
        assert!(f.list().is_empty());
        // Trust has to be shown again after a clear.
        assert!(!f.record_failure("e.com", 443, Some(("App", "App")), &alert(AlertDescription::UnknownCA), true));
    }

    #[test]
    fn the_list_is_bounded() {
        let f = TlsFailures::new();
        for i in 0..(MAX_ENTRIES + 10) {
            f.record_failure(&format!("h{i}.com"), 443, None, &eof(), false);
        }
        assert_eq!(f.list().len(), MAX_ENTRIES);
    }

    #[test]
    fn a_device_without_the_certificate_learns_nothing_from_another_that_has_it() {
        // This computer's browser trusts the root; a phone that has not
        // installed it yet fails every handshake. Its failures must not be
        // read as pinning, or every host it touches would stop being decrypted.
        let f = TlsFailures::new();
        f.record_success(Some("Google Chrome"));
        let phone = Some(("lan:192.168.1.20", "iPhone · 192.168.1.20"));
        assert!(!f.record_failure("api.shop.dev", 443, phone, &alert(AlertDescription::UnknownCA), true));
        assert!(!f.is_learned("api.shop.dev"));
        let listed = f.list();
        assert_eq!(listed[0].process.as_deref(), Some("iPhone · 192.168.1.20"));
        assert!(listed[0].app_untrusting);
        // Once the phone has completed a handshake, its rejections count.
        f.record_success(Some("lan:192.168.1.20"));
        assert!(f.record_failure("pinned.shop.dev", 443, phone, &alert(AlertDescription::UnknownCA), true));
    }
}
