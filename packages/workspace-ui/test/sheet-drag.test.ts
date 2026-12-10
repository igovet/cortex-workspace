// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { closeTopLayer, layerCount, resetLayers } from "../src/back-stack";
import { bindSheetGesture } from "../src/sheet-gesture";

let clock = 0;

function sheetOf(height: number, options: { snaps?: boolean } = {}) {
  document.documentElement.dataset.shell = "phone";
  const sheet = document.createElement("section");
  sheet.className = "ph-sheet";
  if (options.snaps) sheet.dataset.sheetSnaps = "";
  const scrim = document.createElement("button");
  scrim.className = "ws-scrim";
  const body = document.createElement("div");
  sheet.append(body);
  document.body.append(scrim, sheet);
  sheet.getBoundingClientRect = () => ({ x: 0, y: 0, left: 0, top: 0, right: 360, bottom: height, width: 360, height, toJSON: () => ({}) });
  return { sheet, scrim, body };
}

function finger(target: Element, type: string, y: number, at: number) {
  clock = at;
  const point = { identifier: 1, clientX: 24, clientY: y };
  const event = Object.assign(new Event(type, { bubbles: true, cancelable: true }), {
    touches: type === "touchend" ? [] : [point], changedTouches: [point],
  });
  target.dispatchEvent(event);
  return event;
}

beforeEach(() => { clock = 0; vi.spyOn(performance, "now").mockImplementation(() => clock); });
afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
  resetLayers();
  delete document.documentElement.dataset.shell;
  document.body.replaceChildren();
});

it("follows the finger with --sheet-dy and fades the scrim with the drag", () => {
  const { sheet, scrim, body } = sheetOf(400);
  const dispose = bindSheetGesture(sheet, () => undefined);
  finger(body, "touchstart", 100, 0);
  finger(body, "touchmove", 108, 8);
  expect(sheet.dataset.sheetDragging).toBeUndefined();
  finger(body, "touchmove", 220, 32);
  // The sheet starts from the 12 px of slop, so it never jumps under the finger.
  expect(sheet.style.getPropertyValue("--sheet-dy")).toBe("108px");
  expect(sheet.dataset.sheetDragging).toBe("");
  expect(Number(sheet.style.getPropertyValue("--sheet-progress"))).toBeCloseTo(.27, 2);
  expect(scrim.style.getPropertyValue("--sheet-progress")).toBe(sheet.style.getPropertyValue("--sheet-progress"));
  dispose();
});

it("returns a short, slow drag to rest and dismisses a quick flick", () => {
  const { sheet, body } = sheetOf(400);
  let closes = 0;
  const dispose = bindSheetGesture(sheet, () => { closes++; });
  finger(body, "touchstart", 100, 0);
  finger(body, "touchmove", 160, 100);
  finger(body, "touchmove", 164, 600);
  finger(body, "touchend", 164, 1200);
  expect(closes).toBe(0);
  expect(sheet.dataset.sheetDragging).toBeUndefined();
  expect(sheet.style.getPropertyValue("--sheet-dy")).toBe("0px");
  expect(sheet.style.getPropertyValue("--sheet-progress")).toBe("0");
  // A quick flick, short of the distance threshold, still goes.
  finger(body, "touchstart", 100, 2000);
  finger(body, "touchmove", 130, 2016);
  finger(body, "touchmove", 175, 2032);
  finger(body, "touchend", 175, 2048);
  expect(closes).toBe(1);
  dispose();
});

