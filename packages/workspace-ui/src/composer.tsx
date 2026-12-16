import { LoadingBar } from "./skeleton";
import { shortcutKey } from "./markdown-field";
import { EXTERNAL_STOP_LABEL, stoppingForExternalClose, currentModelId, finishHandoff, plainChoice, classifiedPlanningFailure, stoppedPlanningComposerText } from "./selectors";
import { createEffect, createMemo, createRenderEffect, createSignal, createUniqueId, For, on, onCleanup, onMount, Show, untrack, useContext, type Accessor, type JSX } from "solid-js";
import { capabilityOf, effortLabel, FEATURES, machineDefaults, machineEffort, modelLabel, orderedEfforts, resolveEffort, type Attachment, type AttachmentInput, type Message, type SessionOptions, type Sprint, type TaskSettings, type WorkspaceCommand } from "@cortex/workspace-domain";
import { attachmentBytes, attachmentFile, attachmentName, attachmentPreview, attachmentRef, exceedsTextLimit, keepBytes, PASTE_ATTACH_CHARS, pastedText, pastedTextFile, prepareTextSubmission, readAttachments, sizeLabel, textAttachmentNote, textAtSelection, wireAttachments } from "./attachments";
import { autoGrow } from "./autogrow";
import "./composer.css";
import { answerInputCopy, UI_LOCALE, workspaceCopy } from "./copy";
import { useWs } from "./ctx";
import { setDragPreview } from "./drag-preview";
import { REQUESTING, RequestStatus } from "./request-feedback";
import { createTabRetention, createUnsent, onScreen, ScreenActive } from "./freshness";
import { createLocalDictation } from "./voice";
import { voiceLanguageName } from "./voice-client";
import { A, I, MenuItem, navigateMenu, Pop } from "./kit";
import { Action, Whole } from "./layout";
import { createLocalInput, taskDraftScope } from "./local-drafts";
import { createSuggest, SUGGEST_HINT, SuggestList, type SlashCommand, type SuggestOptions } from "./suggest";
import { MarkdownMirror, fenceCompletion, onFenceLine, MIRROR_MAX_CHARS } from "./markdown-field";
import { changesOffered, stale } from "./review-model";
import { duration, reworkBinding, resumeState, stopLabel, stopTaskBlocked, taskSettings, workingNow, type ComposerMode, type SessionModel } from "./session-model";
import { haptic } from "./haptics";
import { PlanningPlace, usePlanningSprint, useTaskRoutes } from "./task-place";
import { autoOf, STRATEGIES, strategyLabel, withAuto, withAutoPatch } from "./auto-route";

/** Attached files are uploaded once, as they are added; the draft holds their references until an explicit send or queue action. */
type PasteOutcome = { name: string; remove?: string } | { text: string; at?: { value: string; start: number; end: number } };
// Textareas normalize line endings; keep the original bytes for upload but match their displayed form in the draft.
const textareaText = (text: string) => text.replace(/\r\n?/g, "\n");
function createAttachmentStage(ws: ReturnType<typeof useWs>) {
  const [pastes, setPastes] = createSignal<PasteOutcome[]>([]);
  const [unattached, setUnattached] = createSignal<string[]>([]);
  const [files, setFiles] = createSignal<AttachmentInput[]>([]);
  const [error, setError] = createSignal(""), [busy, setBusy] = createSignal(false);
  let pending = Promise.resolve(), reading = 0;
  const add = (items: AttachmentInput[]) => setFiles([...files(), ...items]);
  // Bytes cross to the machine once, now; the draft keeps the references (and this window the bytes, for thumbnails).
  const uploaded = async (list: Attachment[]) => {
    const refs = await ws.store.uploadAttachments(list);
    refs.forEach((r, i) => { const ref = attachmentRef(r); if (ref && list[i]) keepBytes(ref, list[i].data); });
    return refs;
  };
  const ingest = (items: File[]) => {
    if (!items.length) return;
    reading++; setBusy(true);
    pending = pending.then(async () => {
      try { const added = await readAttachments(items, files()); add(await uploaded(added)); setError(""); }
      catch (e) { setError(e instanceof Error ? e.message : "This file could not be read."); }
    }).finally(() => { reading--; setBusy(reading > 0); });
  };
  // Compute the filename and remaining budget inside the queue so rapid pastes cannot claim the same slot.
  const ingestText = (text: string, at?: { value: string; start: number; end: number }, retry = false) => {
    reading++; setBusy(true);
    pending = pending.then(async () => {
      try {
        const file = pastedTextFile(text, files());
        add(await uploaded(await readAttachments([file], files())));
        setError("");
        setPastes(all => [...all, { name: file.name, ...(retry ? { remove: text } : {}) }]);
      } catch (e) {
        setError(`${e instanceof Error ? e.message : "The text file could not be attached."} The paste remains in the draft; resolve the attachment problem and retry.`);
        if (!retry) { setUnattached(all => [...all, text]); setPastes(all => [...all, { text, at }]); }
      }
    }).finally(() => { reading--; setBusy(reading > 0); });
  };
  const prepare = (text: string, allowFiles = true, prefix?: string) => {
    if (blocked(text)) { setError("A large paste could not be attached. Resolve the attachment problem and retry."); return null; }
    try { return prepareTextSubmission(text, files(), allowFiles && ws.can(FEATURES.attachments), prefix); }
    catch (e) { setError(e instanceof Error ? e.message : "The text file could not be attached."); return null; }
  };
  /** `refused` keeps the bytes out and says why; `report` says so when the machine finds nothing to attach. */
  const pasteNative = (drop = false, how: { refused?: string; report?: boolean } = {}) => {
    reading++; setBusy(true);
    pending = pending.then(async () => {
      try {
        const added = await (drop ? ws.store.takeDroppedFiles() : ws.store.readClipboardImage());
        if (how.refused) { if (added.length) setError(how.refused); return; }
        if (!added.length) { if (how.report) setError("The clipboard has no image to attach."); return; }
        wireAttachments([...files(), ...added]); add(await uploaded(added)); setError("");
      } catch (e) { setError(e instanceof Error ? e.message : "Clipboard is unavailable."); }
    }).finally(() => { reading--; setBusy(reading > 0); });
  };
  const clearSubmitted = () => {
    const submitted = files();
    return () => { if (files() === submitted) setFiles([]); };
  };
  const blocked = (text: string) => unattached().some(paste => textareaText(text).includes(textareaText(paste)));
  const pendingPaste = (text: string) => unattached().find(p => textareaText(text).includes(textareaText(p)));
  const rememberPaste = (text: string) => setUnattached(all => [...all, text]);
  const retryPaste = (text: string) => {
    text = textareaText(text);
    const paste = unattached().find(p => text.includes(textareaText(p)));
    if (!paste || busy()) return;
    const shown = textareaText(paste);
    if (text.indexOf(shown) !== text.lastIndexOf(shown)) { setError("The pasted text appears more than once. Remove duplicates before attaching it so the right text is preserved."); return; }
    ingestText(paste, undefined, true);
  };
  const finishRetry = (text: string) => setUnattached(all => { const i = all.indexOf(text); return i < 0 ? all : [...all.slice(0, i), ...all.slice(i + 1)]; });
  return { files, error, busy, ingest, ingestText, pastes, blocked, pendingPaste, rememberPaste, retryPaste, finishRetry, clearPastes: () => setPastes([]), prepare, pasteNative, clearSubmitted, refuse: (message: string) => setError(message), set: (items: AttachmentInput[]) => setFiles(items), add, remove: (item: AttachmentInput) => { setFiles(files().filter(f => f !== item)); setError(""); }, clear: () => { setFiles([]); setError(""); setUnattached([]); } };
}
export type Attachments = ReturnType<typeof createAttachmentStage>;

// Explicit handoff from a text-only surface. The conversation stages a file, but never sends it.
const taskTextDrafts = new WeakMap<ReturnType<typeof useWs>, ReturnType<typeof newTaskTextDrafts>>();
function newTaskTextDrafts() { return createSignal(new Map<string, string>()); }
function taskTextStage(ws: ReturnType<typeof useWs>) {
  let stage = taskTextDrafts.get(ws);
  if (!stage) { stage = newTaskTextDrafts(); taskTextDrafts.set(ws, stage); }
  return stage;
}
export function stageTaskText(ws: ReturnType<typeof useWs>, taskId: string, text: string, beforeMove?: () => void): string | undefined {
  if (!ws.can(FEATURES.attachments)) return "This machine does not accept attachments. The text is still here.";
  const [get, set] = taskTextStage(ws);
  if (get().has(taskId)) return "Open the task conversation to finish moving the previous draft first.";
  beforeMove?.();
  set(new Map(get()).set(taskId, text));
}
export function moveSideChatText(ws: ReturnType<typeof useWs>, taskId: string, text: string, beforeMove: () => void) {
  const view = ws.store.index().byId.get(taskId);
  if (!view || view.unknown || view.task.archive || view.column === "archive" || view.machine.connection !== "connected")
    return "The task conversation cannot take a message right now. The text is still here.";
  const reason = stageTaskText(ws, taskId, text, beforeMove);
  if (!reason) ws.go({ name: "task", machine: view.machine.id, task: taskId });
  return reason;
}
const staged = new WeakMap<ReturnType<typeof useWs>, Map<string, Attachments>>();

