import { render } from "solid-js/web";
import { afterEach, expect, it, vi } from "vitest";
import { emptySession, emptyWorkspace, type ResultQaPort, type SideChatEntry } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { createResultQaPort } from "../src/port/side-chat";
import { flush, projection, scriptedPort, withTask } from "./support";

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); document.body.innerHTML = ""; localStorage.clear(); });
const entry = (question: string): SideChatEntry => ({ id: "one", question, at: 1, state: "done", answer: "The check passed." });
const settle = async () => { for (let i = 0; i < 6; i++) await flush(); };
async function mount(port?: ResultQaPort) {
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  p.port.resultQa = port;
  p.port.sideChat = { ask: vi.fn(), history: async () => [], poll: async () => null, clear: async () => true };
  const state = withTask(emptyWorkspace(), "Review");
  const t = state.tasks[0]; Object.assign(t, { status: "review", workspaceDigest: "digest", reworkAvailable: false, resultReworkAvailable: true,
    reworkVersion: "19", reworkOwnerEpoch: "2", reworkExecutionId: "e",
    result: { kind: "answer", acceptanceAvailable: true, sourceVersion: "17", version: 1, digest: "digest", summary: "Answer", checks: [] } });
  state.machines[0].connection = "connected";state.sessions=[emptySession(t.id)];
  history.replaceState(null, "", "/m/local/t/t");
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} draftNamespace={["results-test"]} />, root);
  await settle(); p.emit(projection("1", state)); await settle();
  return { p, state };
}
const field = () => [...document.querySelectorAll<HTMLTextAreaElement>('.work-dock .sidechat textarea')].find(el => !el.closest("[hidden],[data-parked]"))!;
const write = (value: string) => { field().value = value; field().dispatchEvent(new Event("input", { bubbles:true })); };
const enter = () => field().dispatchEvent(new KeyboardEvent("keydown", { key:"Enter", bubbles:true, cancelable:true }));
const button = (name: string) => [...document.querySelectorAll<HTMLButtonElement>("button")].find(b=> !b.closest("[hidden],[data-parked]") && (b.textContent?.trim()===name || b.getAttribute("aria-label")===name));
const enableQuestions = async () => { button("Ask about result…")!.click(); await settle(); };
it("releases saved-result chat history when the work panel closes", async () => {
  const history = vi.fn(async () => [entry("Which check passed?")]);
  await mount({ ask: vi.fn(), history, poll: async () => null });
  expect(history).not.toHaveBeenCalled();
  await enableQuestions();
  expect(history).toHaveBeenCalledTimes(1);
  expect(document.querySelector(".result-questions")?.textContent).toContain("Which check passed?");
  button("Work panel")!.click(); await settle();
  expect(document.querySelector(".result-questions")).toBeNull();
  expect(history).toHaveBeenCalledTimes(1);
  button("Work panel")!.click(); await settle();
  expect(history).toHaveBeenCalledTimes(2);
  expect(document.querySelector(".result-questions")?.textContent).toContain("Which check passed?");
});

