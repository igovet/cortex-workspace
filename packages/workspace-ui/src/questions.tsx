import { createEffect, createMemo, createSignal, createUniqueId, For, onCleanup, Show, untrack, useContext, type Accessor, type JSX } from "solid-js";
import { DESTRUCTIVE_CONFIRMATION, type AttachmentInput, type CommandReceipt, type Decision, type DiscardFacts, type WorkspaceCommand } from "@cortex/workspace-domain";
import { exceedsTextLimit, MAX_TEXT_CHARACTERS, wireAttachments } from "./attachments";
import { AttachChips, createAttachments, createDictation, MessageComposer } from "./composer";
import { questionCopy, workspaceCopy } from "./copy";
import { useWs } from "./ctx";
import { createUnsent, ScreenActive } from "./freshness";
import { I, Keyed } from "./kit";
import { Action } from "./layout";
import { createLocalInput, questionDraftScope } from "./local-drafts";
import { createInlineResultText, InlineResultText, resultPreview, ResultText } from "./result-text";
import { clock } from "./selectors";
import { humanRole } from "./session-model";

/** `optionsOnly`: its options act by themselves (the runtime's stop question, a skill proposal), so an option takes no added words. */
export type Ask = { id: string; draftBinding?: Decision["draftBinding"]; text: string; description?: string; headline?: string; from: string; language?: "ru" | "en"; at: number | null; unavailable?: string; topic?: string; optionsOnly?: true; options: { label: string; sub?: string; optionId?: string; recommended?: true; pauses?: true; destructive?: true; discard?: DiscardFacts }[]; answer: { text: string } | null };
/** The owner's answer to one question, as the form will send it. */
export type AskAnswer = { ask: Ask; text: string; optionId: string | null; attachments?: AttachmentInput[] };

type Shared = { needs: WorkspaceCommand["type"]; blocked: (ask: Ask) => string | undefined; note: (ask: Ask) => JSX.Element; /** Whose files an answer may tag with `@`. An answer has no `/` commands or skills. */ projectId?: string; draftScope?: readonly (string | null)[] };
/** What a question's field gives the form: its answer once one is chosen or written, and whether files are still being read. */
type Field = { answer: (prepare?: boolean) => AskAnswer | null; busy: () => boolean; dictating: () => boolean; clearOnConfirm: () => () => void; /** Why a chosen answer cannot be sent yet (an irreversible choice not yet confirmed). */ hold?: () => string | undefined };

const keyOf = (o: Ask["options"][number]) => o.optionId ?? o.label;
const answerKey = (ask: Ask) => JSON.stringify([ask.id, ask.draftBinding?.executionId, ask.draftBinding?.ownerEpoch,
  ask.draftBinding?.sessionId, ask.draftBinding?.requirementRevision]);

/** Older questions can contain the whole explanation in one Markdown field. Split only at intact paragraph boundaries. */
/** Older records sometimes place the actionable question at the end of a paragraph of background. */
function trailingQuestion(text: string) {
  return text.match(/(?:^|[.!?。！？]\s+|\n+)([^.!?。！？\n]{1,160}[?？])$/u)?.[1];
}

function questionParts(ask: Pick<Ask, "text" | "description" | "headline" | "topic" | "language">) {
  const text = ask.text.trim();
  if (ask.description?.trim()) return { title: text, description: ask.description };
  const parts = text.split(/\r?\n\s*\r?\n/);
  const short = (part: string) => part.length <= 160 && !part.includes("\n");
  if (parts.length === 1 && short(text)) return { title: text };
  const questionAt = parts.findIndex(part => short(part) && /[?？]$/.test(part));
  if (questionAt >= 0 && !text.includes("```")) {
    return { title: parts[questionAt], description: parts.filter((_, i) => i !== questionAt).join("\n\n") };
  }
  if (!text.includes("```")) {
    const last = trailingQuestion(text);
    if (last) return { title: last, description: text.slice(0, -last.length).trim() };
  }
  if (ask.headline && short(ask.headline)) return { title: ask.headline, description: text.startsWith(ask.headline) ? text.slice(ask.headline.length).trim() : text };
  if (parts.length > 1 && short(parts[0]) && !parts[0].includes("```")) return { title: parts[0], description: parts.slice(1).join("\n\n") };
  return { title: ask.topic || questionCopy(ask.language).fallbackHeading, description: text };
}

