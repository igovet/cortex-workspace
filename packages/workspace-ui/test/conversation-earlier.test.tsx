import { render } from "solid-js/web";
import { createRoot } from "solid-js";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Decision as WireDecision } from "@cortex/workspace-contract";
import { emptyConfig, LOCAL_MACHINE_ID, type NativeTaskDelta, type TimelineEntry } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { createRealPort } from "../src/port/real";
import { createWorkspaceStore } from "../src/store";
import { STEP_PREFIX } from "../src/tool-names";
import { conversationOf } from "../src/port/history";
import { firstWindowEntries } from "../src/first-view";
import { createRevealer, edgeReach } from "../src/edge-pager";
import { capabilitiesWire, flush, scriptedTransport, wireDecision, wireTask } from "./support";

/**
 * A native service whose history reads behave like the core's: `history.page` pages forward and names a forward cursor;
 * `history.earlier` reads from the end backwards (`prevCursor` for the rows before, `tailCursor` at the end of the consumed page).
 * `backward: false` is a service that does not know `history.earlier` and refuses it as the core's decoder does.
 * As in the core (`projections/history.rs`, `bound`), every cursor it hands out is bound to the page size it was read with
 * (`np1.<limit>.<row>`, `nt1.<limit>.<row>`, `nh.<limit>.<top>.<consumed>`), and a read that names a cursor with another
 * page size is refused with `invalid_cursor`.
 */
function service(options: { backward?: boolean; tail?: boolean; earlierDelay?: number; decisions?: WireDecision[]; decisionRevision?: string; secondTask?: boolean; resultText?: (params: unknown) => unknown } = {}) {
  const revisions = { history: options.decisionRevision, decisions: options.decisionRevision };
  const cards = options.decisions ?? [];
  const stamped = (revision: string | undefined) => revision === undefined ? {} : { decisionRevision: revision };
  let version = 1, high = 3, failNext = false, resetNext = false, repeatNext = false, heldReply: Promise<void> | undefined, heldForward: Promise<void> | undefined, heldDecisions: Promise<void> | undefined;
  const heldEarlier = new Map<string, Promise<void>>();
  const task = () => wireTask({ version: String(version), description: "Index the repository", executionId: "execution", phase: "execution", executionState: "running", runtimeState: "EXECUTING" });
  const rows: Record<string, unknown>[] = [];
  const at = (n: number) => new Date(Date.UTC(2026, 10, 17, 10) + n * 1000).toISOString();
  const add = (kind: string, text: string, toolStatus: string | null = null) => rows.push({ historyId: `h${rows.length}`, sequence: String(rows.length + 1), revision: "1", kind, text, toolStatus,
    recordedAt: at(rows.length), availability: "available" });
  const envelope = (data: unknown) => ({ protocol: { major: 2, mapping: 2 }, projectId: "p", generation: "g", version: "2", highWatermark: String(high), data });
  const reads: { operation: string; cursor: string | null }[] = [];
  /** The row count each backward read asked for, in order. */
  const limits: number[] = [];
  /** The row count each forward read asked for, in order. */
  const forwardLimits: number[] = [];
  /** Reads refused because their cursor was bound to another page size. */
  const refused: { operation: string; cursor: string; limit: number }[] = [];
  /** The fields of a cursor after its kind and page size; refused when it was read with another page size. */
  const position = (operation: string, cursor: string, limit: number) => {
    const [, bound, ...rest] = cursor.split(".");
    if (bound !== String(limit)) { refused.push({ operation, cursor, limit }); throw new Error("Refused: invalid_cursor"); }
    return rest.map(Number);
  };
  const forward = (p: { cursor: string | null; limit: number }) => {
    const last = rows.length - 1;
    let after = -1, top = last;
    if (p.cursor?.startsWith("nt1.")) [after] = position("history.page", p.cursor, p.limit);
    else if (p.cursor) [top, after] = position("history.page", p.cursor, p.limit);
    const items = rows.slice(after + 1, top + 1).slice(0, p.limit);
    const consumed = after + items.length, next = consumed < top ? `nh.${p.limit}.${top}.${consumed}` : null;
    return { items, nextCursor: next, highWatermark: String(top + 1), tailCursor: `nt1.${p.limit}.${next ? consumed : top}` };
  };
  const earlier = (p: { cursor: string | null; limit: number }) => {
    const before = p.cursor ? position("history.earlier", p.cursor, p.limit)[0] + Number(p.cursor.startsWith("nt1.")) : rows.length;
    const from = Math.max(0, before - p.limit);
    const repeat = repeatNext && p.cursor !== null;
    if (repeat) repeatNext = false;
    return { items: rows.slice(from, before).filter(row => row.kind !== "server_filtered"), nextCursor: null, highWatermark: String(rows.length), ...(from > 0 ? { prevCursor: repeat ? p.cursor : `np1.${p.limit}.${from}` } : {}), tailCursor: `nt1.${p.limit}.${before - 1}` };
  };
  /** `history.tail`, as the core assembles it (`projections/history.rs`, `tail`): the cursors and positions of `history.earlier`,
   *  but `limit` counts shown rows: rows no reader shows are left out and adjacent text fragments of one reply (same turn
   *  and question context, no decision card between them) are joined into one row that names its last fragment. */
  const tail = (p: { cursor: string | null; limit: number }) => {
    const before = p.cursor ? position("history.tail", p.cursor, p.limit)[0] + Number(p.cursor.startsWith("nt1.")) : rows.length;
    const breaks = cards.map(card => Number(card.conversationSequence)).filter(Number.isFinite);
    const inert = (row: Record<string, unknown>) => row.kind === "system" && typeof row.text === "string" && row.text.startsWith("Display update:") && row.text !== "Display update: Reply closed";
    const joins = (held: Record<string, unknown>, next: Record<string, unknown>) => {
      const last = Number(held.throughSequence ?? held.sequence), after = Number(next.sequence);
      return !breaks.some(b => b >= last && b < after) && held.kind === "assistant" && next.kind === "assistant" && typeof held.text === "string" && typeof next.text === "string"
        && held.replyTurn === next.replyTurn && held.questionContextSequence === next.questionContextSequence;
    };
    const kept: { row: Record<string, unknown> }[] = [];
    let units = 0, consumed = before;
    for (let i = before - 1; i >= 0; i--) {
      const row = rows[i];
      if (row.kind !== "server_filtered" && !inert(row)) {
        const later = kept.at(-1)?.row, continues = later !== undefined && joins(row, later);
        if (!continues && units >= p.limit) break;
        if (!continues) units++;
        kept.push({ row });
      }
      consumed = i;
    }
    const items: Record<string, unknown>[] = [];
    for (const { row } of kept.reverse()) {
      const held = items.at(-1);
      if (held && joins(held, row)) { held.text = `${held.text}${row.text}`; held.throughSequence = row.sequence; continue; }
      if (row.kind === "assistant" && typeof row.text === "string" && !row.text.trim()) continue;
      items.push({ ...row });
    }
    const repeat = repeatNext && p.cursor !== null;
    if (repeat) repeatNext = false;
    return { items, nextCursor: null, highWatermark: String(rows.length), ...(consumed > 0 ? { prevCursor: repeat ? p.cursor : `np1.${p.limit}.${consumed}` } : {}), tailCursor: `nt1.${p.limit}.${before - 1}` };
  };
  const s = scriptedTransport({
    "service.capabilities": () => ({ methods: ["native.query", "native.board"], machine: true }),
    "projects.list": () => [{ projectId: "p", displayName: "Project", canonicalRoot: "/p", activation: {} }],
    "capabilities.get": () => capabilitiesWire(["capabilities.get", "project.snapshot", "tasks.create", "tasks.start", "decisions.list", "decisions.answer", "history.page"], options.decisionRevision ? 12 : 11),
    "native.board": () => envelope({ type: "board", value: { items: [task(), ...(options.secondTask ? [{...task(), taskId:"task-2", executionId:"execution-2"}] : [])], nextCursor: null, highWatermark: String(high) } }),
    "native.query": async raw => {
      const { operation, payload } = raw as { operation: string; payload: { target?: string; cursor: string | null; limit: number } };
      // A service without `history.tail` is one the port has already learned about: its one refusal is not a read.
      if (operation === "history.tail" && options.tail === false) throw new Error("Refused: invalid_request");
      reads.push({ operation, cursor: payload.cursor });
      if (payload.target === "task-2" && options.secondTask) return envelope({type:"history", value:{
        items:[{historyId:"b1", sequence:"1", revision:"1", kind:"user", text:"Chat B message", toolStatus:null, recordedAt:at(0), availability:"available"}],
        nextCursor:null, highWatermark:"1", tailCursor:`nt1.${payload.limit}.0`, ...stamped(revisions.history)
      }});
      if (operation === "history.earlier" || operation === "history.tail") limits.push(payload.limit);
      if (operation === "history.page") {
        forwardLimits.push(payload.limit);
        if (payload.cursor && heldForward) { const reply = heldForward; heldForward = undefined; await reply; }
        return envelope({ type: "history", value: { ...forward(payload), ...stamped(revisions.history) } });
      }
      if (options.backward === false || (operation === "history.tail" && options.tail === false)) throw new Error("Refused: invalid_request");
      if (payload.cursor && resetNext) { resetNext = false; throw new Error("Refused: history_reset"); }
      if (payload.cursor && heldReply) { const reply = heldReply; heldReply = undefined; await reply; }
      if (payload.cursor) await heldEarlier.get(payload.cursor);
      if (payload.cursor && options.earlierDelay) await new Promise(resolve => setTimeout(resolve, options.earlierDelay));
      if (payload.cursor && failNext) { failNext = false; throw new Error("Refused: storage_unavailable"); }
      return envelope({ type: "history", value: { ...(operation === "history.tail" ? tail(payload) : earlier(payload)), ...stamped(revisions.history) } });
    },
    "decisions.list": async () => { if (heldDecisions) await heldDecisions; return { items: cards, nextCursor: null, highWatermark: "1", ...stamped(revisions.decisions) }; },
    "machine.call": raw => {
      const { op, params } = raw as { op: string; params?: unknown };
      if (op === "product.task" && options.resultText) return { ok: true, result: options.resultText(params) };
      if (op === "overview") return { ok: true, result: { name: "This machine" } };
      if (op === "project.config.read") return { ok: true, result: { value: {}, tokens: {} } };
      if (op === "config.read") return { ok: true, result: { config: emptyConfig(), connections: [], tokens: {} } };
      return { ok: true, result: op === "repo.snapshot" ? null : op === "workers" ? [] : { tasks: {}, sprints: [] } };
    },
  });
  /** A row was written: the task's version moves, as the service's stream says. */
  const changed = () => {
    const base = version, from = high + 1;
    version++; high++;
    const delta: NativeTaskDelta = { projectId: "p", batch: { generation: "g", streamKey: { scope: "project", project_id: "p" }, fromSequence: String(from), throughSequence: String(high),
      changes: [{ kind: "task", id: "task-1", baseVersion: String(base), newVersion: String(version), operation: { type: "upsert", data: { kind: "task_projection", data: task() } } }] } };
    s.send({ type: "native_delta", ...delta });
  };
  const holdNext = () => {
    let release!: () => void;
    heldReply = new Promise<void>(resolve => { release = resolve; });
    return release;
  };
  const holdForward = () => {
    let release!: () => void;
    heldForward = new Promise<void>(resolve => { release = resolve; });
    return release;
  };
  const holdDecisions = () => {
    let release!: () => void;
    heldDecisions = new Promise<void>(resolve => { release = resolve; });
    return () => { heldDecisions = undefined; release(); };
  };
  const holdEarlier = (cursor: string) => {
    let release!: () => void;
    heldEarlier.set(cursor, new Promise<void>(resolve => { release = resolve; }));
    return release;
  };
  return { s, rows, add, at, changed, reads, limits, forwardLimits, refused, holdNext, holdForward, holdEarlier, holdDecisions, revisions, cards, fail: () => { failNext = true; }, reset: () => { resetNext = true; },
    /** The next earlier read with a cursor names that same cursor as the one before it. */
    repeat: () => { repeatNext = true; } };
}
const step = (call: string, status: string) => STEP_PREFIX + JSON.stringify({ title: "Read a.ts", callId: call, kind: "read", path: `a${call}.ts`, status });
/** `n` rows of a long task: an owner message every 50 rows, between them the coordinator's message and a tool call in turn. */
function long(svc: ReturnType<typeof service>, n: number) {
  for (let i = 0; i < n; i++) {
    if (i % 50 === 0) svc.add("user", `Message ${i}`);
    else if (i % 2 === 1) svc.add("assistant", `Reply ${i}.`);
    else svc.add("tool", step(`c${i}`, "completed"), "completed");
  }
}

