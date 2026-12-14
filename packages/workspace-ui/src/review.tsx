import { FileContext } from "./result-links";
import { Portal } from "solid-js/web";
import { createEffect, createMemo, createSignal, createUniqueId, For, Match, on, onCleanup, onMount, Show, Switch } from "solid-js";
import { acceptedVersionSuffix, type Check, type FileDiff, type GitFile, type Result } from "@cortex/workspace-domain";
import { useWs } from "./ctx";
import { REQUESTING, RequestLabel } from "./request-feedback";
import { Counts, Diff, GitLetter, type HunkActions } from "./diff";
import { Lazy, Windowed } from "./windowed";
import { A, I, Keyed, LazyDetails, MenuItem, Pop } from "./kit";
import { ActionBar, Page, Region, Row, SectionHead, Strip, Toolbar, revealWhenCut } from "./layout";
import type { Route } from "./router";
import { automaticAcceptanceHold, automaticFinishOffer, automaticStaleResultHold, checkCounts, clock, finishHandoff, humanStatus, ownerHold, queuedSquash, readyStep, sameBranch } from "./selectors";
import { acceptBlocked, acceptOffered, changesOffered, checksLine, firstChanged, mergeBlocked, openChecks, reviewFor, sentence, stale, taskCheckout } from "./review-model";
import { checkWhy, closeBlocked, type SessionModel } from "./session-model";
import { CHECK_ICON } from "./worker";
import { ReportText } from "./report-links";
import { ResultText } from "./result-text";
import { CopySource } from "./message-copy";
/** Estimated height of one file's head, standing in for it until the block is near. */
const FILE_HEAD_ESTIMATE = 72;

type TaskRoute = Extract<Route, { name: "task" }>;
const sourceLabel = (c: Check, none: string) => c.source === "runtime" ? "Recorded by runtime" : c.source === "worker" ? "Reported by worker" : none;
const OUTCOME_WORD = { passed: "Passed", failed: "Failed", not_run: "Not run", unverified: "Unverified" } as const;
/** Keep an unverified observation visibly separate from a command that failed. */
export const checkSection = (outcome: Check["outcome"]) => OUTCOME_WORD[outcome];
/** The runtime identifies observations that do not block this result. */
const advisoryCheck = (c: Check) => c.blocking === false;
const visibleChecks = (checks: Check[], _automaticAccepted: boolean) => checks.filter(c => !advisoryCheck(c));

/** One line of counts. Only reported outcomes are named, so absent ones never read as zeros. */
export function Outcomes(props: { checks: Check[]; automaticAccepted?: boolean }) {
  const c = () => checkCounts(visibleChecks(props.checks, props.automaticAccepted === true));
  const cell = (n: number, tone: string, icon: string, label: string) => <Show when={n > 0}><span class={`st ${tone}`}><I n={icon} s={12} />{n} {label}</span></Show>;
  return <div class="rv-outc">
    {cell(c().passed, "st-ok", "check-circle", "passed")}
    {cell(c().failed, "st-bad", "x-circle", "failed")}
    {cell(c().not_run, "st-idle", "circle", "not run")}
    {cell(c().unverified, "st-idle", "help", "unverified")}
  </div>;
}
function RerunCheck(props: { taskId: string; check: Check; readOnly?: boolean }) {
  const ws = useWs();
  const task = () => ws.store.index().byId.get(props.taskId)!.task;
  const available = () => !props.readOnly && !task().integrationFacts?.alreadyInTarget && !stale(task()) && task().reviewActions?.pending !== true && !task().integration && task().conflict === "none" && ["review", "ready_to_merge"].includes(task().status);
  return <Show when={props.check.running} fallback={<Show when={props.check.blocking !== false && props.check.outcome !== "passed" && props.check.kind !== "manual" && props.check.kind !== "policy" && props.check.rerunnable === true && !!props.check.command?.length && available()}>
    <button class="btn btn-line btn-sm" aria-label={`Rerun ${props.check.name}`} {...ws.needs("rerun_check")} onClick={() => ws.run({ type: "rerun_check", taskId: props.taskId, digest: task().result!.digest, checkIndex: task().result!.checks.indexOf(props.check) })}>Rerun check</button>
  </Show>}><span role="status">{ws.t("rerunning")}</span></Show>;
}
const CommandOutput = (props: { c: Check }) => <Show when={props.c.command?.length}><LazyDetails class="rv-cmd" open={!!props.c.output} summary={<summary>Command and output</summary>}><pre>{props.c.command!.join(" ")}</pre>
  <Show when={props.c.cwd}><div>Working folder: {props.c.cwd}</div></Show><Show when={props.c.exitCode !== undefined}><div>Exit code: {props.c.exitCode}</div></Show><pre>{props.c.output || "No command output recorded."}</pre></LazyDetails></Show>;

/**
 * The checks of a result by kind, each under its own heading on the rows' edge: what a person has to judge, what did not pass,
 * and what passed (every one with `all`, else only those with recorded output). A cut name or detail opens with a click.
 */
