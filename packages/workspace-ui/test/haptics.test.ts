// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { HAPTIC_PATTERNS, haptic, hapticsEnabled, hapticsSupported, resetHaptics, setHapticsPort, setHapticsPref } from "../src/haptics";

beforeEach(() => { localStorage.clear(); resetHaptics(); });
afterEach(() => { delete document.documentElement.dataset.shell; resetHaptics(); });

it("is off on a desktop, on in the phone shell, and the owner's choice wins either way", () => {
  expect(hapticsEnabled()).toBe(false);
  document.documentElement.dataset.shell = "phone";
  expect(hapticsEnabled()).toBe(true);
  setHapticsPref(false);
  expect(hapticsEnabled()).toBe(false);
  delete document.documentElement.dataset.shell;
  setHapticsPref(true);
  expect(hapticsEnabled()).toBe(true);
  setHapticsPref(null);
  expect(hapticsEnabled()).toBe(false);
});

it("detects the vibration API before using it", () => {
  expect(hapticsSupported({})).toBe(false);
  expect(hapticsSupported({ vibrate: () => true })).toBe(true);
  setHapticsPref(true);
  expect(haptic("snap", {})).toBe(false);
  const vibrate = vi.fn(() => true);
  expect(haptic("snap", { vibrate })).toBe(true);
  expect(vibrate).toHaveBeenCalledWith(HAPTIC_PATTERNS.snap);
});

it("stays quiet when off, and before the page has been touched", () => {
  const vibrate = vi.fn(() => true);
  expect(haptic("tick", { vibrate })).toBe(false);
  setHapticsPref(true);
  expect(haptic("tick", { vibrate, userActivation: { hasBeenActive: false } })).toBe(false);
  expect(vibrate).not.toHaveBeenCalled();
  expect(haptic("tick", { vibrate, userActivation: { hasBeenActive: true } })).toBe(true);
});

it("prefers the phone shell's own port and never throws", () => {
  setHapticsPref(true);
  const played: string[] = [];
  setHapticsPort({ play: kind => played.push(kind) });
  const vibrate = vi.fn(() => true);
  expect(hapticsSupported({})).toBe(true);
  expect(haptic("send", { vibrate })).toBe(true);
  expect(played).toEqual(["send"]);
  expect(vibrate).not.toHaveBeenCalled();
  setHapticsPort({ play: () => { throw new Error("native failure"); } });
  expect(haptic("error")).toBe(false);
});

it("keeps the owner's choice across a reload", () => {
  setHapticsPref(true);
  resetHaptics();
  expect(hapticsEnabled()).toBe(true);
});