let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.unstubAllGlobals(); vi.restoreAllMocks(); });
/** These cases are about wire page boundaries: a screen of 100 entries makes the first window one whole wire page of
 *  100 rows, as each case lays out its rows. Without it, the first window is the window's own height (`firstWindowEntries`). */
const PAGE_SCREEN = () => 100;
function open(s: ReturnType<typeof service>["s"], firstWindow?: () => number, explicitViews = false) {
  const port = createRealPort({ transport: s.transport, actorId: "owner", registry: true, firstWindow });
  if (explicitViews) port.declareConversationViews();
  const store = createRoot(d => { dispose = d; return createWorkspaceStore(port); });
  const session = () => store.state().sessions.find(x => x.taskId === "task-1");
  const timeline = () => session()?.timeline ?? [];
  const texts = () => timeline().flatMap((e: TimelineEntry) => e.kind === "cortex" || e.kind === "said" ? [e.text] : []);
  return { store, session, timeline, texts };
}

it("opens a 22,000-row conversation on its latest part in a bounded number of reads, and reads only new rows after it", async () => {
  const svc = service();
  long(svc, 22_000);
  const { session, texts } = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(texts().at(-1)).toBe("Reply 21999."), { timeout: 4000 });
  // At most four pages, every one of them from the end backwards: never the 220 pages of a read from the beginning.
  expect(svc.reads.length).toBeLessThanOrEqual(4);
  expect(svc.reads.every(r => r.operation === "history.tail")).toBe(true);
  expect(session()!.historyEarlier).toEqual({ state: "available", since: Date.parse(svc.at(22_000 - svc.reads.length * 100)) });
  // A new row arrives through the forward cursor and is appended, nothing read again.
  const before = svc.reads.length;
  svc.add("tool", step("late", "completed"), "completed"); svc.add("assistant", "Latest words."); svc.changed();
  await vi.waitFor(() => expect(texts().at(-1)).toBe("Latest words."));
  expect(svc.reads.slice(before).every(r => r.operation === "history.page" && r.cursor?.startsWith("nt1."))).toBe(true);
  expect(session()!.historyEarlier?.state).toBe("available");
});