it("routes Enter to the exact saved result and restores both sides of the exchange on remount", async () => {
  const rows: SideChatEntry[] = [];
  const ask = vi.fn<ResultQaPort["ask"]>(async ({question}) => { const e=entry(question);rows.push(e);return {ok:true,entry:e}; });
  const port = { ask,history:async()=>rows,poll:async()=>null };
  const {p}=await mount(port);await enableQuestions();write("What changed?");enter();enter();await settle();
  expect(ask).toHaveBeenCalledTimes(1);
  expect(ask.mock.calls[0][0]).toMatchObject({taskId:"t",sourceVersion:"17",digest:"digest",question:"What changed?"});
  expect(p.commands).toHaveLength(0);expect(field().value).toBe("");
  expect(document.querySelector(".result-questions")?.textContent).toContain("The check passed.");
  expect(button("Request these changes and reopen")).toBeUndefined();
  dispose?.();document.body.innerHTML="";await mount(port); await enableQuestions();
  expect(document.querySelector(".result-questions")?.textContent).toContain("What changed?");
});
it("preserves a new version's draft when an old acknowledgement arrives",async()=>{
 let release!:(r:{ok:true;entry:SideChatEntry})=>void;
 const {p,state}=await mount({history:async()=>[],ask:()=>new Promise(r=>{release=r}),poll:async()=>null}); await enableQuestions();
 write("Question one");enter();await settle();
 const next={...state.tasks[0],workspaceDigest:"new",result:{...state.tasks[0].result!,version:2,sourceVersion:"21",digest:"new"}};
 p.emit(projection("2",{...state,tasks:[next]}));await settle();expect(field().value).toBe("Question one");
 await enableQuestions(); write("Draft two");release({ok:true,entry:entry("Question one")});await settle();expect(field().value).toBe("Draft two");expect(p.commands).toHaveLength(0);
});
it("an in-flight question belongs to its original task through navigation and a repeated Enter", async () => {
  let finish!: () => void;
  const saved: SideChatEntry[] = [];
  const ask = vi.fn<ResultQaPort["ask"]>(({ question }) => new Promise(resolve => {
    finish = () => { const answer = entry(question); saved.push(answer); resolve({ ok: true, entry: answer }); };
  }));
  const { p, state } = await mount({ ask, history: async binding => binding.taskId === "t" ? saved : [], poll: async () => null });
  const other = { ...state.tasks[0], id: "other", title: "Other task" };
  p.emit(projection("2", { ...state, tasks: [...state.tasks, other], sessions: [...state.sessions, emptySession("other")] }));
  await settle();
  const go = async (id: string) => {
    history.pushState(null, "", "/m/local/t/" + id);
    window.dispatchEvent(new PopStateEvent("popstate"));
    await settle();
  };
  await enableQuestions(); write("Original task question"); enter(); await settle();
  expect(ask).toHaveBeenCalledTimes(1); await go("other"); await enableQuestions();
  expect(field().value).toBe("");
  write("Keep the other draft"); await go("t"); await enableQuestions(); enter(); await settle();
  expect(ask).toHaveBeenCalledTimes(1);
  await go("other"); await enableQuestions(); finish(); await settle();
  expect(field().value).toBe("Keep the other draft");
  expect(p.commands).toHaveLength(0);
  await go("t"); await enableQuestions(); expect(field().value).toBe("");
});
it("keeps an unanswered draft and retries with the identical request identity",async()=>{
 const ask=vi.fn<ResultQaPort["ask"]>(async()=>({ok:false,code:"offline",message:"No confirmation"}));
 const {p}=await mount({ask,history:async()=>[],poll:async()=>null});await enableQuestions();write("Why?");enter();await settle();expect(field().value).toBe("Why?");
 enter();await settle();expect(ask).toHaveBeenCalledTimes(2);expect(ask.mock.calls[0]).toEqual(ask.mock.calls[1]);expect(p.commands).toHaveLength(0);
});
it("omits the result-chat action on a machine without the result Q&A port", async () => {
  await mount();
  expect(button("Ask about result…")).toBeUndefined();
});
it("uses the exact machine actions and preserves binding for a late poll",async()=>{
 const e=entry("Why?");const call=vi.fn(async (_p:string,request:Record<string,unknown>)=>({ok:true,result: request.action==="result_qa_history"?{entries:[e]}:{entry:e}}));
 const p=createResultQaPort(call,()=>"p"),binding={taskId:"t",sourceVersion:"17",digest:"digest"};
 await p.ask({...binding,requestId:"q1",question:"Why?"});await p.poll(binding,e.id);await p.history(binding);
 expect(call.mock.calls.map(([,params])=>params)).toEqual([{action:"result_question",...binding,requestId:"q1",question:"Why?"},{action:"result_qa_poll",...binding,entryId:e.id},{action:"result_qa_history",...binding}]);
});
it.each([false, true])("focuses a finalized result question and sends it without reopening (compact=%s)", async compact => {
  vi.stubGlobal("matchMedia", (query: string) => Object.assign(new EventTarget(), { matches: compact && query.includes("819.98") }));
  try {
    const ask = vi.fn<ResultQaPort["ask"]>(async ({ question }) => ({ ok: true, entry: entry(question) }));
    const { p, state } = await mount({ ask, history: async () => [], poll: async () => null });
    const task = { ...state.tasks[0], status: "done" as const, acceptance: { version: 1, digest: "digest", automatic: true } };
    p.emit(projection("2", { ...state, tasks: [task] }));
    await settle();
    const action = button("Ask about result…")!;
    expect(!!action.closest(".conversation-result-actions")).toBe(compact);
    await enableQuestions();
    expect(ask).not.toHaveBeenCalled();
    expect(document.querySelector(".timeline .result-questions")).toBeNull();
    action.focus();
    await enableQuestions();
    expect(document.activeElement).toBe(field());
    expect(field().getAttribute("aria-label")).toBe("Ask about result v1");
    write("Which checks passed?"); enter(); await settle();
    expect(ask).toHaveBeenCalledTimes(1);
    expect(ask.mock.calls[0][0]).toMatchObject({ taskId: "t", sourceVersion: "17", digest: "digest", question: "Which checks passed?" });
    expect(p.commands).toHaveLength(0);
  } finally { vi.unstubAllGlobals(); }
});
it("keeps the task conversation, ordinary side chat and result drafts separate", async () => {
  const { p } = await mount({ ask: vi.fn(), history: async () => [], poll: async () => null });
  const main = document.querySelector<HTMLTextAreaElement>(".dock textarea")!;
  main.value = "Coordinator draft";
  main.dispatchEvent(new Event("input", { bubbles: true }));
  await enableQuestions();
  write("Result draft");
  button("Task side chat")!.click(); await settle();
  write("General draft");
  await enableQuestions();
  expect(field().value).toBe("Result draft");
  expect(main.value).toBe("Coordinator draft");
  button("Task side chat")!.click(); await settle();
  expect(field().value).toBe("General draft");
  expect(p.commands).toHaveLength(0);
});
it("selects a side chat model without submitting the pending question", async () => {
  const { p, state } = await mount({ ask: vi.fn(), history: async () => [], poll: async () => null });
  state.options.models = [{ id: "route-a", label: "Model A", engine: "codex", efforts: ["low"] }];
  state.options.efforts = [{ id: "low", label: "Low" }];
  p.emit(projection("2", state)); await settle();
  await enableQuestions();
  button("Task side chat")!.click(); await settle();
  write("Keep my pending question");
  const trigger = document.querySelector<HTMLButtonElement>(".sidechat-form .c-route-combined > button")!;
  trigger.click();
  const menu = document.getElementById(trigger.getAttribute("popovertarget")!)!;
  menu.querySelector<HTMLButtonElement>('[role="menuitem"]')!.click(); await settle();
  expect(p.port.sideChat!.ask).not.toHaveBeenCalled();
  expect(field().value).toBe("Keep my pending question");
});
it("stages an explicit change from history in the main editor without submitting or replacing its draft", async () => {
  const request = "Исправь заголовок";
  const { p } = await mount({ ask: vi.fn(), history: async () => [entry(request), entry("Which checks passed?")], poll: async () => null });
  const main = document.querySelector<HTMLTextAreaElement>(".dock textarea")!;
  main.value = "Existing draft"; main.dispatchEvent(new Event("input", { bubbles: true }));
  await enableQuestions();
  write("Keep my next question");
  expect(document.querySelectorAll(".sidechat-entry button")).toHaveLength(1);
  button("Draft these changes…")!.click(); await settle();
  expect(main.value).toBe("Existing draft\n" + request);
  expect(document.activeElement).toBe(main);
  expect(p.commands).toHaveLength(0);
  await enableQuestions(); expect(field().value).toBe("Keep my next question");
});
it("moves an over-limit result draft as an attachment only after an explicit click", async () => {
  const { p } = await mount({ ask: vi.fn(), history: async () => [], poll: async () => null });
  const main = document.querySelector<HTMLTextAreaElement>(".dock textarea")!;
  main.value = "Existing draft"; main.dispatchEvent(new Event("input", { bubbles: true }));
  await enableQuestions(); write("a".repeat(4001)); enter(); await settle();
  expect(document.querySelector(".dock .ws-att")).toBeNull();
  button("Move text to task message")!.click(); await settle();
  expect(document.querySelector(".dock .ws-att")?.textContent).toContain("pasted-text-1.txt");
  expect(main.value).toBe("Existing draft");
  expect(p.commands).toHaveLength(0);
  await enableQuestions(); expect(field().value).toBe("");
});
it("keeps a stale version's long draft and hides change suggestions until a current result is selected", async () => {
  const { p, state } = await mount({ ask: vi.fn(), history: async () => [entry("Fix the title")], poll: async () => null });
  await enableQuestions(); write("x".repeat(4001));
  p.emit(projection("2", { ...state, tasks: [{ ...state.tasks[0], workspaceDigest: "changed" }] }));
  await settle();
  expect(button("Draft these changes…")).toBeUndefined();
  expect(button("Move text to task message")!.disabled).toBe(true);
  expect(field().value).toBe("x".repeat(4001));
  expect(p.commands).toHaveLength(0);
});
