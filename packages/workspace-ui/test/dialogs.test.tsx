// @vitest-environment jsdom
import { createSignal } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, expect, it, vi } from "vitest";
import { emptyWorkspace, type Check, type Task, type WorkspaceCommand } from "@cortex/workspace-domain";
import { WsContext, type Ws } from "../src/ctx";
import { PUSH_SUMMARY_MAX_BYTES, ReviewDialogs, type WsDialog } from "../src/dialogs";
import { MachineDialogs } from "../src/machine-dialogs";
import { CloseDialog } from "../src/task-chrome";
import { Modal } from "../src/kit";
import { COPY, workspaceCopy } from "../src/copy";
import { createWorkspaceStore } from "../src/store";
import { createSettingsState } from "../src/settings-state";
import { draftTask, flush, projection, scriptedPort, stoppedMerge } from "./support";

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });
const active = () => document.querySelector<HTMLDialogElement>("dialog[open]");
// A text button by its words, or an icon button, such as the paper plane, by its accessible name.
const button = (text: string) => [...active()!.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.trim() === text || b.getAttribute("aria-label") === text)!;
const type = (selector: string, text: string) => {
  const el = active()!.querySelector<HTMLInputElement>(selector)!;
  el.value = text; el.dispatchEvent(new Event("input", { bubbles: true }));
};
const settle = async () => { await flush(); await flush(); };

function mount(accepted = true, remote = "origin", checks: Check[] = [{ name: "Check", outcome: "not_run", detail: "", technicalReason: "Executable unavailable" }], reviewActions?: Task["reviewActions"], conflict = false, cleanup?: NonNullable<Task["integrationFacts"]>["deleteWorktree"]) {
  const state = emptyWorkspace(), cap = { everything: true, operations: [] };
  state.machines[0].connection = "connected";
  state.projects.push({ id: "p", machineId: state.machines[0].id, name: "Project", repository: "/p", openBranch: "dev", defaultBranch: "main" });
  state.tasks.push({ ...draftTask(), checkout: { kind: "main", branch: "dev" }, status: accepted ? "ready_to_merge" : "review", result: { version: 1, digest: "digest", summary: "Result", checks }, reviewActions, workspaceDigest: "digest", acceptance: accepted ? { version: 1, digest: "digest" } : null, ...(conflict ? { executionId: "e", conflict: "conflict", merge: stoppedMerge() } : {}) });
  state.repos.push({ projectId: "p", remote, tree: [], sources: {}, commits: [], branches: [], fetchedAt: null,
    checkouts: [{ id: "p:main", projectId: "p", kind: "main", branch: "dev", path: "/p", taskId: null, label: null, base: "main", ahead: 0, behind: 0, behindOf: {}, files: [], draft: "", sources: {}, updateConflict: null }] });
  if (cleanup) {
    state.tasks[0].checkout = { kind: "worktree", id: "p:wt:task", path: "/task", branch: "cw/task" };
    state.tasks[0].integrationFacts = { targetBranch: "main", alreadyInTarget: false, pushStatus: null, deleteWorktree: cleanup };
    state.repos[0].checkouts.push({ ...state.repos[0].checkouts[0], kind: "worktree", id: "p:wt:task", path: "/task", branch: "cw/task" });
  }
  const script = scriptedPort({ capabilities: cap });
  const actions: {op: string; params: Record<string, unknown>; resolve: (v: Record<string, unknown>) => void; reject: (e: Error) => void}[] = [];
  script.port.machineAction = (op, params) => new Promise((resolve, reject) => actions.push({op, params, resolve, reject}));
  let ws!: Ws, trigger!: HTMLButtonElement;
  let open!: (d: WsDialog) => void, closeTask!: () => void;
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => {
    const store = createWorkspaceStore(script.port, { initial: { state, version: "1", capabilities: cap } });
    const [dialog, setDialog] = createSignal<WsDialog | null>(null);
    const [closing, setClosing] = createSignal<string | null>(null);
    ws = {
      store, dialog, open: setDialog, closeDialog: () => setDialog(null), run: store.dispatch,
      ok(command: Parameters<Ws["ok"]>[0], then: Parameters<Ws["ok"]>[1]) { void store.dispatch(command).then(r => { if (r.ok) then(r); }); },
      busy: <T,>(work: Promise<T>) => work,
      needs: () => ({}), gate: () => undefined, can: () => true,
      machine: () => store.state().machines[0], settings: createSettingsState(),
      t: (key: keyof typeof COPY) => COPY[key], route: () => null, newId: () => "new", go: vi.fn(),
    } as unknown as Ws;
    open = d => { trigger.focus(); setDialog(d); };
    closeTask = () => { trigger.focus(); setClosing("t"); };
    return <WsContext.Provider value={ws}><button ref={trigger}>Trigger</button><main tabindex="-1" />
      <ReviewDialogs /><MachineDialogs /><CloseDialog taskId={closing()} onClose={() => setClosing(null)} />
    </WsContext.Provider>;
  }, root);
  return { ws, script, state, actions, open, closeTask, trigger: () => trigger };
}

