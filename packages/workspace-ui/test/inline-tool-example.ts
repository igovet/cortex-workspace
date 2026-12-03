import { emptySession, type Activity, type WorkspaceState, type Worker } from "@cortex/workspace-domain";

export const editedPath = "src/sync/retry.rs";
export const verification = "cargo test -p sync retry";

export function inlineToolExample(state: WorkspaceState, worker: Worker) {
  const cmd = "test retry::backs_off ... ok\ntest result: 1 passed, 0 failed";
  const edit = { title: "Edit", kind: "edit", path: editedPath, status: "completed", callId: "edit",
    oldText: "    0", newText: "    let scale = 1u64 << attempt.min(5);\n    self.base_ms * scale" };
  const run = { title: "Shell", kind: "execute", command: verification, status: "completed", output: cmd, callId: "verify" };
  const activity: Activity[] = [
    { sequence: 1, at: 1000, kind: "edit", text: "Edited", args: JSON.stringify(edit), diff: { add: 2, del: 1, lines: ["-    0", "+    let scale = 1u64 << attempt.min(5);", "+    self.base_ms * scale"] } },
    { sequence: 2, at: 4000, kind: "command", text: verification, args: JSON.stringify(run), command: { state: "passed", exit: 0, took: null, reason: null, tail: cmd } },
  ];
  state.workers = [{ ...worker, status: "completed", role: "implementation", goal: "Fix retry delays in the sync client.", activity, result: null }];
  Object.assign(state.tasks[0], { title: "Retry handling", description: "Fix retry delays in the sync client.", checkout: { kind: "worktree", id: "retry", path: "/worktrees/retry", branch: "retry" } });
  const session = emptySession("t");
  session.timeline = [
    { id: "note", kind: "cortex", text: "I updated the retry delay and ran its regression test." },
    { id: "tools", kind: "fold", text: "Edited 1 file and ran 1 command", steps: [edit, run].map(detail => "Workspace step: " + JSON.stringify(detail)) },
  ];
  state.sessions = [session];
  const base = { projectId: "p", base: "main", ahead: 0, behind: 0, behindOf: {}, draft: "", label: null, updateConflict: null };
  state.repos = [{ projectId: "p", remote: "", tree: [editedPath], sources: { [editedPath]: "main branch version" }, commits: [], branches: [], fetchedAt: null, checkouts: [
    { ...base, id: "main", kind: "main", path: "/p", branch: "main", files: [], sources: {}, taskId: null },
    { ...base, id: "retry", kind: "worktree", path: "/worktrees/retry", branch: "retry", files: [{ path: editedPath, status: "M", stage: "unstaged", add: 1, del: 1, hunks: [] }], sources: { [editedPath]: "updated checkout version" }, taskId: "t" },
  ] }];
}
