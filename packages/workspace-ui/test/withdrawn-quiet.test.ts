import { expect, it } from "vitest";
import type { Decision } from "@cortex/workspace-domain";
import { quietWithdrawn, withdrawnLine } from "../src/session";

const decision = (patch: Partial<Decision> = {}): Decision => ({ id: "d", kind: "question", from: "runtime", workerId: null, at: null, text: "Task stalled. How should it continue?", options: [], answer: null, withdrawn: true, ...patch });

it("collapses an unanswered runtime stall question withdrawn on resume to one quiet line", () => {
  expect(quietWithdrawn(decision({ blocker: "task_stalled" }))).toBe("A question about a stalled step was withdrawn when work resumed");
  expect(quietWithdrawn(decision())).toBe("A question from the runtime was withdrawn");
});

it("keeps the history of answered, coordinator, replaced and open questions", () => {
  expect(quietWithdrawn(decision({ answer: { text: "Retry now", at: null } }))).toBeNull();
  expect(quietWithdrawn(decision({ from: "" }))).toBeNull();
  expect(quietWithdrawn(decision({ replacedBy: "d2" }))).toBeNull();
  expect(quietWithdrawn(decision({ withdrawn: false }))).toBeNull();
  expect(withdrawnLine(decision({ from: "" }))).toContain("Withdrawn:");
});
