import { createSignal } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, describe, expect, it } from "vitest";
import type { AssistantChat, AssistantEntry, AssistantModel, AssistantTarget, ModelCleanupNotice, SettingsAssistantPort } from "@cortex/workspace-domain";
import { AutoConfigPanel, AUTO_GOALS, backupText, cleanupLines, cleanupSummary, coordinatorText, referenceText, type AutoModelGroup } from "../src/auto-config";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { assistantChat, cleanupHistory } from "../src/port/settings-assistant";
import { SIDE_CHAT_PLACE, type SideChatPlace } from "../src/prefs";

const autoConfigCss = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "../src/auto-config.css"), "utf8");

/**
 * A sanitized wire fixture in the exact shape `settings.assistant` returns for a pending preview
 * (crates/workspace-service/src/machine/settings_assistant_preview.rs `compiled`). It is parsed through the
 * port's own `assistantChat`, so the panel sees only what the typed boundary accepts. No owner data: model ids
 * are catalogue-style examples, MCP servers and connections are counts and positions only.
 */
export const PREVIEW_WIRE = {
  id: "sp_fixture", goal: "balanced",
  models: [{ engine: "codex-acp", id: "gpt-6.2-sol" }, { engine: "claude-agent-acp", id: "opus" }, { engine: "opencode", id: "glm" }],
  automationModels: [], target: { kind: "active" }, activeProfile: "balance", reference: "present",
  sections: [
    { section: "routing", disposition: "changed", active: { count: 2, diff: [{ path: "routing.coordinator_models[0]", before: "sonnet", after: "opus" }, { path: "routing.providers[1]", before: "opencode", after: null }], slots: null },
      infinity: { status: "compared", sections: [{ section: "providers", count: 0, diff: [] }, { section: "models", count: 1, diff: [{ path: "routing.models.codex-acp.auto[1]", before: "gpt-6.1-terra", after: null }] }] } },
    { section: "user_defaults", disposition: "changed", active: { count: 1, diff: [{ path: "user_defaults.coordinator.model", before: "sonnet", after: "opus" }], slots: null },
      infinity: { status: "compared", diff: [] } },
    { section: "model_availability", disposition: "unchanged", active: { count: 0, diff: [], slots: null }, infinity: { status: "global_only" } },
    { section: "auxiliary_models", disposition: "changed", active: { count: 1, diff: [{ path: "auxiliary_models.title.model", before: "sonnet", after: "haiku" }], slots: null }, infinity: { status: "global_only" } },
    { section: "connection_limits", disposition: "changed", active: { count: 1, diff: [], slots: [{ connection: 1, engine: "codex", before: 4, after: 2 }] },
      infinity: { status: "compared", count: 1, changed: 1, referenceOnly: 0, proposalOnly: 0, slots: [{ connection: 1, engine: "codex", before: 3, after: 2 }] } },
    { section: "mcp_policy", disposition: "preserved", active: { count: 0, diff: [], slots: null }, infinity: { status: "compared", count: 2, changed: 1, referenceOnly: 1, proposalOnly: 0 } },
  ],
  work: {
    implementation: { primary: { engine: "codex-acp", model: "gpt-6.2-sol" }, backup: { engine: "claude-agent-acp", model: "opus" }, reason: "Favors the implementation model supported by this goal.", backupCondition: "The primary is unavailable or excluded by retry or independence evidence." },
    review: { primary: { engine: "claude-agent-acp", model: "opus" }, backup: { engine: "codex-acp", model: "gpt-6.2-sol" }, reason: "Uses a model suited to critical review and analysis.", backupCondition: "The primary is unavailable or excluded by retry or independence evidence." },
  },
  coordinator: { engine: "claude-agent-acp", model: "opus", parameters: { effort: "medium" } },
  reasons: ["Automation uses selected subscription models unless OpenCode was separately opted in.", "Connection caps never increase the existing limit; MCP permissions are preserved."],
};
const goals = AUTO_GOALS.map(g => ({ id: g.id, label: g.label }));
export const chatWire = (preview: unknown = PREVIEW_WIRE, extra: Record<string, unknown> = {}) =>
  ({ strategy: "balanced", models: null, target: { kind: "active" }, automationModels: [], entries: [], revisions: [], goals, preview, ...extra });
const parsed = (preview: unknown = PREVIEW_WIRE, extra: Record<string, unknown> = {}): AssistantChat => {
  const chat = assistantChat(chatWire(preview, extra));
  if (!chat) throw new Error("fixture rejected by the typed boundary");
  return chat;
};
const empty = (): AssistantChat => parsed(null, { strategy: null });

