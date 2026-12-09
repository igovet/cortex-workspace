// @vitest-environment jsdom
import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID, mapCoordinatorResolution, type CoordinatorResolution, type MachineFacts, type TaskSettings, type WorkspaceState } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { autoRouteRows, resolvedLine, selectionReason, withAuto, withAutoPatch } from "../src/auto-route";
import { MODELS_POLL_MS } from "../src/store";
import { projection, scriptedPort, withTask } from "./support";

/**
 * Cortex Adaptive Auto in the Workspace: the task's coordinator control offers Auto with its strategy, adaptive escalation,
 * classifier and model pool, and a task shows what the runtime resolved for it and why.
 */
const ROUTE = "xr_0e7f4901d6f4fb14504a6392";
const CODEX = "codex-acp";
const MANUAL: TaskSettings = { model: ROUTE, effort: "high", mode: "guarded", language: "auto" };
const AUTO: TaskSettings = { ...MANUAL, coordinator: { mode: "auto", strategy: "balanced", adaptiveEscalation: true } };
let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.useRealTimers(); });

const recorded = {
  mode: "auto", strategy: "balanced", adaptiveEscalation: true,
  resolution: {
    source: "auto", strategy: "balanced",
    classification: { intent: "debugging", confidence: 0.92, reason_codes: ["performance_investigation", "cross_module"], origin: "llm" },
    difficulty: { tier: "deep", target_effort: "high", capped: false },
    selection: { engine: CODEX, model: "gpt-6-sol", effort: "xhigh", class: "deep", guard: "economy", decided_by: "cost", cost_basis: "observed", sufficient: true, used_percent: 20, candidates: 2 },
  },
  escalations: [{ kind: "effort", trigger: "request", requestedBy: "coordinator", reason: "Wider than described.", from: { model: "gpt-6-sol", effort: "high" }, to: { model: "gpt-6-sol", effort: "xhigh" } }],
};

function world(settings: TaskSettings, resolution?: unknown): WorkspaceState {
  const state = withTask(emptyWorkspace(), "Work");
  state.machines[0].connection = "connected";
  const c = state.machines[0].config;
  c.surfaces.user_defaults.coordinator = { engine: CODEX, model: "gpt-6-luna", effort: "high", parameters: {} };
  c.setup[CODEX].status = "connected";
  c.surfaces.routing.engines[CODEX].enabled = ["gpt-6-luna", "gpt-6-sol"];
  c.surfaces.routing.coordinatorModels = [{ engine: CODEX, model: "gpt-6-luna", tiers: { light: { min: "low", max: "high" } } }];
  c.surfaces.auxiliary_models = { task_classification: { engine: CODEX, model: "gpt-6-luna", effort: "low" } };
  c.catalogue[CODEX].models = [
    { id: "gpt-6-luna", routeId: ROUTE, label: "6 Luna", efforts: ["low", "high"], observed: true },
    { id: "gpt-6-sol", label: "6 Sol", efforts: ["high", "xhigh"], observed: true },
  ];
  state.tasks[0].settings = settings;
  const mapped = mapCoordinatorResolution(resolution);
  if (mapped) state.tasks[0].coordinatorResolution = mapped;
  return state;
}