const questionSource = (ask: Ask) => {
  const copy = questionCopy(ask.language);
  const source = ask.from.trim();
  if (!source || source === "unknown") return copy.unknownQuestionSource;
  if (source === "runtime") return copy.runtimeQuestion;
  return source === "coordinator" ? copy.coordinatorQuestion : copy.questionFrom(humanRole(source.replace(/^worker-/, "")));
};

/**
 * One question of the form: choosing an option only prepares its answer. The owner may choose an option, add their own
 * words and attach files; all of it is the one answer: the option's label, then a blank line and the words, with the files.
 * A question whose options act by themselves keeps them apart: writing clears the option and choosing one clears the words,
 * so what the form sends is always what the card shows. A single question keeps its own paper plane; questions asked
 * together are sent by the form's one button.
 */
function Question(props: Shared & { ask: Accessor<Ask>; n: number; of: number; hidden?: boolean; register: (id: string, field: Field | null) => void; plane?: { why: string | undefined; go: () => void } }) {
  const ws = useWs();
  const ask = () => props.ask();
  const copy = () => questionCopy(ask().language);
  const parts = createMemo(() => questionParts(ask()));
  const off = () => props.blocked(ask());
  // An answer the app already holds for this question (a batch answered before this form) is where the form starts.
  const start = untrack(ask).answer?.text ?? null, startOption = untrack(ask).options.find(o => start === o.label || !!start?.startsWith(`${o.label}\n\n`));
  const [chosen, setChosen] = createSignal<string | null>(startOption ? keyOf(startOption) : null);
  const scope = () => props.draftScope && questionDraftScope(props.draftScope, ask());
  const local = createLocalInput(ws.localDrafts, scope);
  const [ephemeral, setEphemeral] = createSignal(start === null ? "" : startOption ? start.slice(startOption.label.length).trim() : start);
  const text = () => local.hasDraft() ? local.text() : ephemeral();
  const setText = (value: string) => {
    if (local.enabled()) { local.set(value); setEphemeral(""); }
    else setEphemeral(value);
  };
  const files = createAttachments(scope), mic = createDictation();
  createEffect(() => { if (off() && mic.on()) mic.stop(); });
  createUnsent(() => !!text().trim() || files.files().length > 0);
  // An irreversible option is sent only after the owner confirms what it deletes; choosing another option withdraws the confirmation.
  const [confirmed, setConfirmed] = createSignal<string | null>(null);
  const option = () => ask().options.find(o => keyOf(o) === chosen()) ?? null;
  const write = (value: string) => { setText(value); if (value.trim() && ask().optionsOnly) setChosen(null); };
  const choose = (key: string | null) => { setConfirmed(null); setChosen(key); if (key !== null && ask().optionsOnly) setText(""); };
  const answer = (prepare = false): AskAnswer | null => {
    const o = option(), raw = text(), words = raw.trim();
    if (!o && !words) return null;
    if (o?.destructive) return confirmed() === keyOf(o) ? { ask: ask(), text: `${o.label}\n\n${DESTRUCTIVE_CONFIRMATION}`, attachments: [], optionId: o.optionId ?? null } : null;
    const prefix = o && words ? `${o.label}\n\n` : "";
    const inline = o ? words || o.label : raw;
    const content = prepare
      ? files.prepare(exceedsTextLimit(prefix + inline, MAX_TEXT_CHARACTERS) && words ? raw : inline, true, prefix)
      : { text: prefix + inline, attachments: files.files() };
    return content ? { ask: ask(), ...content, optionId: o?.optionId ?? null } : null;
  };
  const id = answerKey(untrack(ask));
  props.register(id, { answer, hold: () => { const o = option(); return o?.destructive && confirmed() !== keyOf(o) ? copy().discardHold : undefined; }, busy: files.busy, dictating: mic.on, clearOnConfirm: () => {
    const draft = local.snapshot(), clearSubmitted = files.clearSubmitted();
    return () => { draft?.confirm(); clearSubmitted(); };
  } });
  onCleanup(() => props.register(id, null));
  // A question with options always keeps its answer line, so choosing one fills the line instead of adding it and the page
  // does not move under the pointer.
  const answerLine = () => !ask().options.length ? undefined : <div class="dc-selection">
    <For each={ask().options}>{o => <span class="dc-selection-size" aria-hidden="true">{copy().answer} <span class="w500">{resultPreview(o.label)}</span></span>}</For>
    <span aria-live="polite"><Show when={option()} fallback={`${copy().answer} ${text().trim() ? copy().wordsOnly : copy().notChosen}`}>{selected =>
      <>{copy().answer} <span class="w500"><InlineResultText text={selected().label} /></span></>
    }</Show></span>
    <button type="button" class="lnk dc-clear-choice" disabled={!option() || !!off()} classList={{ "dc-choice-empty": !option() }} onClick={() => choose(null)}>{copy().clearChoice}</button>
  </div>;
  const many = () => props.of > 1;
  // Built once for this question: a refreshed record of it must not rebuild the note's links and lose their focus. The note
  // reads the question's current facts by its id.
  const note = untrack(() => props.note(ask()));
  return <div class="dc-panel" hidden={props.hidden} id={`decision-${ask().id}`} role={many() ? "group" : undefined} lang={ask().language ?? "en"} aria-label={many() ? copy().position(props.n, props.of) : undefined}>
    {/* A batch member may carry a short topic label naming its subject. */}
    <Show when={many()}><div class="dc-n cap muted">{copy().position(props.n, props.of)}<Show when={ask().topic}> · <span class="ws-dc-topic">{ask().topic}</span></Show></div></Show>
    {/* The fixed question-source tokens have their own words; a worker role reads as a name (code-reviewer -> Code reviewer). */}
    <Show when={many()}><div class="dc-member-source ws-dc-from">{questionSource(ask())}</div></Show>
    <div class="dc-q" role="heading" aria-level="2"><ResultText breaks text={parts().title} /></div>
    <Show when={parts().description}>{description => <div class="dc-context"><ResultText breaks text={description()} /></div>}</Show>
    <Show when={ask().unavailable}><div class="cap st-warn ws-dc-note">{ask().unavailable}</div></Show>
    {note}
    {/* Answers that say what they do (the runtime's stop question) are full-width rows, the label over its consequence. */}
    <div class={ask().options.some(o => o.sub || o.recommended || o.pauses) ? "dc-opts dc-opts-rows" : "dc-opts"} role="radiogroup" aria-label={copy().choices(many() ? props.n : undefined)}>
      <Keyed each={ask().options} by={keyOf}>{(o, i) => {
        const id = createUniqueId();
        const checked = () => chosen() === keyOf(o());
        const label = createInlineResultText(() => o().label);
        const detail = createInlineResultText(() => o().sub ?? "");
        const select = () => { if (!off() && !ws.gate(props.needs)) choose(checked() ? null : keyOf(o())); };
        const contents = () => <>
          <span class="n" aria-hidden="true"><span class="dc-option-number">{i() + 1}</span><span class="dc-radio-dot" /></span>
          <span class="t" id={id + "-label"}>{label().nodes}<Show when={o().recommended}><span class="cap st-ok ws-dc-rec">{workspaceCopy("questionRecommended", ask().language ?? "en")}</span></Show><Show when={o().pauses}><span class="cap ws-dc-rec" data-pauses-task>{workspaceCopy("questionPausesTask", ask().language ?? "en")}</span></Show></span>
          <Show when={o().sub}><span class="sub" id={id + "-detail"}>{detail().nodes}</span></Show>
        </>;
        // Only options with links need separate hit targets. The link is never a descendant of the radio.
        return <Show when={label().hasLinks || detail().hasLinks} fallback={
          <button type="button" class="opt" role="radio" aria-checked={checked()} aria-disabled={off() ? "true" : undefined} data-why={off()} {...ws.needs(props.needs)} onClick={select}>{contents()}</button>
        }>
          <label class="opt ws-ask-option" classList={{ "ws-ask-selected": checked(), "ws-ask-disabled": !!off() }} for={id}>
            <button type="button" class="ws-ask-radio" id={id} role="radio" aria-labelledby={id + "-label"} aria-describedby={o().sub ? id + "-detail" : undefined}
              aria-checked={checked()} aria-disabled={off() ? "true" : undefined} data-why={off()} {...ws.needs(props.needs)} onClick={select} />
            {contents()}
          </label>
        </Show>;
      }}</Keyed>
    </div>
    <Show when={option()?.destructive ? option() : undefined}>{o => <div class="dc-discard cap st-warn ws-dc-note" role="alert" data-discard-confirmation>
      <div class="w500">{copy().discardHeading}</div>
      <div>{copy().discardSummary(o().discard?.fileCount ?? 0, o().discard?.bytes ?? 0, o().discard?.commits ?? 0)}</div>
      <ul class="dc-discard-files"><For each={o().discard?.files ?? []}>{file => <li>{file}</li>}</For></ul>
      <Show when={(o().discard?.fileCount ?? 0) > (o().discard?.files.length ?? 0)}><div>{copy().discardMore((o().discard?.fileCount ?? 0) - (o().discard?.files.length ?? 0))}</div></Show>
      <Show when={o().discard?.savePatch}><div>{copy().discardPatch}</div></Show>
      <label><input type="checkbox" checked={confirmed() === keyOf(o())} disabled={!!off()} onChange={e => setConfirmed(e.currentTarget.checked ? keyOf(o()) : null)} /> {copy().discardConfirm}</label>
    </div>}</Show>
    {/* The answer box writes the answer only: the task's model and effort were chosen for its session and an answer cannot change them. */}
    <MessageComposer questionTools class="dc-answer" label={copy().answerLabel(many() ? props.n : undefined)} placeholder={ask().options.length && !ask().optionsOnly ? copy().optionalWords : ask().options.length ? copy().own(!!props.projectId) : copy().write(!!props.projectId)} text={text()} onText={write} files={files} mic={mic}
      suggest={props.projectId ? { projectId: props.projectId } : undefined}
      effect={answerLine()} off={off()}
      extra={<Show when={props.plane?.why}>{why => <span class="cap muted dc-send-reason">{why()}</span>}</Show>}
      draft={{ shown: local.hasDraft(), warning: local.warning() ? workspaceCopy("textDraftStorageUnavailable", ask().language ?? "en") : undefined,
        discard: () => setText(""), label: workspaceCopy("discardAnswerDraft", ask().language ?? "en") }}
      send={props.plane ? { label: copy().send, needs: props.needs, why: props.plane.why, go: props.plane.go, text: true } : undefined} />
  </div>;
}