type Calls = { calls: string[]; starts: { goal: string; target?: AssistantTarget; models?: AssistantModel[]; automation?: AssistantModel[] }[]; sends: { message: string; target?: AssistantTarget; models?: AssistantModel[]; assistant?: AssistantModel | null }[] };
function fake(initial: AssistantChat, opts: { confirm?: Awaited<ReturnType<SettingsAssistantPort["confirm"]>>; choices?: Awaited<ReturnType<SettingsAssistantPort["modelChoices"]>>; notices?: ModelCleanupNotice[]; proposal?: unknown } = {}) {
  let chat = initial;
  const log: Calls = { calls: [], starts: [], sends: [] };
  const port: SettingsAssistantPort = {
    history: async () => { log.calls.push("history"); return chat; },
    start: async (goal, target, models, automation) => {
      log.calls.push(`start:${goal}`); log.starts.push({ goal, target, models, automation });
      chat = parsed({ ...PREVIEW_WIRE, id: `sp_${log.starts.length}`, goal, target, automationModels: automation ?? [] });
      return { ok: true, preview: chat.preview!, chat };
    },
    send: async (message, _target, _models, _automation, assistant) => {
      log.calls.push(`send:${message}`); log.sends.push({ message, target: _target, models: _models, assistant });
      const route = assistant ? { engine: assistant.engine, model: assistant.id, effort: "low" } : undefined;
      const entry: AssistantEntry = { id: `e${chat.entries.length + 1}`, question: message, at: 1, state: "done", answer: "Refined.", ...(route ? { route } : {}) };
      const staged = opts.proposal === undefined ? chat.preview : parsed(opts.proposal).preview;
      chat = { ...chat, strategy: chat.strategy ?? "balanced", entries: [...chat.entries, entry], preview: staged };
      return { ok: true, entry, chat };
    },
    modelChoices: async () => { log.calls.push("choices"); return opts.choices ?? { ok: true, auto: true, models: [{ engine: "claude-agent-acp", id: "sonnet", label: "Sonnet 5" }, { engine: "codex-acp", id: "gpt-6.2-sol", label: null }] }; },
    confirm: async id => {
      log.calls.push(`confirm:${id}`);
      const reply = opts.confirm ?? { ok: true, changed: true, chat: { ...chat, preview: null, revisions: [{ id: "sr1", entry: id, at: 1, summary: "Confirmed Auto configuration preview", surfaces: ["routing"], diff: [{ path: "routing.coordinator_models[0]", before: "sonnet", after: "opus" }], truncated: false, undone: false }] } };
      if (reply.ok) chat = reply.chat;
      return reply;
    },
    cleanupHistory: async () => { log.calls.push("cleanup"); return { ok: true, notices: opts.notices ?? [] }; },
    poll: async () => null,
    undo: async id => { log.calls.push(`undo:${id}`); chat = { ...chat, revisions: chat.revisions.map(r => r.id === id ? { ...r, undone: true } : r) }; return { ok: true, chat }; },
    clear: async () => { log.calls.push("clear"); chat = empty(); return true; },
  };
  return { port, log };
}
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });
const tick = async () => { for (let i = 0; i < 3; i++) await new Promise(resolve => setTimeout(resolve, 0)); };
function mount(port: SettingsAssistantPort, opts: { off?: string; models?: AutoModelGroup[]; names?: string[]; active?: string | null; phone?: boolean } = {}) {
  const [place, setPlace] = createSignal<SideChatPlace>({ ...SIDE_CHAT_PLACE, open: true });
  const holder = document.body.appendChild(document.createElement("div"));
  dispose = render(() => <AutoConfigPanel port={port} place={place} setPlace={setPlace} off={() => opts.off} viewport={() => ({ w: 1200, h: 800 })} phone={opts.phone}
    profileNames={() => opts.names ?? ["fast", "balance"]} activeProfile={() => opts.active ?? "balance"} models={opts.models ? () => opts.models! : undefined} />, holder);
}
const text = () => document.body.textContent ?? "";
const button = (label: string) => [...document.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.trim() === label || b.getAttribute("aria-label") === label);
const card = () => document.querySelector<HTMLElement>("[aria-label='Preview of the generated settings']");
const row = (section: string) => card()!.querySelector<HTMLElement>(`[data-section='${section}']`)!;
const check = async (box: HTMLInputElement, on: boolean) => { box.checked = on; box.dispatchEvent(new Event("change", { bubbles: true })); await tick(); };
const typeName = async (value: string) => { const name = document.querySelector<HTMLInputElement>("input[aria-label='New profile name']")!; name.value = value; name.dispatchEvent(new Event("input", { bubbles: true })); await tick(); };
const write = (value: string) => { const f = document.querySelector<HTMLTextAreaElement>("textarea[aria-label='Message to the settings assistant']")!; f.value = value; f.dispatchEvent(new Event("input", { bubbles: true })); };

