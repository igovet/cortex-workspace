import { createMemo, createSignal, Show } from "solid-js";
import type { ExternalJobWait } from "@cortex/workspace-domain";
import { createTicker } from "./freshness";
import { I } from "./kit";
import { absolute, ago, faceOf, progress, short, span, stateWord, until } from "./external-wait-model";
import "./external-wait.css";

/** One time in a status line: its relative words while the wait is live, the full local date and time on hover or focus. */
const At = (props: { label: string; at: number; text: string }) =>
  <time class="xjob-at" datetime={new Date(props.at).toISOString()} tabindex="0" data-tooltip={`${props.label}: ${absolute(props.at)}`}>{props.text}</time>;

/**
 * A job outside the task that the task is waiting on: its state, the run, when it was last confirmed, when it is checked next and
 * how much time is left before its deadline. It ticks once a second only while the wait is live and its screen is on view.
 */
export function ExternalWaitCard(props: { wait: ExternalJobWait }) {
  const live = () => props.wait.open && !props.wait.historical;
  const [now, setNow] = createSignal(Date.now());
  createTicker(() => setNow(Date.now()), 1000, live);
  // The bar starts at the first confirmation this card saw, or at the moment it appeared.
  const start = props.wait.observedAt ?? Date.now();
  const face = createMemo(() => faceOf(props.wait, now()));
  const bar = createMemo(() => live() ? progress(Math.min(start, props.wait.observedAt ?? start), props.wait.deadline, now()) : null);
  const w = () => props.wait;
  return <div class="xjob" role="group" aria-label="External job" data-kind={face().kind} data-tone={face().tone}>
    <div class="xjob-head">
      <span class="xjob-ic"><Show when={face().icon === "dot"} fallback={<I n={face().icon} s={14} class={face().icon === "loader" ? "spin" : undefined} />}><span class="xjob-dot shimmer" /></Show></span>
      <strong class="xjob-title" role="status">{face().title}</strong>
      <code class="xjob-run mono trunc" data-whole={w().runId}>{w().runId}</code>
    </div>
    <div class="xjob-meta cap">
      <span class="xjob-state">{face().kind === "overdue" ? "Still " + (w().state ?? "unconfirmed").toLowerCase() : stateWord(w().state)}</span>
      <Show when={w().observedAt != null}><span class="xjob-sep" aria-hidden="true">·</span>
        <span>confirmed <At label="Last confirmed" at={w().observedAt!} text={live() ? ago(w().observedAt!, now()) : short(w().observedAt!)} /></span></Show>
      <Show when={live() && w().nextCheck != null && face().kind !== "overdue"}><span class="xjob-sep" aria-hidden="true">·</span>
        <span>{face().kind === "checking" ? "checking now" : <>next check <At label="Next check" at={w().nextCheck!} text={until(w().nextCheck!, now())} /></>}</span></Show>
      <Show when={live() && w().deadline != null}><span class="xjob-sep" aria-hidden="true">·</span>
        <span class="xjob-deadline">{face().kind === "overdue" ? <>overdue by <At label="Deadline" at={w().deadline!} text={span(now() - w().deadline!)} /></> : <>deadline <At label="Deadline" at={w().deadline!} text={until(w().deadline!, now())} /></>}</span></Show>
    </div>
    <Show when={bar()}>{b => <div class="xjob-bar" role="progressbar" aria-label="Time until deadline" aria-valuemin="0" aria-valuemax="100" aria-valuenow={Math.round(b().ratio * 100)}
      data-late={b().late && !b().over ? "" : undefined} data-over={b().over ? "" : undefined}><i style={{ transform: `scaleX(${b().ratio})` }} /></div>}</Show>
  </div>;
}