const cases: { name: string; dialog?: WsDialog; prepare?: () => void; action: string; operation: WorkspaceCommand["type"] }[] = [
  { name: "acceptance", dialog: { kind: "accept", taskId: "t" }, prepare: () => { const el = active()!.querySelector<HTMLInputElement>('input[type="checkbox"]')!; el.checked = true; el.dispatchEvent(new Event("change", { bubbles: true })); }, action: "Accept v1", operation: "accept_result" },
  { name: "merge", dialog: { kind: "merge", taskId: "t", how: "squash" }, action: "Confirm merge into main", operation: "integrate" },
  { name: "conflict guidance", dialog: { kind: "cortex", taskId: "t" }, action: "Hand to the app", operation: "resolve_with_cortex" },
  { name: "push", dialog: { kind: "push", checkoutId: "p:main" }, action: "Push", operation: "git_push" },
  { name: "revert", dialog: { kind: "revert", checkoutId: "p:main", path: "a.txt" }, action: "Revert", operation: "git_revert" },
  { name: "revert commit", dialog: { kind: "revert-commit", checkoutId: "p:main", sha: "abc", message: "Fix" }, action: "Revert commit", operation: "revert_commit" },
  { name: "amend", dialog: { kind: "amend", checkoutId: "p:main", message: "Fix", pushed: false }, action: "Amend", operation: "git_commit" },
  { name: "branch", dialog: { kind: "branch", projectId: "p" }, prepare: () => type("input", "topic"), action: "Create branch", operation: "create_branch" },
  { name: "profile", dialog: { kind: "switch-profile", profileId: "work", name: "Work", changes: [], drafts: 1 }, action: "Discard and switch", operation: "activate_profile" },
  { name: "task closure", action: "Close task", operation: "close_task" },
];

it.each(cases)("$name stays open pending/refused, then closes and returns focus only on success", async c => {
  const h = mount(c.name !== "acceptance", undefined, undefined, undefined, c.operation === "resolve_with_cortex");
  h.ws.settings.setDraft(h.state.machines[0].id + ":routing", { kept: true });
  if (c.dialog) h.open(c.dialog); else h.closeTask();
  c.prepare?.();
  button(c.action).click();
  expect(active()).not.toBeNull();
  expect(h.script.commands.at(-1)?.operation).toBe(c.operation);
  const status = active()?.querySelector(".ws-request-status");
  if (c.operation === "accept_result" || c.operation === "close_task") expect(status?.textContent).toMatch(/^Requesting (acceptance|closure)…$/);
  h.script.receipt(false);
  await settle();
  expect(active()?.querySelector('[role="alert"]')?.textContent).toBe("Refused");
  if (status) expect(status.textContent).toBe("");
  if (c.name === "profile") expect(h.ws.settings.draftsOn(h.state.machines[0].id)).toBe(1);
  button(c.action).click();
  h.script.receipt(true);
  await settle();
  expect(active()).toBeNull();
  expect(document.activeElement).toBe(h.trigger());
  if (c.name === "profile") expect(h.ws.settings.draftsOn(h.state.machines[0].id)).toBe(0);
});

