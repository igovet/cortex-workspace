import { createSignal } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { AssistantChat, AssistantEntry, AssistantPreview, AssistantRevision, SettingsAssistantPort } from "@cortex/workspace-domain";
import { AutoConfigPanel, AUTO_GOALS, autoConfigReason, type AutoModelGroup } from "../src/auto-config";
import { assistantChat, createSettingsAssistantPort } from "../src/port/settings-assistant";
import { SIDE_CHAT_PLACE, type SideChatPlace } from "../src/prefs";

const goals = AUTO_GOALS.map(g => ({ id: g.id, label: g.label }));
const empty = (): AssistantChat => ({ strategy: null, models: null, target: { kind: "active" }, entries: [], revisions: [], goals, automationModels: [], preview: null });
const preview = (goal: AssistantPreview["goal"] = "balanced"): AssistantPreview => ({ id: "p1", goal, models: [], automationModels: [], target: { kind: "active" }, activeProfile: null, reference: "absent", sections: [], work: {}, coordinator: null, reasons: [] });
const done = (id: string, question: string, extra: Partial<AssistantEntry> = {}): AssistantEntry => ({ id, question, at: 1, state: "done", answer: "Configured.", ...extra });
const revision = (extra: Partial<AssistantRevision> = {}): AssistantRevision => ({
  id: "r1", entry: "e1", at: 1, summary: "Cap Codex at two sessions.", surfaces: ["model_availability"], truncated: false, undone: false,
  diff: [{ path: "model_availability.rules[0].maxSlots", before: null, after: "2" }], ...extra,
});

function fake(initial: AssistantChat = empty()) {
  let chat = initial;
  const calls: string[] = [], sent: unknown[] = [], picks: unknown[] = [];
  const port: SettingsAssistantPort = {
    history: async () => { calls.push("history"); return chat; },
    start: async (goal, target, models) => {
      calls.push(`start:${goal}`); sent.push(target); picks.push(models);
      const pending = preview(goal);
      chat = { ...chat, strategy: goal, models: models ?? null, preview: pending };
      return { ok: true, preview: pending, chat };
    },
    send: async (message, target, models) => {
      calls.push(`send:${message}`); sent.push(target); picks.push(models);
      const entry = done(`e${chat.entries.length + 1}`, message, { answer: "Refined." });
      // The service clears a pending preview when a reply starts; the new reply proposes its own.
      chat = { ...chat, strategy: chat.strategy ?? "balanced", entries: [...chat.entries, entry], preview: null };
      return { ok: true, entry, chat };
    },
    modelChoices: async () => ({ ok: true, auto: true, models: [] }),
    confirm: async () => { calls.push("confirm"); return { ok: true, changed: false, chat }; },
    cleanupHistory: async () => ({ ok: true, notices: [] }),
    poll: async () => null,
    undo: async id => { calls.push(`undo:${id}`); chat = { ...chat, revisions: chat.revisions.map(r => r.id === id ? { ...r, undone: true } : r) }; return { ok: true, chat }; },
    clear: async () => { calls.push("clear"); chat = empty(); return true; },
  };
  return { port, calls, sent, picks };
}
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.useRealTimers(); });
const tick = () => new Promise(resolve => setTimeout(resolve, 0));
function mount(port: SettingsAssistantPort, opts: { off?: string; place?: Partial<SideChatPlace>; models?: AutoModelGroup[]; phone?: boolean; names?: () => string[] } = {}) {
  const [place, setPlace] = createSignal<SideChatPlace>({ ...SIDE_CHAT_PLACE, open: true, ...opts.place });
  const holder = document.body.appendChild(document.createElement("div"));
  dispose = render(() => <AutoConfigPanel port={port} place={place} setPlace={setPlace} off={() => opts.off} viewport={() => ({ w: 1200, h: 800 })} profileNames={opts.names ?? (() => ["fast"])} phone={opts.phone} models={opts.models ? () => opts.models! : undefined} />, holder);
  return { place };
}
const text = () => document.body.textContent ?? "";
const field = () => document.querySelector<HTMLTextAreaElement>("textarea[aria-label='Message to the settings assistant']")!;
const write = (value: string) => { field().value = value; field().dispatchEvent(new Event("input", { bubbles: true })); };
const send = () => document.querySelector<HTMLButtonElement>("button[aria-label='Send']")!;

