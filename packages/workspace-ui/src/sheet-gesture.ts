const scrimOwners = new WeakMap<EventTarget, HTMLElement>();

export function isSheetScrim(target: EventTarget | null, sheet: HTMLElement) {
  return target !== null && scrimOwners.get(target) === sheet;
}

/** A native dialog backdrop targets the panel itself, with coordinates outside its box. */
export function outsideSheet(el: HTMLElement, x: number, y: number) {
  const box = el.getBoundingClientRect();
  return x < box.left || x >= box.right || y < box.top || y >= box.bottom;
}

export function bindSheetGesture(el: HTMLElement, dismiss: () => void) {
  el.dataset.touchSheet = "";
  const enabled = () => el.matches(".ph-sheet,.sidechat-sheet") || document.documentElement.dataset.shell === "phone"
    || !!document.querySelector(".ws-app[data-compact-web]") || (el.classList.contains("ws-worker-pop") && innerWidth <= 900);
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
  const toggle = (event: Event) => {
    if (event.target !== el) return;
    removeScrim();
    if ((event as ToggleEvent).newState !== "open" || !el.hasAttribute("popover") || !enabled()) return;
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
  let start: { x: number; y: number; id: number; outside: boolean } | null = null;
  const cancel = () => { start = null; };
  const begin = (e: TouchEvent) => {
    cancel();
    const target = e.target, t = e.touches[0];
    if (!enabled() || e.touches.length !== 1 || !(target instanceof Element) || (target !== scrim && target.closest("[data-touch-sheet]") !== el)) return;
    const outside = target === scrim || (target === el && outsideSheet(el, t.clientX, t.clientY));
    if (outside) {
      // Cancel synthesis before the native light-dismiss can expose an underlying button.
      e.preventDefault();
      e.stopPropagation();
    } else {
      if (target.closest("input,textarea,select,[contenteditable=true]") || document.getSelection()?.isCollapsed === false) return;
      for (let node: Element | null = target; node; node = node.parentElement) {
        if (node.scrollTop > 1 && /auto|scroll|overlay/.test(getComputedStyle(node).overflowY)) return;
        if (node === el) break;
      }
    }
    start = { id: t.identifier, x: t.clientX, y: t.clientY, outside };
  };
  const move = (e: TouchEvent) => {
    if (!start) return;
    const t = e.touches[0];
    if (e.touches.length !== 1 || t.identifier !== start.id) return cancel();
    const dy = t.clientY - start.y, dx = Math.abs(t.clientX - start.x);
    if (dy < -8 || (dx > 12 && dx > dy)) return cancel();
    if (dy > 12 && dy > dx * 1.5 && e.cancelable) e.preventDefault();
  };
  const end = (e: TouchEvent) => {
    const from = start, t = e.changedTouches[0];
    cancel();
    if (!from || !t || t.identifier !== from.id || e.touches.length) return;
    const dy = t.clientY - from.y, dx = Math.abs(t.clientX - from.x);
    if (!from.outside && (dy < 60 || dy < dx * 1.5)) return;
    if (e.cancelable) e.preventDefault();
    e.stopPropagation();
    dismiss();
  };
  const click = (e: MouseEvent) => {
    if (enabled() && (e.target === scrim || (e.target === el && outsideSheet(el, e.clientX, e.clientY)))) {
      e.preventDefault();
      e.stopImmediatePropagation();
      dismiss();
    }
  };
  function listen(surface: HTMLElement) {
    surface.addEventListener("touchstart", begin, { passive: false });
    surface.addEventListener("touchmove", move, { passive: false });
    surface.addEventListener("touchend", end, { passive: false });
    surface.addEventListener("touchcancel", cancel);
    surface.addEventListener("click", click, true);
  }
  listen(el);
  return () => {
    removeScrim();
    el.removeEventListener("beforetoggle", toggle);
    el.removeEventListener("touchstart", begin);
    el.removeEventListener("touchmove", move);
    el.removeEventListener("touchend", end);
    el.removeEventListener("touchcancel", cancel);
    el.removeEventListener("click", click, true);
    delete el.dataset.touchSheet;
  };
}