/** A read or upload belongs to the editor where it began, even after navigation. */
export function createAttachments(scope?: Accessor<readonly (string | null)[] | undefined>) {
  const ws = useWs();
  const fallback = createAttachmentStage(ws);
  if (!scope) return fallback;
  const stages = staged.get(ws) ?? new Map<string, Attachments>();
  staged.set(ws, stages);
  const active = createMemo(() => {
    const parts = scope();
    if (!parts) return fallback;
    const id = JSON.stringify(parts);
    const existing = stages.get(id);
    if (existing) return existing;
    const stage = createAttachmentStage(ws);
    stages.set(id, stage);
    return stage;
  });
  return {
    files: () => active().files(), error: () => active().error(), busy: () => active().busy(),
    ingest: (items: File[]) => active().ingest(items),
    ingestText: (text: string, at?: { value: string; start: number; end: number }) => active().ingestText(text, at),
    pastes: () => active().pastes(), clearPastes: () => active().clearPastes(),
    blocked: (text: string) => active().blocked(text),
    pendingPaste: (text: string) => active().pendingPaste(text),
    rememberPaste: (text: string) => active().rememberPaste(text),
    retryPaste: (text: string) => active().retryPaste(text),
    finishRetry: (text: string) => active().finishRetry(text),
    prepare: (text: string, allowFiles?: boolean, prefix?: string) => active().prepare(text, allowFiles, prefix),
    pasteNative: (drop?: boolean, how?: { refused?: string; report?: boolean }) => active().pasteNative(drop, how),
    refuse: (message: string) => active().refuse(message),
    set: (items: AttachmentInput[]) => active().set(items),
    add: (items: AttachmentInput[]) => active().add(items),
    remove: (item: AttachmentInput) => active().remove(item),
    clear: () => active().clear(),
    clearSubmitted: () => active().clearSubmitted(),
  };
}
export function attachmentEvents(a: Attachments, enabled: () => boolean, onRetain: (text: string, field: HTMLTextAreaElement) => void) {
  const ws = useWs();
  const can = () => enabled() && ws.can(FEATURES.attachments);
  const refusal = () => ws.can(FEATURES.attachments) ? "Attachments can't be added here right now." : "Attachments are not available on this machine.";
  return {
    onDragOver: (e: DragEvent) => { if (e.dataTransfer?.types.some(t => t === "Files" || t === "text/uri-list")) { e.preventDefault(); if (e.dataTransfer) e.dataTransfer.dropEffect = can() ? "copy" : "none"; } },
    onDrop: (e: DragEvent) => {
      const transfer = e.dataTransfer;
      if (!transfer || e.defaultPrevented) return;
      const files = Array.from(transfer.files ?? []);
      if (!files.length && !transfer.types.includes("text/uri-list")) return;
      e.preventDefault();
      e.stopPropagation();
      if (!can()) a.refuse(refusal());
      else if (files.length) a.ingest(files);
      else a.pasteNative(true);
    },
    onPaste: (e: ClipboardEvent) => {
      const clip = e.clipboardData;
      if (!clip) return;
      const types = [...(clip.types ?? [])];
      const pasted = clip.getData?.("text/plain") ?? "";
      if (pasted) {
        if (!exceedsTextLimit(pasted, PASTE_ATTACH_CHARS) || !(e.target instanceof HTMLTextAreaElement)) return;
        const field = e.target;
        e.preventDefault();
        if (!can()) { a.rememberPaste(pasted); onRetain(pasted, field); a.refuse(refusal()); return; }
        a.ingestText(pasted, { value: field.value, start: field.selectionStart, end: field.selectionEnd });
        return;
      }
      // Ordinary text stays an ordinary paste, whatever else the clipboard offers.
      if (types.includes("text/plain")) return;
      const named = [...(clip.files ?? [])], images = named.length ? [] : [...(clip.items ?? [])].flatMap(item => { const file = item.kind === "file" && item.type.startsWith("image/") ? item.getAsFile() : null; return file ? [file] : []; });
      const found = [...named, ...images];
      // No text will land in the field. WebKitGTK reports a clipboard image as nothing at all, or as only its text/html, so what it did not report is asked of the machine.
      e.preventDefault();
      if (found.length) { if (can()) a.ingest(found); else a.refuse(refusal()); return; }
      if (can()) a.pasteNative(false, { report: types.length > 0 }); else a.pasteNative(false, { refused: refusal() });
    },
  };
}
export const AttachmentStatus = (props: { a: Attachments }) => <>
  <Show when={props.a.busy()}><LoadingBar label="Reading attachments…" /></Show>
  <Show when={props.a.error()}><div class="cap st-warn" role="alert">{props.a.error()}</div></Show>
</>;
/** Attach keeps its place in every composer. When files cannot be added it stays, unusable, with the reason. */
export function AttachButton(props: { a: Attachments; icon?: string; label?: string; disabled?: string; describedBy?: string }) {
  const ws = useWs();
  let input!: HTMLInputElement;
  const off = () => props.disabled ?? (ws.can(FEATURES.attachments) ? undefined : "Attachments are not available on this machine.");
  return <>
    <Show when={!off()}><input ref={input} type="file" multiple hidden aria-label="Choose files" onChange={e => { props.a.ingest([...(e.currentTarget.files ?? [])]); e.currentTarget.value = ""; }} /></Show>
    <button data-tooltip="" type="button" class="ib" aria-label={props.label ?? "Attach files"} aria-disabled={off() ? "true" : undefined} data-why={off()} aria-describedby={off() ? props.describedBy : undefined} onClick={e => { if (!off()) input.click(); }}><I n={props.icon ?? "clip"} /></button>
  </>;
}
function AttachChip(props: { file: AttachmentInput; onRemove?: (name: AttachmentInput) => void; open?: boolean }) {
  const ws = useWs();
  const name = () => attachmentName(props.file);
  const preview = () => attachmentPreview(props.file);
  const face = () => <>
    <Show when={preview()} fallback={<I n="file" s={12} />}>{src => <img class="ws-att-thumb" src={src()} alt="" />}</Show>
    <span class="trunc">{name()}</span>
    {/* A text that was pasted as a file has no name of its own to recognise it by, so its size is shown. */}
    <Show when={pastedText(name()) && attachmentBytes(props.file) > 0}><span class="ws-att-size">{sizeLabel(attachmentBytes(props.file))}</span></Show>
  </>;
  // A saved file opens by fetching its bytes then; its chip is drawn from its name and type alone.
  const openable = () => props.open ? attachmentFile(props.file) ?? attachmentRef(props.file) : null;
  // A saved row that kept only the name says so when pressed, instead of looking like a file that opens.
  const nameOnly = () => <Show when={props.open} fallback={<span class="ws-att-face">{face()}</span>}>
    <button type="button" class="ws-att-face" aria-label={`${name()}, name only`} aria-disabled="true" data-why="Only the name of this file was kept, so it cannot be opened here.">{face()}</button>
  </Show>;
  return <span class="chip ws-att">
    <Show when={openable()} fallback={nameOnly()}>
      {file => <button type="button" class="ws-att-face ws-att-open" aria-label={`Open ${name()}`} onClick={e => { e.currentTarget.focus({ preventScroll: true }); ws.open({ kind: "attachment", file: file() }); }}>{face()}</button>}
    </Show>
    <Show when={props.onRemove}><button type="button" class="ws-att-x" aria-label={`Remove ${name()}`} onClick={() => props.onRemove!(props.file)}><I n="x" s={12} /></button></Show>
  </span>;
}
export const AttachChips = (props: { files: AttachmentInput[] | undefined; onRemove?: (name: AttachmentInput) => void; open?: boolean }) => <Show when={props.files?.length}>
  <span class="ws-atts"><For each={props.files}>{f => <AttachChip file={f} onRemove={props.onRemove} open={props.open} />}</For></span>
</Show>;

/** What was attached to a saved task. The bytes are read on request, so a board never carries them. */
export function TaskAttachments(props: { taskId: string }) {
  const ws = useWs();
  const [files, setFiles] = createSignal<AttachmentInput[]>([]);
  const [failed, setFailed] = createSignal(false);
  let asked = 0;
  const read = () => {
    const at = ++asked;
    setFiles([]);
    setFailed(false);
    ws.store.readTaskAttachments(props.taskId).then(list => { if (at === asked) setFiles(list); }, () => { if (at === asked) setFailed(true); });
  };
  const savedKey = createMemo(() => { const task = ws.store.index().byId.get(props.taskId)?.task; return `${props.taskId}:${task?.executionId ? "started" : task?.sourceVersion ?? "draft"}`; });
  createEffect(on(savedKey, read));
  return <>
    <Show when={failed()}><div class="cap st-warn" role="status">Attachments could not be read. <button class="lnk" onClick={read}>Retry</button></div></Show>
    <AttachChips files={files()} open />
  </>;
}
const label = (list: readonly { id: string; label: string }[], id: string) => list.find(x => x.id === id)?.label ?? plainChoice(id);

/**
 * A composer's one bar: its controls only. No words sit beside the send button: a control that cannot be used says why in
 * its own box, opened by a press or keyboard focus (ReasonTip), so nothing beside the plane reads as being about it.
 */
export function CBar(props: { children: JSX.Element }) {
  return <div class="c-bar">{props.children}</div>;
}

/**
 * Model, effort, then Settings for access and language: the same choices on a new task and in every composer that calls an
 * engine. `compact` leaves Settings out where only the model and effort apply.
 */