describe("Auto configuration panel", () => {
  it("opens with the three goals as the first message, and a goal starts the chat", async () => {
    const { port, calls } = fake();
    mount(port);
    await tick();
    const buttons = [...document.querySelectorAll<HTMLButtonElement>(".autocfg-goal")];
    expect(buttons.map(b => b.querySelector("b")!.textContent)).toEqual([
      "Minimal spend first, but quality must stay above average", "Balance between quality and spend", "Quality first, spend doesn't matter"]);
    buttons[2]!.click();
    await tick();
    expect(calls).toContain("start:quality");
    expect(text()).toContain("A preview is pending. No settings have been applied.");
    expect(text()).not.toContain("Configured.");
    // A message refines a pending preview without applying it; only Confirm writes.
    write("Change it"); send().click(); await tick();
    expect(calls).toContain("send:Change it");
    expect(calls).not.toContain("confirm");
  });
  it("shows the exact before and after difference of an apply, and Undo restores through the port", async () => {
    const { port, calls } = fake({ ...empty(), strategy: "balanced", entries: [done("e1", "Balance between quality and spend")], revisions: [revision()] });
    mount(port);
    await tick();
    expect(text()).toContain("model_availability.rules[0].maxSlots");
    expect(document.querySelector(".autocfg-new")!.textContent).toBe("2");
    expect(document.querySelector(".autocfg-old")!.textContent).toBe("none");
    [...document.querySelectorAll<HTMLButtonElement>(".autocfg-rev-h button")].find(b => b.textContent === "Undo")!.click();
    await tick();
    expect(calls).toContain("undo:r1");
    expect(document.querySelector(".autocfg-rev")!.getAttribute("data-undone")).toBe("true");
    expect(text()).toContain("Undone");
  });
  it("sends any later message on the remembered goal, with the chosen target", async () => {
    const { port, calls, sent } = fake({ ...empty(), strategy: "saving", entries: [done("e1", "x")], revisions: [] });
    mount(port);
    await tick();
    write("Use Opus only for review");
    send().click();
    await tick();
    expect(calls).toContain("send:Use Opus only for review");
    expect(sent.at(-1)).toEqual({ kind: "active" });
    expect(text()).toContain("Refined.");
    // A new profile needs a valid, unused name; the machine is asked only with one.
    const box = document.querySelector<HTMLInputElement>("input[type=checkbox]")!;
    box.checked = true; box.dispatchEvent(new Event("change", { bubbles: true }));
    write("Again"); await tick();
    expect(send().getAttribute("aria-disabled")).toBe("true");
    const name = document.querySelector<HTMLInputElement>("input[aria-label='New profile name']")!;
    name.value = "fast"; name.dispatchEvent(new Event("input", { bubbles: true }));
    expect(send().getAttribute("data-why")).toBe("A profile with that name exists");
    name.value = "spend-first"; name.dispatchEvent(new Event("input", { bubbles: true }));
    send().click();
    await tick();
    expect(sent.at(-1)).toEqual({ kind: "new_profile", name: "spend-first" });
  });
  it("is read-only while the machine is offline, says it is not part of any project, and collapses to a pill", async () => {
    const { port, calls } = fake();
    const { place } = mount(port, { off: "Home is offline, so nothing can be configured" });
    await tick();
    expect(text()).toContain("Not part of any project");
    document.querySelector<HTMLButtonElement>(".autocfg-goal")!.click();
    await tick();
    expect(calls).toEqual(["history"]);
    (document.querySelector("button[aria-label='Collapse Auto configuration']") as HTMLButtonElement).click();
    expect(place().collapsed).toBe(true);
    expect(document.querySelector(".sidechat-pill-open")!.getAttribute("aria-label")).toBe("Expand Auto configuration");
  });
  it("says why a failed reply has no answer", () => {
    expect(autoConfigReason({ id: "a", question: "q", at: 1, state: "failed", reason: "engine_unavailable" })).toContain("could not be started");
    expect(autoConfigReason({ id: "a", question: "q", at: 1, state: "interrupted" })).toContain("Interrupted");
  });
});

const GROUPS: AutoModelGroup[] = [
  { engine: "claude-agent-acp", label: "Claude", status: "Connected", models: [{ id: "opus", label: "Opus 5.5" }, { id: "haiku", label: "Haiku 5.5" }] },
  { engine: "codex-acp", label: "Codex", status: "Connected", models: [{ id: "sol", label: "6.2 Sol" }] },
  { engine: "opencode", label: "OpenCode", status: "No connection", why: "No OpenCode connection", models: [{ id: "glm", label: "GLM-5.3 Flash" }] },
];
const boxes = () => [...document.querySelectorAll<HTMLInputElement>(".autocfg-models input[type=checkbox]")];
const tick1 = async (box: HTMLInputElement, on: boolean) => { box.checked = on; box.dispatchEvent(new Event("change", { bubbles: true })); await tick(); };
const named = (label: string) => [...document.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.trim() === label || b.getAttribute("aria-label") === label)!;

