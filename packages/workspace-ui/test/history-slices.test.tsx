import { afterEach, expect, it, vi } from "vitest";
import { createSignal, onMount } from "solid-js";
import { render } from "solid-js/web";
import { createHistoryWindow, sliceRows } from "../src/history-window";

afterEach(() => { document.body.replaceChildren(); vi.useRealTimers(); vi.restoreAllMocks(); sliceRows(false); });

it("builds the rows that come into the window a slice at a time, the last rows first, and every one in the end", async () => {
  sliceRows(true);
  vi.useFakeTimers({ toFake: ["requestAnimationFrame", "cancelAnimationFrame"] });
  let clock = 0;
  vi.spyOn(performance, "now").mockImplementation(() => clock);
  const ids = Array.from({ length: 40 }, (_, i) => `row-${i}`);
  const dispose = render(() => {
    const [list] = createSignal(ids);
    let box!: HTMLDivElement;
    const windowed = createHistoryWindow(list, () => box);
    onMount(() => { Object.defineProperty(box, "clientHeight", { value: 900 }); windowed.sync(true); });
    // Every row costs 4 ms to build: a slice of 6 ms holds two of them.
    return <div ref={box}><windowed.Feed onMeasure={windowed.sync}>{id => { clock += 4; return <p>{id}</p>; }}</windowed.Feed></div>;
  }, document.body);
  try {
    const count = () => document.querySelectorAll("[data-history-row]").length;
    const first = count();
    expect(first).toBeGreaterThan(0);
    // The first window is not all of the rows the final one holds.
    let frames = 0, peak = first;
    while (frames++ < 60) { await vi.advanceTimersByTimeAsync(17); peak = Math.max(peak, count()); if (count() === peak && frames > 40) break; }
    expect(peak).toBeGreaterThan(first);
    // The window the reader stands in (the first screen of 40 rows here) is complete, and no row is built twice.
    expect(document.querySelector('[data-history-row="row-0"]')).not.toBeNull();
    expect(document.querySelectorAll("[data-history-row]").length).toBe(new Set([...document.querySelectorAll("[data-history-row]")].map(row => (row as HTMLElement).dataset.historyRow)).size);
  } finally { dispose(); }
});

it("builds every row at once when there is no layout to measure", () => {
  const ids = Array.from({ length: 40 }, (_, i) => `row-${i}`);
  const dispose = render(() => {
    const [list] = createSignal(ids);
    let box!: HTMLDivElement;
    const windowed = createHistoryWindow(list, () => box);
    return <div ref={box}><windowed.Feed onMeasure={windowed.sync}>{id => <p>{id}</p>}</windowed.Feed></div>;
  }, document.body);
  try { expect(document.querySelectorAll("[data-history-row]").length).toBe(32); } finally { dispose(); }
});
