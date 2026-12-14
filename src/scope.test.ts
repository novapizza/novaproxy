import { describe, expect, it } from "vitest";
import type { Flow, FlowDevice } from "./api";
import {
  ALL_TRAFFIC,
  buildScopeTree,
  MAX_PATH_DEPTH,
  matchScope,
  sameScope,
  picksOf,
  scopeFromJson,
  scopeKey,
  scopeOf,
  describeScope,
  type Scope,
} from "./scope";

function mkFlow(over: Partial<Flow> = {}): Flow {
  return {
    id: "f0",
    seq: 0,
    method: "GET",
    scheme: "https",
    host: "example.com",
    path: "/",
    url: "https://example.com/",
    client_addr: "127.0.0.1:1",
    pid: null,
    process: null,
    http_version: "HTTP/1.1",
    state: "Completed",
    status: 200,
    request_headers: [],
    response_headers: [],
    request_body: null,
    response_body: null,
    request_size: 0,
    response_size: 0,
    content_type: null,
    started_at: 0,
    duration_ms: null,
    error: null,
    resent: false,
    mapped_from: null,
    is_websocket: false,
    tunneled: false,
    mcp: null,
    internal: false,
    edits: { rule: false, script: false, breakpoint: false },
    ...over,
  } as Flow;
}

describe("matchScope", () => {
  it("`all` takes everything", () => {
    expect(matchScope(mkFlow(), ALL_TRAFFIC)).toBe(true);
  });

  it("`app` is an exact process match", () => {
    const f = mkFlow({ process: "Google Chrome" });
    expect(matchScope(f, { kind: "app", name: "Google Chrome" })).toBe(true);
    expect(matchScope(f, { kind: "app", name: "Chrome" })).toBe(false);
  });

  it("an unattributed flow answers to the empty bucket, not to every app", () => {
    const f = mkFlow({ process: null });
    expect(matchScope(f, { kind: "app", name: "" })).toBe(true);
    expect(matchScope(f, { kind: "app", name: "git" })).toBe(false);
  });

  it("`host` is exact — a subdomain is a different host", () => {
    const f = mkFlow({ host: "api.example.com" });
    expect(matchScope(f, { kind: "host", host: "api.example.com" })).toBe(true);
    expect(matchScope(f, { kind: "host", host: "example.com" })).toBe(false);
  });

  it("`path` takes the prefix and everything under it", () => {
    const scope: Scope = { kind: "path", host: "api.example.com", prefix: "/v3/shoots" };
    const at = (path: string) => matchScope(mkFlow({ host: "api.example.com", path }), scope);
    expect(at("/v3/shoots")).toBe(true);
    expect(at("/v3/shoots/4821")).toBe(true);
    expect(at("/v3/shoots?page=2")).toBe(true);
    // The boundary matters: this is a different resource, not a child.
    expect(at("/v3/shootsummary")).toBe(false);
    expect(at("/v3")).toBe(false);
  });

  it("`path` is scoped to its host as well as its prefix", () => {
    const scope: Scope = { kind: "path", host: "api.example.com", prefix: "/v3" };
    expect(matchScope(mkFlow({ host: "other.com", path: "/v3/x" }), scope)).toBe(false);
  });

  it("`pinned` reads the set it is handed, and is empty without one", () => {
    const f = mkFlow({ id: "abc" });
    expect(matchScope(f, { kind: "pinned" })).toBe(false);
    expect(matchScope(f, { kind: "pinned" }, { pinned: new Set(["abc"]) })).toBe(true);
    expect(matchScope(f, { kind: "pinned" }, { pinned: new Set(["other"]) })).toBe(false);
  });
});

describe("scopeKey", () => {
  it("distinguishes every kind, so selections compare by string", () => {
    const keys = [
      scopeKey({ kind: "all" }),
      scopeKey({ kind: "pinned" }),
      scopeKey({ kind: "app", name: "git" }),
      scopeKey({ kind: "host", host: "git" }),
      scopeKey({ kind: "path", host: "git", prefix: "/x" }),
    ];
    expect(new Set(keys).size).toBe(keys.length);
  });

  it("sameScope compares by value, not by identity", () => {
    expect(sameScope({ kind: "host", host: "a" }, { kind: "host", host: "a" })).toBe(true);
    expect(sameScope({ kind: "host", host: "a" }, { kind: "host", host: "b" })).toBe(false);
  });
});