it("keeps a newly opened scoped question when an older chat window is published again", async () => {
  const opening = {executionId:"execution", scope:"retained-assignment", optionsOnly:true, prompt:"Как продолжить после блокировки обязательного переноса?", conversationSequence:"1"};
  const previous = wireDecision({...opening, decisionId:"previous", conversationTieBreaker:"01", status:"answered", answerText:"Предыдущий ответ", allowedOperations:[]});
  const current = wireDecision({...opening, decisionId:"current", conversationTieBreaker:"02", options:[
    {optionId:"keep", label:"Сохранить дерево и продолжить"}, {optionId:"retry", label:"Повторить перенос после исправления"},
  ]});
  const svc = service({decisionRevision:"a".repeat(64), decisions:[previous]});
  let high = "3";
  svc.s.answers["service.capabilities"] = () => ({methods:["native.query","native.board","native.board.snapshot"], machine:true, nativeTaskDeltas:true});
  svc.s.answers["native.board.snapshot"] = async () => ({projection:await svc.s.answers["native.board"]!({}), boardProduct:{tasks:{},sprints:[]}});
  svc.s.answers["decisions.list"] = () => ({items:[...svc.cards], nextCursor:null, highWatermark:high, decisionRevision:svc.revisions.decisions});
  for (let i = 0; i < 150; i++) {
    svc.add("assistant", `Reply ${i}.`); svc.add("user", `Message ${i}`);
  }
  const port = createRealPort({transport:svc.s.transport, actorId:"owner", registry:true, firstWindow:() => 12});
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/task-1`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={port} />, root);
  await vi.waitFor(() => expect(root.textContent).toContain("Message 149"));
  const frozen = svc.holdNext();
  try {
    high = "4";
    svc.cards.push(current);
    svc.revisions.decisions = "b".repeat(64);
    const task = wireTask({version:"2", description:"Index the repository", executionId:"execution", phase:"execution", executionState:"running", runtimeState:"EXECUTING"});
    svc.s.send({type:"native_delta", projectId:"p", taskChanges:[{taskId:"task-1",history:false,card:true,decisions:true,result:false}],
      batch:{generation:"g", streamKey:{scope:"project",project_id:"p"}, fromSequence:high, throughSequence:high,
        changes:[{kind:"task", id:"task-1", baseVersion:"1", newVersion:"2", operation:{type:"upsert",data:{kind:"task_projection",data:task}}}]}});
    await vi.waitFor(() => expect(root.querySelector("#decision-current")?.textContent).toContain(current.options[0].label));
    if (!port.loadEarlierHistory) throw new Error("loadEarlierHistory is unavailable");
    port.loadEarlierHistory("task-1");
    await vi.waitFor(() => expect(svc.reads.at(-1)?.cursor).toMatch(/^np1/));
    expect(root.querySelector("#decision-current")?.textContent).toContain(current.options[1].label);
    expect(root.querySelector("#decision-issue")).toBeNull();
    expect(root.querySelector("#decision-previous [role=radio]")).toBeNull();
  } finally { frozen(); }
});

it("opens a dense conversation on about one screen of its newest entries, then reads the rest in order as it is scrolled up", async () => {
  const svc = service({ tail: false });
  // Every row is an owner message of its own: a page of rows is as many entries.
  const all = Array.from({ length: 300 }, (_, i) => `Owner message ${i}`);
  for (const text of all) svc.add("user", text);
  const { store, session, timeline, texts } = open(svc.s);
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"), { timeout: 4000 });
  const screen = firstWindowEntries();
  // One read, asking for one screen of rows: never a whole wire page of a hundred.
  expect(svc.limits).toEqual([screen]);
  expect(screen).toBeLessThan(100);
  expect(texts()).toEqual(all.slice(-screen));
  // The service double holds the core's binding: the held cursor read with another page size is refused.
  const held = svc.reads.length;
  const cursor = `np1.${screen}.${all.length - screen}`;
  await expect(svc.s.transport.request("native.query", { projectId: "p", operation: "history.earlier", payload: { target: "task-1", cursor, limit: 100 } })).rejects.toThrow("invalid_cursor");
  expect(svc.refused).toEqual([{ operation: "history.earlier", cursor, limit: 100 }]);
  svc.refused.length = 0; svc.reads.length = held; svc.limits.length = 1;
  for (let i = 0; i < Math.ceil(all.length / screen) + 2 && session()?.historyEarlier; i++) {
    const n = timeline().length;
    store.loadEarlierHistory("task-1");
    await vi.waitFor(() => expect(timeline().length > n || !session()?.historyEarlier).toBe(true));
    expect(session()?.historyEarlier?.state).not.toBe("failed");
  }
  // Read to the beginning: every entry once, in order, nothing lost between the parts.
  expect(session()!.historyEarlier).toBeUndefined();
  expect(texts()).toEqual(all);
  const ids = timeline().map(e => e.id);
  expect(new Set(ids).size).toBe(ids.length);
  // Every page of the chain asked for the first window's page size, and none was refused or read afresh.
  expect(svc.limits.every(limit => limit === screen)).toBe(true);
  expect(svc.limits.length).toBe(Math.ceil(all.length / screen));
  expect(svc.refused).toEqual([]);
  expect(svc.reads.filter(r => r.operation === "history.earlier" && r.cursor === null)).toHaveLength(1);
});

it("reads each previous result on its original page, without adding it to the latest history window", async () => {
  const svc = service();
  const publication = (event: string, version: string, text: string | null) => {
    svc.add("system", text ?? "");
    Object.assign(svc.rows.at(-1)!, { resultSnapshot: { sourceEventId: event, version }, text,
      ...(text === null ? { availability: "unavailable", reason: "content_exceeds_page_limit" } : {}) });
  };
  publication("103", "1", null);
  for (let i = 0; i < 150; i++) svc.add("user", `Owner message ${i}`);
  publication("507", "2", "Newest result.");
  const { store, session, timeline } = open(svc.s, PAGE_SCREEN);
  const resultRows = () => timeline().filter(row => row.kind === "result");
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"));
  expect(resultRows()).toMatchObject([{ sourceEventId: "507", version: "2", text: "Newest result." }]);
  store.loadEarlierHistory("task-1");
  await vi.waitFor(() => expect(resultRows()).toHaveLength(2));
  expect(resultRows()).toMatchObject([
    { sourceEventId: "103", version: "1", text: null, paged: true },
    { sourceEventId: "507", version: "2", text: "Newest result." },
  ]);
  expect(timeline()[0]).toBe(resultRows()[0]);
  expect(timeline().at(-1)).toBe(resultRows()[1]);
  expect(svc.reads.every(read => read.operation === "history.tail")).toBe(true);
});

it("binds a historical result read to the exact project, task, execution and returned publication", async () => {
  const resultText = vi.fn((params: unknown): unknown => ({ ...(params as object), availability: "available", totalCharacters: 11, nextCursor: null, text: "Saved text." }));
  const svc = service({ resultText });
  svc.add("user", "Comment after the first result.");
  const { store, timeline } = open(svc.s);
  await vi.waitFor(() => expect(timeline()).toHaveLength(1));
  const scope = { projectId: "p", taskId: "task-1", executionId: "execution", sourceEventId: "103" };
  await expect(store.readHistoricalResult(scope, "0")).resolves.toEqual({ cursor: "0", totalCharacters: 11, nextCursor: null, text: "Saved text." });
  expect(resultText.mock.calls[0][0]).toEqual({ action: "result_text", taskId: "task-1", executionId: "execution", sourceEventId: "103", cursor: "0" });
  await expect(store.readHistoricalResult({ ...scope, projectId: "other-project" }, "0")).rejects.toThrow("no longer available");
  await expect(store.readHistoricalResult({ ...scope, executionId: "other-execution" }, "0")).rejects.toThrow("no longer available");
  expect(resultText).toHaveBeenCalledTimes(1);
  resultText.mockReturnValueOnce({ taskId: "task-1", executionId: "execution", sourceEventId: "forged", availability: "available", cursor: "0", totalCharacters: 11, nextCursor: null, text: "Wrong text." });
  await expect(store.readHistoricalResult(scope, "0")).rejects.toThrow("could not be confirmed");
});

it("opens a tool-heavy conversation whose first window takes several pages, all of one page size, and reads it to its beginning", async () => {
  const svc = service({ tail: false });
  // Nine tool steps fold into one entry before each reply: a page of one screen's rows makes far fewer entries than a screen.
  for (let i = 0; i < 400; i++) {
    if (i % 10 === 9) svc.add("assistant", `Reply ${i}.`);
    else svc.add("tool", step(`c${i}`, "completed"), "completed");
  }
  const { store, session, timeline, texts } = open(svc.s);
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"), { timeout: 4000 });
  const screen = firstWindowEntries();
  expect(texts().at(-1)).toBe("Reply 399.");
  // The first window needed more than one page, each of them one screen's rows, within the 150-row budget.
  expect(svc.limits.length).toBeGreaterThanOrEqual(2);
  expect(svc.limits.every(limit => limit === screen)).toBe(true);
  expect(svc.limits.length * screen).toBeLessThan(150 + screen);
  expect(svc.refused).toEqual([]);
  for (let i = 0; i < Math.ceil(400 / screen) + 2 && session()?.historyEarlier; i++) {
    const n = timeline().length;
    store.loadEarlierHistory("task-1");
    await vi.waitFor(() => expect(timeline().length > n || !session()?.historyEarlier).toBe(true));
    expect(session()?.historyEarlier?.state).not.toBe("failed");
  }
  expect(session()!.historyEarlier).toBeUndefined();
  expect(svc.limits.every(limit => limit === screen)).toBe(true);
  expect(svc.refused).toEqual([]);
  // Read to the beginning, it reads exactly as a whole read from the beginning does: no gap, nothing twice.
  const whole = service({ backward: false });
  for (let i = 0; i < 400; i++) {
    if (i % 10 === 9) whole.add("assistant", `Reply ${i}.`);
    else whole.add("tool", step(`c${i}`, "completed"), "completed");
  }
  const shown = timeline().map(e => e.kind), said = texts();
  const reference = open(whole.s);
  await vi.waitFor(() => expect(reference.texts().at(-1)).toBe("Reply 399."), { timeout: 4000 });
  expect(said).toEqual(reference.texts());
  expect(shown).toEqual(reference.timeline().map(e => e.kind));
});

it("continues the first window forward with its own page size, page after page, and never rereads it", async () => {
  const svc = service({ tail: false });
  for (let i = 0; i < 300; i++) svc.add("user", `Owner message ${i}`);
  const { session, texts } = open(svc.s);
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"), { timeout: 4000 });
  const screen = firstWindowEntries();
  expect(svc.limits).toEqual([screen]);
  // More new rows than one page: the forward read continues through the service's next cursors, all bound to that size.
  const added = screen * 2 + 3;
  for (let i = 0; i < added; i++) svc.add("user", `New message ${i}`);
  svc.changed();
  await vi.waitFor(() => expect(texts().at(-1)).toBe(`New message ${added - 1}`), { timeout: 4000 });
  const forwards = svc.reads.filter(r => r.operation === "history.page");
  expect(forwards.length).toBe(Math.ceil(added / screen));
  expect(forwards[0]!.cursor).toBe(`nt1.${screen}.299`);
  expect(forwards.slice(1).every(r => r.cursor?.startsWith(`nh.${screen}.`))).toBe(true);
  expect(svc.forwardLimits.every(limit => limit === screen)).toBe(true);
  expect(svc.refused).toEqual([]);
  // Only the new rows were read: the first window was never read again, and nothing shows twice.
  expect(svc.reads.filter(r => r.operation === "history.earlier")).toHaveLength(1);
  expect(texts()).toEqual([...Array.from({ length: screen }, (_, i) => `Owner message ${300 - screen + i}`), ...Array.from({ length: added }, (_, i) => `New message ${i}`)]);
  // A later change continues from the newest forward cursor, again with the same page size.
  svc.add("user", "Last message"); svc.changed();
  await vi.waitFor(() => expect(texts().at(-1)).toBe("Last message"));
  expect(svc.reads.at(-1)!.cursor).toBe(`nt1.${screen}.${300 + added - 1}`);
  expect(svc.forwardLimits.every(limit => limit === screen)).toBe(true);
  expect(svc.refused).toEqual([]);
});

it("reads a 20,050-entry conversation to the end through forward history pages", async () => {
  const svc = service({ tail: false,  backward: false });
  // Each row is a separate owner message so the normal transcript folding does not hide lost rows.
  const expected = Array.from({ length: 20_050 }, (_, i) => `Message ${i + 1}`);
  for (const text of expected) svc.add("user", text);

  const { session, timeline } = open(svc.s);
  const entries = () => timeline().filter(e => e.id.startsWith("history:"));
  // The port publishes the collected forward read as a unit. Wait for publication, not for the expected count.
  await vi.waitFor(() => expect(entries().length).toBeGreaterThan(0), { timeout: 4000 });

  expect(entries()).toHaveLength(expected.length);
  expect(entries().at(-1)).toMatchObject({ kind: "said", text: "Message 20050" });
  expect(entries().map(e => e.kind === "said" ? e.text : null)).toEqual(expected);
  expect(session()!.historyEarlier).toBeUndefined();
  expect(svc.reads[0]).toEqual({ operation: "history.earlier", cursor: null });
  expect(svc.reads[1]).toEqual({ operation: "history.page", cursor: null });

  expect(svc.reads.slice(2).length).toBeGreaterThan(0);
  expect(svc.reads.slice(2).every(r => r.operation === "history.page" && r.cursor !== null)).toBe(true);
});

it("puts each earlier part before the rows held, keeps every entry already shown, and stops at the beginning", async () => {
  const svc = service();
  long(svc, 700);
  const { store, session, timeline, texts } = open(svc.s);
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"), { timeout: 4000 });
  const shown = timeline().map(e => e.id);
  store.loadEarlierHistory("task-1");
  await vi.waitFor(() => expect(timeline().length).toBeGreaterThan(shown.length));
  // What was shown stays, in order and under the same identities, after what was read before it.
  const now = timeline().map(e => e.id);
  expect(now.slice(now.length - shown.length)).toEqual(shown);
  // New rows still append while earlier ones are read.
  svc.add("tool", step("late", "completed"), "completed"); svc.add("assistant", "Streaming on."); svc.changed();
  await vi.waitFor(() => expect(texts().at(-1)).toBe("Streaming on."));
  // Each press reads at least one page of the first window's size (one screen's rows), so reaching the beginning of 700
  // rows takes as many presses as such pages.
  for (let i = 0; i < Math.ceil(700 / firstWindowEntries()) + 2 && session()?.historyEarlier; i++) {
    const n = timeline().length;
    store.loadEarlierHistory("task-1");
    await vi.waitFor(() => expect(timeline().length > n || !session()?.historyEarlier).toBe(true));
  }
  // The beginning is reached: the conversation is no longer partial, and reads exactly as a whole read of it does.
  expect(session()!.historyEarlier).toBeUndefined();
  const whole = service({ backward: false });
  long(whole, 700); whole.add("tool", step("late", "completed"), "completed"); whole.add("assistant", "Streaming on.");
  const reference = open(whole.s);
  await vi.waitFor(() => expect(reference.texts().at(-1)).toBe("Streaming on."), { timeout: 4000 });
  expect(texts()).toEqual(reference.texts());
});

it("keeps the last matched native window through a crossed update and preserves card positions on prepend", async () => {
  const question = wireDecision({ decisionId: "q", executionId: "execution", prompt: "Older question",
    conversationSequence: "3", conversationTieBreaker: "01" });
  const permission = wireDecision({ decisionId: "perm", executionId: "execution", kind: "permission", status: "answered",
    allowedOperations: [], conversationSequence: "120", conversationTieBreaker: "02", createdAt: "2021-01-01T00:00:00Z" });
  const svc = service({ decisions: [permission, question], decisionRevision: "a".repeat(64) });
  for (let n = 1; n <= 150; n++) {
    if (n === 100) svc.add("assistant", "Retained reply.");
    else svc.add("user", `Message ${n}`);
  }
  const { store, session, timeline } = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"));
  const ids = () => timeline().map(e => e.id);
  const held = ids();
  expect(held[0]).toBe("decision:q");
  expect(held.indexOf("decision:perm")).toBe(held.indexOf("history:h119:1") + 1);

  // The native decision answer is already readable, but the corresponding history response is still from before it.
  svc.cards[1] = { ...question, status: "answered", allowedOperations: [], answerText: "Yes" };
  svc.revisions.decisions = "b".repeat(64);
  const release = svc.holdForward();
  svc.add("user", "New transcript row");
  svc.changed();
  await vi.waitFor(() => expect(svc.reads.some(r => r.operation === "history.page")).toBe(true));
  expect(ids()).toEqual(held);
  expect(session()?.decisions.find(d => d.id === "q")?.answer).toBeNull();
  // Once the tail attests to the new decision revision, both changes can be published with the old IDs in place.
  svc.revisions.history = svc.revisions.decisions;
  release();
  await vi.waitFor(() => expect(session()?.decisions.find(d => d.id === "q")?.answer?.text).toBe("Yes"));
  expect(ids()).toEqual([...held, "history:h150:1"]);

  store.loadEarlierHistory("task-1");
  await vi.waitFor(() => expect(session()?.historyEarlier).toBeUndefined());
  const final = ids();
  expect(final.indexOf("decision:q")).toBe(final.indexOf("history:h2:1") + 1);
  expect(final.filter(id => held.includes(id))).toEqual(held);
  expect(new Set(final).size).toBe(final.length);
});

it("never shows a message whose beginning lies in the part not read, nor a settled question or answer from it", async () => {
  // 250 rows: the newest two pages (rows 50 to 249) begin in the middle of a streamed message (rows 45 to 99). The owner
  // answered "main" at row 10, before them, and later wrote "main" again as a message of their own (row 180).
  const time = (n: number) => new Date(Date.UTC(2026, 10, 17, 10) + n * 1000).toISOString();
  const answered = wireDecision({ decisionId: "old", executionId: "execution", prompt: "Which branch?", status: "answered", answerText: "main",
    createdAt: time(5), answeredAt: time(10), allowedOperations: [] } as Partial<WireDecision>);
  const svc = service({ decisions: [answered], tail: false });
  for (let i = 0; i < 10; i++) svc.add("assistant", `early-${i} `);
  svc.add("user", "main");
  for (let i = 11; i < 45; i++) svc.add("tool", step(`s${i}`, "completed"), "completed");
  for (let i = 45; i < 100; i++) svc.add("assistant", `cut-${i} `);
  for (let i = 100; i < 120; i++) svc.add("tool", step(`t${i}`, "completed"), "completed");
  for (let i = 120; i < 180; i++) svc.add("assistant", `whole-${i} `);
  svc.add("user", "main");
  for (let i = 181; i < 250; i++) svc.add("tool", step(`u${i}`, "completed"), "completed");
  const { store, session, timeline } = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"), { timeout: 4000 });
  expect(session()!.historyEarlier!.since).toBe(Date.parse(time(50)));
  // The message cut at its start is left out; the turn of steps after it and the next message are whole.
  expect(timeline().map(e => e.kind)).toEqual(["fold", "cortex", "said", "fold"]);
  expect(timeline()[1]).toMatchObject({ at: Date.parse(time(120)) });
  expect((timeline()[1] as { text: string }).text.startsWith("whole-120")).toBe(true);
  // The answer given before the part read does not hide the later message of the same words; its settled question is not
  // put at the top of these rows.
  expect((timeline()[2] as { text: string }).text).toBe("main");
  expect(timeline().some(e => e.kind === "decision")).toBe(false);
  // Read to the beginning, the message reads whole, the answer reads with its question and the question is in its place.
  for (let i = 0; i < 3 && session()?.historyEarlier; i++) {
    const n = timeline().length;
    store.loadEarlierHistory("task-1");
    await vi.waitFor(() => expect(timeline().length > n || !session()?.historyEarlier).toBe(true));
  }
  expect(session()!.historyEarlier).toBeUndefined();
  expect(timeline().map(e => e.kind)).toEqual(["cortex", "decision", "fold", "cortex", "fold", "cortex", "said", "fold"]);
  expect((timeline()[3] as { text: string }).text.startsWith("cut-45")).toBe(true);
  expect(timeline()[3]).toMatchObject({ at: Date.parse(time(45)) });
});

it("leaves out a fold whose first steps lie in the part not read, and only when the part before it is not read", () => {
  const row = (n: number, kind: string, text: string, toolStatus: string | null = null) => ({ historyId: `r${n}`, revision: "1", kind, text, toolStatus, recordedAt: new Date(Date.UTC(2026, 10, 17) + n * 1000).toISOString() });
  const rows = [row(0, "tool", step("a", "completed"), "completed"), row(1, "tool", step("b", "completed"), "completed"), row(2, "assistant", "After."), row(3, "user", "Thanks")];
  expect(conversationOf(rows, { description: "", answers: [] }).map(d => d.entry.kind)).toEqual(["fold", "cortex", "said"]);
  expect(conversationOf(rows, { description: "", answers: [], partial: true }).map(d => d.entry.kind)).toEqual(["cortex", "said"]);
  // A part that begins with the owner's message has nothing cut at its start.
  expect(conversationOf(rows.slice(3), { description: "", answers: [], partial: true }).map(d => d.entry.kind)).toEqual(["said"]);
});

it("reads a short conversation in one read and shows it exactly as a read from the beginning does", async () => {
  const fill = (svc: ReturnType<typeof service>) => {
    svc.add("user", "Index the repository");
    svc.add("assistant", "Looking"); svc.add("assistant", " around.");
    svc.add("tool", step("a", "pending"), "pending"); svc.add("tool", step("a", "completed"), "completed");
    svc.add("assistant", "Done.");
  };
  const back = service(), whole = service({ backward: false });
  fill(back); fill(whole);
  const a = open(back.s);
  await vi.waitFor(() => expect(a.texts()).toEqual(["Looking around.", "Done."]), { timeout: 4000 });
  const shown = a.timeline();
  expect(a.session()!.historyEarlier).toBeUndefined();
  dispose?.();
  const b = open(whole.s);
  await vi.waitFor(() => expect(b.texts()).toEqual(["Looking around.", "Done."]), { timeout: 4000 });
  expect(back.reads).toEqual([{ operation: "history.tail", cursor: null }]);
  expect(b.timeline()).toEqual(shown);
  expect(b.session()!.historyEarlier).toBeUndefined();
  // The service without backward reads was asked once and then read forward from the beginning, as before.
  expect(whole.reads.map(r => r.operation)).toEqual(["history.tail", "history.earlier", "history.page"]);
  // The first request asks for the assembled tail and is refused, the second for the raw tail; a service with neither is read forward.
});

it("shows the owner tail and the whole fragmented reply behind worker activity from one request", async () => {
  const svc = service({ decisionRevision: "a".repeat(64) });
  for (let i = 0; i < 3000; i++) svc.add("user", `Old message ${i}`);
  svc.add("user", "Turn before workers");
  for (let i = 0; i < 350; i++) svc.add("assistant", `Reply fragment ${i}. `);
  for (let i = 0; i < 950; i++) svc.add("server_filtered", "Worker fragment");
  svc.add("user", "Most recent owner message");
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/task-1`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={createRealPort({
    transport: svc.s.transport, actorId: "owner", registry: true, firstWindow: () => 12,
  })} />, root);
  await vi.waitFor(() => expect(root.querySelector(".timeline .ai")?.textContent).toContain("Reply fragment 349."));
  expect(root.querySelector(".timeline .ai")?.textContent).toContain("Reply fragment 0.");
  expect(root.querySelector(".timeline")?.textContent).toContain("Most recent owner message");
  expect(root.querySelector(".timeline")?.textContent).not.toContain("Old message 0");
  // The service assembled the tail: one read, one page, and no raw fragment ever reached the window.
  expect(svc.reads).toEqual([{ operation: "history.tail", cursor: null }]);
  expect(svc.limits).toEqual([100]);

  const before = svc.reads.length;
  svc.add("assistant", "New reply after the cursor.");
  svc.changed();
  await vi.waitFor(() => expect(root.querySelector(".timeline")?.textContent).toContain("New reply after the cursor."));
  expect(svc.reads.slice(before)).toEqual([{ operation: "history.page", cursor: "nt1.100.4301" }]);
  expect(svc.refused).toEqual([]);
});

