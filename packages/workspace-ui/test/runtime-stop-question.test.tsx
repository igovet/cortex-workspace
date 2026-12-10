import { render } from "solid-js/web";
import { afterEach, expect, it, vi } from "vitest";
import { emptyWorkspace, emptySession, LOCAL_MACHINE_ID, mapDecision, type Decision, type Worker } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { flush, projection, scriptedPort, withTask } from "./support";

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); document.body.innerHTML = ""; localStorage.clear(); vi.restoreAllMocks(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };

const reviewer: Worker = {
  id: "w-review", taskId: "t", executionId: "e", role: "code-reviewer", status: "completed", lane: "review", goal: "Review", now: null, waitsFor: null, scope: [], route: null, attempt: null,
  elapsedMs: null, runningSince: null, context: null, usage: null, result: { summary: "Blocked", checks: [], reportId: "r_2413b9f526b9" }, activity: [],
};
const wire = (patch: Record<string, unknown>) => mapDecision({ decisionId: "wd_q2", kind: "question", questionId: "q2", batchId: null, executionId: "e", acpSessionId: "s", scope: "task",
  prompt: "The task stopped: the independent review blocked the result.\n\nWhat happened: The reviewer did not accept the result.\n\nWhat you can do:\n1. Continue (recommended) — address the findings.\n2. Finish — close as is.\n\nWhat should happen next?",
  options: [{ optionId: "o1", label: "Continue: let the coordinator decide how to proceed", detail: "address the findings: the coordinator plans the fixes", action: "continue", recommended: true },
    { optionId: "o2", label: "Finish: close the task as is, without certifying unfinished work", detail: "the review findings stay unaddressed", action: "finish" }],
  version: "1", ownerEpoch: "1", requirementRevision: "1", status: "pending", allowedOperations: ["decisions.answer"], runtimeStop: true,
  headline: "The task stopped: the independent review blocked the result.", ...patch });

function world(decisions: Decision[]) {
  const state = withTask(emptyWorkspace(), "Fixture task");
  state.machines[0].connection = "connected";
  state.tasks[0].status = "needs_you"; state.tasks[0].process = "live";
  state.workers = [reviewer];
  const session = emptySession("t");
  session.timeline = decisions.map(d => ({ id: `e-${d.id}`, kind: "decision" as const, decisionId: d.id }));
  session.decisions = decisions;
  state.sessions = [session];
  return state;
}
async function mount(decisions: Decision[]) {
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} />, root);
  await settle(); p.emit(projection("1", world(decisions))); await settle();
  return p;
}

// The runtime's stop question explains itself: each answer says what it does, the recommended one is marked, and what the
// question names (the review report, the blocking task, the denied path) can be opened from the card.
it("shows each answer's consequence and the recommendation, and opens the review findings and the blocking task", async () => {
  const stop = wire({ targets: [{ kind: "report", reportId: "r_2413b9f526b9", role: "code-reviewer" }, { kind: "task", taskId: "t2", title: "Format all tests", runtimeTaskId: "x" },
    { kind: "task", taskId: "t", title: "Current task" }, { kind: "rule", path: "docs/**" }, { kind: "task", title: "no id" }] });
  expect(stop.targets).toHaveLength(4);
  await mount([stop]);
  const card = document.querySelector(".task-panel .timeline .dc-panel")!;
  expect(card.textContent).toContain("What happened: The reviewer did not accept the result.");
  const options = [...card.querySelectorAll(".opt")];
  expect(options[0].textContent).toContain("Recommended");
  expect(options[0].querySelector(".sub")?.textContent).toBe("address the findings: the coordinator plans the fixes");
  expect(options[1].textContent).not.toContain("Recommended");
  expect(options[1].querySelector(".sub")?.textContent).toBe("the review findings stay unaddressed");
  expect(card.textContent).toContain("Writing denied by your rule: docs/**");
  const links = [...card.querySelectorAll<HTMLAnchorElement>(".ws-dc-targets a")];
  expect(links.map(a => a.textContent)).toEqual(["Open review findings", "Open task “Format all tests”"]);
  links[0].click(); await settle();
  expect(location.pathname).toBe(`/m/${LOCAL_MACHINE_ID}/t/t`);
  const report = document.querySelector<HTMLDialogElement>('dialog[data-dialog="Worker report"]')!;
  expect(report.open).toBe(true);
  report.querySelector<HTMLButtonElement>('[aria-label="Close report"]')!.click();
  await settle();
  expect(document.activeElement).toBe(links[0]);
  document.querySelector<HTMLAnchorElement>(".task-panel .ws-dc-targets a:nth-of-type(2)")!.click(); await settle();
  expect(location.pathname).toBe(`/m/${LOCAL_MACHINE_ID}/t/t2`);
});

