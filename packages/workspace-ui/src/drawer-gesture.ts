import { haptic } from "./haptics";
import { VelocityTracker } from "./sheet-motion";

/**
 * The arithmetic and the touch handling of a side drawer under a finger. A drawer has a progress between 0 (shut) and 1 (open);
 * the painter writes it to `--dp` and the stylesheet derives the panel's translation and the scrim's opacity from it (phone.css),
 * so only transform and opacity move. Positions are pixels, velocity is px/ms and positive towards opening.
 */

/** Fingers that start closer than this to the screen edge belong to the system's Back gesture, so the drawer never claims them. */
export const EDGE_INSET = 24;
/** Width (px) of the strip, just inside the inset, from which a swipe opens the drawer and follows the finger. */
export const EDGE_ZONE = 48;
/** A release at or above this speed (px/ms) decides by direction, whatever the distance. */
export const DRAWER_FLICK = .4;
/** How far ahead (ms) the finger's speed carries the release point. */
export const DRAWER_INERTIA_MS = 120;
/** Movement (px) before a touch is read as a drag, and the horizontal share it needs. */
export const DRAG_SLOP = 10;

export type DrawerSide = "left" | "right";

/** Whether a touch that starts at `x` begins in the strip that opens the drawer on `side`. */
export function inEdgeZone(x: number, viewport: number, side: DrawerSide): boolean {
  const d = side === "left" ? x : viewport - x;
  return d >= EDGE_INSET && d <= EDGE_INSET + EDGE_ZONE;
}

/** The drawer's progress after the finger has moved `dx` (screen pixels, right positive) from a drawer at `from`. */
export function dragProgress(from: number, dx: number, width: number, side: DrawerSide): number {
  if (!(width > 0)) return from;
  const towardOpen = side === "left" ? dx : -dx;
  return Math.min(1, Math.max(0, from + towardOpen / width));
}

/** Whether a release leaves the drawer open: a flick decides by its direction; a slow release by where it would come to rest. */
export function drawerSettle(progress: number, velocity: number, width: number): "open" | "closed" {
  if (velocity >= DRAWER_FLICK) return "open";
  if (velocity <= -DRAWER_FLICK) return "closed";
  const projected = progress + (width > 0 ? velocity * DRAWER_INERTIA_MS / width : 0);
  return projected >= .5 ? "open" : "closed";
}

/** What a drag of the drawer is given to paint with. `follow` false means the panel cannot be drawn mid-drag: only the release counts. */
export type DrawerHandle = { width: number; follow: boolean; paint: (progress: number) => void; release: (open: boolean) => void };

const EDITOR = "input, textarea, select, [contenteditable]:not([contenteditable='false']), [role='textbox'], .cm-editor, .xterm";

/** A horizontal scroller (or a surface that reserves horizontal touch) under the finger keeps its own swipe. */
function surfaceOwnsSwipe(target: Element, towardRight: boolean): boolean {
  for (let el: Element | null = target; el; el = el.parentElement) {
    const style = getComputedStyle(el);
    const action = style.touchAction;
    if (action && !/(^|\s)(auto|manipulation|pan-x|pan-left|pan-right)(\s|$)/.test(action)) return true;
    if (el.scrollWidth <= el.clientWidth) continue;
    if (!/^(auto|scroll|overlay)$/.test(style.overflowX || style.overflow)) continue;
    const extent = el.scrollWidth - el.clientWidth;
    if (towardRight ? el.scrollLeft > 0 : el.scrollLeft < extent) return true;
  }
  return false;
}

export type DrawerGestureOptions = {
  side: DrawerSide;
  /** Whether the drawer is open for the gesture's purposes. */
  isOpen: () => boolean;
  /** Called once per touch that could drag: "open" for a touch that would open the drawer, "close" for one that would shut it. Null refuses. */
  start: (mode: "open" | "close", target: Element, fromEdge: boolean) => DrawerHandle | null;
  /** The decision the release took (also for a drag that ended where it began). */
  commit: (open: boolean) => void;
  /** The clock, for tests. */
  now?: () => number;
};

/**
 * Binds the finger-following drawer drag to the document. A touch that starts in the edge strip opens a closed drawer; a touch on an
 * open drawer (or its scrim) shuts it. Past a small slop, and only when it is mostly horizontal, the drag takes the touch (the page
 * does not scroll), the drawer follows the finger and a release settles by speed and distance. Returns the unbind function.
 */
