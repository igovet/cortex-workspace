import { createSignal } from "solid-js";
import { persisted } from "./theme";

/**
 * Light haptic feedback. It is a convenience for a touch screen, never a signal that carries meaning, so it is off wherever
 * nothing can vibrate and, until the owner chooses, off outside the phone shell. Two routes, in order: the phone shell's own
 * `haptics` port (the native side, when it has one) and `navigator.vibrate`, behind feature detection.
 */
export type HapticKind = "tick" | "snap" | "dismiss" | "toggle" | "press" | "send" | "error";

/** Milliseconds of vibration per kind. A pattern alternates vibrate and pause, as `navigator.vibrate` reads it. */
export const HAPTIC_PATTERNS: Record<HapticKind, number | number[]> = {
  tick: 6, snap: 10, dismiss: 8, toggle: 8, press: 14, send: 12, error: [18, 40, 18],
};

/** What the phone shell may offer in place of the web vibration API. It never throws into the interface. */
export type HapticsPort = { play(kind: HapticKind): void };

type VibrateNavigator = { vibrate?: (pattern: number | number[]) => boolean; userActivation?: { hasBeenActive: boolean } };

let port: HapticsPort | null = null;
const [pref, setPrefSignal] = createSignal<boolean | null>(null);
let stored: ((v: boolean | null) => void) | null = null;
let read: (() => boolean | null) | null = null;

function bind() {
  if (read) return;
  const [get, set] = persisted<boolean | null>("cw.ws.haptics", null, v => v === null || typeof v === "boolean");
  read = get; stored = set;
  setPrefSignal(get());
}

export function setHapticsPort(next: HapticsPort | null) { port = next; }

/** Whether this device can give haptic feedback at all: the shell has a port, or the web vibration API exists. */
export function hapticsSupported(nav: VibrateNavigator | undefined = typeof navigator === "undefined" ? undefined : navigator): boolean {
  return !!port || typeof nav?.vibrate === "function";
}

const onPhone = () => typeof document !== "undefined" && document.documentElement.dataset.shell === "phone";

/** The owner's choice (reactive), or, until they make one, on in the phone shell and off everywhere else. */
export function hapticsEnabled(): boolean {
  bind();
  return pref() ?? onPhone();
}
export function setHapticsPref(on: boolean | null) { bind(); stored?.(on); setPrefSignal(on); }

/** Plays one haptic. Quiet when switched off, unsupported, or before the page has had any user interaction (the engine refuses it then). */
export function haptic(kind: HapticKind, nav: VibrateNavigator | undefined = typeof navigator === "undefined" ? undefined : navigator): boolean {
  if (!hapticsEnabled()) return false;
  try {
    if (port) { port.play(kind); return true; }
    if (typeof nav?.vibrate !== "function") return false;
    if (nav.userActivation && !nav.userActivation.hasBeenActive) return false;
    return nav.vibrate(HAPTIC_PATTERNS[kind]);
  } catch { return false; }
}

/** For tests: forget the shell port and the stored choice binding. */
export function resetHaptics() { port = null; read = null; stored = null; setPrefSignal(null); }
