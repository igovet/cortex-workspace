import { describe, expect, it } from "vitest";
import { emptyWorkspace, type Task, type WorkspaceState } from "@cortex/workspace-domain";
import { buildIndex, finishUpdateState } from "../src/selectors";
import { stoppedMerge, withTask } from "./support";

/** A Finish that brought its moved target into the task branch: the task says plainly what Cortex is doing. */
const state = (patch: Partial<Task>): WorkspaceState => {
  const s = withTask(emptyWorkspace(), "Work");
  s.tasks[0] = { ...s.tasks[0], ...patch };
  s.machines[0] = { ...s.machines[0], connection: "connected" };
  return s;
};
const view = (s: WorkspaceState) => buildIndex(s, Date.now()).views[0];
const handoff = { state: "active" as const, requestId: "finish-update-mc_1", executionId: "e", sourceRevision: "a", targetRevision: "b",
  manifest: { sourceRevision: "a", targetRevision: "b", paths: ["a.txt"], complete: true, truncated: false } };
const resolving: Partial<Task> = { status: "working", conflict: "resolving", executionId: "e", merge: { ...stoppedMerge(), finishUpdate: { target: "dev" }, handoff } };
const checking: Partial<Task> = { status: "working", conflict: "none", executionId: "e",
  merge: { ...stoppedMerge(), finished: true, gitState: "completed", finishUpdate: { target: "dev" }, freshChecks: { state: "requested", revision: "c" } } };

describe("Finish update from the target", () => {
  it("reads as updating while the coordinator resolves or fresh checks run", () => {
    for (const patch of [resolving, checking]) {
      expect(finishUpdateState(state(patch).tasks[0])?.text).toBe("Updating from dev…");
      expect(view(state(patch)).fact.text).toBe("Updating from dev…");
    }
  });
  it("reads as waiting for the owner while the coordinator asks a product question", () => {
    const s = state({ ...resolving, status: "needs_you" });
    expect(view(s).fact.text).toBe("Waiting for your answer in the conversation");
  });
  it("ends when the fresh result is ready, and leaves other merges to their own controls", () => {
    expect(finishUpdateState(state({ ...checking, status: "review" }).tasks[0])).toBeNull();
    const plain = state({ ...resolving, merge: { ...stoppedMerge(), handoff } });
    expect(finishUpdateState(plain.tasks[0])).toBeNull();
    // A handoff that came back unresolved keeps the existing conflict controls.
    const returned = state({ ...resolving, conflict: "conflict", status: "ready_to_merge", merge: { ...stoppedMerge(), finishUpdate: { target: "dev" }, handoff: { ...handoff, state: "returned" } } });
    expect(finishUpdateState(returned.tasks[0])).toBeNull();
  });
  it("says Cortex merges by itself while the owner's Finish confirmation is armed", () => {
    const armed = (patch: Partial<Task>): Partial<Task> => ({ ...checking, ...patch,
      merge: { ...checking.merge!, finishUpdate: { target: "dev", confirmation: { ref: "fc-1", state: "armed", cycle: 1 } } } });
    expect(view(state(armed({}))).fact.text).toBe("Updating from dev… Cortex will merge when checks pass");
    expect(finishUpdateState(state(armed({})).tasks[0])?.merges).toBe(true);
    // The fresh result is in review: Cortex accepts it under the confirmation, so the task still says so.
    const ready = { status: "review" as const, reviewActions: { accept: true, reason: null, unblockAction: null } };
    expect(view(state(armed(ready))).fact.text).toBe("Updating from dev… Cortex will merge when checks pass");
    // A result whose checks did not pass goes to the owner's ordinary review.
    expect(finishUpdateState(state(armed({ ...ready, reviewActions: { accept: false, reason: "A check failed", unblockAction: "request_changes" } })).tasks[0])).toBeNull();
    expect(finishUpdateState(state(armed({ ...ready, reviewActions: { accept: true, reason: null, unblockAction: null, acknowledgeOpenChecks: true } })).tasks[0])).toBeNull();
    // A released confirmation leaves the owner to accept and finish.
    const released = { ...checking, status: "review" as const, merge: { ...checking.merge!, finishUpdate: { target: "dev", confirmation: { ref: "fc-1", state: "released" as const } } } };
    expect(finishUpdateState(state(released).tasks[0])).toBeNull();
  });
});
