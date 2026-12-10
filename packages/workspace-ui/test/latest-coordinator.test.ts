import { describe, expect, it } from "vitest";
import type { Decision, TimelineEntry } from "@cortex/workspace-domain";
import { coordinatorLinkVisible, newerRuntimeQuestion } from "../src/session";

const ask = (from: string, at: number | null = 2): Decision => ({ id: "q", kind: "question", from, workerId: null, at, text: "?", options: [], answer: null, withdrawn: false });
const entries = new Map<string, TimelineEntry>([["c", { id: "c", kind: "cortex", text: "context", at: 1 }], ["q", { id: "q", kind: "decision", decisionId: "q" }]]);
describe("latest coordinator context", () => {
  it("hides at the tail and when the message is visible, but offers an offscreen context away from the tail", () => {
    expect(coordinatorLinkVisible(true, false, 600, true)).toBe(false);
    expect(coordinatorLinkVisible(false, true, 600, true)).toBe(false);
    expect(coordinatorLinkVisible(false, false, 600, false)).toBe(false);
    expect(coordinatorLinkVisible(false, false, 0, true)).toBe(false);
    expect(coordinatorLinkVisible(false, false, 600, true)).toBe(true);
    expect(coordinatorLinkVisible(false, false, 600, true, true)).toBe(false);
  });
  it("suppresses a coordinator message older than a runtime question", () => {
    expect(newerRuntimeQuestion(["c", "q"], entries, "c", [ask("runtime")])).toBe(true);
    expect(newerRuntimeQuestion(["c"], entries, "c", [ask("runtime")])).toBe(true);
  });
  it("keeps coordinator question context and messages newer than runtime questions", () => {
    expect(newerRuntimeQuestion(["c", "q"], entries, "c", [ask("coordinator")])).toBe(false);
    expect(newerRuntimeQuestion(["q", "c"], entries, "c", [ask("runtime")])).toBe(false);
  });
  it("avoids a misleading link when runtime ordering is unknown", () => {
    expect(newerRuntimeQuestion(["c"], entries, "c", [ask("runtime", null)])).toBe(true);
  });
});
