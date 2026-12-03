import { expect, it, vi } from "vitest";
import { createReportTitleCache, reportDisplayTitle } from "../src/report-titles";

const implementation = "r_0123456789ab";
const review = "r_ba9876543210";
const key = (project: string, task: string, report: string) => JSON.stringify([project, task, report]);
const page = (reportId: string, title: string) => ({
  reportId, title, sha256: "a".repeat(64), markdown: "#", totalCharacters: 100, nextCursor: "unused", partial: true,
});

it("resolves distinct labels, deduplicates reads and scopes reuse to the project and task", async () => {
  const read = vi.fn(async (_task: string, report: string) => report === implementation
    ? page(report, `Speech validator (${implementation})`)
    : page(report, `Independent review — ${review}`));
  const resolve = createReportTitleCache(read);
  const same = key("repo", "task", implementation);
  const first = resolve(same);
  expect(resolve(same)).toBe(first);
  await expect(first).resolves.toBe("Speech validator");
  await expect(resolve(same)).resolves.toBe("Speech validator");
  await expect(resolve(key("repo", "task", review))).resolves.toBe("Independent review");
  await expect(resolve(key("other repo", "task", implementation))).resolves.toBe("Speech validator");
  await expect(resolve(key("repo", "other task", implementation))).resolves.toBe("Speech validator");
  expect(read.mock.calls).toEqual([["task", implementation], ["task", review], ["task", implementation], ["other task", implementation]]);
});

it("removes all identifying references and uses the caller fallback for a bare ID", () => {
  expect(reportDisplayTitle(`[${review}] Voice checks (${implementation})`, implementation)).toBe("Voice checks");
  expect(reportDisplayTitle(implementation, implementation)).toBeUndefined();
});

it("retries unavailable or mismatched metadata on a later lookup", async () => {
  const read = vi.fn()
    .mockRejectedValueOnce(new Error("Unavailable"))
    .mockResolvedValueOnce(page(review, "Wrong report"))
    .mockResolvedValueOnce(page(implementation, "Speech validator"));
  const resolve = createReportTitleCache(read);
  const location = key("repo", "task", implementation);
  await expect(resolve(location)).resolves.toBeUndefined();
  await expect(resolve(location)).resolves.toBeUndefined();
  await expect(resolve(location)).resolves.toBe("Speech validator");
});
