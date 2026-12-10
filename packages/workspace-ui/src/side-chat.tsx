import { bindSheetGesture } from "./sheet-gesture";
import { createEffect, createMemo, createSignal, For, on, onCleanup, Show, useContext, type Accessor, type JSX } from "solid-js";
import { machineDefaults, orderedEfforts, type SessionOptions, type SideChatEntry, type SideChatPort, type TaskSettings } from "@cortex/workspace-domain";
import { autoGrow } from "./autogrow";
import { exceedsTextLimit, PASTE_ATTACH_CHARS, textAtSelection } from "./attachments";
import { ComposerStatus } from "./composer-status";
import { createAttachments, createDictation, MessageComposer, moveSideChatText, RouteBar } from "./composer";
import { useWs, WsContext } from "./ctx";
import { createFollow } from "./follow";
import { Pill } from "./worker";
import { ScreenActive } from "./freshness";
import { I, Pop, closePop } from "./kit";
import { ResultText } from "./result-text";
import { clock } from "./selectors";
import type { SideChatPlace } from "./prefs";
import "./side-chat.css";

export type Rect = { x: number; y: number; w: number; h: number };
export type Viewport = { w: number; h: number };
/** The smallest panel that still holds a question and an answer, and the gap kept from the window's edges. */
export const SIDE_MIN = { w: 280, h: 220 }, SIDE_MARGIN = 12;
/** How often a running answer is read again, and for how long at most. */
export const SIDE_POLL_MS = 1200, SIDE_POLL_FOR_MS = 6 * 60_000;
/** Ctrl+Shift+J opens the side chat, or collapses and expands it. */
export const SIDE_CHAT_KEYS = "Ctrl+Shift+J";

/**
 * The panel's rectangle inside the window: never smaller than its minimum, never larger than the window less its margins,
 * and always wholly on screen. A place below 0 is the default corner (bottom right).
 */
export function clampPlace(r: Rect, view: Viewport): Rect {
  const maxW = Math.max(SIDE_MIN.w, view.w - 2 * SIDE_MARGIN), maxH = Math.max(SIDE_MIN.h, view.h - 2 * SIDE_MARGIN);
  const w = Math.round(Math.min(Math.max(r.w, SIDE_MIN.w), maxW)), h = Math.round(Math.min(Math.max(r.h, SIDE_MIN.h), maxH));
  const fit = (v: number, size: number, room: number) => Math.round(Math.min(Math.max(v, SIDE_MARGIN), Math.max(SIDE_MARGIN, room - size - SIDE_MARGIN)));
  return { w, h, x: r.x < 0 ? Math.max(SIDE_MARGIN, view.w - w - SIDE_MARGIN) : fit(r.x, w, view.w), y: r.y < 0 ? Math.max(SIDE_MARGIN, view.h - h - SIDE_MARGIN) : fit(r.y, h, view.h) };
}
/** The collapsed chat's label: its name, and how many exchanges it holds once it holds any. */
export const pillLabel = (name: string, count: number) => count > 0 ? `${name} (${count})` : name;
/** Why there is no answer, in words. */
export function sideChatReason(entry: SideChatEntry): string {
  if (entry.state === "interrupted") return "Interrupted: the machine stopped before the answer was written. Ask again.";
  const words: Record<string, string> = {
    timeout: "No answer in time. Ask again, or pick a faster model.",
    tool_call: "The answer was dropped: the model tried a tool that is not read-only.",
    no_read_only_mode: "This engine offers no read-only mode, so it cannot answer here.",
    codex_hardening_unavailable: "This Codex connection cannot be checked as hardened, so it cannot answer here.",
    engine_unavailable: "The engine could not be started.",
    engine_failed: "The engine stopped before answering.",
    model_refused: "The model did not answer.",
    no_answer: "The model gave no answer.",
    context_unavailable: "The task could not be read for this answer.",
    no_checkout: "The task's folder is unavailable.",
  };
  return words[entry.reason ?? ""] ?? "No answer could be written. Ask again.";
}

