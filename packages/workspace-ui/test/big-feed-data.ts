// A scripted native service holding one very large task, shaped like the largest real stores (counts and kinds of rows only,
// never their text): thousands of visible assistant messages with Markdown and code, tens of thousands of tool rows that the
// conversation folds into one line per turn (each call is two wire rows with one call id), an owner message now and then, and
// 165 workers. History reads behave like the core's `history.tail` / `history.page` (see conversation-earlier.test.tsx).
// Used by the rendered gate (big-feed-fixture.tsx, big-feed.driver.mjs) and the unit tests.
import { emptyConfig, LOCAL_MACHINE_ID } from "@cortex/workspace-domain";
import type { Worker } from "@cortex/workspace-domain";
import { STEP_PREFIX } from "../src/tool-names";
import { capabilitiesWire, scriptedTransport, wireTask } from "./support";

/** A worker's report as the real ones read: headings, bullets full of code spans and links, a wide table, a fenced block. */
export function reportMarkdown(characters: number): string {
  const out: string[] = ["# Native worker report", "", "Summary of the work with `code spans`, [links](https://example.com/a) and **emphasis**.", ""];
  for (let i = 0; out.join("\n").length < characters; i++) {
    out.push(`## Section ${i}`, "",
      ...Array.from({ length: 6 }, (_, k) => `- \`src/module${i}/file${k}.ts\` calls \`runStep(${k})\` and [records](https://example.com/${i}/${k}) \`status=${k}\` with \`retry\` and \`limit\``), "",
      "| Check | Command | Result | Notes | Duration | Owner | Retries | Artifact | Log |", "| --- | --- | --- | --- | --- | --- | --- | --- | --- |",
      ...Array.from({ length: 4 }, (_, k) => `| check ${k} | \`cargo test -p crate${k} --locked --offline\` | passed | no notes recorded for this run | ${k}.2 s | worker-${k} | 0 | target/debug/artifact-${i}-${k}.json | logs/section-${i}/check-${k}.log |`), "",
      "```ts", `export function section${i}(input: string) {`, "  return input.split(\",\").map(p => p.trim());", "}", "```", "");
  }
  return out.join("\n");
}

export type BigOptions = { reportSize?: number; turns?: number; toolsPerTurn?: number; workers?: number; workerNotes?: number; seed?: number };

const TOOLS: [string, string, string][] = [
  ["Read", "read", "src/components/Panel.tsx"], ["Search", "search", "useMemo"], ["Edit", "edit", "src/store/update.ts"], ["Run command", "execute", "npm test -- --run"],
  ["Read", "read", "crates/service/src/lib.rs"], ["Search", "search", "history.tail"], ["Write", "edit", "docs/notes.md"], ["Run command", "execute", "cargo check --locked"],
];
const WORDS = "the runtime records every step then verifies it against the plan before the review reads the result and the worker reports".split(" ");

function random(seed: number) { let s = seed >>> 0; return () => (s = (Math.imul(s, 1664525) + 1013904223) >>> 0) / 4294967296; }

/** A reply of 300 to 1,500 characters in the shapes models write: paragraphs, a list, sometimes a table or a fenced block. */
export function reply(i: number, rnd: () => number): string {
  const sentence = () => { const n = 8 + Math.floor(rnd() * 14); return Array.from({ length: n }, () => WORDS[Math.floor(rnd() * WORDS.length)]).join(" ") + "."; };
  const parts = [`${sentence()} **Step ${i}** is \`done\` and [linked](https://example.com/${i}).`];
  if (i % 2 === 0) parts.push(`- ${sentence()}\n- ${sentence()}\n- ${sentence()}`);
  if (i % 5 === 0) parts.push("```ts\nexport function step" + i + "(input: string) {\n  const parts = input.split(\",\");\n  return parts.map(p => p.trim()).filter(Boolean);\n}\n```");
  if (i % 7 === 0) parts.push("| Check | Result |\n| --- | --- |\n| Build | passed |\n| Tests | " + (i % 14 === 0 ? "failed" : "passed") + " |");
  parts.push(sentence());
  if (i % 3 === 0) parts.push(sentence() + " " + sentence());
  return parts.join("\n\n");
}

