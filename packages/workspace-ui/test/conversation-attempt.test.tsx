import { render } from "solid-js/web";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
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

async function mount(service: ReturnType<typeof attemptMachine>, url = path) {
  history.replaceState(null, "", url);
  const el = document.createElement("div");
  document.body.append(el);
  dispose = render(() => <Workspace port={createRealPort({ transport: service.transport, actorId: "owner", registry: true })} />, el);
  await wait();
}
const attempts = () => [...document.querySelectorAll<HTMLElement>(".conversation-attempt")];

it("unmounts closed project rows without issuing a second board or detail read", async () => {
  const service = attemptMachine(false, true);
  await mount(service);
  const nav = document.querySelector<HTMLElement>(".sidebar")!;
  const toggle = nav.querySelector<HTMLButtonElement>(".proj-x")!;
  const list = () => nav.querySelector(".tasks");
  const openNodes = list()!.querySelectorAll("*").length;
  expect(openNodes).toBeGreaterThan(0);
  expect(list()!.textContent).toContain("Retry handling");
  const before = service.calls.length;
  const badges = [...nav.querySelectorAll(".sb-top .count")].map(node => node.textContent);
  toggle.click(); await wait();
  expect(toggle.getAttribute("aria-expanded")).toBe("false");
  expect(list()).toBeNull();
  expect(nav.querySelector(".proj")?.textContent).toContain("Sync");
  expect([...nav.querySelectorAll(".sb-top .count")].map(node => node.textContent)).toEqual(badges);
  toggle.click(); await wait();
  expect(toggle.getAttribute("aria-expanded")).toBe("true");
  expect(list()!.querySelectorAll("*")).toHaveLength(openNodes);
  expect(service.calls).toHaveLength(before);
  console.info("Sidebar fixture:", JSON.stringify({ openNodes, closedNodes: 0, requestsCausedByToggle: service.calls.length - before }));
});

it.each([false, true])("loads compact plan details only while open (compact: %s)", async compact => {
  const service = attemptMachine(false, compact);
  await mount(service);
  const menu = document.querySelector<HTMLElement>(".ws-plan-pop")!;
  const button = document.querySelector<HTMLButtonElement>(".ws-plan-fab")!;
  const reads = () => service.calls.filter(c => {
    const m = c.message as { op?: string; projectId?: string; params?: { planDetail?: boolean; taskId?: string } };
    return m.op === "workers" && m.params?.planDetail === true;
  });
  const toggle = (newState: string) => menu.dispatchEvent(Object.assign(new Event("beforetoggle"), { newState }));
  const detailSteps = () => menu.querySelectorAll(".ws-plan-pop-step").length;
  expect(button.getAttribute("aria-label")).toBe("Plan, 1 of 2 done");
  expect(detailSteps()).toBe(0);
  expect(reads()).toHaveLength(0);
  expect(service.calls.some(c => (c.message as {params?: {planSummaryOnly?: boolean}}).params?.planSummaryOnly)).toBe(true);
  expect(service.planFacts.length).toBeGreaterThan(0);
  expect(service.planFacts.every(nodes => nodes === (compact ? 0 : service.plan.nodes.length))).toBe(true);
  console.info("Plan first view:", JSON.stringify({
    compact, factsReads: service.planFacts.length, transferredPlanNodes: service.planFacts.reduce((sum, nodes) => sum + nodes, 0),
    closedMenuDescendants: menu.querySelectorAll("*").length, detailReads: reads().length,
  }));
  if (!compact) {
    toggle("open"); await wait();
    expect(detailSteps()).toBe(2);
    expect(reads()).toHaveLength(0);
    toggle("closed");
    expect(detailSteps()).toBe(0);
    return;
  }

  let release!: () => void;
  service.gate.plan = () => new Promise(resolve => { release = resolve; });
  toggle("open"); await wait();
  expect(menu.querySelector('[aria-busy="true"]')).not.toBeNull();
  expect(reads().map(c => c.message)).toEqual([{ op: "workers", projectId: "p", params: { taskId: "task-1", planDetail: true } }]);
  toggle("closed"); release(); await wait();
  expect(menu.querySelectorAll("*")).toHaveLength(0);

  service.gate.plan = async () => { throw new Error("Offline"); };
  toggle("open"); await wait();
  expect(menu.querySelector('[role="alert"]')?.textContent).toContain("Plan could not be loaded.");
  service.gate.plan = undefined;
  menu.querySelector("button")!.click(); await wait();
  expect(detailSteps()).toBe(2);
  expect(reads()).toHaveLength(3);
  toggle("closed");
  expect(detailSteps()).toBe(0);

  service.planSummary.done = 2;
  service.planSummary.version = ++service.plan.version;
  service.send({type: "refresh"});
  await vi.waitFor(() => expect(button.getAttribute("aria-label")).toBe("Plan, 2 of 2 done"), { timeout: 5000 });
  expect(reads()).toHaveLength(3);
  toggle("open"); await wait();
  expect(reads()).toHaveLength(4);
  expect(detailSteps()).toBe(2);
  service.plan.note = "Recheck the compatibility issue";
  service.planSummary.version = ++service.plan.version;
  service.send({type: "refresh"});
  await vi.waitFor(() => expect(menu.textContent).toContain("Recheck the compatibility issue"), { timeout: 5000 });
  expect(reads()).toHaveLength(5);
  console.info("Plan fixture:", JSON.stringify({
    closedDetailNodes: 0, openDetailNodes: menu.querySelectorAll("*").length,
    initialDetailRequests: 0, detailRequestsIncludingRetry: reads().length,
  }));
});