/** Answers the service acknowledged from this window, by question and per store, so a form mounted again (another tab) still reads them as given when a projection lists the same question open. */
const ACKNOWLEDGED_HOLD_MS = 60_000;
type Given = Record<string, { text: string; files?: AttachmentInput[] }>;
const acknowledged = new WeakMap<object, Map<string, { text: string; files?: AttachmentInput[]; at: number }>>();
const ledger = (store: object) => { let m = acknowledged.get(store); if (!m) acknowledged.set(store, m = new Map()); return m; };
const remember = (store: object, given: Given) => { const at = Date.now(), m = ledger(store); for (const [key, a] of Object.entries(given)) m.set(key, { ...a, at }); };
function recalled(store: object, asks: Ask[]): Given {
  const now = Date.now(), m = ledger(store), out: Given = {};
  for (const [key, a] of m) if (now - a.at > ACKNOWLEDGED_HOLD_MS) m.delete(key);
  for (const ask of asks) { const a = m.get(answerKey(ask)); if (a) out[answerKey(ask)] = { text: a.text, files: a.files }; }
  return out;
}

/**
 * The open questions of one run, as one form. Every question asked together is on view at once with its own answer, and
 * one button sends them all as one answer. Once sent, the form reads as answered until the machine's record catches up;
 * a refused send keeps every answer as it was, with the reason.
 */
