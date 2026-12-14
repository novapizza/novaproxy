import { useCallback, useEffect, useState } from "react";
import { api, type AndroidDevice, type AndroidStatus, type IosSimulator, type LanDevice, type LanStatus } from "./api";
import { formatAgo } from "./format";
import type { ShowToast } from "./filter";
import { isMac } from "./shortcuts";
import { Icon } from "./icons";

/** How often the device list refreshes while this tab is open. */
const POLL_MS = 2000;

/** The tag on a LAN device row. */
export function lanDeviceTag(d: LanDevice): { text: string; kind: "ok" | "warn" | "muted" } {
  switch (d.state) {
    case "allowed": return { text: "Allowed", kind: "ok" };
    case "blocked": return { text: "Blocked", kind: "muted" };
    default: return { text: "Waiting for approval", kind: "warn" };
  }
}

/** Whether an Android device's proxy setting points at NovaProxy over adb. */
export function routedHere(d: AndroidDevice, port: number): boolean {
  return d.proxy === `127.0.0.1:${port}`;
}

/**
 * The tag on an Android device row. Routed here but no longer forwarded
 * (the cable came out, adb restarted) is the state that leaves a phone with no
 * internet, so it gets its own warning.
 */
export function androidTag(d: AndroidDevice, port: number): { text: string; kind: "ok" | "warn" | "muted" } {
  if (d.adb_state !== "device") return { text: d.adb_state, kind: "warn" };
  if (routedHere(d, port)) {
    return d.reverse
      ? { text: `Through NovaProxy · 127.0.0.1:${port}`, kind: "ok" }
      : { text: "Forwarding lost", kind: "warn" };
  }
  return d.proxy ? { text: `Proxy ${d.proxy}`, kind: "muted" } : { text: "Direct", kind: "muted" };
}

/** The setup page's address on `ip`: what the QR code holds. */
export function setupUrl(ip: string, port: number): string {
  return `http://${ip}:${port}/`;
}

/**
 * Settings › Devices: phones, emulators and simulators. LAN mode for devices
 * on the network, adb for Android emulators and USB phones, and the
 * certificate for booted iOS Simulators.
 */
export function DevicesSettings({ port, proxyRunning, showToast }: { port: number; proxyRunning: boolean; showToast: ShowToast }) {
  return (
    <>
      <LanCard proxyRunning={proxyRunning} showToast={showToast} />
      <AndroidCard port={port} showToast={showToast} />
      {isMac() && <IosSimulatorCard showToast={showToast} />}
    </>
  );
}