it.each([["en", "ru-RU", "Recommended", ""], ["ru", "en-US", "Recommended", "fullstack-dev"], [undefined, "ru-RU", "Recommended", ""]])(
  "marks but does not select the recommendation for language %s in a %s browser",
  async (language, locale, badge, askedBy) => {
    vi.spyOn(navigator, "language", "get").mockReturnValue(locale);
    const question = wire({ runtimeStop: false, headline: undefined, ...(language && { language }), askedBy, prompt: "Which layout?",
      options: [{ optionId: "o1", label: "Compact" }, { optionId: "o2", label: "Spacious", recommended: true }] });
    await mount([question]);
    const options = [...document.querySelectorAll('[role="radio"]')];
    expect(options).toHaveLength(2);
    expect(options[0].querySelector(".ws-dc-rec")).toBeNull();
    expect(options[1].querySelector(".ws-dc-rec")?.textContent).toBe(badge);
    expect(options.map(o => o.getAttribute("aria-checked"))).toEqual(["false", "false"]);
  },
);

// An option the coordinator marked as waiting on something outside the task says it pauses the task; no other option does.
it("marks only the option that pauses the task", async () => {
  const question = wire({ runtimeStop: false, headline: undefined, prompt: "Leave the task open until the pull request is updated?",
    options: [{ optionId: "o1", label: "Continue after the PR update", after: "pause" }, { optionId: "o2", label: "Close the task" }] });
  expect(question.options.map(o => o.pauses)).toEqual([true, undefined]);
  await mount([question]);
  const options = [...document.querySelectorAll('[role="radio"]')];
  expect(options[0].querySelector("[data-pauses-task]")?.textContent).toBe("Pauses the task");
  expect(options[1].querySelector("[data-pauses-task]")).toBeNull();
  expect(options.map(o => o.getAttribute("aria-checked"))).toEqual(["false", "false"]);
});

// A stop question the runtime replaced says so and shows its one-line reason, never the whole earlier text as a bare line.
it("reads a replaced runtime question as replaced by the one below, and another withdrawn one by its first line", async () => {
  const replaced = mapDecision({ decisionId: "wd_q1", kind: "question", questionId: "q1", batchId: null, executionId: "e", acpSessionId: "s", scope: "task",
    prompt: "The task stopped: the independent review blocked the result.\n\nWhat happened: details", options: [{ optionId: "o", label: "Continue" }, { optionId: "p", label: "Finish" }],
    version: "1", ownerEpoch: "1", requirementRevision: "1", status: "superseded", allowedOperations: [], replacedBy: "wd_q2", headline: "The task stopped: the independent review blocked the result." });
  const withdrawn = mapDecision({ decisionId: "wd_q0", kind: "question", questionId: "q0", batchId: null, executionId: "e", acpSessionId: "s", scope: "task",
    prompt: "Which port?\nmore", options: [{ optionId: "o", label: "80" }, { optionId: "p", label: "443" }], version: "1", ownerEpoch: "1", requirementRevision: "1", status: "superseded", allowedOperations: [] });
  await mount([withdrawn, replaced, wire({})]);
  const lines = [...document.querySelectorAll(".task-panel .timeline .answered")].map(e => e.textContent);
  expect(lines).toEqual(["Withdrawn: Which port?", "Replaced by the question below: The task stopped: the independent review blocked the result."]);
});

// A worker checkout's irreversible discard shows what it deletes and is sent only after an explicit confirmation.
it("lists the files a discard deletes and keeps the answer unsendable until the owner confirms", async () => {
  const discard = (savePatch: boolean) => ({ files: ["src/a.rs", "notes.txt"], file_count: 2, commits: 1, bytes: 2048, digest: "d", save_patch: savePatch });
  const question = wire({ runtimeStop: false, headline: undefined, prompt: "Which checkout recovery should we run?",
    options: [{ optionId: "o1", label: "Keep the worktree and continue" },
      { optionId: "o2", label: "Discard the worktree and its changes", detail: "Deletes it permanently.", action: "discard_worktree", destructive: true, discard: discard(false) }] });
  expect(question.options[1].destructive).toBe(true);
  expect(question.options[1].discard).toMatchObject({ files: ["src/a.rs", "notes.txt"], fileCount: 2, bytes: 2048, savePatch: false });
  const p = await mount([question]);
  const send = () => document.querySelector<HTMLButtonElement>('button[aria-label="Send answer"]')!;
  const held = () => send().disabled || send().getAttribute("aria-disabled") === "true" || !!send().dataset.why;
  const radios = [...document.querySelectorAll<HTMLButtonElement>('[role="radio"]')];
  expect(document.querySelector("[data-discard-confirmation]")).toBeNull();
  radios[1].click(); await settle();
  const panel = document.querySelector("[data-discard-confirmation]")!;
  expect(panel.textContent).toContain("permanently deletes the worktree");
  expect(panel.textContent).toContain("2 changed files, 2.0 KiB, 1 unmerged commit will be lost.");
  expect([...panel.querySelectorAll("li")].map(li => li.textContent)).toEqual(["src/a.rs", "notes.txt"]);
  expect(held()).toBe(true);
  expect(send().dataset.why ?? send().title).toContain("Confirm the deletion");
  const box = panel.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
  box.click(); await settle();
  expect(box.checked).toBe(true);
  expect(held()).toBe(false);
  radios[0].click(); await settle();
  expect(document.querySelector("[data-discard-confirmation]")).toBeNull();
  radios[1].click(); await settle();
  expect(document.querySelector<HTMLInputElement>("[data-discard-confirmation] input")!.checked).toBe(false);
  expect(p).toBeTruthy();
});
