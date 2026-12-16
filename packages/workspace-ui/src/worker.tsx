import { createKeptOpen } from "./kept-open";
import { createComputed, createEffect, createMemo, createResource, createSignal, For, Index, Match, on, onCleanup, onMount, Show, Switch, untrack, type Accessor, type Setter } from "solid-js";
import { ConversationVerification } from "./conversation-attempt";
import { createOpenState, DiffBox, Fold, maskSecrets, OutputBox, RecordedEditStep, StepRow, ToolWords, VerificationStep, type OpenState } from "./feed";
import { FEATURES, type Activity, type Check, type Message, type Worker, type WorkspaceCommand } from "@cortex/workspace-domain";
import { ComposerStatus } from "./composer-status";
import { AttachChips, createAttachments, createDictation, MessageComposer, pasteTargetForTask, stageTaskText } from "./composer";
import { exceedsTextLimit, MAX_TEXT_CHARACTERS, PASTE_ATTACH_CHARS } from "./attachments";
import { useWs } from "./ctx";
import { ExternalWaitCard } from "./external-wait";
import { createTicker, createUnsent } from "./freshness";
import { A, Count, createFollow, I, Keyed, MenuItem, Modal, Pop } from "./kit";
import { ActionBar } from "./layout";
import { createLocalInput, taskDraftScope } from "./local-drafts";
import type { Route } from "./router";
import { clock, refusalReason } from "./selectors";
import { displayStep, feedOf, hasRecordedDetail, isEmptyCommandActivity, isHiddenActivity, oneRowPerCall, stepFailed, viewOfActivity, type FeedItem, type FeedRun } from "./tool-names";
import { contextLine, dispatchFace, dispatchReason, duration, editedFiles, elapsedOf, isFinished, recordedCoordinatorRoute, reviewLine, tokens, verificationFace, workerModel, workerLabel, workerState, type SessionModel, type WorkerDispatch } from "./session-model";

import { ReportLink, ReportText } from "./report-links";
import { ResultText } from "./result-text";
import { autoText, confidenceText, selectionReason, taskTypeLabel, tierLabel } from "./auto-route";
import { CopySource, MessageTools } from "./message-copy";
import { SentMessages } from "./sent";
import { usePlanningSprint, useTaskRoutes } from "./task-place";
import type { FollowPosition } from "./follow";
import { createFirstView, firstWindowEntries, slowRead } from "./first-view";
import { EdgeStrip, ReserveSkeleton, FirstViewNotice, LoadingStrip, Skeleton, unreachable } from "./skeleton";
import { createEdgeApproach, createRevealer, nearEdge } from "./edge-pager";

/** A worker feed's place, kept by its pane while another worker is on view: where the reader was, the older activity already
 *  read and how much of it was shown. Coming back shows the same rows at the same place, with nothing read again. */
export type StreamMemory = FollowPosition & { identity?: string; older?: Activity[]; olderMessages?: Message[]; cursor?: string | null; from?: string | null };

export const CORTEX = "cortex", VERIFICATION = "verification";

export const ExternalWaitLine = ExternalWaitCard;

/** The live line. A worker's page derives it from that worker's `activity`; the Conversation passes the coordinator's own `text`. */
export function WorkingIndicator(props: { activity?: Activity[]; text?: string; showAllTools?: boolean }) {
  const label = () => {
    if (props.text !== undefined) return props.text;
    const last = props.activity?.filter(a => !isHiddenActivity(a, props.showAllTools)).at(-1);
    if (last?.command?.state === "running") return "Running command…";
    const detail = displayStep(last?.args);
    if (detail?.status === "in_progress" && detail.kind === "edit") return "Editing…";
    if (detail?.status === "in_progress" && detail.kind === "read") return "Reading…";
    return "Working…";
  };
  return <div class="ws-working" role="status" aria-live="polite"><I n="loader" s={12} class="spin" /><span>{label()}</span></div>;
}
/** The same last line while the task waits for the owner's answer and nothing runs: the header's state, not a spinner. */
export function WaitingIndicator() {
  return <div class="ws-working ws-waiting" role="status" aria-live="polite"><I n="question" s={12} class="st-warn" /><span>Waiting for you</span></div>;
}

export const CHECK_ICON: Record<Check["outcome"], { icon: string; tone: string }> = {
  passed: { icon: "check-circle", tone: "st-ok" }, failed: { icon: "x-circle", tone: "st-bad" }, not_run: { icon: "circle", tone: "faint" }, unverified: { icon: "help", tone: "faint" },
};
const checkSource = (c: Check, none: string) => c.source === "runtime" ? "Recorded by runtime" : c.source === "worker" ? "Reported by worker" : c.outcome === "not_run" ? "Not run" : c.outcome === "unverified" ? "Unverified" : none;

const Face = (props: { w: Worker }) => {
  const f = () => workerState(props.w);
  return <span class={`st ${f().tone}`}><I n={f().icon} s={12} class={f().spin ? "spin" : undefined} />{f().label}</span>;
};
const Fact = (props: { label: string; children: string }) => <span><span class="l">{props.label}</span>{props.children}</span>;
/** A figure nobody has reported is left out, not shown as a placeholder. */
const Figure = (props: { label: string; value: string | null }) => <Show when={props.value}>{v => <Fact label={props.label}>{v()}</Fact>}</Show>;
/** A retried worker names the model of each earlier attempt, so a change of model is never silent. */
const fallbacks = (w: Worker, label: (r: Worker["route"]) => string | null) => (w.routeAttempts?.length ?? 0) > 1 ? w.routeAttempts!.map(a => `${a.n}: ${label(a.route) ?? "not recorded"}`).join(", ") : null;
function Grid(props: { w: Worker; now: number }) {
  const ws = useWs();
  const edits = () => editedFiles(props.w);
  const commands = () => props.w.activity.filter(item => item.command && !isEmptyCommandActivity(item)).length;
  return <div class="d-grid">
  <Figure label="Model" value={workerModel(props.w, ws.route)} />
  <Figure label="Why this model" value={props.w.route?.why ?? null} />
  <Figure label="Attempts" value={fallbacks(props.w, ws.route)} />
  <Show when={props.w.attempt}>{a => <Fact label="Attempt">{`${a().n} of ${a().of}`}</Fact>}</Show>
  <Show when={elapsedOf(props.w, props.now) !== null}><Fact label="Elapsed">{duration(elapsedOf(props.w, props.now))}</Fact></Show>
  <Figure label="Context" value={contextLine(props.w.context)} />
  <Figure label="Usage" value={props.w.usage === null ? null : tokens(props.w.usage)} />
  <Figure label="Scope" value={props.w.scope.join(", ")} />
  <Show when={edits().files > 0}><Fact label="Recorded edits">{`${edits().files} files, +${edits().add} −${edits().del}`}</Fact></Show>
  <Show when={commands() > 0}><Fact label="Recorded commands">{String(commands())}</Fact></Show>
</div>;
}

/** A note of who said what and whether it arrived. Delivered never claims the worker read it. */
function MessageBubble(props: { m: Accessor<Message>; workerActive: boolean; attempt: number | null }) {
  const ws = useWs();
  const m = () => props.m();
  const off = () => m().delivery === "withdrawn";
  const bad = () => m().delivery === "failed" || m().delivery === "unverified";
  const stamp = () => m().at === null ? "You" : `You, ${clock(m().at)}`;
  const retry = () => ws.run({ type: "retry_delivery", messageId: m().id });
  return <div class={`me${off() ? " off" : bad() ? " bad" : ""}`}>
    <div class="b"><ResultText breaks text={m().text} /><AttachChips files={m().attachments} open /></div>
    <div class="ms">
      <Switch>
        <Match when={m().delivery === "sending"}><I n="loader" s={12} class="spin ws-wait" /><span>Sending…</span></Match>
        <Match when={m().delivery === "queued"}><I n="clock" s={12} /><span>{stamp()}. Queued for this worker. Delivery not confirmed.</span></Match>
        <Match when={m().delivery === "recorded"}><I n="clock" s={12} /><span>{stamp()}. Pending delivery at the next step</span>
          <span class="act"><button class="lnk" {...ws.needs("withdraw_message")} onClick={() => ws.run({ type: "withdraw_message", messageId: m().id })}>Withdraw</button></span></Match>
        <Match when={m().delivery === "delivered"}><I n="check" s={12} /><span>{stamp()}.{m().deliveredAt === null ? " Delivered." : ` Delivered ${clock(m().deliveredAt)}.`} Delivered does not mean read.</span></Match>
        <Match when={off()}><I n="undo" s={12} /><span>Withdrawn by you, before delivery</span></Match>
        <Match when={bad()}><I n="alert" s={12} class="st-bad" /><span class="st-bad">{m().failure ?? "Delivery not confirmed"}</span>
          <span class="act">
            <Show when={props.workerActive}><button class="lnk" {...ws.needs("redirect_message")} onClick={() => ws.run({ type: "redirect_message", messageId: m().id, now: ws.store.clock() })}>Send</button>
              <button class="lnk" {...ws.needs("retry_delivery")} onClick={retry}>{props.attempt && /attempt/.test(m().failure ?? "") ? `Retry on attempt ${props.attempt}` : "Retry"}</button></Show>
            <button class="lnk" {...ws.needs("withdraw_message")} onClick={() => ws.run({ type: "withdraw_message", messageId: m().id })}>Discard</button>
          </span></Match>
      </Switch>
      <CopySource text={m().text} />
    </div>
  </div>;
}

