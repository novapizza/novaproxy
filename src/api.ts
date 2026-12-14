import { invoke, Channel } from "@tauri-apps/api/core";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { Flow } from "./bindings/Flow";
import type { ProxyStatus } from "./bindings/ProxyStatus";
import type { CaStatus } from "./bindings/CaStatus";
import type { Rule } from "./bindings/Rule";
import type { RuleKind } from "./bindings/RuleKind";
import type { RuleHit } from "./bindings/RuleHit";
import type { FaultSettings } from "./bindings/FaultSettings";
import type { Interception } from "./bindings/Interception";
import type { Header } from "./bindings/Header";
import type { NetworkConditions } from "./bindings/NetworkConditions";
import type { BodyPreview } from "./bindings/BodyPreview";
import type { WsMessage } from "./bindings/WsMessage";
import type { TlsScope } from "./bindings/TlsScope";
import type { TlsFailure } from "./bindings/TlsFailure";
import type { Routing } from "./bindings/Routing";
import type { McpStatus } from "./bindings/McpStatus";
import type { HelperStatus } from "./bindings/HelperStatus";
import type { StreamBatch } from "./streamQueue";
import type { UpdateStatus } from "./bindings/UpdateStatus";
import type { UpdateProgress } from "./bindings/UpdateProgress";
import type { InsightReport } from "./bindings/InsightReport";
import type { LanStatus } from "./bindings/LanStatus";
import type { LanDevice } from "./bindings/LanDevice";
import type { LanAccessState } from "./bindings/LanAccessState";
import type { AndroidStatus } from "./bindings/AndroidStatus";
import type { AndroidDevice } from "./bindings/AndroidDevice";
import type { AndroidRoute } from "./bindings/AndroidRoute";
import type { FlowDevice } from "./bindings/FlowDevice";
import type { FlowDeviceKind } from "./bindings/FlowDeviceKind";
import type { IosSimulator } from "./bindings/IosSimulator";

