import { expect, it } from "vitest";
import { conversationOf, type FeedRow } from "../src/port/history";
import { feedOf } from "../src/tool-names";

const at = (n: number) => `2026-11-15T10:00:${String(n).padStart(2, "0")}.000000+00:00`;
const say = (n: number, text: string) => ({ historyId: `m${n}`, revision: "1", kind: "assistant", text, recordedAt: at(n) }) as FeedRow;

// The service leaves a worker's narration out of the task history (history.rs), so the Conversation reads only what remains.
it("reads the coordinator's messages as before when the service has left the workers' out", () => {
  const out = conversationOf([say(1, "Запускаю воркера."), say(2, "\n\nГотово.")], { description: "", answers: [] }).map(d => d.entry);
  expect(out).toHaveLength(1);
  expect((out[0] as { text: string }).text).toBe("Запускаю воркера.\n\nГотово.");
  expect(out[0]).toMatchObject({ at: Date.parse(at(1)) });
});

it("keeps published results in the history and replaces only the narration attached to their own turn", () => {
  const firstTurn = "a".repeat(24), answerTurn = "b".repeat(24);
  const publication = (n: number, version: string, text: string, replyTurn?: string): FeedRow => ({
    historyId: `publication-${version}`, sequence: String(n), revision: "1", kind: "system", text,
    recordedAt: at(n), resultSnapshot: { sourceEventId: `event-${version}`, version }, replyTurn,
  });
  const rows = [
    { ...say(1, "A separate status."), replyTurn: firstTurn },
    publication(2, "1", "Runtime synthesis."),
    { historyId: "owner", sequence: "3", revision: "1", kind: "user", text: "One more question." },
    { ...say(4, "Published answer streamed once."), replyTurn: answerTurn },
    publication(5, "2", "Published answer streamed once.", answerTurn),
    { ...publication(6, "2", "Published answer streamed once.", answerTurn), historyId: "replayed-publication" },
  ];
  const entries = conversationOf(rows, { description: "", answers: [] }).map(row => row.entry);
  expect(entries.map(entry => entry.kind)).toEqual(["cortex", "result", "said", "result"]);
  expect(entries[1]).toMatchObject({ sourceEventId: "event-1", version: "1", text: "Runtime synthesis." });
  expect(entries[3]).toMatchObject({ sourceEventId: "event-2", version: "2", text: "Published answer streamed once." });
  expect(conversationOf(rows.slice(3, 5), { description: "", answers: [], partial: true, noteCutReply: true }).map(row => row.entry.kind))
    .toEqual(["result"]);
  const legacy = [{ ...say(4, "Published answer streamed once."), sequence: "4" }, publication(5, "2", "Published answer streamed once.")];
  expect(conversationOf(legacy, { description: "", answers: [] }).map(row => row.entry.kind)).toEqual(["result"]);
  expect(conversationOf(legacy, { description: "", answers: [], breaks: ["4"] }).map(row => row.entry.kind)).toEqual(["cortex", "result"]);
});

it.each([null, "now", "2026-11-15T10:00:01", "0"])("leaves a reply untimed when its first stored chunk has %s", recordedAt => {
  const out = conversationOf([{ ...say(1, "First chunk,"), recordedAt }, say(2, " last chunk.")], { description: "", answers: [] });
  expect(out).toHaveLength(1);
  expect(out[0].entry).not.toHaveProperty("at");
});

it("shows a worker's narration on its own page as note rows between its tool steps, in order", () => {
  const rows = [
    { sequence: 10, kind: "tool" as const, text: "Read a.ts", at: 1000, args: "" },
    { sequence: 11, kind: "note" as const, text: "Running the focused test suites and the mobile typecheck.", at: 2000 },
    { sequence: 12, kind: "tool" as const, text: "Read b.ts", at: 3000, args: "" },
  ];
  const feed = feedOf(rows as never);
  expect(feed).toHaveLength(3);
  expect(feed.findIndex(f => "item" in f && f.item.kind === "note")).toBe(1);
});