it("loads older plan changes on demand and retains previous changes when a page overlaps", async () => {
  const service = attemptMachine(false, true);
  const change = (id: number, reason: string) => ({ id, reason, removed: [], added: [] });
  service.plan.history = [change(10, "Latest change")];
  service.plan.historyMore = true;
  service.plan.historyCursor = 10;
  service.planHistory.set(10, { history: [change(10, "Duplicate entry")] });
  await mount(service);
  const menu = document.querySelector<HTMLElement>(".ws-plan-pop")!;
  menu.dispatchEvent(Object.assign(new Event("beforetoggle"), { newState: "open" }));
  await wait();
  const history = menu.querySelector<HTMLDetailsElement>(".ws-plan-history")!;
  const olderReads = () => service.calls.flatMap(call => {
    const cursor = (call.message as { params?: { historyCursor?: number } }).params?.historyCursor;
    return cursor === undefined ? [] : [cursor];
  });
  expect(history.textContent).not.toContain("Latest change");
  history.open = true;
  history.dispatchEvent(new Event("toggle"));
  await wait();
  expect(history.textContent).toContain("Latest change");
  expect(olderReads()).toEqual([]);
  const load = history.querySelector<HTMLButtonElement>(".ws-plan-history-more button")!;
  load.click(); await wait();
  expect(history.querySelector('[role="alert"]')?.textContent).toContain("Older changes could not be loaded.");
  expect(history.textContent).toContain("Latest change");
  expect(history.textContent).not.toContain("Duplicate entry");
  service.planHistory.set(10, { history: [change(8, "Earlier change")], historyMore: true, historyCursor: 8 });
  service.planHistory.set(8, { history: [change(2, "First change")] });
  load.click(); await wait();
  expect(history.textContent).toContain("Earlier change");
  expect(history.textContent).not.toContain("First change");
  load.click(); await wait();
  expect([...history.querySelectorAll(".ws-plan-changes strong")].map(el => el.textContent)).toEqual([
    "Latest change", "Earlier change", "First change",
  ]);
  expect(load.getAttribute("aria-disabled")).toBe("true");
  expect(history.querySelector(".l-reason")?.textContent).toBe("All changes shown");
  load.click(); await wait();
  expect(olderReads()).toEqual([10, 10, 8]);
});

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

