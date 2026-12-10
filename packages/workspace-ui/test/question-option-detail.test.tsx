import { render } from "solid-js/web";
import { afterEach, expect, it, vi } from "vitest";
import { emptySession, emptyWorkspace, LOCAL_MACHINE_ID } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import type { VoicePage, VoicePort } from "../src/voice-client";
import { answerInputCopy } from "../src/copy";
import { flush, projection, scriptedPort, withTask } from "./support";

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });

async function openQuestions(count: number, voice?: VoicePort) {
  const state = withTask(emptyWorkspace(), "Fixture task");
  state.machines[0].connection = "connected";
  state.tasks[0].status = "needs_you"; state.tasks[0].process = "live";
  const session = emptySession("t");
  session.decisions = Array.from({ length: count }, (_, i) => ({
    id: `d${i}`, kind: "question" as const, from: "", workerId: null, at: null,
    withdrawn: false, answer: null, text: `Question ${i}`,
    options: [{ label: "Proceed", sub: "Keeps the current files", optionId: "a" }, { label: "Stop", optionId: "b" }],
    ...(count > 1 ? { batchId: "batch" } : {}),
  }));
  session.timeline = session.decisions.map(d => ({ id: `e-${d.id}`, kind: "decision" as const, decisionId: d.id }));
  state.sessions = [session];
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/t/t`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={p.port} voice={voice} />, root);
  for (let i = 0; i < 8; i++) await flush();
  p.emit(projection("1", state));
  for (let i = 0; i < 8; i++) await flush();
  return { port: p, state };
}

it.each([1, 2])("renders ordinary option details in a %i-question form", async count => {
  await openQuestions(count);
  const details = [...document.querySelectorAll(".dc-opts-rows .opt .sub")];
  expect(details).toHaveLength(count);
  for (const detail of details) {
    expect(detail.textContent).toBe("Keeps the current files");
    expect(detail.previousElementSibling?.textContent).toBe("Proceed");
  }
});

it("opens both recording paths from an already pending question", async () => {
  const state = withTask(emptyWorkspace(), "Compare recordings");
  state.machines[0].connection = "connected";
  state.tasks[0].status = "needs_you";
  state.tasks[0].process = "live";
  state.projects[0].repository = "/fixture";
  const recordings = ["out/U03 first.mp3", "out/U03 second.mp3"];
  state.repos = [{ projectId: "p", remote: "", tree: recordings, sources: {}, commits: [], branches: [], fetchedAt: null,
    checkouts: [{ id: "p:main", projectId: "p", kind: "main", path: "/fixture", branch: "main", files: [], sources: {}, taskId: null, label: null, base: "main", ahead: 0, behind: 0, behindOf: {}, draft: "", updateConflict: null }] }];
  const session = emptySession("t");
  session.decisions = [{
    id: "compare", kind: "question", from: "", workerId: null, at: null, language: "ru",
    withdrawn: false, answer: null,
    text: "Сравните темп в " + recordings.map(path => "`./" + path + "`").join(" и ") + ". Какую запись оставить?",
    options: [{ label: "Первую", sub: "Сохранить прежнее чтение", optionId: "a" }, { label: "Вторую", sub: "Использовать новую запись", optionId: "b" }],
  }];
  session.timeline = [{ id: "question", kind: "decision", decisionId: "compare" }];
  state.sessions = [session];
  const p = scriptedPort({ capabilities: { everything: true, operations: [] } });
  p.port.readFile = async () => ({ text: "", revision: "r" });
  const conversation = `/m/${LOCAL_MACHINE_ID}/t/t`;
  history.replaceState(null, "", conversation);
  const root = document.createElement("div"); document.body.append(root);
  const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };

  for (const [index, path] of recordings.entries()) {
    // Restore from the saved projection without replaying the worker's preceding chat.
    dispose = render(() => <Workspace port={p.port} />, root);
    await settle(); p.emit(projection(String(index + 1), state)); await settle();
    const links = [...root.querySelectorAll<HTMLAnchorElement>("#decision-compare .dc-q a")];
    expect(links.map(link => link.textContent)).toEqual(recordings.map(recording => "./" + recording));
    links[index].click(); await settle();
    expect(location.pathname).toBe(conversation + "/code");
    expect(new URLSearchParams(location.search).get("file")).toBe(path);
    expect(p.commands).toEqual([]);
    dispose(); dispose = undefined;
    history.replaceState(null, "", conversation);
  }
});


const voicePage = (phase: VoicePage["phase"], text = ""): VoicePage => ({
  sessionId: "question-voice", phase, text, progress: 100, seconds: 1, error: "", language: "en",
});

it.each([1, 2])("binds a delayed transcript to its own answer in a %i-question form", async count => {
  let finish!: (page: VoicePage) => void;
  const voice: VoicePort = {
    start: vi.fn(async () => voicePage("recording", "partial")),
    read: vi.fn(async () => voicePage("recording", "partial")),
    stop: vi.fn(() => new Promise<VoicePage>(resolve => { finish = resolve; })),
    cancel: vi.fn(async () => voicePage("cancelled")),
  };
  const { port, state } = await openQuestions(count, voice);
  const fields = [...document.querySelectorAll<HTMLTextAreaElement>(".dc-answer textarea")];
  const panels = [...document.querySelectorAll<HTMLElement>(".dc-panel")];
  const index = count - 1, panel = panels[index];
  const keys = [...panel.querySelectorAll<HTMLButtonElement>(".mc-tools > button")];
  expect(keys.map(key => key.getAttribute("aria-label"))).toEqual(["Attach files", "Voice input"]);
  expect(keys.map(key => key.querySelector("i, .i")?.className)).toEqual([expect.stringContaining("i-clip"), expect.stringContaining("i-mic")]);
  for (const [i, field] of fields.entries()) { field.value = `draft ${i}`; field.dispatchEvent(new Event("input", { bubbles: true })); }
  fields[0].focus();
  if (count > 1) fields[1].focus(); else fields[0].blur();
  port.emit(projection("2", structuredClone(state))); await flush();
  expect([...document.querySelectorAll(".dc-answer .mc-mirror")].map(mirror => mirror.textContent))
    .toEqual(fields.map(field => field.value));
  const submit = document.querySelector<HTMLButtonElement>(count === 1 ? ".dc-answer .mc-send" : ".dc-send button")!;
  keys[1].click(); await flush();
  expect(panels.filter(p => p.querySelector(".micbar"))).toEqual([panel]);
  expect(submit.getAttribute("aria-disabled")).toBe("true");
  submit.click();
  const insert = [...panel.querySelectorAll<HTMLButtonElement>(".micbar button")].find(b => b.textContent === "Insert")!;
  insert.click();
  fields[0].focus(); fields[0].dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  submit.click(); expect(port.commands).toHaveLength(0);
  finish(voicePage("ready", "final words")); await flush();
  expect(fields.map(f => f.value)).toEqual(count === 1 ? ["draft 0 final words"] : ["draft 0", "draft 1 final words"]);
  expect(port.commands).toHaveLength(0);
  submit.click(); expect(port.commands).toHaveLength(1);
  const cmd = port.commands[0].payload;
  expect(cmd.type).toBe("answer_decision");
  if (cmd.type === "answer_decision") expect(cmd.answers?.map(a => a.answer) ?? [cmd.answer]).toEqual(fields.map(f => f.value));
});

it("cancels the answer's local recording on disconnect and ignores its late start", async () => {
  let started!: (page: VoicePage) => void;
  const voice: VoicePort = {
    start: vi.fn(() => new Promise<VoicePage>(resolve => { started = resolve; })),
    read: vi.fn(async () => voicePage("recording")), stop: vi.fn(async () => voicePage("ready")),
    cancel: vi.fn(async () => voicePage("cancelled")),
  };
  const { port } = await openQuestions(1, voice);
  const panel = document.querySelector<HTMLElement>(".dc-panel")!;
  panel.querySelector<HTMLButtonElement>("[data-voice-input]")!.click(); await flush();
  port.emit({ kind: "connection", connection: { state: "disconnected", reason: "Connection lost", at: null } }); await flush();
  started(voicePage("recording", "late words")); await flush();
  expect(voice.cancel).toHaveBeenCalledWith("question-voice");
  expect(panel.querySelector("textarea")?.value).toBe("");
  expect(port.commands).toHaveLength(0);
});

it("keeps unavailable dictation visible and gives the answer tools English accessible names on every device", async () => {
  await openQuestions(1);
  const mic = document.querySelector(".dc-answer [data-voice-input]")!;
  expect(mic.getAttribute("aria-disabled")).toBe("true");
  expect(mic.getAttribute("data-why")).toMatch(/voice input/i);
  expect(answerInputCopy("ru-RU")).toEqual({ attach: "Attach files", voice: "Voice input" });
});

it("keeps both drafts intact after cancelling one recording and after a microphone refusal", async () => {
  const voice = {
    start: vi.fn(async () => voicePage("recording", "partial")),
    read: vi.fn(async () => voicePage("recording", "partial")),
    stop: vi.fn(async () => voicePage("ready", "final")),
    cancel: vi.fn(async () => voicePage("cancelled")),
  };
  const { port } = await openQuestions(2, voice);
  const fields = [...document.querySelectorAll<HTMLTextAreaElement>(".dc-answer textarea")];
  const buttons = [...document.querySelectorAll<HTMLButtonElement>(".dc-answer [data-voice-input]")];
  for (const [index, field] of fields.entries()) { field.value = `draft ${index}`; field.dispatchEvent(new Event("input", { bubbles: true })); }
  buttons[0].click(); await flush();
  document.querySelector<HTMLButtonElement>(".dc .micbar button")!.click(); await flush();
  voice.start.mockRejectedValueOnce(Error("voice_settings_unavailable"));
  buttons[1].click(); await flush();
  expect(document.querySelector(".dc-panel:first-of-type .micbar")).toBeNull();
  expect(document.querySelector(".dc [role=alert]")?.textContent).toContain("Voice settings are unavailable");
  expect(fields.map(f => f.value)).toEqual(["draft 0", "draft 1"]);
  expect(document.querySelector(".dc-send button")?.getAttribute("aria-disabled")).not.toBe("true");
  expect(port.commands).toHaveLength(0);
});
