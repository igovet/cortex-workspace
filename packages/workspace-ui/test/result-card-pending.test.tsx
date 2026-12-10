import { render } from "solid-js/web";
import { createRoot } from "solid-js";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { emptyConfig, emptyWorkspace, LOCAL_MACHINE_ID, type Check, type ProjectFacts, type WorkspaceState } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { createRealPort } from "../src/port/real";
import { createWorkspaceStore } from "../src/store";
import { capabilitiesWire, flush, projection, scriptedPort, scriptedTransport, wireTask, withTask } from "./support";

/**
 * Owner report 2026-11-17: a task finished and went to review, and its page showed only the conversation for about half a
 * minute before the result card, its checks and its controls appeared. The card comes from the first facts read; what the
 * machine is still checking against the project is pending in place, with Accept off until it is known.
 */
let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
const CHECKING = "Checking the result against the project…";
const passed: Check = { name: "npm test", detail: "", outcome: "passed", source: "runtime", command: ["npm", "test"], rerunnable: true };
const result = { version: 1, digest: null as unknown as string, summary: "Wrote the HTTPS setup.", checks: [passed], acceptanceAvailable: false };

it.each([false, true])("a result in review stays pending until the same card settles (check-only preview: %s)", async preview => {
  const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={s.port} />, root);
  await settle();
  const state: WorkspaceState = withTask(emptyWorkspace(), "HTTPS");
  state.machines[0].connection = "connected";
  // Review may come from a newer board than the check-only facts.
  const pending = preview ? "Waiting for Cortex to finish this result…" : CHECKING;
  Object.assign(state.tasks[0], { status: "review", executionId: "e",
    workspaceDigest: preview ? "observed-later" : null,
    result: preview ? { ...result, checks: [{ ...passed, outcome: "failed" } as Check], digest: "check-receipt", summary: "Native host command observations; owner reruns do not certify completion." } : result,
    reviewActions: { accept: false, pending: true, reason: pending, unblockAction: preview ? "wait" : null } });
  s.emit(projection("1", state)); await settle();
  const card = document.querySelector(".rcard");
  expect(card?.textContent).toContain("Result v1");
  expect(card?.textContent).toContain(preview ? "Native host command observations" : "Wrote the HTTPS setup.");
  expect(card?.textContent).not.toMatch(/Result evidence is unavailable|Stale result|Close as is/);
  const accept = () => [...document.querySelectorAll<HTMLButtonElement>(".rcard button")].find(b => b.textContent === "Accept v1");
  expect(accept()?.getAttribute("aria-disabled")).toBe("true");
  const strip = document.querySelector(".rcard .rv-why");
  expect(strip?.textContent).toContain(pending);
  // Nothing is offered while it is checked: no request for a new result, no check to run.
  expect(strip?.querySelector("button")).toBeNull();
  // Neither the card nor the Changes header offers a settled-result action while the result is pending.
  const labels = [...document.querySelectorAll<HTMLElement>("button")].map(b => `${b.textContent} ${b.getAttribute("aria-label") ?? ""}`).join("|");
  expect(labels).not.toMatch(/Request changes|Rerun/);
  // The settled facts arrive: the same card element, now acceptable.
  const facts: ProjectFacts = { projectId: "p", openBranch: "main", defaultBranch: "main", repo: null, workers: [], reviews: [], sprints: [],
    overlays: { t: { workspaceDigest: "d1", result: { ...result, digest: "d1", acceptanceAvailable: true }, reviewActions: { accept: true, reason: null, unblockAction: null } } as ProjectFacts["overlays"][string] } };
  s.emit({ kind: "facts", facts }); await settle();
  expect(document.querySelector(".rcard")).toBe(card);
  expect(card?.textContent).toContain("Wrote the HTTPS setup.");
  expect(accept()?.getAttribute("aria-disabled")).toBeNull();
  expect(document.querySelector(".rcard .rv-why")).toBeNull();
});

