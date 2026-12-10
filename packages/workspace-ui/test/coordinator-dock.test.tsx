import { readFileSync } from "node:fs";
import { join } from "node:path";
import { render } from "solid-js/web";
import { afterEach, expect, it } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID, type Message, type Worker, type WorkspaceState } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { flush, projection, scriptedPort, withTask } from "./support";

// The coordinator conversation's footer is one pinned surface: queued messages on top, then the one-line worker status with
// Plan and the team, then the field and its bar. Changing status, counts and queue rows never replace or move the field.
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; localStorage.clear(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
const worker = (patch: Partial<Worker> = {}): Worker => ({ id: "w", taskId: "t", executionId: "e", role: "frontend-dev", status: "working", lane: "execution", goal: "Build the page", now: null, waitsFor: null, scope: [],
  route: { model: "opus-5.5", effort: "high" }, attempt: null, elapsedMs: null, runningSince: null, context: null, usage: null, activity: [], result: null, ...patch } as Worker);
const queued = (id: string, text: string): Message => ({ id, taskId: "t", workerId: null, text, mode: "queue", delivery: "queued", at: 1, deliveredAt: null, failure: null } as Message);
function world(workers: Worker[], messages: Message[] = []): WorkspaceState {
  const state = withTask(emptyWorkspace(), "Dock task");
  state.machines[0].connection = "connected";
  state.tasks[0].status = "working"; state.tasks[0].process = "live";
  state.workers = workers;
  (state as { messages: Message[] }).messages = messages;
  const session = emptySession("t");
  session.timeline = [{ id: "c1", kind: "cortex", text: "Planning." }];
  state.sessions = [session];
  return state;
}
async function mount(state: WorkspaceState) {
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  return p;
}
const surface = () => document.querySelector<HTMLElement>(".task-panel > .dock .dock-surface");
const before = (a: Element, b: Element) => !!(a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING);

it("puts the queue, the worker status with Plan and team, and the field in one composer surface, in that order", async () => {
  await mount(world([worker({ now: "Editing the header" })], [queued("q1", "First queued"), queued("q2", "Second queued")]));
  const s = surface()!;
  expect(s).not.toBeNull();
  expect(s.matches(".composer.mc-chat")).toBe(true);
  expect(document.querySelectorAll(".task-panel > .dock .dock-surface")).toHaveLength(1);
  const queue = s.querySelector(".queue")!, team = document.querySelector(".task-panel > .dock .mc-status")!, field = s.querySelector(".mc-field")!, bar = s.querySelector(".c-bar")!;
  for (const part of [queue, field, bar]) expect(part).not.toBeNull();
  // The capsule stands above the card; inside the card the queue comes first, then the field and the bar.
  expect(s.contains(team)).toBe(false);
  expect(team.compareDocumentPosition(s) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(before(queue, field) && before(field, bar)).toBe(true);
  expect(queue.querySelectorAll(".qrow")).toHaveLength(2);
  // No floating duplicate status above the surface and no separate resolved-route line.
  expect(document.querySelectorAll(".task-panel > .dock .mc-status")).toHaveLength(1);
  expect(document.querySelector(".task-panel > .dock")!.textContent).not.toContain(" is using ");
});

it("keeps the same field, draft and focus while the worker summary, team count and queue change", async () => {
  const p = await mount(world([worker({ now: "Short" })]));
  const field = surface()!.querySelector<HTMLTextAreaElement>("textarea")!;
  field.focus();
  field.value = "my draft"; field.dispatchEvent(new Event("input", { bubbles: true }));
  field.setSelectionRange(3, 3);
  await settle();
  const long = "A very long worker summary ".repeat(40);
  const many = Array.from({ length: 30 }, (_, i) => worker({ id: `w${i}`, now: long }));
  p.emit(projection("2", world(many, Array.from({ length: 12 }, (_, i) => queued(`q${i}`, `Queued ${i} `.repeat(30))))));
  await settle();
  const after = surface()!.querySelector<HTMLTextAreaElement>("textarea")!;
  expect(after).toBe(field);
  expect(after.value).toBe("my draft");
  expect(document.activeElement).toBe(after);
  expect(after.selectionStart).toBe(3);
  // The full summary is the lead's tooltip (never a truncated row) and the lead opens the worker's whole activity.
  const lead = document.querySelector(".task-panel > .dock .mc-status-lead")!;
  expect(lead.getAttribute("data-tooltip")).toContain("A very long worker summary");
  expect(lead.getAttribute("aria-label")).toMatch(/Open its activity$/);
  expect(surface()!.querySelectorAll(".queue .qrow")).toHaveLength(12);
});

it("shows no native hover title anywhere in the dock", async () => {
  await mount(world([worker({ now: "Editing" })], [queued("q1", "Queued")]));
  expect(document.querySelector(".task-panel > .dock")!.querySelectorAll("[title]")).toHaveLength(0);
});

it("bounds the queue and keeps the status to one line in the stylesheet", () => {
  const css = readFileSync(join(__dirname, "..", "src", "conversation.css"), "utf8");
  expect(css).toMatch(/\.task-conversation \.dock \.queue \{[^}]*max-height: 148px;[^}]*overflow: hidden auto;/);
  const status = readFileSync(join(__dirname, "..", "src", "composer-status.css"), "utf8");
  expect(status).toMatch(/\.mc-status-pill \{[^}]*display: inline-flex;[^}]*align-items: center;[^}]*white-space: nowrap;/);
  expect(status).toMatch(/\.mc-status-words \{[^}]*text-overflow: ellipsis;[^}]*white-space: nowrap;/);
  expect(status).toMatch(/\.mc-status-lead \{[^}]*flex: 0 1 auto;[^}]*min-width: 0;/);
});

