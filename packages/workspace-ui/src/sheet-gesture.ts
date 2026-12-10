import { pushLayer } from "./back-stack";
import { haptic } from "./haptics";
import { VelocityTracker, dragPosition, scrimProgress, settle, snapOffsets, transformDuration } from "./sheet-motion";

const scrimOwners = new WeakMap<EventTarget, HTMLElement>();

export function isSheetScrim(target: EventTarget | null, sheet: HTMLElement) {
  return target !== null && scrimOwners.get(target) === sheet;
}

/** A native dialog backdrop targets the panel itself, with coordinates outside its box. */
export function outsideSheet(el: HTMLElement, x: number, y: number) {
  const box = el.getBoundingClientRect();
  return x < box.left || x >= box.right || y < box.top || y >= box.bottom;
}

/** Slop (px) before a touch becomes a drag; the sheet starts moving from there, so it never jumps under the finger. */
const SLOP = 12;
const FOCUSABLE = 'a[href],button:not([disabled]),input:not([disabled]):not([type="hidden"]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex="-1"])';
const TEXT_FIELD = "input,textarea,select,[contenteditable=true]";

const isOpen = (el: HTMLElement) => {
  if (!el.isConnected) return false;
  if (el.hasAttribute("popover")) { try { return el.matches(":popover-open"); } catch { return false; } }
  if (el instanceof HTMLDialogElement) return el.open;
  return true;
};

/**
 * The phone's bottom sheet, for every menu, picker, dialog and panel that becomes one. It adds, on the element itself:
 * - a finger-following drag (`--sheet-dy`, transform only) with velocity and distance deciding dismiss or snap back, and the
 *   scrim following the drag through `--sheet-progress`;
 * - snap stops for a tall sheet that sets `data-sheet-snaps` (open and half open);
 * - an animated leave for a swipe, a scrim tap and Escape (the sheet slides out, then `dismiss` runs);
 * - Back (`back-stack.ts`), keyboard avoidance (`--sheet-kb` from the visual viewport) and, for the modal `.ph-sheet`, a focus
 *   trap that restores focus on close;
 * - a light haptic on snap and dismiss.
 * The CSS that draws the sheet, handle, shadow and scrim is in phone.css; with reduced motion no transition runs and every step is immediate.
 */