describe("buildScopeTree", () => {
  const flows = [
    mkFlow({ id: "1", process: "Google Chrome", host: "api.example.com", path: "/v3/shoots/1" }),
    mkFlow({ id: "2", process: "Google Chrome", host: "api.example.com", path: "/v3/shoots/2" }),
    mkFlow({ id: "3", process: "Google Chrome", host: "cdn.example.com", path: "/img/a.png" }),
    mkFlow({ id: "4", process: "git", host: "github.com", path: "/x.git/info/refs", scheme: "http" }),
    mkFlow({ id: "5", process: null, host: "github.com", path: "/y" }),
  ];

  it("counts apps, and keeps the unattributed bucket last rather than first", () => {
    const tree = buildScopeTree(flows);
    expect(tree.total).toBe(5);
    // Sorted by name alone, `""` would float above every app the user
    // recognises — "we could not tell" is a fallback, so it reads as one.
    expect(tree.apps.map((a) => [a.name, a.count])).toEqual([
      ["Google Chrome", 3],
      ["git", 1],
      ["", 1],
    ]);
  });

  it("lists the hosts each app talked to", () => {
    const chrome = buildScopeTree(flows).apps[0];
    expect(chrome.hosts).toEqual([
      { host: "api.example.com", count: 2 },
      { host: "cdn.example.com", count: 1 },
    ]);
  });

  it("orders busiest first, ties by name, so the list does not reshuffle as it grows", () => {
    const tree = buildScopeTree(flows);
    expect(tree.domains.map((d) => d.host)).toEqual([
      "api.example.com",
      "github.com",
      "cdn.example.com",
    ]);
  });

  it("marks a host as TLS when any of its flows was HTTPS", () => {
    const tree = buildScopeTree(flows);
    const byHost = Object.fromEntries(tree.domains.map((d) => [d.host, d.tls]));
    expect(byHost["api.example.com"]).toBe(true);
    // github.com has one http flow and one https flow.
    expect(byHost["github.com"]).toBe(true);
    expect(buildScopeTree([mkFlow({ scheme: "http" })]).domains[0].tls).toBe(false);
  });

  it("builds the path tree, query dropped, prefix carried for the scope", () => {
    const api = buildScopeTree(flows).domains[0];
    expect(api.children).toEqual([
      {
        segment: "v3",
        prefix: "/v3",
        count: 2,
        children: [{ segment: "shoots", prefix: "/v3/shoots", count: 2, children: [] }],
      },
    ]);
  });

  it("stops at MAX_PATH_DEPTH rather than mirroring every URL", () => {
    const deep = buildScopeTree([mkFlow({ path: "/a/b/c/d/e" })]).domains[0];
    let depth = 0;
    for (let node = deep.children[0]; node; node = node.children[0]) depth++;
    expect(depth).toBe(MAX_PATH_DEPTH);
  });

  it("an empty capture builds an empty tree rather than throwing", () => {
    expect(buildScopeTree([])).toEqual({ devices: [], apps: [], domains: [], total: 0 });
  });
});

