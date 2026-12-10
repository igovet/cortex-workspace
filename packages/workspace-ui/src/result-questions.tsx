import { createAttachments, createDictation, MessageComposer, moveSideChatText } from "./composer";
import { createLocalInput, taskDraftScope } from "./local-drafts";
import { exceedsTextLimit, PASTE_ATTACH_CHARS } from "./attachments";
import { createEffect, createMemo, createSignal, For, on, onCleanup, Show, type Accessor } from "solid-js";
import type { ResultBinding, ResultQaPort, SideChatEntry } from "@cortex/workspace-domain";
import { useWs } from "./ctx";
import type { SessionModel } from "./session-model";
import { changesOffered, stale } from "./review-model";
import { ResultText } from "./result-text";
import { SideChatFeed, sideChatReason } from "./side-chat";

type Attempt = { pending: boolean; question: string; requestId: string };
export type ResultChatTarget = ResultBinding & { version: number };
export const resultKey = (binding: ResultBinding) => JSON.stringify([binding.taskId, binding.sourceVersion, binding.digest]);
const sessions = new WeakMap<ResultQaPort, Map<string, Attempt>>();
const changes = new WeakMap<ResultQaPort, ReturnType<typeof createSignal<number>>>();

function createResultQuestions(port: ResultQaPort | undefined, target: Accessor<ResultChatTarget>) {
  const [entries, setEntries] = createSignal<SideChatEntry[]>([]);
  const [error, setError] = createSignal("");
  const [pending, setPending] = createSignal(false);
  const [retry, setRetry] = createSignal(0);
  const key = createMemo(() => { const t = target(); return t ? resultKey(t) : null; });
  const attempts = port && (sessions.get(port) ?? new Map<string, Attempt>());
  const updated = port && (changes.get(port) ?? createSignal(0));
  if (port && attempts && updated) { sessions.set(port, attempts); changes.set(port, updated); }
  createEffect(on(key, () => { setEntries([]); setError(""); }));
  createEffect(on([key, retry, () => updated?.[0]()], () => {
    const binding = target(), scope = key();
    setPending(!!scope && !!attempts?.get(scope)?.pending);
    if (!port || !binding) return;
    let alive = true, timer: ReturnType<typeof setTimeout>;
    onCleanup(() => { alive = false; clearTimeout(timer); });
    const { taskId, sourceVersion, digest } = binding;
    const exact = { taskId, sourceVersion, digest };
    const failed = (e: unknown) => { if (alive) setError(e instanceof Error ? e.message : "Could not read result questions."); };
    const follow = (list: SideChatEntry[]) => {
      if (!alive) return;
      setEntries([...list]);
      const running = list.filter(entry => entry.state === "running");
      if (!running.length) return;
      timer = setTimeout(async () => {
        try {
          const replies = await Promise.all(running.map(async entry => {
            const next = await port.poll(exact, entry.id);
            if (!next || next.id !== entry.id) throw new Error("Could not check the answer. Refresh to try again.");
            return next;
          }));
          const byId = new Map(replies.map(entry => [entry.id, entry]));
          follow(list.map(entry => byId.get(entry.id) ?? entry));
        } catch (e) { failed(e); }
      }, 1500);
    };
    const read = async () => {
      try { follow(await port.history(exact)); } catch (e) { failed(e); }
    };
    void read();
  }));
  return { entries, error, pending, key, target, retry() { setError(""); setRetry(n => n + 1); },
    async ask(question: string, draftVersion?: string) {
      const t = target(), scope = key();
      if (!port || !attempts || !updated || !t || !scope || !question.trim()) return false;
      const previous = attempts.get(scope);
      if (previous?.pending) return false;
      const requestId = draftVersion ?? (previous?.question === question ? previous.requestId : crypto.randomUUID());
      const attempt = { pending: true, question, requestId };
      attempts.set(scope, attempt); setPending(true); setError("");
      try {
        const { taskId, sourceVersion, digest } = t;
        const reply = await port.ask({ taskId, sourceVersion, digest, question, requestId });
        if (!reply.ok) throw new Error(reply.message);
        attempts.delete(scope);
        if (key() === scope) setEntries(list => [...list.filter(e => e.id !== reply.entry.id), reply.entry]);
        return true;
      } catch (e) { if (key() === scope) setError(e instanceof Error ? e.message : "Could not send the question."); return false; }
      finally { attempt.pending = false; updated[1](n => n + 1); if (key() === scope) setPending(false); }
    },
  };
}

export function suggestsEdit(question: string) {
  if (question.includes("?")) return false;
  const words = question.trim().toLowerCase().split(/[\s,.!:]+/u);
  const verb = ["please", "пожалуйста"].includes(words[0]) ? words[1] : words[0];
  return ["fix", "change", "update", "rename", "remove", "replace", "add", "implement",
    "исправь", "исправьте", "измени", "измените", "добавь", "добавьте",
    "удали", "удалите", "переименуй", "переименуйте", "замени", "замените"].includes(verb);
}

