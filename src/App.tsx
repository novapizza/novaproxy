import { useEffect, useMemo, useRef, useState } from "react";
import {
  api,
  Channel,
  type Flow,
  type CaStatus,
  type Rule,
  type RuleKind,
  type Interception,
  type Header,
  type NetworkConditions,
  type TlsScope,
  type Routing,
  type McpStatus,
  type HelperStatus,
  type UpdateProgress,
  type InsightReport,
  type InsightRule,
} from "./api";
import type { Insight } from "./bindings/Insight";
import {
  INITIAL_UPDATE_STATE,
  afterCheck,
  afterProgress,
  canAct as canActOnUpdate,
  progressPercent,
  updateSummary,
  type UpdateState,
} from "./update";
import { MAX_FLOWS, useStore, withoutBodies } from "./store";
import { switchSystemProxy } from "./systemProxy";
import { FLUSH_MS, StreamQueue, type StreamBatch } from "./streamQueue";
import { takeRenderTimes } from "./perf";
import { exportSession, exportHar, exportReport, importSession, type ExportSet } from "./session";
import { hostTable, reportMarkdown, summarize } from "./report";
import { scopeOf } from "./scope";
import type { StatusClass } from "./classify";
import {
  buildPredicate,
  describeFilter,
  applyFilter,
  EMPTY_FILTER,
  isFiltering,
  isNarrowing,
  withFilterEdit,
  toastDuration,
  type FlowFilter,
  type ShowToast,
  type ToastKind,
} from "./filter";
import { Brandmark } from "./Brandmark";
import { Icon, type IconName } from "./icons";
import { formatRate, SPARK_WINDOW_MS, throughputRate, throughputSeries } from "./stats";
import { methodClass } from "./badges";
import { buildCurl, withRequestBody } from "./inspector/curl";
import { FlowsSection, type FlowsHandle } from "./flows/FlowsSection";
import { useShortcuts } from "./useShortcuts";
import { ShortcutsDialog } from "./ShortcutsDialog";
import { WhatsNewDialog } from "./WhatsNewDialog";
import { shouldShowWhatsNew } from "./changelog";
import { formatChord, shortcut } from "./shortcuts";
import { trustHint, trustLabel } from "./trust";
import { launchDecision } from "./onboarding";
import { Coachmark, OnboardingWizard, type CoachTarget } from "./Walkthrough";
import { loadPrefs, savePrefs, type Prefs } from "./prefs";
import { InsightsSection } from "./InsightsSection";
import { TlsFailuresCard } from "./TlsFailuresCard";
import { RoutingSettings, upstreamLabel } from "./RoutingSettings";
import { LaunchCard } from "./LaunchCard";
import { DevicesSettings } from "./DevicesSettings";
import { visibleInterval } from "./visibleInterval";
import {
  badge as insightBadge,
  filterForInsights,
  partition as partitionInsights,
  INSIGHT_POLL_MS,
  insightScope,
  insightsInView,
  toggleMuted,
} from "./insights";

/* ------------------------------- helpers ------------------------------- */

const num = (n: number | bigint | null | undefined) => (n == null ? 0 : Number(n));

function formatBytes(n: number | bigint) {
  const v = num(n);
  if (!v) return "—";
  if (v < 1024) return `${v} B`;
  if (v < 1024 * 1024) return `${(v / 1024).toFixed(1)} KB`;
  return `${(v / 1024 / 1024).toFixed(2)} MB`;
}


type Section = "flows" | "insights" | "rules" | "break" | "scripts" | "certs";

const RAIL: { id: Section; icon: IconName; label: string }[] = [
  { id: "flows", icon: "activity", label: "Flows" },
  { id: "insights", icon: "lightbulb", label: "Insights" },
  { id: "rules", icon: "git-branch", label: "Rules" },
  { id: "break", icon: "circle-pause", label: "Break" },
  { id: "scripts", icon: "braces", label: "Scripts" },
  { id: "certs", icon: "shield-check", label: "Certs" },
];

/** Header caption per section, so the bar always says where you are. */
const SECTION_TITLE: Record<Section, string> = {
  flows: "Traffic inspector",
  insights: "Insights",
  rules: "Rules",
  break: "Breakpoints",
  scripts: "Scripts",
  certs: "Certificate",
};

const DEFAULT_SCRIPT = `// Runs against every intercepted flow.
// Edit flow.headers, or call flow.abort() to block the request.
export function onRequest(flow) {
  flow.headers["x-nova-debug"] = "1";
  if (flow.host.includes("telemetry")) flow.abort();
}

export function onResponse(flow) {
  // flow.status, flow.headers are available here
}
`;

const RULE_KINDS: RuleKind[] = ["MapRemote", "MapLocal", "Block", "Rewrite"];
const RULE_KIND_LABEL: Record<RuleKind, string> = {
  MapRemote: "Map Remote",
  MapLocal: "Map Local",
  Block: "Block",
  Rewrite: "Rewrite",
};

/* -------------------------------- App -------------------------------- */