function commandStatus(a: Activity): { tone: string; icon: string; spin?: boolean; text: string } | undefined {
  const c = a.command!, took = c.took ? `, ${c.took}` : "";
  switch (c.state) {
    case "running": return { tone: "st-run", icon: "loader", spin: true, text: "Running" };
    case "stopping": return { tone: "st-warn", icon: "pause", text: "Stop requested" };
    case "stopped": return { tone: "st-idle", icon: "stop", text: c.reason ? `Stopped: ${c.reason}` : "Stopped" };
    // An exit code nobody reported is left out, never filled in.
    case "passed": return { tone: "st-ok", icon: "check-circle", text: `Passed${c.exit === null ? "" : `, exit ${c.exit}`}${took}` };
    case "failed": return { tone: "st-bad", icon: "x-circle", text: `Failed${c.exit === null ? "" : `, exit ${c.exit}`}${took}` };
    // The engine ran it itself and reported no outcome; saying nothing is truer than a label nobody can act on.
    case "native": return undefined;
  }
}


/** What a step that carries no selected detail shows when opened: its recorded input and output, rows, diff and command tail. */
function StepExtra(props: { a: Activity; w: Worker; onStopCommand: (a: Activity) => void; recorded: boolean }) {
  const ws = useWs();
  const a = () => props.a;
  const detail = createMemo(() => displayStep(a().args));
  const canStop = () => a().command?.state === "running" && props.w.status === "working";
  return <>
    {/* By place, not by object: a refreshed record of the step rebuilds its rows, and they must not redraw under a reader selecting text. */}
    <Show when={a().rows}>{rows => <div class="card2"><div class="toolrows"><Index each={rows()}>{r => <div><I n={r().icon} s={12} class="faint" /><code><ToolWords text={r().code} taskId={props.w.taskId} /></code><span class="r"><ToolWords text={r().note} taskId={props.w.taskId} /></span></div>}</Index></div></div>}</Show>
    <Show when={!detail() && viewOfActivity(a()).kind !== "edit" && a().diff}>{d => <DiffBox label="Diff" lines={d().lines.map(maskSecrets)} />}</Show>
    <Show when={!props.recorded && !detail() && (a().command?.tail || (!isFinished(props.w) && a().command?.state === "running"))}>
      <OutputBox label="Command output" class="tail">{maskSecrets(a().command!.tail || "Waiting for output…")}</OutputBox>
    </Show>
    <Show when={canStop()}><div class="ws-step-acts"><button class="btn btn-sm" {...ws.needs("stop_command")} onClick={() => { if (!ws.gate("stop_command")) props.onStopCommand(a()); }}>Stop command…</button></div></Show>
  </>;
}

/** One tool step of the feed: the same row as Conversation, with what only a worker's record knows. */
function ActivityStep(props: { a: Activity; w: Worker; state: OpenState; onStopCommand: (a: Activity) => void }) {
  const a = () => props.a;
  const view = createMemo(() => viewOfActivity(a()));
  const failed = () => stepFailed(a());
  const hasExtra = () => !!a().rows || !!a().note || !!a().refusal || !!status() || (!displayStep(a().args) && !!(a().diff?.lines.length || a().command?.tail));
  const status = () => a().command && !(isFinished(props.w) && (a().command?.state === "running" || a().command?.state === "stopping")) ? commandStatus(a()) : null;
  return <StepRow view={view()} taskId={props.w.taskId} hasExtra={hasExtra()} state={props.state} stateKey={`step:${a().sequence}`} args={a().args} output={a().output}
    editRef={a().kind === "edit" && a().diff && props.w.runtimeAttemptId ? { eventId: a().sequence, attemptId: props.w.runtimeAttemptId! } : undefined}
    editLines={a().diff?.lines} tail={a().command?.tail || undefined} active={!isFinished(props.w)} pending={a().command?.state === "running" || a().command?.state === "stopping"}
    commandRef={a().commandOutputRef} fallbackCommand={a().command ? view().target || undefined : undefined}
    outcome={a().refusal ? { text: "Refused", icon: "stop", tone: "st-bad" } : status() ?? (failed() ? { text: "Failed", icon: "x-circle", tone: "st-bad" } : undefined)}
    extra={<>
      <Show when={status()}>{state => <div class="cap">{maskSecrets(state().text)}</div>}</Show>
      <Show when={a().note}><div class="cap"><ToolWords text={a().note} taskId={props.w.taskId} /></div></Show>
      <Show when={a().refusal}>{code => <div class="st-bad">Refused: {refusalReason(code())}</div>}</Show>
      <StepExtra a={a()} w={props.w} onStopCommand={props.onStopCommand} recorded={hasRecordedDetail(view())} />
    </>}
    status={a().diff ? <span class="tnum"><span class="add">+{a().diff!.add}</span> <span class="del">−{a().diff!.del}</span></span> : undefined} />;
}

/** Consecutive tool steps as one block, collapsed until the owner opens it. */
function Run(props: { run: FeedRun<Activity>; runKey: string; state: OpenState; w: Worker; onStopCommand: (a: Activity) => void }) {
  const ws = useWs();
  const items = createMemo(() => new Map(props.run.items.map(a => [a.sequence, a])));
  const running = () => props.w.status === "working" ? props.run.items.find(a => a.command?.state === "running") : undefined;
  return <Fold text={props.run.text} open={props.state.is(props.runKey)} loading={!isFinished(props.w) && props.run.loading} onToggle={() => props.state.toggle(props.runKey)}
    right={<Show when={running()}>{c => <button class="btn btn-sm" {...ws.needs("stop_command")} onClick={() => { if (!ws.gate("stop_command")) props.onStopCommand(c()); }}>Stop command…</button>}</Show>}>
    {() => <For each={props.run.items.map(a => a.sequence)}>{sequence => <ActivityStep a={items().get(sequence)!} w={props.w} state={props.state} onStopCommand={props.onStopCommand} />}</For>}
  </Fold>;
}

function Row(props: { item: Activity; w: Worker; message: (id: string) => Message | undefined }) {
  const a = () => props.item;
  const message = () => a().messageId ? props.message(a().messageId!) : undefined;
  return <Switch fallback={<div class="ev-note"><div class="tx ai">{a().text}<Show when={a().code}>{" "}<code>{a().code}</code></Show></div></div>}>
    <Match when={a().kind === "note"}>{(() => {
      const prefix = () => a().text.match(/^.*?\[(worker message|final response)\] /);
      const text = () => a().text.slice(prefix()?.[0].length ?? 0);
      return <div class="worker-note"><div class="ev-note"><div class="tx ai"><ResultText breaks={prefix()?.[1] === "worker message"} text={text()} /></div></div><MessageTools text={text()} /></div>;
    })()}</Match>
    <Match when={a().kind === "divider"}><div class="divide">{a().text}</div></Match>
    <Match when={message()}>{m => <MessageBubble m={m} workerActive={props.w.status === "working"} attempt={props.w.attempt?.n ?? null} />}</Match>
  </Switch>;
}

/** Sending stays with the worker's current attempt, and it can never widen the worker's scope or access. While the worker
 *  runs and the field is empty, the action button is Stop, as in the task's own composer: it opens the stop dialog, where
 *  the owner may say why. Typing turns it back into Send. */
