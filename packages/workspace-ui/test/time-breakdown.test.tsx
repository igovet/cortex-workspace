// @vitest-environment jsdom
import { createSignal } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, expect, it } from "vitest";
import type { Task, TimeBreakdown } from "@cortex/workspace-domain";
import { WsContext, type Ws } from "../src/ctx";
import { breakdownView, TimeBreakdownView } from "../src/time-breakdown";
import { draftTask } from "./support";

const M = 60_000;
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); document.body.innerHTML = ""; });
const breakdown = (over: Partial<TimeBreakdown> = {}): TimeBreakdown => ({
  wallMs: 100 * M, observedAt: 1_000_000, openCategory: null, truncated: false,
  categories: [{ key: "worker", ms: 40 * M, count: 3 }, { key: "coordinator", ms: 10 * M, count: 4 }, { key: "owner_wait", ms: 20 * M, count: 2 },
    { key: "paused_service", ms: 15 * M, count: 1 }, { key: "redo", ms: 10 * M, count: 1 }, { key: "idle", ms: 5 * M, count: 0 }],
  counts: { assignments: 5, reviewStarts: 2, retries: 1, refusals: 0, verificationFailures: 0 }, ...over });
const task = (b: TimeBreakdown): Task => ({ ...draftTask(), status: "working", spend: { workingMs: 0, workingSince: null, lastProgressAt: null, stalledSince: null,
  sessions: 0, turns: 0, reportedTurns: 0, tokens: null, engines: [], lastFailures: [], timeBreakdown: b } });

it("orders the parts, names who paused, and adds only the time since the read to the open category", () => {
  const v = breakdownView(breakdown(), 0)!;
  expect(v.rows.map(r => r.key)).toEqual(["coordinator", "worker", "owner_wait", "paused_service", "redo", "idle"]);
  expect(v.summary).toBe("1 h 40 min, 50% working");
  expect(v.rows.find(r => r.key === "worker")!.text).toBe("40 min · 3 attempts");
  expect(v.rows.find(r => r.key === "paused_service")!.label).toBe("Paused by the service");
  expect(v.rows.find(r => r.key === "idle")!.text).toBe("5 min");
  expect(v.counts).toBe("5 assignments · 2 review starts · 1 retry");
  const live = breakdownView(breakdown({ openCategory: "owner_wait" }), 1_000_000 + 10 * M)!;
  expect(live.wallMs).toBe(110 * M);
  expect(live.rows.find(r => r.key === "owner_wait")!.text).toBe("30 min · 2 questions");
  expect(breakdownView(undefined, 0)).toBeNull();
});

it("shows the time spent waiting for a heavy-command slot", () => {
  const b = breakdown();
  const v = breakdownView({ ...b, counts: { ...b.counts, capacityReasons: { heavy_command_slot: { count: 3, ms: 12 * M }, memory_headroom: { count: 1, ms: M } } } }, 0)!;
  expect(v.counts).toBe("5 assignments · 2 review starts · 1 retry · 3 waits for a heavy-command slot (12 min)");
});

it("renders the stacked bar and the list in Work details", () => {
  const [now] = createSignal(1_000_000);
  const ws = { store: { clock: now } } as unknown as Ws;
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <WsContext.Provider value={ws}><TimeBreakdownView task={task(breakdown({ truncated: true }))} /></WsContext.Provider>, root);
  expect(root.querySelectorAll(".ws-time-seg").length).toBe(6);
  expect(root.querySelectorAll(".ws-time-list li").length).toBe(6);
  expect(root.querySelector(".ws-time-bar")?.getAttribute("aria-label")).toContain("Workers working 40 min · 3 attempts");
  expect(root.textContent).toContain("Waiting for you");
  expect(root.textContent).toContain("Only the first recorded events");
});
