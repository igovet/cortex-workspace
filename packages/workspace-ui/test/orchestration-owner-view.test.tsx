import { readFileSync } from "node:fs";
import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { emptySession, emptyWorkspace, mapProjectSlice, type AutomaticContinuation, type AutomaticQueue, type PortCapabilities, type QueryResults, type Worker, type WorkspaceState } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { attemptsSpentOn, buildIndex, refusalLine, refusalReason, reviewDeadEnd, sideWord, stopReason } from "../src/selectors";
import { actorLine, actorWorking, attemptsByNode, sessionModel, stateChip, workerState } from "../src/session-model";
import { GENERIC_STATUS, inTask, plainReason } from "../src/status-text";
import { createRealPort } from "../src/port/real";
import { capabilitiesWire, flush, projection, scriptedPort, scriptedTransport, wireDecision, wireTask, withTask } from "./support";

// What the owner reads while orchestration misbehaves, from the 2026-11-20 audit of real stores: a replan waiting for a
// cancelled worker, refused worker results, a review that cannot be completed, unknown reason codes, failed attempts and the
// header's way to the pinned decision.
let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); document.body.innerHTML = ""; });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };

const worker = (patch: Partial<Worker> = {}): Worker => ({ id: "w", taskId: "t", executionId: "e", role: "qa-engineer", status: "completed", lane: "execution", goal: "Check it",
  now: null, waitsFor: null, scope: [], route: null, attempt: null, elapsedMs: null, runningSince: null, context: null, usage: null, activity: [], result: null, ...patch });
const sprint = (automaticQueue?: AutomaticQueue) => ({ id: "sp", projectId: "p", title: "Release", description: "Release", runMode: "automatic", targetBranch: null, planning: "created",
  conversation: [], plan: null, materializedVersion: 1, taskIds: ["t"], queueState: automaticQueue ? "paused" : "running", pauseReason: null, ...(automaticQueue ? { automaticQueue } : {}) }) as never;
type Wire = Parameters<typeof wireTask>[0];
function world(wire: Wire, options: { automatic?: boolean; workers?: Worker[]; hold?: AutomaticQueue; decision?: boolean } = {}): WorkspaceState {
  const s = withTask(emptyWorkspace(), "Release fix");
  s.machines[0].connection = "connected";
  const slice = mapProjectSlice(s.projects[0], [wireTask({ taskId: "t", description: "Release fix", title: "Release fix", titleAvailability: "generated", executionId: "e", ...wire })],
    options.decision ? [wireDecision({ executionId: "e", prompt: "Which branch?" })] : []);
  const out: WorkspaceState = { ...s, tasks: slice.tasks, sessions: slice.sessions, workers: options.workers ?? [] };
  if (options.automatic || options.hold) {
    out.sprints = [sprint(options.hold)];
    out.tasks = out.tasks.map(t => ({ ...t, sprintId: "sp" }));
  }
  return out;
}
const view = (s: WorkspaceState) => buildIndex(s, 0).views[0];
const model = (s: WorkspaceState) => sessionModel(buildIndex(s, 0), "t")!;
async function mount(state: WorkspaceState, path = "/m/local/t/t") {
  const capabilities: PortCapabilities = { everything: true, operations: [] };
  const p = scriptedPort({ capabilities });
  p.port.query = async operation => {
    if (operation === "project.snapshot") return [projection("1", state)] as never;
    return ({ "capabilities.get": capabilities, "project.facts": [], "machine.facts": [] } as Partial<QueryResults>)[operation] as never;
  };
  history.replaceState(null, "", path);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle();
  return p;
}
const button = (scope: ParentNode, text: string) => [...scope.querySelectorAll<HTMLElement>("button, a")].find(b => b.textContent?.trim() === text);

const replan: Wire = { phase: "recovery", runtimeState: "RECOVERING", executionState: "recovering", waitReason: "cancelled_worker_stopping:qa-engineer",
  warnings: ["process_exit_pending", "cancelled_worker_stopping"] };

it.each([1440, 390])("keeps actionable questions in conversation without a future-waits section at %i px", async width => {
  const previous = window.innerWidth;
  Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  try {
    const pending: Wire = { phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user", orchestrationWaits: [
      { node: "auto", revision: "3", assignmentRef: null, reason: "handoff", nextActor: "runtime", resumeWhen: "coordinator_handoff" },
      { node: "dependent", revision: "3", assignmentRef: null, reason: "dependency:auto", nextActor: "task", resumeWhen: "dependency_completed" },
      { node: "question", revision: "3", assignmentRef: "w", reason: "access_wait", nextActor: "owner", resumeWhen: "owner_action" },
    ] };
    const state = world(pending, { decision: true });
    await mount(state);
    expect(document.body.textContent).toContain("Which branch?");
    dispose?.(); document.body.innerHTML = "";
    await mount(state, "/m/local/t/t/workers");
    expect(document.querySelector('[aria-label="Waiting"]')).toBeNull();
    expect(document.querySelector(".ws-wait-list")).toBeNull();
  } finally { Object.defineProperty(window, "innerWidth", { configurable: true, value: previous }); }
});

it("shows retained checkout review without inventing a conflict or owner question", async () => {
  const state = world({
    phase: "execution", runtimeState: "EXECUTING", executionState: "running",
    orchestrationWaits: [{
      node: null, assignmentRef: "retained", revision: "3", reason: "checkout_consultation",
      nextActor: "agent", resumeWhen: "The coordinator is reviewing how to handle the retained checkout.",
    }],
  });
  await mount(state);
  expect(sideWord(view(state))).toBe("Waiting");
  expect(document.body.textContent).toContain("Waiting for the coordinator to review the retained checkout");
  expect(document.body.textContent).not.toContain("checkout conflict");
  expect(model(state).open).toHaveLength(0);
});