export function CheckRows(props: { checks: Check[]; taskId?: string; all?: boolean; readOnly?: boolean; onAsk?: (c: Check) => void; foldPassed?: boolean }) {
  const ws = useWs();
  const advisory = () => props.checks.filter(advisoryCheck);
  const manual = () => props.checks.filter(c => !advisoryCheck(c) && c.kind === "manual");
  const open = createMemo(() => openChecks(props.checks));
  const failed = createMemo(() => open().filter(c => c.outcome === "failed"));
  const notRun = createMemo(() => open().filter(c => c.outcome === "not_run"));
  const unverified = createMemo(() => open().filter(c => c.outcome === "unverified"));
  const passed = () => props.checks.filter(c => !advisoryCheck(c) && c.kind !== "manual" && c.outcome === "passed" && (props.all || !!c.output));
  // A check has no id: its name, numbered when two share one, names it across reads, so a background read that changes a check
  // updates its row in place and an opened output or detail stays open.
  const keys = createMemo(() => { const seen = new Map<string, number>(); return new Map(props.checks.map(c => { const n = (seen.get(c.name) ?? 0) + 1; seen.set(c.name, n); return [c, n === 1 ? c.name : `${c.name}#${n}`] as const; })); });
  const key = (c: Check) => keys().get(c) ?? c.name;
  const icon = (c: Check) => <I n={CHECK_ICON[c.outcome].icon} s={14} class={CHECK_ICON[c.outcome].tone} />;
  const detail = (c: Check) => c.source === "runtime" && c.outcome === "unverified" && /^ev_[a-z0-9_-]+$/i.test(c.detail.trim())
    ? <ReportText text={checkWhy(c)} /> : c.detail || c.technicalReason ? <><ReportText text={c.detail} /><Show when={c.technicalReason !== c.detail && c.technicalReason}>{c.detail ? " " : ""}{c.kind === "policy" ? "Not run: " : "Could not check: "}<ReportText text={c.technicalReason} /></Show></> : undefined;
  const source = (c: Check) => `${OUTCOME_WORD[c.outcome]}, ${sourceLabel(c, ws.t("unsourcedCheck")).toLowerCase()}`;
  const passedRows = () => <Keyed each={passed()} by={key}>{c => <><Row lead={icon(c())} title={<ReportText text={c().name} />} detail={detail(c())} end={<span>{sourceLabel(c(), ws.t("unsourcedCheck"))}</span>} /><CommandOutput c={c()} /></>}</Keyed>;
  const openRows = (items: () => Check[], askToFix: boolean) => <Keyed each={items()} by={key}>{c => <>
    <Row lead={icon(c())} title={<ReportText text={c().name} />} detail={detail(c())} end={<>
      <Show when={props.taskId}>{id => <RerunCheck taskId={id()} check={c()} readOnly={props.readOnly} />}</Show>
      <Show when={askToFix && props.onAsk} fallback={<span>{source(c())}</span>}><button class="btn btn-line btn-sm" {...ws.needs("request_changes")} onClick={() => props.onAsk!(c())}>Ask to fix</button></Show>
    </>} />
    <CommandOutput c={c()} />
  </>}</Keyed>;
  return <>
    <Show when={advisory().length > 0}><LazyDetails class="rv-checks rv-advisory" summary={<summary class="rv-adv-h"><SectionHead lead={<I n="chevron-right" s={12} class="faint rv-adv-chev" />} title="Informational evidence" count={advisory().length} /></summary>}>
      <Keyed each={advisory()} by={key}>{c => <Row lead={icon(c())} title={<ReportText text={c().name} />} detail={detail(c()) || "Recorded as informational evidence; it does not block this result."} end={<span>{source(c())}</span>} />}</Keyed>
    </LazyDetails></Show>
    <Show when={manual().length > 0}><section class="rv-checks" aria-label="Check manually"><SectionHead title="Check manually" count={manual().length} />
      <Keyed each={manual()} by={key}>{c => <Row lead={<I n="eye" s={14} class="faint" />} title={<ReportText text={c().name} />} detail={<ReportText text={c().detail || "Needs a person’s judgement. Not counted as passed or failed; does not block Accept."} />} />}</Keyed>
    </section></Show>
    <Show when={failed().length > 0}><section class="rv-checks" aria-label={checkSection("failed")}><SectionHead title={checkSection("failed")} count={failed().length} />
      {openRows(failed, true)}
    </section></Show>
    <Show when={notRun().length > 0}><section class="rv-checks" aria-label={checkSection("not_run")}><SectionHead title={checkSection("not_run")} count={notRun().length} />
      {openRows(notRun, false)}
    </section></Show>
    <Show when={unverified().length > 0}><section class="rv-checks" aria-label={checkSection("unverified")}><SectionHead title={checkSection("unverified")} count={unverified().length} />
      {openRows(unverified, false)}
    </section></Show>
    <Show when={passed().length > 0}><Show when={props.foldPassed} fallback={<section class="rv-checks" aria-label="Passed">
      <SectionHead title="Passed" count={passed().length} />{passedRows()}
    </section>}><details class="rv-checks rv-advisory" open={false}><summary class="rv-adv-h">
      <SectionHead lead={<I n="chevron-right" s={12} class="faint rv-adv-chev" />} title="Passed checks" count={passed().length} />
    </summary>{passedRows()}</details></Show></Show>
  </>;
}
/** Only consume the contiguous block emitted by the runtime. Other warnings keep their severity. */
function verificationNotes(result: Result) {
  const warnings = result.warnings ?? [];
  const heading = /^The runtime's own verification of this version passed\. (\d+) self-reported checks? it does not cover (?:is|are) shown for information and (?:does|do) not block acceptance:$/;
  const start = warnings.findIndex(w => heading.test(w));
  const count = start < 0 ? 0 : Number(warnings[start].match(heading)![1]);
  const remaining = result.openChecks ?? [];
  const attached = new Map<number, string[]>();
  const extra: string[] = [];
  let end = start + 1;
  for (; end <= start + Math.min(count, 10); end++) {
    const claim = /^(Reviewer|Worker) check “(.+)”: (.+)\.$/s.exec(warnings[end] ?? "");
    if (!claim) break;
    const matches = remaining.map((row, i) => row.name === claim[2] ? i : -1).filter(i => i >= 0);
    if (matches.length !== 1) { extra.push(warnings[end]); continue; }
    const i = matches[0];
    const reason = claim[3] + ".";
    const detail = remaining[i].detail?.trim().replace(/\.$/, "");
    const note = detail === claim[3] ? claim[1] + " check." : claim[1] + " check: " + reason;
    attached.set(i, [...(attached.get(i) ?? []), note]);
  }
  if (count > 10 && end === start + 11 && warnings[end] === `And ${count - 10} more self-reported check${count === 11 ? "" : "s"}.`) extra.push(warnings[end++]);
  return { start, end, extra, attached, count };
}

