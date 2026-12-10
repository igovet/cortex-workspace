import { createEffect, createMemo, createSignal, For, onCleanup, onMount, Show, type Accessor, type JSX } from "solid-js";
import { Keyed } from "./kit";

/** What a window shows when the scroller has no layout yet (first frame, or a test DOM): enough rows to fill a tall pane. */
export const WINDOW_FALLBACK_VIEWPORT = 900;
const OVERSCAN = 10;

/**
 * The slice of `total` equal-height rows a scroller shows. `offset` is how far the list starts below the top of the
 * scroller's content, so several lists can share one scroller.
 */
export function windowRange(total: number, rowHeight: number, scrollTop: number, viewport: number, offset = 0, overscan = OVERSCAN) {
  if (total <= 0 || rowHeight <= 0) return { start: 0, end: 0 };
  const first = Math.floor((scrollTop - offset) / rowHeight), last = Math.ceil((scrollTop - offset + (viewport || WINDOW_FALLBACK_VIEWPORT)) / rowHeight);
  const start = Math.max(0, Math.min(total, first - overscan)), end = Math.max(start, Math.min(total, last + overscan));
  return { start, end };
}

export function scrollParent(el: HTMLElement): HTMLElement | null {
  for (let p = el.parentElement; p; p = p.parentElement) { const o = getComputedStyle(p).overflowY; if (o === "auto" || o === "scroll") return p; }
  return null;
}

/**
 * A list of equal-height rows that keeps only the rows near the visible part of its scroll container in the page, so a
 * list of thousands costs what a screenful costs. Rows keep their nodes by key as the window moves. `height` is the
 * row's height in pixels until the first drawn row is measured.
 */
export function Windowed<T>(props: { each: readonly T[]; by: (item: T) => string; height: number; children: (item: Accessor<T>, index: Accessor<number>) => JSX.Element }) {
  let box!: HTMLDivElement;
  const [rowHeight, setRowHeight] = createSignal(props.height);
  const [scroll, setScroll] = createSignal({ top: 0, viewport: 0, offset: 0 }, { equals: (a, b) => a.top === b.top && a.viewport === b.viewport && a.offset === b.offset });
  const range = createMemo(() => { const s = scroll(); return windowRange(props.each.length, rowHeight(), s.top, s.viewport, s.offset); }, undefined, { equals: (a, b) => a.start === b.start && a.end === b.end });
  const slice = createMemo(() => props.each.slice(range().start, range().end));
  onMount(() => {
    const scroller = scrollParent(box);
    if (!scroller) return;
    let frame = 0;
    const read = () => {
      frame = 0;
      const offset = box.getBoundingClientRect().top - scroller.getBoundingClientRect().top + scroller.scrollTop;
      setScroll({ top: scroller.scrollTop, viewport: scroller.clientHeight, offset: Math.round(offset) });
    };
    const soon = () => { if (!frame) frame = requestAnimationFrame(read); };
    read();
    scroller.addEventListener("scroll", soon, { passive: true });
    const resize = typeof ResizeObserver === "function" ? new ResizeObserver(soon) : null;
    resize?.observe(scroller);
    onCleanup(() => { scroller.removeEventListener("scroll", soon); resize?.disconnect(); if (frame) cancelAnimationFrame(frame); });
    // A rule of the page may make a row taller than `height`; the first real row says so.
    createEffect(() => {
      slice();
      queueMicrotask(() => { const row = box.firstElementChild?.firstElementChild as HTMLElement | null; const h = row?.getBoundingClientRect().height ?? 0; if (h > 0 && Math.abs(h - rowHeight()) >= 1) { setRowHeight(h); soon(); } });
    });
  });
  return <div ref={box} class="vwin" style={{ position: "relative", height: `${props.each.length * rowHeight()}px` }}>
    <div class="vwin-rows" style={{ position: "absolute", left: 0, right: 0, top: `${range().start * rowHeight()}px` }}>
      <Keyed each={slice()} by={props.by}>{props.children}</Keyed>
    </div>
  </div>;
}

/**
 * Builds `children` when the block comes within a screen or two of its scroll container's view, and keeps them from then
 * on. Until then a blank block of the estimated height holds the place, so a long page of expensive blocks (one diff per
 * changed file) draws only what is read. Without IntersectionObserver everything draws at once.
 */
export function Lazy(props: { estimate: number; children: JSX.Element }) {
  let box!: HTMLDivElement;
  const [near, setNear] = createSignal(typeof IntersectionObserver !== "function");
  onMount(() => {
    if (near()) return;
    const root = scrollParent(box);
    const watch = new IntersectionObserver(entries => { if (entries.some(e => e.isIntersecting)) { setNear(true); watch.disconnect(); } }, { root, rootMargin: "800px 0px" });
    watch.observe(box);
    onCleanup(() => watch.disconnect());
  });
  return <Show when={near()} fallback={<div ref={box} class="vwin-lazy" aria-hidden="true" style={{ height: `${props.estimate}px` }} />}>{props.children}</Show>;
}

/** The most rows a list of varied-height rows (cards, menu rows) draws before the reader asks for more. */
export const CAPPED_ROWS = 40;

/**
 * The first `limit` items of a list of rows that cannot be windowed (their heights vary), then a button that adds `limit`
 * more. An item `keep` names (the one picked, say) is drawn even beyond the limit, so a selection never disappears.
 */
export function Capped<T>(props: { each: readonly T[]; limit?: number; keep?: (item: T) => boolean; noun: string; children: (item: T) => JSX.Element }) {
  const step = () => props.limit ?? CAPPED_ROWS;
  const [shown, setShown] = createSignal(step());
  const rows = createMemo(() => props.each.length <= shown() ? props.each : props.each.filter((item, i) => i < shown() || !!props.keep?.(item)));
  const hidden = () => props.each.length - rows().length;
  return <>
    <For each={rows()}>{props.children}</For>
    <Show when={hidden() > 0}>
      <button type="button" class="lnk ws-capped-more" onClick={() => setShown(n => n + step())}>Show {Math.min(hidden(), step())} more of {hidden()} {props.noun}</button>
    </Show>
  </>;
}
