import { expect, it } from "vitest";
import { DISMISS_FRACTION, FLICK_VELOCITY, VelocityTracker, dragPosition, resist, scrimProgress, settle, snapOffsets, transformDuration } from "../src/sheet-motion";

it("gives a short sheet one stop and a tall sheet an open and a half stop", () => {
  expect(snapOffsets(300, true)).toEqual([0]);
  expect(snapOffsets(600, false)).toEqual([0]);
  const [open, half] = snapOffsets(600, true);
  expect(open).toBe(0);
  expect(600 - half).toBe(330);
  // The visible part of the half stop never takes the whole sheet: 80 px always stay hidden.
  expect(snapOffsets(365, true)[1]).toBe(85);
});

it("resists a drag above the open place and follows below it one to one", () => {
  expect(resist(-40)).toBeCloseTo(-20);
  // A rubber band: always pulling less, never past 220 px however far the finger goes.
  expect(resist(-400)).toBeCloseTo(-110);
  expect(resist(-4000)).toBeGreaterThan(-220);
  expect(resist(-200)).toBeLessThan(resist(-100));
  expect(dragPosition(0, 50)).toBe(50);
  expect(dragPosition(200, -240)).toBeCloseTo(-20);
  expect(dragPosition(200, -80)).toBe(120);
});

it("fades the scrim with the drag and clamps it", () => {
  expect(scrimProgress(0, 400)).toBe(0);
  expect(scrimProgress(100, 400)).toBe(.25);
  expect(scrimProgress(900, 400)).toBe(1);
  expect(scrimProgress(-30, 400)).toBe(0);
  expect(scrimProgress(10, 0)).toBe(0);
});

it("measures speed over the last 100 ms and ignores older samples", () => {
  const v = new VelocityTracker();
  expect(v.velocity()).toBe(0);
  v.push(0, 0);
  v.push(50, 5);
  v.push(1000, 100);
  v.push(1050, 140);
  v.push(1100, 190);
  expect(v.velocity()).toBeCloseTo(.9, 5);
  v.reset();
  v.push(0, 0);
  expect(v.velocity()).toBe(0);
});

it("dismisses a short sheet by distance or by a flick, and returns it otherwise", () => {
  const height = 400;
  expect(settle(DISMISS_FRACTION * height + 20, 0, height, [0]).kind).toBe("dismiss");
  expect(settle(40, 0, height, [0])).toEqual({ kind: "snap", offset: 0 });
  expect(settle(20, FLICK_VELOCITY, height, [0]).kind).toBe("dismiss");
  // A slow drag that is still short of the threshold, with a little speed behind it, comes back.
  expect(settle(60, .2, height, [0])).toEqual({ kind: "snap", offset: 0 });
});

it("moves a tall sheet between its stops and dismisses only from the lowest", () => {
  const height = 600, snaps = snapOffsets(height, true), half = snaps[1];
  // Dragged down a little from open: back to open; down past the middle: half; down far from half: gone.
  expect(settle(60, 0, height, snaps)).toEqual({ kind: "snap", offset: 0 });
  expect(settle(half - 40, 0, height, snaps)).toEqual({ kind: "snap", offset: half });
  expect(settle(half + 200, 0, height, snaps).kind).toBe("dismiss");
  // A flick down from open stops at half, never throwing the sheet away in one gesture.
  expect(settle(30, FLICK_VELOCITY + .2, height, snaps)).toEqual({ kind: "snap", offset: half });
  // A flick down from half dismisses.
  expect(settle(half + 5, FLICK_VELOCITY, height, snaps).kind).toBe("dismiss");
  // A flick up from half opens fully, however little distance it covered.
  expect(settle(half - 15, -.5, height, snaps)).toEqual({ kind: "snap", offset: 0 });
});

it("reads the transform duration out of computed transition lists", () => {
  expect(transformDuration("transform", "0.28s")).toBe(280);
  expect(transformDuration("transform, overlay, display", "0.2s, 0.2s, 0.2s")).toBe(200);
  expect(transformDuration("opacity, transform", "120ms, 0.28s")).toBe(280);
  expect(transformDuration("opacity", "0.2s")).toBe(0);
  expect(transformDuration("all", "150ms")).toBe(150);
  expect(transformDuration("", "")).toBe(0);
  expect(transformDuration("transform", "0s")).toBe(0);
});