it("keeps the confirmed tail visible while the complete reply loads past the deeper cold-read budget", async () => {
  const svc = service({ tail: false });
  for (let i = 0; i < 300; i++) svc.add("user", `Old message ${i}`);
  for (let i = 0; i < 2050; i++) svc.add("assistant", `Reply fragment ${i}. `);
  for (let i = 0; i < 11; i++) svc.add("user", `Recent owner message ${i}`);
  const release = svc.holdNext();
  const releaseOlder = svc.holdEarlier(`np1.100.${svc.rows.length - 2000}`);
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/task-1`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={createRealPort({
    transport: svc.s.transport, actorId: "phone", registry: true, firstWindow: () => 12,
  })} />, root);
  try {
    await vi.waitFor(() => expect(svc.reads).toHaveLength(2));
    expect(root.querySelector(".timeline")?.textContent).toContain("Recent owner message 10");
    expect(root.querySelector(".timeline")?.textContent).not.toContain("Reply fragment 2049.");
  } finally { release(); }

  await vi.waitFor(() => expect(root.querySelector(".timeline")?.textContent).toContain("A reply starts in earlier history."));
  expect(root.querySelector(".timeline")?.textContent).toContain("Recent owner message 10");
  expect(root.querySelector(".timeline")?.textContent).not.toContain("Reply fragment 2049.");
  expect(root.querySelector(".timeline")?.textContent).not.toContain("Old message 0");
  await vi.waitFor(() => expect(svc.limits).toEqual([...Array(13).fill(12), ...Array(21).fill(100)]));
  expect(svc.reads.every(r => r.operation === "history.earlier")).toBe(true);

  releaseOlder();
  await vi.waitFor(() => expect(root.querySelector(".timeline .ai")?.textContent).toContain("Reply fragment 2049."));
  expect(root.querySelector(".timeline .ai")?.textContent).toContain("Reply fragment 0.");
  expect(root.querySelector(".timeline")?.textContent).not.toContain("A reply starts in earlier history.");
});

it("includes a reply across the cold-window boundary before revealing a phone-sized conversation", async () => {
  const svc = service({ tail: false });
  for (let i = 0; i < 300; i++) svc.add("user", `Old message ${i}`);
  for (let i = 0; i < 22; i++) svc.add("assistant", `Reply fragment ${i}. `);
  for (let i = 0; i < 13; i++) svc.add("user", `Recent owner message ${i}`);
  svc.add("system", "Display update: progress"); // Latest raw page alone does not fill the viewport.
  const { texts } = open(svc.s, () => 12);
  await vi.waitFor(() => expect(texts().at(-1)).toBe("Recent owner message 12"));
  expect(svc.limits).toEqual([12, 12, 12, 12]);
  expect(texts().find(text => text.startsWith("Reply fragment 0."))).toContain("Reply fragment 21.");
  expect(texts()).not.toContain("Old message 0");
});

it("stops a sparse-history search when its tab closes and resumes the retained cursor on reopen", async () => {
  const svc = service({ tail: false,  decisionRevision: "a".repeat(64) });
  svc.add("user", "Before the reply");
  svc.add("assistant", "Retained reply beyond worker activity");
  for (let i = 0; i < 2150; i++) svc.add("server_filtered", "Worker fragment");
  svc.add("user", "Owner tail");
  const at = `np1.100.${svc.rows.length - 2000}`, release = svc.holdEarlier(at);
  const { store, texts } = open(svc.s, PAGE_SCREEN, true);
  const close = store.interest("p", "facts", "task-1", true);
  try {
    await vi.waitFor(() => expect(svc.reads.at(-1)?.cursor).toBe(at));
    expect(texts()).toEqual(["Owner tail"]);
    close();
    const calls = svc.reads.length;
    release();
    await flush();
    expect(svc.reads).toHaveLength(calls);
    expect(texts()).toEqual(["Owner tail"]);
    const reopen = store.interest("p", "facts", "task-1", true);
    try {
      await vi.waitFor(() => expect(texts()).toEqual(["Before the reply", "Retained reply beyond worker activity", "Owner tail"]));
      expect(svc.reads[calls]).toEqual({ operation: "history.earlier", cursor: at });
      expect(svc.reads.slice(calls)).toHaveLength(2);
    } finally { reopen(); }
  } finally { release(); close(); }
});

it.each([12, 24])("reveals a dense owner tail on a %i-row screen while reading the earlier reply", async screen => {
  const svc = service({ tail: false,  decisionRevision: "a".repeat(64) });
  for (let i = 0; i < 300; i++) svc.add("user", `Old message ${i}`);
  svc.add("assistant", "Retained coordinator reply.");
  for (let i = 0; i < screen; i++) svc.add("user", `Latest owner message ${i}`);
  const release = svc.holdNext();
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/task-1`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={createRealPort({
    transport: svc.s.transport, actorId: "owner", registry: true, firstWindow: () => screen,
  })} />, root);
  try {
    await vi.waitFor(() => expect(svc.reads).toHaveLength(2));
    expect(root.querySelector(".timeline")?.textContent).toContain(`Latest owner message ${screen - 1}`);
    expect(root.querySelector(".timeline")?.textContent).not.toContain("Retained coordinator reply.");
  } finally { release(); }
  await vi.waitFor(() => expect(root.querySelector(".timeline .ai")?.textContent).toBe("Retained coordinator reply."));
  expect(root.querySelector(".timeline")?.textContent).toContain(`Latest owner message ${screen - 1}`);
  expect(svc.limits).toEqual([screen, screen]);
});

it("renders a dense owner tail while looking farther back for the actual coordinator reply", async () => {
  const svc = service({ tail: false,  decisionRevision: "a".repeat(64) });
  for (let i = 0; i < 3000; i++) svc.add("user", `Old message ${i}`);
  svc.add("assistant", "Retained coordinator reply.");
  for (let i = 0; i < 200; i++) svc.add("user", `Owner message ${i}`);
  const cursor = `np1.12.${svc.rows.length - 156}`, release = svc.holdEarlier(cursor);
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/task-1`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={createRealPort({
    transport: svc.s.transport, actorId: "owner", registry: true, firstWindow: () => 12,
  })} />, root);
  try {
    await vi.waitFor(() => expect(svc.reads.at(-1)?.cursor).toBe(cursor));
    const feed = root.querySelector(".timeline")!;
    expect(feed.getAttribute("aria-busy")).not.toBe("true");
    expect(feed.textContent).toContain("Owner message 199");
    expect(feed.querySelector(".conversation-reply")).toBeNull();
  } finally { release(); }
  await vi.waitFor(() => expect(svc.limits).toEqual(Array(17).fill(12)));
  document.dispatchEvent(new KeyboardEvent("keydown", {key:"f", ctrlKey:true, bubbles:true, cancelable:true}));
  const search = root.querySelector<HTMLInputElement>("[aria-label='Find in loaded conversation']")!;
  search.value = "Retained coordinator reply.";
  search.dispatchEvent(new Event("input", {bubbles:true}));
  await vi.waitFor(() => expect(root.querySelector(".ws-conversation-find [aria-live]")?.textContent).toBe("1 of 1"));
  expect(svc.reads.every(r => r.operation === "history.earlier")).toBe(true);
});

it("bounds the background lookup in a long one-sided conversation and keeps its first window", async () => {
  const svc = service({ decisionRevision: "a".repeat(64) });
  for (let i = 0; i < 5_000; i++) svc.add("user", `Owner message ${i}`);
  const { session, texts } = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => {
    expect(svc.limits).toEqual(Array(22).fill(100));
    expect(session()?.historyEarlier?.state).toBe("available");
  });
  expect(texts()).toHaveLength(200);
  expect(texts()[0]).toBe("Owner message 4800");
  expect(texts().at(-1)).toBe("Owner message 4999");
  await flush();
  expect(svc.reads).toHaveLength(22);
});

it("opens another conversation in the same project while a parked conversation waits for a page", async () => {
  const svc = service();
  svc.add("user", "First owner");
  svc.add("assistant", "Second task reply.");
  const board = svc.s.answers["native.board"]!;
  svc.s.answers["native.board"] = params => {
    const reply = board(params) as { data: { value: { items: ReturnType<typeof wireTask>[] } } };
    reply.data.value.items.push({ ...reply.data.value.items[0]!, taskId: "second-task", executionId: "second-execution" });
    return reply;
  };
  const read = svc.s.answers["native.query"]!;
  let release!: () => void;
  const held = new Promise<void>(resolve => { release = resolve; });
  svc.s.answers["native.query"] = async raw => {
    if ((raw as { payload: { target: string } }).payload.target === "task-1") await held;
    return read(raw);
  };
  const { store } = open(svc.s, undefined, true);
  const stop = store.interest("p", "facts", "task-1", true);
  try {
    await vi.waitFor(() => expect(svc.s.calls.some(call => call.operation === "native.query")).toBe(true));
    stop();
    const stopSecond = store.interest("p", "facts", "second-task", true);
    try {
      await vi.waitFor(() => expect(store.state().sessions.find(session => session.taskId === "second-task")?.timeline)
        .toContainEqual(expect.objectContaining({ kind: "cortex", text: "Second task reply." })));
    } finally { stopSecond(); }
  } finally { stop(); release(); }
});

it("stops a scheduled reveal when its pane parks and resumes from the remaining rows", async () => {
  let parked = true, remaining = 20;
  const reveal = vi.fn((count: number) => {
    if (!parked) remaining -= count;
  });
  const frame = vi.fn();
  vi.stubGlobal("requestAnimationFrame", frame);
  const draw = createRoot(end => {
    dispose = end;
    return createRevealer({ hidden: () => remaining, room: () => true, reveal });
  });
  draw();
  await flush();
  expect(reveal).toHaveBeenCalledTimes(1);
  expect(frame).not.toHaveBeenCalled();
  expect(remaining).toBe(20);
  parked = false;
  draw();
  await flush();
  expect(remaining).toBe(0);
});

/** Model the flow and scroll bounds in JSDOM (which has no layout). Each row is 50 px unless overridden. */
async function openPage(svc: ReturnType<typeof service>, rowOf = (_row: Element) => 50, firstWindow: (() => number) | undefined = PAGE_SCREEN, wrap?: (port: ReturnType<typeof createRealPort>) => void) {
  // The reserve above the rows (FollowEdge in follow.ts) is as tall as the follow controller sets it; every other row as given.
  const rowHeight = (row: Element) => row.classList.contains("ws-reserve") ? parseFloat((row as HTMLElement).style.height) || 0 : rowOf(row);
  const observers: { callback: ResizeObserverCallback; targets: Set<Element> }[] = [];
  vi.stubGlobal("ResizeObserver", class {
    targets = new Set<Element>();
    constructor(callback: ResizeObserverCallback) { observers.push({ callback, targets: this.targets }); }
    observe(target: Element) { this.targets.add(target); }
    unobserve(target: Element) { this.targets.delete(target); }
    disconnect() { this.targets.clear(); }
  });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/task-1`);
  const root = document.createElement("div"); document.body.append(root);
  const port = createRealPort({ transport: svc.s.transport, actorId: "owner", registry: true, firstWindow });
  wrap?.(port);
  dispose = render(() => <Workspace port={port} />, root);
  await vi.waitFor(() => expect(root.textContent).toContain("Earlier conversation is not shown."), { timeout: 4000 });
  for (let i = 0; i < 12; i++) await flush();
  const box = root.querySelector<HTMLElement>(".task-panel .timeline")!, inner = box.firstElementChild!;
  let top = 0;
  const viewport = 400;
  // Model one layout per DOM change, not one scan of every row for each rectangle
  // that the scroll controller measures. Consume queued mutations for synchronous reads.
  let layout: { height: number; rows: Map<Element, { y: number; h: number }> } | undefined;
  const mutations = new MutationObserver(() => { layout = undefined; });
  mutations.observe(inner, { childList: true, subtree: true, attributes: true, attributeFilter: ["class", "style"] });
  const unmount = dispose;
  dispose = () => { mutations.disconnect(); unmount?.(); };
  const measure = () => {
    if (mutations.takeRecords().length) layout = undefined;
    if (!layout) {
      const rows = new Map<Element, { y: number; h: number }>();
      let height = 0;
      for (const row of inner.children) {
        const h = row.hasAttribute("data-follow-window") ? Number.parseFloat((row as HTMLElement).style.height) || 0 : rowHeight(row);
        rows.set(row, { y: height, h });
        if (row.hasAttribute("data-follow-window")) {
          for (const child of row.children) {
            rows.set(child, { y: height + Number.parseFloat((child as HTMLElement).style.top), h: rowOf(child) });
          }
        }
        height += h;
      }
      layout = { height, rows };
    }
    return layout;
  };
  const height = () => measure().height;
  Object.defineProperties(box, { clientHeight: { get: () => viewport }, scrollHeight: { get: () => Math.max(height(), viewport) }, scrollTop: { get: () => top, set: (v: number) => { top = Math.max(0, Math.min(v, height() - viewport)); } } });
  const rect = Element.prototype.getBoundingClientRect;
  vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
    if (this === box) return { top: 0, bottom: viewport, height: viewport } as DOMRect;
    if (this.parentElement === inner || this.hasAttribute("data-history-row")) {
      const { height, rows } = measure();
      const row = rows.get(this)!;
      const slack = box.classList.contains("ws-history-end") ? Math.max(0, viewport - height) : 0;
      const y = slack + row.y - top;
      return { top: y, bottom: y + row.h, height: row.h } as DOMRect;
    }
    return rect.call(this);
  });
  const resize = () => {
    for (const { callback, targets } of observers) {
      if (targets.size) callback([...targets].map(target => ({ target }) as ResizeObserverEntry), {} as ResizeObserver);
    }
  };
  const mounted = () => inner.querySelectorAll<HTMLElement>("[data-history-row]");
  const historyHeight = () => Number.parseFloat(inner.querySelector<HTMLElement>("[data-follow-window]")?.style.height ?? "0");
  const anchorRow = () => [...mounted()].find(row => row.getBoundingClientRect().bottom > 0) ?? [...inner.children].find(row => !row.hasAttribute("data-follow-skip") && row.getBoundingClientRect().bottom > 0)!;
  const scrollTo = (v: number) => { top = v; box.dispatchEvent(new Event("scroll")); };
  const reachEarlier = () => {
    box.dispatchEvent(new WheelEvent("wheel", { deltaY: -100 }));
    const first = inner.querySelector("[data-follow-window]");
    if (first) scrollTo(Math.max(0, top + first.getBoundingClientRect().top));
  };
  return { root, box, inner, resize, height, mounted, historyHeight, anchorRow, reachEarlier, scrollTo, top: () => top };
}

