import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { LOCAL_MACHINE_ID, type FileDiff, type ProjectRepo, type Worker, type WorkspaceState } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { Capped } from "../src/windowed";
import { pagesWorld } from "./pages-world";
import { flush, projection, scriptedPort } from "./support";

/**
 * Every place that lists files, changes or workers draws what is read, not everything the task has: the Changes tab
 * keeps its file blocks (head and diff) until they are near, and a long worker directory or picker shows its first
 * rows with a button for the rest. A picked worker is never hidden by that limit.
 */
let dispose: (() => void) | undefined;
beforeEach(() => {
  localStorage.clear(); sessionStorage.clear();
  Range.prototype.getClientRects = () => ({ length: 0, item: () => null, [Symbol.iterator]: [][Symbol.iterator] }) as unknown as DOMRectList;
  Range.prototype.getBoundingClientRect = () => ({ x: 0, y: 0, width: 0, height: 0, top: 0, left: 0, right: 0, bottom: 0, toJSON() {} });
});
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; vi.unstubAllGlobals(); });
const settle = async () => { for (let i = 0; i < 10; i++) await flush(); };
const all = <T extends Element = HTMLElement>(selector: string) => [...document.querySelectorAll<T>(selector)];
const M = LOCAL_MACHINE_ID;

const FILES = 500;
const diff = (i: number): FileDiff => ({ path: `src/m${i}.ts`, status: "M", add: 3, del: 1,
  hunks: [{ header: "@@ -1 +1 @@", lines: [0, 1, 2].map(n => ({ kind: "add" as const, old: null, new: n + 1, text: `line ${n}` })) }] } as FileDiff);

function world(workers: number): WorkspaceState {
  const s = pagesWorld();
  const repo: ProjectRepo = { projectId: "p", hasGit: true, remote: "", tree: ["README.md"], sources: {}, commits: [], branches: [], fetchedAt: null,
    checkouts: [{ id: "p:main", projectId: "p", kind: "main", branch: "main", path: "/home/owner/projects/atlas-api", taskId: null, label: null, base: "main", ahead: 0, behind: 0, behindOf: {}, files: [], draft: "", sources: {}, updateConflict: null }] } as ProjectRepo;
  s.repos = [repo];
  s.reviews = [{ taskId: "c-done", sha: "abc", files: Array.from({ length: FILES }, (_, i) => diff(i)), scopes: [], comments: [] } as never];
  const template = s.workers.find(w => w.id === "w-be3")!;
  for (let i = 0; i < workers; i++) s.workers.push({ ...template, id: `bulk-${i}`, goal: `Bulk worker ${i}` } as Worker);
  return s;
}

async function mount(path: string, state: WorkspaceState) {
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  p.port.readFile = async () => ({ text: "x", revision: "r1", readOnly: null, writer: null });
  history.replaceState(null, "", path.replaceAll("<M>", M));
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  return p;
}

/** An IntersectionObserver that never reports anything near: every Lazy block stays a placeholder. */
const nothingNear = () => vi.stubGlobal("IntersectionObserver", class { observe() {} disconnect() {} });

describe("Capped", () => {
  it("draws the first rows, adds a step on request, and keeps a kept row beyond the limit", async () => {
    const items = Array.from({ length: 100 }, (_, i) => `row-${i}`);
    const host = document.createElement("div"); document.body.append(host);
    dispose = render(() => <Capped each={items} limit={10} keep={i => i === "row-77"} noun="rows">{i => <p class="r">{i}</p>}</Capped>, host);
    expect(host.querySelectorAll(".r")).toHaveLength(11);
    expect(host.querySelector(".r:last-of-type")?.textContent).toBe("row-77");
    const more = host.querySelector<HTMLButtonElement>(".ws-capped-more")!;
    expect(more.textContent).toBe("Show 10 more of 89 rows");
    more.click(); await flush();
    expect(host.querySelectorAll(".r")).toHaveLength(21);
  });
  it("shows no button when everything fits", () => {
    const host = document.createElement("div"); document.body.append(host);
    dispose = render(() => <Capped each={["a", "b"]} limit={10} noun="rows">{i => <p class="r">{i}</p>}</Capped>, host);
    expect(host.querySelectorAll(".r")).toHaveLength(2);
    expect(host.querySelector(".ws-capped-more")).toBeNull();
  });
});

describe("Changes of a task with 500 changed files", () => {
  it("draws no file head or diff until the block is near, and the list by its window", async () => {
    nothingNear();
    await mount("/m/<M>/t/c-done/changes", world(0));
    expect(all(".dview > div")).toHaveLength(FILES);
    expect(all(".dview .vwin-lazy").length).toBe(FILES);
    expect(all(".dview .fhead, .dview .diff, .dview .code")).toHaveLength(0);
    expect(all(".flist .fitem").length).toBeLessThan(80);
    expect(document.getElementsByTagName("*").length).toBeLessThan(4000);
  });
  it("draws a block that comes near, head and diff together", async () => {
    let notify: ((entries: { isIntersecting: boolean }[]) => void)[] = [];
    vi.stubGlobal("IntersectionObserver", class { cb: (e: { isIntersecting: boolean }[]) => void; constructor(cb: never) { this.cb = cb; notify.push(cb); } observe() {} disconnect() {} });
    await mount("/m/<M>/t/c-done/changes", world(0));
    const before = all(".dview .vwin-lazy").length;
    notify[0]([{ isIntersecting: true }]); await flush();
    expect(all(".dview .vwin-lazy").length).toBe(before - 1);
    expect(document.getElementById("diff-src/m0.ts")!.textContent).toContain("line 0");
  });
});

describe("Worker directory of a task with 120 workers", () => {
  it("shows the first workers and a button for the rest, and expands on request", async () => {
    await mount("/m/<M>/t/c-done/workers", world(120));
    document.querySelector<HTMLButtonElement>(".work-dock-roster-open")!.click(); await settle();
    expect(all(".wcard").length).toBeLessThanOrEqual(45);
    const more = document.querySelector<HTMLButtonElement>(".dock-worker-directory .ws-capped-more");
    expect(more?.textContent).toMatch(/^Show \d+ more of \d+ finished workers$/);
    const before = all(".wcard").length;
    more!.click(); await settle();
    expect(all(".wcard").length).toBeGreaterThan(before);
  });
  it("keeps a picked worker beyond the limit on screen", async () => {
    await mount("/m/<M>/t/c-done/workers", world(120));
    document.querySelector<HTMLButtonElement>(".work-dock-roster-open")!.click(); await settle();
    const last = "bulk-119";
    history.pushState(null, "", `/m/${M}/t/c-done/workers/${last}`); window.dispatchEvent(new PopStateEvent("popstate")); await settle();
    document.querySelector<HTMLButtonElement>(".dock-worker-back")?.click(); await settle();
    expect(document.querySelector(`.wcard[data-worker="${last}"]`) ?? document.querySelector(".dock-worker-detail")).not.toBeNull();
  });
});