function WorkerComposer(props: { model: Accessor<SessionModel>; w: Worker; onSend?: () => void; onStop?: () => void }) {
  const ws = useWs();
  const key = () => `${props.model().view.id}/${props.w.id}`;
  const scope = () => {
    const v = props.model().view, w = props.w;
    return [...taskDraftScope(v.task, v.machine.id), "worker", w.id, w.executionId, w.attempt?.n.toString() ?? null];
  };
  const local = createLocalInput(ws.localDrafts, scope);
  const [ephemeral, setText] = createSignal(ws.drafts.get(key()) ?? "");
  const text = () => local.enabled() ? local.text() : ephemeral();
  const write = (v: string) => {
    if (local.enabled()) local.set(v);
    else { setText(v); ws.drafts.set(key(), v); }
  };
  const mic = createDictation();
  const files = createAttachments(scope);
  createUnsent(() => !!text().trim() || files.files().length > 0);
  const idBase = () => "live";
  const closed = () => props.model().mode === "offline" ? "The machine is disconnected. Use Re-check state above before messaging."
    : props.model().view.unknown ? "This task's state is not confirmed. Use Re-check state above before messaging."
    : props.w.status === "working" ? undefined : `${workerLabel(props.w)} is not running, so it cannot be messaged`;
  const empty = () => !text().trim();
  // A machine that cannot reach one worker still reaches Cortex, which runs them all. The message says who it is for, and the field says where it goes.
  const direct = () => ws.can(FEATURES.workerMessages);
  const textOnly = () => direct() && !ws.can(FEATURES.workerAttachments);
  const [unattachedPaste, setUnattachedPaste] = createSignal(false);
  const needsTaskMessage = (value: string) => textOnly() && (exceedsTextLimit(value, MAX_TEXT_CHARACTERS) ||
    unattachedPaste() && exceedsTextLimit(value, PASTE_ATTACH_CHARS));
  const moveNotice = "Files can't be sent directly to one worker. Move this text to the task conversation to attach it for the coordinator.";
  const routes = useTaskRoutes(() => ({ machine: props.model().view.machine.id, id: props.model().view.id }));
  const move = () => {
    const taskId = props.model().view.id;
    const reason = stageTaskText(ws, taskId, text(), () => { write(""); files.clear(); setUnattachedPaste(false); });
    if (reason) { files.refuse(reason); return; }
    const current = ws.router.route();
    // The task composer already receives the staged text and focus beside this worker.
    if (current.name !== "task" || current.task !== taskId) ws.go(routes.conversation());
  };
  const send = (value: string) => {
    if (!value.trim() || closed() || files.busy() || needsTaskMessage(value)) return;
    const taskId = props.model().view.id, now = ws.store.clock();
    const worker = direct();
    const prepared = files.prepare(value, !textOnly(), worker ? "" : `For ${workerLabel(props.w)}: `);
    if (!prepared) return;
    // A direct message reads in this feed from the press, and leaves the field then; one that did not arrive keeps its text
    // and files on its line, with Retry and Edit. Through the coordinator it reads in the task's conversation, so the field
    // keeps it until the machine has it.
    if (local.enabled()) {
      if (value !== text()) local.set(value);
      const draft = local.snapshot();
      const clearSubmitted = files.clearSubmitted();
      const command: WorkspaceCommand = { type: "send_message", taskId, ...(worker ? { workerId: props.w.id } : {}),
        ...prepared, mode: "send_now", now };
      if (draft) ws.store.sends.trackDraft(command, worker ? draft : {
        park: () => undefined,
        confirm: () => { draft.confirm(); clearSubmitted(); },
      });
      if (worker) files.clear();
      void ws.run(command);
      if (!worker) props.onSend?.();
      return;
    }
    if (worker) { write(""); files.clear(); void ws.run({ type: "send_message", taskId, workerId: props.w.id, ...prepared, mode: "send_now", now }); return; }
    ws.ok({ type: "send_message", taskId, ...prepared, mode: "send_now", now }, () => { write(""); files.clear(); });
    // Sent from this feed, it brings this feed's end back as a direct message does, though it reads in the conversation.
    props.onSend?.();
  };
  createEffect(() => {
    const back = ws.store.sends.returned({ kind: "worker", taskId: props.model().view.id, workerId: props.w.id });
    if (!back) return;
    ws.store.sends.take();
    const current = untrack(text);
    write(current.trim() && current !== back.text ? `${current.trimEnd()}\n${back.text}` : back.text); files.add(back.attachments ?? []);
  });
  createEffect(() => { if (closed()) mic.stop(); });
  // The worker's recorded model and effort: read-only, because a message never changes a worker's route.
  const route = () => ws.route(props.w.route);
  const live = () => props.w.status === "working" || props.w.status === "waiting_you";
  const stop = () => !!props.onStop && live() && empty() && files.files().length === 0;
  const stopEffect = () => props.w.status === "working" ? `Stop ends only ${workerLabel(props.w)}; the task keeps running. Write a message to send it instead.`
    : `Stop ends only ${workerLabel(props.w)}; the task keeps running.`;
  const face = () => workerState(props.w);
  const scopeText = () => direct() ? `To ${workerLabel(props.w)}, this attempt only. It does not widen scope or access.` : `To the coordinator about ${workerLabel(props.w)}. It decides how to pass it on and does not widen scope or access.`;
  return <MessageComposer group="Worker composer" label={`Message ${workerLabel(props.w)}`} placeholder={`Message ${workerLabel(props.w)}\u2026`} text={text()}
    status={<ComposerStatus label="Worker status" tone={closed() ? "idle" : face().tone === "st-run" ? "working" : face().tone === "st-bad" ? "error" : face().tone === "st-warn" ? "waiting" : "idle"}
      who={`Only ${workerLabel(props.w)}`} what={closed() && props.w.status !== "working" ? "not running" : "the task keeps running"} objective={scopeText()} />} onText={write} files={files} mic={mic} off={closed()}
    pasteTarget={pasteTargetForTask(props.model().view)}
    draft={{ shown: local.hasDraft(), warning: local.warning() ? ws.t("textDraftStorageUnavailable") : undefined, discard: () => local.set("") }}
    suggest={{ projectId: props.model().view.project.id, taskId: props.model().view.id }}
    attachOff={textOnly() ? moveNotice : undefined} onTextOnlyPaste={() => { if (textOnly()) setUnattachedPaste(true); }}
    extra={<Show when={needsTaskMessage(text())}><span class="cap st-warn" role="status">{moveNotice}</span><button type="button" class="btn btn-line btn-sm" onClick={move}>Move text to task message</button></Show>}
    route={<div class="c-route c-route-combined"><Show when={route()}>{r => <span class="sel mc-fixed" role="note" data-tooltip={r()} aria-label={`Recorded model: ${r()}`}><span class="sel-t">{r()}</span></span>}</Show></div>}
    delivery={<Show when={direct()}>
      <button type="button" class="sel worker-delivery" data-tooltip="Delivery: Next step" popovertarget={`m-delivery-${idBase()}`} aria-label="Delivery: Next step"><I n="clock" s={14} /><span class="sel-t">Next step</span><I n="chevron-down" s={12} /></button>
      <Pop id={`m-delivery-${idBase()}`} class="pop-up" align="up" label="Delivery to this worker" style={{ width: "300px" }}>
        <div class="mi-h">Delivery to this worker</div>
        <MenuItem label="Next step" sub="Delivered at the worker's next tool call" check />
        <MenuItem option label="Interrupt now" disabled="Unavailable: not qualified for this engine" />
      </Pop>
    </Show>}
    send={stop() ? { label: "Stop worker…", needs: "stop_worker", go: () => props.onStop?.(), run: { icon: "stop", hint: stopEffect() } }
      : { label: `Send to ${workerLabel(props.w)}`, needs: "send_message", why: files.busy() ? "Attachments are still loading" : needsTaskMessage(text()) ? moveNotice : empty() ? "Write a message first" : undefined, go: () => send(text()), insertAndSend: send }} />;
}

/** A reason for a stop: the shared writing surface with dictation. The stop itself is the dialog's own confirmation. */
function ReasonField(props: { label: string; value: string; onText: (value: string) => void }) {
  const files = createAttachments(), mic = createDictation();
  return <div class="fld"><span class="lab">{props.label}</span>
    <MessageComposer class="mc-inline" label={props.label} placeholder="Write the reason…" text={props.value} onText={props.onText} files={files} mic={mic} attachOff="A stop reason is text only. Files cannot be sent with it." />
  </div>;
}

export function StopCommand(props: { target: { worker: Worker; item: Activity } | null; onClose: () => void }) {
  const ws = useWs();
  const [reason, setReason] = createSignal("");
  // Keyed by the command, not by the object a refresh replaces: what the owner typed survives a background update.
  const commandKey = createMemo(() => props.target ? `${props.target.worker.id}/${props.target.item.sequence}` : "");
  createEffect(on(commandKey, key => { if (key) setReason(""); }));
  const stop = () => {
    const t = props.target!;
    ws.ok({ type: "stop_command", workerId: t.worker.id, sequence: t.item.sequence, reason: reason() }, () => { props.onClose(); });
  };
  return <Modal open={!!props.target} onClose={props.onClose} label="Stop this command?">
    <Show when={props.target}>{t => <>
      <div class="dlg-h"><h2>Stop this command?</h2><button data-tooltip="" class="ib" aria-label="Keep it running" onClick={() => props.onClose()}><I n="x" /></button></div>
      <div class="dlg-b">
        <div class="card2"><div class="card2-h"><I n="terminal" s={12} /><code>{t().item.text}</code><span class="r"><span class="st st-run"><I n="loader" s={12} class="spin" />Running</span></span></div></div>
        <div class="cap muted">{workerLabel(t().worker)} keeps working and will not repeat this command. The task stays in Working.</div>
        <ReasonField label="Reason, sent to the worker" value={reason()} onText={setReason} />
      </div>
      <ActionBar place="dialog"><button class="btn btn-line btn-lg" data-autofocus onClick={() => props.onClose()}>Keep running</button>
        <button class="btn btn-primary btn-lg" aria-disabled={reason().trim() ? undefined : "true"} data-why={reason().trim() ? undefined : "Say why, so the worker can adapt"} {...ws.needs("stop_command")} onClick={() => { if (reason().trim()) stop(); }}>Stop command</button></ActionBar>
    </>}</Show>
  </Modal>;
}

