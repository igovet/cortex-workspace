import { render } from "solid-js/web";
import { afterEach, expect, it } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID, type Worker, type WorkspacePort, type WorkspaceState } from "@cortex/workspace-domain";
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
async function mount(state: WorkspaceState, shell?: PhoneFrame, readReport?: WorkspacePort["readReport"], readTaskPlan?: WorkspacePort["readTaskPlan"]) {
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  if (readReport) p.port.readReport = readReport;
  if (readTaskPlan) p.port.readTaskPlan = readTaskPlan;
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} shell={shell} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  return p;
}
const bar = () => document.querySelector<HTMLElement>(".mc-status");
const panel = () => document.querySelector<HTMLElement>(".work-dock")!;
const openDetails = async () => { bar()!.querySelector<HTMLButtonElement>(".ws-team-all")!.click(); await settle(); };

it("shows the service role label in the plan, worker list and live status", async () => {
  const state = world([worker({ role: "general", roleLabel: "Frontend / UX developer", competencies: ["frontend", "ux"] })]);
  state.tasks[0].workerPlan = { revision: 3, note: "", nodes: [
    { id: "ui", title: "Build the page", who: "general", roleLabel: "Frontend / UX developer", workerId: "w" },
    { id: "audit", title: "Check permissions", who: "explorer", roleLabel: "Security investigator", workerId: null },
  ] };
  await mount(state);
  expect(bar()?.querySelector(".mc-status-who")?.textContent).toBe("Frontend / UX developer");
  await openDetails();
  expect(panel().querySelector(".work-dock-worker strong")?.textContent).toBe("Frontend / UX developer");
  // The composer's team line names the worker; the feed no longer repeats it as "Waiting for ..." (faa663f9).
  expect(document.querySelector(".ws-working")).toBeNull();
  [...document.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.includes("Plan · 0 of 2 done"))!.click();
  expect([...document.querySelectorAll(".timeline .node .who")].map(n => n.textContent)).toEqual(["Frontend / UX developer", "Security investigator"]);
  // The plan lives with the conversation now, not in Work details.
  expect(panel().querySelector(".work-dock-overview")?.textContent).not.toContain("Plan ·");
  expect([...document.querySelectorAll(".timeline .ws-plan-node")].map(n => n.textContent).join(" ")).toContain("Check permissions");
});

const planButton = () => bar()!.querySelector<HTMLButtonElement>(".ws-plan-fab")!;
const stepDialog = () => document.querySelector<HTMLDialogElement>('dialog[data-dialog="Plan step"][open]');
/** jsdom does not implement popover; reproduce the native beforetoggle transition used by Pop(lazy). */
const openPlan = async () => {
  const button = planButton();
  button.click();
  const pop = document.getElementById(button.getAttribute("popovertarget")!)!;
  pop.dispatchEvent(Object.assign(new Event("beforetoggle"), { newState: "open", source: button }));
  pop.setAttribute("open", "");
  await settle();
  return pop;
};

type PlanReply = Awaited<ReturnType<NonNullable<WorkspacePort["readTaskPlan"]>>>;
const planAt = (version: number, title: string): NonNullable<PlanReply> => ({
  revision: 1, version, note: "", nodes: [{ id: "step", title, who: "general", workerId: null }],
});

it("reads one current plan before opening and shares it between the popup and timeline", async () => {
  const state = world([]);
  state.tasks[0].workerPlanSummary = { revision: 1, version: 12, done: 0, total: 1 };
  const reads: string[] = [];
  const p = await mount(state, undefined, undefined, async id => { reads.push(id); return planAt(12, "Check access"); });
  expect(reads).toEqual(["t"]);
  expect(document.querySelector(".ws-plan-pop-step")).toBeNull();

  const streamed = structuredClone(state);
  streamed.sessions[0].timeline.push({ id: "c2", kind: "cortex", text: "Working on the check.", streaming: true });
  p.emit(projection("2", streamed)); await settle();
  const pop = await openPlan();
  expect(pop.querySelector(".ws-plan-pop-step")?.textContent).toContain("Check access");
  [...document.querySelectorAll<HTMLButtonElement>(".timeline button")].find(b => b.textContent?.includes("Plan · 0 of 1 done"))!.click();
  await settle();
  expect(document.querySelector(".timeline .ws-plan-node")?.textContent).toContain("Check access");
  expect(reads).toEqual(["t"]);
});

