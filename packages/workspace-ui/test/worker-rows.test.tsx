import { render } from "solid-js/web";
import { createRoot, createSignal } from "solid-js";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Worker } from "@cortex/workspace-domain";
import { ActivityDisclosure } from "../src/conversation-attempt";
import { createPersisting, TRANSIENT_MS } from "../src/transient-face";
import { groupTeams } from "../src/team-runs";
import { transientWait, workerState } from "../src/session-model";
import { createSteady } from "../src/transient-face";
import { ConversationTeam } from "../src/conversation-attempt";
import { createOpenState } from "../src/feed";
import { WsContext as Ctx } from "../src/ctx";

beforeEach(() => { vi.useFakeTimers(); });
afterEach(() => { vi.useRealTimers(); document.body.replaceChildren(); });

const worker = (over: Partial<Worker>): Worker => ({ id: "w", taskId: "t", role: "implementation", status: "working", lane: "execution", goal: "", now: null,
  waitsFor: null, scope: [], attempt: { n: 1, of: 1 }, elapsedMs: 0, runningSince: null, context: null, usage: null, activity: [], result: null, ...over }) as Worker;

it("a passing wait shorter than the threshold never reaches the screen", () => {
  const { present, setPresent, shown, dispose } = createRoot(dispose => {
    const [present, setPresent] = createSignal(false);
    return { present, setPresent, shown: createPersisting(present), dispose };
  });
  const seen: boolean[] = [];
  setPresent(true); vi.advanceTimersByTime(TRANSIENT_MS - 1); seen.push(shown());
  setPresent(false); vi.advanceTimersByTime(5000); seen.push(shown());
  expect(seen).toEqual([false, false]);
  setPresent(true); vi.advanceTimersByTime(TRANSIENT_MS); expect(shown()).toBe(true);
  setPresent(false); expect(shown()).toBe(false);
  expect(present()).toBe(false);
  dispose();
});

it("a wait is a face only before the worker has finished", () => {
  expect(transientWait(worker({ waitLabel: "Waiting for an engine slot" }))?.tone).toBe("st-warn");
  expect(transientWait(worker({ status: "completed", waitLabel: "Waiting for an engine slot" }))).toBeUndefined();
  expect(workerState(worker({ waitLabel: "Waiting for an engine slot" }), true).label).toBe("Working");
});

it("swapping the state changes words and colour in place, inserting nothing", () => {
  const [status, setStatus] = createSignal("Working"), [tone, setTone] = createSignal("st-run");
  const el = document.createElement("div"); document.body.append(el);
  render(() => <ActivityDisclosure class="conversation-attempt" label="a" name="Code reviewer" route="Codex · 6.2 Sol, High" status={status()} tone={tone()} time="1m 0s" open={false} toggle={() => {}}><p /></ActivityDisclosure>, el);
  const caption = el.querySelector(".attempt-caption")!;
  const before = [...caption.children], chip = el.querySelector(".attempt-state")!;
  setStatus("Waiting for another engine to start"); setTone("st-warn");
  expect([...caption.children]).toEqual(before);
  expect(el.querySelector(".attempt-state")).toBe(chip);
  expect(chip.textContent).toBe("Waiting for another engine to start");
  expect(chip.getAttribute("data-tooltip")).toBe("Waiting for another engine to start");
  expect(chip.className).toContain("st-warn");
  expect(el.querySelector("[title]")).toBeNull();
});

it("workers dispatched back to back are one team; anything between ends it", () => {
  const rows = [{ id: "a", kind: "worker_attempt" }, { id: "b", kind: "worker_attempt" }, { id: "c", kind: "cortex" },
    { id: "d", kind: "worker_attempt" }, { id: "e", kind: "cortex" }, { id: "f", kind: "worker_attempt" }, { id: "g", kind: "worker_attempt" }, { id: "h", kind: "worker_attempt" }];
  const { shown, teams } = groupTeams(rows);
  expect(shown.map(r => r.id)).toEqual(["a", "c", "d", "e", "f"]);
  // A lone worker is a team of one, so the second worker adds a row instead of changing the presentation.
  expect([...teams].map(([head, list]) => [head, list.map(r => r.id)])).toEqual([["a", ["a", "b"]], ["d", ["d"]], ["f", ["f", "g", "h"]]]);
});