it("draws the approved composer: attach, voice and the model chip on the left, one primary button on the right, nothing between capsule and card", async () => {
  await mount(world([worker({ now: "Editing the header" })]));
  const s = surface()!;
  const bar = s.querySelector(".c-bar")!;
  const tools = [...bar.querySelectorAll(".mc-tools > .ib")];
  expect(tools.map(t => t.getAttribute("aria-label"))).toEqual(["Attach files", "Voice input"]);
  expect(tools.map(t => t.querySelector(".i")?.className)).toEqual([expect.stringContaining("i-clip"), expect.stringContaining("i-mic")]);
  expect(bar.querySelector(".c-route-combined > .sel")).not.toBeNull();
  expect(bar.querySelectorAll(".mc-send")).toHaveLength(1);
  expect(before(bar.querySelector(".mc-tools")!, bar.querySelector(".c-route")!)).toBe(true);
  expect(before(bar.querySelector(".c-route")!, bar.querySelector(".c-end")!)).toBe(true);
  // The capsule is a pill inside its wrapper, followed directly by the card: no stray element stands between them.
  const wrap = s.parentElement!.querySelector(".mc-status")!;
  expect(wrap.querySelector(":scope > .mc-status-pill")).not.toBeNull();
  expect(wrap.closest(".mc-status-slot")!.nextElementSibling).toBe(s);
  // A strip that has nothing to show is not drawn at all.
  for (const strip of s.querySelectorAll(".ws-atts, .micbar")) expect(strip.textContent).not.toBe("");
});

it("keeps the composer's own stylesheet to the approved sizes", () => {
  const css = readFileSync(join(__dirname, "..", "src", "composer.css"), "utf8");
  expect(css).toMatch(/\.composer\.mc\.mc-chat \{[^}]*padding: 12px 14px 10px;[^}]*border: 1px solid var\(--line-strong\)/);
  expect(css).toMatch(/\.mc-send \{[^}]*width: 32px; height: 32px;[^}]*border-radius: 50%/);
  expect(css).toMatch(/\.mc-tools \.i \{ width: 18px; height: 18px; \}/);
});
