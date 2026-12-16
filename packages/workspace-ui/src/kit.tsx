import { pushLayer } from "./back-stack";
import { bindSheetGesture, outsideSheet } from "./sheet-gesture";
import { createContext, createEffect, createMemo, createSignal, For, on, onCleanup, onMount, Show, splitProps, useContext, type Accessor, type JSX } from "solid-js";
import type { WorkspaceCommand } from "@cortex/workspace-domain";
import { useWs, WsContext } from "./ctx";
import { ScreenActive } from "./freshness";
import { turnLoader } from "./loader-clock";
import { hrefOf, type Route } from "./router";
import { directionOf, viewTransition } from "./view-transition";
import { suppressSelectionClick } from "./link-selection";
import type { Fact } from "./selectors";
import { LoadingBar, Skeleton } from "./skeleton";

/** An icon. A loader, or any icon asked to `spin`, is a small dot that pulses in place: it never turns. */
export const I = (props: { n: string; s?: 12 | 14; class?: string }) => {
  const iconClass = () => `i ${props.s ? `s${props.s} ` : ""}i-${props.n}${props.class ? ` ${props.class}` : ""}`;
  const pulsing = () => props.n === "loader" || /(^|\s)spin(\s|$)/.test(props.class ?? "");
  return <Show when={pulsing()} fallback={<i class={iconClass()} aria-hidden="true" />}>
    <svg class={`${iconClass()} ws-loader`} viewBox="0 0 24 24" fill="none" aria-hidden="true" ref={el => onCleanup(turnLoader(el))}>
      <circle cx="12" cy="12" r="5" fill="currentColor" />
    </svg>
  </Show>;
};

/** Words for something still on its way, with a loader that runs only as long as they are shown. */
export const Loading = (props: { text: string; class?: string }) =>
  <div class={`ws-loading${props.class ? ` ${props.class}` : ""}`} role="status"><I n="loader" s={12} class="spin" /><span>{props.text}</span></div>;

/**
 * Machine details a screen asked for with `wantOverview` (storage, retention, worktrees, the version, GitHub CLI). Until they
 * arrive this says so, or why they could not be read yet, never a stand-in value such as a default or zero.
 */
export function OverviewShown(props: { children: JSX.Element; inline?: boolean }) {
  const ws = useWs();
  const wait = useOverviewWait();
  // A whole panel still waiting for its first read shows the panel skeleton; one whose read failed says why, in words.
  const panel = () => ws.store.overviewIssue() ? <Loading text={wait()!} /> : <div aria-busy="true"><Skeleton kind="panel" label={wait()!} /></div>;
  return <Show when={!wait()} fallback={props.inline ? (ws.store.overviewIssue() ? <span class="cap muted" role="status">{wait()}</span> : <LoadingBar label={wait()!} />) : panel()}>{props.children}</Show>;
}
/**
 * Asks for the machine's overview (`wantOverview`) while the screen that shows its fields is on view and `visible` holds:
 * never for a kept-alive tab in the background or a hidden inspector, so nothing reads it merely because the app started,
 * and nothing keeps rereading it once that screen is gone.
 */
export function useWantOverview(visible: () => unknown = () => true, fresh = false) {
  const ws = useWs(), shown = useContext(ScreenActive);
  createEffect(() => { if (!shown() || !visible()) return; const release = ws.store.wantOverview(fresh); if (release) onCleanup(release); });
}
/** The words for machine details still on their way, or null once they are in. For a description that cannot hold a component. */
export function useOverviewWait() {
  const ws = useWs();
  return () => ws.store.overviewLoaded() ? null : ws.t(ws.store.overviewIssue() ? "overviewIssue" : "overviewLoading");
}

/** A count beside a name. Nothing to count says nothing, so no list ever reads "All 0". */
export const Count = (props: { n: number }) => <Show when={props.n > 0}><span class="n">{props.n}</span></Show>;