export function ResultChat(props: { target: Accessor<ResultChatTarget>; model: Accessor<SessionModel>; close: () => void; stageChange: (text: string) => boolean; generalChat?: () => void }) {
  const ws = useWs();
  const q = createResultQuestions(ws.store.resultQa, props.target);
  const scope = () => {
    const view = props.model().view, result = props.target();
    return [...taskDraftScope(view.task, view.machine.id), "result-question", result.sourceVersion, result.digest];
  };
  const draft = createLocalInput(ws.localDrafts, scope);
  const [fallback, setFallback] = createSignal("");
  const key = () => JSON.stringify(scope());
  createEffect(on(key, k => setFallback(ws.drafts.get(k) ?? "")));
  const text = () => draft.enabled() ? draft.text() : fallback();
  const write = (value: string) => {
    if (draft.enabled()) draft.set(value);
    else { ws.drafts.set(key(), value); setFallback(value); }
  };
  const available = () => {
    const task = props.model().view.task, selected = props.target();
    return task.id === selected.taskId && task.result?.sourceVersion === selected.sourceVersion && task.result.digest === selected.digest && !stale(task);
  };
  const [moveError, setMoveError] = createSignal("");
  const canRequestChanges = () => available() && changesOffered(props.model().view.task) && !props.model().view.task.reviewActions?.pending && !ws.gate("request_changes");
  const stageChange = (question: string) => {
    if (!canRequestChanges() || !props.stageChange(question)) setMoveError("The changes composer is unavailable. The question is still here.");
  };
  const moveLongText = () => {
    if (!available() || q.pending()) return;
    const reason = moveSideChatText(ws, props.target().taskId, text(), () => { write(""); props.close(); });
    if (reason) setMoveError(reason);
  };
  const tooLong = () => exceedsTextLimit(text(), PASTE_ATTACH_CHARS);
  const [sent, setSent] = createSignal(0);
  const send = async () => {
    if (!available() || !text().trim() || tooLong() || q.pending()) return;
    const value = text(), k = key(), saved = draft.snapshot();
    if (await q.ask(value, saved?.version)) {
      if (key() === k) setSent(n => n + 1);
      if (saved) saved.confirm();
      else if (ws.drafts.get(k) === value) { ws.drafts.delete(k); if (key() === k) setFallback(""); }
    }
  };
  const files = createAttachments(), mic = createDictation();
  let input: HTMLTextAreaElement | undefined;
  createEffect(on(props.target, () => queueMicrotask(() => input?.focus())));
  const label = () => ws.t("askAboutResult") + " v" + props.target().version;
  return <section class="sidechat sidechat-docked" aria-label={label()}>
    <header class="sidechat-head"><strong class="sidechat-title">{label()}</strong>
      <Show when={props.generalChat}><button type="button" class="lnk" onClick={props.generalChat}>Task side chat</button></Show>
    </header>
    <Show when={q.key()} keyed>{_binding => <SideChatFeed result count={q.entries().length} sent={sent()}>
      <For each={q.entries()}>{entry => <article class="sidechat-entry"><p class="sidechat-author">You</p><p class="sidechat-q">{entry.question}</p>
        <Show when={entry.state === "done"}><div class="sidechat-a"><ResultText breaks text={entry.answer ?? ""} /></div></Show>
        <Show when={entry.state === "running"}><p role="status">Answering…</p></Show>
        <Show when={entry.state === "failed" || entry.state === "interrupted"}><p>{sideChatReason(entry)}</p></Show>
        <Show when={canRequestChanges() && suggestsEdit(entry.question)}><button type="button" class="btn btn-line btn-sm" onClick={() => stageChange(entry.question)}>Draft these changes…</button></Show>
      </article>}</For>
    </SideChatFeed>}</Show>
    <Show when={q.error()}><p role="alert">{q.error()} <button type="button" class="lnk" onClick={q.retry}>{ws.t("resultQuestionsRefresh")}</button></p></Show>
    <Show when={!available()}><p role="status">{ws.t("resultQuestionsUnavailable")}</p></Show>
    <Show when={moveError()}><p role="alert">{moveError()}</p></Show>
    <Show when={tooLong()}><p role="status">{ws.t("resultQuestionLimit")} <button type="button" class="lnk" disabled={!available() || q.pending()} onClick={moveLongText}>Move text to task message</button></p></Show>
    <form class="sidechat-form" onSubmit={e => { e.preventDefault(); void send(); }}>
      <MessageComposer group="Result question composer" label={label()} placeholder={label()}
        text={text()} onText={write} files={files} mic={mic} inputRef={el => { input = el; }}
        attachOff="Questions about a result accept text only."
        route={<div class="c-route c-route-combined"><span class="sel mc-fixed" role="note" aria-description="Result questions use the task’s route."><span class="sel-t">{ws.route(props.model().view.task.settings) || "Task route"}</span></span></div>}
        send={{ label: "Ask", why: !available() ? ws.t("resultQuestionsUnavailable") : q.pending() ? "Sending…" : tooLong() ? ws.t("resultQuestionLimit") : !text().trim() ? "Write a question first" : undefined, go: () => void send() }} />
    </form>
  </section>;
}
