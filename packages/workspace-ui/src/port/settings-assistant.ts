import type { AssistantChat, AssistantChoice, AssistantDiffRow, AssistantEntry, AssistantGoalId, AssistantModel, AssistantPreview, AssistantRevision, AssistantTarget, ModelCleanupNotice, SettingsAssistantPort } from "@cortex/workspace-domain";
import { sideChatEntry, type MachineReply } from "./side-chat";

const GOALS = new Set<string>(["saving", "balanced", "quality"]);
const text = (v: unknown) => typeof v === "string" ? v : undefined;
const record = (v: unknown): Record<string, unknown> | null => typeof v === "object" && v !== null && !Array.isArray(v) ? v as Record<string, unknown> : null;

function models(raw: unknown): AssistantModel[] | null {
  if (!Array.isArray(raw)) return null;
  const result: AssistantModel[] = [];
  for (const m of raw) { const x = record(m); if (!x || typeof x.engine !== "string" || typeof x.id !== "string") return null; result.push({ engine: x.engine, id: x.id }); }
  return result;
}
function entry(raw: unknown): AssistantEntry | null {
  const base = sideChatEntry(raw);
  if (!base) return null;
  const strategy = text(record(raw)?.strategy), picked = models(record(raw)?.models);
  return { ...base, ...(strategy ? { strategy } : {}), ...(picked ? { models: picked } : {}) };
}
function row(raw: unknown): AssistantDiffRow | null {
  const r = record(raw);
  return r && typeof r.path === "string" ? { path: r.path, before: text(r.before) ?? null, after: text(r.after) ?? null } : null;
}
function revision(raw: unknown): AssistantRevision | null {
  const r = record(raw);
  if (!r || typeof r.id !== "string" || typeof r.entry !== "string") return null;
  const profile = record(r.profile);
  return {
    id: r.id, entry: r.entry, at: typeof r.at === "number" ? r.at : 0, summary: text(r.summary) ?? "",
    surfaces: Array.isArray(r.surfaces) ? r.surfaces.filter((s): s is string => typeof s === "string") : [],
    diff: Array.isArray(r.diff) ? r.diff.map(row).filter((x): x is AssistantDiffRow => x !== null) : [],
    truncated: r.truncated === true, undone: r.undone === true,
    ...(profile ? { profile: { kind: (text(profile.kind) ?? "none") as NonNullable<AssistantRevision["profile"]>["kind"], ...(text(profile.name) ? { name: text(profile.name) } : {}), ...(text(profile.failed) ? { failed: text(profile.failed) } : {}), ...(text(profile.reason) ? { reason: text(profile.reason) } : {}) } } : {}),
  };
}
function target(raw: unknown): AssistantTarget | null {
  const t = record(raw);
  if (t?.kind === "active") return { kind: "active" };
  if (t?.kind === "new_profile" && typeof t.name === "string") return { kind: "new_profile", name: t.name };
  if (t?.kind === "saved_profile" && typeof t.name === "string" && typeof t.replace === "boolean") return { kind: "saved_profile", name: t.name, replace: t.replace };
  return null;
}
function preview(raw: unknown): AssistantPreview | null {
  const p = record(raw), t = target(p?.target), selected = models(p?.models), automation = models(p?.automationModels);
  if (!p || typeof p.id !== "string" || typeof p.goal !== "string" || !GOALS.has(p.goal) || !t || !selected || !automation ||
      !(p.activeProfile === null || typeof p.activeProfile === "string") || (p.reference !== "present" && p.reference !== "absent") ||
      !Array.isArray(p.sections) || !record(p.work) || !Array.isArray(p.reasons) || !p.reasons.every(x => typeof x === "string") || !("coordinator" in p)) return null;
  for (const raw of p.sections) {
    const s = record(raw), a = record(s?.active), i = record(s?.infinity);
    if (!s || typeof s.section !== "string" || !["global_only_not_saved", "preserved", "unchanged", "changed"].includes(String(s.disposition)) ||
        !a || typeof a.count !== "number" || !Array.isArray(a.diff) || !a.diff.every(x => row(x) !== null) ||
        !("slots" in a) || !i || typeof i.status !== "string") return null;
  }
  for (const raw of Object.values(record(p.work)!)) {
    const w = record(raw), primary = record(w?.primary), backup = record(w?.backup);
    if (!w || !primary || !backup || typeof primary.engine !== "string" || typeof primary.model !== "string" ||
        typeof backup.engine !== "string" || typeof backup.model !== "string" || typeof w.reason !== "string" || typeof w.backupCondition !== "string") return null;
  }
  return { id: p.id, goal: p.goal as AssistantGoalId, models: selected, automationModels: automation, target: t,
    activeProfile: p.activeProfile as string | null, reference: p.reference, sections: p.sections as AssistantPreview["sections"],
    work: p.work as AssistantPreview["work"], coordinator: p.coordinator as AssistantPreview["coordinator"], reasons: p.reasons as string[] };
}
/** Parse the committed modelCleanupHistory from config.read, not a pending proposal. */
export function cleanupHistory(raw: unknown): ModelCleanupNotice[] | null {
  if (raw === undefined) return [];
  if (!Array.isArray(raw)) return null;
  const result: ModelCleanupNotice[] = [];
  for (const item of raw) {
    const n = record(item);
    if (!n || typeof n.id !== "string" || !Array.isArray(n.models)) return null;
    const rows: ModelCleanupNotice["models"] = [];
    for (const item of n.models) {
      const m = record(item);
      if (!m || typeof m.engine !== "string" || typeof m.model !== "string" || !Number.isSafeInteger(m.count) || (m.count as number) < 0 ||
          typeof m.active !== "boolean" || !Array.isArray(m.profiles) || !m.profiles.every(x => typeof x === "string")) return null;
      rows.push({ engine: m.engine, model: m.model, count: m.count as number, active: m.active, profiles: m.profiles as string[] });
    }
    result.push({ id: n.id, models: rows });
  }
  return result;
}
/** The chat the machine answered, or null when it is not one. Only the named fields are kept. */
export function assistantChat(raw: unknown): AssistantChat | null {
  const c = record(raw);
  if (!c || !Array.isArray(c.entries) || !Array.isArray(c.revisions)) return null;
  const t = target(c.target), pending = c.preview == null ? null : preview(c.preview), automation = c.automationModels == null ? [] : models(c.automationModels);
  if (!t || !automation || (c.preview != null && !pending)) return null;
  const goals = Array.isArray(c.goals) ? c.goals.flatMap(g => { const x = record(g); return x && typeof x.id === "string" && GOALS.has(x.id) && typeof x.label === "string" ? [{ id: x.id as AssistantGoalId, label: x.label }] : []; }) : [];
  return {
    strategy: typeof c.strategy === "string" && GOALS.has(c.strategy) ? c.strategy as AssistantGoalId : null,
    models: models(c.models),
    target: t, automationModels: automation, preview: pending,
    entries: c.entries.map(entry).filter((e): e is AssistantEntry => e !== null),
    revisions: c.revisions.map(revision).filter((r): r is AssistantRevision => r !== null),
    goals,
  };
}