export function QuestionForm(props: Shared & { asks: Ask[]; waiting: (ask: Ask) => string; onSubmitting?: (ids: string[], submitted: boolean) => void; onSend: (answers: AskAnswer[]) => Promise<CommandReceipt> | undefined }) {
  const ws = useWs();
  const [fields, setFields] = createSignal<Record<string, Field>>({});
  const register = (id: string, field: Field | null) => setFields(all => { const next = { ...all }; if (field) next[id] = field; else delete next[id]; return next; });
  /** The answers the machine recorded from this form, by question. */
  const [sent, setSent] = createSignal<Record<string, { text: string; files?: AttachmentInput[] }>>(recalled(ws.store, props.asks));
  /** The answers on their way, shown as answered from the press. Their fields stay behind them, so a refusal loses nothing. */
  const [inFlight, setInFlight] = createSignal<Record<string, { text: string; files?: AttachmentInput[] }>>({});
  const [sending, setSending] = createSignal(false);
  const [failure, setFailure] = createSignal<string | null>(null);
  const open = () => props.asks.filter(a => sent()[answerKey(a)] === undefined && inFlight()[answerKey(a)] === undefined);
  createEffect(() => {
    const notify = props.onSubmitting;
    if (!notify) return;
    const ids = props.asks.filter(a => sent()[answerKey(a)] || inFlight()[answerKey(a)]).map(a => a.id);
    if (!ids.length) return;
    notify(ids, true);
    onCleanup(() => notify(ids, false));
  });
  const many = () => props.asks.length > 1;
  const language = () => props.asks[0]?.language ?? "en";
  const copy = () => questionCopy(language());
  const heading = () => many() ? copy().count(props.asks.length) : copy().question;
  const answers = () => open().map(a => fields()[answerKey(a)]?.answer() ?? null);
  const ready = () => answers().filter(Boolean).length;
  const why = () => {
    const blocked = open().map(props.blocked).find(Boolean);
    if (blocked) return blocked;
    if (sending()) return copy().sending(many());
    if (open().some(a => fields()[answerKey(a)]?.dictating())) return copy().finishDictation;
    if (open().some(a => fields()[answerKey(a)]?.busy())) return copy().attachments;
    const held = open().map(a => fields()[answerKey(a)]?.hold?.()).find(Boolean);
    if (held) return held;
    if (ready() < open().length) return many() ? copy().incomplete(ready(), open().length) : copy().choose;
    return undefined;
  };
  const send = () => {
    if (why() || ws.gate(props.needs)) return;
    const prepared = open().map(a => fields()[answerKey(a)]?.answer(true) ?? null);
    if (prepared.some(a => a === null)) return;
    const list = prepared as AskAnswer[];
    try { wireAttachments(list.flatMap(a => a.attachments ?? [])); }
    catch (e) { setFailure(e instanceof Error ? e.message : copy().failure); return; }
    const confirmations = list.map(a => fields()[answerKey(a.ask)]?.clearOnConfirm());
    const work = props.onSend(list);
    if (!work) return;
    const given = Object.fromEntries(list.map(a => [answerKey(a.ask), { text: a.text, files: a.attachments }]));
    setFailure(null); setSending(true); setInFlight(given);
    void work.then(r => {
      if (r.ok) { for (const confirmed of confirmations) confirmed?.(); remember(ws.store, given); setSent(prior => ({ ...prior, ...given })); }
      else setFailure(r.message || copy().failure);
    }, () => setFailure(copy().failure)).finally(() => { setInFlight({}); setSending(false); });
  };
  const first = () => open()[0] ?? props.asks[0];
  const shown = useContext(ScreenActive);
  let form!: HTMLDivElement;
  // Number keys choose an option of a single visible question. Focus identifies a target when several forms are present.
  const onKey = (e: KeyboardEvent) => {
    const el = document.activeElement, typing = el instanceof HTMLTextAreaElement || el instanceof HTMLInputElement;
    if (many() || !shown() || typing || e.ctrlKey || e.metaKey || e.altKey || document.querySelector("dialog[open]") || !/^[1-8]$/.test(e.key)) return;
    if (!form || form.closest("[hidden]")) return;
    const nearby = form.closest(".conversation-actions");
    if (nearby && !form.contains(el) && nearby.querySelectorAll("[data-question-form]").length > 1) return;
    form.querySelector<HTMLElement>(`[id="decision-${first().id}"] .opt:nth-child(${e.key})`)?.click();
  };
  document.addEventListener("keydown", onKey);
  onCleanup(() => document.removeEventListener("keydown", onKey));
  return <div ref={form} data-question-form="" class={open().length === 0 ? "dc dc-done" : "dc"} role={many() ? "group" : undefined} lang={language()} aria-label={many() ? heading() : undefined}>
    <Show when={open().length}><div class="dc-h"><I n="question" s={14} /><span class="ws-dc-from">{many() ? heading() : questionSource(first())}</span><span class="r">{open().length ? props.waiting(first()) : ""}</span></div></Show>
    <Keyed each={props.asks} by={answerKey}>{(a, i) => <>
      <Show when={sent()[answerKey(a())] ?? inFlight()[answerKey(a())]}>{given => <Answered question={a().text} description={a().description} headline={a().headline} topic={a().topic} options={a().options} answer={given().text} files={given().files} pending={sent()[answerKey(a())] === undefined} />}</Show>
      <Show when={sent()[answerKey(a())] === undefined}>
        <Question ask={a} n={i() + 1} of={props.asks.length} hidden={inFlight()[answerKey(a())] !== undefined} needs={props.needs} blocked={props.blocked} note={props.note} projectId={props.projectId} draftScope={props.draftScope} register={register}
          plane={many() ? undefined : { get why() { return why(); }, go: send }} />
      </Show>
    </>}</Keyed>
    <Show when={failure()}>{f => <div class="cap st-warn ws-dc-note" role="alert">{f()} {copy().retained} <button type="button" class="lnk" onClick={send}>{copy().retry}</button></div>}</Show>
    <Show when={many() && open().length > 0}>
      <div class="dc-send">
        <span class="cap muted">{copy().progress(ready(), open().length)}</span>
        <Action kind="primary" why={ws.gate(props.needs) ?? why()} onClick={send}><I n="send" />{copy().sendAll}</Action>
      </div>
    </Show>
  </div>;
}

