import { describe, expect, it } from "vitest";
import { ANSWER_DELIVERED, emptyWorkspace, isAnswered, mapTask, type Task, type WorkspaceState } from "@cortex/workspace-domain";
import { ANSWERED_TEXT, buildIndex, cardFact, decisionOf } from "../src/selectors";
import { actorWorking, sessionModel, stateChip, stopTaskBlocked, workingNow } from "../src/session-model";
import { withTask, wireTask } from "./support";

/** A task whose answer was delivered stays open: it waits for the owner's next message, and is neither Done nor a result to review. */
const state = (patch: Partial<Task>): WorkspaceState => {
  const s = withTask(emptyWorkspace(), "Work");
  s.tasks[0] = { ...s.tasks[0], ...patch };
  s.machines[0] = { ...s.machines[0], connection: "connected" };
  return s;
};
const answered = (): Partial<Task> => ({ status: "needs_you", issue: ANSWER_DELIVERED, process: "live", observedPhase: "waiting", executionId: "e" });
const view = (s: WorkspaceState) => buildIndex(s, Date.now()).views[0];

describe("an answered task", () => {
  it("maps the runtime's waiting state with the answer marker to a task that needs the owner, not a result", () => {
    const mapped = mapTask(wireTask({ executionId: "e", phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user", waitReason: ANSWER_DELIVERED }), { projectId: "p" });
    expect([mapped.status, mapped.issue, mapped.observedPhase]).toEqual(["needs_you", ANSWER_DELIVERED, "waiting"]);
    expect(isAnswered(mapped)).toBe(true);
    expect(mapped.result).toBeNull();
    expect(isAnswered({ status: "needs_you", issue: "question: which one?" })).toBe(false);
    expect(isAnswered({ status: "done", issue: ANSWER_DELIVERED })).toBe(false);
  });

  it("shows in the sidebar and the card as answered and waiting for the owner, with attention, never as Done or Completed", () => {
    const s = state(answered());
    const v = view(s);
    expect(v.fact.text).toBe(ANSWERED_TEXT);
    expect(v.fact.tone).toBe("st-warn");
    expect(v.column).toBe("needs");
    expect(cardFact(v).text).toBe(ANSWERED_TEXT);
    const decision = decisionOf(v);
    expect([decision.kind, decision.ask]).toEqual(["Answered", ANSWERED_TEXT]);
    for (const text of [v.fact.text, decision.ask]) expect(text).not.toMatch(/done|completed|closed|\bresult\b/i);
  });

  it("names the state in the conversation header and shows nothing as running", () => {
    const m = sessionModel(buildIndex(state(answered()), Date.now()), "t")!;
    expect(stateChip(m)).toMatchObject({ text: "Answered", next: "Waiting for you" });
    expect(workingNow(m)).toBe(false);
    expect(actorWorking(m)).toBe(false);
    expect(stopTaskBlocked(m.view)).toBe("This task is not running");
  });

  it("leaves an ordinary waiting task as it was", () => {
    const s = state({ status: "needs_you", issue: "question: Which branch?", process: "live", observedPhase: "waiting", executionId: "e" });
    expect(view(s).fact.text).not.toBe(ANSWERED_TEXT);
    expect(stateChip(sessionModel(buildIndex(s, Date.now()), "t")!).text).toBe("Needs you");
  });
});
