/**
 * The turn of every loader icon, driven by one timer per speed instead of a CSS animation.
 *
 * A CSS animation of the stroke is a main-thread animation: the page recalculates style on every display frame (sixty a
 * second) even though the stepped value changes only five times a second, and a working status can last for hours. Here one
 * shared timer moves each visible loader one of its twelve positions and nothing runs while no loader is on screen, the
 * window is hidden or the owner asked for reduced motion (the pulse in the stylesheet stands in for the turn then).
 */
const STEPS = 12;
/**
 * A working status, which can last for hours, turns slowly: six positions in 2.4 s, so the page draws two and a half frames
 * a second. A wait for a reply turns briskly: twelve positions in 0.9 s.
 */
export const LOADER_STEP_MS = { slow: 400, brisk: 75 } as const;
const ADVANCE = { slow: 2, brisk: 1 } as const;
type Speed = keyof typeof LOADER_STEP_MS;

const loaders = { slow: new Set<SVGElement>(), brisk: new Set<SVGElement>() };
const timers: Partial<Record<Speed, ReturnType<typeof setInterval>>> = {};
const step: Record<Speed, number> = { slow: 0, brisk: 0 };
let listening = false;

const speedOf = (el: Element): Speed => el.classList.contains("ws-wait") || el.closest(".ws-loading") ? "brisk" : "slow";
const reduced = () => typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;
const parked = () => typeof document !== "undefined" && (document.hidden || document.documentElement.hasAttribute("data-hidden"));

function place(el: SVGElement, position: number) {
  const circle = el.firstElementChild as SVGElement | null;
  if (circle) circle.style.strokeDashoffset = String(-position);
}

function plan() {
  for (const speed of Object.keys(LOADER_STEP_MS) as Speed[]) {
    const wanted = loaders[speed].size > 0 && !parked() && !reduced();
    if (wanted && timers[speed] === undefined) {
      timers[speed] = setInterval(() => {
        step[speed] = (step[speed] + ADVANCE[speed]) % STEPS;
        for (const el of loaders[speed]) place(el, step[speed]);
      }, LOADER_STEP_MS[speed]);
    } else if (!wanted && timers[speed] !== undefined) {
      clearInterval(timers[speed]);
      timers[speed] = undefined;
    }
  }
}

function listen() {
  if (listening || typeof document === "undefined") return;
  listening = true;
  document.addEventListener("visibilitychange", plan);
  new MutationObserver(plan).observe(document.documentElement, { attributes: true, attributeFilter: ["data-hidden"] });
}

/** Starts turning `el` (a loader svg whose first child is the arc); returns the function that stops it. */
export function turnLoader(el: SVGElement): () => void {
  listen();
  let speed: Speed | undefined;
  // The icon is not yet in the page, so its place in a `.ws-loading` line is read once it is.
  queueMicrotask(() => {
    if (speed || !el.isConnected || !el.classList.contains("spin")) return;
    speed = speedOf(el);
    loaders[speed].add(el);
    place(el, step[speed]);
    plan();
  });
  return () => {
    if (speed) loaders[speed].delete(el);
    speed = undefined;
    plan();
  };
}

/** The number of loaders turning and of timers running, for tests. */
export const loaderClockState = () => ({ turning: loaders.slow.size + loaders.brisk.size, timers: Object.values(timers).filter(t => t !== undefined).length });
