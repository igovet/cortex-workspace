import { render } from "solid-js/web";
import { afterEach, expect, it, vi } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID, type ProjectRepo, type RepoCheckout } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { draftTask, flush, projection, scriptedPort, withTask } from "./support";

let dispose: (() => void) | undefined;
afterEach(() => {
  dispose?.();
  document.body.innerHTML = "";
  localStorage.clear();
  sessionStorage.clear();
  vi.unstubAllGlobals();
});

async function settle() { for (let i = 0; i < 8; i++) await flush(); }

function repo(projectId: string, path: string, file: string): ProjectRepo {
  const checkout: RepoCheckout = {
    id: projectId + "-main", projectId, kind: "main", branch: "main", path, taskId: null, label: null,
    base: "main", ahead: 0, behind: 0, behindOf: {}, draft: "", sources: {}, updateConflict: null,
    files: [{ path: file, status: "M", stage: "unstaged", add: 1, del: 0, hunks: [] }],
  };
  return { projectId, hasGit: true, remote: "", tree: [], sources: {}, commits: [], branches: [], checkouts: [checkout], fetchedAt: 1 };
}

async function mount(wide: boolean, hasGit = true, openBranch = "main", latestService = true) {
  const media = new EventTarget();
  vi.stubGlobal("matchMedia", (query: string) => Object.assign(new EventTarget(), {
    matches: wide && query.includes("min-width"),
    addEventListener: media.addEventListener.bind(media),
    removeEventListener: media.removeEventListener.bind(media),
  }));
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/new?kind=task&project=p`);
  const state = withTask(emptyWorkspace(), "Running fixture");
  state.machines[0].connection = "connected";
  state.machines[0].config.surfaces.user_defaults.checkout = "worktree";
  Object.assign(state.projects[0], { hasGit, openBranch: hasGit ? openBranch : "", defaultBranch: hasGit ? "main" : "" });
  Object.assign(state.tasks[0], { executionId: "running", status: "working", process: "live" });
  state.tasks.push({ ...draftTask(), id: "stale", executionId: "stale-execution", title: "Uncertain fixture", status: "working", process: "unknown" });
  state.projects.push({ ...state.projects[0], id: "q", repository: "/q", name: "Unrelated project" });
  state.tasks.push({ ...state.tasks[0], projectId: "q", id: "elsewhere", executionId: "elsewhere-execution", title: "Unrelated running task" });
  const port = scriptedPort({ capabilities: { everything: latestService, operations: ["workspace.task_worktrees", "tasks.create"] } });
  Object.defineProperty(port.port, "readsFacts", { value: true });
  const root = document.createElement("div");
  document.body.append(root);
  dispose = render(() => <Workspace port={port.port} />, root);
  await settle();
  port.emit(projection("1", state));
  await settle();
  return { ...port, resize(matches: boolean) {
    media.dispatchEvent(Object.assign(new Event("change"), { matches }));
  } };
}

const panel = () => document.querySelector<HTMLElement>(".task-workspace")!;
const branchPicker = () => panel().querySelector<HTMLSelectElement>('select[aria-label="Working branch"]')!;
function chooseBranch(branch: string) {
  const select = branchPicker();
  select.value = branch;
  select.dispatchEvent(new Event("change", { bubbles:true }));
}

async function saveDraft() {
  const text = document.querySelector<HTMLTextAreaElement>('[aria-label="Describe the task"]')!;
  text.value = "Keep this saved request";
  text.dispatchEvent(new Event("input", { bubbles:true }));
  await settle();
  document.querySelector<HTMLButtonElement>('button[aria-label="Save draft"]')!.click();
  await settle();
}

async function publishBranches(port: Awaited<ReturnType<typeof mount>>, current: string) {
  const localRepo = repo("p", "/p", "owner-change.txt");
  localRepo.checkouts[0].branch = current;
  localRepo.branches = [
    { name:"main", where:"origin/main", task:null, ahead:0, behind:0 },
    { name:"dev", where:"origin/dev", task:null, ahead:0, behind:0 },
  ];
  port.emit({ kind:"repository", projectId:"p", read:{ status:"loaded", repo:localRepo, openBranch:current, defaultBranch:"main" } });
  await settle();
}

it("docks the new task panel and preserves the machine inspector, with only selected-project facts", async () => {
  const port = await mount(true);
  expect(panel().closest("aside.inspector")).not.toBeNull();
  const detail = document.querySelector<HTMLDetailsElement>(".task-workspace__machine")!;
  expect(detail.firstElementChild?.textContent).toBe("Machine details");
  expect(detail.open).toBe(false);
  expect(detail.children).toHaveLength(1);
  (detail.firstElementChild as HTMLElement).click();
  expect(detail.open).toBe(true);
  await settle();
  const openNodes = detail.querySelectorAll("*").length;
  expect(detail.children.length).toBeGreaterThan(1);
  (detail.firstElementChild as HTMLElement).click();
  await settle();
  expect(detail.children).toHaveLength(1);
  expect(detail.open).toBe(false);
  (detail.firstElementChild as HTMLElement).click();
  await settle();
  expect(detail.querySelectorAll("*")).toHaveLength(openNodes);
  expect(panel().textContent).toContain("No checkout status has been read yet.");
  expect(panel().textContent).toContain("Other task states have not been confirmed yet.");

  const emitFacts = (factsRepo: ProjectRepo) => port.emit({ kind: "facts", facts: {
    projectId: factsRepo.projectId, openBranch: "main", defaultBranch: "main", repo: factsRepo, workers: [], reviews: [], sprints: [],
    overlays: factsRepo.projectId === "p" ? { t: { checkout: { kind: "main", branch: "main" } } } : {},
  } });
  emitFacts(repo("q", "/q", "not-this-project.txt"));
  await settle();
  expect(panel().textContent).toContain("No checkout status has been read yet.");

  emitFacts(repo("p", "/different-checkout", "wrong-checkout.txt"));
  await settle();
  expect(panel().textContent).not.toContain("wrong-checkout.txt");

  emitFacts(repo("p", "/p", "changed.txt"));
  await settle();
  expect(panel().textContent).toContain("changed.txt");
  expect(panel().textContent).not.toContain("not-this-project.txt");
  expect(panel().textContent).not.toContain("Unrelated running task");
  const tasks = [...panel().querySelectorAll(".task-workspace__tasks li")].map(item => item.textContent?.trim());
  expect(tasks.sort()).toEqual(["Running fixtureActiveProject folder", "Uncertain fixtureUnknownCheckout not confirmed"]);
});

it("keeps controls inline at narrow widths and saves the selected checkout without starting", async () => {
  const port = await mount(false);
  expect(panel().closest(".task-workspace__inline")).not.toBeNull();
  expect(branchPicker().value).toBe("main");
  expect(panel().textContent).toContain("including uncommitted changes");
  chooseBranch("");
  expect(panel().textContent).toContain("committed HEAD");
  await saveDraft();
  expect(port.commands.map(command => command.payload)).toEqual([
    expect.objectContaining({ type: "create_task", projectId: "p", description: "Keep this saved request", checkout: expect.objectContaining({ kind: "worktree" }) }),
  ]);
});

it("explains a non-Git project and keeps its project-folder mode available", async () => {
  const port = await mount(false, false);
  expect(panel().textContent).not.toContain("Local changes");
  expect(branchPicker()).toBeNull();
  await saveDraft();
  expect(port.commands[0].payload).toMatchObject({ type:"create_task", checkout:{ kind:"main" } });
  expect(port.commands[0].payload).not.toHaveProperty("checkout.existingBranch");
});

it("moves between the dock and inline without changing the owner's inspector or checkout choices", async () => {
  const port = await mount(true);
  const dock = () => panel().closest("[data-task-workspace-dock]");
  expect(dock()).not.toBeNull();
  chooseBranch("");
  port.resize(false);
  await settle();
  expect(panel().closest(".task-workspace__inline")).not.toBeNull();
  port.resize(true);
  await settle();
  expect(dock()).not.toBeNull();
  expect(branchPicker().value).toBe("");

  const inspector = document.querySelector<HTMLButtonElement>('button[aria-label="Inspector"]')!;
  inspector.focus();
  inspector.click();
  await settle();
  expect(document.activeElement).toBe(inspector);
  expect(panel().closest(".task-workspace__inline")).not.toBeNull();
  port.resize(false);
  await settle();
  port.resize(true);
  await settle();
  expect(inspector.getAttribute("aria-pressed")).toBe("false");
  expect(panel().closest(".task-workspace__inline")).not.toBeNull();
  inspector.click();
  await settle();
  expect(document.activeElement).toBe(inspector);
  expect(dock()).not.toBeNull();
  expect(panel().textContent).toContain("committed HEAD");
});

it.each([["main", "dev"], ["dev", "main"]])("works on the selected %s project's other branch %s", async (current, other) => {
  const port = await mount(false, true, current);
  await publishBranches(port, current);
  expect(Array.from(branchPicker().options, option => option.value)).toEqual([current, other, ""]);
  expect(branchPicker().value).toBe(current);
  expect(panel().querySelector('input[type="radio"]')).toBeNull();
  chooseBranch(other);
  expect(branchPicker().value).toBe(other);
  expect(panel().querySelector('[aria-label="Merge into main"]')).not.toBeNull();
  await saveDraft();
  expect(port.commands[0].payload).toMatchObject({ type:"create_task", checkout:{ kind:"worktree", existingBranch:other } });
});

it("defaults to the current dev checkout when the repository defaults to main", async () => {
  const port = await mount(false, true, "dev");
  await publishBranches(port, "dev");
  expect(branchPicker().value).toBe("dev");
  expect(branchPicker().selectedOptions[0].textContent).toContain("dev (project folder)");
  expect(panel().querySelector('[aria-label="Merge into main"]')).not.toBeNull();
  await saveDraft();
  expect(port.commands[0].payload).toMatchObject({ type:"create_task", checkout:{ kind:"main", existingBranch:"dev" } });
});

it("keeps a detached checkout in the project folder without recording a branch", async () => {
  const port = await mount(false, true, "");
  await publishBranches(port, "");
  expect(branchPicker().selectedOptions[0].textContent?.trim()).toBe("Project folder (detached HEAD)");
  await saveDraft();
  expect(port.commands[0].payload).toMatchObject({ type:"create_task", checkout:{ kind:"main" } });
  expect(port.commands[0].payload).not.toHaveProperty("checkout.existingBranch");
});

it("never renders the working branch blank while the branches are still being read", async () => {
  await mount(false, true, "");
  const shown = branchPicker().selectedOptions[0]?.textContent?.trim();
  expect(shown).toBeTruthy();
  expect(shown).not.toBe("Project folder (detached HEAD)");
  expect(shown).toBe("Loading branches…");
});

it("uses the legacy folder controls on a service without branch selection", async () => {
  await mount(false, true, "dev", false);
  expect(branchPicker()).toBeNull();
  expect(panel().querySelectorAll('input[type="radio"]')).toHaveLength(2);
  expect(panel().querySelector('input[type="radio"]:checked')?.closest("label")?.textContent).toContain("Separate worktree");
});
