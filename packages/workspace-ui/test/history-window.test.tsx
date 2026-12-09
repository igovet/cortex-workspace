import { afterEach, expect, it, vi } from "vitest";
import { createSignal, onMount } from "solid-js";
import { render } from "solid-js/web";
import { createHistoryWindow, HistoryLayout, historyPosition, saveHistoryPosition } from "../src/history-window";

afterEach(() => {
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

it("locates a viewport in 10,000 mixed-height rows after a resize and prepend", () => {
  const ids = Array.from({ length: 10_000 }, (_, i) => `row-${i}`);
  const sizes = new Map(ids.map((id, i) => [id, i % 2 ? 40 : 180]));
  const layout = new HistoryLayout(ids, sizes);
  const mid = 5000;
  expect(layout.at(layout.before(mid) + 35)).toBe(mid);
  expect(layout.window(layout.before(mid) + 35, 620)).toContain(ids[mid]);
  expect(layout.window(layout.before(mid) + 35, 620).length).toBeLessThan(30);

  layout.set(mid - 1, 200);
  expect(layout.before(mid)).toBe(550_160);
  sizes.set(ids[mid - 1], 200);
  const earlier = new HistoryLayout(["earlier", ...ids], sizes);
  expect(earlier.index.get(ids[mid])).toBe(mid + 1);
  expect(earlier.before(mid + 1) - layout.before(mid)).toBe(96);
});

it("mounts only a window and reveals an offscreen match by identity", async () => {
  const ids = Array.from({ length: 10_000 }, (_, i) => `row-${i}`);
  let show!: (id: string, reveal: (row: HTMLDivElement) => void) => void;
  let sync!: () => void;
  const dispose = render(() => {
    const [rows] = createSignal(ids);
    let box!: HTMLDivElement;
    const windowed = createHistoryWindow(rows, () => box);
    show = windowed.show;
    sync = windowed.sync;
    onMount(() => {
      Object.defineProperty(box, "clientHeight", { value: 620 });
      windowed.sync();
    });
    return <div ref={box}><windowed.Feed onMeasure={windowed.sync}>{id => <p>{id}</p>}</windowed.Feed></div>;
  }, document.body);
  try {
    expect(document.querySelectorAll("[data-history-row]").length).toBeLessThanOrEqual(32);
    expect(document.querySelector('[data-history-row="row-5000"]')).toBeNull();
    const seen = vi.fn();
    show("row-5000", seen);
    await Promise.resolve();
    expect(seen).toHaveBeenCalledWith(expect.objectContaining({ textContent: "row-5000" }));
    sync();
    expect(document.querySelectorAll("[data-history-row]").length).toBeLessThanOrEqual(32);
  } finally { dispose(); }
});

it("places following rows before paint when an observed row exceeds its estimate", () => {
  let notify!: ResizeObserverCallback;
  vi.stubGlobal("ResizeObserver", class {
    constructor(callback: ResizeObserverCallback) { notify = callback; }
    observe() {}
    unobserve() {}
    disconnect() {}
  });
  const dispose = render(() => {
    let box!: HTMLDivElement;
    const windowed = createHistoryWindow(() => ["first", "second"], () => box);
    return <div ref={box}><windowed.Feed onMeasure={() => {}}>{id => <p>{id}</p>}</windowed.Feed></div>;
  }, document.body);
  try {
    const first = document.querySelector<HTMLElement>('[data-history-row="first"]')!;
    const second = document.querySelector<HTMLElement>('[data-history-row="second"]')!;
    expect(second.style.top).toBe("96px");
    notify([{ target: first, borderBoxSize: [{ blockSize: 240 }] } as unknown as ResizeObserverEntry], {} as ResizeObserver);
    expect(second.style.top).toBe("240px");
  } finally { dispose(); }
});

it("coalesces repeated resize batches into one follow synchronization", async () => {
  let notify!: ResizeObserverCallback;
  vi.stubGlobal("ResizeObserver", class {
    constructor(callback: ResizeObserverCallback) { notify = callback; }
    observe() {} unobserve() {} disconnect() {}
  });
  const sync = vi.fn();
  const dispose = render(() => {
    let box!: HTMLDivElement;
    const windowed = createHistoryWindow(() => ["first", "second"], () => box);
    return <div ref={box}><windowed.Feed onMeasure={sync}>{id => <p>{id}</p>}</windowed.Feed></div>;
  }, document.body);
  try {
    await Promise.resolve();
    const first = document.querySelector<HTMLElement>('[data-history-row="first"]')!;
    const event = (height: number) => [{ target: first, borderBoxSize: [{ blockSize: height }] } as unknown as ResizeObserverEntry];
    notify(event(240), {} as ResizeObserver);
    notify(event(260), {} as ResizeObserver);
    expect(sync).not.toHaveBeenCalled();
    await Promise.resolve();
    expect(sync).toHaveBeenCalledTimes(1);
    expect(document.querySelector<HTMLElement>('[data-history-row="second"]')!.style.top).toBe("260px");
  } finally { dispose(); }
});

it("measures newly mounted rows before a later observer delivery", async () => {
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  const bounds = vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
    return { height: this.dataset.historyRow === "first" ? 240 : 96, top: 0 } as DOMRect;
  });
  const dispose = render(() => {
    let box!: HTMLDivElement;
    const windowed = createHistoryWindow(() => ["first", "second"], () => box);
    return <div ref={box}><windowed.Feed onMeasure={() => {}}>{id => <p>{id}</p>}</windowed.Feed></div>;
  }, document.body);
  try {
    expect(document.querySelector<HTMLElement>('[data-history-row="second"]')!.style.top).toBe("96px");
    await Promise.resolve();
    expect(document.querySelector<HTMLElement>('[data-history-row="second"]')!.style.top).toBe("240px");
  } finally { dispose(); bounds.mockRestore(); }
});

