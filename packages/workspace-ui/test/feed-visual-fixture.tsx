import { render } from "solid-js/web";
import { emptyWorkspace, emptySession, type Activity, type Worker } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { createRealPort } from "../src/port/real";
import { inlineToolExample } from "./inline-tool-example";
import { attemptMachine } from "./conversation-attempt-machine";
import "../src/mockup-styles.css";
import "../src/workspace.css";

// Disposable, opt-in fake data and scripted UI responses. No service, engines or real stores.
const s = emptyWorkspace();
s.projects = [{ id: "p", machineId: s.machines[0].id, name: "Project", repository: "/p", openBranch: "main", defaultBranch: "main" }];
s.tasks = [{
    id: "t", projectId: "p", sprintId: null, description: "Inspect the landing page", title: "Inspect the landing page", titleState: "generated", checkout: { kind: "main", branch: "main" }, targetBranch: null, dependencies: [],
    status: "draft", resumeStatus: "working", issue: null, executionId: null, result: null, workspaceDigest: null, acceptance: null, conflict: "none", merge: null, resolvedBy: null, integration: null,
    closedAs: null, notVerifiedByCortex: false, doneAt: null, archive: null, work: "unmerged", process: "stopped", unexpectedChanges: false, purgeBlocker: null,
    settings: { model: "", effort: "", mode: "guarded", language: "auto" },
}];
s.machines[0].connection = "connected";
Object.assign(s.tasks[0], { status: "working", process: "live", executionId: "e", coordinatorRoute: { model: "gpt-6-luna", effort: "medium" } });
const step = (detail: object) => JSON.stringify(detail);
const command = "python3 -B -c 'import html.parser as H, os, re\ns = open(\"index.html\", encoding=\"utf-8\").read()\nclass P(H.HTMLParser):\n    def handle_starttag(self, t, a):\n        self.tags.append((t, dict(a)))'";
const activity: Activity[] = [
  { sequence: 1, kind: "note", text: "Looking at what is already in the project.", at: 1000 },
  { sequence: 2, kind: "tool", text: "mcp__cortex__project_read", at: 1200, args: step({ kind: "read", title: "Read", path: "src/cortex_runtime/orchestration/gateway.py" }) },
  { sequence: 3, kind: "tool", text: "mcp__cortex__project_read", at: 1500, args: step({ kind: "read", title: "Read", path: "packages/workspace-ui/src/selectors.ts" }) },
  { sequence: 4, kind: "command", text: command, at: 2000, args: step({ kind: "execute", title: "Shell", command, output: "12 tags checked\nno problems" }), command: { state: "native", exit: null, took: null, tail: "12 tags checked\nno problems", reason: null } },
  { sequence: 5, kind: "tool", text: "mcp__codebase-memory-mcp__search_graph", at: 2600 },
  { sequence: 6, kind: "edit", text: "mcp__cortex__project_edit", at: 22000, args: step({ kind: "edit", title: "Edit", path: "index.html", oldText: "<h1>Old</h1>", newText: "<h1>Coffee</h1>" }), diff: { add: 1, del: 1, lines: ["-<h1>Old</h1>", "+<h1>Coffee</h1>"] } },
  { sequence: 7, kind: "note", text: "The page builds cleanly. Writing the styles now.", at: 23000 },
  { sequence: 8, kind: "tool", text: "mcp__cortex__project_read", at: 24000, args: step({ kind: "read", title: "Read", path: "styles.css" }) },
  { sequence: 9, kind: "command", text: "npm test", at: 25000, error: true, args: step({ kind: "execute", title: "Shell", command: "npm test", output: "1 failed", status: "failed" }), command: { state: "failed", exit: 1, took: null, tail: "1 failed", reason: null } },
  { sequence: 10, kind: "note", text: "One test failed, so I fixed the selector and it passes. See the [verification notes](https://example.test/verification).", at: 40000 },
];
const worker = (patch: Partial<Worker>): Worker => ({ id: "w", taskId: "t", executionId: "e", role: "frontend-dev", status: "completed", lane: "execution", goal: "Create index.html, styles.css and script.js at the repository root", now: null, waitsFor: null, scope: [], route: { model: "opus-5.5", effort: "high" }, attempt: { n: 1, of: 1 }, elapsedMs: 83000, runningSince: null, context: null, usage: 42000, activity, result: { summary: "The one-page landing is built and checked. It loads nothing from the network, and clicking the call-to-action moves to the contacts block.", checks: [{ name: "Render at 375, 768 and 1440 px", outcome: "passed", detail: "", source: "worker" }], reportId: "r_fixture", edits: [{ path: "index.html", add: 42, del: 3 }] } as Worker["result"], ...patch });
s.workers = [
  worker({ resultRefusals: { count: 0, code: "" } }),
  worker({ id: "w2", role: "reviewer", status: "working", goal: "Review the landing page", result: null, route: null, runningSince: null, elapsedMs: 12000, activity: [{ sequence: 20, kind: "note", text: "Reading the change.", at: 1000 }, { sequence: 21, kind: "tool", text: "mcp__cortex__read_report", at: 2000 }] }),
];
const session = emptySession("t");
session.timeline = [
  { id: "said", kind: "cortex", text: "Starting with what is already in the project." },
  { id: "fold", kind: "fold", text: "Worked 21s, used 3 other tools and read 1 file", steps: [`Workspace step: ${step({ kind: "read", title: "Read", path: "." })}`, "List route options", "Read Git status", "Submit plan"] },
  { id: "line", kind: "cortex", text: "Building the coffee page." },
  { id: "fold2", kind: "fold", text: "Worked 3m 12s, ran 1 command and read 1 file, 1 tool call needs attention", steps: [`Workspace step: ${step({ kind: "read", title: "Read", path: "styles.css" })}`, `Workspace step: ${step({ kind: "execute", title: "Shell", command })}`] },
  { id: "workers", kind: "workers", title: "Workers", workerIds: ["w", "w2"] },
];
s.sessions = [session];
let listeners = new Set<(u: unknown) => void>(), version = 0;
const emit = () => listeners.forEach(f => f({ kind: "projection", scope: "workspace", version: String(++version), state: structuredClone(s) }));
const port: any = {
  mode: "real",
  readWorkerActivity: async () => ({ activity: [
    { sequence: 1, kind: "note", text: "Planning the page in two steps.", at: 1000 },
    { sequence: 2, kind: "tool", text: "mcp__cortex__plan_submit", at: 3000, args: step({ kind: "other", title: "mcp__cortex__plan_submit" }) },
    { sequence: 3, kind: "tool", text: "mcp__cortex__project_read", at: 3500, args: step({ kind: "read", title: "Read", path: "." }) },
    { sequence: 4, kind: "note", text: "Started the frontend worker.", at: 5000 },
  ], activityCursor: null, messages: [] }),
  readReport: async () => ({ reportId: "r_fixture", title: "Landing page", sha256: "a".repeat(64), markdown: "# Done\n\nFixture report.", totalCharacters: 22, nextCursor: null, partial: false }),
  query: async (op: string) => ({ "capabilities.get": { everything: true, operations: [] }, "project.snapshot": [], "project.facts": [], "machine.facts": [] }[op]),
  subscribe: (f: (u: unknown) => void) => { listeners.add(f); setTimeout(emit, 0); return () => listeners.delete(f); },
  // Scripted UI-only responses. Real command execution/persistence is covered by the Python service tests.
  command: async (envelope: any) => {
    const task = s.tasks[0], c = envelope.payload;
    if (c.type === "rerun_check") {
      task.result!.checks[1] = { ...task.result!.checks[1], outcome: "passed", exitCode: 0, output: "Fresh rerun: all assertions passed", detail: "" };
      emit();
    } else if (c.type === "accept_result") {
      task.status = "ready_to_merge";
      task.acceptance = { version: 1, digest: "fixture-digest", at: Date.now(), open: { failed: 0, not_run: 0, unverified: 0 } };
      emit();
    } else throw Error("This fixture only supports Rerun and Accept");
    return { requestId: envelope.requestId, ok: true, outcome: "recorded", message: "Fixture response recorded" };
  },
};
const selectedView = new URLSearchParams(location.search).get("view") ?? "worker";
const query = new URLSearchParams(location.search);
const phoneShell = query.has("phone");
if (selectedView === "worker" && query.has("script")) {
  const path = "packages/workspace-ui/src/port/worker-activity.ts";
  const command = "git diff --stat -- packages/workspace-ui/src/port/worker-activity.ts packages/workspace-ui/src/feed.tsx";
  const calls = [
    { tool: "read_capsule", source: "script" },
    { tool: "tools_discover", query: "read_report project_read project_search tools_discover", source: "script" },
    { tool: "read_report", ref: "r_0123456789ab", source: "script" },
    { tool: "project_read", path, source: "linked" },
    { tool: "command_run", command, source: "linked" },
  ];
  s.workers = [worker({ status: "working", result: null, activity: [
    { sequence: 1, kind: "tool", text: "execute", at: 1000, args: step({ title: "worker-code-reviewer: execute",
      kind: "other", callId: "script", status: "completed", script: true, calls }) },
    { sequence: 2, kind: "tool", text: "mcp__cortex__project_read", at: 1500,
      args: step({ title: "Read", kind: "read", path, status: "completed" }) },
    { sequence: 3, kind: "tool", text: "Shell", at: 1800,
      args: step({ title: "Shell", kind: "execute", command, status: "completed" }) },
  ] })];
}
if (selectedView === "batch-worker" || selectedView === "batch-conversation") {
  port.readReport = async (task: string, id: string) => {
    if (task !== "t" || id !== "r_0123456789ab") throw Error("Report unavailable");
    return {reportId: id, title: "Retry policy review", sha256: "a".repeat(64), markdown: "The retry rule was reviewed.", totalCharacters: 28, nextCursor: null, partial: false};
  };
  const title = "mcp.cortex.read_batch";
  const calls = [
    { id: "docs", tool: "project_read", arguments: { path: "docs/project" } },
    { id: "code", tool: "project_read", arguments: { path: "src/sync/retry.rs" } },
    { id: "test", tool: "project_read", arguments: { path: "tests/sync/retry_policy.rs" } },
    { id: "report", tool: "read_report", arguments: { report_id: "r_0123456789ab" } },
  ];
  const statuses = ["paged", "ok", "not_run", "deferred"];
  const detail = { title, kind: "other", status: "failed", callId: "batch-example", input: JSON.stringify({ calls }),
    batchResults: calls.map(({id, tool}, i) => ({ id, tool, status: statuses[i] })),
    batchNotice: "More pages to read (1). Results retained for a separate read (1).",
    failure: "Did not run: test (project_read: batch_budget_exhausted)." };
  const brief = "Check retry handling in the sync client";
  Object.assign(s.tasks[0], { title: brief, description: brief });
  s.workers = [worker({ status: "working", result: null, goal: brief, activity: [
    { sequence: 1, kind: "note", text: "Checking retry handling against the project notes and tests.", at: 1000 },
    { sequence: 2, kind: "tool", text: title, args: step(detail), at: 1400 },
  ] })];
  session.timeline = [
    { id: "said", kind: "cortex", text: "I’m checking the implementation, tests and review notes together." },
    { id: "batch", kind: "fold", text: "Read batch", steps: ["Workspace step: " + step(detail)] },
  ];
}
if (selectedView === "inline-worker" || selectedView === "inline-conversation") inlineToolExample(s, worker({}));
if (selectedView === "file-wait") {
  const title = "Подготовить частную передачу текущей версии проекта и проверить документы по результатам независимого ревью";
  const paths = Array.from({ length: 8 }, (_, i) => `docs/project/документы-передачи/проверка-результатов-независимого-ревью-раздел-${i + 1}.md`);
  s.tasks.push({ ...s.tasks[0], id: "holder", title, executionId: "h" });
  s.tasks[0].warnings = ["waiting_for_files"];
  s.tasks[0].filesWait = { message: "Waiting for file access", holder: { holderTaskId: "holder", paths, releaseTarget: paths[0] } };
}
if (selectedView === "answered-question") {
  Object.assign(s.tasks[0], { title: "Наблюдение за очередью", description: "Проверь, как выполняются запуски в очереди." });
  const prompt = "Наблюдение за очередью остановлено. Другие задачи могут продолжать работу с общими файлами. Уже запущенные операции продолжаются, остальные источники ожидают своей очереди.\n\nДля дальнейшего наблюдения нужен только временный каталог `.cache/observations/`. Выбор определит, продолжится ли чтение статуса сегодня. Как поступаем?";
  session.decisions = [{ id: "archive", kind: "question", workerId: null, from: "coordinator", at: null, withdrawn: false,
    text: prompt, options: [{ label: "Продолжить сейчас, только с папкой .cache", sub: "Проверять статус до завершения." }, { label: "Остановить наблюдение" }],
    answer: { text: "Продолжить сейчас, только с папкой .cache", at: Date.UTC(2026, 11, 3, 15, 19) } }];
  session.timeline = [
    { id: "before", kind: "cortex", text: "Оба запуска ещё выполняются. Файлы проекта свободны." },
    { id: "pair", kind: "decision", decisionId: "archive" },
    { id: "after", kind: "cortex", text: "Продолжаю наблюдение за очередью и сохраняю результаты во временной папке." },
  ];
}
if (selectedView === "links") {
  s.projects[0].repository = "/fixture";
  s.repos = [{ projectId: "p", remote: "", tree: ["src/app.ts"], sources: { "src/app.ts": "line one\nline two\nline three\n" }, commits: [], branches: [], fetchedAt: null,
    checkouts: [{ id: "p:main", projectId: "p", kind: "main", path: "/fixture", branch: "main", files: [], sources: {}, taskId: null, label: null, base: "main", ahead: 0, behind: 0, behindOf: {}, draft: "", updateConflict: null }] }];
  session.decisions = [{ id: "links", kind: "question", from: "coordinator", workerId: null, at: null,
    text: "Which layout should use `src/app.ts:2`?",
    options: [{ label: "**Keep** the compact layout", sub: "See [design notes](/tmp/mock-workspace/a-very-long-example-design-notes-path-that-must-wrap.md)", optionId: "keep" },
      { label: "Move to `grid`", sub: "Read the final behavior in `src/app.ts:3`.", optionId: "grid" }], answer: null, withdrawn: false }];
  session.timeline = [{ id: "links-reply", kind: "cortex", text: "Start with src/app.ts:2.\nThe related fixture is src/missing.ts." },
    { id: "links-decision", kind: "decision", decisionId: "links" }];
}
if (selectedView === "review") {
  Object.assign(s.tasks[0], {
    title: "Review the local landing page", status: "review", process: "stopped", workspaceDigest: "fixture-digest",
    integrationFacts: { targetBranch: "main", alreadyInTarget: false, sameBranch: true, commitAvailable: true, pendingPaths: ["index.html"], otherUncommitted: false, reason: null, pushStatus: "unknown" },
    result: { version: 1, digest: "fixture-digest", summary: "Created the local landing page. Review the check output, then accept the result.",
      checks: [
        { name: "Markup validation", kind: "automated", outcome: "passed", detail: "", source: "runtime", output: "Valid HTML", command: ["python3", "validate.py"], cwd: "/fixture", exitCode: 0 },
        { name: "Focused tests", kind: "automated", outcome: "failed", detail: "An assertion failed", source: "runtime", output: "Earlier run: expected a heading", command: ["python3", "check.py"], cwd: "/fixture", exitCode: 1, rerunnable: true },
        { name: "Visual judgement", kind: "manual", outcome: "not_run", detail: "Check the page as a person. This item does not block Accept.", rerunnable: false }
      ] }
  });
}
const VIEW: Record<string, string> = { "file-wait": query.has("split") ? "/m/local/t/t/workers/w" : "/m/local/t/t", "inline-worker": "/m/local/t/t/workers/w", "inline-conversation": "/m/local/t/t", "worker-attempts": "/m/local/t/task-1", "answered-question": "/m/local/t/t", "batch-conversation": "/m/local/t/t", "batch-worker": "/m/local/t/t/workers/w", links: "/m/local/t/t", review: "/m/local/t/t/changes", worker: "/m/local/t/t/workers/w", working: "/m/local/t/t/workers/w2", coordinator: "/m/local/t/t/workers/cortex", conversation: "/m/local/t/t", settings: "/settings/app/appearance", board: "/m/local/p/p/board" };
history.replaceState(null, "", VIEW[selectedView] ?? VIEW.worker);
const attemptFixture = selectedView === "worker-attempts" ? attemptMachine(query.has("runningRetry"), query.has("compact")) : null;
const activityReads = { facts: 0, workerRows: 0, verificationRows: 0, detailCalls: 0 };
const attemptTransport = attemptFixture && {
  ...attemptFixture.transport,
  async request(operation: string, message: unknown) {
    const reply = await attemptFixture.transport.request(operation, message);
    if (operation === "machine.call") {
      const { op, params } = message as {op: string; params?: { workerId?: string; verificationRun?: unknown }};
      if (op === "product.facts") {
        const bundle = (reply as {result?: {workers?: Worker[]; product?: {tasks?: Record<string, {verificationCommands?: Activity[]}>}}}).result;
        activityReads.facts++;
        activityReads.workerRows += (bundle?.workers ?? []).reduce((n, worker) => n + worker.activity.length, 0);
        activityReads.verificationRows += Object.values(bundle?.product?.tasks ?? {}).reduce((n, task) => n + (task.verificationCommands?.length ?? 0), 0);
      } else if (op === "workers" && (params?.workerId || params?.verificationRun)) activityReads.detailCalls++;
    }
    return reply;
  },
};
render(() => <Workspace port={attemptTransport ? createRealPort({ transport: attemptTransport, actorId: "owner", registry: true }) : port} shell={phoneShell ? { kind: "phone", machine: () => ({name: "Development", state: "connected", path: "direct", lastConnectedAt: null}), openMachines: () => {}, openSettings: () => {}, retry: () => {}, attach: () => {} } : undefined} openResultTarget={selectedView === "links" ? async () => { throw new Error("Native opening is not available in this fixture."); } : undefined} />, document.getElementById("root")!);
(window as any).fixture = { emit, activityReads };
