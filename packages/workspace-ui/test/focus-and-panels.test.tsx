import { render } from "solid-js/web";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID, type WorkspaceState } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import type { PhoneFrame, PhoneWorkspace } from "../src/ctx";
import { draftTask, flush, projection, scriptedPort } from "./support";

let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); history.replaceState(null, "", "/"); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.unstubAllGlobals(); });

const TASK = `/m/${LOCAL_MACHINE_ID}/t/t`;
const withTask = (): WorkspaceState => {
  const state = emptyWorkspace();
  state.machines[0].connection = "connected";
  state.projects.push({ id: "p", machineId: LOCAL_MACHINE_ID, name: "Cedar", repository: "/cedar", openBranch: "main", defaultBranch: "main" });
  state.projects.push({ ...state.projects[0], id: "q", name: "Quartz", repository: "/quartz" });
  state.tasks.push(draftTask(), { ...draftTask(), id: "other", projectId: "q", title: "Check Quartz" });
  return state;
};
async function open(path: string, shell?: PhoneFrame) {
  history.replaceState(null, "", path);
  const scripted = scriptedPort({ mode: "demo" }), root = document.createElement("div");
  document.body.append(root);
  dispose = render(() => <Workspace port={scripted.port} shell={shell} />, root);
  await flush(); await flush();
  scripted.emit(projection("1", withTask()));
  await flush(); await flush();
}
const toggle = (label: string) => document.querySelector<HTMLButtonElement>(`.panel-t[aria-label="${label}"]`);
const OTHER = `/m/${LOCAL_MACHINE_ID}/t/other`;
const PROJECT = `/m/${LOCAL_MACHINE_ID}/p/q/board`;
const BOARD = `/m/${LOCAL_MACHINE_ID}/board`;
const workPanel = () => document.getElementById(toggle("Work panel")!.getAttribute("aria-controls")!) as HTMLElement;
const visit = async (path: string) => {
  history.pushState(null, "", path);
  window.dispatchEvent(new PopStateEvent("popstate"));
  await flush(); await flush();
};
const keyDown = async (key: string, options: KeyboardEventInit = {}) => {
  document.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...options }));
  await flush();
};
const reload = async () => {
  dispose?.();
  document.body.innerHTML = "";
  await open(location.pathname + location.search);
};
const app = () => document.querySelector<HTMLElement>(".ws-app")!;
const keyboard = () => document.documentElement.hasAttribute("data-keyboard");

