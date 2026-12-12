import { useCallback, useEffect, useState } from "react";
import { api, type TlsFailure } from "./api";
import { formatAgo } from "./format";
import type { ShowToast } from "./filter";

/** How often the list refreshes while the Certificate page is open. */
const POLL_MS = 3000;

/** One line on what happened to the host and what NovaProxy did about it. */
export function failureVerdict(f: TlsFailure): { text: string; kind: "ok" | "warn" | "muted" } {
  if (f.passthrough) return { text: "Tunneled automatically", kind: "ok" };
  if (f.app_untrusting) return { text: "App may not trust the certificate", kind: "warn" };
  if (f.kind === "closed") return { text: "Closed during handshake", kind: "muted" };
  if (f.kind === "cert_rejected") return { text: "Certificate rejected", kind: "warn" };
  return { text: "Handshake failed", kind: "muted" };
}

/**
 * Hosts whose TLS handshake failed through NovaProxy: usually an app pinning
 * its certificate. Hosts tunneled automatically are listed too, so nothing is
 * hidden from the capture without the user being able to see why.
 */
export function TlsFailuresCard({ showToast, onExcluded }: { showToast: ShowToast; onExcluded: () => void }) {
  const [failures, setFailures] = useState<TlsFailure[] | null>(null);

  const load = useCallback(() => {
    api.tlsFailures()
      .then(setFailures)
      .catch((e) => api.logUi("warn", "command", `could not load TLS failures: ${String(e)}`));
  }, []);

  useEffect(() => {
    load();
    const t = window.setInterval(() => {
      if (!document.hidden) load();
    }, POLL_MS);
    return () => window.clearInterval(t);
  }, [load]);

  const tunnel = (host: string) => {
    api.passthroughHost(host)
      .then(() => {
        showToast(`${host} will always be tunneled`);
        onExcluded();
        load();
      })
      .catch((e) => showToast(String(e), { kind: "error" }));
  };

  const forget = (host: string) => {
    api.forgetTlsFailure(host).then(load).catch((e) => showToast(String(e), { kind: "error" }));
  };

  const clear = () => {
    api.clearTlsFailures().then(load).catch((e) => showToast(String(e), { kind: "error" }));
  };

  if (!failures) return null;

  return (
    <div className="cert-card" style={{ marginTop: 16 }}>
      <div className="sec-label meta">
        Connection failures
        {failures.length > 0 && <span className="copy" onClick={clear}>Clear</span>}
      </div>
      {failures.length === 0 ? (
        <p className="page-sub">
          No failed handshakes. When an app rejects NovaProxy&apos;s certificate, the host shows up here.
        </p>
      ) : (
        <>
          <p className="page-sub">
            These apps rejected NovaProxy&apos;s certificate. That usually means certificate pinning, so the
            traffic can&apos;t be decrypted, only tunneled.
          </p>
          <div className="tlsfail-list">
            {failures.map((f) => {
              const verdict = failureVerdict(f);
              return (
                <div key={f.host} className="tlsfail-row">
                  <div className="tlsfail-main">
                    <div className="tlsfail-host">
                      {f.host}{f.port !== 443 ? `:${f.port}` : ""}
                      <span className={`tlsfail-tag ${verdict.kind}`}>{verdict.text}</span>
                    </div>
                    <div className="tlsfail-meta" title={f.reason}>
                      {f.process ?? "Unknown app"} · {f.count === 1 ? "once" : `${f.count} times`} · {formatAgo(f.last_at)} · {f.reason}
                    </div>
                  </div>
                  <div className="tlsfail-actions">
                    <div className="btn-neutral" title="Add to the tunnel list, which is saved" onClick={() => tunnel(f.host)}>Always tunnel</div>
                    <div className="btn-neutral" title={f.passthrough ? "Decrypt this host again" : "Remove from this list"} onClick={() => forget(f.host)}>
                      {f.passthrough ? "Decrypt again" : "Dismiss"}
                    </div>
                  </div>
                </div>
              );
            })}
          </div>
        </>
      )}
    </div>
  );
}