/** Disclosed limitations remain visible after result acceptance. */
export function ResultScope(props: { result: Result; machineId: string }) {
  const notes = createMemo(() => verificationNotes(props.result));
  // A check has no id: its name, numbered when two share one, so a refresh keeps each row (and the text it opened) in place.
  const openCheckKeys = createMemo(() => { const seen = new Map<string, number>(); return new Map((props.result.openChecks ?? []).map(c => { const n = (seen.get(c.name) ?? 0) + 1; seen.set(c.name, n); return [c, `${c.name}#${n}`] as const; })); });
  const criteria = () => props.result.criteria ?? [];
  const open = () => criteria().filter(item => item.status === "open");
  const closed = () => criteria().filter(item => item.status !== "open");
  const label = { reported_done: "Reported done", open: "Still open or unassessed", owner_closed: "Closed as is by owner, unfinished" } as const;
  const rows = (items: ReturnType<typeof criteria>) => <Keyed each={items} by={c => c.id}>{criterion =>
    <Row title={<ReportText text={criterion().statement} />} detail={criterion().evidence ? <ReportText text={criterion().evidence!} /> : undefined} end={<span>{label[criterion().status]}</span>} />
  }</Keyed>;
  return <>
    <Show when={props.result.confirmedHandoffs?.length}><section class="rv-checks" aria-label="Checks handed to another task"><SectionHead title="Checks handed to another task" count={props.result.confirmedHandoffs!.length} />
      <Keyed each={props.result.confirmedHandoffs ?? []} by={h => JSON.stringify([h.recipientRuntimeTaskId, h.argv])}>{handoff => <Row title={handoff().argv.join(" ")} detail="The check failed and was handed to another task. Its outcome is not established here." end={<Show when={handoff().recipientTaskId} fallback={<span>Task {handoff().recipientRuntimeTaskId}</span>}>{id => <A class="lnk" to={{ name: "task", machine: props.machineId, task: id() }}>Open receiving task</A>}</Show>} />}</Keyed>
    </section></Show>
    <Show when={props.result.criteriaPartial}><div class="rcard-note cap muted">Some historical criteria could not be included in this view.</div></Show>
    <Show when={open().length}><section class="rv-checks" aria-label="Open criteria"><SectionHead title="Open criteria" count={open().length} />
      {rows(open())}
    </section></Show>
    <Show when={props.result.openChecks?.length || notes().count}><section class="rv-checks" aria-label="Remaining checks and limitations"><SectionHead title="Remaining checks and limitations" count={props.result.openChecks?.length} />
      <Show when={notes().count}><p class="rv-verification-note">Runtime verification passed for this version. {notes().count === 1 ? "One self-reported check falls" : notes().count + " self-reported checks fall"} outside its coverage and {notes().count === 1 ? "does" : "do"} not block acceptance.</p></Show>
      <Keyed each={props.result.openChecks ?? []} by={check => openCheckKeys().get(check) ?? check.name}>{(check, i) => <Row title={<ReportText text={check().name} />} detail={<><Show when={check().detail}>{d => <ReportText text={d()} />}</Show><For each={notes().attached.get(i())}>{note => <div><ReportText text={note} /></div>}</For></>} />}</Keyed>
      <For each={notes().extra}>{note => <p class="rv-verification-note"><ReportText text={note} /></p>}</For>
    </section></Show>
    <Show when={closed().length}><details class="rv-checks rv-advisory" open={false}><summary class="rv-adv-h">
      <SectionHead lead={<I n="chevron-right" s={12} class="faint rv-adv-chev" />} title="Reported and closed criteria" count={closed().length} />
    </summary>{rows(closed())}</details></Show>
  </>;
}

/** The checks a result card lists: what is not proven, before it offers Accept. */
export function OpenChecks(props: { checks: Check[]; taskId?: string; readOnly?: boolean; foldPassed?: boolean }) {
  return <CheckRows checks={props.checks} taskId={props.taskId} readOnly={props.readOnly} all foldPassed={props.foldPassed ?? true} />;
}

/** Whether the strip that says why Accept is off is on screen, so Accept can point at it. */
// An automatic acceptance is only provisional until the recorded result still
// matches the checkout.  A later file change must return the task to an owner
// decision surface, otherwise the accepted-result presentation hides both the
// request-a-fresh-result and close-as-is controls.
const staleAutomaticAcceptance = (m: SessionModel) => automaticStaleResultHold(m.view) ||
  (!m.view.sprint && !!m.view.task.acceptance?.automatic && stale(m.view.task));
const reviewActionsShown = (m: SessionModel) => !m.view.automaticFact || automaticAcceptanceHold(m.view) || staleAutomaticAcceptance(m);
const acceptStripShown = (m: SessionModel) => { const t = m.view.task; return reviewActionsShown(m) && ["review", "ready_to_merge"].includes(t.status) && (!t.acceptance || staleAutomaticAcceptance(m) || automaticAcceptanceHold(m.view)) && !!acceptBlocked(t); };

/**
 * When Accept is off, the reason is written out beside it with the one action that clears it, so a result never sits in
 * Review with no way forward. Nothing here accepts for the owner: each action only asks for what the reason names.
 */
export function AcceptBlocker(props: { m: SessionModel; id?: string }) {
  // A queue hold carries its own decision, pinned above the message box. It is not offered a second time here.
  return <Show when={ownerHold(props.m.view)?.source !== "queue"} fallback={
    <p class="cap muted" id={props.id} role="note">{ownerHold(props.m.view)?.nextActor === "owner"
      ? "Your decision for this task is pinned in its conversation, above the message box."
      : "Nothing is needed from you: the work continues by itself."}</p>}>
    <AcceptBlockerBody m={props.m} id={props.id} />
  </Show>;
}

