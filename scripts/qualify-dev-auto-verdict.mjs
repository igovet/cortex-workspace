// Pure verdict for the Adaptive Auto Dev desktop scenario (see qualify-dev-auto-driver.mjs).
// It reads only recorded facts (task rows and route-pin / settings events of the disposable
// project's store) and decides whether the observed journey is the one that was expected.
// It never opens the store, never prints task content and never treats an absent signal as a pass.
//
// expect = "classified": the model classifier ran on the light auxiliary route and its answer drove
//   the final coordinator route. A fast path, a cache hit, a fallback, a pending or failed task, a
//   missing/duplicated task or a pin that is not the classifier's all fail.
// expect = "fallback": the negative control. The task must still complete on the safe route with a
//   recorded classifier failure category; a classified run fails this expectation.

export const TERMINAL = ["COMPLETED", "FAILED", "CANCELLED", "BLOCKED"];
/** The safe, bounded failure categories the runtime keeps when the classifier yields nothing. */
export const FALLBACK_CODES = [
  "classifier_no_route", "classifier_launch_failed", "classifier_engine_error",
  "classifier_timeout", "classifier_invalid", "classifier_unavailable",
  "classifier_engine_failed", "classifier_engine_unavailable", "classifier_engine_busy",
  "classifier_permission_requested", "classifier_model_refused", "classifier_tool_call",
  "classifier_no_answer",
];
const obj = value => (typeof value === "object" && value !== null && !Array.isArray(value) ? value : null);
const text = value => (typeof value === "string" && value.length > 0 ? value : null);

/**
 * @param {{expect?: "classified"|"fallback", timedOut?: boolean,
 *   tasks: {task_id: string, state: string}[],
 *   events: {id: number, task_id: string, type: string, payload: unknown}[]}} input
 * @returns {{pass: boolean, outcome: string, expect: string, failures: string[], taskId: string|null,
 *   taskState: string, pins: number, final: object|null}}
 */
export function judge({ expect = "classified", timedOut = false, tasks = [], events = [] }) {
  const failures = [];
  const fail = reason => failures.push(reason);
  if (!["classified", "fallback"].includes(expect)) fail(`unknown expectation ${expect}`);

  // The task is bound uniquely: the disposable project must hold exactly one task.
  const task = tasks.length === 1 ? tasks[0] : null;
  if (tasks.length !== 1) fail(`expected exactly one task, found ${tasks.length}`);
  const taskId = task ? task.task_id : null;
  const taskState = task ? String(task.state) : "none";
  if (task && taskState !== "COMPLETED") {
    fail(TERMINAL.includes(taskState) ? `task ended ${taskState}, not COMPLETED` : `task still ${taskState} (not finished)`);
  }
  if (timedOut) fail("observation deadline passed before the task finished");

  const mine = taskId ? events.filter(e => e.task_id === taskId) : [];
  const settings = [...mine].reverse().find(e => e.type === "NATIVE_TASK_SETTINGS");
  if (task && obj(obj(obj(settings?.payload)?.settings)?.coordinator)?.mode !== "auto") fail("the task's coordinator mode is not auto");

  const pins = mine.filter(e => e.type === "NATIVE_COORDINATOR_ROUTE").sort((a, b) => a.id - b.id);
  // A runtime move (escalation or availability fallback) is recorded as NATIVE_COORDINATOR_ESCALATED and
  // carries the new pin under `pin`. The effective final route is the latest of both record kinds in event order.
  const moves = mine.filter(e => e.type === "NATIVE_COORDINATOR_ESCALATED").sort((a, b) => a.id - b.id);
  if (task && pins.length === 0) fail("no coordinator route pin was recorded for the task");
  const lastPin = pins.length ? pins[pins.length - 1] : null;
  const lastMove = moves.length ? moves[moves.length - 1] : null;
  const moved = lastMove !== null && (lastPin === null || lastMove.id > lastPin.id);
  const last = moved ? obj(obj(lastMove.payload)?.pin) : lastPin ? obj(lastPin.payload) : null;
  const moveKind = moved ? text(obj(lastMove.payload)?.kind) ?? "unspecified" : null;
  if (moved) fail(`the classifier's route was replaced by a later runtime move (${moveKind}); the final route is not the classifier's`);
  const resolution = obj(last?.resolution);
  const classification = obj(resolution?.classification);
  const selection = obj(resolution?.selection);
  const source = text(resolution?.source);
  const origin = text(classification?.origin);
  const codes = Array.isArray(classification?.reason_codes) ? classification.reason_codes.filter(c => typeof c === "string") : [];
  const confidence = typeof classification?.confidence === "number" ? classification.confidence : null;
  if ((pins.length || moved) && !resolution) fail("the final pin records no Auto resolution");

  let outcome = "none";
  if ((pins.length || moved) && resolution) {
    if (origin === "llm") outcome = "classified";
    else if (origin === "fast_path") outcome = "fast_path";
    else if (origin === "cache") outcome = "cache";
    else if (origin === "declared") outcome = "declared";
    else if (origin === "fallback") outcome = `fallback:${codes.find(c => c.startsWith("classifier_")) ?? "unspecified"}`;
    else outcome = "unknown";
    if (source === "escalation" || moved) outcome = `escalated:${outcome}`;
  }

  if (expect === "classified" && (pins.length || moved) && resolution) {
    if (source !== "auto") fail(`the final pin source is ${source ?? "absent"}, not auto`);
    if (origin !== "llm") fail(`the final classification origin is ${origin ?? "absent"}, not llm`);
    if (!(confidence !== null && confidence > 0 && confidence <= 1)) fail("the classification confidence is not a real value above 0");
    if (codes.some(c => c.startsWith("classifier_") || c.startsWith("fast_path"))) fail("the classification carries a fallback or fast-path reason");
    if (!text(classification?.intent)) fail("the classification has no task type");
  }
  if (expect === "fallback" && (pins.length || moved) && resolution) {
    if (source !== "auto_fallback") fail(`the final pin source is ${source ?? "absent"}, not auto_fallback`);
    if (origin !== "fallback") fail(`the final classification origin is ${origin ?? "absent"}, not fallback`);
    if (!codes.some(c => FALLBACK_CODES.includes(c))) fail("no classifier failure category is recorded");
  }
  if ((pins.length || moved) && resolution) {
    // Both expectations need a complete, sufficient resolved route that the launch parameters match.
    const effort = text(selection?.effort);
    if (!text(selection?.engine) || !text(selection?.model) || !effort) fail("the final pin lacks the resolved engine, model or effort");
    else if (obj(last?.parameters)?.thought_level !== undefined && last.parameters.thought_level !== effort) fail("the pinned launch effort differs from the resolved effort");
    if (selection?.sufficient !== true) fail("the resolved route is not recorded as sufficient");
    if (!text(obj(resolution.difficulty)?.tier)) fail("the final pin records no tier");
  }

  return {
    pass: failures.length === 0,
    outcome, expect, failures, taskId, taskState, pins: pins.length, moves: moves.length,
    final: resolution ? {
      source, origin, confidence, reasonCodes: codes, intent: text(classification?.intent),
      tier: text(obj(resolution.difficulty)?.tier), targetEffort: text(obj(resolution.difficulty)?.target_effort),
      engine: text(selection?.engine), model: text(selection?.model), effort: text(selection?.effort), strategy: text(resolution.strategy),
    } : null,
  };
}