it("Changes offers no repair or rerun while the result is pending, and offers them again once failed-check facts settle", async () => {
  const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t/changes`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={s.port} />, root);
  await settle();
  const failed: Check = { ...passed, outcome: "failed" };
  const state: WorkspaceState = withTask(emptyWorkspace(), "HTTPS");
  state.machines[0].connection = "connected";
  Object.assign(state.tasks[0], { status: "review", executionId: "e", workspaceDigest: "observed-later",
    result: { ...result, checks: [failed], digest: "check-receipt", summary: "Native host command observations; owner reruns do not certify completion." },
    reviewActions: { accept: false, pending: true, reason: "Waiting for Cortex to finish this result…", unblockAction: "wait" } });
  s.emit(projection("1", state)); await settle();
  const labels = () => [...document.querySelectorAll<HTMLElement>("button")].map(b => `${b.textContent} ${b.getAttribute("aria-label") ?? ""}`).join("|");
  expect(labels()).not.toMatch(/Request changes|Ask to fix|Rerun/);
  const facts: ProjectFacts = { projectId: "p", openBranch: "main", defaultBranch: "main", repo: null, workers: [], reviews: [], sprints: [],
    overlays: { t: { workspaceDigest: "d1", result: { ...result, checks: [failed], digest: "d1", acceptanceAvailable: false }, reviewActions: { accept: false, reason: null, unblockAction: null } } as ProjectFacts["overlays"][string] } };
  s.emit({ kind: "facts", facts }); await settle();
  expect(labels()).toMatch(/Ask to fix/);
  expect(labels()).toMatch(/Rerun/);
});

it.each([false, true])("only deferred observations start an immediate settling read (waiting for runtime: %s)", async wait => {
  let deferred = 0, settled = 0;
  const item = wireTask({ taskId: "t", title: "HTTPS", titleAvailability: "available", version: "2", phase: "result", executionId: "e", runtimeState: "COMPLETED", executionState: "completed" });
  const overlay = (pending: boolean) => ({ status: "review", result: { ...result, digest: pending ? null : "d1", acceptanceAvailable: !pending },
    workspaceDigest: pending ? null : "d1", reviewActions: pending ? { accept: false, pending: true, reason: CHECKING, unblockAction: wait ? "wait" : null } : { accept: true, reason: null, unblockAction: null } });
  const t = scriptedTransport({
    "service.capabilities": () => ({ methods: ["native.query", "native.board", "machine.call"], machine: true }),
    "projects.list": () => [{ projectId: "p", displayName: "P", canonicalRoot: "/p", activation: {} }],
    "capabilities.get": () => capabilitiesWire(["capabilities.get", "project.snapshot", "tasks.create", "tasks.start"]),
    "native.board": () => ({ protocol: { major: 2, mapping: 2 }, projectId: "p", generation: "g", version: "2", highWatermark: "3", data: { type: "board", value: { items: [item], nextCursor: null, highWatermark: "3" } } }),
    "machine.call": raw => {
      const { op, params } = raw as { op: string; params?: { defer?: boolean } };
      if (op === "overview") return { ok: true, result: { name: "This machine" } };
      if (op === "project.config.read") return { ok: true, result: { value: {}, tokens: {} } };
      if (op === "config.read") return { ok: true, result: { config: emptyConfig(), connections: [], tokens: {} } };
      if (op === "repo.snapshot") return { ok: true, result: null };
      // The board read carries the saved record only, never the result.
      if (op === "product.board") return { ok: true, result: { hasGit: true, tasks: { t: { status: "review" } }, sprints: [] } };
      // The scripted transport answers `product.facts` from this product read and the worker rows.
      if (op === "product.read") {
        const pending = params?.defer === true;
        if (pending) deferred++; else settled++;
        return { ok: true, result: { hasGit: true, tasks: { t: overlay(pending) }, sprints: [] } };
      }
      return { ok: true, result: op === "workers" ? [] : { hasGit: true, tasks: {}, sprints: [] } };
    },
  });
  const store = createRoot(d => { dispose = d; return createWorkspaceStore(createRealPort({ transport: t.transport, actorId: "owner", registry: true, streamFactsMs: 60_000 })); });
  store.interest("p", "facts", "t");
  const review = () => store.state().tasks.find(x => x.id === "t")?.reviewActions;
  if (wait) {
    await vi.waitFor(() => expect(review()?.unblockAction).toBe("wait"));
    await new Promise(resolve => setTimeout(resolve, 300));
    expect(settled).toBe(0);
    expect(review()?.accept).toBe(false);
    return;
  }
  await vi.waitFor(() => expect(review()?.accept).toBe(true));
  // Each read that came pending is followed by at most one settling read, and once settled nothing reads again on its own.
  expect(deferred).toBeGreaterThan(0);
  expect(settled).toBeGreaterThan(0);
  expect(settled).toBeLessThanOrEqual(deferred);
  const quiet = [deferred, settled];
  await new Promise(resolve => setTimeout(resolve, 300));
  expect([deferred, settled]).toEqual(quiet);
  expect(store.state().tasks.find(x => x.id === "t")?.result?.summary).toBe("Wrote the HTTPS setup.");
});

it("shows open obligations and puts reported criteria and passed checks behind disclosures", async () => {
  const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={s.port} />, root);
  await settle();
  const state = withTask(emptyWorkspace(), "Device checks");
  state.machines[0].connection = "connected";
  Object.assign(state.tasks[0], { status: "ready_to_merge", executionId: "e", workspaceDigest: "d1",
    acceptance: { version: 1, digest: "d1", automatic: true, open: { failed: 0, not_run: 0, unverified: 0 } },
    result: { ...result, digest: "d1", summary: "Build 47 delivered", checks: [passed],
      originalGoal: "Measure performance on iOS and Android.",
      warnings: ["The reviewer runs on the same model as the work it reviews.", "The runtime's own verification of this version passed. 1 self-reported check it does not cover is shown for information and does not block acceptance:", "Reviewer check “Android speed and memory”: measurements were not run.", "Independent blocking warning"],
      criteria: [
        { id: "phone", statement: "Verify iPhone 11 Pro Max", status: "reported_done", evidence: "Owner confirmed build 47" },
        { id: "ios", statement: "Measure iOS devices with 6 GB or more", status: "open" },
        { id: "retired", statement: "Measure the retired device", status: "owner_closed" },
      ],
      openChecks: [{ name: "Android speed and memory", detail: "measurements were not run" }] } });
  s.emit(projection("1", state)); await settle();
  const card = root.querySelector(".rcard");
  expect(card?.textContent).toContain("accepted automatically");
  expect(card?.querySelector('[aria-label="Original request"]')).toBeNull();
  expect(card?.textContent).not.toContain("Measure performance on iOS and Android");
  const openCriteria = card?.querySelector('[aria-label="Open criteria"]')?.textContent;
  expect(openCriteria).toContain("Measure iOS devices with 6 GB or more");
  expect(openCriteria).toContain("Still open or unassessed");
  expect(openCriteria).not.toContain("Verify iPhone 11 Pro Max");
  const closedCriteria = [...card!.querySelectorAll("details")].find(detail => detail.querySelector("summary")?.textContent?.includes("Reported and closed criteria"));
  expect(closedCriteria?.open).toBe(false);
  expect(closedCriteria?.textContent).toContain("Verify iPhone 11 Pro Max");
  expect(closedCriteria?.textContent).toContain("Reported done");
  expect(closedCriteria?.textContent).toContain("Owner confirmed build 47");
  expect(closedCriteria?.textContent).toContain("Closed as is by owner, unfinished");
  const checks = [...card!.querySelectorAll("details")].find(detail => detail.querySelector("summary")?.textContent?.includes("Passed checks"));
  expect(checks?.open).toBe(false);
  expect(checks?.textContent).toContain(passed.name);
  const reviewNote = [...card!.querySelectorAll("details")].find(detail => detail.querySelector("summary")?.textContent === "Verification notes");
  expect(reviewNote?.open).toBe(false);
  expect(reviewNote?.textContent).toContain("The reviewer runs on the same model");
  expect(card?.querySelector('[aria-label="Remaining checks and limitations"]')?.textContent).toContain("Android speed and memory");
  expect(card?.textContent?.match(/measurements were not run/g)).toHaveLength(1);
  expect(card?.querySelector('[aria-label="Remaining checks and limitations"]')?.textContent).toContain("Reviewer check.");
  expect(card?.querySelector(".st-warn")?.textContent).toContain("Independent blocking warning");
});

it("shows only recorded failed-check handoffs and links the receiving task when available", async () => {
  const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={s.port} />, root);
  await settle();
  const state = withTask(emptyWorkspace(), "Transferred verification");
  state.machines[0].connection = "connected";
  Object.assign(state.tasks[0], { status: "done", executionId: "e", workspaceDigest: "d1",
    result: { ...result, digest: "d1", summary: "Completed work", checks: [passed], confirmedHandoffs: [
      { recipientTaskId: "other-task", recipientRuntimeTaskId: "runtime-other", argv: ["cargo", "test", "affected"] },
      { recipientTaskId: null, recipientRuntimeTaskId: "runtime-unregistered", argv: ["npm", "test"] },
    ] } });
  s.emit(projection("1", state)); await settle();
  const section = root.querySelector('[aria-label="Checks handed to another task"]');
  expect(section?.textContent).toContain("cargo test affected");
  expect(section?.textContent).toContain("The check failed and was handed to another task");
  expect(section?.textContent).toContain("Its outcome is not established here");
  expect(section?.querySelector("a")?.getAttribute("href")).toContain("other-task");
  expect(section?.textContent).toContain("runtime-unregistered");
  expect(section?.querySelectorAll("a")).toHaveLength(1);
  const updated = { ...state, tasks: state.tasks.map(task => ({ ...task, result: task.result ? { ...task.result, confirmedHandoffs: undefined } : null })) };
  s.emit(projection("2", updated)); await settle();
  expect(root.querySelector('[aria-label="Checks handed to another task"]')).toBeNull();
});


it("opens two independently titled report references from a result without navigating, and explains an unavailable report", async () => {
  const first = "r_612d9c365c9c", second = "r_32a0f4813e56", missing = "r_59161f227ca0";
  const titles: Record<string, string> = { [first]: "Device measurements", [second]: "Independent review" };
  const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
  const calls: string[][] = [];
  s.port.readReport = async (taskId, id, cursor, limit) => {
    expect(taskId).toBe("t");
    if (limit === 1) {
      if (!titles[id]) throw new Error(`Unavailable ${id}`);
      return { reportId: id, title: titles[id], sha256: "a".repeat(64), markdown: "#",
        totalCharacters: id === first ? 33 : 21, nextCursor: "metadata", partial: true };
    }
    calls.push([taskId, id, cursor ?? ""]);
    if (!titles[id]) throw new Error(`Unavailable ${id}`);
    const twoPages = id === first && !cursor;
    return { reportId: id, title: titles[id], sha256: (id === first ? "a" : "b").repeat(64),
      markdown: twoPages ? "# Measurement\n\n" : id === first ? "The tablet sample." : "Independent findings.",
      totalCharacters: id === first ? 33 : 21, nextCursor: twoPages ? "tail" : null, partial: twoPages };
  };
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={s.port} />, root);
  await settle();
  const state = withTask(emptyWorkspace(), "Device checks");
  state.machines[0].connection = "connected";
  Object.assign(state.tasks[0], { status: "ready_to_merge", executionId: "e", workspaceDigest: "d1",
    result: { ...result, digest: "d1", summary: `See ${first}. The peer assessment is \`${second}\`.`, checks: [],
      criteria: [{ id: "phone", statement: "Measure phone speed", status: "open", evidence: `Pending ${missing}` }],
      openChecks: [{ name: "Recheck radio", detail: `Evidence: ${second}` }] } });
  s.emit(projection("1", state)); await settle();
  const card = root.querySelector(".rcard")!;
  const link = (title: string, region: ParentNode = card) => [...region.querySelectorAll<HTMLAnchorElement>('a[aria-haspopup="dialog"]')].find(link => link.textContent === title)!;
  expect(card.textContent).not.toMatch(/r_[0-9a-f]{12}/);
  const route = location.href;
  const dialog = root.querySelector<HTMLDialogElement>('dialog[data-dialog="Worker report"]')!;
  const close = () => dialog.querySelector<HTMLButtonElement>('[aria-label="Close report"]')!.click();
  const a = link(titles[first]);
  a.click(); await settle();
  expect(dialog.textContent).toContain("The tablet sample.");
  expect(dialog.textContent).not.toContain("Independent findings.");
  expect(calls).toEqual([["t", first, ""], ["t", first, "tail"]]);
  close(); await settle();
  expect(document.activeElement).toBe(a);
  link(titles[second], card.querySelector('[aria-label="Remaining checks and limitations"]')!).click(); await settle();
  expect(dialog.textContent).toContain("Independent findings.");
  expect(calls.at(-1)).toEqual(["t", second, ""]);
  close(); await settle();
  link("Report", card.querySelector('[aria-label="Open criteria"]')!).click(); await settle();
  expect(dialog.querySelector('[role="alert"]')?.textContent).toContain("This report could not be opened.");
  expect(dialog.textContent).not.toContain(missing);
  expect(calls.at(-1)).toEqual(["t", missing, ""]);
  expect(location.href).toBe(route);
});
