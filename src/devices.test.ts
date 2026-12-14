import { describe, expect, it } from "vitest";
import { androidTag, lanDeviceTag, routedHere, setupUrl } from "./DevicesSettings";
import type { AndroidDevice, LanDevice } from "./api";

const device = (state: LanDevice["state"]): LanDevice => ({
  ip: "192.168.1.20", name: "Android · Pixel 7", state, first_seen: 0, last_seen: 0, requests: 1,
});

const android = (proxy: string | null, reverse = true, adb_state = "device"): AndroidDevice => ({
  serial: "emulator-5554", name: "sdk gphone64", emulator: true, adb_state, proxy, reverse,
});

describe("devices", () => {
  it("tags each LAN device by its access", () => {
    expect(lanDeviceTag(device("pending"))).toEqual({ text: "Waiting for approval", kind: "warn" });
    expect(lanDeviceTag(device("allowed")).kind).toBe("ok");
    expect(lanDeviceTag(device("blocked")).kind).toBe("muted");
  });

  it("knows when an Android device goes through this proxy", () => {
    expect(routedHere(android("127.0.0.1:9090"), 9090)).toBe(true);
    expect(routedHere(android("127.0.0.1:9090"), 8888)).toBe(false);
    expect(routedHere(android("10.0.0.2:3128"), 9090)).toBe(false);
    expect(routedHere(android(null), 9090)).toBe(false);
  });

  it("warns when a routed device lost its adb forwarding", () => {
    expect(androidTag(android("127.0.0.1:9090"), 9090)).toEqual({ text: "Through NovaProxy · 127.0.0.1:9090", kind: "ok" });
    expect(androidTag(android("127.0.0.1:9090", false), 9090)).toEqual({ text: "Forwarding lost", kind: "warn" });
    expect(androidTag(android(null), 9090)).toEqual({ text: "Direct", kind: "muted" });
    expect(androidTag(android("10.0.0.2:3128"), 9090)).toEqual({ text: "Proxy 10.0.0.2:3128", kind: "muted" });
    expect(androidTag(android(null, false, "unauthorized"), 9090)).toEqual({ text: "unauthorized", kind: "warn" });
  });

  it("builds the setup page address the QR code holds", () => {
    expect(setupUrl("192.168.1.5", 9090)).toBe("http://192.168.1.5:9090/");
  });
});