export function RouteBar(props: { id: string; hint?: string; settings: TaskSettings; onChange: (patch: Partial<TaskSettings>) => void; up?: boolean; combined?: boolean; disabled?: string; compact?: boolean; needs?: WorkspaceCommand["type"]; options?: SessionOptions; auto?: boolean; sprint?: boolean; resolved?: string[]; settingsLink?: boolean }) {
  const ws = useWs();
  const options = () => props.options ?? ws.store.state().options;
  const effortsFor = (model: string) => {
    const offered = options().models.find(m => m.id === model)?.efforts;
    const choices = options().efforts.filter(e => !offered || offered.includes(e.id));
    return orderedEfforts(choices.map(e => e.id)).map(id => choices.find(e => e.id === id)!);
  };
  const model = () => currentModelId(options().models, props.settings.model);
  const efforts = () => effortsFor(model());
  const effortFor = (id: string) => resolveEffort(props.settings.effort, machineEffort(ws.machine()),
    effortsFor(id).filter(e => !e.unavailable).map(e => e.id));
  const align = () => props.up ? "up" as const : "left" as const;
  const cls = () => props.up ? "pop-up" : "pop-anchor";
  // A session that offers no list leaves its control off. A choice is never filled in for it.
  const trigger = (kind: string, title: string, icon: string, list: () => readonly { id: string; label: string }[], id: () => string) => {
    const off = () => list().length ? (props.disabled ?? (props.needs && ws.gate(props.needs) ? ws.t("machineRoute") : undefined)) : ws.store.optionsKnown() ? ws.t("noOptions") : ws.t("optionLoading");
    const text = () => list().length && id() ? label(list(), id()) : ws.store.optionsKnown() ? ws.t("optionUnavailable") : ws.t("optionLoading");
    return <button class="sel" popovertarget={off() ? undefined : `m-${kind}-${props.id}`} aria-disabled={off() ? "true" : undefined} data-why={off()} aria-label={`${title}: ${text()}`}>
      <I n={icon} s={14} /><span class="sel-t"><Show when={list().length && id() || ws.store.optionsKnown()} fallback={<LoadingBar label={text()} />}>{text()}</Show></span><I n="chevron-down" s={12} />
    </button>;
  };
  // Access and language share one Settings control: they are set once per task and rarely changed while writing.
  const settingsOff = () => options().modes.length || options().languages.length ? (props.disabled ?? (props.needs && ws.gate(props.needs) ? ws.t("machineRoute") : undefined)) : ws.t("noOptions");
  const settingsText = () => [options().modes.length ? `Access mode: ${label(options().modes, props.settings.mode)}` : "", options().languages.length ? `Message language: ${label(options().languages, props.settings.language)}` : ""].filter(Boolean).join(", ");
  // Cortex Adaptive Auto: the runtime picks the coordinator's model and effort; the picked model stays as the manual route.
  const auto = () => props.auto ? autoOf(props.settings) : null;
  const classifier = () => {
    const config = ws.machine()?.config, choice = config?.surfaces.auxiliary_models?.task_classification;
    return choice && config ? `${modelLabel(config.catalogue, choice.engine, choice.model)}${choice.effort ? `, ${effortLabel(choice.effort)}` : ""}` : "Auxiliary Automatic";
  };
  const pool = () => {
    const listed = ws.machine()?.config.surfaces.routing.coordinatorModels;
    return listed ? `Coordinator models (${listed.length})` : "Worker tiers (no Coordinator models list)";
  };
  const settingsPage = (page: "auxiliary" | "coordinator") => { const machine = ws.machine()?.id; if (machine) ws.go({ name: "settings", section: "orchestration", machine, page }); };
  // The Auto choice kept as the default of every new task (Defaults > Coordinator keeps the same value).
  const savedAuto = () => ws.machine()?.config.surfaces.user_defaults.autoCoordinator ?? null;
  const saveDefault = (value: NonNullable<ReturnType<typeof autoOf>> | null) => {
    const machine = ws.machine();
    if (!machine || ws.gate("save_surface")) return;
    ws.run({ type: "save_surface", machineId: machine.id, surface: "user_defaults", value: { ...machine.config.surfaces.user_defaults, autoCoordinator: value }, revision: machine.config.revisions.user_defaults });
  };
  // While Auto is the default, a strategy or escalation change made here is kept as the default too.
  const changeAuto = (patch: Partial<Pick<NonNullable<ReturnType<typeof autoOf>>, "strategy" | "adaptiveEscalation">>) => {
    const next = withAutoPatch(props.settings, patch);
    props.onChange(next);
    if (savedAuto() && next.coordinator) saveDefault({ ...next.coordinator, mode: "auto" });
  };
  const autoItems = () => <>
      <div class="mi-h mi-h-sec">Coordinator</div>
      <MenuItem option label="Auto" sub={props.sprint ? "Plans with an automatic model; each created task gets Auto too, with a strategy the sprint coordinator picks" : "Chooses the model and effort for the task"} check={!!auto()} onSelect={() => props.onChange(withAuto(props.settings, true))} />
      <Show when={auto()}>{a => <>
        <div class="mi-sep"></div>
        <div class="mi-h mi-h-sec">{props.sprint ? "Default routing strategy" : "Routing strategy"}</div>
        <For each={STRATEGIES}>{s => <MenuItem option label={s.label} sub={s.sub} check={a().strategy === s.id} onSelect={() => changeAuto({ strategy: s.id })} />}</For>
        <div class="mi-sep"></div>
        <div class="mi-h mi-h-sec">Auto options</div>
        <MenuItem option label="Adaptive escalation" sub="Upgrade the coordinator when necessary" check={a().adaptiveEscalation} onSelect={() => changeAuto({ adaptiveEscalation: !a().adaptiveEscalation })} />
        <MenuItem option label="Use Auto for new tasks" sub="Keep Auto as the default for new tasks and sprints instead of a model" check={!!savedAuto()} onSelect={() => saveDefault(savedAuto() ? null : { ...a(), mode: "auto" })} />
        <MenuItem option label="Classifier" sub={classifier()} onSelect={() => settingsPage("auxiliary")} />
        <MenuItem option label="Model pool" sub={pool()} onSelect={() => settingsPage("coordinator")} />
      </>}</Show>
      <div class="mi-sep"></div>
  </>;
  const modelItems = () => <>
      <Show when={props.auto}>{autoItems()}</Show>
      <div class="mi-h mi-h-sec">{props.auto ? (props.sprint ? "Manual: planning model" : "Manual: coordinator model") : "Coordinator model for this task"}</div>
      <For each={options().models}>{m => <MenuItem option label={m.label} sub={m.unavailable ?? m.engine} disabled={m.unavailable} check={!auto() && m.id === model()} onSelect={() => props.onChange({ model: m.id, effort: effortFor(m.id), ...(props.auto ? withAuto(props.settings, false) : {}) })} />}</For>
  </>;
  const effortItems = () => <>
      <div class="mi-h">Effort</div>
      <For each={efforts()}>{e => <MenuItem option label={e.label} sub={e.unavailable} disabled={e.unavailable} check={e.id === effortFor(model())} onSelect={() => props.onChange({ effort: e.id })} />}</For>
  </>;
  const setItems = () => <>
        <Show when={options().modes.length}>
          <div class="mi-sep"></div>
          <div class="mi-h mi-h-sec">Access mode</div>
          <For each={options().modes}>{m => <MenuItem label={m.label} sub={m.sub} check={m.id === props.settings.mode} onSelect={() => props.onChange({ mode: m.id as TaskSettings["mode"] })} />}</For>
        </Show>
        <Show when={options().modes.length && options().languages.length}><div class="mi-sep"></div></Show>
        <Show when={options().languages.length}>
          <div class="mi-h mi-h-sec">Message language</div>
          <For each={options().languages}>{l => <MenuItem label={l.label} check={l.id === props.settings.language} onSelect={() => props.onChange({ language: l.id as TaskSettings["language"] })} />}</For>
        </Show>
  </>;
  const name = (items: readonly { id: string; label: string }[], id: string) => items.length && id ? label(items, id) : ws.store.optionsKnown() ? ws.t("optionUnavailable") : ws.t("optionLoading");
  const modelText = () => auto() ? "Auto" : name(options().models, model());
  const effortText = () => auto() ? strategyLabel(auto()!.strategy) : name(efforts(), effortFor(model()));
  // No route at all: one plain statement and a way to fix it, not "Unavailable · Unavailable".
  const noModel = () => !!props.settingsLink && !auto() && !options().models.length && ws.store.optionsKnown();
  const routeText = () => noModel() ? "No model available" : [modelText(), effortText(), ...(auto() ? props.resolved ?? [] : [])].join(auto() ? " - " : " · ");
  const hasChoices = () => options().models.length || efforts().length || options().modes.length || options().languages.length;
  const combinedOff = () => props.disabled ?? (props.needs && ws.gate(props.needs) ? ws.t("machineRoute") : undefined)
    ?? (hasChoices() ? undefined : ws.store.optionsKnown() ? ws.t("noOptions") : ws.t("optionLoading"));
  const combinedId = `m-route-${createUniqueId()}`;
  if (props.combined) return <div class="c-route c-route-combined">
    <button class="sel" type="button" popovertarget={combinedOff() ? undefined : combinedId} aria-disabled={combinedOff() ? "true" : undefined} data-why={combinedOff()} aria-label={`Model and effort: ${routeText()}`}>
      <span class="sel-t"><Show when={!noModel()} fallback="No model available"><span data-route-model="">{modelText()}</span>{auto() ? " - " : " · "}<span data-route-effort="">{effortText()}</span><Show when={auto() && props.resolved?.length}>{" - "}{props.resolved!.join(" - ")}</Show></Show></span><I n="chevron-down" s={12} />
    </button>
    <Show when={noModel()}><A class="lnk cap" to={{ name: "settings", section: "orchestration", machine: ws.machine().id, page: "models" }}>Settings</A></Show>
    <Show when={props.hint}><span class="c-hint" role="status">{props.hint}</span></Show>
    <Show when={!combinedOff()}><Pop id={combinedId} class={`${cls()} pop-wide`} align={align()} label="Task settings" style={{width: "340px", "max-height": "60vh", "overflow-y": "auto"}}>
      {/* A narrow selector clips its label; its own open surface repeats the complete trusted route, wrapped, once. */}
      <Show when={auto() && props.resolved?.length}>
        <div class="mi-h" data-route-summary="" style={{ "white-space": "normal", "overflow-wrap": "anywhere" }}>Selected route: <span data-route-full="" style={{ color: "var(--fg)" }}>{routeText()}</span></div>
        <div class="mi-sep"></div>
      </Show>
      <Show when={options().models.length}>{modelItems()}</Show><Show when={efforts().length && !auto()}>{effortItems()}</Show>{setItems()}
    </Pop></Show>
  </div>;
  return <div class="c-route">
    {trigger("model", "Coordinator model", "cpu", () => options().models, model)}
    {trigger("effort", "Reasoning effort", "gauge", efforts, () => effortFor(model()))}
    <Show when={props.hint}><span class="c-hint" role="status">{props.hint}</span></Show>
    <Show when={!props.compact}>
      <button data-tooltip="" type="button" class="ib c-set" popovertarget={settingsOff() ? undefined : `m-set-${props.id}`} aria-disabled={settingsOff() ? "true" : undefined} data-why={settingsOff()} aria-label={`Settings${settingsText() ? `. ${settingsText()}` : ""}`}><I n="sliders" /></button>
    </Show>
    <Show when={!props.needs || !ws.gate(props.needs)}>
    <Pop id={`m-model-${props.id}`} class={cls()} align={align()} label="Coordinator model" style={{ width: "280px" }}>
      {modelItems()}
    </Pop>
    <Pop id={`m-effort-${props.id}`} class={cls()} align={align()} label="Effort">
      {effortItems()}
    </Pop>
    <Show when={!props.compact}>
      <Pop id={`m-set-${props.id}`} class={`${cls()} pop-wide`} align={align()} label="Settings" style={{ width: "340px" }}>
      {setItems()}
      </Pop>
    </Show>
    </Show>
  </div>;
}

const time = (s: number) => duration(s * 1000);

/** Dictation lands only in the editable draft. Sending takes a separate click, so voice can never send on its own. */
export function createDictation() {
  const ws = useWs();
  if (ws.voice) return createLocalDictation(ws.voice);
  const [on, setOn] = createSignal(false);
  const [seconds, setSeconds] = createSignal(0);
  const [words, setWords] = createSignal(0);
  const [fault, setFault] = createSignal<string | null>(null);
  let clock: ReturnType<typeof setInterval> | undefined, speech: ReturnType<typeof setInterval> | undefined;
  const spoken = () => ws.demo?.dictation.spoken ?? [];
  const stop = () => { clearInterval(clock); clearInterval(speech); setOn(false); };
  onCleanup(stop);
  return {
    on, seconds, fault, words, stop,
    phase: () => "recording" as const, progress: () => 100, language: () => undefined,
    pause: async () => { clearInterval(clock); clearInterval(speech); },
    finish: async () => { const text = spoken().slice(0, words()).join(" "); stop(); return text; },
    toggle() { if (on()) { clearInterval(clock); clearInterval(speech); } else this.start(); },
    text: () => spoken().slice(0, words()).join(" "),
    finished: () => spoken().join(" "),
    clearFault: () => setFault(null),
    start() {
      const voice = ws.demo?.dictation;
      if (!voice) return;
      const reason = voice.fault();
      if (reason) { setFault(reason); return; }
      setFault(null); setSeconds(0); setWords(1); setOn(true);
      clock = setInterval(() => setSeconds(s => s + 1), 1000);
      speech = setInterval(() => setWords(w => Math.min(spoken().length, w + 1)), 450);
    },
  };
}
export type Dictation = ReturnType<typeof createDictation>;

