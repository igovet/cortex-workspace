import { describe, expect, it } from "vitest";
import { GENERIC_STATUS, STATUS_SETTINGS_PAGE, STATUS_TEXT, plainPhase, plainReason, plainStop, resourceWaitLabel, scrubCodes } from "../src/status-text";

it("names aggregate CPU admission separately from memory and engine slots", () => {
  for (const reason of ["cpu_busy", "waiting_for_cpu"])
    expect(resourceWaitLabel(reason)).toBe("Waiting for CPU usage to fall below 80%");
});

const OWNER_SEEN = ["review_incomplete", "review_cycle_limit", "continuation_cap", "external_blocker", "outcome_unknown", "settlement_blocked", "queue_blocked",
  "task_files_changed", "stale_result", "workspace_drift", "not_run", "owner_integration", "check_preflight_unavailable", "review_in_progress",
  "no_model_listed_for_review", "no_model_listed_for_work_kind"];

describe("status text", () => {
  it("every known code reads as a sentence with no underscore, in each presentation", () => {
    for (const code of [...Object.keys(STATUS_TEXT), ...OWNER_SEEN]) {
      for (const text of [plainReason(code), plainStop(code), plainPhase(code), scrubCodes(`Automatic continuation: ${code}`), plainReason(`Stopped: ${code}.`)]) {
        expect(text, code).not.toMatch(/[a-z]+_[a-z_]+/);
        expect(text, code).not.toContain("_");
      }
      expect(plainReason(code), code).not.toBe(code);
    }
  });
  it("owner-seen codes have their own sentence", () => {
    for (const code of OWNER_SEEN) expect(Object.hasOwn(STATUS_TEXT, code), code).toBe(true);
  });
  it("a stop only model settings resolve names the action and the settings page", () => {
    // 2026-11-25: no model had Review in its preferred work and the task read "stopped for a reason the app cannot describe".
    expect(plainStop("no_model_listed_for_review")).toBe("No model may review this work. Add Review to a model's Preferred work in Settings › Engines and models");
    expect(plainStop("no_model_listed_for_work_kind")).not.toBe(GENERIC_STATUS);
    for (const code of Object.keys(STATUS_SETTINGS_PAGE)) expect(Object.hasOwn(STATUS_TEXT, code), code).toBe(true);
    expect(STATUS_SETTINGS_PAGE.no_model_listed_for_review).toBe("engines");
  });
  it("an unknown bare code is a generic sentence, never the code", () => {
    expect(plainReason("brand_new_code_9")).toBe(GENERIC_STATUS);
    expect(plainReason("brand_new_code_9", "Run waiting")).toBe("Run waiting");
    expect(plainStop("brand_new_code_9")).toBe(GENERIC_STATUS);
    expect(plainPhase("brand_new_phase")).not.toContain("_");
  });
  it("prose keeps its words and only loses embedded codes", () => {
    expect(plainReason("Задача остановлена: что дальше?")).toBe("Задача остановлена: что дальше?");
    expect(plainReason("Queue paused: review_cycle_limit.")).toBe("Queue paused: the review reached its retry limit.");
    expect(plainReason("  ")).toBe("");
  });
  it("a task without a live worker says the coordinator takes over, and when the owner is needed", () => {
    expect(plainReason("task_without_live_attempt")).toMatch(/coordinator is taking over/);
    expect(plainReason("no_live_attempt")).toMatch(/coordinator is taking over/);
    expect(plainReason("owner_review_or_next_recovery")).toMatch(/You are needed/);
  });
});

describe("resource wait labels", () => {
  it("names a start waiting out the package upgrade hold", () => {
    const measured = "Memory at host: 81.2% used including startup reservations (80% launch threshold)";
    expect(resourceWaitLabel(measured)).toBe(measured);
    expect(resourceWaitLabel(measured + " raw")).toBeUndefined();
    expect(resourceWaitLabel("memory_hard_limit")).toBe("Waiting for memory");
    expect(resourceWaitLabel("service_upgrade_hold")).toBe("Waiting for the app update to finish");
    expect(resourceWaitLabel("waiting_for_service_upgrade")).toBe("Waiting for the app update to finish");
  });
});