/** Thin typed wrappers over the Tauri command surface. */
export const api = {
  /** Register the channel that receives flow snapshots and WebSocket frames, batched. */
  subscribeStream: (channel: Channel<StreamBatch>) => invoke<void>("subscribe_stream", { channel }),
  /**
   * Pause or resume flow snapshots, following the record button. The engine
   * keeps capturing; resuming sends what changed on flows the list holds.
   */
  setFlowStream: (live: boolean) => invoke<void>("set_flow_stream", { live }),
  proxyStatus: () => invoke<ProxyStatus>("proxy_status"),
  startProxy: (port?: number) => invoke<ProxyStatus>("start_proxy", { port }),
  stopProxy: () => invoke<ProxyStatus>("stop_proxy"),

  getRules: () => invoke<Rule[]>("get_rules"),
  setRules: (rules: Rule[]) => invoke<void>("set_rules", { rules }),
  /** How many requests each rule acted on since the last reset. */
  getRuleHits: () => invoke<RuleHit[]>("get_rule_hits"),
  /** Zero the counts of `ids` (every rule when omitted); re-arms `times` limits. */
  resetRuleHits: (ids?: string[]) => invoke<void>("reset_rule_hits", { ids: ids ?? null }),
  getFaultSettings: () => invoke<FaultSettings>("get_fault_settings"),
  setFaultSettings: (settings: FaultSettings) => invoke<void>("set_fault_settings", { settings }),

  getScript: () => invoke<string>("get_script"),
  setScript: (source: string, enabled: boolean) => invoke<void>("set_script", { source, enabled }),

  getNetworkConditions: () => invoke<NetworkConditions>("get_network_conditions"),
  setNetworkConditions: (net: NetworkConditions) =>
    invoke<void>("set_network_conditions", { net }),

  /** Drop every retained flow in the engine (paired with the UI's Clear). */
  clearFlows: () => invoke<void>("clear_flows"),

  /**
   * Write flows to `path` as a session (`nova`) or HAR, one at a time in the
   * backend. `ids` sets which flows and in what order; a flow in `extra` (an
   * imported session, which the engine never held) is written from there.
   * Resolves to how many flows were written.
   */
  exportFlows: (path: string, format: "nova" | "har", ids: string[], extra: Flow[], redact: boolean) =>
    invoke<number>("export_flows", { path, format, ids, extra, redact }),

  /**
   * Anti-patterns in what the engine retains. Pass the `generation` of the last
   * report to get `null` back when nothing changed since.
   */
  getInsights: (known?: number) => invoke<InsightReport | null>("get_insights", { known: known ?? null }),
  /** The same checks over flows only the list holds (an imported session). */
  analyzeFlows: (flows: Flow[]) => invoke<InsightReport>("analyze_flows", { flows }),

  /**
   * Every frame the engine holds for a socket, as previews (text cut short,
   * binary payload left out), and how many of its frames were evicted.
   */
  wsFrames: (flowId: string) => invoke<{ frames: WsMessage[]; dropped: number }>("ws_frames", { flowId }),
  /** One frame with its whole captured payload. */
  wsFrame: (flowId: string, seq: number) => invoke<WsMessage>("ws_frame", { flowId, seq }),

  /** State of the MCP endpoint that exposes captured traffic to AI tooling. */
  mcpStatus: () => invoke<McpStatus>("mcp_status"),
  /** Start or stop that endpoint; the choice is remembered across launches. */
  setMcpEnabled: (enable: boolean, port?: number) =>
    invoke<McpStatus>("set_mcp_enabled", { enable, port }),
  /** Hide (or show) credentials in what the endpoint returns. Remembered. */
  setMcpRedact: (redact: boolean) => invoke<McpStatus>("set_mcp_redact", { redact }),
  /** Issue a new access token; clients set up with the old one stop working. */
  rotateMcpToken: () => invoke<McpStatus>("rotate_mcp_token"),

  /** Strip HTTP/3 from `Alt-Svc` so apps stay on TCP (see `EngineHooks::keep_on_tcp`). */
  setKeepOnTcp: (on: boolean) => invoke<void>("set_keep_on_tcp", { on }),

  getTlsScope: () => invoke<TlsScope>("get_tls_scope"),
  setTlsScope: (scope: TlsScope) => invoke<void>("set_tls_scope", { scope }),
  /** Hosts whose TLS handshake failed through NovaProxy, most recent first. */
  tlsFailures: () => invoke<TlsFailure[]>("tls_failures"),
  /** Forget one failure; a learned host is decrypted again. */
  forgetTlsFailure: (host: string) => invoke<void>("forget_tls_failure", { host }),
  clearTlsFailures: () => invoke<void>("clear_tls_failures"),
  /** Add `host` to the exclude list (persisted); returns the new scope. */
  passthroughHost: (host: string) => invoke<TlsScope>("passthrough_host", { host }),

  /** Upstream proxy and bypass list. */
  getRouting: () => invoke<Routing>("get_routing"),
  setRouting: (routing: Routing) => invoke<void>("set_routing", { routing }),

  /** LAN mode: the proxy on the local network, for phones and tablets. */
  lanStatus: () => invoke<LanStatus>("lan_status"),
  setLanMode: (enabled: boolean) => invoke<LanStatus>("set_lan_mode", { enabled }),
  setLanDevice: (ip: string, access: LanAccessState) => invoke<LanDevice[]>("set_lan_device", { ip, access }),
  forgetLanDevice: (ip: string) => invoke<LanDevice[]>("forget_lan_device", { ip }),
  /** An SVG QR code for `text`. */
  qrSvg: (text: string) => invoke<string>("qr_svg", { text }),

  /** Emulators and USB phones `adb` can see. */
  androidStatus: () => invoke<AndroidStatus>("android_status"),
  androidRoute: (serial: string) => invoke<void>("android_route", { serial }),
  androidUnroute: (serial: string) => invoke<void>("android_unroute", { serial }),
  /** Copy the certificate to the device's Downloads; returns where it went. */
  androidPushCert: (serial: string) => invoke<string>("android_push_cert", { serial }),
  /** Clear the notice about devices put back after a crash. */
  androidDismissRecovered: () => invoke<void>("android_dismiss_recovered"),

  /** Booted iOS Simulators (macOS only). */
  iosSimulators: () => invoke<IosSimulator[]>("ios_simulators"),
  iosSimulatorInstallCert: (udid: string) => invoke<void>("ios_simulator_install_cert", { udid }),

  /** Start a program with the proxy and CA environment set; returns its pid. */
  launchApp: (program: string, args: string[], chromium: boolean) =>
    invoke<number>("launch_app", { program, args, chromium }),
  /** Open a terminal window whose shell routes through NovaProxy. */
  openProxiedTerminal: () => invoke<void>("open_proxied_terminal"),

  /**
   * Fetch a body the list is not holding: from the on-disk body store when the
   * preview reports `spilled`, otherwise from the flow the engine retains.
   * `mediaType`/`encoding` come from that preview so the stored bytes decode the
   * same way they did live.
   */
  readBody: (
    flowId: string,
    side: "request" | "response",
    mediaType: string | null,
    encoding: string | null,
  ) => invoke<BodyPreview>("read_body", { flowId, side, mediaType, encoding }),

  writeFile: (path: string, contents: string) => invoke<void>("write_file", { path, contents }),
  readFile: (path: string) => invoke<string>("read_file", { path }),

  subscribeBreakpoints: (channel: Channel<Interception>) =>
    invoke<void>("subscribe_breakpoints", { channel }),
  setBreakpoint: (armed: boolean, pattern?: string) =>
    invoke<void>("set_breakpoint", { armed, pattern }),
  resumeBreakpoint: (id: string, cont: boolean, headers: Header[]) =>
    invoke<void>("resume_breakpoint", { id, cont, headers }),

  setSystemProxy: (enable: boolean) => invoke<ProxyStatus>("set_system_proxy", { enable }),
  /**
   * Put back proxy settings left over from a session that ended uncleanly.
   * Offered rather than automatic: without the helper it raises the OS password
   * prompt, which the app must not do unasked.
   */
  restoreSystemProxy: () => invoke<ProxyStatus>("restore_system_proxy"),

  /**
   * Record something the webview cannot record itself.
   *
   * A bundled app has no console anyone reads and no file the renderer can
   * write to, so an uncaught render error used to blank the window and leave
   * nothing behind. Deliberately fire-and-forget: a logging call that can
   * reject is a second error to handle inside an error handler.
   */
  logUi: (level: "info" | "warn" | "error", kind: UiLogKind, message: string) => {
    void invoke("log_from_ui", { level, kind, message }).catch(() => {});
  },

  /**
   * Count something the user did, so the usage stream says what gets used and
   * not only what breaks.
   *
   * `ev` and `name` are both folded through fixed vocabularies on the Rust
   * side, and anything it does not recognise becomes `"other"` — so inventing a
   * name here produces a useless line rather than a leak. Never pass anything
   * the user typed: a search query is the host they are debugging.
   *
   * Fire-and-forget for the same reason as `logUi`.
   */
  trackUi: (ev: UiEvent, name?: UiEventName) => {
    void invoke("track_ui", { ev, name: name ?? null }).catch(() => {});
  },

  /**
   * Put text on the system clipboard.
   *
   * Through the host rather than `navigator.clipboard`, which does not work
   * where this app actually runs: on macOS the webview is served over the
   * `tauri://` scheme, WebKit does not count that as a secure context, and the
   * whole Clipboard API is therefore absent. Even where it exists it wants
   * transient user activation, which the copy paths that await first — a cURL
   * fetches its body bytes before it can be written out — no longer have.
   *
   * The fallback is for `preview.tsx`, which runs in a plain browser with no
   * Tauri runtime behind it.
   */
  copyText: async (text: string): Promise<void> => {
    try {
      await writeText(text);
    } catch {
      await navigator.clipboard?.writeText(text);
    }
  },

  /** State of the macOS helper that applies proxy changes without a password. */
  helperStatus: () => invoke<HelperStatus>("helper_status"),
  /** Install it — one administrator prompt, then none. */
  installHelper: () => invoke<HelperStatus>("install_helper"),
  uninstallHelper: () => invoke<HelperStatus>("uninstall_helper"),

  resendFlow: (flow: Flow) => invoke<void>("resend_flow", { flow }),

  /**
   * The originating app's icon as a `data:` URL, by the process name a flow
   * carries. Resolves with `null` when that app has no bundle to read one from —
   * a normal answer, not a failure.
   */
  appIcon: (name: string) => invoke<string | null>("app_icon", { name }),

  caStatus: () => invoke<CaStatus>("ca_status"),
  /**
   * Install & trust the CA. Defaults to the current user's trust domain, which
   * needs no admin password; `allUsers` opts into the machine-wide store.
   */
  installCa: (allUsers = false) => invoke<CaStatus>("install_ca", { allUsers }),
  uninstallCa: () => invoke<CaStatus>("uninstall_ca"),
  regenerateCa: () => invoke<CaStatus>("regenerate_ca"),

  /**
   * Ask the release endpoint whether a newer build exists. Resolves with
   * `configured: false` in a build that has no updater endpoint rather than
   * rejecting, since that is a normal state for a development tree.
   */
  checkUpdate: () => invoke<UpdateStatus>("check_update"),
  /**
   * Download and install the update the last check found, streaming progress.
   * On success the app relaunches, so nothing after this resolves.
   */
  installUpdate: (channel: Channel<UpdateProgress>) =>
    invoke<void>("install_update", { channel }),

  /**
   * Subscribe to the native menu's "Check for Updates…" item.
   *
   * The menu lives in Rust (`src-tauri/src/menu.rs`) and deliberately does not
   * run the check itself — it asks the window to, so that a found version, a
   * download and a failure are described in one place: the Updates card.
   *
   * Resolves with the unsubscribe function, which has to be called on teardown
   * or a hot reload leaves the previous listener running.
   */
  onMenuCheckUpdates: (run: () => void): Promise<UnlistenFn> =>
    listen<null>("menu://check-updates", () => run()),

  /**
   * Subscribe to the native menu's "Keyboard Shortcuts" item.
   *
   * Same split as the update check: the menu owns the accelerator (⌘/ has to
   * work with focus anywhere), the window owns the panel — which renders from
   * `src/shortcuts.ts`, the only place that knows what the chords are.
   */
  onMenuShortcuts: (run: () => void): Promise<UnlistenFn> =>
    listen<null>("menu://shortcuts", () => run()),

  /** Subscribe to the native menu's "What's New" item. */
  onMenuWhatsNew: (run: () => void): Promise<UnlistenFn> =>
    listen<null>("menu://whats-new", () => run()),

  /**
   * The app is quitting and is turning the system proxy off first
   * (`src-tauri/src/quit.rs`). It exits by itself when that is done; the
   * window only has to say what it is waiting for.
   */
  onQuitProgress: (run: () => void): Promise<UnlistenFn> =>
    listen<null>("app://quit-progress", () => run()),
};