export function MicBar(props: { mic: Dictation; onInsert: (text: string) => void; onInsertAndSend?: (text: string) => void }) {
  const ws = useWs();
  // A parked tab listens to nothing. What was heard so far stays ready to insert on return.
  createEffect(on(useContext(ScreenActive), shown => { if (!shown && props.mic.on()) void props.mic.pause(); }, { defer: true }));
  const [finishing, setFinishing] = createSignal(false);
  const finish = async (use?: (text: string) => void) => {
    if (finishing()) return;
    setFinishing(true);
    try { const text = await props.mic.finish(); if (text) use?.(text); }
    finally { setFinishing(false); }
  };
  const language = () => {
    const bound = props.mic.language();
    return bound ? voiceLanguageName(bound) : "";
  };
  const status = () => ({ starting: ws.shell?.kind === "phone" ? "Starting…" : "Starting local dictation…", downloading: "Downloading " + (language() || "speech") + " model: " + props.mic.progress() + "%", loading: "Loading local speech model…", recording: ws.shell?.kind === "phone" ? "Listening" : "Listening · Ctrl+D to stop", stopping: "Finishing transcription…", ready: "Ready to insert", error: "", cancelled: "" }[props.mic.phase()]);
  return <>
    <Show when={props.mic.on()}>
      <div class="micbar" role="group" aria-label={ws.t("voiceLabel")}>
        <I n="mic" s={14} class="st-bad" /><span class="mic-time">{time(props.mic.seconds())}</span>
        <span class="cap muted"><Show when={["starting", "loading"].includes(props.mic.phase())} fallback={<span role="status">{status()}</span>}><LoadingBar label={status()!} /></Show></span>
        <span class="mic-text" aria-live="polite">{props.mic.text()}</span>
        <span class="cap faint">{ws.voice ? ws.voice.badge ?? ["On-device", language(), "not sent"].filter(Boolean).join(" · ") : ws.t("voiceBadge")}</span>
        <button class="btn btn-sm" onClick={() => props.mic.stop()}>Cancel</button>
        <button class="btn btn-line btn-sm" disabled={finishing() || !props.mic.text()} onClick={() => void finish(props.onInsert)}>Insert</button>
        <Show when={props.onInsertAndSend}><button class="btn btn-primary btn-sm" disabled={finishing() || !props.mic.text()} onClick={() => void finish(props.onInsertAndSend)}>Insert and send</button></Show>
      </div>
    </Show>
    <Show when={props.mic.fault()}>{f => <div class="micbar" role="alert"><I n="mic" s={14} class="st-warn" /><span class="mic-text">{f()}</span><button class="btn btn-sm" onClick={() => props.mic.clearFault()}>Dismiss</button></div>}</Show>
  </>;
}
export function MicButton(props: { mic: Dictation; label?: string; disabled?: string; describedBy?: string }) {
  const ws = useWs();
  const off = () => props.disabled ?? (ws.voice || (ws.demo?.dictation && ws.can(FEATURES.voice)) ? undefined : ws.t("noVoice"));
  let button!: HTMLButtonElement;
  const toggle = () => { if (!off()) props.mic.toggle(); };
  const shown = useContext(ScreenActive);
  onMount(() => {
    const key = (e: KeyboardEvent) => {
      if (!shown() || e.defaultPrevented || e.repeat || !(e.ctrlKey || e.metaKey) || e.altKey || e.shiftKey || shortcutKey(e) !== "d") return;
      if (document.activeElement?.closest(".terminal")) return;
      const composer = document.activeElement?.closest(".composer");
      const first = [...onScreen().querySelectorAll<HTMLButtonElement>('[data-voice-input]')].find(b => b.getAttribute("aria-disabled") !== "true" && b.getClientRects().length);
      if ((composer ? composer === button.closest(".composer") : first === button) && !off()) { e.preventDefault(); toggle(); }
    };
    document.addEventListener("keydown", key); onCleanup(() => document.removeEventListener("keydown", key));
  });
  // Voice keeps its place beside Attach. Where dictation cannot run, it stays, unusable, with the reason.
  return <button data-tooltip="" ref={button} data-voice-input="" type="button" class="ib" aria-label={props.label ?? "Voice input"} aria-pressed={!off() && props.mic.on() && props.mic.phase() === "recording"}
    aria-disabled={off() ? "true" : undefined} data-why={off()} aria-describedby={off() ? props.describedBy : undefined} onClick={toggle}><I n="mic" /></button>;
}

/**
 * The composer's one action button. Usually the paper plane that sends or saves a draft; where a run is controlled from the
 * composer and the field is empty, it is Start, Stop or Resume. It keeps one size and place whatever it is, named for what it does.
 */
export function SendButton(props: { label: string; why?: string; needs?: WorkspaceCommand["type"]; onClick: () => void; describedBy?: string; icon?: string; shortcut?: string; hint?: string; text?: boolean }) {
  const ws = useWs();
  const gated = () => props.needs ? ws.gate(props.needs) : undefined;
  const why = () => gated() || props.why;
  return <button aria-description={props.hint} data-tooltip={props.hint ?? (props.shortcut ? `${props.label} · ${props.shortcut} to send` : "")} type="button" class="ib mc-send c-send" classList={{ "mc-send-text": props.text }} aria-label={props.label} aria-disabled={why() ? "true" : undefined} data-why={why()} aria-describedby={!gated() && why() ? props.describedBy : undefined} onClick={() => { if (!why()) props.onClick(); }}>
    <Show when={props.text} fallback={<I n={props.icon ?? "arrow-up"} class={props.icon === "loader" ? "spin" : undefined} />}><Show when={props.icon}>{icon => <I n={icon()} s={14} />}</Show>{props.label}</Show>
  </button>;
}

export type MessageComposerProps = {
  questionTools?: boolean;
  /** The status capsule: one line above the input card (ComposerStatus). */
  status?: JSX.Element;
  /** The writing area's accessible name. */
  label: string;
  placeholder: string;
  text: string;
  onText: (value: string) => void;
  files: Attachments;
  mic: Dictation;
  /** Who receives the draft, or what sending changes, said before anything is sent. */
  effect?: JSX.Element;
  leading?: JSX.Element;
  /** Local, unsent text only. Discarding it leaves attachments and choices alone. */
  draft?: { shown: boolean; discard: () => void; warning?: string | null; label?: string };
  /** Why nothing can be written here now. The draft and its tools stay in place. */
  off?: string;
  attachOff?: string;
  voiceOff?: string;
  /** Model, effort and Settings, only where an engine is called. */
  route?: JSX.Element;
  /** A delivery choice beside the plane, where delivery is a choice. */
  delivery?: JSX.Element;
  /** Controls before the plane, such as Cancel. */
  extra?: JSX.Element;
  /** The plane. Left out only where a confirmation outside the composer does the sending. */
  send?: { label: string; why?: string; needs?: WorkspaceCommand["type"]; go: () => void; insertAndSend?: (text: string) => void; text?: boolean;
    /** The button runs the task or planning instead of sending (Start, Stop, Resume): its icon, it works while the field is
     *  closed, and Enter never presses it. */
    run?: { icon: string; hint?: string; /** Shown as a labelled button (Resume) instead of an icon alone. */ text?: boolean } };
  /** The composer's group name, where tests and assistive technology find its action button. */
  group?: string;
  /** Enter sends, Shift+Enter breaks the line; or, on a long description, Ctrl/Cmd+Enter sends. */
  sendKey?: "enter" | "mod-enter";
  onEscape?: () => void;
  autofocus?: boolean;
  inputRef?: (el: HTMLTextAreaElement) => void;
  inputId?: string;
  /** A large paste stayed in a text-only field. */
  onTextOnlyPaste?: () => void;
  /** A materialized checkout to which the owner may explicitly save a large paste. */
  pasteTarget?: { projectId: string; checkoutId: string; taskId: string; description: string };
  /** `@` files and `/` commands or skills offered while writing; left out where this field has none. */
  suggest?: SuggestOptions;
  class?: string;
  style?: JSX.CSSProperties;
};

/** Only an existing task with its actual checkout may offer a project-file handoff. */
export function pasteTargetForTask(view: SessionModel["view"] | undefined): MessageComposerProps["pasteTarget"] {
  if (!view || !view.task.executionId || view.task.archive) return undefined;
  const checkout = view.task.checkout;
  if (checkout.kind === "worktree") return checkout.id && !checkout.unavailable
    ? { projectId: view.project.id, taskId: view.id, checkoutId: checkout.id, description: `the task worktree (${checkout.path})` } : undefined;
  return { projectId: view.project.id, taskId: view.id, checkoutId: `${view.project.id}:main`, description: `the project folder (${view.project.repository})` };
}

/**
 * Every message draft in the app: an optional effect line, then files and dictation, the writing area, one row of tools
 * (Attach, Voice, model, effort, Settings, delivery and the plane, in that order) and the bar's reason slot.
 * A control that cannot be used stays in its place with its reason, so no composer ever looks like a different one.
 */
