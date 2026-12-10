import { render } from "solid-js/web";
import { afterEach, expect, it, vi } from "vitest";
import { revealCutIn } from "../src/layout";

let dispose: (() => void) | undefined;
class IdleObserver { observe() {} disconnect() {} unobserve() {} }
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.restoreAllMocks(); vi.unstubAllGlobals(); });

/** jsdom has no layout: each box reports how wide its text is and how wide it is shown, and every read and write is logged. */
function setup(widths: [number, number][]) {
  vi.stubGlobal("ResizeObserver", IdleObserver);
  const log: string[] = [];
  const root = document.createElement("div");
  document.body.append(root);
  dispose = render(() => <div ref={revealCutIn}>{widths.map(() => <span class="trunc">text</span>)}</div>, root);
  const boxes = [...root.querySelectorAll<HTMLElement>(".trunc")];
  boxes.forEach((el, i) => {
    Object.defineProperty(el, "scrollWidth", { configurable: true, get: () => { log.push("read"); return widths[i][0]; } });
    Object.defineProperty(el, "clientWidth", { configurable: true, get: () => widths[i][1] });
    Object.defineProperty(el, "scrollHeight", { configurable: true, get: () => 10 });
    Object.defineProperty(el, "clientHeight", { configurable: true, get: () => 10 });
    for (const name of ["setAttribute", "removeAttribute"] as const) { const original = el[name].bind(el) as (...a: string[]) => void; el[name] = ((...a: string[]) => { log.push("write"); original(...a); }) as never; }
  });
  return { boxes, log, root };
}

it("reads every box's size before it writes any attribute, so a list of boxes is laid out once", async () => {
  const { boxes, log } = setup([[300, 100], [50, 100], [300, 100], [300, 100], [50, 100]]);
  // The text of the box changes: the marking runs again, on the next frame.
  boxes[0].append("more");
  await new Promise(resolve => requestAnimationFrame(() => resolve(null)));
  await new Promise(resolve => setTimeout(resolve, 20));
  const lastRead = log.lastIndexOf("read");
  expect(lastRead).toBeGreaterThanOrEqual(4);
  expect(log.slice(0, lastRead + 1)).not.toContain("write");
  expect([...boxes.map(b => b.getAttribute("role"))]).toEqual(["button", null, "button", "button", null]);
});

it("writes nothing when the boxes are marked already", async () => {
  const { boxes, log } = setup([[300, 100], [50, 100]]);
  boxes[1].append("x");
  await new Promise(resolve => requestAnimationFrame(() => resolve(null)));
  await new Promise(resolve => setTimeout(resolve, 20));
  log.length = 0;
  boxes[1].append("y");
  await new Promise(resolve => requestAnimationFrame(() => resolve(null)));
  await new Promise(resolve => setTimeout(resolve, 20));
  expect(log.filter(entry => entry === "write")).toEqual([]);
});
