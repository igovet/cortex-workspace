// No-paid checks of the Adaptive Auto Dev scenario verdict: `node --test scripts/qualify-dev-auto-verdict.test.mjs`.
import assert from "node:assert/strict";
import test from "node:test";
import { judge } from "./qualify-dev-auto-verdict.mjs";

const selection = { engine: "codex-acp", model: "gpt-6.2-sol", effort: "medium", sufficient: true };
const pin = (id, over = {}, cls = {}) => ({
  id, task_id: "t1", type: "NATIVE_COORDINATOR_ROUTE",
  payload: {
    route_id: "xr_1", parameters: { thought_level: "medium" },
    resolution: {
      source: "auto", strategy: "balanced", selection,
      difficulty: { tier: "standard", target_effort: "medium" },
      classification: { origin: "llm", intent: "investigation", confidence: 0.8, reason_codes: ["single_file"], ...cls },
      ...over,
    },
  },
});
const settings = (mode = "auto") => ({ id: 1, task_id: "t1", type: "NATIVE_TASK_SETTINGS", payload: { settings: { coordinator: { mode } } } });
const done = [{ task_id: "t1", state: "COMPLETED" }];
const fallbackPin = (id, code) => pin(id, { source: "auto_fallback" }, { origin: "fallback", confidence: 0, intent: "other", reason_codes: [code] });

test("a completed task whose final pin is the classifier's passes", () => {
  const v = judge({ tasks: done, events: [settings(), pin(2, { source: "auto_provisional" }, { origin: "fallback", confidence: 0, intent: "other", reason_codes: ["classifier_unavailable"] }), pin(3)] });
  assert.deepEqual(v.failures, []);
  assert.equal(v.pass, true);
  assert.equal(v.outcome, "classified");
  assert.equal(v.pins, 2);
});

test("a fallback pin never passes the classified expectation and keeps its category", () => {
  const v = judge({ tasks: done, events: [settings(), pin(2, { source: "auto_provisional" }), fallbackPin(3, "classifier_engine_error")] });
  assert.equal(v.pass, false);
  assert.equal(v.outcome, "fallback:classifier_engine_error");
  assert.ok(v.failures.some(f => f.includes("not auto")));
});

test("the fast path and a cache hit are not classifier evidence", () => {
  for (const origin of ["fast_path", "cache"]) {
    const v = judge({ tasks: done, events: [settings(), pin(2, {}, { origin })] });
    assert.equal(v.pass, false, origin);
    assert.equal(v.outcome, origin);
  }
});

test("a pending, failed or cancelled task cannot pass, nor can a missed deadline", () => {
  for (const state of ["EXECUTING", "FAILED", "CANCELLED", "BLOCKED", "REVIEWING"]) {
    const v = judge({ tasks: [{ task_id: "t1", state }], events: [settings(), pin(2)] });
    assert.equal(v.pass, false, state);
  }
  assert.equal(judge({ tasks: done, events: [settings(), pin(2)], timedOut: true }).pass, false);
});

test("zero pins, zero tasks, several tasks and a manual task fail", () => {
  assert.equal(judge({ tasks: done, events: [settings()] }).pass, false);
  assert.equal(judge({ tasks: [], events: [] }).pass, false);
  assert.equal(judge({ tasks: [{ task_id: "t1", state: "COMPLETED" }, { task_id: "t2", state: "COMPLETED" }], events: [settings(), pin(2)] }).pass, false);
  assert.equal(judge({ tasks: done, events: [settings("manual"), pin(2)] }).pass, false);
});

test("pins of another task are ignored", () => {
  const other = { ...pin(5), task_id: "t2" };
  assert.equal(judge({ tasks: done, events: [settings(), other] }).pass, false);
});

test("an incomplete resolution, an unsufficient route or a changed effort fails", () => {
  assert.equal(judge({ tasks: done, events: [settings(), pin(2, { selection: { ...selection, sufficient: false } })] }).pass, false);
  assert.equal(judge({ tasks: done, events: [settings(), pin(2, { selection: { ...selection, effort: "high" } })] }).pass, false);
  assert.equal(judge({ tasks: done, events: [settings(), pin(2, { selection: { engine: "codex-acp" } })] }).pass, false);
  assert.equal(judge({ tasks: done, events: [settings(), pin(2, {}, { confidence: 0 })] }).pass, false);
});

test("a later escalation pin is not the classifier's expected final pin", () => {
  const v = judge({ tasks: done, events: [settings(), pin(2), pin(3, { source: "escalation" })] });
  assert.equal(v.pass, false);
  assert.equal(v.outcome, "escalated:classified");
});

const move = (id, kind, pinOver = {}) => ({
  id, task_id: "t1", type: "NATIVE_COORDINATOR_ESCALATED",
  payload: { auto: true, kind, trigger: "x", pin: { route_id: "xr_2", parameters: { thought_level: "high" }, resolution: { source: "escalation", selection: { ...selection, effort: "high" }, difficulty: { tier: "deep" }, classification: { origin: "llm", intent: "investigation", confidence: 0.8, reason_codes: [] }, ...pinOver } } },
});

test("a later real escalation or availability move replaces the classifier's route and fails", () => {
  for (const kind of ["effort", "model", "availability"]) {
    const v = judge({ tasks: done, events: [settings(), pin(2), move(3, kind)] });
    assert.equal(v.pass, false, kind);
    assert.equal(v.outcome, "escalated:classified");
    assert.equal(v.moves, 1);
    assert.ok(v.failures.some(f => f.includes("replaced")));
  }
  // A move recorded before the final pin does not hide that pin.
  assert.equal(judge({ tasks: done, events: [settings(), pin(2), move(3, "effort"), pin(4)] }).pass, true);
});

test("the fallback expectation passes only for a recorded category on a completed task", () => {
  for (const code of ["classifier_no_route", "classifier_launch_failed", "classifier_engine_error", "classifier_timeout"]) {
    const v = judge({ expect: "fallback", tasks: done, events: [settings(), fallbackPin(2, code)] });
    assert.equal(v.pass, true, code);
    assert.equal(v.outcome, `fallback:${code}`);
  }
  assert.equal(judge({ expect: "fallback", tasks: done, events: [settings(), pin(2)] }).pass, false);
  assert.equal(judge({ expect: "fallback", tasks: [{ task_id: "t1", state: "FAILED" }], events: [settings(), fallbackPin(2, "classifier_timeout")] }).pass, false);
  assert.equal(judge({ expect: "bogus", tasks: done, events: [settings(), pin(2)] }).pass, false);
});
