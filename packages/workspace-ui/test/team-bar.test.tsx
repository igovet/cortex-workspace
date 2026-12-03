import { render } from "solid-js/web";
import { afterEach, expect, it } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID, type Worker, type WorkspaceState } from "@cortex/workspace-domain";
import { Workspace, type PhoneFrame } from "../src";
import { flush, projection, scriptedPort, withTask } from "./support";

// The task's team stands in one bar pinned above the composer, outside the scrolling feed.
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; localStorage.clear(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
const worker = (patch: Partial<Worker> = {}): Worker => ({ id: "w", taskId: "t", executionId: "e", role: "frontend-dev", status: "working", lane: "execution", goal: "Build the page", now: null, waitsFor: null, scope: [],
  route: { model: "opus-5.5", effort: "high" }, attempt: null, elapsedMs: null, runningSince: null, context: null, usage: null, activity: [], result: null, ...patch } as Worker);
function world(workers: Worker[]): WorkspaceState {
  const state = withTask(emptyWorkspace(), "Team task");
  state.machines[0].connection = "connected";
  state.tasks[0].status = "working"; state.tasks[0].process = "live";
  state.workers = workers;
  const session = emptySession("t");
  session.timeline = [{ id: "c1", kind: "cortex", text: "Planning." }, ...(workers.length ? [{ id: "facts:workers", kind: "workers" as const, title: "Workers", workerIds: workers.map(w => w.id) }] : [])];
  state.sessions = [session];
  return state;
}
async function mount(state: WorkspaceState, shell?: PhoneFrame) {
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} shell={shell} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  return p;
}
const bar = () => document.querySelector<HTMLElement>(".ws-team");
const panel = () => document.querySelector<HTMLElement>(".work-dock")!;
const openDetails = async () => { bar()!.querySelector<HTMLButtonElement>(".ws-team-all")!.click(); await settle(); };

it("shows the service role label in the plan, worker list and live status", async () => {
  const state = world([worker({ role: "general", roleLabel: "Frontend / UX developer", competencies: ["frontend", "ux"] })]);
  state.tasks[0].workerPlan = { revision: 3, note: "", nodes: [
    { id: "ui", title: "Build the page", who: "general", roleLabel: "Frontend / UX developer", workerId: "w" },
    { id: "audit", title: "Check permissions", who: "explorer", roleLabel: "Security investigator", workerId: null },
  ] };
  await mount(state);
  expect(bar()?.querySelector(".ws-team-role")?.textContent).toBe("Frontend / UX developer");
  await openDetails();
  expect(panel().querySelector(".work-dock-worker strong")?.textContent).toBe("Frontend / UX developer");
  expect(document.querySelector(".ws-working")?.textContent).toContain("Waiting for Frontend / UX developer");
  [...document.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.includes("Plan r3: 0 of 2 done"))!.click();
  expect([...document.querySelectorAll(".timeline .node .who")].map(n => n.textContent)).toEqual(["Frontend / UX developer", "Security investigator"]);
  expect(panel().querySelector(".work-dock-plan")?.textContent).toContain("Check permissions");
  expect(panel().querySelector(".work-dock-overview")?.textContent).toContain("Plan r3");
});

it("shows one plan heading and keeps the full objective available in Work details", async () => {
  const title = "Inspect the existing project sources and record the evidence. ".repeat(8).trim();
  const state = world([worker()]);
  state.tasks[0].workerPlan = { revision: 1, note: "Initial plan", nodes: [
    { id: "inspect", title, who: "general", roleLabel: "Architecture + Documentation developer", workerId: "w" },
  ] };
  await mount(state);
  await openDetails();
  const details = panel().querySelector(".work-dock-overview")!;
  expect(details.textContent?.match(/Plan r1/g)).toHaveLength(1);
  expect(details.textContent).toContain("Initial plan");
  const objective = details.querySelector<HTMLButtonElement>(".work-plan-step")!;
  objective.focus();
  objective.click(); await settle();
  const dialog = document.querySelector<HTMLDialogElement>('dialog[data-dialog="Plan step"][open]')!;
  expect(dialog.querySelector("h2")?.textContent).toBe("Plan r1 · Step 1");
  expect(dialog.querySelector(".dlg-b")?.textContent).toBe(title);
  dialog.querySelector<HTMLButtonElement>("button")!.click(); await settle();
  expect(document.activeElement).toBe(objective);
});

