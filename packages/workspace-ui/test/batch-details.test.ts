import { expect, it } from "vitest";
import { batchMembers } from "../src/tool-details";
import { maskSecrets } from "../src/feed";

const calls = [
  { id: "p", tool: "project_read", arguments: { path: "docs/project" } },
  { id: "d", tool: "read_report", arguments: { report_id: "r_example" } },
  { id: "e", tool: "read_skill", arguments: { skill: "editing" } },
  { id: "u", tool: "project_read", arguments: { path: "src/lib.rs" } },
];
const input = JSON.stringify({ calls });
const results = [
  { id: "u", tool: "project_read", status: "not_run" },
  { id: "p", tool: "project_read", status: "ok", result: { next_cursor: "more", body: "HIDDEN READ BODY" } },
  { id: "e", tool: "read_skill", status: "error", error: { code: "tool_unavailable" } },
  { id: "d", tool: "read_report", status: "deferred" },
];
it("binds member outcomes by exact identity in input order without emitting read bodies", () => {
  const members = batchMembers({ input, output: JSON.stringify({ results }) });
  expect(members.map(r => [r.target, r.outcome])).toEqual([
    ["docs/project", "More pages"], ["r_example", "Deferred"], ["editing", "tool unavailable"], ["src/lib.rs", "Did not run"],
  ]);
  expect(JSON.stringify(members)).not.toContain("HIDDEN READ BODY");
});
it("handles an old clipped output, a refused batch and a retained pre-clipping member status", () => {
  const output = '{"results": [\n[Content clipped]';
  expect(batchMembers({ input, output }).every(r => r.outcome === "Result unknown")).toBe(true);
  expect(batchMembers({ input, output, failure: "No reads ran. Invalid arguments." }).every(r => r.outcome === "Did not run")).toBe(true);
  expect(batchMembers({ input, output, batchResults: [{ id: "p", tool: "project_read", status: "paged" }] }).map(r => r.outcome)).toEqual(["More pages", "Result unknown", "Result unknown", "Result unknown"]);
});
it("does not turn a different tool or duplicate member ID into a success", () => {
  for (const records of [[{ ...results[1], tool: "read_source" }], [results[1], results[1]]]) {
    expect(batchMembers({ input, output: JSON.stringify({ results: records }) })[0].outcome).toBe("Result unknown");
  }
});
it("masks a credential in a clipped recorded field before copying it", () => {
  expect(maskSecrets('{"api_key":"sensitive fragment')).toBe('{"api_key":"[REDACTED]');
});
