import { useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { api } from "./api";
import { Icon } from "./icons";
import type { ShowToast } from "./filter";

const STORE_KEY = "nova.launch.last";

interface LastLaunch {
  program: string;
  args: string;
  chromium: boolean;
}

function loadLast(): LastLaunch {
  try {
    const raw = localStorage.getItem(STORE_KEY);
    if (raw) {
      const v = JSON.parse(raw) as Partial<LastLaunch>;
      return { program: v.program ?? "", args: v.args ?? "", chromium: !!v.chromium };
    }
  } catch {
    // A corrupt entry just means starting blank.
  }
  return { program: "", args: "", chromium: false };
}

/**
 * Split an argument line the way a shell would for the simple cases: spaces
 * separate, double or single quotes keep a value with spaces together.
 */
export function splitArgs(line: string): string[] {
  const out: string[] = [];
  let cur = "";
  let quote: '"' | "'" | null = null;
  let started = false;
  for (const ch of line) {
    if (quote) {
      if (ch === quote) quote = null;
      else cur += ch;
    } else if (ch === '"' || ch === "'") {
      quote = ch;
      started = true;
    } else if (/\s/.test(ch)) {
      if (started || cur) out.push(cur);
      cur = "";
      started = false;
    } else {
      cur += ch;
    }
  }
  if (started || cur) out.push(cur);
  return out;
}

/**
 * Settings › Getting started: start a program, or a terminal, already routed
 * through NovaProxy. For what the system proxy misses: Node CLIs, an Electron
 * app's main process, local MCP servers.
 */
export function LaunchCard({ running, showToast }: { running: boolean; showToast: ShowToast }) {
  const [last, setLast] = useState<LastLaunch>(loadLast);
  const [busy, setBusy] = useState(false);

  const update = (p: Partial<LastLaunch>) => {
    const next = { ...last, ...p };
    setLast(next);
    try {
      localStorage.setItem(STORE_KEY, JSON.stringify(next));
    } catch {
      // Not remembering the last launch is fine.
    }
  };

  const browse = async () => {
    const picked = await open({ title: "Choose a program to launch", multiple: false, directory: false });
    const path = Array.isArray(picked) ? picked[0] : picked;
    if (path) update({ program: path, chromium: last.chromium || /chrome|edge|electron|code|slack|discord|teams/i.test(path) });
  };

  const launch = () => {
    if (!last.program.trim()) return;
    setBusy(true);
    api.launchApp(last.program, splitArgs(last.args), last.chromium)
      .then((pid) => showToast(`Launched through NovaProxy (pid ${pid})`))
      .catch((e) => showToast(String(e), { kind: "error" }))
      .finally(() => setBusy(false));
  };

  const terminal = () => {
    api.openProxiedTerminal().catch((e) => showToast(String(e), { kind: "error" }));
  };

  return (
    <>
      <h3>3. Apps that ignore the system proxy</h3>
      <p>
        Node tools, an Electron app&apos;s background process and local MCP servers ignore the system proxy
        and NovaProxy&apos;s certificate. Start them from here and their traffic is captured too.
        {!running && " Start the proxy first."}
      </p>
      <div className="cert-actions">
        <div className={`btn-neutral ${running ? "" : "disabled"}`} onClick={() => running && terminal()}>
          <Icon name="command" />Open a terminal
        </div>
      </div>
      <div className="net-grid" style={{ marginTop: 14 }}>
        <label className="net-field" style={{ gridColumn: "1 / -1" }}>
          <span className="k">Program</span>
          <div style={{ display: "flex", gap: 8 }}>
            <input
              className="rule-input"
              value={last.program}
              placeholder="/Applications/Slack.app or C:\\Program Files\\App\\app.exe"
              spellCheck={false}
              onChange={(e) => update({ program: e.target.value })}
            />
            <div className="btn-neutral" onClick={() => void browse()}>Browse…</div>
          </div>
        </label>
        <label className="net-field" style={{ gridColumn: "1 / -1" }}>
          <span className="k">Arguments (optional)</span>
          <input
            className="rule-input"
            value={last.args}
            spellCheck={false}
            onChange={(e) => update({ args: e.target.value })}
          />
        </label>
      </div>
      <div className="field-group" style={{ marginTop: 12 }}>
        <div className={`switch ${last.chromium ? "on" : ""}`} onClick={() => update({ chromium: !last.chromium })}>
          <span className="knob" />
        </div>
        <span style={{ color: "var(--text2)" }}>Chrome, Edge or Electron app (adds --proxy-server, turns off QUIC)</span>
      </div>
      <div className="cert-actions" style={{ marginTop: 12 }}>
        <div
          className={`btn-primary ${running && last.program.trim() && !busy ? "" : "disabled"}`}
          onClick={() => running && !busy && launch()}
        >
          <Icon name="play" />{busy ? "Launching…" : "Launch through NovaProxy"}
        </div>
      </div>
    </>
  );
}
