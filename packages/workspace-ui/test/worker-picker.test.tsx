import { render } from "solid-js/web";
import { afterEach, expect, it } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID, type Worker } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { briefLine } from "../src/session";
import { flush, projection, scriptedPort, withTask } from "./support";

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); document.body.innerHTML = ""; localStorage.clear(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };

const LONG = `Owner request: the 'seen/read' status of tasks must be stored in the service database. ${"Today it lives only in each client's localStorage. ".repeat(12)}`;
const worker = (patch: Partial<Worker>): Worker => ({ id: "w", taskId: "t", executionId: "e", role: "frontend-dev", status: "working", lane: "execution", goal: LONG, now: null, waitsFor: null, scope: [], route: null, attempt: null, elapsedMs: null, runningSince: null, context: null, usage: null, result: null, activity: [], ...patch });

async function mount() {
  const state = withTask(emptyWorkspace(), "Fixture task");
  state.machines[0].connection = "connected";
  state.tasks[0].status = "working"; state.tasks[0].process = "live";
  state.workers = [worker({ id: "w" }), worker({ id: "v", status: "completed", goal: "Short goal" })];
  state.sessions = [emptySession("t")];
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t/workers/w`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  return p;
}

it("clips a long brief to one clean line and keeps the whole text behind Full brief", () => {
  const line = briefLine(LONG);
  expect(line.length).toBeLessThanOrEqual(80);
  expect(line.endsWith("…")).toBe(true);
  expect(briefLine("  two\n\nlines  ")).toBe("two lines");
});

it("opens the selected worker in the dock and returns keyboard focus to its directory row", async () => {
  await mount();
  expect(document.querySelector(".livepane .d-title")?.textContent).toContain("Frontend dev");
  expect(document.querySelector(".work-dock [popover].ws-worker-pop")).toBeNull();
  document.querySelector<HTMLButtonElement>(".dock-worker-back")!.click(); await settle();
  const list = document.querySelector(".work-dock .dock-worker-directory")!;
  expect(list.querySelector(".wlist")?.contains(document.activeElement)).toBe(true);
  expect(document.activeElement?.getAttribute("data-worker")).toBe("w");
  list.querySelector<HTMLAnchorElement>('[data-worker="v"]')!.click(); await settle();
  expect(location.pathname).toContain("/workers/v");
  expect(document.activeElement).toBe(document.querySelector(".dock-worker-back"));
  document.activeElement!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  await settle();
  expect(document.activeElement?.getAttribute("data-worker")).toBe("v");
  document.activeElement!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  await settle();
  expect(document.activeElement).toBe(document.querySelector(".work-dock-roster-open"));
});
