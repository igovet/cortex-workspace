// @vitest-environment jsdom
import { createRoot, createSignal } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, expect, it, vi } from "vitest";
import { mapCoordinatorResolution, type TaskSpend } from "@cortex/workspace-domain";
import { autoRouteFacts, autoRouteRows, escalationParts } from "../src/auto-route";
import { keepScroll } from "../src/keep-scroll";
import { Kv, kvStacks } from "../src/kv";
import { SpendMetrics, spendDetailRows, spendMetrics, spendRows } from "../src/task-spend";

/**
 * Run details and the other label and value rows of Work details: a short value stays on its label's line, a long one goes
 * under its label across the panel, and Spend's headline figures are tiles. The panel keeps the owner's scroll position while
 * live updates change its content.
 */
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.unstubAllGlobals(); });
const mount = (view: () => ReturnType<typeof Kv>) => { const root = document.createElement("div"); document.body.append(root); dispose = render(view, root); return root; };

const H = 3_600_000;
const spend = (over: Partial<TaskSpend> = {}): TaskSpend => ({ workingMs: 21 * H + 26 * 60_000, workingSince: null, lastProgressAt: null, stalledSince: null,
  sessions: 102, turns: 158, reportedTurns: 158, tokens: 152_600_000, lastFailures: ["review asked for changes on the merge path"],
  engines: [{ engine: "claude-agent-acp", model: "opus", modelLabel: "Opus", sessions: 102, turns: 158, reportedTurns: 158, tokens: 152_600_000 }], ...over });

it("keeps a short value beside its label and puts a long one under it", () => {
  const root = mount(() => <Kv rows={[["Turns", "158"], ["Resolved model", "Opus 4.7"],
    ["Settings profile", "infinity, from the global default"], ["Selection reason", "Performance investigation, changes across modules; a cheaper model suffices"],
    ["Path", "/home/owner/projects/example/.cortex/worktrees/task-with-a-long-name", true], ["Empty", ""]]} />);
  const rows = [...root.querySelectorAll<HTMLElement>("dl.kv.kv-split > .kv-row")];
  // Each row holds its own label and value; an empty value is left out.
  expect(rows.map(r => r.querySelector("dt")!.textContent)).toEqual(["Turns", "Resolved model", "Settings profile", "Selection reason", "Path"]);
  expect(rows.map(r => r.children.length)).toEqual([2, 2, 2, 2, 2]);
  expect(rows.map(r => r.hasAttribute("data-stack"))).toEqual([false, false, true, true, true]);
  // A code value keeps the mono face and names itself whole through data-whole (the shared tooltip and a press), since it is cut rather than wrapped; never a native title.
  const path = rows[4].querySelector("dd")!;
  expect(path.classList.contains("mono")).toBe(true);
  expect(path.getAttribute("data-whole")).toBe("/home/owner/projects/example/.cortex/worktrees/task-with-a-long-name");
  expect(path.hasAttribute("title")).toBe(false);
  expect(kvStacks("21 h 26 min")).toBe(false);
  expect(kvStacks("Frontier, target effort Extra high")).toBe(true);
});

it("moves a row between the two layouts when its value changes, without rebuilding it", () => {
  const [value, setValue] = createSignal("92%");
  const root = mount(() => <Kv rows={[["Classification confidence", value()]]} />);
  const row = root.querySelector<HTMLElement>(".kv-row")!;
  expect(row.hasAttribute("data-stack")).toBe(false);
  setValue("Rule-based, no model call, from the fast path rules");
  expect(root.querySelector(".kv-row")).toBe(row);
  expect(row.hasAttribute("data-stack")).toBe(true);
});

it("lists escalations as a moved route and a note, and leaves them out of the fact rows", () => {
  const r = mapCoordinatorResolution({ mode: "auto", strategy: "balanced", adaptiveEscalation: true,
    resolution: { source: "auto", strategy: "balanced", classification: { intent: "debugging", confidence: 0.9, reason_codes: [], origin: "llm" },
      difficulty: { tier: "frontier", target_effort: "xhigh", capped: false }, selection: { engine: "claude-agent-acp", model: "opus", effort: "xhigh", class: "frontier" } },
    escalations: [
      { kind: "effort", trigger: "fix_loop", reason: "Two fix rounds failed the same check.", from: { model: "opus", effort: "high" }, to: { model: "opus", effort: "xhigh" } },
      { kind: "model", requestedBy: "coordinator", from: { model: "sonnet", effort: "high" }, to: { model: "opus", effort: "high" } },
    ] })!;
  const model = (_engine: string | null, id: string) => id === "opus" ? "Opus" : id === "sonnet" ? "Sonnet" : id;
  expect(escalationParts(r.escalations[0], id => model(null, id))).toEqual({ route: "Opus High → Opus Extra high", note: "Effort · fix loop · Two fix rounds failed the same check." });
  expect(escalationParts(r.escalations[1], id => model(null, id))).toEqual({ route: "Sonnet High → Opus High", note: "Model · requested by the coordinator" });
  expect(autoRouteFacts(r, model).some(([label]) => label.startsWith("Escalation"))).toBe(false);
  expect(autoRouteRows(r, model).filter(([label]) => label.startsWith("Escalation")).map(([label]) => label)).toEqual(["Escalation 1", "Escalation 2"]);
});

