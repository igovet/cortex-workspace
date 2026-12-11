// @vitest-environment jsdom
import { render } from "solid-js/web";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID, mapDecision } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { createRealPort } from "../src/port/real";
import { ANSWERED_CARD_HOLD_MS, listedOpen, withAnswered } from "../src/store";
import { capabilitiesWire, flush, projection, scriptedPort, scriptedTransport, withTask } from "./support";

let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); history.replaceState(null, "", "/"); vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} }); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.unstubAllGlobals(); vi.useRealTimers(); });
const settle = async () => { for (let i = 0; i < 10; i++) await flush(); };

const wire = (id: string) => ({ decisionId: id, kind: "permission", questionId: id, batchId: null, executionId: "e", acpSessionId: "s", scope: "a",
  prompt: "Owner decision: worker-backend-dev wants to read /home/o/a.txt", options: [{ optionId: "o1", label: "Allow once" }, { optionId: "o2", label: "Deny" }],
  version: "7", ownerEpoch: "1", requirementRevision: "0", status: "pending", allowedOperations: ["decisions.answer"], askedBy: "backend-dev",
  permission: { operation: "read", paths: ["/home/o/a.txt"], reason: "outside_project", reasonText: "it reads outside the project", access: "guarded", rule: "outside_read" } });
const world = (...ids: string[]) => {
  const state = withTask(emptyWorkspace(), "Fixture task");
  state.machines[0].connection = "connected"; state.tasks[0].status = "needs_you"; state.tasks[0].process = "live";
  const session = emptySession("t");
  session.decisions = ids.map(id => mapDecision(wire(id) as never));
  session.timeline = session.decisions.map(d => ({ id: `e-${d.id}`, kind: "decision" as const, decisionId: d.id }));
  state.sessions = [session];
  return state;
};

it("withAnswered reads an acknowledged card as answered and leaves other cards and state identity alone", () => {
  const state = world("a", "b");
  expect(withAnswered(state, new Map())).toBe(state);
  expect(withAnswered(state, new Map([["zzz", { text: "x", at: 1 }]]))).toBe(state);
  const next = withAnswered(state, new Map([["a", { text: "Allowed once", at: 1 }]]));
  const [a, b] = next.sessions[0].decisions;
  expect(a.answer?.text).toBe("Allowed once");
  expect(b.answer).toBeNull();
  expect(next.sessions[0].decisions[1]).toBe(state.sessions[0].decisions[1]);
});

it("withAnswered settles an acknowledged question too and marks it sent; listedOpen reads the projection", () => {
  const state = world("a");
  state.sessions[0].decisions = [{ ...state.sessions[0].decisions[0], kind: "question", permission: undefined, workerId: "w" }];
  expect(listedOpen(state, "a")).toBe(true);
  const next = withAnswered(state, new Map([["a", { text: "Yes", at: 1 }]]));
  // The question form keeps its own answered state: the question is only marked sent, which takes it out of the open set.
  expect(next.sessions[0].decisions[0]).toMatchObject({ answer: null, sent: true });
  expect(withAnswered(next, new Map([["a", { text: "Yes", at: 1 }]]))).toBe(next);
  // A held batch answer is the batch's own state and is left alone.
  state.sessions[0].decisions[0] = { ...state.sessions[0].decisions[0], held: true };
  expect(withAnswered(state, new Map([["a", { text: "Yes", at: 1 }]]))).toBe(state);
});

it("an acknowledged answer stays answered past the hold while the projection still lists it open", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval"] });
  const settle = async () => { for (let i = 0; i < 10; i++) await vi.advanceTimersByTimeAsync(1); };
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", world("wd_1"))); await settle();
  const card = (id: string) => document.getElementById(`decision-${id}`);
  [...card("wd_1")!.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent === "Allow once")!.click(); await settle();
  p.receipt(); await settle();
  await vi.advanceTimersByTimeAsync(ANSWERED_CARD_HOLD_MS * 3); await settle();
  p.emit(projection("2", world("wd_1"))); await settle();
  expect(card("wd_1")).toBeNull();
});

it("an answered card stays answered when a stale or re-delivered projection lists it open again, and a new card is not covered", async () => {
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", world("wd_1"))); await settle();
  const card = (id: string) => document.getElementById(`decision-${id}`);
  [...card("wd_1")!.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent === "Allow once")!.click(); await settle();
  p.receipt(); await settle();
  expect(card("wd_1")).toBeNull();
  p.emit(projection("2", world("wd_1"))); await settle();
  p.emit(projection("3", world("wd_1"))); await settle();
  expect(card("wd_1")).toBeNull();
  p.emit(projection("4", world("wd_1", "wd_2"))); await settle();
  expect(card("wd_1")).toBeNull();
  expect(card("wd_2")).toBeTruthy();
  expect(ANSWERED_CARD_HOLD_MS).toBeGreaterThan(0);
});

// A card the service lists again after the owner settled it (a read that started before, or a late delivery) stays closed.
it("an owner action card the owner settled is not brought back by a read that still lists it", async () => {
  const action = { projectId: "p1", projectName: "Cedar", taskId: "t1", task: "Publish", kind: "access", recheck: true, openedAt: Date.now(), checkedAt: null, lastStatus: "not_logged_in",
    actionId: "oa_cx1", service: "codex", title: "Sign in to Codex", detail: "Codex is not signed in.", terminal: { command: "codex login", argv: ["codex", "login"] }, token: null };
  let listed = true;
  const s = scriptedTransport({
    "service.capabilities": () => ({ methods: ["projects.list", "owner_actions.list", "owner_actions.act"] }),
    "projects.list": () => [], "capabilities.get": () => capabilitiesWire([]),
    "owner_actions.list": () => ({ actions: [action], phoneTokens: true }),
    "owner_actions.act": () => { listed = false; return { outcome: "resolved", how: "dismissed" }; },
  });
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={createRealPort({ transport: s.transport, actorId: "peer", registry: true })} />, root);
  await settle();
  const card = () => document.querySelector<HTMLElement>('[role="dialog"][aria-label="Sign in to Codex"]');
  expect(card()).toBeTruthy();
  [...card()!.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.trim() === "Retry blocked work")!.click(); await settle();
  expect(listed).toBe(false);
  // The list keeps returning the card (a read that began before the answer, or a re-delivery): it does not come back.
  await settle();
  expect(card()).toBeNull();
});