it("slides out before it dismisses when the sheet has a transition, and slides back if the dismissal leaves it open", () => {
  vi.useFakeTimers();
  const { sheet, body } = sheetOf(400);
  const real = window.getComputedStyle.bind(window);
  vi.spyOn(window, "getComputedStyle").mockImplementation((el: Element, pseudo?: string | null) => {
    const css = real(el, pseudo);
    return el === sheet ? new Proxy(css, { get: (t, k) => k === "transitionProperty" ? "transform" : k === "transitionDuration" ? "0.2s" : Reflect.get(t, k) }) : css;
  });
  let closes = 0;
  const dispose = bindSheetGesture(sheet, () => { closes++; });
  finger(body, "touchstart", 100, 0);
  finger(body, "touchmove", 140, 10);
  finger(body, "touchmove", 330, 20);
  finger(body, "touchend", 330, 30);
  // Mid-leave: the sheet is drawn past its own height and the owner has not been told yet.
  expect(closes).toBe(0);
  expect(sheet.dataset.sheetLeaving).toBe("");
  expect(sheet.style.getPropertyValue("--sheet-dy")).toBe("408px");
  expect(sheet.style.getPropertyValue("--sheet-progress")).toBe("1");
  vi.advanceTimersByTime(300);
  expect(closes).toBe(1);
  // The sheet stayed mounted and open (as a dirty form that asks first would): it slides back instead of vanishing.
  vi.advanceTimersByTime(50);
  expect(sheet.dataset.sheetLeaving).toBeUndefined();
  expect(sheet.style.getPropertyValue("--sheet-dy")).toBe("0px");
  dispose();
});

it("rests a tall sheet at its half stop, grows it again with an upward drag", () => {
  const { sheet, body } = sheetOf(600, { snaps: true });
  let closes = 0;
  const dispose = bindSheetGesture(sheet, () => { closes++; });
  const half = 600 - 330;
  finger(body, "touchstart", 100, 0);
  finger(body, "touchmove", 150, 400);
  finger(body, "touchmove", 100 + half + 12, 800);
  finger(body, "touchend", 100 + half + 12, 1200);
  expect(closes).toBe(0);
  expect(sheet.style.getPropertyValue("--sheet-rest")).toBe(`${half}px`);
  expect(sheet.dataset.sheetSnap).toBe("half");
  // Up from the half stop: the sheet grows before anything scrolls.
  finger(body, "touchstart", 400, 2000);
  finger(body, "touchmove", 370, 2100);
  finger(body, "touchmove", 100, 2200);
  finger(body, "touchend", 100, 2600);
  expect(sheet.style.getPropertyValue("--sheet-rest")).toBe("0px");
  expect(sheet.dataset.sheetSnap).toBeUndefined();
  dispose();
});

it("treats a flick down from the half stop as a dismissal", () => {
  const { sheet, body } = sheetOf(600, { snaps: true });
  let closes = 0;
  const dispose = bindSheetGesture(sheet, () => { closes++; });
  sheet.style.setProperty("--sheet-rest", "270px");
  finger(body, "touchstart", 300, 0);
  finger(body, "touchmove", 330, 10);
  finger(body, "touchmove", 400, 30);
  finger(body, "touchend", 400, 50);
  expect(closes).toBe(1);
  dispose();
});

it("registers a mounted sheet as a Back layer and retires it on cleanup", () => {
  const { sheet } = sheetOf(300);
  let closes = 0;
  const dispose = bindSheetGesture(sheet, () => { closes++; });
  expect(layerCount()).toBe(1);
  expect(closeTopLayer()).toBe(true);
  expect(closes).toBe(1);
  dispose();
  expect(layerCount()).toBe(0);
});

it("traps Tab inside the modal machines sheet, closes on Escape and gives focus back", async () => {
  const opener = document.createElement("button");
  document.body.append(opener);
  opener.focus();
  const { sheet } = sheetOf(300);
  const a = document.createElement("button"), b = document.createElement("button");
  sheet.append(a, b);
  let closes = 0;
  const dispose = bindSheetGesture(sheet, () => { closes++; });
  await Promise.resolve();
  expect(document.activeElement).toBe(sheet);
  b.focus();
  sheet.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true }));
  expect(document.activeElement).toBe(a);
  sheet.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", shiftKey: true, bubbles: true, cancelable: true }));
  expect(document.activeElement).toBe(b);
  sheet.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
  expect(closes).toBe(1);
  dispose();
  expect(document.activeElement).toBe(opener);
});