export const FactLine = (props: { fact: Fact; class?: string; cutHint?: boolean }) => <span class={`st ${props.fact.tone}${props.class ? ` ${props.class}` : ""}`}>
  <Show when={props.fact.icon}><I n={props.fact.icon!} s={12} class={props.fact.spin ? "spin" : undefined} /></Show><span data-tooltip-cut={props.cutHint ? "" : undefined}>{props.fact.text}</span>
</span>;

/**
 * A list that keeps its rows by name. Read models are rebuilt on every change of the machine, and a plain For would redraw
 * every row for a new object, which reads as a blink under the pointer. Here a row is made once, and only what it says moves.
 */
export function Keyed<T>(props: { each: readonly T[]; by: (item: T) => string; children: (item: Accessor<T>, index: Accessor<number>) => JSX.Element }) {
  const table = createMemo(() => new Map(props.each.map((item, index) => [props.by(item), { item, index }])));
  const keys = createMemo(() => props.each.map(props.by), undefined, { equals: (a, b) => a.length === b.length && a.every((key, i) => key === b[i]) });
  return <For each={keys()}>{key => {
    // A row on its way out still reads what it last held.
    let last = table().get(key)!;
    const entry = () => last = table().get(key) ?? last;
    // Every read of the list makes a new table, so a row hears only when its own item or place really changed: otherwise
    // whatever a row builds from its item would be built again on every update of the list.
    const item = createMemo(() => entry().item), index = createMemo(() => entry().index);
    return props.children(item, index);
  }}</For>;
}

export const BeforeLinkNavigation = createContext<() => void>();

/** History link: a plain left click stays in the app, modified clicks keep their browser meaning. */
export function A(props: { to: Route | string } & JSX.AnchorHTMLAttributes<HTMLAnchorElement>) {
  const ws = useWs();
  const beforeNavigate = useContext(BeforeLinkNavigation);
  const [own, rest] = splitProps(props, ["to", "onClick"]);
  const href = () => typeof own.to === "string" ? own.to : hrefOf(own.to);
  return <a {...rest} href={href()} draggable={false} data-workspace-navigation="" onClick={e => {
    if (suppressSelectionClick(e, e.currentTarget)) return;
    if (typeof own.onClick === "function") (own.onClick as (ev: typeof e) => void)(e);
    if (e.defaultPrevented || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey || e.button !== 0) return;
    e.preventDefault();
    beforeNavigate?.();
    const from = ws.router?.route?.();
    const direction = from ? directionOf(from, own.to) : null;
    if (direction) viewTransition(() => ws.go(own.to), direction); else ws.go(own.to);
  }} />;
}

type Align = "left" | "right" | "up";
/** The mockups anchor menus with CSS anchor positioning; placing from the trigger's box behaves the same in any engine. */
export function popupZoom(pop: HTMLElement) {
  if (pop.currentCSSZoom > 0) return pop.currentCSSZoom;
  // WebKitGTK exposes each element's CSS zoom but does not expose the cumulative value.
  let zoom = 1;
  for (let node: HTMLElement | null = pop; node; node = node.parentElement) {
    const value = getComputedStyle(node).zoom;
    const factor = value?.endsWith("%") ? parseFloat(value) / 100 : Number(value);
    if (factor > 0) zoom *= factor;
  }
  return zoom;
}
const requestedAnchor = new WeakMap<HTMLElement, { trigger: HTMLElement; align: Align }>();
export function showAt(pop: HTMLElement, trigger: HTMLElement, align: Align) {
  requestedAnchor.set(pop, { trigger, align });
  try {
    place(pop, trigger, align);
    pop.showPopover?.();
  } finally { requestedAnchor.delete(pop); }
}
export function place(pop: HTMLElement, trigger: HTMLElement, align: Align) {
  const box = trigger.getBoundingClientRect(), s = pop.style;
  applyPlacement(s, box, align, align === "up" || box.bottom > innerHeight * .7, popupZoom(pop));
}
function applyPlacement(s: CSSStyleDeclaration, box: DOMRect, align: Align, above: boolean, zoom: number) {
  s.inset = "auto";
  s.setProperty("position-area", "none");
  s.margin = "0";
  // A trigger low in the window opens its menu upward, so the last items are never cut off.
  if (above) s.bottom = `${(innerHeight - box.top + 4) / zoom}px`; else s.top = `${(box.bottom + 4) / zoom}px`;
  if (align === "right") s.right = `${(innerWidth - box.right) / zoom}px`; else s.left = `${box.left / zoom}px`;
}
export const closePop = (el: Element | null) => (el?.closest("[popover]") as HTMLElement | null)?.hidePopover?.();
/**
 * Keeps an open popover whole inside the window: one placed against a trigger near an edge (or opened from another menu) moves
 * back in by its overflow, and one taller than the window scrolls inside it. Only `translate` and `max-height` are touched, so
 * the placement itself, from CSS or from `place`, stays as it was for the next opening.
 */
