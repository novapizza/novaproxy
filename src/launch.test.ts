import { describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn(), save: vi.fn() }));

import { splitArgs } from "./LaunchCard";
import { failureVerdict } from "./TlsFailuresCard";
import { upstreamLabel } from "./RoutingSettings";
import type { TlsFailure } from "./api";

describe("splitArgs", () => {
  it("splits on spaces and keeps quoted values together", () => {
    expect(splitArgs("--inspect  --user-data-dir \"C:\\My Profile\" 'a b'")).toEqual([
      "--inspect",
      "--user-data-dir",
      "C:\\My Profile",
      "a b",
    ]);
  });

  it("keeps an explicitly empty quoted argument and ignores blank input", () => {
    expect(splitArgs('--name ""')).toEqual(["--name", ""]);
    expect(splitArgs("   ")).toEqual([]);
  });
});

const failure = (p: Partial<TlsFailure>): TlsFailure => ({
  host: "api.example.com", port: 443, process: "Slack", kind: "cert_rejected", reason: "",
  count: 1, first_at: 0, last_at: 0, passthrough: false, app_untrusting: false, ...p,
});

describe("failureVerdict", () => {
  it("says what NovaProxy did, then what the evidence suggests", () => {
    expect(failureVerdict(failure({ passthrough: true })).text).toBe("Tunneled automatically");
    expect(failureVerdict(failure({ app_untrusting: true })).kind).toBe("warn");
    expect(failureVerdict(failure({ app_untrusting: true })).text).toMatch(/trust/);
    expect(failureVerdict(failure({ kind: "closed" })).text).toBe("Closed during handshake");
    expect(failureVerdict(failure({ kind: "other" })).text).toBe("Handshake failed");
  });
});

describe("upstreamLabel", () => {
  it("shows the proxy only when one is on", () => {
    const upstream = { enabled: true, host: "proxy.corp", port: 3128, username: "", password: "" };
    expect(upstreamLabel(null)).toBe("upstream: direct");
    expect(upstreamLabel({ bypass: [], upstream: { ...upstream, enabled: false } })).toBe("upstream: direct");
    expect(upstreamLabel({ bypass: [], upstream })).toBe("upstream: proxy.corp:3128");
  });
});