export function MessageComposer(props: MessageComposerProps) {
  const ws = useWs();
  const off = () => props.off;
  // Only an empty, closed writing area shows the reason as its placeholder. A retained draft must remain readable.
  const fieldId = props.inputId ?? createUniqueId();
  const offId = createUniqueId();
  const answerTools = props.questionTools ? answerInputCopy(UI_LOCALE) : undefined;
  const offWithDraft = () => !!off() && props.text.length > 0;
  const said = () => off() ? (offWithDraft() ? offId : fieldId) : undefined;
  const append = (spoken: string) => props.onText(props.text.trim() ? `${props.text.trimEnd()} ${spoken}` : spoken);
  // A composer that carries a route never sends before the machine's models are known: the route would be a guess.
  const routeWhy = () => "route" in props && !ws.store.optionsKnown() ? (ws.store.machineIssue() ? ws.t("modelsUnread") : ws.t("modelsLoading")) : undefined;
  const sendWhy = () => props.send ? (props.send.run ? props.send.why : off() ?? routeWhy() ?? (props.files.blocked(props.text) ? "A large paste could not be attached. Resolve the attachment problem and retry." : undefined) ?? props.send.why) : undefined;
  const submit = () => { if (props.send && !sendWhy()) props.send.go(); };
  let field: HTMLTextAreaElement | undefined;
  // While an input method composes, the field draws its own text (with the composition's underline) over the Markdown layer.
  const [composing, setComposing] = createSignal(false);
  createTabRetention(() => composing() || props.files.busy() || props.mic.on());
  // Focus never changes the presentation: focused or not, the Markdown layer draws the text and the field only the caret and
  // selection over it, so nothing reflows when the field gains or loses focus.
  const [savingPaste, setSavingPaste] = createSignal(false);
  createTabRetention(savingPaste);
  let mounted = true;
  onCleanup(() => { mounted = false; });
  const savePaste = async () => {
    const target = props.pasteTarget, original = props.files.pendingPaste(props.text), snapshot = props.text;
    if (!target || !original || savingPaste() || !ws.store.canSavePastedProjectFile()) return;
    const shown = textareaText(original), value = textareaText(snapshot);
    if (value.indexOf(shown) !== value.lastIndexOf(shown)) { props.files.refuse("The pasted text appears more than once. Remove duplicates before saving it."); return; }
    if (original.length > 64 * 1024 * 1024) { props.files.refuse("The pasted text exceeds the 64 MiB project file limit. Save the original clipboard to a project file yourself."); return; }
    setSavingPaste(true);
    try {
      const bytes = new TextEncoder().encode(original);
      if (bytes.length > 64 * 1024 * 1024) throw new Error("The pasted text exceeds the 64 MiB project file limit. Save the original clipboard to a project file yourself.");
      const digest = [...new Uint8Array(await crypto.subtle.digest("SHA-256", bytes))].map(b => b.toString(16).padStart(2, "0")).join("");
      if (!mounted || props.text !== snapshot || JSON.stringify(props.pasteTarget) !== JSON.stringify(target)) return;
      const path = `cortex-pasted-text/${digest}.txt`;
      let writing = false;
      ws.open({ kind: "confirm", title: "Save pasted text to project?", action: "Save file", note: `Create ${path} in ${target.description} (${bytes.length.toLocaleString("en-US")} bytes). This file may appear in Git. The message will refer to it; nothing is sent yet.`, go: async () => {
        if (writing) return false;
        if (!mounted || props.text !== snapshot || JSON.stringify(props.pasteTarget) !== JSON.stringify(target)) { props.files.refuse("The draft or checkout changed. Try saving the paste again."); return false; }
        writing = true; setSavingPaste(true);
        try {
          const result = await ws.store.savePastedProjectFile(target.projectId, target.checkoutId, target.taskId, original);
          if (result.path !== path || result.sha256 !== digest || result.size !== bytes.length) throw new Error("The saved file identity did not match the paste. The draft is unchanged.");
          if (mounted && props.text === snapshot && JSON.stringify(props.pasteTarget) === JSON.stringify(target)) {
            const i = value.indexOf(shown);
            props.onText(value.slice(0, i) + `Owner-pasted text is in project file ${path} (SHA-256 ${digest}). Read it in bounded pages as needed.` + value.slice(i + shown.length));
            props.files.finishRetry(original);
          } else if (mounted) { props.files.refuse(`Saved ${path}, but the draft or checkout changed. The draft is unchanged.`); return false; }
          return true;
        } catch (e) { props.files.refuse(e instanceof Error ? e.message : "The pasted text could not be saved."); return false; }
        finally { writing = false; if (mounted) setSavingPaste(false); }
      } });
    } catch (e) { props.files.refuse(e instanceof Error ? e.message : "The pasted text could not be prepared."); }
    finally { setSavingPaste(false); }
  };
  // A very long draft is shown as plain text: painting its Markdown layer would redo the whole text on every key.
  const large = createMemo(() => props.text.length > MIRROR_MAX_CHARS);
  // A completed paste belongs to its attachment stage even if the editor moved or unmounted during upload.
  createEffect(() => {
    const pastes = props.files.pastes();
    if (!pastes.length || off()) return;
    untrack(() => {
      props.files.clearPastes();
      let value = props.text;
      for (const paste of pastes) {
        if ("name" in paste) {
          if (paste.remove) {
            value = textareaText(value);
            const shown = textareaText(paste.remove), i = value.indexOf(shown);
            if (i < 0 || i === value.lastIndexOf(shown)) {
              if (i >= 0) value = value.slice(0, i) + value.slice(i + shown.length);
              props.files.finishRetry(paste.remove);
            } else props.files.refuse("The attachment was added, but the pasted text appears more than once in the draft. Remove the intended copy manually.");
          }
          if (!value.trim()) value = textAttachmentNote(paste.name);
          continue;
        }
        const at = paste.at;
        // Put it back at the selection if nothing changed; otherwise keep both edits.
        value = at && value === at.value ? value.slice(0, at.start) + paste.text + value.slice(at.end)
          : value.trim() ? `${value}\n${paste.text}` : paste.text;
      }
      if (value !== props.text) props.onText(value);
    });
  });
  const retainPaste = (pasted: string, field: HTMLTextAreaElement) => {
    if (props.off || field.readOnly || field.disabled) return;
    props.onText(textAtSelection(field, pasted));
    props.onTextOnlyPaste?.();
  };
  const suggest = createSuggest({ options: () => off() ? undefined : props.suggest, text: () => props.text, setText: v => props.onText(v), field: () => field });
  // WebKit emits beforeinput for the generated edit as well; do not pair it a second time.
  let insertingFence = false;
  const insertFence = (complete: () => boolean) => {
    insertingFence = true;
    try {
      if (!complete()) return false;
      suggest.onCaret();
      return true;
    } finally { insertingFence = false; }
  };
  const onKey = (e: KeyboardEvent) => {
    if (e.defaultPrevented || e.isComposing || composing() || e.keyCode === 229) return;
    if (e.key === "`" && !e.ctrlKey && !e.metaKey && !e.altKey && field) {
      const complete = fenceCompletion(field);
      if (complete && insertFence(complete)) { e.preventDefault(); return; }
    }
    // Enter writes inside a fence (including after its closing marker); explicit send still works.
    if (e.key === "Enter" && !e.ctrlKey && !e.metaKey && !e.altKey && field && onFenceLine(field)) return;
    // An open list takes the keys it uses, so Enter picks an option instead of sending.
    if (suggest.key(e)) return;
    if (e.key === "Escape" && props.onEscape) { e.stopPropagation(); props.onEscape(); return; }
    if (e.key !== "Enter" || e.isComposing || !props.send || props.send.run) return;
    if ((props.sendKey ?? "enter") === "enter" ? e.shiftKey : !(e.ctrlKey || e.metaKey)) return;
    e.preventDefault();
    submit();
  };
  const insertAndSend = () => props.send?.insertAndSend && !off() ? (spoken: string) => props.send!.insertAndSend!(props.text.trim() ? `${props.text.trimEnd()} ${spoken}` : spoken) : undefined;
  const sendControl = () => <Show when={props.send}>{s =>
    <SendButton label={s().label} why={sendWhy()} needs={s().needs} onClick={submit} describedBy={s().run ? undefined : said()} icon={s().run?.icon} hint={s().run?.hint} text={s().text || s().run?.text}
      shortcut={s().run ? undefined : props.sendKey === "mod-enter" ? "Ctrl/Cmd+Enter" : "Enter"} />
  }</Show>;
  const [dragging, setDragging] = createSignal(false);
  const events = attachmentEvents(props.files, () => !off() && !props.attachOff, retainPaste);
  const dropsFiles = () => !off() && !props.attachOff && ws.can(FEATURES.attachments);
  const hasFiles = (e: DragEvent) => !!e.dataTransfer?.types.some(t => t === "Files" || t === "text/uri-list");
  return <>
    {props.status}
    <div class={`composer mc${!props.questionTools && !props.class?.includes("mc-inline") ? " mc-chat" : ""}${props.class ? ` ${props.class}` : ""}`} style={props.style} role={props.group ? "group" : undefined} aria-label={props.group} data-dragging={dragging() ? "" : undefined}
      onDragOver={e => { if (hasFiles(e) && dropsFiles()) setDragging(true); events.onDragOver(e); }}
      onDragLeave={e => { if (!(e.relatedTarget instanceof Node && e.currentTarget.contains(e.relatedTarget))) setDragging(false); }}
      onDrop={e => { setDragging(false); events.onDrop(e); }} onPaste={events.onPaste}>
    {props.leading}
    <Show when={props.effect}><div class="mc-effect">{props.effect}</div></Show>
    <Show when={props.draft?.warning}>{warning => <div class="mc-effect st-warn" role="status">{warning()}</div>}</Show>
    <AttachmentStatus a={props.files} />
    <Show when={props.files.blocked(props.text)}><div class="mc-effect st-warn" role="status">A large paste is still in the draft because it could not be attached.<Show when={!props.attachOff && ws.can(FEATURES.attachments)}> Free attachment space, then <button type="button" class="lnk" disabled={props.files.busy()} onClick={() => props.files.retryPaste(props.text)}>attach the pasted text</button>.</Show><Show when={props.pasteTarget && ws.store.canSavePastedProjectFile()} fallback={<> For text over 4 MiB, save the original clipboard to a file in the project and refer to that file in your message.</>}> Or <button type="button" class="lnk" disabled={savingPaste() || props.files.busy()} onClick={() => void savePaste()}>save the pasted text to this checkout</button>.</Show></div></Show>
    <MicBar mic={props.mic} onInsert={append} onInsertAndSend={insertAndSend()} />
    <AttachChips files={props.files.files()} onRemove={props.files.remove} open />
    <Show when={offWithDraft()}><div id={offId} class="mc-effect">{off()}</div></Show>
    {/* The field is the one source of the text; the layer under it only shows that text's Markdown (markdown-field.tsx). */}
    <div class="mc-field" data-composing={composing() ? "" : undefined} data-large={large() ? "" : undefined}>
    <MarkdownMirror text={props.text} field={() => field} slash={props.suggest ? suggest.slashKind : undefined} />
    <textarea id={fieldId} aria-label={props.label} aria-describedby={offWithDraft() ? offId : undefined} placeholder={off() ?? props.placeholder} disabled={!!off()}
      on:beforeinput={e => {
        if (insertingFence || e.defaultPrevented || !e.cancelable || e.isComposing || composing() || e.inputType !== "insertText" || e.data !== "`") return;
        const complete = fenceCompletion(e.currentTarget);
        if (!complete) return;
        e.preventDefault();
        // Soft keyboards may skip keydown. WebKit cannot start another edit within beforeinput.
        setTimeout(() => { insertFence(complete); }, 0);
      }}
      onInput={e => { props.onText(e.currentTarget.value); suggest.onInput(); }} onKeyDown={onKey}
      onKeyUp={e => { if (["ArrowLeft", "ArrowRight", "Home", "End"].includes(e.key)) suggest.onCaret(); }} onClick={() => suggest.onCaret()} onBlur={() => suggest.close()}
      onCompositionStart={() => { setComposing(true); suggest.onCompositionStart(); }} onCompositionEnd={() => { setComposing(false); suggest.onCompositionEnd(); }}
      aria-autocomplete={props.suggest ? "list" : undefined} aria-controls={suggest.activeId() ? suggest.listId : undefined} aria-activedescendant={suggest.activeId()}
      ref={el => {
        field = el;
        // Writing even the same value from the draft signal can interrupt native edit history.
        createRenderEffect(() => { const value = props.text.replace(/\r\n?/g, "\n"); if (el.value !== value) el.value = value; });
        autoGrow(el, () => props.text); props.inputRef?.(el); if (props.autofocus) queueMicrotask(() => el.focus());
      }} />
    </div>
    <SuggestList s={suggest} field={() => field} />
    <CBar>
      <Show when={props.send?.text}>{sendControl()}</Show>
      <div class="mc-tools">
        <AttachButton a={props.files} icon="clip" label={answerTools?.attach} disabled={off() ?? props.attachOff} describedBy={said()} />
        <MicButton mic={props.mic} label={answerTools?.voice} disabled={off() ?? props.voiceOff} describedBy={said()} />
      </div>
      {props.route}
      <div class="c-end">
        {props.delivery}
        {props.extra}
        <Show when={props.draft?.shown}>
          <button class="ib" type="button" aria-label={props.draft?.label ?? workspaceCopy("discardTextDraft")} data-tooltip={props.draft?.label ?? workspaceCopy("discardTextDraft")}
            onClick={() => { props.draft?.discard(); if (!off()) field?.focus(); }}><I n="trash" /></button>
        </Show>
        <Show when={!props.send?.text}>{sendControl()}</Show>
      </div>
    </CBar>
    <Show when={dragging()}><div class="mc-drop" aria-hidden="true"><I n="clip" s={14} /><span>Drop files to attach</span></div></Show>
  </div>
  </>;
}

/**
 * One unsent message: reorder, send or remove. Edit takes it out of the queue and back into the composer, to be sent again.
 * The row is one line: its text shortens, and its files stay with the message but are shown only in Edit and, once sent, in the conversation.
 */
