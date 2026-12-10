import { createComputed, createMemo, createSignal, For, onCleanup, onMount, untrack, type Accessor, type JSX } from "solid-js";
import { sameItems } from "./row-slots";

const ESTIMATE = 96, OVERSCAN = 500;
/** A slice of row building: after this long (ms) rows still to draw wait for the next frame, so a keystroke or a wheel step is
 *  never queued behind more than one slice. */
export const SLICE_MS = 6;
let slicing = true;
/** Rows are built in slices (the default). A test environment with no layout, where every slice is instant, builds them at once. */
export const sliceRows = (on: boolean) => { slicing = on; };
export type HistoryPosition = { id: string; offset: number };

/** Prefix sums for variable-height rows. A resize changes only the containing sums. */
export class HistoryLayout {
  readonly index: Map<string, number>;
  private sums: Float64Array;
  private heights: Float64Array;
  constructor(readonly ids: readonly string[], sizes: ReadonlyMap<string, number>) {
    this.index = new Map(ids.map((id, i) => [id, i]));
    this.sums = new Float64Array(ids.length + 1);
    this.heights = Float64Array.from(ids, id => sizes.get(id) ?? ESTIMATE);
    for (let i = 1; i < this.sums.length; i++) {
      this.sums[i] += this.heights[i - 1];
      const next = i + (i & -i);
      if (next < this.sums.length) this.sums[next] += this.sums[i];
    }
  }
  set(i: number, height: number) {
    const delta = height - this.heights[i];
    this.heights[i] = height;
    for (let k = i + 1; k < this.sums.length; k += k & -k) this.sums[k] += delta;
  }
  before(i: number) {
    let n = 0;
    for (let k = i; k > 0; k -= k & -k) n += this.sums[k];
    return n;
  }
  at(offset: number) {
    let i = 0;
    for (let step = 2 ** Math.floor(Math.log2(Math.max(1, this.ids.length))); step >= 1; step /= 2) {
      const next = i + step;
      if (next < this.sums.length && this.sums[next] <= offset) {
        i = next;
        offset -= this.sums[next];
      }
    }
    return Math.max(0, Math.min(i, this.ids.length - 1));
  }
  window(top: number, height: number) {
    const first = height > 0 ? this.at(Math.max(0, top - OVERSCAN)) : Math.max(0, this.ids.length - 32);
    const end = height > 0 ? this.at(top + height + OVERSCAN) + 1 : this.ids.length;
    return this.ids.slice(first, end);
  }
}

