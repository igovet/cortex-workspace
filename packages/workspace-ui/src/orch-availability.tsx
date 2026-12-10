import { For, Show } from "solid-js";
import { engineLabel, SURFACE_LABELS, type AvailabilityProvider, type AvailabilityWindow, type ModelAvailability, type PaceRow, type SlotUse } from "@cortex/workspace-domain";
import { useWs } from "./ctx";
import { LazyDetails } from "./kit";
import { availabilityProblems, crossesMidnight, MAX_RPM, MAX_SLOTS, parseLimit, ruleOf, windowProblem, withRule, type RulePatch, type RuleScope } from "./availability-rules";
import { Bar, Shell, useReadOnly } from "./orch-shared";
import { Err, SetH, Srow, Sw } from "./settings-kit";
import { useDraft } from "./settings-state";

const EMPTY: ModelAvailability = { rules: [] };
const DEFAULT_WINDOW: AvailabilityWindow = { start: "09:00", end: "18:00" };
const providerName = (p: AvailabilityProvider) => p.provider.startsWith("opencode/") ? `OpenCode · ${p.provider.slice("opencode/".length)}` : engineLabel(p.engine);
const percent = (n: number) => `${Math.round(n * 10) / 10}%`;
const resets = (epoch: number) => new Date(epoch * 1000).toLocaleString(undefined, { weekday: "short", month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false });

/** A slot is one concurrent model session (chat, coordinator, worker, any request-making session). A full target queues new work. */
const slotNote = (use: SlotUse | undefined, kind: "slots" | "rpm") => kind === "slots"
  ? <>One slot is one open model session of any kind. New sessions wait when all slots are taken. Empty means automatic: the plan's limit or one learned from rate-limit errors, else unlimited.{use?.maxSlots ? ` In use now: ${use.active} of ${use.maxSlots}${use.waiting ? `, ${use.waiting} waiting` : ""}. Source: ${use.slotsSource ?? "manual"}.` : ""}</>
  : <>Further requests wait for the next minute once the limit is reached. Empty means automatic: learned from rate-limit errors, else unlimited.{use?.rpm ? ` Last minute: ${use.requestsLastMinute} of ${use.rpm}. Source: ${use.rpmSource ?? "manual"}.` : ""}</>;

/**
 * Which providers and models are unlimited, and the daily hours (the owner's local 24-hour time) each may be used. A
 * provider's hours win over its models'; a model's own hours apply when its provider has none. Outside its hours a model is
 * not chosen for any new work; unlimited models take the work only when a limited plan cannot carry it.
 */