async function open(state: WorkspaceState) {
  const s = scriptedPort();
  // As on a first launch: the first machine read comes while the engine still connects, the next one offers the models.
  const connecting = structuredClone(state.machines[0].config);
  connecting.setup[CODEX].automaticPhase = "connecting";
  const first: MachineFacts[] = [{ machineId: LOCAL_MACHINE_ID, engineUsage: [], patch: { config: connecting }, catalogue: { running: false, failed: [] }, options: { models: [], efforts: [], modes: [], languages: [] } }];
  let reads = 0;
  const facts: MachineFacts[] = [{ machineId: LOCAL_MACHINE_ID, engineUsage: [], patch: { config: structuredClone(state.machines[0].config) }, catalogue: { running: false, failed: [] }, options: {
    models: [{ id: ROUTE, label: "6 Luna", engine: "Codex", efforts: ["low", "high"] }], efforts: [{ id: "low", label: "Low" }, { id: "high", label: "High" }],
    modes: [{ id: "guarded", label: "Guarded" }], languages: [{ id: "auto", label: "Auto" }] } }];
  s.port.query = (async (op: string) => op === "capabilities.get" ? { everything: true, operations: [] }
    : op === "project.snapshot" ? [projection("1", state)]
    : op === "machine.facts" ? (++reads === 1 ? first : facts) : []) as typeof s.port.query;
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  vi.useFakeTimers();
  dispose = render(() => <Workspace port={s.port} />, root);
  for (let i = 0; i < 6; i++) await vi.advanceTimersByTimeAsync(0);
  await vi.advanceTimersByTimeAsync(MODELS_POLL_MS * 2);
  for (let i = 0; i < 4; i++) await vi.advanceTimersByTimeAsync(0);
  // The control opens once the machine's options arrive.
  await vi.waitFor(() => expect(root.querySelector('[aria-label="Task settings"][popover] [role="menuitem"]')).not.toBeNull());
  return { root, s };
}
const menu = (root: HTMLElement) => root.querySelector<HTMLElement>('[aria-label="Task settings"][popover]')!;
const item = (root: HTMLElement, label: string) => [...menu(root).querySelectorAll<HTMLButtonElement>('[role="menuitem"]')].find(b => b.querySelector(".grow")?.firstChild?.textContent === label);
const sentSettings = (s: ReturnType<typeof scriptedPort>) => (s.commands.at(-1)!.payload as { type: string; settings: TaskSettings });

describe("the task's coordinator control", () => {
  it("offers Auto next to the manual models and switches a manual task to Auto, keeping its picked model", async () => {
    const { root, s } = await open(world(MANUAL));
    expect(root.querySelector("[data-route-model]")?.textContent).toBe("6 Luna");
    expect(item(root, "Auto")?.querySelector("svg")).toBeNull();
    expect(item(root, "Routing strategy")).toBeUndefined();
    item(root, "Auto")!.click();
    await vi.waitFor(() => expect(s.commands.length).toBe(1));
    expect(sentSettings(s)).toMatchObject({ type: "set_task_settings", settings: { ...MANUAL, coordinator: { mode: "auto", strategy: "balanced", adaptiveEscalation: true } } });
  });

  it("shows an Auto task's strategy, escalation, classifier and pool; no effort list; a manual model turns Auto off", async () => {
    const auto: TaskSettings = { ...MANUAL, coordinator: { mode: "auto", strategy: "balanced", adaptiveEscalation: true } };
    const { root, s } = await open(world(auto));
    expect(root.querySelector("[data-route-model]")?.textContent).toBe("Auto");
    expect(root.querySelector("[data-route-effort]")?.textContent).toBe("Balanced");
    const labels = [...menu(root).querySelectorAll(".mi-h")].map(h => h.textContent);
    expect(labels).toContain("Routing strategy");
    expect(labels).not.toContain("Effort");
    expect(item(root, "Classifier")?.querySelector(".sub")?.textContent).toBe("6 Luna, Low");
    expect(item(root, "Model pool")?.querySelector(".sub")?.textContent).toBe("Coordinator models (1)");
    item(root, "Quality")!.click();
    await vi.waitFor(() => expect(s.commands.length).toBe(1));
    expect(sentSettings(s).settings.coordinator).toEqual({ mode: "auto", strategy: "quality", adaptiveEscalation: true });
    s.receipt();
    item(root, "Adaptive escalation")!.click();
    await vi.waitFor(() => expect(s.commands.length).toBe(2));
    expect(sentSettings(s).settings.coordinator?.adaptiveEscalation).toBe(false);
    s.receipt();
    item(root, "6 Luna")!.click();
    await vi.waitFor(() => expect(s.commands.length).toBe(3));
    expect(sentSettings(s).settings.coordinator?.mode).toBe("manual");
  });
});