/**
 * Where a UI log came from. A fixed set rather than free text, so the counts in
 * the usage stream mean something; the Rust side folds anything else to
 * "other".
 */
export type UiLogKind = "render" | "unhandled-rejection" | "window-error" | "command" | "perf";

/**
 * Interface events the usage stream counts. Mirrors `ui_event` in
 * `commands.rs`: adding one here without adding it there gets it folded into
 * `ui.other`.
 */
export type UiEvent =
  | "ui.section"
  | "ui.detail_tab"
  | "ui.settings.open"
  | "ui.palette.open"
  | "ui.flow.action"
  | "ui.flow.chip"
  /** Which kind of row in the scope tree was selected. */
  | "ui.flow.scope"
  | "ui.onboarding"
  /** An insight's flows opened, or the insight muted / unmuted; carries the rule. */
  | "ui.insight.show"
  | "ui.insight.mute"
  | "ui.insight.unmute";

/** Values those events may carry. Mirrors `ui_event_name` in `commands.rs`. */
export type UiEventName =
  | Section
  | PaneTab
  | FlowAction
  | FlowChipName
  | ScopeKind
  | InsightRule
  | OnboardingStep;

type Section = "flows" | "rules" | "break" | "scripts" | "certs" | "insights";
/**
 * Panels in the two inspector panes. `ui.detail_tab` keeps its old name even
 * though its values all changed with the dual-pane rebuild: renaming the event
 * would split the usage history of one question ("which panel do people read?")
 * across two names.
 */
