import { effortLabel, type CoordinatorResolution, type CoordinatorSettings, type TaskSettings } from "@cortex/workspace-domain";

/**
 * Cortex Adaptive Auto as the owner sees it: the words for its mode and strategies, the per-task coordinator choice, and the
 * rows that explain what the runtime resolved. Everything here reads recorded facts; the runtime alone decides the route.
 */
export const STRATEGIES = [
  { id: "fast", label: "Fast", sub: "Lower latency and the lowest sufficient effort" },
  { id: "balanced", label: "Balanced", sub: "The cheapest model and effort that suffice" },
  { id: "quality", label: "Quality", sub: "Stronger eligible reasoning" },
] as const satisfies readonly { id: CoordinatorSettings["strategy"]; label: string; sub: string }[];
export const strategyLabel = (id: string | null | undefined) => STRATEGIES.find(s => s.id === id)?.label ?? "Balanced";
/** The coordinator's names for the tiers, as on Coordinator models (Frontier is the flagship tier). */
const TIER_LABELS: Record<string, string> = { light: "Light", standard: "Standard", deep: "Deep", flagship: "Frontier" };
export const tierLabel = (id: string | null) => id ? TIER_LABELS[id] ?? plain(id) : null;
const plain = (code: string) => { const words = code.replace(/_/g, " ").trim(); return words.charAt(0).toUpperCase() + words.slice(1); };
export const taskTypeLabel = (intent: string | null) => intent ? plain(intent) : null;
const REASONS: Record<string, string> = {
  trivial_edit: "trivial edit", single_file: "one file", single_subsystem: "one subsystem", cross_module: "changes across modules",
  unclear_root_cause: "unclear root cause", performance_investigation: "performance investigation", architecture_redesign: "architecture redesign",
  large_migration: "large migration", security_sensitive: "security-sensitive", high_regression_risk: "high regression risk",
  many_parallel_parts: "many parallel parts", hard_to_verify: "hard to verify", needs_research: "needs research",
  fast_path_light: "obvious small change", classifier_unavailable: "classifier unavailable", classifier_invalid: "classifier answer unusable",
  classifier_timeout: "classifier timed out", low_confidence: "low classifier confidence",
  // Why no classification arrived: a safe category, never an engine message.
  classifier_no_route: "no classifier model available", classifier_launch_failed: "classifier could not be launched",
  classifier_engine_error: "classifier engine failed", classifier_engine_failed: "classifier engine failed",
  classifier_engine_unavailable: "classifier engine unavailable", classifier_engine_busy: "classifier engine busy",
  classifier_permission_requested: "classifier asked for a permission", classifier_model_refused: "classifier model declined",
  classifier_tool_call: "classifier tried to use a tool", classifier_no_answer: "classifier gave no answer",
};
export const reasonLabel = (code: string) => REASONS[code] ?? code.replace(/_/g, " ");

/** The Auto coordinator settings of a task, or null when it uses a picked model. */
export const autoOf = (settings: TaskSettings): CoordinatorSettings | null => settings.coordinator?.mode === "auto" ? settings.coordinator : null;
/** Settings with Auto on (keeping a strategy and escalation chosen before) or off; the picked model stays as the manual route. */
export const withAuto = (settings: TaskSettings, on: boolean): Partial<TaskSettings> => {
  const before = settings.coordinator;
  if (!on && !before) return {};
  return { coordinator: { mode: on ? "auto" : "manual", strategy: before?.strategy ?? "balanced", adaptiveEscalation: before?.adaptiveEscalation ?? true } };
};
export const withAutoPatch = (settings: TaskSettings, patch: Partial<Pick<CoordinatorSettings, "strategy" | "adaptiveEscalation">>): Partial<TaskSettings> =>
  ({ coordinator: { mode: "auto", strategy: settings.coordinator?.strategy ?? "balanced", adaptiveEscalation: settings.coordinator?.adaptiveEscalation ?? true, ...patch } });
/**
 * The one line the chat shows once Auto has resolved the coordinator: the model and effort it picked now, and whether a later
 * escalation moved it. Null until the runtime has recorded a model.
 */
export function resolvedLine(r: CoordinatorResolution, model: (engine: string | null, id: string) => string): string | null {
  const s = r.resolution?.selection;
  if (!s?.model) return null;
  const picked = [model(s.engine, s.model), s.effort ? effortLabel(s.effort) : null].filter(Boolean).join(", ");
  return `Auto (${strategyLabel(r.strategy)}) is using ${picked}${r.resolution?.source === "escalation" ? " after an escalation" : ""}`;
}
/** The short words for an Auto setting, as on the route control. */
export const autoText = (c: CoordinatorSettings) => `Auto · ${strategyLabel(c.strategy)}`;

