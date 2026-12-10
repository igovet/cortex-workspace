// @vitest-environment jsdom
import { render } from "solid-js/web";
import { afterEach, beforeEach, expect, it } from "vitest";
import { WsContext, type Ws } from "../src/ctx";
import { Updates } from "../src/maintenance";
import { Srow, Sw } from "../src/settings-kit";
import { flush } from "./support";

let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); document.body.innerHTML = ""; });
const settle = async () => { for (let i = 0; i < 6; i++) await flush(); };
const button = (label: string) => [...document.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent === label)!;
function mount(child: () => unknown, action: (op: string, p: Record<string, unknown>) => Promise<Record<string, unknown>> = async () => ({})) {
  const ws = { machine: () => ({ id: "local", name: "This machine" }), store: { mode: "real", machineAction: action, reload: async () => {}, pickFolder: async () => null }, demo: undefined } as unknown as Ws;
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <WsContext.Provider value={ws}>{child() as never}</WsContext.Provider>, root);
}

it("an unreadable update channel says so inside its row with a Retry that resolves it", async () => {
  let fail = true; const calls: string[] = [];
  mount(() => <Updates />, async (_op, p) => {
    calls.push(String(p.action));
    if (p.action === "update.status") { if (fail) throw new Error("down"); return { phase: "idle", current: "1.0.6", privilegePrompt: true }; }
    return {};
  });
  await settle();
  const row = document.querySelector(".srow")!;
  expect(row.querySelector('[role="alert"]')?.textContent).toBe("Update status is unavailable.");
  fail = false; button("Retry").click(); await settle();
  expect(document.querySelector('[role="alert"]')).toBeNull();
  expect(document.body.textContent).toContain("1.0.6");
  expect(calls.filter(a => a === "update.status")).toHaveLength(2);
});

it("a switch that is off for a reason leaves its control column and reads under the row description", async () => {
  mount(() => <div class="surface"><Srow t="Notifications" d="Notify me."><Sw label="Desktop notifications" checked={false} disabled="Needs the native app." onChange={() => {}} /></Srow></div>);
  await settle();
  const sw = document.querySelector<HTMLInputElement>('input[aria-label="Desktop notifications"]')!;
  expect(sw.getAttribute("data-why")).toBe("Needs the native app.");
  expect(document.querySelector(".srow > span:first-child .l-reason")?.textContent).toBe("Needs the native app.");
  expect(document.querySelector(".srow > .ctl .l-reason")).toBeNull();
  expect(document.querySelector(".ws-why")).toBeNull();
  expect(document.body.textContent?.split("Needs the native app.").length).toBe(2);
  expect(sw.closest(".ctl")).not.toBeNull();
});