it("shows a measured command wait only on the assigned worker", async () => {
  const reason = "Memory at cgroup ancestor 1: 900.0 MiB available, 1536.0 MiB reserve";
  const state = world({
    phase: "execution", runtimeState: "EXECUTING", executionState: "running",
    orchestrationWaits: [{ node: "a", assignmentRef: "w", revision: "3", reason, nextActor: "runtime", resumeWhen: "memory_recovers" }],
  }, { workers: [worker({ status: "working" }), worker({ id: "sibling", status: "working" })] });
  await mount(state, "/m/local/t/t/workers");
  expect(workerState(model(state).workers.find(w => w.id === "w")!).label).toBe(reason);
  expect(model(state).running.map(w => w.id)).toEqual(["sibling"]);
  expect(document.body.textContent).toContain(reason);
  expect(workerState(worker({ status: "working", resourceWait: reason + " /untrusted/path" })).label).not.toContain("untrusted");
});

it("keeps the explicit session-start wait until current activity is confirmed, then names the actor at work", async () => {
  const claimed = worker({ status: "working", runtimeAttemptId: "attempt", runningSince: 10 });
  const live: Wire = { phase: "execution", runtimeState: "EXECUTING", executionState: "running" };
  const admitted = world({ ...live, warnings: ["execution_activity_unconfirmed", "activity_waiting_for_worker_session"] }, { workers: [claimed] });
  // The worker row's running claim is not a bind receipt: admission is still waiting.
  expect(sideWord(view(admitted))).toBe("Waiting");
  expect(model(admitted).running).toHaveLength(0);
  expect(model(admitted).workers[0]).toMatchObject({ status: "unknown", runningSince: null });
  expect(stateChip(model(admitted))).toMatchObject({ text: "Waiting for the runtime to start the worker session" });
  expect(claimed.status).toBe("working");
  // The same execution confirmed at work clears the runtime's generic activity warning.
  const confirmed = world(live, { workers: [claimed] });
  expect(view(confirmed).workerAdmissionPending).toBe(false);
  expect(model(confirmed).running.map(w => w.id)).toEqual(["w"]);
  expect(stateChip(model(confirmed))).toMatchObject({ text: "Working" });

  const port = await mount(admitted);
  const dock = () => document.querySelector(".dock .mc-status")?.textContent ?? "";
  expect(dock()).toMatch(/waiting for the runtime to start the worker session/i);
  port.emit(projection("2", confirmed));
  // The capsule holds a change away from waiting until it has held (ComposerStatus STEADY_MS).
  await new Promise(resolve => setTimeout(resolve, 2100));
  await settle();
  expect(dock()).toMatch(/QA engineer.*working/i);
  // The reviewer runs under its own execution while the task still carries the execution's generic
  // activity warning: a current reviewer at work outranks that stale warning.
  const reviewer = worker({ id: "review", executionId: "review-exec", role: "code-reviewer", lane: "review", status: "working" });
  const reviewing = world({ phase: "review", runtimeState: "REVIEWING", executionState: "running",
    warnings: ["execution_activity_unconfirmed"] }, { workers: [{ ...claimed, status: "completed" }, reviewer] });
  expect(stateChip(model(reviewing))).toMatchObject({ text: "Working" });
  port.emit(projection("3", reviewing));
  await settle();
  expect(dock()).toMatch(/code reviewer.*working/i);
  expect(dock()).not.toMatch(/start the worker session/i);
});

it("renders an overdue blocker on the board card and clears it when execution resumes", async () => {
  const running: Wire = { phase: "execution", runtimeState: "EXECUTING", executionState: "running" };
  const waitReason = "Step “consumer” is waiting for step “producer”, which has no active worker · 3 min";
  const waiting = world({
    ...running, waitReason, warnings: ["stale_scheduling_wait", "stale_wait_no_active_work"],
  }, { workers: [worker({ status: "working", executionId: "e" })] });
  const port = await mount(waiting, "/m/local/p/p/board");
  const card = () => document.querySelector('.card[data-task="t"] .card-s')?.textContent;
  expect(card()).toBe(waitReason);
  expect(sideWord(view(waiting))).toBe("Waiting");
  expect(actorWorking(model(waiting))).toBe(false);
  expect(model(waiting).running).toHaveLength(0);

  const fileReason = "Waiting for the task “Checkout verification” to release target.txt · 3 min";
  port.emit(projection("2", world({
    ...running, waitReason: fileReason,
    warnings: ["waiting_for_files", "checkout_wait_no_active_work", "stale_scheduling_wait", "stale_wait_no_active_work"],
  })));
  await settle();
  expect(card()).toBe(fileReason);

  const resumed = world(running, { workers: [worker({ status: "working", executionId: "e" })] });
  port.emit(projection("3", resumed));
  await settle();
  expect(card()).toBe("Execution");
  expect(sideWord(view(resumed))).toBe("Working");
  expect(actorWorking(model(resumed))).toBe(true);
});

it("shows an overdue step in English while independent task work continues", async () => {
  const reason = "Step “capture stable canonical inputs” is waiting for step “reconcile capture effects”, which has no active worker · 9 min";
  const state = world({
    phase: "execution", runtimeState: "EXECUTING", executionState: "running",
    waitReason: "Шаг «capture stable canonical inputs» ждёт шаг «reconcile capture effects», у которого нет активного исполнителя · 9 мин.",
    warnings: ["stale_scheduling_wait", "stale_wait_work_continues"],
  }, { workers: [worker({ status: "working", node: "independent" })] });
  await mount(state, "/m/local/t/t/workers");
  expect(stateChip(model(state))).toMatchObject({ text: "Working", tone: "st-run" });
  expect(actorWorking(model(state))).toBe(true);
  expect(document.querySelector(".work-now-title")?.textContent).toBe("Working");
  expect(document.querySelector(".work-now")?.textContent).toContain(`Work continues; ${reason[0].toLowerCase()}${reason.slice(1)}`);
  expect(document.querySelector(".ws-status-slot")?.textContent).toContain("which has no active worker · 9 min");
  expect(document.querySelector(".work-now-workers")?.textContent).toContain("Working");
  expect(document.body.textContent).not.toContain("Шаг");
  // Board-confirmed work remains visible before opening or loading worker details.
  expect(stateChip(model({ ...state, workers: [] })).text).toBe("Working");
});

