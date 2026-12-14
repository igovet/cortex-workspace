import { expect, it } from "vitest";
import { validate } from "@cortex/workspace-contract";
import { emptyWorkspace, machineDefaults, type TaskSettings } from "@cortex/workspace-domain";
import { createRealPort } from "../src/port/real";
import { buildIndex } from "../src/selectors";
import { sessionModel, taskSettings } from "../src/session-model";
import { capabilitiesWire, scriptedTransport, snapshot, withTask } from "./support";

const autoAccess: TaskSettings = { model: "", effort: "", mode: "auto", language: "ru" };

it("sends explicit task access even when there is no model route", async () => {
  const s = scriptedTransport({
    "capabilities.get": () => capabilitiesWire(["capabilities.get", "project.snapshot", "tasks.create"]),
    "project.snapshot": () => snapshot("1", []),
    "tasks.create": () => ({ requestId: "create", outcome: "recorded", target: "t", entityVersion: "1", recordedAt: "2026-11-05T00:00:00Z" }),
  });
  const port = createRealPort({ transport: s.transport, actorId: "owner", projects: [
    { projectId: "p", name: "Project", repository: "/p", openBranch: "main", defaultBranch: "main" },
  ] });
  await port.query("capabilities.get", {});
  await port.query("project.snapshot", {});
  const result = await port.command({ requestId: "create", expectedVersion: null, operation: "create_task",
    payload: { type: "create_task", projectId: "p", description: "Test",
      checkout: { kind: "main" }, settings: autoAccess } });
  expect(result.ok).toBe(true);
  const request = s.calls.find(call => call.operation === "tasks.create")?.message as { payload: unknown };
  expect(request).toMatchObject({ payload: { settings: autoAccess } });
  expect(() => validate("CreatePayload", request.payload)).not.toThrow();
});

it.each(["auto", "guarded"] as const)("inherits the machine route without replacing saved %s access", mode => {
  const s = withTask(emptyWorkspace(), "Work");
  const machine = s.machines[0];
  const defaults = machine.config.surfaces.user_defaults;
  defaults.mode = mode === "auto" ? "guarded" : "auto";
  defaults.language = "en";
  defaults.coordinator = { engine: "codex-acp", model: "fixture-model", effort: "medium", parameters: {} };
  s.tasks[0] = { ...s.tasks[0], settings: { ...autoAccess, mode } };
  const presented = taskSettings(sessionModel(buildIndex(s, 0), "t")!);
  expect(presented).toMatchObject({ model: machineDefaults(machine).settings.model, mode, language: "ru" });
});
