// @vitest-environment jsdom
import { render } from "solid-js/web";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID, type Task } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { hrefOf, type Route } from "../src/router";
import { buildIndex } from "../src/selectors";
import { taskActionsFor } from "../src/task-actions-model";
import { flush, projection, scriptedPort, withTask } from "./support";

const machine = LOCAL_MACHINE_ID;
const taskRoute = { name: "task", machine, task: "t" } as const;
const world = (patch: Partial<Task> = {}) => {
  const s = withTask(emptyWorkspace(), "Unified controls");
  s.machines[0].connection = "connected";
  Object.assign(s.tasks[0], patch);
  return s;
};

it.each([
  ["running", { status: "working", process: "live" }, "stop", true, undefined],
  ["paused", { status: "paused", process: "stopped" }, "resume", true, undefined],
  ["failed", { status: "failed", process: "stopped" }, "resume", false, /failed/i],
  ["waiting for an answer", { status: "needs_you", process: "live" }, "answer", true, undefined],
  ["done", { status: "done", process: "stopped" }, "resume", false, /closed/i],
  ["cancelled", { status: "cancelled", process: "stopped" }, "resume", false, /cancelled/i],
  ["draft", { status: "draft", process: "stopped" }, "start", true, undefined],
  ["waiting for stop evidence", { status: "paused", process: "stopped", warnings: ["process_exit_unconfirmed"] }, "resume", false, /confirm/i],
] satisfies [string, Partial<Task>, string, boolean, RegExp | undefined][])(
  "describes %s from current task facts without dispatching",
  (_state, patch, id, enabled, why) => {
    const s = world(patch);
    const index = buildIndex(s, 0), run = vi.fn(), noop = vi.fn();
    const actions = taskActionsFor(index.byId.get("t")!, {
      store: { index: () => index, state: () => s, clock: () => 0, pendingTask: () => false },
      router: { route: () => taskRoute },
      panels: { pins: () => [], togglePin: noop },
      run, copyText: noop, go: noop, select: noop, inspectable: () => true, gate: () => undefined, can: () => true,
      t: key => key, open: noop, stopTask: noop, closeTask: noop, archiveTask: noop, returnForRework: noop,
      noOpener: () => undefined, externalLabel: () => "Open in editor",
    });
    const action = actions.find(a => a.id === id);
    expect(action).toMatchObject({ id, enabled });
    if (why) expect(action?.why).toMatch(why);
    else expect(action?.why).toBeUndefined();
    if (!enabled) action?.run();
    expect(run).not.toHaveBeenCalled();
    expect(noop).not.toHaveBeenCalled();
  },
);

