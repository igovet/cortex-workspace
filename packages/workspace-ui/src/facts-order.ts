import type { ProjectFacts } from "@cortex/workspace-domain";

export type ScopedProjectFacts = ProjectFacts & {
  taskScope?: readonly string[];
  workerScope?: string[];
  workerExecutions?: Record<string, string | null>;
};

/** Replace only facts owned by the selected tasks. Repository and sprint facts belong to the full read. */
function mergeTaskFacts(base: ScopedProjectFacts, update: ScopedProjectFacts, taskIds: string[]): ScopedProjectFacts {
  const selected = new Set(taskIds);
  const replace = <T extends {taskId: string}>(previous: T[], next: T[]) =>
    [...previous.filter(record => !selected.has(record.taskId)), ...next.filter(record => selected.has(record.taskId))];
  const overlays = { ...base.overlays }, workerExecutions = { ...base.workerExecutions };
  for (const id of selected) {
    if (Object.hasOwn(update.overlays, id)) overlays[id] = update.overlays[id];
    else delete overlays[id];
    if (update.workerExecutions && Object.hasOwn(update.workerExecutions, id)) workerExecutions[id] = update.workerExecutions[id];
    else delete workerExecutions[id];
  }
  const workerScope = base.workerScope || update.workerScope
    ? [...(base.workerScope ?? []).filter(id => !selected.has(id)), ...(update.workerScope ?? []).filter(id => selected.has(id))]
    : undefined;
  return { ...base, overlays, workers: replace(base.workers, update.workers), reviews: replace(base.reviews, update.reviews),
    messages: replace(base.messages ?? [], update.messages ?? []), workerExecutions, workerScope };
}

/** A read begun later supersedes only what it actually read. */
export class FactsReadOrder {
  private projects = new Map<string, { full?: number; tasks: Map<string, number> }>();

  accept(previous: ScopedProjectFacts | undefined, update: ScopedProjectFacts) {
    const order = update.readOrder;
    if (order === undefined) return { update, aggregate: update };
    let position = this.projects.get(update.projectId);
    if (!position) this.projects.set(update.projectId, position = { tasks: new Map() });
    if (order < (position.full ?? -Infinity)) return;
    if (update.taskScope) {
      const tasks = update.taskScope.filter(id => order >= (position.tasks.get(id) ?? -Infinity));
      if (!tasks.length) return;
      for (const id of tasks) position.tasks.set(id, order);
      if (!previous) return { update: {...update, taskScope:tasks}, aggregate: {...update, taskScope:tasks} };
      const aggregate = { ...mergeTaskFacts(previous, update, tasks), heldAnswers: update.heldAnswers ?? previous.heldAnswers };
      // A scoped notification carries only the read's own authority, even
      // when its accompanying records are merged with the project cache.
      return { update: {...aggregate, readOrder:order, taskScope:tasks,
        workerScope:update.workerScope?.filter(id => tasks.includes(id))}, aggregate };
    }
    position.full = order;
    const retained: string[] = [];
    for (const [id, current] of position.tasks) {
      if (current > order) retained.push(id); else position.tasks.delete(id);
    }
    const aggregate = previous && retained.length ? mergeTaskFacts(update, previous, retained) : update;
    return { update:aggregate, aggregate };
  }

  delete(projectId: string) { this.projects.delete(projectId); }
}