/** The side chat's own model and effort lists: the task's coordinator choices, unavailable ones left out. */
function choices(options: SessionOptions, model: string) {
  const models = options.models.filter(m => !m.unavailable);
  const offered = options.models.find(m => m.id === model)?.efforts;
  const efforts = options.efforts.filter(e => !e.unavailable && (!offered || offered.includes(e.id)));
  return { models, efforts: orderedEfforts(efforts.map(e => e.id)).map(id => efforts.find(e => e.id === id)!) };
}

/** Each mounted task or result history owns its reading position and follows new answers. */
export function SideChatFeed(props: { count: number; sent: number; children: JSX.Element; result?: boolean }) {
  let log: HTMLDivElement | undefined;
  const feed = createFollow(() => log, () => props.count);
  createEffect(on(() => props.sent, feed.jump, { defer: true }));
  return <div class="sidechat-feed" classList={{ "result-questions-feed": props.result }}>
    <div class="sidechat-log" classList={{ "result-questions": props.result }} aria-live="polite" tabIndex={0} ref={log} onScroll={() => feed.onScroll()}>
      <div class="sidechat-entries">{props.children}</div>
    </div>
    <div class="sidechat-follow"><Pill follow={feed} /></div>
  </div>;
}

export type SideChatProps = {
  taskId: string;
  port: SideChatPort;
  /** The task's own coordinator model and effort: where the chat starts, and where it returns for another task. */
  defaults: Accessor<Pick<TaskSettings, "model" | "effort">>;
  options: Accessor<SessionOptions>;
  place: Accessor<SideChatPlace>;
  setPlace: (place: SideChatPlace) => void;
  phone?: boolean;
  docked?: boolean;
  title: string;
  note: string;
  viewport?: () => Viewport;
  /** Explicitly stage text in the task conversation instead of asking the side chat. */
  moveToTask?: (text: string, beforeMove: () => void) => string | undefined;
};

/**
 * The task's floating side chat. It asks the machine (`SideChatPort`) and nothing else: it sends no task command, writes
 * nothing the workspace store holds and adds nothing to the task's conversation. Dragged by its header, resized by its
 * corner, collapsed to a pill (Esc or the minus) and closed with the cross; on a phone it is a bottom sheet.
 */
