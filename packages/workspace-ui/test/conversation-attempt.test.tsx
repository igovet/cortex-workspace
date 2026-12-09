import { render } from "solid-js/web";
import { afterEach, beforeEach, expect, it } from "vitest";
import { LOCAL_MACHINE_ID } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { createRealPort } from "../src/port/real";
import { attemptMachine } from "./conversation-attempt-machine";
import { flush } from "./support";

const path = "/m/" + LOCAL_MACHINE_ID + "/t/task-1";
let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.replaceChildren(); });
const wait = async () => { for (let n = 0; n < 15; n++) await flush(); };

async function mount(service: ReturnType<typeof attemptMachine>) {
  history.replaceState(null, "", path);
  const el = document.createElement("div");
  document.body.append(el);
  dispose = render(() => <Workspace port={createRealPort({ transport: service.transport, actorId: "owner", registry: true })} />, el);
  await wait();
}
const attempts = () => [...document.querySelectorAll<HTMLElement>(".conversation-attempt")];

it("keeps the dispatch order across history pages, links each retry to its own dock and reveals only its recorded evidence", async () => {
  const service = attemptMachine();
  await mount(service);
  expect(attempts().map(el => el.dataset.workerId)).toEqual(["assignment-a", "assignment-b"]);
  const [first, second] = attempts();
  const link = (row: HTMLElement) => row.querySelector<HTMLAnchorElement>(".attempt-worker-link")!;
  expect(link(first).pathname).toBe(path + "/workers/assignment-a");
  expect(link(first).textContent).toContain("attempt 1");
  expect(link(second).textContent).toContain("attempt 2");
  expect(link(first).nextElementSibling?.textContent).toBe("Claude · Sonnet, Medium");
  expect(link(second).nextElementSibling?.textContent).toBe("Codex · GPT-6.2 Astra, High");
  expect(second.querySelector(".attempt-route")?.nextElementSibling?.textContent).toBe("Finished");
  expect(first.textContent).toContain("Failed");
  expect(second.querySelector(".attempt-evidence")).toBeNull();
  const toggle = second.querySelector<HTMLButtonElement>(".attempt-toggle")!;
  toggle.click(); await wait();
  expect(toggle.getAttribute("aria-expanded")).toBe("true");
  const detail = document.getElementById(toggle.getAttribute("aria-controls")!)!;
  expect(detail.textContent).toContain("src/sync/retry.rs");
  expect(detail.textContent).toContain("cargo test -p sync retry");
  expect(detail.textContent).toContain("The sync client now backs off");
  expect(detail.textContent).not.toMatch(/Docker containers|docker ps|Only visible inside/);
  const edit = detail.querySelector<HTMLButtonElement>(".step button.ev-toggle")!;
  edit.click(); await wait();
  expect(detail.textContent).toContain("self.base_ms * scale");
  detail.querySelectorAll<HTMLButtonElement>(".step button.ev-toggle")[1].click(); await wait();
  expect(detail.textContent).toContain("test result: 1 passed, 0 failed");
  detail.querySelector<HTMLButtonElement>(".attempt-earlier")!.click(); await wait();
  expect(detail.textContent!.indexOf("tests/retry.rs")).toBeLessThan(detail.textContent!.indexOf("src/sync/retry.rs"));
  expect(service.calls.filter(call => call.operation === "machine.call" && (call.message as { op: string }).op === "command.output")).toHaveLength(1);
  toggle.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true })); await wait();
  expect(document.activeElement).toBe(toggle);
  const verification = document.querySelector<HTMLElement>(".conversation-verification")!;
  verification.querySelector<HTMLButtonElement>(".attempt-toggle")!.click(); await wait();
  expect(verification.textContent).toContain("npm run verify");
  expect(verification.querySelector('.step-row [role="img"][aria-label="Failed"]')).not.toBeNull();
  expect(verification.querySelector('.step-row [role="img"][aria-label="Not run"]')).not.toBeNull();
  verification.querySelector<HTMLButtonElement>(".step button.ev-toggle")!.click(); await wait();
  expect(verification.textContent).toContain("Retry timing assertion failed.");
  for (const row of [first, second]) {
    link(row).click(); await wait();
    expect(location.pathname).toBe(link(row).pathname);
    expect(document.querySelector<HTMLElement>(".dock-worker-detail")?.dataset.workerId).toBe(row.dataset.workerId);
  }
  dispose!(); dispose = undefined; document.body.replaceChildren(); await mount(service);
  expect(attempts().map(el => el.dataset.workerId)).toEqual(["assignment-a", "assignment-b"]);
  expect(attempts().map(row => row.querySelector(".attempt-route")?.textContent)).toEqual([
    "Claude · Sonnet, Medium", "Codex · GPT-6.2 Astra, High",
  ]);
  const readsAfterOpen = service.calls.length;
  await wait();
  expect(service.calls).toHaveLength(readsAfterOpen);
});