describe("Auto configuration preview: comparison and confirmation", () => {
  it("the contract fixture passes the typed boundary unchanged", () => {
    const chat = parsed();
    expect(chat.preview?.sections.map(s => s.section)).toEqual(["routing", "user_defaults", "model_availability", "auxiliary_models", "connection_limits", "mcp_policy"]);
    expect(assistantChat(chatWire({ ...PREVIEW_WIRE, sections: [{ section: "routing", disposition: "invented" }] }))).toBeNull();
  });

  it("shows every section against the current settings and infinity, the coordinator and who does which work, without writing", async () => {
    const { port, log } = fake(parsed());
    mount(port);
    await tick();
    expect(text()).toContain("A preview is pending. No settings have been applied.");
    expect(row("routing").textContent).toContain("Changes 2 values");
    expect(row("routing").textContent).toContain("1 of 2 parts differs from infinity");
    expect(row("user_defaults").textContent).toContain("Same as infinity");
    expect(row("model_availability").textContent).toContain("No change");
    expect(row("model_availability").textContent).toContain("infinity does not store this machine-wide section");
    // MCP and connection caps are compared by counts and positions only.
    expect(row("mcp_policy").textContent).toContain("Kept as it is");
    expect(row("mcp_policy").textContent).toContain("1 server differs, 1 only in infinity, 0 only here");
    expect(row("connection_limits").textContent).toContain("1 connection differs, 0 only in infinity");
    expect(card()!.textContent).toContain("Connection 1 (Codex) sessions");
    expect(card()!.textContent).toContain("Coordinator: opus (Claude), medium effort");
    const work = card()!.querySelector("[aria-label='Who does which work']")!.textContent!;
    expect(work).toContain("Implementation");
    expect(work).toContain("gpt-6.2-sol (Codex)");
    expect(card()!.textContent).toContain("The backup takes over only when the primary is unavailable or excluded by retry or independence evidence.");
    expect(card()!.textContent).not.toContain("when: The");
    expect(card()!.textContent).toContain("OpenCode models stay manual-only in this preview.");
    expect(log.calls.filter(c => c.startsWith("confirm"))).toEqual([]);
  });

  it("applies only after an explicit second confirmation, and shows the applied change with Undo", async () => {
    const { port, log } = fake(parsed());
    mount(port);
    await tick();
    button("Apply to the active settings")!.click();
    await tick();
    expect(log.calls.filter(c => c.startsWith("confirm"))).toEqual([]);
    expect(text()).toContain("Apply this preview to the active settings? You can undo it afterwards.");
    expect(document.activeElement?.textContent).toBe("Confirm");
    button("Cancel")!.click();
    await tick();
    expect(button("Confirm")).toBeUndefined();
    button("Apply to the active settings")!.click(); await tick();
    button("Confirm")!.click();
    await tick();
    expect(log.calls).toContain("confirm:sp_fixture");
    expect(card()).toBeNull();
    expect(text()).toContain("Applied to the active settings.");
    expect(text()).toContain("Confirmed Auto configuration preview");
    expect(log.calls.filter(c => c === "cleanup").length).toBe(2);
    button("Undo")!.click();
    await tick();
    expect(log.calls).toContain("undo:sr1");
  });

  it("says when nothing changed, and clears a stale preview's confirmation with a reason", async () => {
    const same = fake(parsed(), { confirm: { ok: true, changed: false, chat: { ...parsed(), preview: null } } });
    mount(same.port);
    await tick();
    button("Apply to the active settings")!.click(); await tick(); button("Confirm")!.click(); await tick();
    expect(text()).toContain("Nothing was changed: the settings already match this preview.");
    dispose?.(); document.body.innerHTML = "";

    const stale = fake(parsed(), { confirm: { ok: false, code: "preview_stale", message: "Settings, profiles or the catalog changed after preview. Generate and review a new preview; nothing was applied." } });
    mount(stale.port);
    await tick();
    button("Apply to the active settings")!.click(); await tick(); button("Confirm")!.click(); await tick();
    expect(card()!.querySelector("[role=alert]")!.textContent).toContain("nothing was applied");
    expect(button("Apply to the active settings")!.getAttribute("aria-disabled")).toBe("true");
    // A new goal generates a replacement preview, which can be confirmed again.
    button("Quality first")!.click();
    await tick();
    expect(stale.log.calls).toContain("start:quality");
    expect(button("Apply to the active settings")!.getAttribute("aria-disabled")).toBeNull();
  });

  it("a refusal keeps the preview and is shown in the machine's words; read-only cannot confirm", async () => {
    const refused = fake(parsed(), { confirm: { ok: false, code: "preview_apply_refused", message: "Routing could not be written." } });
    mount(refused.port);
    await tick();
    button("Apply to the active settings")!.click(); await tick(); button("Confirm")!.click(); await tick();
    expect(text()).toContain("Routing could not be written.");
    expect(card()).not.toBeNull();
    dispose?.(); document.body.innerHTML = "";

    const offline = fake(parsed());
    mount(offline.port, { off: "Home is offline, so nothing can be configured" });
    await tick();
    const apply = button("Apply to the active settings")!;
    expect(apply.getAttribute("data-why")).toBe("Home is offline, so nothing can be configured");
    apply.click(); await tick();
    expect(button("Confirm")).toBeUndefined();
  });

  it("never targets infinity and never replaces the active profile by name", async () => {
    const { port, log } = fake(empty());
    mount(port, { names: ["fast", "balance", "infinity"], active: "balance" });
    await tick();
    document.querySelector<HTMLInputElement>(".autocfg-target input[type=checkbox]")!.click();
    await tick();
    await typeName("infinity");
    expect(text()).toContain("infinity is the reference profile and is never replaced from here");
    expect(text()).not.toContain("Replace the saved profile infinity");
    await typeName("balance");
    expect(text()).toContain("That profile is active.");
    document.querySelector<HTMLButtonElement>(".autocfg-goal")!.click();
    await tick();
    expect(log.starts).toEqual([]);
    // A machine preview aimed at infinity is refused before confirming, too.
    dispose?.(); document.body.innerHTML = "";
    const aimed = fake(parsed({ ...PREVIEW_WIRE, target: { kind: "saved_profile", name: "infinity", replace: true } }));
    mount(aimed.port);
    await tick();
    expect(button("Replace the profile infinity")!.getAttribute("data-why")).toBe("infinity is the reference profile and is never replaced from here");
  });

  it("creates a named inactive profile, or replaces an existing inactive one only when Replace is ticked", async () => {
    const { port, log } = fake(empty());
    mount(port);
    await tick();
    document.querySelector<HTMLInputElement>(".autocfg-target input[type=checkbox]")!.click();
    await tick();
    await typeName("fast");
    expect(text()).toContain("A profile with that name exists");
    await check([...document.querySelectorAll<HTMLInputElement>(".autocfg-target input[type=checkbox]")][1]!, true);
    expect(text()).not.toContain("A profile with that name exists");
    document.querySelector<HTMLButtonElement>(".autocfg-goal")!.click();
    await tick();
    expect(log.starts.at(-1)?.target).toEqual({ kind: "saved_profile", name: "fast", replace: true });
    button("Replace the profile fast")!.click(); await tick();
    expect(text()).toContain("Replace the saved profile fast with this preview? It is not activated");
    await typeName("spend-first");
    button("Spend first")!.click(); await tick();
    expect(log.starts.at(-1)?.target).toEqual({ kind: "new_profile", name: "spend-first" });
    expect(button("Save as the new profile spend-first")).toBeDefined();
  });
});

