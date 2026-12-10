import { describe, expect, it } from "vitest";
import { withoutDisclosure } from "../src/result-disclosure";

describe("result disclosure in the conversation", () => {
  it.each([["Not verified", "blocker"], ["Не проверено", "причина"]])("drops the trailing %s section", (heading, label) => {
    expect(withoutDisclosure(`Done.\n\n## ${heading}\n\n- A; B — ${label}: no proof\n- C — ${label}: none`)).toBe("Done.");
  });
  it("keeps authored sections and text after the section", () => {
    const authored = "Done.\n\n## Not verified\n\nI did not run the live check.";
    expect(withoutDisclosure(authored)).toBe(authored);
    const after = "Done.\n\n## Not verified\n\n- A — blocker: x\n\nMore.";
    expect(withoutDisclosure(after)).toBe(after);
  });
});
