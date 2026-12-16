import { ProjectCiEvidence } from "./project-release";
import { keepScroll } from "./keep-scroll";
import { ReleaseChecks } from "./release-qualification";
import { createEffect, createMemo, createResource, createSignal, For, Match, on, onCleanup, onMount, Show, Switch, useContext, type Accessor, type JSX } from "solid-js";
import { capabilityOf, FEATURES, isAnswered, isOpen, type Activity, type CommandReceipt, type Decision, type OwnerHoldAction, type TimelineEntry, type Worker } from "@cortex/workspace-domain";
import { CodeView } from "./code";
import { archiveRow, daysLeft } from "./archive-model";
import { ResultChat, type ResultChatTarget } from "./result-questions";
import { AttachChips, Composer, TaskAttachments } from "./composer";
import { questionCopy } from "./copy";
import { useWs } from "./ctx";
import { Confirmed, createBodyMark, createTicker, ScreenActive } from "./freshness";
import { Capped } from "./windowed";
import { A, closePop, Count, createFollow, I, Keyed, LazyDetails, Modal, Pop, useWantOverview } from "./kit";
import { ConflictPanel, ReadyPanel } from "./merge";
import { Answered, QuestionForm, type Ask, type AskAnswer } from "./questions";
import { taskDraftScope } from "./local-drafts";
import { ChangesPanel, ResultCard, type ChangesViewState } from "./review";
import { PreviousResult } from "./previous-result";
import { Action, ActionBar, Page, StatusLane, Whole, type StripItem } from "./layout";
import { TaskActions, TaskWorkDetails, taskWhyId, titleBlock } from "./task-chrome";
import { inConflict, mergeControls, repoOf, sentence, stale, taskCheckout } from "./review-model";
import type { Route } from "./router";
import { EXTERNAL_STOP_DETAIL_DELAY, EXTERNAL_STOP_LABEL, stoppingForExternalClose, ANSWERED_TEXT, age, attemptsSpentOn, automaticFinishTarget, clock, finishHandoff, humanStatus, ownerHold, queuedSquash, queuedSquashLine, releasedSquash, replanStopping, reviewDeadEnd, sprintRoute, stopReason, type OwnerHold } from "./selectors";
import { inTask, plainReason } from "./status-text";
import { externalExitDetail, dispatchFace, dispatchReason, runtimeMergeNotice, attemptsByNode, closeBlocked, contextOf, coordinatorLine, duration, elapsedOf, isFinished, messageDelivery, reviewLine, workersOutcome, phases, resumeState, sessionModel, taskSettings, tokens, unconfirmedState, verificationFace, workerLabel, workerState, workingNow, actorWorking, actorLine, type SessionModel } from "./session-model";
import { externalWaiters, stateChip } from "./session-model";
import { ComposerStatus, stateWords, type ComposerStatusProps, type StatusTone } from "./composer-status";
import { until } from "./external-wait-model";
import { CORTEX, ExternalWaitLine, Pill, StopCommand, VERIFICATION, WorkerPane, type StreamMemory } from "./worker";
import { TaskOwnerActions } from "./owner-actions";
import { SpendLine } from "./task-spend";
import { createOpenState, Fold, TextSteps } from "./feed";
import { ActivityRead, ConversationAttempt, ConversationTeam, ConversationVerification } from "./conversation-attempt";
import { groupTeams } from "./team-runs";
import { createPersisting, createSteady } from "./transient-face";
import "./conversation.css";

import { ResultText, resultPreview } from "./result-text";
import { ReportReader } from "./report-dialog";
import { exactReportId, ReportLink } from "./report-links";
import { ResultLink, ResultScope } from "./result-links";
import { CopySource, MessageTools } from "./message-copy";
import { SentMessages } from "./sent";
import { viewOfText } from "./tool-names";
import { shownFold } from "./port/history";
import { usePlanningSprint, useTaskRoutes } from "./task-place";
import { conversationReadOf, createFirstView, orderedConversationOf, type FirstRead } from "./first-view";
import { EdgeStrip, ReserveSkeleton, FirstViewNotice, LoadingStrip, Skeleton, unreachable } from "./skeleton";
import { firstCard, revealDecision, revealIntent, revealKey, settleReveal } from "./reveal-intent";
import { createEdgeApproach, nearEdge, nearEnd } from "./edge-pager";
/** How long a boundary still unread waits before it is asked for again (doubling up to the cap), and how many times in a row (failed reads, reads that added nothing). */
const RETRY_MS = 700, RETRY_CAP = 3000, RETRY_MOST = 4, RETRY_IDLE = 40;
import { createRowSlots, sameItems } from "./row-slots";
import { watchArrivals } from "./arrival";
import { createHistoryWindow, historyPosition, saveHistoryPosition, type HistoryPosition } from "./history-window";
import { SideChat } from "./side-chat";
import { taskAt, hasTaskPanelDestination, WorkDock, workDockId, dockPeek } from "./work-dock";
import type { Ws } from "./ctx";

/** The link leads away from where the reader is only when the newest row is not already on screen. */
export function coordinatorLinkVisible(atTail: boolean, newerQuestion: boolean, viewportHeight: number, rowOutside: boolean, tailRowShown = false) {
  return !atTail && !tailRowShown && !newerQuestion && viewportHeight > 0 && rowOutside;
}

export function newerRuntimeQuestion(items: string[], indexed: Map<string, TimelineEntry>, id: string, asks: Decision[]) {
  const coordinatorIndex = items.indexOf(id), coordinator = indexed.get(id);
  return asks.some(ask => {
    if (ask.from.trim() !== "runtime") return false;
    const questionIndex = items.findIndex(key => {
      const entry = indexed.get(key);
      return entry?.kind === "decision" && entry.decisionId === ask.id;
    });
    if (questionIndex >= 0 && coordinatorIndex >= 0) return questionIndex > coordinatorIndex;
    return coordinator?.kind !== "cortex" || coordinator.at == null || ask.at == null || ask.at > coordinator.at;
  });
}

type TaskRoute = Extract<Route, { name: "task" }>;
const useTicker = () => {
  const ws = useWs();
  const [now, setNow] = createSignal(ws.store.clock());
  createTicker(() => setNow(ws.store.clock()), 1000);
  return now;
};

/** What the task is doing, in words. No percentage is made up: a phase or the last recorded fact, and the plan's real count. */
export function progressLine(m: SessionModel, includePlan = true) {
  if (m.view.unknown) return "Last recorded activity";
  if (stoppingForExternalClose(m.view.task)) return EXTERNAL_STOP_LABEL;
  const now = phases(m).find(p => p.state === "now")?.label.replace(/\s+\d+\/\d+$/, "");
  const plan = includePlan && m.planRevision !== undefined && m.planTotal ? `${m.planDone} of ${m.planTotal} steps done` : "";
  return [now ?? m.view.fact.text, plan].filter(Boolean).join(", ");
}

/** Why a recorded result is not offered as the current one right now, or null when it is. */
function resultHeld(m: SessionModel, pending: boolean): string | null {
  if (m.view.task.closedAs === "unconfirmed") return "The task was closed without verification";
  if (m.mode === "offline" || m.mode === "unconfirmed") return "State needs confirmation";
  if (pending || m.open.length > 0) return "A decision is pending";
  if (m.mode === "stopping") return "The stop is not confirmed yet";
  // Only work that runs says so. A task held for the owner's message (an interrupted turn, a stop) runs nothing.
  if (workingNow(m)) return "Work is running";
  if (m.view.waitFact) return m.view.waitFact.text;
  if (m.mode === "live") return "Waiting for your message";
  return null;
}

/** A step the runtime took on the task's behalf (a merge handed to the coordinator), as one quiet line in the conversation. */
export const RuntimeNotice = (props: { text: string; at: number | null }) =>
  <div class="answered" data-runtime-notice><I n="merge" s={14} /><span>{props.text}</span><Show when={props.at !== null}><span class="faint">{clock(props.at!)}</span></Show></div>;

export function ConversationReply(props: { text: string; at?: number | null; latest?: boolean; children?: JSX.Element }) {
  return <div class="conversation-reply" classList={{ "conversation-reply-latest": props.latest }}>
    <div class="conversation-author">Coordinator<Show when={props.at != null}><time datetime={new Date(props.at!).toISOString()}>{clock(props.at!)}</time></Show></div>
    <div class="ai"><ResultText breaks text={props.text} />{props.children}</div>
    <MessageTools text={props.text} />
  </div>;
}

function Brief(props: { m: SessionModel; active: boolean }) {
  const ws = useWs();
  const t = () => props.m.view.task;
  const s = () => props.m.session;
  const request = createMemo(() => {
    const { id, projectId, sourceVersion, descriptionPreview, executionId } = t();
    if (!props.active || descriptionPreview === undefined) return false;
    // Once started, the saved description no longer changes with runtime state.
    const expectedVersion = executionId ? undefined : sourceVersion;
    return { id, projectId, expectedVersion, key: JSON.stringify([projectId, id, executionId, expectedVersion]) };
  }, false, { equals: (a, b) => a === false || b === false ? a === b : a.key === b.key });
  const [detail, { refetch }] = createResource(request, async ({ id, projectId, expectedVersion, key }) => ({
    key, text: await ws.store.readTaskDescription(projectId, id, expectedVersion).catch(() => null),
  }));
  const currentDetail = () => {
    const asked = request(), result = detail();
    return asked && result?.key === asked.key ? result : undefined;
  };
  const full = () => t().descriptionPreview === undefined ? t().description : currentDetail()?.text;
  // Above a conversation read only in part, the description stays where it is while earlier rows are put below it: the
  // reading position holds on what the reader looks at, not on this.
  return <div class="brief" data-follow-skip={s().historyEarlier ? "" : undefined}>
    <div class="brief-body">
      <Show when={t().descriptionPreview !== undefined} fallback={<ResultText breaks bareNames text={t().description} />}>
        <Show when={full()} fallback={<>
          <Show when={t().descriptionPreview}><p class="ws-saved-description">{t().descriptionPreview}…</p></Show>
          <Show when={detail.loading || currentDetail()?.text !== null}
            fallback={<div role="alert">The full description could not be read. <button class="btn btn-sm" onClick={() => refetch()}>Retry</button></div>}>
            <div role="status">Reading the full description…</div>
          </Show>
        </>}>
          {text => <div class="ws-saved-description">{text()}</div>}
        </Show>
      </Show>
      <TaskAttachments taskId={t().id} />
    </div>
    <div class="meta">
      <Show when={s().createdAt !== null}><span>Created {clock(s().createdAt)}</span></Show>
      <Show when={s().base}>{b => <span>Base <span class="mono">{b().branch}</span> at <span class="mono">{b().commit}</span></span>}</Show>
      <Show when={ws.t("sessionBadge")}><span>{ws.t("sessionBadge")}</span></Show>
      <Show when={t().titleState === "pending" && ws.store.mode === "demo"}><span>Naming…</span></Show>
      <Show when={t().titleState === "failed"}><span class="st-warn">Title not generated</span></Show>
      <Show when={full()}>{text => <CopySource text={text()} />}</Show>
    </div>
  </div>;
}

type PlanNodeOf = NonNullable<SessionModel["session"]["plan"]>["nodes"][number];
const planWorker = (m: SessionModel, n: PlanNodeOf) => m.workers.find(w => w.id === n.workerId);
/** An accepted step remains done when its worker is absent from the live roster. */
function planStepFace(n: PlanNodeOf, w: Worker | undefined): { text: string; tone: string; icon: string; spin?: boolean } {
  if (n.completed) return { text: "Done", tone: "st-ok", icon: "check" };
  if (!w) return { text: "Pending", tone: "st-idle", icon: "hourglass" };
  const f = workerState(w);
  if (w.status === "completed" && f.tone === "st-ok")
    return n.completed === false ? { text: "Awaiting acceptance", tone: "st-idle", icon: "hourglass" } : { ...f, text: "Done" };
  if ((w.status === "pending" || w.status === "not_started") && !w.waitLabel && !w.resourceWait) return { ...f, text: "Pending" };
  return { ...f, text: w.status === "working" && f.spin ? "Running" : f.label };
}
const planProgress = (m: SessionModel) => `${m.planDone} of ${m.planTotal} done`;

function PlanStepLinks(props: { plan: PlanDetail; ids: string[]; onPick: (id: string, el: Element) => void; missing?: boolean }) {
  const steps = createMemo(() => new Map(props.plan.nodes.map((node, i) => [node.id, { number: i + 1, title: node.title }])));
  return <ul class="ws-plan-step-list"><For each={props.ids}>{id =>
    <Show when={steps().get(id)} fallback={props.missing ? <li><code>{id}</code></li> : undefined}>{step =>
      <li><button type="button" class="lnk ws-plan-step-link" onClick={e => props.onPick(id, e.currentTarget)}>
        <span class="tnum">Step {step().number}</span> · {step().title}
      </button></li>
    }</Show>
  }</For></ul>;
}

type PlanHistoryProps = { plan: PlanDetail; m: SessionModel; onPick: (id: string, el: Element) => void };

function PlanHistory(props: PlanHistoryProps) {
  const identity = createMemo(() => JSON.stringify([props.m.view.id, props.m.view.task.executionId, props.plan.revision, props.plan.version]));
  return <Show when={props.plan.history?.length}>
    <Show when={identity()} keyed>{_identity => <PlanHistoryPages {...props} />}</Show>
  </Show>;
}

function PlanHistoryPages(props: PlanHistoryProps) {
  const { readTaskPlan } = useWs().store;
  const [tail, setTail] = createSignal<Pick<PlanDetail, "history" | "historyCursor" | "historyMore">>();
  const [loading, setLoading] = createSignal(false);
  const [failed, setFailed] = createSignal(false);
  const changes = createMemo(() => [...(props.plan.history ?? []), ...(tail()?.history ?? [])]);
  const more = () => (tail() ?? props.plan).historyMore === true;
  const cursor = () => (tail() ?? props.plan).historyCursor;
  let disposed = false;
  onCleanup(() => { disposed = true; });
  const available = () => more() && Number.isSafeInteger(cursor()) && !!readTaskPlan;
  const older = async () => {
    const before = cursor(), { revision, version } = props.plan;
    if (loading() || !available() || before === undefined || !readTaskPlan) return;
    setLoading(true);
    setFailed(false);
    try {
      const page = await readTaskPlan(props.m.view.id, before);
      if (disposed) return;
      const rows = page?.history;
      const ordered = rows?.every(({id}, i, all) => id !== undefined && Number.isSafeInteger(id) && id > 0
        && id < (i === 0 ? before : all[i - 1].id!));
      const next = page?.historyCursor;
      if (!page || page.revision !== revision || page.version !== version || !rows?.length || !ordered
        || (page.historyMore ? next !== rows.at(-1)?.id : next !== undefined))
        throw new Error("Plan history changed.");
      setTail({ history: [...(tail()?.history ?? []), ...rows], historyCursor: next, historyMore: page.historyMore });
    } catch {
      if (!disposed) setFailed(true);
    } finally {
      if (!disposed) setLoading(false);
    }
  };
  return <LazyDetails class="ws-plan-history" summary={<summary>Plan history <span class="tnum muted">({changes().length}{more() ? "+" : ""})</span></summary>}>
      <ol class="ws-plan-changes"><For each={changes()}>{change => {
        const added = () => change.added.filter(id => props.plan.nodes.some(n => n.id === id));
        return <li>
          <strong>{briefLine(change.reason, 180)}</strong>
          <Show when={change.removed.length}><div class="muted">Removed pending steps</div>
            <ul class="ws-plan-step-list"><For each={change.removed}>{title => <li>{briefLine(title, 140)}</li>}</For></ul>
          </Show>
          <Show when={added().length}><div class="muted">Added steps</div><PlanStepLinks plan={props.plan} ids={added()} onPick={props.onPick} /></Show>
        </li>;
      }}</For></ol>
      <Show when={available() || tail()}>
        <div class="ws-plan-history-more">
          <Show when={failed()}><p role="alert">Older changes could not be loaded.</p></Show>
          <ActionBar>
            <Action type="button" class="btn-sm" why={loading() ? "Loading older changes…" : !more() ? "All changes shown" : undefined} onClick={() => void older()}>
              Show older changes
            </Action>
          </ActionBar>
        </div>
      </Show>
      <Show when={more() && !available()}><p class="ws-plan-note">Showing the latest {changes().length} changes</p></Show>
  </LazyDetails>;
}

function PlanWait(props: { m: SessionModel }) {
  const wait = () => props.m.view.waitFact;
  return <Show when={wait()}>{fact =>
    <p class="ws-plan-wait"><I n={fact().icon ?? "hourglass"} s={14} />{fact().text}</p>
  }</Show>;
}

/**
 * One plan step in full: its whole objective, scope, dependencies, state and the worker's result. Nothing here is clipped; the
 * dialog body scrolls for a long objective and its text can be selected and copied.
 */
function PlanStepReader(props: { m: SessionModel; nodeId?: string; onPick: (id: string) => void; onClose: () => void }) {
  const plan = () => props.m.session.plan;
  const index = () => plan()?.nodes.findIndex(n => n.id === props.nodeId) ?? -1;
  const node = () => plan()?.nodes[index()];
  const worker = () => { const n = node(); return n ? planWorker(props.m, n) : undefined; };
  const face = () => planStepFace(node()!, worker());
  const result = () => { const w = worker(); return w && isFinished(w) ? w.result?.summary?.trim() : undefined; };
  const reportId = () => {
    const id = node()?.reportId ?? worker()?.result?.reportId;
    return id && exactReportId.test(id) ? id : undefined;
  };
  const followUps = () => plan()?.nodes.filter(n => n.repairOf?.includes(props.nodeId ?? "")).map(n => n.id) ?? [];
  return <Modal open={!!node()} onClose={props.onClose} label="Plan step" class="ws-report-reader ws-plan-step-reader">
    <div class="dlg-h"><h2>Step {index() + 1}</h2><button class="ib" aria-label="Close plan step" onClick={() => props.onClose()}><I n="x" /></button></div>
    <div class="dlg-b ws-plan-step">
      <Show when={node()}>{n => <>
        <div class="ws-plan-step-meta">
          <span class={`st ${face().tone}`}><I n={face().icon} s={14} class={face().spin ? "spin" : undefined} />{face().text}</span>
          <span class="who">{workerLabel({ role: n().who, roleLabel: n().roleLabel ?? worker()?.roleLabel })}</span>
        </div>
        <section class="ws-plan-step-sec" aria-label="Objective"><h3 class="ws-plan-step-h">Objective</h3>
          <div class="ws-plan-step-objective"><ResultText breaks text={n().title} /></div></section>
        <Show when={n().scope?.length}><section class="ws-plan-step-sec" aria-label="Scope"><h3 class="ws-plan-step-h">Scope</h3>
          <ul class="ws-plan-step-list"><For each={n().scope}>{path => <li><code>{path}</code></li>}</For></ul></section></Show>
        <Show when={n().dependencies?.length}><section class="ws-plan-step-sec" aria-label="Depends on"><h3 class="ws-plan-step-h">Depends on</h3>
          <PlanStepLinks plan={plan()!} ids={n().dependencies!} onPick={props.onPick} missing /></section></Show>
        <Show when={n().reason}>{reason => <section class="ws-plan-step-sec" aria-label="Reason"><h3 class="ws-plan-step-h">Reason</h3>
          <ResultText breaks text={reason()} /></section>}</Show>
        <Show when={n().repairOf?.length}><section class="ws-plan-step-sec" aria-label="Repairs"><h3 class="ws-plan-step-h">Repairs</h3>
          <PlanStepLinks plan={plan()!} ids={n().repairOf!} onPick={props.onPick} missing /></section></Show>
        <Show when={followUps().length}><section class="ws-plan-step-sec" aria-label="Follow-up steps"><h3 class="ws-plan-step-h">Follow-up steps</h3>
          <PlanStepLinks plan={plan()!} ids={followUps()} onPick={props.onPick} /></section></Show>
        <Show when={reportId()}>{id => <section class="ws-plan-step-sec" aria-label="Report"><h3 class="ws-plan-step-h">Report</h3>
          <ReportLink id={id()} caption="Open report" /></section>}</Show>
        <Show when={result()}>{text => <section class="ws-plan-step-sec" aria-label="Result"><h3 class="ws-plan-step-h">Result</h3>
          <ResultText breaks text={text()} /></section>}</Show>
      </>}</Show>
    </div>
  </Modal>;
}

