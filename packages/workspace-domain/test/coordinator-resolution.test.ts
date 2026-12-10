import { describe, expect, it } from "vitest";
import { mapCoordinatorResolution } from "../src/mapping";

/** The service's `coordinatorResolution` of an Auto task (cortex-core `coordinator_resolution_of`), as the runtime records it. */
const recorded = {
  mode: "auto", strategy: "quality", adaptiveEscalation: false,
  resolution: {
    v: 1, source: "auto", strategy: "quality", adaptive_escalation: false,
    classification: { intent: "debugging", scores: { reasoning: 3 }, confidence: 0.82, reason_codes: ["unclear_root_cause", 7, "single_subsystem"], origin: "llm" },
    difficulty: { composite: 2.4, tier: "deep", target_effort: "high", required_capability: 9, capped: false },
    selection: { engine: "codex-acp", model: "gpt-6-sol", effort: "xhigh", class: "deep", guard: "economy", decided_by: "cost", cost_basis: "observed", sufficient: true, used_percent: 41.5, candidates: 3 },
  },
  escalations: [{ kind: "effort", trigger: "request", requestedBy: "coordinator", reason: "Wider than described.", from: { model: "gpt-6-sol", effort: "high" }, to: { model: "gpt-6-sol", effort: "xhigh" } }],
};

describe("Adaptive Auto record of a task", () => {
  it("keeps the mode, classification, difficulty, selection and escalations", () => {
    const r = mapCoordinatorResolution(recorded)!;
    expect(r.strategy).toBe("quality");
    expect(r.adaptiveEscalation).toBe(false);
    expect(r.resolution).toMatchObject({ source: "auto", intent: "debugging", confidence: 0.82, tier: "deep", targetEffort: "high", origin: "llm" });
    expect(r.resolution!.reasonCodes).toEqual(["unclear_root_cause", "single_subsystem"]);
    expect(r.resolution!.selection).toMatchObject({ engine: "codex-acp", model: "gpt-6-sol", effort: "xhigh", tier: "deep", guard: "economy", decidedBy: "cost", costBasis: "observed", sufficient: true, usedPercent: 41.5, history: null });
    expect(r.escalations).toEqual([{ kind: "effort", trigger: "request", requestedBy: "coordinator", reason: "Wider than described.", from: { model: "gpt-6-sol", effort: "high" }, to: { model: "gpt-6-sol", effort: "xhigh" } }]);
  });

  it("shows only the mode before the route is resolved", () => {
    expect(mapCoordinatorResolution({ mode: "auto", strategy: "balanced", adaptiveEscalation: true })).toEqual({ mode: "auto", strategy: "balanced", adaptiveEscalation: true, resolution: null, escalations: [] });
  });

  it("is nothing for a manual or malformed record, and drops fields of the wrong shape", () => {
    expect(mapCoordinatorResolution(undefined)).toBeNull();
    expect(mapCoordinatorResolution({ mode: "manual", strategy: "fast", adaptiveEscalation: true })).toBeNull();
    expect(mapCoordinatorResolution([recorded])).toBeNull();
    const odd = mapCoordinatorResolution({ mode: "auto", strategy: "cheapest", resolution: { source: 3, classification: { confidence: 1.7 }, selection: "x" }, escalations: [null, "x"] })!;
    expect(odd.strategy).toBe("balanced");
    expect(odd.adaptiveEscalation).toBe(true);
    expect(odd.resolution).toMatchObject({ source: null, confidence: null, intent: null, selection: null, reasonCodes: [] });
    expect(odd.escalations).toEqual([]);
  });
});
