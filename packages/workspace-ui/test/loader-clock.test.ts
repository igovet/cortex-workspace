// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { LOADER_STEP_MS, loaderClockState, turnLoader } from "../src/loader-clock";

const loader = (cls = "i i-loader spin ws-loader", parent: HTMLElement = document.body) => {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", cls);
  svg.append(document.createElementNS("http://www.w3.org/2000/svg", "circle"));
  parent.append(svg);
  return svg;
};
const offset = (svg: SVGElement) => (svg.firstElementChild as SVGElement).style.strokeDashoffset;

describe("loader clock", () => {
  afterEach(() => { vi.useRealTimers(); document.body.replaceChildren(); document.documentElement.removeAttribute("data-hidden"); });

  it("steps a working loader a few times a second and stops with it", async () => {
    vi.useFakeTimers();
    const svg = loader();
    const stop = turnLoader(svg);
    await Promise.resolve();
    expect(loaderClockState()).toEqual({ turning: 1, timers: 1 });
    await vi.advanceTimersByTimeAsync(LOADER_STEP_MS.slow * 3);
    expect(offset(svg)).toBe("-6");
    // Two and a half positions a second, not a frame per display refresh.
    expect(vi.getTimerCount()).toBe(1);
    stop();
    expect(loaderClockState()).toEqual({ turning: 0, timers: 0 });
    expect(vi.getTimerCount()).toBe(0);
  });

  it("turns a wait for a reply briskly and leaves an icon without the spin class still", async () => {
    vi.useFakeTimers();
    const line = document.createElement("div");
    line.className = "ws-loading";
    document.body.append(line);
    const wait = loader("i i-loader spin ws-loader", line), still = loader("i i-loader ws-loader");
    const stops = [turnLoader(wait), turnLoader(still)];
    await Promise.resolve();
    expect(loaderClockState()).toEqual({ turning: 1, timers: 1 });
    await vi.advanceTimersByTimeAsync(LOADER_STEP_MS.brisk * 2);
    expect(offset(wait)).toBe("-2");
    expect(offset(still)).toBe("");
    stops.forEach(stop => stop());
  });

  it("runs nothing while the window is hidden", async () => {
    vi.useFakeTimers();
    const svg = loader();
    const stop = turnLoader(svg);
    await Promise.resolve();
    document.documentElement.setAttribute("data-hidden", "");
    await vi.advanceTimersByTimeAsync(0);
    expect(loaderClockState().timers).toBe(0);
    const before = offset(svg);
    await vi.advanceTimersByTimeAsync(5000);
    expect(offset(svg)).toBe(before);
    stop();
  });
});