type PlanDetail = NonNullable<SessionModel["session"]["plan"]>;
const withPlan = (m: SessionModel, plan: PlanDetail): SessionModel => ({ ...m, session: { ...m.session, plan } });

/** The visible task's popup and conversation fold share one read of the current plan. */
function createPlanRead(model: Accessor<SessionModel | null>, active: Accessor<boolean>) {
  const { readTaskPlan } = useWs().store;
  const key = createMemo(() => {
    const m = active() ? model() : null;
    const summary = m?.view.task.workerPlanSummary;
    if (!m || !summary) return;
    const { id, task, machine } = m.view;
    const version = summary.version ?? [summary.done, summary.total, m.workers.filter(w => w.node && !w.stale).map(w => w.id).sort()];
    return JSON.stringify([machine.id, id, task.executionId, summary.revision, version]);
  });
  const [detail, setDetail] = createSignal<{ key: string; plan?: PlanDetail }>();
  const [retry, setRetry] = createSignal(0);
  createEffect(on([key, retry], ([current]) => {
    setDetail(undefined);
    if (!current) return;
    const { id, task } = model()!.view;
    const { revision, version } = task.workerPlanSummary!;
    let disposed = false;
    onCleanup(() => { disposed = true; });
    const read = async () => {
      try {
        const plan = await readTaskPlan?.(id);
        if (!plan || plan.revision !== revision || (version !== undefined && (plan.version === undefined || plan.version < version)))
          throw new Error("Plan changed.");
        if (!disposed && key() === current) setDetail({ key: current, plan });
      } catch {
        if (!disposed && key() === current) setDetail({ key: current });
      }
    };
    void read();
  }));
  const current = () => { const result = detail(); return result?.key === key() ? result : undefined; };
  return { detail: () => current()?.plan, error: () => !!current() && !current()?.plan, load: async () => { setRetry(n => n + 1); } };
}

type PlanReadState = ReturnType<typeof createPlanRead>;

function PlanRead(props: { m: SessionModel; read: PlanReadState; children: (plan: Accessor<PlanDetail>) => JSX.Element }) {
  return <Show when={props.m.view.task.workerPlanSummary} fallback={<Show when={props.m.session.plan}>{props.children}</Show>}>
    <ActivityRead read={props.read} label="Loading plan…" failure="Plan could not be loaded.">{props.children}</ActivityRead>
  </Show>;
}

function Plan(props: { m: SessionModel; read: PlanReadState }) {
  return <PlanRead m={props.m} read={props.read}>{plan => <PlanBody m={withPlan(props.m, plan())} />}</PlanRead>;
}

function PlanBody(props: { m: SessionModel }) {
  const plan = () => props.m.session.plan!;
  const [detail, setDetail] = createSignal<string>();
  return <div class="surface">
    <PlanWait m={props.m} />
    <Show when={plan().note}><p class="ws-plan-note">{plan().note}</p></Show>
    <div class="ws-plan-scroll"><For each={plan().nodes}>{n => {
      const worker = () => planWorker(props.m, n);
      const f = () => planStepFace(n, worker());
      const long = () => n.title.length > 160;
      return <button type="button" class="node ws-plan-node" aria-haspopup="dialog" onClick={() => setDetail(n.id)}>
        <span class="ws-plan-meta">
          <span class={`st ${f().tone}`}><I n={f().icon} s={14} class={f().spin ? "spin" : undefined} />{f().text}</span>
          <span class="who">{workerLabel({ role: n.who, roleLabel: n.roleLabel ?? worker()?.roleLabel })}</span>
        </span>
        <span class="ws-plan-objective">{long() ? briefLine(n.title, 160) : n.title}</span>
        <Show when={long()}><span class="lnk ws-plan-toggle">Show full objective</span></Show>
      </button>;
    }}</For></div>
    <PlanHistory plan={plan()} m={props.m} onPick={id => setDetail(id)} />
    <PlanStepReader m={props.m} nodeId={detail()} onPick={setDetail} onClose={() => setDetail(undefined)} />
  </div>;
}

/**
 * The task plan, kept with the conversation instead of the Work details panel: a compact button in the bar just above the
 * composer, so it never covers a message or the Latest control, reads "done N of M". It opens a list of the steps with their
 * state; a step opens its full detail.
 */
function PlanMenu(props: { m: SessionModel; read: PlanReadState }) {
  const menu = () => `m-plan-${props.m.view.id}`;
  const [detail, setDetail] = createSignal<{ nodeId: string; plan: PlanDetail }>();
  let trigger: HTMLButtonElement | undefined;
  const summary = () => `Plan, ${planProgress(props.m)}`;
  const version = () => props.m.view.task.workerPlanSummary?.version ?? props.m.session.plan?.version;
  const current = (plan: PlanDetail) => {
    const expected = version();
    return plan.revision === props.m.planRevision
      && (expected === undefined || (plan.version !== undefined && plan.version >= expected))
      && (!props.m.view.task.workerPlanSummary || props.read.detail() === plan);
  };
  // Focus returns to the plan button, which stays in place, when the step dialog closes.
  const open = (nodeId: string, plan: PlanDetail, el: Element) => {
    if (!current(plan)) return;
    setDetail({ nodeId, plan });
    trigger?.focus({ preventScroll: true });
    closePop(el);
  };
  createEffect(on([() => props.m.view.id, () => props.m.view.task.executionId, () => props.m.planRevision], () => setDetail(undefined), { defer: true }));
  createEffect(() => {
    const step = detail();
    if (step && !current(step.plan)) setDetail(undefined);
  });
  return <>
    <button type="button" ref={trigger} class="btn btn-sm ws-plan-fab" popovertarget={menu()} aria-haspopup="dialog" aria-label={summary()} data-tooltip={summary()}>
      <I n="list-check" s={14} /><span class="ws-plan-fab-label">Plan</span><span class="tnum ws-plan-fab-count">{props.m.planDone}/{props.m.planTotal}</span>
    </button>
    <Pop lazy id={menu()} class="pop-up ws-plan-pop" align="up" label="Task plan">
      <div class="wt-h"><I n="list" s={14} class="faint" />Plan<span class="r tnum">{planProgress(props.m)}</span></div>
      <PlanWait m={props.m} />
      <PlanRead m={props.m} read={props.read}>{plan => <>
      <Show when={plan().note}><p class="ws-plan-pop-note">{plan().note}</p></Show>
      <ol class="ws-plan-pop-list"><For each={plan().nodes}>{(n, i) => {
        const f = () => planStepFace(n, planWorker(props.m, n));
        return <li><button type="button" class="ws-plan-pop-step" aria-haspopup="dialog" onClick={e => open(n.id, plan(), e.currentTarget)}>
          <span class="ws-plan-pop-number tnum" aria-hidden="true">{i() + 1}</span>
          <span class="ws-plan-pop-title">{briefLine(n.title, 140)}</span>
          <span class={`st ${f().tone}`}><I n={f().icon} s={12} class={f().spin ? "spin" : undefined} />{f().text}</span>
        </button></li>;
      }}</For></ol>
      <PlanHistory plan={plan()} m={props.m} onPick={(id, el) => open(id, plan(), el)} />
      </>}</PlanRead>
    </Pop>
    <Show when={detail()}>{step => <PlanStepReader m={withPlan(props.m, step().plan)} nodeId={step().nodeId}
      onPick={nodeId => setDetail({ ...step(), nodeId })} onClose={() => setDetail(undefined)} />}</Show>
  </>;
}

function WorkerRow(props: { w: Worker; now: number; selected: boolean; onPick: (el: Element) => void }) {
  const ws = useWs();
  const f = () => workerState(props.w);
  const goal = () => props.w.waitsFor ? `Waits for ${props.w.waitsFor}` : props.w.now ?? props.w.goal;
  return <button class="wrow" role="tab" aria-selected={props.selected ? "true" : "false"} onClick={e => props.onPick(e.currentTarget)}>
    <I n={f().icon} class={`${f().spin ? "spin " : ""}${f().tone === "st-idle" ? "faint" : f().tone}`} />
    <span class="trunc"><span class="role">{workerLabel(props.w)}</span><br /><span class="goal">{goal()}</span></span>
    <span class={`route${props.w.route ? "" : " faint"}`}>{ws.route(props.w.route)}</span><span class={`st ${f().tone}`}>{f().label}</span><span class="el">{duration(elapsedOf(props.w, props.now))}</span>
  </button>;
}

/** One clean line of a worker's brief: Markdown entities decoded, whitespace folded, cut with an ellipsis. The full text stays behind an explicit expand. */
export const briefLine = (text: string, max = 80) => {
  const s = resultPreview(text).replace(/\s+/g, " ").trim();
  return s.length > max ? `${s.slice(0, max - 1).trimEnd()}…` : s;
};

/**
 * Narrow layouts pick the worker whose activity shows from this list: a button that opens a sheet (full width at the bottom on a
 * phone, a compact popover on desktop) in place of a native select, whose dialog printed every worker's whole brief. Each row
 * reads role label, state, one clipped line, route and elapsed time; the full brief opens only on request.
 */
function WorkerPicker(props: { m: SessionModel; now: number; pick: string; onPick: (key: string) => void }) {
  const ws = useWs();
  const menu = () => `m-worker-pick-${props.m.view.id}`;
  const verification = () => verificationFace(props.m);
  const current = () => props.pick === CORTEX ? "Coordinator" : props.pick === VERIFICATION ? "Runtime verification" : (() => { const w = props.m.workers.find(x => x.id === props.pick); return w ? workerLabel(w) : props.m.archivedDispatches.get(props.pick)?.roleLabel ?? "Worker"; })();
  const choose = (key: string, el: Element) => { closePop(el); props.onPick(key); };
  const Row = (p: { key: string; icon: string; spin?: boolean; tone: string; title: string; state: string; line?: string; route?: string | null; elapsed?: string; brief?: string }) => <li class="wp-item">
    <button type="button" class="wp-open" data-worker={p.key} aria-current={props.pick === p.key ? "true" : undefined} aria-label={`${p.title}, ${p.state}. Open its activity`} onClick={e => choose(p.key, e.currentTarget)}>
      <I n={p.icon} s={14} class={`${p.spin ? "spin " : ""}${p.tone === "st-idle" ? "faint" : p.tone}`} />
      <span class="wp-text"><span class="wp-l1"><span class="wp-role">{p.title}</span><span class={`st ${p.tone}`}>{p.state}</span></span>
        <Show when={p.line}><span class="wp-line">{p.line}</span></Show>
        <span class="wp-meta"><Show when={p.route}><span class="route">{p.route}</span></Show><Show when={p.elapsed}><span class="el">{p.elapsed}</span></Show></span></span>
      <Show when={props.pick === p.key}><I n="check" s={14} class="wp-on" /></Show>
    </button>
    <Show when={p.brief && p.brief.trim().length > (p.line?.length ?? 0)}><LazyDetails class="wp-brief" summary={<summary>Full brief</summary>}><div class="wp-brief-text">{p.brief}</div></LazyDetails></Show>
  </li>;
  return <div class="ws-worker-picker">
    <button type="button" class="btn ws-worker-picker-btn" popovertarget={menu()} aria-haspopup="dialog" aria-label={`Worker: ${current()}. Change`}>
      <I n="users" s={14} /><span class="wp-cur trunc">{current()}</span><I n="chevron-down" s={12} />
    </button>
    <Pop lazy id={menu()} class="ws-worker-pop" label="Choose a worker" ref={el => { el.dataset.sheetSnaps = ""; el.addEventListener("toggle", e => { if ((e as ToggleEvent).newState === "open") el.querySelector("[aria-current]")?.scrollIntoView?.({ block: "nearest" }); }); }}>
      <div class="wp-h"><span>Workers</span><button type="button" class="ib" popovertarget={menu()} popovertargetaction="hide" aria-label="Close workers"><I n="x" s={14} /></button></div>
      <ul class="wp-list" aria-label="Workers">
        <Capped each={props.m.workers.map(w => w.id)} keep={id => id === props.pick} noun="workers">{id => <Show when={props.m.workers.find(w => w.id === id)}>{w => {
          const f = () => workerState(w());
          return <Row key={id} icon={f().icon} spin={f().spin} tone={f().tone} title={workerLabel(w())} state={f().label}
            line={briefLine(w().waitsFor ? `Waits for ${w().waitsFor}` : isFinished(w()) ? (w().result?.summary ?? w().goal) : (w().now ?? w().goal))}
            route={ws.route(w().route)} elapsed={duration(elapsedOf(w(), props.now))} brief={w().goal} />;
        }}</Show>}</Capped>
        <Capped each={[...props.m.archivedDispatches.values()].reverse()} keep={row => row.workerId === props.pick} noun="recorded attempts">{row =>
          <Row key={row.workerId} icon={dispatchFace(row).icon} tone={dispatchFace(row).tone}
            title={row.roleLabel ?? "Worker"} state={dispatchFace(row).label} line={dispatchReason(row)}
            route={ws.route(row.route ?? null)} elapsed={row.at == null ? undefined : clock(row.at)} />}
        </Capped>
        <Row key={VERIFICATION} icon={verification().icon} spin={verification().spin} tone={verification().tone} title="Runtime verification" state={verification().label} line="Automatic, not a worker" />
      </ul>
    </Pop>
  </div>;
}

/** The words of a capsule whose worker has an open question or permission for the owner. */
export const OWNER_WAIT_WORDS = "waiting for you";
/** The open owner decision (question or permission) that belongs to this worker, if any: its row reads "Waiting for you" then. */
export const openDecisionOf = (open: Decision[], workerId: string): Decision | undefined => open.find(d => d.workerId === workerId && !d.suspended && !d.held);
/** The words of a capsule whose worker's question the owner just answered, while the view still waits for the projection to confirm it. */
export const ANSWER_SENT_WORDS = "answer sent";
/** This worker's decision whose answer the service acknowledged and the projection on screen has not confirmed yet. */
export const sentDecisionOf = (decisions: Decision[], workerId: string): Decision | undefined => decisions.find(d => d.workerId === workerId && d.sent && !d.held);

/** The worker the team bar names first: the newest one at work, else the newest current one still active (a confirmed state
 *  before an unconfirmed one), else the newest one. A worker of an earlier plan version or attempt is never named while the
 *  current one waits a moment between its steps. */
const currentWorker = (w: Worker) => !w.stale && !w.superseded && w.replacedIn === undefined;
const reportingWork = (w: Worker) => currentWorker(w) && !w.waitsFor && workerState(w).spin === true;
export const leadWorker = (m: SessionModel): Worker | undefined => m.running.find(reportingWork)
  ?? m.active.find(w => currentWorker(w) && w.status !== "unknown") ?? m.active.find(currentWorker)
  ?? m.workers.find(w => currentWorker(w) && !isFinished(w)) ?? m.workers.find(isFinished) ?? m.workers[0];

/**
 * The task's lead worker and the control for the full team and plan, outside the scrolling feed.
 * Sprint planning keeps its own Workers view and menu.
 */
function TeamBar(props: { m: SessionModel; planRead: PlanReadState; questionWaiting: boolean; now: number; pick: string; onPick: (key: string) => void }) {
  const ws = useWs();
  const menu = () => `m-team-${props.m.view.id}`;
  const planning = usePlanningSprint();
  const dockOpen = () => { const route = ws.router.route(); return route.name === "task" && route.tab === "workers"; };
  const ids = createMemo(() => props.m.workers.map(w => w.id), undefined, { equals: (a, b) => a.length === b.length && a.every((id, i) => id === b[i]) });
  const worker = (id: string) => props.m.workers.find(w => w.id === id);
  const leadId = createMemo(() => leadWorker(props.m)?.id);
  const lead = () => { const id = leadId(); return id === undefined ? undefined : worker(id); };
  const where = () => { const c = props.m.view.task.checkout; return c.kind === "worktree" ? "Same worktree" : "Project folder"; };
  const working = createMemo(() => props.m.running.filter(reportingWork).length);
  const others = () => Math.max(0, working() - 1);
  const inProgress = () => props.m.workers.some(w => !isFinished(w));
  const teamCount = () => inProgress() ? `${working()} of ${props.m.workers.length}` : workersOutcome(props.m.workers, 0).replace(/^0 active, /, "");
  const teamSummary = () => `Workers: ${teamCount()}${inProgress() ? " working" : ""}`;
  const hasWorkers = () => ids().length > 0;
  const hasPlan = () => props.m.planRevision !== undefined && props.m.planTotal > 0;
  const menuLabel = () => hasWorkers() ? "All workers" : "Task plan";
  const menuIcon = () => hasWorkers() ? "users" : "list-check";
  const [stopping, setStopping] = createSignal<{ worker: Worker; item: Activity } | null>(null);
  const runningCommand = (w: Worker) => w.status === "working" ? w.activity.find(a => a.command?.state === "running") : undefined;
  const pick = (id: string, el: Element) => { closePop(el); props.onPick(id); };
  const routes = useTaskRoutes(() => ({ machine: props.m.view.machine.id, id: props.m.view.id }));
  const phone = () => ws.shell.kind === "phone";
  // The capsule above the input: the lead worker while one is at work, otherwise the coordinator's own state.
  const liveStatus = (): ComposerStatusProps | undefined => {
    if (stoppingForExternalClose(props.m.view.task)) return { tone: "waiting", who: "Cortex", what: EXTERNAL_STOP_LABEL };
    if (props.questionWaiting) return { tone: "waiting", who: planning() ? "Planner" : "Coordinator", what: "waiting for your answer" };
    const w = props.m.view.workerAdmissionPending ? undefined : lead();
    if (w && !isFinished(w)) {
      const f = workerState(w);
      const wait = w.externalWait?.open && !w.externalWait.historical ? w.externalWait : undefined;
      const asking = openDecisionOf(props.m.open, w.id), sent = !asking && sentDecisionOf(props.m.session.decisions, w.id);
      const tone: StatusTone = asking ? "waiting" : sent ? "idle" : wait ? "external" : f.tone === "st-run" ? "working" : f.tone === "st-bad" ? "error" : f.tone === "st-warn" ? "waiting" : w.status === "paused" ? "paused" : f.spin ? "working" : "idle";
      const next = wait?.nextCheck != null ? `next check ${until(wait.nextCheck, props.now)}` : undefined;
      const spent = duration(elapsedOf(w, props.now));
      return { tone, who: workerLabel(w), what: asking ? OWNER_WAIT_WORDS : sent ? ANSWER_SENT_WORDS : stateWords(f.label), time: next ?? (spent || undefined), objective: [w.waitsFor ? `Waits for ${w.waitsFor}.` : w.now, w.goal].filter((x, i, all) => x && all.indexOf(x) === i).join(" \u2014 "), leadLabel: `${workerLabel(w)}, ${f.label}. Open its activity`, onLead: el => pick(w.id, el) };
    }
    const who = planning() ? "Planner" : "Coordinator", c = stateChip(props.m);
    if (isAnswered(props.m.view.task)) return { tone: "answered", who, what: ANSWERED_TEXT };
    if (props.m.view.task.status === "paused") return { tone: "paused", who: "Paused", what: `last step: ${w ? workerLabel(w) : who}` };
    if (c.tone === "st-bad") return { tone: "error", who, what: stateWords(c.text) };
    if (c.tone === "st-run") return { tone: "working", who, what: planning() ? "planning" : "working" };
    if (c.tone === "st-warn") return { tone: "waiting", who, what: stateWords(c.next ? `${c.text}, ${c.next.toLowerCase()}` : c.text) };
    if (w) { const f = workerState(w); return { tone: "idle", who: workerLabel(w), what: stateWords(f.label), objective: w.goal, leadLabel: `${workerLabel(w)}, ${f.label}. Open its activity`, onLead: el => pick(w.id, el) }; }
  };
  // A capsule that would come and go within a moment is not drawn, and one drawn stays; its slot keeps its height meanwhile.
  const status = createSteady(liveStatus, { showAfter: 250 });
  const counters = () => <>
    <Show when={hasPlan() && !planning()}><PlanMenu m={props.m} read={props.planRead} /></Show>
    <Show when={hasWorkers() || (planning() && hasPlan())}><button type="button" class="btn btn-sm ws-team-all"
      popovertarget={planning() ? menu() : undefined} aria-haspopup={planning() ? "dialog" : undefined}
      aria-controls={planning() ? undefined : workDockId(props.m.view.id)}
      aria-expanded={planning() ? undefined : dockOpen()} aria-label={menuLabel()} aria-description={hasWorkers() ? teamSummary() : undefined} data-tooltip={hasWorkers() ? teamSummary() : undefined}
      onClick={() => { if (!planning()) ws.go(routes.workers()); }}>
      <I n={menuIcon()} s={14} /><Show when={hasWorkers()} fallback={<span>Plan</span>}><span class="tnum"><span class="ws-sr">Workers: </span>{teamCount()}<Show when={inProgress()}><span class="ws-sr"> working</span></Show></span></Show><Show when={planning()}><I n="chevron-down" s={12} /></Show>
    </button></Show>
  </>;
  return <div class="mc-status-slot" data-active={["done", "closed_unverified", "failed", "cancelled"].includes(props.m.view.task.status) ? undefined : ""}><Show when={status() || hasWorkers() || hasPlan()}>
    <Show when={status()} fallback={<div class="mc-status"><div class="mc-status-pill" role="group" aria-label={hasWorkers() ? "Workers now" : "Plan controls"}><div class="mc-status-counters">{counters()}</div></div></div>}>{st =>
      <ComposerStatus {...st()} phone={phone()} label={hasWorkers() ? "Workers now" : "Plan controls"} counters={counters()} />}</Show>
    <Show when={planning()}><Pop lazy id={menu()} class="pop-up ws-team-pop" align="right" label={menuLabel()}>
      <div class="wt-h"><I n={menuIcon()} s={14} class="faint" />{hasWorkers() ? "Workers" : "Task plan"}<span class="r">{where()}<Show when={props.m.view.task.checkout.branch}>, <span class="mono">{props.m.view.task.checkout.branch}</span></Show></span></div>
      <Show when={hasPlan()}>
        <LazyDetails class="ws-team-plan" open summary={<summary><I n="list" s={14} class="faint" />Plan<span class="r">{planProgress(props.m)}</span></summary>}><Plan m={props.m} read={props.planRead} /></LazyDetails>
      </Show>
      <Show when={hasWorkers()}>
        <div class="ws-team-list" role="tablist" aria-orientation="vertical" aria-label="Workers">
          <Capped each={ids()} keep={id => id === props.pick} noun="workers">{id => <Show when={worker(id)}>{w => <>
            <WorkerRow w={w()} now={props.now} selected={props.pick === id} onPick={el => pick(id, el)} />
            <Show when={runningCommand(w())}>{c => <div class="wexp"><div class="cmd"><I n="terminal" s={12} class="faint" /><code>{c().text}</code><span class="st st-run"><I n="loader" s={12} class="spin" />Running</span>
              <button class="btn btn-sm" {...ws.needs("stop_command")} onClick={e => { if (!ws.gate("stop_command")) { closePop(e.currentTarget); setStopping({ worker: w(), item: c() }); } }}>Stop…</button></div></div>}</Show>
          </>}</Show>}</Capped>
        </div>
        <div class="ws-team-foot"><A class="lnk" to={routes.workers()} onClick={e => closePop(e.currentTarget)}>Work details</A></div>
      </Show>
    </Pop>
    <StopCommand target={stopping()} onClose={() => setStopping(null)} /></Show>
  </Show></div>;
}