it("drops a parked task plan and ignores a late reply from its previous view", async () => {
  const state = world([]);
  state.tasks[0].workerPlanSummary = { revision: 1, version: 12, done: 0, total: 1 };
  const replies: ((value: PlanReply) => void)[] = [];
  const p = await mount(state, undefined, undefined, () => new Promise(resolve => replies.push(resolve)));
  expect(replies).toHaveLength(1);
  const taskTab = document.querySelector<HTMLButtonElement>(".ws-tab-name")!;
  document.querySelector<HTMLButtonElement>('button[aria-label="New tab"]')!.click(); await settle();
  const updated = structuredClone(state);
  updated.tasks[0].workerPlanSummary!.version = 13;
  p.emit(projection("2", updated)); await settle();
  expect(replies).toHaveLength(1);

  taskTab.click(); await settle();
  expect(replies).toHaveLength(2);
  const pop = await openPlan();
  replies[0](planAt(12, "Old access check")); await settle();
  expect(pop.textContent).toContain("Loading plan");
  expect(pop.querySelector(".ws-plan-pop-step")).toBeNull();
  replies[1](planAt(13, "Current access check")); await settle();
  expect(pop.querySelector(".ws-plan-pop-step")?.textContent).toContain("Current access check");
});

it("shows the plan as a button above the composer with its progress and lists the steps with their state", async () => {
  const state = world([worker({ id: "w", status: "completed", result: { summary: "Page built", checks: [] } as never }), worker({ id: "w2", role: "backend-dev" })]);
  state.tasks[0].workerPlan = { revision: 2, note: "Page first", nodes: [
    { id: "ui", title: "Build the page", who: "general", workerId: "w" },
    { id: "api", title: "Write the API", who: "general", workerId: "w2", dependencies: ["ui"] },
    { id: "docs", title: "Document it", who: "general", workerId: null },
  ] };
  await mount(state);
  const button = planButton();
  // In the bar pinned above the composer: outside the feed, so it never covers a message or the Latest control.
  expect(document.querySelector(".timeline")!.contains(button)).toBe(false);
  expect(button.closest(".task-panel > .dock")).not.toBeNull();
  expect(button.getAttribute("aria-label")).toBe("Plan, 1 of 3 done");
  expect(button.querySelector(".ws-plan-fab-count")?.textContent).toBe("1/3");
  const pop = await openPlan();
  expect(pop.querySelector(".wt-h")?.textContent).toContain("1 of 3 done");
  expect(pop.textContent).toContain("Page first");
  expect([...pop.querySelectorAll(".ws-plan-pop-step .st")].map(s => s.textContent)).toEqual(["Done", "Running", "Pending"]);
  pop.querySelectorAll<HTMLButtonElement>(".ws-plan-pop-step")[1].click(); await settle();
  const dialog = stepDialog()!;
  expect(dialog.querySelector("h2")?.textContent).toBe("Step 2");
  expect(dialog.querySelector('[aria-label="Depends on"]')?.textContent).toContain("Step 1 · Build the page");
  dialog.querySelector<HTMLButtonElement>('button[aria-label="Close plan step"]')!.click(); await settle();
  expect(document.activeElement).toBe(button);
  document.querySelectorAll<HTMLButtonElement>(".ws-plan-pop-step")[0].click(); await settle();
  expect(stepDialog()!.querySelector('[aria-label="Result"]')?.textContent).toContain("Page built");
});