export function SideChatPanel(props: SideChatProps) {
  // The panel is also exercised as a standalone surface (and can be embedded
  // by hosts without a full Workspace provider). Draft persistence is an
  // optional workspace enhancement; side-chat behavior itself needs no ctx.
  const ws = useContext(WsContext);
  const draftStore = ws?.["drafts"];
  const viewport = () => props.viewport?.() ?? { w: window.innerWidth, h: window.innerHeight };
  const [entries, setEntries] = createSignal<SideChatEntry[]>([]);
  const draftKey = () => `side-chat:${props.taskId}`;
  const [text, setText] = createSignal(draftStore?.get(draftKey()) ?? "");
  const writeText = (value: string) => { setText(value); if (draftStore) { if (value) draftStore.set(draftKey(), value); else draftStore.delete(draftKey()); } };
  const [refusal, setRefusal] = createSignal<string | null>(null);
  const [sending, setSending] = createSignal(false);
  const [picked, setPicked] = createSignal<{ model?: string; effort?: string }>({});
  const model = () => picked().model ?? props.defaults().model;
  const lists = () => choices(props.options(), model());
  const effort = () => {
    const wanted = picked().effort ?? props.defaults().effort, offered = lists().efforts.map(e => e.id);
    return offered.length === 0 || offered.includes(wanted) ? wanted : offered[0];
  };
  const [view, setView] = createSignal(viewport());
  // While a drag lasts the panel follows the pointer; the place is remembered once, when it is let go.
  const [dragged, setDragged] = createSignal<Rect | null>(null);
  const rect = () => dragged() ?? clampPlace(props.place(), view());
  const running = () => entries().some(e => e.state === "running");
  const [sent, setSent] = createSignal(0);
  let field: HTMLTextAreaElement | undefined, box: HTMLElement | undefined, alive = true;
  let generation = 0;
  const polls = new Map<string, ReturnType<typeof setTimeout>>();
  onCleanup(() => { alive = false; });

  const keep = (entry: SideChatEntry) => setEntries(list => list.some(e => e.id === entry.id) ? list.map(e => e.id === entry.id ? entry : e) : [...list, entry]);
  const follow = (entryId: string, task: string) => {
    if (polls.has(entryId)) return;
    const opened = generation;
    const current = () => alive && isOpen() && opened === generation && task === props.taskId;
    const until = Date.now() + SIDE_POLL_FOR_MS;
    const tick = async () => {
      if (!current()) return;
      const read = await props.port.poll(task, entryId).catch(() => null);
      if (!current()) return;
      if (read) keep(read);
      if ((read?.state ?? "running") === "running" && Date.now() < until) polls.set(entryId, setTimeout(tick, SIDE_POLL_MS));
      else polls.delete(entryId);
    };
    polls.set(entryId, setTimeout(tick, SIDE_POLL_MS));
  };
  // Each task has its own history and starts on its own route. A closed chat asks the machine nothing.
  const isOpen = createMemo(() => props.place().open);
  createEffect(on([() => props.taskId, isOpen], ([task, open]) => {
    const opened = ++generation;
    onCleanup(() => { for (const timer of polls.values()) clearTimeout(timer); polls.clear(); });
    setEntries([]); setPicked({}); setRefusal(null);
    if (!open) return;
    void props.port.history(task).then(list => {
      if (!alive || opened !== generation || !isOpen() || task !== props.taskId) return;
      setEntries(list);
      for (const e of list) if (e.state === "running") follow(e.id, task);
    });
  }));
  const onResize = () => setView(viewport());
  createEffect(() => {
    if (!isOpen()) return;
    onResize();
    window.addEventListener("resize", onResize);
    onCleanup(() => window.removeEventListener("resize", onResize));
  });

  const save = (patch: Partial<SideChatPlace>) => props.setPlace({ ...props.place(), ...patch });
  const collapse = () => save({ collapsed: true });
  const close = () => save({ open: false, collapsed: false });
  // This route is read-only and accepts no files. The task message is a separate, explicit action.
  const overLimit = () => exceedsTextLimit(text(), PASTE_ATTACH_CHARS);
  const limitNotice = "Side chat accepts up to 4,000 characters and does not take files. Move longer text to the task conversation to attach it.";
  const move = () => {
    if (!props.moveToTask) return;
    const reason = props.moveToTask(text(), () => { writeText(""); close(); });
    if (reason) setRefusal(reason);
  };
  const send = async () => {
    const draft = text(), question = draft.trim();
    if (!question || sending() || overLimit()) return;
    setSending(true); setRefusal(null);
    const task = props.taskId;
    try {
      const reply = await props.port.ask({ taskId: task, question, ...(model() ? { model: model() } : {}), ...(effort() ? { effort: effort() } : {}) });
      if (!alive || task !== props.taskId) return;
      if (!reply.ok) { setRefusal(reply.message || "The question could not be asked."); return; }
      if (text() === draft) writeText("");
      if (!isOpen()) return;
      keep(reply.entry);
      setSent(n => n + 1);
      if (reply.entry.state === "running") follow(reply.entry.id, task);
    } finally { setSending(false); }
  };
  const clear = async () => {
    const task = props.taskId;
    if (await props.port.clear(task) && alive && task === props.taskId) setEntries(list => list.filter(e => e.state === "running"));
  };

  /** Drags move the panel, the corner resizes it; both stay inside the window and are remembered when released. */
  const pointer = (kind: "move" | "size") => (e: PointerEvent) => {
    if (props.phone || e.button !== 0 || (kind === "move" && (e.target as Element).closest("button, select, textarea, input"))) return;
    e.preventDefault();
    // The press takes no focus (it would select text); the panel takes it, so Esc still collapses it after a drag.
    if (box && !box.contains(document.activeElement)) box.focus({ preventScroll: true });
    const start = { px: e.clientX, py: e.clientY, ...rect() };
    const move = (m: PointerEvent) => {
      const dx = m.clientX - start.px, dy = m.clientY - start.py;
      setDragged(clampPlace(kind === "move" ? { x: start.x + dx, y: start.y + dy, w: start.w, h: start.h } : { x: start.x, y: start.y, w: start.w + dx, h: start.h + dy }, view()));
    };
    const up = () => {
      window.removeEventListener("pointermove", move); window.removeEventListener("pointerup", up); window.removeEventListener("pointercancel", up);
      const done = dragged();
      setDragged(null);
      if (done) save(done);
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
    window.addEventListener("pointercancel", up);
  };
  const style = () => props.phone ? {} : { left: `${rect().x}px`, top: `${rect().y}px`, width: `${rect().w}px`, height: `${rect().h}px` };
  const label = (list: readonly { id: string; label: string }[], id: string) => list.find(x => x.id === id)?.label ?? id;
  /** The app's own picker (the composer's): a trigger that opens a menu of choices, the current one checked. */
  const picker = (kind: "model" | "effort", title: string, icon: string, list: () => readonly { id: string; label: string; sub?: string }[], current: () => string, choose: (id: string) => void) => {
    const popId = `sc-${kind}-${props.taskId}`;
    const text = () => current() ? label(list(), current()) : "Task default";
    return <>
      <button type="button" class="sel" popovertarget={popId} aria-haspopup="menu" aria-label={`Side chat ${kind}: ${text()}`}>
        <I n={icon} s={14} /><span class="sel-t">{text()}</span><I n="chevron-down" s={12} />
      </button>
      <Pop id={popId} class="pop-anchor" align="left" label={title} role="menu">
        <div class="mi-h">{title}</div>
        <For each={list()}>{x => <button type="button" class="mi" role="menuitem" aria-checked={x.id === current()} onClick={e => { closePop(e.currentTarget); choose(x.id); }}>
          <span class="grow">{x.label}<Show when={x.sub}><span class="sub">{x.sub}</span></Show></span>
          <Show when={x.id === current()}><I n="check" s={14} /></Show>
        </button>}</For>
      </Pop>
    </>;
  };

  const WorkspaceComposer = () => {
    const files = createAttachments(), mic = createDictation();
    return <MessageComposer group="Side chat composer" label="Side chat question" placeholder="Ask about this task"
      status={<ComposerStatus label="Side chat status" tone={running() ? "working" : "idle"} who="Side chat" what={running() ? "answering\u2026" : "reads the task, changes nothing"} />}
      text={text()} onText={writeText} files={files} mic={mic} inputRef={el => { field = el; }}
      attachOff="Side chat accepts text only." route={<RouteBar id="side-chat" combined up compact
        options={{ ...props.options(), models: lists().models, modes: [], languages: [] }}
        settings={{ ...machineDefaults(ws!.machine()).settings, model: model(), effort: effort() }}
        onChange={patch => setPicked({ model: patch.model ?? model(), effort: patch.effort ?? effort() })} />}
      send={{ label: "Ask", why: !text().trim() ? "Write a question first" : sending() ? "Sending…" : overLimit() ? limitNotice : undefined, go: () => void send() }} />;
  };

  return <Show when={props.place().open}>
    <Show when={!props.place().collapsed} fallback={
      <div class="sidechat-pill" data-shell={props.phone ? "phone" : undefined}>
        <button class="btn btn-line sidechat-pill-open" aria-label={`Expand ${props.title}`} onClick={() => save({ collapsed: false })}>
          <I n="message" s={14} /><span>{pillLabel(props.title, entries().length)}</span><Show when={running()}><I n="loader" s={12} class="spin" /></Show>
        </button>
        <button class="ib" aria-label={`Close ${props.title}`} onClick={close}><I n="x" s={14} /></button>
      </div>
    }>
      {/* Focusable itself, so a press anywhere in the panel keeps focus inside it and Esc collapses it from there too. */}
      <Show when={props.phone && !props.docked}><button type="button" class="sidechat-sheet-scrim" tabindex="-1" aria-label="Dismiss side chat" onClick={close} /></Show>
      <section ref={el => { box = el; if (props.phone && !props.docked) onCleanup(bindSheetGesture(el, close)); }} tabindex="-1" class="sidechat" data-sheet-snaps={props.phone && !props.docked ? "" : undefined} classList={{ "sidechat-sheet": !!props.phone && !props.docked, "sidechat-docked": !!props.docked }} role={props.docked ? "region" : "dialog"} aria-modal={props.docked ? undefined : "false"} aria-label={props.title} style={props.docked ? undefined : style()}
        onKeyDown={e => { if (!props.docked && e.key === "Escape" && !e.defaultPrevented && !document.querySelector('[popover="auto"]:popover-open')) { e.preventDefault(); e.stopPropagation(); collapse(); } }}>
        <header class="sidechat-head" onPointerDown={props.docked ? undefined : pointer("move")}>
          <I n="message" s={14} />
          <span class="sidechat-title">{props.title}</span>
          <span class="sidechat-note">{props.note}</span>
          <Show when={!props.docked}><button class="ib" aria-label={`Collapse ${props.title}`} onClick={collapse}><I n="minus" s={14} /></button>
          <button class="ib" aria-label={`Close ${props.title}`} onClick={close}><I n="x" s={14} /></button></Show>
        </header>
        <Show when={!ws}><div class="sidechat-route">
          {picker("model", "Side chat model", "cpu", () => lists().models.map(m => ({ id: m.id, label: m.label, sub: m.engine })), model, id => setPicked({ model: id }))}
          <Show when={lists().efforts.length > 0}>
            {picker("effort", "Effort", "gauge", () => lists().efforts, effort, id => setPicked({ ...picked(), effort: id }))}
          </Show>
        </div></Show>
        <Show when={props.taskId} keyed>{_task => <SideChatFeed count={entries().length} sent={sent()}>
          <Show when={entries().length > 0} fallback={<p class="sidechat-empty">Ask about this task. Answers read the task, its reports, recent messages, its changes and files, and change nothing.</p>}>
            <For each={entries()}>{entry => <div class="sidechat-entry" data-state={entry.state}>
              <Show when={props.docked}><p class="sidechat-author">You<Show when={entry.at > 0 && Number.isFinite(new Date(entry.at).getTime())}><span>{clock(entry.at)}</span></Show></p></Show>
              <p class="sidechat-q">{entry.question}</p>
              <Show when={entry.state === "running"}><p class="sidechat-wait" role="status"><I n="loader" s={12} class="spin" />Answering…</p></Show>
              {/* The answer is Markdown, rendered as task results are. */}
              <Show when={entry.state === "done"}><Show when={props.docked}><p class="sidechat-author">{props.title}</p></Show><div class="sidechat-a"><ResultText breaks text={entry.answer ?? ""} /></div></Show>
              <Show when={entry.state === "failed" || entry.state === "interrupted"}><p class="sidechat-why">{sideChatReason(entry)}</p></Show>
              <Show when={entry.route?.model}>{m => <p class="sidechat-by">{label(props.options().models, m())}{entry.route?.effort ? ` · ${label(props.options().efforts, entry.route.effort)}` : ""}</p>}</Show>
            </div>}</For>
          </Show>
        </SideChatFeed>}</Show>
        <Show when={refusal()}>{why => <p class="sidechat-why" role="alert">{why()}</p>}</Show>
        <Show when={overLimit()}><p class="sidechat-why" role="status">{limitNotice}</p></Show>
        <form class="sidechat-form" onSubmit={e => { e.preventDefault(); void send(); }}>
          <Show when={ws} fallback={<textarea ref={el => { field = el; autoGrow(el, text); }} class="inp" rows={props.docked ? 1 : 2} aria-label="Side chat question" placeholder="Ask about this task" value={text()} onInput={e => writeText(e.currentTarget.value)}
            onPaste={e => {
              const pasted = e.clipboardData?.getData("text/plain") ?? "";
              if (!exceedsTextLimit(pasted, PASTE_ATTACH_CHARS)) return;
              e.preventDefault();
              writeText(textAtSelection(e.currentTarget, pasted));
            }}
            onKeyDown={e => { if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); void send(); } }} />}>
            <WorkspaceComposer />
          </Show>
          <div class="sidechat-actions">
            <button type="button" class="btn btn-sm" aria-disabled={entries().length === 0 ? "true" : undefined} data-why={entries().length === 0 ? "Nothing to clear yet" : undefined} onClick={() => { if (entries().length) void clear(); }}>Clear</button>
            <Show when={overLimit() && props.moveToTask}><button type="button" class="btn btn-line btn-sm" onClick={move}>Move text to task message</button></Show>
            <Show when={!ws}><button type="submit" aria-label="Ask" class="btn btn-primary btn-sm" aria-disabled={!text().trim() || sending() || overLimit() ? "true" : undefined} data-why={!text().trim() ? "Write a question first" : sending() ? "Sending…" : overLimit() ? limitNotice : undefined}><I n="send" s={props.docked ? 14 : 12} /><Show when={!props.docked}>Ask</Show></button></Show>
          </div>
        </form>
        <Show when={!props.phone && !props.docked}><span class="sidechat-grip" aria-hidden="true" onPointerDown={pointer("size")} /></Show>
      </section>
    </Show>
  </Show>;
}