it("requests worker and verification detail only while open, ignores a closed request, and retries", async () => {
  const service = attemptMachine(false, true);
  let resolve!: () => void, reject!: () => void;
  service.gate.read = () => new Promise<void>((yes, no) => { resolve = yes; reject = no; });
  await mount(service);
  const reads = () => service.calls.filter(call => call.operation === "machine.call" && (call.message as {op: string}).op === "workers");
  const row = attempts()[1];
  const toggle = row.querySelector<HTMLButtonElement>(".attempt-toggle")!;
  const verification = document.querySelector<HTMLElement>(".conversation-verification")!;
  expect(reads()).toHaveLength(0);
  expect(row.querySelector(".attempt-evidence")).toBeNull();
  expect(verification.textContent).toContain("2 commands recorded");
  expect(verification.textContent).not.toContain("npm run verify");
  toggle.click();
  expect(row.querySelector('[aria-busy="true"]')).not.toBeNull();
  toggle.click(); resolve(); await wait();
  expect(row.querySelector(".attempt-evidence")).toBeNull();
  toggle.click(); reject(); await wait();
  expect(row.querySelector('[role="alert"]')?.textContent).toContain("could not be loaded");
  row.querySelector<HTMLButtonElement>('[role="alert"] button')!.click();
  resolve(); await wait();
  expect(row.textContent).toContain("src/sync/retry.rs");
  row.querySelector<HTMLButtonElement>(".attempt-earlier")!.click(); resolve(); await wait();
  expect(row.textContent).toContain("tests/retry.rs");
  toggle.click();
  expect(row.querySelector(".attempt-evidence")).toBeNull();
  toggle.click(); resolve(); await wait();
  expect(row.textContent).toContain("src/sync/retry.rs");
  expect(row.textContent).not.toContain("tests/retry.rs");
  expect(reads()).toHaveLength(4); // re-expanding the unchanged attempt is served from the bounded cache
  const verify = verification.querySelector<HTMLButtonElement>(".attempt-toggle")!;
  verify.click();
  expect(verification.querySelector('[aria-busy="true"]')).not.toBeNull();
  resolve(); await wait();
  expect(verification.textContent).toContain("npm run verify");
  verify.click();
  expect(verification.querySelector(".attempt-evidence")).toBeNull();
  verify.click(); await wait();
  expect(verification.textContent).toContain("npm run verify");
  expect(reads()).toHaveLength(5);
  service.gate.read = undefined;
  row.querySelector<HTMLAnchorElement>(".attempt-worker-link")!.click(); await wait();
  expect(document.querySelector(".dock-worker-detail")?.textContent).toContain("Edited 1 file and ran 1 command");
});

it("shows a skeleton on expand, serves an unchanged re-expand from the cache, and reads again once the attempt changes", async () => {
  const service = attemptMachine(true, true);
  let resolve!: () => void;
  service.gate.read = () => new Promise<void>(yes => { resolve = yes; });
  await mount(service);
  const reads = () => service.calls.filter(call => call.operation === "machine.call" && (call.message as {op: string}).op === "workers");
  const row = attempts()[1];
  const toggle = row.querySelector<HTMLButtonElement>(".attempt-toggle")!;
  const nodes = () => document.getElementsByTagName("*").length;
  const collapsed = nodes();
  expect(reads()).toHaveLength(0);
  toggle.click();
  expect(row.querySelector('[aria-busy="true"]')).not.toBeNull();
  expect(row.textContent).not.toContain("src/sync/retry.rs");
  resolve(); await wait();
  expect(row.textContent).toContain("src/sync/retry.rs");
  const expandedNodes = nodes();
  expect(reads()).toHaveLength(1);
  toggle.click(); await wait();
  expect(row.querySelector(".attempt-evidence")).toBeNull();
  expect(nodes()).toBeLessThan(expandedNodes);
  expect(nodes() - collapsed).toBeLessThanOrEqual(5);
  console.info("Attempt expand:", JSON.stringify({ collapsedNodes: collapsed, expandedNodes, reads: reads().length }));
  service.gate.read = undefined;
  service.workers[0].status = "completed";
  toggle.click(); await wait();
  expect(row.textContent).toContain("src/sync/retry.rs");
  expect(reads().length).toBeGreaterThan(1);
});