type Selection = NonNullable<NonNullable<CoordinatorResolution["resolution"]>["selection"]>;
/** Why the runtime chose this route, in plain words, from the recorded source, guard and deciding rule. */
export function selectionReason(r: CoordinatorResolution): string | null {
  const res = r.resolution;
  if (!res) return null;
  if (res.source === "auto_provisional") return "Safe route until the task is classified";
  if (res.source === "auto_fallback") return `Safe route: ${res.reasonCodes.length ? reasonLabel(res.reasonCodes[0]) : "no classification"}`;
  const parts: string[] = [];
  if (res.source === "escalation") parts.push("Escalated during the task");
  const s: Selection | null = res.selection;
  const why = res.reasonCodes.filter(c => !c.startsWith("classifier_")).slice(0, 2).map(reasonLabel);
  if (why.length) parts.push(why.join(", "));
  if (s) {
    const guard = s.guard === "needs_flagship" ? "the task needs a frontier model" : s.guard === "user_request" ? "a frontier model was requested"
      : s.guard === "quality" ? "Quality strategy" : s.guard === "economy" ? "a cheaper model suffices" : null;
    if (guard) parts.push(guard);
    if (s.sufficient === false) parts.push("strongest available model, below the assessed need");
    else if (s.decidedBy === "cost") parts.push(s.costBasis === "observed" ? "cheapest sufficient by observed usage" : "cheapest sufficient (no usage data yet)");
    else if (s.decidedBy === "only_candidate") parts.push("only eligible model");
    if (s.history && s.history !== "none") parts.push("adjusted by routing history");
    // The percentage is the provider's own reading (the raw maximum). `creditCovered` is the display flag the
    // runtime derives from the scope of that maximum, not whether the route ranked: a covered 100% explains
    // itself even when another scope's percentage was what ranked the route. It is never presented as spare room.
    if (s.creditCovered) parts.push(s.usedPercent === null ? "covered by provider credits" : `${Math.round(s.usedPercent)}% of its plan used, covered by provider credits`);
    else if (s.usedPercent !== null) parts.push(`${Math.round(s.usedPercent)}% of its limit used`);
  }
  if (!parts.length) return null;
  const text = parts.join("; ");
  return text.charAt(0).toUpperCase() + text.slice(1);
}
/** How sure the classifier was, or how the task was classified when no model answered. */
export function confidenceText(r: CoordinatorResolution): string | null {
  const res = r.resolution;
  if (!res) return null;
  if (res.origin === "fallback") return "Not classified";
  if (res.origin === "fast_path" || res.reasonCodes.includes("fast_path_light")) return "Rule-based, no model call";
  return res.confidence === null ? null : `${Math.round(res.confidence * 100)}%`;
}
const side = (s: { model: string | null; effort: string | null }, model: (id: string) => string) =>
  [s.model ? model(s.model) : null, s.effort ? effortLabel(s.effort) : null].filter(Boolean).join(", ") || "not recorded";
/** One recorded escalation in plain words: from, to, what asked for it and why. */
export function escalationText(e: CoordinatorResolution["escalations"][number], model: (id: string) => string) {
  const kind = e.kind === "effort" ? "Effort" : e.kind === "model" ? "Model" : e.kind === "step" ? "Step up" : e.kind === "availability" ? "Availability" : "Route";
  const by = e.requestedBy === "coordinator" ? "requested by the coordinator" : e.trigger ? `trigger: ${e.trigger.replace(/_/g, " ")}` : null;
  return [`${kind}: ${side(e.from, model)} → ${side(e.to, model)}`, by, e.reason].filter(Boolean).join(" · ");
}
/**
 * The rows that explain an Auto task's coordinator: mode, resolved model and effort, tier, task type, why, confidence and each
 * escalation. A fact the runtime has not recorded is left out. `model` names a model id for display.
 */
export function autoRouteRows(r: CoordinatorResolution, model: (engine: string | null, id: string) => string): [string, string][] {
  const rows = autoRouteFacts(r, model), s = r.resolution?.selection ?? null;
  r.escalations.forEach((e, i) => rows.push([r.escalations.length > 1 ? `Escalation ${i + 1}` : "Escalation", escalationText(e, id => model(s?.engine ?? null, id))]));
  return rows;
}
/**
 * One recorded escalation for a compact list: the route it moved ("Opus High → Opus Extra high") and, apart, what kind of
 * step it was, what asked for it and why ("Effort · fix loop · Wider than described.").
 */
export function escalationParts(e: CoordinatorResolution["escalations"][number], model: (id: string) => string): { route: string; note: string } {
  const kind = e.kind === "effort" ? "Effort" : e.kind === "model" ? "Model" : e.kind === "step" ? "Step up" : e.kind === "availability" ? "Availability" : "Route";
  const end = (s: { model: string | null; effort: string | null }) =>
    [s.model ? model(s.model) : null, s.effort ? effortLabel(s.effort) : null].filter(Boolean).join(" ") || "not recorded";
  const by = e.requestedBy === "coordinator" ? "requested by the coordinator" : e.trigger ? e.trigger.replace(/_/g, " ") : null;
  return { route: `${end(e.from)} → ${end(e.to)}`, note: [kind, by, e.reason].filter(Boolean).join(" · ") };
}
/** The facts of `autoRouteRows` without its escalations, which Run details lists on their own. */
export function autoRouteFacts(r: CoordinatorResolution, model: (engine: string | null, id: string) => string): [string, string][] {
  const rows: [string, string][] = [["Mode", `${autoText(r)}${r.adaptiveEscalation ? ", adaptive escalation" : ""}`]];
  const res = r.resolution, s = res?.selection ?? null;
  if (!res) rows.push(["Resolved route", "Chosen when the task starts"]);
  if (s?.model) rows.push(["Resolved model", model(s.engine, s.model)]);
  if (s?.effort) rows.push(["Effort", effortLabel(s.effort)]);
  const tier = tierLabel(res?.tier ?? null);
  if (tier) rows.push(["Complexity", `${tier}${res?.targetEffort ? `, target effort ${effortLabel(res.targetEffort)}` : ""}`]);
  const modelTier = tierLabel(s?.tier ?? null);
  if (modelTier && modelTier !== tier) rows.push(["Model tier", modelTier]);
  const type = taskTypeLabel(res?.intent ?? null);
  if (type) rows.push(["Task type", type]);
  const why = selectionReason(r);
  if (why) rows.push(["Selection reason", why]);
  const sure = confidenceText(r);
  if (sure) rows.push(["Classification confidence", sure]);
  return rows;
}