it("does not present a stale running claim as a working worker while the task waits", async () => {
  const state = world({
    phase: "execution", runtimeState: "EXECUTING", executionState: "running",
    waitReason: "Step “consumer” is waiting for a dependency with no assigned producer · 3 min",
    warnings: ["stale_scheduling_wait", "stale_wait_no_active_work"],
  }, { workers: [worker({ status: "working", now: "Old action", runningSince: 10 })] });
  await mount(state, "/m/local/t/t/workers");
  expect(model(state).running).toHaveLength(0);
  expect(model(state).workers[0]).toMatchObject({ status: "unknown", now: null, runningSince: null });
  expect(document.querySelector(".work-now-title")?.textContent).toBe("Waiting");
  expect(document.querySelector(".work-now-workers")?.textContent).toContain("Not confirmed");
  expect(document.querySelector(".mc-status-what")?.textContent).toBe("not confirmed");
  expect(document.querySelector(".work-now-workers")?.textContent).not.toContain("Old action");
});

it("shows unconfirmed activity until the runtime confirms work, with specific waits taking priority", async () => {
  const running: Wire = { phase: "execution", runtimeState: "EXECUTING", executionState: "running" };
  const pending: Wire = { ...running, warnings: ["execution_activity_unconfirmed"] };
  // A worker from an earlier execution must not clear the runtime's unconfirmed wait.
  const options = { workers: [worker({ status: "working", executionId: "old" })], automatic: true };
  const state = world(pending, options);
  const port = await mount(state);
  expect(sideWord(view(state))).toBe("Waiting");
  expect(stateChip(model(state))).toMatchObject({ icon: "hourglass", text: "Waiting for runtime activity" });
  expect(model(state).running).toHaveLength(0);
  const line = () => document.querySelector(".timeline .ws-waiting")?.textContent;
  expect(line()).toBe("Waiting for runtime activity");
  const specific = world({ ...running, warnings: ["execution_activity_unconfirmed", "activity_waiting_for_worker_session"] }, options);
  expect(stateChip(model(specific))).toMatchObject({ text: "Waiting for the runtime to start the worker session" });

  // A confirmed worker for the same live execution makes the warning stale.  The
  // board, status chip and running count must agree instead of showing a wait.
  const confirmed = world(pending, { workers: [worker({ status: "working", executionId: "e" })], automatic: true });
  expect(sideWord(view(confirmed))).toBe("Working");
  expect(model(confirmed).running).toHaveLength(1);
  expect(stateChip(model(confirmed))).toMatchObject({ text: "Working" });

  // A revoked/superseded worker is not confirmation for the current assignment.
  const revoked = world(pending, { workers: [worker({ status: "working", executionId: "e", superseded: true })], automatic: true });
  expect(stateChip(model(revoked))).toMatchObject({ text: "Waiting for runtime activity" });

  const owner = world({ ...pending, orchestrationWaits: [{
    node: "consumer", assignmentRef: "w", revision: "3", reason: "dependency_handoff_owner_input",
    nextActor: "owner", resumeWhen: "owner_message",
  }] }, options);
  port.emit(projection("2", owner)); await settle();
  expect(line()).toBe("Send an update to unblock the dependency");
  expect(view(owner).fact.text).toBe(line());

  const resumed = world(running, options);
  port.emit(projection("3", resumed)); await settle();
  // The wait line is kept briefly once drawn, then goes.
  await new Promise(r => setTimeout(r, 700)); await settle();
  expect(line()).toBeUndefined();
  expect(sideWord(view(resumed))).toBe("Working");
  expect(model(resumed).running.map(w => w.id)).toEqual(["w"]);
});

