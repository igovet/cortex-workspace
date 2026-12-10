// Disposable rendered fixture: actual Workspace and RealPort, with no store, engine, or native account.
import { render } from "solid-js/web";
import { emptyWorkspace, LOCAL_MACHINE_ID, routeIdOf, type Worker } from "@cortex/workspace-domain";
import { Workspace, createRealPort } from "../src";
import { capabilitiesWire, scriptedTransport, wireTask } from "./support";

const query = new URLSearchParams(location.search);
const p = "display-fixture";
const task = "display-task";
const recorded = "accepted-task";
// The Git view is entirely scripted: even a confirmed Push terminates in this transport.
const gitView = query.get("view") === "git";
const gitReplies: Record<string, { code: string; message: string }> = {
  generic: { code: "git_failed", message: "Git refused this operation. Inspect the checkout in Git; no automatic retry was made." },
  transport: { code: "remote_unreachable", message: "The remote could not be reached or does not exist. Nothing was pushed. Check the network and the remote's address in Git settings, then try again." },
  auth: { code: "git_auth_failed", message: "The remote did not accept this machine's credentials. Nothing was pushed. Check your Git login or SSH key for this remote in the terminal (Ctrl+J), then try again." },
};
const gitCalls: unknown[] = [];
const repo = { projectId: p, hasGit: true, remote: "origin", tree: [], sources: {}, commits: [], branches: [], fetchedAt: null, openBranch: "dev", defaultBranch: "main",
  checkouts: [{ id: `${p}:main`, projectId: p, kind: "main", branch: "dev", path: "/disposable", taskId: null, label: null, base: "origin/dev", upstream: "origin/dev", ahead: 1, behind: 0, behindOf: {}, draft: "", sources: {}, updateConflict: null, files: [] }] };
// `?activity=N`: the working worker starts with N recorded notes (none by default), and `displayFixture.appendActivity(n)`
// records n more as a live update would, so the worker pane's scrolling and Latest control can be observed.
const notes = (from: number, count: number): Worker["activity"] => Array.from({ length: count }, (_, i) => ({
  sequence: from + i, kind: "note" as const, at: 1_790_000_000_000 + (from + i) * 1000,
  text: `Synthetic worker note ${from + i}: the scripted worker reports a step of its work in one paragraph.`,
}));
const working: Worker = {
  id: "worker", taskId: task, executionId: "execution", role: "general", status: "working",
  lane: "execution", goal: "Keep display stable", activity: notes(1, Math.max(0, Number(query.get("activity")) || 0)), now: null, waitsFor: null,
  scope: [], route: null, attempt: { n: 1, of: 1 }, elapsedMs: null, runningSince: null,
  context: null, usage: null, result: null,
};
const config = emptyWorkspace().machines[0].config;
const models = [
  ["codex-acp", "astra", "Astra"],
  ["claude-agent-acp", "opus", "Opus"],
] as const;
for (const [engine, id, label] of models) {
  config.catalogue[engine].models = [{ id, routeId: routeIdOf(engine, id), label, efforts: ["high"], observed: true }];
  config.setup[engine].status = "connected";
  config.surfaces.routing.engines[engine].enabled = [id];
}
config.surfaces.user_defaults.coordinator = { engine: "codex-acp", model: "astra", effort: "high", parameters: {} };

// `?view=coordinator`: the task's Coordinator Auto control with a test-only catalogue and a resolved route. The data is
// scripted here; no engine, account or service is involved, and the control's saves stop at the scripted transport.
const sprintSurface = query.get("sprint");
const sprintId = "routing-sprint";
const coordinatorView = query.get("view") === "coordinator";
const LUNA = routeIdOf("codex-acp", "gpt-6-luna");
let autoChoice = { mode: "auto", strategy: sprintSurface === "member" ? "quality" : "balanced", adaptiveEscalation: true };
const savedSettings: unknown[] = [];
if (coordinatorView) {
  config.catalogue["codex-acp"].models = [
    { id: "gpt-6-luna", routeId: LUNA, label: "6 Luna", efforts: ["low", "high"], observed: true },
    { id: "gpt-6-sol", label: query.has("long") ? "An exceptionally long model display name for responsive testing" : "6 Sol", efforts: ["high", "xhigh"], observed: true },
  ];
  config.surfaces.routing.engines["codex-acp"].enabled = ["gpt-6-luna", "gpt-6-sol"];
  config.surfaces.routing.coordinatorModels = [{ engine: "codex-acp", model: "gpt-6-luna", tiers: { light: { min: "low", max: "high" } } }];
  config.surfaces.auxiliary_models = { task_classification: { engine: "codex-acp", model: "gpt-6-luna", effort: "low" } };
  config.surfaces.user_defaults.coordinator = { engine: "codex-acp", model: "gpt-6-luna", effort: "high", parameters: {} };
}
// The coordinator dock's changing data, for `?view=coordinator`: `workers=N` workers, the lead's `summary=TEXT`, `queue=N` queued
// owner messages and `history=N` coordinator replies. `displayFixture.dock({...})` changes any of them as a live update would.
const dock = { workers: Math.max(1, Number(query.get("workers")) || 1), summary: query.get("summary") ?? "", queue: Number(query.get("queue")) || 0, history: Number(query.get("history")) || 0 };
const teamOf = (): Worker[] => coordinatorView ? [{ ...working, now: dock.summary || null }, ...Array.from({ length: dock.workers - 1 }, (_, i): Worker => ({
  ...working, id: `worker-${i + 2}`, executionId: `execution-${i + 2}`, roleLabel: `Synthetic developer ${i + 2}`, activity: [],
  status: i % 7 === 3 ? "failed" : i % 3 === 0 ? "working" : "completed", now: dock.summary || null }))] : [working];
