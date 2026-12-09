import { createMemo, createSignal, createUniqueId, For, Show, type JSX } from "solid-js";
import type { Activity, Check, TimelineEntry, Worker } from "@cortex/workspace-domain";
import { useWs } from "./ctx";
import { RecordedEditStep, VerificationStep, type OpenState } from "./feed";
import { A, I, Keyed } from "./kit";
import { ReportLink } from "./report-links";
import { ResultText } from "./result-text";
import type { Route } from "./router";
import { duration, elapsedOf, workerFace, workerLabel, workerState } from "./session-model";
import { clock } from "./selectors";
import { plainReason } from "./status-text";
import { useTaskRoutes } from "./task-place";
import { editDiff, isHiddenActivity, oneRowPerCall, stepFailed, viewOfActivity } from "./tool-names";

type Dispatch = Extract<TimelineEntry, { kind: "worker_attempt" }>;

function editOf(item: Activity) {
  if (item.kind !== "edit" && item.kind !== "tool" || isHiddenActivity(item)) return null;
  const view = viewOfActivity(item);
  if (view.kind !== "edit" && view.detail?.kind !== "edit" && item.kind !== "edit") return null;
  const path = view.detail?.path || item.code;
  if (!path) return null;
  const diff = (view.detail && editDiff(view.detail)) || item.diff;
  const failed = stepFailed(item);
  const label = failed ? "Edit" : item.kind === "edit" && ["Edited", "Deleted", "Created directory"].includes(item.text) ? item.text
    : view.detail?.status === "completed" ? "Edited" : "Edit";
  return { path, label, diff, failed };
}

/** Only an attempt's recorded edits, verification and final report belong in Conversation. */
function AttemptEvidence(props: { w: Worker; state: OpenState; scope: string }) {
  const ws = useWs();
  const result = () => props.w.result;
  const [older, setOlder] = createSignal<Activity[]>([]);
  const [cursor, setCursor] = createSignal<string | null>();
  const [reading, setReading] = createSignal(false), [error, setError] = createSignal("");
  const next = () => cursor() === undefined ? props.w.activityCursor : cursor();
  const seen = new Set<string>();
  const more = async () => {
    const current = next();
    if (!current || reading()) return;
    setReading(true); setError("");
    try {
      const page = await ws.store.readWorkerActivity(props.w.taskId, props.w.id, current);
      if (page.activityCursor && (current === page.activityCursor || seen.has(page.activityCursor))) throw new Error();
      seen.add(current);
      setOlder(rows => [...page.activity, ...rows]);
      setCursor(page.activityCursor ?? null);
    } catch { setError("Earlier activity could not be loaded."); }
    finally { setReading(false); }
  };
  const steps = createMemo(() => {
    const rows = new Map([...older(), ...props.w.activity].map(row => [row.sequence, row]));
    const ordered = oneRowPerCall([...rows.values()].sort((a, b) => (a.at ?? 0) - (b.at ?? 0) || a.sequence - b.sequence));
    return ordered.map(item => {
      const edit = editOf(item);
      const state = item.command?.state;
      const check: Check | null = item.verificationCheck && item.commandOutputRef?.attemptId === props.w.runtimeAttemptId && (state === "passed" || state === "failed")
        ? { name: item.verificationCheck, outcome: state, detail: "", source: "worker" } : null;
      return { item, edit, check };
    }).filter(row => row.edit || row.check);
  });
  const reportedEdits = createMemo(() => {
    const shown = new Set(steps().map(row => row.edit?.path));
    return result()?.edits?.filter(row => !shown.has(row.path)) ?? [];
  });
  return <>
    <Show when={next()}><button type="button" class="lnk attempt-earlier" disabled={reading()} onClick={() => void more()}>{reading() ? "Loading earlier activity…" : error() ? "Retry earlier activity" : "Show earlier activity"}</button></Show>
    <Show when={error()}><div role="alert" class="cap st-warn">{error()}</div></Show>
    <Keyed each={steps()} by={row => String(row.item.sequence)}>{row => <>
      <Show when={row().edit}>{edit => <RecordedEditStep path={edit().path} label={edit().label} failed={edit().failed}
        editRef={row().item.kind === "edit" && row().item.diff && props.w.runtimeAttemptId ? { eventId: row().item.sequence, attemptId: props.w.runtimeAttemptId } : viewOfActivity(row().item).detail?.callId ? { callId: viewOfActivity(row().item).detail!.callId! } : undefined}
        add={edit().diff?.add} del={edit().diff?.del} lines={edit().diff?.lines} taskId={props.w.taskId} state={props.state}
        stateKey={props.scope + ":edit:" + row().item.sequence} />}</Show>
      <Show when={row().check}>{check => <VerificationStep activity={row().item} check={check()} taskId={props.w.taskId}
        state={props.state} stateKey={props.scope + ":check:" + row().item.sequence} />}</Show>
    </>}</Keyed>
    <For each={reportedEdits()}>{row => <RecordedEditStep path={row.path} label="Reported edit" add={row.add} del={row.del}
      taskId={props.w.taskId} state={props.state} stateKey={props.scope + ":reported:" + row.path} />}</For>
    <Show when={result()?.summary || result()?.reportId}><div class="attempt-report">
      <Show when={result()?.summary}>{summary => <ResultText breaks text={summary()} />}</Show>
      <Show when={result()?.reportId}>{id => <ReportLink class="lnk" id={id()} caption="Open final report" button />}</Show>
    </div></Show>
    <Show when={!steps().length && !reportedEdits().length && !result()?.summary && !result()?.reportId}>
      <p class="attempt-empty">{next() ? "No edits, checks or report on this page." : "No edits, checks or report recorded."}</p>
    </Show>
  </>;
}

