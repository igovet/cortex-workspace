import { presentToolSemantics } from "@cortex/workspace-domain/tool-presentation";
import type { DisplayStep } from "./tool-names";

type Fields = Record<string, unknown>;
const fields = (v: unknown): Fields => v && typeof v === "object" && !Array.isArray(v) ? v as Fields : {};
const string = (v: unknown) => typeof v === "string" && v.trim() ? v : undefined;
const list = (v: unknown): unknown[] => Array.isArray(v) ? v : [];
function first(source: Fields, ...keys: string[]) {
  return keys.map(k => string(source[k])).find(v => v !== undefined);
}

export function structuredText(text?: string) {
  const clean = text?.trim().replace(/^```(?:json)?\s*\n([\s\S]*?)\n?```$/i, "$1");
  if (!clean || !/^[{[]/.test(clean)) return undefined;
  try { return { value: JSON.parse(clean) as unknown }; }
  catch { return { value: undefined }; } // Clipped JSON still belongs behind the recorded-data control.
}

export const isBatch = (title = "") => /^(?:mcp__cortex__|mcp\.cortex\.|cortex\.)?read[ _]batch$/i.test(title);

export function toolTarget(input?: string) {
  const args = fields(structuredText(input)?.value);
  return first(args, "file_path", "path", "query", "pattern", "report_id", "draft_id", "skill", "source_ref", "large_output_id", "tool_call_ref", "node_key", "task_id", "url", "kind", "name");
}

export type BatchMember = { action: string; target?: string; path?: string; reportId?: string; outcome: string; failed: boolean };
function batchOutcome(item: Fields) {
  const result = fields(item.result);
  const more = ["next_cursor", "next_offset", "next_column", "next_answered_after"].some(k => typeof result[k] === "string" || typeof result[k] === "number");
  switch (item.status) {
    case "ok": return more ? "More pages" : "Returned";
    case "paged": return "More pages";
    case "image_deferred": return "Read image separately";
    case "deferred": return item.reason === "image_requires_individual_read" ? "Read image separately" : "Deferred";
    case "error": return first(fields(item.error), "code")?.replaceAll("_", " ") || "Failed";
    case "not_run": return "Did not run";
    default: return "Result unknown";
  }
}

/** Current receipts name both the member and the tool. A missing, conflicting or duplicate identity cannot settle a requested read. */
export function batchMembers(step: Pick<DisplayStep, "batchResults" | "input" | "output" | "failure">): BatchMember[] {
  const request = fields(structuredText(step.input)?.value);
  const response = fields(structuredText(step.output)?.value);
  const calls = list(request.calls ?? request.items).slice(0, 8).map(fields);
  const results = (step.batchResults ?? list(response.results)).slice(0, 8).map(fields);
  const entry = (call: Fields, result: Fields): BatchMember => {
    const tool = string(call.tool) ?? string(result.tool);
    const args = fields(call.arguments ?? call);
    const path = first(args, "path", "file_path");
    const target = path ?? first(args, "report_id", "report_ref", "draft_id", "source_ref", "skill", "large_output_id", "tool_call_ref", "name", "kind", "query") ?? string(call.id) ?? string(result.id);
    return {
      action: tool ? presentToolSemantics({ name: tool }).action : "Read",
      target, reportId: first(args, "report_id", "report_ref"), path: tool === "project_read" ? path : undefined, outcome: step.failure?.startsWith("No reads ran.") ? "Did not run" : batchOutcome(result),
      failed: result.status === "error",
    };
  };
  if (!calls.length) return results.map(r => entry({}, r));
  return calls.map(call => {
    const matching = results.filter(r => r.id === call.id && r.tool === call.tool);
    const uniqueId = string(call.id) && calls.filter(r => r.id === call.id).length === 1 && results.filter(r => r.id === call.id).length === 1;
    return entry(call, uniqueId && matching.length === 1 ? matching[0] : {});
  });
}

const factLabels: Record<string, string> = {
  status: "Status", state: "State", outcome: "Outcome", verdict: "Verdict", summary: "Summary", message: "Message",
  code: "Code", reason: "Reason", exit_code: "Exit code", count: "Count", total: "Total", path: "Path", report_id: "Report",
  draft_id: "Draft", source_ref: "Source", title: "Title", complete: "Complete", truncated: "Truncated",
  matches: "Matches", files: "Files", results: "Results", entries: "Entries", items: "Items", reports: "Reports",
};

export function resultFacts(value: unknown): [string, string][] {
  if (Array.isArray(value)) return [["Items", String(value.length)]];
  const result = fields(value);
  return Object.entries(factLabels).flatMap(([key, label]) => {
    const fact = result[key];
    if (typeof fact === "string" && fact.trim() && !structuredText(fact)) return [[label, fact.length > 200 ? fact.slice(0, 199) + "…" : fact] as [string, string]];
    if (typeof fact === "number" || typeof fact === "boolean") return [[label, String(fact)] as [string, string]];
    return Array.isArray(fact) ? [[label, String(fact.length)] as [string, string]] : [];
  });
}

export function inputFacts(value: unknown): [string, string][] {
  const keys: Record<string, string> = {
    query: "Query", pattern: "Pattern", cwd: "Directory", offset: "Offset", limit: "Limit", kind: "Operation",
    objective: "Objective", summary: "Summary", question: "Question", mode: "Mode", model: "Model", revision: "Revision",
  };
  return Object.entries(keys).flatMap(([key, label]) => {
    const field = fields(value)[key];
    return typeof field === "number" || (typeof field === "string" && field.trim() && !structuredText(field))
      ? [[label, String(field).slice(0, 200)] as [string, string]] : [];
  });
}

export function requestedReads(input?: string): number | undefined {
  const request = fields(structuredText(input)?.value);
  const calls = request.calls ?? request.items;
  return Array.isArray(calls) && calls.length > 0 && calls.length <= 8 ? calls.length : undefined;
}

/** A recorded report argument, distinct from a string that happens to look like a reference. */
export function reportArgument(step: DisplayStep | null | undefined) {
  const args = fields(structuredText(step?.input)?.value);
  return first(args, "report_id", "report_ref") ?? (/^(?:.*[._])?read_report$/i.test(step?.title ?? "") ? step?.ref : undefined);
}