const queuedOf = () => coordinatorView ? Array.from({ length: dock.queue }, (_, i) => ({ id: `queued-${i + 1}`, taskId: task, workerId: null,
  text: `Synthetic queued message ${i + 1}: ${"please also check the narrow layout and keep the draft. ".repeat(i % 3 === 0 ? 4 : 1)}`.trim(),
  mode: "queue", delivery: "queued", at: 1_790_000_000_000 + i, deliveredAt: null, failure: null })) : [];
const historyOf = () => coordinatorView ? Array.from({ length: dock.history }, (_, i) => ({ kind: "assistant", historyId: `h${i + 1}`, sequence: String(i + 1), revision: "1",
  recordedAt: new Date(1_790_000_000_000 + i * 1000).toISOString(), availability: "available", toolStatus: null,
  text: `Synthetic coordinator reply ${i + 1}. ${"The scripted coordinator reports progress in one paragraph of ordinary length. ".repeat(1 + i % 3)}` })) : [];
/** The runtime's Adaptive Auto record of the scripted task, as the service reports it on the task. */
const recordedStrategy = () => query.get("resolution") === "stale" ? "fast" : autoChoice.strategy;
const resolvedRoute = () => ({
  ...autoChoice,
  strategy: recordedStrategy(),
  resolution: {
    source: "auto", strategy: recordedStrategy(),
    classification: { intent: "debugging", confidence: 0.92, reason_codes: ["performance_investigation", "cross_module"], origin: "llm" },
    difficulty: { tier: "deep", target_effort: "high", capped: false },
    selection: { engine: "codex-acp", model: "gpt-6-sol", effort: "xhigh", class: "deep", guard: "economy", decided_by: "cost", cost_basis: "observed", sufficient: true, used_percent: 20, candidates: 2 },
  },
  escalations: [],
});