function AcceptBlockerBody(props: { m: SessionModel; id?: string }) {
  const ws = useWs();
  const t = () => props.m.view.task;
  const [repairPending, setRepairPending] = createSignal(false);
  const [repairError, setRepairError] = createSignal<string | null>(null);
  const holdReason = () => automaticAcceptanceHold(props.m.view) ? humanStatus(props.m.view.sprint?.automaticQueue?.reason) || null : null;
  const reason = () => holdReason() ?? (acceptStripShown(props.m) ? acceptBlocked(t()) : null);
  const checks = () => t().result?.checks ?? [];
  const rerunnable = () => checks().filter(c => c.blocking !== false && c.kind !== "manual" && c.kind !== "policy" && c.rerunnable === true && !!c.command?.length && c.outcome !== "passed" && !c.running);
  const canRerun = () => !stale(t()) && t().reviewActions?.pending !== true && !t().integration && t().conflict === "none" && rerunnable().length > 0;
  const rerun = async () => {
    const r = t().result!;
    for (const c of rerunnable()) { const sent = await ws.run({ type: "rerun_check", taskId: t().id, digest: r.digest, checkIndex: r.checks.indexOf(c) }); if (!sent.ok) return; }
  };
  const repairableChecks = () => checks().filter(c => c.blocking !== false && c.kind !== "manual" && c.kind !== "policy" && c.outcome !== "passed");
  const canRepair = () => (holdReason() || t().reviewActions?.pending !== true) && t().conflict === "none" && !t().integration &&
    (automaticAcceptanceHold(props.m.view) ||
    t().reviewActions?.unblockAction !== "refresh" && (stale(t()) || !checks().length || repairableChecks().length > 0 ||
    t().reviewActions?.unblockAction === "request_changes" && !checks().some(c => c.kind === "policy" && c.outcome !== "passed")));
  const askAgentToFix = (control: HTMLElement) => {
    const r = t().result;
    if ((!r && !holdReason()) || repairPending()) return;
    const names = repairableChecks().map(c => c.name.slice(0, 160)).slice(0, 20);
    const text = [
      r ? `Review result v${r.version} (${r.digest}) against the current workspace.` : "Review the blocked result of this task against the current workspace.",
      reason(), automaticStaleResultHold(props.m.view) ? "Reconcile the recorded task files with the current checkout. Preserve unrelated and staged edits. Leave Git staging, commit and task closure to the runtime." : "", names.length ? `Outstanding checks: ${names.join(", ")}.` : "",
      "Fix the underlying issue within this task, run the applicable checks with existing permissions, and publish a fresh result.",
    ].filter(Boolean).join(" ");
    setRepairPending(true);
    setRepairError(null);
    void ws.busy(ws.run({ type: "request_changes", taskId: t().id, text, now: ws.store.clock() }), control)
      .then(receipt => { if (!receipt.ok) setRepairError(receipt.message); })
      .catch(error => setRepairError(error instanceof Error ? error.message : "The repair request could not be sent."))
      .finally(() => setRepairPending(false));
  };
  const conflict = (): Route => ({ name: "task", machine: props.m.view.machine.id, task: t().id, tab: "changes", sub: "conflict" });
  // The task's coordinator has the conflict: the strip says so calmly and offers nothing to do.
  const handed = () => !!finishHandoff(t());
  const closableAsIs = () => staleAutomaticAcceptance(props.m) || automaticAcceptanceHold(props.m.view) || !!reason() && ["review", "ready_to_merge"].includes(t().status) && t().result?.acceptanceAvailable === false && t().reviewActions?.pending !== true
    && t().conflict === "none" && props.m.mode === "review";
  const finish = () => automaticFinishOffer(props.m.view);
  const allowAutomaticFinish = () => {
    const offer = finish();
    if (offer) ws.open({ kind: "accept", taskId: t().id, automaticFinish: offer });
  };
  return <>
    <Show when={ws.store.acceptanceIssue()?.taskId === t().id && !t().acceptance && ws.store.acceptanceIssue()}>{issue => <Strip class="rv-accept-error" tone="fail" role="alert" icon={<I n="alert" s={14} class="st-bad" />}
      action={<button class="btn btn-line btn-sm" onClick={() => ws.store.refreshResult(t().projectId)}>Refresh result</button>}>{issue().message} Acceptance was not confirmed. Refresh the result before trying again.</Strip>}</Show>
    <Show when={reason()}>{why => <Strip id={props.id} class="rv-why" tone={t().reviewActions?.pending || handed() ? "info" : "warn"} role="status" icon={handed() ? <I n="loader" s={14} class="spin st-run" /> : t().reviewActions?.pending ? <I n="circle" s={14} class="faint" /> : <I n="alert" s={14} class="st-warn" />} action={<Show when={!handed()}>
      <Show when={canRepair()}><button class="btn btn-primary btn-sm" {...ws.needs("request_changes")} aria-busy={repairPending()} disabled={repairPending()} data-why={repairPending() ? "Sending repair request to the agent…" : undefined} onClick={e => askAgentToFix(e.currentTarget)}>Ask agent to fix</button></Show>
      <Show when={t().reviewActions?.pending !== true}><Switch>
        <Match when={t().conflict !== "none"}><A class="btn btn-line btn-sm" to={conflict()}>Open the conflict</A></Match>
        <Match when={t().reviewActions?.unblockAction === "refresh"}><button class="btn btn-line btn-sm" onClick={() => ws.store.refreshResult(t().projectId)}>Refresh result</button></Match>
        <Match when={canRerun()}><button class="btn btn-line btn-sm" {...ws.needs("rerun_check")} onClick={e => void ws.busy(rerun(), e.currentTarget)}>{rerunnable().some(c => c.outcome === "failed") ? (rerunnable().length === 1 ? "Rerun the failed check" : "Rerun failed checks") : (rerunnable().length === 1 ? "Run the missing check" : "Run the missing checks")}</button></Match>
      </Switch></Show>
    </Show>}>{sentence(why())}</Strip>}</Show>
    {/* A runtime result that can never be accepted (its evidence is unavailable, or it comes from an earlier version) still has
        a way to finish: the owner can close it as is, marked not verified. */}
    <Show when={repairPending()}><div class="cap muted" role="status">Sending repair request to the agent…</div></Show>
    <Show when={repairError()}>{error => <div class="cap st-bad" role="alert">{error()}</div>}</Show>
    <Show when={closableAsIs()}><Strip class="rv-close" tone="info" role="status" icon={<I n="circle" s={14} class="faint" />}
      action={<>
        <Show when={finish()}><button class="btn btn-primary btn-sm" {...ws.needs("accept_result")} onClick={allowAutomaticFinish}>Allow Automatic to finish…</button></Show>
        <button class="btn btn-line btn-sm" {...ws.needs("close_task")} aria-disabled={closeBlocked(props.m) ? "true" : undefined} data-why={closeBlocked(props.m) ?? undefined} onClick={() => { if (!closeBlocked(props.m)) ws.closeTask(t().id); }}>Close as is…</button>
      </>}>{!automaticStaleResultHold(props.m.view) && automaticAcceptanceHold(props.m.view) && checks().some(c => c.kind === "policy" && c.outcome === "not_run") ? "Restricted checks cannot be run from this task. You can close the result with its recorded checks." : "Or keep what was done without accepting it."}</Strip></Show></>;
}