type DecisionResponse<A> =
  | { phase: "sending" | "recorded"; action: A }
  | { phase: "refused" | "uncertain"; action: A; message: string };

function decisionResponses<A>() {
  const [responses, setResponses] = createSignal(new Map<string, DecisionResponse<A>>());
  const remember = (key: string, response: DecisionResponse<A>) => setResponses(prior => new Map(prior).set(key, response));
  const send = (key: string, action: A, dispatch: () => Promise<CommandReceipt>) => {
    remember(key, { phase: "sending", action });
    void dispatch().then(receipt => {
      // A projection may have confirmed this response before its own reply arrived.
      if (responses().get(key)?.phase === "recorded") return;
      if (receipt.ok) remember(key, { phase: "recorded", action });
      else remember(key, { phase: receipt.outcome === "unknown_outcome" ? "uncertain" : "refused", action, message: receipt.message });
    }, () => {
      if (responses().get(key)?.phase !== "recorded") remember(key, { phase: "uncertain", action, message: "Could not confirm the response. It was not sent again." });
    });
  };
  return { get: (key: string) => responses().get(key), remember, send };
}

const decisionBlocked = (m: SessionModel, d: Decision) => d.unavailable ?? (d.suspended ? "Resume the task first" : undefined) ?? (m.mode === "paused" ? "Resume the task first" : m.mode === "live" ? undefined : "This task cannot take an answer now");

/** A permission asks one thing at a time. A settled decision reads as what was asked and what was said. */
function DecisionCard(props: { m: SessionModel; d: Decision; now: number; responses: ReturnType<typeof decisionResponses<string>> }) {
  const ws = useWs();
  // The card names the asking worker as the session names it (its role label), not the profile the request came under.
  const asker = () => {
    const w = props.d.workerId ? props.m.workers.find(x => x.id === props.d.workerId) : undefined;
    return w && props.d.from !== "coordinator" && props.d.from !== "runtime" ? workerLabel(w) : props.d.from;
  };
  const responses = props.responses;
  const key = () => {
    const { id, draftBinding: b, text, options } = props.d;
    return JSON.stringify([props.m.view.id, id, b?.executionId, b?.sessionId, b?.ownerEpoch, b?.requirementRevision, text, options]);
  };
  const response = () => responses.get(key());
  const blocked = () => {
    const r = response();
    return decisionBlocked(props.m, props.d) ?? ws.gate("answer_decision") ??
      (r?.phase === "sending" ? "Sending the answer…" : r?.phase === "uncertain" ? r.message : r?.phase === "recorded" ? "Answer recorded" : undefined);
  };
  const responseNote = () => {
    const r = response();
    return r?.phase === "refused" || r?.phase === "uncertain" ? <div class="cap st-bad ws-dc-note" role="alert">{r.message}</div>
      : r?.phase === "sending" ? <div class="cap muted ws-dc-note" role="status">Sending the answer…</div> : null;
  };
  // A runtime permission decision answers with one of its own two options; the label is the wire answer text.
  const option = (label: string) => props.d.options.find(o => o.label === label)?.optionId ?? null;
  const answer = (text: string, optionId: string | null, recorded: string = text) => {
    if (blocked()) return;
    const taskId = props.m.view.id, decisionId = props.d.id;
    responses.send(key(), recorded, () => ws.run({ type: "answer_decision", taskId, decisionId, answer: text, optionId, now: ws.store.clock() }));
  };
  const waited = () => props.d.at === null ? "" : `waiting ${age(props.d.at, props.now)}`;
  const p = () => props.d.permission;
  const closeWhy = () => response()?.phase === "sending" ? "Sending the answer…" : closeBlocked(props.m);
  // The task planning a sprint closes with its sprint's planning, never on its own.
  const planning = usePlanningSprint();
  return <Switch>
    {/* A withdrawn question reads as its one-line reason; one the runtime replaced says so, so two stops never read as two different reasons. */}
    <Match when={props.d.withdrawn && quietWithdrawn(props.d)}><div class="answered faint"><I n="x" s={14} /><span class="grow">{quietWithdrawn(props.d)}</span></div></Match>
    <Match when={props.d.withdrawn}><div class="answered"><I n="x" s={14} /><span class="grow">{withdrawnLine(props.d)}</span></div></Match>
    <Match when={props.d.answer}>{a => <Answered question={p() ? permissionLine(props.d) : props.d.text} description={props.d.description} headline={props.d.headline} topic={props.d.topic} options={props.d.kind === "question" ? props.d.options : undefined} answer={a().text} at={a().at} files={a().attachments} />}</Match>
    <Match when={props.m.view.task.closedAs === "unconfirmed"}>
      <div class="answered"><I n="eye" s={14} /><span class="grow">{p() ? permissionLine(props.d) : props.d.text}</span><span class="faint">Kept on record; no answer needed</span></div>
    </Match>
    <Match when={response()?.phase === "recorded" && response()}>{r => <Answered question={p() ? permissionLine(props.d) : props.d.text} answer={r().action} pending={false} />}</Match>
    <Match when={p()}>{perm => <div class="dc" id={`decision-${props.d.id}`} role="group" aria-label={`Permission asked by ${asker() ? roleDisplay(asker()!) : "a worker"}`}>
      <div class="dc-h"><I n="shield" s={14} />Permission<Show when={asker()}><span class="muted">Asked by {roleDisplay(asker()!)}</span></Show><span class="r">{waited()}</span></div>
      <div class="dc-q">{permissionLine({ ...props.d, from: asker() })}</div>
      <Show when={blocked() && props.m.mode === "paused"}><div class="cap muted ws-dc-note">Preserved while paused. Resume the task to answer.</div></Show>
      <Show when={taskProposal(perm().operation)} fallback={<>
        <dl class="kv ws-dc-kv">
          <dt>Operation</dt><dd>{OPERATION[perm().operation] ?? perm().operation}</dd>
          <Show when={perm().command} fallback={<><dt>Resource</dt><dd><PermissionPaths paths={perm().paths} /></dd></>}>
            <dt>Command</dt><dd><PermissionCommand text={perm().command!} /></dd>
            <Show when={perm().cwd}><dt>Directory</dt><dd class="mono">{perm().cwd}</dd></Show>
          </Show>
          <dt>Why</dt><dd>{permissionWhy(perm())}</dd>
          <Show when={perm().access}><dt>Mode</dt><dd>{accessName(perm().access)}</dd></Show>
        </dl>
        <div class="cap muted ws-dc-note">Allow once lets this worker continue this request under the shown access mode. It does not grant a standing permission.</div>
      </>}>
        <pre class="mono ws-task-proposal" aria-label="Exact task proposal" tabIndex={0}>{perm().why}</pre>
        <div class="cap muted ws-dc-note">Allow once approves these changes only. If the draft or sprint changes before saving, nothing is applied.</div>
      </Show>
      {responseNote()}
      <div class="ws-dc-acts">
        <button type="button" class="btn btn-line btn-sm" aria-disabled={blocked() ? "true" : undefined} data-why={blocked()} onClick={() => answer("Deny", option("Deny"), "Denied")}>Deny</button>
        <button type="button" class="btn btn-primary btn-sm" aria-disabled={blocked() ? "true" : undefined} data-why={blocked()} onClick={() => answer("Allow once", option("Allow once"), "Allowed once")}>Allow once</button>
        <Show when={props.m.view.task.status !== "done" && !props.m.view.unknown && !planning()}>
          <button type="button" class="btn btn-line btn-sm" aria-disabled={closeWhy() ? "true" : undefined} data-why={closeWhy() ?? undefined} {...ws.needs("close_task")} onClick={() => { if (!closeWhy()) ws.closeTask(props.m.view.id); }}>Close task…</button>
        </Show>
      </div>
    </div>}</Match>
    <Match when={true}><div class="dc" id={`decision-${props.d.id}`}>
      <div class="dc-h"><I n="shield" s={14} />Permission<span class="r">{waited()}</span></div>
      <div class="dc-q">{props.d.text}</div>
      <Show when={props.d.unavailable}><div class="cap st-warn ws-dc-note">{props.d.unavailable}</div></Show>
      <Show when={blocked() && props.m.mode === "paused"}><div class="cap muted ws-dc-note">Preserved while paused. Resume the task to answer.</div></Show>
      <dl class="kv ws-dc-kv"><dt>Effect</dt><dd>{props.d.effect}</dd><dt>Scope</dt><dd>{props.d.scope}</dd><dt>If you deny</dt><dd>{props.d.ifDenied}</dd></dl>
      {responseNote()}
      <div class="ws-dc-acts">
        <button class="btn btn-line btn-sm" aria-disabled={blocked() ? "true" : undefined} data-why={blocked()} onClick={() => answer("You denied this", null)}>Deny</button>
        <button class="btn btn-primary btn-sm" aria-disabled={blocked() ? "true" : undefined} data-why={blocked()} onClick={() => answer("You allowed once", null)}>Allow once</button>
      </div>
    </div></Match>
  </Switch>;
}

const OPERATION: Record<string, string> = { read: "read", write: "write", delete: "delete", run: "run", fetch: "fetch" };
const REASON: Record<string, string> = {
  outside_project: "It is outside the project.",
  credential: "It is credential or key material.",
  control: "It changes Git control files or engine settings.",
  deletion: "It deletes or moves files.",
  unresolvable_path: "Its path cannot be resolved.",
  network: "It fetches from the network.",
};
const accessName = (mode: string) => mode === "guarded" ? "Guarded" : mode === "development" ? "Development" : mode === "auto" ? "Auto" : mode;
const taskProposal = (operation: string) => operation === "workspace_task_create_propose" || operation === "workspace_task_edit_propose";
/** A worker role identifier read as a name: `code-reviewer` is "Code reviewer". Only the display changes; the wire identity stays. */
export const roleDisplay = (role: string) => { const words = role.replace(/^worker-/, "").split(/[-_\s]+/).filter(Boolean).join(" "); return words ? words.charAt(0).toUpperCase() + words.slice(1) : role; };
/** One line: who wants to do what to how many paths. */
export const permissionLine = (d: Decision) => {
  const p = d.permission;
  if (!p || taskProposal(p.operation)) return d.text;
  const what = OPERATION[p.operation] ?? "use";
  const where = p.paths.length === 0 ? "" : p.paths.length === 1 ? ` ${p.paths[0]}` : ` ${p.paths.length} paths`;
  return `${d.from ? roleDisplay(d.from) : "A worker"} wants to ${what}${where}`;
};
export const permissionWhy = (p: NonNullable<Decision["permission"]>) => p.why ? p.why : REASON[p.reason] ?? (p.reasonText ? `${p.reasonText.charAt(0).toUpperCase()}${p.reasonText.slice(1)}.` : "It is outside the usual bounds.");
/** A command line in monospace; a long one shows its start and folds the full text. */
function PermissionCommand(props: { text: string }) {
  const long = () => props.text.length > 240;
  return <Show when={long()} fallback={<code class="mono ws-perm-cmd">{props.text}</code>}>
    <code class="mono ws-perm-cmd">{props.text.slice(0, 240)}…</code>
    <details><summary>Full command</summary><pre class="mono ws-perm-cmd">{props.text}</pre></details>
  </Show>;
}
/** The exact paths; past three, the rest fold behind a count. */
function PermissionPaths(props: { paths: string[] }) {
  const shown = () => props.paths.slice(0, 3);
  const rest = () => props.paths.slice(3);
  return <Show when={props.paths.length > 0} fallback={<span class="muted">No path named</span>}>
    <ul class="ws-perm-paths"><For each={shown()}>{p => <li class="mono">{p}</li>}</For></ul>
    <Show when={rest().length > 0}><details><summary>{rest().length} more</summary><ul class="ws-perm-paths"><For each={rest()}>{p => <li class="mono">{p}</li>}</For></ul></details></Show>
  </Show>;
}

/** A question or batch of questions, with one button that sends all answers in the form. */
function Questions(props: { m: SessionModel; asks: Decision[]; now: number; onSubmitting: (ids: string[], submitted: boolean) => void }) {
  const ws = useWs();
  const decision = (ask: Ask) => props.asks.find(d => d.id === ask.id)!;
  const blocked = (ask: Ask) => {
    const d = decision(ask), copy = questionCopy(d.language);
    return d.unavailable ?? (d.suspended || props.m.mode === "paused" ? copy.resume : props.m.mode === "live" ? undefined : copy.blocked);
  };
  // The answer goes into the task's running session, whose model and effort are already chosen, so the form offers neither.
  // A sprint's planning task is answered through its sprint's planning, which keeps the sprint's state with the answer.
  const planning = usePlanningSprint();
  const send = (answers: AskAnswer[]) => {
    if (!answers.length || answers.some(a => blocked(a.ask))) return undefined;
    const [first] = answers;
    const batch = answers.length > 1 ? { answers: answers.map(a => ({ decisionId: a.ask.id, answer: a.text, optionId: a.optionId, attachments: a.attachments })) } : {};
    const sprint = planning();
    if (sprint) return ws.run({ type: "answer_planning", sprintId: sprint.id, decisionId: first.ask.id, answer: first.text, optionId: first.optionId, attachments: first.attachments, now: ws.store.clock(), ...batch });
    return ws.run({ type: "answer_decision", taskId: props.m.view.id, decisionId: first.ask.id, answer: first.text, optionId: first.optionId, attachments: first.attachments, now: ws.store.clock(), ...batch });
  };
  const asks = createMemo(() => props.asks.map(d => {
    const author = d.workerId && props.m.workers.find(w => w.id === d.workerId);
    return author && d.from !== "coordinator" && d.from !== "runtime" ? { ...d, from: workerLabel(author) } : d;
  }));
  return <QuestionForm asks={asks()} onSubmitting={props.onSubmitting} needs={planning() ? "answer_planning" : "answer_decision"} blocked={blocked} projectId={props.m.view.project.id}
    draftScope={taskDraftScope(props.m.view.task, props.m.view.machine.id)} onSend={send} waiting={ask => ask.at === null ? "" : questionCopy(ask.language).waiting(age(ask.at, props.now))}
    note={ask => <>
      <Show when={blocked(ask) && props.m.mode === "paused"}><div class="cap muted ws-dc-note">{questionCopy(ask.language).paused}</div></Show>
      <StopTargets m={props.m} d={decision(ask)} />
    </>} />;
}

/** The first line of a question: a runtime stop question's text starts with its reason. */
const firstLine = (text: string) => text.split("\n").map(l => l.trim()).find(Boolean) ?? text;
/** A runtime question the owner never answered and the runtime withdrew itself keeps only a quiet line, not its full text. */
export const quietWithdrawn = (d: Decision): string | null =>
  d.withdrawn && !d.answer && !d.replacedBy && d.from === "runtime"
    ? d.blocker === "task_stalled" ? "A question about a stalled step was withdrawn when work resumed" : "A question from the runtime was withdrawn"
    : null;
export const withdrawnLine = (d: Decision) => d.replacedBy ? `Replaced by the question below: ${d.headline ?? firstLine(d.text)}` : `Withdrawn: ${d.headline ?? firstLine(d.text)}`;

/** What the runtime's stop question names, as places to open: the task holding the files, the review report, the denied path. */
function StopTargets(props: { m: SessionModel; d: Decision }) {
  const machine = () => props.m.view.machine.id;
  const targets = createMemo(() => props.d.targets?.filter(t => t.kind !== "task" || t.taskId !== props.m.view.id));
  return <Show when={targets()?.length}><div class="ws-dc-acts ws-dc-targets">
    <For each={targets()}>{t => t.kind === "task"
      ? <A class="lnk" to={{ name: "task", machine: machine(), task: t.taskId }}><I n="external" s={12} /><span>Open task{t.title ? ` “${t.title}”` : ""}</span></A>
      : t.kind === "report"
      ? <ReportLink class="lnk" id={t.reportId} caption={t.role === "code-reviewer"
        ? "Open review findings"
        : "Open report"} />
      : <span class="cap muted"><I n="shield" s={12} />Writing denied by your rule: <code>{t.path}</code></span>}</For>
  </div></Show>;
}

