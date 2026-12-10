import { expect, it } from "vitest";
import { applyNativeTaskDelta, nativeTaskAt, type NativeTaskDelta, type NativeTaskSnapshot } from "../src";
import type { Task } from "@cortex/workspace-contract";
const task = { taskId: "t", version: "1" } as Task;
const snapshot: NativeTaskSnapshot = { projectId: "p", generation: "g", highWatermark: "9007199254740993", version: "1", items: [task] };
const delta: NativeTaskDelta = { projectId: "p", batch: { generation: "g", streamKey: { scope: "project", project_id: "p" }, fromSequence: "9007199254740994", throughSequence: "9007199254740997",
  changes: [{ kind: "task", id: "t", baseVersion: "1", newVersion: "2", operation: { type: "remove" } }] } };
it("applies exact large decimal sequences without modifying the confirmed snapshot and ignores duplicates", () => {
  const next = applyNativeTaskDelta(snapshot, delta);
  expect(next.items).toEqual([]); expect(snapshot.items).toEqual([task]);
  expect(applyNativeTaskDelta(next, delta)).toBe(next);
});
it("fails closed on invalidation, a missing interval, cross-project stream, generation or entity base", () => {
  expect(() => applyNativeTaskDelta(snapshot, { ...delta, batch: {...delta.batch, changes:[{kind:"project",id:"p",baseVersion:"0",newVersion:"1",operation:{type:"invalidate"}}]} })).toThrow("resnapshot");
  expect(() => applyNativeTaskDelta(snapshot, { ...delta, projectId: "foreign" })).toThrow();
  expect(() => applyNativeTaskDelta(snapshot, { ...delta, batch: { ...delta.batch, generation: "other" } })).toThrow();
  expect(() => applyNativeTaskDelta(snapshot, { ...delta, batch: { ...delta.batch, fromSequence: "9007199254740995" } })).toThrow();
  expect(() => applyNativeTaskDelta(snapshot, { ...delta, batch: { ...delta.batch, changes: [{ ...delta.batch.changes[0], baseVersion: "0" }] } })).toThrow();
});
it("resolves sparse task entries across a long burst without changing previous snapshots", () => {
  const unrelated = {...task, taskId:"neighbor"};
  const first = {...snapshot, items:[task, unrelated]};
  let current = first;
  for (let version = 2; version <= 75; version++) {
    const sequence = String(BigInt(current.highWatermark) + 1n);
    const nextTask = {...task, version:String(version)};
    current = applyNativeTaskDelta(current, {...delta,batch:{...delta.batch,fromSequence:sequence,throughSequence:sequence,changes:[
      {kind:"task",id:"t",baseVersion:String(version-1),newVersion:String(version),
        operation:{type:"upsert",data:{kind:"task_projection",data:nextTask}}},
    ]}});
  }
  expect(nativeTaskAt(first, "t")).toBe(task);
  expect(nativeTaskAt(current, "neighbor")).toBe(unrelated);
  expect(current.items).toEqual([{...task,version:"75"},unrelated]);
});
