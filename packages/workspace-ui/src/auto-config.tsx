import { createKeptOpen } from "./kept-open";
import { createEffect, createMemo, createSignal, createUniqueId, For, on, onCleanup, Show, useContext } from "solid-js";
import { CONNECTION_ENGINE, engineInUse, ENGINES, type AssistantChat, type AssistantChoice, type AssistantEntry, type AssistantGoalId, type AssistantJson, type AssistantModel, type AssistantPreview, type AssistantPreviewSection, type AssistantRevision, type AssistantTarget, type Machine, type ModelCleanupNotice, type SettingsAssistantPort } from "@cortex/workspace-domain";
import { autoGrow } from "./autogrow";
import { ComposerStatus } from "./composer-status";
import { createAttachments, createDictation, MessageComposer } from "./composer";
import { useWs, WsContext } from "./ctx";
import { closePop, I, navigateMenu, Pop } from "./kit";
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
export const targetWhy = (target: AssistantTarget) => target.kind === "new_profile" ? `Saved as the new profile ${target.name}` : target.kind === "saved_profile" ? `Replaces the saved profile ${target.name}` : "Applied to the active settings";
/** The confirm button of a pending preview, by where it goes. */
export const actionLabel = (t: AssistantTarget) => t.kind === "active" ? "Apply to the active settings" : t.kind === "new_profile" ? `Save as the new profile ${t.name}` : `Replace the profile ${t.name}`;
export const confirmQuestion = (t: AssistantTarget) => t.kind === "active" ? "Apply this preview to the active settings? You can undo it afterwards."
  : t.kind === "new_profile" ? `Save this preview as the new profile ${t.name}? It is saved without being activated.`
  : `Replace the saved profile ${t.name} with this preview? It is not activated, and you can undo it afterwards.`;
export const appliedText = (t: AssistantTarget) => t.kind === "active" ? "Applied to the active settings. Undo is shown with the change."
  : t.kind === "new_profile" ? `Saved as the new profile ${t.name}. It is not active.` : `Replaced the saved profile ${t.name}. It is not active.`;
/** The profile the owner made by hand and the generator compares against. It is never replaced from here. */
export const REFERENCE_PROFILE = "infinity";

