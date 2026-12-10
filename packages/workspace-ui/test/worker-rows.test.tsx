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
import { waitingLineRepeatsDock } from "../src/session";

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
  expect([...teams].map(([head, list]) => [head, list.map(r => r.id)])).toEqual([["a", ["a", "b"]], ["f", ["f", "g", "h"]]]);
});

it("the waiting line is dropped only when the composer already names the working worker", () => {
  const model = (running: number) => ({ running: Array.from({ length: running }, () => ({})) }) as never;
  expect(waitingLineRepeatsDock(model(1), true)).toBe(true);
  expect(waitingLineRepeatsDock(model(1), false)).toBe(false);
  expect(waitingLineRepeatsDock(model(0), true)).toBe(false);
});

it("the worker row is one line that never wraps", () => {
  const css = readFileSync(join("src", "conversation.css"), "utf8");
  const rule = (selector: string) => css.match(new RegExp(selector.replace(/[.[\]]/g, "\\$&") + "\\s*\\{([^}]*)\\}"))?.[1] ?? "";
  expect(rule(".attempt-caption")).toMatch(/flex-wrap: nowrap/);
  expect(rule(".attempt-caption")).toMatch(/height: 34px/);
  expect(rule(".attempt-caption .attempt-state")).toMatch(/min-width: 9ch[^}]*white-space: nowrap[^}]*text-overflow: ellipsis/);
  expect(rule(".attempt-doing")).toMatch(/height: 18px[^}]*white-space: nowrap/);
  expect(css).not.toMatch(/\.attempt-(caption|state|route)[^{]*\{[^}]*overflow-wrap: anywhere/);
});