describe("the Auto menu groups and the Auto default", () => {
  it("titles every group, with a divider before each one after the first", async () => {
    const { root } = await open(world(AUTO));
    const heads = [...menu(root).querySelectorAll(".mi-h-sec")].map(h => h.textContent);
    expect(heads).toEqual(["Coordinator", "Routing strategy", "Auto options", "Manual: coordinator model", "Access mode", "Message language"]);
    // Auto's own options sit under their own title, apart from the strategies.
    const order = [...menu(root).children].map(c => c.classList.contains("mi-sep") ? "|" : c.classList.contains("mi-h") ? c.textContent : "");
    expect(order.indexOf("Auto options")).toBeGreaterThan(order.indexOf("Routing strategy"));
    expect(order[order.indexOf("Auto options") - 1]).toBe("|");
    expect(order[order.indexOf("Manual: coordinator model") - 1]).toBe("|");
  });
  it("keeps Auto as the default for new tasks from the menu, and follows a strategy change while it is the default", async () => {
    const state = world(AUTO);
    const { root, s } = await open(state);
    item(root, "Use Auto for new tasks")!.click();
    await vi.waitFor(() => expect(s.commands.length).toBe(1));
    expect(s.commands[0].payload).toMatchObject({ type: "save_surface", surface: "user_defaults", value: { autoCoordinator: { mode: "auto", strategy: "balanced", adaptiveEscalation: true } } });
  });
});