describe("Auto configuration: choosing the models first", () => {
  it("asks which models to use before the goals, all ticked, grouped by engine with status, an unusable engine left out", async () => {
    const { port, picks, calls } = fake();
    mount(port, { models: GROUPS });
    await tick();
    expect(document.querySelector(".autocfg-goal")).toBeNull();
    expect([...document.querySelectorAll(".autocfg-eng legend")].map(l => l.textContent?.replace(/\s+/g, " ").trim())).toEqual(["Claude Connected", "Codex Connected", "OpenCode No connection"]);
    expect(boxes().map(b => [b.getAttribute("aria-label"), b.checked, b.matches(":disabled")])).toEqual([["Claude: Opus 5.5", true, false], ["Claude: Haiku 5.5", true, false], ["Codex: 6.2 Sol", true, false], ["OpenCode: GLM-5.3 Flash", false, true]]);
    expect(text()).toContain("3 of 3 models selected");
    expect(text()).toContain("No OpenCode connection. Its models are left out.");
    // Untick one, continue, pick a goal: the machine gets exactly the ticked models.
    await tick1(boxes()[1]!, false);
    expect(text()).toContain("2 of 3 models selected");
    named("Continue").click();
    await tick();
    expect(text()).toContain("2 models selected.");
    document.querySelectorAll<HTMLButtonElement>(".autocfg-goal")[1]!.click();
    await tick();
    expect(calls).toContain("start:balanced");
    expect(picks.at(-1)).toEqual([{ engine: "claude-agent-acp", id: "opus" }, { engine: "codex-acp", id: "sol" }]);
    // A pending preview is not an applied chat entry.
    expect(document.querySelector(".autocfg-used")).toBeNull();
  });
  it("cannot continue with nothing ticked, and Select all / Clear all work per engine", async () => {
    const { port, calls } = fake();
    mount(port, { models: GROUPS, phone: true });
    await tick();
    expect(document.querySelector("section.sidechat-sheet")).not.toBeNull();
    named("Clear every Claude model").click();
    await tick();
    expect(boxes().filter(b => b.checked).length).toBe(1);
    await tick1(boxes()[2]!, false);
    expect(named("Continue").getAttribute("data-why")).toBe("Select at least one model");
    named("Continue").click();
    await tick();
    expect(document.querySelector(".autocfg-goal")).toBeNull();
    expect(calls).toEqual(["history"]);
    named("Select every Claude model").click();
    await tick();
    expect(boxes().filter(b => b.checked).length).toBe(2);
  });
  it("shows the remembered selection and lets a follow-up change the models", async () => {
    const { port, picks, calls } = fake({ ...empty(), strategy: "balanced", models: [{ engine: "claude-agent-acp", id: "opus" }], entries: [done("e1", "Balance between quality and spend", { models: [{ engine: "claude-agent-acp", id: "opus" }] })], revisions: [] });
    mount(port, { models: GROUPS });
    await tick();
    expect(named("Change models (1)")).toBeDefined();
    expect(boxes()).toHaveLength(0);
    named("Change models (1)").click();
    await tick();
    expect(boxes().filter(b => b.checked).map(b => b.getAttribute("aria-label"))).toEqual(["Claude: Opus 5.5"]);
    await tick1(boxes()[2]!, true);
    named("Change models (2)").click(); await tick(); named("Change models (2)").click(); await tick();
    write("Use the new one for review");
    send().click();
    await tick();
    expect(calls).toContain("send:Use the new one for review");
    expect(picks.at(-1)).toEqual([{ engine: "claude-agent-acp", id: "opus" }, { engine: "codex-acp", id: "sol" }]);
  });
});

describe("settings assistant port", () => {
  it("sends machine-level calls only and keeps only the named fields", async () => {
    const asked: Record<string, unknown>[] = [];
    const wire = { id: "e1", question: "q", at: 1, state: "done", answer: "a", secret: "x", strategy: "saving" };
    const chat = { strategy: "saving", models: [{ engine: "codex-acp", id: "sol", extra: 1 }], target: { kind: "new_profile", name: "p" }, goals, entries: [wire], revisions: [{ id: "r", entry: "e1", at: 1, summary: "s", surfaces: ["routing"], diff: [{ path: "p", before: "1", after: null, extra: 1 }], truncated: false, undone: false, previous: { routing: {} } }] };
    let refreshed = 0;
    const port = createSettingsAssistantPort(async params => { asked.push(params); return { ok: true, result: { chat, entry: wire, preview: preview("saving"), undo: { revision: "r" } } }; }, async () => { refreshed++; });
    const started = await port.start("saving", { kind: "new_profile", name: "p" }, [{ engine: "codex-acp", id: "sol" }]);
    expect(asked[0]).toEqual({ action: "start", goal: "saving", target: { kind: "new_profile", name: "p" }, models: [{ engine: "codex-acp", id: "sol" }] });
    expect(started.ok && started.chat.models).toEqual([{ engine: "codex-acp", id: "sol" }]);
    expect(asked.every(a => !("projectId" in a))).toBe(true);
    expect(started.ok && started.chat.entries[0]).toEqual({ id: "e1", question: "q", at: 1, state: "done", answer: "a", strategy: "saving" });
    expect(started.ok && JSON.stringify(started.chat)).not.toContain("previous");
    const polled = await port.poll("e1");
    expect(polled?.chat.revisions[0]!.diff).toEqual([{ path: "p", before: "1", after: null }]);
    expect(refreshed).toBe(1);
    await port.poll("e1");
    expect(refreshed).toBe(1);
    expect((await port.undo("r")).ok).toBe(true);
    expect(refreshed).toBe(2);
    expect(assistantChat({ entries: "no" })).toBeNull();
  });
  it("reports a refusal in the machine's words", async () => {
    const port = createSettingsAssistantPort(async () => ({ ok: false, code: "assistant_no_route", message: "No model can run the assistant." }), async () => {});
    expect(await port.start("quality")).toEqual({ ok: false, code: "assistant_no_route", message: "No model can run the assistant." });
    expect(await port.history()).toBeNull();
  });
});

