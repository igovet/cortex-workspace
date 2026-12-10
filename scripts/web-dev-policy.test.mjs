import test from "node:test";
import assert from "node:assert/strict";
import { createPolicy } from "./web-dev-policy.mjs";

const idle = createPolicy(false), live = createPolicy(true);
const wire = operation => ({ operation, projectId: "p" });

test("live mode routes workspace operations the UI sends", () => {
  for (const op of ["decisions.answer", "tasks.start", "decisions.list", "history.page"]) {
    assert.equal(live.allowed(op, wire(op)), true, op);
    assert.equal(live.method(op), "workspace", op);
  }
});
test("live mode forwards execution control, prompt and cancel as direct socket methods", () => {
  for (const op of ["executions.control", "executions.prompt", "executions.cancel"]) {
    assert.equal(live.allowed(op, { projectId: "p", executionId: "e", action: "pause" }), true, op);
    assert.equal(live.method(op), op, op);
  }
});
test("without live mode no engine execution or answer is allowed", () => {
  for (const op of ["decisions.answer", "tasks.start", "executions.control", "executions.prompt", "executions.cancel"]) {
    assert.equal(idle.allowed(op, wire(op)), false, op);
  }
  assert.equal(idle.method("executions.control"), "workspace");
  assert.equal(idle.allowed("machine.call", { op: "product.sprint" }), false);
});
test("dangerous or unknown operations stay refused in live mode", () => {
  for (const op of ["native.open_editor", "owner_actions.act", "askpass.answer", "service.stop", "terminal.write", "releaseQualification.run", "remote.enable"]) {
    assert.equal(live.allowed(op, wire(op)), false, op);
  }
  assert.equal(live.allowed("machine.call", { op: "product.integrate" }), false);
  assert.equal(live.allowed("decisions.answer", wire("tasks.start")), false);
  assert.equal(live.method("service.stop"), "workspace");
});