export function createHistoryWindow(ids: Accessor<string[]>, scroller: () => HTMLElement | undefined) {
  const sizes = new Map<string, number>();
  const layout = createMemo(() => {
    const next = new HistoryLayout(ids(), sizes);
    for (const id of sizes.keys()) if (!next.index.has(id)) sizes.delete(id);
    return next;
  });
  const [revision, changed] = createSignal(0);
  type Viewport = { top: number; height: number; anchor?: string; anchorTop: number; total: number; following: boolean };
  const [viewport, setViewport] = createSignal<Viewport>({ top: 0, height: 0, anchorTop: 0, total: 0, following: true },
    { equals: (a, b) => a.top === b.top && a.height === b.height && a.anchor === b.anchor
      && a.anchorTop === b.anchorTop && a.total === b.total && a.following === b.following });
  const [target, setTarget] = createSignal<string>();
  const [restoring, setRestoring] = createSignal<{ bookmark: HistoryPosition }>();
  const [pinned, setPinned] = createSignal<string>();
  let list: HTMLDivElement | undefined, observer: ResizeObserver | undefined;
  const elements = new Map<string, HTMLDivElement>();
  const top = (box: HTMLElement) => box.getBoundingClientRect().top + box.clientTop - (list?.getBoundingClientRect().top ?? 0);
  const sync = (following = false) => {
    const box = scroller();
    if (box && list) {
      const index = layout(), offset = top(box), at = index.at(offset);
      const anchor = index.ids[at], anchorTop = index.before(at), total = index.before(index.ids.length);
      setViewport({ top: offset, height: box.clientHeight, anchor, anchorTop, total, following });
      if (!following && anchor !== undefined && offset <= total) return { id: anchor, offset: offset - anchorTop };
    }
  };
  const visible = createMemo(() => {
    revision();
    const view = viewport(), index = layout();
    const anchorIndex = view.anchor === undefined ? undefined : index.index.get(view.anchor);
    // A publish updates estimated geometry before the follow controller can
    // restore scrollTop. Keep the existing viewport's rows mounted across it.
    const delta = view.following ? index.before(index.ids.length) - view.total
      : anchorIndex === undefined ? 0 : index.before(anchorIndex) - view.anchorTop;
    const saved = restoring()?.bookmark, savedIndex = saved && index.index.get(saved.id);
    // On reopen, mount the bookmarked neighborhood using estimates before
    // applying its offset. The saved row may be taller than an estimate.
    const range = savedIndex === undefined ? index.window(view.top + delta, view.height)
      : index.window(index.before(savedIndex), scroller()?.clientHeight ?? view.height);
    for (const id of [target(), pinned(), saved?.id ?? view.anchor]) {
      if (id !== undefined && index.index.has(id) && !range.includes(id)) range.push(id);
    }
    return range.sort((a, b) => index.index.get(a)! - index.index.get(b)!);
  }, undefined, { equals: (a, b) => !!a && !!b && sameItems(a, b) });
  const locate = (bookmark: HistoryPosition) => {
    const box = scroller(), i = layout().index.get(bookmark.id);
    if (!box || !list || i === undefined) return;
    return box.scrollTop - top(box) + layout().before(i) + bookmark.offset;
  };
  const setHeight = (index: HistoryLayout, element: HTMLDivElement, height: number) => {
    const id = element.dataset.historyRow!, i = index.index.get(id);
    if (i === undefined || elements.get(id) !== element || !element.isConnected
      || !height || Math.abs((sizes.get(id) ?? ESTIMATE) - height) < .1) return false;
    sizes.set(id, height);
    index.set(i, height);
    return true;
  };
  const cancelRestore = () => setRestoring(undefined);
  const restore = (bookmark: HistoryPosition, place: (top?: number) => void) => {
    if (!scroller() || !list || !layout().index.has(bookmark.id)) return false;
    const request = { bookmark };
    setRestoring(request);
    queueMicrotask(() => {
      if (restoring() !== request) return;
      const index = layout();
      const heights = [...elements.values()].map(row => [row, row.getBoundingClientRect().height] as const);
      let resized = false;
      for (const [row, height] of heights) if (setHeight(index, row, height)) resized = true;
      if (resized) changed(n => n + 1);
      // One correction, before the next browser input or paint. Normal
      // observation takes over any later changes to the measured layout.
      place(locate(bookmark));
      if (restoring() === request) cancelRestore();
    });
    return true;
  };
  const show = (id: string, reveal: (row: HTMLDivElement) => void) => {
    cancelRestore();
    setTarget(id);
    queueMicrotask(() => {
      if (target() !== id) return;
      const row = elements.get(id);
      if (row?.isConnected) reveal(row);
      sync();
      setTarget(undefined);
    });
  };
  onCleanup(cancelRestore);
  onMount(() => {
    const focus = (event: FocusEvent) => {
      const node = event.target as Element | null;
      if (node?.closest?.("dialog[open], [popover]")) return;
      const row = node?.closest?.<HTMLElement>("[data-history-row]");
      setPinned(row && list?.contains(row) ? row.dataset.historyRow : undefined);
    };
    document.addEventListener("focusin", focus);
    onCleanup(() => document.removeEventListener("focusin", focus));
  });
  const Feed = (props: { children: (id: string) => JSX.Element; onMeasure: () => void }) => {
    const mounted = new Set<HTMLDivElement>();
    let scheduled = false, followScheduled = false, disposed = false;
    onCleanup(() => { disposed = true; mounted.clear(); });
    const notifyFollow = () => {
      if (followScheduled) return;
      followScheduled = true;
      queueMicrotask(() => {
        followScheduled = false;
        if (!disposed && list?.isConnected) props.onMeasure();
      });
    };
    const measureMounted = () => {
      scheduled = false;
      if (disposed) return;
      const index = layout();
      // Read the entire mounted batch before writing any positions.
      const heights = [...mounted].map(row => [row, row.getBoundingClientRect().height] as const);
      mounted.clear();
      let resized = false;
      for (const [row, height] of heights) if (setHeight(index, row, height)) resized = true;
      if (resized) {
        changed(n => n + 1);
        notifyFollow();
      }
    };
    onMount(() => {
      if (typeof ResizeObserver === "undefined") return;
      observer = new ResizeObserver(entries => {
        const index = layout();
        let resized = false;
        for (const { target, borderBoxSize } of entries ?? []) {
          const element = target as HTMLDivElement;
          const height = borderBoxSize?.[0]?.blockSize ?? element.getBoundingClientRect().height;
          if (setHeight(index, element, height)) resized = true;
        }
        if (resized) {
          // ResizeObserver runs before paint. Apply the whole batch now: waiting
          // for another frame paints rows at estimated, potentially overlapping positions.
          changed(n => n + 1);
          notifyFollow();
        }
      });
      for (const el of elements.values()) observer.observe(el);
      onCleanup(() => observer?.disconnect());
    });
    const mount = (id: string, el: HTMLDivElement) => {
      elements.set(id, el);
      observer?.observe(el);
      // A newly mounted row can otherwise wait for ResizeObserver's next
      // delivery when another delivery is already in progress.
      mounted.add(el);
      if (!scheduled) { scheduled = true; queueMicrotask(measureMounted); }
      onCleanup(() => {
        mounted.delete(el);
        observer?.unobserve?.(el);
        elements.delete(id);
      });
    };
    // Rows that come into the window are built a slice at a time, nearest the viewport first, not all in one task: a screen of
    // never-drawn Markdown replies took up to 150 ms to build in one. The row a reader asked for (`show`, a restored
    // bookmark, the focused row, the anchor) is built at once. The slices run outside Solid's update batch (a microtask, then
    // one per frame), so each row is in the document, and its time counted, before the next is taken. Before the viewport is
    // measured the newest rows come first.
    const [drawn, setDrawn] = createSignal<string[]>([], { equals: sameItems });
    const have = new Set<string>();
    let frame = 0, timer: ReturnType<typeof setTimeout> | undefined, pending = 0;
    const idle = () => { pending++; if (frame) cancelAnimationFrame(frame); if (timer !== undefined) clearTimeout(timer); frame = 0; timer = undefined; };
    onCleanup(idle);
    const inputWaiting = () => { try { return (navigator as unknown as { scheduling?: { isInputPending?: () => boolean } }).scheduling?.isInputPending?.() === true; } catch { return false; } };
    const order = (list: string[]) => { const index = layout().index; return list.sort((a, b) => index.get(a)! - index.get(b)!); };
    const forget = (want: string[]) => { const wanted = new Set(want); for (const id of [...have]) if (!wanted.has(id)) have.delete(id); };
    const schedule = (first: boolean) => {
      idle();
      const token = pending;
      const run = () => { if (token === pending && !disposed) pump(); };
      if (first) queueMicrotask(run);
      else if (typeof document !== "undefined" && document.hidden) timer = setTimeout(() => { timer = undefined; run(); }, 50);
      else frame = requestAnimationFrame(() => { frame = 0; run(); });
    };
    /** The window changed: rows no longer wanted go, rows asked for come at once, the rest wait for a slice. */
    const reconcile = () => {
      const want = visible(), view = untrack(viewport);
      forget(want);
      const must = new Set([target(), pinned(), restoring()?.bookmark.id, view.anchor]);
      for (const id of want) if (!slicing || must.has(id)) have.add(id);
      setDrawn(want.filter(id => have.has(id)));
      if (have.size < want.length) schedule(true);
    };
    /** One slice, outside any batch: rows are taken nearest the viewport until the slice is spent or input waits. */
    const pump = () => {
      const want = visible(), index = layout(), view = viewport();
      forget(want);
      const middle = view.top + view.height / 2, place = (id: string) => Math.abs(index.before(index.index.get(id) ?? 0) - middle);
      const missing = want.filter(id => !have.has(id));
      const queue = view.height > 0 ? missing.sort((a, b) => place(a) - place(b)) : missing.reverse();
      const start = performance.now();
      let taken = 0;
      for (const id of queue) {
        if (taken > 0 && (performance.now() - start > SLICE_MS || inputWaiting())) break;
        have.add(id); taken++;
        setDrawn(want.filter(row => have.has(row)));
      }
      if (have.size < want.length) schedule(false);
    };
    createComputed(() => { visible(); target(); pinned(); restoring(); reconcile(); });
    return <div class="ws-history-window" data-follow-window="" ref={list}
      style={{ height: `${(revision(), layout().before(ids().length))}px` }}>
      <For each={drawn()}>{id => <div class="ws-history-row" data-history-row={id} ref={el => mount(id, el)}
        style={{ top: `${(revision(), layout().before(layout().index.get(id) ?? 0))}px` }}>{props.children(id)}</div>}</For>
    </div>;
  };
  return { Feed, sync, restore, cancelRestore, show, row: (id: string) => elements.get(id) };
}

// Retain a row identity and offset only, independently of the closed transcript.
const byScope = new WeakMap<object, Map<string, HistoryPosition>>();
export const historyPosition = (scope: object, key: string) => byScope.get(scope)?.get(key);
export function saveHistoryPosition(scope: object, key: string, position?: HistoryPosition) {
  let bookmarks = byScope.get(scope);
  if (!bookmarks) byScope.set(scope, bookmarks = new Map());
  bookmarks.delete(key);
  if (!position) return;
  bookmarks.set(key, position);
  if (bookmarks.size > 128) bookmarks.delete(bookmarks.keys().next().value!);
}
