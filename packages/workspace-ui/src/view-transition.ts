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

/** Runs `update`, inside a view transition when one is available and wanted. Always calls `update` exactly once. */
export function viewTransition(update: () => void, direction: Direction = "fade"): void {
  const start = (document as unknown as { startViewTransition?: Starter }).startViewTransition;
  const calm = typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;
  // Only the phone shell (Android WebView) uses it: WebKitGTK's desktop window crashed in libwebkit2gtk on a view transition
  // into Settings with GPU compositing (2.52, NVIDIA), so the desktop changes screens at once.
  const phone = document.documentElement.dataset.shell === "phone";
  if (!phone || typeof start !== "function" || calm || document.hidden || running) { update(); return; }
  const root = document.documentElement;
  const done = () => { running = false; root.removeAttribute("data-vt"); };
  running = true;
  root.setAttribute("data-vt", direction);
  try { start.call(document, update).finished.then(done, done); }
  catch { done(); update(); }
}