it("keeps a bounded scroll bookmark with its row-relative offset", () => {
  const scope = {};
  for (let i = 0; i < 129; i++) saveHistoryPosition(scope, `test-${i}`, { id: `row-${i}`, offset: i + .5 });
  expect(historyPosition(scope, "test-0")).toBeUndefined();
  expect(historyPosition(scope, "test-128")).toEqual({ id: "row-128", offset: 128.5 });
  saveHistoryPosition(scope, "test-128");
  expect(historyPosition(scope, "test-128")).toBeUndefined();
});

it("measures the bookmarked neighborhood before restoring an offset beyond the row estimate", async () => {
  const ids = Array.from({ length: 1_000 }, (_, i) => `row-${i}`);
  let box!: HTMLDivElement, windowed!: ReturnType<typeof createHistoryWindow>;
  const dispose = render(() => {
    windowed = createHistoryWindow(() => ids, () => box);
    return <div ref={box}><windowed.Feed onMeasure={() => {}}>{id => <p>{id}</p>}</windowed.Feed></div>;
  }, document.body);
  const bounds = vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
    return { top: this === box.firstElementChild ? -box.scrollTop : 0,
      height: this.dataset.historyRow === "row-989" ? 160 : this.dataset.historyRow === "row-990" ? 286 : 96 } as DOMRect;
  });
  try {
    Object.defineProperty(box, "clientHeight", { value: 620 });
    windowed.sync();
    expect(windowed.row("row-990")).toBeUndefined();
    const place = vi.fn((top?: number) => { if (top !== undefined) box.scrollTop = top; });
    expect(windowed.restore({ id: "row-990", offset: 192 }, place)).toBe(true);
    expect(place).not.toHaveBeenCalled();
    await Promise.resolve();
    expect(place).toHaveBeenCalledExactlyOnceWith(990 * 96 + 64 + 192);
    expect(windowed.sync()).toEqual({ id: "row-990", offset: 192 });
    expect(document.querySelectorAll("[data-history-row]").length).toBeLessThan(32);

    place.mockClear();
    windowed.restore({ id: "row-2", offset: 50 }, place);
    windowed.cancelRestore();
    await Promise.resolve();
    expect(place).not.toHaveBeenCalled();
  } finally { bounds.mockRestore(); dispose(); }
});

it("keeps the mounted anchor on prepend and derives the bookmark from one viewport sample", () => {
  const ids = Array.from({ length: 1_000 }, (_, i) => `row-${i}`);
  let box!: HTMLDivElement, scrollTop = 500 * 96 + 12;
  let publish!: (ids: string[]) => void, windowed!: ReturnType<typeof createHistoryWindow>;
  const dispose = render(() => {
    const [rows, setRows] = createSignal(ids);
    publish = setRows;
    windowed = createHistoryWindow(rows, () => box);
    return <div ref={box}><windowed.Feed onMeasure={() => {}}>{id => <p>{id}</p>}</windowed.Feed></div>;
  }, document.body);
  try {
    Object.defineProperty(box, "clientHeight", { value: 620 });
    const list = box.firstElementChild!;
    const measure = vi.spyOn(list, "getBoundingClientRect").mockImplementation(() => ({ top: -scrollTop }) as DOMRect);
    expect(windowed.sync()).toEqual({ id: "row-500", offset: 12 });
    expect(measure).toHaveBeenCalledTimes(1);
    const anchor = windowed.row("row-500");
    const nearby = windowed.row("row-501");
    expect(anchor).toBeDefined();
    publish(["earlier", ...ids, "stream"]);
    expect(windowed.row("row-500")).toBe(anchor);
    expect(windowed.row("row-501")).toBe(nearby);
    expect(anchor!.style.top).toBe(`${501 * 96}px`);
    scrollTop += 96;
    expect(windowed.sync()).toEqual({ id: "row-500", offset: 12 });
    expect(measure).toHaveBeenCalledTimes(2);
    expect(windowed.row("row-500")).toBe(anchor);
    expect(windowed.row("row-501")).toBe(nearby);
  } finally { dispose(); }
});