export function App() {
  const { flows, recording, selectedId, proxy, proxyBusy, ca, imported, setRecording, clear, select } = useStore();
  const [quitting, setQuitting] = useState(false);

  // Persisted preferences. Read once: they are defaults for this session, not a
  // live binding — flipping "default grouping" must not reshuffle the list under
  // someone who has since toggled it in the toolbar.
  const [prefs, setPrefsState] = useState<Prefs>(() => loadPrefs());
  const setPrefs = (next: Prefs) => {
    setPrefsState(next);
    savePrefs(next);
  };

  const [section, setSection] = useState<Section>("flows");
  /**
   * Everything narrowing the flows table, in one value — the tree's scope, the
   * three chip groups and the search box. One state atom rather than five: they
   * are read together on every capture frame, and a `Reset filters` that has to
   * remember to clear five setters is a bug waiting to happen.
   */
  const [filter, setFilter] = useState<FlowFilter>(EMPTY_FILTER);
  const patchFilter = (p: Partial<FlowFilter>) => setFilter((f) => withFilterEdit(f, p));
  /**
   * The table's own persisted view choices. Held in prefs rather than in state
   * because both outlive the session, and `Auto Select` is reachable from two
   * places (the status bar and Settings) that must not disagree.
   */
  const columns = prefs.columns;
  const autoSelect = prefs.autoSelect;
  /**
   * Rows marked in the table, mirrored up here because the two actions that can
   * act on more than one flow — Copy as cURL and Export as HAR — live at this
   * level. Empty means "act on the current row", which is what they did before
   * multi-select existed.
   */
  const [markedIds, setMarkedIds] = useState<string[]>([]);
  /**
   * Live divider sizes, mirrored out of prefs.
   *
   * A drag paints through this state and writes the preference once on release:
   * `setPrefs` persists, and doing that per pointer-move would write hundreds of
   * times for one drag.
   */
  const [treeWidth, setTreeWidth] = useState(prefs.treeWidth);
  const [inspectorPct, setInspectorPct] = useState(prefs.inspectorPct);
  const [requestPct, setRequestPct] = useState(prefs.requestPct);
  // Which slice of the capture the list shows, and (separately) whether
  // NovaProxy's own MCP/replay traffic is part of it.

  const [paletteOpen, setPaletteOpen] = useState(false);
  const [paletteQuery, setPaletteQuery] = useState("");
  const [palIndex, setPalIndex] = useState(0);
  const [toast, setToastState] = useState("");
  const [toastKind, setToastKind] = useState<ToastKind>("ok");
  const toastTimer = useRef<number | undefined>(undefined);
  // What the engine streamed since the last flush; a ref so clearing can empty it.
  const streamQueue = useRef(new StreamQueue(MAX_FLOWS));

  const [rules, setRulesState] = useState<Rule[]>([]);
  const [scriptSource, setScriptSource] = useState(DEFAULT_SCRIPT);
  const [scriptEnabled, setScriptEnabled] = useState(false);
  const [bpArmed, setBpArmed] = useState(false);
  const [intercept, setIntercept] = useState<Interception | null>(null);
  const [net, setNet] = useState<NetworkConditions>({ enabled: false, latency_ms: 0, down_kbps: 0 });
  const [routing, setRouting] = useState<Routing | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  // The tab Settings opens on: General, unless a device asked to connect.
  const [settingsTab, setSettingsTab] = useState<SettingsTab>("general");
  const [shortcutsOpen, setShortcutsOpen] = useState(false);
  /** What's New, open; `since` is the version that ran before an update. */
  const [whatsNew, setWhatsNew] = useState<{ since: string | null } | null>(null);
  const [mcp, setMcp] = useState<McpStatus | null>(null);
  const [helper, setHelper] = useState<HelperStatus | null>(null);
  const [update, setUpdate] = useState<UpdateState>(INITIAL_UPDATE_STATE);
  // True when Settings was opened *for* the Updates card — from the menu item,
  // which is otherwise a click that appears to do nothing, because the card sits
  // below three others. Reset when Settings is opened the ordinary way.
  const [revealUpdates, setRevealUpdates] = useState(false);
  const [restoreHidden, setRestoreHidden] = useState(false);
  /**
   * The latest anti-pattern report (see `src/insights.ts`). Read from the engine
   * while recording; from the list itself when it holds an imported session,
   * which the engine never saw. `insightsNonce` forces a re-read (Refresh).
   */
  const [insights, setInsights] = useState<InsightReport | null>(null);
  const [insightsNonce, setInsightsNonce] = useState(0);
  const insightGen = useRef<number | undefined>(undefined);
  const insightList = useRef<Flow[] | null>(null);
  const mutedInsights = useMemo(() => new Set(prefs.mutedInsights), [prefs.mutedInsights]);
  /** Whether the page narrows to the flow filter; "Show all" turns it off for the session. */
  const [insightsFollow, setInsightsFollow] = useState(true);
  const pinned = useStore((s) => s.pinned);

  // First-run walkthrough. `coach` runs after it closes and points at the two
  // controls the wizard just talked about; both anchors have to be refs because
  // one of them lives two components down.
  const [onboardingOpen, setOnboardingOpen] = useState(false);
  const [coach, setCoach] = useState<CoachTarget>(null);
  // Set once the CA and helper statuses have settled. The walkthrough decides
  // from them, and deciding early would flash a wizard over a working install
  // or open it on a step that is already done.
  const [statusProbed, setStatusProbed] = useState(false);
  const recBtnRef = useRef<HTMLDivElement | null>(null);
  /**
   * Focus targets. The table anchors the walkthrough's second coachmark as well
   * as taking focus for row navigation; the two inputs are what ⌘F and ⌘⇧F
   * reach (issues/0003).
   */
  const flowsRef = useRef<FlowsHandle | null>(null);
  const flowListRef = useRef<HTMLDivElement | null>(null);
  const searchRef = useRef<HTMLInputElement | null>(null);
  const treeFilterRef = useRef<HTMLInputElement | null>(null);
  const onboardingDecided = useRef(false);

  const saveNet = (next: NetworkConditions) => {
    setNet(next);
    api.setNetworkConditions(next).catch((e) => showToast(String(e), { kind: "error" }));
  };

  /**
   * The flows to write out, with their bodies.
   *
   * The list itself keeps no body bytes (see `withoutBodies`), so an export takes
   * the engine's retained copies and falls back to the list for anything the
   * engine does not have — flows imported from a session file exist only here.
   */
  /**
   * What an export writes. The backend reads each flow (bodies included) from
   * the engine as it writes it; an imported session never reached the engine,
   * so its flows travel along whole — the list keeps those with their bodies.
   */
  function exportSet(only?: ReadonlySet<string>): ExportSet {
    const { flows, imported, pinned } = useStore.getState();
    // Marked rows first; otherwise what the table shows. Exporting all 900
    // flows while the table shows Chrome's 40 is not what "export" meant.
    const listed = only
      ? flows.filter((f) => only.has(f.id))
      : isNarrowing(filter)
      ? applyFilter(flows, filter, { pinned })
      : flows;
    return { ids: listed.map((f) => f.id), extra: imported ? listed : [] };
  }
  /** How an export's count is worded: marked rows, the shown rows, or everything. */
  const exportWhat = (n: number, marked: boolean) => {
    const kind = marked ? "marked " : isNarrowing(filter) ? "shown " : "";
    return `${n} ${kind}flow${n === 1 ? "" : "s"}`;
  };
  async function doExportSession() {
    try {
      const n = await exportSession(exportSet());
      if (n != null) showToast(`Session saved (${exportWhat(n, false)})`);
    } catch (e) { showToast(String(e), { kind: "error" }); }
  }
  async function doExportHar() {
    try {
      const wanted = markedIds.length > 0 ? new Set(markedIds) : undefined;
      const n = await exportHar(exportSet(wanted), prefs.redactHar);
      if (n != null) {
        showToast(`HAR exported (${exportWhat(n, wanted != null)}${prefs.redactHar ? ", credentials hidden" : ""})`);
      }
    } catch (e) { showToast(String(e), { kind: "error" }); }
  }
  async function doImportSession() {
    try {
      const flows = await importSession();
      if (flows) { useStore.getState().loadFlows(flows); showToast(`Imported ${flows.length} flows`); }
    } catch (e) { showToast(String(e), { kind: "error" }); }
  }

  // Persist rule edits to the backend (which updates the live engine set).
  const saveRules = (next: Rule[]) => {
    setRulesState(next);
    api.setRules(next).catch((e) => showToast(String(e), { kind: "error" }));
  };

  // Arm/disarm the breakpoint (backend is one-shot: it disarms after a hit).
  const armBreakpoint = (armed: boolean, pattern?: string) => {
    setBpArmed(armed);
    api.setBreakpoint(armed, pattern).catch((e) => showToast(String(e), { kind: "error" }));
  };

  // Clear both sides: the engine keeps its own retained flows, which the MCP
  // server reads. Clearing only the UI would leave an agent looking at traffic
  // the user believes they discarded.
  async function clearAll() {
    clear();
    // The report names flows that are about to be gone; a stale badge would
    // point at an empty table.
    setInsights(null);
    insightGen.current = undefined;
    insightList.current = null;
    streamQueue.current.discardFlows();
    try {
      await api.clearFlows();
    } catch (e) {
      showToast(String(e), { kind: "error" });
    }
  }

  const showToast: ShowToast = (t, opts) => {
    setToastState(t);
    setToastKind(opts?.kind ?? "ok");
    window.clearTimeout(toastTimer.current);
    toastTimer.current = window.setTimeout(() => setToastState(""), toastDuration(t, opts?.ms));
  };

  // Wire the streaming channel + initial status once.
  useEffect(() => {
    /**
     * The engine sends what changed about ten times a second (see `UiStream`).
     * Applying each message as it lands would still re-derive the whole list
     * that often, so messages queue here and reach the store at most every
     * `FLUSH_MS`, on an animation frame — which also means nothing is applied
     * while the window is hidden; the queue holds it, bounded, until it is not.
     */
    const queue = streamQueue.current;
    let timer = 0;
    let frame = 0;
    let last = 0;
    const perf = newPerfWindow();
    const flush = () => {
      frame = 0;
      last = performance.now();
      const { flows, ws, ws_dropped } = queue.take();
      // Snapshots first: the store drops frames of flows it does not hold.
      if (flows.length) useStore.getState().upsertFlows(flows);
      if (ws.length || ws_dropped) useStore.getState().addWsMessages(ws, ws_dropped);
      // Until the next task: the store update and the render it schedules.
      const started = last;
      setTimeout(() => {
        const ms = performance.now() - started;
        perf.flushes += 1;
        perf.flushMs += ms;
        perf.flushMaxMs = Math.max(perf.flushMaxMs, ms);
      }, 0);
    };
    const schedule = () => {
      if (timer || frame) return;
      const wait = Math.max(0, last + FLUSH_MS - performance.now());
      timer = window.setTimeout(() => {
        timer = 0;
        frame = requestAnimationFrame(flush);
      }, wait);
    };

    const channel = new Channel<StreamBatch>();
    channel.onmessage = (batch) => {
      perf.messages += 1;
      perf.flows += batch.flows.length;
      perf.frames += batch.ws.length;
      queue.push(batch);
      schedule();
    };

    // Event-loop lag: how late a 500 ms tick fires is how long the main thread
    // was busy with something else — the number behind "the app freezes".
    // Both stop while the window is hidden (see `visibleInterval`); the lag
    // clock restarts on show, or the hidden gap would read as a freeze.
    let tickAt = performance.now();
    const stopLagTimer = visibleInterval(() => {
      const now = performance.now();
      perf.lagMaxMs = Math.max(perf.lagMaxMs, now - tickAt - 500);
      tickAt = now;
    }, 500, { onShow: () => { tickAt = performance.now(); } });
    const stopPerfTimer = visibleInterval(() => {
      const st = useStore.getState();
      let held = 0;
      for (const id in st.wsMessages) held += st.wsMessages[id].length;
      const q = queue.size;
      api.logUi(
        "info",
        "perf",
        `flows=${st.flows.length} ws_frames=${held} queued=${q.flows}/${q.ws} ` +
          `messages=${perf.messages} flows_in=${perf.flows} frames_in=${perf.frames} ` +
          `flushes=${perf.flushes} flush_avg_ms=${perf.flushes ? Math.round(perf.flushMs / perf.flushes) : 0} ` +
          `flush_max_ms=${Math.round(perf.flushMaxMs)} lag_max_ms=${Math.round(perf.lagMaxMs)} ` +
          `hidden=${document.hidden} render: ${takeRenderTimes()}`,
      );
      Object.assign(perf, newPerfWindow());
    }, PERF_EVERY_MS);
    api.subscribeStream(channel);

    const bpChannel = new Channel<Interception>();
    bpChannel.onmessage = (i) => {
      setIntercept(i);
      setBpArmed(false); // one-shot: the backend disarmed on this hit
    };
    api.subscribeBreakpoints(bpChannel);

    api.proxyStatus().then((p) => useStore.getState().setProxy(p));
    // These five hydrate the UI from what the backend persisted. A failure used
    // to be swallowed outright, which showed the user default rules and an
    // empty script as though that were their configuration — the worst kind of
    // silent failure. They still must not toast (nothing is actionable during
    // launch) but they no longer vanish.
    const hydrate = (what: string) => (e: unknown) =>
      api.logUi("warn", "command", `could not load ${what}: ${String(e)}`);
    api.getRules().then(setRulesState).catch(hydrate("rules"));
    api.getScript().then((s) => { if (s.trim()) setScriptSource(s); }).catch(hydrate("script"));
    api.getNetworkConditions().then(setNet).catch(hydrate("network conditions"));
    api.getRouting().then(setRouting).catch(hydrate("connection settings"));
    api.setKeepOnTcp(prefs.keepOnTcp).catch(hydrate("HTTP/3 setting"));
    api.mcpStatus().then(setMcp).catch(hydrate("MCP status"));
    // These two together decide the walkthrough, so they are awaited as a pair
    // — a rejection still counts as settled, since a CA that cannot be read is
    // exactly the install that needs the walkthrough most.
    void Promise.allSettled([
      api.caStatus().then((c) => useStore.getState().setCa(c)),
      api.helperStatus().then(setHelper),
    ]).then(() => setStatusProbed(true));

    return () => {
      stopLagTimer();
      stopPerfTimer();
      if (timer) clearTimeout(timer);
      if (frame) cancelAnimationFrame(frame);
    };
  }, []);

  // The list drops what arrives while paused, so the engine need not send it.
  useEffect(() => {
    api.setFlowStream(recording).catch((e) =>
      api.logUi("warn", "command", `could not ${recording ? "resume" : "pause"} the flow stream: ${String(e)}`),
    );
  }, [recording]);

  // Look for a new version once, at launch. Reports only: a found update waits
  // in Settings until the user clicks install, because replacing the binary ends
  // in a relaunch that would drop whatever is being captured.
  useEffect(() => {
    if (!prefs.autoCheckUpdates) return;
    let cancelled = false;
    api
      .checkUpdate()
      .then((status) => {
        if (cancelled) return;
        setUpdate(afterCheck(status));
        if (status.available) {
          showToast(`NovaProxy ${status.version} is available — install it in Settings › General`);
        }
      })
      // A failed check at launch is not worth a toast: the network is often not
      // up yet, and the user did not ask for this. Settings shows the reason.
      .catch((e) => !cancelled && setUpdate({ ...INITIAL_UPDATE_STATE, phase: "error", error: String(e) }));
    return () => {
      cancelled = true;
    };
    // Launch-only: re-running on every pref flip would check again mid-session.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /**
   * The check the user asked for — from the card's button or from the menu.
   *
   * Distinct from the launch check above: this one shows that it is working and
   * says so when there is nothing to report, because a request with no visible
   * answer reads as a broken button.
   */
  const checkForUpdates = async () => {
    setUpdate((prev) => ({ ...prev, phase: "checking", error: null }));
    try {
      const status = await api.checkUpdate();
      setUpdate(afterCheck(status));
      if (status.configured && !status.available) showToast("NovaProxy is up to date");
    } catch (e) {
      setUpdate((prev) => ({ ...prev, phase: "error", error: String(e) }));
    }
  };

  // The native menu's "Check for Updates…". The menu only asks; the answer is
  // the Updates card, so Settings opens on it and the check runs from here.
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    void api
      .onMenuCheckUpdates(() => {
        setSettingsOpen(true);
        setRevealUpdates(true);
        void checkForUpdates();
      })
      .then((off) => (cancelled ? off() : (unlisten = off)))
      .catch(() => {
        // No listener means the menu item cannot reach the card. Settings still
        // has its own button, so this is a degraded menu, not a broken app.
      });
    return () => {
      cancelled = true;
      unlisten?.();
    };
    // Subscribe once: the handler only calls setters, which are stable.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // "System proxy at launch" — off unless the user asked for it, because it
  // rewrites an OS setting they depend on for working internet. Without the
  // privileged helper this is also the one path that can still raise a password
  // prompt at startup, which is why Settings says so.
  useEffect(() => {
    if (prefs.systemProxyAtLaunch !== "system") return;
    let cancelled = false;
    (async () => {
      try {
        const now = await api.proxyStatus();
        if (cancelled || now.system_proxy) return;
        const next = await switchSystemProxy(true, { followRecording: prefs.recordingFollowsProxy });
        if (next) showToast("System proxy enabled (launch default)");
      } catch (e) {
        if (!cancelled) showToast(String(e), { kind: "error" });
      }
    })();
    return () => { cancelled = true; };
  }, []);

  // Show the walkthrough to someone who has not seen it — unless their CA is
  // already trusted, which means they were using NovaProxy before this existed
  // and do not need to be taught it. That case records the flag silently rather
  // than greeting every upgrading user with a wizard.
  useEffect(() => {
    if (!statusProbed || onboardingDecided.current) return;
    onboardingDecided.current = true;
    const decision = launchDecision(prefs, useStore.getState().ca);
    if (decision === "open") openOnboarding();
    else if (decision === "mark-done") setPrefs({ ...prefs, onboardingDone: true });
    // Launch-only, and `prefs` is read once at mount by design (see above).
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [statusProbed]);

  // Walk the coachmarks forward on their own: once recording is armed the
  // "press Record" bubble has nothing left to say, and once a flow lands the
  // list has explained itself better than a bubble could.
  useEffect(() => {
    if (coach === "record" && recording) setCoach(flows.length === 0 ? "list" : null);
    else if (coach === "list" && flows.length > 0) setCoach(null);
  }, [coach, recording, flows.length]);

  // LAN mode: say when a device asks to use the proxy, once per device. It
  // waits, refused, until someone allows it, and nobody would know to look.
  const announcedDevices = useRef(new Set<string>());
  // Through a ref: `showToast` is a new function every render, and as a
  // dependency it would restart the interval before it ever fired.
  const showToastRef = useRef(showToast);
  showToastRef.current = showToast;
  useEffect(() => {
    if (!proxy.running) return;
    const check = () => void api.lanStatus().then((lan) => {
      if (!lan.enabled) {
        announcedDevices.current.clear();
        return;
      }
      for (const d of lan.devices) {
        if (d.state !== "pending" || announcedDevices.current.has(d.ip)) continue;
        announcedDevices.current.add(d.ip);
        showToastRef.current(`${d.name} (${d.ip}) wants to use NovaProxy. Allow it in Settings › Devices.`, { ms: 9000 });
      }
    }).catch(() => {});
    return visibleInterval(check, 3000, { onShow: check });
  }, [proxy.running]);

  // Refresh the captured counter while running and visible.
  useEffect(() => {
    if (!proxy.running) return;
    const refresh = () => void api.proxyStatus().then((p) => useStore.getState().setProxy(p));
    return visibleInterval(refresh, 2000, { onShow: refresh });
  }, [proxy.running]);

  // Cosmetic animations (the pulsing record dot, pending rows) pause while the
  // window is in the background: a debugging proxy spends most of its time
  // behind the app being debugged, and a redraw every frame keeps it from
  // ever looking idle to the OS.
  useEffect(() => {
    const root = document.documentElement;
    const sync = () => root.classList.toggle("app-background", !document.hasFocus());
    sync();
    window.addEventListener("blur", sync);
    window.addEventListener("focus", sync);
    return () => {
      window.removeEventListener("blur", sync);
      window.removeEventListener("focus", sync);
      root.classList.remove("app-background");
    };
  }, []);

  // The quit dialog. Shown by the backend's word only: it holds the exit
  // until the OS proxy is back, then quits by itself.
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    void api
      .onQuitProgress(() => setQuitting(true))
      .then((off) => (cancelled ? off() : (unlisten = off)))
      .catch(() => {
        // No dialog then; the quit still waits for the restore and exits.
      });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, []);

  async function toggleProxy() {
    try {
      const next = await switchSystemProxy(!proxy.system_proxy, {
        followRecording: prefs.recordingFollowsProxy,
      });
      // Null: a change was already running and this click was dropped.
      if (!next) return;
      showToast(next.system_proxy ? "System proxy enabled" : "System proxy disabled");
    } catch (e) {
      showToast(String(e), { kind: "error" });
    }
  }

  // Put back settings a previous session left behind. Deliberately a button and
  // not something the app does by itself: without the helper the OS asks for a
  // password, and that dialog should never appear unasked.
  async function restorePrevious() {
    try {
      useStore.getState().setProxy(await api.restoreSystemProxy());
      showToast("Previous proxy settings restored");
    } catch (e) {
      showToast(String(e), { kind: "error" });
    }
  }

  async function resendSelected() {
    if (!selected) return showToast("No flow selected");
    api.trackUi("ui.flow.action", "resend");
    try {
      await api.resendFlow(selected);
      showToast("Request resent through the proxy");
    } catch (e) {
      showToast(String(e), { kind: "error" });
    }
  }

  const selected = useMemo(() => flows.find((f) => f.id === selectedId) ?? null, [flows, selectedId]);

  /**
   * The flows an action should act on: the marked rows if there are any,
   * otherwise the current one. Marking is additive to the old behaviour rather
   * than a mode — nothing has to be marked for the actions to work.
   */
  function actionTargets(): Flow[] {
    if (markedIds.length === 0) return selected ? [selected] : [];
    const byId = new Map(flows.map((f) => [f.id, f]));
    return markedIds.map((id) => byId.get(id)).filter((f): f is Flow => f != null);
  }

  async function copyCurl() {
    const targets = actionTargets();
    if (targets.length === 0) return showToast("No flow selected");
    api.trackUi("ui.flow.action", "copy_curl");
    // The list holds no body bytes, so the request body is fetched before the
    // command is written out — a cURL without its `--data` is not the request.
    const cmds = await Promise.all(targets.map(async (f) => buildCurl(await withRequestBody(f))));
    await api.copyText(cmds.join("\n\n"));
    showToast(targets.length === 1 ? "cURL copied to clipboard" : `${targets.length} cURLs copied`);
  }

  /* command palette */
  /** True when the type group holds exactly the MCP chip — what the palette toggles. */
  const mcpOnly = filter.type.size === 1 && filter.type.has("mcp");

  const commands: { id: string; icon: IconName; label: string; kbd?: string; run: () => void }[] = useMemo(
    () => [
      { id: "rec", icon: recording ? "circle-pause" : "circle-dot", label: recording ? "Pause capture" : "Resume capture", run: () => setRecording(!recording) },
      { id: "clear", icon: "eraser", label: "Clear all flows", run: () => void clearAll() },
      { id: "proxy", icon: "power", label: proxy.system_proxy ? "Disable system proxy" : "Enable system proxy", run: () => void toggleProxy() },
      { id: "resend", icon: "repeat", label: "Resend selected flow", run: () => void resendSelected() },
      { id: "curl", icon: "copy", label: "Copy selected as cURL", kbd: "↵", run: () => void copyCurl() },
      { id: "save", icon: "download", label: isNarrowing(filter) ? "Save shown flows as a session (.nova)" : "Save session (.nova)", run: () => void doExportSession() },
      { id: "open", icon: "upload", label: "Open session (.nova)", run: () => void doImportSession() },
      { id: "har", icon: "file-down", label: markedIds.length > 0 ? "Export marked flows as HAR" : isNarrowing(filter) ? "Export shown flows as HAR" : "Export as HAR", run: () => void doExportHar() },
      { id: "mcponly", icon: "plug", label: mcpOnly ? "Show all traffic (clear MCP filter)" : "Show only MCP traffic", run: () => { patchFilter({ type: mcpOnly ? new Set() : new Set(["mcp"]) }); goSection("flows"); } },
      { id: "bp", icon: "circle-pause", label: "Arm breakpoint on next request", run: () => { armBreakpoint(true); goSection("break"); showToast("Breakpoint armed"); } },
      { id: "insights", icon: "lightbulb", label: "Open Insights", run: () => goSection("insights") },
      { id: "rules", icon: "git-branch", label: "Open Rules", run: () => goSection("rules") },
      { id: "scripts", icon: "braces", label: "Open Scripts", run: () => goSection("scripts") },
      { id: "certs", icon: "shield-check", label: "Open Certificate", run: () => goSection("certs") },
      { id: "devices", icon: "users", label: "Set up a phone, emulator or simulator", run: () => { setSettingsTab("devices"); openSettings(); } },
      { id: "walkthrough", icon: "play", label: "Show the getting-started walkthrough", run: () => { setSettingsOpen(false); setCoach(null); openOnboarding(); } },
      { id: "whats-new", icon: "info", label: "What's new in NovaProxy", run: () => setWhatsNew({ since: null }) },
    ],
    [recording, proxy.running, proxy.system_proxy, mcpOnly, selected, filter, markedIds, pinned],
  );
  const palFiltered = useMemo(() => {
    const q = paletteQuery.toLowerCase();
    return commands.filter((c) => c.label.toLowerCase().includes(q));
  }, [commands, paletteQuery]);

  /* usage counting — one wrapper per thing worth counting, so the tracking
     lives in a single place instead of at every click that reaches it. Only
     fixed identifiers are ever passed; see `api.trackUi`. */
  const goSection = (id: Section) => { setSection(id); api.trackUi("ui.section", id); };
  const openSettings = () => { setSettingsOpen(true); setRevealUpdates(false); api.trackUi("ui.settings.open"); };
  const openOnboarding = () => { setOnboardingOpen(true); api.trackUi("ui.onboarding", "open"); };

  const openPalette = () => { setPaletteOpen(true); setPaletteQuery(""); setPalIndex(0); api.trackUi("ui.palette.open"); };
  const closePalette = () => setPaletteOpen(false);
  const runCommand = (c: (typeof commands)[number]) => { setPaletteOpen(false); setTimeout(() => c.run(), 0); };

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      // Only the palette's own navigation lives here. Opening it is a chord like
      // any other and belongs to the registry (`src/shortcuts.ts`); this listener
      // exists because ↑/↓/↵ mean something different while the palette is up.
      if (!paletteOpen) return;
      if (e.key === "Escape") { e.preventDefault(); closePalette(); }
      else if (e.key === "ArrowDown") { e.preventDefault(); setPalIndex((i) => Math.min(palFiltered.length - 1, i + 1)); }
      else if (e.key === "ArrowUp") { e.preventDefault(); setPalIndex((i) => Math.max(0, i - 1)); }
      else if (e.key === "Enter") { e.preventDefault(); const c = palFiltered[palIndex]; if (c) runCommand(c); }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [paletteOpen, palFiltered, palIndex]);

  /**
   * Every global chord, in one place, reading its keys from the registry.
   *
   * A modal swallows the lot: while Settings or the palette is up, ⌘1 must not
   * change the section behind it.
   */
  useShortcuts(
    {
      palette: () => (paletteOpen ? closePalette() : openPalette()),
      clear: () => void clearAll(),
      settings: openSettings,
      record: () => setRecording(!recording),
      "section.flows": () => goSection("flows"),
      "section.rules": () => goSection("rules"),
      "section.break": () => goSection("break"),
      "section.scripts": () => goSection("scripts"),
      "section.certs": () => goSection("certs"),
      "session.save": () => void doExportSession(),
      "session.open": () => void doImportSession(),
      "session.har": () => void doExportHar(),
      "filter.search": () => { goSection("flows"); searchRef.current?.focus(); },
      "filter.tree": () => { goSection("flows"); treeFilterRef.current?.focus(); },
      "filter.toggle": () => {
        patchFilter({ enabled: !filter.enabled });
        showToast(filter.enabled ? "Filters off" : "Filters on");
      },
      "tree.toggle": () => setPrefs({ ...prefs, treeHidden: !prefs.treeHidden }),
      "filter.newClause": () => { goSection("flows"); flowsRef.current?.addClause(); },
      "filter.removeClause": () => flowsRef.current?.removeClause(),
      "flow.resend": () => void resendSelected(),
      "flow.curl": copyCurl,
      "row.selectAll": () => flowsRef.current?.markAll(),
      "pane.prevTab": () => flowsRef.current?.paneTab(-1),
      "pane.nextTab": () => flowsRef.current?.paneTab(1),
      "pane.switch": () => flowsRef.current?.switchPane(),
      "pane.collapse": () => flowsRef.current?.toggleCollapse(),
    },
    { modalOpen: paletteOpen || settingsOpen || shortcutsOpen || whatsNew != null || onboardingOpen || intercept != null },
  );

  /**
   * Escape closes whatever is on top.
   *
   * Separate from `useShortcuts`, which stops dispatching while a modal is open —
   * that is the rule that keeps ⌘1 from moving the section behind a dialog, and
   * this is the one exception to it.
   */
  useEffect(() => {
    if (!(settingsOpen || shortcutsOpen || whatsNew)) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      if (whatsNew) setWhatsNew(null);
      else if (shortcutsOpen) setShortcutsOpen(false);
      else setSettingsOpen(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [settingsOpen, shortcutsOpen, whatsNew]);

  /** The menu's ⌘/ item, which the OS consumes before the webview sees it. */
  useEffect(() => {
    const un = api.onMenuShortcuts(() => setShortcutsOpen(true));
    return () => void un.then((f) => f());
  }, []);

  /** Help › What's New. */
  useEffect(() => {
    const un = api.onMenuWhatsNew(() => setWhatsNew({ since: null }));
    return () => void un.then((f) => f());
  }, []);

  /**
   * The first launch after an update opens What's New by itself, once. The
   * version is recorded on every launch, so a fresh install (which gets the
   * walkthrough instead) does not see it on its second run.
   */
  useEffect(() => {
    const before = prefs.lastSeenVersion;
    if (before === __APP_VERSION__) return;
    if (shouldShowWhatsNew(before, __APP_VERSION__, prefs.onboardingDone)) setWhatsNew({ since: before });
    setPrefs({ ...prefs, lastSeenVersion: __APP_VERSION__ });
    // Launch only: `prefs` is read once here on purpose.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /**
   * Keep the insight report current.
   *
   * Polled rather than pushed: the engine caches the report until the flow store
   * changes and answers `null` for "nothing new", so a tick costs one IPC call,
   * and the poll interval doubles as the debounce that keeps cards from
   * reshuffling on every capture frame. While paused nothing is re-read — the
   * list is frozen too, and a report ahead of it would name flows it does not
   * show — unless Refresh asks.
   */
  useEffect(() => {
    let cancelled = false;
    async function tick() {
      if (document.hidden) return;
      try {
        if (imported) {
          const list = useStore.getState().flows;
          if (list === insightList.current) return;
          insightList.current = list;
          const report = await api.analyzeFlows(list.map(withoutBodies));
          if (!cancelled) setInsights(report);
        } else {
          const report = await api.getInsights(insightGen.current);
          if (report && !cancelled) {
            insightGen.current = report.generation;
            setInsights(report);
          }
        }
      } catch (e) {
        // The next tick retries; a toast every three seconds would be worse
        // than a report that is a few seconds old.
        api.logUi("warn", "command", `insights: ${e}`);
      }
    }
    if (recording || imported || insightsNonce > 0) void tick();
    // An imported list keeps being watched even while paused, so opening a
    // second session is picked up; the identity check makes an idle tick free.
    if (!recording && !imported) return () => { cancelled = true; };
    const stop = visibleInterval(() => void tick(), INSIGHT_POLL_MS, { onShow: () => void tick() });
    return () => { cancelled = true; stop(); };
  }, [recording, imported, insightsNonce]);

  /**
   * The findings the current flow filter leaves in view. Recomputed when the
   * report or the filter changes, not per capture frame: the report itself only
   * moves every few seconds, and that is when new flows can join a finding.
   */
  const insightFilter = useMemo(() => filterForInsights(filter), [filter]);
  const filterSet = insightFilter.enabled && isFiltering(insightFilter);
  const followingFilter = insightsFollow && filterSet;
  const viewed = useMemo(
    () =>
      followingFilter
        ? insightsInView(insights, useStore.getState().flows, buildPredicate(insightFilter, { pinned }))
        : { report: insights, inView: new Map<string, number>(), hidden: 0 },
    [insights, insightFilter, pinned, followingFilter],
  );
  // The badge counts what the page would show, so the two never disagree.
  const railBadge = insightBadge(viewed.report, mutedInsights);

  /**
   * The flows the traffic report describes: what the findings follow — the
   * filter, or everything when the page shows all — and never NovaProxy's own
   * traffic unless the filter asks for it. Only computed while the page is
   * open; the list changes every capture frame and nothing else reads this.
   */
  const reportFlows = useMemo(() => {
    if (section !== "insights") return [];
    const f = followingFilter ? insightFilter : { ...EMPTY_FILTER, includeInternal: filter.includeInternal };
    return flows.filter(buildPredicate(f, { pinned }));
  }, [section, flows, followingFilter, insightFilter, filter.includeInternal, pinned]);
  const reportSummary = useMemo(() => summarize(reportFlows), [reportFlows]);
  const reportHosts = useMemo(() => hostTable(reportFlows), [reportFlows]);

  async function doExportReport() {
    const { shown, muted } = partitionInsights(viewed.report, mutedInsights);
    const markdown = reportMarkdown({
      scope: followingFilter ? describeFilter(insightFilter) : "all traffic",
      generatedAt: new Date(),
      summary: reportSummary,
      insights: shown,
      mutedCount: muted.length,
      hosts: reportHosts,
    });
    try {
      if (await exportReport(markdown)) showToast("Report exported");
    } catch (e) { showToast(String(e), { kind: "error" }); }
  }
  const openFlowFromReport = (f: Flow) => { select(f.id); goSection("flows"); };
  const statusFromReport = (c: StatusClass) => { patchFilter({ status: new Set([c]), enabled: true }); goSection("flows"); };
  const hostFromReport = (app: string, host: string) => {
    patchFilter({ scope: scopeOf([app], [host]), enabled: true });
    goSection("flows");
  };

  const showInsightFlows = (i: Insight) => {
    patchFilter({ scope: insightScope(i), enabled: true });
    goSection("flows");
    api.trackUi("ui.insight.show", i.rule as InsightRule);
  };
  const toggleInsightMute = (i: Insight) => {
    const wasMuted = mutedInsights.has(i.id);
    setPrefs({ ...prefs, mutedInsights: toggleMuted(prefs.mutedInsights, i.id) });
    api.trackUi(wasMuted ? "ui.insight.unmute" : "ui.insight.mute", i.rule as InsightRule);
  };

  const hostCount = useMemo(() => new Set(flows.map((f) => f.host)).size, [flows]);

  /**
   * Throughput for the status bar.
   *
   * Recomputed when the capture changes rather than on a timer: an idle proxy
   * should not repaint this once a second forever. It lives in the status bar
   * because the flows section spends its height on rows (design.md §3).
   */
  const throughput = useMemo(
    () => formatRate(throughputRate(throughputSeries(flows, Date.now()), SPARK_WINDOW_MS)),
    [flows],
  );


  return (
    <div className="nova">
      <div className="body">
        {/* rail */}
        <div className="rail">
          <Brandmark className="rail-logo" />
          {RAIL.map((r) => (
            <div
              key={r.id}
              className={`rail-item ${section === r.id ? "active" : ""}`}
              title={r.label}
              onClick={() => goSection(r.id)}
            >
              <span className="icon"><Icon name={r.icon} size={19} /></span>
              <span className="label">{r.label}</span>
              {r.id === "insights" && railBadge && (
                <span className={`rail-badge ${railBadge.severity.toLowerCase()}`}>
                  {railBadge.count > 99 ? "99+" : railBadge.count}
                </span>
              )}
            </div>
          ))}
          <div className="spacer" />
          <div className="rail-gear" title="Settings" onClick={openSettings}>
            <Icon name="settings" size={18} />
          </div>
        </div>

        {/* content */}
        <div className="content">
          {/* header */}
          <div className="toolbar">
            <div className="hd-name">
              <div className="hd-title">{SECTION_TITLE[section]}</div>
              <div className="hd-sub">
                default workspace · {proxy.running ? `${proxy.host}:${proxy.port}` : "not running"}
              </div>
            </div>
            <div className="tool-sep" />
            <div
              ref={recBtnRef}
              className={`tool-btn rec-btn ${recording ? "on" : ""}`}
              onClick={() => setRecording(!recording)}
            >
              <span className="rec-dot" />
              {recording ? "Recording" : "Paused"}
            </div>
            <div className="tool-btn" onClick={() => void clearAll()}>
              <Icon name="eraser" />
              Clear
            </div>
            <div className="spacer" />
            <div className="cmd-btn" onClick={openPalette}>
              <Icon name="command" size={13} />
              <span>Commands</span>
              <span className="kbd">{formatChord(shortcut("palette").chord).join("")}</span>
            </div>
            <div
              className={`proxy-toggle ${proxyBusy ? "busy" : ""}`}
              role="switch"
              aria-checked={proxy.system_proxy}
              aria-busy={proxyBusy}
              title={proxyBusy ? "Changing the system proxy…" : undefined}
              onClick={() => void toggleProxy()}
            >
              <span>
                {proxyBusy ? (proxy.system_proxy ? "Turning off…" : "Turning on…") : "System proxy"}
              </span>
              <span className={`switch sm ${proxy.system_proxy ? "on" : ""} ${proxyBusy ? "busy" : ""}`}>
                <span className="knob">{proxyBusy && <span className="spinner" />}</span>
              </span>
            </div>
          </div>

          {proxy.pending_restore && !restoreHidden && (
            <div className="restore-bar">
              <span className="rb-icon"><Icon name="triangle-alert" size={15} /></span>
              <span>
                Your system proxy still points at NovaProxy from a session that ended
                unexpectedly{helper?.supported && !helper.running ? " — restoring it needs your password once" : ""}.
              </span>
              <span className="spacer" />
              <button className="tool-btn" onClick={() => void restorePrevious()}>Restore settings</button>
              <span className="rb-x" title="Dismiss" onClick={() => setRestoreHidden(true)}>
                <Icon name="x" size={15} />
              </span>
            </div>
          )}

          {section === "flows" && (
            <FlowsSection
              ref={flowsRef}
              treeHidden={prefs.treeHidden}
              setColumns={(c) => setPrefs({ ...prefs, columns: c })}
              widths={prefs.columnWidths}
              setWidths={(w) => setPrefs({ ...prefs, columnWidths: w })}
              onMarked={setMarkedIds}
              treeWidth={treeWidth}
              setTreeWidth={setTreeWidth}
              commitTreeWidth={(px) => { setTreeWidth(px); setPrefs({ ...prefs, treeWidth: px }); }}
              inspectorPct={inspectorPct}
              setInspectorPct={setInspectorPct}
              commitInspectorPct={(p) => { setInspectorPct(p); setPrefs({ ...prefs, inspectorPct: p }); }}
              requestPct={requestPct}
              setRequestPct={setRequestPct}
              commitRequestPct={(p) => { setRequestPct(p); setPrefs({ ...prefs, requestPct: p }); }}
              saved={prefs.savedFilters}
              setSaved={(sf) => setPrefs({ ...prefs, savedFilters: sf })}
              savedScopes={prefs.savedScopes}
              setSavedScopes={(ss) => setPrefs({ ...prefs, savedScopes: ss })}
              flows={flows}
              filter={filter}
              patch={patchFilter}
              reset={() => setFilter(EMPTY_FILTER)}
              columns={columns}
              recording={recording}
              selected={selected}
              select={select}
              autoSelect={autoSelect}
              onResend={() => void resendSelected()}
              onCopyCurl={copyCurl}
              showToast={showToast}
              track={(ev, name) => api.trackUi(ev, name as Parameters<typeof api.trackUi>[1])}
              searchRef={searchRef}
              treeFilterRef={treeFilterRef}
              tableRef={flowListRef}
            />
          )}
          {section === "insights" && (
            <InsightsSection
              report={viewed.report}
              summary={reportSummary}
              hosts={reportHosts}
              onExport={() => void doExportReport()}
              onSelectFlow={openFlowFromReport}
              onStatus={statusFromReport}
              onHost={hostFromReport}
              inView={viewed.inView}
              filterNote={followingFilter ? { label: describeFilter(insightFilter), hidden: viewed.hidden } : null}
              canFollow={!insightsFollow && filterSet}
              onFollow={setInsightsFollow}
              recording={recording}
              imported={imported}
              muted={mutedInsights}
              onToggleMute={toggleInsightMute}
              onShowFlows={showInsightFlows}
              onRefresh={() => {
                // A Refresh after an import re-reads the list even if it did not change.
                insightList.current = null;
                setInsightsNonce((n) => n + 1);
              }}
            />
          )}
          {section === "rules" && <RulesSection rules={rules} saveRules={saveRules} />}
          {section === "break" && <BreakSection armed={bpArmed} onArm={armBreakpoint} />}
          {section === "scripts" && (
            <ScriptsSection
              source={scriptSource}
              setSource={setScriptSource}
              enabled={scriptEnabled}
              onApply={(src, en) => {
                setScriptEnabled(en);
                api.setScript(src, en)
                  .then(() => showToast(en ? "Script applied & enabled" : "Script saved (disabled)"))
                  .catch((e) => showToast(String(e), { kind: "error" }));
              }}
            />
          )}
          {section === "certs" && <CertsSection ca={ca} showToast={showToast} />}
        </div>
      </div>

      {/* status bar */}
      <div className="statusbar">
        <span className={`live ${recording && proxy.running ? "on" : ""}`}>
          {!proxy.running ? "stopped" : recording ? "recording" : "paused"}
        </span>
        <span>{flows.length} flows · {hostCount} hosts</span>
        <span
          className={`autosel ${autoSelect ? "on" : ""}`}
          title="Keep the newest row selected as it arrives"
          onClick={() => setPrefs({ ...prefs, autoSelect: !autoSelect })}
        >
          <Icon name={autoSelect ? "circle-dot" : "circle"} size={11} />
          Auto Select
        </span>
        <span className="spacer" />
        <span title="Throughput over the last minute">{throughput}</span>
        <span title="Where NovaProxy sends traffic (Settings › Network)">{upstreamLabel(routing)}</span>
        <span className={ca?.trusted ? "foot-ok" : "foot-warn"}>CA {ca?.trusted ? "trusted" : "not installed"}</span>
        <span>{proxy.running ? `${proxy.host}:${proxy.port}` : "127.0.0.1:9090"}</span>
      </div>

      {/* command palette */}
      {paletteOpen && (
        <>
          <div className="scrim" onClick={closePalette} />
          <div className="palette">
            <div className="palette-input">
              <span className="glyph"><Icon name="search" size={15} /></span>
              <input
                autoFocus
                value={paletteQuery}
                onChange={(e) => { setPaletteQuery(e.target.value); setPalIndex(0); }}
                placeholder="Type a command…"
              />
              <span className="esc">ESC</span>
            </div>
            <div className="palette-list">
              {palFiltered.length === 0 && (
                <div className="palette-empty">No command matches “{paletteQuery}”</div>
              )}
              {palFiltered.map((c, i) => (
                <button
                  key={c.id}
                  className={`palette-item ${i === palIndex ? "active" : ""}`}
                  onMouseEnter={() => setPalIndex(i)}
                  onClick={() => runCommand(c)}
                >
                  <span className="picon"><Icon name={c.icon} size={15} /></span>
                  <span className="plabel">{c.label}</span>
                  {c.kbd && <span className="pkbd">{c.kbd}</span>}
                </button>
              ))}
            </div>
          </div>
        </>
      )}

      {/* keyboard shortcuts */}
      {shortcutsOpen && <ShortcutsDialog onClose={() => setShortcutsOpen(false)} />}

      {/* what's new */}
      {whatsNew && (
        <WhatsNewDialog current={__APP_VERSION__} since={whatsNew.since} onClose={() => setWhatsNew(null)} />
      )}
      {quitting && (
        <div className="scrim modal-scrim quit-scrim">
          <div className="modal quit-modal" role="alertdialog" aria-busy="true" aria-labelledby="quit-title">
            <div className="modal-body">
              <div className="quit-row">
                <span className="spinner lg" />
                <div>
                  <h2 id="quit-title">Turning off the system proxy…</h2>
                  <p>
                    Putting your network settings back the way they were. NovaProxy quits as soon
                    as that is done — usually about a second.
                  </p>
                </div>
              </div>
            </div>
          </div>
        </div>
      )}

      {/* settings modal */}
      {settingsOpen && (
        <SettingsModal
          port={proxy.port ?? 9090} proxyRunning={proxy.running} ca={ca}
          net={net} setNet={saveNet}
          mcp={mcp} setMcp={setMcp}
          helper={helper} setHelper={setHelper}
          update={update} setUpdate={setUpdate}
          onCheckUpdates={checkForUpdates} revealUpdates={revealUpdates}
          prefs={prefs} setPrefs={setPrefs}
          showToast={showToast}
          onRoutingSaved={setRouting}
          initialTab={settingsTab}
          onClose={() => { setSettingsOpen(false); setSettingsTab("general"); }}
          onWalkthrough={() => { setSettingsOpen(false); setCoach(null); openOnboarding(); }}
        />
      )}

      {/* intercept modal (paused at breakpoint) */}
      {intercept && (
        <InterceptModal
          interception={intercept}
          onResume={(cont, headers) => {
            api.resumeBreakpoint(intercept.id, cont, headers).catch((e) => showToast(String(e), { kind: "error" }));
            setIntercept(null);
            showToast(cont ? "Request continued" : "Request aborted");
          }}
        />
      )}

      {/* first-run walkthrough */}
      {onboardingOpen && (
        <OnboardingWizard
          helper={helper} setHelper={setHelper}
          ca={ca} proxy={proxy}
          recording={recording} flowCount={flows.length}
          setRecording={setRecording}
          showToast={showToast}
          onDismiss={(withCoach) => {
            setOnboardingOpen(false);
            // Whether they got to the end of it is the only interesting thing
            // about a walkthrough, so the two exits are counted apart.
            api.trackUi("ui.onboarding", prefs.onboardingDone ? "done" : "skip");
            if (!prefs.onboardingDone) setPrefs({ ...prefs, onboardingDone: true });
            // Only coach someone who still has nothing captured — pointing at an
            // empty list is help; pointing at a full one is noise.
            if (withCoach && flows.length === 0) setCoach(recording ? "list" : "record");
          }}
        />
      )}

      {/* walkthrough coachmarks — no scrim: the point is that the control below
          them stays clickable */}
      {coach === "record" && !recording && (
        <Coachmark
          anchor={recBtnRef}
          text="Capture is paused. Press here and NovaProxy starts recording what your apps request."
          cta="Got it"
          onDismiss={() => setCoach(null)}
        />
      )}
      {coach === "list" && flows.length === 0 && (
        <Coachmark
          anchor={flowListRef}
          placement="right"
          text="Requests land here as they happen. Click one to read its headers, body and timings."
          cta="Got it"
          onDismiss={() => setCoach(null)}
        />
      )}

      {/* toast */}
      {toast && (
        <div className={`toast ${toastKind}`}>
          <span className="mark">
            <Icon name={toastKind === "error" ? "triangle-alert" : "check"} size={16} />
          </span>
          {toast}
        </div>
      )}
    </div>
  );
}

/* ------------------------------ flows section ------------------------------ */

/* ------------------------------ rules section ------------------------------ */

function RulesSection({ rules, saveRules }: { rules: Rule[]; saveRules: (r: Rule[]) => void }) {
  function addRule() {
    const id = "r" + Date.now();
    saveRules([
      ...rules,
      {
        id, enabled: true, kind: "MapRemote", name: "new rule",
        pattern: "https://api.example.com/*",
        target: "https://staging.example.com",
        header_name: null, header_value: null,
      },
    ]);
  }
  const update = (id: string, patch: Partial<Rule>) =>
    saveRules(rules.map((r) => (r.id === id ? { ...r, ...patch } : r)));
  const del = (id: string) => saveRules(rules.filter((r) => r.id !== id));

  return (
    <div className="page">
      <div className="page-inner w720">
        <div className="page-head">
          <h2 className="page-title">Rules</h2>
          <div className="btn-primary" onClick={addRule}>
            <Icon name="plus" />
            New rule
          </div>
        </div>
        <p className="page-sub">
          Map Remote, Map Local, Block and header Rewrite are applied to matching live traffic.
          Patterns match <span className="mono">scheme://host/path</span> with <span className="mono">*</span> wildcards.
        </p>
        {rules.length === 0 && <p className="page-sub">No rules yet — add one to reshape traffic.</p>}
        {rules.map((r) => (
          <div className="rule" key={r.id}>
            <div className="rule-head">
              <span className={`switch ${r.enabled ? "on" : ""}`} onClick={() => update(r.id, { enabled: !r.enabled })}><span className="knob" /></span>
              <select className="rule-kind" value={r.kind} onChange={(e) => update(r.id, { kind: e.target.value as RuleKind })}>
                {RULE_KINDS.map((k) => <option key={k} value={k}>{RULE_KIND_LABEL[k]}</option>)}
              </select>
              <input className="rule-name-input" value={r.name} onChange={(e) => update(r.id, { name: e.target.value })} placeholder="rule name" />
              <span className="spacer" />
              <span className="rule-del" title="Delete rule" onClick={() => del(r.id)}><Icon name="trash-2" size={15} /></span>
            </div>
            <div className="rule-body">
              <div className="rule-field">
                <div className="k">Match URL</div>
                <input className="rule-input" value={r.pattern} onChange={(e) => update(r.id, { pattern: e.target.value })} placeholder="https://host/path/*" />
              </div>
              {r.kind === "MapRemote" && (
                <div className="rule-field">
                  <div className="k">Redirect to</div>
                  <input className="rule-input" value={r.target ?? ""} onChange={(e) => update(r.id, { target: e.target.value })} placeholder="https://other-host" />
                </div>
              )}
              {r.kind === "MapLocal" && (
                <div className="rule-field">
                  <div className="k">Serve file</div>
                  <input className="rule-input" value={r.target ?? ""} onChange={(e) => update(r.id, { target: e.target.value })} placeholder="/absolute/path/response.json" />
                </div>
              )}
              {r.kind === "Block" && (
                <div className="rule-field">
                  <div className="k">Action</div>
                  <div className="v">Respond <span className="mono">403</span> to matching requests</div>
                </div>
              )}
              {r.kind === "Rewrite" && (
                <>
                  <div className="rule-field">
                    <div className="k">Header name</div>
                    <input className="rule-input" value={r.header_name ?? ""} onChange={(e) => update(r.id, { header_name: e.target.value })} placeholder="x-debug" />
                  </div>
                  <div className="rule-field">
                    <div className="k">Header value</div>
                    <input className="rule-input" value={r.header_value ?? ""} onChange={(e) => update(r.id, { header_value: e.target.value })} placeholder="true" />
                  </div>
                </>
              )}
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

/* ------------------------------ breakpoints section ------------------------------ */

function BreakSection({ armed, onArm }: { armed: boolean; onArm: (armed: boolean, pattern?: string) => void }) {
  const [pattern, setPattern] = useState("*");
  return (
    <div className="page">
      <div className="page-inner w720">
        <h2 className="page-title">Breakpoints</h2>
        <p className="page-sub">
          Arm a breakpoint to pause the next request whose URL matches the glob below, mid-flight,
          so you can edit its headers and continue — or abort it.
        </p>
        <div className="bp-card">
          <div className={`bp-icon ${armed ? "armed" : ""}`}><Icon name="circle-pause" size={21} /></div>
          <div style={{ flex: 1 }}>
            <div className="t">{armed ? "Breakpoint armed" : "Breakpoint idle"}</div>
            <div className="s">
              {armed
                ? "The next matching request will pause for inspection."
                : "Arm to intercept the next matching request."}
            </div>
          </div>
          <div
            className={`btn-primary ${armed ? "cyan" : ""}`}
            onClick={() => onArm(!armed, pattern)}
          >
            {armed ? "Disarm" : "Arm breakpoint"}
          </div>
        </div>
        <div className="rule-field" style={{ marginTop: 14 }}>
          <div className="k">Match URL</div>
          <input
            className="rule-input"
            value={pattern}
            onChange={(e) => setPattern(e.target.value)}
            placeholder="* (all) or https://api.example.com/*"
            disabled={armed}
          />
        </div>
      </div>
    </div>
  );
}

/* ------------------------------ intercept modal ------------------------------ */

function InterceptModal({
  interception,
  onResume,
}: {
  interception: Interception;
  onResume: (cont: boolean, headers: Header[]) => void;
}) {
  const initial = interception.request_headers.map((h) => `${h.name}: ${h.value}`).join("\n");
  const [text, setText] = useState(initial);

  const parseHeaders = (): Header[] =>
    text
      .split("\n")
      .map((line) => {
        const idx = line.indexOf(":");
        if (idx === -1) return null;
        return { name: line.slice(0, idx).trim(), value: line.slice(idx + 1).trim() };
      })
      .filter((h): h is Header => !!h && h.name.length > 0);

  return (
    <>
      <div className="scrim modal-scrim" />
      <div className="intercept">
        <div className="intercept-head">
          <span className="bp-dot" />
          Request paused at breakpoint
        </div>
        <div className="intercept-url">
          <span className={`badge ${methodClass(interception.method)}`}>{interception.method}</span>
          <span className="u mono">{interception.url}</span>
        </div>
        <div className="sec-label">Edit request headers</div>
        <textarea
          className="intercept-headers"
          value={text}
          onChange={(e) => setText(e.target.value)}
          spellCheck={false}
        />
        <div className="intercept-actions">
          <div className="btn-neutral danger" onClick={() => onResume(false, [])}>Abort</div>
          <div className="btn-primary" onClick={() => onResume(true, parseHeaders())}>Continue<Icon name="arrow-right" size={13} /></div>
        </div>
      </div>
    </>
  );
}

/* ------------------------------ scripts section ------------------------------ */

function ScriptsSection({
  source,
  setSource,
  enabled,
  onApply,
}: {
  source: string;
  setSource: (s: string) => void;
  enabled: boolean;
  onApply: (source: string, enabled: boolean) => void;
}) {
  return (
    <div className="page">
      <div className="page-inner w820">
        <div className="page-head">
          <h2 className="page-title">Scripts</h2>
          <div className="page-head-actions">
            <span className="script-toggle" onClick={() => onApply(source, !enabled)}>
              <span className={`switch ${enabled ? "on" : ""}`}><span className="knob" /></span>
              {enabled ? "Enabled" : "Disabled"}
            </span>
            <div className="btn-primary cyan" onClick={() => onApply(source, enabled)}>Save &amp; apply</div>
          </div>
        </div>
        <p className="page-sub">
          A QuickJS sandbox runs these hooks against every intercepted flow.{" "}
          <span className="accent">onRequest(flow)</span> / <span className="accent">onResponse(flow)</span> — edit{" "}
          <span className="mono">flow.headers</span> or call <span className="mono">flow.abort()</span>.
        </p>
        <div className="editor">
          <div className="editor-tab">
            <span className="icon"><Icon name="file-code" /></span>
            tamper.js
          </div>
          <textarea
            className="editor-area"
            value={source}
            onChange={(e) => setSource(e.target.value)}
            spellCheck={false}
          />
        </div>
      </div>
    </div>
  );
}

/* ------------------------------ certificate section ------------------------------ */

function CertsSection({ ca, showToast }: { ca: CaStatus | null; showToast: ShowToast }) {
  const [busy, setBusy] = useState<string | null>(null);
  // Bumped when a failure is turned into an exclude entry, so the scope card
  // shows it.
  const [scopeVersion, setScopeVersion] = useState(0);
  const setCa = useStore.getState().setCa;

  async function run(kind: "install" | "install-all" | "uninstall" | "regen") {
    setBusy(kind);
    try {
      const next =
        kind === "install" ? await api.installCa()
        : kind === "install-all" ? await api.installCa(true)
        : kind === "uninstall" ? await api.uninstallCa()
        : await api.regenerateCa();
      setCa(next);
      showToast(
        kind === "install" ? "Certificate installed & trusted for your user"
        : kind === "install-all" ? "Certificate installed & trusted for all users"
        : kind === "uninstall" ? "Certificate removed"
        : "Root CA regenerated",
      );
    } catch (e) {
      showToast(String(e), { kind: "error" });
    } finally {
      setBusy(null);
    }
  }

  const trusted = !!ca?.trusted;
  const status = trustLabel(ca);

  return (
    <div className="page">
      <div className="page-inner w640">
        <h2 className="page-title">Certificate</h2>
        <p className="page-sub">NovaProxy uses a locally-generated root CA to decrypt HTTPS. Install &amp; trust it to inspect TLS traffic.</p>
        <div className="cert-card">
          {!ca ? (
            <div className="s">Certificate authority not initialized.</div>
          ) : (
            <>
              <div className="cert-row">
                <div className={`cert-icon ${trusted ? "trusted" : ""}`}><Icon name="shield-check" size={24} /></div>
                <div style={{ flex: 1 }}>
                  <div className="cert-name">{ca.subject || "NovaProxy Root CA"}</div>
                  <div className="cert-fp">SHA-256 · {ca.fingerprint}</div>
                </div>
                <span className={`cert-status ${status.kind}`}>{status.text}</span>
              </div>
              <div className="cert-meta">
                <div><div className="k">Path</div><div className="v">{ca.cert_path}</div></div>
              </div>
              <div className="cert-actions">
                {!trusted ? (
                  <>
                    <div className="btn-primary" onClick={() => !busy && run("install")}><Icon name="shield-check" />{busy === "install" ? "Installing…" : "Install & trust"}</div>
                    <div className="btn-neutral" onClick={() => !busy && run("install-all")}><Icon name="users" />{busy === "install-all" ? "Installing…" : "Install for all users"}</div>
                  </>
                ) : (
                  <>
                    <div className="btn-primary red" onClick={() => !busy && run("uninstall")}><Icon name="trash-2" />{busy === "uninstall" ? "Removing…" : "Remove certificate"}</div>
                    {!ca.trusted_system && (
                      <div className="btn-neutral" onClick={() => !busy && run("install-all")}><Icon name="users" />{busy === "install-all" ? "Installing…" : "Also trust for all users"}</div>
                    )}
                  </>
                )}
                <div className="btn-neutral" onClick={() => { void api.copyText(ca.cert_path); showToast("Certificate path copied"); }}><Icon name="download" />Export .pem</div>
                <div className="btn-neutral" onClick={() => !busy && run("regen")}><Icon name="refresh-cw" />{busy === "regen" ? "Regenerating…" : "Regenerate CA"}</div>
              </div>
              <div className="cert-hint">{trustHint(ca)}</div>
            </>
          )}
        </div>

        <TlsScopeCard showToast={showToast} version={scopeVersion} />
        <TlsFailuresCard showToast={showToast} onExcluded={() => setScopeVersion((v) => v + 1)} />
      </div>
    </div>
  );
}

function TlsScopeCard({ showToast, version }: { showToast: ShowToast; version: number }) {
  const [scope, setScope] = useState<TlsScope | null>(null);
  const [dirty, setDirty] = useState(false);

  useEffect(() => {
    // Reloaded when another card changed the scope; unsaved edits win.
    if (dirty) return;
    api.getTlsScope()
      .then(setScope)
      .catch((e) => api.logUi("warn", "command", `could not load TLS scope: ${String(e)}`));
    // eslint-disable-next-line react-hooks/exhaustive-deps -- `dirty` only guards a reload
  }, [version]);

  if (!scope) return null;

  const update = (patch: Partial<TlsScope>) => {
    setScope({ ...scope, ...patch });
    setDirty(true);
  };

  const save = () => {
    // One host glob per line while editing; trim + drop blanks on save.
    const clean = (lines: string[]) => lines.map((s) => s.trim()).filter(Boolean);
    const cleaned: TlsScope = {
      ...scope,
      include: clean(scope.include),
      exclude: clean(scope.exclude),
    };
    setScope(cleaned);
    api.setTlsScope(cleaned).then(() => { setDirty(false); showToast("SSL proxying scope saved"); }).catch((e) => showToast(String(e), { kind: "error" }));
  };

  return (
    <div className="cert-card" style={{ marginTop: 16 }}>
      <div className="sec-label meta">
        SSL Proxying scope
        {dirty && <span className="copy" onClick={save}>Save</span>}
      </div>
      <p className="page-sub">
        Hosts that pin certificates or require client certs can't be decrypted — tunnel them so the app keeps working.
      </p>
      <div className="scope-toggle" onClick={() => update({ intercept_all: !scope.intercept_all })}>
        <span className={`switch sm ${scope.intercept_all ? "on" : ""}`}><span className="knob" /></span>
        <span>{scope.intercept_all ? "Decrypt all HTTPS, except the hosts below" : "Decrypt only the hosts below"}</span>
      </div>
      <div className="scope-toggle" onClick={() => update({ auto_passthrough: !scope.auto_passthrough })}>
        <span className={`switch sm ${scope.auto_passthrough ? "on" : ""}`}><span className="knob" /></span>
        <span>Tunnel hosts automatically when an app rejects the certificate</span>
      </div>
      {!scope.intercept_all && (
        <>
          <div className="sec-label">Decrypt only these — one host glob per line</div>
          <textarea
            className="intercept-headers"
            value={scope.include.join("\n")}
            onChange={(e) => update({ include: e.target.value.split("\n") })}
            placeholder={"api.example.com\n*.mysite.dev"}
            spellCheck={false}
          />
        </>
      )}
      <div className="sec-label">
        {scope.intercept_all ? "Tunnel (don't decrypt) — one host glob per line" : "Never decrypt, even if listed above"}
      </div>
      <textarea
        className="intercept-headers"
        value={scope.exclude.join("\n")}
        onChange={(e) => update({ exclude: e.target.value.split("\n") })}
        placeholder={"*.apple.com\npinned.example.com"}
        spellCheck={false}
      />
      {dirty && (
        <div className="cert-actions">
          <div className="btn-primary" onClick={save}>Save scope</div>
        </div>
      )}
    </div>
  );
}

/* ------------------------------ settings modal ------------------------------ */

type SettingsTab = "general" | "network" | "devices" | "mcp" | "setup";

const SETTINGS_TABS: { id: SettingsTab; label: string }[] = [
  { id: "general", label: "General" },
  { id: "network", label: "Network" },
  { id: "devices", label: "Devices" },
  { id: "mcp", label: "MCP" },
  { id: "setup", label: "Getting started" },
];

function SettingsModal({
  port, proxyRunning, ca, net, setNet, mcp, setMcp,
  helper, setHelper, update, setUpdate, onCheckUpdates, revealUpdates,
  prefs, setPrefs, showToast, onRoutingSaved, initialTab, onClose, onWalkthrough,
}: {
  port: number;
  proxyRunning: boolean;
  ca: CaStatus | null;
  net: NetworkConditions;
  setNet: (n: NetworkConditions) => void;
  mcp: McpStatus | null;
  setMcp: (m: McpStatus) => void;
  helper: HelperStatus | null;
  setHelper: (h: HelperStatus) => void;
  update: UpdateState;
  setUpdate: (u: UpdateState) => void;
  /** Run a check on demand; owned by App so the menu can run the same one. */
  onCheckUpdates: () => Promise<void>;
  /** Settings was opened for the Updates card — scroll it into view. */
  revealUpdates: boolean;
  prefs: Prefs;
  setPrefs: (p: Prefs) => void;
  showToast: ShowToast;
  /** The upstream proxy or bypass list was saved; the status bar shows it. */
  onRoutingSaved: (r: Routing) => void;
  initialTab: SettingsTab;
  onClose: () => void;
  /** Re-open the first-run walkthrough; closes Settings on the way. */
  onWalkthrough: () => void;
}) {
  const [tab, setTab] = useState<SettingsTab>(initialTab);
  return (
    <>
      <div className="scrim modal-scrim" onClick={onClose}>
        <div className="modal" onClick={(e) => e.stopPropagation()}>
          <div className="modal-head">
            <h2>Settings</h2>
            <span className="modal-x" title="Close" onClick={onClose}><Icon name="x" size={16} /></span>
          </div>
          <div className="modal-tabs">
            {SETTINGS_TABS.map((t) => (
              <div
                key={t.id}
                className={`mtab ${tab === t.id ? "active" : ""}`}
                onClick={() => setTab(t.id)}
              >
                {t.label}
              </div>
            ))}
          </div>
          <div className="modal-body">
          {tab === "general" && (
            <GeneralTab
              prefs={prefs} setPrefs={setPrefs}
              helper={helper} setHelper={setHelper}
              update={update} setUpdate={setUpdate}
              onCheckUpdates={onCheckUpdates} revealUpdates={revealUpdates}
              showToast={showToast}
            />
          )}

          {tab === "network" && (<>
            <RoutingSettings showToast={showToast} onSaved={onRoutingSaved} />

            <h3>HTTP/3 (QUIC)</h3>
            <div className="field-group">
              <div
                className={`switch ${prefs.keepOnTcp ? "on" : ""}`}
                onClick={() => {
                  const on = !prefs.keepOnTcp;
                  setPrefs({ ...prefs, keepOnTcp: on });
                  api.setKeepOnTcp(on).catch((e) => showToast(String(e), { kind: "error" }));
                }}
              >
                <span className="knob" />
              </div>
              <span style={{ color: "var(--text2)" }}>Keep apps on TCP</span>
            </div>
            <p>
              HTTP/3 runs over UDP (QUIC), which a proxy never sees. Browsers don&apos;t use it through
              a proxy, but servers advertise it in the <code>Alt-Svc</code> header, and an app that
              learns a host speaks HTTP/3 can later connect to it directly — and vanish from the
              capture. With this on, NovaProxy removes those advertisements on the way back; the
              Inspector still shows the header as the server sent it. Apps that ignore the system
              proxy altogether are not affected either way.
            </p>

            <h3>Network conditions</h3>
            <div className="field-group">
              <div
                className={`switch ${net.enabled ? "on" : ""}`}
                onClick={() => setNet({ ...net, enabled: !net.enabled })}
              >
                <span className="knob" />
              </div>
              <span style={{ color: "var(--text2)" }}>
                {net.enabled ? "Throttling active" : "Throttling off"}
              </span>
            </div>
            <div className="net-grid">
              <label className="net-field">
                <span className="k">Latency (ms)</span>
                <input
                  className="rule-input"
                  type="number"
                  min={0}
                  value={net.latency_ms}
                  onChange={(e) => setNet({ ...net, latency_ms: Math.max(0, +e.target.value || 0) })}
                />
              </label>
              <label className="net-field">
                <span className="k">Downlink (kbps, 0 = ∞)</span>
                <input
                  className="rule-input"
                  type="number"
                  min={0}
                  value={net.down_kbps}
                  onChange={(e) => setNet({ ...net, down_kbps: Math.max(0, +e.target.value || 0) })}
                />
              </label>
            </div>
          </>)}

          {tab === "devices" && (
            <DevicesSettings port={port} proxyRunning={proxyRunning} showToast={showToast} />
          )}

          {tab === "mcp" && (<>
            <h3>MCP server</h3>
            <McpCard mcp={mcp} setMcp={setMcp} showToast={showToast} />
          </>)}

          {tab === "setup" && (<>
            <h3>Guided setup</h3>
            <p>
              The four things a new install needs — the privileged helper, a trusted root
              certificate, the system proxy, and a first captured request — in order.
            </p>
            <div className="cert-actions">
              <div className="btn-primary" onClick={onWalkthrough}>
                <Icon name="play" />Run the walkthrough
              </div>
            </div>

            <h3>1. Route traffic through the proxy</h3>
            <CodeSnippet text={`curl -x http://127.0.0.1:${port} https://example.com`} />

            <h3>2. Trust the root certificate</h3>
            <p>Open the Certs panel and click “Install &amp; trust” so HTTPS decrypts cleanly.</p>
            <CodeSnippet
              text={`export HTTP_PROXY=http://127.0.0.1:${port}
export HTTPS_PROXY=http://127.0.0.1:${port}
export NODE_EXTRA_CA_CERTS="${ca?.cert_path ?? "<ca.pem path>"}"`}
            />

            <LaunchCard running={proxyRunning} showToast={showToast} />
          </>)}
          </div>
        </div>
      </div>
    </>
  );
}

/**
 * The defaults a session starts from, plus the one piece of machinery that
 * decides whether changing the system proxy costs a password.
 */
function GeneralTab({
  prefs, setPrefs, helper, setHelper, update, setUpdate,
  onCheckUpdates, revealUpdates, showToast,
}: {
  prefs: Prefs;
  setPrefs: (p: Prefs) => void;
  helper: HelperStatus | null;
  setHelper: (h: HelperStatus) => void;
  update: UpdateState;
  setUpdate: (u: UpdateState) => void;
  onCheckUpdates: () => Promise<void>;
  revealUpdates: boolean;
  showToast: ShowToast;
}) {
  return (
    <>
      <h3>Flows table</h3>
      <div className="pref-row">
        <span className="k">Follow the tail</span>
        <span
          className={`switch sm ${prefs.autoSelect ? "on" : ""}`}
          onClick={() => setPrefs({ ...prefs, autoSelect: !prefs.autoSelect })}
        >
          <span className="knob" />
        </span>
      </div>
      <p>
        Keep the newest row selected as it arrives — the same <b>Auto Select</b> toggle the status
        bar carries, remembered across launches. Off by default: a selection that moves while you
        are reading a body is worse than one click.
      </p>

      <h3>Exports</h3>
      <div className="pref-row">
        <span className="k">Hide credentials in HAR</span>
        <span
          className={`switch sm ${prefs.redactHar ? "on" : ""}`}
          onClick={() => setPrefs({ ...prefs, redactHar: !prefs.redactHar })}
        >
          <span className="knob" />
        </span>
      </div>
      <p>
        HAR files get attached to tickets, which is how tokens leak. With this on, authorization
        headers, cookies, API keys and password or token fields read <code>[redacted]</code>.
        Saved sessions keep everything, so replays still work when you reopen them.
      </p>

      <h3>System proxy</h3>
      <div className="pref-row">
        <span className="k wide">Turn on when NovaProxy opens</span>
        <span
          className={`switch sm ${prefs.systemProxyAtLaunch === "system" ? "on" : ""}`}
          role="switch"
          aria-checked={prefs.systemProxyAtLaunch === "system"}
          onClick={() =>
            setPrefs({
              ...prefs,
              systemProxyAtLaunch: prefs.systemProxyAtLaunch === "system" ? "none" : "system",
            })
          }
        >
          <span className="knob" />
        </span>
      </div>
      <p>
        Off by default: pointing the OS at NovaProxy rewrites a setting the whole machine depends
        on for working internet, so it should be a deliberate act.
        {helper?.supported && !helper.running && (
          <> Turned on without the helper below, macOS asks for your password on every launch.</>
        )}
      </p>
      <div className="pref-row">
        <span className="k wide">Turn off when NovaProxy quits</span>
        <span className="pref-fixed">Always</span>
      </div>
      <p>
        Quitting puts your network settings back before the app closes, so nothing is left
        pointing at a proxy that is no longer running.
        {helper?.supported && !helper.running && (
          <> Without the helper this needs your password, so it is offered at the next launch
          instead.</>
        )}
      </p>
      <div className="pref-row">
        <span className="k wide">Record while the system proxy is on</span>
        <span
          className={`switch sm ${prefs.recordingFollowsProxy ? "on" : ""}`}
          role="switch"
          aria-checked={prefs.recordingFollowsProxy}
          onClick={() => setPrefs({ ...prefs, recordingFollowsProxy: !prefs.recordingFollowsProxy })}
        >
          <span className="knob" />
        </span>
      </div>
      <p>
        Turning the system proxy on starts recording and turning it off pauses it. Turn this off to
        start and pause recording yourself with the <b>Record</b> button.
      </p>

      {helper?.supported && <HelperCard helper={helper} setHelper={setHelper} showToast={showToast} />}

      <UpdateCard
        update={update} setUpdate={setUpdate}
        onCheck={onCheckUpdates} reveal={revealUpdates}
        prefs={prefs} setPrefs={setPrefs}
        showToast={showToast}
      />
    </>
  );
}

/**
 * Install (or remove) the privileged helper.
 *
 * macOS needs root to change the system proxy, and the app used to buy that
 * privilege one `osascript` prompt at a time — including during launch, when
 * recovering from an unclean exit. The helper turns that into a single prompt,
 * once, ever.
 */
function HelperCard({
  helper, setHelper, showToast,
}: {
  helper: HelperStatus;
  setHelper: (h: HelperStatus) => void;
  showToast: ShowToast;
}) {
  const [busy, setBusy] = useState(false);
  const stale = helper.running && helper.version !== helper.expected_version;

  async function run(action: "install" | "remove") {
    setBusy(true);
    try {
      const next = action === "install" ? await api.installHelper() : await api.uninstallHelper();
      setHelper(next);
      showToast(next.running ? "Helper installed — no more password prompts" : "Helper removed");
    } catch (e) {
      showToast(String(e), { kind: "error" });
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      <h3>Privileged helper</h3>
      <div className="field-group">
        <span className={`dot ${helper.running && !stale ? "ok" : "warn"}`} />
        <span style={{ color: "var(--text2)" }}>
          {busy
            ? "Working…"
            : stale
              ? `Installed, but speaks protocol ${helper.version} — reinstall to update`
              : helper.running
                ? "Installed — proxy changes apply silently"
                : "Not installed — every proxy change asks for your password"}
        </span>
      </div>
      <p>
        A small background service that applies system-proxy changes for you. Installing it costs
        one administrator password; after that, turning the proxy on or off — and putting your
        settings back after a crash — happens without a prompt.
      </p>
      <div className="cert-actions">
        {(!helper.running || stale) && (
          <div
            className={`btn-primary ${busy || !helper.installable ? "disabled" : ""}`}
            onClick={() => !busy && helper.installable && void run("install")}
          >
            {stale ? "Reinstall helper" : "Install helper"}
          </div>
        )}
        {helper.running && (
          <div className="btn-neutral" onClick={() => !busy && void run("remove")}>Remove helper</div>
        )}
      </div>
      {!helper.installable && (
        <p className="warn-note">
          No helper binary was found next to the app. In a development tree, build it first:
          <code> cargo build -p nova-helper</code>.
        </p>
      )}
    </>
  );
}

/**
 * Check for a new version, and install it.
 *
 * Installing is always a click, never automatic: replacing a binary that holds
 * a root CA and proxies the machine's traffic is not something to do behind the
 * user's back, and it ends with the window going away — a relaunch on macOS, an
 * exit into the installer on Windows — which drops the capture session either
 * way. The launch check only ever reports.
 *
 * The check itself belongs to App, because the native menu can ask for one too
 * and both routes have to end in this card rather than in two descriptions of
 * the same state.
 */
function UpdateCard({
  update, setUpdate, onCheck, reveal, prefs, setPrefs, showToast,
}: {
  update: UpdateState;
  setUpdate: (u: UpdateState) => void;
  onCheck: () => Promise<void>;
  /** Settings was opened by the menu item; bring the card to the user's eyes. */
  reveal: boolean;
  prefs: Prefs;
  setPrefs: (p: Prefs) => void;
  showToast: ShowToast;
}) {
  const pct = progressPercent(update.progress);
  const acting = !canActOnUpdate(update);
  const headingRef = useRef<HTMLHeadingElement | null>(null);

  // The card is the last of four in this tab, so opening Settings from the menu
  // would otherwise land above the fold on the thing that was just asked for.
  useEffect(() => {
    if (!reveal) return;
    headingRef.current?.scrollIntoView({ block: "start", behavior: "smooth" });
  }, [reveal]);

  async function install() {
    // A channel rather than a promise chain: the download is the one operation
    // here long enough that silence reads as a hang.
    const channel = new Channel<UpdateProgress>();
    let state: UpdateState = { ...update, phase: "downloading", progress: null, error: null };
    setUpdate(state);
    channel.onmessage = (p) => {
      state = afterProgress(state, p);
      setUpdate(state);
    };
    try {
      await api.installUpdate(channel);
      // Reached only if the process is still alive: on Windows the command
      // returns after handing off to the installer, which closes this build.
      showToast("Installer running — NovaProxy will close to finish");
    } catch (e) {
      setUpdate({ ...state, phase: "error", error: String(e) });
    }
  }

  return (
    <>
      <h3 ref={headingRef}>Updates</h3>
      <div className="field-group">
        <span
          className={`dot ${
            update.phase === "error"
              ? "warn"
              : update.phase === "available"
                ? "warn"
                : update.phase === "current"
                  ? "ok"
                  : ""
          }`}
        />
        <span style={{ color: "var(--text2)" }}>{updateSummary(update)}</span>
      </div>

      {(update.phase === "downloading" || update.phase === "installing") && (
        <div className="upd-bar" title={pct == null ? "Downloading" : `${pct}%`}>
          <div
            className={`upd-fill ${pct == null ? "indeterminate" : ""}`}
            style={pct == null ? undefined : { width: `${pct}%` }}
          />
        </div>
      )}
      {update.phase === "downloading" && update.progress?.total != null && (
        <p>
          {formatBytes(update.progress.downloaded)} of {formatBytes(update.progress.total)}
        </p>
      )}

      {update.phase === "available" && update.status?.notes && (
        <p style={{ whiteSpace: "pre-wrap" }}>{update.status.notes}</p>
      )}

      <div className="pref-row">
        <span className="k">Check at launch</span>
        <div
          className={`switch ${prefs.autoCheckUpdates ? "on" : ""}`}
          onClick={() => setPrefs({ ...prefs, autoCheckUpdates: !prefs.autoCheckUpdates })}
        >
          <span className="knob" />
        </div>
      </div>
      <p>
        A debugging proxy carries its own root CA and TLS stack, so staying current matters more
        here than in most apps. Found versions are only ever reported — installing is this card's
        button, and nothing else.
      </p>

      <div className="cert-actions">
        <div
          className={`btn-neutral ${acting ? "disabled" : ""}`}
          onClick={() => !acting && void onCheck()}
        >
          Check now
        </div>
        {update.phase === "available" && (
          <div
            className={`btn-primary ${acting ? "disabled" : ""}`}
            onClick={() => !acting && void install()}
          >
            Install {update.status?.version ?? "update"}
          </div>
        )}
      </div>

      {update.phase === "unconfigured" && (
        <p className="warn-note">
          Development builds have no update endpoint. Released builds check
          <code> latest.json</code> published alongside the installers.
        </p>
      )}
    </>
  );
}

/**
 * Enable/disable the MCP endpoint and hand the user the one command that wires
 * an agent to it. Off by default: it exposes every captured request, so turning
 * it on is a deliberate act.
 */
function McpCard({
  mcp, setMcp, showToast,
}: {
  mcp: McpStatus | null;
  setMcp: (m: McpStatus) => void;
  showToast: ShowToast;
}) {
  const [busy, setBusy] = useState(false);
  const running = !!mcp?.running;
  const port = mcp?.port ?? 9091;
  const url = mcp?.url ?? `http://127.0.0.1:${port}/`;

  const redact = mcp?.redact ?? true;

  async function run(action: () => Promise<McpStatus>, done: (m: McpStatus) => string) {
    setBusy(true);
    try {
      const next = await action();
      setMcp(next);
      showToast(done(next));
    } catch (e) {
      showToast(String(e), { kind: "error" });
    } finally {
      setBusy(false);
    }
  }
  const toggle = () =>
    run(() => api.setMcpEnabled(!running, port), (m) => (m.running ? `MCP server listening on ${m.url}` : "MCP server stopped"));
  const rotate = () => run(() => api.rotateMcpToken(), () => "New MCP token issued — update your clients");
  const toggleRedact = () =>
    run(() => api.setMcpRedact(!redact), (m) => (m.redact ? "Credentials hidden from MCP clients" : "MCP clients now see credentials"));

  return (
    <>
      <div className="field-group">
        <div className={`switch ${running ? "on" : ""}`} onClick={() => !busy && void toggle()}>
          <span className="knob" />
        </div>
        <span style={{ color: "var(--text2)" }}>
          {busy ? "Working…" : running ? `Serving on ${url}` : "Off"}
        </span>
      </div>
      <p>
        Lets Claude and other MCP clients read the traffic you have captured — list and search
        flows, inspect bodies, replay requests, set rules. Loopback only, a client needs the access
        token below, and its own calls are marked so they stay out of your flow list.
      </p>
      {running && mcp?.token && (
        <>
          <CodeSnippet text={mcpAddCommand(url, mcp.token)} />
          <div className="field-group">
            <button className="btn-neutral" disabled={busy} onClick={() => void rotate()}>New token</button>
            <span style={{ color: "var(--muted)" }}>Clients set up with the old token stop working.</span>
          </div>
        </>
      )}
      <div className="field-group">
        <div className={`switch ${redact ? "on" : ""}`} onClick={() => !busy && void toggleRedact()}>
          <span className="knob" />
        </div>
        <span style={{ color: "var(--text2)" }}>Hide credentials from AI clients</span>
      </div>
      <p>
        Authorization headers, cookies, API keys and password or token fields read{" "}
        <code>[redacted]</code> in what the client sees. Replays still send the real values.
      </p>
    </>
  );
}

/** The one command that wires Claude Code to the endpoint, token included. */
export function mcpAddCommand(url: string, token: string): string {
  return `claude mcp add --transport http novaproxy ${url} --header "Authorization: Bearer ${token}"`;
}

function CodeSnippet({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <div className="code-block">
      <pre>{text}</pre>
      <button
        className="cb-copy"
        onClick={() => { void api.copyText(text); setCopied(true); setTimeout(() => setCopied(false), 1200); }}
      >
        {copied ? "Copied" : "Copy"}
      </button>
    </div>
  );
}

/** How often the renderer writes its perf line, matching the engine's. */
const PERF_EVERY_MS = 30_000;

/** Counters for one perf line. */
function newPerfWindow() {
  return { messages: 0, flows: 0, frames: 0, flushes: 0, flushMs: 0, flushMaxMs: 0, lagMaxMs: 0 };
}