function QueueRow(props: { message: Accessor<Message>; ids: Accessor<string[]>; mode: Accessor<ComposerMode>; onEdit: (message: Message) => void }) {
  const ws = useWs();
  const id = () => props.message().id;
  const menuId = createUniqueId();
  const menuLabel = () => `Actions for queued message ${props.ids().indexOf(id()) + 1}`;
  let trigger!: HTMLButtonElement;
  const finish = (command: Extract<WorkspaceCommand, { type: "remove_queued" | "send_queued" }>, editing?: Message) => {
    const owner = trigger.closest(".task-panel");
    const queue = trigger.closest(".queue")!;
    const buttons = [...queue.querySelectorAll<HTMLButtonElement>(".qrow-end > [aria-haspopup=menu]")];
    const index = buttons.indexOf(trigger);
    const neighbour = buttons[index + 1] ?? buttons[index - 1];
    const field = trigger.closest(".composer")?.querySelector("textarea");
    void ws.run(command).then(receipt => queueMicrotask(() => {
      if (receipt.ok && editing) { props.onEdit(editing); return; }
      const current = document.activeElement;
      if (!owner?.isConnected || owner.closest("[hidden], [data-parked]")) return;
      if (current !== document.body && current !== trigger && current !== owner.closest("main")) return;
      const next = receipt.ok ? neighbour : trigger;
      (next?.isConnected ? next : field)?.focus({ preventScroll: true });
    }));
  };
  const canSend = () => props.mode() === "stopping" ? "Available once every worker is confirmed as stopped" : undefined;
  const edit = () => finish({ type: "remove_queued", messageId: id() }, props.message());
  const move = (by: number) => {
    const ids = props.ids(), at = ids.indexOf(id()), to = at + by;
    if (to < 0 || to >= ids.length) return;
    ws.run({ type: "move_queued", messageId: id(), before: by < 0 ? ids[to] : ids[to + 1] ?? null });
    queueMicrotask(() => onScreen().querySelector<HTMLElement>(`[data-q="${id()}"] .grip`)?.focus());
  };
  return <div class="qrow" data-q={id()} draggable={props.ids().length > 1}
    onDragStart={e => { e.dataTransfer?.setData("text/plain", id()); setDragPreview(e); }} onDragOver={e => e.preventDefault()}
    onDrop={e => {
      const from = e.dataTransfer?.getData?.("text/plain");
      if (!from || !props.ids().includes(from)) return;
      e.preventDefault();
      e.stopPropagation();
      if (from !== id()) ws.run({ type: "move_queued", messageId: from, before: id() });
    }}>
    <Show when={props.ids().length > 1} fallback={<span class="qrow-label">Queued</span>}><button data-tooltip="Drag to reorder" type="button" class="ib grip" aria-label={`Reorder: ${props.message().text}`}
      onKeyDown={e => { const by = e.key === "ArrowUp" ? -1 : e.key === "ArrowDown" ? 1 : 0; if (by) { e.preventDefault(); move(by); } }}><I n="grip" /></button></Show>
    <Whole class="qrow-t" text={props.message().text} />
    <Show when={!ws.gate("remove_queued") || (!ws.gate("send_queued") && !canSend())}><span class="qrow-end">
      <button ref={trigger} class="ib" type="button" aria-label={menuLabel()} aria-haspopup="menu" popovertarget={menuId} data-tooltip="Message actions"><I n="more" /></button>
    </span>
    <Pop id={menuId} class="pop" align="right" role="menu" label={menuLabel()} onKeyDown={navigateMenu}>
      <MenuItem autofocus label="Edit" needs="remove_queued" onSelect={edit} />
      <MenuItem label="Send now" needs="send_queued" disabled={canSend()} onSelect={() => finish({ type: "send_queued", messageId: id(), resume: true, now: ws.store.clock() })} />
      <MenuItem label="Remove" needs="remove_queued" onSelect={() => finish({ type: "remove_queued", messageId: id() })} />
    </Pop></Show>
  </div>;
}

const CLOSED_TEXT: Partial<Record<ComposerMode, string>> = {
  draft: "Start the task to send a message.",
  closed: "This task is closed. Nothing more can be sent to it.", ended: "This run has ended and cannot be resumed. Nothing more can be sent to it; Close task moves it to Done.", archived: "This task is archived. Restore the task first.",
  offline: "Sending is off because the machine is disconnected. Use Re-check state above to reconnect.",
  unconfirmed: "Sending is off because this task's state is not confirmed. Use Re-check state above.",
};

const STOPPING = "Available once every worker is confirmed as stopped";
/** The composer's action button with an empty field: a run control instead of sending, or null. */
type RunControl = { label: string; icon: string; needs?: WorkspaceCommand["type"]; why?: string; go: () => void; effect: string } | null;

/**
 * Queue, beside the plane: off, a message is sent now; on, it waits in the queue. This one visible control, and no hidden key,
 * changes how a message is delivered. Its name is always Queue; a pointer resting on it reads what it does.
 */
function Delivery(props: { value: "send_now" | "queue"; onChange: (value: "send_now" | "queue") => void; off?: string }) {
  const queued = () => props.value === "queue";
  return <div class="mc-delivery" role="group" aria-label="Delivery">
    <button type="button" class="ib" aria-label="Queue" data-tooltip={queued() ? "Queue is on: messages wait until the coordinator is free" : "Queue messages instead of sending them now"} aria-pressed={queued() ? "true" : "false"} aria-disabled={props.off ? "true" : undefined} data-why={props.off}
      onClick={() => { if (!props.off) props.onChange(queued() ? "send_now" : "queue"); }}><I n="queue" /></button>
  </div>;
}

/**
 * The task's message composer, the one place that controls the run. Its action button follows the task and the field: a
 * draft has Start; a running task with an empty field has Stop and a paused one Resume; as soon as the field holds text or
 * files it is the paper plane (Send now or Queue, or Send and resume). It sends, queues or, on a result, requests changes;
 * Stop, Resume and Start stay in the task's "…" menu too. While a question waits, it folds to one line so a general message is
 * never mistaken for an answer. The dock stands below the conversation in the panel's column, never over it.
 */
