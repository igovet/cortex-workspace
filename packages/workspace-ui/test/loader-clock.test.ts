// @vitest-environment jsdom
import { afterEach, describe, expect, it } from "vitest";
import { loaderClockState, PULSE_MS, pulseDelay, STILL_ATTRIBUTE, turnLoader } from "../src/loader-clock";

const loader = (cls = "i i-loader spin ws-loader", parent: HTMLElement = document.body) => {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", cls);
  parent.append(svg);
  return svg;
};

describe("loader clock", () => {
  afterEach(() => { document.body.replaceChildren(); });

  it("puts the pulsing dot in the shared phase and releases every dot with it", async () => {
    const a = loader(), b = loader();
    const stops = [turnLoader(a), turnLoader(b)];
    await Promise.resolve();
    expect(loaderClockState()).toEqual({ pulsing: 2, moving: 1 });
    expect(a.style.animationDelay).toMatch(/^-?\d+(\.\d+)?ms$/);
    expect(parseFloat(a.style.animationDelay)).toBeGreaterThan(-2 * PULSE_MS.slow - 1);
    expect(b.hasAttribute(STILL_ATTRIBUTE)).toBe(true);
    stops.forEach(stop => stop());
    expect(loaderClockState()).toEqual({ pulsing: 0, moving: 0 });
  });

  it("paces a wait for a reply faster and leaves an icon without the spin class still", async () => {
    const line = document.createElement("div");
    line.className = "ws-loading";
    document.body.append(line);
    const wait = loader("i i-loader spin ws-loader", line), still = loader("i i-loader ws-loader");
    const stops = [turnLoader(wait), turnLoader(still)];
    await Promise.resolve();
    expect(loaderClockState()).toEqual({ pulsing: 1, moving: 1 });
    expect(still.style.animationDelay).toBe("");
    expect(parseFloat(wait.style.animationDelay)).toBeGreaterThan(-2 * PULSE_MS.brisk - 1);
    stops.forEach(stop => stop());
  });

  it("lets one dot per view pulse, prefers the working status dot, and hands over when the pulsing one leaves", async () => {
    const pane = document.createElement("div");
    pane.className = "ws-pane";
    document.body.append(pane);
    const first = loader("i i-loader spin ws-loader", pane), second = loader("i i-loader spin ws-loader", pane);
    const outside = loader();
    const stops = [turnLoader(first), turnLoader(second), turnLoader(outside)];
    await Promise.resolve();
    // The first dot of the pane pulses, the second holds still; the page outside the pane is its own view.
    expect(loaderClockState()).toEqual({ pulsing: 3, moving: 2 });
    expect(first.hasAttribute(STILL_ATTRIBUTE)).toBe(false);
    expect(second.hasAttribute(STILL_ATTRIBUTE)).toBe(true);
    expect(outside.hasAttribute(STILL_ATTRIBUTE)).toBe(false);

    const dot = document.createElement("span");
    dot.className = "mc-status-dot";
    pane.append(dot);
    const leaveDot = turnLoader(dot, true);
    await Promise.resolve();
    expect(dot.hasAttribute(STILL_ATTRIBUTE)).toBe(false);
    expect(first.hasAttribute(STILL_ATTRIBUTE)).toBe(true);

    leaveDot();
    expect(dot.hasAttribute(STILL_ATTRIBUTE)).toBe(false);
    expect(first.hasAttribute(STILL_ATTRIBUTE)).toBe(false);
    stops[0]();
    expect(second.hasAttribute(STILL_ATTRIBUTE)).toBe(false);
    expect(second.style.animationDelay).toMatch(/^-?\d+(\.\d+)?ms$/);
    stops.slice(1).forEach(stop => stop());
    expect(loaderClockState()).toEqual({ pulsing: 0, moving: 0 });
  });

  it("does not join a dot that left before it was placed", async () => {
    const early = loader();
    turnLoader(early)();
    await Promise.resolve();
    expect(loaderClockState()).toEqual({ pulsing: 0, moving: 0 });
  });

  it("keeps every endless pulse at least 1.2 seconds long", () => {
    expect(Math.min(PULSE_MS.slow, PULSE_MS.brisk)).toBeGreaterThanOrEqual(1200);
  });

  it("starts a cycle partway through by the clock", () => {
    expect(pulseDelay("slow", 0)).toBe("0ms");
    expect(pulseDelay("slow", 1000)).toBe("-1000ms");
    expect(pulseDelay("brisk", 2 * PULSE_MS.brisk + 5)).toBe("-5ms");
  });
});
