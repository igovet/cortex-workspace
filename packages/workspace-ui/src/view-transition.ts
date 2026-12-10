import { parseRoute, type Route } from "./router";

/**
 * A screen change as a view transition, where the engine has `document.startViewTransition` and the reader has not asked for
 * reduced motion: a cross-fade on a desktop, a push or pop slide on the phone shell (polish.css reads `data-vt` on the root).
 * Everywhere else the change is made at once, as before. The browser runs the update on its next frame, after it has captured
 * the old screen, so only a caller that does nothing with the result right away may use it (a link's click).
 */
export type Direction = "forward" | "back" | "fade";

/** How deep a screen sits: going deeper pushes, going shallower pops, going across fades. */
const DEPTH: Record<Route["name"], number> = { root: 0, home: 1, board: 1, inbox: 1, archive: 1, settings: 1, notfound: 1, new: 2, project: 2, sprint: 3, task: 3 };

/** The screen a route is: its kind and the thing it shows, so a tab change within one task is not a screen change. */
function screenKey(route: Route): string {
  switch (route.name) {
    case "task": return `task|${route.task}`;
    case "project": return `project|${route.project}`;
    case "sprint": return `sprint|${route.sprint}`;
    case "settings": return `settings|${route.section}`;
    default: return route.name;
  }
}

/** Which way a move between two routes goes, or null when it stays on the same screen. */
export function directionOf(from: Route, to: Route | string): Direction | null {
  const target = typeof to === "string" ? parseRoute(to.split("?")[0], to.includes("?") ? to.slice(to.indexOf("?")) : "") : to;
  if (screenKey(from) === screenKey(target)) return null;
  const delta = DEPTH[target.name] - DEPTH[from.name];
  return delta > 0 ? "forward" : delta < 0 ? "back" : "fade";
}

let running = false;
type Starter = (update: () => void) => { finished: Promise<unknown> };

/** A transition that took longer than this to finish (from the call to its end) was a stall, not motion. */
const SLOW_MS = 450;
let slow = false;

/**
 * Whether this engine should be asked for a view transition at all. A view transition captures the whole page as a bitmap and
 * cross-fades two of them; WebKitGTK on Linux draws that in software whenever the GPU path is off (the owner's NVIDIA/Wayland
 * setup runs with DMA-BUF disabled), and held the main thread for 1.1 s when the big task's page came back (test/big-feed.mjs,
 * `switch`); without transitions the same click stalled 60 ms. Chromium engines and WebKit on macOS and iOS composite on the GPU
 * and keep them. A transition that turns out slow anywhere (`SLOW_MS`) switches them off for the rest of the session.
 */
export function viewTransitionsWanted(userAgent: string = typeof navigator === "undefined" ? "" : navigator.userAgent): boolean {
  if (slow) return false;
  const webkitGtk = /AppleWebKit/.test(userAgent) && /\b(Linux|X11)\b/.test(userAgent) && !/Chrome|Chromium|Android/.test(userAgent);
  return !webkitGtk;
}

/** Forgets that a transition was slow (tests). */
export function resetViewTransitionHealth() { slow = false; }

/** Runs `update`, inside a view transition when one is available and wanted. Always calls `update` exactly once. */
export function viewTransition(update: () => void, direction: Direction = "fade"): void {
  const start = (document as unknown as { startViewTransition?: Starter }).startViewTransition;
  const calm = typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;
  // Only the phone shell (Android WebView) uses it: WebKitGTK's desktop window crashed in libwebkit2gtk on a view transition
  // into Settings with GPU compositing (2.52, NVIDIA), so the desktop changes screens at once.
  const phone = document.documentElement.dataset.shell === "phone";
  if (!phone || typeof start !== "function" || calm || document.hidden || running || !viewTransitionsWanted()) { update(); return; }
  const root = document.documentElement;
  const began = performance.now();
  const done = () => { running = false; root.removeAttribute("data-vt"); if (performance.now() - began > SLOW_MS) slow = true; };
  running = true;
  root.setAttribute("data-vt", direction);
  try { start.call(document, update).finished.then(done, done); }
  catch { done(); update(); }
}