/**
 * The settings assistant over `machine.call` `settings.assistant`. It is machine-level: no project id is ever sent. A lost
 * reply is just no answer yet; `refresh` runs after the machine's settings may have changed (a finished reply that applied
 * something, an undo) so every Settings page shows what the assistant did.
 */
export function createSettingsAssistantPort(call: (params: Record<string, unknown>) => Promise<MachineReply>, refresh: () => Promise<void>, readCleanup: () => Promise<unknown> = async () => { throw new Error("unavailable"); }): SettingsAssistantPort {
  const ask = (params: Record<string, unknown>): Promise<MachineReply> => call(params).catch(() => ({ ok: false, code: "unknown", message: "The machine did not answer." }));
  const refused = (reply: MachineReply) => ({ ok: false as const, code: reply?.code ?? "unknown", message: reply?.message ?? "The machine did not answer." });
  const started = async (params: Record<string, unknown>) => {
    const reply = await ask(params);
    const e = reply?.ok === true ? entry(reply.result?.entry) : null, chat = reply?.ok === true ? assistantChat(reply.result?.chat) : null;
    return e && chat ? { ok: true as const, entry: e, chat } : refused(reply);
  };
  const refreshed = new Set<string>();
  return {
    async history() {
      const reply = await ask({ action: "history" });
      return reply?.ok === true ? assistantChat(reply.result?.chat) : null;
    },
    async start(goal, target, picked, automationModels) {
      const reply = await ask({ action: "start", goal, ...(target ? { target } : {}), ...(picked ? { models: picked } : {}), ...(automationModels ? { automationModels } : {}) });
      const p = reply?.ok === true ? preview(reply.result?.preview) : null, chat = reply?.ok === true ? assistantChat(reply.result?.chat) : null;
      return p && chat ? { ok: true, preview: p, chat } : refused(reply);
    },
    async modelChoices() {
      const reply = await ask({ action: "model_choices" });
      const raw = reply?.result?.models;
      if (reply?.ok !== true || reply.result?.auto !== true || !Array.isArray(raw)) return refused(reply);
      const choices: AssistantChoice[] = [];
      for (const item of raw) {
        const c = record(item);
        if (!c || typeof c.engine !== "string" || typeof c.id !== "string" || !(typeof c.label === "string" || c.label === null)) return refused(reply);
        choices.push({ engine: c.engine, id: c.id, label: c.label });
      }
      return { ok: true, auto: true, models: choices };
    },
    async confirm(previewId) {
      const reply = await ask({ action: "confirm", previewId });
      const applied = record(reply?.result?.applied), chat = reply?.ok === true ? assistantChat(reply.result?.chat) : null;
      if (!chat || !applied || typeof applied.changed !== "boolean") return refused(reply);
      if (applied.changed) await refresh().catch(() => undefined);
      return { ok: true, changed: applied.changed, chat };
    },
    async cleanupHistory() {
      try {
        const notices = cleanupHistory(await readCleanup());
        return notices ? { ok: true, notices } : { ok: false, code: "invalid_reply", message: "The cleanup history could not be read." };
      } catch {
        return { ok: false, code: "unavailable", message: "The cleanup history is unavailable." };
      }
    },
    send: (message, target, picked, automationModels, assistantModel) => started({ action: "send", message, ...(target ? { target } : {}), ...(picked ? { models: picked } : {}), ...(automationModels ? { automationModels } : {}), ...(assistantModel !== undefined ? { assistantModel } : {}) }),
    async poll(entryId) {
      const reply = await ask({ action: "poll", entryId });
      const e = reply?.ok === true ? entry(reply.result?.entry) : null, chat = reply?.ok === true ? assistantChat(reply.result?.chat) : null;
      if (!e || !chat) return null;
      if (e.state !== "running" && !refreshed.has(e.id)) {
        refreshed.add(e.id);
        if (chat.revisions.some(r => r.entry === e.id)) await refresh().catch(() => undefined);
      }
      return { entry: e, chat };
    },
    async undo(revisionId) {
      const reply = await ask({ action: "undo", revisionId });
      const chat = reply?.ok === true ? assistantChat(reply.result?.chat) : null, undone = record(reply?.result?.undo);
      if (!chat || undone?.revision !== revisionId) return refused(reply);
      await refresh().catch(() => undefined);
      return { ok: true, chat };
    },
    async clear() {
      const reply = await ask({ action: "clear" });
      return reply?.ok === true;
    },
  };
}