/** The decision on a result, at the top of Changes: the version, its checks, Request changes and Accept, in one row. */
export function ReviewBar(props: { requestChanges?: () => void; m: SessionModel }) {
  const ws = useWs();
  const why = createUniqueId();
  const t = () => props.m.view.task;
  const r = () => t().result!;
  const failed = () => r().checks.some(c => c.outcome === "failed");
  const allPassed = () => r().checks.length > 0 && r().checks.every(c => c.outcome === "passed");
  const ready = (): Route => ({ name: "task", machine: props.m.view.machine.id, task: t().id, tab: "changes" });
  const reviewing = () => changesOffered(t());
  const contained = () => props.m.view.project.hasGit !== false && t().integrationFacts?.alreadyInTarget === true;
  // The same step the header names: a project-folder task (or one without Git) is finished in place, never merged.
  const step = () => readyStep(t(), props.m.view.target, props.m.view.project.hasGit);
  const hint = () => contained() ? `Already in ${t().integrationFacts!.targetBranch}.` : props.m.view.automaticFact?.text ?? (t().status === "ready_to_merge" ? `${t().acceptance ? `${t().acceptance!.automatic ? "Automatically accepted" : "You accepted"}${acceptedVersionSuffix(t().acceptance)}.` : "Checks passed."} ${step() === "Ready to finish" ? "The task waits for your confirmation." : "The task waits in Ready to merge."}`
     : t().status === "closed_unverified" ? "This task was closed without verification." : t().status === "done" ? "This task is closed." : `Accept moves the task to ${step()}. Request changes reopens it.`);
  const describedBy = () => acceptStripShown(props.m) ? why : undefined;
  return <section class="rv-bar" aria-label="Review this result">
    <ActionBar start={<><I n={t().status === "done" ? "check-circle" : "eye"} s={14} class="faint" /><span class="w500">Result v{r().version}</span>
      <span class={`st ${failed() ? "st-bad" : allPassed() ? "st-ok" : "st-idle"}`}><I n={failed() ? "x-circle" : allPassed() ? "check-circle" : "circle"} s={12} />{checksLine(r().checks)}</span></>} hint={hint()}>
      <Show when={contained() && t().status === "ready_to_merge"}><A class="btn btn-primary" to={ready()}>Review closure</A></Show>
      <Show when={!contained() && reviewActionsShown(props.m) && !stale(t())}>
        <Show when={reviewing() && t().reviewActions?.pending !== true}><button class="btn btn-line" {...ws.needs("request_changes")} onClick={() => props.requestChanges?.()}>Request changes…</button></Show>
        <Show when={t().status === "ready_to_merge"} fallback={<Show when={acceptOffered(t())}><AcceptButton m={props.m} describedBy={describedBy()} /></Show>}><Show when={!t().acceptance}><AcceptButton m={props.m} line describedBy={describedBy()} /></Show><Show when={props.m.view.project.hasGit !== false} fallback={<button class="btn btn-primary" {...ws.needs("close_task")} aria-disabled={closeBlocked(props.m) ? "true" : undefined} data-why={closeBlocked(props.m) ?? undefined} onClick={() => { if (!closeBlocked(props.m)) ws.closeTask(t().id); }}>Close task…</button>}><Show when={!queuedSquash(t())}><A class="btn btn-primary" to={ready()}>{sameBranch(t(), props.m.view.target) ? "Finish task" : "Open Ready to merge"}</A></Show></Show></Show>
      </Show>
    </ActionBar>
    <Show when={!contained()}><AcceptBlocker m={props.m} id={why} /></Show>
  </section>;
}

export function AcceptButton(props: { m: SessionModel; small?: boolean; line?: boolean; describedBy?: string }) {
  const ws = useWs();
  const t = () => props.m.view.task;
  const blocked = () => ws.store.pendingTask("accept_result", t().id) ? REQUESTING.accept_result : acceptBlocked(t());
  return <button class={`btn ${props.line ? "btn-line" : "btn-primary"}${props.small ? " btn-sm" : ""}`} aria-describedby={blocked() ? props.describedBy : undefined} aria-disabled={blocked() ? "true" : undefined} data-why={blocked()} {...ws.needs("accept_result")} onClick={() => { if (!blocked()) ws.accept(t().id); }}><RequestLabel pending={ws.store.pendingTask("accept_result", t().id)} text={REQUESTING.accept_result}>Accept v{t().result?.version ?? ""}</RequestLabel></button>;
}

/** What the result says: the summary, cut to a few lines until asked for the whole, and where its changes are without Git. */
function ResultSummary(props: { m: SessionModel }) {
  const r = () => props.m.view.task.result!;
  const [more, setMore] = createSignal(false);
  const id = createUniqueId();
  return <div class="rv-top-in">
    <div id={id} class={`rv-sum${more() ? " open" : ""}`}><ResultText text={resultCardSummary(r())} /></div>
    <Show when={r().summary.length > 280}><button class="lnk rv-more" aria-controls={id} aria-expanded={more()} onClick={() => setMore(!more())}>{more() ? "Show less" : "Show the whole result"}</button></Show>
  </div>;
}

/** Remove only the exact runtime-generated suffix represented by the structured rows. */
export function resultCardSummary(result: Pick<Result, "summary" | "openChecks">): string {
  const checks = result.openChecks ?? [];
  if (!checks.length || checks.some(c => !c.name || !c.detail)) return result.summary;
  const groups: { key: string; detail: string; names: string[] }[] = [];
  for (const check of checks) {
    const detail = check.detail!;
    const key = detail.trim().replace(/\s+/gu, " ").toLowerCase();
    const group = groups.find(g => g.key === key);
    if (group) group.names.push(check.name);
    else groups.push({ key, detail, names: [check.name] });
  }
  // Keep stripping the legacy Russian heading from persisted reports without putting
  // localized chrome back into the source catalogue. The old heading is data, not UI copy.
  const legacyHeading = "\u041d\u0435 \u043f\u0440\u043e\u0432\u0435\u0440\u0435\u043d\u043e";
  const legacyLabel = "\u043f\u0440\u0438\u0447\u0438\u043d\u0430";
  for (const [heading, label] of [["Not verified", "blocker"], [legacyHeading, legacyLabel]]) {
    const suffix = `\n\n## ${heading}\n\n` + groups.map(g => `- ${g.names.join("; ")} — ${label}: ${g.detail}`).join("\n");
    if (result.summary.endsWith(suffix)) return result.summary.slice(0, -suffix.length);
  }
  return result.summary;
}

