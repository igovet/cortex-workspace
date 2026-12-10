import { afterEach, expect, it, vi } from "vitest";
import { clearStepCache, displayStep, STEP_PREFIX } from "../src/tool-names";
import { conversationOf } from "../src/port/history";

afterEach(() => { clearStepCache(); vi.restoreAllMocks(); });

const step = (call: string, status: string, output = "") => STEP_PREFIX + JSON.stringify({ title: "Read a.ts", callId: call, kind: "read", path: "a.ts", status, ...(output ? { output } : {}) });
const big = (call: string, status: string) => step(call, status, "output line\n".repeat(60));

it("reads a long step's text once and hands the same reading back", () => {
  const parse = vi.spyOn(JSON, "parse");
  const text = big("c1", "completed");
  const first = displayStep(text);
  const again = displayStep(text);
  expect(again).toBe(first);
  expect(parse).toHaveBeenCalledTimes(1);
  expect(first?.callId).toBe("c1");
  expect(first?.output?.startsWith("output line")).toBe(true);
});

it("does not mix up two texts, and a changed status is another text", () => {
  expect(displayStep(big("c1", "pending"))?.status).toBe("pending");
  expect(displayStep(big("c1", "completed"))?.status).toBe("completed");
  expect(displayStep(big("c2", "completed"))?.callId).toBe("c2");
  expect(displayStep(STEP_PREFIX + "not json " + "x".repeat(400))).toBeNull();
  expect(displayStep(undefined)).toBeNull();
});

it("stays bounded by its entry count however many steps pass through it", () => {
  const parse = vi.spyOn(JSON, "parse");
  for (let i = 0; i < 6000; i++) displayStep(big(`c${i}`, "completed"));
  expect(parse).toHaveBeenCalledTimes(6000);
  // The newest are kept, the oldest are read again.
  displayStep(big("c5999", "completed"));
  expect(parse).toHaveBeenCalledTimes(6000);
  displayStep(big("c0", "completed"));
  expect(parse).toHaveBeenCalledTimes(6001);
});

const row = (i: number, kind: string, text: string, toolStatus: string | null = null) =>
  ({ historyId: `h${i}`, sequence: String(i + 1), revision: "1", kind, text, toolStatus, recordedAt: new Date(Date.UTC(2026, 10, 17, 10, 0, i)).toISOString(), availability: "available" });

it("projects the same conversation again without writing each call's merged step out again", () => {
  const rows = [row(0, "user", "go")];
  for (let c = 0; c < 20; c++) { rows.push(row(rows.length, "tool", big(`c${c}`, "pending"), "pending"), row(rows.length, "tool", big(`c${c}`, "completed"), "completed")); }
  rows.push(row(rows.length, "assistant", "Done."));
  const known = { description: "x", answers: [] as string[] };
  const first = conversationOf(rows, known);
  const stringify = vi.spyOn(JSON, "stringify");
  const second = conversationOf(rows, known);
  expect(stringify).not.toHaveBeenCalled();
  expect(second.map(d => d.entry)).toEqual(first.map(d => d.entry));
  const fold = second.find(d => d.entry.kind === "fold")?.entry as { steps: string[] } | undefined;
  expect(fold?.steps.length).toBe(20);
  expect(displayStep(fold!.steps[0])?.status).toBe("completed");
});

it("merges again when a call's later row is a different row", () => {
  const rows = [row(0, "tool", big("c", "pending"), "pending"), row(1, "tool", big("c", "completed"), "completed"), row(2, "assistant", "ok")];
  const known = { description: "x", answers: [] as string[] };
  conversationOf(rows, known);
  const next = [rows[0], row(1, "tool", step("c", "failed", "boom"), "failed"), rows[2]];
  const fold = conversationOf(next, known).find(d => d.entry.kind === "fold")?.entry as { steps: string[] };
  expect(displayStep(fold.steps[0])).toMatchObject({ status: "failed", output: "boom" });
});
