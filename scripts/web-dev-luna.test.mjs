import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { selectLuna, lunaOnly } from "./web-dev-luna.mjs";
import { createPolicy } from "./web-dev-policy.mjs";

const engine = "codex-acp", model = "gpt-6-luna";
function fixture() {
  const { routing } = JSON.parse(readFileSync(new URL("../policy/model-settings-default.json", import.meta.url)));
  return { "routing.json": routing, "defaults.json": { defaults: {}, ceiling: { limits: { concurrency: 2 } } },
    "connections.json": { connections: {
      existing: { engine, auth_mode: "native_account", max_concurrent_sessions: 3 },
      other: { engine: "opencode", auth_mode: "native_account" }
    } },
    "routing-profiles.json": { profiles: { alternate: {} } }, "model-availability.json": { rules: [{ maxSlots: 1 }] } };
}

test("the disposable copy keeps limits and only selects light Luna for every job", () => {
  const files = fixture();
  const original = structuredClone(files);
  selectLuna(files);
  const r = files["routing.json"], d = files["defaults.json"];
  assert.deepEqual(d.ceiling, original["defaults.json"].ceiling);
  assert.deepEqual(r.quota_windows, original["routing.json"].quota_windows);
  assert.deepEqual(files["model-availability.json"], original["model-availability.json"]);
  assert.deepEqual(r.deny, original["routing.json"].deny);
  assert.deepEqual(files["connections.json"].connections, { existing: original["connections.json"].connections.existing });
  assert.ok(!("routing-profiles.json" in files));
  assert.deepEqual(r.providers, [engine]);
  assert.deepEqual(r.coordinator_models, [{engine, model, tiers: { light: { min: "high", max: "high" } }}]);
  assert.deepEqual(d.defaults.coordinator, {engine, model, parameters: {thought_level:"high"}});
  assert.deepEqual(Object.keys(r.models), [engine]);
  assert.deepEqual(r.models[engine].tiers, { [model]: "light" });
  const preferredFor = r.models[engine].policy[model].preferred_for;
  assert.deepEqual(preferredFor, [...new Set([...original["routing.json"].models[engine].policy[model].preferred_for, "review"])]);
  const surfaces = { routing: { providers: r.providers, coordinatorModels: r.coordinator_models,
    engines: Object.fromEntries(Object.entries(r.enabled).map(([id, enabled]) => [id, {
      enabled, auto: r.models[id]?.auto ?? [], tiers: { [model]: ["light"] },
      policy: id === engine ? { [model]: { preferredFor } } : {}
    }])) }, auxiliary_models: files["auxiliary-models.json"] };
  assert.equal(lunaOnly(surfaces), true);
  const policy = surfaces.routing.engines[engine].policy[model];
  policy.preferredFor = ["investigation"];
  assert.equal(lunaOnly(surfaces), false);
  policy.preferredFor = preferredFor;
  surfaces.routing.engines[engine].enabled.push("other");
  assert.equal(lunaOnly(surfaces), false);
  surfaces.routing.engines[engine].enabled.pop();
  surfaces.auxiliary_models.title.model = "other";
  assert.equal(lunaOnly(surfaces), false);
});

test("Luna-only adds mandatory review exactly once to the private policy", () => {
  for (const work of [undefined, ["investigation"], ["review", "investigation"]]) {
    const files = fixture();
    files["routing.json"].models[engine].policy[model].preferred_for = work;
    selectLuna(files);
    const kinds = files["routing.json"].models[engine].policy[model].preferred_for;
    assert.equal(kinds.filter(kind => kind === "review").length, 1);
    assert.deepEqual(kinds.filter(kind => kind !== "review"), work ? ["investigation"] : []);
  }
});

test("restricted routes cannot be granted by the launcher", () => {
  const missing = fixture();
  missing["connections.json"].connections.existing.auth_mode = "gateway";
  assert.throws(() => selectLuna(missing), /native Codex connection/);
  for (const change of [
    r => r.deny.push(engine + "/*"), r => r.deny.push(engine + "/" + model),
    r => r.providers = ["opencode"], r => r.pin = { review: "opencode/other" },
    r => r.enabled[engine] = [], r => r.models[engine].auto = [],
    r => r.models[engine].tiers[model] = "standard",
    r => r.models[engine].policy[model].tier_efforts.light.min = "xhigh",
    r => r.models[engine].policy[model].effort_ladder = ["low"],
  ]) {
    const files = fixture();
    change(files["routing.json"]);
    assert.throws(() => selectLuna(files), /Luna-only/);
  }
});

test("the restricted bridge keeps route changes closed while allowing task starts", () => {
  const policy = createPolicy(true, true);
  for (const op of ["config.save", "config.action", "settings.assistant"])
    assert.equal(policy.allowed("machine.call", { op, params: { action: "profile" } }), false);
  assert.equal(policy.allowed("tasks.start", { operation: "tasks.start" }), true);
});