it("keeps the finish target selectable after choosing the source branch", async () => {
  const h = mount();
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  expect(button("Merge into main")).toBeTruthy();
  const updated = structuredClone(h.state);
  updated.tasks[0].targetBranch = "dev";
  h.script.emit(projection("2", updated));
  await settle();
  expect(button("Target branch dev")).toBeTruthy();
  expect(button("Confirm commit to dev").getAttribute("aria-disabled")).toBe("true");
  expect(active()!.querySelector(".pre:empty")).toBeNull();
  expect(active()!.textContent).not.toContain("Commit message");
  const main = [...active()!.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')].find(item => item.querySelector(".mono")?.textContent === "main")!;
  main.click();
  expect(h.script.commands.at(-1)?.payload).toMatchObject({ type: "set_target", branch: null });
  h.script.receipt(true);
  h.script.emit(projection("3", h.state));
  await settle();
  expect(button("Confirm merge into main")).toBeTruthy();
  expect(h.script.commands.some(command => command.operation === "integrate")).toBe(false);
});

it("shows the push reason and next action in the open dialog", async () => {
  const h = mount();
  h.open({ kind: "push", checkoutId: "p:main" });
  button("Push").click();
  h.script.receipt(false, undefined, "git_hook_rejected", "A server hook rejected the push. Inspect the checkout in Git.\nReason: remote: policy denied");
  await settle();
  const alert = active()?.querySelector('[role="alert"]');
  expect(alert?.textContent).toContain("Inspect the checkout in Git");
  expect(alert?.textContent).toContain("remote: policy denied");
});

it.each([true, false])("shows the default cleanup choice only when safe (safe: %s)", available => {
  const h = mount(true, "", [], undefined, false, { available, default: true, ...(available ? {} : { reason: "worktree_dirty" }) });
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  const input = active()!.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
  expect(document.getElementById(input.getAttribute("aria-labelledby")!)?.textContent).toBe("Delete worktree folder");
  expect(input.disabled).toBe(!available);
  expect(input.checked).toBe(available);
  if (!available) expect(document.getElementById(input.getAttribute("aria-describedby")!)?.textContent).toContain("uncommitted or untracked");
  button("Confirm merge into main").click();
  expect(h.script.commands.at(-1)?.payload).toMatchObject({ type: "integrate", deleteWorktree: available });
});

it.each([
  { name: "an uncommitted accepted result", files: 3, branchCommit: null, note: "Will be committed after confirmation", row: "Worktree has 3 uncommitted files" },
  { name: "a result committed at acceptance", files: 0, branchCommit: { sha: "abc", branch: "cw/task" }, note: "Accepted result is committed on the task branch", row: "Worktree is clean" },
  { name: "a refused commit", files: 1, branchCommit: { state: "refused" as const, code: "workspace_drift", reason: "The worktree changed after this result was accepted, so nothing was committed." }, note: "The worktree changed after this result was accepted, so nothing was committed.", row: "Worktree has 1 uncommitted file" },
])("says what Finish does with a bound task worktree holding $name", async c => {
  const h = mount(true, "", [], undefined, false, { available: c.files === 0, default: true, ...(c.files ? { reason: "worktree_dirty" } : {}) });
  const updated = structuredClone(h.state);
  updated.tasks[0].acceptance = { version: 1, digest: "digest", branchCommit: c.branchCommit };
  updated.repos[0].checkouts[1].files = Array.from({ length: c.files }, (_, i) => ({ path: `f${i}.txt`, status: "M" as const, stage: "unstaged" as const, add: 1, del: 0, hunks: [] }));
  h.script.emit(projection("2", updated));
  await settle();
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  const row = [...active()!.querySelectorAll(".chk")].find(r => r.textContent?.startsWith(c.row));
  expect(row?.querySelector(".src")?.textContent).toBe(c.note);
  expect(active()!.textContent).not.toContain("Commit the worktree changes before merging");
});

it("offers deleting the worktree folder when its only local work is the accepted result committed at confirmation", () => {
  const h = mount(true, "", [], undefined, false, { available: true, default: true, afterCommit: true });
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  const input = active()!.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
  expect(input.disabled).toBe(false);
  expect(input.checked).toBe(true);
  expect(document.getElementById(input.getAttribute("aria-describedby")!)?.textContent).toContain("Removed after the accepted result is committed and merged");
  button("Confirm merge into main").click();
  expect(h.script.commands.at(-1)?.payload).toMatchObject({ type: "integrate", deleteWorktree: true });
});

it("lists the ignored local files that deleting the worktree folder also removes", () => {
  const h = mount(true, "", [], undefined, false, { available: true, default: true, ignored: ["node_modules", "dist", ".next"], ignoredCount: 10 });
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  const input = active()!.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
  expect(input.disabled).toBe(false);
  expect(document.getElementById(input.getAttribute("aria-describedby")!)?.textContent).toContain("Also removes ignored local files: node_modules, dist, .next, … (10)");
});

it("names the files that block deleting the worktree folder", () => {
  const h = mount(true, "", [], undefined, false, { available: false, default: true, reason: "worktree_dirty", detail: "Has 3 untracked files: a, b, c" });
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  const input = active()!.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
  expect(input.disabled).toBe(true);
  expect(document.getElementById(input.getAttribute("aria-describedby")!)?.textContent).toBe("Has 3 untracked files: a, b, c");
});

it("compares with a moved target and confirms in one click, then says Cortex is updating the task", async () => {
  const h = mount(true, "", [], undefined, false, { available: true, default: true, afterCommit: true });
  const updated = structuredClone(h.state);
  updated.tasks[0].integrationFacts = { ...updated.tasks[0].integrationFacts!, behindTarget: 11 };
  h.script.emit(projection("2", updated));
  await settle();
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  expect(active()!.textContent).not.toContain("Not compared with");
  expect(active()!.textContent).toContain("Behind main by 11 commits");
  expect(active()!.querySelector("[data-finish-update]")?.textContent).toContain("into the task branch first");
  const confirm = button("Confirm merge into main");
  expect(confirm.getAttribute("aria-disabled")).toBeNull();
  confirm.click();
  expect(h.script.commands.at(-1)?.payload).toMatchObject({ type: "integrate", method: "squash" });
  h.script.receipt(true, undefined, "updating_from_target", "main moved on.");
  await settle();
  // The dialog stays open and says what happens; there is nothing disabled to press.
  expect(active()).not.toBeNull();
  expect(active()!.querySelector("[data-finish-updating]")?.textContent).toContain("Updating from main…");
  expect(active()!.textContent).toContain("Finish will be available when the new result is ready");
  expect(button("Confirm merge into main")).toBeUndefined();
  button("Close").click();
  expect(active()).toBeNull();
});

it("says Cortex merges by itself once checks pass when the confirmation stays armed", async () => {
  const h = mount(true, "", [], undefined, false, { available: true, default: true, afterCommit: true });
  const updated = structuredClone(h.state);
  updated.tasks[0].integrationFacts = { ...updated.tasks[0].integrationFacts!, behindTarget: 2 };
  h.script.emit(projection("2", updated));
  await settle();
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  button("Confirm merge into main").click();
  h.script.receipt(true, undefined, "updating_from_target", "main moved on. Cortex merges into main by itself when the fresh checks pass.",
    { updatingTarget: { target: "main", merges: true } });
  await settle();
  const note = active()!.querySelector("[data-finish-updating]")?.textContent ?? "";
  expect(note).toContain("Updating from main… then merging automatically when checks pass");
  expect(note).toContain("Nothing else is needed from you");
  expect(note).not.toContain("Cortex");
  expect(button("Confirm merge into main")).toBeUndefined();
});

it("says a confirmed merge waits for another task's files instead of showing a refusal", async () => {
  const h = mount(true, "", [], undefined, false, { available: true, default: true, afterCommit: true });
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  button("Confirm merge into main").click();
  // The service's own sentence names the program; the dialog must render its own neutral copy.
  h.script.receipt(true, undefined, "queued_for_release", "Cortex will merge into main as soon as «Backfill» finishes writing 2 files",
    { queuedSquash: { target: "main", holder: "h", holderTitle: "Backfill", files: 2 } });
  await settle();
  expect(active()).not.toBeNull();
  const queued = active()!.querySelector("[data-finish-queued]")?.textContent ?? "";
  expect(queued).toContain("The merge into main will run as soon as «Backfill» finishes writing 2 files");
  expect(queued).not.toContain("Cortex");
  expect(active()!.textContent).not.toContain("still using this checkout");
  expect(button("Confirm merge into main")).toBeUndefined();
  button("Close").click();
  expect(active()).toBeNull();
});

it("reads an older saved queued sentence as neutral copy", async () => {
  const h = mount(true, "", [], undefined, false, { available: true, default: true, afterCommit: true });
  const updated = structuredClone(h.state);
  updated.tasks[0] = { ...updated.tasks[0], merge: { ...stoppedMerge(), gitState: "completed", finished: true,
    queuedSquash: { ref: "qs-1", state: "waiting", holder: "h", holderTitle: "Backfill", files: 2, targetBranch: "main",
      text: "Cortex will merge into main as soon as «Backfill» finishes writing 2 files" } } };
  h.script.emit(projection("2", updated));
  await settle();
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  const note = active()!.querySelector("[data-finish-queued]")?.textContent ?? "";
  expect(note).toContain("The merge into main will run as soon as «Backfill» finishes writing 2 files");
  expect(note).not.toContain("Cortex");
});

it.each([
  { status: "working" as const, text: "Updating from main…", open: false },
  { status: "needs_you" as const, text: "Waiting for your answer in the conversation", open: true },
])("shows a Finish update in progress plainly ($status)", async c => {
  const h = mount(true, "", [], undefined, false, { available: true, default: true });
  const updated = structuredClone(h.state);
  updated.tasks[0] = { ...updated.tasks[0], status: c.status, executionId: "e", conflict: "resolving", acceptance: null,
    merge: { ...stoppedMerge(), into: "cw/task", finishUpdate: { target: "main" }, handoff: { state: "active", requestId: "finish-update-mc_1", executionId: "e", sourceRevision: "a", targetRevision: "b", manifest: { sourceRevision: "a", targetRevision: "b", paths: ["a.txt"], complete: true, truncated: false } } } };
  h.script.emit(projection("2", updated));
  await settle();
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  const note = active()!.querySelector("[data-finish-updating]");
  expect(note?.textContent).toContain(c.text);
  expect(active()!.querySelector('button[aria-disabled="true"]')).toBeNull();
  expect(!!button("Open the conversation")).toBe(c.open);
  if (c.open) { button("Open the conversation").click(); expect(h.ws.go).toHaveBeenCalled(); }
});

it("words the worktree actions in English whatever the locale", () => {
  expect(workspaceCopy("deleteWorktreeFolder", "ru-RU")).toBe("Delete worktree folder");
  expect(workspaceCopy("closeDeleteWorktreeFolder", "ru")).toBe("Close and delete worktree folder");
});

const paidReason = "paid live check not requested by the owner";
const skipped: Check[] = [
  { name: "Live desktop", outcome: "not_run", kind: "policy", detail: paidReason, technicalReason: paidReason, rerunnable: false },
  { name: "Manual smoke", outcome: "not_run", kind: "manual", detail: "The owner did not authorize this step." },
  { name: "Runtime test", outcome: "not_run", kind: "automated", detail: "", technicalReason: "Executable unavailable", rerunnable: false },
  { name: "Verification", outcome: "passed", detail: "" },
];

it.each([{ kind: "accept", taskId: "t" }, { kind: "merge", taskId: "t", how: "squash" }] as const)(
  "$kind lists each skipped check with its own status and reason",
  dialog => {
    const h = mount(false, "origin", [...skipped, ...(dialog.kind === "accept" ? [{ name: "Open check", outcome: "unverified", detail: "Incomplete receipt" } as const] : [])],
      { accept: true, reason: null, unblockAction: null, acknowledgeOpenChecks: dialog.kind === "accept" });
    h.open(dialog);
    expect(active()!.textContent).toContain("1 passed, 3 not run");
    const rows = [...active()!.querySelectorAll(".ws-rows .l-row")];
    expect(rows.map(row => [row.querySelector(".l-row-t")?.textContent, row.querySelector(".l-row-d")?.textContent])).toEqual([
      ["Live desktop", `Not run: ${paidReason}`],
      ["Manual smoke", "Not run: The owner did not authorize this step."],
      ["Runtime test", "Not run: Executable unavailable"],
      ...(dialog.kind === "accept" ? [["Open check", "Incomplete receipt"]] : []),
    ]);
    expect(active()!.querySelector('input[type="checkbox"]') !== null).toBe(dialog.kind === "accept");
  },
);

it("confirms the displayed SSH URL and sends one push request for the current branch", async () => {
  const remote = "git@github.com:igovet/cortex-orch-acp.git";
  const h = mount(true, remote);
  h.open({ kind: "push", checkoutId: "p:main" });
  expect(active()?.textContent).toContain(`Push dev to ${remote}?`);
  button("Push").click();
  expect(h.script.commands).toHaveLength(1);
  expect(h.script.commands[0].payload).toEqual({ type: "git_push", checkoutId: "p:main", remote, branch: "dev", confirmed: true, summary: "" });
  h.script.receipt(true);
  await settle();
  expect(active()).toBeNull();
});

it("passes the edited summary to the Pull and push confirmation action", async () => {
  const remote = "git@github.com:example/project.git";
  const h = mount(true, remote);
  const seen: unknown[] = [];
  h.open({ kind: "push", checkoutId: "p:main", pullFirst: async push => { seen.push(push); return true; } });
  const field = active()!.querySelector("textarea")!;
  field.value = "Owner-reviewed outgoing changes";
  field.dispatchEvent(new Event("input", { bubbles: true }));
  button("Pull and push").click();
  await settle();
  expect(seen).toEqual([{ type: "git_push", checkoutId: "p:main", remote, branch: "dev", confirmed: true, summary: field.value }]);
  expect(active()).toBeNull();
});

it("refuses an over-limit Push summary with visible words and sends a summary at the limit whole", async () => {
  const remote = "git@github.com:example/project.git";
  const h = mount(true, remote);
  h.open({ kind: "push", checkoutId: "p:main" });
  await settle();
  expect(active()!.textContent).toContain("up to 8,000 bytes");
  const field = active()!.querySelector("textarea")!;
  // Two-byte characters reach the byte limit at half as many characters.
  const atLimit = `Owner summary\n\n${"é".repeat((PUSH_SUMMARY_MAX_BYTES - 15) / 2)}.`;
  expect(new TextEncoder().encode(atLimit).length).toBe(PUSH_SUMMARY_MAX_BYTES);
  field.value = `${atLimit}é`;
  field.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  const status = active()!.querySelector('[role="status"]')!;
  expect(status.textContent).toBe("The summary is 8,002 bytes. Shorten it to 8,000 bytes or fewer to push; nothing is cut automatically.");
  expect(field.getAttribute("aria-invalid")).toBe("true");
  expect(button("Push").getAttribute("aria-disabled")).toBe("true");
  expect(button("Push").getAttribute("data-why")).toBe(status.textContent);
  button("Push").click();
  expect(h.script.commands).toHaveLength(0);
  field.value = atLimit;
  field.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  expect(field.getAttribute("aria-invalid")).toBeNull();
  button("Push").click();
  expect(h.script.commands.map(c => c.payload)).toEqual([{ type: "git_push", checkoutId: "p:main", remote, branch: "dev", confirmed: true, summary: atLimit }]);
  h.script.receipt(true);
  await settle();
  expect(active()).toBeNull();
});

it.each(["native", "key"])("connection (%s) stays open pending/refused, then closes and returns focus only on success", async auth => {
  const h = mount();
  h.open({kind:"add-connection"});
  if (auth === "key") { button("API key").click(); type('[aria-label="Connection name"]', "Work"); type('[aria-label="API key"]', "fixture-only"); }
  const action = auth === "key" ? "Save API-key connection" : "Recheck native login and connect";
  button(action).click(); button("Checking…").click();
  expect(h.actions).toHaveLength(1);
  expect(h.actions[0]).toMatchObject({op:"engine.connection",params:{action:auth === "key" ? "add_key" : "recheck",engine:"claude-agent-acp"}});
  expect(active()).not.toBeNull();
  expect(button("Checking…").disabled).toBe(true);
  h.actions[0].reject(new Error("Refused")); await settle();
  expect(active()?.querySelector('[role="alert"]')?.textContent).toContain("not confirmed");
  if (auth === "key") {
    expect(active()?.querySelector<HTMLInputElement>('[aria-label="Connection name"]')?.value).toBe("Work");
    expect(active()?.querySelector<HTMLInputElement>('[aria-label="API key"]')?.value).toBe("");
    type('[aria-label="API key"]', "fixture-retry");
  }
  button(action).click();
  h.actions[1].resolve({connectionId:"fixture"}); await settle();
  expect(active()).toBeNull();
  expect(document.activeElement).toBe(h.trigger());
});

it.each(["confirm", "prompt"] as const)("%s callbacks keep a refusal open and close an acknowledged action", async kind => {
  const h = mount();
  const command = { type: "rename_machine" as const, machineId: h.state.machines[0].id, name: "Desk" };
  const go = () => h.ws.run(command).then(r => r.ok);
  h.open(kind === "confirm" ? { kind, title: "Stop worker?", note: "One worker", action: "Confirm", go } : { kind, title: "Stop command?", label: "Reason", action: "Confirm", go });
  if (kind === "prompt") type("input", "Keep the reason");
  button("Confirm").click(); h.script.receipt(false); await settle();
  expect(active()?.querySelector('[role="alert"]')?.textContent).toBe("Refused");
  button("Confirm").click(); h.script.receipt(true); await settle();
  expect(active()).toBeNull();
  expect(document.activeElement).toBe(h.trigger());
});

it.each(["confirm", "prompt"] as const)("%s runs once per press, shows a failed action and stays usable", async kind => {
  const h = mount();
  let calls = 0, fail = true;
  const go = () => { calls++; return fail ? Promise.reject(new Error("The service is unreachable.")) : Promise.resolve(true); };
  h.open(kind === "confirm" ? { kind, title: "Stop worker?", note: "One worker", action: "Confirm", go } : { kind, title: "Stop command?", label: "Reason", action: "Confirm", go });
  if (kind === "prompt") type("input", "Keep the reason");
  const press = button("Confirm");
  press.click(); press.click(); await settle();
  expect(calls).toBe(1);
  expect(active()?.querySelector('[role="alert"]')?.textContent).toBe("The service is unreachable.");
  expect(button("Confirm").getAttribute("aria-busy")).toBeNull();
  fail = false;
  button("Confirm").click(); await settle();
  expect(calls).toBe(2);
  expect(active()).toBeNull();
});

it("a confirmation that finishes after the owner moved to another dialog does not close that dialog", async () => {
  const h = mount();
  let finish!: (done: boolean) => void;
  h.open({ kind: "confirm", title: "Stop worker?", note: "One worker", action: "Confirm", go: () => new Promise<boolean>(resolve => { finish = resolve; }) });
  button("Confirm").click(); await settle();
  h.open({ kind: "branch", projectId: "p" }); await settle();
  finish(true); await settle();
  expect(active()?.textContent).toContain("Create branch");
});

it("unsaved settings keep the dialog, destination and draft after a save refusal", async () => {
  const h = mount(), key = h.state.machines[0].id + ":routing";
  h.ws.settings.setDraft(key, { kept: true });
  h.ws.settings.register({ key, dirty: () => true, save: () => h.ws.run({ type: "rename_machine", machineId: h.state.machines[0].id, name: "Desk" }).then(r => r.ok) });
  h.trigger().focus(); h.ws.settings.setPending("/");
  button("Save here").click(); h.script.receipt(false); await settle();
  expect(active()?.querySelector('[role="alert"]')?.textContent).toBe("Refused");
  expect(h.ws.settings.pending()).toBe("/");
  expect(h.ws.settings.draft(key)).toEqual({ kept: true });
  button("Save here").click(); h.script.receipt(true); await settle();
  expect(active()).toBeNull();
  expect(h.ws.go).toHaveBeenCalledWith("/", { force: true });
  expect(document.activeElement).toBe(h.trigger());
});

it("cancellation returns focus and a reopened dialog does not repeat an old refusal", async () => {
  const h = mount();
  h.open({ kind: "push", checkoutId: "p:main" });
  button("Push").click(); h.script.receipt(false); await settle();
  active()!.dispatchEvent(new Event("cancel", { cancelable: true }));
  expect(active()).toBeNull();
  expect(document.activeElement).toBe(h.trigger());
  h.open({ kind: "push", checkoutId: "p:main" });
  expect(active()?.querySelector('[role="alert"]')).toBeNull();
});

it("unmount closes the native dialog; a removed trigger falls back to the page", () => {
  let visible!: (value: boolean) => void;
  const root = document.createElement("div"); document.body.append(root);
  const trigger = document.createElement("button"); document.body.append(trigger); trigger.focus();
  dispose = render(() => {
    const [open, setOpen] = createSignal(true); visible = setOpen;
    return <><main tabindex="-1" /><Modal open={open()} onClose={() => setOpen(false)} label="Test"><input data-autofocus /></Modal></>;
  }, root);
  trigger.remove(); visible(false);
  expect(document.activeElement).toBe(document.querySelector("main"));
  trigger.focus(); visible(true);
  const dialog = active()!;
  dispose(); dispose = undefined;
  expect(dialog.open).toBe(false);
});

it("names every dialog by its visible title, following it as it changes, and by its label only without one", async () => {
  const [who, setWho] = createSignal("backend-dev");
  const [headed, setHeaded] = createSignal(true);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Modal open onClose={() => {}} label="Stop this worker?">
    {headed() ? <div class="dlg-h"><h2>Stop {who()}?</h2></div> : <p>No title</p>}<button data-autofocus>Keep working</button>
  </Modal>, root);
  await settle();
  const dialog = active()!;
  const name = () => { const by = dialog.getAttribute("aria-labelledby"); return by ? document.getElementById(by)?.textContent : dialog.getAttribute("aria-label"); };
  expect(name()).toBe("Stop backend-dev?");
  expect(dialog.hasAttribute("aria-label")).toBe(false);
  expect(dialog.getAttribute("data-dialog")).toBe("Stop this worker?");
  setWho("frontend-dev"); await settle();
  expect(name()).toBe("Stop frontend-dev?");
  setHeaded(false); await settle();
  expect(dialog.hasAttribute("aria-labelledby")).toBe(false);
  expect(name()).toBe("Stop this worker?");
});

