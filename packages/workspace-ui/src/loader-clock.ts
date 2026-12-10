/**
 * The shared phase of every pulsing loader dot.
 *
 * A loader is a small dot that breathes in place (the `spin` class is a CSS opacity animation, never a turn). Dots that
 * appear at different moments would breathe out of step, so each one is given the animation delay that puts it where the
 * shared clock is now: every dot on screen brightens and dims together. Nothing runs here after that; the browser animates
 * opacity on the compositor, a parked tab or hidden window pauses it (stylesheet) and reduced motion shows a still dot.
 */
/** The length of one pulse in each pace, as the stylesheet sets it (`alternate`, so a full cycle is twice this). */
export const PULSE_MS = { slow: 1300, brisk: 900 } as const;
type Speed = keyof typeof PULSE_MS;

const pulsing = new Set<SVGElement>();

const speedOf = (el: Element): Speed => el.classList.contains("ws-wait") || el.closest(".ws-loading") ? "brisk" : "slow";

/** The delay that joins the shared clock: the cycle is `2 * PULSE_MS`, and a negative delay starts partway through it. */
export const pulseDelay = (speed: Speed, now: number) => `${-(now % (2 * PULSE_MS[speed]))}ms`;

/** Joins `el` (a loader svg) to the shared pulse; returns the function that leaves it. */
export function turnLoader(el: SVGElement): () => void {
  let joined = false;
  // The icon is not yet in the page, so its place in a `.ws-loading` line is read once it is.
  queueMicrotask(() => {
    if (joined || !el.isConnected || !el.classList.contains("spin")) return;
    joined = true;
    pulsing.add(el);
    el.style.animationDelay = pulseDelay(speedOf(el), Date.now());
  });
  return () => { joined = false; pulsing.delete(el); };
};

/** The number of loaders pulsing, for tests. */
export const loaderClockState = () => ({ pulsing: pulsing.size });
