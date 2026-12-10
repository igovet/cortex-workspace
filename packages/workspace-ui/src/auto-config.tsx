import { createKeptOpen } from "./kept-open";
import { createEffect, createMemo, createSignal, For, on, onCleanup, Show, useContext } from "solid-js";
import { CONNECTION_ENGINE, engineInUse, ENGINES, type AssistantChat, type AssistantEntry, type AssistantGoalId, type AssistantModel, type AssistantRevision, type AssistantTarget, type Machine, type SettingsAssistantPort } from "@cortex/workspace-domain";
import { autoGrow } from "./autogrow";
import { ComposerStatus } from "./composer-status";
import { createAttachments, createDictation, MessageComposer } from "./composer";
import { useWs, WsContext } from "./ctx";
import { I } from "./kit";
import { ResultText } from "./result-text";
import { clock } from "./selectors";
import { clampPlace, pillLabel, SIDE_POLL_FOR_MS, SIDE_POLL_MS, SideChatFeed, type Rect, type Viewport } from "./side-chat";
import type { SideChatPlace } from "./prefs";
import "./side-chat.css";
import "./auto-config.css";

/** The three goals of the first message, in the owner's words. The machine owns the strategy each one runs on. */
export const AUTO_GOALS: readonly { id: AssistantGoalId; label: string; sub: string }[] = [
  { id: "saving", label: "Minimal spend first, but quality must stay above average", sub: "Uses the capacity your plans already include and lighter models for routine work." },
  { id: "balanced", label: "Balance between quality and spend", sub: "Strong models where the work needs them, standard and light ones elsewhere." },
  { id: "quality", label: "Quality first, spend doesn't matter", sub: "The strongest models and efforts for every role." },
];
export const AUTO_MAX_MESSAGE = 4000;

/** The switched-on models of one engine, with the engine's connection status; a model of an engine that cannot run is shown but cannot be ticked. */
export type AutoModelGroup = { engine: string; label: string; status: string; why?: string; models: { id: string; label: string }[] };
const keyOf = (m: AssistantModel) => `${m.engine}/${m.id}`;
/** What the Models page switched on, grouped by engine, with each engine's connection status. */
export function autoModelGroups(machine: Machine): AutoModelGroup[] {
  const rules = machine.config.surfaces.routing;
  return ENGINES.map(e => {
    const connected = machine.connections.filter(c => CONNECTION_ENGINE[c.engine] === e.id && c.state === "connected");
    const own = machine.connections.some(c => CONNECTION_ENGINE[c.engine] === e.id);
    const why = !engineInUse(rules, e.id) ? `${e.label} is switched off in Engines and models` : !connected.length ? (own ? `${e.label} needs a sign-in` : `No ${e.label} connection`) : undefined;
    const on = rules.engines[e.id].enabled;
    return { engine: e.id, label: e.label, status: why ? (own ? "Not usable now" : "No connection") : "Connected", ...(why ? { why } : {}),
      models: machine.config.catalogue[e.id].models.filter(m => on.includes(m.id)).map(m => ({ id: m.id, label: m.label })) };
  }).filter(g => g.models.length > 0);
}

/** Why there is no reply, in words. */
export function autoConfigReason(entry: AssistantEntry): string {
  if (entry.state === "interrupted") return "Interrupted: the machine stopped before the reply was written. Send your message again.";
  const words: Record<string, string> = {
    timeout: "No reply in time. Send your message again.",
    tool_call: "The reply was dropped: the model tried something this chat does not allow.",
    no_read_only_mode: "This engine offers no restricted mode, so it cannot configure here.",
    codex_hardening_unavailable: "This Codex connection cannot be checked as hardened, so it cannot configure here.",
    engine_unavailable: "The model could not be started. Connect an engine account, or try again.",
    relay_unavailable: "The tool channel could not be opened.",
    engine_failed: "The engine stopped before replying.",
    model_refused: "The model did not reply.",
    no_answer: "The model gave no reply.",
  };
  return words[entry.reason ?? ""] ?? "No reply could be written. Send your message again.";
}
export const targetWhy = (target: AssistantTarget) => target.kind === "new_profile" ? `Saved as the new profile ${target.name}` : "Applied to the active settings";