it("shows a plan step's whole objective, scope and dependencies, however long, in a scrollable selectable popup", async () => {
  const sentence = "Coordinator tool-call quality: the coordinator must correct a refused call silently and retry. ";
  const objective = `${sentence.repeat(60)}Fix: (1) the coordinator never writes chat prose after a tool error; (2) tool calls succeed on the first attempt. END-OF-OBJECTIVE`;
  expect(objective.length).toBeGreaterThan(5000);
  const state = world([worker()]);
  state.tasks[0].workerPlan = { revision: 2, note: "", nodes: [
    { id: "first", title: "Finish the issues", who: "general", workerId: null },
    { id: "quality", title: objective, who: "general", workerId: "w", scope: ["crates/cortex-core/**", "docs/**"], dependencies: ["first"] },
  ] };
  await mount(state);
  // The list shows a short line; the popup shows everything.
  await openPlan();
  const steps = document.querySelectorAll<HTMLButtonElement>(".ws-plan-pop-step");
  expect(steps[1].querySelector(".ws-plan-pop-title")!.textContent!.length).toBeLessThanOrEqual(140);
  steps[1].click(); await settle();
  const dialog = stepDialog()!;
  const body = dialog.querySelector<HTMLElement>(".dlg-b")!;
  const shown = body.querySelector('[aria-label="Objective"] .ws-plan-step-objective')!.textContent!.replace(/\s+/g, " ").trim();
  expect(shown).toBe(objective.replace(/\s+/g, " ").trim());
  expect(shown.endsWith("END-OF-OBJECTIVE")).toBe(true);
  expect([...body.querySelectorAll('[aria-label="Scope"] code')].map(c => c.textContent)).toEqual(["crates/cortex-core/**", "docs/**"]);
  expect(body.querySelector('[aria-label="Depends on"]')?.textContent).toContain("Step 1 · Finish the issues");
  // Nothing clamps the text: no ellipsis and no clipped preview.
  expect(body.textContent).not.toContain("…");
  expect(body.classList.contains("ws-plan-step")).toBe(true);
  // The feed's own plan expansion opens the same full text.
  dialog.querySelector<HTMLButtonElement>('button[aria-label="Close plan step"]')!.click(); await settle();
  [...document.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.includes("Plan · 0 of 2 done"))!.click(); await settle();
  document.querySelectorAll<HTMLButtonElement>(".timeline .ws-plan-node")[1].click(); await settle();
  expect(stepDialog()!.querySelector(".ws-plan-step-objective")!.textContent).toContain("END-OF-OBJECTIVE");
});