describe("what the chat says Auto picked", () => {
  it("names the picked model and effort, and an escalation", () => {
    const model = (_e: string | null, id: string) => id === "gpt-6-sol" ? "6 Sol" : id;
    expect(resolvedLine(mapCoordinatorResolution(recorded)!, model)).toBe("Auto (Balanced) is using 6 Sol, Extra high");
    const escalated = mapCoordinatorResolution({ ...recorded, resolution: { ...recorded.resolution, source: "escalation" } })!;
    expect(resolvedLine(escalated, model)).toBe("Auto (Balanced) is using 6 Sol, Extra high after an escalation");
    const pending: CoordinatorResolution = { mode: "auto", strategy: "fast", adaptiveEscalation: false, resolution: null, escalations: [] };
    expect(resolvedLine(pending, model)).toBeNull();
  });
  it("shows the resolved route in the picker without a duplicate line", async () => {
    const { root } = await open(world(AUTO, recorded));
    const picker = root.querySelector<HTMLButtonElement>('.c-route-combined button.sel')!;
    expect(picker.textContent).toContain("Auto - Balanced - 6 Sol - Extra high");
    expect(picker.getAttribute("aria-label")).toContain("Auto - Balanced - 6 Sol - Extra high");
    // The full route is the accessible name; the owner reads no native hover popup.
    expect(picker.hasAttribute("title")).toBe(false);
    expect(root.querySelector("[data-auto-resolved]")).toBeNull();
  });
  it("repeats the complete route once, wrapped, at the top of the selector's own open surface", async () => {
    const { root } = await open(world(AUTO, recorded));
    const summaries = menu(root).querySelectorAll<HTMLElement>("[data-route-summary]");
    expect(summaries).toHaveLength(1);
    expect(summaries[0].querySelector("[data-route-full]")?.textContent).toBe("Auto - Balanced - 6 Sol - Extra high");
    expect(summaries[0].style.whiteSpace).toBe("normal");
    expect(summaries[0].style.overflowWrap).toBe("anywhere");
    // It leads the surface, is not an option and is not reached by arrow keys; the button keeps the same full name.
    expect(menu(root).firstElementChild).toBe(summaries[0]);
    expect(summaries[0].closest('[role="menuitem"]')).toBeNull();
    expect(summaries[0].querySelector("button, [tabindex]")).toBeNull();
    const picker = root.querySelector<HTMLButtonElement>(".c-route-combined button.sel")!;
    expect(picker.getAttribute("popovertarget")).toBe(menu(root).id);
    expect(picker.getAttribute("aria-label")).toBe("Model and effort: Auto - Balanced - 6 Sol - Extra high");
    // No separate line above the dock repeats it.
    expect(root.textContent!.split("6 Sol - Extra high").length - 1).toBe(2);
  });
  it("shows no route summary and no guessed model before a resolution arrives", async () => {
    const { root } = await open(world(AUTO));
    expect(menu(root).querySelector("[data-route-summary]")).toBeNull();
    const picker = root.querySelector<HTMLButtonElement>(".c-route-combined button.sel")!;
    expect(picker.textContent).toBe("Auto - Balanced");
    expect(picker.getAttribute("aria-label")).toBe("Model and effort: Auto - Balanced");
  });
  it("shows the inherited Auto strategy when a sprint member has no pinned model", async () => {
    const state = world({ ...AUTO, model: "", effort: "",
      coordinator: { mode: "auto", strategy: "quality", adaptiveEscalation: false } });
    state.tasks[0].sprintId = "sp";
    state.sprints = [{ id: "sp", projectId: "p", description: "Sprint", runMode: "manual", targetBranch: null,
      planning: "created", conversation: [], plan: null, materializedVersion: 1, taskIds: ["t"], queueState: "idle", pauseReason: null }];
    const { root } = await open(state);
    expect(root.querySelector(".c-route-combined button.sel")?.textContent).toBe("Auto - Quality");
  });
  it("shows no route summary for a manual task", async () => {
    const { root } = await open(world(MANUAL, recorded));
    expect(menu(root).querySelector("[data-route-summary]")).toBeNull();
  });
  it("keeps a long route complete in the open surface", async () => {
    const state = world(AUTO, recorded);
    const long = "Extremely long model label that never fits a phone-width selector ".repeat(3).trim();
    state.machines[0].config.catalogue[CODEX].models = state.machines[0].config.catalogue[CODEX].models.map(m => m.id === "gpt-6-sol" ? { ...m, label: long } : m);
    const { root } = await open(state);
    expect(menu(root).querySelector("[data-route-full]")?.textContent).toBe(`Auto - Balanced - ${long} - Extra high`);
  });
  // Escape and focus return use the browser's native popover, which jsdom lacks; the private browser loop checks them.
  it("keeps the same selector and draft field when a resolution arrives, adding no line outside the selector", async () => {
    const { root, s } = await open(world(AUTO));
    const picker = root.querySelector<HTMLButtonElement>(".c-route-combined button.sel")!;
    const field = root.querySelector<HTMLTextAreaElement>(".task-panel > .dock textarea");
    s.emit(projection("2", world(AUTO, recorded)));
    await vi.waitFor(() => expect(root.querySelector(".c-route-combined button.sel")?.textContent).toBe("Auto - Balanced - 6 Sol - Extra high"));
    expect(root.querySelector(".c-route-combined button.sel")).toBe(picker);
    expect(root.querySelector(".task-panel > .dock textarea")).toBe(field);
    expect(picker.getAttribute("aria-label")).toBe("Model and effort: Auto - Balanced - 6 Sol - Extra high");
    expect(root.querySelector("[data-auto-resolved]")).toBeNull();
    expect(root.querySelector(".task-panel > .dock")!.textContent).not.toContain(" is using ");
  });
  it("updates the picker when a new resolution arrives", async () => {
    const { root, s } = await open(world(AUTO, recorded));
    const next = { ...recorded, resolution: { ...recorded.resolution, selection: { ...recorded.resolution.selection, model: "gpt-6-luna", effort: "high" } } };
    s.emit(projection("2", world(AUTO, next)));
    await vi.waitFor(() => expect(root.querySelector(".c-route-combined button.sel")?.textContent).toBe("Auto - Balanced - 6 Luna - High"));
  });
  it("omits a missing model label without exposing its ID", async () => {
    const state = world(AUTO, recorded);
    state.machines[0].config.catalogue[CODEX].models = state.machines[0].config.catalogue[CODEX].models.filter(m => m.id !== "gpt-6-sol");
    const { root } = await open(state);
    const text = root.querySelector(".c-route-combined button.sel")!.textContent!;
    expect(text).toContain("Auto - Balanced - Extra high");
    expect(text).not.toContain("gpt-6-sol");
  });
  it("omits a missing effort", async () => {
    const missing = { ...recorded, resolution: { ...recorded.resolution, selection: { ...recorded.resolution.selection, effort: null } } };
    const { root } = await open(world(AUTO, missing));
    expect(root.querySelector(".c-route-combined button.sel")!.textContent).toBe("Auto - Balanced - 6 Sol");
  });
  it("does not reuse a resolution for a different strategy", async () => {
    const { root } = await open(world({ ...AUTO, coordinator: { ...AUTO.coordinator!, strategy: "fast" } }, recorded));
    expect(root.querySelector(".c-route-combined button.sel")?.textContent).toContain("Auto - Fast");
    expect(root.querySelector(".c-route-combined button.sel")?.textContent).not.toContain("6 Sol");
  });
});

