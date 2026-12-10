// @vitest-environment jsdom
import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Workspace } from "../src";
import { createRealPort, OWNER_WATCH_GAP_MS } from "../src/port/real";
import { capabilitiesWire, flush, scriptedTransport } from "./support";

/** The machine's sudo prompts and owner actions are read when the machine says they changed, not on a short timer. */
let disposers: (() => void)[] = [];
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); history.replaceState(null, "", "/"); vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} }); });
afterEach(() => { for (const d of disposers.splice(0)) d(); document.body.innerHTML = ""; vi.unstubAllGlobals(); vi.useRealTimers(); });
const settle = async () => { for (let i = 0; i < 10; i++) await flush(); };

const PROMPT = {
  promptId: "a1b2c3", title: "Password for sudo", prompt: "[sudo] password for owner:", command: "sudo -A apt-get install make",
  cwd: "/home/owner/project", taskId: "t1", task: "Install", worker: "worker", projectId: "p1", projectName: "Cedar",
  openedAt: Date.now(), expiresAt: Date.now() + 600_000,
};
const ACTION = { projectId: "p1", projectName: "Cedar", taskId: "t1", task: "Publish", kind: "access", recheck: true, openedAt: Date.now(), checkedAt: null, lastStatus: "not_logged_in",
  actionId: "oa_gh1", service: "github", title: "Sign in to GitHub", detail: "The task needs the GitHub CLI signed in.", terminal: null, token: null };

function machine() {
  let prompts: unknown[] = [], actions: unknown[] = [];
  const s = scriptedTransport({
    "service.capabilities": () => ({ methods: ["projects.list", "askpass.list", "owner_actions.list"] }),
    "projects.list": () => [],
    "capabilities.get": () => capabilitiesWire([]),
    "askpass.list": () => ({ prompts, phoneAnswers: true }),
    "owner_actions.list": () => ({ actions, phoneTokens: true }),
  });
  return { ...s, set(next: { prompts?: unknown[]; actions?: unknown[] }) { prompts = next.prompts ?? prompts; actions = next.actions ?? actions; } };
}
const reads = (s: ReturnType<typeof machine>, operation: string) => s.calls.filter(c => c.operation === operation).length;
async function open(s: ReturnType<typeof machine>) {
  const root = document.createElement("div"); document.body.append(root);
  disposers.push(render(() => <Workspace port={createRealPort({ transport: s.transport, actorId: "peer", registry: true })} />, root));
  await settle();
}

describe("idle reads of the machine's owner lists", () => {
  it("reads sudo prompts and owner actions once on connect and not again while nothing changes", async () => {
    const s = machine();
    await open(s);
    const prompts = reads(s, "askpass.list"), actions = reads(s, "owner_actions.list");
    expect(prompts).toBeGreaterThanOrEqual(1);
    expect(actions).toBeGreaterThanOrEqual(1);
    // The old timers read every 2 s and every 5 s: more than one read each in this wait.
    await new Promise(resolve => setTimeout(resolve, 2_600));
    expect(reads(s, "askpass.list")).toBe(prompts);
    expect(reads(s, "owner_actions.list")).toBe(actions);
  });

  it("shows a sudo prompt when the machine says one opened", async () => {
    const s = machine();
    await open(s);
    expect(document.querySelector('[aria-label="Password for sudo"]')).toBeNull();
    s.set({ prompts: [PROMPT] });
    s.send({ type: "owner_state" });
    await settle();
    expect(document.querySelector('[aria-label="Password for sudo"]')).toBeTruthy();
  });

  it("shows an owner action when the machine says the list changed, and reads a burst of runtime events once", async () => {
    const s = machine();
    await open(s);
    await new Promise(resolve => setTimeout(resolve, OWNER_WATCH_GAP_MS + 100));
    const before = reads(s, "owner_actions.list");
    s.set({ actions: [ACTION] });
    for (let i = 0; i < 20; i++) s.send({ type: "invalidated", projectId: "p1", source: "runtime" });
    await settle();
    expect(reads(s, "owner_actions.list")).toBe(before + 1);
    expect(document.querySelector('[aria-label="Sign in to GitHub"]')).toBeTruthy();
  }, 10_000);
});
