import { describe, expect, it } from "vitest";
import { emptyWorkspace, type Task, type WorkspaceState } from "@cortex/workspace-domain";
import { buildIndex, finishHandoff, finishUpdateState } from "../src/selectors";
import { finishBlocked } from "../src/review-model";
import { runtimeMergeNotice } from "../src/session-model";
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
    expect(view(state(armed({}))).fact.text).toBe("Updating from dev… then merging automatically when checks pass");
    expect(finishUpdateState(state(armed({})).tasks[0])?.merges).toBe(true);
    // The fresh result is in review: Cortex accepts it under the confirmation, so the task still says so.
    const ready = { status: "review" as const, reviewActions: { accept: true, reason: null, unblockAction: null } };
    expect(view(state(armed(ready))).fact.text).toBe("Updating from dev… then merging automatically when checks pass");
    // A result whose checks did not pass goes to the owner's ordinary review.
    expect(finishUpdateState(state(armed({ ...ready, reviewActions: { accept: false, reason: "A check failed", unblockAction: "request_changes" } })).tasks[0])).toBeNull();
    expect(finishUpdateState(state(armed({ ...ready, reviewActions: { accept: true, reason: null, unblockAction: null, acknowledgeOpenChecks: true } })).tasks[0])).toBeNull();
    // A released confirmation leaves the owner to accept and finish.
    const released = { ...checking, status: "review" as const, merge: { ...checking.merge!, finishUpdate: { target: "dev", confirmation: { ref: "fc-1", state: "released" as const } } } };
    expect(finishUpdateState(state(released).tasks[0])).toBeNull();
  });
  it("says Cortex resolves a merge handed, or about to be handed, to the coordinator, and nothing is needed from the owner", () => {
    const files = ["a.txt", "b.txt"].map(path => ({ path, blocks: [] }));
    const stopped = (patch: Partial<NonNullable<Task["merge"]>>): Task => state({ status: "ready_to_merge", conflict: "conflict", executionId: "e",
      merge: { ...stoppedMerge(), files, finishUpdate: { target: "dev", origin: "update" }, handoff: null, ...patch } }).tasks[0];
    const says = "Resolving 2 conflicts from updating with dev automatically. Nothing is needed from you.";
    // Before the runtime's handoff lands, while it is with the coordinator, and while its delivery is reconciled.
    for (const task of [stopped({}), { ...stopped({ handoff: { ...handoff, state: "active" } }), conflict: "resolving" as const }, stopped({ handoff: { ...handoff, state: "dispatch_unknown" } })]) {
      expect(finishHandoff(task)?.text).toBe(says);
      expect(finishBlocked(task)).toBe(says);
      expect(view(state(task)).fact.text).toBe("Updating from dev…");
    }
    // Back from the coordinator unresolved, failed, or a merge nobody hands over: the conflict is the owner's.
    expect(finishHandoff(stopped({ handoff: { ...handoff, state: "returned" } }))).toBeNull();
    expect(finishHandoff({ ...stopped({}), conflict: "failed" })).toBeNull();
    expect(finishHandoff(stopped({ finishUpdate: null }))).toBeNull();
    expect(finishBlocked(stopped({ finishUpdate: null }))).toBe("Resolve the conflict first");
  });
  it("reads the runtime's own merge prompts as runtime lines, never as the owner's words", () => {
    expect(runtimeMergeNotice("The owner requested help with a task merge. Only act on a merge handoff if this turn contains its bound manifest; do not replay a prior merge action.", "workspace-merge-1"))
      .toBe("Merge conflicts handed to the coordinator for automatic resolution");
    expect(runtimeMergeNotice("Run a fresh independent review and runtime verification for the resolved task merge at Git commit abc.", "workspace-merge-2"))
      .toBe("Fresh review and verification of the merged result requested");
    expect(runtimeMergeNotice("anything", "workspace-merge-3")).toBe("Next step of the merge sent to the coordinator");
    expect(runtimeMergeNotice("Please keep the old API", "m-1")).toBeNull();
  });
});