/** Waiting for the owner with no card, or a conflict: still reads as a decision, with the way out on it. */
function Waiting(props: { m: SessionModel }) {
  const ws = useWs();
  const t = () => props.m.view.task;
  const conflict = (): Route => ({ name: "task", machine: props.m.view.machine.id, task: t().id, tab: "changes", sub: "conflict" });
  return <div class="dc dc-waiting" id="decision-issue">
    <div class="dc-h"><I n={t().conflict !== "none" ? "alert" : "pause"} s={14} />{t().conflict !== "none" ? "Conflict" : "Waiting for you"}</div>
    <div class="dc-q">{t().conflict !== "none" ? `Merge conflict with ${props.m.view.target}` : plainReason(t().issue, "Waiting for a decision")}</div>
    {/* A card's action bar, so a way out the machine does not offer says why beside it. */}
    <Show when={t().conflict === "none"}><p class="dc-note">{ws.store.can(capabilityOf("clear_issue"))
      ? "Decision details are not available yet. Use Answer in the task header to open the decision; if details are still loading, try again after the conversation refreshes."
      : "The question for this step is not available. Continue lets the agent decide the next step from the recorded state; nothing is repeated. Or close the task as is."}</p></Show>
    <ActionBar place="card">
      <Show when={t().conflict === "none"} fallback={<><A class="btn btn-line btn-sm" to={conflict()}>Open the conflict</A><Show when={ws.store.mode !== "real"}><button class="btn btn-primary btn-sm" {...ws.needs("resolve_with_cortex")} onClick={() => ws.open({ kind: "cortex", taskId: t().id })}>Resolve automatically…</button></Show></>}>
        {/* A way out this machine does not offer is not presented as one. */}
        <Show when={ws.store.can(capabilityOf("clear_issue"))} fallback={<>
          <button class="btn btn-primary btn-sm" {...ws.needs("retry_task")} onClick={e => void ws.busy(ws.run({ type: "retry_task", taskId: t().id, now: ws.store.clock() }), e.currentTarget)}>Continue</button>
          <button class="btn btn-line btn-sm" {...ws.needs("close_task")} aria-disabled={closeBlocked(props.m) ? "true" : undefined} data-why={closeBlocked(props.m) ?? undefined} onClick={() => { if (!closeBlocked(props.m)) ws.closeTask(t().id); }}>Close as is…</button>
        </>}>
          <button class="btn btn-line btn-sm" {...ws.needs("clear_issue")} onClick={() => ws.run({ type: "clear_issue", taskId: t().id })}>{ws.t("clearWait")}</button>
        </Show>
      </Show>
    </ActionBar>
  </div>;
}

/** What each owner action of a hold is called on its button. */
const HOLD_ACTION_LABEL: Record<OwnerHoldAction, string> = {
  allow_finish: "Allow Automatic to finish…", accept_result: "Accept with recorded checks…", allow_repair: "Let the agent fix it",
  allow_retries: "Allow more attempts", confirm_and_continue: "I checked it, continue", resume_task: "Resume", retry: "Try again",
  confirm_integration: "Review and confirm integration…", resolve_conflict: "Open the conflict", change_run_mode: "Open sprint settings",
  ask_agent: "Ask the agent to try again", close_as_is: "Close as is…",
};
const ASK_AGENT_TEXT = "Try again from the recorded state. Finish every unfinished or failed step of this task, obtain the required review and verification again, and publish a result.";

/**
 * The pinned decision of a held task, above the message box. It renders the service's decision alone (`ownerHold`): the
 * plain-language list of what is asked, the primary action that grants it so the queue finishes by itself, and the separate
 * Close as is… with its confirmation. It appears as soon as the hold arrives; an action that needs the result waits for it.
 * When the agent or the runtime acts next, it is one quiet line and asks nothing of the owner.
 */
export function OwnerHoldCard(props: { m: SessionModel; route: TaskRoute }) {
  const ws = useWs();
  const view = () => props.m.view;
  const hold = () => props.m.open.length || actorWorking(props.m) ? null : ownerHold(view());
  // allowedAt acknowledges the offer; it does not identify a different offer. The queue can
  // replace the actions under the same holdId (for example with Close only after a refused repair).
  const holdKey = (h: OwnerHold) => JSON.stringify([view().id, h.source, h.sprintId, h.holdId ?? view().task.executionId, h.code, h.reason, h.actions]);
  const responses = decisionResponses<OwnerHoldAction>();
  const response = (h: OwnerHold) => responses.get(holdKey(h));
  const recorded = (h: OwnerHold) => h.allowed || response(h)?.phase === "recorded";
  const error = (h: OwnerHold) => {
    const r = response(h);
    return r?.phase === "refused" || r?.phase === "uncertain" ? r.message : null;
  };
  createEffect(() => {
    const h = hold();
    if (h?.allowed && response(h)?.phase !== "recorded") responses.remember(holdKey(h), { phase: "recorded", action: "allow_repair" });
  });
  const title = (h: OwnerHold) => h.mode === "automatic" ? "Automatic needs your decision" : h.source === "queue" ? "The queue needs your decision" : "This task needs your decision";
  const offer = () => {
    const v = view(), r = v.task.result, branch = automaticFinishTarget(v);
    return v.sprint && r?.sourceVersion && branch !== undefined ? { sprintId: v.sprint.id, targetBranch: branch, sourceVersion: r.sourceVersion, digest: r.digest } : null;
  };
  const needsBranch = () => view().project.hasGit !== false && view().sprint && automaticFinishTarget(view()) === undefined;
  const loading = (a: OwnerHoldAction) => a === "allow_finish" ? (offer() ? null : view().project.hasGit === false ? "Waiting for the project folder result…" : "Waiting for the result and target branch…")
    : a === "accept_result" && !view().task.result ? "Loading the result…" : null;
  const why = (a: OwnerHoldAction, h: OwnerHold) => {
    const r = response(h);
    return recorded(h) ? "Response recorded" : r?.phase === "sending" ? "Sending your decision…"
      : r?.phase === "uncertain" || (r?.phase === "refused" && r.action === a) ? r.message
      : a === "close_as_is" ? closeBlocked(props.m) : loading(a);
  };
  const run = (a: OwnerHoldAction, h: OwnerHold, control: HTMLElement) => {
    const current = hold();
    if (!current || holdKey(current) !== holdKey(h) || why(a, current)) return;
    const id = view().id, now = ws.store.clock();
    const key = holdKey(h);
    const send = (command: Parameters<typeof ws.run>[0]) => responses.send(key, a, () => ws.busy(ws.run(command), control));
    const onRecorded = () => responses.remember(key, { phase: "recorded", action: a });
    switch (a) {
      case "allow_finish": { const o = offer(); if (o) ws.open({ kind: "accept", taskId: id, automaticFinish: o, onRecorded }); return; }
      case "accept_result": ws.open({ kind: "accept", taskId: id, onRecorded }); return;
      case "allow_repair": if (h.sprintId) send({ type: "allow_queue_repair", sprintId: h.sprintId, taskId: id, code: h.code, ...(h.holdId ? { holdId: h.holdId } : {}), now }); return;
      case "allow_retries": case "resume_task": send({ type: "continue_task", taskId: id, now }); return;
      case "confirm_and_continue": send({ type: "retry_task", taskId: id, now }); return;
      case "retry": if (h.sprintId) send({ type: "run_sprint", sprintId: h.sprintId, now }); return;
      case "ask_agent": send({ type: "request_changes", taskId: id, text: ASK_AGENT_TEXT, now }); return;
      case "close_as_is": ws.closeTask(id, undefined, receipt => {
        if (receipt.ok) onRecorded();
        else if (responses.get(key)?.phase !== "recorded") responses.remember(key, { phase: "refused", action: a, message: receipt.message });
      }); return;
      default: return;
    }
  };
  const link = (a: OwnerHoldAction): Route | null => {
    const r = props.route;
    if (a === "confirm_integration") return { name: "task", machine: r.machine, task: r.task, tab: "changes" };
    if (a === "resolve_conflict") return { name: "task", machine: r.machine, task: r.task, tab: "changes", sub: "conflict" };
    if (a === "change_run_mode" && view().sprint) return sprintRoute(r.machine, view().sprint!);
    return null;
  };
  const NEEDS: Partial<Record<OwnerHoldAction, Parameters<typeof ws.needs>[0]>> = {
    allow_finish: "accept_result", accept_result: "accept_result", allow_repair: "allow_queue_repair", allow_retries: "continue_task", resume_task: "continue_task",
    confirm_and_continue: "retry_task", retry: "run_sprint", ask_agent: "request_changes", close_as_is: "close_task",
  };
  const Action = (p: { a: OwnerHoldAction; h: OwnerHold; primary: boolean }) => {
    const cls = `btn ${p.primary ? "btn-primary" : "btn-line"} btn-sm`;
    const to = link(p.a);
    const needs = NEEDS[p.a];
    return to ? <A class={cls} to={to}>{HOLD_ACTION_LABEL[p.a]}</A>
      : <Show when={p.a === "allow_finish" && needsBranch() && view().sprint} fallback={
          <button class={cls} {...(needs ? ws.needs(needs) : {})} aria-disabled={why(p.a, p.h) ? "true" : undefined} data-why={why(p.a, p.h) ?? undefined}
            onClick={e => run(p.a, p.h, e.currentTarget)}>{HOLD_ACTION_LABEL[p.a]}</button>
        }>{sprint => <A class={cls} to={sprintRoute(props.route.machine, sprint())}>Choose a target branch</A>}</Show>;
  };
  return <Show when={hold()}>{h => <Show when={h().nextActor === "owner" && !recorded(h())} fallback={
    <div class="answered ws-hold-quiet" role="status"><I n="loader" s={14} /><span>{h().nextActor === "owner"
      ? h().allowed || response(h())?.action === "allow_repair" ? "You allowed this. The queue acts on it in its next step." : "Response recorded. Waiting for the task to update."
      : (h().nextActor === "agent" ? "The agent is fixing this: " : "This continues by itself: ") + sentence(inTask(humanStatus(h().reason)))}</span></div>}>
    <section class="chat-review-hold" aria-label="Your decision is needed"><div class="chat-review-box">
      <div class="chat-review-decision" role="status">
        <h3>{title(h())}</h3>
        <p class="chat-review-reason">{sentence(inTask(humanStatus(h().reason, view().fact.text)))}</p>
        {/* A used-up attempt budget says what the attempts went to, and a review that cannot be completed says why. */}
        <Show when={h().code === "continuation_cap" && attemptsSpentOn(view().task)}>{spent => <p class="cap">{spent()}</p>}</Show>
        <Show when={(h().code === "continuation_cap" || h().code === "owner_blocker") && reviewDeadEnd(view().task)}>{end => <p class="cap">{end()}</p>}</Show>
        <Show when={h().asks.length}><p>What you are asked to allow:</p><ul class="chat-review-asks"><For each={h().asks}>{ask => <li>{ask}</li>}</For></ul></Show>
        <Show when={h().actions.includes("allow_finish") && needsBranch()}>
          <p>To allow Automatic to finish, choose the sprint’s target branch and make sure it is checked out in the project folder.</p>
        </Show>
        <Show when={response(h())?.phase === "sending"}><p class="cap muted">Sending your decision…</p></Show>
      </div>
      <Show when={error(h())}>{e => <div class="cap st-bad" role="alert">{e()}</div>}</Show>
      <ActionBar place="card">
        <For each={h().actions.filter(a => a !== "close_as_is")}>{(a, i) => <Action a={a} h={h()} primary={i() === 0} />}</For>
        <Show when={h().actions.includes("close_as_is")}><Action a="close_as_is" h={h()} primary={h().actions.length === 1} /></Show>
      </ActionBar>
    </div></section>
  </Show>}</Show>;
}

/**
 * A review that cannot be completed (`reviewDeadEnd`): the reviewer reported the same item unreachable with its tools in two
 * reviews. One more dead end on it pauses the task for the owner, so this says what will not change and what the owner can do: Close as is…, or
 * change what the reviewer cannot read. A pinned hold of the owner already says it, so this card then stays away.
 */
export function DeadEndCard(props: { m: SessionModel }) {
  const ws = useWs();
  const text = () => props.m.open.length || actorWorking(props.m) || ownerHold(props.m.view)?.nextActor === "owner" || props.m.mode === "unconfirmed"
    || props.m.view.task.warnings?.includes("owner_question_authoring_pending") ? null : reviewDeadEnd(props.m.view.task);
  const blocked = () => closeBlocked(props.m);
  return <Show when={text()}>{t => <section class="chat-review-hold" aria-label="Your decision is needed">
    <div class="chat-review-decision" role="status">
      <h3>This review cannot be completed</h3>
      <p class="chat-review-reason">{t()}</p>
      <p class="cap muted">If the reviewer reaches this item again, the task pauses here for you instead of spending more automatic attempts.</p>
    </div>
    <ActionBar place="card">
      <button class="btn btn-primary btn-sm" {...ws.needs("close_task")} aria-disabled={blocked() ? "true" : undefined} data-why={blocked() ?? undefined}
        onClick={() => { if (!blocked()) ws.closeTask(props.m.view.id); }}>Close as is…</button>
    </ActionBar>
  </section>}</Show>;
}

/**
 * The pinned decision of a task whose state Cortex cannot confirm (`unconfirmedState`, from the runtime's own warning). While a
 * session is still being stopped the runtime decides by itself: one quiet line. Otherwise it is the owner's: what happened in plain
 * words, where to inspect it, and Close as is… with its confirmation, which replays nothing.
 */
export function UnconfirmedCard(props: { m: SessionModel; route: TaskRoute; recheck?: JSX.Element }) {
  const ws = useWs();
  const state = () => unconfirmedState(props.m);
  const view = () => props.m.view;

  const title = () => view().sprint?.runMode === "automatic" ? "Automatic needs your decision" : "This task needs your decision";
  const reason = () => state()?.kind === "exit_unconfirmed"
    ? "A process of this task did not confirm that it stopped, so it is not known whether it still runs. Nothing it did is repeated, and the task cannot continue while this is unknown. The service checks it again by itself the next time it starts."
    : state()?.closable
      ? "The saved records of this task disagree, so the service cannot confirm whether it is running or stopped."
      : "The service could not confirm this task’s state. Nothing is repeated.";
  const asks = () => state()?.kind === "exit_unconfirmed"
    ? ["Inspect what the task did: its workers and their activity are under Workers, and machine checks under Diagnostics.",
       "Or close the task as is: what it did stays as it is, the result is marked Not verified, and nothing is repeated."]
    : ["Re-check the state or open Diagnostics to inspect the records.",
       ...(state()?.closable ? ["Or close the task as is. This keeps the records, verifies nothing and does not stop or resume the run."] : [])];
  const workers = (): Route => ({ name: "task", machine: props.route.machine, task: props.route.task, tab: "workers" });
  const blocked = () => closeBlocked(props.m);
  return <Show when={state()}>{s => <Show when={s().kind !== "stopping"} fallback={
    <div class="answered ws-hold-quiet" role="status"><I n="loader" s={14} /><span>{replanStopping(view().task) ? sentence(replanStopping(view().task)!) : "This continues by itself: the service is confirming that this task's processes stopped."}</span></div>}>
    <section class="chat-review-hold" aria-label="Your decision is needed">
      <div class="chat-review-decision" role="status">
        <h3>{title()}</h3>
        <p class="chat-review-reason">{reason()}</p>
        <p>What you can do:</p><ul class="chat-review-asks"><For each={asks()}>{ask => <li>{ask}</li>}</For></ul>
      </div>
      <ActionBar place="card">
        {props.recheck}
        <Show when={s().kind === "exit_unconfirmed"}><A class="btn btn-line btn-sm" to={workers()}>Open workers</A></Show>
        <A class="btn btn-line btn-sm" to={{ name: "settings", machine: view().machine.id, section: "diagnostics" }}>Open Diagnostics</A>
        <button class={`btn ${s().closable ? "btn-primary" : "btn-line"} btn-sm`} {...ws.needs("close_task")} aria-disabled={blocked() ? "true" : undefined}
          data-why={blocked() ?? undefined}
          onClick={() => { if (!blocked()) ws.closeTask(view().id); }}>Close as is…</button>
      </ActionBar>
    </section>
  </Show>}</Show>;
}

/** Whether the retained conversation below is all of it: still being read, or a read that did not complete, with its reason
 *  and a way to read it again. An empty conversation is never shown as if nothing had been said. */
function HistoryState(props: { m: SessionModel }) {
  const ws = useWs();
  const read = () => props.m.session.historyRead;
  return <Switch>
    <Match when={read()?.state === "loading"}><LoadingStrip label="Loading the conversation…" /></Match>
    <Match when={read()?.state === "failed"}>
        <div class="answered" role="alert"><I n="alert" s={14} /><span>{props.m.session.timeline.length ? "The latest conversation could not be read" : "The conversation could not be read"}: {humanStatus((read() as { reason: string }).reason)}. Retrying automatically.</span>
        <button class="lnk" onClick={() => ws.store.retryHistory(props.m.view.id)}>Retry now</button></div>
    </Match>
  </Switch>;
}

/** A conversation read only in part ends at its top in the edge line: earlier conversation exists and is not shown. It is
 *  read automatically as the reader nears it, or on Show earlier. Before and while it is read the line is the same quiet
 *  skeleton (its words, and Show earlier, are for screen readers and the keyboard), so nothing changes size or reads as a
 *  caption as the read starts; a failed read says why, with Retry. */
function Earlier(props: { m: SessionModel; onShow?: () => void }) {
  const ws = useWs();
  const e = () => props.m.session.historyEarlier;
  const load = () => { props.onShow?.(); ws.store.loadEarlierHistory(props.m.view.id, ws.panels.showAllTools); };
  return <Show when={e()}>{earlier => <div class="ws-earlier" data-follow-skip="">
    <Switch>
      <Match when={earlier().state === "loading"}><LoadingStrip label="Loading earlier…" /></Match>
      <Match when={earlier().state === "failed"}>
        <div class="answered" role="alert"><I n="alert" s={14} /><span>Earlier conversation could not be read: {humanStatus((earlier() as { reason: string }).reason)}.</span>
          <button class="lnk" onClick={load}>Retry</button></div>
      </Match>
      <Match when={earlier().state === "available"}>
        <EdgeStrip note="Earlier conversation is not shown." onShow={load} />
      </Match>
    </Switch>
  </div>}</Show>;
}

/** How many entries of `ids` were put before the ones held earlier (negative when entries at the front were dropped): each
 *  change is measured from the first earlier entry that is still there. New entries are those after the front. */
export function createPrepended(ids: Accessor<string[]>) {
  let seen: string[] = [];
  return createMemo<number>(total => {
    const now = ids(), at = new Map(now.map((id, i) => [id, i]));
    let moved = 0;
    for (let k = 0; k < seen.length; k++) { const i = at.get(seen[k]); if (i !== undefined) { moved = i - k; break; } }
    seen = now;
    return total + moved;
  }, 0);
}

/** The workers, results and messages of a started task on screen: not in yet until a facts read for it has arrived. */
const factsRead = (ws: Ws, m: SessionModel): FirstRead => ({ section: "workers and results",
  state: m.view.task.executionId !== null && ws.store.factsShown(m.view.project.id, m.view.id) === false ? "pending" : "settled" });
/** A preliminary transcript can display while decision cards await their matching read. */
export function conversationReads(ws: Ws, m: SessionModel): FirstRead[] {
  const read = conversationReadOf(m.session);
  const unconfirmed = m.view.task.executionId !== null && ws.store.expectsConversationRead && !read;
  return [
    { section: "the conversation", state: unconfirmed || read?.state === "loading" || m.session.historyRead?.state === "loading" ? "pending" : "settled" },
  ];
}
/** One task's first-reveal gate, for one of its screens (`part`): the same machine, project, task and execution. */
function createTaskFirstView(ws: Ws, model: Accessor<SessionModel | null>, part: string, reads: (m: SessionModel) => FirstRead[]) {
  const current = () => model()?.view;
  return createFirstView({
    scope: ws.store,
    identity: () => { const v = current(); return v ? `${part}|${v.machine.id}|${v.project.id}|${v.id}|${v.task.executionId ?? ""}` : null; },
    keep: part === "conversation" && ws.store.expectsConversationRead ? undefined
      : () => { const v = current(); return v ? `${part}|${v.machine.id}|${v.id}` : ""; },
    reads: () => { const m = model(); return m ? reads(m) : []; }, offline: () => unreachable(ws),
    retry: () => { const v = current(); if (v) ws.store.retryFirstView(v.project.id, v.id); },
  });
}

/**
 * A task's conversation: its brief, timeline, questions, result and composer. The task that plans a sprint reads it on its
 * sprint's page (PlanningPlace): the sprint's brief and saved history stay visible while the task's first reads settle.
 * The plan stands for approval on the sprint, so neither a result card nor a task decision is offered here.
 */
