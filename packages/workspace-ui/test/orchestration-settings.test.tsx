import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID, type MachineConfig, type Project, type RoutingRules, type UserDefaults, type WorkspaceCommand, type WorkspaceState } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { flush, projection, scriptedPort } from "./support";

/**
 * The orchestration settings are organised as the Cortex settings panel: one frame for each section, one frame on each
 * (context bar, profile bar, strips, save bar), and one draft per file. These tests walk the sections on a port that offers
 * everything, with the machine's configuration sent as the service sends it.
 */
let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });

const settled = async () => { for (let i = 0; i < 12; i++) await flush(); };
const $ = <T extends Element = HTMLElement>(selector: string) => document.querySelector<T>(selector);
const all = <T extends Element = HTMLElement>(selector: string) => [...document.querySelectorAll<T>(selector)];
const button = (text: string) => all("button, a").find(b => b.textContent?.trim() === text || b.getAttribute("aria-label") === text);
const title = () => $("h1.set-title")?.textContent;
const bar = () => $(".savebar")?.textContent ?? "";
const M = `/settings/machine/${LOCAL_MACHINE_ID}`;

const project: Project = { id: "p", machineId: LOCAL_MACHINE_ID, name: "Cedar", repository: "/cedar", openBranch: "main", defaultBranch: "main" };
function world(patch?: (c: MachineConfig) => void): WorkspaceState {
  const state = emptyWorkspace();
  state.machines[0].connection = "connected";
  state.projects.push(project);
  const c = state.machines[0].config;
  c.catalogue["claude-agent-acp"].models = [{ id: "opus", label: "Opus", efforts: ["medium", "high"], observed: true }];
  c.setup["claude-agent-acp"].status = "connected";
  c.surfaces.routing.engines["claude-agent-acp"].enabled = ["opus"];
  c.surfaces.routing.providers = ["claude-agent-acp"];
  c.surfaces.user_defaults = { ...c.surfaces.user_defaults, coordinator: { engine: "claude-agent-acp", model: "opus", effort: "high", parameters: {} } };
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
const go = async (text: string) => { (all('nav[aria-label="Settings"] a.snav').find(t => t.textContent?.trim() === text) as HTMLElement).click(); await settled(); };
/** A settings table takes its roles from its header row a frame after it is drawn. */
const frames = () => new Promise(resolve => setTimeout(resolve, 60));
const current = () => all('nav[aria-label="Settings"] .snav.sub[aria-current="page"]').map(a => a.textContent);

const SECTIONS = ["Defaults", "Coordinator models", "Models", "Engines and models", "Project ceiling", "Routing", "Auxiliary models", "Availability", "Profiles", "MCP servers", "Connections"];

describe("orchestration settings, organised as the Cortex settings panel", () => {
  it("lists the sections in the panel's order and opens Defaults on the bare route", async () => {
    await open(`${M}/orchestration`);
    expect(all('nav[aria-label="Settings"] .snav.sub').map(a => a.textContent?.trim())).toEqual(SECTIONS);
    expect(title()).toBe("Defaults");
    expect(current()).toEqual(["Defaults"]);
    // Page links, not tabs: nothing promises arrow keys, and the open one is the current page.
    expect(all('nav[aria-label="Settings"] [role="tab"], nav[aria-label="Settings"] [aria-selected]')).toEqual([]);
    // Engine connections is no longer an item of its own beside Orchestration.
    expect(all('nav[aria-label="Settings"] .snav:not(.sub)').map(a => a.textContent?.trim())).not.toContain("Engine connections");
  });

  it("lands each existing link on the section or page it names", async () => {
    const cases: [string, string, string][] = [
      ["orchestration/defaults", "Defaults", "Defaults"], ["orchestration/coordinator", "Coordinator models", "Coordinator models"], ["orchestration/models", "Models", "Models"], ["orchestration/engines", "Engines and models", "Engines and models"],
      ["orchestration/ceiling", "Project ceiling", "Project ceiling"], ["orchestration/routing?tab=quota", "Routing", "Routing"], ["orchestration/effective", "Route preview", "Routing"],
      ["orchestration/policy", "Defaults", "Defaults"], ["orchestration/tools", "MCP servers", "MCP servers"], ["orchestration/profiles", "Profiles", "Profiles"],
      ["orchestration/auxiliary", "Auxiliary models", "Auxiliary models"], ["orchestration/availability", "Availability", "Availability"],
      ["orchestration/files", "Files and sources", "Routing"], ["connections", "Connections", "Connections"],
    ];
    for (const [path, heading, selected] of cases) {
      await open(`${M}/${path}`);
      expect(title(), path).toBe(heading);
      expect(document.body.textContent, path).not.toContain("Tools and MCP");
      expect(current(), path).toEqual([selected]);
      if (path.endsWith("policy")) {
        expect($("#set-machine-ceiling"), path).toBeTruthy();
        // The page scrolls to Machine ceiling, and the keyboard goes there with it.
        expect(document.activeElement?.tagName, path).toBe("H2");
        expect(document.activeElement?.textContent, path).toBe("Machine ceiling");
      }
      if (path === "orchestration/effective" || path === "orchestration/files") expect(all("a.ws-back").map(a => a.textContent), path).toEqual(["Back to Routing"]);
      dispose?.(); dispose = undefined; document.body.innerHTML = "";
    }
  });

  it("puts the profile bar on every section and the project picker only on the sections that can act on a project", async () => {
    const pages: [string, boolean][] = [["orchestration/defaults", false], ["orchestration/coordinator", true], ["orchestration/models", true], ["orchestration/engines", true], ["orchestration/ceiling", true], ["orchestration/routing", true], ["orchestration/auxiliary", false], ["orchestration/profiles", false], ["orchestration/tools", true], ["connections", false]];
    for (const [path, scoped] of pages) {
      await open(`${M}/${path}`);
      expect($(".set-prof"), path).toBeTruthy();
      expect(button("Save as new…"), path).toBeTruthy();
      expect(!!$('[popovertarget="m-scope-project"]'), path).toBe(scoped);
      dispose?.(); dispose = undefined; document.body.innerHTML = "";
    }
  });

  it("leaves the connection state to the sidebar chip on a desktop and says only when the machine is offline", async () => {
    const state = () => { const st = $('[aria-label="Machine and project"] .ws-ctx-state'); return { text: st?.textContent?.trim(), drawnHidden: st?.querySelector(".ws-ctx-word")?.getAttribute("aria-hidden"), read: st?.nextElementSibling?.matches(".ws-live") ? st.nextElementSibling.textContent : null }; };
    const s = await open(`${M}/orchestration/models`);
    // One machine, connected: the band repeats neither its name nor its state; the sidebar shows both.
    expect(state().text).toBeUndefined();
    expect(all('[aria-label="Machine and project"] b').length).toBe(0);
    expect(all('[aria-label="Machine and project"] .l-compact-hide, [aria-label="Machine and project"] .l-tight-hide').map(e => e.textContent?.trim())).toEqual(["Project"]);
    // This machine is connected exactly when its service is: the port says it went away.
    s.emit({ kind: "connection", connection: { state: "disconnected", reason: null, at: null } });
    await settled();
    expect(state()).toEqual({ text: "Offline", drawnHidden: "true", read: "Offline" });
  });

  it("shows no validation on a pristine Add server form and shows it once a field is left or Next is pressed", async () => {
    await open(`${M}/orchestration/tools/new`);
    const name = $<HTMLInputElement>('input[aria-label="Server name"]')!, command = $<HTMLInputElement>('input[aria-label="Command"]')!;
    expect([name.placeholder, command.placeholder].every(Boolean)).toBe(true);
    expect(all(".ws-err").length).toBe(0);
    name.focus(); name.blur(); await settled();
    expect(all(".ws-err").length).toBe(1);
    button("Next: Connect")!.click(); await settled();
    expect(all(".ws-err").length).toBe(2);
  });

  it("settles after a width change: the size observers write nothing the second time round", async () => {
    // jsdom has no layout, so stand in for it: every observed box reports a change of size on each round, and the names
    // in it are all cut. A loop would keep writing to the page forever; a settled page writes only on the first round.
    const watchers: { cb: () => void }[] = [];
    class FakeResize { constructor(public cb: () => void) { watchers.push(this); } observe() {} unobserve() {} disconnect() {} }
    const frames: (() => void)[] = [];
    vi.stubGlobal("ResizeObserver", FakeResize);
    vi.stubGlobal("requestAnimationFrame", (f: () => void) => frames.push(f));
    const wide = vi.spyOn(Element.prototype, "scrollWidth", "get").mockImplementation(() => 500);
    const narrow = vi.spyOn(Element.prototype, "clientWidth", "get").mockImplementation(() => 100);
    try {
      await open(`${M}/orchestration/defaults`);
      const writes = new MutationObserver(() => {});
      writes.observe(document.body, { attributes: true, childList: true, subtree: true, characterData: true });
      const round = async () => { writes.takeRecords(); watchers.slice().forEach(w => w.cb()); frames.splice(0).forEach(f => f()); await settled(); return writes.takeRecords().length; };
      const counts: number[] = [];
      for (let i = 0; i < 4; i++) counts.push(await round());
      expect(watchers.length).toBeGreaterThan(0);
      expect(counts.slice(1).every(n => n === 0), `writes per round: ${counts.join(", ")}`).toBe(true);
      writes.disconnect();
    } finally { wide.mockRestore(); narrow.mockRestore(); vi.unstubAllGlobals(); }
  });

  it("keeps the profile actions in one compact row with a menu on a phone", async () => {
    const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
    history.replaceState(null, "", `${M}/orchestration/defaults`);
    const root = document.createElement("div");
    document.body.append(root);
    dispose = render(() => <Workspace port={s.port} shell={{ kind: "phone", machine: () => ({ name: "Desktop", state: "connected", path: "direct", lastConnectedAt: null }), openMachines() {}, openSettings() {}, retry() {}, attach() {} }} />, root);
    await settled();
    s.emit(projection("1", world()));
    await settled();
    expect($(".set-prof-a")).toBeNull();
    expect($('.set-prof [aria-label="More profile actions"]')).toBeTruthy();
    expect(all('#m-prof-more [role="menuitem"]').map(i => i.textContent?.trim()).slice(0, 2)).toEqual(expect.arrayContaining(["Save as new…"]));
    // The phone's band has no sidebar, so it keeps the connection state.
    expect($('[aria-label="Machine and project"] .ws-ctx-state')?.textContent?.trim()).toBe("Connected");
  });

  it("Defaults: shows each recommendation and saves the defaults draft with its own button", async () => {
    const s = await open(`${M}/orchestration/defaults`);
    expect(all(".srow .d.rec").map(d => d.textContent)).toContain("Recommended: A strong general model; it plans and checks the work.");
    expect($(".set-rec")?.textContent).toMatch(/^Recommended: /);
    all(".seg button").find(b => b.textContent === "English")!.click();
    await settled();
    expect(bar()).toContain("1 unsaved change in defaults");
    button("Save defaults on This machine")!.click();
    await settled();
    expect(last(s)).toMatchObject({ type: "save_surface", surface: "user_defaults" });
    expect((last(s).value as UserDefaults).language).toBe("en");
    s.receipt(true);
    await settled();
    expect(bar()).toContain("Saved on This machine.");
  });

  it("Defaults: Auto routing is kept as the default of new tasks, with its strategy and escalation, and Off removes it", async () => {
    const s = await open(`${M}/orchestration/defaults`);
    const strategy = (text: string) => all<HTMLButtonElement>('[aria-label="Auto routing for new tasks"] button').find(b => b.textContent === text)!;
    expect(strategy("Off").getAttribute("aria-current")).toBe("true");
    expect($('[aria-label="Adaptive escalation for new tasks"]')).toBeNull();
    strategy("Quality").click();
    await settled();
    expect(bar()).toContain("1 unsaved change in defaults");
    $<HTMLInputElement>('[aria-label="Adaptive escalation for new tasks"]')!.click();
    await settled();
    button("Save defaults on This machine")!.click();
    await settled();
    expect((last(s).value as UserDefaults).autoCoordinator).toEqual({ mode: "auto", strategy: "quality", adaptiveEscalation: false });
  });

  it("Defaults: turning Auto routing Off removes the saved default", async () => {
    const s = await open(`${M}/orchestration/defaults`, world(c => { c.surfaces.user_defaults.autoCoordinator = { mode: "auto", strategy: "fast", adaptiveEscalation: true }; }));
    const strategy = (text: string) => all<HTMLButtonElement>('[aria-label="Auto routing for new tasks"] button').find(b => b.textContent === text)!;
    expect(strategy("Fast").getAttribute("aria-current")).toBe("true");
    strategy("Off").click();
    await settled();
    button("Save defaults on This machine")!.click();
    await settled();
    expect((last(s).value as UserDefaults).autoCoordinator ?? null).toBeNull();
  });

  it("Defaults: the technical question timeout is off by default, takes whole minutes and clears back to off", async () => {
    const s = await open(`${M}/orchestration/defaults`);
    const field = () => $<HTMLInputElement>('[aria-label="Technical question timeout in minutes"]')!;
    expect(field().value).toBe("");
    expect(field().placeholder).toBe("Off");
    field().value = "45";
    field().dispatchEvent(new Event("input", { bubbles: true }));
    await settled();
    expect(bar()).toContain("1 unsaved change in defaults");
    button("Save defaults on This machine")!.click();
    await settled();
    expect((last(s).value as UserDefaults).technicalQuestionTimeoutMinutes).toBe(45);
    s.receipt(true);
    await settled();
    field().value = "";
    field().dispatchEvent(new Event("input", { bubbles: true }));
    await settled();
    button("Save defaults on This machine")!.click();
    await settled();
    expect((last(s).value as UserDefaults).technicalQuestionTimeoutMinutes ?? null).toBeNull();
  });

  it("Defaults: a timeout that is not a whole number of minutes is flagged before it is saved", async () => {
    await open(`${M}/orchestration/defaults`);
    const field = $<HTMLInputElement>('[aria-label="Technical question timeout in minutes"]')!;
    field.value = "2.5";
    field.dispatchEvent(new Event("input", { bubbles: true }));
    await settled();
    expect($(".ws-err[data-problem]")?.textContent).toMatch(/whole number of minutes/);
  });

  it("Defaults: clearing an exact route restores its Codex coordinator", async () => {
    const s = await open(`${M}/orchestration/defaults`, world(c => {
      c.catalogue["codex-acp"].models = [{ id: "gpt-6.2-sol", label: "Sol", efforts: ["medium"], observed: true }];
      c.setup["codex-acp"].status = "connected";
      c.surfaces.routing.engines["codex-acp"].enabled = ["gpt-6.2-sol"];
      c.surfaces.routing.providers.push("codex-acp");
      c.surfaces.user_defaults.coordinator = { engine: "codex-acp", model: "gpt-6.2-sol", effort: "medium", parameters: {} };
    }));
    const status = () => $('[aria-labelledby="set-coord-h"] .st')?.textContent;
    const bound = status();
    expect(bound).toMatch(/^Bound to .*Sol$/);

    button("Exact default route")!.click();
    button("Use an exact route")!.click();
    await settled();
    expect(status()).toBe(`${bound}, exact route`);

    button("Clear")!.click();
    await settled();
    expect(status()).toBe(bound);

    // The route round trip leaves no change; make a separate edit to inspect the save payload.
    button("English")!.click();
    button("Save defaults on This machine")!.click();
    await settled();
    expect(last(s).value).toMatchObject({
      routeDefault: null,
      coordinator: { engine: "codex-acp", model: "gpt-6.2-sol" },
    });
  });

  it("Models: switches a model off and saves the routing rules", async () => {
    const s = await open(`${M}/orchestration/models`);
    expect(all(".set-grp .set-h").map(h => h.textContent)).toContain("Claude1 of 1 on");
    $<HTMLInputElement>('input[aria-label="Opus enabled"]')!.click();
    await settled();
    button("Save routing rules on This machine")!.click();
    await settled();
    expect(last(s)).toMatchObject({ type: "save_surface", surface: "routing" });
    expect((last(s).value as RoutingRules).engines["claude-agent-acp"].enabled).toEqual([]);
  });

  it("Engines and models: automatic needs a tier in words before the save is offered", async () => {
    const s = await open(`${M}/orchestration/engines`);
    $<HTMLInputElement>('input[aria-label="Pick Opus automatically"]')!.click();
    await settled();
    expect(document.body.textContent).toContain("Choose a tier.");
    const save = button("Save routing rules on This machine")!;
    expect(save.getAttribute("aria-disabled")).toBe("true");
    expect(save.dataset.why).toBe("Fix 1 field");
    button("Opus: Standard")!.click();
    await settled();
    expect(button("Opus: Standard")!.getAttribute("aria-pressed")).toBe("true");
    button("Save routing rules on This machine")!.click();
    await settled();
    const value = last(s).value as RoutingRules;
    expect(value.engines["claude-agent-acp"].auto).toEqual(["opus"]);
    expect(value.engines["claude-agent-acp"].tiers.opus).toEqual(["standard"]);
  });

  it("Engines and models: switching Automatic off clears the model's preferred work, says so and Save goes through", async () => {
    const s = await open(`${M}/orchestration/engines`, world(c => {
      const e = c.surfaces.routing.engines["claude-agent-acp"];
      e.auto = ["opus"]; e.tiers = { opus: ["standard"] };
      e.policy = { opus: { effortFloor: null, maxEffort: null, effortLadder: null, alsoStandardFor: null, preferredFor: ["code"], preferredWhen: "hard bugs", requestNames: null, tierEfforts: null } };
    }));
    expect($("[data-cleared]")).toBeNull();
    $<HTMLInputElement>('input[aria-label="Pick Opus automatically"]')!.click();
    await settled();
    expect($("[data-cleared]")?.textContent).toContain("Preferred work cleared because the model is not automatic");
    expect(all("[data-problem]")).toHaveLength(0);
    button("Save routing rules on This machine")!.click();
    await settled();
    const saved = (last(s).value as RoutingRules).engines["claude-agent-acp"];
    expect(saved.auto).toEqual([]);
    expect(saved.policy.opus.preferredFor).toBeNull();
    expect(saved.policy.opus.preferredWhen).toBeNull();
  });

  it("keeps one routing draft across Models, Engines and models and Routing, with no prompt between them", async () => {
    await open(`${M}/orchestration/models`);
    $<HTMLInputElement>('input[aria-label="Opus enabled"]')!.click();
    await settled();
    await go("Engines and models");
    expect(title()).toBe("Engines and models");
    expect(all<HTMLDialogElement>("dialog").filter(d => d.open || d.hasAttribute("open")).map(d => d.textContent)).toEqual([]);
    expect(bar()).toContain("1 unsaved change in routing rules");
    await go("Routing");
    expect(title()).toBe("Routing");
    expect(bar()).toContain("1 unsaved change in routing rules");
  });

  it("writes nothing over a change made elsewhere until the owner has reviewed it", async () => {
    const s = await open(`${M}/orchestration/defaults`);
    all(".seg button").find(b => b.textContent === "Russian")!.click();
    await settled();
    button("Save defaults on This machine")!.click();
    await settled();
    s.receipt(false, undefined, "revision_conflict");
    await settled();
    expect(bar()).toContain("Changed elsewhere since you opened it. Nothing was written.");
    expect(button("Reapply mine")).toBeUndefined();
    button("Review changes")!.click();
    await settled();
    expect($(".ws-review")?.textContent).toContain("Changed by you");
    expect(button("Reapply mine")).toBeTruthy();
    expect(s.commands.filter(c => c.operation === "save_surface")).toHaveLength(1);
  });

  it("is read-only offline: every write and profile action is off with its reason, and nothing is sent", async () => {
    const s = await open(`${M}/orchestration/models`);
    // This machine is connected exactly when its service is: the port says it went away.
    s.emit({ kind: "connection", connection: { state: "disconnected", reason: null, at: null } });
    await settled();
    expect(document.body.textContent).toContain("This machine is offline, so settings are read-only");
    expect(document.body.textContent).toContain("Nothing is queued.");
    expect($<HTMLInputElement>('input[aria-label="Opus enabled"]')!.disabled).toBe(true);
    for (const label of ["Save to profile", "Save as new…"]) {
      expect(button(label)!.getAttribute("aria-disabled"), label).toBe("true");
      expect(button(label)!.dataset.why, label).toContain("offline");
    }
    button("Save as new…")!.click();
    await settled();
    expect(s.commands).toHaveLength(0);
  });

  it("Project ceiling: says what to do with no project chosen, then edits that project's ceiling", async () => {
    await open(`${M}/orchestration/ceiling`);
    expect(document.body.textContent).toContain("A ceiling belongs to one project");
    expect($(".savebar")).toBeNull();
    all("#m-scope-project .mi").find(b => b.textContent?.includes("Cedar"))!.click();
    await settled();
    expect(document.body.textContent).toContain("This project has no ceiling of its own. Saving creates one.");
    const field = $<HTMLInputElement>('input[aria-label="Project Attempts per task"]')!;
    field.value = "4";
    field.dispatchEvent(new Event("input", { bubbles: true }));
    await settled();
    expect(button("Save project ceiling on Cedar")).toBeTruthy();
  });

  it("Routing: shows its groups in the panel's order, and the writer's ladder follows complexity", async () => {
    await open(`${M}/orchestration/routing`);
    expect(all(".set-in > .set-grp").map(g => g.id)).toEqual(["set-files", "set-policy", "set-roles", "set-kinds", "set-quota", "set-deny", "set-router"]);
    expect($("#set-router")?.textContent).toContain("Effort by complexitylow: Low, normal: Medium, high: High");
    const labels = all("#set-roles .ws-group").map(el => el.textContent);
    expect(labels).toEqual(["New plan nodes", "Runtime stages", "Retained roles from earlier plans"]);
    const planRows = all("#set-roles .ws-group")[0];
    expect(planRows.nextElementSibling?.textContent).toContain("General");
    expect(planRows.nextElementSibling?.nextElementSibling?.textContent).toContain("ExplorerRead-onlyInvestigationLow: Light, normal: Standard, high: Deep");
    expect(planRows.nextElementSibling?.nextElementSibling?.nextElementSibling?.textContent).toBe("Runtime stages");
    const writer = all(".gr.orrow").find(r => r.textContent?.includes("Technical Writer"))!;
    expect(writer.textContent).toContain("Low: Light, normal: Standard, high: Deep");
    expect(button("Pin: Technical Writer")?.textContent).toBe("Pin…");
    expect(document.body.textContent).toContain("Project, then environment, then user. Files never merge.");
  });

  it("shows only enabled models in Routing policy and pins", async () => {
    const s = await open(`${M}/orchestration/routing`, world(c => {
      c.catalogue["claude-agent-acp"].models.push({ id: "fable", label: "Fable", efforts: ["max"], observed: true });
      c.surfaces.routing.pins["*"] = { engine: "claude-agent-acp", model: "fable", effort: "max" };
    }));
    expect($("#set-policy")?.textContent).toContain("Opus");
    expect($("#set-policy")?.textContent).not.toContain("Fable");
    expect($("#set-roles")?.textContent).toContain("Pinned model is disabled");
    button("Edit pin: All roles")!.click();
    expect(button("All roles pin model: Choose a model")).toBeTruthy();
    expect($('[aria-label="All roles pin model"]')?.textContent).toContain("Opus");
    expect($('[aria-label="All roles pin model"]')?.textContent).not.toContain("Fable");
    button("Done")!.click();
    expect(s.commands).toHaveLength(0);
  });

  it("omits disabled models from the route preview, including exclusions", async () => {
    await open(`${M}/orchestration/effective`, world(c => {
      c.catalogue["claude-agent-acp"].models.push({ id: "fable", label: "Fable", efforts: ["max"], observed: true });
    }));
    expect(document.body.textContent).toContain("Excluded");
    expect(document.body.textContent).toContain("Claude · Opus");
    expect(document.body.textContent).not.toContain("Fable");
  });

  it("saves auxiliary routes per job, preserving unrelated choices and omitting disabled models", async () => {
    const s = await open(`${M}/orchestration/auxiliary`, world(c => {
      c.revisions.auxiliary_models = 7;
      c.surfaces.auxiliary_models = { push: { engine: "claude-agent-acp", model: "fable", effort: "max" } };
      c.catalogue["claude-agent-acp"].models.push({ id: "fable", label: "Fable", efforts: ["max"], observed: true });
      c.catalogue["codex-acp"].models = [{ id: "gpt-6-luna", label: "Luna", efforts: ["low"], observed: true }];
      c.auxiliaryModels = {
        automatic: { engine: "codex-acp", model: "gpt-6-luna", effort: "low" },
        options: [{ engine: "claude-agent-acp", model: "opus", efforts: ["medium", "high"] }],
      };
    }));
    expect(document.body.textContent).toContain("Automatic: Codex · Luna · Low");
    expect(button("Task title model: Automatic")).toBeTruthy();
    expect(button("Sprint title model: Automatic")).toBeTruthy();
    expect(button("Squash message model: Automatic")).toBeTruthy();
    expect(button("Worker question translation model: Automatic")).toBeTruthy();
    expect(button("Push summary model: Unavailable")).toBeTruthy();
    expect(document.body.textContent).toContain("Saved choice is unavailable");
    expect($("#aux-commit")?.textContent).not.toContain("Fable");
    all("#aux-commit .mi").find(b => b.textContent?.includes("Opus"))!.click();
    await settled();
    expect(button("Commit message effort: Medium")).toBeTruthy();
    all("#aux-effort-commit .mi").find(b => b.textContent?.includes("High"))!.click();
    all("#aux-push .mi").find(b => b.textContent?.includes("Automatic"))!.click();
    await settled();
    expect(button("Squash message model: Automatic")).toBeTruthy();
    button("Save auxiliary models on This machine")!.click();
    await settled();
    expect(last(s)).toMatchObject({ type: "save_surface", surface: "auxiliary_models", revision: 7 });
    expect(last(s).value).toEqual({ commit: { engine: "claude-agent-acp", model: "opus", effort: "high" } });
  });

  it("shows a machine with no eligible auxiliary route and keeps unread configuration read-only", async () => {
    const s = await open(`${M}/orchestration/auxiliary`, world(c => {
      c.auxiliaryModels = { automatic: null, options: [] };
    }));
    expect(document.body.textContent).toContain("No eligible light model right now");
    expect(button("Commit message model: Automatic")?.getAttribute("aria-disabled")).toBe("true");
    expect(s.commands).toHaveLength(0);
  });

  it("ships Russian in the preset and shows Automatic for unset owner settings", async () => {
    const preset = JSON.parse(readFileSync(resolve(process.cwd(), "../../policy/model-settings-default.json"), "utf8"));
    expect(preset.language).toBe("ru");
    await open(`${M}/orchestration/defaults`);
    expect($('[role="group"][aria-label="Language"] button[aria-current="true"]')?.textContent).toBe("Automatic");
  });

  it("offers the changed default preset as exact differences the owner takes one by one", async () => {
    const revisions = { routing: "sha256:a", user_defaults: "sha256:b" };
    const entries = [
      { id: "defaults:/defaults/language", file: "defaults.json", path: "defaults › language", kind: "changed" as const, yours: "\"ru\"", shipped: "null", truncated: false },
      { id: "routing:/enabled/opencode", file: "routing.json", path: "enabled › opencode", kind: "added" as const, yours: null, shipped: "[]", truncated: false },
    ];
    const s = await open(`${M}/orchestration/defaults`, world(c => { c.presetReview = { state: "review", entries, total: 2, revisions, shippedRevision: "sha256:preset" }; }));
    expect($("#preset-review-banner")?.textContent).toContain("2 settings differ from yours");
    expect(document.body.textContent).not.toContain("Yours:");
    button("Review changes")!.click();
    await settled();
    expect(document.body.textContent).toContain("Yours: \"ru\"");
    expect(document.body.textContent).toContain("Yours: not set");
    expect(document.body.textContent).toContain("Default preset: null");
    // Nothing is taken until the owner picks it.
    expect(button("Take selected")?.getAttribute("aria-disabled")).toBe("true");
    expect(s.commands).toHaveLength(0);
    $<HTMLInputElement>('input[aria-label="Take defaults › language from defaults.json"]')!.click();
    await settled();
    button("Take selected")!.click();
    await settled();
    expect(s.commands.at(-1)!.payload).toMatchObject({ type: "apply_preset_differences", ids: ["defaults:/defaults/language"], revisions, shippedRevision: "sha256:preset" });
    button("Dismiss the rest")!.click();
    await settled();
    expect(s.commands.at(-1)!.payload).toMatchObject({ type: "dismiss_preset_review", revisions, shippedRevision: "sha256:preset" });
  });

  it("clears preset consent after either side of the comparison refreshes", async () => {
    const state = (shippedRevision: string, user_defaults: string, yours: string) => world(c => {
      c.presetReview = { state: "comparison", total: 1, shippedRevision, revisions: { routing: "sha256:routing", user_defaults }, entries: [
        { id: "defaults:/defaults/language", file: "defaults.json", path: "language", kind: "changed", yours, shipped: "null", truncated: false },
      ] };
    });
    const s = await open(`${M}/orchestration/defaults`, state("sha256:preset1", "sha256:owner1", '"ru"'));
    expect($("#preset-review-banner")).toBeNull();
    const pick = async () => {
      button("Review changes")!.click();
      await settled();
      const checkbox = $<HTMLInputElement>('input[aria-label="Take language from defaults.json"]')!;
      expect(checkbox.checked).toBe(false);
      checkbox.click();
      await settled();
      return button("Take selected")!;
    };
    let staleTake = await pick();
    const staleDismiss = button("Dismiss the rest")!;
    s.emit(projection("2", state("sha256:preset1", "sha256:owner2", '"en"')));
    await settled();
    staleTake.click();
    staleDismiss.click();
    expect(button("Take selected")).toBeUndefined();
    expect(s.commands).toHaveLength(0);
    staleTake = await pick();
    s.emit(projection("3", state("sha256:preset2", "sha256:owner2", '"en"')));
    await settled();
    staleTake.click();
    expect(button("Take selected")).toBeUndefined();
    expect(s.commands).toHaveLength(0);
    const validTake = await pick();
    validTake.click();
    await settled();
    expect(s.commands.at(-1)!.payload).toMatchObject({ type: "apply_preset_differences", machineId: LOCAL_MACHINE_ID, shippedRevision: "sha256:preset2", revisions: { user_defaults: "sha256:owner2" } });
  });

  it("warns and never offers selection for an incomplete preset diff", async () => {
    const s = await open(`${M}/orchestration/defaults`, world(c => { c.presetReview = {
      state: "review", total: 1, entries: [
        { id: "defaults:/defaults/language", file: "defaults.json", path: "defaults › language",
          kind: "changed", yours: "\"a…", shipped: "null", truncated: true },
      ],
    }; }));
    expect(document.body.textContent).toContain("The machine did not return the complete preset differences.");
    expect(button("Review changes")).toBeUndefined();
    expect(button("Take selected")).toBeUndefined();
    expect(s.commands).toHaveLength(0);
  });

  it("shows no preset prompt when the settings match the shipped preset", async () => {
    await open(`${M}/orchestration/defaults`, world(c => { c.presetReview = { state: "none", entries: [], total: 0 }; }));
    expect($("#preset-review-banner")).toBeNull();
    expect(button("Review changes")).toBeUndefined();
  });

  it("shows reported account limits with their scope before opening manual mappings", async () => {
    await open(`${M}/orchestration/routing?tab=quota`, world(c => {
      c.quotaObserved["claude-agent-acp"] = [{ window: "seven_day", percent: 61 }, { window: "seven_day_fable", percent: 98 }];
      c.quotaObserved["codex-acp"] = [{ window: "primary", percent: 18, windowMinutes: 300 }];
      c.surfaces.routing.engines["claude-agent-acp"].quota = [
        { window: "seven_day_fable", models: ["fable"] }, { window: "seven_day_sonnet", models: ["sonnet"] },
      ];
    }));
    const panel = $("#set-quota")!;
    expect(panel.textContent).toContain("61%");
    expect(panel.textContent).toContain("98%");
    expect(panel.textContent).toContain("5-hour usage");
    expect(panel.textContent).toContain("All Claude models");
    expect(panel.textContent).toContain("No enabled models");
    expect(panel.querySelector("input")).toBeNull();
    button("Advanced quota mappings")!.click();
    await settled();
    expect(panel.querySelector('input[aria-label="Claude window 2"]')).toBeTruthy();
    expect(panel.querySelector('[aria-label="seven_day_fable models"]')?.textContent).toContain("Opus");
    expect(panel.querySelector('[aria-label="Remove Fable from seven_day_fable"]')).toBeNull();
  });

  it("Connections: sits in the orchestration frame and points to Models", async () => {
    await open(`${M}/connections`);
    expect(title()).toBe("Connections");
    expect($(".set-prof")).toBeTruthy();
    expect(all("a").find(a => a.textContent === "Models")?.getAttribute("href")).toBe(`${M}/orchestration/models`);
  });
});

describe("orchestration settings, for assistive technology", () => {
  const headers = (table: Element) => [...table.querySelectorAll('[role="columnheader"]')].map(h => h.textContent?.trim());
  const lines = (table: Element) => [...table.children].map(c => c.getAttribute("role"));

  it("Project ceiling: the limits read as a table, each field in its row and column", async () => {
    await open(`${M}/orchestration/ceiling`);
    all("#m-scope-project .mi").find(b => b.textContent?.includes("Cedar"))!.click();
    await settled(); await frames();
    const table = $('.set-in [role="table"]')!;
    expect(table).toBeTruthy();
    expect(headers(table)).toEqual(["Limit", "Machine", "Project", "Effective"]);
    expect(new Set(lines(table))).toEqual(new Set(["row"]));
    const field = $<HTMLInputElement>('input[aria-label="Project Attempts per task"]')!;
    const row = field.closest('[role="row"]')!;
    expect(field.closest('[role="cell"]')?.getAttribute("data-label")).toBe("Project");
    expect(row.querySelector('[role="cell"]')?.textContent).toBe("Attempts per task");
  });

  it("Engines and models: the senior consultation kind is its own chip and says it uses the Design list until set", async () => {
    await open(`${M}/orchestration/engines`);
    button("Details of Opus")!.click();
    await settled(); await frames();
    const chip = $<HTMLInputElement>('input[aria-label="Opus preferred for Senior consultation"]')!;
    expect(chip).toBeTruthy();
    expect(chip.closest("label")!.textContent).toContain("Senior Consultant");
    expect(chip.closest("label")!.textContent).toContain("uses Design list until set");
  });

  it("Engines and models: the model table stays a table with a model's details open", async () => {
    await open(`${M}/orchestration/engines`);
    button("Details of Opus")!.click();
    await settled(); await frames();
    const table = $('.set-in [role="table"]')!;
    expect(table).toBeTruthy();
    expect(headers(table)).toEqual(["Model", "Automatic", "Tiers", "Preferred work", ""]);
    expect(new Set(lines(table))).toEqual(new Set(["row"]));
    const detail = $(".ws-mdetail")!;
    expect(detail.getAttribute("role")).toBe("cell");
    expect(detail.parentElement?.parentElement).toBe(table);
    expect($<HTMLInputElement>('input[aria-label="Pick Opus automatically"]')!.closest('[role="cell"]')?.getAttribute("data-label")).toBe("Automatic");
  });

  it("Engines and models: edits a tier's effort range and saves it as tier efforts", async () => {
    const s = await open(`${M}/orchestration/engines`, world(c => {
      c.surfaces.routing.engines["claude-agent-acp"].auto = ["opus"];
      c.surfaces.routing.engines["claude-agent-acp"].tiers = { opus: ["deep"] };
    }));
    button("Details of Opus")!.click();
    await settled();
    const item = (pop: string, text: string) => all<HTMLButtonElement>(`[id^="${pop}"] [role="menuitem"]`).find(b => b.textContent?.startsWith(text))!;
    expect(all(`[id^="m-range-min-deep-"] [role="menuitem"]`).map(b => b.textContent)).toEqual(["No range", "Medium", "High"]);
    item("m-range-min-deep-", "Medium").click();
    await settled();
    item("m-range-max-deep-", "High").click();
    await settled();
    button("Save routing rules on This machine")!.click();
    await settled();
    expect((last(s).value as RoutingRules).engines["claude-agent-acp"].policy.opus.tierEfforts).toEqual({ deep: { min: "medium", max: "high" } });
  });

  it("Engines and models: a stored model that is not Automatic but has preferred work shows cleared, with no problem and no Clean up", async () => {
    const s = await open(`${M}/orchestration/engines`, world(c => {
      const e = c.surfaces.routing.engines["claude-agent-acp"];
      e.auto = [];
      e.policy = { opus: { effortFloor: null, maxEffort: "high", effortLadder: null, alsoStandardFor: null, preferredFor: ["review"], preferredWhen: null, requestNames: null, tierEfforts: null } };
    }));
    expect($("[data-cleanup]")).toBeNull();
    expect(all("[data-problem]")).toHaveLength(0);
    expect(button("Fix in details")).toBeFalsy();
    expect(button("Save routing rules on This machine")?.getAttribute("aria-disabled")).not.toBe("true");
    expect(s).toBeTruthy();
  });

  it("Defaults: the coordinator is offered only models with a tier, at the efforts their tiers allow", async () => {
    await open(`${M}/orchestration/defaults`, world(c => {
      c.catalogue["claude-agent-acp"].models.push({ id: "haiku", label: "Haiku", efforts: ["low", "medium", "high"], observed: true }, { id: "sonnet", label: "Sonnet", efforts: ["low", "medium", "high", "xhigh"], observed: true });
      const r = c.surfaces.routing.engines["claude-agent-acp"];
      r.enabled = ["opus", "haiku", "sonnet"];
      r.tiers = { opus: ["flagship"], sonnet: ["deep"] };
      r.policy = { sonnet: { effortFloor: null, maxEffort: null, effortLadder: null, alsoStandardFor: null, preferredFor: null, preferredWhen: null, requestNames: null, tierEfforts: { deep: { min: "xhigh", max: "xhigh" } } } };
      c.surfaces.user_defaults.coordinator = { engine: "claude-agent-acp", model: "haiku", effort: "medium", parameters: {} };
    }));
    const options = () => all('#m-def-model [role="menuitem"]').map(b => [b.querySelector(".grow")?.firstChild?.textContent, b.getAttribute("aria-disabled")]);
    // The saved coordinator outside the profile stays shown, but cannot be picked again.
    expect(options()).toEqual([["Haiku", "true"], ["Opus", null], ["Sonnet", null]]);
    expect($('[aria-labelledby="set-coord-h"] .st')?.textContent).toContain("This model has no tier in Models, so it cannot coordinate.");
    all<HTMLButtonElement>('#m-def-model [role="menuitem"]').find(b => b.textContent?.startsWith("Sonnet"))!.click();
    await settled();
    expect(all('[aria-labelledby="set-coord-h"] [aria-label="Effort"] button').map(b => b.textContent)).toEqual(["Extra high"]);
    expect(options().map(o => o[0])).toEqual(["Opus", "Sonnet"]);
  });

  it("Coordinator models: adds a model, ticks its categories, sets each range and saves it as coordinator models", async () => {
    const s = await open(`${M}/orchestration/coordinator`, world(c => {
      c.catalogue["claude-agent-acp"].models.push({ id: "sonnet", label: "Sonnet", efforts: ["low", "medium", "high", "xhigh"], observed: true });
      c.surfaces.routing.engines["claude-agent-acp"].enabled = ["opus", "sonnet"];
      c.surfaces.routing.coordinatorModels = [{ engine: "claude-agent-acp", model: "opus", tiers: { flagship: { min: "medium", max: "high" } } }];
    }));
    expect(title()).toBe("Coordinator models");
    expect($("#set-cm-h")?.textContent).toBe("Models the coordinator may use");
    const item = (pop: string, text: string) => all<HTMLButtonElement>(`[id^="${pop}"] [role="menuitem"]`).find(b => b.textContent?.startsWith(text))!;
    // Only switched-on models that are not listed yet can be added.
    expect(all('#m-cm-add [role="menuitem"]').map(b => b.querySelector(".grow")?.firstChild?.textContent)).toEqual(["Sonnet"]);
    item("m-cm-add", "Sonnet").click();
    await settled();
    const tick = (label: string) => all<HTMLInputElement>("input.chk").find(i => i.getAttribute("aria-label") === label)!;
    expect(document.body.textContent).toContain("Low complexity: Light, then Standard, then Deep.");
    expect(tick("Sonnet coordinates Standard").checked).toBe(true);
    tick("Sonnet coordinates Deep").click();
    await settled();
    expect(all(`[id^="m-cm-min-deep-claude-agent-acp-sonnet"] [role="menuitem"]`).map(b => b.textContent)).toEqual(["Low", "Medium", "High", "Extra high"]);
    expect(button("Lowest effort on Deep for Sonnet as coordinator: Low")?.textContent).toContain("Low");
    item("m-cm-min-deep-claude-agent-acp-sonnet", "Extra high").click();
    await settled();
    item("m-cm-min-standard-claude-agent-acp-sonnet", "High").click();
    await settled();
    item("m-cm-max-standard-claude-agent-acp-sonnet", "Extra high").click();
    await settled();
    tick("Opus coordinates Frontier").click();
    await settled();
    // Opus has no category left: the save waits for one.
    expect(all(".ws-err").map(e => e.textContent)).toContain("Choose at least one category.");
    tick("Opus coordinates Frontier").click();
    await settled();
    button("Save routing rules on This machine")!.click();
    await settled();
    expect(last(s)).toMatchObject({ type: "save_surface", surface: "routing" });
    expect((last(s).value as RoutingRules).coordinatorModels).toEqual([
      { engine: "claude-agent-acp", model: "opus", tiers: { flagship: { min: "medium", max: "high" } } },
      { engine: "claude-agent-acp", model: "sonnet", tiers: { deep: { min: "xhigh", max: "xhigh" }, standard: { min: "high", max: "xhigh" } } },
    ]);
  });

  it("Coordinator models: a profile without the list says so and starts it from the worker tiers", async () => {
    const s = await open(`${M}/orchestration/coordinator`, world(c => { c.surfaces.routing.engines["claude-agent-acp"].tiers = { opus: ["flagship"] }; }));
    expect($("#set-cm-legacy-h")?.textContent).toBe("No coordinator list yet");
    expect(document.body.textContent).toContain("the coordinator may use any model with a tier under Engines and models");
    button("Start the list")!.click();
    await settled();
    button("Remove Opus from coordinator models")!.click();
    await settled();
    expect(all(".ws-err").map(e => e.textContent)).toContain("Keep at least one model, so a task can start.");
    expect(s.commands.filter(c => c.payload.type === "save_surface")).toEqual([]);
  });

  it("Defaults: the coordinator is offered only listed coordinator models, at their ranges", async () => {
    await open(`${M}/orchestration/defaults`, world(c => {
      c.catalogue["claude-agent-acp"].models.push({ id: "sonnet", label: "Sonnet", efforts: ["low", "medium", "high", "xhigh"], observed: true });
      const r = c.surfaces.routing.engines["claude-agent-acp"];
      r.enabled = ["opus", "sonnet"];
      // Worker tiers name Opus; the coordinator list names only Sonnet.
      r.tiers = { opus: ["flagship"] };
      c.surfaces.routing.coordinatorModels = [{ engine: "claude-agent-acp", model: "sonnet", tiers: { standard: { min: "high", max: "xhigh" } } }];
    }));
    const options = () => all('#m-def-model [role="menuitem"]').map(b => [b.querySelector(".grow")?.firstChild?.textContent, b.getAttribute("aria-disabled")]);
    expect(options()).toEqual([["Opus", "true"], ["Sonnet", null]]);
    expect($('[aria-labelledby="set-coord-h"] .st')?.textContent).toContain("This model is not in Coordinator models, so it cannot coordinate.");
    expect(document.body.textContent).toContain("Sonnet (Standard)");
    all<HTMLButtonElement>('#m-def-model [role="menuitem"]').find(b => b.textContent?.startsWith("Sonnet"))!.click();
    await settled();
    expect(all('[aria-labelledby="set-coord-h"] [aria-label="Effort"] button').map(b => b.textContent)).toEqual(["High", "Extra high"]);
  });

  it("puts each group heading right under the page title, at level 2", async () => {
    await open(`${M}/orchestration/defaults`);
    expect(all(".set-in h1").map(h => h.textContent)).toEqual(["Defaults"]);
    const groups = all(".set-in .set-h .l-sect-t");
    expect(groups.length).toBeGreaterThan(3);
    expect(new Set(groups.map(h => h.tagName))).toEqual(new Set(["H2"]));
    expect(all(".set-in h3")).toEqual([]);
  });
});

it("copies a routing location and an environment variable name without including its value", async () => {
  const written: string[] = [];
  const state = world(c => { c.files.env.opencodeBinary = "/fixture/tool"; });
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText: async (s: string) => { written.push(s); } } });
  try {
    await open(`${M}/orchestration/files`, state);
    button("Copy file location: User routing file")!.click();
    button("Copy variable name: OpenCode executable")!.click();
    await settled();
    expect(written).toEqual(["~/.config/cortex/routing.json", "CORTEX_OPENCODE_BINARY"]);
  } finally { Reflect.deleteProperty(navigator, "clipboard"); }
});

it("shows every saved profile's name control, the active one included, with a short Active mark that fits its cell", async () => {
  const names = ["claude-codex", "claude-codex-opencode", "default", "default-custom", "experiment", "test"];
  const state = world(c => {
    c.profiles = names.map((name, i) => ({ id: name, name, description: `Fixture ${name}`, updatedAt: Date.UTC(2026, 11, 1, i), sections: {} }));
    c.active = "default";
  });
  await open(`${M}/orchestration/profiles`, state);
  const rows = all(".ofrow:not(.th)");
  expect(rows.map(r => r.querySelector("button.ws-edit")?.getAttribute("aria-label"))).toEqual(names.map(n => `Profile name: ${n}`));
  const activeRow = rows[2];
  expect(activeRow.querySelector(".sub")?.textContent).toBe("Active");
  expect(rows.filter(r => [...r.querySelectorAll("button")].some(b => b.textContent === "Activate…")).length).toBe(5);
});