it("enters visible history on Tab from the scroller without focusing a control above the viewport", async () => {
  const svc = service();
  long(svc, 600);
  const { box, resize, top } = await openPage(svc);
  resize();
  const visible = box.querySelector<HTMLButtonElement>("[data-history-row] button")!;
  for (const button of box.querySelectorAll("button")) {
    const top = button === visible ? 90 : -90;
    Object.defineProperty(button, "getBoundingClientRect", {value: () => ({ top, bottom: top + 30, height:30 })});
  }
  box.focus();
  const at = top(), tab = new KeyboardEvent("keydown", {key:"Tab", bubbles:true, cancelable:true});
  box.dispatchEvent(tab);
  expect(tab.defaultPrevented).toBe(true);
  expect(document.activeElement).toBe(visible);
  expect(top()).toBe(at);

  const next = new KeyboardEvent("keydown", {key:"Tab", bubbles:true, cancelable:true});
  visible.dispatchEvent(next);
  expect(next.defaultPrevented).toBe(false);
});

it("scrolling near the top reads the earlier part with a Loading line, and the row the reader looks at stays where it was", async () => {
  const svc = service();
  long(svc, 3000);
  const { root, box, inner, resize, scrollTo, anchorRow, historyHeight } = await openPage(svc);
  const release = svc.holdNext();
  // The reader scrolls up to near the top.
  box.dispatchEvent(new WheelEvent("wheel", { deltaY: -100 }));
  scrollTo(120);
  const anchor = anchorRow(), y = anchor.getBoundingClientRect().top, height = historyHeight();
  try { await vi.waitFor(() => expect(root.textContent).toContain("Loading earlier…")); }
  finally { release(); }
  await vi.waitFor(() => expect(historyHeight()).toBeGreaterThan(height), { timeout: 4000 });
  resize();
  await flush();
  expect(anchor.isConnected).toBe(true);
  expect(anchor.getBoundingClientRect().top).toBe(y);
  expect(root.textContent).toContain("Earlier conversation is not shown.");
  expect(root.textContent).not.toContain("Loading earlier…");
  // Nothing new was counted as missed by the reader who scrolled up.
  expect(root.textContent).not.toMatch(/\d+ new/);
});

it("Show earlier reads the earlier part; a failed read says so with Retry, and the beginning shows no such line", async () => {
  const svc = service();
  long(svc, 420);
  const { root, inner, resize, historyHeight, reachEarlier } = await openPage(svc);
  const button = (name: string) => [...root.querySelectorAll<HTMLButtonElement>(".ws-earlier button")].find(b => b.textContent === name);
  svc.fail();
  button("Show earlier")!.click();
  await vi.waitFor(() => expect(root.textContent).toContain("Earlier conversation could not be read: "));
  expect(root.querySelector(".ws-earlier [role=alert]")).not.toBeNull();
  const last = [...inner.querySelectorAll(".ai")].at(-1)!, rows = historyHeight();
  button("Retry")!.click();
  await vi.waitFor(() => expect(historyHeight()).toBeGreaterThan(rows), { timeout: 4000 });
  resize();
  expect(last.isConnected).toBe(true);
  for (let i = 0; i < 4 && button("Show earlier"); i++) {
    const n = historyHeight();
    button("Show earlier")!.click();
    await vi.waitFor(() => expect(historyHeight()).not.toBe(n), { timeout: 4000 });
  }
  await vi.waitFor(() => expect(root.querySelector(".ws-earlier")).toBeNull());
  reachEarlier();
  expect(root.textContent).toContain("Message 0");
  expect(root.querySelector(".brief")!.hasAttribute("data-follow-skip")).toBe(false);
});

it("automatically fills a short following feed, anchors its tail, and stops once the marker is out of the edge reach above", async () => {
  const svc = service({ tail: false,  earlierDelay: 20 });
  for (let i = 0; i < 2200; i++) {
    if (i === 2000 || (i < 2000 && i % 80 === 0)) svc.add("user", `Sparse message ${i}`);
    else svc.add("system", "Display update: progress");
  }
  const { root, box, height, inner, resize, top } = await openPage(svc);
  const held = [...inner.querySelectorAll(".mine")].at(-1)!;
  expect(held.textContent).toBe("Sparse message 2000");
  expect(height()).toBeLessThan(box.clientHeight);
  const y = held.getBoundingClientRect().top;
  expect(top()).toBe(0);
  expect(svc.reads.map(r => r.cursor)).toEqual([null, "np1.100.2100"]);

  // No scroll input: the layout callback runs even while the feed is following.
  resize();
  const marker = () => inner.querySelector(".ws-earlier");
  await vi.waitFor(() => expect(marker()?.getBoundingClientRect().bottom).toBeLessThanOrEqual(-edgeReach(box.clientHeight)));
  expect(svc.reads.length).toBeGreaterThan(4);
  expect(held.isConnected).toBe(true);
  expect(held.getBoundingClientRect().top).toBe(y);
  // The row observer applies sizes in the next frame. Measuring a new page
  // can bring the marker back within reach and legitimately start another read.
  const measureFrame = async () => {
    resize();
    await new Promise<void>(resolve => requestAnimationFrame(() => resolve()));
    await flush();
  };
  await vi.waitFor(async () => {
    await measureFrame();
    expect(marker()?.textContent).not.toContain("Loading earlier…");
    expect(marker()?.getBoundingClientRect().bottom).toBeLessThanOrEqual(-edgeReach(box.clientHeight));
  }, { timeout: 4000 });
  const settled = svc.reads.length;
  await measureFrame();
  expect(svc.reads).toHaveLength(settled);
  expect(root.querySelector(".ws-earlier button")?.textContent ?? "Reached the beginning").toMatch(/Show earlier|Reached the beginning/);
  expect(root.textContent).not.toMatch(/\d+ new/);
});

it("prefetches near the history marker even when a tall brief puts scrollTop more than one screen from zero", async () => {
  const svc = service();
  long(svc, 1000);
  const { box, inner, resize, scrollTo, reachEarlier, historyHeight } = await openPage(svc, row => row.classList.contains("brief") ? 900 : 50);
  resize();
  box.dispatchEvent(new WheelEvent("wheel", { deltaY: -100 }));
  scrollTo(850);
  expect(inner.querySelector(".ws-earlier")!.getBoundingClientRect().top).toBe(50);
  // The conversation opened on one page (rows 900 to 999); the page before it comes in on its own.
  const before = historyHeight();
  await vi.waitFor(() => expect(historyHeight()).toBeGreaterThan(before));
  reachEarlier();
  expect(inner.textContent).toContain("Message 800");
});

it.each(["empty wire pages", "filtered updates", "a cut assistant message", "hidden folds"] as const)(
  "one Show earlier press passes %s to publish more conversation",
  async obstacle => {
    const svc = service({ tail: false });
    // Leave another cursor at success: this is not a no-op exit at the beginning.
    svc.add("user", "Very first owner message");
    for (let i = 0; i < 100; i++) svc.add("user", `Much older message ${i}`);
    svc.add("user", "Older owner message");
    for (let i = 0; i < 300; i++) {
      if (obstacle === "empty wire pages") svc.add("server_filtered", "");
      if (obstacle === "filtered updates") svc.add("system", "Display update: progress");
      if (obstacle === "a cut assistant message") svc.add("assistant", "One streamed message. ");
      if (obstacle === "hidden folds") {
        if (i === 1) svc.add("user", "Index the repository"); // completes the leading fold, without a visible owner row
        else svc.add("tool", STEP_PREFIX + JSON.stringify({ title: "mcp__cortex__read_skill", callId: `hidden-${i}`, status: "completed" }), "completed");
      }
    }
    for (let i = 0; i < 100; i++) svc.add("user", `Held message ${i}`);
    const { root, inner, resize, reachEarlier, historyHeight } = await openPage(svc);
    resize(); // The long held feed follows the end, with the marker far above it.
    // One page fills more than a screen, so the conversation opens on it alone.
    expect(svc.reads.map(r => r.cursor)).toEqual([null]);
    const before = historyHeight();
    root.querySelector<HTMLButtonElement>(".ws-earlier button")!.click();

    await vi.waitFor(() => {
      expect(historyHeight()).toBeGreaterThan(before);
      expect(root.querySelector(".ws-earlier button")?.textContent).toBe("Show earlier");
    });
    expect(svc.reads.some(r => r.cursor === "np1.100.102")).toBe(true);
    reachEarlier();
    expect(inner.textContent).toContain("Much older message 1");
    expect(inner.textContent).not.toContain("Very first owner message");
  },
);