const GROUPS: AutoModelGroup[] = [
  { engine: "claude-agent-acp", label: "Claude", status: "Connected", models: [{ id: "opus", label: "Opus 5.5" }] },
  { engine: "opencode", label: "OpenCode", status: "Connected", models: [{ id: "glm", label: "GLM-5.3 Flash" }, { id: "qwen", label: "Qwen" }] },
];

describe("Auto configuration: OpenCode automation and the assistant model", () => {
  it("says the ticked models are a pool, a goal is built locally, and the assistant model answers free text only", async () => {
    const { port, log } = fake(empty());
    mount(port, { models: GROUPS });
    await tick();
    const start = () => document.querySelector(".autocfg-start")!.textContent!;
    expect(start()).toContain("Step 1 of 2");
    expect(start()).toContain("The ticked models are the pool the configuration chooses from");
    expect(start()).toContain("a goal can leave some of them for manual choice only");
    expect(start()).not.toContain("gets a role");
    button("Continue")!.click(); await tick();
    expect(start()).toContain("Step 2 of 2");
    expect(start()).toContain("no model runs for it");
    expect(start()).toContain("Only those messages are answered by the assistant model chosen below");
    expect(start()).toContain("a message without a goal starts from Balanced");
    expect(start()).not.toContain("picked automatically");
    // A goal builds a preview with no message and no assistant model.
    document.querySelectorAll<HTMLButtonElement>(".autocfg-goal")[0]!.click(); await tick();
    expect(log.calls.some(c => c.startsWith("start:"))).toBe(true);
    expect(log.sends).toEqual([]);
  });
  it("keeps OpenCode manual-only unless each model is opted in, independently of the selection", async () => {
    const { port, log } = fake(empty());
    mount(port, { models: GROUPS });
    await tick();
    const opt = () => [...document.querySelectorAll<HTMLInputElement>("input[aria-label$='in automatic routing']")];
    expect(opt().map(b => [b.getAttribute("aria-label"), b.checked])).toEqual([["Use GLM-5.3 Flash in automatic routing", false], ["Use Qwen in automatic routing", false]]);
    button("Continue")!.click(); await tick();
    document.querySelectorAll<HTMLButtonElement>(".autocfg-goal")[1]!.click(); await tick();
    expect(log.starts.at(-1)?.automation).toEqual([]);
    expect(log.starts.at(-1)?.models).toHaveLength(3);
    button("Change models (3)")!.click(); await tick();
    await check(opt()[0]!, true);
    button("Balanced")!.click(); await tick();
    expect(log.starts.at(-1)?.automation).toEqual([{ engine: "opencode", id: "glm" }]);
    expect(card()!.textContent).toContain("OpenCode automated by this preview: glm.");
    // Unticking the model drops its opt-in; the opt-in never adds an unselected model.
    button("Change models (3)")!.click(); await tick();
    await check([...document.querySelectorAll<HTMLInputElement>("input[aria-label='OpenCode: GLM-5.3 Flash']")][0]!, false);
    button("Balanced")!.click(); await tick();
    expect(log.starts.at(-1)?.automation).toEqual([]);
  });

  it("shows the preview's actual OpenCode automation and keeps the opt-in request for regeneration", async () => {
    const quality = parsed(
      { ...PREVIEW_WIRE, goal: "quality", automationModels: [], reasons: [...PREVIEW_WIRE.reasons, "OpenCode models opted in but left manual-only for this goal: glm. They get no automatic levels, tasks or quotas."] },
      { strategy: "quality", automationModels: [{ engine: "opencode", id: "glm" }] },
    );
    const { port, log } = fake(quality);
    mount(port, { models: GROUPS });
    await tick();
    // The preview reports what the goal automates, never the ticked request, and names what stayed manual-only.
    expect(card()!.textContent).toContain("OpenCode models stay manual-only in this preview.");
    expect(card()!.textContent).toContain("left manual-only for this goal: glm");
    expect(card()!.textContent).not.toContain("OpenCode automated by this preview");
    // The tick survives as the request the next preview is generated from.
    button("Change models (3)")!.click(); await tick();
    expect(document.querySelector<HTMLInputElement>("input[aria-label='Use GLM-5.3 Flash in automatic routing']")!.checked).toBe(true);
    expect(log.calls.filter(c => c.startsWith("confirm") || c.startsWith("start:") || c.startsWith("send:"))).toEqual([]);
  });

  it("offers Auto and the exact models like a normal chat; choosing runs nothing, and the choice goes with the next message", async () => {
    const { port, log } = fake(parsed(null, { entries: [{ id: "e1", question: "x", at: 1, state: "done", answer: "ok" }] }));
    mount(port);
    await tick();
    const trigger = () => document.querySelector<HTMLButtonElement>("button[aria-label^='Assistant model:']")!;
    expect(trigger().getAttribute("aria-label")).toBe("Assistant model: Auto");
    const items = [...document.querySelectorAll<HTMLButtonElement>("[role=menu][aria-label='Assistant model'] [role=menuitem]")];
    expect(items.map(i => i.querySelector(".grow")!.firstChild!.textContent)).toEqual(["Auto", "Sonnet 5", "gpt-6.2-sol"]);
    const before = [...log.calls];
    items[1]!.click(); await tick();
    expect(log.calls).toEqual(before);
    expect(trigger().getAttribute("aria-label")).toBe("Assistant model: Sonnet 5");
    write("Use Opus only for review");
    button("Send")!.click(); await tick();
    expect(log.sends.at(-1)).toEqual({ message: "Use Opus only for review", target: { kind: "active" }, models: undefined, assistant: { engine: "claude-agent-acp", id: "sonnet" } });
    [...document.querySelectorAll<HTMLButtonElement>("[role=menu][aria-label='Assistant model'] [role=menuitem]")][0]!.click(); await tick();
    write("Again"); button("Send")!.click(); await tick();
    expect(log.sends.at(-1)?.assistant).toBeNull();
  });

  it("an unavailable chosen model blocks sending instead of falling back", async () => {
    // When the machine cannot list the models, the menu says so and only Auto is offered.
    const refused = fake(parsed(null, { entries: [{ id: "e1", question: "x", at: 1, state: "done", answer: "ok" }] }), { choices: { ok: false, code: "unavailable", message: "Assistant model choices are unavailable." } });
    mount(refused.port);
    await tick();
    expect(text()).toContain("Models are unavailable: Assistant model choices are unavailable.");
    expect([...document.querySelectorAll("[role=menu][aria-label='Assistant model'] [role=menuitem]")]).toHaveLength(1);
    dispose?.(); document.body.innerHTML = "";
    // Choices load, then the chosen exact model disappears from them.
    const gone = fake(parsed(null, { entries: [{ id: "e1", question: "x", at: 1, state: "done", answer: "ok" }] }));
    let list = [{ engine: "claude-agent-acp", id: "sonnet", label: "Sonnet 5" }];
    gone.port.modelChoices = async () => ({ ok: true, auto: true, models: list });
    mount(gone.port);
    await tick();
    [...document.querySelectorAll<HTMLButtonElement>("[role=menu][aria-label='Assistant model'] [role=menuitem]")][1]!.click(); await tick();
    list = [];
    button("Collapse Auto configuration")!.click(); await tick();
    button("Expand Auto configuration")!.click(); await tick();
    expect(document.querySelector("button[aria-label^='Assistant model:']")!.getAttribute("aria-label")).toBe("Assistant model: sonnet (unavailable)");
    write("Change it");
    expect(button("Send")!.getAttribute("data-why")).toBe("The assistant model sonnet is not available. Choose another model or Auto");
    button("Send")!.click(); await tick();
    expect(gone.log.sends).toEqual([]);
  });
});