function StopWorker(props: { worker: Worker | null; onClose: () => void }) {
  const ws = useWs();
  const [reason, setReason] = createSignal("");
  const workerKey = createMemo(() => props.worker?.id ?? "");
  createEffect(on(workerKey, key => { if (key) setReason(""); }));
  return <Modal open={!!props.worker} onClose={props.onClose} label="Stop this worker?">
    <Show when={props.worker}>{w => <>
      <div class="dlg-h"><h2>Stop {workerLabel(w())}?</h2><button data-tooltip="" class="ib" aria-label="Keep working" onClick={() => props.onClose()}><I n="x" /></button></div>
      <div class="dlg-b">
        <div class="cap muted">Only this worker stops. The task keeps running, and its messages that have not arrived are marked as not delivered.</div>
        <ReasonField label="Reason, optional" value={reason()} onText={setReason} />
      </div>
      <ActionBar place="dialog"><button class="btn btn-line btn-lg" data-autofocus onClick={() => props.onClose()}>Keep working</button>
        <button class="btn btn-primary btn-lg" {...ws.needs("stop_worker")} onClick={() => { ws.ok({ type: "stop_worker", workerId: w().id, reason: reason().trim() || undefined, now: ws.store.clock() }, () => { props.onClose(); }); }}>Stop worker</button></ActionBar>
    </>}</Show>
  </Modal>;
}

/** The coordinator's transcript records its reply as it streamed, one piece per row. Pieces next to each other are one message,
 *  so they are read as one, word for word: shown apart, every piece became its own paragraph of one or two words. */
function joinStreamedText(list: Activity[], showPlumbing: boolean): Activity[] {
  const out: Activity[] = [];
  // A hidden step of the runtime's own still ends a message: the text before and after it are two messages, though nothing shows between them.
  let ended = false;
  for (const a of list) {
    if (a.kind !== "message" && a.kind !== "divider" && isHiddenActivity(a, showPlumbing)) { if (a.kind !== "note") ended = true; continue; }
    const last = out.at(-1);
    if (!ended && last?.kind === "note" && a.kind === "note") out[out.length - 1] = { ...last, text: last.text + a.text };
    else out.push(a);
    ended = false;
  }
  return out;
}

/** Everything a worker did, newest at the bottom. New events never move a reader away from the end; scrolling back to the
 *  end follows again, and Latest brings it back. It opens on about one screen of its newest rows; earlier rows show as the
 *  reader scrolls up to them (or presses Show earlier), and only then are older pages read from the machine. */
