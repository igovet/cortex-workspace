import { createEffect, createSignal, on, onCleanup } from "solid-js";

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