function LanCard({ proxyRunning, showToast }: { proxyRunning: boolean; showToast: ShowToast }) {
  const [lan, setLan] = useState<LanStatus | null>(null);
  const [busy, setBusy] = useState(false);
  // The address picked for the QR code; the primary one until changed.
  const [ip, setIp] = useState<string | null>(null);
  const [qr, setQr] = useState<string | null>(null);

  const load = useCallback(() => {
    api.lanStatus()
      .then(setLan)
      .catch((e) => api.logUi("warn", "command", `could not load LAN status: ${String(e)}`));
  }, []);

  useEffect(() => {
    load();
    const t = window.setInterval(() => {
      if (!document.hidden) load();
    }, POLL_MS);
    return () => window.clearInterval(t);
  }, [load]);

  const address = lan && (lan.addresses.find((a) => a.ip === ip) ?? lan.addresses[0]);
  const url = lan && address ? setupUrl(address.ip, lan.port) : null;

  useEffect(() => {
    if (!url || !lan?.enabled) {
      setQr(null);
      return;
    }
    let live = true;
    api.qrSvg(url).then((svg) => live && setQr(svg)).catch(() => live && setQr(null));
    return () => { live = false; };
  }, [url, lan?.enabled]);

  if (!lan) return null;

  const toggle = () => {
    if (busy) return;
    setBusy(true);
    api.setLanMode(!lan.enabled)
      .then((s) => {
        setLan(s);
        showToast(s.enabled ? "LAN mode is on" : "LAN mode is off; every device was forgotten");
      })
      .catch((e) => showToast(String(e), { kind: "error" }))
      .finally(() => setBusy(false));
  };

  const setAccess = (d: LanDevice, access: "allowed" | "blocked") => {
    api.setLanDevice(d.ip, access)
      .then((devices) => setLan({ ...lan, devices }))
      .catch((e) => showToast(String(e), { kind: "error" }));
  };

  const forget = (d: LanDevice) => {
    api.forgetLanDevice(d.ip)
      .then((devices) => setLan({ ...lan, devices }))
      .catch((e) => showToast(String(e), { kind: "error" }));
  };

  return (
    <>
      <h3>LAN mode</h3>
      <div className="field-group">
        <div className={`switch ${lan.enabled ? "on" : ""}`} role="switch" aria-checked={lan.enabled} onClick={toggle}>
          <span className="knob" />
        </div>
        <span style={{ color: "var(--text2)" }}>
          {busy ? "Switching…" : lan.enabled ? "Devices on this network can use NovaProxy" : "Only this computer can use NovaProxy"}
        </span>
      </div>
      <p>
        For a phone or tablet on the same Wi-Fi. Each device has to be allowed here before its traffic goes
        through, because anyone on the network could otherwise use NovaProxy, including to reach this
        computer&apos;s local services. LAN mode turns off when NovaProxy quits, and turning it off forgets
        every device.
      </p>

      {lan.enabled && (
        <div className="cert-card devices-lan">
          {lan.addresses.length === 0 ? (
            <p className="page-sub">This computer has no network address a device could reach. Is it on Wi-Fi?</p>
          ) : (
            <div className="devices-connect">
              {qr && (
                <img className="devices-qr" alt={`QR code for ${url}`} src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(qr)}`} />
              )}
              <div className="devices-connect-text">
                <div className="sec-label meta">On the phone</div>
                <ol>
                  <li>
                    Scan the code with the camera, or open <span className="mono">{url}</span>. The page installs
                    the certificate.
                  </li>
                  <li>
                    Set the Wi-Fi proxy to Manual: server <span className="mono">{address?.ip}</span>, port{" "}
                    <span className="mono">{lan.port}</span>.
                  </li>
                  <li>Allow the device below when it shows up.</li>
                </ol>
                {lan.addresses.length > 1 && (
                  <label className="devices-addr">
                    <span className="k">Address</span>
                    <select className="rule-input" value={address?.ip} onChange={(e) => setIp(e.target.value)}>
                      {lan.addresses.map((a) => (
                        <option key={a.ip} value={a.ip}>
                          {a.ip} · {a.interface}{a.primary ? " (default route)" : ""}
                        </option>
                      ))}
                    </select>
                  </label>
                )}
              </div>
            </div>
          )}
          {!proxyRunning && <p className="page-sub warn-text">The proxy is stopped. Start it, or devices can&apos;t connect.</p>}
          {!isMac() && (
            <p className="page-sub">
              The first time, Windows may ask whether NovaProxy can use the network. Allow it on private
              networks, or devices can&apos;t connect.
            </p>
          )}

          <div className="sec-label meta" style={{ marginTop: 14 }}>Devices</div>
          {lan.devices.length === 0 ? (
            <p className="page-sub">No device has connected yet.</p>
          ) : (
            <div className="devices-list">
              {lan.devices.map((d) => {
                const tag = lanDeviceTag(d);
                return (
                  <div key={d.ip} className="devices-row">
                    <div className="devices-main">
                      <div className="devices-name">
                        {d.name}
                        <span className={`devices-tag ${tag.kind}`}>{tag.text}</span>
                      </div>
                      <div className="devices-meta">
                        {d.ip} · {d.requests === 1 ? "1 request" : `${d.requests} requests`} · {formatAgo(d.last_seen)}
                      </div>
                    </div>
                    <div className="devices-actions">
                      {d.state !== "allowed" && <div className="btn-primary" onClick={() => setAccess(d, "allowed")}>Allow</div>}
                      {d.state !== "blocked" && <div className="btn-neutral" onClick={() => setAccess(d, "blocked")}>Block</div>}
                      <div className="btn-neutral" title="Its next request asks again" onClick={() => forget(d)}>Forget</div>
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      )}
    </>
  );
}

function AndroidCard({ port, showToast }: { port: number; showToast: ShowToast }) {
  const [status, setStatus] = useState<AndroidStatus | null>(null);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);

  const load = useCallback(() => {
    setLoading(true);
    api.androidStatus()
      .then(setStatus)
      .catch((e) => showToast(String(e), { kind: "error" }))
      .finally(() => setLoading(false));
  }, [showToast]);

  useEffect(load, [load]);

  const act = (serial: string, run: () => Promise<unknown>, done: string) => {
    setBusy(serial);
    run()
      .then(() => showToast(done, { ms: 9000 }))
      .catch((e) => showToast(String(e), { kind: "error" }))
      .finally(() => {
        setBusy(null);
        load();
      });
  };

  return (
    <>
      <h3>Android emulator or USB phone</h3>
      <p>
        Over <code>adb</code>, with no Wi-Fi setup and no approval: the device&apos;s own{" "}
        <code>127.0.0.1:{port}</code> is forwarded to this computer, and its proxy setting points there. On a
        phone, turn on USB debugging first. Chrome trusts the certificate once it is installed; apps only do
        when they opt in to user certificates, usually debug builds.
      </p>
      <div className="cert-card">
        <div className="sec-label meta">
          Devices
          <span className="copy" onClick={() => !loading && load()}>{loading ? "Looking…" : "Refresh"}</span>
        </div>
        {status && !status.adb && (
          <p className="page-sub">
            <code>adb</code> was not found. Install Android Studio, or its platform tools, or set{" "}
            <code>ANDROID_HOME</code>, then Refresh.
          </p>
        )}
        {status && status.recovered.length > 0 && (
          <div className="devices-recovered">
            <Icon name="triangle-alert" size={14} />
            <div className="devices-recovered-text">
              NovaProxy stopped unexpectedly last time while{" "}
              {status.recovered.map((r) => r.name).join(", ")}{" "}
              {status.recovered.length === 1 ? "was" : "were"} still pointed at it. Their proxy is set back to
              none, so they have internet again.
            </div>
            {status.recovered.length === 1 && (
              <div
                className="btn-neutral"
                onClick={() => {
                  const r = status.recovered[0];
                  act(r.serial, () => api.androidDismissRecovered().then(() => api.androidRoute(r.serial)), `${r.name} goes through NovaProxy again`);
                }}
              >
                Route again
              </div>
            )}
            <span
              className="copy"
              role="button"
              aria-label="Dismiss"
              onClick={() => api.androidDismissRecovered().then(load, (e) => showToast(String(e), { kind: "error" }))}
            >
              <Icon name="x" size={12} />
            </span>
          </div>
        )}
        {status?.adb && status.devices.length === 0 && (
          <p className="page-sub">No device. Start an emulator, or connect a phone with USB debugging on, then Refresh.</p>
        )}
        {status && status.devices.length > 0 && (
          <div className="devices-list">
            {status.devices.map((d) => {
              const ready = d.adb_state === "device";
              const here = routedHere(d, port);
              const lost = here && !d.reverse;
              const tag = androidTag(d, port);
              const working = busy === d.serial;
              return (
                <div key={d.serial} className="devices-row">
                  <div className="devices-main">
                    <div className="devices-name">
                      {d.name}
                      <span className={`devices-tag ${tag.kind}`}>{tag.text}</span>
                    </div>
                    <div className="devices-meta">
                      {d.emulator ? "Emulator" : "USB"} · {d.serial}
                      {d.adb_state === "unauthorized" && " · accept the debugging prompt on the phone"}
                      {lost && " · the device has no internet until you click Reconnect or Stop"}
                    </div>
                  </div>
                  {ready && (
                    <div className="devices-actions">
                      <div
                        className="btn-neutral"
                        title="Copies it to Downloads; installing it is a step on the device"
                        onClick={() => !working && act(d.serial, () => api.androidPushCert(d.serial),
                          "Certificate copied to Downloads. On the device: Settings › search “CA certificate” › Install anyway › NovaProxy-CA.crt")}
                      >
                        Copy certificate
                      </div>
                      {lost && (
                        <div className="btn-primary" onClick={() => !working && act(d.serial, () => api.androidRoute(d.serial), `${d.name} goes through NovaProxy again`)}>
                          {working ? "Working…" : "Reconnect"}
                        </div>
                      )}
                      {here ? (
                        <div className="btn-neutral" onClick={() => !working && act(d.serial, () => api.androidUnroute(d.serial), `${d.name} connects directly again`)}>
                          Stop
                        </div>
                      ) : (
                        <div className="btn-primary" onClick={() => !working && act(d.serial, () => api.androidRoute(d.serial), `${d.name} now goes through NovaProxy`)}>
                          {working ? "Working…" : "Use NovaProxy"}
                        </div>
                      )}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}
        <p className="page-sub" style={{ marginTop: 10 }}>
          Quitting NovaProxy puts the device&apos;s proxy back, and so does the next launch if NovaProxy crashes.
          If the cable comes out, the device has no internet until you reconnect it and click Reconnect or Stop, or
          run <code>adb shell settings put global http_proxy :0</code>.
        </p>
      </div>
    </>
  );
}

function IosSimulatorCard({ showToast }: { showToast: ShowToast }) {
  const [sims, setSims] = useState<IosSimulator[] | null>(null);
  const [busy, setBusy] = useState<string | null>(null);

  const load = useCallback(() => {
    api.iosSimulators().then(setSims).catch((e) => showToast(String(e), { kind: "error" }));
  }, [showToast]);

  useEffect(load, [load]);

  const install = (s: IosSimulator) => {
    setBusy(s.udid);
    api.iosSimulatorInstallCert(s.udid)
      .then(() => showToast(`Certificate installed in ${s.name}`))
      .catch((e) => showToast(String(e), { kind: "error" }))
      .finally(() => setBusy(null));
  };

  return (
    <>
      <h3>iOS Simulator</h3>
      <p>
        The Simulator uses the Mac&apos;s network settings, so the system proxy already covers it. It only needs
        the certificate, in each simulator you use.
      </p>
      <div className="cert-card">
        <div className="sec-label meta">
          Running simulators
          <span className="copy" onClick={load}>Refresh</span>
        </div>
        {sims && sims.length === 0 && <p className="page-sub">None running. Boot one from Xcode, then Refresh.</p>}
        {sims && sims.length > 0 && (
          <div className="devices-list">
            {sims.map((s) => (
              <div key={s.udid} className="devices-row">
                <div className="devices-main">
                  <div className="devices-name">{s.name}</div>
                  <div className="devices-meta">{s.runtime}</div>
                </div>
                <div className="devices-actions">
                  <div className="btn-primary" onClick={() => busy === null && install(s)}>
                    {busy === s.udid ? "Installing…" : "Install certificate"}
                  </div>
                </div>
              </div>
            ))}
          </div>
        )}
      </div>
    </>
  );
}