export type AutoConfigProps = {
  port: SettingsAssistantPort;
  place: () => SideChatPlace;
  setPlace: (place: SideChatPlace) => void;
  phone?: boolean;
  /** Why nothing can be sent or undone now (offline), or undefined. */
  off?: () => string | undefined;
  viewport?: () => Viewport;
  /** The machine's saved profile names, for the "new profile" name check. */
  profileNames?: () => string[];
  /** The models switched on in Models, by engine. With it the chat first asks which of them to use. */
  models?: () => AutoModelGroup[];
};

/**
 * The settings assistant's floating chat ("Auto configuration"). It belongs to the machine, never to a project or task:
 * it asks the machine (`SettingsAssistantPort`) and shows what the model applied, with the exact before and after difference
 * and an Undo for each apply. Dragged by its header, resized by its corner, collapsed to a pill (Esc or the minus) and closed
 * with the cross; on a phone it is a bottom sheet.
 */
export function AutoConfigPanel(props: AutoConfigProps) {
  const viewport = () => props.viewport?.() ?? { w: window.innerWidth, h: window.innerHeight };
  const [chat, setChat] = createSignal<AssistantChat | null>(null);
  const [loaded, setLoaded] = createSignal(false);
  const [text, setText] = createSignal("");
  const [refusal, setRefusal] = createSignal<string | null>(null);
  const [sending, setSending] = createSignal(false);
  const [asNew, setAsNew] = createSignal(false);
  const [profile, setProfile] = createSignal("");
  const [view, setView] = createSignal(viewport());
  const [dragged, setDragged] = createSignal<Rect | null>(null);
  const [sent, setSent] = createSignal(0);
  const [picked, setPicked] = createSignal<Set<string>>(new Set());
  const [touched, setTouched] = createSignal(false);
  const [step, setStep] = createSignal<"models" | "goal">("models");
  const [changing, setChanging] = createSignal(false);
  const isOpen = createMemo(() => props.place().open);
  const entries = () => chat()?.entries ?? [];
  // Each poll replaces the chat, which redraws its revisions: the reader's open or closed choice is kept by revision id.
  const diffOpen = createKeptOpen();
  const running = () => entries().some(e => e.state === "running");
  const off = () => props.off?.();
  const rect = () => dragged() ?? clampPlace(props.place(), view());
  const groups = () => props.models?.() ?? [];
  const usable = (g: AutoModelGroup) => !g.why;
  /** The ticked models that can run, in the order the page lists them. */
  const selectedList = (): AssistantModel[] => groups().filter(usable).flatMap(g => g.models.filter(m => picked().has(`${g.engine}/${m.id}`)).map(m => ({ engine: g.engine, id: m.id })));
  const labelOf = (m: AssistantModel) => groups().find(g => g.engine === m.engine)?.models.find(x => x.id === m.id)?.label ?? m.id;
  const toggle = (key: string, on: boolean) => { setTouched(true); setPicked(prev => { const next = new Set(prev); if (on) next.add(key); else next.delete(key); return next; }); };
  const toggleEngine = (g: AutoModelGroup, on: boolean) => { setTouched(true); setPicked(prev => { const next = new Set(prev); for (const m of g.models) { if (on) next.add(`${g.engine}/${m.id}`); else next.delete(`${g.engine}/${m.id}`); } return next; }); };
  // Until the owner ticks something, every model that can run is ticked.
  createEffect(() => { if (!touched()) setPicked(new Set(groups().filter(usable).flatMap(g => g.models.map(m => `${g.engine}/${m.id}`)))); });
  let box: HTMLElement | undefined, alive = true, generation = 0;
  const polls = new Map<string, ReturnType<typeof setTimeout>>();
  onCleanup(() => { alive = false; });

  const follow = (entryId: string) => {
    if (polls.has(entryId)) return;
    const opened = generation, until = Date.now() + SIDE_POLL_FOR_MS;
    const tick = async () => {
      if (!alive || !isOpen() || opened !== generation) return;
      const read = await props.port.poll(entryId).catch(() => null);
      if (!alive || !isOpen() || opened !== generation) return;
      if (read) setChat(read.chat);
      if ((read?.entry.state ?? "running") === "running" && Date.now() < until) polls.set(entryId, setTimeout(tick, SIDE_POLL_MS));
      else polls.delete(entryId);
    };
    polls.set(entryId, setTimeout(tick, SIDE_POLL_MS));
  };
  // A closed panel asks the machine nothing. The history is the machine's, so it is the same on every Settings page.
  createEffect(on(isOpen, open => {
    const opened = ++generation;
    onCleanup(() => { for (const timer of polls.values()) clearTimeout(timer); polls.clear(); });
    setRefusal(null);
    if (!open) return;
    void props.port.history().then(read => {
      if (!alive || opened !== generation || !isOpen()) return;
      setChat(read); setLoaded(true);
      if (read?.models) { setPicked(new Set(read.models.map(keyOf))); setTouched(true); }
      if (read?.target.kind === "new_profile") { setAsNew(true); setProfile(read.target.name); }
      for (const e of read?.entries ?? []) if (e.state === "running") follow(e.id);
    });
  }));
  // A profile the assistant saved is stored: the save-as row starts over instead of keeping a name that now exists.
  createEffect(() => {
    if (!asNew()) return;
    const name = profile().trim();
    if ((chat()?.revisions ?? []).some(r => !r.undone && r.profile?.kind === "created" && r.profile.name === name)) { setAsNew(false); setProfile(""); }
  });
  // The run ends as its result lands: a new applied change reads the entry again now, not at the next poll, so the status goes idle at once.
  createEffect(on(() => chat()?.revisions.length ?? 0, () => {
    for (const e of entries()) if (e.state === "running") void props.port.poll(e.id).then(read => { if (alive && read) setChat(read.chat); }).catch(() => undefined);
  }, { defer: true }));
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

  const target = (): AssistantTarget => asNew() ? { kind: "new_profile", name: profile().trim() } : { kind: "active" };
  const nameWhy = () => {
    if (!asNew()) return undefined;
    const n = profile().trim();
    if (!/^[a-z0-9][a-z0-9-]{0,47}$/.test(n)) return "Name the new profile with lowercase letters, digits and dashes";
    return props.profileNames?.().includes(n) ? "A profile with that name exists" : undefined;
  };
  const overLimit = () => text().length > AUTO_MAX_MESSAGE;
  const sendWhy = (kind: "goal" | "text") => off() ?? (running() ? "The assistant is still replying" : sending() ? "Sending…" : nameWhy() ?? (props.models && selectedList().length === 0 ? "Select at least one model" : kind === "text" ? (!chat()?.strategy ? "Choose a goal first" : !text().trim() ? "Write a message first" : overLimit() ? `A message holds up to ${AUTO_MAX_MESSAGE.toLocaleString("en")} characters` : undefined) : undefined));
  const begin = async (run: () => ReturnType<SettingsAssistantPort["send"]>, after?: () => void) => {
    setSending(true); setRefusal(null);
    try {
      const reply = await run();
      if (!alive) return;
      if (!reply.ok) { setRefusal(reply.message || "The message could not be sent."); return; }
      after?.();
      setChat(reply.chat); setSent(n => n + 1);
      if (reply.entry.state === "running") follow(reply.entry.id);
    } finally { setSending(false); }
  };
  const choose = (goal: AssistantGoalId) => { if (!sendWhy("goal")) void begin(() => props.port.start(goal, target(), props.models ? selectedList() : undefined), () => setChanging(false)); };
  const send = () => {
    if (sendWhy("text")) return;
    const draft = text().trim();
    void begin(() => props.port.send(draft, target(), props.models ? selectedList() : undefined), () => { if (text().trim() === draft) setText(""); });
  };
  const undo = async (revision: AssistantRevision) => {
    setRefusal(null);
    const reply = await props.port.undo(revision.id);
    if (!alive) return;
    if (reply.ok) setChat(reply.chat); else setRefusal(reply.message);
  };
  const clear = async () => { if (await props.port.clear()) { const read = await props.port.history(); if (alive) setChat(read); } else setRefusal("The chat could not be cleared while the assistant is replying."); };

  const pointer = (kind: "move" | "size") => (e: PointerEvent) => {
    if (props.phone || e.button !== 0 || (kind === "move" && (e.target as Element).closest("button, select, textarea, input"))) return;
    e.preventDefault();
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
  const revisionsOf = (entry: AssistantEntry) => (chat()?.revisions ?? []).filter(r => r.entry === entry.id);
  /** The switched-on models by engine, each with a checkbox; an engine that cannot run says why and its models cannot be ticked. */
  const ModelPicker = () => <div class="autocfg-models" role="group" aria-label="Models to use">
    <For each={groups()}>{g => {
      const keys = () => g.models.map(m => `${g.engine}/${m.id}`), all = () => keys().every(k => picked().has(k));
      return <fieldset class="autocfg-eng" disabled={!usable(g) || !!off()}>
        <legend><b>{g.label}</b><span class="cap muted"> {g.status}</span></legend>
        <Show when={usable(g)} fallback={<p class="cap muted">{g.why}. Its models are left out.</p>}>
          <button type="button" class="btn btn-line btn-sm" aria-label={`${all() ? "Clear" : "Select"} every ${g.label} model`} onClick={() => toggleEngine(g, !all())}>{all() ? "Clear all" : "Select all"}</button>
        </Show>
        <For each={g.models}>{m => <label class="ws-check"><input type="checkbox" checked={usable(g) && picked().has(`${g.engine}/${m.id}`)} onChange={e => toggle(`${g.engine}/${m.id}`, e.currentTarget.checked)} aria-label={`${g.label}: ${m.label}`} /><span>{m.label}</span></label>}</For>
      </fieldset>;
    }}</For>
    <p class="cap muted" role="status">{selectedList().length} of {groups().filter(usable).reduce((n, g) => n + g.models.length, 0)} models selected. Models you leave out stay switched on in Models but are kept out of automatic routing.</p>
  </div>;
  const AutoComposer = () => {
    const files = createAttachments(), mic = createDictation();
    return <MessageComposer group="Auto configuration composer" label="Message to the settings assistant" text={text()} onText={setText} files={files} mic={mic}
      placeholder={chat()?.strategy ? "Tell it what to change, for example: use Opus only for review" : "Choose a goal above, or write a message after one"}
      status={<ComposerStatus label="Auto configuration status" tone={running() ? "working" : "idle"} who="Auto configuration" what={running() ? "configuring\u2026" : "changes only model settings"} />}
      attachOff="Auto configuration accepts text only."
      send={{ label: "Send", why: sendWhy("text"), go: send }} />;
  };
  const ws = useContext(WsContext);
  const goalLabel = (id: string | undefined) => AUTO_GOALS.find(g => g.id === id)?.label;

  return <Show when={props.place().open}>
    <Show when={!props.place().collapsed} fallback={
      <div class="sidechat-pill" data-shell={props.phone ? "phone" : undefined}>
        <button class="btn btn-line sidechat-pill-open" aria-label="Expand Auto configuration" onClick={() => save({ collapsed: false })}>
          <I n="sliders" s={14} /><span>{pillLabel("Auto configuration", entries().length)}</span><Show when={running()}><I n="loader" s={12} class="spin" /></Show>
        </button>
        <button class="ib" aria-label="Close Auto configuration" onClick={close}><I n="x" s={14} /></button>
      </div>
    }>
      <Show when={props.phone}><button type="button" class="sidechat-sheet-scrim" tabindex="-1" aria-label="Dismiss Auto configuration" onClick={close} /></Show>
      <section ref={el => { box = el; }} tabindex="-1" class="sidechat autocfg" classList={{ "sidechat-sheet": !!props.phone }} role="dialog" aria-label="Auto configuration" style={style()}
        onKeyDown={e => { if (e.key === "Escape" && !e.defaultPrevented && !document.querySelector('[popover="auto"]:popover-open')) { e.preventDefault(); e.stopPropagation(); collapse(); } }}>
        <header class="sidechat-head" onPointerDown={pointer("move")}>
          <I n="sliders" s={14} />
          <span class="sidechat-title">Auto configuration</span>
          <span class="sidechat-note">Not part of any project</span>
          <button class="ib" aria-label="Collapse Auto configuration" onClick={collapse}><I n="minus" s={14} /></button>
          <button class="ib" aria-label="Close Auto configuration" onClick={close}><I n="x" s={14} /></button>
        </header>
        <SideChatFeed count={entries().length + (chat()?.revisions.length ?? 0)} sent={sent()}>
          <Show when={loaded() && !chat()}><p class="sidechat-why" role="alert">The settings assistant is not available on this machine. Update the Workspace service to use it.</p></Show>
          <Show when={entries().length === 0 && chat() && props.models && step() === "models"}>
            <div class="autocfg-start">
              <p class="sidechat-empty">Step 1 of 2. Which models should take part in orchestration? These are the models you switched on in Models. Every model you keep ticked gets a role; the others are kept out of automatic routing.</p>
              <Show when={groups().length > 0} fallback={<p class="sidechat-why" role="status">No model is switched on. Switch models on under Models first.</p>}>
                <ModelPicker />
              </Show>
              <button type="button" class="btn btn-primary btn-sm" aria-disabled={sendWhy("goal") || groups().length === 0 ? "true" : undefined} data-why={sendWhy("goal") ?? (groups().length === 0 ? "No model is switched on" : undefined)} onClick={() => { if (!sendWhy("goal") && groups().length) setStep("goal"); }}>Continue</button>
            </div>
          </Show>
          <Show when={entries().length === 0 && chat() && (!props.models || step() === "goal")}>
            <div class="autocfg-start">
              <Show when={props.models}><p class="cap muted autocfg-picked">{selectedList().length} model{selectedList().length === 1 ? "" : "s"} selected. <button type="button" class="lnk" onClick={() => setStep("models")}>Change models</button></p></Show>
              <p class="sidechat-empty">{props.models ? "Step 2 of 2. " : ""}Choose what matters most. A model picked automatically for it reconfigures which models do what, which coordinate and the other model settings, from the plans of your connected accounts, using only the models you selected. Then tell it anything you want different.</p>
              <For each={AUTO_GOALS}>{g => <button type="button" class="autocfg-goal" aria-disabled={sendWhy("goal") ? "true" : undefined} data-why={sendWhy("goal")} onClick={() => choose(g.id)}>
                <b>{g.label}</b><span class="cap muted">{g.sub}</span>
              </button>}</For>
            </div>
          </Show>
          <For each={entries()}>{entry => <div class="sidechat-entry" data-state={entry.state}>
            <p class="sidechat-q">{entry.question}</p>
            <Show when={entry.models?.length}><details class="autocfg-used"><summary class="cap muted">{entry.models!.length} model{entry.models!.length === 1 ? "" : "s"} selected</summary><p class="cap">{entry.models!.map(labelOf).join(", ")}</p></details></Show>
            <Show when={entry.state === "running"}><p class="sidechat-wait" role="status"><I n="loader" s={12} class="spin" />Configuring…</p></Show>
            <Show when={entry.state === "done"}><div class="sidechat-a"><ResultText breaks text={entry.answer ?? ""} /></div></Show>
            <Show when={entry.state === "failed" || entry.state === "interrupted"}><p class="sidechat-why">{autoConfigReason(entry)}</p></Show>
            <For each={revisionsOf(entry)}>{rev => <div class="autocfg-rev" data-undone={rev.undone ? "true" : undefined}>
              <div class="autocfg-rev-h"><b>{rev.undone ? "Undone" : "Applied"}</b><span class="trunc">{rev.summary}</span>
                <button type="button" class="btn btn-line btn-sm" aria-disabled={rev.undone || off() ? "true" : undefined} data-why={rev.undone ? "Already undone" : off()} onClick={() => { if (!rev.undone && !off()) void undo(rev); }}>Undo</button></div>
              <Show when={rev.profile && rev.profile.kind !== "none"}><p class="cap muted">{rev.profile!.kind === "saved" ? `Saved in the profile ${rev.profile!.name}.` : rev.profile!.kind === "created" ? `Saved as the new profile ${rev.profile!.name}.` : rev.profile!.kind === "removed" ? `The profile ${rev.profile!.name} was removed.` : rev.profile!.reason ?? ""}</p></Show>
              <Show when={rev.profile?.failed}><p class="cap st-warn">The profile was not updated: {rev.profile!.reason}</p></Show>
              <details class="autocfg-diff" {...diffOpen.bind(rev.id, () => !rev.undone && rev.diff.length <= 12)}><summary>{rev.diff.length} change{rev.diff.length === 1 ? "" : "s"} in {rev.surfaces.join(", ").replaceAll("_", " ")}</summary>
                <div class="autocfg-rows" role="table" aria-label="Before and after">
                  <For each={rev.diff}>{row => <div class="autocfg-row" role="row"><span class="mono trunc" role="cell" data-whole="">{row.path}</span><span class="mono autocfg-old" role="cell">{row.before ?? "none"}</span><span class="mono autocfg-new" role="cell">{row.after ?? "removed"}</span></div>}</For>
                </div>
                <Show when={rev.truncated}><p class="cap muted">More changes than shown.</p></Show>
              </details>
              <p class="cap muted">{clock(rev.at)}</p>
            </div>}</For>
            <Show when={entry.route?.model}>{m => <p class="sidechat-by">{m()}{entry.route?.effort ? ` · ${entry.route.effort}` : ""}{goalLabel(entry.strategy) ? ` · ${goalLabel(entry.strategy)}` : ""}</p>}</Show>
          </div>}</For>
        </SideChatFeed>
        <Show when={refusal()}>{why => <p class="sidechat-why" role="alert">{why()}</p>}</Show>
        <form class="sidechat-form" onSubmit={e => { e.preventDefault(); send(); }}>
          <div class="autocfg-target">
            <label class="ws-check"><input type="checkbox" checked={asNew()} disabled={!!off()} onChange={e => setAsNew(e.currentTarget.checked)} /><span>Save as a new profile</span></label>
            <Show when={asNew()}><input class="inp" aria-label="New profile name" placeholder="profile-name" value={profile()} onInput={e => setProfile(e.currentTarget.value)} /></Show>
            <Show when={!asNew()}><span class="cap muted">Applies to the active settings and its profile</span></Show>
          </div>
          <Show when={nameWhy()}>{why => <p class="sidechat-why" role="status">{why()}</p>}</Show>
          <Show when={entries().length > 0 && props.models}><div class="autocfg-change">
            <button type="button" class="btn btn-line btn-sm" aria-expanded={changing()} onClick={() => setChanging(!changing())}>Change models ({selectedList().length})</button>
            <Show when={changing()}><ModelPicker /><p class="cap muted">Applies with the goal you pick below, or with your next message.</p></Show>
          </div></Show>
          <Show when={entries().length > 0}><div class="autocfg-chips" role="group" aria-label="Start again with a goal">
            <For each={AUTO_GOALS}>{g => <button type="button" class="chip" classList={{ on: chat()?.strategy === g.id }} aria-pressed={chat()?.strategy === g.id} aria-disabled={sendWhy("goal") ? "true" : undefined} data-why={sendWhy("goal")} onClick={() => choose(g.id)}>{g.id === "saving" ? "Spend first" : g.id === "balanced" ? "Balanced" : "Quality first"}</button>}</For>
          </div></Show>
          <Show when={ws} fallback={<textarea ref={el => autoGrow(el, text)} class="inp" rows={2} aria-label="Message to the settings assistant" placeholder={chat()?.strategy ? "Tell it what to change, for example: use Opus only for review" : "Choose a goal above, or write a message after one"} value={text()}
            onInput={e => setText(e.currentTarget.value)} onKeyDown={e => { if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); send(); } }} />}>
            <AutoComposer />
          </Show>
          <Show when={overLimit()}><p class="sidechat-why" role="status">A message holds up to {AUTO_MAX_MESSAGE.toLocaleString("en")} characters.</p></Show>
          <div class="sidechat-actions">
            <button type="button" class="btn btn-sm" aria-disabled={entries().length === 0 || running() ? "true" : undefined} data-why={entries().length === 0 ? "Nothing to clear yet" : running() ? "The assistant is still replying" : undefined} onClick={() => { if (entries().length && !running()) void clear(); }}>Clear</button>
            <Show when={!ws}><button type="submit" class="btn btn-primary btn-sm" aria-label="Send" aria-disabled={sendWhy("text") ? "true" : undefined} data-why={sendWhy("text")}>Send</button></Show>
          </div>
        </form>
        <Show when={!props.phone}><span class="sidechat-grip" aria-hidden="true" onPointerDown={pointer("size")} /></Show>
      </section>
    </Show>
  </Show>;
}

/** The panel of the machine on view, shown on every Settings page while it is open. Nothing here is a project or a task. */
export function AutoConfig() {
  const ws = useWs();
  const port = () => ws.store.settingsAssistant;
  return <Show when={port()}>{p => <AutoConfigPanel port={p()} place={() => ws.panels.autoConfig()} setPlace={place => ws.panels.setAutoConfig(place)}
    phone={ws.shell.kind === "phone" || !!ws.compactControls?.()}
    off={() => ws.machine().connection === "connected" ? ws.gate("save_surface") : `${ws.machine().name} is offline, so nothing can be configured`}
    profileNames={() => ws.machine().config.profiles.map(x => x.name)} models={() => autoModelGroups(ws.machine())} />}</Show>;
}