it("a stale-result refusal offers Rerun checks inside the finish dialog and sends rerun_check", async () => {
  const h = mount(true, undefined, [{ name: "Unit", outcome: "passed", detail: "", kind: "automated", command: ["npm", "test"], rerunnable: true }]);
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  button("Confirm merge into main").click();
  await settle();
  h.script.receipt(false, undefined, "workspace_drift", "Files changed after acceptance. Rerun checks and accept the new result.");
  await settle();
  expect(active()).not.toBeNull();
  const rerun = button("Rerun checks");
  expect(rerun).toBeTruthy();
  rerun.click();
  await settle();
  expect(h.script.commands.at(-1)?.payload).toMatchObject({ type: "rerun_check", taskId: "t", digest: "digest", checkIndex: 0 });
});

it("keeps a successful push separate from a Finish refusal requiring review of the updated branch", async () => {
  const h = mount(true, "origin", [
    { name: "Unit", outcome: "passed", detail: "" }, { name: "Build", outcome: "passed", detail: "" },
  ]);
  h.open({ kind: "push", checkoutId: "p:main" });
  button("Push").click();
  h.script.receipt(true);
  await settle();
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  expect(active()?.querySelector('[role="alert"]')).toBeNull();
  const confirm = button("Confirm merge into main");
  expect(confirm.hasAttribute("aria-disabled")).toBe(false);
  confirm.click();
  const reads = vi.spyOn(h.script.port, "query");
  const message = "The task branch was updated from the target. Rerun checks and review it before merging.";
  h.script.receipt(false, undefined, "review_required", message);
  await settle();
  expect(active()?.querySelector('[role="alert"]')?.textContent).toBe(message);
  expect(h.ws.store.receipt()).toBeNull();
  expect(reads).toHaveBeenCalledWith("project.facts", expect.objectContaining({ projectId: "p", taskId: "t", fresh: true, git: true }));
  expect(active()?.textContent).toContain("Recorded checks for v1");
  expect(confirm.getAttribute("aria-disabled")).toBe("true");
  confirm.click();
  expect(h.script.commands.filter(c => c.operation === "integrate")).toHaveLength(1);
  button("Review changes and checks").click();
  expect(h.ws.go).toHaveBeenCalledWith(expect.objectContaining({ task: "t", tab: "changes", sub: "diff" }));
  expect(active()).toBeNull();
});