it("shows a runtime wait until the coordinator's actual question arrives", async () => {
  const waiting: Wire = { phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user" };
  const pending = world({ ...waiting, warnings: ["owner_question_authoring_pending"], automaticContinuation: {
    policy: "automatic_continuation", continuationCount: 2, pause: null, reviewDeadEnd: { item: "README.md", count: 2 },
  } });
  pending.sessions = world(waiting, { decision: true }).sessions;
  pending.sessions[0].decisions[0].workerId = null;
  const port = await mount(pending);
  expect(view(pending).column).toBe("work");
  expect(model(pending).open).toHaveLength(0);
  expect(stateChip(model(pending)).text).toBe("The coordinator is deciding the next step");
  expect(document.body.textContent).toContain("The coordinator is deciding the next step");
  expect(document.body.textContent).not.toContain("Which branch?");
  expect(document.body.textContent).not.toContain("Waiting for you");
  expect(document.querySelector("#decision-issue")).toBeNull();
  expect(document.querySelector(".chat-review-hold")).toBeNull();

  const authored = world(waiting, { decision: true });
  Object.assign(authored.sessions[0].decisions[0], { workerId: null, from: "coordinator", text: "Which verified checkout should I keep?" });
  port.emit(projection("2", authored)); await settle();
  expect(view(authored).column).toBe("needs");
  expect(model(authored).open).toHaveLength(1);
  expect(document.body.textContent).toContain("Which verified checkout should I keep?");
  expect(document.querySelector("#decision-issue")).toBeNull();
});

it("shows host memory waits without asking the owner or labelling another worker as waiting", async () => {
  const running: Wire = { phase: "execution", runtimeState: "EXECUTING", executionState: "running" };
  const pending: Wire = {
    ...running, warnings: ["waiting_for_memory"], waitReason: "Waiting for memory",
    orchestrationWaits: [
      { node: "a", assignmentRef: "w", revision: "3", reason: "memory_critical", nextActor: "runtime", resumeWhen: "memory_recovers" },
    ],
  };
  const workers = [worker({ status: "working" }), worker({ id: "sibling", status: "working" })];
  const waiting = world(pending, { workers, automatic: true });
  const resumed = world(running, { workers, automatic: true });
  const port = await mount(waiting, "/m/local/t/t/workers");
  expect(sideWord(view(waiting))).toBe("Working");
  expect(view(waiting).fact).toMatchObject({ icon: "hourglass", text: "Work continues; waiting for memory" });
  expect(stateChip(model(waiting))).toMatchObject({ icon: "hourglass", text: "Work continues; waiting for memory" });
  expect(workerState(model(waiting).workers.find(w => w.id === "w")!)).toMatchObject({ icon: "hourglass", label: "Waiting for memory" });
  expect(model(waiting).running.map(w => w.id)).toEqual(["sibling"]);
  const disconnected = { ...waiting, machines: waiting.machines.map(machine => ({ ...machine, connection: "disconnected" as const })) };
  expect(model(disconnected).workers.every(w => !w.resourceWait)).toBe(true);
  expect(document.querySelector('[aria-label="Waiting"]')).toBeNull();
  port.emit(projection("2", resumed));
  await settle();
  expect(sideWord(view(resumed))).toBe("Working");
  expect(model(resumed).workers.every(w => workerState(w).spin)).toBe(true);
  expect(document.querySelector(".ws-wait-list")).toBeNull();
});

it("labels only the affected worker waiting for access and restores it when the wait ends", () => {
  const running: Wire = { phase: "execution", runtimeState: "EXECUTING", executionState: "running" };
  const pending: Wire = { ...running, orchestrationWaits: [
    { node: "a", assignmentRef: "w", revision: "3", reason: "access_wait", nextActor: "owner", resumeWhen: "owner_action" },
  ] };
  const workers = [worker({ status: "working" }), worker({ id: "sibling", status: "working" })];
  const waiting = world(pending, { workers, automatic: true });
  const resumed = world(running, { workers, automatic: true });
  expect(workerState(model(waiting).workers.find(w => w.id === "w")!)).toMatchObject({ icon: "hourglass", label: "Waiting for you" });
  expect(model(waiting).running.map(w => w.id)).toEqual(["sibling"]);
  expect(workerState(model(resumed).workers.find(w => w.id === "w")!).spin).toBe(true);
});

// The service side of a real restart, recorded verbatim by the Rust journeys `waits-restart-handoff-probe` and
// `waits-restart-outage-probe` (`crates/workspace-service/tests/support/waits_restart.rs`): a disposable service ran the real
// runtime with no-paid peers, was stopped, and a second service was bound on the same store files. Each recorded phase holds the
// service's own replies to the three reads (`tasks.get`, `tasks.page`, `tasks.board`). Here the real port answers the window
// from those replies, the connection drops and returns between phases as it does when the service restarts, and the screen
// is checked for absence of future-wait cards even when the service reports waits. The hop from the service socket through the native bridge is not part of
// this test; it is a scripted transport carrying recorded replies. Without the evidence directory the test is skipped and the
// release script reports it as not run.
const evidenceDir = process.env.CORTEX_WAITS_RESTART_EVIDENCE;
type WireWait = { node: string | null; reason: string; nextActor: string; resumeWhen: string; recheckAt?: string | null };
type Recorded = { phase: string; get: { data: { value: { orchestrationWaits?: WireWait[] } } } & Record<string, unknown>; page: unknown; board: unknown };
describe.each(["handoff", "outage"])("waits across a real service restart (recorded %s journey)", variant => {
  it.skipIf(!evidenceDir)("keeps future-wait cards absent across the service restart", async () => {
    const evidence = JSON.parse(readFileSync(`${evidenceDir}/waits-restart-${variant}.json`, "utf8")) as { card: string; project: string; snapshots: Recorded[] };
    expect(evidence.snapshots.map(s => s.phase)).toEqual(expect.arrayContaining(["before-restart", "after-restart", "after-settlement"]));
    let at = 0;
    const phase = () => evidence.snapshots[at];
    const s = scriptedTransport({
      "service.capabilities": () => ({ methods: ["native.query", "native.board"] }),
      "projects.list": () => [{ projectId: evidence.project, displayName: "Waits", canonicalRoot: "/cedar", activation: { actorId: "native" } }],
      "capabilities.get": () => capabilitiesWire(["capabilities.get", "project.snapshot", "history.page"]),
      "native.board": () => phase().board,
      "native.query": raw => {
        const { operation } = raw as { operation: string };
        if (operation === "tasks.page") return phase().page;
        if (operation === "tasks.get") return phase().get;
        return { ...phase().get, data: { type: "history", value: { items: [], nextCursor: null, highWatermark: "0" } } };
      },
      "decisions.list": () => ({ items: [], nextCursor: null, highWatermark: "0" }),
    });
    history.replaceState(null, "", `/m/local/t/${evidence.card}/workers`);
    const root = document.createElement("div"); document.body.append(root);
    dispose = render(() => <Workspace port={createRealPort({ transport: s.transport, actorId: "native", registry: true })} />, root);
    const longSettle = async () => { for (let i = 0; i < 40; i++) await flush(); };
    await longSettle();
    const check = () => {
      expect(document.querySelector('[aria-label="Waiting"]'), phase().phase).toBeNull();
      expect(document.querySelector(".ws-wait-list"), phase().phase).toBeNull();
    };
    check();
    for (let next = 1; next < evidence.snapshots.length; next++) {
      at = next;
      // The service restarted (or went on): the connection drops, returns, and the window reads the project again.
      s.send({ type: "connection", state: "disconnected", reason: "Machine service disconnected" });
      await longSettle();
      s.send({ type: "connection", state: "connected" });
      s.send({ type: "invalidated", projectId: evidence.project, source: "runtime" });
      s.send({ type: "refresh" });
      await longSettle();
      check();
    }
    expect(phase().phase).toBe("after-settlement");
    expect(document.querySelector(".ws-wait-list")).toBeNull();
    expect(s.calls.filter(c => c.operation === "native.query" && (c.message as { operation: string }).operation === "tasks.get")).toHaveLength(0);
  });
});

describe("a replan waiting for a cancelled worker to stop", () => {
  it("names the worker and the reason, never Working, and is not a recovery that waits for the owner", () => {
    const s = world(replan, { automatic: true, workers: [worker({ status: "cancelled", stopping: true, endedReason: "cancelled_by_coordinator" })] });
    const v = view(s);
    expect(v.task.status).not.toBe("needs_you");
    expect(v.unknown).toBe(true);
    expect(v.fact.text).toBe("Waiting for qa-engineer to stop");
    expect(sideWord(v)).toBe("Changing plan");
    expect(stateChip(model(s)).text).toBe("Changing the plan");
    expect(workerState(model(s).workers[0]).label).toBe("Stopping…");
    expect(stopReason("cancelled_worker_stopping:qa-engineer,backend-dev")).toBe("Waiting for qa-engineer and backend-dev to stop. The coordinator cancelled them to change the plan");
  });
  it("another recovery without a reason in an Automatic sprint reads as not confirmed, not as Working", () => {
    const v = view(world({ ...replan, waitReason: null, warnings: ["process_exit_pending"] }, { automatic: true }));
    expect(sideWord(v)).toBe("Not confirmed");
  });
  it("the conversation says who it waits for and why", async () => {
    await mount(world(replan, { workers: [worker({ status: "cancelled", stopping: true })] }));
    expect(document.querySelector(".ws-hold-quiet")?.textContent).toContain("Waiting for qa-engineer to stop. The coordinator cancelled it to change the plan.");
    expect(document.body.textContent).not.toContain("Working…");
  });
});

it("shows an explicit coordinator stop and its reason on the worker card", async () => {
  const w = worker({ id: "old", status: "cancelled", endedReason: "stopped_by_coordinator",
    stopReason: "The owner needs a different approach.", replacedIn: 2 });
  await mount(world(replan, { workers: [w] }), "/m/local/t/t/workers/old");
  document.querySelector<HTMLButtonElement>(".dock-worker-back")!.click(); await settle();
  const card = document.querySelector(".wcard[aria-selected='true']");
  expect(card?.textContent).toContain("Stopped by coordinator");
  expect(card?.textContent).toContain("The owner needs a different approach.");
  expect(workerState({ ...w, stopping: true }).label).toBe("Stopping…");
  expect(workerState({ ...w, stopUnconfirmed: true }).label).toBe("Stop not confirmed");
  expect(workerState({ ...w, endedReason: "stopped_by_owner" }).label).toBe("Stopped by you");
});

describe("refused worker results", () => {
  it.each([false,true])("separates recorded partial work and current actors from refusal history (historical %s)", async earlier => {
    const refused = worker({id:"w1",status:"failed",superseded:earlier || undefined,
      result:{summary:"Updated the guide",objectiveStatus:"partial", remaining:["Run the integration check"],blockerDetail:"Missing fixture",
        outcome:"failed",checks:[{name:"Lint",outcome:"passed",detail:""},{name:"Integration",outcome:"not_run",detail:"Missing fixture"}]},
      resultRefusals:{count:3,code:"open_failed_check",codes:["check_blocker_required","open_failed_check"],missing:["Exact check receipt"]}});
    await mount(world({phase:"execution",runtimeState:"EXECUTING",executionState:"running"},
      {workers:[refused,worker({id:"w2",role:"implementer",status:"working"})]}),"/m/local/t/t/workers/w1");
    const card = document.querySelector<HTMLElement>(".ws-worker-result")!;
    expect(card.textContent).toContain(earlier ? "Earlier attempt · Partially delivered" : "Partially delivered");
    expect(card.textContent).toContain("Run the integration check");
    expect(card.textContent).toContain("Checks · 1 passed · 1 not run");
    expect(card.textContent).toContain("Working on this execution: Implementer");
    const history = card.querySelector<HTMLDetailsElement>(".ws-submission-history")!;
    expect(history.open).toBe(false);
    expect(history.querySelector("summary")?.textContent).toContain("3 refusals");
    history.querySelector("summary")!.click();
    expect(history.open).toBe(true);
    expect(history.textContent).toContain("Exact check receipt");
  });
  it("keeps old refusals without a result or a confirmed actor factual", async () => {
    const refused = worker({id:"old",status:"failed",resultRefusals:{count:1,code:"omitted_failed_check"}});
    await mount(world({phase:"execution",runtimeState:"EXECUTING",executionState:"running"}, {workers:[
      refused,worker({id:"old-run",executionId:"old-execution",role:"old actor",status:"working"}),
      worker({id:"stale",role:"stale actor",status:"working",stale:true})]}),"/m/local/t/t/workers/old");
    const card = document.querySelector(".ws-worker-result")!;
    expect(card.textContent).toContain("Attempt ended without an accepted result");
    expect(card.textContent).toContain("No checks reported.");
    expect(card.textContent).toContain("No worker is confirmed working");
    expect(card.textContent).not.toMatch(/Partially delivered|Working on this execution|Waiting for you/);
  });
  it.each([false,true])("shows an observed pause only while connected and lists missing details once (offline %s)", async offline => {
    const w = worker({id:"old",status:"failed",resultRefusals:{count:1,code:"review_file_coverage_required",missing:["settings.ts (current complete read is missing)"]}});
    const s = world({phase:"paused",runtimeState:"PAUSED",executionState:"paused"}, {workers:[w]});
    const port = await mount(s,"/m/local/t/t/workers/old");
    if (offline) { port.emit({kind:"connection",connection:{state:"disconnected",at:null,reason:null}}); await settle(); }
    const card = document.querySelector(".ws-worker-result")!;
    expect(card.textContent).toContain(offline ? "No worker is confirmed working" : "Task paused.");
    expect(card.textContent?.match(/settings\.ts/g)).toHaveLength(1);
  });
  it.each(["decision","planning"])("shows the confirmed task state when there is no current worker (%s)", async phase => {
    const w = worker({id:"old",status:"failed",resultRefusals:{count:1,code:"omitted_failed_check"}});
    const s = world({phase:"planning",runtimeState:"PLANNING",executionState:"running"}, {workers:[w],decision:phase === "decision"});
    if (!s.sessions.length) s.sessions.push(emptySession("t"));
    s.sessions[0].plan = {revision:2,note:"",nodes:[]};
    await mount(s,"/m/local/t/t/workers/old");
    expect(document.querySelector(".ws-worker-result")?.textContent).toContain(phase === "decision" ? "Waiting for your answer." : "The coordinator is revising the plan.");
  });
  it("every refusal code the audit found reads in words, never generically", () => {
    for (const code of ["review_file_coverage_required", "command_not_settled", "review_predecessor_reports_required", "review_project_revision_changed",
      "failed_check_repair_required", "review_project_revision_unstable", "review_coverage_unfinished", "assignment_blocker_required", "report_sections_missing",
      "open_failed_check", "omitted_failed_check", "check_blocker_required"]) expect(refusalReason(code), code).not.toBe("the runtime refused it");
    expect(refusalReason("review_file_coverage_required", ["README.md (current complete read is missing or stale)"])).toBe("it had not read README.md in full");
    expect(refusalReason("report_sections_missing", ["Findings", "Checks"])).toBe("its report lacked the sections Findings and Checks");
  });
  it("a worker accepted after being sent back reads neutrally; one still refused reads as the problem with its earlier reasons", () => {
    const refusals = { count: 7, code: "review_file_coverage_required", codes: ["review_project_revision_changed", "review_file_coverage_required"], missing: ["README.md (current complete read is missing or stale)"] };
    expect(refusalLine(refusals, true)).toEqual({ tone: "muted", text: "Sent back 7 times before it was accepted (most recently: it had not read README.md in full). Nothing is needed from you." });
    expect(refusalLine(refusals, false)).toEqual({ tone: "st-bad", text: "Its result was refused 7 times: it had not read README.md in full. Earlier: the files changed while it reviewed." });
  });
});

describe("a review that cannot be completed", () => {
  const continuation = (patch: Partial<AutomaticContinuation>): AutomaticContinuation => ({ policy: "automatic_continuation", continuationCount: 9, lastContinuationReason: "review_incomplete", pause: null, ...patch });
  it("names the unreadable item and what the owner can do, and the attempts say what they went to", () => {
    const task = { automaticContinuation: continuation({ reviewDeadEnd: { item: "docs/local-task-execution.md", count: 2 } }), status: "working" as const, observedPhase: "review", archive: null };
    expect(reviewDeadEnd(task)).toBe("The reviewer cannot read docs/local-task-execution.md with its tools, so this review cannot be completed. Close as is, or change the file so it can be read.");
    expect(reviewDeadEnd({ ...task, automaticContinuation: continuation({ reviewDeadEnd: { item: "change_set", count: 3 } }) })).toContain("cannot read the full list of changed files");
    expect(reviewDeadEnd({ ...task, observedPhase: "verification" })).toBeNull();
    expect(attemptsSpentOn({ automaticContinuation: continuation({ spentOn: [{ reason: "review_incomplete", count: 7 }, { reason: "native_session_lost", count: 1 }] }) }))
      .toBe("The attempts went to: the review is incomplete (7 times); the engine session was lost (once).");
  });
  it("pins the dead end when stopped for the owner", async () => {
    const deadEnd = continuation({ reviewDeadEnd: { item: "README.md", count: 2 } });
    const port = await mount(world({ phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user",
      automaticContinuation: deadEnd }, { automatic: true }));
    const card = document.querySelector<HTMLElement>(".chat-review-hold")!;
    expect(card?.textContent).toContain("The reviewer cannot read README.md with its tools");
    expect(button(card, "Close as is…")).toBeTruthy();
    expect(button(document, "See what is needed")).toBeTruthy();
    port.emit(projection("2", world({ phase: "execution", runtimeState: "EXECUTING", executionState: "running", automaticContinuation: deadEnd }, { automatic: true })));
    await settle();
    expect(document.body.textContent).not.toContain("This review cannot be completed");
    expect(button(document, "See what is needed")).toBeFalsy();
    port.emit(projection("3", world({ phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user", automaticContinuation: continuation({ lastContinuationReason: "verification_failed" }) }, { automatic: true })));
    await settle();
    expect(document.querySelector(".chat-review-hold")).toBeNull();
    port.emit(projection("4", world({ phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user", automaticContinuation: continuation({ reviewDeadEnd: { item: "README.md", count: 3 } }) }, { automatic: true })));
    await settle();
    expect(document.querySelector(".chat-review-hold")?.textContent).toContain("This review cannot be completed");
  });
  it("does not pin a stale dead end while the coordinator is working", async () => {
    await mount(world({ phase: "review", runtimeState: "REVIEWING", executionState: "running",
      automaticContinuation: continuation({ reviewDeadEnd: { item: "README.md", count: 2 } }) }, { automatic: true }));
    expect(document.body.textContent).not.toContain("This review cannot be completed");
    expect(button(document, "See what is needed")).toBeFalsy();
  });
});

describe("reason codes in words", () => {
  it("each code the audit found has its own sentence", () => {
    for (const code of ["native_answer_delivery_unconfirmed", "verification_failed", "verification_review_revision_changed", "project_revision_unavailable",
      "native_guidance_delivery_unknown", "unsafe_storage", "completion_unresolved_worker_check", "completion_dropped_failed_check", "completion_worker_check_unverified"]) {
      expect(stopReason(code), code).not.toBe(GENERIC_STATUS);
      expect(stopReason(code), code).not.toBe("The work could not be confirmed as complete");
    }
    expect(stopReason("lost_worker_action_outcome_unknown")).toBe("Whether an action of a lost worker finished is not known");
    expect(stopReason("coordinator_prompt_failed:RuntimeError")).toBe("The coordinator's engine failed while it was working");
    expect(plainReason("Coordinator_Prompt_Failed:runtimeerror")).toBe("The coordinator's engine failed while it was working");
    expect(plainReason("some_new_code:Detail")).toBe(GENERIC_STATUS);
    expect(inTask(GENERIC_STATUS)).toBe("This step stopped for a reason the app cannot describe");
  });
});

describe("failed attempts", () => {
  it("a named dead end, a replaced attempt and a stopping worker read as what they are", () => {
    expect(workerState(worker({ status: "failed", blockerKind: "other_role_work" })).label).toBe("Found problems");
    expect(workerState(worker({ status: "failed", blockerKind: "tool_unavailable" })).label).toBe("Could not run here");
    expect(workerState(worker({ status: "failed", superseded: true, replacedIn: 4 })).label).toBe("Replaced in plan v4");
    expect(workerState(worker({ status: "failed" })).label).toBe("Failed");
  });
  it("attempts of one plan step are grouped under the newest", () => {
    const groups = attemptsByNode([worker({ id: "c", node: "qa" }), worker({ id: "b", node: "docs" }), worker({ id: "a", node: "qa" }), worker({ id: "x" })]);
    expect(groups.map(g => [g.latest.id, g.earlier.map(w => w.id)])).toEqual([["c", ["a"]], ["b", []], ["x", []]]);
  });
  it("the Workers tab folds earlier attempts of a step under its newest", async () => {
    await mount(world({ phase: "execution", runtimeState: "EXECUTING", executionState: "running" }, {
      workers: [worker({ id: "w1", node: "qa", status: "failed", superseded: true, replacedIn: 2 }), worker({ id: "w2", node: "qa", status: "failed", blockerKind: "tool_unavailable" })] }), "/m/local/t/t/workers");
    document.querySelector<HTMLButtonElement>(".work-dock-roster-open")!.click(); await settle();
    const list = document.querySelector<HTMLElement>('[role="tablist"][aria-label="Workers"].wlist')!;
    const toggle = button(list, "Show 1 earlier attempt of this step")!;
    const attempt = (id: string) => list.querySelector<HTMLAnchorElement>(`[role="tab"][href$="/workers/${id}"]`);
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(attempt("w2")?.textContent).toContain("Could not run here");
    expect(attempt("w1")).toBeNull();
    toggle.click(); await settle();
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(attempt("w1")?.textContent).toContain("Replaced in plan v2");
    expect(attempt("w2")?.textContent).toContain("Could not run here");
    toggle.click(); await settle();
    expect(attempt("w1")).toBeNull();
    expect(attempt("w2")).toBeTruthy();
  });
});

describe("See what is needed", () => {
  const hold: AutomaticQueue = { kind: "settlement_blocked", taskId: "t", code: "task_failed", reason: "The last run of this task ended as failed.", needsOwner: true,
    nextActor: "owner", ownerActions: ["allow_repair", "close_as_is"], asks: ["Let the agent repair it"], holdId: "h" } as AutomaticQueue;
  it("is offered with the pinned card it scrolls to", async () => {
    await mount(world({ phase: "failed", runtimeState: "FAILED", executionState: "failed" }, { hold }));
    expect(document.querySelector(".chat-review-hold")).toBeTruthy();
    expect(button(document, "See what is needed")).toBeTruthy();
  });
  it("hides a stale hold and shortcut while work resumes", async () => {
    await mount(world({ phase: "execution", runtimeState: "EXECUTING", executionState: "running" }, { hold, workers: [worker({ status: "working" })] }));
    expect(document.querySelector(".chat-review-hold")).toBeNull();
    expect(button(document, "See what is needed")).toBeFalsy();
  });
  it("hides a stale owner hold while a worker is working even with a waiting snapshot", async () => {
    await mount(world({ phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user" }, { hold, workers: [worker({ status: "working" })] }));
    expect(document.querySelector(".chat-review-hold")).toBeNull();
    expect(button(document, "See what is needed")).toBeFalsy();
  });
  it("hides the hold and the wait line while the coordinator works, and says who works", async () => {
    await mount(world({ phase: "execution", runtimeState: "EXECUTING", executionState: "running" }, { hold }));
    expect(document.querySelector(".chat-review-hold")).toBeNull();
    expect(document.body.textContent).not.toContain("You allowed this");
    // The status capsule is the one live status: the feed carries no working line.
    expect(document.querySelector(".timeline .ws-working")).toBeNull();
  });
  it.each([["review", "Independent review is running"], ["verification", "Verification is running"]])(
    "hides the hold while %s runs without a listed worker and names the actor", async (phase, line) => {
      await mount(world({ phase, runtimeState: phase === "review" ? "REVIEWING" : "VERIFYING", executionState: "running" }, { hold }));
      expect(document.querySelector(".chat-review-hold")).toBeNull();
      expect(document.querySelector(".ws-hold-quiet")).toBeNull();
      expect(document.querySelector(".timeline .ws-working")).toBeNull();
      expect(line).toBeTruthy();
    });
  it("hides the hold while a reviewer worker works", async () => {
    await mount(world({ phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user" }, { hold, workers: [worker({ role: "code-reviewer", status: "working" })] }));
    expect(document.querySelector(".chat-review-hold")).toBeNull();
    expect(document.querySelector(".ws-hold-quiet")).toBeNull();
    const state = world({ phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user" }, { hold, workers: [worker({ role: "code-reviewer", status: "working" })] });
    expect(actorWorking(model(state))).toBe(true);
    expect(actorLine(model(state))).toBe("Waiting for Code reviewer…");
  });
  it("shows the hold when nothing works", async () => {
    await mount(world({ phase: "failed", runtimeState: "FAILED", executionState: "failed" }, { hold }));
    expect(document.querySelector(".chat-review-hold")).toBeTruthy();
  });
  it("is not offered while an open question hides the card and Answer already leads there", async () => {
    await mount(world({ phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user" }, { hold, decision: true }));
    expect(document.querySelector(".chat-review-hold")).toBeNull();
    expect(button(document, "Answer")).toBeTruthy();
    expect(button(document, "See what is needed")).toBeUndefined();
  });
});

it("shows the observed external run and check schedule only for the current assignment", async () => {
  const base = Date.now();
  const job = { runId: "ci-478", open: true, state: "pending", observedAt: base - 20_000,
    nextCheck: base + 60_000, deadline: base + 600_000 };
  const s = world({ phase: "execution", runtimeState: "EXECUTING", executionState: "running" }, {
    workers: [worker({ status: "working", externalWait: job }),
      worker({ id: "prior", status: "working", executionId: "previous", externalWait: { ...job, runId: "ci-old" } })],
  });
  await mount(s);
  const line = document.querySelector('[aria-label="External job"]')!;
  expect(line.textContent).toContain("ci-478");
  expect(line.textContent).toContain("Waiting for external job");
  expect(line.textContent).toMatch(/Pending\s*·\s*confirmed .*ago\s*·\s*next check in .*\s*·\s*deadline in/);
  expect([...line.querySelectorAll("time")].map(t => t.dateTime)).toEqual(
    [job.observedAt, job.nextCheck, job.deadline].map(t => new Date(t).toISOString()));
  expect(document.body.textContent).not.toContain("ci-old");
});

it("keeps a finished external run in Work details without a scheduled recheck", async () => {
  const job = { runId: "ci-finished", open: false, state: "failure", observedAt: 1760000000000, nextCheck: null, deadline: 1760000600000 };
  await mount(world({ phase: "execution", runtimeState: "EXECUTING", executionState: "running" }, {
    workers: [worker({ externalWait: job })],
  }), "/m/local/t/t/workers/w");
  const line = document.querySelector('[aria-label="External job"]')!;
    expect(line.textContent).toContain("External job failed");
  expect(line.textContent).toContain("Failure");
  expect(line.textContent).not.toMatch(/next check|deadline/i);
});


it("does not render a Waiting section for long unassigned future steps", async () => {
  const long = "Prepare the independently verified output and retain the evidence for the next step. ".repeat(12);
  const state = world({ phase: "execution", runtimeState: "EXECUTING", executionState: "running", orchestrationWaits: [
    { node: "later-a", revision: "3", assignmentRef: null, reason: "handoff", nextActor: "runtime", resumeWhen: "coordinator_handoff" },
    { node: "later-b", revision: "3", assignmentRef: null, reason: "dependency:later-a", nextActor: "task", resumeWhen: "dependency_completed" },
  ] }, { workers: [worker({ status: "working", goal: "Active worker", now: null })] });
  if (!state.sessions.length) state.sessions.push(emptySession("t"));
  state.sessions[0].plan = { revision: 3, note: "", nodes: [
    { id: "later-a", title: long + "First", who: "implementer", workerId: null },
    { id: "later-b", title: long + "Second", who: "implementer", workerId: null },
  ] };
  await mount(state, "/m/local/t/t/workers");
  expect(document.querySelector('[aria-label="Waiting"]')).toBeNull();
  expect(document.querySelector(".ws-wait-list")).toBeNull();
  expect(document.body.textContent).toContain("Active worker");
});

describe("actorWorking", () => {
  it("is false for a genuine wait with nothing running and for stopped runs", () => {
    expect(actorWorking(model(world({ phase: "waiting", runtimeState: "WAITING_USER", executionState: "waiting_user" })))).toBe(false);
    expect(actorWorking(model(world({ phase: "failed", runtimeState: "FAILED", executionState: "failed" })))).toBe(false);
  });
  it("is true for a coordinator, review or verification phase and names the actor", () => {
    for (const [phase, runtimeState, line] of [["execution", "EXECUTING", "Working…"], ["review", "REVIEWING", "Independent review is running…"], ["verification", "VERIFYING", "Verification is running…"]] as const) {
      const m = model(world({ phase, runtimeState, executionState: "running" }));
      expect(actorWorking(m)).toBe(true);
      expect(actorLine(m)).toBe(line);
    }
  });
});