it("draws Spend's headline figures as short tiles and the rest as rows", () => {
  expect(spendMetrics(spend())).toEqual([{ label: "Time working", value: "21 h 26 min" }, { label: "Sessions", value: "102" },
    { label: "Turns", value: "158" }, { label: "Tokens", value: "152.6M" }]);
  expect(spendMetrics(spend({ reportedTurns: 120 }))[3]).toEqual({ label: "Tokens", value: "152.6M", note: "Reported for 120 of 158 turns" });
  expect(spendMetrics(spend({ tokens: null }))[3]).toEqual({ label: "Tokens", value: "—", note: "Not reported" });
  expect(spendDetailRows(spend()).map(([label]) => label)).toEqual(["Claude · Opus", "Last attempts hit"]);
  // The plain rows still carry every figure, for a reader that wants them as text.
  expect(Object.fromEntries(spendRows(spend()))["Engine sessions"]).toBe("102");
  expect(spendMetrics(spend({ workingMs: 0, sessions: 0, turns: 0 }))).toEqual([]);
  const root = mount(() => <SpendMetrics metrics={spendMetrics(spend({ reportedTurns: 120 }))} />);
  const tiles = [...root.querySelectorAll(".ws-metrics > .ws-metric")];
  expect(tiles.map(t => t.querySelector("dt")!.textContent)).toEqual(["Time working", "Sessions", "Turns", "Tokens"]);
  expect(tiles.map(t => t.querySelector("dd")!.textContent)).toEqual(["21 h 26 min", "102", "158", "152.6M"]);
  expect(tiles[3].querySelector(".ws-metric-note")?.textContent).toBe("Reported for 120 of 158 turns");
});

it("updates the tiles in place as the working time ticks", () => {
  const [ms, setMs] = createSignal(60 * 60_000);
  const root = mount(() => <SpendMetrics metrics={spendMetrics(spend({ workingMs: ms() }))} />);
  const tile = root.querySelector(".ws-metric")!;
  setMs(61 * 60_000);
  expect(root.querySelector(".ws-metric")).toBe(tile);
  expect(tile.querySelector("dd")!.textContent).toBe("1 h 1 min");
});

it("keeps the owner's scroll position while the content is briefly shorter, and on a box drawn again", async () => {
  // jsdom has no layout: the box's scroll range is given by hand, and the resize observer is driven by the test.
  const observers: (() => void)[] = [];
  vi.stubGlobal("ResizeObserver", class { constructor(callback: () => void) { observers.push(callback); } observe() {} disconnect() {} });
  let content = 2000;
  const box = (() => {
    const el = document.createElement("section");
    Object.defineProperty(el, "clientHeight", { get: () => 500 });
    Object.defineProperty(el, "scrollHeight", { get: () => content });
    let top = 0;
    Object.defineProperty(el, "scrollTop", { get: () => top, set: (v: number) => { top = Math.max(0, Math.min(v, content - 500)); } });
    el.append(document.createElement("div"));
    return el;
  });
  const first = box();
  const stop = createRoot(off => { keepScroll(first, () => "task-a"); return off; });
  await Promise.resolve();
  first.scrollTop = 1500; first.dispatchEvent(new Event("scroll"));
  // A section waits for its next read: the content is shorter and the browser pulls the box up to its new end.
  content = 900; first.scrollTop = first.scrollTop; first.dispatchEvent(new Event("scroll"));
  expect(first.scrollTop).toBe(400);
  content = 2000; for (const tick of observers) tick();
  expect(first.scrollTop).toBe(1500);
  // The owner scrolls up: that is the new position, not a pull.
  first.scrollTop = 700; first.dispatchEvent(new Event("scroll"));
  content = 1000; first.scrollTop = first.scrollTop; first.dispatchEvent(new Event("scroll"));
  content = 2000; for (const tick of observers) tick();
  expect(first.scrollTop).toBe(700);
  stop();
  // The panel closed and opened again: the box drawn again starts where the owner was, not at the top.
  const again = box();
  const stopAgain = createRoot(off => { keepScroll(again, () => "task-a"); return off; });
  await Promise.resolve();
  expect(again.scrollTop).toBe(700);
  stopAgain();
  const other = box();
  const stopOther = createRoot(off => { keepScroll(other, () => "task-b"); return off; });
  await Promise.resolve();
  expect(other.scrollTop).toBe(0);
  stopOther();
});