describe("multi-select", () => {
  const chrome = mkFlow({ process: "Google Chrome", host: "api.github.com" });
  const chromeYt = mkFlow({ process: "Google Chrome", host: "youtube.com" });
  const slack = mkFlow({ process: "Slack", host: "api.github.com" });
  const curl = mkFlow({ process: "curl", host: "api.github.com" });

  it("ORs within apps and within hosts, and ANDs the two groups", () => {
    const apps: Scope = { kind: "set", apps: ["Google Chrome", "Slack"], hosts: [] };
    expect([chrome, chromeYt, slack, curl].map((f) => matchScope(f, apps))).toEqual([true, true, true, false]);
    const both: Scope = { kind: "set", apps: ["Google Chrome", "Slack"], hosts: ["api.github.com"] };
    expect([chrome, chromeYt, slack, curl].map((f) => matchScope(f, both))).toEqual([true, false, true, false]);
    const hosts: Scope = { kind: "set", apps: [], hosts: ["api.github.com", "youtube.com"] };
    expect([chrome, chromeYt, slack, curl].every((f) => matchScope(f, hosts))).toBe(true);
  });

  it("is a plain row scope at one pick, and All traffic at none", () => {
    expect(scopeOf(["Slack"], [])).toEqual({ kind: "app", name: "Slack" });
    expect(scopeOf([], ["api.github.com"])).toEqual({ kind: "host", host: "api.github.com" });
    expect(scopeOf([], [])).toEqual(ALL_TRAFFIC);
    expect(scopeOf(["a", "b"], [])).toEqual({ kind: "set", apps: ["a", "b"], hosts: [] });
  });

  it("opens the picker on what the current scope picks", () => {
    expect(picksOf({ kind: "app", name: "Slack" })).toEqual({ apps: ["Slack"], hosts: [] });
    expect(picksOf({ kind: "set", apps: ["a"], hosts: ["h"] })).toEqual({ apps: ["a"], hosts: ["h"] });
    expect(picksOf({ kind: "path", host: "a.com", prefix: "/v1" })).toEqual({ apps: [], hosts: [] });
  });

  it("treats the same picks in another order as the same selection", () => {
    expect(
      sameScope(
        { kind: "set", apps: ["a", "b"], hosts: ["h"] },
        { kind: "set", apps: ["b", "a"], hosts: ["h"] },
      ),
    ).toBe(true);
  });

  it("reads a stored scope defensively", () => {
    expect(scopeFromJson({ kind: "set", apps: ["a", 3, "a", "b"], hosts: [] })).toEqual({
      kind: "set",
      apps: ["a", "b"],
      hosts: [],
    });
    expect(scopeFromJson({ kind: "set", apps: ["a"], hosts: "x" })).toEqual({ kind: "app", name: "a" });
    expect(scopeFromJson({ kind: "host" })).toBeNull();
    expect(scopeFromJson("nope")).toBeNull();
  });
});

describe("devices", () => {
  const phone = (id: string, name: string, kind: FlowDevice["kind"] = "lan", detail: string | null = "192.168.1.20"): FlowDevice => ({
    id, name, kind, detail, app_from_ua: true,
  });

  it("`device` matches one device, and `\"\"` this computer", () => {
    const here = mkFlow();
    const iphone = mkFlow({ device: phone("lan:192.168.1.20", "iPhone") });
    const s: Scope = { kind: "device", id: "lan:192.168.1.20", name: "iPhone" };
    expect(matchScope(iphone, s)).toBe(true);
    expect(matchScope(here, s)).toBe(false);
    expect(matchScope(here, { kind: "device", id: "", name: "" })).toBe(true);
    expect(matchScope(iphone, { kind: "device", id: "", name: "" })).toBe(false);
  });

  it("has no Devices section while everything came from this computer", () => {
    expect(buildScopeTree([mkFlow(), mkFlow()]).devices).toEqual([]);
    expect(buildScopeTree([]).devices).toEqual([]);
  });

  it("lists this computer first, then devices busiest first, with the newest name", () => {
    const tree = buildScopeTree([
      mkFlow({ device: phone("adb:0A28", "Pixel 7", "android", "0A28") }),
      mkFlow({ device: phone("lan:192.168.1.20", "Unknown device") }),
      mkFlow({ device: phone("lan:192.168.1.20", "iPhone") }),
      mkFlow(),
    ]);
    expect(tree.devices.map((d) => [d.id, d.name, d.count])).toEqual([
      ["", "This computer", 1],
      ["lan:192.168.1.20", "iPhone", 2],
      ["adb:0A28", "Pixel 7", 1],
    ]);
    expect(tree.devices[0].kind).toBeNull();
  });

  it("keys, describes and restores a device scope", () => {
    const s: Scope = { kind: "device", id: "adb:0A28", name: "Pixel 7" };
    expect(scopeKey(s)).toBe("device:adb:0A28");
    expect(describeScope(s)).toBe("Pixel 7");
    expect(describeScope({ kind: "device", id: "", name: "" })).toBe("This computer");
    expect(scopeFromJson(JSON.parse(JSON.stringify(s)))).toEqual(s);
    expect(scopeFromJson({ kind: "device", id: 3 })).toBeNull();
  });
});