it("shows a role id without hyphens, as a readable name, wherever a worker is named", async () => {
  await mount(world([worker({ role: "build-verification", roleLabel: "build-verification" })]));
  expect(bar()?.querySelector(".ws-team-role")?.textContent).toBe("Build verification");
  await openDetails();
  expect(panel().querySelector(".work-dock-worker strong")?.textContent).toBe("Build verification");
});

it("shows no team bar and no workers block in the feed while a task has no workers", async () => {
  await mount(world([]));
  expect(document.querySelector(".timeline .ai")).not.toBeNull();
  expect(bar()).toBeNull();
  expect(document.querySelector(".ws-pane-header .ws-tabstrip")).not.toBeNull();
  expect(document.querySelector(".timeline .wrow, .timeline .ws-team")).toBeNull();
});

it("does not reserve a desktop tab strip on a connected phone", async () => {
  await mount(world([]), {
    kind: "phone", machine: () => ({ name: "Desk", state: "connected", path: "direct", lastConnectedAt: null }),
    openMachines() {}, openSettings() {}, retry() {}, attach() {},
  });
  expect(document.querySelector(".ws-phonebar")).not.toBeNull();
  expect(document.querySelector('.ws-phonebar button[aria-label="Work panel"]')).not.toBeNull();
  expect(document.querySelector(".ws-pane-header")).toBeNull();
});

it("keeps a plan pinned above the composer before a worker has started", async () => {
  const state = world([]);
  state.tasks[0].workerPlan = {
    revision: 3, note: "", nodes: [{ id: "ui", title: "Build the page", who: "frontend-dev", roleLabel: "frontend-dev", workerId: null }],
  };
  await mount(state);
  const open = bar()?.querySelector(".ws-team-all");
  expect(open?.getAttribute("aria-label")).toBe("Task plan");
  expect(open?.textContent?.trim()).toBe("Plan");
  expect(bar()?.closest(".task-panel > .dock")).not.toBeNull();
  await openDetails();
  expect(panel().querySelector(".work-dock-plan li")?.textContent).toContain("Build the page");
  expect(panel().querySelector(".work-dock-worker")).toBeNull();
});

it("pins one worker's bar above the composer, outside the feed's scroller, naming who works now", async () => {
  await mount(world([worker({ now: "Editing the header" })]));
  const b = bar()!;
  expect(b).not.toBeNull();
  // Not part of the feed: the scroller holds no part of it, and it stands in the dock just above the composer.
  expect(document.querySelector(".timeline")!.contains(b)).toBe(false);
  expect(b.closest(".task-panel > .dock")).not.toBeNull();
  // The composer follows the team bar.
  const after = [...b.parentElement!.children].slice([...b.parentElement!.children].indexOf(b) + 1)
    .find(e => !e.matches("[popover], dialog, .conversation-result-actions:empty"));
  expect(after?.matches(".composer, .mc-fold")).toBe(true);
  const lead = b.querySelector(".ws-team-lead")!;
  expect(lead.querySelector(".ws-team-role")?.textContent).toBe("Frontend dev");
  expect(lead.querySelector(".ws-team-now")?.textContent).toBe("Editing the header");
  expect(lead.querySelector(".ws-team-live")).not.toBeNull();
  expect(b.querySelector(".ws-team-all")?.textContent).toBe("Workers: 1 of 1 working");
  await openDetails();
  expect(document.querySelector(".timeline .work-dock-worker")).toBeNull();
  expect(panel().querySelectorAll(".work-dock-worker")).toHaveLength(1);
});