export function keepInside(pop: HTMLElement, margin = 8) {
  pop.style.translate = "";
  if (pop.hasAttribute("data-fit")) { pop.style.maxHeight = ""; pop.style.overflowY = ""; pop.removeAttribute("data-fit"); }
  const r = pop.getBoundingClientRect();
  const zoom = popupZoom(pop);
  if (!r.width || !r.height) return;
  if (r.height > innerHeight - 2 * margin) { pop.style.maxHeight = `${(innerHeight - 2 * margin) / zoom}px`; pop.style.overflowY = "auto"; pop.setAttribute("data-fit", ""); }
  const h = Math.min(r.height, innerHeight - 2 * margin), w = Math.min(r.width, innerWidth - 2 * margin);
  const dx = r.left + w > innerWidth - margin ? innerWidth - margin - w - r.left : r.left < margin ? margin - r.left : 0;
  const dy = r.top + h > innerHeight - margin ? innerHeight - margin - h - r.top : r.top < margin ? margin - r.top : 0;
  if (dx || dy) pop.style.translate = `${Math.round(dx) / zoom}px ${Math.round(dy) / zoom}px`;
}

/**
 * Focus that a dialog or a panel puts on its first control as it opens. The quiet focus line belongs to keyboard movement and no
 * press drew this one, so after a pointer opened it the line still marks where Tab, Enter and Escape act, until focus moves on or
 * the next press (workspace.css). A text field keeps only its caret.
 */
export function placeFocus(el: HTMLElement | null | undefined, options?: FocusOptions) {
  if (!el) return;
  el.focus(options);
  // A text field shows its caret instead, as it does for the keyboard.
  if (document.activeElement !== el || document.documentElement.hasAttribute("data-keyboard") || el.matches("textarea, input:not([type='checkbox'], [type='radio']), [contenteditable]")) return;
  el.setAttribute("data-placed-focus", "");
  const clear = () => { el.removeAttribute("data-placed-focus"); el.removeEventListener("blur", clear); window.removeEventListener("pointerdown", clear, true); };
  el.addEventListener("blur", clear);
  window.addEventListener("pointerdown", clear, true);
}

/**
 * Native popover: light dismiss and Escape come from the platform. A popover role carries its label: a menu when it holds menu
 * items, otherwise a non-modal dialog, unless `role` says otherwise.
 */
/** A native disclosure whose body exists only while it is open. */
export function LazyDetails(props: { class?: string; open?: boolean; summary: JSX.Element; children: JSX.Element }) {
  const [opened, setOpened] = createSignal(props.open ?? false);
  // `open` is a default that a refresh may recompute: once the reader has opened or closed it, their choice stands.
  let chosen = false;
  createEffect(on(() => props.open, open => { if (open !== undefined && !chosen) setOpened(open); }, { defer: true }));
  return <details class={props.class} open={opened()} on:toggle={event => { const open = event.currentTarget.open; if (open !== opened()) chosen = true; setOpened(open); }}>
    {props.summary}<Show when={opened()}>{props.children}</Show>
  </details>;
}

