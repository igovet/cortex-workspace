import { createMemo, createSignal, For, Show } from "solid-js";
import type { Task, TimeBreakdown, TimeCategoryKey } from "@cortex/workspace-domain";
import { useWs } from "./ctx";
import { createTicker } from "./freshness";
import { spendDuration } from "./task-spend";

/** The fixed order of the bar and the list: work first, then every kind of wait, then the rest. */
const ORDER: TimeCategoryKey[] = ["coordinator", "worker", "reviewer", "verification", "owner_wait", "paused_owner", "paused_service",
  "paused_unattributed", "capacity", "file_conflict", "redo", "idle"];
const LABEL: Record<TimeCategoryKey, string> = {
  coordinator: "Coordinator working", worker: "Workers working", reviewer: "Reviewers working", verification: "Verification",
  owner_wait: "Waiting for you", paused_owner: "Paused by you", paused_service: "Paused by the service", paused_unattributed: "Paused, cause not recorded",
  capacity: "Waiting for capacity", file_conflict: "Waiting for files", redo: "Redone work", idle: "Idle, nobody working",
};
const UNIT: Record<TimeCategoryKey, [string, string]> = {
  coordinator: ["run", "runs"], worker: ["attempt", "attempts"], reviewer: ["review", "reviews"], verification: ["check", "checks"],
  owner_wait: ["question", "questions"], paused_owner: ["pause", "pauses"], paused_service: ["pause", "pauses"], paused_unattributed: ["pause", "pauses"],
  capacity: ["wait", "waits"], file_conflict: ["wait", "waits"], redo: ["attempt", "attempts"], idle: ["", ""],
};
const WORKING: TimeCategoryKey[] = ["coordinator", "worker", "reviewer"];

export type BreakdownRow = { key: TimeCategoryKey; label: string; ms: number; share: number; text: string };
export type BreakdownView = { wallMs: number; rows: BreakdownRow[]; summary: string; counts: string; truncated: boolean };

/** The runtime's breakdown with the time since it was read added to the category the task is in now. */
export function breakdownView(b: TimeBreakdown | undefined, now: number): BreakdownView | null {
  if (!b || b.wallMs <= 0 && b.categories.length === 0) return null;
  const extra = b.openCategory && b.observedAt != null ? Math.max(0, now - b.observedAt) : 0;
  const ms = (key: TimeCategoryKey) => (b.categories.find(c => c.key === key)?.ms ?? 0) + (key === b.openCategory ? extra : 0);
  const wallMs = b.wallMs + extra;
  const rows = ORDER.flatMap((key): BreakdownRow[] => {
    const cat = b.categories.find(c => c.key === key), time = ms(key);
    if (!cat && time === 0) return [];
    const [one, many] = UNIT[key], count = cat?.count ?? 0;
    const counted = count > 0 && one ? `${count} ${count === 1 ? one : many}` : "";
    return [{ key, label: LABEL[key], ms: time, share: wallMs > 0 ? time / wallMs : 0, text: [spendDuration(time), counted].filter(Boolean).join(" · ") }];
  });
  const working = WORKING.reduce((sum, key) => sum + ms(key), 0);
  const c = b.counts, plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
  const counts = [c.assignments && plural(c.assignments, "assignment"), c.reviewStarts && plural(c.reviewStarts, "review start"), c.retries && plural(c.retries, "retry", "retries"),
    c.refusals && plural(c.refusals, "refusal"), c.verificationFailures && plural(c.verificationFailures, "failed verification"),
    c.capacityReasons?.heavy_command_slot && `${plural(c.capacityReasons.heavy_command_slot.count, "wait")} for a heavy-command slot (${spendDuration(c.capacityReasons.heavy_command_slot.ms)})`,
    (c.sessionsResumed || c.sessionsFresh) && `${c.sessionsResumed ?? 0} of ${(c.sessionsResumed ?? 0) + (c.sessionsFresh ?? 0)} sessions resumed`].filter(Boolean).join(" · ");
  return { wallMs, rows, truncated: b.truncated, counts,
    summary: wallMs > 0 ? `${spendDuration(wallMs)}, ${Math.round(100 * working / wallMs)}% working` : "Nothing recorded yet" };
}

/** Where the task's time went: a stacked bar, then each part with its duration and count. Read from the runtime's events only. */
export function TimeBreakdownView(props: { task: Task }) {
  const ws = useWs();
  const [now, setNow] = createSignal(ws.store.clock());
  const open = () => props.task.spend?.timeBreakdown?.openCategory != null;
  createTicker(() => setNow(ws.store.clock()), 1000, open);
  const view = createMemo(() => breakdownView(props.task.spend?.timeBreakdown, now()));
  return <Show when={view()}>{v => <div class="ws-time" aria-label="Time breakdown">
    <div class="ws-time-bar" role="img" aria-label={v().rows.map(r => `${r.label} ${r.text}`).join(", ")}>
      <For each={v().rows.filter(r => r.ms > 0)}>{r => <span class={`ws-time-seg ws-time-${r.key}`} style={{ "flex-grow": String(r.ms) }} />}</For>
    </div>
    <ul class="ws-time-list">
      <For each={v().rows}>{r => <li><span class={`ws-time-key ws-time-${r.key}`} aria-hidden="true" /><span class="ws-time-label">{r.label}</span>
        <span class="ws-time-val tnum">{r.text}</span></li>}</For>
    </ul>
    <Show when={v().counts}><div class="cap muted">{v().counts}</div></Show>
    <Show when={v().truncated}><div class="cap faint">Only the first recorded events are counted for this long task.</div></Show>
    <div class="cap faint">Each moment is counted once; time after the task finished is left out.</div>
  </div>}</Show>;
}
