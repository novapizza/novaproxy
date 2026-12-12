import { useEffect, useState } from "react";
import { api, type Routing } from "./api";
import type { ShowToast } from "./filter";

/** What the status bar says about where traffic goes. */
export function upstreamLabel(routing: Routing | null): string {
  const up = routing?.upstream;
  if (!up?.enabled || !up.host) return "upstream: direct";
  return `upstream: ${up.host}:${up.port}`;
}

/**
 * Settings › Network: the upstream proxy NovaProxy forwards through (a
 * corporate proxy) and the hosts it never intercepts.
 */
export function RoutingSettings({ showToast, onSaved }: { showToast: ShowToast; onSaved: (r: Routing) => void }) {
  const [routing, setRouting] = useState<Routing | null>(null);
  // The bypass list as typed: one entry per line, cleaned up on save.
  const [bypassText, setBypassText] = useState("");
  const [dirty, setDirty] = useState(false);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    api.getRouting()
      .then((r) => {
        setRouting(r);
        setBypassText(r.bypass.join("\n"));
      })
      .catch((e) => api.logUi("warn", "command", `could not load routing: ${String(e)}`));
  }, []);

  if (!routing) return null;
  const up = routing.upstream;

  const patch = (p: Partial<Routing["upstream"]>) => {
    setRouting({ ...routing, upstream: { ...up, ...p } });
    setDirty(true);
  };

  const save = () => {
    const next: Routing = { ...routing, bypass: bypassText.split("\n").map((s) => s.trim()).filter(Boolean) };
    setSaving(true);
    api.setRouting(next)
      // Read back what the backend kept: it tidies addresses and the list.
      .then(() => api.getRouting())
      .then((saved) => {
        setRouting(saved);
        setBypassText(saved.bypass.join("\n"));
        setDirty(false);
        onSaved(saved);
        showToast("Connection settings saved");
      })
      .catch((e) => showToast(String(e), { kind: "error" }))
      .finally(() => setSaving(false));
  };

  return (
    <>
      <h3>Upstream proxy</h3>
      <div className="field-group">
        <div className={`switch ${up.enabled ? "on" : ""}`} onClick={() => patch({ enabled: !up.enabled })}>
          <span className="knob" />
        </div>
        <span style={{ color: "var(--text2)" }}>
          {up.enabled ? "Forward through an upstream proxy" : "Connect to servers directly"}
        </span>
      </div>
      <p>
        On a network that only reaches the internet through a proxy (a corporate proxy, say), NovaProxy
        has to forward through it too. Everything goes through it as a <code>CONNECT</code> tunnel,
        plain HTTP included, so the proxy must allow that. Local addresses and the bypass list below always connect directly.
        Only Basic authentication is supported.
      </p>
      <div className="net-grid">
        <label className="net-field">
          <span className="k">Host</span>
          <input
            className="rule-input"
            value={up.host}
            placeholder="proxy.example.com"
            spellCheck={false}
            onChange={(e) => patch({ host: e.target.value })}
          />
        </label>
        <label className="net-field">
          <span className="k">Port</span>
          <input
            className="rule-input"
            type="number"
            min={1}
            max={65535}
            value={up.port || ""}
            placeholder="8080"
            onChange={(e) => patch({ port: Math.min(65535, Math.max(0, +e.target.value || 0)) })}
          />
        </label>
        <label className="net-field">
          <span className="k">Username (optional)</span>
          <input
            className="rule-input"
            value={up.username}
            autoComplete="off"
            spellCheck={false}
            onChange={(e) => patch({ username: e.target.value })}
          />
        </label>
        <label className="net-field">
          <span className="k">Password</span>
          <input
            className="rule-input"
            type="password"
            value={up.password}
            autoComplete="off"
            onChange={(e) => patch({ password: e.target.value })}
          />
        </label>
      </div>

      <h3>Bypass NovaProxy</h3>
      <p>
        Hosts NovaProxy leaves alone: never decrypted, never recorded, and connected to directly rather
        than through the upstream proxy. One host or glob per line, such as <code>*.internal.example</code>.
      </p>
      <textarea
        className="intercept-headers"
        value={bypassText}
        placeholder={"*.internal.example\nintranet"}
        spellCheck={false}
        onChange={(e) => {
          setBypassText(e.target.value);
          setDirty(true);
        }}
      />
      {dirty && (
        <div className="cert-actions" style={{ marginTop: 12 }}>
          <div className="btn-primary" onClick={() => !saving && save()}>{saving ? "Saving…" : "Save connection settings"}</div>
        </div>
      )}
    </>
  );
}
