import type { ExternalJobWait } from "@cortex/workspace-domain";

/** A span of time in the words of a status line: "12s", "3 min", "1 h 5 min". Never negative. */
export function span(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m} min`;
  const h = Math.floor(m / 60);
  return m % 60 ? `${h} h ${m % 60} min` : `${h} h`;
}
export const ago = (at: number, now: number) => now - at < 5000 ? "just now" : `${span(now - at)} ago`;
export const until = (at: number, now: number) => at <= now ? "now" : `in ${span(at - now)}`;
/** The full local date and time, in the owner's locale. */
export const absolute = (at: number) => new Date(at).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "medium" });
/** A settled time, kept short: the time of day for today, the date and time otherwise (the full date stays in the tooltip). */
export const short = (at: number, now = Date.now()) => new Date(at).toDateString() === new Date(now).toDateString()
  ? new Date(at).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" })
  : new Date(at).toLocaleString(undefined, { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });

export type WaitKind = "running" | "checking" | "finished" | "failed" | "overdue" | "ended" | "historical";
export type WaitFace = { kind: WaitKind; title: string; icon: string | null; tone: "run" | "ok" | "warn" | "bad" | "idle" };

const FAILED = /fail|error|cancel|reject|timed?[_ -]?out|expire|abort|denied/i, PASSED = /succe|pass|complete|done|ok|finish|green/i;
export const stateWord = (state: string | null) => state ? state.charAt(0).toUpperCase() + state.slice(1).replace(/[_-]+/g, " ") : "Not confirmed yet";

/** The card's state, from the wait and the clock. A closed wait is read from its last confirmed state; an open one from its schedule. */
export function faceOf(wait: ExternalJobWait, now: number): WaitFace {
  if (wait.historical) return { kind: "historical", title: "Last recorded external wait", icon: "hourglass", tone: "idle" };
  if (!wait.open) {
    if (wait.state && FAILED.test(wait.state)) return { kind: "failed", title: "External job failed", icon: "x-circle", tone: "bad" };
    if (wait.state && PASSED.test(wait.state)) return { kind: "finished", title: "External job finished", icon: "check-circle", tone: "ok" };
    return { kind: "ended", title: "External job wait ended", icon: "check", tone: "idle" };
  }
  if (wait.deadline != null && now > wait.deadline) return { kind: "overdue", title: "External job overdue", icon: "alert", tone: "bad" };
  if (wait.nextCheck != null && now >= wait.nextCheck) return { kind: "checking", title: "Checking external job", icon: "loader", tone: "run" };
  return { kind: "running", title: "Waiting for external job", icon: null, tone: "run" };
}

/** How far the wait has run toward its deadline (0..1), and whether it is in the last 15%. */
export function progress(start: number, deadline: number | null, now: number): { ratio: number; late: boolean; over: boolean } | null {
  if (deadline == null || deadline <= start) return null;
  const ratio = Math.min(1, Math.max(0, (now - start) / (deadline - start)));
  return { ratio, late: ratio >= 0.85, over: now > deadline };
}
