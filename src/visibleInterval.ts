/**
 * `setInterval` that stops while the window is hidden (minimized, or behind
 * another full-screen app) and starts again when it is shown.
 *
 * Returning early inside the callback is not enough: the timer still wakes
 * the process on every tick, and a process that keeps waking never looks idle
 * to the OS — no App Nap on macOS, no efficiency mode on Windows.
 *
 * `onShow` runs when the window comes back, before the interval restarts: the
 * place to refresh at once rather than a tick later, or to reset a clock that
 * the hidden gap would otherwise skew.
 *
 * Returns the cleanup function.
 */
export function visibleInterval(
  fn: () => void,
  ms: number,
  opts: { onShow?: () => void } = {},
  doc: Pick<Document, "hidden" | "addEventListener" | "removeEventListener"> = document,
): () => void {
  let timer: ReturnType<typeof setInterval> | null = null;
  const start = () => {
    if (timer == null) timer = setInterval(fn, ms);
  };
  const stop = () => {
    if (timer != null) clearInterval(timer);
    timer = null;
  };
  const onChange = () => {
    if (doc.hidden) {
      stop();
    } else if (timer == null) {
      opts.onShow?.();
      start();
    }
  };
  if (!doc.hidden) start();
  doc.addEventListener("visibilitychange", onChange);
  return () => {
    stop();
    doc.removeEventListener("visibilitychange", onChange);
  };
}