it("does not repeat a failed automatic read at once, asks again after a pause while the reader is still near, and keeps Retry for the reader", async () => {
  const svc = service({ tail: false });
  long(svc, 100);
  for (let i = 0; i < 200; i++) svc.add("system", "Display update: progress");
  const { root, inner, resize, reachEarlier } = await openPage(svc);
  const before = svc.reads.length;
  svc.fail();
  resize();
  const button = () => root.querySelector<HTMLButtonElement>(".ws-earlier button");
  await vi.waitFor(() => expect(button()?.textContent).toBe("Retry"));
  // Layout passes alone do not hammer a failing read: it waits for its pause.
  resize(); resize();
  await flush();
  expect(svc.reads).toHaveLength(before + 1);
  // The pause ends with the reader still near the edge: the read is asked for again without a click (it fails only once here).
  await vi.waitFor(() => expect(svc.reads.length).toBeGreaterThan(before + 1), { timeout: 4000 });
  await vi.waitFor(() => expect(root.querySelector(".ws-earlier")).toBeNull(), { timeout: 4000 });
  reachEarlier();
  expect(inner.textContent).toContain("Message 0");
  expect(root.querySelector(".ws-earlier")).toBeNull();
});

it("asks again for an edge in view when the store did not start the read, and goes on through pages of hidden entries until something shows", async () => {
  const svc = service({ tail: false });
  // A short visible tail, then a long stretch of entries no reader shows, then the rest of the conversation.
  long(svc, 40);
  for (let i = 0; i < 600; i++) svc.add("system", "Display update: progress");
  let asks = 0, started = 0;
  const { root } = await openPage(svc, undefined, PAGE_SCREEN, port => {
    const read = port.loadEarlierHistory!.bind(port);
    // The store takes the first two asks for nothing (the pane was not shown yet, or the read was dropped under it).
    port.loadEarlierHistory = (...args) => { if (++asks > 2) { started++; read(...args); } };
  });
  // No scroll and no click: the edge is in view, and the watchdog asks again after its pauses.
  await vi.waitFor(() => expect(started).toBeGreaterThan(0), { timeout: 8000 });
  expect(asks).toBeGreaterThan(2);
  await vi.waitFor(() => expect(root.textContent).not.toContain("Earlier conversation is not shown."), { timeout: 8000 });
}, 20_000);

it("fails rather than publishing a page whose cursor repeats", async () => {
  const svc = service();
  long(svc, 301);
  const { store, session, timeline } = open(svc.s);
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"));
  const held = timeline();
  svc.repeat();
  store.loadEarlierHistory("task-1");
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("failed"));
  expect(timeline()).toEqual(held);
});

it("keeps a concurrently streamed tail without counting it as an earlier addition", async () => {
  const svc = service();
  for (let i = 0; i < 101; i++) svc.add("user", `Older message ${i}`);
  for (let i = 0; i < 100; i++) svc.add("system", "Display update: progress");
  for (let i = 0; i < 100; i++) svc.add("user", `Held message ${i}`);
  const { store, session, texts } = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"));
  const release = svc.holdNext();
  try {
    store.loadEarlierHistory("task-1");
    await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("loading"));
    svc.add("assistant", "Streamed while paging.");
    svc.changed();
    await vi.waitFor(() => expect(texts().at(-1)).toBe("Streamed while paging."));
  } finally { release(); }
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"));
  expect(texts()[0]).toBe("Older message 1");
  expect(texts().at(-1)).toBe("Streamed while paging.");
  expect(svc.reads.some(r => r.cursor === "np1.100.101")).toBe(true);
});

it("keeps recovery from a refused earlier cursor pending while an older forward read finishes", async () => {
  const svc = service();
  for (let i = 0; i < 101; i++) svc.add("user", `Older message ${i}`);
  for (let i = 0; i < 100; i++) svc.add("system", "Display update: progress");
  for (let i = 0; i < 200; i++) svc.add("user", `Held message ${i}`);
  const { store, session } = open(svc.s);
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("available"));
  const release = svc.holdForward();
  svc.changed();
  await vi.waitFor(() => expect(svc.reads.some(r => r.operation === "history.page" && r.cursor !== null)).toBe(true));
  svc.reset();
  store.loadEarlierHistory("task-1");
  await vi.waitFor(() => expect(session()?.historyEarlier?.state).toBe("failed"));
  const fresh = () => svc.reads.filter(r => r.operation === "history.tail" && r.cursor === null).length;
  expect(fresh()).toBe(1);
  release();
  // The forward reply must not restore the dropped position: the latest slice is read afresh, once.
  await vi.waitFor(() => expect(fresh()).toBe(2), { timeout: 4000 });
  const forwards = svc.reads.filter(r => r.operation === "history.page").length;
  await flush();
  expect(svc.reads.filter(r => r.operation === "history.page")).toHaveLength(forwards);
  expect(fresh()).toBe(2);
  // The same refused position waits for Retry rather than looping.
  expect(session()?.historyEarlier?.state).toBe("failed");
});

it("does not prefetch while the history boundary lies entirely below the viewport of a tall brief", async () => {
  const svc = service();
  long(svc, 1000);
  const { box, inner, resize, scrollTo, top } = await openPage(svc, row => row.classList.contains("brief") ? 1600 : 50);
  // A paused reader at the very top of the brief.
  box.dispatchEvent(new WheelEvent("wheel", { deltaY: -100 }));
  scrollTo(0);
  await flush();
  const before = svc.reads.length;
  resize(); resize();
  await flush();
  expect(top()).toBe(0);
  expect(inner.querySelector(".ws-earlier")!.getBoundingClientRect().top).toBeGreaterThanOrEqual(box.clientHeight);
  expect(svc.reads).toHaveLength(before);
  // Reading down: nothing happens until the marker enters the trigger area.
  scrollTo(1000);
  await flush();
  expect(svc.reads).toHaveLength(before);
  scrollTo(1250);
  await vi.waitFor(() => expect(svc.reads.length).toBeGreaterThan(before));
});

it("counts plumbing folds only when the Conversation tool view displays them", async () => {
  localStorage.setItem("cw.ws.allTools", "true");
  const svc = service();
  for (let i = 0; i < 101; i++) svc.add("user", `Older message ${i}`);
  svc.add("user", "Index the repository"); // ends the leading partial segment, but isn't repeated in the feed
  for (let i = 0; i < 99; i++) {
    svc.add("tool", STEP_PREFIX + JSON.stringify({ title: "mcp__cortex__read_skill", callId: `tool-${i}`, status: "completed" }), "completed");
  }
  for (let i = 0; i < 100; i++) svc.add("user", `Held message ${i}`);
  const { root, inner, resize, reachEarlier } = await openPage(svc);
  resize();
  expect(svc.reads.map(r => r.cursor)).toEqual([null]);
  root.querySelector<HTMLButtonElement>(".ws-earlier button")!.click();
  await vi.waitFor(() => {
    expect(svc.reads.map(r => r.cursor)).toEqual([null, "np1.100.201"]);
    expect(root.querySelector(".ws-earlier button")?.textContent).toBe("Show earlier");
  });
  reachEarlier();
  expect(inner.querySelector("button.fold")?.textContent).toContain("Worked ");
  expect(svc.reads.map(r => r.cursor)).toEqual([null, "np1.100.201"]);
  expect(inner.textContent).not.toContain("Older message ");
});

it("scrolling in the middle of a long conversation reads nothing; approaching the top reads exactly once, and the viewed row keeps its place", async () => {
  const svc = service();
  long(svc, 1000);
  const { box, inner, resize, scrollTo, top, anchorRow, historyHeight } = await openPage(svc, row => row.classList.contains("brief") ? 1600 : 50);
  box.dispatchEvent(new WheelEvent("wheel", { deltaY: -100 }));
  const marker = inner.querySelector(".ws-earlier")!;
  const settled = svc.reads.length;
  // The middle of the feed: the boundary is far above the viewport, outside the reach.
  scrollTo(3000);
  expect(marker.getBoundingClientRect().bottom).toBeLessThan(-edgeReach(400));
  for (let y = 3000; y > 2600; y -= 20) scrollTo(y);
  for (let y = 2600; y < 3200; y += 20) scrollTo(y);
  resize(); await flush();
  expect(svc.reads).toHaveLength(settled);
  // Approaching the boundary: one read for the whole approach, however many scroll events it takes.
  const release = svc.holdNext();
  const edge = top() + marker.getBoundingClientRect().bottom + edgeReach(400);
  for (let y = 3200; y > edge + 100; y -= 100) scrollTo(y);
  expect(svc.reads).toHaveLength(settled);
  for (let y = edge - 10; y > edge - 200; y -= 10) scrollTo(y);
  await vi.waitFor(() => expect(svc.reads.length).toBe(settled + 1));
  await flush();
  scrollTo(top() - 5); scrollTo(top() - 5); resize();
  await flush();
  expect(svc.reads).toHaveLength(settled + 1);
  const anchor = anchorRow(), y = anchor.getBoundingClientRect().top, rows = historyHeight();
  release();
  await vi.waitFor(() => expect(historyHeight()).toBeGreaterThan(rows), { timeout: 4000 });
  resize();
  await flush();
  expect(anchor.isConnected).toBe(true);
  expect(anchor.getBoundingClientRect().top).toBe(y);
});

it.each([false, true])("reopens a historical bookmark in a 10,000-row chat with bounded reads (following: %s)", async following => {
  const svc = service({ decisionRevision: "a".repeat(64) });
  for (let i = 0; i < 500; i++) svc.add("user", `Before ${i}`);
  svc.add("assistant", "Before the close");
  const { store, session, texts, timeline } = open(svc.s, PAGE_SCREEN, true);
  const close = store.interest("p", "facts", "task-1", true);
  await vi.waitFor(() => expect(texts().at(-1)).toBe("Before the close"));
  const anchor = timeline().find(row => row.kind === "said" && row.text === "Before 450")!;
  for (let i = 0; i < 9_499; i++) svc.add("user", `After ${i}`);
  svc.changed();
  await vi.waitFor(() => expect(texts().at(-1)).toBe("After 9498"), { timeout: 8000 });
  store.rememberConversation("p", "task-1", "execution", following ? undefined : anchor.id);
  close();
  await vi.waitFor(() => expect(texts().length).toBeLessThanOrEqual(300));
  expect(texts()).toContain(following ? "After 9498" : "Before 450");
  expect(session()?.historyRead?.state).not.toBe("loading");

  const calls = svc.reads.length;
  let reopen = store.interest("p", "facts", "task-1", true);
  try {
    await vi.waitFor(() => expect(texts()).toContain(following ? "After 9498" : "Before 450"), { timeout: 4000 });
    const restoreCalls = svc.reads.slice(calls);
    // The retained page is immediately usable; a bounded cursor-based catch-up may run afterward.
    expect(restoreCalls.length).toBeLessThanOrEqual(1);
    expect(restoreCalls.every(r => r.operation === (following ? "history.page" : "history.earlier"))).toBe(true);
    expect(session()?.historyEarlier?.state).toBe("available");
    const oldest = texts()[0];
    store.loadEarlierHistory("task-1");
    await vi.waitFor(() => expect(texts()[0]).not.toBe(oldest));

    if (!following) {
      expect(texts()).not.toContain("After 9498");
      expect(session()?.historyLater?.state).toBe("available");
      const newest = texts().at(-1);
      const unblock = svc.holdForward();
      const beforeForward = svc.reads.length;
      let forwardCursor: string | null = null;
      store.loadLaterHistory("task-1");
      try {
        await vi.waitFor(() => expect(svc.reads).toHaveLength(beforeForward + 1));
        expect(svc.reads.at(-1)).toMatchObject({operation:"history.page", cursor:expect.stringMatching(/^nt1\.\d+\.\d+$/)});
        forwardCursor = svc.reads[beforeForward].cursor;
        reopen();
        reopen = store.interest("p", "facts", "task-1", true);
        await vi.waitFor(() => expect(session()?.historyLater?.state).toBe("available"));
      } finally { unblock(); }
      await flush();
      expect(texts().at(-1)).toBe(newest);
      const forwardCalls = svc.reads.length;
      store.loadLaterHistory("task-1");
      await vi.waitFor(() => expect(texts().at(-1)).not.toBe(newest));
      expect(svc.reads.slice(forwardCalls)).toEqual([{operation:"history.page", cursor:forwardCursor}]);
      expect(texts()).toContain("Before 450");
      store.loadLaterHistory("task-1", true);
      await vi.waitFor(() => expect(texts().at(-1)).toBe("After 9498"));
      expect(session()?.historyLater).toBeUndefined();
    }
    expect(svc.refused).toEqual([]);
  } finally { reopen(); }
});

