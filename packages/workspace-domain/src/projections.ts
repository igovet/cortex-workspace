import type { EngineUsageInput, EngineWeeklyUsage, WorkspaceState, Task, Machine } from "./types";
import { entity, machineFor } from "./core";

export function targetBranch(state: WorkspaceState, task: Task): string {
  const sprintTarget = task.sprintId ? entity(state.sprints, task.sprintId).targetBranch : null;
  return task.targetBranch ?? sprintTarget ?? entity(state.projects, task.projectId).defaultBranch;
}
export function boardPhase(state: WorkspaceState, taskId: string) {
  const task = entity(state.tasks, taskId);
  return boardPhaseForTask(task, machineFor(state, task).connection);
}
/** A stopped merge that the runtime hands, or has handed, to the task's coordinator: one that Finish or the owner's Update
 *  from the target started (`merge.finishUpdate`). Not one whose handoff came back, failed or whose Git state is unknown. */
export function mergeWithCoordinator(task: Task): boolean {
  const merge = task.merge;
  if (!merge?.finishUpdate?.target || merge.finished || task.status === "done" || task.status === "closed_unverified") return false;
  if ((task.conflict !== "conflict" && task.conflict !== "resolving") || merge.gitState === "unknown") return false;
  const state = merge.handoff?.state ?? null;
  // Not handed yet: the runtime hands a stopped merge to the task's run on its own.
  if (state === null) return merge.gitState === "stopped" && !!task.executionId;
  return state === "active" || state === "dispatch_unknown";
}
export function boardPhaseForTask(task: Task, connection: Machine["connection"]) {
  if (task.archive) return "archive";
  if (task.closedAs === "unconfirmed") return "closed_unverified";
  if (connection !== "connected" || task.process === "unknown") return "unknown";
  // While Cortex works on a conflict nothing waits for the owner, so the task sits in Working.
  if (mergeWithCoordinator(task)) return "working";
  if (task.conflict === "conflict" || task.conflict === "failed") return "needs_you";
  return task.status;
}
const percent = (n: number | null) => n !== null && Number.isFinite(n) && n >= 0 && n <= 100 ? n : null;
/** Only connected Codex and Claude rows; a percentage outside 0 to 100 is unknown, never clamped. Claude keeps each weekly window by itself. */
export function weeklyUsage(rows: EngineUsageInput[]): EngineWeeklyUsage[] {
  return rows.flatMap(row => {
    if (!row.connected || (row.engine !== "codex" && row.engine !== "claude" && row.engine !== "openkodo")) return [];
    if (row.engine === "openkodo" && !row.providerId) return [];
    const windows = row.windows?.filter(w => row.engine === "openkodo" ? ["monthly", "five_hour", "seven_day"].includes(w.name) : /^seven_day(_[a-z0-9]+)*$/.test(w.name)).map(w => ({ ...w, usedPercent: percent(w.usedPercent) }));
    return [{ ...row, engine: row.engine, usedPercent: percent(row.usedPercent), window: row.engine === "openkodo" ? "monthly" as const : "weekly" as const, ...(windows ? { windows } : {}) }];
  });
}
/** A short label for a description, for a place that needs one before a title exists. It is not a generated title. */
export function descriptionLabel(description: string) {
  const first = (description.trim().split(/\n|(?<=[.!?])\s/)[0] ?? "").replace(/\s+/g, " ").replace(/[.!?]+$/, "");
  const cut = first.slice(0, 60), space = cut.lastIndexOf(" ");
  const title = first.length > 60 ? (space > 30 ? cut.slice(0, space) : cut) + "…" : first;
  return title ? title[0].toUpperCase() + title.slice(1) : "Untitled task";
}