export function Composer(props: { status?: JSX.Element; registerChanges?: (action?: (suggestion?: string) => boolean) => void; model: Accessor<SessionModel | null>; team?: JSX.Element; folded?: boolean; onUnsent?: (unsent: boolean) => void }) {
  const ws = useWs();
  const planning = usePlanningSprint();
  // A sprint owns one draft and editor even before its planner exists or after it is replaced.
  const m = () => props.model()!;
  const id = () => m().view.id;
  const mode = () => props.model()?.mode;
  const externalStopping = () => {
    const task = props.model()?.view.task;
    return !!task && stoppingForExternalClose(task);
  };
  const [rework, setRework] = createSignal(false);
  const [change, setChange] = createSignal<{ taskId: string; version: number; sourceVersion?: string; digest: string; scope: readonly (string | null)[] }>();
  const changeDraft = () => change()?.taskId === props.model()?.view.id ? change() : undefined;
  // A route chosen while the task works applies from its next turn: said quietly beside the choice, never waited for.
  const [nextTurn, setNextTurn] = createSignal(false);
  createEffect(on(() => props.model()?.view.id, () => setNextTurn(false), { defer: true }));
  const draftKey = () => { const s = planning(); return s ? `sprint:${s.id}` : id(); };
  // Before the first planner is linked the sprint itself owns the input. Bind that
  // one staged edit when the matching planner row arrives, in either read order.
  let waiting: { source: string; planner?: string } | undefined;
  const scope = createMemo(() => {
    const s = planning(), v = props.model()?.view;
    if (!s) {
      if (!v) return undefined;
      return [...taskDraftScope(v.task, v.machine.id), "coordinator"];
    }
    const provisional = [ws.machine().id, s.projectId, null, null, null, null, null, "planner", s.id];
    const source = JSON.stringify(provisional);
    if (!s.planningTaskId) {
      waiting = { source };
      return provisional;
    }
    if (waiting?.source === source) {
      waiting.planner ??= s.planningTaskId;
      if (waiting.planner !== s.planningTaskId) waiting = undefined;
    }
    if (!v || v.id !== s.planningTaskId) return waiting?.source === source ? provisional : undefined;
    const bound = [...taskDraftScope(v.task, v.machine.id), "planner", s.id];
    if (waiting?.source === source) {
      waiting = undefined;
      untrack(() => {
        const store = ws.localDrafts;
        if (store) {
          const from = store.key(provisional), to = store.key(bound), draft = store.read(from);
          if (draft && !store.read(to)) {
            store.set(to, draft.text);
            store.confirmed(from, draft.version);
          }
        }
        const stages = staged.get(ws), files = stages?.get(source), target = JSON.stringify(bound);
        if (stages && files && !stages.has(target)) {
          stages.set(target, files);
          stages.delete(source);
        }
      });
    }
    return bound;
  });
  const local = createLocalInput(ws.localDrafts, scope);
  const [ephemeral, setText] = createSignal(ws.localDrafts ? "" : ws.drafts.get(draftKey()) ?? "");
  createEffect(on(draftKey, key => { if (!ws.localDrafts) setText(ws.drafts.get(key) ?? ""); }));
  const text = () => local.enabled() ? local.text() : ephemeral();
  const write = (value: string) => {
    if (local.enabled()) local.set(value);
    else { setText(value); if (!ws.localDrafts) ws.drafts.set(draftKey(), value); }
  };
  const mic = createDictation();
  const files = createAttachments(scope);
  const unsent = () => !!text().trim() || files.files().length > 0;
  createUnsent(unsent);
  createEffect(() => props.onUnsent?.(unsent()));
  const now = () => ws.store.clock();
  const [delivery, setDelivery] = createSignal<"send_now" | "queue">("send_now");
  const [sending, setSending] = createSignal(false);
  const [opened, setOpened] = createSignal(false);
  // The task planning a sprint is written to through its sprint's planning: a message asks for changes to the plan and
  // continues the same task, Stop pauses planning and Resume continues it. Sending stays open while the plan waits for
  // approval, and closes once its tasks are created.
  const changingRequest = useContext(PlanningPlace)?.changingRequest ?? (() => false);
  const binding = () => planning() ? null : reworkBinding(m().view);
  const [reworkPending, setReworkPending] = createSignal(false);
  const [reworkError, setReworkError] = createSignal("");
  const reworking = () => !!binding();
  const routes = useTaskRoutes(() => ({ machine: m().view.machine.id, id: id() }));
  const planningOff = () => {
    const s = planning();
    if (!s) return undefined;
    if (s.planning === "created") return "Tasks are created. Edit them on the Board.";
    const currentMode = mode();
    if (currentMode === "offline" || currentMode === "unconfirmed") return CLOSED_TEXT[currentMode];
    if (s.planning === "cancelled") return changingRequest() ? undefined : stoppedPlanningComposerText(s);
    return undefined;
  };
  const queueIds = createMemo(() => props.model()?.queue.map(q => q.id) ?? []);
  const showQueue = () => !planning() && ["live", "paused", "stopping"].some(state => state === mode()) && queueIds().length + queueSending().length > 0;
  // The message leaves the field as it is sent and reads at once where it went; a send that does not arrive keeps it there,
  // with Retry and Edit, so its text and files are never lost.
  const done = () => { write(""); files.clear(); };
  // A draft's text is guidance for the first run. Start first, then persist the
  // guidance through the ordinary queue so a slow start cannot lose the draft.
  const startWithGuidance = async () => {
    if (sending() || files.busy()) return;
    const value = text(), taskId = id(), draft = local.snapshot(), clearFiles = files.clearSubmitted();
    const prepared = files.prepare(value);
    if (!prepared) return;
    setSending(true);
    try {
      const started = await ws.run({ type: "start_task", taskId, now: now() });
      if (!started.ok) return;
      if (value.trim() || prepared.attachments.length) {
        const queued = await ws.run({ type: "send_message", taskId, ...prepared, mode: "queue", resume: false, now: now() });
        if (!queued.ok) return;
      }
      if (draft) draft.confirm();
      else if (id() === taskId && text() === value) write("");
      clearFiles();
    } finally { setSending(false); }
  };
  const send = (value: string) => {
    if (externalStopping() || sending() || !value.trim() || files.busy() || planning() && (planningOff() || planningPending() || mode() === "stopping")) return;
    const originalFiles = files.files();
    const prepared = files.prepare(value);
    if (!prepared) return;
    haptic("send");
    const request = changeDraft();
    if (request) {
      if (changeBlocked()) return;
      const draft = local.snapshot(), clearFiles = files.clearSubmitted();
      setSending(true);
      const command: WorkspaceCommand = { type: "request_changes", taskId: request.taskId, ...prepared, now: now() };
      if (draft) ws.store.sends.trackDraft(command, draft);
      void ws.run(command).then(receipt => {
        if (!receipt.ok && receipt.outcome !== "unknown_outcome" && receipt.outcome !== "unknown") return;
        clearFiles();
        if (changeDraft() === request) {
          if (!draft && text() === value && JSON.stringify(scope()) === JSON.stringify(request.scope)) write("");
          setChange(undefined);
        }
      }).finally(() => setSending(false));
      return;
    }
    const target = binding();
    if (target) {
      if (!reworking() || reworkPending() || ws.gate("rework_task")) return;
      const taskId = id();
      const submit = () => {
        const current = binding();
        if (reworkPending()) return false;
        if (!current || current.expectedVersion !== target.expectedVersion || current.executionId !== target.executionId || current.ownerEpoch !== target.ownerEpoch || ws.gate("rework_task")) {
          setReworkError("The task changed. Recheck it before sending.");
          return true;
        }
        setReworkError("");
        setReworkPending(true);
        if (local.enabled() && value !== text()) local.set(value);
        const draft = local.snapshot(), clearSubmitted = files.clearSubmitted();
        void ws.run({ type: "rework_task", taskId, ...target, ...prepared }).then(receipt => {
          if (receipt.ok) {
            if (draft) { draft.confirm(); clearSubmitted(); }
            else if (text() === value && files.files() === originalFiles) done();
            setRework(false);
          }
          else setReworkError(receipt.message);
        }).finally(() => {
          setReworkPending(false);
          queueMicrotask(() => { if (shown() && document.activeElement === document.body) input?.focus(); });
        });
        return true;
      };
      if (m().view.task.reworkWarnings?.includes("dependents_started")) ws.open({ kind: "confirm", title: "Return this task for rework?",
        note: "Dependent sprint tasks already started using the old result. Sending reopens this task but does not stop or change those tasks.",
        action: "Send and reopen", go: submit });
      else submit();
      return;
    }
    if (reworkPending() || (rework() && mode() !== "live")) return;
    const sprint = planning();
    // A finished result has nobody to steer: a message sends it back and reopens the task.
    const command: WorkspaceCommand = sprint ? { type: "plan_message", sprintId: sprint.id, ...prepared, now: now() }
      : mode() === "review" ? { type: "request_changes", taskId: id(), ...prepared, now: now() }
      : { type: "send_message", taskId: id(), ...prepared, mode: mode() === "live" ? delivery() : "send_now", resume: mode() === "paused" || mode() === "stopping", now: now() };
    const draft = local.snapshot();
    if (draft) ws.store.sends.trackDraft(command, draft);
    const clearSubmitted = files.clearSubmitted();
    void ws.run(command).then(receipt => {
      if (receipt.ok || receipt.outcome === "unknown_outcome" || receipt.outcome === "unknown") clearSubmitted();
    });
    // The optimistic sending row is now the owner's copy while the command is
    // in flight. A composer without persistent drafts must become free at
    // once; refusal/failure remains recoverable from that row.
    if (!draft) done();
  };
  const changesAvailable = () => {
    const task = props.model()?.view.task;
    return !planning() && !!task?.result && changesOffered(task) && !stale(task) && task.reviewActions?.pending !== true;
  };
  const changeBlocked = () => {
    const target = changeDraft(), view = m().view, result = view.task.result;
    if (!target) return;
    if (!changesAvailable() || !result || result.digest !== target.digest || result.sourceVersion !== target.sourceVersion || result.version !== target.version ||
      !taskDraftScope(view.task, view.machine.id).every((part, index) => part === target.scope[index]))
      return "The result changed. Select Request changes again for the current version.";
    if (sending()) return "Sending…";
    return ws.gate("request_changes");
  };
  const changeRequest = (suggestion?: string) => {
    const result = m().view.task.result, source = scope();
    if (!result || !source || !changesAvailable() || sending() || files.busy() || ws.gate("request_changes")) return false;
    if (suggestion && suggestion !== text()) write(text() ? text() + "\n" + suggestion : suggestion);
    setChange({ taskId: id(), version: result.version, sourceVersion: result.sourceVersion, digest: result.digest, scope: source });
    setOpened(true);
    queueMicrotask(() => { if (shown()) input?.focus(); });
    return true;
  };
  createEffect(() => {
    props.registerChanges?.(changesAvailable() ? changeRequest : undefined);
    onCleanup(() => props.registerChanges?.(undefined));
  });
  const queuePlace = () => ({ kind: "queue" as const, taskId: id() });
  const queueSending = () => ws.store.sends.shown(queuePlace());
  // A message taken back from a send that did not arrive returns to this field, beside whatever is written there now.
  createEffect(() => {
    const s = planning();
    const back = (s ? ws.store.sends.returned({ kind: "sprint", sprintId: s.id }) : null)
      ?? (props.model() ? ws.store.sends.returned({ kind: "task", taskId: id() }) ?? ws.store.sends.returned(queuePlace()) : null);
    if (!back) return;
    ws.store.sends.take();
    write(text().trim() && text() !== back.text ? `${text().trimEnd()}\n${back.text}` : back.text); files.add(back.attachments ?? []);
    queueMicrotask(() => input?.focus());
  });
  const readOnly = () => externalStopping() ? EXTERNAL_STOP_LABEL : planning() ? planningOff()
    : changeDraft() ? (sending() ? "Sending…" : undefined)
    : reworkPending() ? "Sending and reopening…"
    : mode() === "archived" ? CLOSED_TEXT.archived
    : binding() ? undefined
    : rework() && mode() !== "live" ? "Rework is no longer available. Recheck the task before sending."
    : mode() === "offline" || mode() === "unconfirmed" ? CLOSED_TEXT[m().mode] : undefined;
  const empty = () => !text().trim() && files.files().length === 0;
  // Something of this task runs now: its coordinator works or a worker does. A task waiting for the owner, or held after an
  // interruption, runs nothing, so it has no Stop here.
  const running = () => mode() === "live" && !props.folded && workingNow(m()) && m().view.task.status !== "needs_you" && m().view.task.observedPhase !== "recovery";
  const resumable = () => ws.can(capabilityOf("continue_task"));
  // A task the owner paused in an Automatic sprint is paused like any other: Resume is offered here too. A runtime hold (a recorded
  // automatic pause) is not: the service refuses Resume there, so the composer sends a message instead.
  const automaticPause = () => mode() === "automatic" && m().view.task.status === "paused" && !m().view.task.automaticContinuation?.pause;
  const stopPlanning = () => { const s = planning(); if (s) void ws.run({ type: "cancel_planning", sprintId: s.id }); };
  const resumePlanning = () => { const s = planning(); if (s) void ws.run({ type: "resume_planning", sprintId: s.id }); };
  /** The planning task's run control: Stop while it works, Resume once stopped, nothing once its tasks are created. */
  const planningControl = (): RunControl => {
    const s = planning()!;
    if (s.planning === "created" || changingRequest() || (s.planning === "cancelled" && s.planningFailure)) return null;
    if (mode() === "stopping" && empty()) return { label: "Stopping", icon: "loader", why: STOPPING, go: () => undefined, effect: "Stopping planning. Messages can be sent once the stop is confirmed." };
    if (s.planning === "cancelled" || (mode() === "paused" && empty())) return { label: "Resume", icon: "play", needs: "resume_planning", go: resumePlanning, effect: "Resume continues planning." };
    if ((running() || (!props.model() && s.planning === "planning")) && empty()) return { label: "Stop", icon: "stop", needs: "cancel_planning", go: stopPlanning, effect: "Stop pauses planning and keeps the conversation; Resume continues it. Write a message to send it instead." };
    return null;
  };
  /** The run control the action button is with an empty field, or none: then it sends. */
  const control = (): RunControl =>
    planning() ? planningControl()
    : externalStopping() ? { label: EXTERNAL_STOP_LABEL, icon: "loader", why: EXTERNAL_STOP_LABEL, go: () => undefined, effect: EXTERNAL_STOP_LABEL }
    : changeDraft() || reworkPending() || reworking() ? null
    : mode() === "draft" ? { label: "Start", icon: "play", needs: "start_task", go: () => void startWithGuidance(), effect: text().trim() || files.files().length ? "Start runs this task, then sends your guidance." : "Start runs this task." }
    : mode() === "stopping" && empty() ? { label: "Stopping", icon: "loader", why: STOPPING, go: () => undefined, effect: "Stopping the task. Send a follow-up to continue after the stop." }
    : !props.folded && empty() && !stopTaskBlocked(m().view) ? { label: stopLabel(resumable()), icon: "stop", needs: "stop_task", go: () => ws.stopTask(id()),
      effect: resumable() ? "Stop pauses the task and keeps everything; Resume continues it. Write a message to send it instead." : "End run stops this task. Write a message to send it instead." }
    : (mode() === "paused" || automaticPause()) && empty() ? resumeState(m().view)?.action === "continue_task"
      ? { label: "Resume", icon: "play", needs: "continue_task", go: () => void ws.run({ type: "continue_task", taskId: id(), now: now() }), effect: "Resume continues the task. Write a message to send it and resume." }
      // A pause whose stop or process exit is not confirmed cannot be resumed yet: Resume stays off and says why.
      : { label: "Resume", icon: "play", why: resumeState(m().view)?.why || "This task cannot be resumed now", go: () => undefined, effect: resumeState(m().view)?.why || "This task cannot be resumed now" }
    : null;
  const plane = (): { label: string; needs?: WorkspaceCommand["type"] } => planning() ? { label: changingRequest() ? (classifiedPlanningFailure(planning()!) ? "Send amendment and retry" : "Send and resume planning") : props.model() ? "Send message now" : "Send to the planner", needs: "plan_message" }
    : changeDraft() ? { label: "Send and reopen", needs: "request_changes" }
    : reworking() ? { label: "Send and reopen", needs: "rework_task" }
    : mode() === "review" ? { label: "Send and reopen", needs: "request_changes" }
    : mode() === "paused" ? { label: "Send and resume", needs: "send_message" }
    : delivery() === "queue" && mode() === "live" ? { label: "Queue message", needs: "send_message" }
    : mode() === "stopping" ? { label: "Send after stop", needs: "send_message" }
    : { label: "Send message now", needs: "send_message" };
  const planningPending = () => {
    const s = planning();
    return s && !changingRequest() && (mode() === "draft" || (s.planning === "planning" && s.planningTaskId && !props.model()))
      ? mode() === "draft" ? "Planning is starting." : "Loading the planning conversation…" : undefined;
  };
  const sendWhy = () => changeDraft() ? changeBlocked() ?? (files.busy() ? "Attachments are still loading" : text().trim() ? undefined : "Say what should change")
    : mode() === "stopping" ? (text().trim() ? undefined : "Write a message first") : planningPending() ?? (files.busy() ? "Attachments are still loading" : text().trim() ? undefined : "Write a message first");
  const planningEffect = () => (changingRequest() ? (classifiedPlanningFailure(planning()!) ? "Sending your amendment starts planning again." : "Sending your changes resumes planning.") : props.folded ? "To the planner, not an answer to the question."
    : planning()!.planning === "ready" ? "Sending asks for changes to the plan. Create tasks waits for the revised plan." : undefined);
  const effect = () => changeDraft() ? `Sending requests changes to v${changeDraft()!.version} and reopens this task. Acceptance of this result is cleared.` : planning() ? planningEffect() : reworking() ? "Sending reopens this task for rework" : (mode() === "review" && !(props.model() && finishHandoff(m().view.task)) ? "Sending requests changes and reopens this task. Acceptance of this result is cleared."
    : props.folded ? "To the coordinator, not an answer to the question." : undefined);
  const placeholder = () => externalStopping() ? EXTERNAL_STOP_LABEL : changeDraft() ? "Say what should change. Tag @files or use /skills." : mode() === "paused" && !planning() ? "Write what changed — the task continues" : mode() === "stopping" ? "Send instructions to continue after the stop" : planning() ? "Message the planner, tag @files, or use /commands and /skills" : delivery() === "queue" && mode() === "live" ? "Message the coordinator — it will be queued" : SUGGEST_HINT;
  // `/` runs what this screen already offers: the title band's Stop or Resume, the delivery choice, the task's areas and New task.
  const commands = (): SlashCommand[] => {
    if (!props.model()) return [];
    const v = m().view, at = (tab: "workers" | "changes" | "code") => () => ws.go({ name: "task", machine: v.machine.id, task: id(), tab });
    const demo = ws.store.mode === "demo";
    const s = planning();
    // The planning task reads only on its sprint: its Work details are the sprint's Workers tab, and it has no Changes or Code.
    if (s) return [
      ...(s.planning !== "created" && s.planning !== "cancelled" && mode() === "live" ? [{ name: "stop", label: "Stop planning", why: ws.gate("cancel_planning"), run: stopPlanning }] : []),
      ...(s.planning === "cancelled" && !s.planningFailure ? [{ name: "resume", label: "Resume planning", why: ws.gate("resume_planning"), run: resumePlanning }] : []),
      { name: "details", label: "Open Workers", run: () => ws.go(routes.workers()) },
      { name: "new", label: "New task in this project", run: () => ws.go({ name: "new", machine: v.machine.id, kind: "task", project: v.project.id }) },
    ];
    return [
      ...(mode() === "live" ? [{ name: "stop", label: `${stopLabel(ws.can(capabilityOf("continue_task")))} this task`, why: ws.gate("stop_task"), run: () => ws.stopTask(id()) },
        { name: "queue", label: "Queue messages until the coordinator is free", why: ws.gate("send_message"), run: () => setDelivery("queue") },
        { name: "now", label: "Send messages now", why: ws.gate("send_message"), run: () => setDelivery("send_now") }] : []),
      ...(mode() === "paused" || automaticPause() ? [{ name: "resume", label: "Resume this task", why: ws.gate("continue_task"), run: () => void ws.run({ type: "continue_task", taskId: id(), now: now() }) }] : []),
      { name: "details", label: "Open Work details", run: at("workers") },
      ...(demo || ws.can(capabilityOf("accept_result")) || ws.can(capabilityOf("request_changes")) ? [{ name: "changes", label: "Open Changes", run: at("changes") }] : []),
      ...(demo || ws.can(capabilityOf("git_fetch")) || ws.can(FEATURES.editFiles) ? [{ name: "code", label: "Open Code", run: at("code") }] : []),
      { name: "new", label: "New task in this project", run: () => ws.go({ name: "new", machine: v.machine.id, kind: "task", project: v.project.id }) },
    ];
  };
  // A draft in progress is never folded away.
  const folded = () => props.folded && !changeDraft() && !reworking() && !changingRequest() && !opened() && !text().trim() && files.files().length === 0;
  createEffect(() => { if (!props.folded) setOpened(false); });
  let input: HTMLTextAreaElement | undefined;
  const shown = useContext(ScreenActive);
  createEffect(() => {
    if (!shown() || !props.model() || ws.reworkIntent?.()?.taskId !== id() || !binding()) return;
    setRework(true);
    setReworkError("");
    ws.dismissRework();
    queueMicrotask(() => { if (shown()) input?.focus(); });
  });
  const planningSettings = (sprint: Sprint): TaskSettings => {
    const base = props.model() ? taskSettings(m()) : machineDefaults(ws.machine()).settings;
    return sprint.settings ? { ...base, ...sprint.settings, coordinator: sprint.settings.coordinator } : base;
  };
  const autoResolved = (shownSettings?: TaskSettings) => {
    const view = props.model()?.view, r = view?.task.coordinatorResolution;
    const settings = view && autoOf(shownSettings ?? taskSettings(m()));
    if (!view || !r || !settings || r.mode !== "auto" || r.strategy !== settings.strategy || r.adaptiveEscalation !== settings.adaptiveEscalation) return [];
    const s = r.resolution?.selection;
    const catalogue = view.machine.config.catalogue as Record<string, { models: { id: string; label: string }[] } | undefined>;
    const model = s?.engine && s.model ? catalogue[s.engine]?.models.find(x => x.id === s.model)?.label : undefined;
    return [model, s?.effort ? effortLabel(s.effort) : undefined].filter((value): value is string => !!value);
  };
  const [stagedText, setStagedText] = taskTextStage(ws);
  createEffect(() => {
    if (!shown() || !props.model() || readOnly() || mode() === "stopping" || !ws.can(FEATURES.attachments)) return;
    const taskId = id(), moved = stagedText().get(taskId);
    if (moved === undefined) return;
    untrack(() => {
      const remaining = new Map(stagedText());
      remaining.delete(taskId);
      setStagedText(remaining);
      files.ingestText(moved);
      setOpened(true);
      queueMicrotask(() => { if (shown()) input?.focus(); });
    });
  });
  createEffect(() => { if (planning() ? readOnly() : mode() !== "live" && mode() !== "paused") mic.stop(); });
  const queue = () => <Show when={showQueue()}>
      <div class="queue" role="group" aria-label="Queued messages, not sent">
        <Show when={queueSending().length || queueIds().length > 1}><div class="queue-h"><I n="queue" s={14} class="faint" />Queued {queueIds().length + queueSending().length}</div></Show>
        <For each={queueIds()}>{qid => <QueueRow message={() => m().queue.find(q => q.id === qid)!} ids={queueIds} mode={() => m().mode} onEdit={message => { write(text().trim() ? `${text().trimEnd()}\n${message.text}` : message.text); files.add(message.attachments ?? []); queueMicrotask(() => input?.focus()); }} />}</For>
        {/* A message being queued stands at the end of the queue from the press until the machine's row takes its place. */}
        <For each={queueSending().map(e => e.key)}>{key => <Show when={queueSending().find(e => e.key === key)}>{e => <div class="qrow" data-sent={e().state}>
          <I n={e().state === "sending" ? "loader" : e().state === "sent" ? "check" : "alert"} s={14}
            class={e().state === "sending" ? "spin ws-wait" : e().state === "failed" ? "st-bad" : undefined} />
          <Whole class="qrow-t" text={e().text} />
          <span class="qrow-end">
            <Show when={e().state === "unconfirmed"} fallback={
              <Show when={e().state === "failed"} fallback={<span class="cap faint" aria-live="polite">{e().state === "sent" ? "Queued" : "Queuing…"}</span>}>
                <span class="cap st-bad" role="alert">Not queued: {e().reason}</span>
                <Action kind="line" onClick={() => void ws.store.sends.retry(e().key)}>Retry</Action>
                <Action kind="line" onClick={() => ws.store.sends.edit(e().key)}>Edit</Action>
              </Show>
            }>
              <span class="cap" role="alert">Queue status unconfirmed.</span>
            </Show>
          </span>
        </div>}</Show>}</For>
      </div>
    </Show>;
  // One pinned surface: the queue on top (it grows upward, within its own bounded scroll), then the one-line worker status
  // with Plan and the team, then the field and its bar. Nothing that changes on its own sits below a control, so new queue
  // rows, longer summaries or larger counts never move the field, its bar or the team actions.
  const head = () => <>{queue()}{props.team}</>;
  return <>
    <Show when={!folded()} fallback={<div class="dock-surface mc-fold-surface" role="group" aria-label="Task composer">{props.status}{head()}<div class="mc-fold"><button type="button" class="btn btn-line" onClick={() => { setOpened(true); queueMicrotask(() => input?.focus()); }}>Send a separate message to the {planning() ? "planner" : "coordinator"}</button></div></div>}>
      <Show when={!planning() && mode() === "draft"}><RequestStatus text={ws.store.pendingTask("start_task", id()) ? REQUESTING.start_task : undefined} /></Show>
      <Show when={reworkError()}><div class="mc-effect st-bad" role="alert">{reworkError()}</div></Show>
      <MessageComposer group="Task composer" class="dock-surface" status={props.status} leading={head()} label={changeDraft() ? "What should change" : planning() ? "Message the planner" : "Message"}
        pasteTarget={planning() ? undefined : pasteTargetForTask(props.model()?.view)}
        extra={<Show when={changeDraft()}><button type="button" class="btn btn-line btn-sm" disabled={sending()} onClick={() => { setChange(undefined); input?.focus(); }}>Cancel</button></Show>} inputId={planning() ? "ws-plan-input" : undefined} placeholder={placeholder()} text={text()} onText={write} files={files} mic={mic}
        suggest={{ projectId: planning()?.projectId ?? m().view.project.id, taskId: props.model()?.view.id, commands: props.model() ? commands : undefined, skills: true }}
        effect={control()?.icon === "stop" ? undefined : effect()} off={readOnly()} attachOff={mode() === "stopping" ? STOPPING : undefined} voiceOff={mode() === "stopping" ? STOPPING : undefined}
        draft={{ shown: local.hasDraft(), warning: local.warning() ? ws.t("textDraftStorageUnavailable") : undefined, discard: () => local.set("") }}
        inputRef={el => { input = el; }}
        route={<Show when={planning()} fallback={<RouteBar id="task" up combined auto resolved={autoResolved()} needs="set_task_settings" settings={taskSettings(m())} hint={nextTurn() && mode() === "live" ? "Applies from the next turn" : undefined} disabled={readOnly() || mode() === "stopping" ? "Unavailable for this task now" : undefined}
          onChange={settings => { setNextTurn(true); void ws.run({ type: "set_task_settings", taskId: id(), settings: { ...taskSettings(m()), ...settings } }); }} />}>{s =>
          // The planner's model is the sprint's, changed for the planning task and every later planning pass at once.
          <RouteBar id="task" up combined auto sprint resolved={autoResolved(planningSettings(s()))} needs="set_sprint_settings" settings={planningSettings(s())} disabled={(props.model() && readOnly()) || mode() === "stopping" ? "Unavailable for planning now" : undefined}
            onChange={settings => ws.run({ type: "set_sprint_settings", sprintId: s().id, settings })} />}</Show>}
        delivery={<Show when={mode() === "live" && !planning() && !changeDraft()}><Delivery value={delivery()} onChange={setDelivery} off={ws.gate("send_message")} /></Show>}
        send={control() ? { label: control()!.label, needs: control()!.needs, why: control()!.why, go: control()!.go, run: { icon: control()!.icon, hint: control()!.effect, text: control()!.label === "Resume" } }
          : { label: plane().label, needs: plane().needs, why: sendWhy(), go: () => send(text()), insertAndSend: planning() || mode() === "live" || mode() === "review" || mode() === "paused" ? send : undefined }} />
    </Show>
  </>;
}