/** Opens the side chat, or collapses and expands it. */
export function toggleSideChat(place: SideChatPlace): SideChatPlace {
  if (!place.open) return { ...place, open: true, collapsed: false };
  return { ...place, collapsed: !place.collapsed };
}

/** The side chat of the task on view, with its shortcut. Shown only while its screen is shown and the machine offers it. */
export function SideChat(props: { taskId: string; defaults: Accessor<Pick<TaskSettings, "model" | "effort">>; dock?: { open: Accessor<boolean>; show: () => void; close: () => void } }) {
  const ws = useWs();
  const shown = useContext(ScreenActive);
  const port = () => ws.store.sideChat;
  createEffect(() => {
    if (!shown() || !port() || ws.shell.kind === "phone") return;
    const onKey = (e: KeyboardEvent) => {
      if (!(e.ctrlKey || e.metaKey) || !e.shiftKey || e.altKey || e.code !== "KeyJ" || document.querySelector("dialog[open]")) return;
      e.preventDefault();
      if (props.dock) (props.dock.open() ? props.dock.close : props.dock.show)();
      else ws.panels.setSideChat(toggleSideChat(ws.panels.sideChat()));
    };
    document.addEventListener("keydown", onKey);
    onCleanup(() => document.removeEventListener("keydown", onKey));
  });
  return <Show when={shown() && port()}>{p => <SideChatPanel taskId={props.taskId} port={p()} defaults={props.defaults}
    moveToTask={(text, beforeMove) => moveSideChatText(ws, props.taskId, text, beforeMove)}
    options={() => ws.store.state().options} docked={!!props.dock}
    place={() => props.dock ? { ...ws.panels.sideChat(), open: props.dock.open(), collapsed: false } : ws.panels.sideChat()}
    setPlace={place => props.dock ? (place.open && !place.collapsed ? props.dock.show : props.dock.close)() : ws.panels.setSideChat(place)}
    phone={ws.shell.kind === "phone"} title={ws.t("sideChat")} note={ws.t("sideChatNote")} />}</Show>;
}