const engineLabel = (engine: string) => ENGINES.find(e => e.id === engine)?.label ?? engine;
const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
/** "differs" after one, "differ" after any other count. */
const differ = (n: number) => n === 1 ? "differs" : "differ";
const SECTION_WORDS: Record<string, string> = {
  routing: "Routing", user_defaults: "Coordinator default", model_availability: "Model availability", auxiliary_models: "Auxiliary models",
  connection_limits: "Connection limits", mcp_policy: "MCP usage policy",
};
export const sectionLabel = (section: string) => SECTION_WORDS[section] ?? section.replaceAll("_", " ");
/** What applying the preview does to one section of the current settings. */
export function dispositionText(s: AssistantPreviewSection): string {
  switch (s.disposition) {
    case "changed": return `Changes ${plural(s.active.count, "value")}`;
    case "unchanged": return "No change";
    case "preserved": return "Kept as it is";
    case "global_only_not_saved": return "Machine-wide: not saved in the profile and not applied";
  }
}
const num = (v: AssistantJson | undefined) => typeof v === "number" ? v : 0;
const rec = (v: AssistantJson | undefined): Record<string, AssistantJson> | null => typeof v === "object" && v !== null && !Array.isArray(v) ? v : null;
/** How one section compares with the reference profile. MCP servers and connections are counted, never named. */
export function referenceText(s: AssistantPreviewSection): string {
  const i = s.infinity;
  switch (i.status) {
    case "reference_absent": return `No ${REFERENCE_PROFILE} profile to compare with`;
    case "global_only": return `${REFERENCE_PROFILE} does not store this machine-wide section`;
    case "section_absent": return `${REFERENCE_PROFILE} has no saved value for this section`;
    case "not_comparable": return `Cannot be compared with ${REFERENCE_PROFILE}`;
    case "compared": {
      if (Array.isArray(i.sections)) {
        const parts = i.sections.map(rec).filter((x): x is Record<string, AssistantJson> => !!x);
        const changed = parts.filter(p => typeof p.count === "number" && p.count > 0).length, unknown = parts.filter(p => typeof p.count !== "number").length;
        return changed || unknown ? `${changed} of ${plural(parts.length, "part")} ${differ(changed)} from ${REFERENCE_PROFILE}${unknown ? `, ${unknown} not comparable` : ""}` : `Same as ${REFERENCE_PROFILE}`;
      }
      if (Array.isArray(i.diff)) return i.diff.length ? `Differs from ${REFERENCE_PROFILE} in ${plural(i.diff.length, "value")}` : `Same as ${REFERENCE_PROFILE}`;
      if (typeof i.count === "number") {
        const what = s.section === "mcp_policy" ? "server" : "connection";
        return i.count === 0 ? `Same as ${REFERENCE_PROFILE}` : `${plural(num(i.changed), what)} ${differ(num(i.changed))}, ${num(i.referenceOnly)} only in ${REFERENCE_PROFILE}, ${num(i.proposalOnly)} only here`;
      }
      return `Compared with ${REFERENCE_PROFILE}`;
    }
    default: return `Not compared with ${REFERENCE_PROFILE} (${i.status.replaceAll("_", " ")})`;
  }
}
const short = (v: AssistantJson | undefined) => v === undefined || v === null ? "none" : typeof v === "string" ? v : JSON.stringify(v);
/** The coordinator default a preview proposes, in words. */
export function coordinatorText(c: AssistantJson): string {
  const r = rec(c);
  if (!r) return c === null ? "Not set" : short(c);
  if (typeof r.model === "string") {
    const effort = rec(r.parameters)?.effort ?? r.effort;
    return `${r.model}${typeof r.engine === "string" ? ` (${engineLabel(r.engine)})` : ""}${typeof effort === "string" ? `, ${effort} effort` : ""}`;
  }
  return r.mode === "auto" ? "Auto" : short(c);
}
const workLabel = (kind: string) => kind.replaceAll("_", " ").replace(/^./, c => c.toUpperCase());
/** When the backup of one kind of work takes over, as one sentence: "The backup takes over only when the primary is unavailable…". */
export const backupText = (condition: string) => {
  const c = condition.trim().replace(/^The /, "the ");
  return `The backup takes over only when ${c}${/[.!?]$/.test(c) ? "" : "."}`;
};
/** The cleanup summary in the unit its lines use: references removed, and how many models they named. */
export function cleanupSummary(notices: ModelCleanupNotice[]): string {
  const seen = new Set<string>();
  const models = notices.filter(n => !seen.has(n.id) && (seen.add(n.id), true)).flatMap(n => n.models.filter(m => m.count > 0));
  const refs = models.reduce((n, m) => n + m.count, 0), named = new Set(models.map(m => `${m.engine}/${m.model}`)).size;
  return `Model cleanup: ${plural(refs, "reference")} to ${plural(named, "model")} removed`;
}
/** The committed cleanup notices, once each, newest last. */
export function cleanupLines(notices: ModelCleanupNotice[]): { id: string; lines: string[] }[] {
  const seen = new Set<string>();
  return notices.filter(n => !seen.has(n.id) && (seen.add(n.id), true)).map(n => ({ id: n.id, lines: n.models.filter(m => m.count > 0).map(m => {
    const where = [...(m.profiles.length ? [`profile${m.profiles.length === 1 ? "" : "s"} ${m.profiles.join(", ")}`] : []), ...(m.active ? ["the active settings"] : [])];
    return `Removed ${plural(m.count, "reference")} to ${m.model} (${engineLabel(m.engine)})${where.length ? ` in ${where.join(" and ")}` : ""}.`;
  }) })).filter(n => n.lines.length > 0);
}
type Row = { path: string; before: string | null; after: string | null };
const CONNECTION_LABEL: Record<string, string> = { codex: "Codex", claude: "Claude", opencode: "OpenCode" };
const records = (v: AssistantJson | undefined) => Array.isArray(v) ? v.map(rec).filter((x): x is Record<string, AssistantJson> => x !== null) : [];
const value = (v: AssistantJson | undefined) => v === undefined || v === null ? null : short(v);
/** Connection caps, named by position and engine only, never by account. */
export function slotRows(slots: AssistantJson | undefined): Row[] {
  return records(slots).map(s => ({ path: `Connection ${num(s.connection)} (${CONNECTION_LABEL[String(s.engine)] ?? short(s.engine)}) sessions`, before: value(s.before), after: value(s.after) }));
}
const diffRows = (v: AssistantJson | undefined): Row[] => records(v).filter(r => typeof r.path === "string").map(r => ({ path: r.path as string, before: value(r.before), after: value(r.after) }));
/** The value-level differences against infinity the machine reported for one section. */
export function referenceRows(s: AssistantPreviewSection): Row[] {
  const i = s.infinity;
  if (i.status !== "compared") return [];
  if (Array.isArray(i.sections)) return records(i.sections).flatMap(p => diffRows(p.diff));
  return [...diffRows(i.diff), ...slotRows(i.slots)];
}
/** The assistant model the owner chose for messages: Auto, or one exact model. */
export type AssistantPick = { kind: "auto" } | { kind: "model"; engine: string; id: string };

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
  /** The name of the active saved profile, or null. A preview never replaces it by name; it applies to the active settings instead. */
  activeProfile?: () => string | null;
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
  const [replace, setReplace] = createSignal(false);
  // OpenCode models stay manual-only unless the owner opts each one into automatic routing.
  const [optIn, setOptIn] = createSignal<Set<string>>(new Set());
  // The model that answers messages: Auto until the owner picks one. Picking runs nothing and saves nothing.
  const [assistant, setAssistant] = createSignal<AssistantPick>({ kind: "auto" });
  const [choices, setChoices] = createSignal<{ state: "loading" } | { state: "ready"; models: AssistantChoice[] } | { state: "refused"; message: string }>({ state: "loading" });
  const [notices, setNotices] = createSignal<{ state: "loading" } | { state: "ready"; notices: ModelCleanupNotice[] } | { state: "refused"; message: string }>({ state: "loading" });
  const [confirming, setConfirming] = createSignal(false);
  const [applying, setApplying] = createSignal(false);
  const [stale, setStale] = createSignal<string | null>(null);
  const [outcome, setOutcome] = createSignal<string | null>(null);
  const pickerId = `autocfg-assistant-${createUniqueId()}`;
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
  /** The selected OpenCode models the owner opted into automatic routing; every other OpenCode model stays manual-only. */
  const automationList = (): AssistantModel[] => selectedList().filter(m => m.engine === "opencode" && optIn().has(keyOf(m)));
  const toggleOptIn = (key: string, on: boolean) => setOptIn(prev => { const next = new Set(prev); if (on) next.add(key); else next.delete(key); return next; });
  const readyChoices = () => { const c = choices(); return c.state === "ready" ? c.models : []; };
  const choiceLabel = (c: AssistantChoice) => c.label ?? c.id;
  const assistantModel = (): AssistantModel | null => { const a = assistant(); return a.kind === "auto" ? null : { engine: a.engine, id: a.id }; };
  const chosen = () => { const a = assistant(); return a.kind === "model" ? readyChoices().find(m => m.engine === a.engine && m.id === a.id) : undefined; };
  /** Why the chosen assistant model cannot answer now. It is never swapped for another model behind the owner's back. */
  const assistantWhy = () => {
    const a = assistant(), c = choices();
    if (a.kind === "auto") return undefined;
    if (c.state === "loading") return "Checking the chosen assistant model";
    if (c.state === "refused") return `The assistant model ${a.id} cannot be checked now. Choose Auto, or try again later`;
    return chosen() ? undefined : `The assistant model ${a.id} is not available. Choose another model or Auto`;
  };
  const assistantText = () => { const a = assistant(); if (a.kind === "auto") return "Auto"; const found = chosen(); return found ? choiceLabel(found) : choices().state === "loading" ? a.id : `${a.id} (unavailable)`; };
  const loadChoices = () => {
    setChoices({ state: "loading" });
    void props.port.modelChoices().then(reply => { if (alive) setChoices(reply.ok ? { state: "ready", models: reply.models } : { state: "refused", message: reply.message }); }, () => { if (alive) setChoices({ state: "refused", message: "The machine did not answer." }); });
  };
  const loadNotices = () => {
    void props.port.cleanupHistory().then(reply => { if (alive) setNotices(reply.ok ? { state: "ready", notices: reply.notices } : { state: "refused", message: reply.message }); }, () => { if (alive) setNotices({ state: "refused", message: "The cleanup history is unavailable." }); });
  };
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
    loadChoices(); loadNotices();
    void props.port.history().then(read => {
      if (!alive || opened !== generation || !isOpen()) return;
      setChat(read); setLoaded(true);
      if (read?.models) { setPicked(new Set(read.models.map(keyOf))); setTouched(true); }
      if (read) setOptIn(new Set(read.automationModels.filter(m => m.engine === "opencode").map(keyOf)));
      if (read?.target.kind === "new_profile" || read?.target.kind === "saved_profile") { setAsNew(true); setProfile(read.target.name); setReplace(read.target.kind === "saved_profile" && read.target.replace); }
      for (const e of read?.entries ?? []) if (e.state === "running") follow(e.id);
    });
  }));
  // Expanding the collapsed panel checks the assistant models again, so a model that went away is shown as unavailable.
  createEffect(on(() => props.place().collapsed, collapsed => { if (!collapsed && isOpen()) loadChoices(); }, { defer: true }));
  // A different (or no) pending preview starts its confirmation over: a stale or half-confirmed state never carries across.
  createEffect(on(() => chat()?.preview?.id, id => { setConfirming(false); setStale(null); if (id) setOutcome(null); }, { defer: true }));
  // A profile the assistant saved is stored: the save-as row starts over instead of keeping a name that now exists.
  createEffect(() => {
    if (!asNew()) return;
    const name = profile().trim();
    if ((chat()?.revisions ?? []).some(r => !r.undone && (r.profile?.kind === "created" || r.profile?.kind === "created_inactive") && r.profile.name === name) && !replace()) { setAsNew(false); setProfile(""); }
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

  const exists = () => props.profileNames?.().includes(profile().trim()) ?? false;
  const target = (): AssistantTarget => !asNew() ? { kind: "active" } : exists() && replace() ? { kind: "saved_profile", name: profile().trim(), replace: true } : { kind: "new_profile", name: profile().trim() };
  const nameWhy = () => {
    if (!asNew()) return undefined;
    const n = profile().trim();
    if (!/^[a-z0-9][a-z0-9-]{0,47}$/.test(n)) return "Name the new profile with lowercase letters, digits and dashes";
    if (n === REFERENCE_PROFILE) return `${REFERENCE_PROFILE} is the reference profile and is never replaced from here`;
    if (exists() && n === props.activeProfile?.()) return "That profile is active. Clear Save as a profile to apply to the active settings instead";
    return exists() && !replace() ? "A profile with that name exists" : undefined;
  };
  const overLimit = () => text().length > AUTO_MAX_MESSAGE;
  // A message may be the first thing the owner writes: without a remembered goal the machine starts from Balanced.
  // Sending it replaces a pending preview without applying anything; the machine clears that preview when the reply starts.
  const sendWhy = (kind: "goal" | "text") => off() ?? (applying() ? "Applying the preview" : running() ? "The assistant is still replying" : sending() ? "Sending…" : nameWhy()
    ?? (props.models && selectedList().length === 0 ? "Select at least one model"
    : kind === "text" ? (!text().trim() ? "Write a message first" : overLimit() ? `A message holds up to ${AUTO_MAX_MESSAGE.toLocaleString("en")} characters` : assistantWhy()) : undefined));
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
  const choose = async (goal: AssistantGoalId) => {
    if (sendWhy("goal")) return;
    setSending(true); setRefusal(null);
    try {
      const reply = await props.port.start(goal, target(), props.models ? selectedList() : undefined, props.models ? automationList() : undefined);
      if (!alive) return;
      if (!reply.ok) { setRefusal(reply.message || "The preview could not be generated."); return; }
      setChat(reply.chat); setChanging(false); setOutcome(null);
    } finally { setSending(false); }
  };
  /** Why the pending preview cannot be applied now. The reference profile is never a target. */
  const confirmWhy = (p: AssistantPreview) => off() ?? (stale() ? "This preview is out of date. Choose a goal to generate a new one" : applying() ? "Applying the preview" : running() ? "The assistant is still replying"
    : p.target.kind !== "active" && p.target.name === REFERENCE_PROFILE ? `${REFERENCE_PROFILE} is the reference profile and is never replaced from here`
    : p.target.kind === "active" && p.activeProfile === REFERENCE_PROFILE ? `${REFERENCE_PROFILE} is active. Save to a different named profile instead`
    : p.target.kind !== "active" && p.target.name === p.activeProfile ? "That profile is active. Select a different profile before replacing it" : undefined);
  const confirm = async (p: AssistantPreview) => {
    if (confirmWhy(p)) return;
    setApplying(true); setRefusal(null);
    try {
      const reply = await props.port.confirm(p.id);
      if (!alive) return;
      if (!reply.ok) {
        if (reply.code === "preview_stale") setStale(reply.message || "Settings changed after this preview. Generate a new one; nothing was applied.");
        else setRefusal(reply.message || "The preview could not be applied. Nothing was changed.");
        setConfirming(false);
        return;
      }
      setChat(reply.chat); setConfirming(false);
      setOutcome(reply.changed ? appliedText(p.target) : "Nothing was changed: the settings already match this preview.");
      if (reply.changed) loadNotices();
    } finally { setApplying(false); }
  };
  const send = () => {
    if (sendWhy("text")) return;
    const draft = text().trim();
    void begin(() => props.port.send(draft, target(), props.models ? selectedList() : undefined, props.models ? automationList() : undefined, assistantModel()), () => { if (text().trim() === draft) setText(""); });
  };
  const undo = async (revision: AssistantRevision) => {
    setRefusal(null);
    const reply = await props.port.undo(revision.id);
    if (!alive) return;
    if (reply.ok) setChat(reply.chat); else setRefusal(reply.message);
  };
  const clear = async () => { if (await props.port.clear()) { const read = await props.port.history(); if (alive) { setChat(read); setOutcome(null); } } else setRefusal("The chat could not be cleared while the assistant is replying."); };
  // Clearing also discards a pending preview without applying it.
  const clearWhy = () => entries().length === 0 && !chat()?.preview ? "Nothing to clear yet" : running() ? "The assistant is still replying" : applying() ? "Applying the preview" : undefined;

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
    <Show when={selectedList().some(m => m.engine === "opencode")}>
      <fieldset class="autocfg-eng" disabled={!!off()}>
        <legend><b>OpenCode in automatic routing</b></legend>
        <p class="cap muted">Selected OpenCode models stay available for manual choice only. Ticking a model requests automatic routing, fallbacks and pins for it; the preview shows what the goal actually automates.</p>
        <For each={selectedList().filter(m => m.engine === "opencode")}>{m => <label class="ws-check"><input type="checkbox" checked={optIn().has(keyOf(m))} onChange={e => toggleOptIn(keyOf(m), e.currentTarget.checked)} aria-label={`Use ${labelOf(m)} in automatic routing`} /><span>{labelOf(m)}: automatic routing</span></label>}</For>
      </fieldset>
    </Show>
  </div>;
  /** One choice of the assistant model menu, laid out like the chat's model menu. */
  const PickItem = (p: { label: string; sub?: string; check?: boolean; disabled?: string; onSelect?: () => void }) =>
    <button type="button" class="mi" role="menuitem" aria-current={p.check ? "true" : undefined} aria-disabled={p.disabled ? "true" : undefined} data-why={p.disabled}
      onClick={e => { if (p.disabled) return; closePop(e.currentTarget); p.onSelect?.(); }}>
      <span class="grow">{p.label}<Show when={p.disabled ?? p.sub}>{sub => <span class="sub">{sub()}</span>}</Show></span>
      <Show when={p.check}><I n="check" s={14} /></Show>
    </button>;
  /** Which model answers messages, chosen like the model of a normal chat. Choosing runs nothing and saves nothing. */
  const AssistantPicker = () => <div class="autocfg-target" role="group" aria-label="Assistant model">
    <span class="cap muted">Assistant model</span>
    <button type="button" class="sel" popovertarget={off() ? undefined : pickerId} aria-haspopup="menu" aria-disabled={off() ? "true" : undefined} data-why={off()} aria-label={`Assistant model: ${assistantText()}`}>
      <I n="cpu" s={14} /><span class="sel-t">{assistantText()}</span><I n="chevron-down" s={12} />
    </button>
    <Pop id={pickerId} class="pop" align="up" role="menu" label="Assistant model" style={{ width: "280px", "max-height": "60vh", "overflow-y": "auto" }} onKeyDown={navigateMenu}>
      <div class="mi-h mi-h-sec">Answers your messages</div>
      <PickItem label="Auto" sub="Picks an available model for each message" check={assistant().kind === "auto"} onSelect={() => setAssistant({ kind: "auto" })} />
      <div class="mi-sep"></div>
      <Show when={choices().state === "ready"} fallback={<div class="mi-h" role="status">{(() => { const c = choices(); return c.state === "refused" ? `Models are unavailable: ${c.message}` : "Loading models…"; })()}</div>}>
        <For each={readyChoices()}>{m => <PickItem label={choiceLabel(m)} sub={engineLabel(m.engine)} check={assistant().kind === "model" && keyOf(assistant() as AssistantModel) === keyOf(m)} onSelect={() => setAssistant({ kind: "model", engine: m.engine, id: m.id })} />}</For>
        <Show when={readyChoices().length === 0}><div class="mi-h">No exact model is offered here.</div></Show>
      </Show>
      <Show when={assistant().kind === "model" && !chosen() && choices().state !== "loading"}>
        <PickItem label={(assistant() as AssistantModel).id} disabled="Not available now" check />
      </Show>
    </Pop>
    <Show when={assistantWhy()}>{why => <span class="cap st-warn" role="status">{why()}</span>}</Show>
  </div>;
  const Rows = (p: { label: string; head: [string, string, string]; rows: { path: string; before: string | null; after: string | null }[] }) =>
    <div class="autocfg-rows" role="table" aria-label={p.label}>
      <div class="autocfg-row cap muted" role="row"><span role="columnheader">{p.head[0]}</span><span role="columnheader">{p.head[1]}</span><span role="columnheader">{p.head[2]}</span></div>
      <For each={p.rows}>{row => <div class="autocfg-row" role="row"><span class="mono trunc" role="cell" data-whole="">{row.path}</span><span class="mono autocfg-old" role="cell">{row.before ?? "none"}</span><span class="mono autocfg-new" role="cell">{row.after ?? "removed"}</span></div>}</For>
    </div>;
  /** The pending preview: what each section does against the current settings and against infinity, who does which work and why, and the explicit confirmation. */
  const PreviewCard = (p: { preview: AssistantPreview }) => {
    const pv = () => p.preview;
    let card: HTMLDivElement | undefined;
    const cancel = () => { setConfirming(false); queueMicrotask(() => card?.querySelector<HTMLElement>("[data-preview-action]")?.focus()); };
    const opencode = () => pv().models.filter(m => m.engine === "opencode");
    return <div ref={card} class="autocfg-rev autocfg-preview" role="region" aria-label="Preview of the generated settings">
      <div class="autocfg-rev-h"><b>Preview</b><span class="trunc">{AUTO_GOALS.find(g => g.id === pv().goal)?.label ?? pv().goal}</span></div>
      <p class="cap">{targetWhy(pv().target)} only after you confirm.{pv().activeProfile ? ` The active profile is ${pv().activeProfile}.` : ""}</p>
      <div class="autocfg-rows" role="table" aria-label="Sections compared with the current settings and infinity">
        <div class="autocfg-row cap muted" role="row"><span role="columnheader">Section</span><span role="columnheader">Against the current settings</span><span role="columnheader">Against {REFERENCE_PROFILE}</span></div>
        <For each={pv().sections}>{s => <div class="autocfg-row" role="row" data-section={s.section} data-disposition={s.disposition}><span role="rowheader">{sectionLabel(s.section)}</span><span role="cell">{dispositionText(s)}</span><span role="cell">{referenceText(s)}</span></div>}</For>
      </div>
      <For each={pv().sections.filter(s => s.active.diff.length > 0 || slotRows(s.active.slots).length > 0 || referenceRows(s).length > 0)}>{s =>
        <details class="autocfg-diff"><summary>{sectionLabel(s.section)} in detail</summary>
          <Show when={s.active.diff.length || slotRows(s.active.slots).length}><Rows label={`${sectionLabel(s.section)} against the current settings`} head={["Value", "Now", "Preview"]} rows={[...s.active.diff, ...slotRows(s.active.slots)]} /></Show>
          <Show when={referenceRows(s).length}><Rows label={`${sectionLabel(s.section)} against ${REFERENCE_PROFILE}`} head={["Value", `In ${REFERENCE_PROFILE}`, "Preview"]} rows={referenceRows(s)} /></Show>
        </details>}</For>
      <p class="cap"><b>Coordinator:</b> {coordinatorText(pv().coordinator)}</p>
      <Show when={Object.keys(pv().work).length > 0}>
        <div class="autocfg-rows" role="table" aria-label="Who does which work">
          <div class="autocfg-row cap muted" role="row"><span role="columnheader">Work</span><span role="columnheader">Main model</span><span role="columnheader">Backup model</span></div>
          <For each={Object.entries(pv().work)}>{([kind, w]) => <div class="autocfg-row" role="row"><span role="rowheader">{workLabel(kind)}</span><span role="cell">{w.primary.model} ({engineLabel(w.primary.engine)})</span><span role="cell">{w.backup.model} ({engineLabel(w.backup.engine)})</span></div>}</For>
        </div>
        <details class="autocfg-diff"><summary>Why each model</summary>
          <ul class="cap"><For each={Object.entries(pv().work)}>{([kind, w]) => <li><b>{workLabel(kind)}:</b> {w.reason} {backupText(w.backupCondition)}</li>}</For></ul>
        </details>
      </Show>
      <Show when={opencode().length > 0}><p class="cap muted">{pv().automationModels.length ? `OpenCode automated by this preview: ${pv().automationModels.map(m => m.id).join(", ")}. Other OpenCode models stay manual-only.` : "OpenCode models stay manual-only in this preview."}</p></Show>
      <Show when={pv().reasons.length > 0}><ul class="cap muted"><For each={pv().reasons}>{r => <li>{r}</li>}</For></ul></Show>
      <Show when={stale()}>{why => <p class="sidechat-why" role="alert">{why()}</p>}</Show>
      <Show when={!confirming()} fallback={
        <div class="autocfg-confirm" role="group" aria-label="Confirm the preview" onKeyDown={e => { if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); cancel(); } }}>
          <p class="cap">{confirmQuestion(pv().target)}</p>
          <div class="sidechat-actions">
            <button type="button" class="btn btn-primary btn-sm" ref={el => queueMicrotask(() => el.focus())} aria-disabled={confirmWhy(pv()) ? "true" : undefined} data-why={confirmWhy(pv())} onClick={() => void confirm(pv())}>{applying() ? "Applying…" : "Confirm"}</button>
            <button type="button" class="btn btn-sm" aria-disabled={applying() ? "true" : undefined} data-why={applying() ? "Applying the preview" : undefined} onClick={() => { if (!applying()) cancel(); }}>Cancel</button>
          </div>
        </div>}>
        <div class="sidechat-actions">
          <button type="button" class="btn btn-primary btn-sm" data-preview-action="" aria-disabled={confirmWhy(pv()) ? "true" : undefined} data-why={confirmWhy(pv())} onClick={() => { if (!confirmWhy(pv())) setConfirming(true); }}>{actionLabel(pv().target)}</button>
        </div>
        <Show when={confirmWhy(pv())}>{why => <p class="cap muted" role="status">{why()}</p>}</Show>
      </Show>
    </div>;
  };
  const profileLine = (rev: AssistantRevision) => {
    const p = rev.profile!, name = p.name ?? "";
    switch (p.kind) {
      case "saved": return `Saved in the profile ${name}.`;
      case "created": return `Saved as the new profile ${name}.`;
      case "created_inactive": return `Saved as the new profile ${name}, not activated.`;
      case "replaced": return `Replaced the saved profile ${name}, not activated.`;
      case "restored": return `Restored the profile ${name}.`;
      case "removed": return `The profile ${name} was removed.`;
      default: return p.reason ?? "";
    }
  };
  const RevisionCard = (props2: { rev: AssistantRevision }) => {
    const rev = () => props2.rev;
    const undoWhy = () => rev().undone ? "Already undone" : off() ?? (applying() ? "Applying the preview" : running() ? "The assistant is still replying" : undefined);
    return <div class="autocfg-rev" data-undone={rev().undone ? "true" : undefined}>
      <div class="autocfg-rev-h"><b>{rev().undone ? "Undone" : "Applied"}</b><span class="trunc">{rev().summary}</span>
        <button type="button" class="btn btn-line btn-sm" aria-disabled={undoWhy() ? "true" : undefined} data-why={undoWhy()} onClick={() => { if (!undoWhy()) void undo(rev()); }}>Undo</button></div>
      <Show when={rev().profile && rev().profile!.kind !== "none"}><p class="cap muted">{profileLine(rev())}</p></Show>
      <Show when={rev().profile?.failed}><p class="cap st-warn">The profile was not updated: {rev().profile!.reason}</p></Show>
      <Show when={rev().diff.length > 0 || rev().surfaces.length > 0}>
        <details class="autocfg-diff" {...diffOpen.bind(rev().id, () => !rev().undone && rev().diff.length <= 12)}><summary>{rev().diff.length} change{rev().diff.length === 1 ? "" : "s"} in {rev().surfaces.join(", ").replaceAll("_", " ")}</summary>
          <div class="autocfg-rows" role="table" aria-label="Before and after">
            <For each={rev().diff}>{row => <div class="autocfg-row" role="row"><span class="mono trunc" role="cell" data-whole="">{row.path}</span><span class="mono autocfg-old" role="cell">{row.before ?? "none"}</span><span class="mono autocfg-new" role="cell">{row.after ?? "removed"}</span></div>}</For>
          </div>
          <Show when={rev().truncated}><p class="cap muted">More changes than shown.</p></Show>
        </details>
      </Show>
      <p class="cap muted">{clock(rev().at)}</p>
    </div>;
  };
  /** Committed model cleanups only, once each: what the machine removed, never a guess at what it might remove. */
  const CleanupNotices = () => {
    const ready = () => { const n = notices(); return n.state === "ready" ? n.notices : []; };
    const lines = () => cleanupLines(ready());
    return <>
      <Show when={lines().length > 0}>
        <details class="autocfg-diff autocfg-cleanup"><summary>{cleanupSummary(ready())}</summary>
          <ul class="cap"><For each={lines()}>{n => <For each={n.lines}>{line => <li>{line}</li>}</For>}</For></ul>
        </details>
      </Show>
      <Show when={(() => { const n = notices(); return n.state === "refused" ? n.message : undefined; })()}>{why => <p class="cap muted" role="status">Model cleanup notices are unavailable: {why()}</p>}</Show>
    </>;
  };
  const looseRevisions = () => (chat()?.revisions ?? []).filter(r => !entries().some(e => e.id === r.entry));
  const AutoComposer = () => {
    const files = createAttachments(), mic = createDictation();
    return <MessageComposer group="Auto configuration composer" label="Message to the settings assistant" text={text()} onText={setText} files={files} mic={mic}
      placeholder={chat()?.preview ? "Say what to change; this replaces the pending preview" : chat()?.strategy ? "Tell it what to change, for example: use Opus only for review" : "Write what you want different; without a goal it starts from Balanced"}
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
          <Show when={chat()?.preview}><p class="sidechat-why" role="status">A preview is pending. No settings have been applied.</p></Show>
          <Show when={entries().length === 0 && chat() && !chat()?.preview && props.models && step() === "models"}>
            <div class="autocfg-start">
              <p class="sidechat-empty">Step 1 of 2. Which models may take part in orchestration? These are the models you switched on in Models. The ticked models are the pool the configuration chooses from: a goal can leave some of them for manual choice only, and unticked models stay out of automatic routing.</p>
              <Show when={groups().length > 0} fallback={<p class="sidechat-why" role="status">No model is switched on. Switch models on under Models first.</p>}>
                <ModelPicker />
              </Show>
              <button type="button" class="btn btn-primary btn-sm" aria-disabled={sendWhy("goal") || groups().length === 0 ? "true" : undefined} data-why={sendWhy("goal") ?? (groups().length === 0 ? "No model is switched on" : undefined)} onClick={() => { if (!sendWhy("goal") && groups().length) setStep("goal"); }}>Continue</button>
            </div>
          </Show>
          <Show when={entries().length === 0 && chat() && !chat()?.preview && (!props.models || step() === "goal")}>
            <div class="autocfg-start">
              <Show when={props.models}><p class="cap muted autocfg-picked">{selectedList().length} model{selectedList().length === 1 ? "" : "s"} selected. <button type="button" class="lnk" onClick={() => setStep("models")}>Change models</button></p></Show>
              <p class="sidechat-empty">{props.models ? "Step 2 of 2. " : ""}Choose what matters most, or write what you want different. The goal is turned into a preview of which models do what, which coordinate and the other model settings right here, from the plans of your connected accounts and the models you selected; no model runs for it. Only those messages are answered by the assistant model chosen below, and a message without a goal starts from Balanced. Nothing is applied until you confirm.</p>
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
            <For each={revisionsOf(entry)}>{rev => <RevisionCard rev={rev} />}</For>
            <Show when={entry.route?.model}>{m => <p class="sidechat-by">{m()}{entry.route?.effort ? ` · ${entry.route.effort}` : ""}{goalLabel(entry.strategy) ? ` · ${goalLabel(entry.strategy)}` : ""}</p>}</Show>
          </div>}</For>
          <For each={looseRevisions()}>{rev => <RevisionCard rev={rev} />}</For>
          <Show when={outcome()}>{done => <p class="cap" role="status">{done()}</p>}</Show>
          <Show when={chat()?.preview}>{p => <PreviewCard preview={p()} />}</Show>
          <CleanupNotices />
        </SideChatFeed>
        <Show when={refusal()}>{why => <p class="sidechat-why" role="alert">{why()}</p>}</Show>
        <form class="sidechat-form" onSubmit={e => { e.preventDefault(); send(); }}>
          <div class="autocfg-target">
            <label class="ws-check"><input type="checkbox" checked={asNew()} disabled={!!off()} onChange={e => setAsNew(e.currentTarget.checked)} /><span>Save as a new profile</span></label>
            <Show when={asNew()}><input class="inp" aria-label="New profile name" placeholder="profile-name" value={profile()} onInput={e => setProfile(e.currentTarget.value)} /></Show>
            <Show when={asNew() && exists() && profile().trim() !== REFERENCE_PROFILE && profile().trim() !== props.activeProfile?.()}><label class="ws-check"><input type="checkbox" checked={replace()} disabled={!!off()} onChange={e => setReplace(e.currentTarget.checked)} /><span>Replace the saved profile {profile().trim()}</span></label></Show>
            <Show when={!asNew()}><span class="cap muted">Applies to the active settings and its profile</span></Show>
          </div>
          <Show when={nameWhy()}>{why => <p class="sidechat-why" role="status">{why()}</p>}</Show>
          <Show when={(entries().length > 0 || chat()?.preview) && props.models}><div class="autocfg-change">
            <button type="button" class="btn btn-line btn-sm" aria-expanded={changing()} onClick={() => setChanging(!changing())}>Change models ({selectedList().length})</button>
            <Show when={changing()}><ModelPicker /><p class="cap muted">Applies with the goal you pick below, or with your next message.</p></Show>
          </div></Show>
          <Show when={entries().length > 0 || chat()?.preview}><div class="autocfg-chips" role="group" aria-label="Start again with a goal">
            <For each={AUTO_GOALS}>{g => <button type="button" class="chip" classList={{ on: chat()?.strategy === g.id }} aria-pressed={chat()?.strategy === g.id} aria-disabled={sendWhy("goal") ? "true" : undefined} data-why={sendWhy("goal")} onClick={() => choose(g.id)}>{g.id === "saving" ? "Spend first" : g.id === "balanced" ? "Balanced" : "Quality first"}</button>}</For>
          </div></Show>
          <Show when={ws} fallback={<textarea ref={el => autoGrow(el, text)} class="inp" rows={2} aria-label="Message to the settings assistant" placeholder={chat()?.preview ? "Say what to change; this replaces the pending preview" : chat()?.strategy ? "Tell it what to change, for example: use Opus only for review" : "Write what you want different; without a goal it starts from Balanced"} value={text()}
            onInput={e => setText(e.currentTarget.value)} onKeyDown={e => { if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); send(); } }} />}>
            <AutoComposer />
          </Show>
          <AssistantPicker />
          <Show when={overLimit()}><p class="sidechat-why" role="status">A message holds up to {AUTO_MAX_MESSAGE.toLocaleString("en")} characters.</p></Show>
          <div class="sidechat-actions">
            <button type="button" class="btn btn-sm" aria-disabled={clearWhy() ? "true" : undefined} data-why={clearWhy()} onClick={() => { if (!clearWhy()) void clear(); }}>Clear</button>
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
    profileNames={() => ws.machine().config.profiles.map(x => x.name)} models={() => autoModelGroups(ws.machine())}
    activeProfile={() => { const c = ws.machine().config; return c.profiles.find(x => x.id === c.active)?.name ?? null; }} />}</Show>;
}