export function Pop(props: { id: string; manual?: boolean; lazy?: boolean; class?: string; align?: Align; label?: string; role?: "menu" | "dialog"; style?: JSX.CSSProperties; children: JSX.Element; ref?: (el: HTMLDivElement) => void; onKeyDown?: JSX.EventHandler<HTMLDivElement, KeyboardEvent> }) {
  let el!: HTMLDivElement;
  const [opened, setOpened] = createSignal(false);
  const name = () => { if (!props.role) el.setAttribute("role", el.querySelector("[role='menuitem']") ? "menu" : "dialog"); };
  let trigger: HTMLElement | null = null;
  let align: Align | undefined;
  let frame = 0;
  const position = () => {
    frame = 0;
    if (trigger && !trigger.isConnected) {
      // The trigger remounted while the popup stayed open: find its replacement, else leave the popup where it is.
      trigger = [...document.querySelectorAll<HTMLElement>("[popovertarget]")].find(button => button.getAttribute("popovertarget") === props.id && button.getBoundingClientRect().width > 0) ?? null;
      if (!trigger) { keepInside(el); return; }
    }
    if (!trigger || !align) { keepInside(el); return; }
    if (document.documentElement.dataset.shell === "phone" || document.documentElement.dataset.sheetUi !== undefined) return;
    const box = trigger.getBoundingClientRect();
    const above = Math.max(0, box.top - 12), below = Math.max(0, innerHeight - box.bottom - 12);
    el.style.maxHeight = "";
    const height = el.getBoundingClientRect().height;
    const preferAbove = align === "up" || box.bottom > innerHeight * .7;
    const up = preferAbove ? height <= above || above >= below : height > below && above > below;
    const zoom = popupZoom(el);
    applyPlacement(el.style, box, align, up, zoom);
    const room = up ? above : below;
    if (height > room) el.style.maxHeight = `${room / zoom}px`;
    keepInside(el);
  };
  const follow = (e: Event) => {
    if (e.target instanceof Node && el.contains(e.target)) return;
    if (!frame) frame = requestAnimationFrame(position);
  };
  const stop = () => {
    window.removeEventListener("scroll", follow, true);
    window.removeEventListener("resize", follow);
    if (frame) cancelAnimationFrame(frame);
    frame = 0;
  };
  onCleanup(stop);
  const onBefore = (e: Event) => {
    stop();
    const open = (e as ToggleEvent).newState === "open";
    if (props.lazy) setOpened(open);
    if (!open) return;
    name();
    const requested = requestedAnchor.get(el);
    align = requested?.align ?? props.align;
    trigger = null;
    if (!align) return;
    const source = (e as ToggleEvent).source;
    const focused = document.activeElement;
    const scope = el.closest(".ws-pane") ?? document;
    trigger = requested?.trigger ?? (source instanceof HTMLElement ? source
      : focused instanceof HTMLElement && focused.getAttribute("popovertarget") === props.id && scope.contains(focused) ? focused
      : [...scope.querySelectorAll<HTMLElement>("[popovertarget]")].find(button => button.getAttribute("popovertarget") === props.id && !button.closest("[hidden],[inert],[data-parked]") && button.getBoundingClientRect().width > 0) ?? null);
    if (trigger) place(el, trigger, align);
  };
  const onToggle = (e: Event) => {
    if ((e as ToggleEvent).newState !== "open") return;
    position();
    if (trigger) {
      window.addEventListener("scroll", follow, true);
      window.addEventListener("resize", follow);
    }
  };
  onMount(() => {
    onCleanup(bindSheetGesture(el, () => el.hidePopover?.()));
    name();
    el.addEventListener("beforetoggle", onBefore);
    el.addEventListener("toggle", onToggle);
    if (props.lazy && typeof ResizeObserver !== "undefined") {
      const resize = new ResizeObserver(() => { if (opened()) position(); });
      resize.observe(el);
      onCleanup(() => resize.disconnect());
    }
  });
  return <div ref={r => { el = r; props.ref?.(r); }} popover={props.manual ? "manual" : "auto"} id={props.id} class={props.class} style={props.style} role={props.role} aria-label={props.label} on:keydown={props.onKeyDown}><Show when={!props.lazy || opened()}>{props.children}</Show></div>;
}
/** Moves keyboard focus among an open menu's items, in their current DOM order. */
export function navigateMenu(e: KeyboardEvent & { currentTarget: HTMLElement }) {
  if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(e.key)) return;
  const items = [...e.currentTarget.querySelectorAll<HTMLElement>("[role=menuitem]")].filter(item =>
    !item.closest("[hidden], [inert]") && (item.checkVisibility?.() ?? true));
  if (!items.length) return;
  const index = items.indexOf(document.activeElement as HTMLElement);
  e.preventDefault();
  const next = e.key === "Home" ? 0 : e.key === "End" ? items.length - 1
    : e.key === "ArrowDown" ? (index + 1) % items.length : (index <= 0 ? items.length : index) - 1;
  items[next].focus();
}
/** A disabled item names its reason in one short line; the whole sentence stays in `data-why` for the tooltip, so a long reason never widens the menu. */
export const REASON_HINT_MAX = 72;
export const briefReason = (why: string, max = REASON_HINT_MAX) => { const one = why.replace(/\s+/g, " ").trim(); return one.length > max ? `${one.slice(0, max - 1).trimEnd()}…` : one; };
export function MenuItem(props: { option?: boolean; autofocus?: boolean; actionId?: string; icon?: string; label: JSX.Element; sub?: string; keys?: string; count?: string; check?: boolean; danger?: boolean; disabled?: string; needs?: WorkspaceCommand["type"]; onSelect?: () => void }) {
  const ws = useWs();
  // Read through a memo: a conditional prop read in a click handler would otherwise build a computation with no owner.
  const disabled = createMemo(() => props.disabled ?? (props.needs ? ws.gate(props.needs) : undefined));
  return <Show when={props.option || !disabled()}><button type="button" class={`mi${props.danger ? " mi-danger" : ""}`} role="menuitem" autofocus={props.autofocus} data-task-action={props.actionId} aria-disabled={disabled() ? "true" : undefined} data-why={disabled()}
    onClick={e => { const at = e.currentTarget; if (disabled()) return; closePop(at); props.onSelect?.(); }}>
    <Show when={props.icon}><I n={props.icon!} /></Show>
    <span class="grow">{props.label}<Show when={props.sub}><span class="sub">{props.sub}</span></Show><Show when={disabled()}>{why => <span class="sub mi-why">{briefReason(why())}</span>}</Show></span>
    <Show when={props.keys && ws.keys(props.keys)}>{keys => <span class="kbd">{keys()}</span>}</Show>
    <Show when={props.count}><span class="kbd">{props.count}</span></Show>
    <Show when={props.check}><I n="check" s={14} /></Show>
  </button></Show>;
}