type PaneTab =
  | "header"
  | "query"
  | "body"
  | "cookies"
  | "raw"
  | "summary"
  | "treeview"
  | "timing"
  | "messages";
type FlowAction = "resend" | "copy_curl";
/**
 * Chip ids across the three filter groups. They share one vocabulary because
 * they are all answers to `ui.flow.chip`; the group is recoverable from the id.
 */
type FlowChipName =
  | "http"
  | "https"
  | "ws"
  | "json"
  | "graphql"
  | "mcp"
  | "form"
  | "xml"
  | "document"
  | "media"
  | "other"
  | "1xx"
  | "2xx"
  | "3xx"
  | "4xx"
  | "5xx"
  | "err";
/** Kinds of scope row, not the host or app itself — those are user data. */
type ScopeKind = "all" | "pinned" | "app" | "host" | "path" | "set" | "insight";
/** `Insight.rule` values. Mirrors `nova_core::insights` and `ui_event_name`. */
export type InsightRule =
  | "burst"
  | "polling"
  | "retry-storm"
  | "rate-limited"
  | "error-rate"
  | "uncompressed"
  | "large-payload"
  | "static-uncacheable"
  | "redirect-chain"
  | "redirect-loop"
  | "slow-endpoint"
  | "cors-preflight"
  | "token-in-url"
  | "insecure-cookie"
  | "plaintext-credentials"
  | "image-unoptimized"
  | "short-cache"
  | "mixed-content"
  | "missing-security-headers"
  | "broken-asset"
  | "empty-response"
  | "slow-connect"
  | "cdn-miss";
type OnboardingStep = "open" | "done" | "skip";

export { Channel };

export type {
  BodyPreview,
  Flow,
  ProxyStatus,
  CaStatus,
  Rule,
  RuleKind,
  RuleHit,
  FaultSettings,
  Interception,
  Header,
  NetworkConditions,
  WsMessage,
  TlsScope,
  TlsFailure,
  Routing,
  McpStatus,
  HelperStatus,
  UpdateStatus,
  UpdateProgress,
  InsightReport,
  LanStatus,
  LanDevice,
  LanAccessState,
  AndroidStatus,
  AndroidDevice,
  AndroidRoute,
  FlowDevice,
  FlowDeviceKind,
  IosSimulator,
};