type SettledQuestion = { question: string; description?: string; headline?: string; topic?: string; options?: Ask["options"]; answer: string; at?: number | null; pending?: boolean; files?: AttachmentInput[] };

/** A legacy prompt can end with its actual question after several paragraphs of context. Keep that context intact. */
function settledHeading(props: SettledQuestion) {
  const prompt = props.question.trim();
  const short = (part: string) => !!part && part.length <= 160 && !part.includes("\n");
  if (short(prompt)) return prompt;
  if (props.headline && short(props.headline)) return props.headline;
  if (!prompt.includes("```")) {
    const paragraph = prompt.split(/\r?\n\s*\r?\n/).find(part => short(part) && /[?？]$/.test(part));
    const lastQuestion = trailingQuestion(prompt);
    if (lastQuestion || paragraph) return lastQuestion ?? paragraph!;
  }
  return props.topic?.trim() || (prompt ? "Question" : "");
}

export function Answered(props: SettledQuestion) {
  const heading = createMemo(() => settledHeading(props));
  const fullPrompt = () => props.question.trim() === heading() ? "" : props.question;
  const hasDetails = () => !!(props.question || props.description || props.options?.length);
  const [expanded, setExpanded] = createSignal(false);
  const detailsId = createUniqueId();
  let toggle: HTMLButtonElement | undefined;
  return <article class="qa qa-settled" aria-label={props.pending ? "Answer being sent" : "Answered question"} on:keydown={event => {
    if (event.key !== "Escape" || !expanded() || event.defaultPrevented || (event.target as Element).closest("dialog,[popover]")) return;
    event.preventDefault();
    event.stopPropagation();
    setExpanded(false);
    toggle?.focus({ preventScroll: true });
  }}>
    <div class="mine qa-a"><ResultText breaks text={props.answer} /><AttachChips files={props.files} open /></div>
    <div class="qa-meta">
      <span role={props.pending === undefined ? undefined : "status"}>{props.pending ? "Sending…" : "Answer sent"}</span>
      <Show when={props.at != null}> · <time class="qa-t" datetime={new Date(props.at!).toISOString()}>{clock(props.at!)}</time></Show>
      <Show when={hasDetails()}>
        <button type="button" class="qa-toggle" ref={toggle} aria-expanded={expanded()} aria-controls={detailsId} aria-label={`Question details: ${heading()}`} onClick={() => setExpanded(!expanded())}>Question details</button>
      </Show>
    </div>
    <Show when={hasDetails()}>
      <div class="qa-context" id={detailsId} hidden={!expanded()}>
        <div class="qa-q"><InlineResultText text={heading()} /></div>
        <Show when={expanded()}>
          <Show when={fullPrompt()}>{text => <ResultText breaks text={text()} />}</Show>
          <Show when={props.description}>{text => <ResultText breaks text={text()} />}</Show>
          <Show when={props.options?.length}><ul aria-label="Answer choices"><For each={props.options}>{o =>
            <li><InlineResultText text={o.label} /><Show when={o.sub}>{sub => <div><InlineResultText text={sub()} /></div>}</Show></li>
          }</For></ul></Show>
        </Show>
      </div>
    </Show>
  </article>;
}
