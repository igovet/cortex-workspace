import type { AssistantChat, AssistantDiffRow, AssistantEntry, AssistantGoalId, AssistantModel, AssistantRevision, AssistantTarget, SettingsAssistantPort } from "@cortex/workspace-domain";
import { sideChatEntry, type MachineReply } from "./side-chat";

const GOALS = new Set<string>(["saving", "balanced", "quality"]);
const text = (v: unknown) => typeof v === "string" ? v : undefined;
const record = (v: unknown): Record<string, unknown> | null => typeof v === "object" && v !== null && !Array.isArray(v) ? v as Record<string, unknown> : null;

function models(raw: unknown): AssistantModel[] | null {
  if (!Array.isArray(raw)) return null;
  return raw.flatMap(m => { const x = record(m); return x && typeof x.engine === "string" && typeof x.id === "string" ? [{ engine: x.engine, id: x.id }] : []; });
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
/** The chat the machine answered, or null when it is not one. Only the named fields are kept. */
export function assistantChat(raw: unknown): AssistantChat | null {
  const c = record(raw);
  if (!c || !Array.isArray(c.entries) || !Array.isArray(c.revisions)) return null;
  const target = record(c.target);
  const goals = Array.isArray(c.goals) ? c.goals.flatMap(g => { const x = record(g); return x && typeof x.id === "string" && GOALS.has(x.id) && typeof x.label === "string" ? [{ id: x.id as AssistantGoalId, label: x.label }] : []; }) : [];
  return {
    strategy: typeof c.strategy === "string" && GOALS.has(c.strategy) ? c.strategy as AssistantGoalId : null,
    models: models(c.models),
    target: target?.kind === "new_profile" && typeof target.name === "string" ? { kind: "new_profile", name: target.name } : { kind: "active" },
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
export function createSettingsAssistantPort(call: (params: Record<string, unknown>) => Promise<MachineReply>, refresh: () => Promise<void>): SettingsAssistantPort {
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
    start: (goal, target?: AssistantTarget, picked?: AssistantModel[]) => started({ action: "start", goal, ...(target ? { target } : {}), ...(picked ? { models: picked } : {}) }),
    send: (message, target?: AssistantTarget, picked?: AssistantModel[]) => started({ action: "send", message, ...(target ? { target } : {}), ...(picked ? { models: picked } : {}) }),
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
      const chat = reply?.ok === true ? assistantChat(reply.result?.chat) : null;
      if (!chat) return refused(reply);
      await refresh().catch(() => undefined);
      return { ok: true, chat };
    },
    async clear() {
      const reply = await ask({ action: "clear" });
      return reply?.ok === true;
    },
  };
}
