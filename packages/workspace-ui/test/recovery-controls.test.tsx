import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID, mapTask, overlayTask, type WorkspaceState } from "@cortex/workspace-domain";
import type { Task as WireTask } from "@cortex/workspace-contract";
import { Workspace } from "../src";
import { buildIndex, cardFact, rowIcon, sideWord } from "../src/selectors";
import { resumeState, sessionModel, stateChip } from "../src/session-model";
import { flush, projection, scriptedPort, wireTask, withTask } from "./support";

/**
 * Every paused, recovering, held or ended task state reads the same everywhere and offers the one existing action that applies
 * (Resume for a pause, Continue for a held interruption), or says exactly why none does. Terminal and unknown states never
 * offer Resume or Continue. The states are built from the service's wire projection, as the real port maps it.
 */
let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); document.body.innerHTML = ""; });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };

const continuation = { policy: "automatic_continuation" as const, continuationCount: 1, lastContinuationReason: null, pause: null };
const WIRE: Record<string, Partial<WireTask>> = {
  paused: { phase: "paused", runtimeState: "PAUSED", executionState: "paused" },
  interrupted: { phase: "recovery", runtimeState: "RECOVERING", executionState: "recovering", waitReason: "turn_interrupted" },
  recovering: { phase: "recovery", runtimeState: "RECOVERING", executionState: "recovering", waitReason: "automatic_continuation_pending", automaticContinuation: continuation },
  exitUnconfirmed: { phase: "recovery", runtimeState: "RECOVERING", executionState: "recovering", waitReason: null, warnings: ["process_exit_unconfirmed"] },
  exitPending: { phase: "recovery", runtimeState: "RECOVERING", executionState: "recovering", waitReason: null, warnings: ["process_exit_pending"] },
  // A recorded interruption whose process exit is not confirmed (or still being confirmed): it is live, but waits for evidence.
  interruptedExitUnconfirmed: { phase: "recovery", runtimeState: "RECOVERING", executionState: "recovering", waitReason: "turn_interrupted", warnings: ["process_exit_unconfirmed"] },
  interruptedExitPending: { phase: "recovery", runtimeState: "RECOVERING", executionState: "recovering", waitReason: "turn_interrupted", warnings: ["process_exit_pending"] },
  pausedExitUnconfirmed: { phase: "paused", runtimeState: "PAUSED", executionState: "paused", warnings: ["process_exit_unconfirmed"] },
  cancelled: { phase: "stopped", runtimeState: "CANCELLED", executionState: "stopped" },
  failed: { phase: "failed", runtimeState: "FAILED", executionState: "failed" },
  unknown: { phase: "recovery", runtimeState: "RECOVERING", executionState: "unknown", warnings: ["contradictory_evidence"] },
  running: { phase: "execution", runtimeState: "EXECUTING", executionState: "running" },
};
type Shape = keyof typeof WIRE;
function world(shape: Shape): WorkspaceState {
  const s = withTask(emptyWorkspace(), "Work");
  s.machines[0].connection = "connected";
  const task = mapTask(wireTask({ taskId: "t", title: "Work", titleAvailability: "generated", description: "Work", executionId: "e", ...WIRE[shape] }), { projectId: "p" });
  return { ...s, tasks: [task] };
}
const state = (s: WorkspaceState) => resumeState(buildIndex(s, 0).byId.get("t")!);