it("refreshes a waiting batch with coordinator context before its forms without an answer", async () => {
  const cards = [1, 2, 3].map(n => wireDecision({ kind: "question_batch", decisionId: `q${n}`, questionId: `q${n}`, batchId: "batch", executionId: "execution",
    prompt: `Question ${n}?`, conversationSequence: "1", conversationTieBreaker: `0${n}` }));
  const svc = service({ decisions: cards, decisionRevision: "a".repeat(64) });
  svc.add("user", "Index the repository");
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/task-1`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={createRealPort({ transport: svc.s.transport, actorId: "owner", registry: true, firstWindow: PAGE_SCREEN })} />, root);
  await vi.waitFor(() => expect(root.querySelectorAll(".dc-panel")).toHaveLength(3));
  svc.add("assistant", "Context for the three "); svc.add("assistant", "questions."); svc.changed();
  await vi.waitFor(() => expect(root.textContent).toContain("Context for the three questions."), { timeout: 5000 });
  const context = [...root.querySelectorAll(".ai")].find(el => el.textContent?.includes("Context for the three questions."))!;
  const first = root.querySelector("#decision-q1")!;
  expect(context.compareDocumentPosition(first) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(root.querySelectorAll(".dc-panel")).toHaveLength(3);
}, 12000);

it("places attested same-turn context before its settled question and keeps the next turn later", async () => {
  const card = wireDecision({ decisionId: "context-q", questionId: "context-q", executionId: "execution", status: "answered", answerText: "Owner answer", allowedOperations: [], conversationSequence: "1", conversationTieBreaker: "01" });
  const svc = service({ decisions: [card], decisionRevision: "b".repeat(64) });
  svc.add("user", "Index the repository");
  svc.add("assistant", "Companion context.");
  svc.rows[1].questionContextSequence = "1";
  svc.add("user", "Owner answer");
  svc.add("assistant", "A genuinely later reply.");
  const { session } = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(session()?.timeline.some(e => e.kind === "cortex" && e.text.includes("later reply"))).toBe(true));
  const order = () => session()!.timeline.filter(e => e.kind === "decision" || e.kind === "cortex").map(e => e.kind === "decision" ? e.decisionId : e.text);
  expect(order()).toEqual(["Companion context.", "context-q", "A genuinely later reply."]);
  dispose?.(); dispose = undefined;
  const reopened = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(reopened.timeline().filter(e => e.kind === "decision" || e.kind === "cortex").map(e => e.kind === "decision" ? e.decisionId : e.text)).toEqual(order()));
});

it("keeps already-read pre-answer text ahead of an answer when turn attestation arrives later", async () => {
  const card = wireDecision({ decisionId: "late-q", questionId: "late-q", executionId: "execution", status: "answered", answerText: "Owner answer", answeredAt: "2026-11-17T10:00:02.500Z", allowedOperations: [], conversationSequence: "1", conversationTieBreaker: "01" });
  const svc = service({ decisions: [card], decisionRevision: "c".repeat(64) });
  svc.add("user", "Index the repository"); svc.add("assistant", "Pre-answer reply."); svc.add("user", "Owner answer"); svc.add("assistant", "Later reply.");
  const opened = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(opened.timeline().filter(e => e.kind === "cortex" || e.kind === "decision").map(e => e.kind === "decision" ? e.decisionId : e.text))
    .toEqual(["Pre-answer reply.", "late-q", "Later reply."]));
});

it("does not bind context by a frontier shared by independent question groups", async () => {
  const cards = ["first", "second"].map((id, i) => wireDecision({ decisionId: id, questionId: id, executionId: "execution", status: "answered", answerText: `Answer ${i}`, answeredAt: `2026-11-17T10:00:0${i + 2}.500Z`, allowedOperations: [], conversationSequence: "1", conversationTieBreaker: `0${i}` }));
  const svc = service({ decisions: cards, decisionRevision: "d".repeat(64) });
  svc.add("user", "Index the repository"); svc.add("assistant", "Pre-answer context."); svc.rows[1].questionContextSequence = "1";
  svc.add("user", "Answer 0"); svc.add("user", "Answer 1"); svc.add("assistant", "Later independent reply.");
  const opened = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(opened.timeline().filter(e => e.kind === "cortex" || e.kind === "decision").map(e => e.kind === "decision" ? e.decisionId : e.text))
    .toEqual(["Pre-answer context.", "first", "second", "Later independent reply."]));
});

it("keeps all pre-answer replies above a settled batch with partially attested context", async () => {
  const ids = Array.from({ length: 8 }, (_, i) => "batch-q" + i);
  const cards = [...ids].reverse().map(id => wireDecision({ kind: "question_batch", decisionId: id, questionId: id, batchId: "batch",
    executionId: "execution", conversationSequence: "501", conversationTieBreaker: id }));
  const svc = service({ decisions: cards, decisionRevision: "a".repeat(64) });
  for (let i = 0; i < 500; i++) svc.add("user", "Earlier " + i);
  svc.add("user", "Index the repository");
  svc.add("assistant", "First coordinator message.");
  svc.add("assistant", "Coordinator context for the batch.");
  svc.rows.at(-1)!.questionContextSequence = "501";
  svc.add("assistant", "Remaining coordinator message.");

  const visible = (stream: ReturnType<typeof open>) => stream.timeline().flatMap(e =>
    e.kind === "decision" ? [e.decisionId] : e.kind === "cortex" ? [e.text] : []);
  const stream = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(visible(stream)).toContain("Remaining coordinator message."));
  expect(stream.session()?.historyEarlier?.state).toBe("available");
  expect(stream.session()?.decisions.filter(d => !d.answer)).toHaveLength(8);
  expect(visible(stream).indexOf("Coordinator context for the batch.")).toBeLessThan(visible(stream).indexOf(ids[0]));

  for (const card of cards) Object.assign(card, { status: "answered", answerText: card.decisionId, answeredAt: svc.at(504), allowedOperations: [] });
  svc.revisions.decisions = svc.revisions.history = "b".repeat(64);
  svc.add("user", ids[0]);
  svc.add("assistant", "Reply after the answers.");
  // Even when the clock ties the answer, this subsequent message retains its recorded order.
  svc.rows.at(-1)!.recordedAt = svc.at(504);
  svc.changed();
  const expected = ["First coordinator message.", "Coordinator context for the batch.", "Remaining coordinator message.", ...ids, "Reply after the answers."];
  await vi.waitFor(() => expect(visible(stream)).toEqual(expected));
  dispose?.();
  const reopened = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(visible(reopened)).toEqual(expected));
  reopened.store.loadEarlierHistory("task-1");
  await vi.waitFor(() => expect(reopened.texts().filter(t => t.startsWith("Earlier ")).length).toBeGreaterThan(200));
  expect(visible(reopened)).toEqual(expected);
});

it("joins fourteen fragments at position 64 and places the reply before eight cards at anchor 61", async () => {
  const ids = Array.from({ length: 8 }, (_, i) => "question-" + i);
  const cards = [...ids].reverse().map(id => wireDecision({ kind: "question_batch", decisionId: id, questionId: id, batchId: "batch",
    executionId: "execution", conversationSequence: "61", conversationTieBreaker: id, status: "answered",
    answeredAt: "2026-11-17T10:01:17.000Z", answerText: id, allowedOperations: [] }));
  const svc = service({ decisions: cards, decisionRevision: "e".repeat(64) });
  for (let i = 0; i < 61; i++) svc.add("user", "Earlier " + i);
  svc.add("system", "Display update: question opened");
  svc.add("system", "Display update: question ready");
  const parts = Array.from({ length: 14 }, (_, i) => "[" + i + "]");
  for (const part of parts) {
    svc.add("assistant", part);
    svc.rows.at(-1)!.questionContextSequence = "61";
  }
  for (const id of ids) svc.add("user", id);
  svc.add("assistant", "Subsequent reply.");
  const fragments = svc.rows.slice(63, 77) as Parameters<typeof conversationOf>[0];
  const joined = conversationOf(fragments, { description: "", answers: [] });
  expect(joined).toHaveLength(1);
  expect(joined[0]).toMatchObject({ sequence: "64", questionContextSequence: "61", entry: { kind: "cortex", text: parts.join("") } });
  const stream = open(svc.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(stream.timeline().flatMap(e => e.kind === "decision" ? [e.decisionId] : e.kind === "cortex" ? [e.text] : []))
    .toEqual([parts.join(""), ...ids, "Subsequent reply."]));
});

/** One conversation holding every kind of row that `history.tail` joins or leaves out: a reply of many fragments with hidden
 *  worker rows and display updates among them, a decision card between two of its fragments, a reply opened by a blank
 *  fragment, an attested question context, steps, and a settled permission. Read through either route it must show alike. */
function mixed(svc: ReturnType<typeof service>) {
  const turn = "0123456789abcdef01234567", other = "abcdef0123456789abcdef01";
  const frag = (text: string, replyTurn?: string, context?: string) => {
    svc.add("assistant", text);
    if (replyTurn) svc.rows.at(-1)!.replyTurn = replyTurn;
    if (context) svc.rows.at(-1)!.questionContextSequence = context;
  };
  svc.add("user", "Index the repository");
  svc.add("tool", step("a", "pending"), "pending"); svc.add("tool", step("a", "completed"), "completed");
  frag("   ", turn);
  for (let i = 0; i < 12; i++) {
    frag(`part ${i} `, turn);
    if (i % 3 === 0) svc.add("server_filtered", "Worker fragment");
    if (i % 4 === 1) svc.add("system", "Display update: progress");
  }
  svc.add("system", "Display update: Reply closed");
  svc.rows.at(-1)!.replyTurn = turn;
  svc.add("user", "Answer is main");
  for (let i = 0; i < 6; i++) frag(`context ${i} `, other, "20");
  svc.add("tool", step("b", "completed"), "completed");
  for (let i = 0; i < 5; i++) frag(`closing ${i} `);
  svc.add("user", "Thanks");
}
const cardsOf = (...positions: string[]) => positions.map((sequence, i) => wireDecision({ kind: "question_batch", decisionId: `card-${i}`, questionId: `card-${i}`, batchId: `batch-${i}`,
  executionId: "execution", conversationSequence: sequence, conversationTieBreaker: `card-${i}`, status: "answered",
  answeredAt: "2026-11-17T10:01:17.000Z", answerText: `ok ${i}`, allowedOperations: [] } as Partial<WireDecision>));

it.each([[[]], [["12"]], [["8", "9", "20"]], [["1", "13", "40"]]] as string[][][])("assembles the tail the way the raw rows assemble (decision cards at %j)", async positions => {
  const raw = service({ tail: false, decisions: cardsOf(...positions), decisionRevision: "b".repeat(64) });
  const assembled = service({ decisions: cardsOf(...positions), decisionRevision: "b".repeat(64) });
  mixed(raw); mixed(assembled);
  const a = open(raw.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(a.texts().at(-1)).toBe("Thanks"));
  await vi.waitFor(() => expect(a.session()?.historyEarlier).toBeUndefined());
  const expected = a.timeline();
  expect(expected.filter(e => e.kind === "decision")).toHaveLength(positions.length);
  dispose?.();
  const b = open(assembled.s, PAGE_SCREEN);
  await vi.waitFor(() => expect(b.texts().at(-1)).toBe("Thanks"));
  expect(b.session()?.historyEarlier).toBeUndefined();
  expect(b.timeline()).toEqual(expected);
  // One request, however the rows are stored, and fewer rows than the raw route has to hold.
  expect(assembled.reads).toEqual([{ operation: "history.tail", cursor: null }]);
  expect(raw.reads.length).toBeGreaterThanOrEqual(1);
});

it("loads earlier history through the assembled cursor with no gap and no duplicate, and catches up live rows from the tail cursor", async () => {
  const svc = service({ decisionRevision: "a".repeat(64) });
  for (let i = 0; i < 400; i++) svc.add("user", `Old ${i}`);
  for (let i = 0; i < 300; i++) svc.add("assistant", `Reply fragment ${i}. `);
  svc.add("user", "Middle owner message");
  for (let i = 0; i < 200; i++) svc.add("assistant", `Late fragment ${i}. `);
  svc.add("user", "Newest owner message");
  const { store, session, texts } = open(svc.s, () => 4, true);
  const close = store.interest("p", "facts", "task-1", true);
  await vi.waitFor(() => expect(texts().at(-1)).toBe("Newest owner message"));
  expect(svc.reads).toEqual([{ operation: "history.tail", cursor: null }]);
  expect(texts().some(t => t.startsWith("Late fragment 0.") && t.includes("Late fragment 199."))).toBe(true);
  // A live row arrives: only rows after the tail cursor are read.
  svc.add("assistant", "Live reply.");
  svc.changed();
  await vi.waitFor(() => expect(texts().at(-1)).toBe("Live reply."));
  expect(svc.reads.at(-1)).toMatchObject({ operation: "history.page", cursor: expect.stringMatching(/^nt1\.100\./) });
  // Earlier history by the assembled cursor, until the beginning.
  for (let i = 0; i < 200 && session()?.historyEarlier; i++) {
    const n = texts().length;
    store.loadEarlierHistory("task-1");
    await vi.waitFor(() => expect(texts().length > n || !session()?.historyEarlier).toBe(true));
  }
  const all = texts();
  expect(all.filter(t => t.startsWith("Reply fragment 0.") && t.includes("Reply fragment 299."))).toHaveLength(1);
  expect(all.filter(t => t.startsWith("Late fragment 0."))).toHaveLength(1);
  expect(all.filter(t => t === "Live reply.")).toHaveLength(1);
  expect(all.filter(t => t.startsWith("Old "))).toEqual(Array.from({ length: 400 }, (_, i) => `Old ${i}`));
  expect(svc.reads.filter(r => r.operation === "history.earlier")).toEqual([]);
  close();
}, 30000);

it("shows the first page before the backward search finishes", async () => {
  const svc = service();
  for (let i = 0; i < 100; i++) svc.add("system", `Display update: ${i}`);
  svc.add("user", "Visible before scan");
  const release = svc.holdNext();
  const { texts } = open(svc.s, () => 20);
  await vi.waitFor(() => expect(texts()).toContain("Visible before scan"));
  expect(svc.reads.length).toBeLessThanOrEqual(2);
  release();
});

it("renders the initial messages while the decision snapshot is pending", async () => {
  const card = wireDecision({decisionId:"q", questionId:"q", executionId:"execution", conversationSequence:"1", conversationTieBreaker:"q"});
  const svc = service({decisionRevision:"a".repeat(64), decisions:[card]});
  svc.add("user", "Initial message");
  const release = svc.holdDecisions();
  const { texts, session } = open(svc.s, () => 20);
  try {
    await vi.waitFor(() => expect(texts()).toContain("Initial message"));
    expect(session()?.decisions).toEqual([]);
  } finally { release(); }
  await vi.waitFor(() => expect(session()?.decisions).toHaveLength(1));
});

it("keeps a cached conversation visible while catching up without serializing its rows on close", async () => {
  const svc = service({decisionRevision:"a".repeat(64)});
  for (let i = 0; i < 80; i++) svc.add("user", `Cached message ${i}`);
  const port = createRealPort({ transport:svc.s.transport, actorId:"owner", registry:true, firstWindow:() => 100 });
  port.declareConversationViews();
  const store = createRoot(d => { dispose = d; return createWorkspaceStore(port); });
  const texts = () => store.state().sessions.find(s => s.taskId === "task-1")?.timeline.flatMap(e => e.kind === "said" ? [e.text] : []) ?? [];
  const close = store.interest("p", "facts", "task-1", true);
  await vi.waitFor(() => expect(texts()).toContain("Cached message 79"));
  const stringify = vi.spyOn(JSON, "stringify");
  close(); await new Promise<void>(resolve => queueMicrotask(resolve));
  expect(stringify.mock.calls.some(([value]) => !!value && typeof value === "object" && "historyId" in value)).toBe(false);
  stringify.mockRestore();
  const release = svc.holdForward();
  svc.add("user", "New after return"); svc.changed();
  const reopen = store.interest("p", "facts", "task-1", true);
  try {
    await vi.waitFor(() => expect(svc.reads.some(r => r.operation === "history.page")).toBe(true));
    expect(texts()).toContain("Cached message 79");
    expect(texts()).not.toContain("New after return");
  } finally { release(); }
  await vi.waitFor(() => expect(texts()).toContain("New after return"));
  reopen();
});

it("evicts an oversized full window after appended rows increase its accounted size", async () => {
  const svc = service({decisionRevision:"a".repeat(64)});
  svc.add("user", "Initial text");
  const {store, texts, session} = open(svc.s, PAGE_SCREEN, true);
  const close = store.interest("p", "facts", "task-1", true);
  await vi.waitFor(() => expect(texts()).toContain("Initial text"));
  for (let i = 0; i < 3600; i++) svc.add("user", `large ${i} ` + "x".repeat(400));
  svc.changed();
  try {
    await vi.waitFor(() => expect(texts().some(t => t.startsWith("large 3599 "))).toBe(true), {timeout:10000});
  } catch (error) {
    console.info("history-eviction-diagnostic", JSON.stringify({read:session()?.historyRead, rows:texts().length, calls:svc.reads.length, last:svc.reads.at(-1)}));
    throw error;
  }
  close();
  await vi.waitFor(() => expect(texts().length).toBeLessThanOrEqual(300));
  expect(texts().some(t => t.startsWith("large 3599 "))).toBe(true);
  expect(session()?.historyEarlier?.state).toBe("available");
}, 15000);

it("measures a fragmented cold conversation and a return after switching", async () => {
  const svc = service({decisionRevision:"a".repeat(64), secondTask:true});
  for (let i = 0; i < 30; i++) svc.add("assistant", `Answer fragment ${i} `);
  for (let i = 0; i < 500; i++) svc.add("system", `Display update: service event ${i}: ${"x".repeat(400)}`);
  svc.add("user", "Last owner message");
  const port = createRealPort({ transport: svc.s.transport, actorId: "owner", registry: true, firstWindow: () => 20 });
  port.declareConversationViews();
  const store = createRoot(d => { dispose = d; return createWorkspaceStore(port); });
  const root = document.createElement("div"); document.body.append(root);
  const mountFeed = (id: string, marker: string) => {
    let firstMs = -1, firstPages = -1;
    const start = performance.now();
    const release = store.interest("p", "facts", id, true);
    const stop = render(() => <div>{(() => {
      const timeline = store.state().sessions.find(s => s.taskId === id)?.timeline ?? [];
      if (firstMs < 0 && timeline.some(e => e.kind === "said" && e.text === marker)) {
        // After the synchronous Solid update has applied to the DOM, before
        // a timer-based assertion can skew the request count and timing.
        queueMicrotask(() => {
          if (firstMs < 0 && root.textContent?.includes(marker)) {
            firstMs = performance.now() - start; firstPages = svc.reads.length;
          }
        });
      }
      return timeline.map(e => e.kind === "said" || e.kind === "cortex" ? e.text : "");
    })()}</div>, root);
    return {measure: () => ({firstMs, firstPages}), close: () => { release(); stop(); }};
  };
  const wait = (text: string) => vi.waitFor(() => expect(root.textContent).toContain(text), {timeout: 10000, interval: 1});
  const a = mountFeed("task-1", "Last owner message");
  await wait("Last owner message");
  await wait("Answer fragment 29");
  // Exercise an oversized *confirmed* window, rather than switching while a
  // provisional page is the only thing held by the port.
  for (let i = 0; i < 2300; i++) svc.add("user", `Large message ${i} ${"x".repeat(400)}`);
  svc.add("user", "Latest in A");
  svc.changed();
  await wait("Latest in A");
  const beforeSwitch = svc.reads.length;
  const switchStart = performance.now();
  a.close();
  const b = mountFeed("task-2", "Chat B message");
  await new Promise<void>(resolve => queueMicrotask(resolve));
  const switchMicrotaskMs = performance.now() - switchStart;
  await wait("Chat B message");
  b.close();
  const returned = mountFeed("task-1", "Latest in A");
  try {
    await wait("Latest in A");
    const reopen = returned.measure();
    expect(reopen.firstMs).toBeGreaterThanOrEqual(0);
    console.info("history-perf", JSON.stringify({cold:a.measure(), switchMicrotaskMs,
      b:{...b.measure(), firstPages:b.measure().firstPages - beforeSwitch},
      reopen:{...reopen, firstPages:reopen.firstPages - b.measure().firstPages},
      switchPagesToReturn:reopen.firstPages - beforeSwitch}));
  } finally { returned.close(); root.remove(); }
}, 20000);

/** Longest stall of the main thread while `run` is under way, as a 1 ms timer sees it, and the wall time of `run`. */
async function stalls<T>(run: () => Promise<T>) {
  let last = performance.now(), worst = 0;
  const timer = setInterval(() => { const now = performance.now(); worst = Math.max(worst, now - last); last = now; }, 1);
  const began = performance.now();
  try { const value = await run(); return { value, ms: performance.now() - began, worst }; } finally { clearInterval(timer); }
}

it("opens a sparse-tail chat in few reads, and returns to it from another chat with no read of the tail", async () => {
  // MEASURE_RAW=1 reads the same chat through a service without history.tail, as before the assembled read.
  const svc = service({ decisionRevision: "a".repeat(64), secondTask: true, earlierDelay: 5, ...(process.env.MEASURE_RAW ? { tail: false } : {}) });
  for (let i = 0; i < 3000; i++) svc.add("user", `Old message ${i}`);
  svc.add("user", "Turn before workers");
  for (let i = 0; i < 350; i++) svc.add("assistant", `Reply fragment ${i}. `);
  for (let i = 0; i < 950; i++) svc.add("server_filtered", "Worker fragment");
  svc.add("user", "Most recent owner message");
  const { store, texts } = open(svc.s, () => 12, true);
  const first = await stalls(async () => {
    const close = store.interest("p", "facts", "task-1", true);
    await vi.waitFor(() => expect(texts().at(-1)).toBe("Most recent owner message"), { timeout: 8000 });
    return close;
  });
  const settledAt = await stalls(async () => { await vi.waitFor(() => expect(texts().some(t => t.includes("Reply fragment 349."))).toBe(true), { timeout: 8000 }); });
  const opened = svc.reads.length;
  first.value();
  const toB = store.interest("p", "facts", "task-2", true);
  await vi.waitFor(() => expect(store.state().sessions.find(x => x.taskId === "task-2")?.timeline?.length).toBeGreaterThan(0));
  toB();
  const back = svc.reads.length;
  const returned = await stalls(async () => {
    const reopen = store.interest("p", "facts", "task-1", true);
    await vi.waitFor(() => expect(texts().at(-1)).toBe("Most recent owner message"), { timeout: 8000 });
    return reopen;
  });
  returned.value();
  if (process.env.MEASURE) console.log("MEASURE", JSON.stringify({ openMsToFirstMessage: Math.round(first.ms), openWorstStallMs: Math.round(first.worst), openMsToFullReply: Math.round(settledAt.ms),
    openRequests: opened, openedPageSizes: [...new Set(svc.limits)], returnMsToFirstMessage: Math.round(returned.ms), returnWorstStallMs: Math.round(returned.worst),
    returnRequests: svc.reads.length - back, refused: svc.refused.length }));
});

it("keeps a bounded neighbourhood of a chat scrolled back over thousands of rows without a pause, and returns with one catch-up read", async () => {
  const svc = service({ decisionRevision: "a".repeat(64), secondTask: true, earlierDelay: 5 });
  for (let i = 0; i < 6000; i++) svc.add(i % 3 === 0 ? "user" : "assistant", i % 3 === 0 ? `Message ${i}` : `Reply fragment ${i}. `);
  const { store, session, texts } = open(svc.s, PAGE_SCREEN, true);
  let close = store.interest("p", "facts", "task-1", true);
  await vi.waitFor(() => expect(texts().length).toBeGreaterThan(0), { timeout: 8000 });
  for (let i = 0; i < 40 && session()?.historyEarlier?.state === "available"; i++) { const n = texts().length; store.loadEarlierHistory("task-1"); await vi.waitFor(() => expect(texts().length).toBeGreaterThan(n), { timeout: 4000 }); }
  const loaded = texts().length;
  const leaving = await stalls(async () => { close(); });
  const toB = store.interest("p", "facts", "task-2", true);
  await vi.waitFor(() => expect(store.state().sessions.find(x => x.taskId === "task-2")?.timeline?.length).toBeGreaterThan(0));
  toB();
  const back = svc.reads.length;
  const returned = await stalls(async () => {
    const reopen = store.interest("p", "facts", "task-1", true);
    await vi.waitFor(() => expect(texts().length).toBeGreaterThan(0), { timeout: 8000 });
    return reopen;
  });
  returned.value();
  expect(loaded).toBeGreaterThan(2000);
  expect(texts().length).toBeLessThanOrEqual(300);
  expect(svc.reads.length - back).toBeLessThanOrEqual(1);
  expect(leaving.worst).toBeLessThan(50);
  if (process.env.MEASURE) console.log("MEASURE", JSON.stringify({ loadedTexts: loaded, leaveWorstStallMs: Math.round(leaving.worst), leaveMs: Math.round(leaving.ms), returnMsToFirstMessage: Math.round(returned.ms), returnWorstStallMs: Math.round(returned.worst), returnRequests: svc.reads.length - back, textsOnReturn: texts().length }));
});