describe("panel toggles", () => {
  it("every panel has one, and each reports the panel's real state", async () => {
    await open(TASK);
    for (const label of ["Sidebar", "Terminal", "Work panel"]) {
      expect(document.querySelectorAll(`.panel-t[aria-label="${label}"]`)).toHaveLength(1);
    }
    expect(toggle("Sidebar")!.getAttribute("aria-pressed")).toBe("true");
    expect(app().dataset.sidebar).toBe("shown");
    const work = toggle("Work panel")!;
    const panel = document.getElementById(work.getAttribute("aria-controls")!)!;
    expect(work.getAttribute("aria-pressed")).toBe("false");
    expect(panel.hidden).toBe(true);
    work.click(); await flush();
    expect(work.getAttribute("aria-pressed")).toBe("true");
    expect(panel.hidden).toBe(false);
    work.click(); await flush();
    expect(panel.hidden).toBe(true);
  });

  it.each([BOARD, PROJECT])("previews a board card in the desktop workspace column at %s", async path => {
    vi.stubGlobal("matchMedia", () => Object.assign(new EventTarget(), { matches: false }));
    await open(path);
    const card = document.querySelector<HTMLElement>(".card-link")!;
    card.dispatchEvent(new KeyboardEvent("keydown", { key: " ", bubbles: true, cancelable: true }));
    await flush();
    expect(document.querySelector(".workspace > aside.inspector")?.textContent).toContain("Selected task");
    expect(app().dataset.overlay).toBe("closed");
    expect(document.querySelector(".ws-right-backdrop")).toBeNull();
    expect(document.querySelector("main")?.inert).toBeFalsy();
  });

  it("carries the choice between different projects and tasks, the board and reload", async () => {
    await open(TASK);
    toggle("Work panel")!.click();
    expect(workPanel().hidden).toBe(false);
    await visit(OTHER);
    expect(workPanel().id).toBe("task-work-panel-other");
    expect(workPanel().hidden).toBe(false);
    expect(document.getElementById("task-work-panel-t")).toBeNull();
    await visit(PROJECT);
    expect(toggle("Inspector")?.getAttribute("aria-pressed")).toBe("true");
    await visit(BOARD);
    await reload();
    expect(toggle("Inspector")?.getAttribute("aria-pressed")).toBe("true");

    await keyDown("b", { code: "KeyB", ctrlKey: true, altKey: true });
    expect(toggle("Inspector")?.getAttribute("aria-pressed")).toBe("false");
    await visit(TASK);
    expect(workPanel().hidden).toBe(true);
    await reload();
    expect(workPanel().hidden).toBe(true);
    await visit(PROJECT);
    expect(toggle("Inspector")?.getAttribute("aria-pressed")).toBe("false");
  });

  it.each(["workers/worker-1/live", "changes/diff", "code?file=src%2Fmain.rs&line=27"])(
    "opens an explicit task destination %s and restores the destination when toggled", async destination => {
      await open(TASK);
      toggle("Work panel")!.click();
      toggle("Work panel")!.click();
      const path = `${OTHER}/${destination}`;
      await visit(path);
      expect(workPanel().hidden).toBe(false);
      expect(location.pathname + location.search).toBe(path);

      await keyDown("Escape");
      expect(workPanel().hidden).toBe(true);
      await reload();
      expect(workPanel().hidden).toBe(true);
      expect(location.pathname + location.search).toBe(path);
      toggle("Work panel")!.click();
      expect(workPanel().hidden).toBe(false);
      expect(location.pathname + location.search).toBe(path);
      await visit(TASK);
      expect(workPanel().querySelector('[aria-current="page"]')?.textContent).toContain("Work details");
    },
  );

  it("keeps the choice across tabs and their Back and Forward history", async () => {
    await open(TASK);
    await visit(`${OTHER}/workers`);
    expect(workPanel().hidden).toBe(false);
    document.querySelector<HTMLButtonElement>('[aria-label="New tab"]')!.click();
    await visit(PROJECT);
    toggle("Inspector")!.click();
    document.querySelector<HTMLButtonElement>('[role="tab"]')!.click();
    expect(location.pathname).toBe(`${OTHER}/workers`);
    expect(workPanel().hidden).toBe(true);
    await keyDown("ArrowLeft", { altKey: true });
    expect(location.pathname).toBe(TASK);
    expect(workPanel().hidden).toBe(true);
    await keyDown("ArrowRight", { altKey: true });
    expect(location.pathname).toBe(`${OTHER}/workers`);
    expect(workPanel().hidden).toBe(true);
  });

  it("uses the same preference for the inspector and work panel palette actions", async () => {
    const palette = async (action: string) => {
      await keyDown("k", { ctrlKey: true });
      const field = document.querySelector<HTMLInputElement>("dialog[open] [role=combobox]")!;
      field.value = `> ${action}`;
      field.dispatchEvent(new Event("input", { bubbles: true }));
      const option = document.querySelector<HTMLElement>("dialog[open] [role=option]")!;
      expect(option.textContent).toContain(action);
      option.click();
      await flush();
    };
    await open(TASK);
    await palette("Show work panel");
    expect(workPanel().hidden).toBe(false);
    await visit(PROJECT);
    await palette("Hide inspector");
    await visit(TASK);
    expect(workPanel().hidden).toBe(true);
  });

  it("opens the phone inspector from a task and closes the shared panel with phone Back", async () => {
    vi.stubGlobal("matchMedia", (query: string) => Object.assign(new EventTarget(), { matches: query.includes("819.98") }));
    let workspace: PhoneWorkspace | null = null;
    await open(TASK, {
      kind: "phone",
      machine: () => ({ name: "Desktop", state: "connected", path: "direct", lastConnectedAt: null }),
      openMachines() {}, openSettings() {}, retry() {},
      attach: value => { workspace = value; },
    });
    const opener = toggle("Work panel")!;
    opener.click(); await flush();
    expect(document.querySelector<HTMLElement>(".task-conversation-column")?.inert).toBe(true);
    // The phone panel is a full-screen sheet, so no backdrop shows beside it: its own Back closes it and returns focus to the toggle.
    workPanel().querySelector<HTMLButtonElement>('.work-dock-top > [aria-label="Close work panel"]')!.click(); await flush();
    expect(workPanel().hidden).toBe(true);
    expect(document.activeElement).toBe(opener);
    opener.click(); await flush();
    document.querySelector<HTMLButtonElement>('[aria-label="Dismiss work panel"]')!.click(); await flush();
    expect(document.activeElement).toBe(opener);
    opener.click(); await flush();
    workPanel().querySelector<HTMLAnchorElement>('[href$="/code"]')!.click(); await flush();
    expect(workPanel().querySelector('[aria-current=page]')?.getAttribute("aria-label")).toBe("Code");
    await keyDown("Escape");
    expect(workPanel().hidden).toBe(true);
    expect(document.activeElement).toBe(opener);
    opener.click(); await flush();
    await visit(PROJECT);
    const details = () => document.querySelector<HTMLButtonElement>('.titlebar button[aria-label="Details"]')!;
    expect(details().getAttribute("aria-pressed")).toBe("true");
    expect(app().dataset.overlay).toBe("open");
    expect(document.querySelector("main")?.inert).toBe(true);
    document.querySelector<HTMLButtonElement>('[aria-label="Dismiss inspector"]')!.click(); await flush();
    expect(document.activeElement).toBe(details());
    details().click(); await flush();
    expect((workspace as PhoneWorkspace | null)?.back()).toBe(true);
    expect(location.pathname).toBe(PROJECT);
    expect(details().getAttribute("aria-pressed")).toBe("false");
    await visit(OTHER);
    expect(workPanel().hidden).toBe(true);
  });

  it("brings a collapsed panel back from the same icon", async () => {
    await open(TASK);
    for (const [label, attribute, shown, hidden] of [["Sidebar", "sidebar", "shown", "hidden"]] as const) {
      const start = toggle(label)!.getAttribute("aria-pressed");
      toggle(label)!.click(); await flush();
      expect(app().dataset[attribute]).toBe(hidden);
      expect(toggle(label)!.getAttribute("aria-pressed")).toBe(start === "true" ? "false" : "true");
      toggle(label)!.click(); await flush();
      expect(app().dataset[attribute]).toBe(shown);
      expect(toggle(label)!.getAttribute("aria-pressed")).toBe(start);
    }
  });

  it.each([TASK, `${TASK}/workers`])("has no intermediate worker pane toggle on %s", async path => {
    await open(path);
    expect(toggle("Worker pane")).toBeNull();
  });

  it("marks a panel this screen cannot offer as closed and off", async () => {
    await open("/settings/app/appearance");
    expect(toggle("Inspector")!.classList.contains("ws-hide")).toBe(true);
    expect(toggle("Inspector")!.getAttribute("aria-pressed")).toBe("false");
  });
});