function Stream(props: { model: Accessor<SessionModel>; w: Worker; readOnly?: boolean; onAsk?: () => void; onStop?: () => void; position?: StreamMemory }) {
  const ws = useWs();
  const [command, setCommand] = createSignal<{ worker: Worker; item: Activity } | null>(null);
  let scroller: HTMLDivElement | undefined;
  const identity = createMemo(() => JSON.stringify([props.w.id, props.w.runtimeAttemptId ?? props.w.attempt?.n]));
  const memory = props.position, kept = memory?.identity === untrack(identity) ? memory : undefined;
  const [older, setOlder] = createSignal<Activity[]>(kept?.older ?? []);
  const [olderMessages, setOlderMessages] = createSignal<Message[]>(kept?.olderMessages ?? []);
  const [cursor, setCursor] = createSignal<string | null | undefined>(kept?.cursor);
  // The first row shown: rows before it are held but not drawn until the reader comes near them. Null until rows arrive.
  const [from, setFrom] = createSignal<string | null>(kept?.from ?? null);
  const [historyError, setHistoryError] = createSignal(""), [loadingOlder, setLoadingOlder] = createSignal(false);
  let generation = 0, observedIdentity = "", arrivals = 0;
  const seenItems = new Set<number>(), seenGuidance = new Set<string>(), runIds = new Map<number, string>(), loadedCursors = new Set<string>();
  const opened = createOpenState();
  createEffect(on(identity, () => { generation++; loadedCursors.clear(); setOlder([]); setOlderMessages([]); setCursor(undefined); setFrom(null); setHistoryError(""); setLoadingOlder(false); opened.clear(); }, { defer: true }));
  onCleanup(() => {
    generation++;
    if (memory) Object.assign(memory, { identity: identity(), older: older(), olderMessages: olderMessages(), cursor: cursor(), from: from() });
  });
  // Keep live rows when a refreshed service snapshot advances its bounded tail.
  createEffect(() => {
    const activity = props.w.activity.map(a => ({ ...a }));
    setOlder(previous => [...new Map([...previous, ...activity].map(a => [a.sequence, a])).values()]);
  });
  const all = createMemo(() => {
    const rows = oneRowPerCall([...new Map([...older(), ...props.w.activity].map(a => [a.sequence, a])).values()]
      .sort((a,b) => (a.at ?? 0)-(b.at ?? 0) || a.sequence-b.sequence));
    const showPlumbing = ws.panels.showAllTools();
    return props.w.id.startsWith("coordinator:") ? joinStreamedText(rows, showPlumbing)
      : rows.filter(a => a.kind === "message" || a.kind === "divider" || (!isEmptyCommandActivity(a) && !isHiddenActivity(a, showPlumbing)));
  });
  const queuedGuidance = createMemo(() => {
    // Native guidance can be recorded in messages before any worker activity
    // references it. A message addressed to an older assignment stays with it.
    const linked = new Set(all().map(item => item.messageId));
    const messages = new Map<string, Message>();
    for (const list of [olderMessages(), props.w.messages ?? [], props.model().messages]) {
      for (const message of list) {
        if (message.taskId === props.w.taskId && message.workerId !== null
            && (message.workerId === props.w.id || message.workerId === props.w.runtimeAttemptId)) {
          messages.set(message.id, message);
        }
      }
    }
    return [...messages.values()].filter(message =>
      message.mode === "send_now" && message.delivery === "queued" && !linked.has(message.id));
  });
  const observed = createMemo(() => {
    const current = identity();
    if (observedIdentity !== current) { observedIdentity = current; seenItems.clear(); seenGuidance.clear(); }
    // A snapshot can briefly remove rows while Solid reconciles its store.
    // Retain observed identities: neither that reconciliation nor the rolling
    // 200-event tail makes an already seen event a new arrival.
    for (const item of props.w.activity.filter(a => !isEmptyCommandActivity(a) && !isHiddenActivity(a, ws.panels.showAllTools()))) {
      if (item.messageId && seenGuidance.has(item.messageId)) continue;
      if (!seenItems.has(item.sequence)) { seenItems.add(item.sequence); arrivals++; }
    }
    for (const message of queuedGuidance()) {
      if (!seenGuidance.has(message.id)) { seenGuidance.add(message.id); arrivals++; }
    }
    return arrivals;
  });
  // A message sent here counts from the press; its record taking its place is not a second arrival.
  const sentHere = () => ({ kind: "worker" as const, taskId: props.model().view.id, workerId: props.w.id });
  const nextCursor = () => cursor() === undefined ? props.w.activityCursor : cursor();
  const position = props.position;
  // The rows read before are back from the pane's memory, so the saved offset lands on them at once.
  const follow = createFollow(() => scroller, () => observed() + ws.store.sends.shown(sentHere()).length,
    position && { position, ready: () => !loadingOlder() }, () => nearStart(),
    // While earlier rows are held or can be read, the room above the drawn rows that they take (FollowEdge in follow.ts).
    { reserve: () => reserve, keep: () => (held() > 0 || !!nextCursor()) && !historyError() });
  onMount(() => {
    if (kept || !isFinished(props.w)) return;
    // On the first visit a tall result starts at its outcome. Later visits restore the reader's saved position.
    const result = scroller?.querySelector(".ws-worker-result");
    if (result && scroller && result.getBoundingClientRect().height > scroller.clientHeight && scroller.clientHeight > 0)
      follow.scrollTo(result, "start");
  });
  // The line at the top changing between its note, its skeleton and its failure is in the DOM when this runs: the rows under
  // it keep their place in the same task, before the engine paints.
  createEffect(on([loadingOlder, historyError], () => follow.sync(), { defer: true }));
  // What the owner just sent here comes into view above the composer and following turns on, even for a reader who had
  // scrolled up. A row the reader opens stays in view: the follow controller watches the feed's own toggles.
  let pressedSeen = ws.store.sends.pressed(sentHere());
  createEffect(() => { const n = ws.store.sends.pressed(sentHere()); if (n > pressedSeen) follow.jump(); pressedSeen = n; });
  const loadOlder = async () => {
    const next = nextCursor();
    if (!next || loadingOlder()) return;
    const own = generation;
    setLoadingOlder(true); setHistoryError("");
    try {
      const page = await ws.store.readWorkerActivity(props.w.taskId, props.w.id, next, props.w.runtimeAttemptId);
      if (own !== generation) return;
      setOlder([...page.activity, ...older()]);
      setOlderMessages([...page.messages ?? [], ...olderMessages()]);
      if (page.activityCursor && (page.activityCursor === next || loadedCursors.has(page.activityCursor))) throw new Error("Activity paging did not advance. Retry to load the remaining history.");
      loadedCursors.add(next);
      setCursor(page.activityCursor ?? null);
      // The shared follow controller preserves the visible row as older activity is prepended; what was read shows its newest part.
      queueMicrotask(() => { if (own === generation) showEarlier(); });
    } catch (e) { if (own === generation && !slowRead(e)) setHistoryError(e instanceof Error ? e.message : "Activity could not be loaded. Retry."); }
    finally { if (own === generation) setLoadingOlder(false); }
  };
  let runIdsOf = "", lastShown = new Map<string, FeedItem<Activity>>();
  const shown = createMemo(() => {
    if (runIdsOf !== identity()) { runIdsOf = identity(); runIds.clear(); lastShown = new Map(); }
    const out = feedOf(all(), runIds, lastShown, ws.panels.showAllTools());
    lastShown = new Map(out.map(x => [x.key, x]));
    return out;
  });
  // Rows keep their keys through a streaming update, so a new event only appends.
  const sameKeys = (a: string[], b: string[]) => a.length === b.length && a.every((k, i) => k === b[i]);
  const allKeys = createMemo(() => shown().map(x => x.key), undefined, { equals: sameKeys });
  // About one screen of the newest rows first. Rows after the first one shown are always drawn, so arrivals only append.
  const screen = firstWindowEntries();
  createComputed(() => { const k = allKeys(); if (from() === null && k.length) setFrom(k[Math.max(0, k.length - screen)]); });
  const keys = createMemo(() => {
    const k = allKeys(), f = from(), at = f === null ? -1 : k.indexOf(f);
    return at >= 0 ? k.slice(at) : k.slice(Math.max(0, k.length - screen));
  }, undefined, { equals: sameKeys });
  const held = () => allKeys().length - keys().length;
  // Held rows still to draw for the screens asked for so far: drawn a few a frame (createRevealer) into the room the feed
  // keeps above them. Each step goes in outside any reactive update, so it is in the DOM when the step returns and the
  // reading anchor holds at once, before the engine paints; left to the ResizeObserver, rows drawn from inside its callback
  // were painted a frame before they were corrected (the reader saw the feed jump by the whole page and back).
  let owed = 0;
  const draw = createRevealer({ hidden: () => Math.min(owed, held()), room: follow.room, reveal: count => {
    const k = allKeys(), hidden = held();
    owed = Math.max(0, owed - count);
    if (hidden > 0) { setFrom(k[Math.max(0, hidden - count)]); follow.sync(); }
  } });
  /** The next screen of earlier rows: those already held first, then the machine's next older page. Show earlier pressed
   *  (`now`) draws that screen at once; as the reader nears the top it is drawn in steps. */
  const showEarlier = (now = false) => {
    const hidden = held();
    if (hidden > 0 && now) { owed = 0; setFrom(allKeys()[Math.max(0, hidden - screen)]); follow.sync(); return; }
    if (hidden > 0) { owed = Math.min(hidden, Math.max(owed, 0) + screen); draw(); return; }
    if (nextCursor() && !loadingOlder() && !historyError()) void loadOlder();
  };
  /** Earlier rows show by themselves when the reader's viewport is within reach of the feed's top edge (`nearEdge`: the edge
   *  line and the reserve above it), which a feed that does not fill its box always is; never on a scroll in the middle, and
   *  never while following the end of a full feed, whose edge is far above. A scroll reads when it comes into reach or moves
   *  toward the top inside it; a layout pass continues only while still within reach. One step per layout pass, and the same
   *  rows and cursor are not asked for twice. */
  let stepping = false, steppedAt = "", reserve: HTMLDivElement | undefined;
  const approach = createEdgeApproach();
  const nearStart = (scrolling = false) => {
    const box = scroller;
    if (box) approach.seen(box.scrollTop, scrolling);
    if (stepping || !box?.clientHeight || (!held() && !nextCursor()) || loadingOlder() || historyError()) return;
    const go = approach.decide(nearEdge(box, box.querySelector(".ws-earlier"), reserve));
    if (!go) return;
    const at = `${held()}|${nextCursor()}|${keys().length}`;
    if (at === steppedAt) return;
    steppedAt = at; stepping = true;
    queueMicrotask(() => { stepping = false; showEarlier(); });
  };
  // Each row reads its own entry, which is told only when that entry changed: an update to one row of a long feed wakes
  // that row, not every row (test/scroll-perf.driver.mjs, `-live`).
  const slots = new Map<string, { get: Accessor<FeedItem<Activity> | undefined>; set: Setter<FeedItem<Activity> | undefined> }>();
  const slot = (key: string) => {
    let held = slots.get(key);
    if (!held) { const [get, set] = createSignal(lastShown.get(key)); slots.set(key, held = { get, set }); }
    return held;
  };
  createComputed(() => { for (const entry of shown()) slots.get(entry.key)?.set(() => entry); });
  const message = (id: string) => props.model().messages.find(m => m.id === id) ?? props.w.messages?.find(m => m.id === id) ?? olderMessages().find(m => m.id === id);
  const running = () => props.w.status === "working";
  const typing = () => <Show when={running()}><WorkingIndicator activity={all()} showAllTools={ws.panels.showAllTools()} /></Show>;
  const rows = () => <>
    <Show when={follow.reserving()}><ReserveSkeleton ref={el => (reserve = el)} /></Show>
    <Show when={loadingOlder()}><LoadingStrip class="ws-earlier" label="Loading recorded activity…" /></Show>
    <Show when={historyError()}><div class="cap st-warn ws-earlier" role="alert" data-follow-skip="">{historyError()} <button class="lnk" onClick={() => void loadOlder()}>Retry</button></div></Show>
    <Show when={!loadingOlder() && !historyError() && (held() > 0 || !!nextCursor())}>
      <EdgeStrip class="ws-earlier" note="Earlier activity is not shown." onShow={() => showEarlier(true)} />
    </Show>
    <Show when={ws.t("activityNote")}><div class="cap faint">{ws.t("activityNote")}</div></Show>
    <For each={keys()}>{key => {
      const entry = slot(key).get;
      onCleanup(() => slots.delete(key));
      const stop = (a: Activity) => setCommand({ worker: props.w, item: a });
      return <Show when={entry()}>{e => "run" in e() ? <Run run={(e() as { run: FeedRun<Activity> }).run} runKey={key} state={opened} w={props.w} onStopCommand={stop} />
        : <Row item={(e() as { item: Activity }).item} w={props.w} message={message} />}</Show>;
    }}</For>
    <Keyed each={queuedGuidance()} by={message => message.id}>{message =>
      <MessageBubble m={message} workerActive={props.w.status === "working"} attempt={props.w.attempt?.n ?? null} />
    }</Keyed>
    <SentMessages place={sentHere()} worker />
    <Show when={keys().length === 0 && queuedGuidance().length === 0}><div class="cap faint">No activity recorded yet.</div></Show>
    <Show when={props.w.externalWait}>{wait => <ExternalWaitLine wait={wait()} />}</Show>
    <Show when={!props.w.externalWait?.open}>{typing()}</Show>
  </>;
  return <>
    <div class="stream" ref={scroller} onScroll={() => { follow.onScroll(); nearStart(true); }}><div class="stream-in">
      {rows()}
      <Show when={!props.readOnly && (isFinished(props.w) || props.w.resultRefusals)}><WorkerOutcome w={props.w} model={props.model} onAsk={isFinished(props.w) ? props.onAsk : undefined} /></Show>
    </div></div>
    <div class="dock-w"><Pill follow={follow} /><Show when={!isFinished(props.w) && !props.readOnly}><WorkerComposer model={props.model} w={props.w} onSend={() => follow.jump()} onStop={props.onStop} /></Show></div>
    <StopCommand target={command()} onClose={() => setCommand(null)} />
  </>;
}
/** The one follow control of every feed: Latest, or "N new" when something arrived while the reader was away from the end.
 *  It floats just above the dock, over the feed's bottom edge and out of the dock's flow, so showing it never resizes the feed
 *  or moves the end. Its band has no surface of its own and takes no pointer: the feed shows and scrolls around the opaque
 *  pill. It shows only while the reader is away from the end. */
export const Pill = (props: { follow: ReturnType<typeof createFollow> }) => <Show when={!props.follow.following()}>
  <div class="pill-band"><button class="new-pill ws-pill" onClick={() => props.follow.jump()}><I n="arrow-down" s={12} />{props.follow.missed() ? `${props.follow.missed()} new` : "Latest"}</button></div>
</Show>;