/**
 * What the task is waiting on, as facts the status capsule does not carry: an external job, file access, or a named wait. The
 * live "working" and "waiting for you" lines are not here: the capsule above the input is the one live status. Each line is
 * drawn only once it has lasted, and kept a moment once drawn (createSteady), and the slot keeps its height while the task is
 * active, so a wait that comes and goes moves nothing.
 */
function ConversationStatus(props: { m: SessionModel; stranded: boolean }) {
  const model = () => props.m;
  // An open owner decision outranks every system wait.
  const ownerWaiting = () => model().open.length > 0 && !model().running.length && !props.stranded;
  const recovery = () => model().view.task.observedPhase === "recovery";
  const external = createSteady(() => { const w = externalWaiters(model()); return w.length ? w : undefined; });
  const files = createSteady(() => {
    const wait = model().view.filesWait;
    return wait && !ownerWaiting() && (!recovery() || model().mode === "automatic") ? wait : undefined;
  });
  const fact = createSteady(() => {
    const wait = model().view.waitFact;
    return !recovery() && !ownerWaiting() && (wait?.scheduling || (!externalWaiters(model()).length && !model().running.length))
      ? wait?.text : undefined;
  });
  const terminal = () => ["done", "closed_unverified", "failed", "cancelled"].includes(model().view.task.status);
  return <div class="ws-status-slot" data-active={terminal() ? undefined : ""}>
    <Keyed each={external() ?? []} by={w => w.id}>{w => <ExternalWaitLine wait={w().externalWait!} />}</Keyed>
    <Show when={files()}>{wait => <FileWaitStatus m={model()} wait={wait()} />}</Show>
    <Show when={!files() && fact()}>{text => <div class="ws-working ws-waiting" role="status"><I n="hourglass" s={12} class="st-warn" /><span>{text()}</span></div>}</Show>
  </div>;
}