it("with many workers names the newest one at work first and lists the team beside the feed", async () => {
  const p = await mount(world([
    worker({ id: "a", role: "architect", status: "completed", result: { summary: "Planned", checks: [] } as never }),
    worker({ id: "b", role: "backend-dev", status: "working", now: "Writing the API" }),
    worker({ id: "c", role: "frontend-dev", status: "working" }),
    worker({ id: "d", role: "code-reviewer", status: "pending" }),
  ]));
  const b = bar()!;
  // The newest worker at work leads: workers read newest first everywhere.
  expect(b.querySelector(".ws-team-role")?.textContent).toBe("Frontend dev");
  expect(b.querySelector(".ws-team-more")?.textContent).toBe("+1 working");
  expect(b.querySelector(".ws-team-all")?.textContent).toMatch(/^Workers: 2 of 4 working/);
  const dock = panel();
  expect(dock.hidden).toBe(true);
  expect(document.querySelector(".timeline")!.contains(dock)).toBe(false);
  expect(b.contains(dock)).toBe(false);
  const feed = document.querySelector(".timeline .tl-in")!, before = [...feed.querySelectorAll("*")];
  await openDetails();
  expect(dock.hidden).toBe(false);
  expect([...dock.querySelectorAll(".work-dock-worker strong")].map(r => r.textContent)).toEqual(["Frontend dev", "Backend dev"]);
  const roster = dock.querySelector<HTMLButtonElement>(".work-dock-roster-open")!;
  expect(roster.querySelector(".work-fold-value")?.textContent).toBe("4");
  expect([...feed.querySelectorAll("*")]).toEqual(before);
  expect(b.isConnected).toBe(true);
  const lead = b.querySelector(".ws-team-lead")!, row = dock.querySelector(".work-dock-worker")!;
  const next = world([
    worker({ id: "a", role: "architect", status: "completed", result: { summary: "Planned", checks: [] } as never }),
    worker({ id: "b", role: "backend-dev", status: "completed", result: { summary: "API done", checks: [] } as never }),
    worker({ id: "c", role: "frontend-dev", status: "working", now: "Styling the form" }),
    worker({ id: "d", role: "code-reviewer", status: "pending" }),
  ]);
  p.emit(projection("2", next)); await settle();
  expect(bar()).toBe(b);
  expect(b.querySelector(".ws-team-lead")).toBe(lead);
  expect(dock.querySelector(".work-dock-worker")).toBe(row);
  expect(dock.querySelector(".work-dock-roster-open")).toBe(roster);
  expect(b.querySelector(".ws-team-role")?.textContent).toBe("Frontend dev");
  expect(b.querySelector(".ws-team-now")?.textContent).toBe("Styling the form");
  expect(b.querySelector(".ws-team-more")).toBeNull();
});

it("opens a worker's activity from the bar", async () => {
  await mount(world([worker({ id: "b", role: "backend-dev" })]));
  (bar()!.querySelector(".ws-team-lead") as HTMLButtonElement).click(); await settle();
  expect(location.pathname).toBe(`/m/${LOCAL_MACHINE_ID}/t/t/workers/b`);
});

it("keeps historical failures and informational evidence out of the current work on a long task", async () => {
  const historical = Array.from({ length: 28 }, (_, i) =>
    worker({ id: `past-${i}`, role: "prior-reviewer", superseded: true, status: "completed",
      result: { checks: [{ name: "Earlier branch", outcome: "failed", detail: "Resolved in a later revision" }] } as Worker["result"] }));
  const state = world([worker({ now: "Checking the release branch" }), ...historical, worker({ id: "latest-report", status: "completed",
    result: { checks: [
      { name: "Unit suite", outcome: "passed", detail: "", source: "worker" },
      { name: "Device listening", outcome: "not_run", blocking: false, detail: "No owner request", source: "worker" },
    ] } as Worker["result"] })]);
  state.tasks[0].workerPlan = { revision: 14, note: "Keep the branch guard", nodes: [
    { id: "branch", title: "Check the release branch", who: "general", workerId: "w" },
  ] };
  await mount(state);
  await openDetails();
  const dock = panel();
  expect(dock.querySelectorAll(".work-dock-worker")).toHaveLength(1);
  expect(dock.querySelector(".work-dock-worker")?.textContent).toContain("Checking the release branch");
  const folds = [...dock.querySelectorAll<HTMLDetailsElement>(".work-fold")];
  expect(folds.every(f => !f.open)).toBe(true);
  const check = folds.find(f => f.querySelector("summary")?.textContent?.includes("Worker checks"))!;
  expect(check.querySelector("summary")?.textContent).toContain("1 passed");
  expect(check.querySelector("summary")?.textContent).not.toMatch(/failed|not run/i);
  check.querySelector("summary")!.click();
  await settle();
  expect(check.open).toBe(true);
  expect(check.querySelector(".rv-advisory")?.textContent).toContain("Device listening");
  expect(check.textContent).not.toContain("Earlier branch");
  dock.querySelector<HTMLButtonElement>(".work-dock-roster-open")!.click(); await settle();
  expect(dock.querySelector(".dock-worker-directory")).toBeTruthy();
});
