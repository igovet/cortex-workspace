import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID, type Task, type WorkspaceState } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { buildIndex, rowIcon, sideWord } from "../src/selectors";
import { plainPhase } from "../src/status-text";
import { draftTask, flush, projection, scriptedPort, withTask } from "./support";

/** A task the sidebar calls Working shows the working colour in every active phase; a wait, a pause or a failure keeps its own. */
let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
const TITLE = "Landing page";
const task = (patch: Partial<Task>): Task => ({ ...draftTask(), id: "t", title: TITLE, status: "working", process: "live", executionId: "e", ...patch });
const world = (...tasks: Task[]): WorkspaceState => {
  const s = withTask(emptyWorkspace(), "unused");
  s.machines[0].connection = "connected";
  return { ...s, tasks };
};
const view = (patch: Partial<Task>) => buildIndex(world(task(patch)), Date.now()).views[0];
const ACTIVE = ["planning", "execution", "review", "verification", "finalizing"];

describe("selector", () => {
  it("a working task keeps the working tone in every active phase, with the phase as its words", () => {
    for (const phase of ACTIVE) {
      const v = view({ observedPhase: phase });
      expect(v.fact.tone, phase).toBe("st-run");
      expect(v.fact.text, phase).toBe(plainPhase(phase));
      expect(sideWord(v), phase).toBe("Working");
      expect(rowIcon(v), phase).toBe("loader");
    }
    // Without an observed phase it already read as running.
    expect(view({}).fact.tone).toBe("st-run");
  });
  it("waits, pauses and other statuses are not painted as running", () => {
    expect(view({ observedPhase: "waiting" }).fact.tone).toBe("st-idle");
    const paused = view({ status: "paused", observedPhase: "paused" });
    expect(paused.fact).toMatchObject({ tone: "st-idle", icon: "pause" });
    expect(view({ status: "paused", observedPhase: "execution" }).fact.tone).toBe("st-idle");
    expect(view({ status: "needs_you", observedPhase: "execution" }).fact.tone).not.toBe("st-run");
    expect(view({ status: "failed", process: "stopped", observedPhase: undefined }).fact.tone).toBe("st-bad");
    expect(view({ observedPhase: "recovery" }).fact.tone).toBe("st-warn");
  });
});

it("uses the board's checkout wait even when a late worker read still shows activity", () => {
  const wait = task({ warnings: ["waiting_for_files"], filesWait: { message: "Waiting for files", workContinues: false } });
  const state = world(wait);
  state.workers = [{ id: "w", taskId: "t", executionId: "e", status: "working" } as WorkspaceState["workers"][number]];
  const current = () => buildIndex(state, Date.now()).views[0];
  expect(current().running).toBe(1);
  expect(current().fact.text).toBe("Waiting for files");
  expect(sideWord(current())).toBe("Waiting");
  // Hosts without the optional board field still use their last observed worker state.
  delete wait.filesWait!.workContinues;
  expect(sideWord(current())).toBe("Working");
});

async function show(state: WorkspaceState) {
  const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/p/p`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={s.port} />, root);
  await settle(); s.emit(projection("1", state)); await settle();
}
const row = (title: string) => [...document.querySelectorAll<HTMLAnchorElement>(".sidebar .task-row")].find(r => r.textContent?.includes(title));
const dot = (title: string) => row(title)?.querySelector(".sb-row-state > .i");

describe("rendered sidebar", () => {
  it("an Executing task reads Working with a green working mark, and the row stays a keyboard link", async () => {
    await show(world(task({ observedPhase: "execution" }), task({ id: "w", title: "Waiting task", observedPhase: "waiting" }),
      task({ id: "r", title: "Recovering task", observedPhase: "recovery", issue: "turn_interrupted" }),
      task({ id: "q", title: "Asking task", status: "needs_you", issue: "question: Which colour?" }), task({ id: "x", title: "Failed task", status: "failed", process: "stopped" })));
    const r = row(TITLE)!;
    expect(r.querySelector(".sig")?.textContent).toBe("Working");
    expect(dot(TITLE)?.classList.contains("st-run")).toBe(true);
    expect(dot(TITLE)?.classList.contains("st-idle")).toBe(false);
    // Genuine wait, question and failure cues are unchanged.
    expect(row("Waiting task")?.querySelector(".sig")?.textContent).toBe("Waiting");
    expect(dot("Waiting task")?.classList.contains("st-idle")).toBe(true);
    expect(row("Recovering task")?.querySelector(".sig")?.textContent).toBe("Interrupted");
    expect(dot("Recovering task")?.classList.contains("st-warn")).toBe(true);
    expect(dot("Asking task")?.classList.contains("st-warn")).toBe(true);
    expect(dot("Failed task")?.classList.contains("st-run")).toBe(false);
    // The row is still a focusable link with its name; nothing about keyboard reach changed.
    expect(r.getAttribute("href")).toContain("/t/t");
    r.focus();
    expect(document.activeElement).toBe(r);
    expect(r.getAttribute("aria-label")).toContain("Working");
  });
  it("a task that reads Working beside a concurrent wait keeps the green mark; an idle wait stays amber", async () => {
    const live = (id: string) => ({ id: `w-${id}`, taskId: id, executionId: "e", status: "working", node: "n" }) as unknown as WorkspaceState["workers"][number];
    const state = world(task({ id: "c", title: "Busy with wait", warnings: ["waiting_for_memory"] }), task({ id: "i", title: "Idle wait", warnings: ["waiting_for_memory"] }));
    state.workers = [live("c")];
    const busy = buildIndex(state, Date.now()).views.find(x => x.id === "c")!;
    expect(busy.running).toBe(1);
    expect(sideWord(busy)).toBe("Working");
    await show(state);
    expect(row("Busy with wait")!.querySelector(".sig")?.textContent).toBe("Working");
    expect(dot("Busy with wait")?.classList.contains("st-run")).toBe(true);
    expect(dot("Busy with wait")?.classList.contains("st-warn")).toBe(false);
    // With no running worker the wait is genuine and stays amber.
    expect(row("Idle wait")!.querySelector(".sig")?.textContent).not.toBe("Working");
    expect(dot("Idle wait")?.classList.contains("st-run")).toBe(false);
    expect(dot("Idle wait")?.classList.contains("st-warn")).toBe(true);
  });
});