it("refreshes only the expanded running worker and stops refreshing on collapse", async () => {
  const service = attemptMachine(true, true);
  await mount(service);
  const row = attempts()[1];
  const toggle = row.querySelector<HTMLButtonElement>(".attempt-toggle")!;
  vi.useFakeTimers({toFake: ["setInterval", "clearInterval"]});
  try {
    toggle.click(); await wait();
    expect(row.textContent).toContain("src/sync/retry.rs");
    service.workers[0].activity.push({sequence: 200, at: 110, kind: "edit", text: "Edited", code: "src/live-update.rs"});
    await vi.advanceTimersByTimeAsync(4000);
    expect(row.textContent).toContain("src/live-update.rs");
    toggle.click();
    const before = service.calls.length;
    await vi.advanceTimersByTimeAsync(8000);
    expect(service.calls).toHaveLength(before);
    expect(row.querySelector(".attempt-evidence")).toBeNull();
  } finally { vi.useRealTimers(); }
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
  expect(first.querySelector(".attempt-worker-link")?.textContent).toBe("Mobile + Data developer");
  expect(first.querySelector(".attempt-state")?.textContent).toBe("Failed");
  expect(first.querySelector(".attempt-worker-link")?.nextElementSibling?.textContent).toBe("Claude · Archived Sonnet, Low");
  expect(first.querySelector<HTMLAnchorElement>(".attempt-worker-link")?.pathname).toBe(path + "/workers/assignment-a");
  expect(retry.querySelector(".attempt-route")?.textContent).toBe("Codex · GPT-6.2 Astra, High");
  expect(retry.querySelector(".attempt-route")?.nextElementSibling?.textContent).toBe("Working");
});

it("opens the failed assignment from Conversation and the full directory after a same-role retry, including a direct refresh", async () => {
  const service = attemptMachine(true);
  const first = service.pages[0].find(row => row.workerDispatch)!.workerDispatch!;
  first.roleLabel = "Frontend + QA developer";
  first.terminalStatus = "failed";
  first.terminalReason = "native_service_stopped";
  service.workers[0].roleLabel = first.roleLabel;
  const earlier = service.workers.pop()!;
  const archived = { ...earlier, roleLabel: first.roleLabel, superseded: true as const, activity: [], result: {
    summary: "Stopped while testing validation", checks: [], blockerDetail: "The validation fixture is missing." } };
  service.archived.push(archived);
  await mount(service);
  const href = path + "/workers/assignment-a";
  const dock = () => document.querySelector<HTMLElement>(".dock-worker-detail")!;
  const check = () => {
    expect(location.pathname).toBe(href);
    expect(dock().dataset.workerId).toBe("assignment-a");
    expect(dock().textContent).toContain(first.roleLabel);
    expect(dock().textContent).toContain("The validation fixture is missing.");
    expect(dock().textContent).toContain("The workspace service stopped");
    expect(dock().textContent).not.toContain("Only visible inside the worker.");
  };
  attempts()[0].querySelector<HTMLAnchorElement>(".attempt-worker-link")!.click(); await wait(); check();
  dock().querySelector<HTMLButtonElement>(".dock-worker-back")!.click(); await wait();
  const tabs = [...document.querySelectorAll<HTMLAnchorElement>(".dock-worker-directory [role=tab]")];
  expect(tabs.map(tab => tab.dataset.worker)).toEqual(["assignment-b", "assignment-a"]);
  tabs[1].click(); await wait(); check();
  dispose!(); dispose = undefined; document.body.replaceChildren(); await mount(service, href); check();
  service.archived.length = 0;
  dispose!(); dispose = undefined; document.body.replaceChildren(); await mount(service, href);
  expect(dock().textContent).toContain("The workspace service stopped");
  expect(dock().textContent).toContain("Claude · Sonnet");
  expect(dock().textContent).toContain("No additional activity returned for this attempt.");
  expect(dock().textContent).not.toContain("Stopped while testing validation");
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