describe("history shortcuts", () => {
  it("handles Alt+arrows itself rather than relying on a webview default", async () => {
    await open(TASK);
    const home = document.querySelector<HTMLAnchorElement>('a[href="/m/local"]')!;
    home.click(); await flush();
    const key = new KeyboardEvent("keydown", { key: "ArrowLeft", altKey: true, bubbles: true, cancelable: true });
    document.dispatchEvent(key);
    expect(key.defaultPrevented).toBe(true);
    await new Promise(resolve => setTimeout(resolve, 30));
    expect(location.pathname).toBe(TASK);
    const forward = new KeyboardEvent("keydown", { key: "ArrowRight", altKey: true, bubbles: true, cancelable: true });
    document.dispatchEvent(forward);
    expect(forward.defaultPrevented).toBe(true);
    await new Promise(resolve => setTimeout(resolve, 30));
    expect(location.pathname).toBe("/m/local");
  });
});

describe("focus line", () => {
  const key = (name: string) => window.dispatchEvent(new KeyboardEvent("keydown", { key: name, bubbles: true }));
  it("is on only after keyboard movement, and any pointer press clears it", async () => {
    await open(TASK);
    expect(keyboard()).toBe(false);
    key("a"); key("Enter");
    expect(keyboard()).toBe(false);
    key("Tab");
    expect(keyboard()).toBe(true);
    window.dispatchEvent(new Event("pointerdown"));
    expect(keyboard()).toBe(false);
    key("ArrowDown");
    expect(keyboard()).toBe(true);
  });
  it("leaves nothing behind when the workspace goes", async () => {
    await open(TASK);
    key("Tab");
    dispose?.(); dispose = undefined;
    expect(keyboard()).toBe(false);
    key("Tab");
    expect(keyboard()).toBe(false);
  });
});