let legacy = query.has("legacy"), phase = 1, high = 1, failDetails = false, failBoard = false;
let boardReads = 0, detailReads = 0, factsReads = 0;
let releaseFacts: (() => void) | undefined;
const settings = (opus: boolean) => ({
  model: coordinatorView ? LUNA : opus ? routeIdOf("claude-agent-acp", "opus") : routeIdOf("codex-acp", "astra"),
  effort: "high", mode: "guarded", language: "en",
  ...(coordinatorView ? { coordinator: autoChoice } : {}),
});
function product(board: boolean) {
  return { tasks: {
    [task]: { settings: { ...settings(!(legacy && board) && phase === 1), ...(sprintSurface === "member" ? { model: "" } : {}) },
      ...(sprintSurface === "member" ? { sprintId } : {}) },
    [recorded]: { status: "done", closedAs: "as_is", title: "Accepted result fixture",
      doneAt: 1_790_000_000_000, acceptance: { version: String(59000 + phase), displayVersion: legacy && board ? 59000 + phase : phase, digest: `result-${phase}` } },
  }, sprints: sprintSurface ? [{ id: sprintId, projectId: p, description: "Sprint routing fixture", title: "Sprint routing fixture",
    runMode: "manual", planning: sprintSurface === "planning" ? "planning" : "created",
    ...(sprintSurface === "planning" ? { planningTaskId: task } : {}), taskIds: sprintSurface === "member" ? [task] : [],
    settings: { ...settings(false), coordinator: { ...autoChoice, strategy: "balanced" } }, queueState: "idle", pauseReason: null, targetBranch: null, plan: null, conversation: [],
    materializedVersion: sprintSurface === "member" ? 1 : null }] : [], messages: queuedOf() };
}
const { transport, send } = scriptedTransport({
  "service.capabilities": () => ({ methods: ["machine.call", "native.query", "native.board"], machine: true }),
  "projects.list": () => [{ projectId: p, displayName: "Display fixture", canonicalRoot: "/disposable", activation: {} }],
  "capabilities.get": () => capabilitiesWire(["capabilities.get", "project.snapshot", "decisions.list", "history.page"]),
  "native.board": () => ({
    protocol: { major: 2, mapping: 2 }, projectId: p, generation: "fixture", version: String(high), highWatermark: String(high),
    data: { type: "board", value: { highWatermark: String(high), nextCursor: null, items: [
      wireTask({ taskId: task, version: String(high), title: "Working fixture",
        executionId: "execution", executionState: "running",
        ...(sprintSurface === "planning" ? { planningSprintId: sprintId, phase: "planning", runtimeState: "PLANNING" } as const
          : { phase: "execution", runtimeState: "EXECUTING" } as const),
        ...(coordinatorView && query.get("resolution") !== "absent" ? { coordinatorResolution: resolvedRoute() } : {}) }),
      wireTask({ taskId: recorded, title: "Accepted result fixture",
        executionId: "done", phase: "result", runtimeState: "COMPLETED", executionState: "result" }),
    ] } },
  }),
  "decisions.list": () => {
    detailReads++;
    if (failDetails) throw new Error("Disposable conversation read failure");
    return { items: [], nextCursor: null, highWatermark: String(high) };
  },
  "history.page": () => { const items = historyOf(); return { items, nextCursor: null, highWatermark: String(items.length) }; },
  // The coordinator view reads its scripted conversation through the native read, whole, in one page either way.
  "native.query": raw => {
    const { operation } = raw as { operation?: string };
    if (!coordinatorView || (operation !== "history.page" && operation !== "history.earlier" && operation !== "history.tail")) throw new Error("No answer scripted for native.query");
    const items = historyOf();
    return { protocol: { major: 2, mapping: 2 }, projectId: p, generation: "fixture", version: String(high), highWatermark: String(high),
      data: { type: "history", value: { items, nextCursor: null, highWatermark: String(items.length) } } };
  },
  // A task setting the owner saves is recorded and kept, as the service keeps it: the page reads it back from here.
  "executions.control": raw => {
    const { action, settings } = raw as { action?: string; settings?: { coordinator?: typeof autoChoice } };
    if (action === "task_settings" && settings) {
      savedSettings.push(settings);
      if (settings.coordinator) autoChoice = { ...settings.coordinator };
    }
    return {};
  },
  "machine.call": raw => {
    const { op } = raw as { op: string };
    const ok = (result: unknown) => ({ ok: true, result });
    switch (op) {
      case "product.board":
        boardReads++;
        if (failBoard) return { ok: false, code: "fixture_failure" };
        return ok(product(true));
      case "product.read": {
        factsReads++;
        const value = ok(product(false));
        if (query.has("compact") && !releaseFacts && factsReads === 1) {
          return new Promise(resolve => { releaseFacts = () => resolve(value); });
        }
        return value;
      }
      case "workers": return ok(teamOf());
      case "repo.snapshot": return ok(gitView ? repo : null);
      case "git": {
        const { params } = raw as { params?: { action?: string } };
        if (!gitView || params?.action !== "push") return { ok: false, code: "unsupported", message: "Not scripted." };
        gitCalls.push(params);
        return { ok: false, ...(gitReplies[query.get("case") ?? "generic"] ?? gitReplies.generic) };
      }
      case "project.config.read": return ok({ value: {}, tokens: {} });
      case "config.read": return ok({ config: structuredClone(config), connections: [], tokens: {}, usage: [] });
      default: return ok({});
    }
  },
});
const base = `/m/${LOCAL_MACHINE_ID}`;
const view = query.get("view");
history.replaceState(null, "", sprintSurface === "planning" ? `${base}/p/${p}/s/${sprintId}/planning` : view === "git" ? `${base}/p/${p}/git` : view === "workers" ? `${base}/t/${task}/workers/worker`
  : view === "chat" || view === "coordinator" ? `${base}/t/${task}` : `${base}/p/${p}/board`);
Object.assign(window, { displayFixture: {
  update(change: { phase?: number; failBoard?: boolean; failDetails?: boolean; legacy?: boolean } = {}) {
    phase = change.phase ?? phase;
    legacy = change.legacy ?? legacy;
    failBoard = change.failBoard ?? failBoard;
    failDetails = change.failDetails ?? failDetails;
    high++;
    send({ type: "invalidated", projectId: p });
  },
  releaseFacts: () => releaseFacts?.(),
  appendActivity(count = 1) {
    working.activity = [...working.activity, ...notes(working.activity.length + 1, count)];
    high++;
    send({ type: "invalidated", projectId: p });
  },
  dock(change: Partial<typeof dock> = {}) {
    Object.assign(dock, change);
    high++;
    send({ type: "invalidated", projectId: p });
  },
  savedSettings: () => structuredClone(savedSettings),
  gitCalls: () => structuredClone(gitCalls),
  counts: () => ({ boardReads, detailReads, factsReads }),
} });
render(() => <Workspace port={createRealPort({ transport, actorId: "render-fixture", registry: true, streamFactsMs: 40 })} />,
  document.getElementById("root")!);