export function bindDrawerGesture(options: DrawerGestureOptions): () => void {
  const now = options.now ?? (() => performance.now());
  type Touching = { id: number; x: number; y: number; mode: "open" | "close"; target: Element; edge: boolean; from: number; handle: DrawerHandle | null; engaged: boolean; progress: number };
  let touch: Touching | null = null;
  const tracker = new VelocityTracker();
  const towardOpen = (s: DrawerSide) => (s === "left" ? 1 : -1);

  const abandon = () => {
    const was = touch;
    touch = null;
    if (was?.engaged && was.handle) { was.handle.release(was.from >= 1); options.commit(was.from >= 1); }
  };
  const begin = (e: TouchEvent) => {
    abandon();
    const t = e.touches[0], target = e.target;
    if (e.touches.length !== 1 || !(target instanceof Element) || document.getSelection()?.isCollapsed === false) return;
    const open = options.isOpen();
    const mode = open ? "close" : "open";
    const edge = !open && inEdgeZone(t.clientX, window.innerWidth, options.side);
    // A closed drawer is dragged open from its edge strip only; an open one is dragged shut from anywhere on it or the scrim.
    if (!open && !edge) return;
    if (target.closest(EDITOR)) return;
    if (surfaceOwnsSwipe(target, towardOpen(options.side) * (mode === "open" ? 1 : -1) > 0) && !edge) return;
    touch = { id: t.identifier, x: t.clientX, y: t.clientY, mode, target, edge, from: open ? 1 : 0, handle: null, engaged: false, progress: open ? 1 : 0 };
    tracker.reset();
  };
  const move = (e: TouchEvent) => {
    if (!touch) return;
    const t = e.touches[0];
    if (e.touches.length !== 1 || t.identifier !== touch.id) { abandon(); return; }
    const dx = t.clientX - touch.x, dy = t.clientY - touch.y;
    if (!touch.engaged) {
      if (Math.abs(dy) > DRAG_SLOP && Math.abs(dy) > Math.abs(dx)) { touch = null; return; }
      if (Math.abs(dx) <= DRAG_SLOP || Math.abs(dx) < Math.abs(dy) * 1.5) return;
      // The wrong way for this drawer (a closed drawer pulled shut, an open one pushed open) is no drag.
      const sign = Math.sign(dx) * towardOpen(options.side);
      if ((touch.mode === "open" && sign < 0) || (touch.mode === "close" && sign > 0)) { touch = null; return; }
      const handle = options.start(touch.mode, touch.target, touch.edge);
      if (!handle) { touch = null; return; }
      touch.handle = handle;
      touch.engaged = true;
      // The drawer starts moving from where the slop ended, so it never jumps under the finger.
      touch.x += Math.sign(dx) * DRAG_SLOP;
    }
    if (e.cancelable) e.preventDefault();
    const h = touch.handle!;
    touch.progress = dragProgress(touch.from, t.clientX - touch.x, h.width, options.side);
    tracker.push(now(), (t.clientX - touch.x) * towardOpen(options.side));
    if (h.follow) h.paint(touch.progress);
  };
  const end = (e: TouchEvent) => {
    const from = touch, t = e.changedTouches[0];
    touch = null;
    if (!from?.engaged || !from.handle || !t || t.identifier !== from.id || e.touches.length) return;
    if (e.cancelable) e.preventDefault();
    const velocity = tracker.velocity();
    const result = drawerSettle(from.progress, velocity, from.handle.width) === "open";
    if (result !== (from.from >= 1)) haptic("snap");
    from.handle.release(result);
    options.commit(result);
  };
  const cancel = () => abandon();
  const listeners = [["touchstart", begin, { capture: true, passive: true }], ["touchmove", move, { capture: true, passive: false }],
    ["touchend", end, { capture: true, passive: false }], ["touchcancel", cancel, { capture: true, passive: true }]] as const;
  for (const [name, fn, opts] of listeners) document.addEventListener(name, fn as EventListener, opts);
  return () => {
    touch = null;
    for (const [name, fn] of listeners) document.removeEventListener(name, fn as EventListener, true);
  };
}
