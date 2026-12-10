import { describe, expect, it } from "vitest";
import { resultCardSummary } from "../src/review";

describe("result card summary", () => {
  const openChecks = [{ name: "Disk", detail: "No proof" }, { name: "Live", detail: "No proof" }];
  it.each([["Not verified", "blocker"], ["Не проверено", "причина"]])("removes the matching %s disclosure", (heading, label) => {
    const summary = `Done.\n\n## ${heading}\n\n- Disk; Live — ${label}: No proof`;
    expect(resultCardSummary({ summary, openChecks })).toBe("Done.");
  });
  it("preserves text when checks are empty, different, or followed by more content", () => {
    const summary = "Done.\n\n## Not verified\n\n- Disk — blocker: No proof";
    expect(resultCardSummary({ summary, openChecks: [] })).toBe(summary);
    expect(resultCardSummary({ summary, openChecks })).toBe(summary);
    expect(resultCardSummary({ summary: summary + "\nMore", openChecks: [openChecks[0]] })).toBe(summary + "\nMore");
  });
});
