import test from "node:test";
import assert from "node:assert/strict";
import { createPolicy } from "./web-dev-policy.mjs";

const idle = createPolicy(false), live = createPolicy(true);
const wire = operation => ({ operation, projectId: "p" });

test("Web Dev reports refused settings saves as unsupported before dispatch", async () => {
  for (const policy of [idle, live]) {
    for (const op of ["config.save", "project.config.save"]) {
      const result = await policy.dispatch("machine.call", { op, params: { surface: "routing" } },
        () => assert.fail("refused save reached the service"));
      assert.equal(result.ok, false);
      assert.equal(result.code, "unsupported");
      assert.match(result.message, /Nothing was sent/);
    }
    await assert.rejects(policy.dispatch("service.stop", {}, () => assert.fail("unexpected dispatch")),
      /web_dev_operation_refused/);
  }
});

test("Web Dev preserves unknown outcomes after dispatch without retry", async () => {
  const command = { op: "config.action", params: { action: "profile" } };
  for (const error of [Error("service timeout"), Error("web_dev_operation_refused")]) {
    let calls = 0;
    await assert.rejects(live.dispatch("machine.call", command, (method, message) => {
      calls++;
      assert.equal(method, "machine.call");
      assert.equal(message, command);
      throw error;
    }), observed => observed === error);
    assert.equal(calls, 1);
  }
});

test("live mode routes workspace operations the UI sends", () => {
  for (const op of ["decisions.answer", "tasks.start", "decisions.list", "history.page"]) {
    assert.equal(live.allowed(op, wire(op)), true, op);
    assert.equal(live.method(op), "workspace", op);
  }
});
test("live mode permits task creation with an omitted or blank optional title", () => {
  for (const payload of [{ description: "draft" }, { description: "draft", draftTitle: "" }, { description: "draft", draftTitle: "  " }]) {
    const message = { operation: "tasks.create", projectId: "p", payload };
    assert.equal(live.allowed("tasks.create", message), true);
    assert.equal(live.method("tasks.create"), "workspace");
  }
});
test("no-paid mode still requires a nonempty task draft title", () => {
  for (const payload of [{ description: "draft" }, { description: "draft", draftTitle: "" }, { description: "draft", draftTitle: "  " }]) {
    assert.equal(idle.allowed("tasks.create", { operation: "tasks.create", projectId: "p", payload }), false);
  }
  assert.equal(idle.allowed("tasks.create", { operation: "tasks.create", projectId: "p", payload: { draftTitle: "Draft" } }), true);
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
test("live mode allows the profile and preset config actions the Settings UI sends, never secrets, connections or installs", () => {
  for (const action of ["profile", "project_profile", "apply_default_preset", "apply_preset_differences", "reset_default_preset", "refresh"]) {
    assert.equal(live.allowed("machine.call", { op: "config.action", params: { action } }), true, action);
    assert.equal(idle.allowed("machine.call", { op: "config.action", params: { action } }), false, action);
  }
  for (const action of ["token", "allow", "connection_update", "install_engine", "onboard_opencode", "materialize", undefined]) {
    assert.equal(live.allowed("machine.call", { op: "config.action", params: { action } }), false, String(action));
  }
  assert.equal(live.allowed("machine.call", { op: "config.save", params: {} }), false);
  assert.equal(live.allowed("machine.call", { op: "settings.assistant", params: {} }), true);
});