/** A goal longer than this shows its first lines with a way to read the rest, so the activity below keeps its room. */
const GOAL_FOLD_CHARS = 280, GOAL_FOLD_LINES = 4;
export const longGoal = (goal: string) => goal.length > GOAL_FOLD_CHARS || goal.split("\n").length > GOAL_FOLD_LINES;
export function Head(props: { w: Worker; now: number }) {
  const [goalOpen, setGoalOpen] = createSignal(false);
  // A memo, so a refreshed worker record with the same id does not fold a goal the owner opened; only another worker does.
  const workerId = createMemo(() => props.w.id);
  // The block under the title (goal, model, usage, review) is folded until asked for, so the feed keeps its room.
  const [detailsOpen, setDetailsOpen] = createSignal(false);
  createEffect(on(workerId, () => { setGoalOpen(false); setDetailsOpen(false); }, { defer: true }));
  const folds = () => longGoal(props.w.goal);
  return <div class="d-h">
    <div class="d-title">{workerLabel(props.w)}<Face w={props.w} />
      <button type="button" class="lnk ws-head-toggle" aria-expanded={detailsOpen() ? "true" : "false"} aria-controls={`head-${props.w.id}`} onClick={() => setDetailsOpen(!detailsOpen())}>{detailsOpen() ? "Hide details" : "Show details"}</button></div>
    <Show when={detailsOpen()}><div class="ws-head-body" id={`head-${props.w.id}`}>
    <div class={`d-goal${folds() ? goalOpen() ? " ws-goal-open" : " ws-goal-folded" : ""}`} id={`goal-${props.w.id}`}><ResultText breaks text={props.w.goal} /></div>
    <Show when={folds()}><button class="lnk ws-goal-toggle" aria-expanded={goalOpen() ? "true" : "false"} aria-controls={`goal-${props.w.id}`} onClick={() => setGoalOpen(!goalOpen())}>{goalOpen() ? "Show less of the goal" : "Show the whole goal"}</button></Show>
    <Show when={props.w.stopReason}>{reason => <p class="cap">{reason()}</p>}</Show>
    <Grid w={props.w} now={props.now} />
    <ReviewDetails w={props.w} />
    </div></Show>
  </div>;
}

/** The one-line reason a worker with no result ended, from what the runtime recorded. */
const noResult = (ended: Worker["endedReason"]) => ended === "stopped_by_owner" ? "You stopped this worker before it reported a result."
  : ended === "stopped_by_coordinator" ? "The coordinator requested this stop before the worker reported a result."
  : ended === "cancelled_by_coordinator" ? "The coordinator cancelled this worker (the plan changed) before it reported a result."
  : ended === "worker_lost" ? "This attempt ended before the worker reported a result. Cortex scheduled another attempt."
  : "This worker reported no result.";

function ReviewDetails(props: { w: Worker }) {
  const review = () => props.w.review;
  return <Show when={review() && reviewLine(props.w)}><div class="res-sec ws-worker-review" role="status">
    <div class="res-h">Review</div><div>{reviewLine(props.w)}</div>
    <Show when={review()?.notCovered?.length}><ul class="cap muted">{review()!.notCovered!.map(item => <li>{item.item}: {item.reason}</li>)}</ul></Show>
    <Show when={review()?.rerun?.reason}><div class="cap muted">{review()!.rerun!.reason}</div></Show>
  </div></Show>;
}

function SubmissionHistory(props: { w: Worker }) {
  const refusals = () => props.w.resultRefusals!;
  const receipts = () => props.w.activity.filter(a => a.refusal);
  return <details class="res-sec ws-submission-history"><summary>Submission history ({refusals().count} {refusals().count === 1 ? "refusal" : "refusals"})</summary>
    <div class="cap">Latest reason: {refusalReason(refusals().code)}.</div>
    <For each={refusals().codes?.filter(code => code !== refusals().code)}>{code => <div class="cap muted">Earlier reason: {refusalReason(code)}.</div>}</For>
    <Show when={refusals().missing?.length}><ul class="cap"><For each={refusals().missing}>{item => <li><ReportText text={item} /></li>}</For></ul></Show>
    <For each={receipts()}>{a => <div class="cap muted">Recorded step {a.sequence}{a.toolCallRef ? <code> · {a.toolCallRef}</code> : ""} · {refusalReason(a.refusal!)}</div>}</For>
  </details>;
}

function WorkerOutcome(props: { w: Worker; model: Accessor<SessionModel>; onAsk?: () => void }) {
  const ws = useWs();
  const r = () => props.w.result;
  const evidence = createOpenState();
  const face = () => workerState(props.w);
  const historical = () => props.w.superseded || props.w.replacedIn !== undefined;
  const title = () => {
    if (r()?.objectiveStatus === "partial") return historical() ? "Earlier attempt · Partially delivered" : "Partially delivered";
    if (props.w.status === "cancelled") return props.w.stopUnconfirmed ? "Stop not confirmed" : props.w.stopping ? "Stopping…" : "Cancelled";
    if (!props.w.resultRefusals) {
      if (r()?.blockerDetail || props.w.blockerKind) return "Assignment blocked";
      if (!r() && props.w.endedReason === "worker_lost") return "Attempt interrupted";
      if (r()?.outcome === "failed" || props.w.status === "failed") return "Reported failure";
      return r() && props.w.status === "completed" ? "Completed" : "No result recorded";
    }
    if (historical()) return "Earlier attempt";
    if (r()?.outcome === "failed") return "Assignment reported failed";
    if (props.w.status === "completed" && r()) return "Result accepted";
    return isFinished(props.w) ? "Attempt ended without an accepted result" : "No accepted result recorded";
  };
  // A worker that finished with nothing recorded has no outcome to mark: a neutral ring, not a success tick.
  const nothingRecorded = () => title() === "No result recorded" || title() === "No accepted result recorded";
  const confirmed = () => {
    const { view } = props.model();
    return view.machine.connection === "connected" && !view.unknown && view.task.executionId === props.w.executionId;
  };
  const taskState = () => {
    if (!confirmed()) return "";
    const { view, session } = props.model();
    if (view.task.status === "paused") return "Task paused.";
    if (view.liveDecision) return view.liveDecision.kind === "permission" ? "Waiting for your permission." : "Waiting for your answer.";
    if (view.task.status === "working" && view.task.observedPhase === "planning" && session.plan?.revision)
      return "The coordinator is revising the plan.";
    return "";
  };
  const currentWorkers = createMemo(() => {
    const m = props.model(), task = m.view.task;
    if (!confirmed() || !["working", "needs_you"].includes(task.status)) return [];
    return m.workers.filter(w => w.taskId === task.id && w.executionId === task.executionId &&
      !w.stale && !w.superseded && w.replacedIn === undefined);
  });
  const actor = (w: Worker) => w.node ? `${workerLabel(w)} (${w.node})` : workerLabel(w);
  const acting = () => currentWorkers().filter(w => w.status === "working");
  const waiting = () => currentWorkers().filter(w => w.status === "waiting_you");
  const checksLine = () => {
    const checks = r()?.checks;
    if (!checks?.length) return "";
    return (["passed", "failed", "not_run", "unverified"] as const).flatMap(outcome => {
      const count = checks.filter(c => c.outcome === outcome).length;
      return count ? [count + " " + outcome.replace("_", " ")] : [];
    }).join(" · ");
  };
  return <>
    <div class="rcard ws-worker-result">
      <div class="rcard-h">
        <span class={`worker-outcome-label ${r()?.objectiveStatus === "partial" ? "st-warn" : nothingRecorded() ? "faint" : face().tone}`}>
          <I n={r()?.objectiveStatus === "partial" ? "alert" : nothingRecorded() ? "circle" : face().icon} s={14} />{title()}
        </span>
        <Show when={r()?.summary}>{summary => <CopySource text={summary()} label="Copy the worker result as Markdown" />}</Show>
      </div>
      <Show when={r()?.reportId}>{id => <div class="worker-outcome-report"><I n="file" s={14} />
        <ReportLink class="lnk" id={id()} caption="Open report" button />
      </div>}</Show>
      <div class="rcard-b">
        <Show when={r()?.remaining?.length}><section class="worker-outcome-fact"><h3>Remaining work</h3><ul><For each={r()?.remaining}>{item => <li><ReportText text={item} /></li>}</For></ul></section></Show>
        <Show when={r()?.blockerDetail}>{detail => <section class="worker-outcome-fact"><h3>Blocker</h3><ReportText text={detail()} /></section>}</Show>
        <Show when={(props.w.status === "cancelled" || props.w.status === "failed") && props.w.stopReason}>{reason => <section class="worker-outcome-fact"><h3>{props.w.status === "failed" ? "Reason for failure" : "Reason for stopping"}</h3><ReportText text={reason()} /></section>}</Show>
        <Show when={r()?.summary && (r()?.remaining?.length || r()?.blockerDetail)} fallback={
          <ResultText text={r()?.summary || (r() ? "No summary recorded." : isFinished(props.w) ? noResult(props.w.endedReason) : "This attempt has no recorded result summary yet.")} />
        }><details class="worker-summary-fold"><summary>Worker summary</summary><ResultText text={r()!.summary} /></details></Show>
        <Show when={props.w.resultRefusals || r()?.objectiveStatus === "partial"}>
          <Show when={taskState()}>{state => <div class="cap">{state()}</div>}</Show>
          <Show when={!taskState() && !acting().length && !waiting().length}><div class="cap muted">No worker is confirmed working on this execution.</div></Show>
          <Show when={acting().length}>
            <div class="cap">Working on this execution: {acting().map(actor).join(", ")}.</div>
          </Show>
          <Show when={waiting().length}><div class="cap">Waiting for you: {waiting().map(actor).join(", ")}.</div></Show>
        </Show></div>
      <Show when={r()?.checks.length} fallback={<div class="res-sec cap muted">No checks reported.</div>}>
        <details class="res-sec worker-evidence"><summary>Checks · {checksLine()}</summary>
          <div class="fold-block"><div class="steps"><For each={r()?.checks}>{(c, i) => <VerificationStep check={c} taskId={props.w.taskId}
            state={evidence} stateKey={`${props.w.id}:check:${i()}:${c.name}`} />}</For></div></div>
        </details>
      </Show>
      <Show when={r()?.edits?.length}>
        <details class="res-sec worker-evidence"><summary>Recorded edits · {r()!.edits!.length}</summary>
          <div class="fold-block"><div class="steps"><For each={r()!.edits}>{(edit, i) => <RecordedEditStep path={edit.path} add={edit.add} del={edit.del}
            label="Reported edit" taskId={props.w.taskId} state={evidence} stateKey={`${props.w.id}:edit:${i()}:${edit.path}`} />}</For></div></div>
          <div class="cap faint ws-mt4">Edits this worker recorded. Side effects of its commands may not appear. The full task diff is in Changes.</div></details>
      </Show>
      <Show when={props.w.resultRefusals}><SubmissionHistory w={props.w} /></Show>
      <Show when={r()?.attempts?.length}>
        <details class="res-sec worker-evidence"><summary>Attempts · {r()!.attempts!.length}</summary>
          <For each={r()!.attempts}>{a => <div class="chk"><I n={a.ok ? "check-circle" : "x-circle"} s={14} class={a.ok ? "st-ok" : "st-bad"} /><span>Attempt {a.n} <span class="faint">{a.detail}</span></span><span class="src">{a.at === null ? "" : clock(a.at)}</span></div>}</For></details>
      </Show>
      {/* On the result card itself, never floating over it: a floating button covered the result's last lines (its checks). */}
      <Show when={props.onAsk}><div class="res-sec ws-worker-ask"><button class="btn btn-line btn-sm" onClick={() => props.onAsk?.()}>Ask about this worker</button></div></Show>
    </div>
  </>;
}

