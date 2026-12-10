// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { closeTopLayer, layerCount, pushLayer, resetLayers, useHistoryBack } from "../src/back-stack";

let stop: (() => void) | undefined;
afterEach(() => { stop?.(); stop = undefined; resetLayers(); vi.restoreAllMocks(); });

it("closes the newest open layer first and reports when none is left", () => {
  const closed: string[] = [];
  pushLayer(() => closed.push("menu"));
  pushLayer(() => closed.push("dialog"));
  expect(layerCount()).toBe(2);
  expect(closeTopLayer()).toBe(true);
  expect(closed).toEqual(["dialog"]);
  expect(closeTopLayer()).toBe(true);
  expect(closeTopLayer()).toBe(false);
  expect(closed).toEqual(["dialog", "menu"]);
});

it("forgets a layer that closed by another route", () => {
  const retire = pushLayer(() => { throw new Error("must not be closed again"); });
  retire();
  expect(layerCount()).toBe(0);
  expect(closeTopLayer()).toBe(false);
});

it("gives each open layer a history entry when a browser asks for it, and closes the layer on popstate", () => {
  stop = useHistoryBack(true);
  const push = vi.spyOn(history, "pushState");
  const go = vi.spyOn(history, "go").mockImplementation(() => undefined);
  const closed: string[] = [];
  pushLayer(() => closed.push("a"));
  const retireB = pushLayer(() => closed.push("b"));
  expect(push).toHaveBeenCalledTimes(2);
  // The browser's Back arrives as popstate: the newest layer closes and nothing walks history again.
  window.dispatchEvent(new PopStateEvent("popstate"));
  expect(closed).toEqual(["b"]);
  expect(go).not.toHaveBeenCalled();
  retireB();
  // Closing the last layer by hand removes its entry, and the popstate that causes is not a second Back.
  const retireA = pushLayer(() => closed.push("a2"));
  expect(push).toHaveBeenCalledTimes(3);
  retireA();
  expect(go).toHaveBeenCalledWith(-1);
  window.dispatchEvent(new PopStateEvent("popstate"));
  expect(closed).toEqual(["b"]);
});

it("adds no history entries in the phone app, where Tauri's back-button event owns Back", () => {
  stop = useHistoryBack(false);
  const push = vi.spyOn(history, "pushState");
  pushLayer(() => undefined);
  expect(push).not.toHaveBeenCalled();
});