export function Availability() {
  const ws = useWs(), readOnly = useReadOnly();
  const m = () => ws.machine(), config = () => m().config, view = () => config().modelAvailability;
  const revision = () => config().revisions.model_availability;
  const off = () => readOnly() ?? view()?.problem ?? (revision() === undefined ? "These settings have not been read from the machine." : undefined);
  const d = useDraft<ModelAvailability>({
    key: () => `${m().id}:model_availability`, saved: () => config().surfaces.model_availability ?? EMPTY,
    name: () => SURFACE_LABELS.model_availability, where: () => m().name, revision: () => revision() ?? 0,
    commit: (value, base) => ws.run({ type: "save_surface", machineId: m().id, surface: "model_availability", value, revision: base ?? revision() ?? 0 }),
    problems: value => off() ? [{ path: "model_availability", message: off()! }] : availabilityProblems(value),
    stays: to => to.name === "settings" && to.machine === m().id && to.section === "orchestration" && to.page === "availability",
    saveNote: () => `Saved on ${m().name}.`,
  });
  const set = (scope: RuleScope, target: string, patch: RulePatch) => d.set(withRule(d.value(), scope, target, patch));

  /** Unlimited switch, then the daily hours: a switch for "only during these hours" and the two 24-hour times. */
  const Rule = (props: { scope: RuleScope; target: string; label: string; unlimitedNote?: string }) => {
    const rule = () => ruleOf(d.value(), props.scope, props.target);
    const window = () => rule()?.window ?? null;
    const id = `${props.scope}-${props.target.replace(/[^a-zA-Z0-9]+/g, "-")}`;
    const use = () => view()?.slots?.find(u => u.key === `${props.scope}:${props.target}`);
    const limit = (field: "maxSlots" | "rpm", input: HTMLInputElement, max: number) => {
      const { value, problem } = parseLimit(input.value, max);
      if (problem) { input.setCustomValidity(problem); input.reportValidity(); return; }
      input.setCustomValidity("");
      set(props.scope, props.target, { [field]: value });
    };
    const time = (edge: "start" | "end") => <input type="time" class="inp tnum" id={`${id}-${edge}`} aria-label={`${props.label}: ${edge === "start" ? "from" : "until"} (24-hour, local time)`}
      value={window()?.[edge] === "24:00" ? "23:59" : window()?.[edge] ?? ""} disabled={!!off()}
      onChange={e => { const w = window(); if (w && e.currentTarget.value) set(props.scope, props.target, { window: { ...w, [edge]: e.currentTarget.value } }); }} />;
    return <>
      <Srow t="Max slots" d={slotNote(use(), "slots")}>
        <input type="number" min="1" max={MAX_SLOTS} step="1" class="inp tnum" id={`${id}-slots`} aria-label={`${props.label}: max slots`} placeholder="Unlimited"
          value={rule()?.maxSlots ?? ""} disabled={!!off()} onChange={e => limit("maxSlots", e.currentTarget, MAX_SLOTS)} />
      </Srow>
      <Srow t="Requests per minute" d={slotNote(use(), "rpm")}>
        <input type="number" min="1" max={MAX_RPM} step="1" class="inp tnum" id={`${id}-rpm`} aria-label={`${props.label}: requests per minute`} placeholder="Unlimited"
          value={rule()?.rpm ?? ""} disabled={!!off()} onChange={e => limit("rpm", e.currentTarget, MAX_RPM)} />
      </Srow>
      <Srow t="Unlimited" d={props.unlimitedNote ?? "No usage limit to ration. Plans with a limit are used first while they can carry the work."}>
        <Sw label={`${props.label}: unlimited`} checked={!!rule()?.unlimited} disabled={off()} onChange={on => set(props.scope, props.target, { unlimited: on })} />
      </Srow>
      <Srow t="Only during set hours" d="Available between two local times each day. Outside them new work goes to another model. Off means always available.">
        <Sw label={`${props.label}: working hours`} checked={!!window()} disabled={off()} onChange={on => set(props.scope, props.target, { window: on ? DEFAULT_WINDOW : null })} />
      </Srow>
      <Show when={window()}>{w =>
        <Srow t="Hours" d={crossesMidnight(w()) ? "The window runs through midnight." : undefined}>
          <span class="row">{time("start")}<span class="muted">to</span>{time("end")}</span>
          <Show when={windowProblem(w())}>{message => <span class="ws-err" data-problem="">{message()}</span>}</Show>
          <Err problems={availabilityProblems(d.value())} path={`${props.scope}:${props.target}`} />
        </Srow>
      }</Show>
    </>;
  };

  const Pace = (props: { row: PaceRow }) => <div class="srow" data-pace={props.row.connection}>
    <span>
      <span class="t">{engineLabel(props.row.engine)} · weekly limit {percent(props.row.used)} used</span>
      <span class="d">Resets {resets(props.row.resetsAt)}, in {Math.round(props.row.daysLeft * 10) / 10} days. {percent(props.row.remaining)} left, about {percent(props.row.dailyBudget)} a day.
        Expected use {percent(props.row.expectedDaily)} a day, {props.row.observedDays === null ? "the default share of a seven-day week (about 14%)" : `from the last ${Math.round(props.row.observedDays * 10) / 10} days observed`}.</span>
      <Show when={props.row.recent.some(day => day.used > 0)}><span class="d">Recent days: {props.row.recent.map(day => `${day.date.slice(5)} ${percent(day.used)}`).join(", ")}.</span></Show>
    </span>
    <span class="ctl"><span class={props.row.recommendation === "use_plan" ? "chip" : "chip st-warn"}>{props.row.recommendation === "use_plan" ? "Plan can carry today's work" : "Prefer unlimited models"}</span></span>
  </div>;

  return <Shell section="availability" title="Availability" lead="Mark providers and models unlimited and set the hours each may be used, in your local 24-hour time." bar={<Bar d={d} />}>
    <Show when={view()} fallback={<div class="surface ws-empty" role="status">Availability settings have not been read from this machine.</div>}>
      <Show when={view()?.problem} fallback={<>
        <Show when={view()!.pace.length}>
          <section class="set-grp" aria-label="Plan pace">
            <SetH title="Plan pace" />
            <p class="set-rec" role="status">Routing uses these only when unlimited models compete with a limited plan: a plan that can carry today's work goes first, one that cannot goes after the unlimited models.</p>
            <div class="surface"><For each={view()!.pace}>{row => <Pace row={row} />}</For></div>
          </section>
        </Show>
        <For each={view()!.providers}>{provider =>
          <section class="set-grp" aria-label={providerName(provider)}>
            <SetH title={providerName(provider)} count={provider.models.length} />
            <div class="surface"><Rule scope="provider" target={provider.provider} label={providerName(provider)} /></div>
            <LazyDetails class="set-adv" summary={<summary>Models of {providerName(provider)}</summary>}>
              <For each={provider.models}>{model =>
                <div class="surface" role="group" aria-label={model.model}>
                  <Srow t={<span class="mono">{model.model}</span>} d={model.open ? undefined : "Closed now: outside its hours."} />
                  <Rule scope="model" target={`${provider.engine}/${model.model}`} label={model.model} unlimitedNote="Only this model has no usage limit." />
                </div>
              }</For>
            </LazyDetails>
          </section>
        }</For>
        <Show when={!view()!.providers.length}><div class="surface ws-empty" role="status">No enabled provider or model has been observed on this machine yet.</div></Show>
      </>}>{problem => <div class="surface ws-empty" role="alert">{problem()}</div>}</Show>
    </Show>
  </Shell>;
}
