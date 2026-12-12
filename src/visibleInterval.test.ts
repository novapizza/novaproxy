import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { visibleInterval } from "./visibleInterval";

/** A document whose visibility the test controls. */
function fakeDoc(hidden = false) {
  let listener: (() => void) | null = null;
  const doc = {
    hidden,
    addEventListener: (_: string, l: () => void) => { listener = l; },
    removeEventListener: () => { listener = null; },
    set(h: boolean) {
      doc.hidden = h;
      listener?.();
    },
    get listening() { return listener != null; },
  };
  return doc;
}

describe("visibleInterval", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("ticks while visible, not at all while hidden, and resumes on show", () => {
    const doc = fakeDoc();
    const fn = vi.fn();
    const onShow = vi.fn();
    const stop = visibleInterval(fn, 1000, { onShow }, doc as unknown as Document);

    vi.advanceTimersByTime(3000);
    expect(fn).toHaveBeenCalledTimes(3);

    doc.set(true);
    vi.advanceTimersByTime(10_000);
    expect(fn).toHaveBeenCalledTimes(3);
    expect(vi.getTimerCount()).toBe(0);

    doc.set(false);
    expect(onShow).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(1000);
    expect(fn).toHaveBeenCalledTimes(4);

    stop();
    expect(doc.listening).toBe(false);
    vi.advanceTimersByTime(5000);
    expect(fn).toHaveBeenCalledTimes(4);
  });

  it("does not start while the window starts hidden", () => {
    const doc = fakeDoc(true);
    const fn = vi.fn();
    visibleInterval(fn, 1000, {}, doc as unknown as Document);
    vi.advanceTimersByTime(5000);
    expect(fn).not.toHaveBeenCalled();
  });
});
