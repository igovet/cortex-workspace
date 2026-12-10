import { render } from "solid-js/web";
import { afterEach, expect, it, vi } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID, type Activity, type Worker } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { clearWholeSteps } from "../src/feed";
import { displayStep, editCounts, STEP_PREFIX, stepHasContent } from "../src/tool-names";
import { flush, projection, scriptedPort, withTask } from "./support";

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); document.body.innerHTML = ""; localStorage.clear(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
const live = (activity: Activity[]): Worker => ({ id: "w", taskId: "t", executionId: "e", role: "frontend-dev", status: "working", lane: "execution", goal: "Build", now: null, waitsFor: null, scope: [], route: null, attempt: null, elapsedMs: null, runningSince: null, context: null, usage: null, result: null, activity });

it("reads a compact step whole when it is opened, once per row, and says when it cannot", async () => {
  clearWholeSteps();
  const state = withTask(emptyWorkspace(), "Compact steps");
  state.tasks[0].status = "working"; state.tasks[0].process = "live";
  const stub = (rowSeq: number) => ({ title: "mcp__cortex__run_checks", callId: `c${rowSeq}`, kind: "other", status: "completed", lazy: true, rowSeq });
  state.workers = [live([
    { sequence: 1, kind: "tool", text: "Run checks", at: null, args: JSON.stringify(stub(5)) },
    { sequence: 2, kind: "tool", text: "Run checks", at: null, args: JSON.stringify(stub(6)) },
  ])];
  state.machines[0].connection = "connected";
  const reads: [string, string, number][] = [];
  const readStepText = vi.fn(async (projectId: string, taskId: string, rowSeq: number) => {
    reads.push([projectId, taskId, rowSeq]);
    if (rowSeq === 6) throw new Error("gone");
    return STEP_PREFIX + JSON.stringify({ title: "mcp__cortex__run_checks", callId: "c5", kind: "other", status: "completed", input: '{"scope":"all"}', output: "FULL OUTPUT OF THE CHECKS" });
  });
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  p.port.readStepText = readStepText;
  p.port.readWorkerActivity = async () => ({ activity: state.workers[0].activity });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t/workers/w`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  document.querySelector<HTMLButtonElement>("button.fold")!.click();
  await settle();
  const rows = [...document.querySelectorAll<HTMLButtonElement>("button.step-row")];
  expect(rows).toHaveLength(2);
  expect(readStepText).not.toHaveBeenCalled();
  rows[0].click(); await settle();
  expect(rows[0].closest(".step")!.textContent).toContain("FULL OUTPUT OF THE CHECKS");
  rows[0].click(); await settle(); rows[0].click(); await settle();
  expect(readStepText).toHaveBeenCalledTimes(1);
  expect(reads[0][1]).toBe("t");
  expect(reads[0][2]).toBe(5);
  rows[1].click(); await settle();
  expect(rows[1].closest(".step")!.textContent).toContain("could not be loaded");
});

it("reads a compact step's marks and the changed-line counts of an edit", () => {
  const step = displayStep(STEP_PREFIX + JSON.stringify({ title: "Edit", callId: "c", kind: "edit", path: "a.ts", lazy: true, rowSeq: 12, editAdd: 3, editDel: 2 }))!;
  expect(step.lazy).toBe(true);
  expect(step.rowSeq).toBe(12);
  expect(stepHasContent(step)).toBe(true);
  expect(editCounts(step)).toEqual({ add: 3, del: 2, lines: [] });
  expect(displayStep(STEP_PREFIX + JSON.stringify({ title: "x", lazy: true }))?.lazy).toBeUndefined();
});
