import type { AvailabilityRule, AvailabilityWindow, ModelAvailability } from "@cortex/workspace-domain";

/** What one rule sets. A rule that sets neither is not kept: the document holds only what is in force. */
export type RulePatch = { unlimited?: boolean; window?: AvailabilityWindow | null; maxSlots?: number | null; rpm?: number | null };
export type RuleScope = AvailabilityRule["scope"];

const TIME = /^(?:[01]?\d|2[0-3]):[0-5]\d$/;
/** A 24-hour `H:MM` or `HH:MM` time. `24:00` is allowed as an end only; the service accepts it, the time input never makes it. */
export const validTime = (text: string) => TIME.test(text) || text === "24:00";
const minutes = (text: string) => { const [h, m] = text.split(":").map(Number); return h! * 60 + m!; };
/** Empty means no window. A window needs two valid 24-hour times that differ (`00:00` to `24:00` would never close). */
export function windowProblem(w: AvailabilityWindow | null | undefined): string | null {
  if (!w) return null;
  if (!validTime(w.start) || !validTime(w.end)) return "Use 24-hour times such as 09:00.";
  if (w.start === "24:00") return "A window cannot start at 24:00.";
  if (minutes(w.start) === minutes(w.end) % 1440) return "Start and end must differ. Clear the window for always available.";
  return null;
}
/** `22:00` to `06:00` runs through midnight. */
export const crossesMidnight = (w: AvailabilityWindow) => minutes(w.start) > minutes(w.end);

export const ruleOf = (doc: ModelAvailability, scope: RuleScope, target: string) => doc.rules.find(r => r.scope === scope && r.target === target);

/** The document with `target`'s rule changed. Provider rules come first, then model rules, each in target order, as the service stores them. */
export function withRule(doc: ModelAvailability, scope: RuleScope, target: string, patch: RulePatch): ModelAvailability {
  const current = ruleOf(doc, scope, target);
  const unlimited = patch.unlimited ?? current?.unlimited ?? false;
  const window = patch.window === undefined ? current?.window ?? null : patch.window;
  // Session slots and requests per minute: absent means unlimited, and a cleared field removes the limit.
  const maxSlots = patch.maxSlots === undefined ? current?.maxSlots ?? null : patch.maxSlots;
  const rpm = patch.rpm === undefined ? current?.rpm ?? null : patch.rpm;
  const others = doc.rules.filter(r => !(r.scope === scope && r.target === target));
  const next: AvailabilityRule[] = [...others];
  if (unlimited || window || maxSlots !== null || rpm !== null) next.push({ scope, target, ...(unlimited ? { unlimited: true } : {}), ...(window ? { window } : {}), ...(maxSlots !== null ? { maxSlots } : {}), ...(rpm !== null ? { rpm } : {}) });
  const order = (r: AvailabilityRule) => `${r.scope === "provider" ? 0 : 1}|${r.target}`;
  return { rules: next.sort((a, b) => order(a) < order(b) ? -1 : order(a) > order(b) ? 1 : 0) };
}

/** Empty text clears a limit (unlimited). Otherwise a whole number from 1 up to `max`. */
export function parseLimit(text: string, max: number): { value: number | null; problem?: string } {
  const t = text.trim();
  if (t === "") return { value: null };
  const n = Number(t);
  return Number.isInteger(n) && n >= 1 && n <= max ? { value: n } : { value: null, problem: `Use a whole number from 1 to ${max}, or leave empty for unlimited.` };
}
export const MAX_SLOTS = 10000, MAX_RPM = 100000;
const limitProblem = (r: AvailabilityRule) => [r.maxSlots, r.rpm].some((v, i) => v !== undefined && !Number.isInteger(v) || (v ?? 1) < 1 || (v ?? 0) > (i ? MAX_RPM : MAX_SLOTS)) ? "Use whole numbers of at least 1 for slots and requests per minute." : null;

/** One problem per rule with a bad window, keyed by the rule's own path, so a row can show it. */
export function availabilityProblems(doc: ModelAvailability): { path: string; message: string }[] {
  return doc.rules.flatMap(r => { const message = windowProblem(r.window) ?? limitProblem(r); return message ? [{ path: `${r.scope}:${r.target}`, message }] : []; });
}