/** The coordinator's own record, read the same way as a worker's feed. It stays current while the task runs. */
function CoordinatorFeed(props: { model: Accessor<SessionModel> }) {
  const ws = useWs();
  const m = () => props.model();
  // The exact feed on view (machine, project, task, execution): another one never shows this one's activity, nor its late reply.
  const key = () => `${m().view.machine.id}|${m().view.project.id}|${m().view.id}|${m().view.task.executionId ?? ""}`;
  const [feed, setFeed] = createSignal<{ key: string; worker: Worker } | null>(null), [failure, setFailure] = createSignal<{ key: string; text: string } | null>(null);
  const shown = () => { const f = feed(); return f && f.key === key() ? f.worker : null; };
  const error = () => { const f = failure(); return f && f.key === key() ? f.text : ""; };
  const running = () => m().mode === "live" || m().mode === "stopping";
  // One read in flight per feed; Retry starts another even while an earlier one hangs. A reply older than one already
  // applied changes nothing.
  let inFlight: string | null = null, asked = 0, applied = 0;
  const load = async (again = false) => {
    const at = key();
    if (inFlight === at && !again) return;
    inFlight = at;
    const n = ++asked, taskId = m().view.id;
    if (again) setFailure(null);
    try {
      const page = await ws.store.readWorkerActivity(taskId, `coordinator:${taskId}`);
      if (at !== key() || n < applied) return;
      applied = n;
      setFeed({ key: at, worker: { id: `coordinator:${taskId}`, taskId, executionId: "", role: "Coordinator", status: running() ? "working" : "completed", lane: "execution", goal: "", now: null, waitsFor: null, scope: [], route: null, attempt: null, elapsedMs: null, runningSince: null, context: null, usage: null, result: null, activity: page.activity, activityCursor: page.activityCursor ?? null, messages: page.messages } });
      setFailure(null);
    } catch (e) {
      // A read that was only slow is no failure: the skeleton (or the feed shown) stays, and the next read follows.
      if (at !== key() || n < applied || slowRead(e)) return;
      applied = n;
      setFailure({ key: at, text: e instanceof Error ? e.message : "Activity could not be loaded. Retry." });
    } finally { if (n === asked) inFlight = null; }
  };
  // Its first reveal waits for its own first read however long it takes; a read that failed (or offline) brings one notice
  // naming it with Retry. A feed already shown stays through a refresh that fails, with that failure above it.
  const first = createFirstView({ scope: ws.store, identity: () => `coordinator-activity|${key()}`, offline: () => unreachable(ws),
    reads: () => [{ section: "activity", state: shown() ? "settled" : error() ? "failed" : "pending" }], retry: () => void load(true) });
  // Every change the machine reports may be new coordinator activity, and the timer covers the time between reports.
  createEffect(on(() => props.model(), () => void load()));
  createTicker(() => void load(), 2500, running);
  const noFeed = () => ws.store.mode !== "real" && error() !== "" && !shown();
  return <Show when={!noFeed()} fallback={<div class="d-scroll"><div class="res-sec"><div class="res-h">Now</div>{m().session.coordinator.note || ws.t("nothingToReport")}</div></div>}>
    <Show when={error() && shown()}><div class="cap st-warn ws-cf-err" role="alert">{error()} <button class="lnk" onClick={() => void load(true)}>Retry</button></div></Show>
    <Show when={shown()} fallback={<div class="d-scroll" aria-busy={first.loading() ? "true" : undefined}>
      <Show when={first.loading()}><Skeleton kind="activity" label="Loading activity…" /></Show>
      <FirstViewNotice view={first} />
    </div>}>
      {w => <Stream model={props.model} w={w()} readOnly />}
    </Show>
  </Show>;
}