describe("Auto configuration: a first custom goal", () => {
  it("turns a first message into a preview on the exact assistant route and applies nothing before Confirm", async () => {
    const message = "Use Opus only for review and keep routine work on lighter models";
    const { port, log } = fake(empty(), { proposal: { ...PREVIEW_WIRE, id: "sp_custom" } });
    mount(port, { models: GROUPS });
    await tick();
    // Fresh history: no goal, no preset and no preview until the owner writes.
    expect(text()).toContain("Step 1 of 2");
    expect(text()).not.toContain("A preview is pending");
    expect(log.starts).toEqual([]);
    const trigger = () => document.querySelector<HTMLButtonElement>("button[aria-label^='Assistant model:']")!;
    expect(trigger().getAttribute("aria-label")).toBe("Assistant model: Auto");
    [...document.querySelectorAll<HTMLButtonElement>("[role=menu][aria-label='Assistant model'] [role=menuitem]")][1]!.click();
    await tick();
    expect(trigger().getAttribute("aria-label")).toBe("Assistant model: Sonnet 5");
    write(message);
    expect(button("Send")!.getAttribute("aria-disabled")).toBeNull();
    button("Send")!.click();
    await tick();
    // No intermediate preset ran; only the free text asked the chosen assistant model, and nothing was confirmed.
    expect(log.starts).toEqual([]);
    expect(log.sends).toEqual([{ message, target: { kind: "active" }, models: [{ engine: "claude-agent-acp", id: "opus" }, { engine: "opencode", id: "glm" }, { engine: "opencode", id: "qwen" }], assistant: { engine: "claude-agent-acp", id: "sonnet" } }]);
    expect(log.calls.filter(c => c.startsWith("confirm"))).toEqual([]);
    // The reply ran on the exact route it was sent with, and its result is a preview, not a change.
    expect(text()).toContain("sonnet · low");
    expect(card()).not.toBeNull();
    expect(card()!.textContent).toContain("Balance between quality and spend");
    expect(text()).toContain("A preview is pending. No settings have been applied.");
    // The first explicit action only opens the confirmation; the machine is asked to apply on Confirm alone.
    button("Apply to the active settings")!.click();
    await tick();
    expect(button("Confirm")).toBeDefined();
    expect(log.calls.filter(c => c.startsWith("confirm"))).toEqual([]);
    button("Confirm")!.click();
    await tick();
    expect(log.calls).toContain("confirm:sp_custom");
  });
});