async function mount(s: WorkspaceState, path = `/m/${LOCAL_MACHINE_ID}/t/t`, configure?: (port: ReturnType<typeof scriptedPort>["port"]) => void) {
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  configure?.(p.port);
  history.replaceState(null, "", path);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", s)); await settle();
  return p;
}
const $ = <T extends Element = HTMLElement>(q: string) => document.querySelector<T>(q);
const buttons = (root: ParentNode = document) => [...root.querySelectorAll<HTMLElement>("button, a.btn")];
const band = () => buttons($(".tb-actions") ?? document.createElement("div")).map(b => b.textContent?.trim() ?? "");
const strip = () => $(".l-task .l-strip")?.textContent ?? "";
const composerAction = () => [...$('[aria-label="Task composer"] .c-bar')!.querySelectorAll<HTMLButtonElement>("button")].at(-1)!;
const menuItems = async () => {
  buttons().find(b => b.getAttribute("aria-label") === "Task actions")!.click(); await settle();
  return [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')];
};
const menuItem = (items: HTMLElement[], label: string) => items.find(e => e.textContent?.trim().startsWith(label));
const inspectorState = () => [...document.querySelectorAll(".ins-sec")].find(s => s.querySelector(".ins-h")?.textContent === "State")?.textContent ?? "";
/** Every place a recovery's guidance is written: the status strip, the inspector's State and the title band. */
const guidance = () => `${strip()} ${inspectorState()} ${$(".tb-actions")?.textContent ?? ""}`;

describe("the one state-to-action rule", () => {
  it.each([
    ["technical_consultation_pending", "Waiting for the coordinator's recovery decision"],
    ["technical_consultation_unavailable", "Waiting for an available coordinator recovery decision"],
  ] as const)("shows %s as a runtime wait without an owner decision", async (reason, label) => {
    const s = world("recovering");
    s.tasks[0] = { ...s.tasks[0], automaticContinuation: { ...continuation, lastContinuationReason: reason } };
    const index = buildIndex(s, 0);
    expect(index.byId.get("t")?.automaticFact).toMatchObject({ text: label, icon: "hourglass" });
    expect(sessionModel(index, "t")?.open).toHaveLength(0);
    await mount(s);
    expect(document.querySelector('[aria-label="Pending decisions"]')).toBeNull();
  });

  it("maps each confirmed paused, recovery, wait and ending state to its kind and its single action", () => {
    expect(state(world("paused"))).toMatchObject({ kind: "paused", action: "continue_task", text: "Paused by you" });
    expect(state(world("interrupted"))).toMatchObject({ kind: "held", action: "retry_task", text: "Interrupted" });
    expect(state(world("recovering"))).toMatchObject({ kind: "automatic", action: null, text: "Recovering automatically" });
    expect(state(world("recovering"))!.why).toMatch(/by itself/);
    expect(state(world("exitUnconfirmed"))).toMatchObject({ kind: "evidence", action: null, text: "Waiting for exit evidence" });
    expect(state(world("exitPending"))).toMatchObject({ kind: "evidence", action: null });
    // The runtime refuses Resume while shutdown is unconfirmed, so a paused task with that warning does not offer it.
    expect(state(world("pausedExitUnconfirmed"))).toMatchObject({ kind: "evidence", action: null });
    // A recorded interruption whose process exit is not confirmed waits for that evidence, not for the owner.
    expect(state(world("interruptedExitUnconfirmed"))).toMatchObject({ kind: "evidence", action: null, text: "Waiting for exit evidence" });
    expect(state(world("interruptedExitPending"))).toMatchObject({ kind: "evidence", action: null, text: "Waiting for processes to stop" });
    expect(state(world("running"))).toBeNull();
  });

  it("never offers Resume or Continue on a terminal or unknown state, and says why", () => {
    for (const shape of ["cancelled", "failed", "unknown"] as const) {
      const r = state(world(shape))!;
      expect(r.action, shape).toBeNull();
      expect(r.why, shape).not.toBe("");
    }
    expect(state(world("cancelled"))).toMatchObject({ kind: "final", text: "Run cancelled" });
    expect(state(world("cancelled"))!.why).toMatch(/final and cannot be resumed/);
    expect(state(world("failed"))).toMatchObject({ kind: "final", text: "Run failed" });
    expect(state(world("unknown"))).toMatchObject({ kind: "unknown" });
    const offline = world("paused"); offline.machines[0].connection = "disconnected";
    expect(state(offline)).toMatchObject({ kind: "unknown", action: null });
    const closed = world("cancelled"); Object.assign(closed.tasks[0], { status: "done", closedAs: "as_is" });
    expect(state(closed)).toMatchObject({ kind: "final", action: null });
  });
});

describe("the file-wait display", () => {
  const running = { ...WIRE.running, executionId: "e" };
  const releaseTarget = "src/lib.rs, test/a.js and 2 more";
  const message = "Waiting for the task “Old description” to release " + releaseTarget;
  const waiting = () => mapTask(wireTask({ ...running, taskId: "t", title: "Work", waitReason: message,
    filesWait: { holderTaskId: "holder", releaseTarget, paths: ["src/lib.rs", "test/a.js", "c.rs", "d.rs"] }, warnings: ["waiting_for_files"] }), { projectId: "p" });
  const holder = () => mapTask(wireTask({ ...running, executionId: "h", taskId: "holder",
    description: "old description. More prose." }), { projectId: "p" });

  it("uses the actual board title, including generated and owner titles and the normal no-title label", () => {
    const s = world("running");
    const card = () => buildIndex(s, 0).byId.get("t")!;
    for (const overlay of [undefined, { title: "Generated title", titleState: "generated" }, { title: "Название владельца", titleState: "user" }] as const) {
      s.tasks = [waiting(), overlayTask(holder(), overlay, "")];
      const index = buildIndex(s, 0);
      expect(index.byId.get("holder")!.task.title).toBe(overlay?.title ?? "Old description");
      expect(card().fact).toMatchObject({
        text: `Waiting for the task “${s.tasks[1].title}” to release ${releaseTarget}`, icon: "hourglass",
      });
      expect(card().column).toBe("work");
    }
    s.tasks = [waiting()];
    expect(card().fact.text).toBe(message);
    // A finished overlay can arrive before the next runtime read clears the old warning.
    s.tasks = [{ ...waiting(), status: "done", process: "stopped" }];
    expect(card().filesWait).toBeUndefined();
  });

  it("describes a transfer reservation without claiming the holder writes the files", () => {
    const s = world("running");
    const integrating = mapTask(wireTask({ ...running, taskId: "t", title: "Work",
      waitReason: "Waiting for «old description» to finish writing 2 files",
      filesWait: { holderTaskId: "holder", releaseTarget: "2 files", paths: ["README.md", "docs/a.md"] },
      warnings: ["waiting_for_files", "waiting_for_integration", "execution_activity_unconfirmed"] }), { projectId: "p" });
    s.tasks = [integrating, overlayTask(holder(), { title: "Android pairing", titleState: "user" }, "")];
    const card = buildIndex(s, 0).byId.get("t")!;
    expect(card.fact).toMatchObject({ text: "Waiting for «Android pairing» to release access to 2 files", icon: "hourglass" });
    expect(card.filesWait?.paths).toEqual(["README.md", "docs/a.md"]);
    s.tasks = [integrating];
    expect(buildIndex(s, 0).byId.get("t")!.fact.text).toBe("Waiting for access to transfer 2 files");
  });

  it("shows the current file wait on the Working card after automatic continuation", () => {
    const s = world("running");
    const own = overlayTask(holder(), { title: "Current holder title", titleState: "user" }, "");
    const retry = { ...continuation, lastContinuationReason: "review_incomplete" };
    s.tasks = [{ ...waiting(), automaticContinuation: retry }, own];
    const card = () => buildIndex(s, 0).byId.get("t")!;
    expect(card().column).toBe("work");
    expect(cardFact(card())).toMatchObject({
      text: `Waiting for the task “${own.title}” to release ${releaseTarget}`, icon: "hourglass",
    });
    expect(rowIcon(card())).toBe("hourglass");
    expect(sideWord(card())).toBe("Waiting");
    expect(stateChip(sessionModel(buildIndex(s, 0), "t")!)).toMatchObject({ icon: "hourglass" });
    s.tasks = [{ ...world("running").tasks[0], automaticContinuation: retry }, own];
    expect(cardFact(card()).text).toMatch(/^Automatic continuation:/);
    expect(rowIcon(card())).toBe("loader");
    expect(sideWord(card())).toBe("Working");
  });

  it.each([
    ["review_checkout_wait", "Independent review"],
    ["verification_checkout_wait", "Verification"],
  ] as const)("names the checkout stage for %s and clears it after release", async (warning, stage) => {
    const s = world("running");
    const task = waiting();
    task.warnings = [...task.warnings!, warning];
    task.filesWait!.holder!.paths = [""];
    task.filesWait!.holder!.releaseTarget = "the shared project folder";
    s.tasks = [task, holder()];
    const port = await mount(s);
    const notice = () => $(".timeline .ws-file-wait");
    expect(notice()?.textContent).toContain(stage + " is waiting for checkout access");
    expect(notice()?.querySelector("a")?.getAttribute("href")).toContain("/t/holder");
    expect(cardFact(buildIndex(s, 0).byId.get("t")!).text).toContain(stage + " is waiting");
    port.emit(projection("2", { ...s, tasks: [world("running").tasks[0], s.tasks[1]] }));
    await settle(); await new Promise(r => setTimeout(r, 700)); await settle();
    expect(notice()).toBeNull();
  });

  it("keeps concurrent work visible on the card after automatic continuation", () => {
    const s = world("running"), task = waiting();
    task.automaticContinuation = { ...continuation, lastContinuationReason: "review_incomplete" };
    task.filesWait!.workContinues = true;
    s.tasks = [task, holder()];
    const view = buildIndex(s, 0).byId.get("t")!;
    expect(sideWord(view)).toBe("Working");
    expect(cardFact(view).text).toMatch(/^Work continues/);
  });

  it("keeps an automatic recovery file wait live rather than treating it as an interruption", () => {
    const s = world("recovering");
    s.tasks = [mapTask(wireTask({ ...WIRE.recovering, taskId: "t", executionId: "e", waitReason: message,
      filesWait: { holderTaskId: "holder", releaseTarget }, warnings: ["waiting_for_files"] }), { projectId: "p" }), holder()];
    const view = buildIndex(s, 0).byId.get("t")!;
    expect(view.task.status).toBe("working");
    expect(view.task.process).toBe("live");
    expect(rowIcon(view)).toBe("hourglass");
    expect(sideWord(view)).toBe("Waiting");
    expect(stateChip(sessionModel(buildIndex(s, 0), "t")!).icon).toBe("hourglass");
  });

  it("shows an unclamped linked wait in the opened task, then removes it on the next confirmed read", async () => {
    const s = world("running");
    const title = "Название владельца";
    s.tasks = [waiting(), overlayTask(holder(), { title, titleState: "user" }, "")];
    const port = await mount(s);
    const notice = () => document.querySelector(".timeline .ws-waiting");
    expect(notice()?.textContent).toContain(`The task “${title}” has reserved access to these paths. Work resumes automatically when access is available.`);
    expect(notice()?.querySelector("summary")?.textContent).toBe("Show 3 more paths");
    expect(notice()?.querySelector("details")?.open).toBe(false);
    expect(notice()?.querySelector(".ws-file-wait-path")?.textContent).toBe("src/lib.rs");
    expect(notice()?.querySelectorAll("li")).toHaveLength(0);
    const details = notice()?.querySelector("details")!;
    details.open = true;
    details.dispatchEvent(new Event("toggle"));
    expect([...notice()!.querySelectorAll("li")].map(row => row.textContent)).toEqual(["test/a.js", "c.rs", "d.rs"]);
    expect(document.querySelector(".l-task .l-strip")?.textContent ?? "").not.toContain("to release");
    const link = notice()?.querySelector("a");
    expect(link?.textContent).toBe(title);
    expect(link?.getAttribute("href")).toContain("/t/holder");

    const resumed = { ...s, tasks: [world("running").tasks[0], s.tasks[1]] };
    port.emit(projection("2", resumed)); await settle(); await new Promise(r => setTimeout(r, 700)); await settle();
    expect(notice()).toBeNull();
  });

  it("links the sprint queue to its holder without presenting the waiting step’s scope as held files", async () => {
    const s = world("running");
    const queued = mapTask(wireTask({ ...running, taskId: "t", title: "Work", warnings: ["waiting_for_sprint_turn"],
      waitReason: "Waiting for a turn in the sprint queue",
      filesWait: { holderTaskId: "holder", releaseTarget: "the shared sprint checkout", paths: ["a.rs", "b.rs"] } }), { projectId: "p" });
    s.tasks = [queued, holder()];
    const text = `Waiting for the task “${s.tasks[1].title}” in the sprint queue`;
    expect(cardFact(buildIndex(s, 0).byId.get("t")!).text).toBe(text);
    const port = await mount(s);
    const notice = () => $(".timeline .ws-waiting");
    expect(notice()?.textContent).toBe(text);
    expect(notice()?.querySelector("a")?.getAttribute("href")).toContain("/t/holder");
    expect(notice()?.querySelector(".ws-file-wait-path")).toBeNull();
    port.emit(projection("2", { ...s, tasks: [world("running").tasks[0], s.tasks[1]] })); await settle(); await new Promise(r => setTimeout(r, 700)); await settle();
    expect(notice()).toBeNull();
  });

  it("shows a verified single file without disclosure and opens it in the waiting worktree", async () => {
    const s = world("running");
    const task = waiting();
    task.filesWait!.holder!.paths = ["src/lib.rs"];
    task.checkout = { kind: "worktree", id: "p:waiting", path: "/worktrees/waiting", branch: "waiting" };
    s.tasks = [task, holder()];
    s.repos = [{ projectId: "p", remote: "", tree: [], sources: {}, commits: [], branches: [], fetchedAt: null, checkouts: [
      { id: "p:waiting", projectId: "p", kind: "worktree", path: "/worktrees/waiting", branch: "waiting", taskId: "t", label: null,
        base: "main", ahead: 0, behind: 0, behindOf: {}, files: [], draft: "", sources: {}, updateConflict: null },
    ] }];
    const lookups: string[] = [];
    await mount(s, undefined, port => {
      port.listFolders = async (checkout, request) => {
        lookups.push(checkout);
        return { overview: null, folders: request.dirs.map(dir => ({ dir, more: 0, exact: true,
          entries: dir === "src" ? [{ name: "lib.rs", dir: false, ignored: false }] : [] })) };
      };
      port.readFile = async () => ({ text: "pub fn fixture() {}", revision: "r" });
    });
    const notice = $(".timeline .ws-waiting")!;
    expect(notice.querySelector("details")).toBeNull();
    const file = notice.querySelector<HTMLAnchorElement>("a.ws-file-wait-link")!;
    expect(file.textContent).toBe("src/lib.rs");
    expect(notice.querySelector("a:not(.ws-file-wait-link)")?.getAttribute("href")).toContain("/t/holder");
    file.click();
    await settle();
    expect([...new Set(lookups)]).toEqual(["p:waiting"]);
    expect(location.pathname).toBe(`/m/${LOCAL_MACHINE_ID}/t/t/code`);
    expect(new URLSearchParams(location.search).get("file")).toBe("src/lib.rs");
  });

  it("keeps the file wait and its verified link through repeated navigation", async () => {
    const s = world("running");
    const task = waiting();
    task.filesWait!.holder!.paths = ["src/lib.rs"];
    task.checkout = { kind: "worktree", id: "p:waiting", path: "/worktrees/waiting", branch: "waiting" };
    s.tasks = [task, holder()];
    s.repos = [{ projectId: "p", remote: "", tree: [], sources: {}, commits: [], branches: [], fetchedAt: null, checkouts: [
      { id: "p:waiting", projectId: "p", kind: "worktree", path: "/worktrees/waiting", branch: "waiting", taskId: "t", label: null,
        base: "main", ahead: 0, behind: 0, behindOf: {}, files: [], draft: "", sources: {}, updateConflict: null },
    ] }];
    let lookups = 0;
    await mount(s, undefined, port => {
      port.listFolders = async (_checkout, request) => { lookups++; return { overview: null, folders: request.dirs.map(dir => ({ dir, more: 0, exact: true,
        entries: dir === "src" ? [{ name: "lib.rs", dir: false, ignored: false }] : [] })) }; };
      port.readFile = async () => ({ text: "pub fn fixture() {}", revision: "r" });
    });
    const route = (path: string) => { history.pushState(null, "", `/m/${LOCAL_MACHINE_ID}${path}`); window.dispatchEvent(new PopStateEvent("popstate")); };
    const notice = () => $(".timeline .ws-waiting");
    const link = () => notice()?.querySelector<HTMLAnchorElement>("a.ws-file-wait-link");
    for (let round = 0; round < 3; round++) {
      // The wait is a real one and stays readable, with its verified link, after each round trip; every visit verifies
      // the file again instead of carrying the last answer over.
      expect(link()?.textContent, String(round)).toBe("src/lib.rs");
      expect(notice()?.textContent).toContain("Work resumes automatically when access is available.");
      const before = lookups;
      route("/t/holder"); await settle();
      route("/t/t"); await settle();
      expect(lookups, String(round)).toBeGreaterThan(before);
    }
    expect(link()?.textContent).toBe("src/lib.rs");
    expect(document.querySelector(".timeline [aria-busy='true']")).toBeNull();
    expect(document.querySelector(".ws-first-notice")).toBeNull();
  });

  it.each(["/p", ""])("names the project-folder scope %j without a file link", async path => {
    const s = world("running");
    const task = waiting();
    task.filesWait!.holder!.paths = [path];
    s.tasks = [task, holder()];
    await mount(s);
    const notice = $(".timeline .ws-waiting")!;
    expect(notice.querySelector(".ws-file-wait-path")?.textContent).toBe("Project folder: /p");
    expect(notice.querySelector("a.ws-file-wait-link")).toBeNull();
    expect(notice.querySelector("details")).toBeNull();
  });

  it("displays wildcard scopes as text", async () => {
    const s = world("running");
    const task = waiting();
    task.filesWait!.holder!.paths = ["src/**"];
    s.tasks = [task, holder()];
    await mount(s);
    const notice = $(".timeline .ws-waiting")!;
    expect(notice.querySelector(".ws-file-wait-path")?.textContent).toBe("src/**");
    expect(notice.querySelector("a.ws-file-wait-link")).toBeNull();
    expect(notice.querySelector("details")).toBeNull();
  });

  it("links the holder in a legacy file wait without structured paths", async () => {
    const s = world("running");
    const legacy = waiting();
    legacy.filesWait!.holder!.paths = undefined;
    s.tasks = [legacy, holder()];
    await mount(s);
    const notice = document.querySelector(".timeline .ws-waiting");
    expect(notice?.textContent).toBe(`Waiting for the task “Old description” to release ${releaseTarget}`);
    expect(notice?.querySelector("a")?.getAttribute("href")).toContain("/t/holder");
    expect(notice?.querySelector("details")).toBeNull();
  });

  it("keeps the file list when the holder cannot be linked", async () => {
    const s = world("running");
    s.tasks = [waiting(), { ...holder(), planningSprintId: "s" }];
    const port = await mount(s);
    const notice = () => document.querySelector(".timeline .ws-waiting");
    expect(notice()?.textContent).toContain("The task “Old description” has reserved access to these paths");
    expect(notice()?.querySelector("a")).toBeNull();
    expect(notice()?.querySelector("summary")?.textContent).toBe("Show 3 more paths");
    port.emit(projection("2", { ...s, tasks: [waiting()] })); await settle();
    expect(notice()?.textContent).toContain("Another task has reserved access to these paths");
    expect(notice()?.querySelector("summary")?.textContent).toBe("Show 3 more paths");
  });

  it("shows a Code edit wait as plain text without a task link", async () => {
    const s = world("running");
    const reason = "Waiting for you to finish editing src/lib.rs in Code";
    s.tasks = [mapTask(wireTask({ ...running, taskId: "t", waitReason: reason,
      warnings: ["waiting_for_files"] }), { projectId: "p" })];
    await mount(s);
    const line = [...document.querySelectorAll(".timeline .ws-waiting")].find(el => el.textContent === reason);
    expect(line).toBeDefined();
    expect(line?.querySelector("a")).toBeNull();
  });
});

describe("the task page", () => {
  it("a pause offers Resume in the composer, and Resume in the menu, never Continue", async () => {
    const p = await mount(world("paused"));
    expect(composerAction().getAttribute("aria-label")).toBe("Resume");
    expect(band()).not.toContain("Continue");
    const items = await menuItems();
    expect(menuItem(items, "Resume")!.getAttribute("aria-disabled")).toBeNull();
    expect(menuItem(items, "Continue")).toBeUndefined();
    composerAction().click(); await settle();
    expect(p.commands.map(c => c.payload.type)).toEqual(["continue_task"]);
  });

  it("a task Automatic paused offers no plain Resume the service would refuse: Automatic continues it, a message steers it", async () => {
    const s = world("paused");
    s.tasks[0] = { ...s.tasks[0], automaticContinuation: { ...continuation, pause: { eventId: "ev", kind: "obstacle", reason: "something_unclassified" } } };
    expect(sessionModel(buildIndex(s, 0), "t")!.mode).toBe("automatic");
    const p = await mount(s);
    expect(composerAction().getAttribute("aria-label")).not.toBe("Resume");
    expect(p.commands.map(c => c.payload.type)).not.toContain("continue_task");
  });

  it("a held interruption waits for you: Continue at the end of the conversation and in the menu, the strip names it, no Resume", async () => {
    const p = await mount(world("interrupted"));
    expect(strip()).toContain("waits for you");
    expect(document.querySelector(".timeline .ws-working")).toBeNull();
    expect(strip()).toContain("or use Continue");
    expect(buttons($(".conversation-actions")!).some(b => b.textContent?.trim() === "Continue")).toBe(true);
    expect(composerAction().getAttribute("aria-label")).not.toBe("Resume");
    const items = await menuItems();
    expect(menuItem(items, "Continue")!.getAttribute("aria-disabled")).toBeNull();
    expect(menuItem(items, "Resume")).toBeUndefined();
    // Work details names the same action.
    $('.titlebar button[aria-label="Work panel"]')!.click(); await settle();
    expect(inspectorState()).toContain("Continue lets the coordinator decide the next step");
    buttons($(".conversation-actions")!).find(b => b.textContent?.trim() === "Continue")!.click(); await settle();
    expect(p.commands.map(c => c.payload.type)).toEqual(["retry_task"]);
  });

  for (const [shape, why] of [["interruptedExitUnconfirmed", "did not confirm that it stopped"], ["interruptedExitPending", "confirming that this task's processes stopped"]] as const) {
    it(`a recorded interruption still waiting for exit evidence (${shape}) gives the reason and never suggests Continue or a message`, async () => {
      // The task is live (a recorded interruption), which is where the strip used to say it waits for the owner.
      expect(sessionModel(buildIndex(world(shape), 0), "t")!.mode).toBe("live");
      const p = await mount(world(shape));
      expect(strip()).toContain(why);
      $('.titlebar button[aria-label="Work panel"]')!.click(); await settle();
      expect(inspectorState()).toContain(why);
      // No text anywhere tells the owner the turn waits for them or to use an action that is not offered.
      expect(guidance()).not.toMatch(/waits for you|Waiting for you|Send a message to continue|use Continue|Continue lets/);
      expect(band()).not.toContain("Continue");
      expect(band()).not.toContain("Resume");
      const items = await menuItems();
      expect(menuItem(items, "Continue")).toBeUndefined();
      expect(menuItem(items, "Resume")).toBeUndefined();
      expect(p.commands).toHaveLength(0);
    });
  }

  it("an automatic recovery says it continues by itself and offers no Resume or Continue", async () => {
    const p = await mount(world("recovering"));
    expect(strip()).toContain("Recovering automatically");
    // Neither the strip nor the inspector suggests Continue or a message to continue.
    expect(guidance()).not.toMatch(/waits for you|Waiting for you|Send a message to continue|use Continue|Continue lets/);
    expect(band()).not.toContain("Continue");
    expect(band()).not.toContain("Resume");
    const items = await menuItems();
    expect(menuItem(items, "Continue")).toBeUndefined();
    expect(menuItem(items, "Resume")).toBeUndefined();
    expect(p.commands).toHaveLength(0);
  });

  it("a process whose exit is not confirmed offers no Resume or Continue and explains why", async () => {
    const p = await mount(world("exitUnconfirmed"));
    expect(document.body.textContent).toContain("did not confirm that it stopped");
    expect(guidance()).not.toMatch(/waits for you|Send a message to continue|use Continue|Continue lets/);
    expect(band()).not.toContain("Continue");
    expect(band()).not.toContain("Resume");
    expect(p.commands).toHaveLength(0);
  });

  it("a pause whose process exit is not confirmed keeps Resume off with the reason", async () => {
    const p = await mount(world("pausedExitUnconfirmed"));
    expect(strip()).toContain("Waiting for exit evidence");
    const resume = composerAction();
    expect(resume.getAttribute("aria-label")).toBe("Resume");
    expect(resume.getAttribute("aria-disabled")).toBe("true");
    resume.click(); await settle();
    const items = await menuItems();
    expect(menuItem(items, "Resume")).toBeUndefined();
    expect(p.commands).toHaveLength(0);
  });

  for (const shape of ["cancelled", "failed"] as const) {
    it(`a ${shape} run is final: the strip says it cannot be resumed and nothing offers Resume or Continue`, async () => {
      const p = await mount(world(shape));
      expect(strip()).toContain("cannot be resumed");
      expect(band()).not.toContain("Continue");
      expect(band()).not.toContain("Resume");
      const items = await menuItems();
      expect(menuItem(items, "Continue")).toBeUndefined();
      expect(menuItem(items, "Resume")).toBeUndefined();
      expect(p.commands).toHaveLength(0);
    });
  }
});

describe("returning a closed task for rework", () => {
  const closed = (warning = false) => {
    const s = world("cancelled");
    Object.assign(s.tasks[0], { status: "done", closedAs: "as_is", reworkAvailable: true, reworkVersion: "18",
      reworkExecutionId: "e", reworkOwnerEpoch: "2", reworkWarnings: warning ? ["dependents_started"] : [],
      result: { version: 3, digest: "old", checks: [], summary: "Old result" } });
    return s;
  };
  const field = () => $<HTMLTextAreaElement>('[aria-label="Task composer"] textarea')!;
  const type = (text: string) => { field().value = text; field().dispatchEvent(new Event("input", { bubbles: true })); };
  const titleAction = () => buttons($(".tb-actions")!).find(b => b.textContent?.trim() === "Return for rework");
  it("sends an ordinary follow-up from Done without a separate reopen action", async () => {
    const p = await mount(closed());
    expect(field().disabled).toBe(false);
    type("Continue with the migration");
    field().dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    await settle();
    expect(p.commands.map(command => command.payload)).toEqual([{
      type: "rework_task", taskId: "t", expectedVersion: "18", executionId: "e", ownerEpoch: "2",
      text: "Continue with the migration", attachments: [],
    }]);
  });

  it("keeps the task composer available beside Changes and lets the next result come from the projection", async () => {
    const p = await mount(closed(), `/m/${LOCAL_MACHINE_ID}/t/t/changes`);
    expect($('.work-dock:not([hidden])')).toBeTruthy();
    field().focus();
    expect(document.activeElement).toBe(field());
    expect($('[aria-label="Task composer"]')?.textContent).toContain("Sending reopens this task for rework");
    expect(composerAction().getAttribute("aria-label")).toBe("Send and reopen");
    type("   "); composerAction().click(); await settle();
    expect(p.commands).toHaveLength(0);
    type("Correct the race"); composerAction().click(); await settle();
    expect(p.commands.map(c => c.payload)).toEqual([{ type: "rework_task", taskId: "t", expectedVersion: "18", executionId: "e", ownerEpoch: "2", text: "Correct the race", attachments: [] }]);
    p.receipt(); await settle();
    const working = world("running"); p.emit(projection("2", working)); await settle();
    expect(field().value).toBe("");
    expect(titleAction()).toBeUndefined();
    expect(buildIndex(working, 0).byId.get("t")?.column).toBe("work");
    expect(buttons().some(b => b.textContent?.trim() === "Accept")).toBe(false);
    expect(document.body.textContent).not.toContain("Old result");
    const next = world("running");
    Object.assign(next.tasks[0], { status: "review", process: "stopped", result: { version: 4, digest: "new", checks: [], summary: "Corrected the race" } });
    p.emit(projection("3", next)); await settle();
    expect(document.body.textContent).toContain("Corrected the race");
    expect(document.body.textContent).toContain("v4");
  });

  it("warns about started dependents; Cancel keeps the text and the refusal leaves it editable", async () => {
    const p = await mount(closed(true));
    menuItem(await menuItems(), "Return for rework")!.click(); await settle();
    type("Fix the old result");
    composerAction().click(); await settle();
    const dialog = () => $("dialog[open]")!;
    expect(dialog().textContent).toContain("Dependent sprint tasks already started using the old result");
    buttons(dialog()).find(b => b.textContent === "Cancel")!.click(); await settle();
    expect(p.commands).toHaveLength(0);
    expect(field().value).toBe("Fix the old result");
    composerAction().click(); await settle();
    buttons(dialog()).find(b => b.textContent === "Send and reopen")!.click(); await settle();
    expect(p.commands).toHaveLength(1);
    p.receipt(false, undefined, "stale_version", "The task changed. Refresh it before sending."); await settle();
    expect($(".mc-effect[role=alert]")?.textContent).toBe("The task changed. Refresh it before sending.");
    expect(field().value).toBe("Fix the old result");
    expect(field().disabled).toBe(false);
  });

  it.each(["board", "list"])("uses the same composer from the %s menu without dragging out of Done", async area => {
    await mount(closed(), `/m/${LOCAL_MACHINE_ID}/p/p/${area}`);
    if (area === "board") expect($<HTMLElement>('.card[data-task="t"]')?.draggable).toBe(false);
    $('[aria-label="Actions for Work"]')!.click(); await settle();
    menuItem([...document.querySelectorAll<HTMLElement>('[role="menuitem"]')], "Return for rework")!.click(); await settle();
    expect(document.activeElement).toBe(field());
  });

  it("offers rework for a closed-unverified projection, but not after archiving", async () => {
    const s = closed();
    Object.assign(s.tasks[0], { status: "closed_unverified", closedAs: "unconfirmed", process: "unknown" });
    const p = await mount(s);
    const chatAction = () => buttons($(".conversation-actions")!).find(b => b.textContent?.trim() === "Return for rework");
    expect(chatAction()).toBeDefined();
    p.emit(projection("2", { ...s, tasks: [{ ...s.tasks[0], status: "done", closedAs: "as_is", process: "stopped", archive: { at: 1 } as NonNullable<WorkspaceState["tasks"][number]["archive"]> }] }));
    await settle();
    expect(chatAction()).toBeUndefined();
    expect(menuItem(await menuItems(), "Return for rework")).toBeUndefined();
    expect(field().placeholder).toContain("Restore the task first.");
  });
});

describe("the board card", () => {
  const card = () => $(`.card[data-task="t"]`)!;
  const primary = () => [...card().querySelectorAll<HTMLButtonElement>("button")].map(b => b.textContent?.trim() ?? "");
  const board = `/m/${LOCAL_MACHINE_ID}/p/p/board`;

  it("offers Resume for a pause and Continue for a held interruption, each sending its existing command", async () => {
    let p = await mount(world("paused"), board);
    expect(primary()).toContain("Resume");
    [...card().querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.trim() === "Resume")!.click(); await settle();
    expect(p.commands.map(c => c.payload.type)).toEqual(["continue_task"]);
    dispose?.(); document.body.innerHTML = "";
    p = await mount(world("interrupted"), board);
    expect(primary()).toContain("Continue");
    expect(primary()).not.toContain("Answer");
    [...card().querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.trim() === "Continue")!.click(); await settle();
    expect(p.commands.map(c => c.payload.type)).toEqual(["retry_task"]);
  });

  for (const shape of ["cancelled", "failed", "unknown", "recovering", "exitUnconfirmed", "interruptedExitUnconfirmed", "interruptedExitPending"] as const) {
    it(`offers no Resume or Continue on a ${shape} task`, async () => {
      await mount(world(shape), board);
      expect(primary()).not.toContain("Resume");
      expect(primary()).not.toContain("Continue");
    });
  }
});
