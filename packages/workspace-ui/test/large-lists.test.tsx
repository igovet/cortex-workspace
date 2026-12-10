import { render } from "solid-js/web";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { DiffHunk } from "@cortex/workspace-domain";
import { cutHunks, DIFF_LINE_LIMIT } from "../src/diff";
import { treeRows } from "../src/review-model";
import { Lazy, Windowed, windowRange, WINDOW_FALLBACK_VIEWPORT } from "../src/windowed";

/**
 * The Changes and Files lists of a large checkout (thousands of files, hundreds of changes, one huge diff) must cost what
 * a screenful costs: only the rows near the view are in the page, and a diff is built when it is read.
 */
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.unstubAllGlobals(); });

const paths = Array.from({ length: 20000 }, (_, i) => `src/m${i % 20}/p${Math.floor(i / 20) % 200}/f${i}.ts`);

describe("windowRange", () => {
  it("covers the view plus a margin and nothing more", () => {
    expect(windowRange(20000, 30, 0, 600, 0, 5)).toEqual({ start: 0, end: 25 });
    const mid = windowRange(20000, 30, 300000, 600, 0, 5);
    expect(mid.start).toBe(9995);
    expect(mid.end).toBe(10025);
  });
  it("accounts for the list starting below the scroller's top and clamps to the total", () => {
    expect(windowRange(100, 30, 3000, 600, 2000, 0)).toEqual({ start: 33, end: 54 });
    expect(windowRange(10, 30, 99999, 600)).toEqual({ start: 10, end: 10 });
    expect(windowRange(0, 30, 0, 600)).toEqual({ start: 0, end: 0 });
  });
  it("assumes a tall pane when the scroller has no layout yet", () => {
    const { start, end } = windowRange(100000, 30, 0, 0, 0, 0);
    expect(start).toBe(0);
    expect(end).toBe(Math.ceil(WINDOW_FALLBACK_VIEWPORT / 30));
  });
});

/** A test DOM has no layout: the list's box moves up as its scroller scrolls, as it does in a page. */
function layOut(host: HTMLElement) {
  const box = host.querySelector(".vwin") as HTMLElement;
  box.getBoundingClientRect = () => ({ top: -host.scrollTop, bottom: 0, left: 0, right: 0, width: 0, height: 0, x: 0, y: 0, toJSON() {} });
}
function scroller(viewport: number) {
  const el = document.createElement("div");
  el.style.overflowY = "scroll";
  Object.defineProperty(el, "clientHeight", { configurable: true, get: () => viewport });
  document.body.append(el);
  return el;
}

describe("Windowed", () => {
  it("keeps a 20,000-row list to a screenful of nodes, and follows the scroll", async () => {
    const host = scroller(600);
    const started = performance.now();
    dispose = render(() => <Windowed each={paths} by={p => p} height={30}>{p => <button class="tn" data-p={p()}>{p()}</button>}</Windowed>, host);
    layOut(host);
    await new Promise(r => setTimeout(r, 20));
    const first = host.querySelectorAll(".tn");
    expect(first.length).toBeGreaterThan(15);
    expect(first.length).toBeLessThan(60);
    expect(first[0].getAttribute("data-p")).toBe(paths[0]);
    expect((host.querySelector(".vwin") as HTMLElement).style.height).toBe(`${20000 * 30}px`);
    host.scrollTop = 30 * 10000;
    host.dispatchEvent(new Event("scroll"));
    await new Promise(r => setTimeout(r, 60));
    const moved = [...host.querySelectorAll(".tn")].map(e => e.getAttribute("data-p"));
    expect(moved.length).toBeLessThan(60);
    expect(moved).toContain(paths[10000]);
    expect(moved).not.toContain(paths[0]);
    // Bounded cost: two windows of a 20,000-row list, generous for a slow runner.
    expect(performance.now() - started).toBeLessThan(2000);
  });
  it("keeps the node of a row that stays in the window", async () => {
    const host = scroller(600);
    dispose = render(() => <Windowed each={paths} by={p => p} height={30}>{p => <button class="tn">{p()}</button>}</Windowed>, host);
    layOut(host);
    await new Promise(r => setTimeout(r, 20));
    const row = host.querySelectorAll(".tn")[5];
    host.scrollTop = 60;
    host.dispatchEvent(new Event("scroll"));
    await new Promise(r => setTimeout(r, 60));
    expect([...host.querySelectorAll(".tn")]).toContain(row);
  });
});

describe("Lazy", () => {
  it("builds its content only once it is near the view, and keeps it", () => {
    let notify: ((entries: { isIntersecting: boolean }[]) => void) | undefined;
    vi.stubGlobal("IntersectionObserver", class { constructor(cb: typeof notify) { notify = cb; } observe() {} disconnect() {} });
    const built = vi.fn();
    const host = scroller(600);
    dispose = render(() => <Lazy estimate={500}>{(() => { built(); return <p class="diff-body">diff</p>; })()}</Lazy>, host);
    expect(host.querySelector(".diff-body")).toBeNull();
    expect((host.querySelector(".vwin-lazy") as HTMLElement).style.height).toBe("500px");
    notify!([{ isIntersecting: true }]);
    expect(host.querySelector(".diff-body")).not.toBeNull();
    notify!([{ isIntersecting: false }]);
    expect(host.querySelector(".diff-body")).not.toBeNull();
  });
});

describe("cutHunks", () => {
  const hunk = (n: number): DiffHunk => ({ header: "@@", lines: Array.from({ length: n }, (_, i) => ({ kind: "add" as const, text: `l${i}`, new: i + 1 })) } as DiffHunk);
  it("keeps a diff within the limit whole", () => {
    const hunks = [hunk(100), hunk(100)];
    expect(cutHunks(hunks, DIFF_LINE_LIMIT)).toEqual({ hunks, hidden: 0 });
  });
  it("cuts a huge diff at the limit and says how many lines wait", () => {
    const cut = cutHunks([hunk(1000), hunk(1000), hunk(5000)], DIFF_LINE_LIMIT);
    expect(cut.hunks.map(h => h.lines.length)).toEqual([1000, 500]);
    expect(cut.hidden).toBe(7000 - DIFF_LINE_LIMIT);
  });
});

describe("large tree", () => {
  it("computes the rows of 20,000 files quickly", () => {
    const started = performance.now();
    const rows = treeRows(paths.slice().sort(), new Set());
    expect(rows.length).toBeGreaterThan(20000);
    expect(performance.now() - started).toBeLessThan(2000);
  });
});
