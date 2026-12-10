import { createEffect, createSignal, on, onCleanup, untrack } from "solid-js";

/** How long a passing state (a capacity, slot, memory or provider wait) must last before a row says so. */
export const TRANSIENT_MS = 800;

/**
 * Whether a passing state may be shown: false while it is absent and for its first {@link TRANSIENT_MS}, then true until it
 * ends. A state that comes and goes inside that time never reaches the screen, so a row neither flashes nor moves.
 */
export function createPersisting(present: () => boolean, after = TRANSIENT_MS) {
  const [shown, setShown] = createSignal(false);
  createEffect(on(present, now => {
    setShown(false);
    if (!now) return;
    const timer = setTimeout(() => setShown(true), after);
    onCleanup(() => clearTimeout(timer));
  }));
  return shown;
}

/** A passing line must have stayed this long before it is drawn. */
export const STEADY_SHOW_MS = 400;
/** A line that was drawn stays at least this long, so it is read and does not blink out. */
export const STEADY_MIN_MS = 600;

/**
 * The value of a status line that comes and goes (a wait, a working line, a notice), made calm: it is drawn only once it has been
 * present for `showAfter`, and once drawn it stays for `minVisible` even if the value is gone sooner. While drawn the latest
 * value is shown at once, and after the line has gone the last value is held until it may leave, so its content is still readable
 * as it fades out. A value present when the reader first looks is drawn at once (nothing flashes in on a screen just opened).
 */
export function createSteady<T>(value: () => T | undefined | null | false | "", opts: { showAfter?: number; minVisible?: number } = {}) {
  const showAfter = opts.showAfter ?? STEADY_SHOW_MS, minVisible = opts.minVisible ?? STEADY_MIN_MS;
  const first = value();
  const [shown, setShown] = createSignal<T | undefined>(first ? first as T : undefined);
  let since = first ? Date.now() : 0, timer: ReturnType<typeof setTimeout> | undefined, latest: T | undefined = first ? first as T : undefined;
  const stop = () => { clearTimeout(timer); timer = undefined; };
  createEffect(on(value, next => {
    if (next) {
      latest = next as T;
      if (untrack(shown) !== undefined) { stop(); setShown(() => latest); }
      else if (timer === undefined) timer = setTimeout(() => { timer = undefined; since = Date.now(); setShown(() => latest); }, showAfter);
      return;
    }
    stop();
    if (untrack(shown) === undefined) return;
    const left = minVisible - (Date.now() - since);
    if (left <= 0) setShown(undefined);
    else timer = setTimeout(() => { timer = undefined; setShown(undefined); }, left);
  }, { defer: true }));
  onCleanup(stop);
  return shown;
}