it("the worker row is one line that never wraps", () => {
  const css = readFileSync(join("src", "conversation.css"), "utf8");
  const rule = (selector: string) => css.match(new RegExp(selector.replace(/[.[\]]/g, "\\$&") + "\\s*\\{([^}]*)\\}"))?.[1] ?? "";
  expect(rule(".attempt-caption")).toMatch(/flex-wrap: nowrap/);
  expect(rule(".attempt-caption")).toMatch(/height: 34px/);
  expect(rule(".attempt-caption .attempt-state")).toMatch(/min-width: 9ch[^}]*white-space: nowrap[^}]*text-overflow: ellipsis/);
  expect(rule(".attempt-doing")).toMatch(/height: 18px[^}]*white-space: nowrap/);
  // The name never gives way before the route: it does not shrink, and the route shrinks faster than the state.
  expect(rule(".attempt-worker-link, .attempt-name")).toMatch(/flex: 0 0 auto/);
  const shrink = (selector: string) => Number(rule(selector).match(/flex: 0 (\d+)/)?.[1]);
  expect(shrink(".attempt-route")).toBeGreaterThan(shrink(".attempt-caption .attempt-state"));
  expect(css).not.toMatch(/\.attempt-(caption|state|route)[^{]*\{[^}]*overflow-wrap: anywhere/);
});

it("a status that flickers under the show delay is never rendered, and one shown stays its minimum", () => {
  const { set, shown, dispose } = createRoot(dispose => {
    const [v, set] = createSignal<string | undefined>(undefined);
    return { set, shown: createSteady(v), dispose };
  });
  const seen: (string | undefined)[] = [];
  set("Waiting"); vi.advanceTimersByTime(399); seen.push(shown());
  set(undefined); vi.advanceTimersByTime(5000); seen.push(shown());
  expect(seen).toEqual([undefined, undefined]);
  set("Waiting"); vi.advanceTimersByTime(400); expect(shown()).toBe("Waiting");
  vi.advanceTimersByTime(100); set(undefined);
  expect(shown()).toBe("Waiting");
  vi.advanceTimersByTime(499); expect(shown()).toBe("Waiting");
  vi.advanceTimersByTime(1); expect(shown()).toBeUndefined();
  dispose();
});

it("a value present at the start is drawn at once and a changed value replaces it at once", () => {
  const { set, shown, dispose } = createRoot(dispose => {
    const [v, set] = createSignal<string | undefined>("a");
    return { set, shown: createSteady(v), dispose };
  });
  expect(shown()).toBe("a");
  set("b"); expect(shown()).toBe("b");
  dispose();
});

it("a second worker joins the same card and row component; the card and the first row stay the same elements", () => {
  const row = (id: string) => ({ id, kind: "worker_attempt", workerId: id, attemptId: id + "1", roleLabel: "Worker " + id, at: 1 }) as never;
  const [rows, setRows] = createSignal([row("a")]);
  const el = document.createElement("div"); document.body.append(el);
  const ws = { route: () => "", store: {}, t: () => "" } as never;
  render(() => <Ctx.Provider value={ws}><ConversationTeam rows={rows()} worker={() => undefined} archived={() => false} machine="m" taskId="t" now={0} state={createOpenState()} /></Ctx.Provider>, el);
  const card = el.querySelector(".conversation-team")!, first = el.querySelector(".conversation-attempt")!;
  expect(card.querySelectorAll(".conversation-attempt").length).toBe(1);
  setRows([row("a"), row("b")]);
  expect(el.querySelector(".conversation-team")).toBe(card);
  const all = card.querySelectorAll(".conversation-attempt");
  expect(all.length).toBe(2);
  expect(all[0]).toBe(first);
  // An equal refresh (new objects, same data) keeps every node.
  setRows([row("a"), row("b")]);
  expect([...card.querySelectorAll(".conversation-attempt")]).toEqual([...all]);
});
