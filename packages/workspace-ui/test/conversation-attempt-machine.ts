import { emptyWorkspace, type Activity, type TaskSession, type Worker } from "@cortex/workspace-domain";
import type { HistoryRow } from "@cortex/workspace-contract";
import { capabilitiesWire, scriptedTransport, snapshot, wireTask } from "./support";

export function attemptMachine(runningRetry = false, compact = false) {
  const revision = "b".repeat(64), taskId = "task-1";
  const config = emptyWorkspace().machines[0].config;
  const task = wireTask({ taskId, title: "Retry handling", titleAvailability: "available", description: "Fix retry delays in the sync client.",
    executionId: "e", phase: "execution", runtimeState: "EXECUTING", executionState: "running" });
  const firstRoute = { model: "sonnet", modelLabel: "Sonnet", effort: "medium", engine: "claude-agent-acp" };
  const retryRoute = { model: "gpt-6.2-astra", modelLabel: "GPT-6.2 Astra", effort: "high", engine: "codex-acp" };
  const first: Worker = { id: "assignment-a", runtimeAttemptId: "attempt-a", executionId: "e", taskId, role: "implementation", roleLabel: "Implementation worker",
    status: "failed", lane: "execution", goal: "Check retry handling", now: null, waitsFor: null, scope: [],
    route: firstRoute,
    attempt: { n: 1, of: 2 }, elapsedMs: 180_000, runningSince: null, context: null, usage: null, activity: [], result: null };
  const last: Worker = { ...first, id: "assignment-b", runtimeAttemptId: "attempt-b", status: runningRetry ? "working" : "completed", attempt: { n: 2, of: 2 }, elapsedMs: 242_000,
    route: retryRoute,
    activityPartial: true, activityCursor: "earlier", activity: [
      { sequence: 10, at: 101, kind: "edit", text: "Edited", code: "src/sync/retry.rs", diff: { add: 2, del: 1, lines: ["@@ fn next_delay", "-    0", "+    let scale = 1u64 << attempt.min(5);", "+    self.base_ms * scale"] } },
      { sequence: 11, at: 102, kind: "command", text: "docker ps", command: { state: "passed", exit: 0, took: null, reason: null, tail: "private process list" } },
      { sequence: 12, at: 103, kind: "note", text: "Only visible inside the worker." },
      { sequence: 13, at: 104, kind: "command", text: "cargo test -p sync retry", verificationCheck: "Retry policy tests", toolCallRef: "native-command:1234",
        commandOutputRef: { attemptId: "attempt-b", toolCallRef: "native-command:1234" }, command: { state: "passed", exit: 0, took: null, reason: null, tail: "" } },
    ],
    result: runningRetry ? null : { checks: [{ name: "Docker containers", outcome: "passed", detail: "", source: "worker" }], summary: "The sync client now backs off when a response omits Retry-After.", reportId: "r_aabbccddeeff" } };
  const workers = [last, first];
  const archived: Worker[] = [];
  const older: Activity = { sequence: 7, at: 99, kind: "edit", text: "Edited", code: "tests/retry.rs", diff: { add: 1, del: 0, lines: ["+assert!(delay > 0);"] } };
  const runtime: Activity = { sequence: 20, at: 105, kind: "command", text: "npm run verify", verificationRun: "verification-3", verificationIndex: 0,
    command: { state: "failed", exit: 1, reason: null, took: null, tail: "Retry timing assertion failed." } };
  const skipped: Activity = { ...runtime, sequence: 21, at: 106, text: "npm run test:isolated", verificationIndex: 1,
    command: { state: "failed", exit: null, reason: "native_verification_sandbox_unavailable", took: null, tail: "" } };
  const items: HistoryRow[] = [
    { kind: "assistant", text: "I’ll trace the retry path and check the change against the sync tests." },
    { kind: "system", text: null, workerDispatch: { workerId: first.id, attemptId: first.runtimeAttemptId!, route: firstRoute } },
    { kind: "assistant", text: "The retry rule needs one more change. I’ll send the updated scope to the implementation worker." },
    { kind: "system", text: null, workerDispatch: { workerId: last.id, attemptId: last.runtimeAttemptId!, route: retryRoute } },
    ...(runningRetry ? [] : [
      { kind: "assistant", text: "The implementation is ready for independent review." },
      { kind: "system", text: null, verificationStart: "verification-3" },
    ]),
  ].map((row, i) => ({ ...row, historyId: "h" + i, sequence: String(i + 1), revision: "1", recordedAt: new Date(1700000000000 + i * 1000).toISOString(), availability: "available", toolStatus: null }));
  const pages = [items.slice(0, 3), items.slice(3)];
  const gate: { read?: () => Promise<void>; plan?: () => Promise<void> } = {};
  const plan: NonNullable<TaskSession["plan"]> & { version: number } = { revision: 1, version: 1, note: "Keep API compatibility", nodes: [
    { id: "retry", workerId: last.id, who: last.role, title: "Check retry policy" },
    { id: "review", workerId: null, who: "code-reviewer", title: "Review retry policy" },
  ] };
  const planHistory = new Map<number, Pick<typeof plan, "history" | "historyCursor" | "historyMore">>();
  const planSummary = { revision: plan.revision, version: plan.version, done: 1, total: plan.nodes.length };
  const planFacts: number[] = [];
  const transport = scriptedTransport({
    "service.capabilities": () => ({ methods: ["machine.call", "executions.control", "native.open_editor", "native.open_editor.vscode", "native.reveal_file"], machine: true }),
    "projects.list": () => [{ projectId: "p", displayName: "Sync", canonicalRoot: "/sync", activation: {} }],
    "capabilities.get": () => capabilitiesWire(["capabilities.get", "project.snapshot", "decisions.list", "history.page", "executions.get", "reports.read"], 25),
    "project.snapshot": () => snapshot("5", [task]),
    "decisions.list": () => ({ items: [], nextCursor: null, highWatermark: "5", decisionRevision: revision }),
    "history.page": raw => {
      const cursor = (raw as { cursor?: string }).cursor;
      return { items: pages[cursor ? 1 : 0], nextCursor: cursor ? null : "p2", highWatermark: "5", decisionRevision: revision };
    },
    "executions.get": () => ({ executionId: "e", taskId, version: "2", runtimeTaskId: "runtime", acpSessionId: "session", runtimePlanRevision: "1", ownerEpoch: "1", state: "running", warnings: [], resultId: null }),
    "reports.read": () => ({ reportId: "r_aabbccddeeff", title: "Sync retry verification", sha256: "a".repeat(64), markdown: "The sync tests passed.", totalCharacters: 22, nextCursor: null, partial: false }),
    "machine.call": async raw => {
      const { op, params } = raw as { op: string; params?: { taskId?: string; planDetail?: boolean; historyCursor?: number; planSummaryOnly?: boolean; workerId?: string; cursor?: string; attemptId?: string; toolCallRef?: string; workerSummaryOnly?: boolean; verificationSummaryOnly?: boolean; verificationRun?: {runId: string} } };
      if (op === "workers" && params?.planDetail) {
        await gate.plan?.();
        if (params.taskId !== taskId) return { ok: false, code: "invalid_task" };
        if (params.historyCursor === undefined) return { ok: true, result: structuredClone(plan) };
        const page = planHistory.get(params.historyCursor);
        return page ? { ok: true, result: structuredClone({ ...plan, historyMore: false, historyCursor: undefined, ...page }) }
          : { ok: false, code: "invalid_history_cursor" };
      }
      if (op === "workers" && (params?.workerId || params?.verificationRun)) await gate.read?.();
      if (op === "workers" && params?.verificationRun) return { ok: true, result: { commands: [runtime, skipped], nextCursor: null } };
      if (op === "workers" && compact && params?.workerSummaryOnly) return {ok:true,result:workers.map(w => ({...w, activity: [], activityCursor: undefined, activityDeferred: true, result: null}))};
      if (op === "workers") return { ok: true, result: structuredClone(params?.cursor === "earlier" && params.workerId === last.id ? [{ ...last, activity: [older], activityCursor: null }] : params?.workerId ? [...workers, ...archived].filter(w => w.id === params.workerId) : workers) };
      if (op === "repo.snapshot") return { ok: true, result: { projectId: "p", openBranch: "main", defaultBranch: "main", remote: "", tree: ["src/sync/retry.rs"], sources: {}, commits: [], branches: [], fetchedAt: null,
        checkouts: [{ id: "p:main", projectId: "p", kind: "main", branch: "main", path: "/sync", taskId: null, label: null, base: "main", ahead: 0, behind: 0, behindOf: {}, files: [], draft: "", sources: {}, updateConflict: null }] } };
      if (op === "config.read") return { ok: true, result: { config, connections: [], tokens: {}, usage: [] } };
      if (op === "project.config.read") return { ok: true, result: { value: { revisions: {} }, tokens: {} } };
      if (op === "product.read") {
        const workerPlan = compact && params?.planSummaryOnly ? planSummary : plan;
        if (params?.planSummaryOnly) planFacts.push("nodes" in workerPlan ? workerPlan.nodes.length : 0);
        return { ok: true, result: { tasks: { [taskId]: { workerPlan,
          ...(compact && params?.verificationSummaryOnly ? { verificationRuns: [{runId: runtime.verificationRun, count: 2, state: "failed", at: runtime.at}] } : { verificationCommands: [runtime, skipped] }) } }, sprints: [], messages: [] } };
      }
      if (op === "command.output" && params?.attemptId === "attempt-b" && params.toolCallRef === "native-command:1234") {
        const chunk = "test retry::backs_off ... ok\ntest result: 1 passed, 0 failed";
        return { ok: true, result: { operation: "command_run", status: "passed", argv: ["cargo", "test", "-p", "sync", "retry"], cwd: "/sync", exitCode: 0, signal: null, failure: null,
          output: { state: "available", chunk, encoding: "utf-8", offset: 0, byteLength: chunk.length, totalBytes: chunk.length, nextOffset: null, truncated: false, captureComplete: true, complete: true } } };
      }
      return { ok: true, result: {} };
    },
  });
  return { ...transport, workers, archived, pages, gate, plan, planSummary, planFacts, planHistory };
}
