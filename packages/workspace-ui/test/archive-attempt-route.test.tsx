import { render } from "solid-js/web";
import { afterEach, expect, it } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { conversationOf } from "../src/port/history";
import { attemptMachine } from "./conversation-attempt-machine";
import { flush, projection, scriptedPort, withTask } from "./support";

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.replaceChildren(); localStorage.clear(); sessionStorage.clear(); });
const settle = async () => { for (let i = 0; i < 15; i++) await flush(); };

it("opens an archived task read-only with each saved attempt's confirmed route", async () => {
  const source = attemptMachine();
  const state = withTask(emptyWorkspace(), "Archived retry handling");
  Object.assign(state.tasks[0], { status: "done", process: "stopped", executionId: "e", doneAt: 1000,
    archive: { at: 2000, previousStatus: "done" } });
  state.machines[0].connection = "connected";
  state.workers = source.workers.map(w => ({ ...w, taskId: "t" }));
  const session = emptySession("t");
  session.timeline = conversationOf(source.pages.flat(), { description: "Fix retry delays in the sync client.", answers: [] }).map(row => row.entry);
  state.sessions = [session];
  const service = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/archive`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={service.port} />, root);
  await settle(); service.emit(projection("1", state)); await settle();
  root.querySelector<HTMLButtonElement>('[aria-label="More for Archived retry handling"]')!.click(); await settle();
  [...root.querySelectorAll<HTMLElement>('[role="menuitem"]')].find(el => el.textContent?.trim() === "Open read-only")!.click(); await settle();
  expect(location.pathname).toBe(`/m/${LOCAL_MACHINE_ID}/t/t`);
  expect([...root.querySelectorAll(".conversation-attempt .attempt-route")].map(el => el.textContent)).toEqual([
    "Claude · Sonnet, Medium", "Codex · GPT-6.2 Astra, High",
  ]);
  expect(service.commands).toHaveLength(0);
});
