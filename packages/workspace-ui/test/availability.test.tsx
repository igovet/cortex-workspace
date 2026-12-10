import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID, type MachineConfig, type ModelAvailability, type WorkspaceCommand, type WorkspaceState } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { availabilityProblems, crossesMidnight, parseLimit, validTime, windowProblem, withRule } from "../src/availability-rules";
import { flush, projection, scriptedPort } from "./support";

let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });

const settled = async () => { for (let i = 0; i < 12; i++) await flush(); };
const all = <T extends Element = HTMLElement>(selector: string) => [...document.querySelectorAll<T>(selector)];
const control = <T extends HTMLElement = HTMLElement>(label: string) => all<T>("input, button").find(b => b.getAttribute("aria-label") === label || b.textContent?.trim() === label);
const models = () => document.querySelector<HTMLElement>('section[aria-label="OpenCode · nexum"] details > summary')!;
const M = `/settings/machine/${LOCAL_MACHINE_ID}`;

function world(patch?: (c: MachineConfig) => void): WorkspaceState {
  const state = emptyWorkspace();
  state.machines[0].connection = "connected";
  const c = state.machines[0].config;
  c.revisions.model_availability = 5;
  c.surfaces.model_availability = { rules: [] };
  c.modelAvailability = {
    providers: [
      { provider: "claude-agent-acp", engine: "claude-agent-acp", models: [{ model: "opus", unlimited: false, open: true }] },
      { provider: "opencode/nexum", engine: "opencode", models: [{ model: "nexum/qwen-4-max", unlimited: false, open: false }] },
    ],
    pace: [{
      engine: "claude-agent-acp", connection: "cn_a", window: "seven_day", used: 62.5, remaining: 37.5, resetsAt: Date.now() / 1000 + 2 * 86_400, daysLeft: 2,
      dailyBudget: 18.75, expectedDaily: 20, observedDays: 6, enoughToday: true, lastsUntilReset: false, recommendation: "prefer_unlimited",
      recent: [{ date: "2026-12-05", used: 21 }, { date: "2026-12-06", used: 19 }],
    }],
  };
  patch?.(c);
  return state;
}
async function open(path: string, state = world()) {
  const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", path);
  const root = document.createElement("div");
  document.body.append(root);
  dispose = render(() => <Workspace port={s.port} />, root);
  await settled();
  s.emit(projection("1", state));
  await settled();
  return s;
}
const last = (s: ReturnType<typeof scriptedPort>) => s.commands.at(-1)!.payload as Extract<WorkspaceCommand, { type: "save_surface" }>;

describe("availability rules", () => {
  it("accepts 24-hour times and refuses windows that never change", () => {
    for (const ok of ["0:00", "09:00", "23:59", "24:00"]) expect(validTime(ok), ok).toBe(true);
    for (const bad of ["24:01", "9am", "12:60", ""]) expect(validTime(bad), bad).toBe(false);
    expect(windowProblem(null)).toBeNull();
    expect(windowProblem({ start: "09:00", end: "18:00" })).toBeNull();
    expect(windowProblem({ start: "22:00", end: "06:00" })).toBeNull();
    expect(windowProblem({ start: "09:00", end: "09:00" })).toMatch(/must differ/);
    expect(windowProblem({ start: "00:00", end: "24:00" })).toMatch(/must differ/);
    expect(windowProblem({ start: "9am", end: "18:00" })).toMatch(/24-hour/);
    expect(crossesMidnight({ start: "22:00", end: "06:00" })).toBe(true);
    expect(crossesMidnight({ start: "09:00", end: "18:00" })).toBe(false);
  });

  it("keeps only rules that set something, provider rules first", () => {
    let doc: ModelAvailability = { rules: [] };
    doc = withRule(doc, "model", "codex-acp/sol", { window: { start: "22:00", end: "06:00" } });
    doc = withRule(doc, "provider", "opencode/nexum", { unlimited: true });
    expect(doc.rules.map(r => `${r.scope}:${r.target}`)).toEqual(["provider:opencode/nexum", "model:codex-acp/sol"]);
    doc = withRule(doc, "provider", "opencode/nexum", { window: { start: "09:00", end: "18:00" } });
    expect(doc.rules[0]).toEqual({ scope: "provider", target: "opencode/nexum", unlimited: true, window: { start: "09:00", end: "18:00" } });
    doc = withRule(doc, "provider", "opencode/nexum", { unlimited: false });
    expect(doc.rules[0]).toEqual({ scope: "provider", target: "opencode/nexum", window: { start: "09:00", end: "18:00" } });
    doc = withRule(doc, "provider", "opencode/nexum", { window: null });
    expect(doc.rules).toEqual([{ scope: "model", target: "codex-acp/sol", window: { start: "22:00", end: "06:00" } }]);
    expect(availabilityProblems(withRule(doc, "model", "codex-acp/sol", { window: { start: "10:00", end: "10:00" } }))).toHaveLength(1);
  });
});

