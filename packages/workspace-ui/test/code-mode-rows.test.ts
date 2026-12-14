import { expect, it } from "vitest";
import { presentScriptCall } from "@cortex/workspace-domain/tool-presentation";
import { displayStep, scriptCallViews, STEP_PREFIX, summarizeSteps, viewOfActivity, viewOfText } from "../src/tool-names";

// The shape of an OpenCode 2.x Code Mode step in display history: one `execute` call of kind `other`, titled with the
// worker's role, whose input is a script (`input` holds the call's arguments as retained JSON).
const step = (extra: Record<string, unknown>) => STEP_PREFIX + JSON.stringify({
  title: "worker-code-reviewer: execute", callId: "xa_4c7b:call-ffba2a7a-0-0", kind: "other", status: "completed",
  input: JSON.stringify({ code: "return 1;" }, null, 2), ...extra,
});

it("shows a script that read a file as that read, not as a shell run", () => {
  const view = viewOfText(step({ script: true, calls: [{ tool: "project_read", path: "src/a.rs", source: "script" }] }));
  expect(view.kind).toBe("read");
  expect(view.label).toBe("Read");
  expect(view.target).toBe("src/a.rs");
  // The step keeps its recorded detail, so opening the row still shows the code.
  expect(view.detail?.input).toContain("return 1;");
});

it("keeps a script read with no literal path as Read without inventing a root target", () => {
  const view = viewOfText(step({ script: true, calls: [{ tool: "project_read", source: "script" }] }));
  expect(view.kind).toBe("read");
  expect(view.label).toBe("Read");
  expect(view.target).toBe("");
});

it("shows runtime-linked commands, edits and searches like Claude and Codex rows", () => {
  const command = viewOfText(step({ script: true, calls: [{ tool: "command_run", command: "cargo test -p x", source: "linked" }] }));
  expect([command.kind, command.label, command.target]).toEqual(["shell", "Shell", "cargo test -p x"]);
  const edit = viewOfText(step({ script: true, calls: [{ tool: "project_edit", path: "src/b.rs", source: "linked" }] }));
  expect([edit.kind, edit.label, edit.target]).toEqual(["edit", "Edit", "src/b.rs"]);
  const search = viewOfText(step({ script: true, calls: [{ tool: "project_search", query: "fn main", source: "script" }] }));
  expect(search.label).toBe("Search");
  expect(search.target).toBe("fn main");
});

it("keeps literal calls visible without counting them as executed reads", () => {
  const text = step({ script: true, calls: [
    { tool: "project_read", path: "a.rs", source: "script" }, { tool: "project_read", path: "b.rs", source: "script" },
    { tool: "command_run", command: "ls", source: "linked" },
  ] });
  const view = viewOfText(text);
  expect(view.label).toBe("Ran a script");
  expect(view.target).toBe("Ran 1 command, 2 unconfirmed calls");
  expect(summarizeSteps([view])).toBe("Ran 1 command");
  const rows = scriptCallViews(displayStep(text)!);
  expect(rows.map(row => row.confirmed)).toEqual([false, false, true]);
  expect(rows.map(row => [row.label, row.target])).toEqual([["Read", "a.rs"], ["Read", "b.rs"], ["Shell", "ls"]]);
});

it("counts the linked rows once in conversation and worker folds, preserving unknown paths", () => {
  const text = step({ script: true, calls: [
    { tool: "project_read", path: "a.rs", source: "linked" },
    { tool: "project_read", path: "b.rs", source: "linked" },
    { tool: "project_read", path: "./", source: "linked" },
    { tool: "project_read", path: "   ", source: "linked" },
  ] });
  const worker = viewOfActivity({ sequence: 1, kind: "tool", text: "execute", args: text, at: null });
  for (const v of [viewOfText(text), worker]) {
    expect(summarizeSteps([v])).toBe("Read 2 files and performed 4 reads");
    expect(scriptCallViews(v.detail!).map(row => row.target)).toEqual(["a.rs", "b.rs", "project root", ""]);
  }
});

it("counts separately observed reads without counting the script wrapper as another tool", () => {
  const read = (path: string) => viewOfText(step({ title: "mcp__cortex__project_read", kind: "read", path }));
  expect(summarizeSteps([viewOfText(step({ script: true })), read("a.rs"), read("b.rs")])).toBe("Read 2 files");
  expect(summarizeSteps([viewOfText(step({ script: true, calls: [{ tool: "project_read", path: "hint" }] }))])).toBe("Script activity");
});

it("names a script that made no Cortex call a script, never a bare Run or Shell", () => {
  const view = viewOfText(step({ script: true }));
  expect(view.label).toBe("Ran a script");
  expect(view.target).toBe("");
  expect(view.kind).toBe("other");
  expect(view.detail?.input).toContain("return 1;");
});

it("leaves a native shell call (kind execute) as a shell row", () => {
  const view = viewOfText(STEP_PREFIX + JSON.stringify({ title: "worker-x: execute", kind: "execute", command: "ls -la", status: "completed" }));
  expect(view.kind).toBe("shell");
  expect(view.target).toBe("ls -la");
});

it("keeps an older worker wrapper without inner calls out of shell totals", () => {
  const pending = viewOfText(step({ status: "pending" }));
  expect([pending.kind, pending.label, summarizeSteps([pending])]).toEqual(["other", "Script", "Script activity"]);
  expect(viewOfText(step({ command: "ls" })).kind).toBe("shell");
});

it("presents an external MCP call of a script by its own tool name", () => {
  expect(presentScriptCall({ tool: "search_code", server: "codebase-memory-mcp", query: "x" }).kind).toBe("generic");
});