describe("what Auto resolved for a task", () => {
  it("lists the resolved model, effort, tier, task type, reason, confidence and escalations in Run details", async () => {
    const auto: TaskSettings = { ...MANUAL, coordinator: { mode: "auto", strategy: "balanced", adaptiveEscalation: true } };
    const { root } = await open(world(auto, recorded));
    root.querySelector<HTMLButtonElement>('.titlebar button[aria-label="Work panel"]')!.click();
    // Run details is an intentionally collapsed fold in the current inspector.
    const details = [...root.querySelectorAll<HTMLDetailsElement>(".work-fold")].find(el => el.querySelector("summary")?.textContent?.includes("Run details"))!;
    expect(details.querySelector("[data-auto-route]")).toBeNull();
    details.querySelector("summary")!.click();
    await vi.waitFor(() => expect(details.querySelector("[data-auto-route]")).not.toBeNull());
    const text = root.querySelector(".work-dock-overview [data-auto-route]")?.textContent ?? root.querySelector("[data-auto-route]")!.textContent!;
    for (const part of ["Auto routing", "Resolved model6 Sol", "EffortExtra high", "ComplexityDeep, target effort High", "Task type", "Selection reason", "Classification confidence92%", "Escalation"])
      expect(text.replace(/\s+/g, "")).toContain(part.replace(/\s+/g, ""));
    const route = [...root.querySelectorAll(".ins-sec")].find(e => e.querySelector(".ins-h")?.textContent === "Route and access");
    expect(route?.textContent).toContain("Auto · Balanced");
    details.querySelector("summary")!.click();
    await vi.waitFor(() => expect(details.querySelector("[data-auto-route]")).toBeNull());
  });
});