it("shows the recorded review requirement when Finish opens again and follows the fresh result", async () => {
  const h = mount(false, "origin", [{ name: "Build", outcome: "passed", detail: "" }], {
    accept: false, unblockAction: "request_changes", reason: "Request fresh checks and review.",
  });
  h.open({ kind: "merge", taskId: "t", how: "squash" });
  expect(button("Review changes and checks")).toBeTruthy();
  expect(active()?.textContent).toContain("Recorded checks for v1");
  const updated = structuredClone(h.state);
  updated.tasks[0].result!.version = 2;
  updated.tasks[0].reviewActions = { accept: true, reason: null, unblockAction: null };
  h.script.emit(projection("2", updated));
  await settle();
  expect(active()?.querySelector('[role="alert"]')).toBeNull();
  expect(button("Review changes and checks")).toBeUndefined();
});

const deleteDialog = () => {
  const h = mount(true, "origin", [], undefined, false, { available: true, default: true });
  const wt = h.state.repos[0].checkouts[1];
  wt.taskId = "t"; wt.ahead = 2;
  wt.files = [{ path: "a.ts", status: "M", add: 1, del: 0, hunks: [], stage: "unstaged" }];
  return h;
};
const choose = (label: string) => { const r = [...active()!.querySelectorAll<HTMLInputElement>('input[type="radio"]')][label === "discard" ? 1 : 0]; r.checked = true; r.dispatchEvent(new Event("change", { bubbles: true })); };