describe("slot and request limits", () => {
  it("default to unlimited, and a cleared limit leaves no rule behind", () => {
    let doc: ModelAvailability = { rules: [] };
    doc = withRule(doc, "provider", "opencode/openkodo", { maxSlots: 20 });
    expect(doc.rules).toEqual([{ scope: "provider", target: "opencode/openkodo", maxSlots: 20 }]);
    doc = withRule(doc, "provider", "opencode/openkodo", { rpm: 60, unlimited: true });
    expect(doc.rules[0]).toEqual({ scope: "provider", target: "opencode/openkodo", unlimited: true, maxSlots: 20, rpm: 60 });
    doc = withRule(doc, "provider", "opencode/openkodo", { maxSlots: null, rpm: null, unlimited: false });
    expect(doc.rules).toEqual([]);
  });
  it("parses whole numbers from 1 and treats empty as unlimited", () => {
    expect(parseLimit("", 100)).toEqual({ value: null });
    expect(parseLimit(" 20 ", 100)).toEqual({ value: 20 });
    for (const bad of ["0", "-1", "1.5", "abc", "101"]) expect(parseLimit(bad, 100).problem, bad).toBeTruthy();
    expect(availabilityProblems({ rules: [{ scope: "provider", target: "codex-acp", maxSlots: 0 }] })).toHaveLength(1);
  });
  it("saves max slots and requests per minute from the provider and model rows and shows live use", async () => {
    const s = await open(`${M}/orchestration/availability`, world(c => {
      c.modelAvailability!.slots = [{ key: "provider:opencode/nexum", active: 20, waiting: 3, maxSlots: 20, rpm: null, requestsLastMinute: 0 }];
      c.surfaces.model_availability = { rules: [{ scope: "provider", target: "opencode/nexum", maxSlots: 20 }] };
    }));
    expect(control<HTMLInputElement>("OpenCode · nexum: max slots")!.value).toBe("20");
    expect(document.body.textContent).toContain("In use now: 20 of 20, 3 waiting.");
    expect(control<HTMLInputElement>("Claude: max slots")!.value).toBe("");
    const rpm = control<HTMLInputElement>("Claude: requests per minute")!;
    rpm.value = "45";
    rpm.dispatchEvent(new Event("change", { bubbles: true }));
    await settled();
    control("Save model availability on This machine")!.click();
    await settled();
    expect(last(s).value).toEqual({ rules: [
      { scope: "provider", target: "claude-agent-acp", rpm: 45 },
      { scope: "provider", target: "opencode/nexum", maxSlots: 20 },
    ] });
  });
});

describe("availability settings page", () => {
  it("lists every enabled provider, including OpenCode providers, and the plan pace", async () => {
    await open(`${M}/orchestration/availability`);
    expect(document.querySelector("h1.set-title")?.textContent).toBe("Availability");
    expect(document.querySelector('section[aria-label="Claude"]')).toBeTruthy();
    expect(document.querySelector('section[aria-label="OpenCode · nexum"]')).toBeTruthy();
    expect(document.body.textContent).toContain("weekly limit 62.5% used");
    expect(document.body.textContent).toContain("Prefer unlimited models");
    expect(document.body.textContent).toContain("from the last 6 days observed");
    expect(document.body.textContent).not.toContain("Closed now: outside its hours.");
    models().click();
    await settled();
    expect(document.body.textContent).toContain("Closed now: outside its hours.");
    models().click();
    await settled();
    expect(document.body.textContent).not.toContain("Closed now: outside its hours.");
  });

  it("saves an unlimited provider and a daily window for one model", async () => {
    const s = await open(`${M}/orchestration/availability`);
    control<HTMLInputElement>("OpenCode · nexum: unlimited")!.click();
    await settled();
    models().click();
    await settled();
    control<HTMLInputElement>("nexum/qwen-4-max: working hours")!.click();
    await settled();
    const from = control<HTMLInputElement>("nexum/qwen-4-max: from (24-hour, local time)")!;
    from.value = "20:30";
    from.dispatchEvent(new Event("change", { bubbles: true }));
    await settled();
    control("Save model availability on This machine")!.click();
    await settled();
    expect(last(s)).toMatchObject({ type: "save_surface", surface: "model_availability", revision: 5 });
    expect(last(s).value).toEqual({ rules: [
      { scope: "provider", target: "opencode/nexum", unlimited: true },
      { scope: "model", target: "opencode/nexum/qwen-4-max", window: { start: "20:30", end: "18:00" } },
    ] });
  });

  it("keeps unread or broken settings read-only", async () => {
    const s = await open(`${M}/orchestration/availability`, world(c => { c.modelAvailability!.problem = "Model availability settings could not be read safely."; }));
    expect(document.body.textContent).toContain("could not be read safely");
    expect(s.commands).toHaveLength(0);
  });
});