/** The result in the conversation. It says what is not proven before it offers Accept. */
export function ResultCard(props: { m: SessionModel; reviewInDock?: boolean; actionsMount?: HTMLElement; requestChanges?: () => void; askAboutResult?: () => void }) {
  const ws = useWs();
  const why = createUniqueId();
  const t = () => props.m.view.task;
  const r = () => t().result!;
  const c = () => props.m.session.changes;
  const changes = (): Route => ({ name: "task", machine: props.m.view.machine.id, task: t().id, tab: "changes", sub: "diff" });
  const ready = (): Route => ({ name: "task", machine: props.m.view.machine.id, task: t().id, tab: "changes" });
  const describedBy = () => acceptStripShown(props.m) ? why : undefined;
  const reviewHere = () => !props.reviewInDock && (props.m.view.project.hasGit === false || !t().integrationFacts?.alreadyInTarget);
  // Cleanup removes the source of the live digest. The recorded merge still identifies its accepted result.
  const mergedAndRemoved = () => {
    const task = t(), result = r();
    return task.status === "done" && task.work === "merged" && task.checkout.kind === "worktree"
      && task.workspaceDigest === null && !result.warnings?.includes("workspace_drift")
      && task.integration?.method === "squash" && task.integration.worktreeCleanup === "removed"
      && task.integration.digest === result.digest && task.acceptance?.digest === result.digest
      && (result.sourceVersion !== undefined ? task.acceptance.version === result.sourceVersion
        : ws.store.mode === "demo" && task.acceptance.version === result.version);
  };
  const warnings = () => r().warnings ?? [];
  const verification = createMemo(() => verificationNotes(r()));
  const informational = (warning: string) => warning === "The reviewer runs on the same model as the work it reviews.";
  const notes = () => warnings().filter(informational);
  const actions = () => <ActionBar place="card" class="rv-card-f" label="Result actions" start={<><Show when={props.m.view.project.hasGit !== false}><A class="btn btn-primary rv-review-link" to={changes()}>Review changes</A></Show><Show when={props.askAboutResult && !stale(t())}><button type="button" class="lnk" onClick={props.askAboutResult}>{ws.t("askAboutResult")}…</button></Show></>}>
      <Show when={reviewHere() && reviewActionsShown(props.m) && !stale(t())}>
        <Show when={changesOffered(t()) && t().reviewActions?.pending !== true}><button class="btn btn-sm" {...ws.needs("request_changes")} onClick={() => props.requestChanges?.()}>{ws.t("resultRequestChanges")}…</button></Show>
        <Show when={!automaticAcceptanceHold(props.m.view)}><Show when={t().status === "ready_to_merge"} fallback={<Show when={acceptOffered(t())}><AcceptButton m={props.m} small describedBy={describedBy()} /></Show>}><Show when={!t().acceptance}><AcceptButton m={props.m} small line describedBy={describedBy()} /></Show><Show when={props.m.view.project.hasGit !== false} fallback={<button class="btn btn-primary btn-sm" {...ws.needs("close_task")} aria-disabled={!!closeBlocked(props.m)} onClick={() => { if (!closeBlocked(props.m)) ws.closeTask(t().id); }}>Close task…</button>}><Show when={!queuedSquash(t())}><A class="btn btn-primary btn-sm" to={ready()}>{sameBranch(t(), props.m.view.target) ? "Finish task" : "Open Ready to merge"}</A></Show></Show></Show></Show>
      </Show>
    </ActionBar>;
  return <div class="rcard">
    <div class="rcard-h"><span class="rv-result-meta">{r().at != null ? `${clock(r().at!)}, ` : ""}{t().acceptance ? `accepted ${t().acceptance!.automatic ? "automatically" : "by you"}${t().acceptance!.at != null ? ` ${clock(t().acceptance!.at!)}` : ""}` : ws.store.mode === "real" ? "Runtime result" : "reviewed and checked"}</span><Show when={props.m.view.project.hasGit !== false && c()}>{x => <span class="cap muted tnum">{x().files} files, <Counts add={x().add} del={x().del} /></span>}</Show><Show when={r().summary}><CopySource text={r().summary} label="Copy the result as Markdown" /></Show></div>
    <h2 class="rcard-title">Result v{r().version}</h2>
    <Show when={props.m.view.sprint?.queueState === "paused" && props.m.view.sprint?.automaticQueue?.taskId === t().id}><div class="rcard-note cap st-warn">The task result is available. The sprint queue is paused; its decision is shown below.</div></Show>
    <div class="rcard-b"><ResultText text={resultCardSummary(r())} /></div>
    <For each={warnings().filter((warning, index) => !informational(warning) && !(index >= verification().start && index < verification().end))}>{warning => <div class="rcard-note cap st-warn"><ReportText text={humanStatus(warning)} /></div>}</For>
    <Show when={notes().length}><details class="rcard-note cap" open={false}><summary>Verification notes</summary><For each={notes()}>{warning => <p><ReportText text={humanStatus(warning)} /></p>}</For></details></Show>
    <ResultScope result={r()} machineId={props.m.view.machine.id} />
    <OpenChecks checks={r().checks} taskId={t().id} readOnly={!reviewHere()} foldPassed={props.m.view.project.hasGit !== false} />
    <Show when={stale(t()) && !mergedAndRemoved()}><Row class="rv-stale" lead={<I n="alert" s={14} class="st-warn" />} title="Stale result" detail={props.m.view.project.hasGit === false ? "The project folder has changed since this result was checked." : "The worktree has changed since this result was checked."} end={<span>Recorded by runtime</span>} /></Show>
    <Show when={reviewHere() && !automaticAcceptanceHold(props.m.view)}><AcceptBlocker m={props.m} id={why} /></Show>
    <Show when={props.actionsMount} fallback={actions()}>{mount => <Portal mount={mount()}>{actions()}</Portal>}</Show>
  </div>;
}

/** A file's head in the diff. Stage and Revert act on uncommitted changes, so a file committed in the result offers neither. */
function FileHead(props: { file: FileDiff; working: GitFile | null; onOpen: () => void; onStage: () => void; onRevert: () => void }) {
  const nameAt = () => props.file.path.lastIndexOf("/") + 1;
  return <div class="fhead"><I n="file" s={14} class="faint" /><span class="mono fhead-path">
    <span class="fhead-dir" ref={revealWhenCut} data-whole={props.file.path}>{props.file.path.slice(0, nameAt())}</span><span class="fhead-name">{props.file.path.slice(nameAt())}</span>
  </span><Counts add={props.file.add} del={props.file.del} />
    <span class="r">
      <Show when={props.working} fallback={<span class="cap faint">Committed in this result</span>}>{w => <>
        <button class="btn btn-sm" onClick={() => props.onStage()}>{w().stage === "staged" ? "Unstage" : "Stage"}</button>
        <button class="btn btn-sm" onClick={() => props.onRevert()}>Revert</button>
      </>}</Show>
      <button class="btn btn-sm" onClick={() => props.onOpen()}>Open in editor</button>
    </span></div>;
}

/** Evidence under the summary: counts in its head, then every check. It starts open unless every check passed. */
function Evidence(props: { m: SessionModel; onAsk: (c: Check) => void }) {
  const t = () => props.m.view.task;
  const checks = () => t().result?.checks ?? [];
  const counts = () => checkCounts(visibleChecks(checks(), t().acceptance?.automatic === true || (t().status === "ready_to_merge" && t().result?.automaticReady === true)));
  const canAsk = () => !t().integrationFacts?.alreadyInTarget && reviewActionsShown(props.m) && t().reviewActions?.pending !== true && (t().status === "review" || (t().status === "ready_to_merge" && !t().integration));
  const settled = () => checks().every(c => c.kind !== "manual" && c.outcome === "passed");
  // Keep fresh command output and no-Git result checks readable without an extra click. A
  // passed check with no output in a Git review remains folded to keep the compact review surface.
  const startsOpen = () => !settled() || props.m.view.project.hasGit === false || checks().some(c => !!c.output);
  return <LazyDetails class="evid" open={startsOpen()} summary={<summary class="evid-h"><I n="chevron-right" s={12} class="faint" /><span class="w500">Evidence</span><span class="grow"></span>
      <Show when={counts().passed}><span class="st st-ok"><I n="check-circle" s={12} />{counts().passed} passed</span></Show>
      <Show when={counts().failed}><span class="st st-bad"><I n="x-circle" s={12} />{counts().failed} failed</span></Show>
      <Show when={counts().not_run}><span class="st st-idle"><I n="circle" s={12} />{counts().not_run} not run</span></Show>
      <Show when={counts().unverified}><span class="st st-idle"><I n="help" s={12} />{counts().unverified} unverified</span></Show></summary>}>
    <div class="evid-b"><CheckRows checks={checks()} taskId={t().id} all onAsk={canAsk() ? props.onAsk : undefined} /></div>
  </LazyDetails>;
}

