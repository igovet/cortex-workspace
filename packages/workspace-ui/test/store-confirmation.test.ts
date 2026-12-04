import { createRoot } from "solid-js";
import { expect, it, vi } from "vitest";
import { emptyWorkspace, type ProjectionUpdate } from "@cortex/workspace-domain";
import * as selectors from "../src/selectors";
import * as stable from "../src/stable";
import { createWorkspaceStore } from "../src/store";
import { flush, scriptedPort, withTask } from "./support";

it("keeps unchanged project confirmations off the board update path", async () => {
  const s = scriptedPort();
  let dispose!: () => void;
  const store = createRoot(d => { dispose = d; return createWorkspaceStore(s.port); });
  const index = vi.spyOn(selectors, "buildIndex");
  const share = vi.spyOn(stable, "share");
  try {
    await flush();
    const base = withTask(emptyWorkspace(), "Original");
    const tasks = Array.from({ length: 2000 }, (_, i) => ({ ...base.tasks[0], id: "task-" + i }));
    const project = { ...base.projects[0], confirmedAt: 100 };
    const update = { kind: "projection", scope: "project", version: "37", slice: { project, tasks, sessions: [] } } satisfies ProjectionUpdate;
    s.emit(update);
    const held = store.state();
    const pending = store.dispatch({ type: "start_task", taskId: tasks[0].id });
    index.mockClear();
    share.mockClear();
    const duplicate = { ...update, slice: { project: { ...project }, tasks: [], sessions: [] } };
    for (let i = 0; i < 32; i++) s.emit({ kind: "delta", update: duplicate });
    expect(index).not.toHaveBeenCalled();
    expect(share).not.toHaveBeenCalled();
    expect(store.state()).toBe(held);
    expect(store.version("project:p")).toBe("37");
    expect(store.pendingTask("start_task", tasks[0].id)).toBe(true);
    expect(store.rejected()).toBe(32);
    const confirm = (name: string, confirmedAt: number) => s.emit({ ...duplicate, slice: { ...duplicate.slice, project: { ...project, name, confirmedAt } } });
    confirm("Renamed", 100);
    expect(store.state().projects[0].name).toBe("Renamed");
    expect(index).toHaveBeenCalledTimes(1);
    confirm("Renamed", 200);
    expect(store.state().projects[0].confirmedAt).toBe(200);
    expect(store.state().tasks).toBe(held.tasks);
    s.emit({ kind: "enrichment", update: { ...update, patchedTaskIds: [tasks[0].id], slice: { ...update.slice, tasks: [{ ...tasks[0], title: "Enriched" }] } } });
    expect(store.state().tasks[0].title).toBe("Enriched");
    expect(store.state().tasks[1]).toBe(held.tasks[1]);
    expect(store.version("project:p")).toBe("37");
    s.receipt();
    await pending;
  } finally { dispose(); vi.restoreAllMocks(); }
});