export function ConversationAttempt(props: { row: Dispatch; worker?: Worker; machine: string; taskId: string; now: number; state: OpenState }) {
  const ws = useWs();
  const routes = useTaskRoutes(() => ({ machine: props.machine, id: props.taskId }));
  const w = () => props.worker;
  const name = () => workerLabel(w() ?? {role: props.row.roleLabel ?? "Worker"});
  const attempt = () => w()?.attempt;
  const route = () => ws.route(props.row.route ?? null);
  const suffix = () => (attempt()?.of ?? 0) > 1 || (attempt()?.n ?? 0) > 1 ? ", attempt " + attempt()!.n : "";
  const face = () => {
    const worker = w();
    const terminal = props.row.terminalStatus;
    if (terminal === "interrupted") return { label: "Interrupted", tone: "st-idle" };
    if (terminal && (worker?.stale || terminal !== worker?.status)) return workerFace(terminal);
    if (!worker || worker.stale) return { label: "Status unavailable", tone: "st-idle" };
    if (worker.result?.objectiveStatus === "partial") return { label: "Partially delivered", tone: "st-warn" };
    return workerState(worker);
  };
  const timing = () => {
    const elapsed = w() && duration(elapsedOf(w()!, props.now));
    const start = props.row.at == null ? "" : clock(props.row.at);
    return elapsed || start;
  };
  const open = () => props.state.is(props.row.id);
  const toggle = () => props.state.toggle(props.row.id);
  return <ActivityDisclosure class="conversation-attempt" workerId={props.row.workerId} label={name() + " attempt"}
    name={name() + suffix()} to={w() ? routes.workers(props.row.workerId) : undefined} route={route()} status={face().label} tone={face().tone}
    time={timing()} open={open()} toggle={toggle}>
    <Show when={props.row.terminalReason}>{reason => <p class="attempt-empty">{props.row.terminalStatus === "interrupted" && reason() === "native_task_interrupted" ? "The owner paused the task" : plainReason(reason())}</p>}</Show>
    <Show when={w()} fallback={<p class="attempt-empty">This attempt’s details are unavailable in the current worker list.</p>}>
      {worker => <AttemptEvidence w={worker()} state={props.state} scope={props.row.id} />}
    </Show>
  </ActivityDisclosure>;
}

/** Runtime verification is a task-level event with its own run id. Keep every observed command attempt in recorded order. */
export function ConversationVerification(props: { row: Extract<TimelineEntry, {kind: "runtime_verification"}>; commands: Activity[]; taskId: string; state: OpenState }) {
  const items = createMemo(() => props.commands.filter(item => item.verificationRun === props.row.runId && item.command));
  const status = () => {
    const n = items().length;
    return n ? n + (n === 1 ? " command recorded" : " commands recorded") : "Start recorded";
  };
  return <ActivityDisclosure class="conversation-verification" label="Verification run" name="Runtime verification"
    status={status()} time={props.row.at == null ? undefined : clock(props.row.at)} open={props.state.is(props.row.id)} toggle={() => props.state.toggle(props.row.id)}>
    <For each={items()} fallback={<p class="attempt-empty">Command details are unavailable for this run.</p>}>{item => {
      const c = item.command!;
      const skipped = c.exit === null && c.reason === "native_verification_sandbox_unavailable";
      const check: Check = { name: item.text, outcome: skipped ? "not_run" : c.state === "passed" || c.state === "failed" ? c.state : "unverified",
        running: c.state === "running", source: "runtime", detail: c.reason || (c.state === "stopped" ? "Stopped" : ""), exitCode: c.exit ?? undefined };
      return <VerificationStep activity={item} check={check} taskId={props.taskId} state={props.state} stateKey={props.row.id + ":command:" + item.sequence} />;
    }}</For>
  </ActivityDisclosure>;
}

function ActivityDisclosure(props: { class: string; workerId?: string; label: string; name: string; to?: Route; route?: string | null;
  status: string; tone?: string; time?: string; open: boolean; toggle: () => void; children: JSX.Element }) {
  const bodyId = createUniqueId();
  let trigger: HTMLButtonElement | undefined;
  return <article class={props.class} data-worker-id={props.workerId} aria-label={props.label}
    on:keydown={event => {
      if (event.key !== "Escape" || !props.open || event.defaultPrevented || (event.target as Element).closest("dialog,[popover]")) return;
      event.stopPropagation(); event.preventDefault(); props.toggle(); trigger?.focus({ preventScroll: true });
    }}>
    <div class="attempt-head">
      <button ref={trigger} type="button" class="attempt-toggle" aria-label={(props.open ? "Hide" : "Show") + " activity for " + props.name}
        aria-expanded={props.open} aria-controls={bodyId} onClick={props.toggle}><I n={props.open ? "chevron-down" : "chevron-right"} s={14} /></button>
      <div class="attempt-caption">
        <Show when={props.to} fallback={<span class="attempt-name">{props.name}</span>}>{to => <A class="attempt-worker-link" to={to()}>{props.name}</A>}</Show>
        <Show when={props.route}>{route => <span class="attempt-route">{route()}</span>}</Show>
        <span class={"attempt-state " + (props.tone ?? "")}>{props.status}</span>
        <Show when={props.time}>{time => <span class="attempt-duration tnum">{time()}</span>}</Show>
      </div>
    </div>
    <div id={bodyId} hidden={!props.open}><Show when={props.open}><div class="attempt-evidence">{props.children}</div></Show></div>
  </article>;
}
