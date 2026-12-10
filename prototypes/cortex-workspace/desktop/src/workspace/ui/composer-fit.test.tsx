import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { render } from "solid-js/web";
import { WORKSPACE_CASES } from "../adapter/fixtures";
import { WORKSPACE_SESSION_WORKERS as W } from "../adapter/session-fixture";
import Workspace from "./index";

// Vitest empties CSS imports, so the stylesheets are read from disk. The specifier stays a variable because the project has no Node types.
const fs = "node:fs";
const { readFileSync } = await import(/* @vite-ignore */ fs);
const read = (path: string): string => readFileSync(new URL(path, import.meta.url).pathname.replace("/@fs", ""), "utf8");
const css = read("../../../../../../packages/workspace-ui/src/mockup-styles.css");

// jsdom has no layout, so this pins the structure and the rules the layout rests on.
// The real measurement, in a browser, is composer-fit.measure.mjs.
const LOCAL = "mock-machine-00000";
const task = (id: string) => `/m/${LOCAL}/t/${id}`;
const SESSION = task(WORKSPACE_CASES.session);

let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); history.replaceState(null, "", "/"); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });
async function mount(path: string) {
  history.replaceState(null, "", path);
  const root = document.createElement("div");
  document.body.append(root);
  dispose = render(() => <Workspace autoplay={false} />, root);
  await new Promise(r => setTimeout(r, 0));
}
const all = <T extends HTMLElement = HTMLElement>(selector: string) => [...document.querySelectorAll<T>(selector)];
const bars = () => all(".composer > .c-bar").filter(bar => !bar.closest("[hidden]"));

describe("composer bar", () => {
  const screens: [string, string][] = [
    ["a running task", SESSION], ["a result in review", task(WORKSPACE_CASES.review)], ["a paused task", task(WORKSPACE_CASES.paused)],
    ["a closed task", task(WORKSPACE_CASES.closedAsIs)], ["a new task", `/m/${LOCAL}/new`], ["a worker", `${SESSION}/workers/${W.backend}/live`],
  ];
  it.each(screens)("keeps composer tools and send actions outside the shrinking route group on %s", async (_, path) => {
    await mount(path);
    all<HTMLButtonElement>(".mc-fold button").forEach(button => button.click());
    expect(bars().length).toBeGreaterThan(0);
    for (const bar of bars()) {
      const end = bar.querySelector(":scope > .c-end")!;
      expect(end, "right-hand group").toBeTruthy();
      expect(bar.querySelector(':scope > .mc-tools [aria-label="Voice input"]'), "mic").toBeTruthy();
      for (const action of bar.querySelectorAll(".mc-send")) expect(end.contains(action)).toBe(true);
      expect(bar.querySelector(":scope > .grow"), "no spacer left to squeeze").toBeNull();
      for (const sel of bar.querySelectorAll(".sel")) {
        if (sel.getAttribute("aria-label")?.startsWith("Delivery:")) expect(end.contains(sel)).toBe(true);
        else expect(sel.closest(".c-route"), "route selector sits in the shrinking group").toBeTruthy();
      }
    }
  });

  it("orders the selectors by what stays longest, and an icon-only selector still names its value", async () => {
    await mount(SESSION);
    all<HTMLButtonElement>(".mc-fold button").forEach(button => button.click());
    const sels = all(".task-conversation .dock .composer .c-route > .sel");
    expect(sels.map(s => s.getAttribute("aria-label")!.split(":")[0])).toEqual(["Coordinator model", "Reasoning effort"]);
    for (const sel of sels) {
      const label = sel.querySelector(".sel-t")!.textContent!;
      expect(sel.getAttribute("aria-label")).toContain(label);
      expect(label).toBeTruthy();
    }
    const settings = document.querySelector(".task-conversation .c-route > .c-set");
    expect(settings?.getAttribute("aria-label")).toMatch(/Settings\. Access mode: .+, Message language: .+/);
    const menu = document.getElementById(settings!.getAttribute("popovertarget")!);
    expect(menu?.textContent).toMatch(/Access mode.+Message language/);
  });

  it("keeps bounded, wrapping groups so the route controls give up space before actions clip", () => {
    const rule = (name: string) => new RegExp(`^${name} \\{(.*)\\}$`, "m").exec(css)![1];
    expect(rule("\\.c-bar")).toContain("flex-wrap: wrap");
    expect(rule("\\.c-bar")).not.toMatch(/(^|[^-])height:|overflow/);
    expect(rule("\\.c-end")).toContain("max-width: 100%");
    expect(rule("\\.c-end")).not.toContain("overflow");
    expect(rule("\\.c-route")).toContain("min-width: 0");
  });
});

describe("figures with no data", () => {
  const placeholder = /(^|\s)[—–-](\s|$)|unavailable/i;
  it.each([["closed", WORKSPACE_CASES.closedAsIs], ["paused", WORKSPACE_CASES.paused], ["stopping", WORKSPACE_CASES.stopping], ["offline", WORKSPACE_CASES.offline]])(
    "a %s task without reported figures omits them from Work details", async (_, id) => {
      await mount(`${task(id)}/workers`);
      const details = document.querySelector(".work-dock:not([hidden]) .work-dock-overview");
      expect(details).toBeTruthy();
      expect(details?.querySelector(".meter")).toBeNull();
      expect(details?.textContent).not.toMatch(/Context|Task tokens|Plan \d+%/);
      for (const el of all(".work-dock-overview dd")) expect(el.textContent).not.toMatch(placeholder);
    });

  it("shows recorded context and token use in Work details", async () => {
    await mount(`${SESSION}/workers`);
    const details = document.querySelector(".work-dock:not([hidden]) .work-dock-overview");
    expect(details?.textContent).toContain("41%");
    expect(details?.textContent).toContain("182k");
  });

  it("leaves unreported figures out of a worker's expanded details", async () => {
    await mount(`${SESSION}/workers/${W.migration}`);
    document.querySelector<HTMLButtonElement>(".work-dock .ws-head-toggle")!.click();
    expect(document.querySelector(".work-dock .ws-head-body")!.textContent).not.toMatch(/Unavailable|Context|Usage/);
  });
});
