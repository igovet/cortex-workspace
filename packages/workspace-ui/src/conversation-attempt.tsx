import { createEffect, createMemo, createSignal, createUniqueId, on, onCleanup, onMount, untrack, For, Show, type JSX } from "solid-js";
import type { Activity, Check, TimelineEntry, VerificationRunSummary, Worker } from "@cortex/workspace-domain";
import { useWs } from "./ctx";
import { RecordedEditStep, VerificationStep, type OpenState } from "./feed";
import { A, I, Keyed } from "./kit";
import { ReportLink } from "./report-links";
import { LoadingStrip } from "./skeleton";
import { withoutDisclosure } from "./result-disclosure";
import { ResultText } from "./result-text";
import type { Route } from "./router";
import { dispatchFace, dispatchReason, duration, elapsedOf, transientWait, workerLabel, workerState } from "./session-model";
import { createPersisting } from "./transient-face";
import { clock } from "./selectors";
import { useTaskRoutes } from "./task-place";
import { editCounts, isHiddenActivity, oneRowPerCall, stepFailed, viewOfActivity } from "./tool-names";

/** A dispatch younger than this rises into the card when it appears. */
const ENTER_WINDOW_MS = 10_000;
type Dispatch = Extract<TimelineEntry, { kind: "worker_attempt" }>;

function editOf(item: Activity) {
  if (item.kind !== "edit" && item.kind !== "tool" || isHiddenActivity(item)) return null;
  const view = viewOfActivity(item);
  if (view.kind !== "edit" && view.detail?.kind !== "edit" && item.kind !== "edit") return null;
  const path = view.detail?.path || item.code;
  if (!path) return null;
  const diff = (view.detail && editCounts(view.detail)) || item.diff;
  const failed = stepFailed(item);
  const label = failed ? "Edit" : item.kind === "edit" && ["Edited", "Deleted", "Created directory"].includes(item.text) ? item.text
    : view.detail?.status === "completed" ? "Edited" : "Edit";
  return { path, label, diff, failed };
}

const READ_CACHE_LIMIT = 24;
type CachedRead = { version: string; value: unknown };
const readCaches = new WeakMap<object, Map<string, CachedRead>>();

/**
 * Owned by the expanded body: it mounts on expand and is disposed on collapse, so a collapsed block holds no data, no timer and no
 * subscription. Keep the last snapshot on refresh and discard late replies on close. A small per-store cache keyed by `cacheKey`
 * and stamped with `version` makes re-expanding an unchanged block instant; a running block still re-reads.
 */
export function createActivityRead<T>(read: () => Promise<T>, live: () => boolean, version: () => unknown, cacheKey?: () => string | undefined) {
  const ws = useWs();
  const cache = (() => { let c = readCaches.get(ws.store); if (!c) readCaches.set(ws.store, c = new Map()); return c; })();
  const stamp = () => { try { return JSON.stringify(version()) ?? ""; } catch { return ""; } };
  const [detail, setDetail] = createSignal<T>();
  const [error, setError] = createSignal(false);
  let disposed = false, reading = false, queued = false;
  const key = cacheKey?.();
  const hit = key === undefined ? undefined : cache.get(key);
  const fresh = !!hit && hit.version === stamp();
  if (hit) { cache.delete(key!); cache.set(key!, hit); setDetail(() => hit.value as T); }
  const load = async (afterCurrent = false) => {
    if (disposed) return;
    if (reading) { queued ||= afterCurrent; return; }
    reading = true;
    setError(false);
    const at = stamp();
    try {
      const value = await read();
      if (!disposed) {
        setDetail(() => value);
        if (key !== undefined) {
          cache.delete(key); cache.set(key, { version: at, value });
          while (cache.size > READ_CACHE_LIMIT) cache.delete(cache.keys().next().value!);
        }
      }
    } catch { if (!disposed) setError(true); }
    finally {
      reading = false;
      if (queued) { queued = false; void load(); }
    }
  };
  onMount(() => {
    if (!fresh || live()) void load();
    const timer = setInterval(() => { if (live() && !error()) void load(); }, 4000);
    onCleanup(() => clearInterval(timer));
  });
  createEffect(on(version, () => void load(true), { defer: true }));
  onCleanup(() => { disposed = true; });
  return { detail, error, load };
}

