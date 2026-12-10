/**
 * The arithmetic of a bottom sheet under a finger. Everything here is pure: positions are pixels measured down from the sheet's
 * fully open place (0 is open, `height` is gone), velocity is pixels per millisecond and positive downward.
 */

/** A release at or above this speed (px/ms) throws the sheet away or on to the next stop, whatever the distance. */
export const FLICK_VELOCITY = .6;
/** Slower than FLICK_VELOCITY but still deliberate: it moves a sheet one stop up. */
export const NUDGE_VELOCITY = .35;
/** Past this share of the distance below the lowest stop, a slow release dismisses the sheet. */
export const DISMISS_FRACTION = .3;
/** How far ahead (ms) the finger's speed carries the release point, as a thrown sheet keeps going. */
export const INERTIA_MS = 160;
/** A sheet shorter than this has one stop only; a tall one also rests half open. */
export const SNAP_MIN_HEIGHT = 360;
/** The visible share of a tall sheet at its half stop, and never less than HALF_MIN_VISIBLE px. */
export const HALF_SHARE = .55;
export const HALF_MIN_VISIBLE = 280;

export type Settle = { kind: "dismiss" } | { kind: "snap"; offset: number };

/** The resting offsets of a sheet, open first: `[0]` for a short sheet, `[0, halfOffset]` for a tall one that asks for snap stops. */
export function snapOffsets(height: number, snaps: boolean): number[] {
  if (!snaps || !(height >= SNAP_MIN_HEIGHT)) return [0];
  const visible = Math.min(height - 80, Math.max(HALF_MIN_VISIBLE, Math.round(height * HALF_SHARE)));
  return [0, Math.max(0, Math.round(height - visible))];
}

/** Dragging above the open place resists like a rubber band, so the sheet feels tethered, not loose. */
export function resist(position: number): number {
  if (position >= 0) return position;
  // A rubber band: the first pixels follow the finger closely, then it takes ever more pull for each one (never more than 220 px).
  const pull = -position;
  return -(pull * .55 / (1 + pull / 400));
}

/** Where the sheet is drawn for a drag of `dy` from the stop it rested at (`rest`). */
export function dragPosition(rest: number, dy: number): number {
  return resist(rest + dy);
}

/** 0 while the sheet is open, 1 once it has left: the scrim is drawn at `1 - progress`. */
export function scrimProgress(position: number, height: number): number {
  if (!(height > 0)) return 0;
  return Math.min(1, Math.max(0, position / height));
}

/** The sheet's speed from recent finger samples (px/ms, positive down), over the last `window` ms. */
export class VelocityTracker {
  private samples: { t: number; y: number }[] = [];
  constructor(private readonly window = 100) {}
  reset() { this.samples = []; }
  push(t: number, y: number) {
    this.samples.push({ t, y });
    const keep = t - this.window * 2;
    while (this.samples.length > 2 && this.samples[0].t < keep) this.samples.shift();
  }
  velocity(): number {
    const last = this.samples.at(-1);
    if (!last || this.samples.length < 2) return 0;
    const first = this.samples.find(s => last.t - s.t <= this.window) ?? this.samples[0];
    const dt = last.t - first.t;
    return dt > 0 ? (last.y - first.y) / dt : 0;
  }
}

/**
 * What a release does. `position` is where the sheet is drawn; `snaps` are its stops from `snapOffsets`. A flick down from the
 * lowest stop, or a slow drag far enough below it, dismisses; otherwise the sheet goes to the stop nearest to where its
 * speed would carry it, a flick up always moving at least one stop up.
 */
export function settle(position: number, velocity: number, height: number, snaps: number[]): Settle {
  const stops = [...snaps].sort((a, b) => a - b);
  const lowest = stops.at(-1) ?? 0;
  if (velocity >= FLICK_VELOCITY && position >= lowest - 8) return { kind: "dismiss" };
  const projected = position + velocity * INERTIA_MS;
  if (projected - lowest > Math.max(0, height - lowest) * DISMISS_FRACTION) return { kind: "dismiss" };
  if (velocity <= -NUDGE_VELOCITY) {
    const up = [...stops].reverse().find(s => s < position - 8);
    if (up !== undefined) return { kind: "snap", offset: up };
  }
  if (velocity >= NUDGE_VELOCITY) {
    const down = stops.find(s => s > position + 8);
    if (down !== undefined) return { kind: "snap", offset: down };
  }
  const nearest = stops.reduce((best, s) => Math.abs(s - projected) < Math.abs(best - projected) ? s : best, stops[0] ?? 0);
  return { kind: "snap", offset: nearest };
}

/** The length (ms) of the transform transition in computed `transition-property` and `transition-duration` lists. */
export function transformDuration(properties: string, durations: string): number {
  const props = properties.split(",").map(p => p.trim()), times = durations.split(",").map(d => d.trim());
  if (!props.length || !times.length) return 0;
  let longest = 0;
  props.forEach((p, i) => {
    if (p !== "transform" && p !== "all") return;
    const raw = times[i % times.length];
    const n = parseFloat(raw);
    if (!Number.isFinite(n)) return;
    longest = Math.max(longest, /ms$/.test(raw) ? n : n * 1000);
  });
  return longest;
}