describe("focus and panel styles", () => {
  const source = (name: string) => readFileSync(join(dirname(fileURLToPath(import.meta.url)), "../src", name), "utf8");
  const rules = (css: string) => [...css.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/([^{}]+)\{([^{}]*)\}/g)].map(m => ({ selector: m[1].trim(), body: m[2] }));
  const shared = source("mockup-styles.css"), own = source("workspace.css"), all = rules(shared + own);
  const token = (theme: "dark" | "light", name: string) => {
    const block = all.find(r => r.selector.endsWith(`[data-theme="${theme}"]`) && r.body.includes("--bg-canvas"))!.body;
    return new RegExp(`--${name}:\\s*(#[0-9a-f]{6})`).exec(block)![1];
  };
  const luminance = (hex: string) => {
    const [r, g, b] = [1, 3, 5].map(i => parseInt(hex.slice(i, i + 2), 16) / 255).map(c => c <= .04045 ? c / 12.92 : ((c + .055) / 1.055) ** 2.4);
    return .2126 * r + .7152 * g + .0722 * b;
  };
  const contrast = (a: string, b: string) => { const [x, y] = [luminance(a), luminance(b)].sort((p, q) => q - p); return (x + .05) / (y + .05); };

  it("has no rule that answers a press", () => {
    expect(all.filter(r => /:active\b/.test(r.selector)).map(r => r.selector)).toEqual([]);
  });
  it("changes no surface for focus: only one quiet line, or revealing a control", () => {
    // A selector that only excludes focus (`:not(:focus, …)`) styles unfocused elements, not focus.
    const focused = all.filter(r => /:focus|:focus-within|:focus-visible/.test(r.selector.replace(/:not\([^)]*\)/g, "")));
    expect(focused.length).toBeGreaterThan(3);
    for (const rule of focused) expect(`${rule.selector} { ${rule.body} }`).not.toMatch(/box-shadow|background|border|color:/);
    for (const rule of focused.filter(r => /outline:/.test(r.body))) expect(rule.body).toMatch(/outline: (none|var\(--focus-line\))/);
  });
  it("gives a text field only its caret", () => {
    const line = all.find(r => r.selector.includes("textarea:focus-visible"))!;
    expect(line.selector).toContain('input:not([type="checkbox"], [type="radio"]):focus-visible');
    expect(line.body).toContain("outline: none");
  });
  it("keeps the line for keyboard movement alone", () => {
    const set = all.filter(r => r.body.includes("--focus-line:"));
    expect(set.filter(r => /--focus-line:\s*none/.test(r.body)).map(r => r.selector)).toEqual(["html:not([data-keyboard])"]);
    const line = set.filter(r => /--focus-line:\s*1px solid var\(--fg-3\)/.test(r.body)).map(r => r.selector);
    // The two themes define it. The one exception gives it back to the control a dialog or a panel focused as it opened (placeFocus).
    expect(line.filter(s => s.includes("data-theme"))).toHaveLength(2);
    expect(line.filter(s => !s.includes("data-theme"))).toEqual(["html:not([data-keyboard]) [data-placed-focus]"]);
  });
  it("draws the line in a colour that stands out from every surface, in both themes", () => {
    for (const theme of ["dark", "light"] as const) for (const surface of ["bg-canvas", "bg-sidebar", "bg-raised", "bg-input", "bg-selected"]) {
      expect(contrast(token(theme, "fg-3"), token(theme, surface))).toBeGreaterThanOrEqual(3);
    }
  });
  it("leaves no native box to paint the engine's own ring", () => {
    expect(shared + own).not.toContain("accent-color");
    expect(all.find(r => r.selector.startsWith(".ck input, .chk"))!.body).toContain("appearance: none");
    expect(shared).toContain("-webkit-tap-highlight-color: transparent");
  });
  it("lets a click anywhere on a switch reach its hidden input, with or without a label", () => {
    // Real clicks are measured in focus.measure.mjs; this keeps the two rules that make them land.
    const body = (selector: string) => all.find(r => r.selector === selector)!.body;
    expect(body(".sw i")).toContain("pointer-events: none");
    // The input covers the whole 30 by 18 track and 3 px above and below it: a 30 by 24 target on its own.
    expect(body(".sw input")).toMatch(/top: -3px;.*left: 0;.*width: 100%;.*height: calc\(100% \+ 6px\);/);
    expect(body(".sw")).toMatch(/width: 30px;.*height: 18px;/);
    // A switch's label is as tall as that target, so nothing under it starts inside it.
    expect(body(".sw-l")).toContain("min-height: 24px");
  });
  it("emphasizes an open panel's icon and keeps both states readable", () => {
    for (const theme of ["dark", "light"] as const) {
      const on = token(theme, "panel-on"), off = token(theme, "panel-off");
      for (const surface of ["bg-canvas", "bg-sidebar"]) {
        const bg = token(theme, surface);
        expect(contrast(on, bg)).toBeGreaterThan(contrast(off, bg));
        expect(contrast(off, bg)).toBeGreaterThanOrEqual(3);
      }
    }
  });
  it("holds the toggle's colour through hover, with no background of its own", () => {
    const off = all.find(r => r.selector.startsWith(".panel-t, .panel-t:hover"))!, on = all.find(r => r.selector.startsWith('.panel-t[aria-pressed="true"]'))!;
    expect(off.body).toContain("background: none");
    expect(off.body).toContain("var(--panel-off)");
    expect(on.selector).toContain('.panel-t[aria-pressed="true"]:hover');
    expect(on.body).toContain("var(--panel-on)");
  });
});