let titles = 0;
/**
 * Native modal: the rest of the app is inert while it is open, and focus returns to where it was. Its visible title (its first heading) is its accessible name, so a title naming the worker, file or task is
 * also what a screen reader says; `label` names a dialog with no heading, and stays on it as `data-dialog` for finding it.
 */
export function Modal(props: { open: boolean; onClose: () => void; onDismiss?: () => void; label: string; class?: string; children: JSX.Element }) {
  let el!: HTMLDialogElement, back: HTMLElement | null = null;
  const [title, setTitle] = createSignal<string | null>(null);
  const named = () => { const h = el.querySelector<HTMLElement>("h2"); if (h && !h.id) h.id = `dlg-title-${++titles}`; setTitle(h?.id ?? null); };
  onMount(() => { const watch = new MutationObserver(named); watch.observe(el, { childList: true, subtree: true }); onCleanup(() => watch.disconnect()); named(); });
  const ws = useContext(WsContext);
  const [priorReceipt, setPriorReceipt] = createSignal(ws?.store.receipt());
  const error = () => { const r = ws?.store.receipt(); return r && r !== priorReceipt() && !r.ok ? r.message : null; };
  const close = () => {
    if (!el.open) return;
    if (typeof el.close === "function") el.close(); else el.removeAttribute("open");
    const target = back?.isConnected ? back : document.querySelector<HTMLElement>("main[tabindex]");
    target?.focus({ preventScroll: true });
  };
  // An open modal is a layer: Back (the phone's button, a browser's at narrow width) closes it the way its own dismissal does.
  let retire: (() => void) | undefined;
  createEffect(on(() => props.open, open => {
    retire?.(); retire = undefined;
    if (open) {
      retire = pushLayer(() => (props.onDismiss ?? props.onClose)());
      setPriorReceipt(() => ws?.store.receipt());
      back = document.activeElement as HTMLElement | null;
      if (!el.open) { if (typeof el.showModal === "function") el.showModal(); else el.setAttribute("open", ""); }
      named();
      placeFocus(el.querySelector<HTMLElement>("[data-autofocus]"));
    } else close();
  }));
  onCleanup(() => { retire?.(); close(); });
  onMount(() => onCleanup(bindSheetGesture(el, () => (props.onDismiss ?? props.onClose)())));
  return <dialog ref={el} class={`dlg ${props.class ?? ""}`} data-dialog={props.label} aria-labelledby={title() ?? undefined} aria-label={title() ? undefined : props.label}
    onCancel={e => { e.preventDefault(); props.onClose(); }}
    onClick={e => { if (e.target === el && outsideSheet(el, e.clientX, e.clientY)) (props.onDismiss ?? props.onClose)(); }}>
    <Show when={props.open}>{props.children}<Show when={error()}>{message => <div class="dlg-b ws-err" role="alert">{message()}</div>}</Show></Show>
  </dialog>;
}

