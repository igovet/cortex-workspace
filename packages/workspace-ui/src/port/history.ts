import type { HistoryRow } from "@cortex/workspace-contract";
import type { TimelineEntry } from "@cortex/workspace-domain";
import { activeTookText, displayStep, STEP_PREFIX, isHiddenStep, isPlumbingStep, isToolName, toolLabel, viewOfText, workedText } from "../tool-names";

/** What the runtime's display feed holds for one task, in order. */
export type FeedRow = { historyId: string; sequence?: string; revision: string; kind: string; text?: string | null; toolStatus?: string | null; recordedAt?: string | null; availability?: string; reason?: string; workerDispatch?: HistoryRow["workerDispatch"]; verificationStart?: string; resultSnapshot?: { sourceEventId: string; version: string }; replyTurn?: unknown; replyClosed?: unknown; questionContextSequence?: string };
export type Dated = { at: string; entry: TimelineEntry; sequence?: string; orderId: string; questionContextSequence?: string; contextOriginalSequence?: string };
export const ordinal = (a: string, b: string) => a < b ? -1 : a > b ? 1 : 0;
/** Wire decimals are canonical and may exceed Number.MAX_SAFE_INTEGER. */
export const sequenceOrder = (a: string, b: string) => a.length - b.length || ordinal(a, b);
const position = (row: FeedRow) => ({ at: row.recordedAt ?? "", sequence: row.sequence, orderId: row.historyId });
const recordedInstant = (value: string | null | undefined) => {
  // The host records RFC 3339. A legacy placeholder or an unzoned value does not name an instant.
  if (!value || !/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/i.test(value)) return undefined;
  const parsed = Date.parse(value);
  return Number.isFinite(parsed) ? parsed : undefined;
};

export function shownFold(fold: Extract<TimelineEntry, { kind: "fold" }>, showAllTools: boolean) {
  return (showAllTools && fold.all) || fold;
}

const STATUS = /\s·\s(pending|in_progress|completed|failed|cancelled)$/;
/** `call:coordinator:es_1:tc_2` or `verification:1:212:0`: a machine's name for a step, which means nothing to a person. */
const isIdentifier = (text: string) => /^[A-Za-z_]+:\S+$/.test(text);
const NOISE = "Display update:";
const REPLY_CLOSED = "Display update: Reply closed";
/** These records cannot affect a history-only probe. Keep them in the wire
 * window: decisions can still use their sequences as ordering boundaries. */
export function inertHistoryUpdate(row: FeedRow) {
  return row.kind === "system" && row.text?.startsWith(NOISE) && row.text !== REPLY_CLOSED
    && !row.workerDispatch && !row.resultSnapshot && !row.verificationStart && row.reason !== "worker_refusal";
}
const replyTurnOf = (row: FeedRow) => typeof row.replyTurn === "string" && /^[\da-f]{24}$/.test(row.replyTurn) ? row.replyTurn : undefined;
/** The runtime's divider row for a completed context compaction (`COMPACTION_DIVIDER` in the core history projection). */
const COMPACTED = "Context compacted";
const WAITING_FOR_ANSWER = "[Ended turn: waiting for the owner's answer]";
// Older Claude adapters sent startup notices as a blockquoted assistant chunk.
const LEGACY_MCP_FAILURE = /^\n{2,4}> \*\*MCP server "([^"\r\n]{1,256})" failed to start:\*\* Its tools are unavailable in this session\. Run \/mcp for the error\.\n\n$/;
/** The runtime's recovery capsule starts with these words in every engine prompt. A message that carries them is the
 *  model repeating its own input (once even inventing a compaction notice after it), never something to read as a reply. */
const CAPSULE = "retained-state recovery capsule";
/** The engine's own context frames reach the model wrapped in this tag; a reply that writes it is inventing prompt text. */
const REMINDER = "<system-reminder>";
/** What may stand before an echo at a message's start: a few stray characters (a cut word) and, before the capsule header,
 *  the one word that names the product. A sentence before it is prose. */