/** Wait paths can also be write scopes. Link only an exact file in the waiting task's checkout. */
function WaitPath(props: { path: string; m: SessionModel }) {
  const ws = useWs();
  const projectRoot = () => props.m.view.project.repository;
  // The service strips the project-root prefix from recorded conflict paths.
  const projectFolder = () => !props.path || props.path.replace(/\/$/, "") === projectRoot().replace(/\/$/, "");
  const checkout = () => taskCheckout(ws.store.state(), props.m.view.task);
  const candidate = createMemo(() => {
    const current = checkout(), recorded = props.path;
    if (projectFolder() || !current || current.unavailable || /[*?\[\]{}\\\u0000-\u001f\u007f]/.test(recorded)) return false;
    const prefix = current.path.replace(/\/$/, "") + "/";
    const path = recorded.startsWith(prefix) ? recorded.slice(prefix.length) : recorded.replace(/^\.\//, "");
    if (path.startsWith("~/") || path.split("/").some(part => !part || part === "." || part === "..")) return false;
    return { checkoutId: current.id, path };
  }, false, { equals: (old, next) => old === next || (!!old && !!next && old.checkoutId === next.checkoutId && old.path === next.path) });
  const [verified] = createResource(candidate, async ({ checkoutId, path }) => {
    const separator = path.lastIndexOf("/");
    const dir = separator < 0 ? "" : path.slice(0, separator), name = path.slice(separator + 1);
    try {
      const listing = await ws.store.listFolders(checkoutId, { dirs: [dir] });
      const folder = listing.folders.find(item => item.dir === dir);
      if (folder && "entries" in folder && folder.entries.some(entry => entry.name === name && !entry.dir && !entry.link))
        return { checkoutId, path };
    } catch { /* Keep the recorded scope readable when checkout evidence is unavailable. */ }
  });
  const file = () => {
    const match = candidate(), listed = verified();
    if (match && listed?.checkoutId === match.checkoutId && listed?.path === match.path) return match;
  };
  const label = () => <code>{props.path || projectRoot()}</code>;
  return <Show when={file()} fallback={<>{projectFolder() ? "Project folder: " : ""}{label()}</>}>{match =>
    <ResultScope.Provider value={() => ({ projectId: props.m.view.project.id, taskId: props.m.view.id, checkoutId: match().checkoutId })}>
      <ResultLink class="lnk ws-file-wait-link" href="#" reference={{path: match().path}}>{label()}</ResultLink>
    </ResultScope.Provider>
  }</Show>;
}

function FileWaitStatus(props: { m: SessionModel; wait: NonNullable<SessionModel["view"]["filesWait"]> }) {
  const wait = () => props.wait;
  const paths = () => wait().paths ?? [];
  const checkoutStage = () => props.m.view.task.warnings?.includes("review_checkout_wait") ? "Independent review"
    : props.m.view.task.warnings?.includes("verification_checkout_wait") ? "Verification" : undefined;
  const reason = () => <Show when={wait().link} fallback={wait().text}>{link => <>
    {link().before}<A class="lnk" to={{ name: "task", machine: props.m.view.machine.id, task: link().taskId }}>{link().title}</A>{link().after}
  </>}</Show>;
  const [expanded, setExpanded] = createSignal(false);
  return <div class="ws-working ws-waiting ws-file-wait" role="status"><I n="hourglass" s={14} class="st-warn" /><div>
    <Show when={paths().length > 0} fallback={reason()}>
      <strong class="ws-file-wait-heading">{checkoutStage() ? checkoutStage() + " is waiting for checkout access" : "Waiting for file access"}</strong>
      <Show when={checkoutStage()} fallback={<div><Show when={wait().holderTitle} fallback="Another task">{title => <Show when={wait().link} fallback={<>The task “{title()}”</>}>
        {link => <>The task “<A class="lnk" to={{ name: "task", machine: props.m.view.machine.id, task: link().taskId }}>{title()}</A>”</>}
      </Show>}</Show>{" has reserved access to these paths. Work resumes automatically when access is available."}</div>}>
        <div>{reason()}</div>
      </Show>
      <div class="ws-file-wait-path"><WaitPath path={paths()[0]} m={props.m} /></div>
      <Show when={paths().length > 1}>
        <details class="ws-file-wait-path" onToggle={event => setExpanded(event.currentTarget.open)}>
          <summary>{expanded() ? "Hide" : "Show"} {paths().length - 1} more {paths().length === 2 ? "path" : "paths"}</summary>
          <Show when={expanded()}><ul><For each={paths().slice(1)}>{path => <li><WaitPath path={path} m={props.m} /></li>}</For></ul></Show>
        </details>
      </Show>
    </Show>
  </div></div>;
}

export function Conversation(props: {
  model: Accessor<SessionModel | null>; now: number; pick: string; onPick: (key: string) => void; route?: TaskRoute; hidden?: boolean;
  askAboutResult?: () => void;
  reviewInDock?: boolean;
  registerChanges?: (action?: (suggestion?: string) => boolean) => void;
  closeInDock?: boolean;
  /** Sprint content stays visible independently of the first read of its linked runtime task. */
  sprintFeed?: { brief: JSX.Element; saved: (runtimeVisible: Accessor<boolean>, visibleIds: Accessor<string[]>) => { before: (id: string) => JSX.Element; tail: JSX.Element; actions: JSX.Element; count: Accessor<number> }; onUnsent: (unsent: boolean) => void };
  actions?: JSX.Element;
  recheck?: JSX.Element;
}) {
  const ws = useWs();
  // Only use the task-only helpers while the linked model is present.
  const m = () => props.model()!;
  const planning = usePlanningSprint();
  const visibleScreen = useContext(ScreenActive);
  const opened = createOpenState();
  let scroller: HTMLDivElement | undefined;
  // The team is not a feed entry: it stands pinned above the composer (TeamBar), so the feed never ends in a workers block.
  const factsReady = () => !props.model() || factsRead(ws, m()).state !== "pending";
  const timeline = createMemo(() => {
    const model = props.model();
    if (!model) return [];
    const rows = model.session.timeline;
    const terminal = model.view.task.status === "done" || model.view.task.status === "closed_unverified"
      || model.view.task.status === "failed" || model.view.task.status === "cancelled";
    return ws.panels.showStreamingText() || terminal ? rows
      : rows.filter(row => row.kind !== "cortex" || !row.streaming);
  }, undefined, { equals: sameItems });
  const listed = createMemo(() => {
    const facts = factsReady();
    return groupTeams(timeline().filter(e => e.kind !== "workers" && e.kind !== "plan" && ((e.kind !== "message" && e.kind !== "result") || facts)
      && (e.kind !== "fold" || !!shownFold(e, ws.panels.showAllTools()).text)));
  });
  const ids = createMemo(() => listed().shown.map(e => e.id), undefined, { equals: sameItems });
  const teams = () => listed().teams;
  const windowed = createHistoryWindow(ids, () => scroller);
  const entries = createMemo(() => new Map(timeline().map(e => [e.id, e])));
  const attemptWorkers = createMemo(() => new Map(props.model()?.workers.map(w => [w.id, w])));
  const attemptWorker = (row: Extract<TimelineEntry, {kind: "worker_attempt"}>) => {
    const worker = attemptWorkers().get(row.workerId);
    return worker?.runtimeAttemptId === row.attemptId ? worker : undefined;
  };
  const slot = createRowSlots(entries);
  const messages = createMemo(() => props.model()?.messages ?? [], [], { equals: sameItems });
  const indexedMessages = createMemo(() => new Map(messages().map(message => [message.id, message])));
  const sentByText = createMemo(() => {
    const byText = new Map<string, (ReturnType<typeof messages>)[number]>();
    for (const message of messages()) {
      if (message.workerId !== null || message.delivery === "queued") continue;
      const text = message.text.trim();
      if (!byText.has(text)) byText.set(text, message);
    }
    return byText;
  });
  const paused = createMemo(() => props.model()?.mode === "paused");
  // Earlier rows read above the ones on screen are neither new nor the owner's latest: only entries after them count.
  const older = createPrepended(ids);
  const historyKey = () => { const v = props.model()?.view; return v ? JSON.stringify([v.machine.id, v.project.id, v.id, v.task.executionId]) : undefined; };
  const partialTail = createMemo<string | undefined>(previous => {
    const key = historyKey();
    return props.model()?.session.historyEarlier || previous === key ? key : undefined;
  });
  let pendingCheck = false, disposed = false, requestedAt = "", reserve: HTMLDivElement | undefined;
  const approach = createEdgeApproach();
  /** Reads the earlier part only when the viewport is within reach of the boundary: on a scroll toward it or into its reach,
   *  and after a layout pass while still within reach (a page too small to fill the viewport). Never on a scroll in the middle,
   *  and one read at a time: the same boundary with the same rows shown is not asked for twice. */
  const checkEarlier = (scrolling = false) => {
    if (scroller) approach.seen(scroller.scrollTop, scrolling);
    if (pendingCheck) return;
    pendingCheck = true;
    queueMicrotask(() => {
      pendingCheck = false;
      // Rows already read are drawn before more are read.
      if (disposed || !visibleScreen() || props.hidden || !scroller?.clientHeight || props.model()?.session.historyEarlier?.state !== "available") return;
      // The brief can be tall: measure the boundary (and the reserve above it), not the distance from scrollTop to zero.
      if (!approach.decide(nearEdge(scroller, scroller.querySelector(".ws-earlier"), reserve))) return;
      const asked = earlierKey();
      if (asked === requestedAt) return;
      requestedAt = asked;
      ws.store.loadEarlierHistory(m().view.id, ws.panels.showAllTools);
    });
  };
  /** A conversation reopened where it was left ends in the later strip: newer rows exist and are not drawn. They are read here
   *  without a click, as the reader's viewport comes within reach of the strip (one page at a time, so the rows on screen stay
   *  put), or in one step to the latest part when the reader is at the very end. One read per boundary and set of rows shown;
   *  a failed read waits for its Retry. */
  let pendingLater = false, laterAsked = "";
  const checkLater = () => {
    if (pendingLater) return;
    pendingLater = true;
    queueMicrotask(() => {
      pendingLater = false;
      const later = props.model()?.session.historyLater;
      if (disposed || !visibleScreen() || props.hidden || !scroller?.clientHeight || later?.state !== "available") return;
      if (!nearEnd(scroller, scroller.querySelector(".ws-later"))) return;
      const asked = laterKey();
      if (asked === laterAsked) return;
      laterAsked = asked;
      ws.store.loadLaterHistory(m().view.id, follow.following());
    });
  };
  /** "One read per boundary and set of rows shown" (`requestedAt`, `laterAsked`) must not leave a boundary unread for good. A
   *  boundary is asked for and then stays as it was when the read is dropped without a word (the conversation changed under
   *  it), when the store did not start it at all (the pane was not shown yet), or when it fails for a moment; the reader then
   *  had to press Show earlier / Show newer / Retry. A page of only hidden entries (tool calls, with their details off) is not
   *  a failure: the read goes on to the next page by itself, and an edge still in view after a read that added nothing is read
   *  again. So while the boundary stands unread (state available) and the reader is within reach of it, a watchdog forgets the
   *  old ask and asks again after a pause that grows to `RETRY_CAP` (`RETRY_IDLE` times at most, restarting whenever rows
   *  arrive); a failed read is asked again `RETRY_MOST` times with the same pauses, then waits for the reader's Retry. */
  const timers: ReturnType<typeof setTimeout>[] = [];
  const watchBoundary = (state: Accessor<string | undefined>, key: () => string, asked: () => string, forget: () => void, check: () => void, read: () => void, near: () => boolean) => {
    let tried = 0, lastKey = "", timer: ReturnType<typeof setTimeout> | undefined;
    // A timer that fired or was replaced leaves `timers`, so it holds only the ones still pending.
    const drop = (t: ReturnType<typeof setTimeout> | undefined) => { clearTimeout(t); const at = t === undefined ? -1 : timers.indexOf(t); if (at >= 0) timers.splice(at, 1); };
    const arm = (now: string, here: string) => {
      drop(timer);
      if (tried >= (now === "failed" ? RETRY_MOST : RETRY_IDLE)) return;
      timer = setTimeout(() => {
        drop(fired);
        if (disposed || !visibleScreen() || props.hidden || state() !== now || key() !== here) return;
        // Whatever was asked at this boundary is over: it may be asked for again.
        if (now === "available" && asked() === here) forget();
        if (!near()) return;
        tried++;
        if (now === "available") check(); else read();
        // Nothing may change when the ask is ignored: the next pause is set from here, not from a change.
        arm(now, here);
      }, Math.min(RETRY_MS * 2 ** tried, RETRY_CAP));
      const fired = timer;
      timers.push(timer);
    };
    createEffect(() => {
      const now = state(), here = key();
      drop(timer);
      if (now === undefined) { tried = 0; lastKey = ""; return; }
      if (here !== lastKey) { tried = 0; lastKey = here; }
      if (now !== "loading") arm(now, here);
    });
  };
  const earlierState = () => props.model()?.session.historyEarlier?.state, laterState = () => props.model()?.session.historyLater?.state;
  const earlierKey = () => `${historyKey()}|${props.model()?.session.historyEarlier?.since}|${ids().length}`;
  const laterKey = () => `${historyKey()}|${props.model()?.session.historyLater?.until}|${ids().length}`;
  watchBoundary(earlierState, earlierKey, () => requestedAt, () => { requestedAt = ""; }, () => checkEarlier(), () => ws.store.loadEarlierHistory(m().view.id, ws.panels.showAllTools),
    () => !!scroller && nearEdge(scroller, scroller.querySelector(".ws-earlier"), reserve));
  watchBoundary(laterState, laterKey, () => laterAsked, () => { laterAsked = ""; }, () => checkLater(), () => ws.store.loadLaterHistory(m().view.id, false),
    () => !!scroller && nearEnd(scroller, scroller.querySelector(".ws-later")));
  onCleanup(() => { disposed = true; for (const t of timers) clearTimeout(t); });
  // The first-read gate applies to the runtime feed, not to the sprint's already available content.
  const first = createTaskFirstView(ws, props.model, "conversation", model => conversationReads(ws, model));
  const attested = () => {
    const model = props.model();
    return !!model && (!ws.store.expectsConversationRead || model.view.task.executionId === null || conversationReadOf(model.session)?.state === "ready");
  };
  // The first-view cache avoids flashing a skeleton on refresh. It cannot authorize feed content for a different execution.
  const loading = () => first.loading() || (!!props.model() && !attested() && !unreachable(ws) && conversationReadOf(m().session)?.state !== "failed");
  const runtimeVisible = () => attested() && !loading();
  const planRead = createPlanRead(props.model, () => visibleScreen() && !props.hidden && factsReady()
    && ((!props.sprintFeed && !planning()) || opened.is("accepted-plan")));
  const confirmedExecution = createMemo<string | undefined>(previous => runtimeVisible() ? historyKey() : previous);
  const keepOwnerActions = () => runtimeVisible() || (confirmedExecution() !== undefined && confirmedExecution() === historyKey());
  const saved = props.sprintFeed?.saved(runtimeVisible, ids);
  const more = () => {
    const state = props.model()?.session.historyEarlier?.state;
    return runtimeVisible() && (state === "available" || state === "loading");
  };
  let restored: string | undefined, bookmark: HistoryPosition | undefined;
  let restoredExecution: {projectId: string; taskId: string; executionId: string} | undefined;
  const syncWindow = () => {
    const position = windowed.sync(follow.following());
    if (visibleScreen() && !props.hidden && scroller?.clientHeight && restored !== undefined) bookmark = position;
  };
  const follow = createFollow(() => scroller, () => (runtimeVisible() ? ids().length - older() : 0) + (saved?.count() ?? 0), undefined, () => {
    syncWindow();
    checkEarlier();
    checkLater();
  }, { reserve: () => reserve, keep: more });
  const saveBookmark = () => {
    windowed.cancelRestore();
    if (restored !== undefined) saveHistoryPosition(ws.router, restored, bookmark);
    if (restoredExecution) ws.store.rememberConversation(restoredExecution.projectId, restoredExecution.taskId, restoredExecution.executionId, bookmark?.id);
    restored = undefined;
    restoredExecution = undefined;
    bookmark = undefined;
  };
  const syncHistory = () => {
    if (disposed || props.hidden || !visibleScreen()) return;
    const key = historyKey();
    if (runtimeVisible() && key !== undefined && restored !== key) {
      saveBookmark();
      bookmark = historyPosition(ws.router, key);
      restored = key;
      const view = m().view;
      if (view.task.executionId) restoredExecution = {projectId: view.project.id, taskId: view.id, executionId: view.task.executionId};
      if (bookmark && windowed.restore(bookmark, top => {
        if (disposed || !shown() || restored !== key || historyKey() !== key) return;
        if (top !== undefined) follow.restoreAt(top);
        else if (!props.sprintFeed) follow.jump();
        else follow.sync();
      })) return;
      if (!props.sprintFeed) { follow.jump(); return; }
    }
    follow.sync();
    measureCoordinator();
  };
  const shown = () => visibleScreen() && !props.hidden;
  const enterHistory = (event: KeyboardEvent) => {
    if (event.key !== "Tab" || event.shiftKey || event.target !== scroller || !scroller) return;
    const view = scroller.getBoundingClientRect();
    // The conversation opens at its newest messages. Enter the part the
    // reader can see before native traversal visits older controls above it.
    const controls = scroller.querySelectorAll<HTMLElement>("button:not(:disabled), a[href], input:not(:disabled), [tabindex='0']");
    for (const control of controls) {
      if (control.tabIndex < 0) continue;
      const rect = control.getBoundingClientRect();
      if (rect.height > 0 && rect.top >= view.top && rect.bottom <= view.bottom) {
        control.focus({ preventScroll: true });
        if (document.activeElement === control) {
          event.preventDefault();
          return;
        }
      }
    }
  };
  createEffect(on([ids, () => props.model()?.session.historyEarlier?.state, runtimeVisible, shown], () => {
    if (!shown()) saveBookmark();
    else queueMicrotask(syncHistory);
  }));
  onCleanup(saveBookmark);
  const jumpLatest = () => {
    windowed.cancelRestore();
    const model = props.model();
    if (model?.session.historyLater) ws.store.loadLaterHistory(model.view.id, true);
    follow.jump();
  };
  // What the owner just sent or answered here, and the work it starts, come into view above the composer and following turns
  // on, even for a reader who had scrolled up: left where it was, the reply's Working line stayed out of view below. It counts
  // from the press. A message that arrives from another window, or a record that takes a send's place, moves nobody.
  const sentHere = () => { const s = planning(); return s ? { kind: "sprint" as const, sprintId: s.id } : { kind: "task" as const, taskId: m().view.id }; };
  const pressed = () => {
    const id = props.model()?.view.id, s = planning();
    return ws.store.sends.pressed(
      ...(id ? [{ kind: "task" as const, taskId: id }, { kind: "queue" as const, taskId: id }] : []),
      ...(s ? [{ kind: "sprint" as const, sprintId: s.id }] : []),
    );
  };
  let pressedSeen = pressed();
  createEffect(() => { const n = pressed(); if (n > pressedSeen) jumpLatest(); pressedSeen = n; });
  createEffect((was: boolean) => {
    const busy = loading();
    if (was && !busy) queueMicrotask(() => { if (!disposed) syncHistory(); });
    return busy;
  }, loading());
  // Answer or See what is needed pressed before this conversation showed the card it brings into view: applied once the card
  // is on the page, after the pin to the end above, and dropped once every first read is in and the card is still not there.
  const asked = () => { const v = props.model()?.view; return v ? revealIntent(revealKey(v.machine.id, v.id, v.task.executionId)) : undefined; };
  createEffect(() => {
    const intent = asked();
    if (!intent || !runtimeVisible() || props.hidden) return;
    const settled = first.pending().length === 0;
    // Tried again as the conversation changes: the card may come with the next update.
    void m().open; void m().session.timeline;
    queueMicrotask(() => {
      if (disposed || !scroller || asked() !== intent) return;
      const card = firstCard(scroller.querySelector(".conversation-actions") ?? scroller, intent.selectors);
      if (card) { settleReveal(intent); revealDecision(card, intent.focus); }
      else if (settled) settleReveal(intent);
    });
  });
  const indexedDecisions = createMemo(() => new Map(props.model()?.session.decisions.map(d => [d.id, d])));
  const decision = (id: string) => indexedDecisions().get(id)!;
  const message = (id: string) => indexedMessages().get(id)!;
  const entry = (id: string) => slot(id)()!;
  const stranded = () => m().view.column === "needs" && !m().view.unknown && m().open.length === 0;
  // Questions asked together are one form until their answers are recorded.
  const asks = createMemo(() => {
    const model = props.model();
    return !model || model.view.task.closedAs === "unconfirmed" ? [] : model.session.decisions.filter(d => d.kind === "question" && (isOpen(d) || d.held));
  });
  const actions = createMemo(() => {
    const model = props.model();
    if (!model) return [];
    const grouped = new Map<string, Decision[]>();
    const active = new Set([...model.open, ...asks()].map(d => d.id));
    const ordered = orderedConversationOf(model.session);
    for (const d of model.session.decisions) {
      if (!active.has(d.id)) continue;
      const key = d.kind !== "question" ? `permission:${d.id}`
        : !ordered ? "questions" : d.batchId == null ? `question:${d.id}` : `batch:${d.batchId}`;
      const group = grouped.get(key);
      if (group) group.push(d);
      else grouped.set(key, [d]);
    }
    return [...grouped.entries()].map(([key, decisions]) => ({ key, decisions }));
  });
  const activeDecisionIds = createMemo(() => new Set(actions().flatMap(group => group.decisions.map(d => d.id))));
  // A permission moves between current controls and retained history as projections arrive.
  const permissionResponses = decisionResponses<string>();
  // While a decision waits or work runs, no completed result and no Accept stand beside it: the last one stays as history.
  const held = () => m().view.task.result ? resultHeld(m(), asks().length > 0) : null;
  const hasResultHistory = createMemo(() => props.model()?.session.timeline.some(row => row.kind === "result") === true);
  const resultMarker = createMemo(() => {
    const model = props.model(), version = model?.view.task.result?.version;
    if (version === undefined) return undefined;
    return model?.session.timeline.find(row => row.kind === "result" && row.version === String(version))?.id;
  });
  const resultContinued = createMemo(() => {
    const marker = resultMarker(), rows = props.model()?.session.timeline;
    if (!marker || !rows) return false;
    for (let i = rows.length - 1; i >= 0; i--) {
      const row = rows[i];
      if (row.id === marker) return false;
      if (row.kind === "said" || row.kind === "message") return true;
    }
    return false;
  });
  const waiting = () => runtimeVisible() && factsReady() && stranded() && m().view.task.observedPhase !== "recovery"
    && !isAnswered(m().view.task)
    && (m().view.task.status === "needs_you" || (m().view.task.conflict !== "none" && !finishHandoff(m().view.task)));
  // The runtime continues an interrupted turn by itself within its 20 s grace; only a wait that outlasts it is drawn.
  const waitingShown = createSteady(() => waiting() || undefined, { showAfter: 35000 });
  const currentResult = () => runtimeVisible() && factsReady() && !!m().view.task.result && !held() && !resultContinued() && !planning();
  const tailResult = () => currentResult() && !resultMarker() && !m().session.historyLater;
  const [resultControls, setResultControls] = createSignal<HTMLElement>();
  const currentCard = () => <ResultCard m={m()} reviewInDock={props.reviewInDock} actionsMount={ws.compactControls?.() ? resultControls() : undefined} askAboutResult={props.askAboutResult} requestChanges={() => changeDraft?.()} />;
  const finalReplyInCard = createMemo(() => {
    if (!tailResult()) return;
    const rows = m().session.timeline;
    for (let i = rows.length - 1; i >= 0; i--) {
      const row = rows[i];
      if (row.kind === "said" || row.kind === "message" || row.kind === "result") return;
      if (row.kind === "cortex") return row.id;
    }
  });
  // A message can arrive above a tall form while it waits. Give it a direct route without asserting that it belongs to
  // the question; the history window may need to mount that row before the feed can reveal it.
  const latestCoordinator = createMemo(() => {
    const items = ids(), indexed = entries();
    for (let i = items.length - 1; i >= 0; i--) {
      if (indexed.get(items[i])?.kind === "cortex" && items[i] !== finalReplyInCard()) return items[i];
    }
  });
  const [coordinatorOutside, setCoordinatorOutside] = createSignal(false);
  const measureCoordinator = () => {
    const id = latestCoordinator();
    if (!scroller || !id || !asks().length) { setCoordinatorOutside(false); return; }
    // Do not lead away from the visible tail or from a newer runtime question.
    const row = windowed.row(id);
    const viewport = scroller.getBoundingClientRect(), bounds = row?.getBoundingClientRect();
    const last = ids().at(-1), tail = last ? windowed.row(last)?.getBoundingClientRect() : undefined;
    const tailShown = !!tail && tail.bottom > viewport.top && tail.top < viewport.bottom;
    setCoordinatorOutside(coordinatorLinkVisible(
      scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= 2 || follow.following(),
      newerRuntimeQuestion(ids(), entries(), id, asks()), viewport.height,
      !bounds || bounds.bottom <= viewport.top || bounds.top >= viewport.bottom,
      tailShown,
    ));
  };
  createEffect(on([latestCoordinator, asks, ids], () => queueMicrotask(measureCoordinator)));
  const showLatestCoordinator = () => { const id = latestCoordinator(); if (id) windowed.show(id, row => {
    follow.scrollTo(row, "start");
    // Only the sole new tail row is known to have been shown; other unseen rows keep their counter.
    const bounds = row.getBoundingClientRect(), viewport = scroller?.getBoundingClientRect();
    if (follow.missed() === 1 && ids().at(-1) === id && viewport && bounds.top >= viewport.top - 1 && bounds.bottom <= viewport.bottom + 1) follow.acknowledge();
    measureCoordinator();
  }); };
  // A tall new batch can fill more than the whole viewport. When following the end, start at its first question so its
  // context is readable; never move a reader who scrolled away or is already editing an answer.
  const introduced = new Set<string>();
  createEffect(on([() => `${props.model()?.view.id ?? ""}:${props.model()?.view.task.executionId ?? ""}:${actions().filter(g => g.decisions[0].kind === "question").map(g => g.key).join("|")}`, shown, factsReady, keepOwnerActions], () => {
    const groups = actions().filter(g => g.decisions[0].kind === "question");
    const fresh = groups.find(g => !introduced.has(`${m().view.id}:${m().view.task.executionId}:${g.key}`));
    if (!fresh || !shown() || !factsReady() || !keepOwnerActions()) return;
    for (const group of groups) introduced.add(`${m().view.id}:${m().view.task.executionId}:${group.key}`);
    if (!follow.following()) return;
    queueMicrotask(() => {
      if (disposed || !scroller || !follow.following() || !shown()) return;
      const focused = document.activeElement;
      if (focused instanceof HTMLElement && scroller.contains(focused) && (focused.matches("input, textarea, [contenteditable=true]") || focused.closest("[data-question-form]"))) return;
      const panel = document.getElementById(`decision-${fresh.decisions[0].id}`);
      const form = panel?.closest<HTMLElement>("[data-question-form]");
      if (form && form.getBoundingClientRect().height > scroller.clientHeight) follow.scrollTo(form, "start");
    });
  }));
  let changeDraft: ((suggestion?: string) => boolean) | undefined;
  const [finding, setFinding] = createSignal(false), [findText, setFindText] = createSignal(""), [matchAt, setMatchAt] = createSignal(0);
  let findField: HTMLInputElement | undefined;
  const matches = createMemo(() => {
    const query = findText().trim().toLocaleLowerCase();
    if (!finding() || !query) return [];
    return ids().filter(id => {
      const row = entries().get(id);
      if (!row) return false;
      const text = row.kind === "message" ? message(row.messageId)?.text
        : row.kind === "worker_attempt" ? workerLabel(attemptWorker(row) ?? { role: row.roleLabel ?? "Worker" })
        : row.kind === "runtime_verification" ? "Runtime verification"
        : row.kind === "decision" ? [decision(row.decisionId)?.text, decision(row.decisionId)?.answer?.text].join(" ")
        : row.kind === "fold" ? shownFold(row, ws.panels.showAllTools()).text
        : "text" in row ? row.text : "";
      return text?.toLocaleLowerCase().includes(query);
    });
  });
  const moveMatch = (step: number, from = matchAt()) => {
    const hits = matches();
    if (!hits.length) return;
    const at = ((from + step) % hits.length + hits.length) % hits.length;
    setMatchAt(at);
    const id = hits[at];
    if (entries().get(id)?.kind === "result" && (id !== resultMarker() || !currentResult()) && !opened.is(id)) opened.toggle(id);
    windowed.show(id, row => follow.scrollTo(row));
  };
  onMount(() => {
    const find = (e: KeyboardEvent) => {
      if (!visibleScreen() || props.hidden || !runtimeVisible() || e.defaultPrevented || e.altKey || e.shiftKey
        || !(e.ctrlKey || e.metaKey) || e.key.toLowerCase() !== "f"
        || document.querySelector("dialog[open]") || (e.target as Element | null)?.closest?.("input, textarea, select, [contenteditable=true]")) return;
      e.preventDefault();
      setFinding(true);
      queueMicrotask(() => { findField?.focus(); findField?.select(); });
    };
    document.addEventListener("keydown", find);
    onCleanup(() => document.removeEventListener("keydown", find));
    // A reply or message that arrives at the end of the feed, for a reader who is at its end, rises into place.
    if (scroller) onCleanup(watchArrivals(scroller, () => follow.following() && !props.model()?.session.historyLater, () => ids().at(-1)));
  });
  const team = () => <Show when={!props.sprintFeed && runtimeVisible() && factsReady()}><TeamBar m={m()} planRead={planRead} questionWaiting={questionInDock()} now={props.now} pick={props.pick} onPick={props.onPick} /></Show>;
  const [submittedQuestions, setSubmittedQuestions] = createSignal<ReadonlySet<string>>(new Set());
  const onSubmitting = (ids: string[], submitted: boolean) => setSubmittedQuestions(current => {
    const next = new Set(current);
    for (const id of ids) { if (submitted) next.add(id); else next.delete(id); }
    return next;
  });
  const questionInDock = () => !props.sprintFeed && props.model()?.mode === "live" && m().open.some(d => d.kind === "question" && !d.suspended && !d.unavailable && !submittedQuestions().has(d.id));
  return <section class="task-panel task-conversation" classList={{ "sp-conv": !!props.sprintFeed }} aria-label="Conversation" hidden={props.hidden}>
    <Show when={finding()}>
      <div class="ws-conversation-find">
        <input ref={findField} class="inp" aria-label="Find in loaded conversation" placeholder="Find in loaded conversation" value={findText()}
          onInput={e => { setFindText(e.currentTarget.value); setMatchAt(0); moveMatch(0, 0); }}
          onKeyDown={e => {
            if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); setFinding(false); }
            if (e.key === "Enter") { e.preventDefault(); moveMatch(e.shiftKey ? -1 : 1); }
          }} />
        <span aria-live="polite">{matches().length ? `${Math.min(matchAt() + 1, matches().length)} of ${matches().length}` : findText().trim() ? "No matches" : ""}</span>
        <button class="lnk" disabled={!matches().length} onClick={() => moveMatch(-1)}>Previous</button>
        <button class="lnk" disabled={!matches().length} onClick={() => moveMatch(1)}>Next</button>
        <button class="lnk" onClick={() => setFinding(false)}>Close find</button>
      </div>
    </Show>
    <div class="timeline" role="region" aria-label="Conversation history" tabIndex={0} classList={{ "ws-history-end": partialTail() !== undefined }} ref={scroller} aria-busy={loading() ? "true" : undefined} onKeyDown={enterHistory} onScroll={() => {
      follow.onScroll(syncWindow);
      measureCoordinator();
      checkEarlier(true);
      checkLater();
    }}>
      <div class="tl-in">
        {/* The sprint's brief and saved answers are part of the conversation: while its first reads are out, only the skeleton shows. */}
        <Show when={!loading()}>{props.sprintFeed?.brief}</Show>
        <Show when={loading()}><Skeleton kind="conversation" label="Loading the conversation…" /></Show>
        <Show when={props.model() && !loading()}>
          <Show when={!props.sprintFeed}><Brief m={m()} active={visibleScreen() && !props.hidden} /></Show>
          <Show when={factsReady() && !props.sprintFeed && m().view.task.releaseQualification}>{qualification => <ReleaseChecks projectId={m().view.task.projectId} taskId={m().view.id} qualification={qualification()} />}</Show>
          <Show when={factsReady() && !props.sprintFeed && m().view.task.projectReleaseQualification && ws.can(FEATURES.projectRelease) && ws.store.projectRelease}>{port => <ProjectCiEvidence port={port()} taskId={m().view.id} projectId={m().view.task.projectId} started={!!m().view.task.executionId} active={visibleScreen() && !props.hidden} />}</Show>
          <HistoryState m={m()} />
        </Show>
        <Show when={runtimeVisible()}>
        <Show when={follow.reserving()}><ReserveSkeleton ref={el => (reserve = el)} /></Show>
        <Earlier m={m()} />
        <Show when={factsReady() && m().planRevision !== undefined}>
          <Fold text={`Plan · ${planProgress(m())}`} open={opened.is("accepted-plan")} onToggle={() => opened.toggle("accepted-plan")}>
            {() => <Plan m={m()} read={planRead} />}
          </Fold>
        </Show>
        <windowed.Feed onMeasure={syncHistory}>{id => <>{saved?.before(id)}<Switch>
          <Match when={entry(id).kind === "runtime_verification"}>{(() => {
            const row = () => entry(id) as Extract<TimelineEntry, {kind: "runtime_verification"}>;
            return <ConversationVerification row={row()} commands={m().session.verificationCommands ?? []}
              summary={m().session.verificationCommands ? undefined : m().session.verificationRuns?.find(run => run.runId === row().runId)} taskId={m().view.id}
              state={opened} />;
          })()}</Match>
          <Match when={entry(id).kind === "worker_attempt"}>{(() => {
            const row = () => entry(id) as Extract<TimelineEntry, {kind: "worker_attempt"}>;
            const archived = (r: Extract<TimelineEntry, {kind: "worker_attempt"}>) => m().archivedDispatches.get(r.workerId)?.attemptId === r.attemptId;
            // One presentation for one worker or many: the same card and row component, so a second worker adds a row.
            return <Show when={teams().get(id) as Extract<TimelineEntry, {kind: "worker_attempt"}>[] | undefined}>
              {rows => <ConversationTeam rows={rows()} worker={attemptWorker} archived={archived} taskId={m().view.id} machine={m().view.machine.id} now={props.now} state={opened} />}
            </Show>;
          })()}</Match>
          <Match when={entry(id).kind === "result" && !planning()}>{(() => {
            const row = () => entry(id) as Extract<TimelineEntry, {kind: "result"}>;
            const scope = () => {
              const { project, task } = m().view;
              return row().paged && task.executionId ? { projectId: project.id, taskId: task.id, executionId: task.executionId, sourceEventId: row().sourceEventId } : undefined;
            };
            return <Show when={currentResult() && id === resultMarker()}
              fallback={<PreviousResult version={row().version} text={row().text} reason={id === resultMarker() ? held() : null}
                scope={scope()} active={shown()} open={opened.is(id)} toggle={() => opened.toggle(id)} />}>{currentCard()}</Show>;
          })()}</Match>
          <Match when={entry(id).kind === "cortex"}>{(() => {
            const row = () => entry(id) as Extract<TimelineEntry, { kind: "cortex" }>;
            const text = () => row().text;
            return <Show when={id !== finalReplyInCard()}><ConversationReply text={text()} at={row().at}
              latest={id === latestCoordinator() && !m().session.historyLater} /></Show>;
          })()}</Match>
          <Match when={entry(id).kind === "said"}>{(() => {
            const text = () => (entry(id) as Extract<TimelineEntry, { kind: "said" }>).text;
            // The runtime's record of this message (same text), when the facts carry it: its files and delivery state.
            const sent = () => sentByText().get(text().trim());
            const notice = () => runtimeMergeNotice(text(), sent()?.id);
            return <Show when={!notice()} fallback={<RuntimeNotice text={notice()!} at={sent()?.at ?? null} />}><div class="mine"><ResultText breaks text={text()} /><AttachChips files={sent()?.attachments} open /></div>
              <Show when={sent()} fallback={<MessageTools text={text()} end />}>{s => <div class="mine-meta"><I n="check" s={12} />{messageDelivery(s(), paused())}<CopySource text={text()} /></div>}</Show></Show>;
          })()}</Match>
          <Match when={entry(id).kind === "fold"}>{(() => {
            const f = () => entry(id) as Extract<TimelineEntry, { kind: "fold" }>;
            const shown = () => shownFold(f(), ws.panels.showAllTools());
            return <Show when={shown().text}>
              <Fold text={shown().text} open={opened.is(id)} onToggle={() => opened.toggle(id)}>
                {() => <TextSteps steps={shown().steps} taskId={m().view.id} view={viewOfText} state={opened} scope={id} />}
              </Fold>
            </Show>;
          })()}</Match>
          <Match when={entry(id).kind === "message"}>{(() => {
            const x = () => message((entry(id) as Extract<TimelineEntry, { kind: "message" }>).messageId);
            const notice = () => runtimeMergeNotice(x().text, x().id);
            return <Show when={!notice()} fallback={<RuntimeNotice text={notice()!} at={x().at} />}>
              <div class="mine"><ResultText breaks text={x().text} /><AttachChips files={x().attachments} open /></div>
              <div class="mine-meta"><I n="check" s={12} />{messageDelivery(x(), paused())}<Show when={x().at !== null}><span>{clock(x().at)}</span></Show><CopySource text={x().text} /></div>
            </Show>;
          })()}</Match>
          <Match when={entry(id).kind === "decision"}>{(() => {
            const d = () => decision((entry(id) as Extract<TimelineEntry, { kind: "decision" }>).decisionId);
            return <Show when={d() && !activeDecisionIds().has(d().id)}><DecisionCard m={m()} d={d()} now={props.now} responses={permissionResponses} /></Show>;
          })()}</Match>
          <Match when={entry(id).kind === "line"}>{(() => {
            const l = () => entry(id) as Extract<TimelineEntry, { kind: "line" }>;
            return <div class={`answered${l().rule ? " ws-rule" : ""}`}><I n={l().icon} s={14} /><span>{l().text}</span><Show when={l().at !== null}><span class="faint">{clock(l().at)}</span></Show></div>;
          })()}</Match>
          <Match when={entry(id).kind === "divider"}>
            <div class="divide" role="separator">{(entry(id) as Extract<TimelineEntry, { kind: "divider" }>).text}</div>
          </Match>
        </Switch></>}</windowed.Feed>
        {/* Newer rows are read as the reader nears them (checkLater): before and while that happens the strip is the same quiet
            skeleton as the earlier edge, its words and Show newer being for screen readers and the keyboard. Only a failed read
            says so, with Retry; the Latest pill below goes to the end. */}
        <Show when={m().session.historyLater}>{later => <div class="ws-later" data-follow-skip="">
          <Switch>
            <Match when={later().state === "loading"}><LoadingStrip label="Loading newer conversation…" /></Match>
            <Match when={later().state === "failed"}>
              <div class="answered" role="alert"><I n="alert" s={14} /><span>Newer conversation could not be read.</span>
                <button type="button" class="lnk" onClick={() => ws.store.loadLaterHistory(m().view.id)}>Retry</button></div>
            </Match>
            <Match when={true}><EdgeStrip note="Newer conversation is not shown." label="Show newer" onShow={() => ws.store.loadLaterHistory(m().view.id)} /></Match>
          </Switch>
        </div>}</Show>
        <Show when={!props.sprintFeed && factsReady()}><SentMessages place={sentHere()} /></Show>
        <Show when={factsReady() && !hasResultHistory() && !!held() && !planning() && m().view.task.result}>{result => {
          const id = () => `legacy-result:${result().sourceVersion ?? result().version}`;
          return <PreviousResult version={String(result().version)} text={result().summary} reason={held()}
            open={opened.is(id())} toggle={() => opened.toggle(id())} />;
        }}</Show>
        </Show>
        <Show when={!loading()}>{saved?.tail}</Show>
        <Show when={runtimeVisible() && factsReady() && (m().mode === "live" || (m().mode === "automatic" && m().view.filesWait))}>
          <ConversationStatus m={m()} stranded={stranded()} />
        </Show>
        {/* Current controls follow all retained rows, including late messages. The feed can still be scrolled
            independently of the composer; tall batches never take space away from the reading viewport. */}
        <Show when={runtimeVisible() && !factsReady()}><LoadingStrip label="Loading workers and results…" /></Show>
        <div class="conversation-actions">
          <Show when={keepOwnerActions()}>
          <div class="conversation-actions" hidden={actions().length === 0 && !waiting() && !tailResult()}>
            <Keyed each={actions()} by={group => group.key}>{group =>
              <Show when={group().decisions[0].kind === "question"} fallback={<DecisionCard m={m()} d={group().decisions[0]} now={props.now} responses={permissionResponses} />}>
                <Questions m={m()} onSubmitting={onSubmitting} asks={group().decisions} now={props.now} />
              </Show>
            }</Keyed>
            {/* The decision card usually arrives within a moment of opening the task: the stand-in shows only if it does not. */}
            <Show when={waitingShown()}><Waiting m={m()} /></Show>
            <Show when={tailResult()}>{currentCard()}</Show>
          </div>
          </Show>
          <Show when={props.route && props.model() && !planning()}><OwnerHoldCard m={m()} route={props.route!} /><UnconfirmedCard m={m()} route={props.route!} recheck={props.recheck} /><DeadEndCard m={m()} /><TaskOwnerActions task={m().view.id} /></Show>
          <Show when={!loading()}>{saved?.actions}</Show>
          {props.actions}
          <Show when={props.route && props.model() && !planning()}><TaskActions view={m().view} place="conversation" closeInDock={props.closeInDock} /></Show>
        </div>
      </div>
    </div>
    {/* Everything pinned below the feed is in the dock. Latest hangs over the feed, not over a decision card. */}
    <div class="dock">
      <Pill follow={{ ...follow, jump: jumpLatest }} />
      <Show when={coordinatorOutside()}><button type="button" class="lnk ws-latest-coordinator" onClick={showLatestCoordinator}>Show latest coordinator message</button></Show>
      <FirstViewNotice view={first} />
      {/* The task composer remains present for every retained task state. A stale
          capability/read must not replace the owner's message field with only a
          team bar; MessageComposer preserves the draft and reports a real refusal. */}
      <Show when={!props.sprintFeed || ws.can(capabilityOf("plan_message"))} fallback={team()}>
        <Composer model={props.model} registerChanges={action => { changeDraft = action; props.registerChanges?.(action); }} status={team()} team={<Show when={!props.sprintFeed}><div class="conversation-result-actions" ref={setResultControls} /></Show>} folded={props.sprintFeed ? props.model()?.open.some(d => d.kind === "question") : questionInDock()} onUnsent={props.sprintFeed?.onUnsent} />
      </Show>
    </div>
  </section>;
}

