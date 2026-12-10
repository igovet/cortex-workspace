import { createRoot } from "solid-js";
import { render } from "solid-js/web";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { createFollow } from "../src/kit";
import { Pill } from "../src/worker";
import { flush } from "./support";

// Work details worker pane: the dock around the worker's activity never scrolls over blank space, and Latest shows only while
// newer content lies below the reader. jsdom has no layout: the feed box gets the heights each test sets.
let dispose: (() => void) | undefined;
const observers: { cb: ResizeObserverCallback; targets: Element[] }[] = [];
beforeEach(() => {
  observers.length = 0;
  vi.stubGlobal("ResizeObserver", class { targets: Element[] = []; constructor(cb: ResizeObserverCallback) { observers.push({ cb, targets: this.targets }); } observe(el: Element) { this.targets.push(el); } unobserve() {} disconnect() {} });
});
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.restoreAllMocks(); vi.unstubAllGlobals(); });
const resize = (box: Element) => { for (const o of observers) if (o.targets.includes(box) || o.targets.includes(box.firstElementChild!)) o.cb([], {} as ResizeObserver); };

/** A feed box `client` px tall whose content is `g.height` tall, with one row holding a disclosure, and the Latest control. */
function feed(height: number, client = 400) {
  const box = document.createElement("div"), inner = document.createElement("div"), row = document.createElement("div");
  inner.append(row); box.append(inner); document.body.append(box);
  const g = { height, top: 0, client };
  Object.defineProperties(box, {
    clientHeight: { configurable: true, get: () => g.client }, clientWidth: { configurable: true, get: () => 385 },
    scrollHeight: { configurable: true, get: () => Math.max(g.height, g.client) },
    scrollTop: { configurable: true, get: () => g.top, set: (v: number) => { g.top = Math.max(0, Math.min(v, Math.max(0, g.height - g.client))); } },
  });
  box.getBoundingClientRect = () => ({ top: 0, bottom: g.client, left: 0, right: 400, width: 400, height: g.client, x: 0, y: 0 }) as DOMRect;
  // The row lies at a fixed place in the content: it moves on screen as the feed scrolls.
  row.getBoundingClientRect = () => ({ top: 1510 - g.top, bottom: 1610 - g.top, left: 0, right: 385, width: 385, height: 100, x: 0, y: 1510 - g.top }) as DOMRect;
  const step = document.createElement("button"); step.setAttribute("aria-expanded", "false"); row.append(step);
  const controls = document.createElement("div"); document.body.append(controls);
  const follow = createRoot(d => { dispose = d; return createFollow(() => box, () => 1); });
  const unmount = render(() => <Pill follow={follow} />, controls);
  const latest = () => controls.querySelector(".new-pill")?.textContent ?? null;
  return { box, g, step, follow, latest, unmount };
}

it("hides Latest when a step closed at the tail leaves the reader standing at the very end", async () => {
  const { box, g, step, follow, latest, unmount } = feed(2000);
  try {
    await flush();
    expect(g.top).toBe(1600); expect(latest()).toBeNull();
    // Opening the last step grows the content below the reader: newer content is below, so Latest shows.
    step.addEventListener("click", () => {
      g.height = step.getAttribute("aria-expanded") === "true" ? 2600 : 2000;
      g.top = Math.min(g.top, Math.max(0, g.height - g.client));
      resize(box);
    });
    step.setAttribute("aria-expanded", "true"); step.click(); await flush();
    expect(follow.following()).toBe(false); expect(latest()).toBe("Latest"); expect(g.top).toBe(1600);
    // The reader reads to the end of it by scrolling: Latest goes.
    g.top = 2200; follow.onScroll(); await flush();
    expect(latest()).toBeNull();
    // Closing it at the end shrinks the content: the engine clamps the position to the end with no scroll of the reader's.
    step.setAttribute("aria-expanded", "false"); step.click(); await flush();
    expect(g.top).toBe(1600);
    expect(follow.following()).toBe(true); expect(latest()).toBeNull();
    // Following again: what streams in next stays pinned at the end.
    g.height = 2300; resize(box); expect(g.top).toBe(1900); expect(latest()).toBeNull();
  } finally { unmount(); }
});

it("hides Latest when the feed comes to fit its box, and shows it again only when content is below the reader", async () => {
  const { box, g, follow, latest, unmount } = feed(900);
  try {
    await flush();
    // The reader scrolls up: Latest shows.
    box.dispatchEvent(new WheelEvent("wheel", { deltaY: -100, bubbles: true })); g.top = 200; follow.onScroll(); await flush();
    expect(latest()).toBe("Latest");
    // The pane grows taller than everything in it (a resized window, a smaller composer): nothing is left to scroll to.
    g.client = 1000; g.top = 0; resize(box); await flush();
    expect(follow.following()).toBe(true); expect(latest()).toBeNull();
    // Shorter again with the end pinned: still no Latest, the end stays in view.
    g.client = 400; resize(box); await flush();
    expect(g.top).toBe(500); expect(latest()).toBeNull();
    // Away from the end, Latest comes back; pressing it brings the end and it goes.
    box.dispatchEvent(new WheelEvent("wheel", { deltaY: -100, bubbles: true })); g.top = 100; follow.onScroll(); await flush();
    expect(latest()).toBe("Latest");
    (document.querySelector(".new-pill") as HTMLButtonElement).click(); await flush();
    expect(g.top).toBe(500); expect(latest()).toBeNull();
    // Repeated: up, down to the very end by hand, up again.
    for (let i = 0; i < 3; i++) {
      box.dispatchEvent(new WheelEvent("wheel", { deltaY: -100, bubbles: true })); g.top = 300; follow.onScroll(); await flush();
      expect(latest()).toBe("Latest");
      g.top = 500; follow.onScroll(); await flush();
      expect(latest()).toBeNull();
    }
  } finally { unmount(); }
});

it("keeps a reader's place and Latest while content only grows below or the feed is hidden", async () => {
  const { box, g, follow, latest, unmount } = feed(2000);
  try {
    await flush();
    box.dispatchEvent(new WheelEvent("wheel", { deltaY: -100, bubbles: true })); g.top = 1000; follow.onScroll(); await flush();
    g.height = 2400; resize(box); await flush();
    expect(g.top).toBe(1000); expect(follow.following()).toBe(false); expect(latest()).toBe("Latest");
    // A parked pane has no height: that is not the end, and the reader's place is kept for when it shows again.
    g.client = 0; resize(box); await flush();
    expect(follow.following()).toBe(false);
  } finally { unmount(); }
});

it("lets only the worker's own activity scroll in a Work details worker pane, except in a short stacked panel", () => {
  const css = readFileSync(join(__dirname, "..", "src", "work-dock.css"), "utf8");
  expect(css).toMatch(/\n\.work-dock-content:has\(> \.dock-worker-pages > \.livepane\) \{ overflow: hidden; overflow: clip; \}/);
  expect(css).toMatch(/\n\.dock-worker-pages > \.livepane \{ flex: 1 1 0; min-height: 0; \}/);
  const stacked = css.slice(css.indexOf("@container task-conversation (max-width: 619px) {\n  .work-dock:has(.dock-worker-detail"));
  expect(stacked.slice(0, stacked.indexOf("\n}\n"))).toContain(".work-dock-content:has(> .dock-worker-pages > .livepane) { overflow: auto; }");
});