export function ActivityRead<T>(props: { label?: string; failure?: string; read: ReturnType<typeof createActivityRead<T>>; children: (value: () => NonNullable<T>) => JSX.Element }) {
  return <>
    <Show when={props.read.error()}>
      <div role="alert" class="attempt-empty">{props.failure ?? "Activity could not be loaded."} <button type="button" class="lnk" onClick={() => void props.read.load()}>Retry</button></div>
    </Show>
    <Show when={props.read.detail()} fallback={<Show when={!props.read.error()}><LoadingStrip label={props.label ?? "Loading recorded activity…"} /></Show>}>
      {props.children}
    </Show>
  </>;
}

function DeferredAttempt(props: { row: Dispatch; taskId: string; worker?: Worker; state: OpenState }) {
  const ws = useWs();
  const read = createActivityRead(async () => {
    const worker = await ws.store.readWorkerAttempt!(props.taskId, props.row.workerId, props.row.attemptId);
    if (!worker || worker.id !== props.row.workerId || worker.taskId !== props.taskId || worker.runtimeAttemptId !== props.row.attemptId)
      throw new Error("Worker attempt unavailable.");
    return worker;
  }, () => props.worker?.status === "working" || props.worker?.status === "waiting_you",
    () => props.worker?.status ?? props.row.terminalStatus,
    () => JSON.stringify(["attempt", props.taskId, props.row.workerId, props.row.attemptId]));
  return <ActivityRead read={read}>{worker => <AttemptEvidence w={worker()} state={props.state} scope={props.row.id} />}</ActivityRead>;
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
  let disposed = false;
  onCleanup(() => { disposed = true; });
  const more = async () => {
    const current = next();
    if (!current || reading()) return;
    setReading(true); setError("");
    try {
      const page = await ws.store.readWorkerActivity(props.w.taskId, props.w.id, current, props.w.runtimeAttemptId);
      if (disposed) return;
      if (page.activityCursor && (current === page.activityCursor || seen.has(page.activityCursor))) throw new Error();
      seen.add(current);
      setOlder(rows => [...page.activity, ...rows]);
      setCursor(page.activityCursor ?? null);
    } catch { if (!disposed) setError("Earlier activity could not be loaded."); }
    finally { if (!disposed) setReading(false); }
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
    <Show when={result()?.blockerDetail}>{detail => <div class="attempt-report"><ResultText breaks text={detail()} /></div>}</Show>
    <Show when={result()?.summary || result()?.reportId}><div class="attempt-report">
      <Show when={result()?.summary ? withoutDisclosure(result()!.summary) : ""}>{summary => <ResultText breaks text={summary()} />}</Show>
      <Show when={result()?.reportId}>{id => <ReportLink class="lnk" id={id()} caption="Open final report" button />}</Show>
    </div></Show>
    <Show when={!steps().length && !reportedEdits().length && !result()?.summary && !result()?.reportId && !result()?.blockerDetail}>
      <p class="attempt-empty">{next() ? "No edits, checks or report on this page." : "No edits, checks or report recorded."}</p>
    </Show>
  </>;
}

type AttemptProps = { row: Dispatch; worker?: Worker; archived: boolean; machine: string; taskId: string; now: number; state: OpenState };

/** Whether the worker's row says what it is doing right now, on a line of its own under the row. */
const doingNow = (w: Worker | undefined) => w?.status === "working" && !w.stale ? (w.now ?? "").trim() : "";

/**
 * Workers dispatched together for one step: one card, one row per worker, and the working ones say what they do on one fixed line.
 * A row keeps its place and height when its state changes; only its words and colour do.
 */
export function ConversationTeam(props: { rows: Dispatch[]; worker: (row: Dispatch) => Worker | undefined; archived: (row: Dispatch) => boolean; machine: string; taskId: string; now: number; state: OpenState }) {
  const working = () => props.rows.filter(row => props.worker(row)?.status === "working").length;
  // A dispatch recorded just now comes in with a short rise; rows already in the history are simply there.
  const fresh = (row: Dispatch) => row.at != null && Date.now() - Number(new Date(row.at)) < ENTER_WINDOW_MS;
  return <section class="conversation-team" aria-label="Team" data-enter={props.rows.some(fresh) ? "" : undefined}>
    <header class="team-head"><span class="team-title">Workers</span><span class="team-count tnum">{props.rows.length} {props.rows.length === 1 ? "worker" : "workers"}</span>
      <span class="team-working tnum">{working() ? working() + " working" : "none working"}</span></header>
    <Keyed each={props.rows} by={row => row.id}>{row => <ConversationAttempt row={row()} worker={props.worker(row())} archived={props.archived(row())} machine={props.machine}
      taskId={props.taskId} now={props.now} state={props.state} team enter={fresh(untrack(row))} />}</Keyed>
  </section>;
}

export function ConversationAttempt(props: AttemptProps & { team?: boolean; enter?: boolean }) {
  const ws = useWs();
  const routes = useTaskRoutes(() => ({ machine: props.machine, id: props.taskId }));
  const w = () => props.worker;
  const name = () => workerLabel(w() ?? {role: props.row.roleLabel ?? "Worker"});
  const attempt = () => w()?.attempt;
  const route = () => ws.route(props.row.route ?? null);
  const suffix = () => (attempt()?.of ?? 0) > 1 || (attempt()?.n ?? 0) > 1 ? ", attempt " + attempt()!.n : "";
  // A passing wait (capacity, slot, memory, provider) is shown only once it has lasted; until then the row keeps its usual state.
  const waiting = createPersisting(() => !!w() && !!transientWait(w()!));
  const face = () => {
    const worker = w();
    const terminal = props.row.terminalStatus;
    if (!worker || worker.stale || (terminal && terminal !== worker.status)) return dispatchFace(props.row);
    if (worker.result?.objectiveStatus === "partial") return { label: "Partially delivered", tone: "st-warn" };
    return workerState(worker, !waiting());
  };
  const timing = () => {
    const elapsed = w() && duration(elapsedOf(w()!, props.now));
    const start = props.row.at == null ? "" : clock(props.row.at);
    return elapsed || start;
  };
  // A row that has said what it does keeps its line while it works, so it never jumps; one that has nothing to say takes no height.
  const [hadDoing, setHadDoing] = createSignal(false);
  createEffect(() => { if (props.team && doingNow(w())) setHadDoing(true); });
  const open = () => props.state.is(props.row.id);
  const toggle = () => props.state.toggle(props.row.id);
  return <ActivityDisclosure class={props.enter ? "conversation-attempt attempt-enter" : "conversation-attempt"} workerId={props.row.workerId} label={name() + " attempt"}
    name={name() + suffix()} to={w() || props.archived ? routes.workers(props.row.workerId) : undefined} route={route()} status={face().label} tone={face().tone}
    time={timing()} open={open()} toggle={toggle} doing={props.team ? doingNow(w()) : undefined} reserveDoing={props.team && w()?.status === "working" && (!!doingNow(w()) || hadDoing())}>
    <Show when={dispatchReason(props.row)}>{reason => <p class="attempt-empty">{reason()}</p>}</Show>
    <Show when={ws.store.readWorkerAttempt && (w()?.activityDeferred || props.archived && !w())} fallback={<Show when={w()} fallback={<p class="attempt-empty">{props.archived ? <A class="lnk" to={routes.workers(props.row.workerId)}>Open worker activity</A> : "This attempt’s details are unavailable in the current worker list."}</p>}>
      {worker => <AttemptEvidence w={worker()} state={props.state} scope={props.row.id} />}
    </Show>}>
      <DeferredAttempt row={props.row} taskId={props.taskId} worker={w()} state={props.state} />
    </Show>
  </ActivityDisclosure>;
}

/** Runtime verification is a task-level event with its own run id. Keep every observed command attempt in recorded order. */
export function ConversationVerification(props: { row: {id: string; runId: string | null; at?: number}; commands: Activity[]; summary?: VerificationRunSummary; taskId: string; state: OpenState }) {
  const items = createMemo(() => props.commands.filter(item => (item.verificationRun ?? null) === props.row.runId && item.command));
  const status = () => {
    const n = props.summary?.count ?? items().length;
    return n ? n + (n === 1 ? " command recorded" : " commands recorded") : "Start recorded";
  };
  return <ActivityDisclosure class="conversation-verification" label="Verification run" name="Runtime verification"
    status={status()} time={props.row.at == null ? undefined : clock(props.row.at)} open={props.state.is(props.row.id)} toggle={() => props.state.toggle(props.row.id)}>
    <Show when={props.summary} fallback={<VerificationCommands items={items()} taskId={props.taskId} scope={props.row.id} state={props.state} />}>
      {summary => <DeferredVerification summary={summary()} taskId={props.taskId} scope={props.row.id} state={props.state} />}
    </Show>
  </ActivityDisclosure>;
}

function DeferredVerification(props: {summary: VerificationRunSummary; taskId: string; scope: string; state: OpenState}) {
  const ws = useWs();
  const fetchPage = (cursor?: string) => ws.store.readVerificationRun!(props.taskId, props.summary.runId, cursor);
  const read = createActivityRead(() => fetchPage(), () => props.summary.state === "running",
    () => JSON.stringify([props.summary.count, props.summary.state]),
    () => JSON.stringify(["verification", props.taskId, props.summary.runId]));
  const [pages, setPages] = createSignal<Activity[]>([]);
  const [cursor, setCursor] = createSignal<string | null>();
  const next = () => cursor() === undefined ? read.detail()?.nextCursor : cursor();
  const [busy, setBusy] = createSignal(false), [error, setError] = createSignal(false);
  const visited = new Set<string>();
  let disposed = false;
  onCleanup(() => { disposed = true; });
  const more = async () => {
    const current = next();
    if (!current || busy()) return;
    setBusy(true); setError(false);
    try {
      const page = await fetchPage(current);
      if (disposed) return;
      if (page.nextCursor && (page.nextCursor === current || visited.has(page.nextCursor))) throw new Error("Repeated cursor.");
      visited.add(current);
      setPages(rows => [...rows, ...page.commands]);
      setCursor(page.nextCursor);
    } catch { if (!disposed) setError(true); }
    finally { if (!disposed) setBusy(false); }
  };
  const items = createMemo(() => [...new Map([...pages(), ...(read.detail()?.commands ?? [])].map(item => [item.sequence, item])).values()]
    .sort((a, b) => (a.at ?? 0) - (b.at ?? 0) || a.sequence - b.sequence));
  return <ActivityRead read={read}>{() => <>
    <VerificationCommands items={items()} taskId={props.taskId} scope={props.scope} state={props.state} />
    <Show when={next()}><button type="button" class="lnk attempt-earlier" disabled={busy()} onClick={() => void more()}>
      {busy() ? "Loading more commands…" : error() ? "Retry loading commands" : "Show more commands"}
    </button></Show>
    <Show when={error()}><div role="alert" class="attempt-empty">More commands could not be loaded.</div></Show>
  </>}</ActivityRead>;
}

function VerificationCommands(props: {items: Activity[]; taskId: string; scope: string; state: OpenState}) {
  return <Show when={props.items.length} fallback={<p class="attempt-empty">Command details are unavailable for this run.</p>}><Keyed each={props.items} by={item => String(item.sequence)}>{item => {
      const c = () => item().command!;
      const check = (): Check => {
        const { exit, reason, state } = c();
        return { name: item().text, outcome: exit === null && reason === "native_verification_sandbox_unavailable" ? "not_run"
          : state === "passed" || state === "failed" ? state : "unverified", running: state === "running",
          source: "runtime", detail: reason || (state === "stopped" ? "Stopped" : ""), exitCode: exit ?? undefined };
      };
      return <VerificationStep activity={item()} check={check()} taskId={props.taskId} state={props.state} stateKey={props.scope + ":command:" + item().sequence} />;
    }}</Keyed></Show>;
}

export function ActivityDisclosure(props: { class: string; workerId?: string; label: string; name: string; to?: Route; route?: string | null;
  status: string; tone?: string; time?: string; open: boolean; toggle: () => void; doing?: string; reserveDoing?: boolean; children: JSX.Element }) {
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
        <Show when={props.route}>{route => <span class="attempt-route" data-tooltip={route()}>{route()}</span>}</Show>
        <span class={"attempt-state " + (props.tone ?? "")} data-tooltip={props.status}>{props.status}</span>
        <span class="attempt-duration tnum">{props.time}</span>
      </div>
    </div>
    <Show when={props.reserveDoing}><p class="attempt-doing" aria-live="off">{props.doing}</p></Show>
    <div id={bodyId} hidden={!props.open}><Show when={props.open}><div class="attempt-evidence">{props.children}</div></Show></div>
  </article>;
}