describe("Auto configuration: committed model cleanup notices", () => {
  const wire = [
    { id: "c1", models: [{ engine: "claude-agent-acp", model: "fable", count: 3, active: true, profiles: ["infinity", "fast"] }, { engine: "opencode", model: "nexum/x", count: 0, active: false, profiles: [] }] },
    { id: "c1", models: [{ engine: "claude-agent-acp", model: "fable", count: 3, active: true, profiles: ["infinity", "fast"] }] },
    { id: "c2", models: [{ engine: "codex-acp", model: "gpt-old", count: 1, active: false, profiles: ["fast"] }] },
  ];
  it("shows each committed cleanup once with per-model counts and affected profiles", async () => {
    const notices = cleanupHistory(wire)!;
    expect(cleanupLines(notices)).toEqual([
      { id: "c1", lines: ["Removed 3 references to fable (Claude) in profiles infinity, fast and the active settings."] },
      { id: "c2", lines: ["Removed 1 reference to gpt-old (Codex) in profile fast."] },
    ]);
    const { port } = fake(empty(), { notices });
    mount(port);
    await tick();
    // The summary counts references, the same unit as its lines (3 + 1), never the number of lines.
    expect(document.querySelector(".autocfg-cleanup summary")!.textContent).toBe("Model cleanup: 4 references to 2 models removed");
    expect(cleanupSummary([{ id: "x", models: [{ engine: "codex-acp", model: "gpt-old", count: 1, active: false, profiles: ["fast"] }] }])).toBe("Model cleanup: 1 reference to 1 model removed");
    expect(text()).not.toContain("nexum/x");
  });
  it("says when the cleanup history cannot be read instead of inventing one", async () => {
    const { port } = fake(empty());
    port.cleanupHistory = async () => ({ ok: false, code: "unavailable", message: "The cleanup history is unavailable." });
    mount(port);
    await tick();
    expect(document.querySelector(".autocfg-cleanup")).toBeNull();
    expect(text()).toContain("Model cleanup notices are unavailable: The cleanup history is unavailable.");
  });
});