export function bindSheetGesture(el: HTMLElement, dismiss: () => void) {
  el.dataset.touchSheet = "";
  const enabled = () => el.matches(".ph-sheet,.sidechat-sheet") || document.documentElement.dataset.shell === "phone"
    || document.documentElement.dataset.sheetUi !== undefined
    || !!document.querySelector(".ws-app[data-compact-web]") || (el.classList.contains("ws-worker-pop") && innerWidth <= 900);
  const snaps = () => el.dataset.sheetSnaps !== undefined;
  const now = () => performance.now();
  // Popover backdrops are transparent to hit testing. Put an actual hit target in the
  // invoking layer, below the new top-layer menu and above that layer's controls.
  let scrim: HTMLElement | undefined;
  const removeScrim = () => {
    if (!scrim) return;
    scrim.remove();
    scrim = undefined;
    window.removeEventListener("resize", resized);
  };
  const resized = () => { if (!enabled()) removeScrim(); };

  // ---- position -----------------------------------------------------------------------------------------------------------
  const restOf = () => Number.parseFloat(el.style.getPropertyValue("--sheet-rest")) || 0;
  const heightOf = () => el.getBoundingClientRect().height;
  const veil = (): HTMLElement[] => {
    const sibling = el.previousElementSibling;
    return sibling instanceof HTMLElement && sibling.matches(".ws-scrim,.sidechat-sheet-scrim") ? [sibling] : [];
  };
  const paint = (dy: number, progress: number) => {
    el.style.setProperty("--sheet-dy", `${dy}px`);
    el.style.setProperty("--sheet-progress", `${progress}`);
    for (const other of veil()) other.style.setProperty("--sheet-progress", `${progress}`);
  };
  const reset = () => {
    for (const name of ["--sheet-dy", "--sheet-rest", "--sheet-progress", "--sheet-kb"]) el.style.removeProperty(name);
    for (const other of veil()) other.style.removeProperty("--sheet-progress");
    delete el.dataset.sheetDragging;
    delete el.dataset.sheetSnap;
    delete el.dataset.sheetLeaving;
  };
  const rest = (offset: number) => {
    el.style.setProperty("--sheet-rest", `${offset}px`);
    if (offset > 0) el.dataset.sheetSnap = "half"; else delete el.dataset.sheetSnap;
    paint(0, scrimProgress(offset, heightOf()));
  };

  // ---- leaving ------------------------------------------------------------------------------------------------------------
  let leaving = false;
  const duration = () => {
    try { const css = getComputedStyle(el); return transformDuration(css.transitionProperty, css.transitionDuration); } catch { return 0; }
  };
  /** Slides the sheet out, then dismisses. A sheet whose dismissal leaves it open (a dirty form asking first) slides back. */
  const leave = () => {
    if (leaving) return;
    const ms = duration();
    if (!ms || !isOpen(el)) { haptic("dismiss"); dismiss(); return; }
    leaving = true;
    haptic("dismiss");
    delete el.dataset.sheetDragging;
    el.dataset.sheetLeaving = "";
    paint(heightOf() - restOf() + 8, 1);
    let done = false, timer: ReturnType<typeof setTimeout> | undefined;
    const finish = () => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      el.removeEventListener("transitionend", onEnd);
      leaving = false;
      dismiss();
      const check = () => {
        delete el.dataset.sheetLeaving;
        if (isOpen(el)) paint(0, scrimProgress(restOf(), heightOf()));
      };
      typeof requestAnimationFrame === "function" ? requestAnimationFrame(check) : check();
    };
    const onEnd = (e: Event) => { if (e.target === el && (e as TransitionEvent).propertyName === "transform") finish(); };
    el.addEventListener("transitionend", onEnd);
    timer = setTimeout(finish, ms + 80);
  };

  // ---- Back and open state --------------------------------------------------------------------------------------------------
  let retire: (() => void) | undefined;
  const registerLayer = () => { retire?.(); retire = pushLayer(dismiss); };
  const retireLayer = () => { retire?.(); retire = undefined; };
  const isPopover = el.hasAttribute("popover");
  // A panel that exists only while open (the machines sheet, the side chat) is one layer for as long as it is mounted.
  if (!isPopover && !(el instanceof HTMLDialogElement)) registerLayer();

  const toggle = (event: Event) => {
    if (event.target !== el) return;
    removeScrim();
    const opening = (event as ToggleEvent).newState === "open";
    if (opening) { reset(); leaving = false; if (isPopover) registerLayer(); } else retireLayer();
    if (!opening || !el.hasAttribute("popover") || !enabled()) return;
    scrim = document.createElement("div");
    scrim.dataset.sheetScrim = "";
    scrim.setAttribute("aria-hidden", "true");
    const source = (event as ToggleEvent).source ?? document.activeElement;
    const owner = el.parentElement?.closest("dialog[open], :popover-open")
      ?? source?.closest("dialog[open], :popover-open") ?? document.querySelector("dialog:modal") ?? document.body;
    owner.append(scrim);
    scrimOwners.set(scrim, el);
    listen(scrim);
    window.addEventListener("resize", resized);
  };
  el.addEventListener("beforetoggle", toggle);

  // ---- the drag -----------------------------------------------------------------------------------------------------------
  type Touching = { x: number; y: number; id: number; outside: boolean; rest: number; engaged: boolean; fromY: number; height: number; offsets: number[]; position: number };
  let start: Touching | null = null;
  const tracker = new VelocityTracker();
  const cancel = () => { start = null; };
  /** A drag that is interrupted (a second finger, the system taking the touch) returns to where it began. */
  const abandon = () => {
    const from = start;
    start = null;
    if (!from?.engaged) return;
    delete el.dataset.sheetDragging;
    rest(from.rest);
  };
  const begin = (e: TouchEvent) => {
    abandon();
    const target = e.target, t = e.touches[0];
    if (!enabled() || e.touches.length !== 1 || !(target instanceof Element) || (target !== scrim && target.closest("[data-touch-sheet]") !== el) || leaving) return;
    const outside = target === scrim || (target === el && outsideSheet(el, t.clientX, t.clientY));
    if (outside) {
      // Cancel synthesis before the native light-dismiss can expose an underlying button.
      e.preventDefault();
      e.stopPropagation();
    } else {
      if (target.closest(TEXT_FIELD) || document.getSelection()?.isCollapsed === false) return;
      for (let node: Element | null = target; node; node = node.parentElement) {
        if (node.scrollTop > 1 && /auto|scroll|overlay/.test(getComputedStyle(node).overflowY)) return;
        if (node === el) break;
      }
    }
    start = { id: t.identifier, x: t.clientX, y: t.clientY, outside, rest: restOf(), engaged: false, fromY: t.clientY, height: 0, offsets: [0], position: restOf() };
    tracker.reset();
  };
  const move = (e: TouchEvent) => {
    if (!start) return;
    const t = e.touches[0];
    if (e.touches.length !== 1 || t.identifier !== start.id) return abandon();
    const dy = t.clientY - start.y, dx = Math.abs(t.clientX - start.x);
    if (!start.engaged) {
      const canGrow = snaps() && start.rest > 0;
      if (dy < -8 && !canGrow) return cancel();
      if (dx > 12 && dx > Math.abs(dy)) return cancel();
      if (start.outside || Math.abs(dy) <= SLOP || Math.abs(dy) <= dx * 1.5) return;
      start.engaged = true;
      start.fromY = start.y + Math.sign(dy) * SLOP;
      start.height = heightOf();
      start.offsets = snapOffsets(start.height, snaps());
      el.dataset.sheetDragging = "";
    }
    if (e.cancelable) e.preventDefault();
    const position = dragPosition(start.rest, t.clientY - start.fromY);
    start.position = position;
    tracker.push(now(), t.clientY);
    paint(position - start.rest, scrimProgress(position, start.height));
  };
  const end = (e: TouchEvent) => {
    const from = start, t = e.changedTouches[0];
    cancel();
    if (!from || !t || t.identifier !== from.id || e.touches.length) return;
    if (from.engaged) {
      if (e.cancelable) e.preventDefault();
      e.stopPropagation();
      delete el.dataset.sheetDragging;
      const result = settle(from.position, tracker.velocity(), from.height, from.offsets);
      if (result.kind === "dismiss") { leave(); return; }
      if (result.offset !== from.rest) haptic("snap");
      rest(result.offset);
      return;
    }
    if (!from.outside) return;
    if (e.cancelable) e.preventDefault();
    e.stopPropagation();
    leave();
  };
  const click = (e: MouseEvent) => {
    if (enabled() && (e.target === scrim || (e.target === el && outsideSheet(el, e.clientX, e.clientY)))) {
      e.preventDefault();
      e.stopImmediatePropagation();
      leave();
    }
  };
  function listen(surface: HTMLElement) {
    surface.addEventListener("touchstart", begin, { passive: false });
    surface.addEventListener("touchmove", move, { passive: false });
    surface.addEventListener("touchend", end, { passive: false });
    surface.addEventListener("touchcancel", abandon);
    surface.addEventListener("click", click, true);
  }
  listen(el);

  // ---- keyboard avoidance, focus and Escape -------------------------------------------------------------------------------------
  const viewport = typeof window !== "undefined" ? window.visualViewport : null;
  const lift = () => {
    if (!viewport) return;
    const covered = Math.max(0, Math.round(innerHeight - viewport.height - viewport.offsetTop));
    el.style.setProperty("--sheet-kb", `${covered}px`);
    const field = document.activeElement;
    if (field instanceof HTMLElement && el.contains(field) && field.matches(TEXT_FIELD)) field.scrollIntoView?.({ block: "nearest" });
  };
  const focusin = (e: FocusEvent) => {
    if (!(e.target instanceof Element) || !e.target.matches(TEXT_FIELD) || !enabled() || !viewport) return;
    viewport.addEventListener("resize", lift);
    viewport.addEventListener("scroll", lift);
    lift();
  };
  const focusout = () => {
    viewport?.removeEventListener("resize", lift);
    viewport?.removeEventListener("scroll", lift);
    el.style.removeProperty("--sheet-kb");
  };
  el.addEventListener("focusin", focusin);
  el.addEventListener("focusout", focusout);

  const modal = el.classList.contains("ph-sheet");
  const before = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  const key = (e: KeyboardEvent) => {
    if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); leave(); return; }
    if (e.key !== "Tab") return;
    const stops = [...el.querySelectorAll<HTMLElement>(FOCUSABLE)].filter(n => !n.closest("[hidden],[inert]"));
    if (!stops.length) { e.preventDefault(); el.focus({ preventScroll: true }); return; }
    const first = stops[0], last = stops[stops.length - 1], active = document.activeElement;
    if (e.shiftKey && (active === first || active === el || !el.contains(active))) { e.preventDefault(); last.focus(); }
    else if (!e.shiftKey && (active === last || !el.contains(active))) { e.preventDefault(); first.focus(); }
  };
  if (modal) {
    if (!el.hasAttribute("tabindex")) el.tabIndex = -1;
    el.addEventListener("keydown", key);
    queueMicrotask(() => { if (el.isConnected && !el.contains(document.activeElement)) el.focus({ preventScroll: true }); });
  }

  return () => {
    removeScrim();
    retireLayer();
    focusout();
    el.removeEventListener("beforetoggle", toggle);
    el.removeEventListener("touchstart", begin);
    el.removeEventListener("touchmove", move);
    el.removeEventListener("touchend", end);
    el.removeEventListener("touchcancel", abandon);
    el.removeEventListener("click", click, true);
    el.removeEventListener("focusin", focusin);
    el.removeEventListener("focusout", focusout);
    el.removeEventListener("keydown", key);
    delete el.dataset.touchSheet;
    if (modal && before?.isConnected && (!document.activeElement || document.activeElement === document.body || el.contains(document.activeElement))) before.focus({ preventScroll: true });
  };
}