const STRAY = /^\S{0,8}$/, NAMED = /^\S{0,8}(?:\s+\S{1,10})?$/;
const count = (body: string, part: string) => body.split(part).length - 1;
/**
 * Whether a message is the model repeating prompt text rather than a reply: it opens with the capsule header or a reminder
 * block, carries two or more reminder blocks, or carries the capsule header followed by its JSON data. A reply that only
 * mentions the tag or the capsule once, inside its own prose, is a reply and stays visible.
 */
const echoed = (body: string) => {
  const text = body.trimStart(), capsule = text.indexOf(CAPSULE), reminder = text.indexOf(REMINDER);
  if ((capsule >= 0 && NAMED.test(text.slice(0, capsule).trim())) || (reminder >= 0 && STRAY.test(text.slice(0, reminder).trim()))) return true;
  if (count(text, REMINDER) >= 2) return true;
  return capsule >= 0 && /^[^{]{0,200}\{\s*"/.test(text.slice(capsule + CAPSULE.length));
};
export const CAPSULE_ECHO = "The model repeated its internal working context instead of replying. It is hidden here.";
/** A worker launch is already shown in the Workers card under the turn; repeating it as a step shows every worker twice. */
const WORKER_LAUNCH = /^Worker:\s/;

/** `mcp__cortex__project_read` reads as "Read". A step that is already a sentence stays one. */
function stepName(text: string) {
  if (isToolName(text)) return toolLabel(text);
  const name = text.replace(/^mcp__[^_]+(?:_[^_]+)*?__/, "");
  if (/\s/.test(name)) return name;
  const words = name.replace(/[_-]+/g, " ").trim();
  return words ? words[0].toUpperCase() + words.slice(1) : name;
}

/** One reading of a turn's steps: what it counted, and between which rows. */
type Reading = { first: FeedRow; last: FeedRow; names: string[]; failed: number; times: number[] };
/** The simplified reading leaves out the runtime's own steps; `all` is the reading with them, kept so the reader can switch to it. */
type Steps = Reading & { all: Reading };
function foldOf(run: Reading): { text: string; steps: string[] } {
  const counted: { name: string; n: number }[] = [];
  for (const name of run.names) { const tail = counted.at(-1); if (!displayStep(name) && tail?.name === name) tail.n++; else counted.push({ name, n: 1 }); }
  const took = activeTookText(run.times);
  const text = workedText(took, run.names.map(viewOfText), run.failed);
  return { text, steps: counted.map(c => c.n > 1 ? `${c.name} ×${c.n}` : c.name) };
}
function fold(run: Steps): Dated | null {
  if (!run.all.names.length) return null;
  const simple = run.names.length ? foldOf(run) : { text: "", steps: [] as string[] };
  const all = foldOf(run.all);
  // A turn of only the runtime's own steps is an empty fold: the page draws it only when every tool call is asked for.
  return { ...position(run.first), entry: { id: `history:${run.all.first.historyId}:${run.all.first.revision}`, kind: "fold", ...simple,
    ...(all.text !== simple.text || all.steps.length !== simple.steps.length ? { all } : {}) } };
}

/**
 * The feed as a person reads it. It arrives as streamed chunks and raw tool events, so one sentence is many rows and one tool
 * call is several. Text joins back into the message it was, tool events fold into one line per turn, and a machine identifier
 * or a display update is never shown. Nothing here invents an event: every entry comes from the rows it replaces.
 */
export const REPLY_IN_EARLIER_HISTORY = "A reply starts in earlier history. Scroll up or choose Show earlier to read it.";

/**
 * One call's step text after an update row joined it. The whole conversation is projected again on every change, and writing
 * the merged step out again (its whole output, up to 18 KB) for each of thousands of calls cost more than all the rest of the
 * projection. A row's merge is kept against the text it was merged into: the same row onto the same text gives the same string.
 */
const merges = new WeakMap<FeedRow, { into: string | null | undefined; text: string }>();
function mergedStep(row: FeedRow, into: string | null | undefined, detail: ReturnType<typeof displayStep>) {
  const held = merges.get(row);
  if (held && held.into === into) return held.text;
  const joined: Record<string, unknown> = { ...displayStep(into ?? ""), ...detail };
  // The newer row decides whether the step is still read compact; a whole one carries its own fields.
  if (!detail?.lazy) { delete joined.lazy; delete joined.rowSeq; }
  const text = STEP_PREFIX + JSON.stringify(joined);
  merges.set(row, { into, text });
  return text;
}

/**
 * Whether the coordinator already said exactly this, with only steps between: an answer delivered through the runtime is
 * recorded after the same text the engine streamed, and the feed shows it once.
 */
function repeatsReply(out: Dated[], body: string): boolean {
  const norm = (v: string) => v.replace(/\s+/g, " ").trim();
  for (let i = out.length - 1; i >= 0; i--) {
    const e = out[i].entry;
    if (e.kind === "fold" || e.kind === "line") continue;
    return e.kind === "cortex" && norm(e.text) === norm(body);
  }
  return false;
}

/** The streamed prose and the submitted answer are one answer when they are equal or one holds the other. */
function sameAnswer(streamed: string, submitted: string): boolean {
  const norm = (v: string) => v.replace(/\s+/g, " ").trim();
  const a = norm(streamed), b = norm(submitted);
  return a === b || (b.length > 0 && a.includes(b));
}

export function conversationOf(rows: FeedRow[], known: { description: string; answers: string[]; partial?: boolean; hasQuestion?: boolean; breaks?: readonly string[]; noteCutReply?: boolean }): Dated[] {
  // Split ACP updates have one call id. Merge fields without losing the initial input.
  const calls = new Map<string, FeedRow>(), ordered: FeedRow[] = [], closedTurns = new Set<string>();
  const resultTurns = new Set<string>();
  const outcomes = new Map<string, NonNullable<FeedRow["workerDispatch"]>>();
  for (const row of rows) {
    if (row.kind === "system" && row.workerDispatch?.updateOnly) {
      const {workerId, attemptId} = row.workerDispatch;
      outcomes.set(JSON.stringify([workerId, attemptId]), row.workerDispatch);
      continue;
    }
    const replyTurn = replyTurnOf(row);
    if (replyTurn && row.kind === "system" && row.resultSnapshot) resultTurns.add(replyTurn);
    if (replyTurn && ((row.kind === "system" && row.text === REPLY_CLOSED)
      || (row.kind === "assistant" && row.replyClosed === true))) closedTurns.add(replyTurn);
    const failedServer = row.kind === "assistant" && LEGACY_MCP_FAILURE.exec(row.text ?? "")?.[1];
    if (failedServer) {
      ordered.push({ ...row, kind: "tool", toolStatus: "failed", text: `MCP server "${failedServer}" was unavailable in this session.` });
      continue;
    }
    const detail = row.kind === "tool" ? displayStep(row.text ?? "") : null;
    if (detail?.callId) {
      const prior = calls.get(detail.callId);
      if (prior) {
        // Receipt-backed updates already contain the complete allowlisted step.
        // Keep their reference while coalescing the broker's start and finish.
        const text = detail.callId.startsWith("cortex-broker:") ? row.text : mergedStep(row, prior.text, detail);
        Object.assign(prior, { text, toolStatus: row.toolStatus });
      } else { const copy = {...row}; calls.set(detail.callId, copy); ordered.push(copy); }
    } else ordered.push(row);
  }
  const out: Dated[] = [], answers = [...known.answers];
  const seenResults = new Set<string>();
  const turnOfEntry = new WeakMap<Dated, string>();
  let text: { row: FeedRow; parts: string[]; replyTurn?: string } | null = null, steps: Steps | null = null;
  // With only the latest part of the conversation read (`partial`), its first message or turn of steps may have begun among
  // the rows not read: its text would read cut at its start and its fold would count only part of that work. It is left out
  // until the rows before it are read. An owner's message or an unreadable row ends that first part.
  let leading = known.partial === true, cutReply: FeedRow | undefined;
  const endText = () => {
    const published = text?.replyTurn !== undefined && resultTurns.has(text.replyTurn);
    if (text && leading) {
      if (text.row.kind === "assistant" && !published) cutReply = text.row;
      leading = false;
    } else if (text) {
      const body = text.parts.join("").trim(), id = `history:${text.row.historyId}:${text.row.revision}`;
      // The decision card already owns the question and its answer.
      const waiting = known.hasQuestion && text.row.kind === "assistant" && body === WAITING_FOR_ANSWER;
      if (echoed(body)) out.push({ ...position(text.row), entry: { id, kind: "line", icon: "archive", text: CAPSULE_ECHO, at: null, rule: false } });
      else if (body && !waiting && !published && !repeatsReply(out, body)) {
        const at = recordedInstant(text.row.recordedAt);
        const streaming = text.replyTurn !== undefined && !closedTurns.has(text.replyTurn);
        const pushed: Dated = { ...position(text.row), questionContextSequence: text.row.questionContextSequence, entry: { id, kind: "cortex", text: body, ...(at === undefined ? {} : { at }), ...(streaming ? { streaming: true } : {}) } };
        if (text.replyTurn) turnOfEntry.set(pushed, text.replyTurn);
        out.push(pushed);
      }
    }
    text = null;
  };
  const endSteps = () => { if (steps && leading) leading = false; else if (steps) { const entry = fold(steps); if (entry) out.push(entry); } steps = null; };
  let boundary = 0;
  for (const row of ordered) {
    // A question belongs after rows at its own sequence. It ends the preceding reply or step group.
    while (row.sequence !== undefined && known.breaks?.[boundary] !== undefined && sequenceOrder(known.breaks[boundary], row.sequence) < 0) {
      endText(); endSteps(); leading = false; boundary++;
    }
    const body = row.text ?? "";
    if (row.kind === "user" && row.text != null) {
      endText(); endSteps(); leading = false;
      const said = body.trim(), answered = answers.indexOf(said);
      // The task's own description heads the page, and an answer reads with its question.
      if (answered >= 0) answers.splice(answered, 1);
      else if (said && said !== known.description.trim()) out.push({ ...position(row), entry: { id: `history:${row.historyId}:${row.revision}`, kind: "said", text: said } });
    } else if (row.kind === "system" && row.workerDispatch) {
      const { workerId, attemptId, route, roleLabel } = row.workerDispatch;
      const outcome = outcomes.get(JSON.stringify([workerId, attemptId]));
      const { terminalStatus, terminalReason } = outcome ?? row.workerDispatch;
      endText(); endSteps(); leading = false;
      const at = recordedInstant(row.recordedAt);
      out.push({ ...position(row), entry: { id: `worker-attempt:${attemptId}`, kind: "worker_attempt", workerId, attemptId,
        ...(roleLabel ? {roleLabel} : {}), ...(terminalStatus ? {terminalStatus, terminalReason} : {}),
        ...(at === undefined ? {} : { at }), ...(route === undefined ? {} : { route }) } });
    } else if (row.kind === "system" && row.resultSnapshot) {
      endText(); endSteps(); leading = false;
      const { sourceEventId, version } = row.resultSnapshot;
      if (seenResults.has(sourceEventId)) continue;
      seenResults.add(sourceEventId);
      // Older recorded turns have no direct publication link. Suppress only
      // an adjacent, verbatim display copy with no question boundary between.
      const previous = out.at(-1), lastDecision = known.breaks?.[boundary - 1];
      if (!replyTurnOf(row) && previous?.entry.kind === "cortex" && !previous.questionContextSequence
        && row.text != null && sameAnswer(previous.entry.text, row.text) && (lastDecision === undefined
          || (previous.sequence !== undefined && sequenceOrder(lastDecision, previous.sequence) < 0))) {
        out.pop();
        // The turn that streamed the answer is the turn that submitted it: its later prose is not a second answer.
        const turn = turnOfEntry.get(previous);
        if (turn) resultTurns.add(turn);
      }
      const at = recordedInstant(row.recordedAt);
      const paged = row.text == null && (row.reason === "content_exceeds_page_limit" || row.reason === "content_exceeds_wire_limit");
      out.push({ ...position(row), entry: { id: `result:${sourceEventId}`, kind: "result", sourceEventId, version, text: row.text ?? null,
        ...(paged ? { paged: true } : {}),
        ...(at === undefined ? {} : { at }) } });
    } else if (row.kind === "system" && row.verificationStart) {
      const runId = row.verificationStart;
      endText(); endSteps(); leading = false;
      const at = recordedInstant(row.recordedAt);
      out.push({ ...position(row), entry: { id: `runtime-verification:${runId}`, kind: "runtime_verification", runId,
        ...(at === undefined ? {} : { at }) } });
    } else if (row.kind === "system" && body && (row.reason === "worker_refusal" || row.reason === "coordinator_session_recovered")) {
      endText(); endSteps(); leading = false;
      out.push({ ...position(row), entry: { id: `history:${row.historyId}:${row.revision}`, kind: "line", icon: "help", text: body, at: recordedInstant(row.recordedAt) ?? null, rule: false } });
    } else if (row.kind === "system" && body === COMPACTED) {
      endText(); endSteps(); leading = false;
      out.push({ ...position(row), entry: { id: `history:${row.historyId}:${row.revision}`, kind: "divider", text: COMPACTED } });
    } else if (row.kind === "tool" || row.kind === "system") {
      const detail = displayStep(body);
      if (row.text == null || body.startsWith(NOISE) || WORKER_LAUNCH.test(body) || isHiddenStep(detail?.title ?? body.replace(STATUS, ""))) continue;
      endText();
      const title = body.replace(STATUS, "");
      steps ??= { first: row, last: row, names: [], failed: 0, times: [], all: { first: row, last: row, names: [], failed: 0, times: [] } };
      const readings = isPlumbingStep(detail?.title ?? title) ? [steps.all] : [steps, steps.all];
      for (const reading of readings) {
        if (!reading.names.length) reading.first = row;
        reading.last = row;
        const instant = Date.parse(row.recordedAt ?? "");
        if (Number.isFinite(instant)) reading.times.push(instant);
        if (row.toolStatus === "failed") reading.failed++;
        if (detail) reading.names.push(body);
        else if (body.startsWith("Plan\n")) reading.names.push("Updated the plan");
        else if (!isIdentifier(title) && row.toolStatus !== "completed") reading.names.push(stepName(title));
      }
    } else if (row.text != null) {
      const replyTurn = row.kind === "assistant" ? replyTurnOf(row) : undefined;
      if (text && (text.replyTurn !== replyTurn || text.row.questionContextSequence !== row.questionContextSequence)) endText();
      if (!body.trim() && !text) continue;
      endSteps();
      (text ??= { row, parts: [], replyTurn }).parts.push(body);
    } else {
      endText(); endSteps(); leading = false;
      out.push({ ...position(row), entry: { id: `history:${row.historyId}:${row.revision}`, kind: "line", icon: "help", text: "Part of this conversation could not be read", at: null, rule: false } });
    }
  }
  endText(); endSteps();
  // Never show a suffix as a reply: without the start, even internal context
  // echoed by a model could look like ordinary prose.
  if (known.noteCutReply && cutReply && !out.some(({ entry }) => entry.kind === "cortex")) {
    out.unshift({ ...position(cutReply), entry: { id: `history:cut-reply:${cutReply.historyId}`, kind: "line",
      icon: "help", text: REPLY_IN_EARLIER_HISTORY, at: null, rule: false } });
  }
  return out;
}
