import { describe, expect, it } from "vitest";
import { engineLimits, limitStatusText, limitsText } from "../src/selectors";
import { weeklyUsage } from "@cortex/workspace-domain";
import type { Machine, WorkspaceState } from "@cortex/workspace-domain";

const machine = { kind: "local", name: "This computer", connections: [] } as unknown as Machine;
const rowOf = (status?: "sign_in_needed" | "provider_error" | "config_unsupported") => {
  const usage = weeklyUsage([{ engine: "openkodo", providerId: "openkodo", connected: true, usedPercent: null, resetAt: null, observedAt: null, windows: [], ...(status ? { status } : {}) }]);
  return engineLimits({ engineUsage: usage } as unknown as WorkspaceState, machine).rows[0]!;
};

describe("OpenKodo limit state", () => {
  it("keeps the reason a limit is missing and says it in words", () => {
    expect(limitStatusText(rowOf("sign_in_needed"))).toBe("Usage unavailable: sign-in needed");
    expect(limitStatusText(rowOf("provider_error"))).toBe("Usage unavailable: provider error");
    expect(limitStatusText(rowOf("config_unsupported"))).toBe("Usage unavailable: provider setup not supported");
    expect(limitStatusText(rowOf())).toBeNull();
  });
  it("says unavailable, not not reported, when a reason is known", () => {
    expect(limitsText([rowOf("provider_error")])).toContain("unavailable");
    expect(limitsText([rowOf()])).toContain("not reported");
  });
});
