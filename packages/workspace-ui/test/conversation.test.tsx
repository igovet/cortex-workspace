import { render } from "solid-js/web";
import { afterEach, expect, it } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID, type Decision, type ResultTextPage, type ResultTextRead, type Sprint, type Task, type WorkspaceCommand } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { flush, projection, scriptedPort, withTask } from "./support";

// The task screen read as a conversation: decisions and results inline, one composer, details one activation away.
let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; localStorage.clear(); });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };
const $ = <T extends Element = HTMLElement>(selector: string) => document.querySelector<T>(selector);
const all = <T extends Element = HTMLElement>(selector: string) => [...document.querySelectorAll<T>(selector)];
const named = (label: string) => all<HTMLButtonElement>("button").find(b => b.getAttribute("aria-label") === label || b.textContent?.trim() === label);

const question = (patch: Partial<Decision> = {}): Decision => ({ id: "d1", kind: "question", from: "QA Engineer", workerId: null, at: null, text: "Which concurrency level?", options: [{ label: "50 parallel", optionId: "o1" }, { label: "200 parallel", optionId: "o2" }], answer: null, withdrawn: false, ...patch });
const result = { version: 1, digest: "d", summary: "Locked the refresh path.", checks: [] } as unknown as Task["result"];

function world(task: Partial<Task>, decisions: Decision[] = []) {
  const state = withTask(emptyWorkspace(), "Fix token refresh race");
  Object.assign(state.tasks[0], task);
  const session = emptySession("t");
  session.decisions = decisions;
  session.timeline = decisions.map(d => ({ id: `e-${d.id}`, kind: "decision" as const, decisionId: d.id }));
  state.sessions = [session];
  state.machines[0].connection = "connected";
  return state;
}
async function mount(state: ReturnType<typeof world>, draftNamespace?: string[], suffix = "", p = scriptedPort({ capabilities: { everything: true, operations: [] } })) {
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t${suffix}`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} draftNamespace={draftNamespace} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  return p;
}
const live = { status: "working", process: "live", executionId: "e" } as Partial<Task>;
const typeMessage = (text: string) => { const el = $<HTMLTextAreaElement>('.dock [aria-label="Message"]')!; el.value = text; el.dispatchEvent(new Event("input", { bubbles: true })); return el; };
const sent = (p: ReturnType<typeof scriptedPort>) => p.commands.map(c => c.payload as WorkspaceCommand).filter(c => c.type === "send_message") as Extract<WorkspaceCommand, { type: "send_message" }>[];

it("with streaming off, shows recorded replies at closure while tools and questions remain live", async () => {
  localStorage.setItem("cw.ws.streamingText", "false");
  const state = world(live, [question()]);
  const session = state.sessions[0];
  session.timeline.unshift(
    { id: "older", kind: "cortex", text: "Older recorded reply." },
    { id: "active", kind: "cortex", text: "Fragment under construction", streaming: true },
    { id: "tool", kind: "fold", text: "Read a file", steps: ["Read a file"] },
  );
  const port = await mount(state);
  const feed = $(".timeline")!;
  expect(feed.textContent).toContain("Older recorded reply.");
  expect(feed.textContent).toContain("Read a file");
  expect(feed.textContent).toContain("Which concurrency level?");
  expect(feed.textContent).not.toContain("Fragment under construction");

  const settled = structuredClone(state);
  settled.sessions[0].timeline[1] = { id: "active", kind: "cortex", text: "The complete recorded reply." };
  port.emit(projection("2", settled));
  await settle();
  expect(feed.textContent).toContain("The complete recorded reply.");
  expect(feed.textContent).toContain("Which concurrency level?");
  expect(feed.textContent).not.toContain("Fragment under construction");
});

it("persists a follow-up in the queue while a stop is still in flight", async () => {
  const p = await mount(world({ status: "stopping", process: "live", executionId: "e" }));
  const field = typeMessage("Please keep the migration notes after the stop.");
  expect(field.disabled).toBe(false);
  named("Send after stop")!.click();
  await settle();
  expect(sent(p)).toMatchObject([{ text: "Please keep the migration notes after the stop.", mode: "send_now", resume: true }]);
  expect(p.commands.map(c => c.payload.type)).not.toContain("continue_task");
});

it("starts a draft and queues its guidance without losing the text", async () => {
  const p = await mount(world({ status: "draft", process: "stopped", executionId: null }));
  typeMessage("Start with the existing fixture and report blockers.");
  named("Start")!.click();
  await settle();
  p.receipt();
  await settle();
  p.receipt();
  await settle();
  expect(p.commands.map(c => c.payload.type)).toEqual(["start_task", "send_message"]);
  expect(sent(p)).toMatchObject([{ text: "Start with the existing fixture and report blockers.", mode: "queue" }]);
});

it("uses the header Answer as a shortcut to the only active form", async () => {
  const p = await mount(world(live, [question()]));
  const answer = named("Answer")!;
  const option = $(".conversation-actions button[role=radio]");
  expect(option).not.toBeNull();
  answer.focus();
  answer.click();
  await settle();
  expect(document.activeElement).toBe(option);
  expect($("dialog[open]")).toBeNull();
  expect(all("#decision-d1")).toHaveLength(1);
  expect(p.commands).toHaveLength(0);
});

it("keeps one active decision after late messages and returns settled answers to their history", async () => {
  const state = world(live, [question()]);
  const p = await mount(state);
  const actions = $(".conversation-actions")!;
  const field = actions.querySelector<HTMLTextAreaElement>('[aria-label="Your answer"]')!;
  field.value = "Keep the selected answer draft";
  field.dispatchEvent(new Event("input", { bubbles: true }));
  const session = { ...state.sessions[0], timeline: [...state.sessions[0].timeline, { id: "late", kind: "cortex" as const, text: "Later coordinator message" }] };
  p.emit(projection("2", { ...state, sessions: [session] })); await settle();
  const latest = all(".timeline .ai").find(row => row.textContent?.includes("Later coordinator message"))!;
  expect(latest.compareDocumentPosition(actions) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(all("#decision-d1")).toEqual([actions.querySelector("#decision-d1")]);
  expect(actions.querySelector('[aria-label="Your answer"]')).toBe(field);
  expect(field.value).toBe("Keep the selected answer draft");

  const answered = question({ answer: { text: "Recorded answer", at: 25 } });
  p.emit(projection("3", { ...state, sessions: [{ ...session, decisions: [answered] }] })); await settle();
  const historical = $(".timeline .qa")!;
  expect(historical.textContent).toContain("Recorded answer");
  expect(historical.compareDocumentPosition(latest) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(actions.querySelector("#decision-d1")).toBeNull();
});

it("keeps an earlier result as read-only history while a question waits, and offers no Accept beside it", async () => {
  await mount(world({ ...live, result, workspaceDigest: "d" }, [question()]));
  expect($(".timeline .dc")?.textContent).toContain("Which concurrency level?");
  expect($(".rcard")).toBeNull();
  expect($(".ws-prev-result")?.textContent).toContain("Previous result v1, read-only. A decision is pending.");
  expect(all(".timeline button").some(b => /^Accept/.test(b.textContent?.trim() ?? ""))).toBe(false);
});

it("shows the result inline once nothing is pending", async () => {
  await mount(world({ status: "review", result, workspaceDigest: "d" }));
  expect($(".timeline .rcard")?.textContent).toContain("Result v1");
  expect($(".ws-prev-result")).toBeNull();
});

it("keeps superseded result versions at their original positions and restores them on a fresh read", async () => {
  const first = { ...result!, sourceVersion: "1", summary: "First synthesis" };
  const second = { ...first, version: 2, sourceVersion: "2", kind: "answer" as const, summary: "Second answer" };
  const third = { ...first, version: 3, sourceVersion: "3", summary: "Third synthesis" };
  const marker = (r: typeof first) => ({ id: `result:${r.version + 100}`, kind: "result" as const, sourceEventId: String(r.version + 100), version: String(r.version), text: r.summary });
  const state = world({ status: "done", result: first, executionId: "e", workspaceDigest: "d" });
  state.sessions[0].timeline = [marker(first)];
  const port = await mount(state);
  expect(all(".rcard-b").map(row => row.textContent)).toEqual(["First synthesis"]);
  typeMessage("Give me a second opinion.");
  named("Send message now")!.click();
  await settle();
  expect(sent(port).map(s => s.text)).toEqual(["Give me a second opinion."]);

  const running = world({ ...live, result: { ...second, summary: "Unfinished command observations" } });
  running.sessions[0].timeline = [marker(first), { id: "follow-up", kind: "said", text: "Give me a second opinion." }];
  port.emit(projection("2", { ...state, sessions: running.sessions })); await settle();
  const previous = $<HTMLButtonElement>('.ws-prev-result[data-result-version="1"] .fold')!;
  expect(previous.getAttribute("aria-expanded")).toBe("false");
  expect(previous.compareDocumentPosition($(".timeline .mine")!) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect($(".rcard")).toBeNull();
  previous.click();
  expect($(".ws-past-result-body")?.textContent).toBe("First synthesis");
  port.emit(projection("3", running)); await settle();
  expect(all(".ws-prev-result")).toHaveLength(1);
  expect($('.ws-prev-result[data-result-version="1"] .fold')).toBe(previous);
  expect($(".ws-past-result-body")?.textContent).toBe("First synthesis");

  const finished = world({ status: "done", result: third, executionId: "e", workspaceDigest: "d" });
  finished.sessions[0].timeline = [...running.sessions[0].timeline, marker(second), { id: "another", kind: "said", text: "Keep the details." }, marker(third)];
  dispose?.(); document.body.innerHTML = "";
  await mount(finished);
  expect(all(".rcard-b").map(row => row.textContent)).toEqual(["Third synthesis"]);
  expect(all<HTMLElement>(".ws-prev-result").map(row => row.dataset.resultVersion)).toEqual(["1", "2"]);
  const prior = $<HTMLButtonElement>('.ws-prev-result[data-result-version="2"] .fold')!;
  expect(prior.getAttribute("aria-expanded")).toBe("false");
  prior.click();
  expect($(".ws-past-result-body")?.textContent).toBe("Second answer");
  expect(all('.ws-prev-result[data-result-version="2"] button')).toEqual([prior]);
  prior.click();
  expect($(".ws-past-result-body")).toBeNull();
});

it("reads a large earlier result in contiguous pages, ignores a dismissed read, and retries with focus preserved", async () => {
  const text = "Проверено содержание.\n\n".repeat(3_200) + "Последняя строка результата.";
  expect(new TextEncoder().encode(text).length).toBeGreaterThan(96 * 1024);
  const chars = [...text];
  const state = world(live);
  state.sessions[0].timeline = [{ id: "result:101", kind: "result", sourceEventId: "101", version: "1", text: null, paged: true }];
  const port = scriptedPort({ capabilities: { everything: true, operations: [] } });
  const requests: {scope: ResultTextRead; cursor: string}[] = [];
  let release!: () => void;
  const page = (cursor: string): ResultTextPage => {
    const end = Math.min(Number(cursor) + 4096, chars.length);
    return { cursor, text: chars.slice(Number(cursor), end).join(""), totalCharacters: chars.length, nextCursor: end === chars.length ? null : String(end) };
  };
  port.port.readHistoricalResult = async (scope, cursor = "0") => {
    requests.push({scope, cursor});
    if (requests.length === 1) await new Promise<void>(resolve => { release = resolve; });
    if (requests.length === 2) throw new Error("Unavailable now");
    return page(cursor);
  };
  await mount(state, undefined, "", port);
  const fold = () => $<HTMLButtonElement>(".ws-prev-result .fold")!;
  expect(requests).toEqual([]);
  fold().click(); await settle();
  expect(requests).toMatchObject([{scope: {projectId: "p", taskId: "t", executionId: "e", sourceEventId: "101"}, cursor: "0"}]);
  expect($(".ws-prev-result [role=status]")?.textContent).toBe("Loading result text…");
  fold().click();
  expect(fold().getAttribute("aria-expanded")).toBe("false");
  release(); await settle();
  expect(requests.map(item => item.cursor)).toEqual(["0"]);
  expect($(".ws-past-result-body")).toBeNull();
  fold().click(); await settle();
  expect($(".ws-prev-result [role=alert]")?.textContent).toBe("This result could not be loaded.");
  const retry = named("Retry")!;
  retry.focus(); retry.click(); await settle();
  expect(document.activeElement).toBe(fold());
  expect(requests.slice(2).map(item => item.cursor)).toEqual(Array.from({length: Math.ceil(chars.length / 4096)}, (_, i) => String(i * 4096)));
  expect($(".ws-past-result-body")?.textContent).toContain("Последняя строка результата.");
  expect($(".ws-prev-result [role=alert]")).toBeNull();
});

it("keeps the primary owner composer usable for stale results and sends a repair message", async () => {
  const p = await mount(world({ status: "review", result, workspaceDigest: "changed" }));
  expect($(".dock textarea")?.getAttribute("aria-label")).toBe("Message");
  typeMessage("Continue from the current task state.");
  named("Send and reopen")!.click();
  await settle();
  expect(p.commands.map(c => c.payload.type)).toContain("request_changes");
  expect((p.commands.find(c => c.payload.type === "request_changes")!.payload as Extract<WorkspaceCommand, { type: "request_changes" }>).text)
    .toBe("Continue from the current task state.");
});

it("keeps the primary owner composer usable after a done result", async () => {
  const p = await mount(world({ status: "done", process: "stopped", executionId: "e", result, workspaceDigest: "d" }));
  expect(($<HTMLTextAreaElement>(".dock textarea"))?.disabled).toBe(false);
  typeMessage("Please continue this task.");
  named("Send message now")!.click();
  await settle();
  expect(sent(p).map(c => c.text)).toEqual(["Please continue this task."]);
});

it.each(["review", "done"] as const)("shows the final coordinator reply only in the result card during %s", async status => {
  const state = world({ status, result, workspaceDigest: "d" });
  state.sessions[0].timeline = [
    { id: "earlier", kind: "cortex", text: "I found the cause." },
    { id: "final", kind: "cortex", text: "The analysis is complete. Here are the recommendations in my own words." },
    { id: "event", kind: "line", text: "Completed", at: null, icon: "check", rule: false },
  ];
  await mount(state);
  expect(all(".timeline .ai").map(el => el.textContent)).toEqual(["I found the cause."]);
  expect($(".timeline .rcard-b")?.textContent).toBe(result!.summary);
});

it("keeps earlier replies when the result card is held or the owner has since spoken", async () => {
  const state = world({ ...live, result, workspaceDigest: "d" }, [question()]);
  state.sessions[0].timeline.unshift({ id: "final", kind: "cortex", text: result!.summary });
  const port = await mount(state);
  expect($(".timeline .ai")?.textContent).toBe(result!.summary);
  const next = world({ status: "review", result, workspaceDigest: "d" });
  next.sessions[0].timeline = [{ id: "final", kind: "cortex", text: "A separate update." }, { id: "owner", kind: "said", text: "Please review this separately." }];
  port.emit(projection("2", next));
  await settle();
  expect($(".timeline .ai")?.textContent).toBe("A separate update.");
  expect($(".timeline .rcard-b")?.textContent).toBe(result!.summary);
});

it("shows the actual integration action beside the composer for an Automatic different-target hold", async () => {
  const state = world({ status: "ready_to_merge", process: "stopped", checkout: { kind: "main", branch: "feature" }, result, workspaceDigest: "d" });
  const sprint: Sprint = { id: "sp", projectId: "p", title: "Automatic delivery", description: "Automatic delivery", runMode: "automatic", targetBranch: "main", planning: "created", conversation: [], plan: null, materializedVersion: 1, taskIds: ["t"], queueState: "paused", pauseReason: "Confirm the target", automaticQueue: { kind: "owner_integration", taskId: "t", code: "different_target", reason: "Confirm another target", needsOwner: true,
    nextActor: "owner", ownerActions: ["confirm_integration", "close_as_is"], asks: ["Confirm how to bring this result into the target branch."] } };
  state.tasks[0].sprintId = "sp"; state.sprints = [sprint];
  await mount(state);
  const hold = document.querySelector(".chat-review-hold");
  expect(hold?.textContent).toContain("Confirm another target");
  expect(hold?.textContent).toContain("Review and confirm integration");
  expect(hold?.querySelector("a")?.getAttribute("href")).toContain("/changes");
});

it("folds the general composer while a question waits, and opening it says it is not an answer", async () => {
  await mount(world(live, [question()]));
  expect($('.dock [aria-label="Message"]')).toBeNull();
  named("Send a separate message to the coordinator")!.click(); await settle();
  expect($<HTMLTextAreaElement>('.dock [aria-label="Message"]')).not.toBeNull();
  expect($(".dock .mc-effect")?.textContent).toBe("To the coordinator, not an answer to the question.");
  // The answer has its own composer inside the question, with its own plane.
  expect($('.dc [aria-label="Your answer"]')).not.toBeNull();
  expect($('.dc [aria-label="Send answer"]')?.getAttribute("aria-disabled")).toBe("true");
});

it("keeps the question heading separate from its Markdown description on load and reload", async () => {
  const state = world(live, [question({ text: "Which recording?", description: "Listen to both recordings.\n\n- Compare `intro.mp3`.\n- Open [the new version](/tmp/updated.mp3).\n\nSend one choice." })]);
  for (let pass = 0; pass < 2; pass++) {
    await mount(state);
    expect($(".dc-q")?.textContent).toBe("Which recording?");
    const detail = $(".dc-context")!;
    expect(detail.querySelectorAll("li")).toHaveLength(2);
    expect(detail.querySelector("code")?.textContent).toBe("intro.mp3");
    expect(detail.textContent).toContain("Send one choice.");
    expect(detail.compareDocumentPosition($(".dc-opts")!) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    detail.querySelector<HTMLAnchorElement>("a[href*='updated.mp3']")!.click(); await settle();
    expect($(".ws-path-pop")?.textContent).toContain("/tmp/updated.mp3");
    dispose?.(); dispose = undefined; document.body.innerHTML = "";
  }
});

it("uses one task route button for all offered settings and keeps the message draft", async () => {
  const state = world(live);
  state.options = { models: [{ id: "m", label: "First model", engine: "codex" }, { id: "n", label: "Second model", engine: "codex" }], efforts: [{ id: "high", label: "High" }, { id: "low", label: "Low" }], modes: [{ id: "guarded", label: "Guarded" }], languages: [{ id: "ru", label: "Russian" }] };
  state.tasks[0].settings = { model: "m", effort: "high", mode: "guarded", language: "auto" };
  const p = await mount(state);
  const field = typeMessage("Keep this message");
  const control = $(".dock .c-route-combined > button")!;
  expect(control.textContent).toBe("First model · High");
  const menu = document.getElementById(control.getAttribute("popovertarget")!)!;
  for (const [label, expected] of [["Second model", { model: "n" }], ["Low", { effort: "low" }], ["Guarded", { mode: "guarded" }], ["Russian", { language: "ru" }]] as const) {
    control.click();
    [...menu.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.startsWith(label))!.click();
    await settle();
    expect(p.commands.at(-1)?.payload).toMatchObject({ type: "set_task_settings", settings: expected });
    p.receipt(); await settle();
    expect(field.value).toBe("Keep this message");
  }
  named("Send message now")!.click(); await settle();
  expect(sent(p)[0]?.text).toBe("Keep this message");
});

it("formats an ordinary question’s answer labels and details inline without selecting on link activation", async () => {
  await mount(world(live, [question({ text: "Read `src/choice.ts:10` first.", options: [
    { label: "**Pick** `A`", sub: "Inspect [the fixture](/tmp/outside.txt)", optionId: "a" },
    { label: "Use B", optionId: "b" },
  ] })]));
  const row = $(".dc .opt")!;
  const radio = row.querySelector<HTMLButtonElement>('button[role="radio"]')!;
  expect($(".dc-q code a")?.textContent).toBe("src/choice.ts:10");
  expect(row.querySelector("strong")?.textContent).toBe("Pick");
  expect(row.querySelector("code")?.textContent).toBe("A");
  expect(row.querySelector(".sub")?.textContent).toBe("Inspect the fixture");
  expect(radio.querySelector("a,div,p")).toBeNull();
  row.querySelector<HTMLAnchorElement>(".sub a")!.click(); await settle();
  expect(radio.getAttribute("aria-checked")).toBe("false");
  expect($(".ws-path-pop")?.textContent).toContain("/tmp/outside.txt");
  document.activeElement?.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  radio.click();
  expect(radio.getAttribute("aria-checked")).toBe("true");
  expect($(".dc-selection [aria-live]")?.textContent).toBe("Answer: Pick A");
  expect($(".dc-answer .mc-effect strong")?.textContent).toBe("Pick");
  $(".dc-clear-choice")?.click();
  expect(radio.getAttribute("aria-checked")).toBe("false");
});

it("links a bare root-level file name in question text and option labels only when the checkout has it", async () => {
  const state = world(live, [question({ text: "Should I change `README.md` or `NOTES.md`? See crates/foo/src/lib.rs:12.", options: [
    { label: "Edit `README.md`", sub: "Also `ws.store` and src/choice.ts:3", optionId: "a" },
    { label: "Skip", optionId: "b" },
  ] })]);
  state.projects[0].repository = "/fixture";
  state.repos = [{ projectId: "p", remote: "", tree: ["README.md", "crates/foo/src/lib.rs"], sources: {}, commits: [], branches: [], fetchedAt: null,
    checkouts: [{ id: "p:main", projectId: "p", kind: "main", path: "/fixture", branch: "main", files: [], sources: {}, taskId: null, label: null, base: "main", ahead: 0, behind: 0, behindOf: {}, draft: "", updateConflict: null }] }];
  await mount(state);
  expect(all(".dc-q a, .dc .opt a").map(a => a.textContent)).toEqual(["README.md", "crates/foo/src/lib.rs:12", "README.md", "src/choice.ts:3"]);
  expect(all(".dc-q code, .dc .opt code").map(c => c.textContent)).toEqual(["README.md", "NOTES.md", "README.md", "ws.store"]);
  $(".dc-q a")!.click(); await settle();
  expect(location.pathname).toBe(`/m/${LOCAL_MACHINE_ID}/t/t/code`);
  expect(new URLSearchParams(location.search).get("file")).toBe("README.md");
});

it("delivers by the visible choice only: Ctrl+Enter does not queue, and Enter follows Queue once it is chosen", async () => {
  const p = await mount(world(live));
  typeMessage("Lock the row").dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", ctrlKey: true, bubbles: true, cancelable: true }));
  await settle();
  expect(sent(p).map(c => c.mode)).toEqual(["send_now"]);
  p.receipt(); await settle();
  all<HTMLButtonElement>(".mc-delivery button").find(b => b.getAttribute("aria-label") === "Queue")!.click(); await settle();
  expect(all(".mc-delivery button").map(b => [b.getAttribute("aria-label"), b.getAttribute("aria-pressed")])).toEqual([["Queue", "true"]]);
  // An empty field's button is Stop; with text it is the plane, named by the delivery chosen.
  expect(named("Queue message")).toBeUndefined();
  const field = typeMessage("Then add the test");
  await settle();
  expect(named("Queue message")).toBeTruthy();
  field.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
  await settle();
  expect(sent(p).map(c => c.mode)).toEqual(["send_now", "queue"]);
});

it("keeps Attach and Voice first and ends with one action button: Stop while the field is empty, the plane once it has text", async () => {
  const p = await mount(world(live));
  const bar = $(".dock .c-bar")!;
  const buttons = [...bar.querySelectorAll<HTMLButtonElement>("button")];
  expect(buttons.slice(0, 2).map(b => b.getAttribute("aria-label"))).toEqual(["Attach files", "Voice input"]);
  const last = () => [...$(".dock .c-bar")!.querySelectorAll<HTMLButtonElement>("button")].at(-1)!;
  expect(last().classList.contains("mc-send")).toBe(true);
  expect(last().getAttribute("aria-label")).toBe("Stop");
  expect(last().querySelector(".i-stop")).not.toBeNull();
  expect(last().getAttribute("aria-disabled")).toBeNull();
  expect(last().getAttribute("aria-description")).toMatch(/^Stop pauses the task/);
  // The composer is one named group; its action button is the only Stop on the page, and there is no second one beside the plane.
  expect($('.dock [role="group"][aria-label="Task composer"]')).not.toBeNull();
  const field = typeMessage("Lock the row"); await settle();
  expect(last().getAttribute("aria-label")).toBe("Send message now");
  expect(last().querySelector(".i-arrow-up")).not.toBeNull();
  expect(all(".dock button").some(b => b.getAttribute("aria-label") === "Stop" || /^Stop$/.test(b.textContent?.trim() ?? ""))).toBe(false);
  // Enter with an empty field never stops: clear it, press Enter, nothing is sent.
  field.value = ""; field.dispatchEvent(new Event("input", { bubbles: true })); await settle();
  expect(last().getAttribute("aria-label")).toBe("Stop");
  field.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true })); await settle();
  expect(p.commands.filter(c => c.payload.type === "stop_task")).toEqual([]);
  last().click(); await settle();
  expect(p.commands.map(c => c.payload.type)).toContain("stop_task");
});

it("reads progress in words with details one activation away, and names no product", async () => {
  await mount(world(live));
  expect($(".phases")).toBeNull();
  expect($('.titlebar button[aria-label="Work panel"]')).toBeTruthy();
  expect($(".titlebar .task-changes-toggle")).toBeTruthy();
  expect($('.titlebar button[aria-label="Terminal"]')).toBeTruthy();
  expect(document.body.textContent).not.toMatch(/cortex/i);
});

// The composer is the one place that controls the run: its action button is Start, Stop or Resume while the field is empty.
const action = () => [...$('[aria-label="Task composer"] .c-bar')!.querySelectorAll<HTMLButtonElement>("button")].at(-1)!;
const band = () => all<HTMLElement>(".tb-actions button, .tb-actions a").map(b => (b.getAttribute("aria-label") ?? "") + " " + (b.textContent ?? ""));

it("has no state chip, Start, Stop or Resume in the title band; the task menu keeps Stop", async () => {
  await mount(world(live));
  expect($(".tb-actions .tb-state, .tb-actions .chip")).toBeNull();
  expect(band().some(t => /\b(Stop|Resume|Start)\b/.test(t))).toBe(false);
  named("Task actions")!.click(); await settle();
  expect(all('[role="menuitem"], .mi').some(e => e.textContent?.trim().startsWith("Stop"))).toBe(true);
});

it("stops from the task menu with a draft in the field, and keeps the draft", async () => {
  const p = await mount(world(live));
  typeMessage("Half written"); await settle();
  expect(action().getAttribute("aria-label")).toBe("Send message now");
  named("Task actions")!.click(); await settle();
  all<HTMLElement>('[role="menuitem"], .mi').find(e => e.textContent?.trim().startsWith("Stop"))!.click(); await settle();
  expect(p.commands.map(c => c.payload.type)).toContain("stop_task");
  expect($<HTMLTextAreaElement>('.dock [aria-label="Message"]')!.value).toBe("Half written");
});

it("keeps Stop in the empty composer when another task holds the files and no worker is running", async () => {
  const p = await mount(world({ ...live, warnings: ["waiting_for_files"], filesWait: {
    message: "Waiting for files", holder: { holderTaskId: "other", releaseTarget: "a.rs", paths: ["a.rs"] },
  } }));
  expect(action().getAttribute("aria-label")).toBe("Stop");
  typeMessage("Continue later"); await settle();
  expect(action().getAttribute("aria-label")).not.toBe("Stop");
  typeMessage(""); await settle();
  action().click(); await settle();
  expect(p.commands.map(c => c.payload.type)).toEqual(["stop_task"]);
});

it("resumes a paused task from the empty composer, and sends and resumes once it has text", async () => {
  const p = await mount(world({ status: "paused", process: "stopped", executionId: "e" }));
  expect(action().getAttribute("aria-label")).toBe("Resume");
  // The hint is the button's description and the placeholder; the button reads as a labelled Resume.
  expect(action().getAttribute("aria-description")).toMatch(/^Resume continues the task/);
  expect(action().textContent).toBe("Resume");
  expect($<HTMLTextAreaElement>(".dock textarea")!.placeholder).toBe("Write what changed \u2014 the task continues");
  expect($(".dock .mc-effect")).toBeNull();
  typeMessage("Carry on"); await settle();
  expect(action().getAttribute("aria-label")).toBe("Send and resume");
  typeMessage(""); await settle();
  action().click(); await settle();
  expect(p.commands.map(c => c.payload.type)).toEqual(["continue_task"]);
});

it("starts a draft from the composer", async () => {
  const p = await mount(world({ status: "draft", process: "stopped", executionId: null }));
  expect(action().getAttribute("aria-label")).toBe("Start");
  expect(action().getAttribute("aria-disabled")).toBeNull();
  expect(band().some(t => /\bStart\b/.test(t))).toBe(false);
  action().click(); await settle();
  expect(p.commands.map(c => c.payload.type)).toEqual(["start_task"]);
});

it("offers no Stop where nothing runs: a question waits, or the task is in review", async () => {
  await mount(world({ status: "needs_you", process: "live", executionId: "e" }, [question()]));
  expect(all("button").some(b => b.getAttribute("aria-label") === "Stop")).toBe(false);
  dispose?.(); document.body.innerHTML = "";
  await mount(world({ status: "review", result, workspaceDigest: "d" }));
  expect(named("Send and reopen")).toBeTruthy();
  expect(named("Ask about result…")).toBeUndefined();
});

it("switches the work dock without replacing the conversation or submitting a draft", async () => {
  const p = await mount(world(live));
  const field = typeMessage("Keep this draft when I inspect the task.");
  const panel = $<HTMLElement>(".work-dock")!;
  const details = $<HTMLButtonElement>('.titlebar button[aria-label="Work panel"]')!;
  expect(panel.hidden).toBe(true);
  const taskPath = location.pathname;
  details.click();
  await settle();
  expect(panel.hidden).toBe(false);
  expect(location.pathname).toBe(taskPath);
  expect(panel.querySelector('[aria-label="Work details"]')).not.toBeNull();
  panel.querySelector<HTMLAnchorElement>('a[href$="/changes"]')!.click();
  await settle();
  expect(panel.querySelector('[aria-label="Changes"].task-panel')).not.toBeNull();
  expect($(".dock textarea")).toBe(field);
  expect(field.value).toBe("Keep this draft when I inspect the task.");
  details.click();
  await settle();
  expect(panel.hidden).toBe(true);
  expect(location.pathname).toBe(`${taskPath}/changes`);
  expect($(".dock textarea")).toBe(field);
  expect(field.value).toBe("Keep this draft when I inspect the task.");
  details.click();
  await settle();
  expect(panel.hidden).toBe(false);
  expect(panel.querySelector('[aria-label="Changes"].task-panel')).not.toBeNull();
  expect(location.pathname).toBe(`${taskPath}/changes`);
  expect($(".dock textarea")).toBe(field);
  expect(field.value).toBe("Keep this draft when I inspect the task.");
  expect(p.commands).toHaveLength(0);
});

it("opens the legacy Terminal route in the bottom terminal panel", async () => {
  await mount(world(live), undefined, "/terminal");
  expect($(".ws-app")?.getAttribute("data-terminal")).toBe("open");
  expect($<HTMLElement>(".work-dock")?.hidden).toBe(true);
  expect($(".task-conversation-column textarea")).not.toBeNull();
  named("Terminal")!.click(); await settle();
  expect($(".ws-app")?.getAttribute("data-terminal")).toBe("closed");
});

it("retains a batch's question context before choices and answers across refresh and later replies", async () => {
  const questions = [1, 2, 3].map(n => question({ id: `batch-${n}`, batchId: "batch", text: n === 1 ? "Context for the choices.\n\nFirst question?" : `Question ${n}?` }));
  const state = world(live, questions);
  const port = await mount(state);
  const context = () => [...document.querySelectorAll(".dc-q, .dc-context, .qa-context")].find(el => el.textContent?.includes("Context for the choices."));
  expect(context()).toBeTruthy();
  expect(context()!.compareDocumentPosition($("#decision-batch-1 .dc-opts")!) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  const settled = (count: number) => questions.map((d, i) => i < count ? { ...d, answer: { text: `Answer ${i + 1}`, at: 25 } } : d);
  port.emit(projection("2", { ...state, sessions: [{ ...state.sessions[0], decisions: settled(1) }] })); await settle();
  expect(context()).toBeUndefined();
  expect($(".qa-q")?.textContent).toBe("First question?");
  expect($(".qa-a")?.textContent).toBe("Answer 1");
  $<HTMLButtonElement>(".qa-toggle")!.click(); await settle();
  expect(context()?.textContent).toContain("Context for the choices.");
  const finished = { ...state, sessions: [{ ...state.sessions[0], decisions: settled(3), timeline: [...state.sessions[0].timeline, { id: "next-turn", kind: "cortex" as const, text: "A later reply." }] }] };
  port.emit(projection("3", finished)); await settle();
  const later = [...document.querySelectorAll(".ai")].find(el => el.textContent?.includes("A later reply."))!;
  if ($(".qa-toggle")!.getAttribute("aria-expanded") !== "true") { $<HTMLButtonElement>(".qa-toggle")!.click(); await settle(); }
  expect(context()!.compareDocumentPosition(later) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  dispose?.(); dispose = undefined; document.body.innerHTML = "";
  await mount(finished);
  expect(context()).toBeUndefined();
  $<HTMLButtonElement>(".qa-toggle")!.click(); await settle();
  expect(context()).toBeTruthy();
  const reloadedLater = [...document.querySelectorAll(".ai")].find(el => el.textContent?.includes("A later reply."))!;
  expect(context()!.compareDocumentPosition(reloadedLater) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
});

it("keeps a legacy question compact and its full context reachable from the keyboard", async () => {
  const full = "Обе очереди выполняются. ".repeat(9) + "\n\nРаботе нужен только временный каталог. Как поступаем?";
  const description = "Review the comparison in `notes/queue.md`.";
  await mount(world(live, [question({ text: full, description, answer: { text: "Продолжить сейчас\n\nСохраните журнал.", at: 25 },
    options: [{ label: "Продолжить сейчас", sub: "Проверить оба запуска." }] })]));
  expect($(".qa-q")?.textContent).toBe("Как поступаем?");
  expect($(".qa-a")?.textContent).toContain("Сохраните журнал.");
  const toggle = $<HTMLButtonElement>(".qa-toggle")!;
  expect(toggle.getAttribute("aria-expanded")).toBe("false");
  toggle.click(); await settle();
  const context = document.getElementById(toggle.getAttribute("aria-controls")!)!;
  expect(context.textContent).toContain("Обе очереди выполняются.");
  expect(context.textContent).toContain("notes/queue.md");
  expect(context.textContent).toContain("Проверить оба запуска.");
  toggle.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true })); await settle();
  expect(context.hidden).toBe(true);
  expect(document.activeElement).toBe(toggle);
});