describe("Auto configuration text helpers", () => {
  it("names the coordinator and unavailable references in words", () => {
    expect(coordinatorText(null)).toBe("Not set");
    expect(coordinatorText({ engine: "codex-acp", model: "gpt-6.2-sol", parameters: { effort: "high" } })).toBe("gpt-6.2-sol (Codex), high effort");
    expect(referenceText({ section: "routing", disposition: "changed", active: { count: 1, diff: [], slots: null }, infinity: { status: "reference_absent" } })).toBe("No infinity profile to compare with");
    expect(referenceText({ section: "mcp_policy", disposition: "preserved", active: { count: 0, diff: [], slots: null }, infinity: { status: "section_absent" } })).toBe("infinity has no saved value for this section");
    expect(referenceText({ section: "routing", disposition: "changed", active: { count: 1, diff: [], slots: null }, infinity: { status: "compared", sections: [{ section: "pin", count: null, diff: null }] } })).toBe("0 of 1 part differ from infinity, 1 not comparable");
  });
  it("agrees in number and keeps the backup condition one sentence", () => {
    const routing = (counts: number[]) => referenceText({ section: "routing", disposition: "changed", active: { count: 1, diff: [], slots: null }, infinity: { status: "compared", sections: counts.map((count, i) => ({ section: `s${i}`, count, diff: [] })) } });
    expect(routing([1, 0])).toBe("1 of 2 parts differs from infinity");
    expect(routing([2, 3, 0])).toBe("2 of 3 parts differ from infinity");
    const slots = (changed: number) => referenceText({ section: "connection_limits", disposition: "changed", active: { count: 1, diff: [], slots: null }, infinity: { status: "compared", count: changed + 1, changed, referenceOnly: 1, proposalOnly: 0 } });
    expect(slots(1)).toBe("1 connection differs, 1 only in infinity, 0 only here");
    expect(slots(2)).toBe("2 connections differ, 1 only in infinity, 0 only here");
    expect(backupText("The primary is unavailable or excluded by retry or independence evidence.")).toBe("The backup takes over only when the primary is unavailable or excluded by retry or independence evidence.");
    expect(backupText("Codex is unavailable")).toBe("The backup takes over only when Codex is unavailable.");
  });
});

