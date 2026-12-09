import { render } from "solid-js/web";
import { afterEach, expect, it } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID } from "@cortex/workspace-domain";
import { readableToolName } from "@cortex/workspace-domain/tool-presentation";
import { nativeRow } from "@cortex/workspace-domain/worker-panel-groups";
import { Workspace } from "../src";
import { feedOf, isEmptyCommandActivity, STEP_PREFIX, stepWords, viewOfActivity, viewOfText } from "../src/tool-names";
import { flush, projection, scriptedPort, withTask } from "./support";

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); document.body.innerHTML = ""; localStorage.clear(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
const step = (d: Record<string, string>) => STEP_PREFIX + JSON.stringify(d);

// Every shape of call that can reach a collapsed row without a command, a path or a title of its own: Cortex coordinator tools,
// MCP tools of another server in both engines' spellings, a bare engine identifier and a call with no title at all.
const TITLES = [
  "orchestrator: mcp__cortex__steer_plan",
  "orchestrator: mcp__cortex__plan_submit",
  "orchestrator: mcp__cortex__read_batch",
  "orchestrator: mcp.cortex.user_question_request",
  "worker-frontend-dev: mcp__codebase-memory-mcp__search_graph",
  "mcp.playwright.browser_click",
  "mcp__vivaldi__chrome_get_web_content",
  "mcp__some-server__do_a_thing",
  "get_code_snippet",
];

const NO_RAW = /mcp[._]|orchestrator:|worker-[a-z-]+:|_/;
const visible = (row: Element) => [...row.querySelectorAll<HTMLElement>(".step-l, .step-t")]
  .filter(e => !e.classList.contains("ws-sr")).map(e => e.textContent ?? "").join(" ").trim();

it.each(TITLES)("gives %s a readable name when it records no command, path or title", title => {
  const detail = { title, callId: "xa_1:t", kind: "other", status: "completed" };
  const views = [
    viewOfText(step(detail)), viewOfText(title),
    viewOfActivity({ sequence: 1, kind: "tool", text: title, at: null }),
    viewOfActivity({ sequence: 1, kind: "tool", text: "", at: null, args: step(detail).slice(STEP_PREFIX.length) }),
    viewOfActivity({ sequence: 1, kind: "tool", text: "Tool call", at: null, code: title }),
  ];
  for (const v of views) {
    expect(v.label.trim()).not.toBe("");
    expect(stepWords(v).trim()).not.toBe("");
    expect(stepWords(v)).not.toMatch(NO_RAW);
  }
});

it("never lets a hidden operation or a blank title leave a row without words", () => {
  expect(nativeRow({ id: 1, type: "tool_call", text: "", createdAt: "", title: "mcp__codebase-memory-mcp__search_graph" }).label).toBe("Search Graph");
  expect(readableToolName("orchestrator: mcp__cortex__some_new_tool")).toBe("Some New Tool");
  expect(readableToolName("")).toBe("Tool");
  expect(readableToolName(undefined)).toBe("Tool");
  expect(stepWords({ label: "  ", target: "  " })).toBe("Tool");
  expect(stepWords({ label: "Read", target: "src/a.ts" })).toBe("src/a.ts");
});

it("does not invent a completed command when the engine retained no command facts", () => {
  const empty = { sequence: 1, kind: "command" as const, text: "", at: null,
    command: { state: "passed", exit: null, took: null, tail: "", reason: null } };
  expect(isEmptyCommandActivity(empty)).toBe(true);
  expect(feedOf([empty])).toEqual([]);
  expect(isEmptyCommandActivity({ ...empty, command: { ...empty.command, state: "running" } })).toBe(false);
  expect(isEmptyCommandActivity({ ...empty, output: "recorded" })).toBe(false);
});

async function mountFold(steps: string[]) {
  const state = withTask(emptyWorkspace(), "Rows");
  state.tasks[0].status = "working"; state.tasks[0].process = "live";
  state.machines[0].connection = "connected";
  const session = emptySession("t");
  session.timeline = [{ id: "history:a:1", kind: "fold", text: "Used tools", steps }];
  state.sessions = [session];
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  document.querySelector<HTMLButtonElement>(".timeline button.fold")!.click(); await settle();
  return [...document.querySelectorAll<HTMLElement>(".timeline .step-row")];
}

it("shows words after the icon of every expanded 'Used N other tools' row in the conversation", async () => {
  const rows = await mountFold(TITLES.map((title, i) => step({ title, callId: `xa_1:${i}`, kind: "other", status: "completed" })));
  expect(rows.length).toBeGreaterThan(0);
  for (const row of rows) {
    const words = visible(row);
    expect(words).not.toBe("");
    expect(words).not.toMatch(NO_RAW);
  }
});