function WorkerCard(props: { w: Worker; now: number; to: Route; selected: boolean }) {
  const ws = useWs();
  const f = () => workerState(props.w);
  const line = () => props.w.stopReason ?? props.w.result?.blockerDetail ?? (props.w.waitsFor ? `Waits for ${props.w.waitsFor}` : reviewLine(props.w) ?? (isFinished(props.w) ? resultPreview(props.w.result?.summary ?? props.w.goal) : props.w.now ?? props.w.goal));
  const elapsed = () => duration(elapsedOf(props.w, props.now));
  return <A class="wcard" data-worker={props.w.id} role="tab" to={props.to} aria-selected={props.selected ? "true" : "false"}>
    <span class="l1"><span class="ic"><I n={f().icon} s={14} class={`${f().spin ? "spin " : ""}${f().tone === "st-idle" ? "faint" : f().tone}`} /></span>{workerLabel(props.w)}<span class={`st ${f().tone}`}>{f().label}</span></span>
    <span class="l2 trunc" style={{ display: "block" }}>{line()}</span>
    <span class="l3"><Show when={ws.route(props.w.route)}>{route => <span>{route()}</span>}</Show><Show when={elapsed()}><span>{elapsed()}</span></Show>
      <Show when={contextOf(props.w.context)}>{c => <span>Context {c().percent}%</span>}</Show><Show when={props.w.usage !== null}><span>Usage {tokens(props.w.usage!)}</span></Show></span>
  </A>;
}

/** Worker assignments by lane, with earlier attempts grouped under their plan step. */
export function WorkersList(props: { m: SessionModel; now: number; pick: string; assignmentsOnly?: boolean }) {
  const routes = useTaskRoutes(() => ({ machine: props.m.view.machine.id, id: props.m.view.id }));
  const at = (worker: string): Route => routes.workers(worker);
  const lane = (name: "execution" | "review") => props.m.workers.filter(w => w.lane === name && !isFinished(w));
  const workersById = createMemo(() => new Map(props.m.workers.map(w => [w.id, w])));
  const finished = createMemo(() => new Map(attemptsByNode(props.m.finished).map(group => [group.latest.id, group.earlier])));
  const moveFocus = (event: KeyboardEvent) => {
    if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
    if (!(event.target instanceof HTMLElement) || event.target.getAttribute("role") !== "tab") return;
    if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) return;
    const tabs = [...(event.currentTarget as HTMLElement).querySelectorAll<HTMLElement>('[role="tab"]')];
    const index = tabs.indexOf(event.target);
    const next = event.key === "Home" ? 0 : event.key === "End" ? tabs.length - 1
      : (index + (event.key === "ArrowDown" ? 1 : -1) + tabs.length) % tabs.length;
    event.preventDefault();
    tabs[next]?.focus();
  };
  const check = () => verificationFace(props.m);
  // A component, not a call inside the list: a call would redraw every card whenever the task moved on, and a
  // card replaced between press and release swallows the click.
  const Group = (g: { title: string; list: Worker[] }) => <Show when={g.list.length > 0}>
    <div class="wg">{g.title}<Count n={g.list.length} /></div>
    <Capped each={g.list.map(w => w.id)} keep={id => id === props.pick} noun="workers">{id => <WorkerCard w={workersById().get(id)!} now={props.now} to={at(id)} selected={props.pick === id} />}</Capped>
  </Show>;
  // One card by id: it keeps its element while the machine refreshes the worker it shows.
  const Card = (c: { id: string }) => <Show when={workersById().get(c.id)}>{w => <WorkerCard w={w()} now={props.now} to={at(c.id)} selected={props.pick === c.id} />}</Show>;
  return <div class="wlist" onKeyDown={moveFocus} role="tablist" aria-orientation="vertical" aria-label="Workers">
    {/* What the task spent so far, as its engines reported it. */}
    <Show when={!props.assignmentsOnly}><SpendLine task={props.m.view.task} /></Show>
    <Group title="Execution" list={lane("execution")} />
    <Group title="Review" list={lane("review")} />
    <Show when={!props.assignmentsOnly}><div class="wg">Verification</div>
    <A class="wcard lane" data-worker={VERIFICATION} role="tab" to={at(VERIFICATION)} aria-selected={props.pick === VERIFICATION ? "true" : "false"}>
      <span class="l1"><span class="ic"><I n={check().icon} s={14} class={check().spin ? `spin ${check().tone}` : check().tone === "st-idle" ? "faint" : check().tone} /></span><span class="trunc">Runtime verification</span></span>
      <span class={`l2 ws-vstatus st ${check().tone}`}>{check().label}</span>
      <span class="l2 trunc" style={{ display: "block" }}>Automatic, not a worker</span>
    </A>
    </Show>
    {/* Finished workers by plan step: the newest attempt of each step, its earlier attempts folded under it. */}
    <Show when={props.m.finished.length > 0}>
      <div class="wg">Finished<Count n={props.m.finished.length} /></div>
      <Capped each={[...finished().keys()]} keep={id => id === props.pick || (finished().get(id) ?? []).some(w => w.id === props.pick)} noun="finished workers">{id => {
        const earlier = () => finished().get(id) ?? [];
        const [open, setOpen] = createSignal(false);
        const shown = () => open() || earlier().some(w => w.id === props.pick);
        return <>
          <Card id={id} />
          <Show when={earlier().length > 0}>
            <button class="lnk ws-attempts" aria-expanded={shown() ? "true" : "false"} onClick={() => setOpen(!shown())}>
              {shown() ? "Hide" : "Show"} {earlier().length} earlier attempt{earlier().length === 1 ? "" : "s"} of this step</button>
            <Show when={shown()}><For each={earlier().map(w => w.id)}>{key => <Card id={key} />}</For></Show>
          </Show>
        </>;
      }}</Capped>
    </Show>
    <Show when={props.m.archivedDispatches.size > 0}>
      <div class="wg">Recorded attempts<Count n={props.m.archivedDispatches.size} /></div>
      <Capped each={[...props.m.archivedDispatches.values()].reverse()} keep={row => row.workerId === props.pick} noun="recorded attempts">{row =>
        <A class="wcard" role="tab" to={at(row.workerId)} data-worker={row.workerId} aria-selected={props.pick === row.workerId}>
          <span class="l1">{row.roleLabel ?? "Worker"}<span class={`st ${dispatchFace(row).tone}`}>{dispatchFace(row).label}</span></span>
          <Show when={dispatchReason(row)}>{reason => <span class="l2 trunc">{reason()}</span>}</Show>
          <span class="l3">{row.at == null ? "" : clock(row.at)}</span>
        </A>}
      </Capped>
    </Show>
    <Show when={!props.assignmentsOnly}><WriteDenials m={props.m} /></Show>
  </div>;
}

/** The owner's `deny-write` paths in force for this task (runtime facts): path, when set, and Remove, which lifts that one denial only. */
function WriteDenials(props: { m: SessionModel }) {
  const ws = useWs();
  const denials = () => props.m.view.task.writeDenials ?? [];
  return <Show when={denials().length > 0}>
    <div class="wg">Write denials<Count n={denials().length} /></div>
    <For each={denials()}>{d => <div class="wcard lane" aria-label={`Write denied: ${d.path}`}>
      <span class="l1"><span class="ic"><I n="lock" s={14} class="faint" /></span><span class="mono trunc">{d.path}</span>
        <button class="btn btn-line btn-sm" {...ws.needs("allow_write")} aria-label={`Remove the write denial for ${d.path}`}
          onClick={() => ws.run({ type: "allow_write", taskId: props.m.view.id, path: d.path })}>Remove</button></span>
      <span class="l2 trunc" style={{ display: "block" }}>Set by your message{d.setAt !== null ? ` ${clock(d.setAt)}` : ""}. Writes there are refused.</span>
    </div>}</For>
  </Show>;
}

function WorktreeRecovery() {
  const ws = useWs();
  return <div class="note-panel task-panel" role="status"><span class="w500">Worktree unavailable</span><span>{ws.t("worktreeUnavailable")}</span>
    <button class="btn btn-line btn-sm" onClick={() => void ws.store.reload()}>Refresh</button></div>;
}

/** The same Changes tab carries the diff review, Ready to merge and the conflict, so a task's state decides what it opens on. */
function ChangesTab(props: { requestChanges: () => void; m: SessionModel; route: TaskRoute; viewState: ChangesViewState }) {
  const ws = useWs();
  const merges = (m: SessionModel) => { const t = m.view.task; return !m.view.automaticFact && (inConflict(t) || t.status === "ready_to_merge" || t.integration?.method === "squash" || t.integration?.method === "commit"); };
  // A board read that lands before its facts shows the task without the overlay that lifts it to Ready to merge, and a read
  // after a refused command can come back that way. That gap is no answer: the last confirmed model stays until the next
  // facts read installs and says otherwise.
  const held = { installs: 0 };
  const shown = createMemo<SessionModel>(prev => {
    const installs = ws.store.factsInstalls(), now = props.m;
    if (now.view.project.hasGit !== false && ws.store.mode === "real" && prev && prev.view.id === now.view.id && !merges(now) && merges(prev) && installs === held.installs) return prev;
    held.installs = installs;
    return now;
  }, props.m);
  const m = () => shown();
  const t = () => m().view.task;
  const unavailable = () => { const c = t().checkout; return c.kind === "worktree" && c.unavailable; };
  return <Switch fallback={<ChangesPanel requestChanges={props.requestChanges} m={m()} route={props.route} viewState={props.viewState} />}>
    <Match when={m().view.project.hasGit === false}><ChangesPanel requestChanges={props.requestChanges} m={m()} route={props.route} viewState={props.viewState} /></Match>
    <Match when={unavailable()}><WorktreeRecovery /><ChangesPanel requestChanges={props.requestChanges} m={m()} route={props.route} viewState={props.viewState} /></Match>
    <Match when={props.route.sub === "conflict" && (!!t().merge?.conflictId || !m().view.automaticFact)}><ConflictPanel m={m()} route={props.route} /></Match>
    <Match when={props.route.sub === undefined && (inConflict(t()) || !!t().merge?.freshChecks || merges(m()))}><ReadyPanel m={m()} route={props.route} /></Match>
  </Switch>;
}

function CodeTab(props: { m: SessionModel; route: TaskRoute }) {
  const ws = useWs();
  const repo = () => repoOf(ws.store.state(), props.m.view.project.id);
  const checkout = () => taskCheckout(ws.store.state(), props.m.view.task);
  const at = (file?: string, line?: number): Route => ({ name: "task", machine: props.route.machine, task: props.route.task, tab: "code", file, line });
  const lost = () => { const c = props.m.view.task.checkout; return props.m.view.project.hasGit !== false && c.kind === "worktree" && c.unavailable; };
  return <Show when={repo() && checkout()} fallback={lost() ? <WorktreeRecovery /> : <div class="note-panel task-panel"><span class="w500">No files for this task</span><span>{ws.t(props.m.view.project.hasGit === false ? "noCodeWithoutGit" : "noCode")}</span></div>}>
    <section class="task-panel" aria-label="Code"><CodeView repo={repo()!} checkout={checkout()!} file={props.route.file} line={props.route.line} at={at} /></section>
  </Show>;
}

const firstPick = (m: SessionModel) => (m.running[0] ?? m.active[0] ?? m.workers[0])?.id ?? CORTEX;