describe("Auto rows and choices", () => {
  const model = (_engine: string | null, id: string) => id === "gpt-6-sol" ? "6 Sol" : id;
  it("explains a cost-aware choice and an escalation in plain words", () => {
    const r = mapCoordinatorResolution(recorded)!;
    expect(selectionReason(r)).toBe("Performance investigation, changes across modules; a cheaper model suffices; cheapest sufficient by observed usage; 20% of its limit used");
    const rows = Object.fromEntries(autoRouteRows(r, model));
    expect(rows).toMatchObject({ Mode: "Auto · Balanced, adaptive escalation", "Resolved model": "6 Sol", "Classification confidence": "92%" });
    expect(rows.Escalation).toBe("Effort: 6 Sol, High → 6 Sol, Extra high · requested by the coordinator · Wider than described.");
  });
  it("never shows a credit-covered 100% plan as spare room or as a neutral percentage", () => {
    const covered = mapCoordinatorResolution({ ...recorded, resolution: { ...recorded.resolution,
      selection: { ...recorded.resolution.selection, used_percent: 100, credit_covered: true } } })!;
    expect(covered.resolution!.selection).toMatchObject({ usedPercent: 100, creditCovered: true });
    const reason = selectionReason(covered)!;
    expect(reason).toContain("100% of its plan used, covered by provider credits");
    expect(reason).not.toContain("of its limit used");
    expect(reason).not.toContain("50%");
    // Without the credit marker the provider's percentage reads as before.
    expect(selectionReason(mapCoordinatorResolution(recorded)!)).toContain("20% of its limit used");
  });
  it("keeps the display flag apart from ranking: a covered 100% explains itself, an uncovered one does not", () => {
    const resolve = (source: string, selection: object) => mapCoordinatorResolution({ ...recorded, resolution: { ...recorded.resolution, source, selection: { ...recorded.resolution.selection, ...selection } } })!;
    // The runtime reports the raw maximum and the flag of the scope of that maximum; another scope's
    // percentage may be what ranked the route, which the display does not show.
    for (const source of ["auto", "escalation"]) {
      const covered = selectionReason(resolve(source, { used_percent: 100, credit_covered: true }))!;
      expect(covered).toContain("100% of its plan used, covered by provider credits");
      expect(covered).not.toContain("of its limit used");
      const uncovered = selectionReason(resolve(source, { used_percent: 100, credit_covered: false }))!;
      expect(uncovered).toContain("100% of its limit used");
      expect(uncovered).not.toContain("covered by provider credits");
    }
    expect(selectionReason(resolve("auto", { used_percent: null, credit_covered: true }))).toContain("covered by provider credits");
  });
  it("says when the route is not resolved yet or came from the safe fallback", () => {
    const pending: CoordinatorResolution = { mode: "auto", strategy: "fast", adaptiveEscalation: false, resolution: null, escalations: [] };
    expect(autoRouteRows(pending, model)).toEqual([["Mode", "Auto · Fast"], ["Resolved route", "Chosen when the task starts"]]);
    const fallback = mapCoordinatorResolution({ mode: "auto", strategy: "balanced", adaptiveEscalation: true,
      resolution: { source: "auto_fallback", classification: { intent: "other", confidence: 0, reason_codes: ["classifier_timeout"], origin: "fallback" } } })!;
    expect(selectionReason(fallback)).toBe("Safe route: classifier timed out");
    expect(Object.fromEntries(autoRouteRows(fallback, model))["Classification confidence"]).toBe("Not classified");
  });
  it("names why the classifier gave no answer, from its safe category", () => {
    const words: Record<string, string> = {
      classifier_no_route: "no classifier model available", classifier_launch_failed: "classifier could not be launched",
      classifier_engine_error: "classifier engine failed", classifier_engine_failed: "classifier engine failed",
      classifier_engine_unavailable: "classifier engine unavailable", classifier_engine_busy: "classifier engine busy",
      classifier_permission_requested: "classifier asked for a permission", classifier_model_refused: "classifier model declined",
      classifier_tool_call: "classifier tried to use a tool", classifier_no_answer: "classifier gave no answer",
    };
    for (const [code, text] of Object.entries(words)) {
      const resolution = mapCoordinatorResolution({ mode: "auto", strategy: "balanced", adaptiveEscalation: true,
        resolution: { source: "auto_fallback", classification: { intent: "other", confidence: 0, reason_codes: [code], origin: "fallback" } } })!;
      expect(selectionReason(resolution)).toBe(`Safe route: ${text}`);
    }
  });
  it("keeps a chosen strategy when Auto is turned off and on, and leaves a manual task without a mode untouched", () => {
    expect(withAuto(MANUAL, false)).toEqual({});
    const quality = { ...MANUAL, ...withAutoPatch(MANUAL, { strategy: "quality" }) };
    const off = { ...quality, ...withAuto(quality, false) };
    expect(off.coordinator).toEqual({ mode: "manual", strategy: "quality", adaptiveEscalation: true });
    expect({ ...off, ...withAuto(off, true) }.coordinator).toEqual({ mode: "auto", strategy: "quality", adaptiveEscalation: true });
  });
});
