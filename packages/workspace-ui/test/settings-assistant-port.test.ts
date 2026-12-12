import { describe, expect, it } from "vitest";
import { createSettingsAssistantPort } from "../src/port/settings-assistant";

const models = [{ engine: "codex-acp", id: "sol" }, { engine: "opencode", id: "vendor/model" }];
const automation = [models[1]];
const target = { kind: "saved_profile" as const, name: "balance", replace: true };
const preview = { id: "sp_1", goal: "balanced", models, automationModels: automation, target, activeProfile: "other",
  reference: "present", sections: [{ section: "routing", disposition: "changed", active: { count: 1, diff: [], slots: null }, infinity: { status: "compared", sections: [] } }],
  work: { implementation: { primary: { engine: "codex-acp", model: "sol" }, backup: { engine: "opencode", model: "vendor/model" }, reason: "Primary", backupCondition: "When unavailable" } }, coordinator: { engine: "codex-acp", model: "sol" }, reasons: ["reason"] };
const chat = { strategy: "balanced", models, automationModels: automation, target, entries: [], revisions: [], preview, goals: [] };
const entry = { id: "e1", question: "change", at: 1, state: "running" };
const ok = (result: Record<string, unknown>) => ({ ok: true, result });

describe("settings assistant transport", () => {
  it("uses preview, confirm and passive choices without implying a write", async () => {
    const calls: unknown[] = []; let refreshes = 0;
    const port = createSettingsAssistantPort(async p => { calls.push(p); if (p.action === "start") return ok({ preview, chat });
      if (p.action === "model_choices") return ok({ auto: true, models: [{ engine: "codex-acp", id: "sol", label: "Sol" }] });
      return ok({ applied: { changed: true, revision: "r1" }, chat: { ...chat, preview: null } }); }, async () => { refreshes++; });
    expect(await port.start("balanced", target, models, automation)).toMatchObject({ ok: true, preview, chat: { preview } });
    expect(await port.modelChoices()).toEqual({ ok: true, auto: true, models: [{ engine: "codex-acp", id: "sol", label: "Sol" }] });
    expect(refreshes).toBe(0);
    expect(await port.confirm("sp_1")).toMatchObject({ ok: true, changed: true });
    expect(refreshes).toBe(1);
    expect(calls).toEqual([{ action: "start", goal: "balanced", target, models, automationModels: automation }, { action: "model_choices" }, { action: "confirm", previewId: "sp_1" }]);
  });
  it("sends explicit assistant model or Auto independently of routing selection", async () => {
    const calls: unknown[] = [];
    const port = createSettingsAssistantPort(async p => { calls.push(p); return ok({ entry, chat }); }, async () => {});
    expect(await port.send("change", target, models, automation, models[0])).toMatchObject({ ok: true, entry });
    await port.send("auto", target, models, [], null);
    expect(calls).toEqual([{ action: "send", message: "change", target, models, automationModels: automation, assistantModel: models[0] },
      { action: "send", message: "auto", target, models, automationModels: [], assistantModel: null }]);
  });
  it("does not refresh on no-write, stale, unavailable or malformed replies", async () => {
    let count = 0, mode = "nochange";
    const port = createSettingsAssistantPort(async () => mode === "nochange" ? ok({ applied: { changed: false }, chat }) :
      mode === "stale" ? { ok: false, code: "preview_stale", message: "Nothing applied." } :
      mode === "malformed" ? ok({ applied: {}, chat }) : { ok: false, code: "offline", message: "Offline" }, async () => { count++; });
    expect(await port.confirm("p")).toMatchObject({ ok: true, changed: false });
    mode = "stale"; expect(await port.confirm("p")).toMatchObject({ ok: false, code: "preview_stale" });
    mode = "malformed"; expect(await port.confirm("p")).toMatchObject({ ok: false });
    mode = "offline"; expect(await port.modelChoices()).toMatchObject({ ok: false, code: "offline" });
    expect(count).toBe(0);
  });
  it("refreshes on undo and reads actual committed cleanup history", async () => {
    let count = 0;
    const notices = [{ id: "notice-1", models: [{ engine: "codex-acp", model: "old", count: 3, active: true, profiles: ["infinity"] }] }];
    const port = createSettingsAssistantPort(async p => p.action === "undo" ? ok({ undo: { revision: "r1", restored: ["routing"] }, chat }) : null,
      async () => { count++; }, async () => notices);
    expect(await port.cleanupHistory()).toEqual({ ok: true, notices }); expect(count).toBe(0);
    expect(await port.undo("r1")).toMatchObject({ ok: true }); expect(count).toBe(1);
    const bad = createSettingsAssistantPort(async () => null, async () => {}, async () => [{ id: "x", models: [{ count: "3" }] }]);
    expect(await bad.cleanupHistory()).toMatchObject({ ok: false, code: "invalid_reply" });
  });
});