it("never displays evidence from a different attempt even if its worker id matches", async () => {
  const service = attemptMachine();
  service.workers[0].runtimeAttemptId = "different-attempt";
  await mount(service);
  const row = attempts()[1];
  expect(row.querySelector(".attempt-state")?.textContent).toBe("Status unavailable");
  expect(row.querySelector(".attempt-worker-link")).toBeNull();
  expect(row.querySelector(".attempt-route")?.textContent).toBe("Codex · GPT-6.2 Astra, High");
  row.querySelector<HTMLButtonElement>(".attempt-toggle")!.click(); await wait();
  expect(row.textContent).toContain("details are unavailable");
  expect(row.querySelector(".attempt-evidence > .attempt-empty")?.textContent).toContain("details are unavailable");
  expect(row.textContent).not.toContain("src/sync/retry.rs");
});

it("keeps a historical route when the roster has moved on and shows the running retry's own route", async () => {
  const service = attemptMachine(true);
  const historical = service.pages[0].find(row => row.workerDispatch)!.workerDispatch!;
  historical.route = { engine: "claude-agent-acp", model: "sonnet", modelLabel: "Archived Sonnet", effort: "low" };
  historical.roleLabel = "Mobile + Data developer";
  service.workers.pop(); // The previous assignment has disappeared from the roster after the retry.
  const marker = { ...service.pages[1][0], historyId: "terminal", sequence: "7",
    workerDispatch: { workerId: historical.workerId, attemptId: historical.attemptId, updateOnly: true, terminalStatus: "failed" as const } };
  service.pages[1].push(marker, { ...marker, historyId: "different", sequence: "8",
    workerDispatch: { ...marker.workerDispatch, workerId: "another-assignment", terminalStatus: "completed" } });
  await mount(service);
  const [first, retry] = attempts();
  expect(attempts()).toHaveLength(2);
  expect(first.querySelector(".attempt-name")?.textContent).toBe("Mobile + Data developer");
  expect(first.querySelector(".attempt-state")?.textContent).toBe("Failed");
  expect(first.querySelector(".attempt-name")?.nextElementSibling?.textContent).toBe("Claude · Archived Sonnet, Low");
  expect(first.querySelector(".attempt-worker-link")).toBeNull();
  expect(retry.querySelector(".attempt-route")?.textContent).toBe("Codex · GPT-6.2 Astra, High");
  expect(retry.querySelector(".attempt-route")?.nextElementSibling?.textContent).toBe("Working");
});

it("omits an unconfirmed historical route even when the roster has one for the same worker", async () => {
  const service = attemptMachine();
  delete service.pages[0].find(row => row.workerDispatch)!.workerDispatch!.route;
  const retryDispatch = service.pages[1].find(row => row.workerDispatch)!.workerDispatch!;
  retryDispatch.route = { ...retryDispatch.route!, effort: "" };
  await mount(service);
  const [first, retry] = attempts();
  expect(first.querySelector(".attempt-worker-link")?.nextElementSibling?.classList.contains("attempt-state")).toBe(true);
  expect(first.querySelector(".attempt-route")).toBeNull();
  expect(retry.querySelector(".attempt-route")?.textContent).toBe("Codex · GPT-6.2 Astra");
});

it("shows a historical interruption and its recorded reason separately from the active retry", async () => {
  const service = attemptMachine(true);
  const historical = service.pages[0].find(row => row.workerDispatch)!.workerDispatch!;
  historical.terminalStatus = "interrupted";
  historical.terminalReason = "native_service_stopped";
  service.workers.pop();
  await mount(service);
  const [first, retry] = attempts();
  expect(first.querySelector(".attempt-state")?.textContent).toBe("Interrupted");
  expect(retry.querySelector(".attempt-state")?.textContent).toBe("Working");
  first.querySelector<HTMLButtonElement>(".attempt-toggle")!.click(); await wait();
  expect(first.textContent).toContain("The workspace service stopped");
  expect(retry.textContent).not.toContain("The workspace service stopped");
});