let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.restoreAllMocks(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
const get = <T extends HTMLElement = HTMLElement>(selector: string) => document.querySelector<T>(selector)!;
const entries = (selector: string) => [...document.querySelectorAll<HTMLElement>(selector)].map(el => [el.dataset.taskAction, el.dataset.why]);
const menu = () => entries("#m-task [data-task-action]");
const key = (el: EventTarget, name: string, init: KeyboardEventInit = {}) =>
  el.dispatchEvent(new KeyboardEvent("keydown", { key: name, bubbles: true, cancelable: true, ...init }));

async function mount(route: Route, state = world({ status: "needs_you", process: "live" }), readTaskDescription?: ReturnType<typeof scriptedPort>["port"]["readTaskDescription"]) {
  dispose?.();
  document.body.innerHTML = "<div id='fixture'></div>";
  history.replaceState(null, "", hrefOf(route));
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  p.port.readTaskDescription = readTaskDescription;
  dispose = render(() => <Workspace port={p.port} />, get("#fixture"));
  await settle(); p.emit(projection("1", state)); await settle();
  return p;
}

it("hydrates only the open brief and never saves a preview in place of its full description", async () => {
  const full = "🦀 Saved task text\n".repeat(7_000) + "Exact ending";
  const draft = world({ description: "", descriptionPreview: "Saved preview", sourceVersion: "7" });
  let readCount = 0, releaseEdit!: (value: string) => void;
  const read = vi.fn(() => {
    switch (++readCount) {
      case 1: return Promise.reject(Error("offline"));
      case 2: return Promise.resolve(full);
      default: return new Promise<string>(resolve => { releaseEdit = resolve; });
    }
  });
  const p = await mount(taskRoute, draft, read);
  expect(read).toHaveBeenLastCalledWith("p", "t", "7");
  expect(get(".brief").textContent).toContain("Saved preview…");
  expect(get(".brief [role=alert]").textContent).toContain("could not be read");
  get<HTMLButtonElement>(".brief [role=alert] button").click();
  await settle();
  expect(get(".brief .ws-saved-description").textContent === full).toBe(true);
  expect(draft.tasks[0].description).toBe("");

  get<HTMLButtonElement>('button[aria-label="Task actions"]').click();
  get<HTMLButtonElement>('#m-task [data-task-action="edit"]').click();
  await settle();
  const field = get<HTMLTextAreaElement>('dialog textarea[aria-label="Task description"]');
  expect(field.disabled).toBe(true);
  expect(field.value).toBe("");
  expect(p.commands).toHaveLength(0);
  releaseEdit(full);
  await settle();
  expect(field.disabled).toBe(false);
  expect(field.value === full).toBe(true);
  const title = get<HTMLInputElement>('dialog input[aria-label="Task title"]');
  title.value = "Only rename";
  title.dispatchEvent(new Event("input", { bubbles: true }));
  const save = get<HTMLButtonElement>('dialog button[aria-label="Save changes"]');
  save.click();
  expect(p.commands[0].payload.type).toBe("edit_task");
  if (p.commands[0].payload.type === "edit_task") {
    expect(p.commands[0].payload.expectedVersion).toBe("7");
    expect(p.commands[0].payload.description === full).toBe(true);
  }
  p.receipt();
  await settle();
});

it("shows only available task menu actions in list, board, Home, sidebar and task", async () => {
  await mount(taskRoute);
  get<HTMLButtonElement>('button[aria-label="Task actions"]').click();
  const expected = menu();
  expect(expected.map(([id]) => id)).toEqual(expect.arrayContaining(["answer", "stop", "pin", "open_editor", "copy_branch", "diagnostics"]));
  expect(expected.every(([, why]) => !why)).toBe(true);
  expect(expected.some(([id]) => id === "resume" || id === "preview")).toBe(false);
  key(document, "k", { ctrlKey: true });
  await settle();
  expect(entries('[role="option"][data-task-action]').filter(([, why]) => !why)).toEqual(expected);
  const project = { name: "project", machine, project: "p", scope: { kind: "all" } } as const;
  for (const [route, selector] of [
    [{ ...project, view: "list" }, ".lrow-shell"],
    [{ ...project, view: "board" }, ".card"],
    [{ name: "home", machine }, ".need-shell"],
    [taskRoute, ".task-row-actions"],
  ] satisfies [Route, string][]) {
    await mount(route);
    get<HTMLButtonElement>(`${selector} button[aria-label="Actions for Unified controls"]`).click();
    expect(menu().some(([id]) => id === "preview")).toBe(route.name !== "task");
    // The task's own page does not offer to open itself; every other surface does.
    expect(menu().filter(([id]) => id !== "preview" && id !== "open"), selector).toEqual(expected);
    expect(menu().some(([id]) => id === "open")).toBe(route.name !== "task");
  }
});

it("updates the open task menu when a running task stops", async () => {
  const p = await mount(taskRoute, world({ status: "working", process: "live" }));
  get<HTMLButtonElement>('button[aria-label="Task actions"]').click();
  const ids = () => menu().map(([id]) => id);
  expect(ids()).toContain("stop");
  expect(ids()).not.toContain("resume");

  p.emit(projection("2", world({ status: "paused", process: "stopped" })));
  await settle();
  expect(ids()).toContain("resume");
  expect(ids()).not.toContain("stop");
  const pop = get("#m-task");
  expect(pop.querySelector("[data-why], [aria-disabled=true]")).toBeNull();
  key(pop, "Home");
  expect(document.activeElement).toBe(pop.querySelector("[role=menuitem]"));
});

it.each([false, true])("keeps task overflow actions available in the %s compact layout", async compact => {
  vi.stubGlobal("matchMedia", (query: string) => Object.assign(new EventTarget(), { matches: compact && query.includes("819.98") }));
  await mount(taskRoute);
  expect(document.querySelector(".titlebar .hs-open")).toBeNull();
  if (compact) {
    expect(get('[aria-label="More actions"]')).toBeTruthy();
    expect(get("#compact-web-actions [aria-label='Task actions']")).toBeTruthy();
  }
  get<HTMLButtonElement>(compact ? "#compact-web-actions [aria-label='Task actions']" : '.titlebar [aria-label="Task actions"]').click();
  expect(get('#m-task [data-task-action="open_editor"]')).toBeTruthy();
  expect(get('#m-task [data-task-action="stop"]')).toBeTruthy();
  expect(get('#m-task [aria-label="Copy task ID"]')).toBeTruthy();
  expect(get('#m-task [popovertarget="m-machine"]')).toBeTruthy();
  vi.unstubAllGlobals();
});

it("opens and closes the task work panel from the command palette", async () => {
  await mount(taskRoute);
  const taskPath = location.pathname;
  const panel = get<HTMLElement>(".work-dock");
  const toggle = get<HTMLButtonElement>('.titlebar button[aria-label="Work panel"]');
  for (const [label, open] of [["Show work panel", true], ["Hide work panel", false]] as const) {
    key(document, "k", { ctrlKey: true }); await settle();
    const search = get<HTMLInputElement>(".ws-pal-in");
    search.value = `> ${label}`; search.dispatchEvent(new Event("input", { bubbles: true }));
    await settle();
    const option = get<HTMLElement>('.ws-pal-o[role="option"]');
    expect(option.textContent).toContain(label);
    expect(option.getAttribute("aria-disabled")).toBeNull();
    option.click(); await settle();
    expect(panel.hidden).toBe(!open);
    expect(toggle.getAttribute("aria-pressed")).toBe(String(open));
    expect(location.pathname).toBe(taskPath);
  }
});

it("opens the same menu at the pointer or with a context key without opening the row", async () => {
  const project = { name: "project", machine, project: "p", view: "list", scope: { kind: "all" } } as const;
  const p = await mount(project, world());
  const link = get(".lrow-shell a");
  const rightClick = new MouseEvent("contextmenu", { button: 2, bubbles: true, cancelable: true, clientX: 200, clientY: 140 });
  const path = location.href;
  expect(link.dispatchEvent(rightClick)).toBe(false);
  expect(get("#m-task").style.left).toBe("200px");
  expect(get("#m-task").style.top).toBe("140px");
  const entries = menu();
  expect(entries.map(([id]) => id)).toContain("start");
  expect(location.href).toBe(path);
  expect(p.commands).toHaveLength(0);
  expect(key(link, "F10", { shiftKey: true })).toBe(false);
  expect(menu()).toEqual(entries);
  expect(key(link, "ContextMenu")).toBe(false);
  expect(menu()).toEqual(entries);
  get<HTMLButtonElement>('#m-task [data-task-action="archive"]').click();
  expect(document.querySelector("dialog h2")?.textContent).toBe("Archive unfinished task?");
  expect(p.commands).toHaveLength(0);
});
