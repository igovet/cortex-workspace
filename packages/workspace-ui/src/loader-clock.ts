/**
 * The shared phase of every pulsing loader dot, and the one dot per view that pulses.
 *
 * A loader is a small dot that breathes in place (the `spin` class is a CSS opacity animation, never a turn). Dots that
 * appear at different moments would breathe out of step, so each one is given the animation delay that puts it where the
 * shared clock is now. While agents work a view can hold many loaders at once (the status capsule, Running rows, a sending
 * message). Only one of them pulses per view (the open tab's pane, or the page outside any pane): the task's working status
 * dot when it is shown, otherwise the dot that appeared first. The others carry `data-still` and stand still at full
 * strength, so they keep saying "working" without a frame of their own. When the pulsing dot goes, the next one takes over
 * in the same phase. Nothing runs here between those changes; the browser animates opacity, a parked tab or hidden window
 * pauses it (stylesheet) and reduced motion shows a still dot.
 */
/** The length of one pulse in each pace, as the stylesheet sets it (`alternate`, so a full cycle is twice this). */
export const PULSE_MS = { slow: 1600, brisk: 1200 } as const;
type Speed = keyof typeof PULSE_MS;
export const STILL_ATTRIBUTE = "data-still";

/** Joined dots in the order they joined; a lead dot (the task's working status) is preferred within its view. */
const pulsing = new Map<Element, { lead: boolean }>();

const speedOf = (el: Element): Speed => el.classList.contains("ws-wait") || el.closest(".ws-loading") ? "brisk" : "slow";
const viewOf = (el: Element): Node => el.closest(".ws-pane") ?? el.ownerDocument;

/** The delay that joins the shared clock: the cycle is `2 * PULSE_MS`, and a negative delay starts partway through it. */
export const pulseDelay = (speed: Speed, now: number) => `${-(now % (2 * PULSE_MS[speed]))}ms`;

/** Lets exactly one joined dot per view pulse. */
function elect() {
  const leaders = new Map<Node, Element>();
  for (const [el, { lead }] of pulsing) {
    if (!el.isConnected) continue;
    const view = viewOf(el), held = leaders.get(view);
    if (!held || (lead && !pulsing.get(held)!.lead)) leaders.set(view, el);
  }
  for (const el of pulsing.keys()) {
    const still = leaders.get(viewOf(el)) !== el, was = el.hasAttribute(STILL_ATTRIBUTE);
    const style = (el as HTMLElement | SVGElement).style;
    if (still) { if (!was) el.setAttribute(STILL_ATTRIBUTE, ""); continue; }
    if (was) el.removeAttribute(STILL_ATTRIBUTE);
    // A dot that starts pulsing joins the shared phase; one already pulsing keeps its running animation untouched.
    if (was || !style.animationDelay) style.animationDelay = pulseDelay(speedOf(el), Date.now());
  }
}

/**
 * Joins `el` to the shared pulse; returns the function that leaves it. A loader icon joins only with the `spin` class; a
 * `lead` dot (the task's working status) joins as it is and pulses ahead of the other dots of its view.
 */
export function turnLoader(el: HTMLElement | SVGElement, lead = false): () => void {
  let joined = false, left = false;
  // The icon is not yet in the page, so its view and its place in a `.ws-loading` line are read once it is.
  queueMicrotask(() => {
    if (left || joined || !el.isConnected || (!lead && !el.classList.contains("spin"))) return;
    joined = true;
    pulsing.set(el, { lead });
    elect();
  });
  return () => {
    left = true;
    if (!joined) return;
    joined = false;
    pulsing.delete(el);
    el.removeAttribute(STILL_ATTRIBUTE);
    el.style.animationDelay = "";
    elect();
  };
}

/** The number of loaders joined and of those pulsing, for tests. */
export const loaderClockState = () => ({
  pulsing: pulsing.size,
  moving: [...pulsing.keys()].filter(el => !el.hasAttribute(STILL_ATTRIBUTE)).length,
});
