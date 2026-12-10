// @vitest-environment jsdom
import { afterEach, describe, expect, it } from "vitest";
import { loaderClockState, PULSE_MS, pulseDelay, turnLoader } from "../src/loader-clock";

const loader = (cls = "i i-loader spin ws-loader", parent: HTMLElement = document.body) => {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", cls);
  parent.append(svg);
  return svg;
};

describe("loader clock", () => {
  afterEach(() => { document.body.replaceChildren(); });

  it("puts every pulsing dot in the same phase and releases it with the dot", async () => {
    const a = loader(), b = loader();
    const stops = [turnLoader(a), turnLoader(b)];
    await Promise.resolve();
    expect(loaderClockState()).toEqual({ pulsing: 2 });
    expect(a.style.animationDelay).toMatch(/^-?\d+(\.\d+)?ms$/);
    expect(Math.abs(parseFloat(a.style.animationDelay) - parseFloat(b.style.animationDelay))).toBeLessThan(50);
    stops.forEach(stop => stop());
    expect(loaderClockState()).toEqual({ pulsing: 0 });
  });

  it("paces a wait for a reply faster and leaves an icon without the spin class still", async () => {
    const line = document.createElement("div");
    line.className = "ws-loading";
    document.body.append(line);
    const wait = loader("i i-loader spin ws-loader", line), still = loader("i i-loader ws-loader");
    const stops = [turnLoader(wait), turnLoader(still)];
    await Promise.resolve();
    expect(loaderClockState()).toEqual({ pulsing: 1 });
    expect(still.style.animationDelay).toBe("");
    expect(parseFloat(wait.style.animationDelay)).toBeGreaterThan(-2 * PULSE_MS.brisk - 1);
    stops.forEach(stop => stop());
  });

  it("starts a cycle partway through by the clock", () => {
    expect(pulseDelay("slow", 0)).toBe("0ms");
    expect(pulseDelay("slow", 1000)).toBe("-1000ms");
    expect(pulseDelay("brisk", 2 * PULSE_MS.brisk + 5)).toBe("-5ms");
  });
});
