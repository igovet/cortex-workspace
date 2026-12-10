import { readFileSync } from "node:fs";
import { render } from "solid-js/web";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ExternalJobWait } from "@cortex/workspace-domain";
import { ExternalWaitCard } from "../src/external-wait";
import { ago, faceOf, progress, span, until } from "../src/external-wait-model";

const T = 1_760_000_000_000;
const job = (patch: Partial<ExternalJobWait> = {}): ExternalJobWait => ({ runId: "contacts-web-161", open: true, state: "running", observedAt: T - 12_000, nextCheck: T + 2000, deadline: T + 480_000, ...patch });
let dispose: (() => void) | undefined;
const mount = (wait: ExternalJobWait) => { const root = document.createElement("div"); document.body.append(root); dispose = render(() => <ExternalWaitCard wait={wait} />, root); return root; };
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.useRealTimers(); });

describe("external job card", () => {
  it("formats relative times", () => {
    expect(span(12_400)).toBe("12s");
    expect(span(200_000)).toBe("3 min");
    expect(span(3_900_000)).toBe("1 h 5 min");
    expect(ago(T - 12_000, T)).toBe("12s ago");
    expect(ago(T - 1000, T)).toBe("just now");
    expect(until(T + 2000, T)).toBe("in 2s");
    expect(until(T - 1, T)).toBe("now");
  });
  it("derives each state", () => {
    expect(faceOf(job(), T).kind).toBe("running");
    expect(faceOf(job({ nextCheck: T - 1 }), T).kind).toBe("checking");
    expect(faceOf(job({ deadline: T - 1 }), T).kind).toBe("overdue");
    expect(faceOf(job({ open: false, state: "success" }), T).kind).toBe("finished");
    expect(faceOf(job({ open: false, state: "failure" }), T).kind).toBe("failed");
    expect(faceOf(job({ historical: true }), T).kind).toBe("historical");
    expect(progress(T, T + 100, T + 90)!.late).toBe(true);
    expect(progress(T, T + 100, T + 150)!.over).toBe(true);
    expect(progress(T, null, T)).toBeNull();
  });
  it("renders running with a pulse dot, relative times and a bar", () => {
    vi.useFakeTimers(); vi.setSystemTime(T);
    const root = mount(job());
    expect(root.querySelector(".xjob-dot.shimmer")).toBeTruthy();
    expect(root.textContent).toContain("Waiting for external job");
    expect(root.textContent).toContain("contacts-web-161");
    expect(root.textContent).toMatch(/Running\s*·\s*confirmed 12s ago\s*·\s*next check in 2s\s*·\s*deadline in 8 min/);
    expect(root.querySelector('[role="progressbar"]')).toBeTruthy();
    expect([...root.querySelectorAll("time")].every(t => t.hasAttribute("data-tooltip") && !t.hasAttribute("title"))).toBe(true);
    expect(root.querySelector("[title]")).toBeNull();
  });
  it("counts down each second, then shows checking, and warns in the last 15%", async () => {
    vi.useFakeTimers(); vi.setSystemTime(T);
    const root = mount(job());
    await vi.advanceTimersByTimeAsync(1000);
    expect(root.textContent).toContain("next check in 1s");
    await vi.advanceTimersByTimeAsync(1000);
    expect(root.querySelector(".spin")).toBeTruthy();
    expect(root.textContent).toContain("Checking external job");
    expect(root.querySelector("[data-late]")).toBeNull();
    await vi.advanceTimersByTimeAsync(420_000);
    expect(root.querySelector("[data-late]")).toBeTruthy();
  });
  it("turns overdue with danger wording", async () => {
    vi.useFakeTimers(); vi.setSystemTime(T);
    const root = mount(job({ deadline: T + 1000 }));
    await vi.advanceTimersByTimeAsync(61_000);
    expect(root.textContent).toContain("External job overdue");
    expect(root.textContent).toContain("overdue by 1 min");
    expect(root.querySelector("[data-over]")).toBeTruthy();
  });
  it("renders finished and failed without a clock or bar", async () => {
    vi.useFakeTimers(); vi.setSystemTime(T);
    const ok = mount(job({ open: false, state: "success", nextCheck: null }));
    expect(ok.textContent).toContain("External job finished");
    expect(ok.querySelector('[role="progressbar"]')).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
    dispose?.(); document.body.innerHTML = "";
    const bad = mount(job({ open: false, state: "failure", nextCheck: null }));
    expect(bad.textContent).toContain("External job failed");
    expect(bad.querySelector('[data-tone="bad"]')).toBeTruthy();
  });
  it("stops ticking while the window is hidden", async () => {
    vi.useFakeTimers(); vi.setSystemTime(T);
    const root = mount(job());
    Object.defineProperty(document, "hidden", { configurable: true, get: () => true });
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.advanceTimersByTimeAsync(0);
    expect(vi.getTimerCount()).toBe(0);
    const text = root.textContent;
    await vi.advanceTimersByTimeAsync(5000);
    expect(root.textContent).toBe(text);
    Object.defineProperty(document, "hidden", { configurable: true, get: () => false });
  });
  it("moves only transform and opacity and adds no looping animation of its own", () => {
    const css = readFileSync("src/external-wait.css", "utf8");
    expect(css).not.toMatch(/infinite/);
    expect(css).not.toMatch(/transition:[^;]*(width|height|left|top)/);
  });
});