it("keeps the task plan continuous across a repair and puts replaced steps in history", async () => {
  const original = world([]);
  original.sessions[0].timeline.push({ id: "original-plan", kind: "plan" });
  original.tasks[0].workerPlan = { revision: 1, note: "", nodes: [
    { id: "implement", title: "Build the page", who: "general", workerId: null, completed: true, reportId: "r_0123456789ab" },
    { id: "outdated", title: "Run the legacy check", who: "general", workerId: null },
  ] };
  const reportReads: [string, string][] = [];
  const p = await mount(original, undefined, async (id, reportId, _cursor, limit) => {
    if (limit === undefined) reportReads.push([id, reportId]);
    return { reportId, title: "Page implementation", sha256: "f".repeat(64), markdown: "Page built", totalCharacters: 10, nextCursor: null, partial: false };
  });
  const trigger = planButton();
  const pop = await openPlan();
  expect(trigger.getAttribute("aria-label")).toBe("Plan, 1 of 2 done");

  const next = structuredClone(original);
  next.sessions[0].timeline.push({ id: "revised-plan", kind: "plan" });
  next.workers = [worker({ id: "repair-worker", waitLabel: "Waiting for the checkout" }), worker({ id: "recheck-worker" })];
  next.tasks[0].workerPlan = { revision: 2, note: "", nodes: [
    original.tasks[0].workerPlan.nodes[0],
    { id: "repair", title: "Fix the permission check", who: "general", workerId: "repair-worker", repairOf: ["implement"], reason: "The review found an uncovered permission." },
    { id: "recheck", title: "Recheck the permission fix", who: "code-reviewer", workerId: "recheck-worker", stage: "review", repairOf: ["repair"] },
  ], history: [{ reason: "The review found an uncovered permission.", removed: ["Run the legacy check"], added: ["repair", "recheck"] }] };
  p.emit(projection("2", next)); await settle();
  expect(planButton()).toBe(trigger);
  expect(trigger.getAttribute("aria-label")).toBe("Plan, 1 of 3 done");
  expect([...pop.querySelectorAll(".ws-plan-pop-title")].map(s => s.textContent)).toEqual([
    "Build the page", "Fix the permission check", "Recheck the permission fix",
  ]);
  expect([...pop.querySelectorAll(".ws-plan-pop-step .st")].map(s => s.textContent)).toEqual([
    "Done", "Waiting for the checkout", "Running",
  ]);
  expect([...document.querySelectorAll(".timeline button")].filter(b => b.textContent?.includes("Plan ·"))).toHaveLength(1);
  expect(pop.textContent).not.toContain("Run the legacy check");
  const changes = pop.querySelector<HTMLDetailsElement>(".ws-plan-history")!;
  changes.open = true;
  changes.dispatchEvent(new Event("toggle"));
  await settle();
  expect(changes.textContent).toContain("The review found an uncovered permission.");
  expect(changes.textContent).toContain("Run the legacy check");
  changes.querySelector<HTMLButtonElement>(".ws-plan-step-link")!.click(); await settle();
  const repairs = stepDialog()!.querySelector('[aria-label="Repairs"]')!;
  expect(repairs.textContent).toContain("Step 1 · Build the page");
  repairs.querySelector("button")!.click(); await settle();
  expect(stepDialog()!.querySelector("h2")?.textContent).toBe("Step 1");
  const report = stepDialog()!.querySelector<HTMLAnchorElement>('[aria-label="Report"] a')!;
  expect(report.textContent).toBe("Page implementation");
  expect(stepDialog()!.querySelector('[aria-label="Follow-up steps"]')?.textContent).toContain("Step 2 · Fix the permission check");
  report.click(); await settle();
  expect(reportReads).toEqual([["t", "r_0123456789ab"]]);
  expect(document.querySelector('dialog[data-dialog="Worker report"][open]')?.textContent).toContain("Page built");
});

it("closes a plan step when an amendment replaces pending work in the same revision", async () => {
  const state = world([]);
  state.tasks[0].workerPlanSummary = { revision: 1, version: 12, done: 0, total: 1 };
  let plan = { revision: 1, version: 12, note: "", nodes: [
    { id: "legacy", title: "Run the legacy check", who: "general", workerId: null },
  ] };
  const p = await mount(state, undefined, undefined, async () => plan);
  const pop = await openPlan();
  pop.querySelector<HTMLButtonElement>(".ws-plan-pop-step")!.click(); await settle();
  expect(stepDialog()?.textContent).toContain("Run the legacy check");

  const next = structuredClone(state);
  next.tasks[0].workerPlanSummary!.version = 13;
  plan = { ...plan, version: 13, nodes: [
    { id: "updated", title: "Run the current check", who: "general", workerId: null },
  ] };
  p.emit(projection("2", next)); await settle();
  expect(stepDialog()).toBeNull();
  const reopened = await openPlan();
  reopened.querySelector<HTMLButtonElement>(".ws-plan-pop-step")!.click(); await settle();
  expect(stepDialog()?.textContent).toContain("Run the current check");
});