/**
 * The diff review. Accept, Commit and Merge stay three separate groups, because they are three different decisions.
 * With a diff, the result and its evidence share one bounded region and the diff keeps the rest; without one, the page scrolls
 * as a whole. Comments need a line of a diff, so a project without Git has no comment bar.
 */
export type ChangesViewState = {
  list?: number; diff?: number; page?: number;
  scope?: string; layout?: "unified" | "split"; hideSpace?: boolean; current?: string | null;
};

export function ChangesPanel(props: { requestChanges?: () => void; m: SessionModel; route: TaskRoute; viewState: ChangesViewState }) {
  const ws = useWs();
  const t = () => props.m.view.task;
  const state = () => ws.store.state();
  const review = createMemo(() => reviewFor(state(), t().id));
  const checkout = createMemo(() => taskCheckout(state(), t()));
  const view = props.viewState;
  const [scope, setScope] = createSignal(view.scope ?? "result");
  const [layout, setLayout] = createSignal<"unified" | "split">(view.layout ?? "unified");
  const [hideSpace, setHideSpace] = createSignal(view.hideSpace ?? false);
  const [current, setCurrent] = createSignal<string | null>(view.current ?? null);
  onCleanup(() => Object.assign(view, { scope: scope(), layout: layout(), hideSpace: hideSpace(), current: current() }));
  const rememberScroll = (key: "list" | "diff") => (el: HTMLElement) => {
    onMount(() => { el.scrollTop = view[key] ?? 0; });
    onCleanup(() => { view[key] = el.scrollTop; });
  };
  const resultLabel = () => t().result ? `Result v${t().result!.version}` : "All changes";
  const scopes = createMemo(() => [{ id: "result", label: resultLabel(), sub: review()?.source === "checkout" ? "Current checkout changes" : t().result ? "Changes for this result" : "Changes for this task", paths: review()?.files.map(f => f.path) ?? [] }, ...(review()?.scopes ?? [])]);
  const active = () => scopes().find(s => s.id === scope()) ?? scopes()[0];
  const files = createMemo(() => { const shown = new Set(active().paths); return (review()?.files ?? []).filter(f => shown.has(f.path)); });
  const totals = () => files().reduce((n, f) => ({ add: n.add + f.add, del: n.del + f.del }), { add: 0, del: 0 });
  createEffect(on(files, list => { if (!list.some(f => f.path === current())) setCurrent(list[0]?.path ?? null); }));
  // Reload only the selected summary. An older response cannot replace a newer selection.
  const [retry, setRetry] = createSignal(0);
  const [detail, setDetail] = createSignal<{ path: string; file?: FileDiff; reason?: string }>();
  createEffect(() => {
    retry();
    const path = current();
    const file = files().find(f => f.path === path);
    const read = ws.store.readTaskFileDiff;
    setDetail(undefined);
    if (!file || file.hunks.length || !read || review()?.sha) return;
    let active = true;
    onCleanup(() => { active = false; });
    void read(t().projectId, t().id, file.path).then(reply => {
      if (active) setDetail({ path: file.path, file: reply.file, reason: reply.reason });
    }).catch(error => {
      if (active) setDetail({ path: file.path, reason: error instanceof Error ? error.message : "The file diff could not be loaded." });
    });
  });
  const selectedDetail = (path: string) => detail()?.path === path ? detail() : undefined;
  const drafts = () => review()?.comments.filter(c => !c.sent).length ?? 0;
  const working = (path: string) => checkout()?.files.find(f => f.path === path) ?? null;
  const go = (file: FileDiff) => ws.go({ name: "task", machine: props.route.machine, task: props.route.task, tab: "code", file: file.path, line: firstChanged(file) });
  const send = () => { if (drafts()) ws.run({ type: "send_comments", taskId: t().id, now: ws.store.clock() }); };
  const checks = () => t().result?.checks ?? [];
  const askFix = (c: Check) => ws.run({ type: "request_changes", taskId: t().id, text: `Fix the failing check: ${c.name}. ${c.detail}`, now: ws.store.clock() });
  const hunkActions = (path: string): HunkActions | undefined => {
    const c = checkout(), file = working(path);
    if (!c || !file) return undefined;
    return { stage: i => ws.run({ type: "git_stage", checkoutId: c.id, path, staged: !file.hunks[i]?.staged, hunk: i }), revert: i => ws.open({ kind: "revert", checkoutId: c.id, path, hunk: i }), staged: i => !!file.hunks[i]?.staged };
  };
  let diffPane: HTMLDivElement | undefined;
  const pick = (path: string) => {
    setCurrent(path);
    queueMicrotask(() => {
      const row = diffPane?.children.namedItem(`diff-${path}`);
      if (row && diffPane && path === current()) {
        diffPane.scrollTop += row.getBoundingClientRect().top - diffPane.getBoundingClientRect().top;
      }
    });
  };
  const blockedMerge = () => t().checkout.kind === "worktree" && !checkout() ? ws.t("worktreeUnavailable") : mergeBlocked(t());
  const noGit = () => props.m.view.project.hasGit === false;
  const bounded = createMemo(() => !noGit() && files().length > 0);
  const rememberPageScroll = (el: HTMLDivElement) => {
    createEffect(() => {
      if (bounded()) return;
      el.scrollTop = view.page ?? 0;
      const save = () => { if (!bounded()) view.page = el.scrollTop; };
      el.addEventListener("scroll", save, { passive: true });
      onCleanup(() => el.removeEventListener("scroll", save));
    });
  };
  const commitTo = (): Route => ({ name: "project", machine: props.route.machine, project: t().projectId, view: "git", scope: { kind: "all" }, checkout: checkout()?.id });
  const top = () => <>
    <Show when={t().result}><ResultSummary m={props.m} /></Show>
    <Show when={t().result && checks().length > 0}><Evidence m={props.m} onAsk={askFix} /></Show>
  </>;
  const scopeMenu = `m-diff-scope-${createUniqueId()}`;
  const tools = () => <Toolbar small class="chg-tools" label="Diff view" start={<>
    <button class="pick ws-pick" popovertarget={scopeMenu}><span class="faint">Show</span>{active().label}<I n="chevron-down" s={12} /></button>
    <Pop id={scopeMenu} class="pop-anchor" align="left" label="Which changes to show" style={{ width: "240px" }}>
      {/* Kept by id: the first view is rebuilt on every read, and an open menu must not redraw its rows. */}
      <Keyed each={scopes()} by={s => s.id}>{s => <MenuItem label={s().label} sub={s().sub} check={s().id === active().id} onSelect={() => setScope(s().id)} />}</Keyed>
    </Pop>
    <div class="seg" role="group" aria-label="Diff layout">
      <button aria-current={layout() === "unified" ? "true" : "false"} onClick={() => setLayout("unified")}>Unified</button>
      <button aria-current={layout() === "split" ? "true" : "false"} onClick={() => setLayout("split")}>Split</button>
    </div>
    <label class="sw-l"><span class="sw"><input type="checkbox" aria-label="Hide whitespace changes" checked={hideSpace()} onChange={e => setHideSpace(e.currentTarget.checked)} /><i></i></span><span>Hide whitespace</span></label>
  </>} end={<>
    <span class="tnum">{files().length} file{files().length === 1 ? "" : "s"}, <Counts add={totals().add} del={totals().del} /></span>
    <Show when={review()?.source === "checkout"}><span class="faint">Current checkout</span></Show>
    <Show when={review()?.sha}><span class="faint l-compact-hide">Pinned result version</span></Show>
  </>} />;
  return <section class="task-panel rv-panel" aria-label={noGit() ? "Result" : "Changes"} onKeyDown={e => { if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) { e.preventDefault(); send(); } }}>
    <Page class={bounded() ? "l-work" : undefined} scroll={bounded() ? "none" : "vertical"} bodyRef={rememberPageScroll}
      head={<Show when={t().result} fallback={<Show when={automaticAcceptanceHold(props.m.view)}><AcceptBlocker m={props.m} /></Show>}><ReviewBar requestChanges={props.requestChanges} m={props.m} /></Show>}
      foot={<Show when={!noGit()}><ActionBar class="rv-foot" label="Review comments" start={<>
        <span class="cap muted">{drafts() ? `${drafts()} comment${drafts() === 1 ? "" : "s"}` : "No comments"}</span>
        <button class="btn btn-line" aria-disabled={drafts() ? undefined : "true"} data-why={drafts() ? undefined : "Add a comment on a line first"} {...ws.needs("send_comments")} onClick={send}>Send<Show when={ws.keys("Ctrl+Enter")}>{k => <span class="key">{k()}</span>}</Show></button>
      </>}>
        {/* A closed task has nothing left to commit from its review. */}
        <Show when={t().status !== "done" && t().status !== "closed_unverified"}><Show when={checkout()} fallback={<button class="btn btn-line" aria-disabled="true" data-why={ws.t("noCheckoutRecord")}>Commit…</button>}><A class="btn btn-line" to={commitTo()}>Commit…</A></Show></Show>
        <Show when={!sameBranch(t(), props.m.view.target) && !queuedSquash(t())}><span class="vr"></span><button class="btn btn-line" aria-disabled={blockedMerge() ? "true" : undefined} data-why={blockedMerge()} {...ws.needs("integrate")} onClick={() => { if (!blockedMerge()) ws.open({ kind: "merge", taskId: t().id, how: "squash" }); }}>Merge…</button></Show>
      </ActionBar></Show>}>
      <Show when={bounded()} fallback={<>
        {top()}
        <Show when={!noGit()}>{tools()}<div class="rv-note rv-diff-note"><span class="w500">{review()?.unavailableReason ? "Diff unavailable." : review() ? "No changes in this view." : "No diff recorded."}</span>
          <span>{review()?.unavailableReason ?? (review() ? (scopes().length > 1 ? "Pick another view in Show." : "This result did not change any files.") : ws.t("noTaskDiff"))}</span></div></Show>
      </>}>
        <Region class="rv-top">{top()}</Region>
        {tools()}
        <div class="chg-body">
          <div class="flist" role="region" aria-label="Changed files" tabIndex={0} ref={rememberScroll("list")}><Windowed each={files()} by={f => f.path} height={28}>{f => <FileContext path={f().path} source={() => ({ projectId: t().projectId, taskId: t().id, checkoutId: checkout()?.id })}><button class="fitem" aria-current={current() === f().path ? "true" : undefined} onClick={() => pick(f().path)}><GitLetter status={f().status} /><span class="trunc">{f().path}</span><span class="r"><Counts add={f().add} del={f().del} /></span></button></FileContext>}</Windowed></div>
          {/* Keyed by path: a background read that changes one file's diff redraws only that diff, and a comment being written stays. */}
          <div class="dview" role="region" aria-label="File differences" tabIndex={0} ref={el => { diffPane = el; rememberScroll("diff")(el); }}><Keyed each={files()} by={f => f.path}>{f => <div id={`diff-${f().path}`}>
            {/* The head and the body both wait until the block is near: 500 changed files must not draw 500 heads at once. */}
            <Lazy estimate={FILE_HEAD_ESTIMATE + Math.min(4000, 80 + (f().add + f().del) * 20)}>
            <FileHead file={f()} working={working(f().path)} onOpen={() => go(f())} onStage={() => { const c = checkout(), w = working(f().path); if (c && w) ws.run({ type: "git_stage", checkoutId: c.id, path: f().path, staged: w.stage !== "staged" }); }} onRevert={() => { const c = checkout(); if (c) ws.open({ kind: "revert", checkoutId: c.id, path: f().path }); }} />
            <Show when={f().hunks.length || !ws.store.readTaskFileDiff || review()?.sha} fallback={
              <Show when={current() === f().path} fallback={<button class="btn btn-sm" onClick={() => pick(f().path)}>Load file diff</button>}>
                <Show when={selectedDetail(f().path)} fallback={<div class="cap muted ws-pad" role="status">Loading file diff…</div>}>{loaded =>
                  <Show when={loaded().file?.hunks.length} fallback={<div class="cap muted ws-pad">{loaded().reason ?? (f().add + f().del > 0 ? "Changed lines were omitted from the file diff." : "This change has no text lines.")} <button class="btn btn-sm" onClick={() => setRetry(n => n + 1)}>Reload diff</button></div>}>
                    <Diff file={loaded().file!} layout={layout()} hideSpace={hideSpace()} taskId={t().id} comments={review()?.comments.filter(c => c.path === f().path)} />
                  </Show>
                }</Show>
              </Show>
            }>
            <Diff file={f()} layout={layout()} hideSpace={hideSpace()} actions={hunkActions(f().path)} taskId={t().id} comments={review()?.comments.filter(c => c.path === f().path)} />
            </Show>
            </Lazy>
          </div>}</Keyed></div>
        </div>
      </Show>
    </Page>
  </section>;
}
