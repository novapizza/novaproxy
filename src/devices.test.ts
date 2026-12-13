import { describe, expect, it } from "vitest";
import { lanDeviceTag, routedHere, setupUrl } from "./DevicesSettings";
import type { AndroidDevice, LanDevice } from "./api";

const device = (state: LanDevice["state"]): LanDevice => ({
  ip: "192.168.1.20", name: "Android · Pixel 7", state, first_seen: 0, last_seen: 0, requests: 1,
});

const android = (proxy: string | null): AndroidDevice => ({
  serial: "emulator-5554", name: "sdk gphone64", emulator: true, adb_state: "device", proxy,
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

  it("builds the setup page address the QR code holds", () => {
    expect(setupUrl("192.168.1.5", 9090)).toBe("http://192.168.1.5:9090/");
  });
});