describe("Applied changes across refreshes", () => {
  const rows = (n: number) => Array.from({ length: n }, (_, i) => ({ path: `model_availability.rules[${i}].maxSlots`, before: null, after: "2" }));
  // Every read of the chat is a new object graph with the same ids, as each poll brings.
  const fresh = (chat: AssistantChat): AssistantChat => structuredClone(chat);
  const diffs = () => [...document.querySelectorAll<HTMLDetailsElement>("details.autocfg-diff")];
  const toggle = async (d: HTMLDetailsElement, open: boolean) => { d.open = open; d.dispatchEvent(new Event("toggle")); await tick(); };
  async function refreshed(initial: AssistantChat) {
    const { port } = fake(initial);
    let chat = initial;
    port.history = async () => fresh(chat);
    port.send = async message => { const entry = done(`e${chat.entries.length + 1}`, message, { answer: "Refined." }); chat = { ...chat, entries: [...chat.entries, entry] }; return { ok: true, entry, chat: fresh(chat) }; };
    mount(port);
    await tick();
    return async () => { write("More"); send().click(); await tick(); await tick(); };
  }
  it("keeps a list the reader closed closed and one the reader opened open", async () => {
    const refresh = await refreshed({ ...empty(), strategy: "balanced", entries: [done("e1", "x")],
      revisions: [revision({ id: "small", diff: rows(2) }), revision({ id: "large", diff: rows(13) })] });
    const [small, large] = diffs();
    expect([small.open, large.open]).toEqual([true, false]);
    await toggle(small, false);
    await toggle(large, true);
    await refresh();
    const after = diffs();
    expect(after).toHaveLength(2);
    expect(after.map(d => d.open)).toEqual([false, true]);
  });
});

describe("Auto configuration: after a run ends", () => {
  const running = (): AssistantEntry => ({ id: "e1", question: "Balance", at: 1, state: "running" });
  it("starts the save-as row over once the new profile is saved", async () => {
    const [names, setNames] = createSignal<string[]>(["fast"]);
    const saved = revision({ profile: { kind: "created", name: "light-trio" } });
    const chat: AssistantChat = { ...empty(), strategy: "balanced", entries: [done("e1", "Balance")], revisions: [saved] };
    const { port } = fake(empty());
    port.history = async () => { setNames(["fast", "light-trio"]); return chat; };
    mount(port, { names });
    await tick();
    document.querySelector<HTMLInputElement>(".autocfg-target input[type='checkbox']")!.click();
    await tick();
    const name = document.querySelector<HTMLInputElement>("input[aria-label='New profile name']")!;
    name.value = "light-trio"; name.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    await tick();
    expect(text()).toContain("Saved as the new profile light-trio.");
    expect(document.querySelector("input[aria-label='New profile name']")).toBeNull();
    expect(text()).not.toContain("A profile with that name exists");
  });
  it("shows idle as soon as the result lands, without waiting for the next poll", async () => {
    const saved = revision({ profile: { kind: "created", name: "light-trio" } });
    const live: AssistantChat = { ...empty(), strategy: "balanced", entries: [running()], revisions: [saved] };
    const finished: AssistantChat = { ...live, entries: [done("e1", "Balance")] };
    const { port } = fake(empty());
    port.history = async () => live;
    port.poll = async () => ({ entry: finished.entries[0]!, chat: finished });
    mount(port);
    await tick();
    await tick(); await tick();
    expect(document.querySelector(".sidechat-wait")).toBeNull();
    expect(text()).toContain("Configured.");
  });
});