it("sends the owner's discard choice and shows a refusal inside the dialog", async () => {
  const h = deleteDialog();
  h.open({ kind: "delete", checkoutId: "p:wt:task" });
  expect(button("Delete and discard 1 file, 2 commits")).toBeUndefined();
  choose("discard");
  await settle();
  button("Delete and discard 1 file, 2 commits").click();
  expect(h.script.commands.at(-1)?.payload).toMatchObject({ type: "delete_worktree", checkoutId: "p:wt:task", confirmed: true, discard: true });
  h.script.receipt(false, undefined, "worktree_in_use", "sleep (process 7) is still running in this worktree.");
  await settle();
  expect(active()?.querySelector('[role="alert"]')?.textContent).toContain("still running in this worktree");
  button("Delete and discard 1 file, 2 commits").click();
  h.script.receipt(true);
  await settle();
  expect(active()).toBeNull();
});

it("offers no delete button for a live task or the main checkout, and says why", async () => {
  const live = deleteDialog();
  live.state.tasks[0].process = "live";
  live.open({ kind: "delete", checkoutId: "p:wt:task" });
  await settle();
  expect(active()?.textContent).toContain("is still running in this worktree");
  expect(button("Delete worktree")).toBeUndefined();
  expect(button("Delete and discard 1 file, 2 commits")).toBeUndefined();
  dispose?.(); dispose = undefined; document.body.innerHTML = "";
  const main = deleteDialog();
  main.open({ kind: "delete", checkoutId: "p:main" });
  await settle();
  expect(active()?.textContent).toContain("not a separate worktree");
  expect(button("Delete worktree")).toBeUndefined();
});