export { createFollow } from "./follow";

/**
 * A long column of rows in normal flow. Every row is rendered once and the engine paints only what is in view, so scrolling
 * runs no script and changes nothing in the page. (Windowing rows in and out on each scroll event built, measured and
 * re-placed cards while the owner scrolled, which dropped frames in WebKitGTK; test/scroll-perf.driver.mjs measures it.) Keys stay
 * stable across snapshots, so an updated record redraws inside its row and the focused row keeps its focus.
 */
export function RowList<T>(props: {
  items: T[]; keyOf: (item: T) => string; gap?: number;
  class?: string; label?: string; header?: JSX.Element; style?: JSX.CSSProperties; onKeyDown?: (e: KeyboardEvent) => void;
  render: (item: Accessor<T>) => JSX.Element;
}) {
  const keys = createMemo(() => props.items.map(props.keyOf), undefined, { equals: (a, b) => a.length === b.length && a.every((key, i) => key === b[i]) });
  const at = createMemo(() => new Map(keys().map((key, i) => [key, i])));
  const item = (key: string) => props.items[at().get(key) ?? 0];
  return <div class={props.class} style={props.style} role="group" aria-label={props.label} onKeyDown={e => props.onKeyDown?.(e)}>
    {props.header}
    <div class="v-inner" style={{ gap: `${props.gap ?? 0}px` }}>
      <For each={keys()}>{key => <div class="v-row" data-key={key}><Show when={at().has(key)}>{props.render(() => item(key))}</Show></div>}</For>
    </div>
  </div>;
}