/** The approved task session. Everything on it comes from the port. */
export function TaskPage(props: { id: string }) {
  const ws = useWs();
  const changesView: ChangesViewState = {};
  const model = createMemo<SessionModel>(prev => sessionModel(ws.store.index(), props.id) ?? prev!);
  const address = () => ws.router.route() as TaskRoute;
  const [selectedResult, selectResult] = createSignal<ResultChatTarget>();
  const open = ws.panels.rightPanelVisible;
  const route = createMemo(() => {
    const current = address();
    if (!open() || (current.tab === "changes" && model()?.view.project.hasGit === false)) return taskAt(current, open() ? "workers" : undefined);
    return hasTaskPanelDestination(current, !!(ws.store.sideChat || selectedResult())) ? current : taskAt(current, "workers");
  });
  createEffect(on(address, current => {
    if (current.name === "task" && current.worker === CORTEX) ws.router.go(taskAt(current), { replace: true });
  }));
  const now = useTicker();
  const tab = () => route().tab;
  const pick = () => route().worker ?? firstPick(model());
  const workerAt = (worker: string): Route => ({ name: "task", machine: route().machine, task: route().task, tab: "workers", worker });
  const onPick = (key: string) => ws.go(workerAt(key));
  const m = () => model();
  const conversationRoute = createMemo(() => taskAt({ name: "task", machine: m().view.machine.id, task: props.id }));
  let changeDraft: ((suggestion?: string) => boolean) | undefined;
  const closeDock = () => ws.panels.setRightPanel(false);
  const closeInDock = () => {
    const { task, target, automaticFact } = m().view;
    return tab() === "changes" && route().sub === undefined && !automaticFact && task.status === "ready_to_merge"
      && !(task.checkout.kind === "worktree" && task.checkout.unavailable)
      && task.integrationFacts?.targetBranch === target && task.integrationFacts.alreadyInTarget;
  };
  const openChat = () => { selectResult(undefined); ws.go(taskAt(route(), "chat")); };
  const askAboutResult = () => {
    const result = m().view.task.result;
    if (!result?.sourceVersion || !result.digest || stale(m().view.task)) return;
    selectResult({ taskId: props.id, sourceVersion: result.sourceVersion, version: result.version, digest: result.digest });
    ws.go(taskAt(route(), "chat"));
  };
  createEffect(on(() => props.id, () => selectResult(undefined), { defer: true }));
  createBodyMark("tab", () => "conversation");
  createBodyMark("stop", () => ["paused", "stopping"].includes(m().view.task.status) ? "stopped" : undefined);
  // A narrow window holds the sidebar away on every page: the workspace shell does it (workspace.tsx).
  const shown = useContext(ScreenActive);
  createEffect(on(() => shown() && open() && tab() === "workers", visible => {
    if (visible) void ws.store.refreshProjectFacts(m().view.project.id, false, props.id, true);
  }, { defer: true }));
  createEffect(on(() => shown() && address().tab === "terminal" && ws.terminalAvailable(), openTerminal => {
    if (openTerminal && !ws.panels.terminalOpen()) ws.toggleTerminal();
  }));
  createEffect(() => {
    if (!ws.demo?.autoplay() || !shown()) return;
    const timer = setInterval(() => ws.demo?.step(props.id), 3500);
    onCleanup(() => clearInterval(timer));
  });
  const stopping = () => m().workers.filter(w => w.status === "unknown").length;
  // Each strip is one item for the life of the page, so a change of words never redraws the rest of the lane.
  const stoppingItem: StripItem = { id: "stopping", tone: "warn", icon: <I n="loader" s={14} class="spin st-warn" />, domId: taskWhyId(props.id),
    get text() { return `Stopping. ${stopping() ? `${stopping()} worker${stopping() === 1 ? " is" : "s are"} not confirmed as stopped.` : "The stop is not confirmed yet."} Close and Archive stay off until it is.`; },
    action: <button class="btn btn-line btn-sm" {...ws.needs("confirm_stop")} onClick={() => ws.run({ type: "confirm_stop", taskId: props.id, now: ws.store.clock() })}>Retry</button> };
  // Days before cleanup come from the machine's retention, read only for an archived task's page.
  useWantOverview(() => m().mode === "archived");
  const archived: StripItem = { id: "archived", tone: "info", icon: <I n="archive" s={14} class="faint" />, get text() { return ws.store.overviewLoaded() ? `Archived, read-only. ${daysLeft(archiveRow(ws.store.index(), m().view).left)} before cleanup.` : "Archived, read-only."; },
    action: <button class="btn btn-line btn-sm" {...ws.needs("restore_task")} onClick={() => ws.run({ type: "restore_task", taskId: props.id, now: ws.store.clock() })}><I n="undo" s={12} />Restore</button> };
  const [checking, setChecking] = createSignal(false), [rechecked, setRechecked] = createSignal(false);
  const recheck = async () => {
    if (checking()) return;
    setChecking(true); setRechecked(false);
    try { await ws.store.reload(); setRechecked(true); }
    finally { setChecking(false); }
  };
  const offline: StripItem = { id: "offline", tone: "info", icon: <I n="alert" s={14} />,
    get text() { return <>
      <strong>{m().mode === "unconfirmed" ? "Task state not confirmed." : "Machine disconnected."}</strong>{" "}
      {checking() ? "Re-checking the latest state. Sending and task controls stay off." :
        rechecked() && (ws.store.lastReadFailed?.() || ws.store.readIssue()) ? "Re-check could not read the latest state. Try again, or open " :
        m().mode === "unconfirmed" ? `${rechecked() ? "Still not confirmed. " : ""}The machine is connected, but it cannot confirm whether this task is running or stopped. Re-check, or open ` :
        "This machine cannot be reached. Re-check the connection, or open "}
      <Show when={!checking()}>Machine settings → <A class="lnk" to={{ name: "settings", machine: m().view.machine.id, section: "diagnostics" }}>Diagnostics</A>. <Confirmed at={m().view.task.lastConfirmedAt} /></Show>
    </>; },
    action: <button class="btn btn-line btn-sm" aria-busy={checking() ? "true" : undefined} onClick={() => void recheck()}>Re-check state</button> };
  // A recorded recovery reason is shown in words, with the one action that applies (`resumeState`); Stop and Close task stay
  // available. Only a recovery that waits for the owner reads as one: a recovery that waits for exit evidence, or continues by
  // itself, gets its own line and never suggests Continue or a message to continue.
  const run = createMemo(() => resumeState(m().view));
  const interrupted: StripItem = { id: "interrupted", tone: "info", icon: <I n="pause" s={14} />, get text() {
    const reason = m().view.task.issue, retry = run()?.action === "retry_task";
    return !reason || reason === "turn_interrupted" ? `This turn was interrupted and waits for you. Send a message to continue from the recorded state${retry ? ", or use Continue" : ""}. Nothing has been restarted.`
      : `${sentence(inTask(stopReason(reason)))} It waits for you. Send a message to continue from the recorded state, or use ${retry ? "Continue, " : ""}Stop or Close task. Nothing has been restarted.`;
  } };
  // The runtime continues the task by itself: say so, so the owner does not look for a button that is not needed.
  const recovering: StripItem = { id: "recovering", tone: "info", icon: <I n="loader" s={14} class="spin" />, get text() { return `Recovering automatically. ${run()?.why ?? ""}`; } };
  // A pause or a recovery whose stop or process exit is not confirmed: Resume and Continue stay off and this says why.
  const externalStopping = () => stoppingForExternalClose(m().view.task);
  const externalStopShown = createPersisting(externalStopping, EXTERNAL_STOP_DETAIL_DELAY);
  const externalStop: StripItem = { id: "external-stop", tone: "warn", role: "status", icon: <I n="loader" s={14} class="spin st-warn" />, get text() { return externalExitDetail(m().view); } };
  const evidence: StripItem = { id: "evidence", tone: "warn", icon: <I n="hourglass" s={14} class="st-warn" />, get text() { return `${run()?.text ?? ""}. ${run()?.why ?? ""}`; } };
  // A cancelled or failed run is final: say it is not resumed, instead of leaving the owner to look for Resume.
  const final: StripItem = { id: "final", tone: "info", icon: <I n="x-circle" s={14} class="faint" />, get text() { return run()?.why ?? ""; } };
  // The owner's confirmed merge waits for files another task still writes: it runs by itself, and the owner may withdraw it.
  const queuedMerge: StripItem = { id: "queued-merge", tone: "info", role: "status", icon: <I n="hourglass" s={14} class="st-run" />,
    get text() { const q = queuedSquash(m().view.task); return q ? queuedSquashLine(q) : ""; },
    action: <button class="btn btn-line btn-sm" data-cancel-queued-merge {...ws.needs("cancel_queued_merge")} onClick={() => {
      const queued = m().view.task.merge?.queuedSquash;
      if (queued?.state === "waiting") void ws.busy(ws.run({ type: "cancel_queued_merge", taskId: props.id, queuedSquashRef: queued.ref, now: ws.store.clock() }));
    }}>Cancel queued merge</button> };
  const releasedMerge: StripItem = { id: "released-merge", tone: "warn", role: "status", icon: <I n="alert" s={14} class="st-warn" />, get text() { return releasedSquash(m().view.task) ?? ""; } };
  const unverified: StripItem = { id: "unverified", tone: "warn", icon: <I n="alert" s={14} class="st-warn" />, text: "Not verified. This task was closed as is, and the warning stays with its result." };
  // Authentication loss is an owner action, even when another engine is still
  // servicing the workspace. Keep it on the task status lane so it cannot be
  // hidden behind the worker or result panels.
  const [signInBusy, setSignInBusy] = createSignal(false);
  const [signInError, setSignInError] = createSignal<string | null>(null);
  const [signInNotice, setSignInNotice] = createSignal<string | null>(null);
  const authEngine = () => {
    const value = m().view.task.spend?.authIncident?.engine;
    return value === "claude-agent-acp" || value === "codex-acp" ? value : null;
  };
  const authLabel = () => authEngine() === "codex-acp" ? "Codex" : authEngine() === "claude-agent-acp" ? "Claude" : "the engine";
  const authIncident = () => m().view.task.spend?.authIncident ?? null;
  const authResolved = () => {
    const incident = authIncident();
    if (!incident?.connectionId) return false;
    const connection = m().view.machine.connections.find(c => c.id === incident.connectionId);
    if (!connection || connection.state !== "connected" || connection.checkedAt == null) return false;
    const checkedAt = connection.checkedAt < 10_000_000_000 ? connection.checkedAt * 1000 : connection.checkedAt;
    return checkedAt >= incident.at;
  };
  const signInEngine = async () => {
    if (signInBusy()) return;
    setSignInBusy(true); setSignInError(null); setSignInNotice(null);
    const engine = authEngine();
    if (!engine) { setSignInError("The engine could not be identified from the recorded failure."); setSignInBusy(false); return; }
    try {
      await ws.store.machineAction("native.engine_login", { engine });
      setSignInNotice(`Finish signing in to ${authLabel()} in the terminal, then check the connection.`);
    }
    catch (error) { setSignInError(error instanceof Error ? error.message : String(error)); }
    finally { setSignInBusy(false); }
  };
  const recheckEngine = async () => {
    if (signInBusy()) return;
    const engine = authEngine();
    if (!engine) return;
    setSignInBusy(true); setSignInError(null); setSignInNotice(null);
    try {
      const result = await ws.store.machineAction("engine.connection", { action: "recheck", engine });
      await ws.store.reload();
      setSignInNotice(typeof result.message === "string" ? result.message : `${authLabel()} connection checked.`);
    } catch (error) { setSignInError(error instanceof Error ? error.message : String(error)); }
    finally { setSignInBusy(false); }
  };
  const engineAuth: StripItem = {
    id: "engine-auth", tone: "warn", icon: <I n="shield" s={14} class="st-warn" />,
    get text() {
      return <><strong>{authLabel()} needs sign-in.</strong>{" "}
        {ws.shell.kind === "phone" ? "Sign in on your computer to reconnect this account." : "Reconnect this account to make it available for new work."}
        <Show when={signInNotice()}>{note => <> {note()}</>}</Show>
        <Show when={signInError()}>{error => <span role="alert"> {error()}</span>}</Show>
      </>;
    },
    get action() {
      if (ws.shell.kind === "phone") return undefined;
      return <>
        <button type="button" class="btn btn-line btn-sm" disabled={signInBusy()} onClick={() => void signInEngine()}>Sign in to {authLabel()}</button>
        <button type="button" class="btn btn-line btn-sm" disabled={signInBusy()} onClick={() => void recheckEngine()}>Check again</button>
      </>;
    },
  };
  // A conflict with the task's coordinator reads as Cortex at work, not as a warning for the owner.
  const titleWhy: StripItem = { id: "title-why", tone: "info", get icon() { return finishHandoff(m().view.task) ? <I n="loader" s={14} class="spin st-run" /> : <I n="alert" s={14} class="st-warn" />; }, domId: taskWhyId(props.id), get text() { return titleBlock(m()) ?? ""; } };
  // The same brief owner wait during an interruption the runtime continues by itself: drawn only once it lasts.
  const heldShown = createSteady(() => m().mode === "live" && !m().view.ownerDecision && m().view.task.observedPhase === "recovery" && run()?.kind === "held", { showAfter: 35000 });
  const status = createMemo<StripItem[]>(() => [
    ...(m().mode === "stopping" ? [stoppingItem] : []),
    ...(m().mode === "archived" ? [archived] : []),
    ...(["offline", "unconfirmed"].includes(m().mode) ? [offline] : []),
    ...(heldShown() ? [interrupted] : []),
    ...(run()?.kind === "automatic" && m().view.task.observedPhase === "recovery" && m().view.task.status === "working" ? [recovering] : []),
    ...(externalStopping() ? (externalStopShown() ? [externalStop] : [])
      : run()?.kind === "evidence" && (m().mode === "paused" || m().mode === "live") ? [evidence] : []),
    ...(run()?.kind === "final" && (m().mode === "ended" || (m().mode === "review" && m().view.task.status === "failed")) ? [final] : []),
    ...(queuedSquash(m().view.task) ? [queuedMerge] : releasedSquash(m().view.task) ? [releasedMerge] : []),
    ...(m().view.task.notVerifiedByCortex && m().view.task.closedAs === "as_is" ? [unverified] : []),
    ...(authIncident() && authEngine() && !authResolved() ? [engineAuth] : []),
    ...(m().view.task.closedAs === "unconfirmed" ? [{
      id: "closed-unconfirmed", tone: "warn" as const, icon: <I n="alert" s={14} />,
      text: <>You closed this task without verification. Its records still disagree. <A class="lnk" to={{ name: "settings", machine: m().view.machine.id, section: "diagnostics" }}>Open Diagnostics</A>.</>,
    }] : []),
    ...(m().mode !== "stopping" && titleBlock(m()) ? [titleWhy] : []),
  ]);
  return <ResultScope.Provider value={() => ({ projectId: m().view.project.id, taskId: props.id })}>
    <ReportReader projectId={m().view.project.id} taskId={props.id}>
    <Page class="l-work l-task" scroll="none" status={<StatusLane items={status()} hideActions />}>
      <div class="main-body task-conversation-workspace">
        <div class="task-conversation-layout">
          <div class="task-body task-conversation-column" inert={open() && ws.compactControls?.()}>
            <Conversation askAboutResult={m().view.task.result?.sourceVersion && ws.store.resultQa && ws.can(FEATURES.resultQa) ? askAboutResult : undefined} registerChanges={action => { changeDraft = action; }} model={model} now={now()} pick={pick()} onPick={onPick} route={conversationRoute()} reviewInDock={tab() === "changes"} closeInDock={closeInDock()} recheck={offline.action} actions={
              <For each={status().filter(item => item.action && (item !== offline || m().mode === "offline"))}>{item =>
                <ActionBar place="card">{item.action}</ActionBar>
              }</For>
            } />
          </div>
          <Show when={ws.compactControls?.()}><button type="button" class="ws-right-backdrop" data-open={open() ? "" : undefined} tabindex="-1" aria-hidden={open() ? undefined : "true"} aria-label="Dismiss work panel" onClick={closeDock} /></Show>
          <WorkDock open={open()} route={route()} changes={m().session.changes?.files} close={closeDock}>
            <Show when={shown() && (open() || dockPeek())}><Switch>
              <Match when={tab() === "workers"}>
                <DockWorkers model={model} now={now()} route={route()} />
              </Match>
              <Match when={tab() === "changes"}><ChangesTab requestChanges={() => { if (ws.compactControls?.()) closeDock(); changeDraft?.(); }} m={m()} route={route()} viewState={changesView} /></Match>
              <Match when={tab() === "code"}><CodeTab m={m()} route={route()} /></Match>
            </Switch></Show>
            <Show when={shown() && open() && tab() === "chat" && selectedResult()}>{target =>
              <ResultChat target={target} model={model} close={closeDock} stageChange={text => { if (!changeDraft?.(text)) return false; closeDock(); return true; }} generalChat={ws.store.sideChat ? openChat : undefined} />
            }</Show>
            <SideChat taskId={props.id} defaults={() => taskSettings(m())} dock={{ open: () => open() && tab() === "chat" && !selectedResult(), show: openChat, close: closeDock }} />
          </WorkDock>
        </div>
      </div>
    </Page>
    </ReportReader>
  </ResultScope.Provider>;
}

function WorkOverview(props: { model: Accessor<SessionModel>; now: number; route: TaskRoute; onRoster: () => void }) {
  const ws = useWs();
  const first = createTaskFirstView(ws, props.model, "workers", () => [factsRead(ws, props.model())]);
  return <section class="work-dock-overview" ref={el => keepScroll(el, () => props.model().view.id)} aria-label="Work details" aria-busy={first.loading() || undefined}>
    <Show when={!first.loading()} fallback={<Skeleton kind="list" label="Loading the workers…" />}>
      <TaskWorkDetails m={props.model()} now={props.now} progress={progressLine(props.model(), false)} roster={
        <button type="button" class="work-fold-link work-dock-roster-open" aria-label="Open worker directory" onClick={props.onRoster}>
          <I n="users" s={14} /><span class="work-fold-label">Workers</span>
          <span class="work-fold-value">{props.model().workers.length + props.model().archivedDispatches.size}</span><I n="chevron-right" s={12} />
        </button>
      } extra={<WriteDenials m={props.model()} />} />
    </Show>
    <FirstViewNotice view={first} />
  </section>;
}

function DockWorkers(props: { model: Accessor<SessionModel>; now: number; route: TaskRoute }) {
  const ws = useWs();
  const first = createTaskFirstView(ws, props.model, "workers", () => [factsRead(ws, props.model())]);
  const [directory, setDirectory] = createSignal(false);
  const [lastWorker, setLastWorker] = createSignal("");
  const positions = new Map<string, StreamMemory>();
  const picked = () => props.route.worker;
  let pane!: HTMLDivElement;
  const focus = (element: HTMLElement | null | undefined) => {
    if (!element || element.closest("[hidden],[inert]")) return;
    element.focus({ preventScroll: true });
    element.scrollIntoView?.({ block: "nearest", inline: "nearest" });
  };
  const showDirectory = () => {
    if (picked()) setLastWorker(picked()!);
    setDirectory(true);
    if (picked()) ws.go(taskAt(props.route, "workers"));
    queueMicrotask(() => focus(pane.querySelector<HTMLElement>('.wcard[aria-selected="true"]') ?? pane.querySelector(".wcard") ?? pane.querySelector(".dock-directory-back")));
  };
  const showOverview = () => {
    setDirectory(false);
    if (picked()) ws.go(taskAt(props.route, "workers"));
    queueMicrotask(() => focus(pane.querySelector(".work-dock-roster-open")));
  };
  createEffect(on(picked, (id, previous) => {
    if (id) {
      setLastWorker(id);
      queueMicrotask(() => focus(pane.querySelector(".dock-worker-back")));
    } else if (previous && directory()) {
      queueMicrotask(() => focus(pane.querySelector('.wcard[aria-selected="true"]')));
    }
  }, { defer: true }));
  return <div class="dock-worker-pages" ref={pane!} on:keydown={e => {
    if (e.key !== "Escape" || e.defaultPrevented || (e.target as HTMLElement).closest("dialog,[popover]")) return;
    if (!picked() && !directory()) return;
    e.preventDefault();
    e.stopPropagation();
    if (picked() && picked() !== VERIFICATION) showDirectory(); else showOverview();
  }}>
    <Show when={picked()} keyed fallback={
      <Show when={directory()} fallback={<WorkOverview model={props.model} now={props.now} route={props.route} onRoster={showDirectory} />}>
        <section class="dock-worker-directory" aria-label="Worker directory">
          <button type="button" class="btn dock-directory-back" aria-label="Back to Work details" onClick={showOverview}><I n="arrow-left" s={14} />Work details</button>
          <div class="dock-directory-heading"><h2>Workers <span class="tnum">{props.model().workers.length + props.model().archivedDispatches.size}</span></h2>
            <p>{workersOutcome(props.model().workers, props.model().active.length)}</p></div>
          <Show when={!first.loading()} fallback={<Skeleton kind="list" label="Loading the workers…" />}>
            <Show when={!(props.model().workers.length + props.model().archivedDispatches.size)}><p class="dock-empty">No workers recorded.</p></Show>
            <WorkersList m={props.model()} now={props.now} pick={lastWorker()} assignmentsOnly />
          </Show>
          <FirstViewNotice view={first} />
        </section>
      </Show>
    }>{id => {
      const label = () => id === CORTEX ? "Coordinator" : id === VERIFICATION ? "Runtime verification"
        : workerLabel(props.model().workers.find(w => w.id === id) ?? { role: props.model().archivedDispatches.get(id)?.roleLabel ?? "Worker" });
      const loading = () => first.loading() && id !== CORTEX && id !== VERIFICATION;
      return <section class="livepane dock-worker-detail" data-worker-id={id} aria-label={`${label()} activity`} aria-busy={loading() || undefined}>
        <button type="button" class="btn dock-worker-back" onClick={id === VERIFICATION ? showOverview : showDirectory} aria-label={id === VERIFICATION ? "Back to Work details" : "Back to all workers"}>
          <I n="arrow-left" s={14} />{id === VERIFICATION ? "Work details" : `All ${props.model().workers.length + props.model().archivedDispatches.size} workers`}
        </button>
        <Show when={!loading()} fallback={<Skeleton kind="activity" label="Loading activity…" />}>
          <WorkerPane model={props.model} pick={id} now={props.now} positions={positions} />
        </Show>
        <FirstViewNotice view={first} />
      </section>;
    }}</Show>
  </div>;
}

/** A task's Work details: the list of who works on it, and the picked one's activity beside it. */
export function TaskWorkers(props: { model: Accessor<SessionModel>; now: number; pick: string; onPick: (key: string) => void }) {
  const ws = useWs();
  const m = () => props.model();
  // Its own first-reveal gate: the worker list and a picked worker's activity wait for the task's first facts read, so a
  // worker never reads as not part of the task, and the list never as empty, before they are in.
  const first = createTaskFirstView(ws, m, "workers", () => [factsRead(ws, m())]);
  const pickedWorkerLabel = () => {
    const worker = m().workers.find(w => w.id === props.pick);
    return worker ? workerLabel(worker) : "Worker";
  };
  const waitsForWorker = () => first.loading() && props.pick !== CORTEX && props.pick !== VERIFICATION;
  return <div class="task-body live">
    <section class="task-panel" aria-label="Workers" aria-busy={first.loading() ? "true" : undefined}>
      <Show when={!first.loading()} fallback={<Skeleton kind="list" label="Loading the workers…" class="ws-skel-pane" />}><WorkersList m={m()} now={props.now} pick={props.pick} /></Show>
      <FirstViewNotice view={first} class="ws-skel-pane" />
    </section>
    <section class="livepane" aria-label={`${props.pick === CORTEX ? "Coordinator" : props.pick === VERIFICATION ? "Runtime verification" : pickedWorkerLabel()} activity`} aria-busy={waitsForWorker() ? "true" : undefined}><WorkerPicker m={m()} now={props.now} pick={props.pick} onPick={props.onPick} />
      <Show when={!waitsForWorker()} fallback={<Skeleton kind="activity" label="Loading activity…" />}><WorkerPane model={props.model} pick={props.pick} now={props.now} /></Show></section>
  </div>;
}
/** The worker a Work details view opens on when none is named. */
export const firstWorker = (m: SessionModel) => m.workers.length ? firstPick(m) : VERIFICATION;
/** A task session's one-second clock, for elapsed times. */
export const useSessionClock = useTicker;