it("keeps Current workers as the last block of Work details, below every fold", async () => {
  const state = world([worker({ now: "Running the tests", activity: [{ id: "c", kind: "command", text: "cargo test", command: { state: "running" } } as never] })]);
  state.tasks[0].workerPlan = { revision: 1, note: "", nodes: [{ id: "ui", title: "Build the page", who: "general", workerId: "w" }] };
  await mount(state);
  await openDetails();
  const overview = panel().querySelector(".work-dock-overview")!;
  const workers = overview.querySelector(".work-now-workers")!;
  const folds = overview.querySelector(".work-folds")!;
  expect(workers).not.toBeNull();
  expect(folds.compareDocumentPosition(workers) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  const blocks = [...overview.querySelectorAll(".ins-sec, .work-folds")].filter(e => !e.closest(".work-folds") || e === folds);
  expect(blocks.at(-1)).toBe(workers);
  expect(overview.textContent).not.toContain("Plan ·");
});

it("shows a role id without hyphens, as a readable name, wherever a worker is named", async () => {
  await mount(world([worker({ role: "build-verification", roleLabel: "build-verification" })]));
  expect(bar()?.querySelector(".mc-status-who")?.textContent).toBe("Build verification");
  await openDetails();
  expect(panel().querySelector(".work-dock-worker strong")?.textContent).toBe("Build verification");
});

it("shows no team bar and no workers block in the feed while a task has no workers", async () => {
  await mount(world([]));
  expect(document.querySelector(".timeline .ai")).not.toBeNull();
  // No workers and no plan: the capsule states the coordinator only and has no counters.
  expect(bar()?.querySelector(".ws-team-all, .ws-plan-fab")).toBeNull();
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
  expect(bar()?.querySelector(".ws-team-all")).toBeNull();
  expect(planButton().textContent).toBe("Plan0/1");
  expect(bar()?.closest(".task-panel > .dock")).not.toBeNull();
  await openPlan();
  expect(document.querySelector(".ws-plan-pop-step")?.textContent).toContain("Build the page");
  expect(document.querySelector(".ws-plan-pop-step")?.textContent).toContain("Pending");
});

it("pins one worker's bar above the composer, outside the feed's scroller, naming who works now", async () => {
  await mount(world([worker({ now: "Editing the header" })]));
  const b = bar()!;
  expect(b).not.toBeNull();
  // Not part of the feed: the scroller holds no part of it, and it stands in the dock just above the composer.
  expect(document.querySelector(".timeline")!.contains(b)).toBe(false);
  expect(b.closest(".task-panel > .dock")).not.toBeNull();
  // The capsule stands just above the composer's card, outside it, before its field.
  const surface = document.querySelector(".task-panel > .dock .dock-surface")!;
  expect(surface.matches(".composer")).toBe(true);
  expect(surface.contains(b)).toBe(false);
  const field = surface.querySelector(".mc-field")!;
  expect(b.compareDocumentPosition(field) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  const lead = b.querySelector(".mc-status-lead")!;
  expect(lead.querySelector(".mc-status-who")?.textContent).toBe("Frontend dev");
  expect(lead.getAttribute("data-tooltip")).toContain("Editing the header");
  expect(lead.querySelector(".mc-status-dot")).not.toBeNull();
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
  expect(b.querySelector(".mc-status-who")?.textContent).toBe("Frontend dev");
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
  const lead = b.querySelector(".mc-status-lead")!, row = dock.querySelector(".work-dock-worker")!;
  const next = world([
    worker({ id: "a", role: "architect", status: "completed", result: { summary: "Planned", checks: [] } as never }),
    worker({ id: "b", role: "backend-dev", status: "completed", result: { summary: "API done", checks: [] } as never }),
    worker({ id: "c", role: "frontend-dev", status: "working", now: "Styling the form" }),
    worker({ id: "d", role: "code-reviewer", status: "pending" }),
  ]);
  p.emit(projection("2", next)); await settle();
  expect(bar()).toBe(b);
  expect(b.querySelector(".mc-status-lead")).toBe(lead);
  expect(dock.querySelector(".work-dock-worker")).toBe(row);
  expect(dock.querySelector(".work-dock-roster-open")).toBe(roster);
  expect(b.querySelector(".mc-status-who")?.textContent).toBe("Frontend dev");
  expect(b.querySelector(".mc-status-lead")?.getAttribute("data-tooltip")).toContain("Styling the form");
});

it("opens a worker's activity from the bar", async () => {
  await mount(world([worker({ id: "b", role: "backend-dev" })]));
  (bar()!.querySelector(".mc-status-lead") as HTMLButtonElement).click(); await settle();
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
  check.querySelector<HTMLElement>(".rv-advisory > summary")?.click();
  await settle();
  expect(check.querySelector(".rv-advisory")?.textContent).toContain("Device listening");
  expect(check.textContent).not.toContain("Earlier branch");
  dock.querySelector<HTMLButtonElement>(".work-dock-roster-open")!.click(); await settle();
  expect(dock.querySelector(".dock-worker-directory")).toBeTruthy();
});

it("reads waiting for you in the capsule when the lead worker has an open owner decision", async () => {
  const state = world([worker({ id: "w", role: "qa-engineer", roleLabel: "QA engineer" })]);
  state.sessions[0].decisions = [{ id: "d1", kind: "permission", from: "QA engineer", workerId: "w", at: 1, text: "Run a command", options: [{ label: "Allow once" }], answer: null, withdrawn: false } as never];
  await mount(state);
  expect(bar()?.getAttribute("data-tone")).toBe("waiting");
  expect(bar()?.querySelector(".mc-status-what")?.textContent).toBe("waiting for you");
});

it("leaves waiting for you as soon as the owner's answer to the worker's question is recorded, without a remount", async () => {
  const asked = () => {
    const state = world([worker({ id: "w", role: "general", roleLabel: "Backend + QA developer" })]);
    state.sessions[0].decisions = [{ id: "d1", kind: "question", from: "Backend + QA developer", workerId: "w", at: 1, text: "Which sites lost an email?",
      options: [{ label: "I will list them", optionId: "a" }], answer: null, withdrawn: false }];
    state.sessions[0].timeline.push({ id: "e-d1", kind: "decision", decisionId: "d1" });
    return state;
  };
  const p = await mount(asked());
  const what = () => bar()?.querySelector(".mc-status-what")?.textContent;
  expect(what()).toBe("waiting for your answer");
  const field = document.querySelector<HTMLTextAreaElement>(".dc-answer textarea")!;
  field.value = "braunmgmt.com"; field.dispatchEvent(new Event("input", { bubbles: true }));
  document.querySelector<HTMLButtonElement>(".dc-answer .mc-send")!.click(); await settle();
  expect(p.commands.at(-1)?.payload.type).toBe("answer_decision");
  p.receipt(); await settle();
  // Recorded, while the view still lists the question open: a neutral state, never "waiting for you".
  expect(what()).toBe("answer sent");
  expect(bar()?.getAttribute("data-tone")).not.toBe("waiting");
  p.emit(projection("2", asked())); await settle();
  expect(what()).toBe("answer sent");
  // The projection confirms the answer: the worker's own state.
  const confirmed = asked();
  confirmed.sessions[0].decisions[0].answer = { text: "braunmgmt.com", at: 2 };
  p.emit(projection("3", confirmed)); await settle();
  expect(what()).toBe("working");
});

it("keeps a genuinely open worker question reading as waiting for the owner's answer", async () => {
  const state = world([worker({ id: "w", roleLabel: "Backend + QA developer" })]);
  state.sessions[0].decisions = [{ id: "d1", kind: "question", from: "Backend + QA developer", workerId: "w", at: 1, text: "Which sites?", options: [], answer: null, withdrawn: false }];
  const p = await mount(state);
  p.emit(projection("2", structuredClone(state))); await settle();
  expect(bar()?.querySelector(".mc-status-what")?.textContent).toBe("waiting for your answer");
});

it("never names a replaced attempt with no recorded outcome while the current worker waits between steps", async () => {
  const current = worker({ id: "now", roleLabel: "DevOps + Accessibility developer", waitLabel: "Waiting for its command" } as Partial<Worker>);
  const ghost = worker({ id: "old", roleLabel: "Frontend + QA developer", status: "unknown", superseded: true, replacedIn: 4 });
  await mount(world([ghost, current]));
  expect(bar()?.querySelector(".mc-status-who")?.textContent).toBe("DevOps + Accessibility developer");
  await openDetails();
  const text = panel().textContent ?? "";
  expect(text).not.toContain("Not confirmed");
  expect(text).not.toContain("Frontend + QA developer");
});
