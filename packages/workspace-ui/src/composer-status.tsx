import { createEffect, createSignal, createUniqueId, on, onCleanup, Show, untrack, type JSX } from "solid-js";
import { I, Pop } from "./kit";
import "./composer-status.css";

/** What the capsule's dot says: a working run pulses; waiting, answered and paused are still; an error is red. */
export type StatusTone = "working" | "waiting" | "answered" | "paused" | "external" | "error" | "idle";

/** Tones a resource gate can flip between within seconds; a change to waiting shows at once, a change back from it waits until it holds. */
const FLAPPY = new Set<StatusTone>(["working", "waiting", "external"]);
const STEADY_MS = 2000;

const ACRONYMS = /\b(api|ci|pr|ui|url|sql|cli|mcp|gpu|cpu|acp|ssh|http|https|json|yaml|html|css|todo)\b/g;
/**
 * An objective is shown as the writer typed it, unless it shouts: a text that is mostly capitals reads as sentences
 * (the first letter of each up, the rest down; common acronyms stay capitals).
 */
export function sentenceCase(text: string): string {
  const letters = text.replace(/[^A-Za-z]/g, "");
  if (letters.length < 8 || letters.replace(/[^A-Z]/g, "").length / letters.length < .6) return text;
  return text.toLowerCase().replace(ACRONYMS, w => w.toUpperCase()).replace(/(^\s*|[.!?]\s+)([a-z])/g, (_all, lead: string, c: string) => lead + c.toUpperCase());
}

/** State words after the one who: "DevOps investigator · waiting for external job". Words that start with an acronym keep it. */
export const stateWords = (text: string) => /^[A-Z][a-z]/.test(text) ? text.charAt(0).toLowerCase() + text.slice(1) : text;

export type ComposerStatusProps = {
  tone: StatusTone;
  /** Who the line is about: the worker or the coordinator. */
  who: string;
  /** What it is doing, in state words. */
  what: string;
  /** Elapsed time, or the next check. */
  time?: string;
  /** The full objective: on hover or focus, and on a tap on a phone. */
  objective?: string;
  /** The accessible name of the lead when it does something (opens the worker's activity). */
  leadLabel?: string;
  /** The lead's own action. On a phone a press opens the objective first. */
  onLead?: (el: HTMLElement) => void;
  phone?: boolean;
  /** Counters on the right, each its own button. */
  counters?: JSX.Element;
  label?: string;
  class?: string;
};

/**
 * The one status line above every chat input: a detached capsule with a dot, who, what and how long, and the plan and
 * team counters on the right. The dot pulses only while something works. A run that flips between working and waiting
 * (a resource gate letting it go and holding it again) shows the new state only once it has held for `STEADY_MS`, so
 * the capsule never flickers between green and amber.
 */
export function ComposerStatus(props: ComposerStatusProps) {
  const popId = createUniqueId();
  const now = () => ({ tone: props.tone, who: props.who, what: props.what });
  const [shown, setShown] = createSignal(untrack(now));
  let hold: ReturnType<typeof setTimeout> | undefined;
  // The tone whose move away from waiting is still being held. A prop that changes every second (the elapsed
  // time) re-runs this effect; anchoring the hold to the transition, not to the last prop change, keeps it from
  // being restarted forever, which left the capsule showing a wait that had already ended.
  let holding: StatusTone | undefined;
  createEffect(on(now, next => {
    const prev = untrack(shown);
    if (prev.tone === "waiting" && FLAPPY.has(next.tone) && next.tone !== "waiting") {
      if (holding === next.tone) return;
      clearTimeout(hold); holding = next.tone;
      hold = setTimeout(() => { hold = undefined; holding = undefined; setShown(now()); }, STEADY_MS);
      return;
    }
    clearTimeout(hold); hold = undefined; holding = undefined;
    setShown(next);
  }, { defer: true }));
  onCleanup(() => clearTimeout(hold));
  const objective = () => props.objective ? sentenceCase(props.objective) : undefined;
  const lead = () => <>
    <Show when={shown().tone === "paused"} fallback={<span class="mc-status-dot" data-tone={shown().tone} aria-hidden="true" />}><I n="pause" s={14} class="mc-status-pause" /></Show>
    <span class="mc-status-words" data-tooltip-cut="">
      <span class="mc-status-who">{shown().who}</span><span class="mc-status-sep" aria-hidden="true"> · </span><span class="mc-status-what">{shown().what}</span>
    </span>
    <Show when={props.time}><span class="mc-status-time tnum">{props.time}</span></Show>
  </>;
  const sheet = () => !!props.phone && !!objective();
  return <div class={`mc-status${props.class ? ` ${props.class}` : ""}`} data-tone={shown().tone}><div class="mc-status-pill" role="group" aria-label={props.label ?? "Status"}>
    <Show when={props.onLead || sheet()} fallback={<div class="mc-status-lead" role="status" tabindex={objective() ? 0 : undefined} data-tooltip={objective()}>{lead()}</div>}>
      <button type="button" class="mc-status-lead" aria-label={props.leadLabel ?? `${shown().who}, ${shown().what}`} data-tooltip={sheet() ? undefined : objective()}
        popovertarget={sheet() ? popId : undefined} aria-haspopup={sheet() ? "dialog" : undefined}
        onClick={e => { if (!sheet()) props.onLead?.(e.currentTarget); }}>{lead()}</button>
    </Show>
    <Show when={sheet()}><Pop lazy id={popId} class="pop-up mc-status-pop" align="up" label="Objective">
      <p class="mc-status-obj">{objective()}</p>
      <Show when={props.onLead}><button type="button" class="btn btn-line btn-sm" onClick={e => { (e.currentTarget.closest("[popover]") as HTMLElement | null)?.hidePopover?.(); props.onLead?.(e.currentTarget); }}>Open activity</button></Show>
    </Pop></Show>
    <Show when={props.counters}><div class="mc-status-counters">{props.counters}</div></Show>
  </div></div>;
}