export function bigService(options: BigOptions = {}) {
  let { reportSize = 5000 } = options;
  const { turns = 130, toolsPerTurn = 8, workers = 165, workerNotes = 400, seed = 7 } = options;
  const rnd = random(seed);
  const rows: Record<string, unknown>[] = [];
  const at = (n: number) => new Date(Date.UTC(2026, 10, 17, 10) + n * 1000).toISOString();
  const add = (kind: string, text: string, toolStatus: string | null = null, extra: Record<string, unknown> = {}) => rows.push({
    historyId: `h${rows.length}`, sequence: String(rows.length + 1), revision: "1", kind, text, toolStatus, recordedAt: at(rows.length), availability: "available", ...extra });
  let call = 0;
  const step = (id: number, status: string, output?: string) => {
    const [title, kind, path] = TOOLS[id % TOOLS.length];
    return STEP_PREFIX + JSON.stringify({ title: `${title} ${path}`, callId: `call-${id}`, kind, path, status, ...(output ? { output } : {}) });
  };
  const turn = (i: number) => {
    if (i % 20 === 0) add("user", `Please continue with part ${i} of the plan.`);
    const reply0 = reply(i, rnd) + (i === turns - 1 ? " Details are in r_0123456789ab and, longer, in r_0123456789cd." : i % 13 === 0 ? " Details are in r_0123456789ab." : "");
    add("assistant", reply0, null, { replyTurn: (i + 1).toString(16).padStart(24, "0") });
    for (let t = 0; t < toolsPerTurn; t++) {
      const id = call++;
      add("tool", step(id, "pending"), "pending");
      add("tool", step(id, "completed", "line of output\n".repeat(40 + Math.floor(rnd() * 720))), "completed");
    }
  };
  for (let i = 0; i < turns; i++) turn(i);
  let version = 1, high = 3, turnNo = turns;
  const task = () => wireTask({ version: String(version), description: "Index the repository", executionId: "execution", phase: "execution", executionState: "running", runtimeState: "EXECUTING" });
  const envelope = (data: unknown) => ({ protocol: { major: 2, mapping: 2 }, projectId: "p", generation: "g", version: "2", highWatermark: String(high), data });
  const position = (cursor: string) => cursor.split(".").slice(2).map(Number);
  /** The service's page budget (`PAGE_BYTES`): a page ends before the row that would pass it. */
  const PAGE_BYTES = 58_000;
  const capped = (list: Record<string, unknown>[]) => { let used = 256; const out: Record<string, unknown>[] = []; for (const r of list) { used += JSON.stringify(r).length; if (used > PAGE_BYTES && out.length) break; out.push(r); } return out; };
  /** What a collapsed row reads of a tool step (the core's `compact_step`): the output and every other large field are left out and the row names itself. */
  const compactRow = (r: Record<string, unknown>) => {
    if (r.kind !== "tool" || String(r.text).length <= 600) return r;
    const { output: _output, ...rest } = JSON.parse(String(r.text).slice(STEP_PREFIX.length));
    return { ...r, text: STEP_PREFIX + JSON.stringify({ ...rest, lazy: true, rowSeq: Number(r.sequence) }) };
  };
  let cur: Record<string, unknown>[] = rows;
  const forward = (p: { cursor: string | null; limit: number }) => {
    const last = cur.length - 1;
    let after = -1, top = last;
    if (p.cursor?.startsWith("nt1.")) [after] = position(p.cursor);
    else if (p.cursor) [top, after] = position(p.cursor);
    const items = capped(cur.slice(after + 1, top + 1).slice(0, p.limit));
    const consumed = after + items.length, next = consumed < top ? `nh.${p.limit}.${top}.${consumed}` : null;
    return { items, nextCursor: next, highWatermark: String(top + 1), tailCursor: `nt1.${p.limit}.${next ? consumed : top}` };
  };
  const joins = (held: Record<string, unknown>, next: Record<string, unknown>) => held.kind === "assistant" && next.kind === "assistant" && held.replyTurn === next.replyTurn;
  const tail = (p: { cursor: string | null; limit: number }) => {
    const before = p.cursor ? position(p.cursor)[0] + Number(p.cursor.startsWith("nt1.")) : cur.length;
    const kept: Record<string, unknown>[] = [];
    let units = 0, consumed = before, used = 256;
    for (let i = before - 1; i >= 0; i--) {
      const row = cur[i];
      const later = kept.at(-1), continues = later !== undefined && joins(row, later);
      if (!continues && units >= p.limit) break;
      used += JSON.stringify(row).length;
      if (!continues && used > PAGE_BYTES && kept.length) break;
      if (!continues) units++;
      kept.push(row);
      consumed = i;
    }
    const items = kept.reverse().map(r => ({ ...r }));
    return { items, nextCursor: null, highWatermark: String(cur.length), ...(consumed > 0 ? { prevCursor: `np1.${p.limit}.${consumed}` } : {}), tailCursor: `nt1.${p.limit}.${before - 1}` };
  };
  const earlier = (p: { cursor: string | null; limit: number }) => {
    const before = p.cursor ? position(p.cursor)[0] + Number(p.cursor.startsWith("nt1.")) : cur.length;
    let from = Math.max(0, before - p.limit), used = 256;
    for (let i = before - 1; i >= from; i--) { used += JSON.stringify(cur[i]).length; if (used > PAGE_BYTES && i < before - 1) { from = i + 1; break; } }
    return { items: cur.slice(from, before), nextCursor: null, highWatermark: String(cur.length), ...(from > 0 ? { prevCursor: `np1.${p.limit}.${from}` } : {}), tailCursor: `nt1.${p.limit}.${before - 1}` };
  };
  const bytes = { sent: 0, reads: 0, steps: 0 };
  const team: Worker[] = Array.from({ length: workers }, (_, i): Worker => ({
    id: `w${i}`, taskId: "task-1", executionId: `execution-${i}`, role: i % 3 === 0 ? "frontend-dev" : "backend-dev", status: i % 9 === 0 ? "working" : i % 11 === 0 ? "failed" : "completed",
    lane: "execution", goal: `Part ${i} of the plan`, now: i % 9 === 0 ? "Running the focused tests" : null, waitsFor: null, scope: [], route: null, attempt: { n: 1, of: 1 },
    elapsedMs: 60_000 + i, runningSince: null, context: null, usage: null, result: i % 9 === 0 ? null : { summary: `Part ${i} done`, checks: [], reportId: `r${i}` },
    activity: i < 3 ? Array.from({ length: workerNotes }, (_, n) => ({ sequence: n + 1, kind: n % 3 === 2 ? "tool" as const : "note" as const, text: n % 3 === 2 ? "mcp__cortex__project_read" : reply(n, rnd), at: 1_790_000_000_000 + n * 1000 })) : [],
  }));
  const s = scriptedTransport({
    "service.capabilities": () => ({ methods: ["native.query", "native.board", "machine.call"], machine: true }),
    "projects.list": () => [{ projectId: "p", displayName: "Project", canonicalRoot: "/p", activation: {} }],
    "capabilities.get": () => capabilitiesWire(["capabilities.get", "project.snapshot", "tasks.create", "tasks.start", "decisions.list", "decisions.answer", "history.page", "reports.read"], 11),
    "native.board": () => envelope({ type: "board", value: { items: [task()], nextCursor: null, highWatermark: String(high) } }),
    "native.query": raw => {
      const { operation, payload } = raw as { operation: string; payload: { cursor: string | null; limit: number; sequence?: string } };
      if (operation === "history.step") {
        const row = rows[Number(payload.sequence) - 1];
        const reply = envelope({ type: "history", value: { items: row ? [row] : [], nextCursor: null, highWatermark: String(rows.length) } });
        bytes.sent += JSON.stringify(reply).length; bytes.steps++;
        return reply;
      }
      const compact = operation.endsWith("Compact");
      cur = compact ? rows.map(compactRow) : rows;
      const base = operation.replace(/Compact$/, "");
      const value = base === "history.page" ? forward(payload) : base === "history.tail" ? tail(payload) : earlier(payload);
      const reply = envelope({ type: "history", value });
      bytes.sent += JSON.stringify(reply).length; bytes.reads++;
      return reply;
    },
    "decisions.list": () => ({ items: [], nextCursor: null, highWatermark: "1" }),
    "reports.read": raw => {
      // Pages of at most `limit` characters, as the service reads them: a cursor is the offset of the next one.
      const { payload } = raw as { payload?: { cursor?: string; limit?: number }; cursor?: string; limit?: number };
      const ask = (raw as { cursor?: string; limit?: number }), cursor = payload?.cursor ?? ask.cursor, limit = payload?.limit ?? ask.limit ?? 4000;
      const all = reportMarkdown(reportSize), from = cursor ? Number(cursor.slice(1)) : 0, to = Math.min(all.length, from + limit);
      return { reportId: String(((raw as { payload?: { target?: string }; target?: string }).payload ?? raw as { target?: string }).target ?? "r_0123456789ab"), title: "Native worker report", sha256: "0".repeat(64), markdown: all.slice(from, to), totalCharacters: all.length, nextCursor: to < all.length ? `c${to}` : null, partial: false };
    },
    "machine.call": raw => {
      const { op } = raw as { op: string };
      if (op === "overview") return { ok: true, result: { name: "This machine" } };
      if (op === "config.read") return { ok: true, result: { config: emptyConfig(), connections: [], tokens: {} } };
      if (op === "project.config.read") return { ok: true, result: { value: {}, tokens: {} } };
      if (op === "workers") return { ok: true, result: team };
      return { ok: true, result: op === "repo.snapshot" ? null : { tasks: {}, sprints: [] } };
    },
  }, { compact: true });
  /** One live step as a working task writes it: a tool call starts, or (every third) its reply grows by a new message. */
  let liveTick = 0;
  const live = () => {
    const tick = liveTick++;
    if (tick % 3 === 0) { turnNo++; add("assistant", reply(turnNo, rnd) + " Details are in r_0123456789ab and, longer, in r_0123456789cd.", null, { replyTurn: (turnNo + 1).toString(16).padStart(24, "0") }); }
    const id = call++;
    add("tool", step(id, "pending"), "pending");
    add("tool", step(id, "completed", "line of output\n".repeat(30)), "completed");
    const base = version, from = high + 1;
    version++; high++;
    s.send({ type: "native_delta", projectId: "p", batch: { generation: "g", streamKey: { scope: "project", project_id: "p" }, fromSequence: String(from), throughSequence: String(high),
      changes: [{ kind: "task", id: "task-1", baseVersion: String(base), newVersion: String(version), operation: { type: "upsert", data: { kind: "task_projection", data: task() } } }] } } as never);
  };
  return { s, rows, live, bytes, setReport: (n: number) => { reportSize = n; }, route: `/m/${LOCAL_MACHINE_ID}/t/task-1`, team };
}