describe("Auto configuration on the phone sheet", () => {
  it("renders the preview tables in the sheet with every work row, the longest label and the last row present", async () => {
    const kinds = ["implementation", "implementation_backend", "implementation_frontend", "implementation_frontend_design", "operations", "debugging", "testing", "investigation", "review", "design", "writing", "planning", "analysis", "consultation"];
    const work = Object.fromEntries(kinds.map(k => [k, PREVIEW_WIRE.work.implementation]));
    const { port } = fake(parsed({ ...PREVIEW_WIRE, work }));
    mount(port, { phone: true });
    await tick();
    const sheet = document.querySelector(".autocfg.sidechat-sheet")!;
    expect(sheet).not.toBeNull();
    const rows = [...sheet.querySelectorAll("[aria-label='Who does which work'] [role=row]")].slice(1);
    expect(rows).toHaveLength(14);
    expect(rows.some(r => r.textContent!.includes("Implementation frontend design"))).toBe(true);
    expect(rows.at(-1)!.textContent).toContain("Consultation");
    expect([...sheet.querySelectorAll("[aria-label='Sections compared with the current settings and infinity'] [role=row]")].at(-1)!.getAttribute("data-section")).toBe("mcp_policy");
  });
  it("lets the sheet's tables flow in the one feed scroller instead of an inner 220 px box", () => {
    const css = autoConfigCss.replace(/\/\*[\s\S]*?\*\//g, "");
    expect(css).toMatch(/\.autocfg\.sidechat-sheet \.autocfg-rows \{[^}]*max-height: none;[^}]*overflow: visible;/);
    // The wide panel keeps its bounded tables.
    expect(css).toMatch(/^\.autocfg-rows \{[^}]*max-height: 220px;/m);
  });
});

describe("Auto configuration: Latest never covers the panel's content", () => {
  it("puts Latest in its own row below the feed, only inside this panel, and leaves the shared floating pill alone", () => {
    const css = autoConfigCss.replace(/\/\*[\s\S]*?\*\//g, "");
    // Every pill rule here is scoped to the Auto configuration panel and takes the band out of the floating position.
    const rules = css.match(/[^{}]*pill[^{}]*\{[^}]*\}/g) ?? [];
    expect(rules).toHaveLength(1);
    expect(rules[0]!.trim()).toMatch(/^\.autocfg \.sidechat-follow > \.pill-band \{[^}]*position: static;/);
    expect(rules[0]).not.toMatch(/background|absolute|bottom/);
  });
  it("shows Latest outside the scrolling feed on the wide panel, below the last comparison row", async () => {
    const long = { engine: "claude-agent-acp", model: "claude-sonnet-very-long-model-identifier-for-review-and-analysis" };
    const kinds = ["implementation", "implementation_frontend_design", "review", "consultation"];
    const work = Object.fromEntries(kinds.map(k => [k, { ...PREVIEW_WIRE.work.review, primary: long }]));
    const { port } = fake(parsed({ ...PREVIEW_WIRE, work }));
    mount(port);
    await tick();
    const panel = document.querySelector<HTMLElement>(".autocfg")!;
    expect(panel.classList.contains("sidechat-sheet")).toBe(false);
    const log = panel.querySelector<HTMLElement>(".sidechat-log")!;
    // Scrolled away from the end, the feed offers Latest.
    Object.defineProperty(log, "scrollHeight", { configurable: true, value: 2000 });
    Object.defineProperty(log, "clientHeight", { configurable: true, value: 300 });
    log.dispatchEvent(new WheelEvent("wheel", { bubbles: true, deltaY: -120 }));
    log.scrollTop = 100;
    log.dispatchEvent(new Event("scroll"));
    await tick();
    const pill = panel.querySelector<HTMLElement>(".new-pill");
    expect(pill?.textContent).toBe("Latest");
    // It is never inside the scrolled content: it stands in the follow row after the feed, before the form.
    expect(log.contains(pill)).toBe(false);
    expect(pill!.closest(".sidechat-follow")!.previousElementSibling).toBe(log);
    const rows = [...log.querySelectorAll("[aria-label='Who does which work'] [role=row]")].slice(1);
    expect(rows.at(-1)!.textContent).toContain("Consultation");
    expect(rows.some(r => r.textContent!.includes(long.model))).toBe(true);
    expect([...log.querySelectorAll("[aria-label='Sections compared with the current settings and infinity'] [role=row]")].at(-1)!.getAttribute("data-section")).toBe("mcp_policy");
  });
});