it("keeps retained worker dispatches between coordinator turns and uses the exact attempt identity", () => {
  const dispatch = (n: number, workerId: string, attemptId: string): FeedRow => ({
    historyId: `w${n}`, sequence: String(n), revision: "1", kind: "system", text: null,
    recordedAt: at(n), workerDispatch: { workerId, attemptId },
  });
  const verification: FeedRow = {
    historyId: "verify", sequence: "4", revision: "1", kind: "system", text: null,
    recordedAt: at(4), verificationStart: "run-a",
  };
  const out = conversationOf([say(1, "Starting the work."), dispatch(2, "worker-a", "attempt-a"),
    dispatch(3, "worker-b", "attempt-b"), verification, say(5, "The run is open.")], { description: "", answers: [] });
  expect(out.map(row => row.entry.kind)).toEqual(["cortex", "worker_attempt", "worker_attempt", "runtime_verification", "cortex"]);
  expect(out[1].entry).toEqual({ id: "worker-attempt:attempt-a", kind: "worker_attempt", workerId: "worker-a", attemptId: "attempt-a", at: Date.parse(at(2)) });
  expect(out[2].entry).toEqual({ id: "worker-attempt:attempt-b", kind: "worker_attempt", workerId: "worker-b", attemptId: "attempt-b", at: Date.parse(at(3)) });
  expect(out[3].entry).toEqual({ id: "runtime-verification:run-a", kind: "runtime_verification", runId: "run-a", at: Date.parse(at(4)) });
});

const wait = "[Ended turn: waiting for the owner's answer]";
const notice = '\n\n> **MCP server "cortex" failed to start:** Its tools are unavailable in this session. Run /mcp for the error.\n\n';
const project = (rows: FeedRow[], hasQuestion = true) =>
  conversationOf(rows, { description: "", answers: [], hasQuestion }).map(({ entry }) => entry);

it("leaves a corroborated waiting marker to the question card, including streamed fragments", () => {
  expect(project([say(1, wait.slice(0, 10)), say(2, wait.slice(10))])).toEqual([]);
  expect(project([say(1, wait)], false)).toMatchObject([{ kind: "cortex", text: wait }]);
  expect(project([say(1, "Example:\n\n" + wait)])).toMatchObject([{ kind: "cortex", text: "Example:\n\n" + wait }]);
});

it("presents a legacy adapter notice as session status between replies, preserving owner text", () => {
  expect(project([say(1, "Before"), say(2, notice), say(3, "After")])).toMatchObject([
    { kind: "cortex", text: "Before" }, { kind: "fold", steps: ['MCP server "cortex" was unavailable in this session.'] },
    { kind: "cortex", text: "After" },
  ]);
  for (const text of [notice, wait]) {
    expect(project([{ ...say(1, text), kind: "user" }])).toMatchObject([{ kind: "said", text: text.trim() }]);
  }
  expect(project([say(1, "Quoted output:" + notice)])).toMatchObject([{ kind: "cortex", text: ("Quoted output:" + notice).trim() }]);
});

// Seen in a paid live run: an answer-only task showed the coordinator's answer twice, the same text streamed once and recorded
// again after the answer's tool step.
it("shows an identical coordinator reply once when only steps lie between the two", () => {
  const tool = { historyId: "t", revision: "1", kind: "tool", text: "step", recordedAt: at(2) } as FeedRow;
  const entries = (rows: FeedRow[]) => conversationOf(rows, { description: "", answers: [] }).map(d => d.entry).filter(e => e.kind === "cortex");
  expect(entries([say(1, "The answer.\n\nNothing changed."), tool, say(3, "The answer. Nothing changed.")])).toHaveLength(1);
  const owner = { historyId: "u", revision: "1", kind: "user", text: "And now?", recordedAt: at(2) } as FeedRow;
  expect(entries([say(1, "The answer."), owner, say(3, "The answer.")])).toHaveLength(2);
});

it("shows a submitted answer once when the turn also streamed different prose", () => {
  const turn = "c".repeat(24);
  const publication = (n: number, text: string, replyTurn?: string): FeedRow => ({
    historyId: `publication-${n}`, sequence: String(n), revision: "1", kind: "system", text,
    recordedAt: at(n), resultSnapshot: { sourceEventId: `event-${n}`, version: "1" }, replyTurn,
  });
  const answer = "Both calls were denied.";
  const kinds = (rows: FeedRow[]) => conversationOf(rows, { description: "", answers: [] }).map(d => d.entry.kind);
  // The turn's streamed prose is worded differently from the submitted answer.
  expect(kinds([publication(1, answer, turn), { ...say(2, "I could not read either file because both requests were refused."), replyTurn: turn }])).toEqual(["result"]);
  // A publication without its turn: the streamed answer came first, and the same turn's later prose is not a second answer.
  expect(kinds([{ ...say(1, `Done. ${answer}`), replyTurn: turn }, publication(2, answer), { ...say(3, "Reworded second paragraph."), replyTurn: turn }])).toEqual(["result"]);
  // Another turn's prose is another message and stays.
  expect(kinds([publication(1, answer, turn), { ...say(2, "A later turn."), replyTurn: "d".repeat(24) }])).toEqual(["result", "cortex"]);
});