/** The full worker stream, shared by every worker entry point. */
export function WorkerPane(props: { model: Accessor<SessionModel>; pick: string; now: number; positions?: Map<string, StreamMemory> }) {
  const ws = useWs();
  const m = () => props.model();
  const [stopping, setStopping] = createSignal<Worker | null>(null);
  const positions = props.positions ?? new Map<string, StreamMemory>();
  const rosterWorker = () => m().workers.find(w => w.id === props.pick);
  const archived = () => m().archivedDispatches.get(props.pick);
  const lookup = createMemo(() => {
    const { task } = m().view;
    if (props.pick === CORTEX || props.pick === VERIFICATION || (rosterWorker() && !rosterWorker()?.activityDeferred) || !task.executionId || !ws.store.readWorkerAttempt) return false;
    return JSON.stringify([task.id, task.executionId, props.pick, rosterWorker()?.runtimeAttemptId ?? archived()?.attemptId ?? null]);
  });
  const [detail, { refetch }] = createResource(lookup, async key => {
    const [taskId, executionId, workerId, attemptId] = JSON.parse(key) as [string, string, string, string | null];
    try {
      const row = await ws.store.readWorkerAttempt!(taskId, workerId, attemptId ?? undefined);
      return { key, worker: row?.executionId === executionId ? row : null, failed: false };
    } catch { return { key, worker: null, failed: true }; }
  });
  const worker = () => {
    const roster = rosterWorker();
    if (roster && !roster.activityDeferred) return roster;
    const loaded = detail.latest?.key === lookup() ? detail.latest?.worker : null;
    return loaded && roster ? { ...loaded, status: roster.status, elapsedMs: roster.elapsedMs, runningSince: roster.runningSince } : loaded;
  };
  // A worker's status moving on re-reads it; its first appearance in the roster is not a move (the read already runs).
  createEffect(on(() => rosterWorker()?.status, (status, previous) => {
    if (previous !== undefined && status !== previous && lookup()) void refetch();
  }, { defer: true }));
  onMount(() => {
    const timer = setInterval(() => {
      if (lookup() && !detail.loading && rosterWorker()?.status === "working") void refetch();
    }, 4000);
    onCleanup(() => clearInterval(timer));
  });
  const dispatch = () => {
    const current = worker();
    if (!current) return archived();
    return m().session.timeline.find(row => row.kind === "worker_attempt" && row.workerId === current.id
      && row.attemptId === current.runtimeAttemptId) as WorkerDispatch | undefined;
  };
  // The coordinator is messaged from its conversation: the task's page, or the sprint's for the task planning a sprint.
  const routes = useTaskRoutes(() => ({ machine: m().view.machine.id, id: m().view.id }));
  const planning = usePlanningSprint();
  const ask = (w: Worker) => {
    const v = m().view, sprint = planning();
    if (ws.localDrafts) {
      const scope = taskDraftScope(v.task, v.machine.id);
      const key = ws.localDrafts.key(sprint ? [...scope, "planner", sprint.id] : [...scope, "coordinator"]);
      if (!ws.localDrafts.read(key)) ws.localDrafts.set(key, `About ${workerLabel(w)}: `);
    } else ws.drafts.set(v.id, `About ${workerLabel(w)}: `);
    ws.go(routes.conversation());
  };
  const session = () => m().session;
  const w = () => worker()!;
  const coordinatorRoute = () => ws.route(recordedCoordinatorRoute(m(), ws.store.mode === "demo"));
  const check = () => verificationFace(m());
  const verificationGroups = () => {
    const groups = new Map<string, NonNullable<ReturnType<typeof session>["verificationCommands"]>>();
    const legacy: NonNullable<ReturnType<typeof session>["verificationCommands"]> = [];
    for (const command of session().verificationCommands ?? []) {
      if (!command.verificationRun) { legacy.push(command); continue; }
      const list = groups.get(command.verificationRun) ?? [];
      list.push(command); groups.set(command.verificationRun, list);
    }
    const result = Array.from(groups, ([id, commands], index) => ({ id: id as string | null, commands, ordinal: index + 1 })).reverse();
    if (legacy.length) result.push({ id: null, commands: legacy, ordinal: 0 });
    return result;
  };
  const verificationRows = createOpenState();
  const commandRow = (activity: Activity) => {
    const status = activity.command && commandStatus(activity);
    const outcome = activity.command?.reason === "native_verification_sandbox_unavailable" && activity.command.exit === null
      ? { text: "Not run", icon: "stop", tone: "st-idle" } : status;
    return <StepRow view={viewOfActivity(activity)} taskId={m().view.id} state={verificationRows}
      stateKey={JSON.stringify([m().view.id, activity.verificationRun, activity.sequence])} outcome={outcome}
      commandRef={activity.commandOutputRef} fallbackCommand={activity.text} args={activity.args} output={activity.output} tail={activity.command?.tail || undefined}
      pending={activity.command?.state === "running" || activity.command?.state === "stopping"}
      extra={<Show when={outcome}>{result => <div class="cap">{maskSecrets(result().text)}</div>}</Show>} />;
  };
  const commandSlots = (commands: Activity[]) => {
    const slots: Activity[][] = [];
    const byIndex = new Map<number, Activity[]>();
    for (const command of commands) {
      const index = command.verificationIndex;
      if (index == null) { slots.push([command]); continue; }
      let slot = byIndex.get(index);
      if (!slot) { slot = []; byIndex.set(index, slot); slots.push(slot); }
      slot.push(command);
    }
    return slots;
  };
  // Each refresh builds new groups and slots: what the reader unfolded is kept by run and step, not by the rows that show it.
  const folds = createKeptOpen();
  const slotKey = (attempts: Activity[]) => JSON.stringify([attempts[0].verificationRun ?? null, attempts[0].verificationIndex ?? attempts[0].sequence]);
  const commandSlot = (attempts: Activity[]) => <>
    {commandRow(attempts[attempts.length - 1])}
    <Show when={attempts.length > 1}><details {...folds.bind(`attempts:${slotKey(attempts)}`)}><summary>Earlier attempts ({attempts.length - 1})</summary><For each={attempts.slice(0, -1)}>{commandRow}</For></details></Show>
  </>;
  const body = () => {
    if (props.pick === CORTEX) return <>
      <div class="d-h"><div class="d-title">Coordinator<span class={`st ${m().view.fact.tone}`}>{m().view.fact.text}</span></div>
        <div class="d-goal">Coordinator for this task. Message it from the composer in Conversation.</div>
        <div class="d-grid"><Figure label="Model" value={coordinatorRoute()} /><Figure label="Elapsed" value={duration(elapsedOf(session().coordinator, props.now)) || null} /><Figure label="Context" value={contextLine(session().context)} /><Figure label="Usage" value={session().coordinator.usage === null ? null : tokens(session().coordinator.usage!)} /></div>
        <Show when={m().view.task.coordinatorResolution}>{r => <div class="d-grid" data-auto-route="">
          <Figure label="Routing" value={autoText(r())} />
          <Figure label="Complexity" value={tierLabel(r().resolution?.tier ?? null)} />
          <Figure label="Task type" value={taskTypeLabel(r().resolution?.intent ?? null)} />
          <Figure label="Confidence" value={confidenceText(r())} />
          <Figure label="Why" value={selectionReason(r())} />
          <Figure label="Escalations" value={r().escalations.length ? String(r().escalations.length) : null} />
        </div>}</Show></div>
      <CoordinatorFeed model={props.model} />
    </>;
    if (props.pick === VERIFICATION) return <>
      <div class="d-h"><div class="d-title">Runtime verification<span class={`st ${check().tone}`}><I n={check().icon} s={12} class={check().spin ? "spin" : undefined} />{check().label}</span></div>
        <div class="d-goal">Checks that run on their own after review. This is not a worker, so it cannot be messaged.</div></div>
      <div class="d-scroll">
        <Show when={check().checks.length > 0} fallback={<div class="res-sec"><div class="res-h">Planned checks</div>
          <Show when={session().verification.length > 0} fallback={<div class="cap muted">{ws.t("noneRecorded")}</div>}>
            <For each={session().verification}>{c => <div class="chk"><span role="img" aria-label="Not run" data-tooltip=""><I n="circle" s={14} class="faint" /></span><code>{c}</code></div>}</For>
          </Show></div>}>
          <div class="res-sec"><div class="res-h">Checks</div><For each={check().checks}>{c => <div class="chk"><I n={CHECK_ICON[c.outcome].icon} s={14} class={CHECK_ICON[c.outcome].tone} /><code>{c.name}</code><span class="src">{checkSource(c, ws.t("unsourcedCheck"))}</span></div>}</For></div>
        </Show>
        <Show when={!session().verificationCommands && session().verificationRuns?.length}>
          <div class="res-sec"><div class="res-h">Verification commands</div>
            <Keyed each={session().verificationRuns ?? []} by={run => JSON.stringify(run.runId)}>{run =>
              <ConversationVerification row={{id: JSON.stringify([m().view.id, run().runId]), runId: run().runId, at: run().at ?? undefined}}
                commands={[]} summary={run()} taskId={m().view.id} state={verificationRows} />
            }</Keyed>
          </div>
        </Show>
        <Show when={(session().verificationCommands ?? []).length > 0}><div class="res-sec"><div class="res-h">Verification commands</div>
          <For each={verificationGroups()}>{(group, i) => <Show when={i() === 0 && group.id !== null} fallback={<details {...folds.bind(`run:${group.id ?? "unidentified"}`)}><summary>{group.id === null ? "Earlier runs (unidentified)" : `Earlier run ${group.ordinal}`}</summary><For each={commandSlots(group.commands)}>{commandSlot}</For></details>}>
            <div class="res-h">Latest run</div><For each={commandSlots(group.commands)}>{commandSlot}</For>
          </Show>}</For></div></Show>
      </div>
    </>;
    if (!worker()) return <>
      <Show when={archived()}>{row => <div class="d-h">
        <div class="d-title">{row().roleLabel ?? "Worker"}<span class={`st ${dispatchFace(row()).tone}`}>{dispatchFace(row()).label}</span></div>
        <div class="d-grid"><Figure label="Model" value={ws.route(row().route ?? null)} />
          <Figure label="Started" value={row().at == null ? null : clock(row().at!)} /></div>
        <Show when={dispatchReason(row())}>{reason => <p>{reason()}</p>}</Show>
      </div>}</Show>
      <div class="note-panel" role="status"><Show when={!detail.loading} fallback="Loading recorded worker activity…">
        <Show when={detail()?.failed} fallback={archived() ? "No additional activity returned for this attempt."
          : m().view.task.executionId !== null && ws.store.factsShown(m().view.project.id, m().view.id) === false
            ? "This worker's record has not arrived yet." : "This worker is not part of the task."}>
          Worker activity could not be loaded. <button class="lnk" onClick={() => void refetch()}>Retry</button>
        </Show>
      </Show></div>
    </>;

    if (w().status === "pending" || w().status === "not_started") return <>
      <Head w={w()} now={props.now} />
      <div class="d-scroll"><div class="res-sec"><div class="res-h">{w().waitsFor ? "Waits for" : "Starts when"}</div>{w().waitsFor ? `${w().waitsFor}. It starts on its own when that node is done.` : "All execution nodes are done. The review starts on its own."}</div></div>
    </>;
    // The keyed pane owns only the selected worker's DOM; keep positions above it.
    const id = w().id;
    let position = positions.get(id);
    if (!position) positions.set(id, position = {});
    return <>
      <Head w={w()} now={props.now} />
      <Show when={dispatch() && dispatchReason(dispatch()!)}>{reason => <p class="res-sec">{reason()}</p>}</Show>
      <Show when={w().status === "waiting_you"}><div class="res-sec">Answer the open question in Conversation.</div></Show>
      <Stream model={props.model} w={w()} onAsk={() => ask(w())} onStop={() => setStopping(w())} position={position} />
    </>;
  };
  // A pane rebuilds only when it shows a different worker or kind of worker: the composer and scroll position must survive new events.
  const kind = createMemo(() => { const w = worker(); return `${props.pick}:${w ? (w.status === "pending" || w.status === "not_started" ? "later" : "live") : "other"}`; });
  return <>
    <Show when={kind()} keyed>{_ => body()}</Show>
    <StopWorker worker={stopping()} onClose={() => setStopping(null)} />
  </>;
}
