// Foreground driver for `qualify-dev-deb.sh drive` (Dev desktop qualification of Adaptive Auto).
// It runs as the owner against the extracted Dev package's private service socket and the
// private Xvfb display. It registers one disposable Git project under CWQ_PROJECTS, drives the
// real window with XTEST input, captures screenshots into CWQ_EVIDENCE, and never prints
// credentials, settings bodies or task content beyond sanitized summaries.
//
//   node qualify-dev-auto-driver.mjs explore STEP...   no-paid: register a project and run UI steps
//   node qualify-dev-auto-driver.mjs scenario STEP...  paid: run UI steps, then one Auto task
//
// STEP is one of click:X,Y  dblclick:X,Y  key:KEYSYM  type:TEXT  shot:NAME  sleep:MS  (window-relative X,Y).
// `--expect=classified` (default) or `--expect=fallback` (the negative control) may precede the steps.
//
// A scenario mode exits 0 only when the one task of the disposable project COMPLETED and its final
// coordinator pin is the expected outcome (qualify-dev-auto-verdict.mjs). A fallback, fast-path or
// cache resolution, a failed/cancelled/blocked/pending task, a missing task and a missed deadline
// all exit 1 after the evidence (route-pins.json, verdict.json, screenshots) is written.
import { execFile } from "node:child_process";
import { createConnection } from "node:net";
import { constants as fsConstants } from "node:fs";
import { mkdir, open, opendir, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { createHash } from "node:crypto";
import { pathToFileURL } from "node:url";
import { DatabaseSync } from "node:sqlite";
import { readdirSync, statSync } from "node:fs";
import { judge, TERMINAL } from "./qualify-dev-auto-verdict.mjs";

const MAX_HEAD_BYTES = 512;
const MAX_RECORD_PREFIX = 128;
const MAX_SEGMENT_REFERENCE_BYTES = 256;
const MAX_SLOT_BYTES = MAX_RECORD_PREFIX + MAX_SEGMENT_REFERENCE_BYTES + 2;
const MAX_FOLD_ATTEMPTS = 4;
const MAX_DELTA_BYTES = 128 * 1024 * 1024;
const SEGMENT_REFERENCE_START = Buffer.from('{"task_segment":');
const ZERO_DIGEST = Buffer.alloc(32);
const utf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const PRIVATE_READ_FLAGS = fsConstants.O_RDONLY | fsConstants.O_NOFOLLOW | fsConstants.O_NONBLOCK;

function safeInteger(value, label) {
  if (!Number.isSafeInteger(value) || value < 0) throw new Error(`invalid file-state ${label}`);
  return value;
}

function digestBytes(value, label) {
  if (!Array.isArray(value) || value.length !== 32 || value.some(n => !Number.isInteger(n) || n < 0 || n > 255)) {
    throw new Error(`invalid file-state ${label}`);
  }
  return Buffer.from(value);
}

function decodeCell(cell) {
  if (cell === "null") return null;
  if (!cell || typeof cell !== "object" || Array.isArray(cell)) throw new Error("invalid file-state cell");
  const keys = Object.keys(cell);
  if (keys.length !== 1) throw new Error("invalid file-state cell");
  const [kind] = keys;
  const value = cell[kind];
  if (kind === "integer") {
    if (!Number.isSafeInteger(value)) throw new Error("unsafe file-state integer");
    return value;
  }
  if (kind === "text") {
    if (typeof value !== "string") throw new Error("invalid file-state text");
    return value;
  }
  if (kind === "real") return value;
  if (kind === "raw_text" || kind === "blob") {
    if (!Array.isArray(value) || value.some(n => !Number.isInteger(n) || n < 0 || n > 255)) throw new Error("invalid file-state bytes");
    return Buffer.from(value);
  }
  throw new Error("unsupported file-state cell");
}

export function applyFileStateBatch(batch, tasks, events) {
  if (!batch || typeof batch !== "object" || !Array.isArray(batch.tables) || typeof batch.snapshot !== "boolean") {
    throw new Error("invalid file-state batch");
  }
  if (batch.snapshot) {
    tasks.clear();
    events.clear();
  }
  for (const table of batch.tables) {
    if (!table || !["runtime_tasks", "runtime_events"].includes(table.name)) continue;
    const target = table.name === "runtime_tasks" ? tasks : events;
    // Core records changes by SQLite rowid. Only runtime_events.id aliases
    // that integer. The text task_id is the identity used by the verdict.
    const keyName = table.name === "runtime_tasks" ? "rowid" : "id";
    if (!Array.isArray(table.columns) || !Array.isArray(table.touched) || !Array.isArray(table.rows)) {
      throw new Error("invalid file-state table rows");
    }
    const keyIndex = table.columns.indexOf(keyName);
    if (keyIndex < 0) throw new Error("invalid file-state table key");
    const rowid = cell => {
      if (!Number.isSafeInteger(cell?.integer)) throw new Error("invalid file-state row key");
      return decodeCell(cell);
    };
    for (const key of table.touched) {
      if (!Array.isArray(key) || key.length !== 1) throw new Error("invalid file-state touched key");
      target.delete(rowid(key[0]));
    }
    for (const raw of table.rows) {
      if (!Array.isArray(raw) || raw.length !== table.columns.length) throw new Error("invalid file-state row");
      const key = rowid(raw[keyIndex]);
      if (target.has(key)) throw new Error("duplicate file-state row key");
      if (table.name === "runtime_tasks") {
        const taskId = decodeCell(raw[table.columns.indexOf("task_id")]);
        const stateIndex = table.columns.indexOf("state");
        if (typeof taskId !== "string" || !taskId || stateIndex < 0) throw new Error("invalid file-state task projection");
        target.set(key, { task_id: taskId, state: decodeCell(raw[stateIndex]) });
      } else {
        const typeIndex = table.columns.indexOf("type");
        if (typeIndex < 0) throw new Error("invalid file-state event projection");
        const type = decodeCell(raw[typeIndex]);
        if (!["NATIVE_COORDINATOR_ROUTE", "NATIVE_COORDINATOR_ESCALATED", "NATIVE_TASK_SETTINGS"].includes(type)) continue;
        const index = name => {
          const i = table.columns.indexOf(name);
          if (i < 0) throw new Error("invalid file-state event projection");
          return i;
        };
        target.set(key, {
          id: key,
          task_id: decodeCell(raw[index("task_id")]),
          type,
          payload_json: decodeCell(raw[index("payload_json")]),
        });
      }
    }
  }
}

async function readExactly(file, length, position) {
  const bytes = Buffer.alloc(length);
  let at = 0;
  while (at < length) {
    const { bytesRead } = await file.read(bytes, at, length - at, position + at);
    if (bytesRead === 0) throw new Error("truncated committed file-state record");
    at += bytesRead;
  }
  return bytes;
}

function checkPrivateStat(info, label, directory = false) {
  const uid = process.getuid?.();
  const linksValid = info.nlink === 1 || (["head", "slot"].includes(label) && info.nlink === 0);
  if ((directory ? !info.isDirectory() : !info.isFile()) || (uid !== undefined && info.uid !== uid)
      || (info.mode & 0o077) !== 0 || (!directory && !linksValid)) {
    throw new Error(`unsafe file-state ${label}`);
  }
}

// Keep child lookups anchored to the checked directory even if its name moves.
const descriptorPath = file => `/proc/self/fd/${file.fd}`;

async function openGeneration(stateRoot, generation) {
  const ancestors = [];
  let directory = stateRoot;
  try {
    for (const child of ["file-state", generation]) {
      const parent = await open(directory, PRIVATE_READ_FLAGS | fsConstants.O_DIRECTORY);
      ancestors.push(parent);
      checkPrivateStat(await parent.stat(), "directory", true);
      directory = join(descriptorPath(parent), child);
    }
    return await open(directory, PRIVATE_READ_FLAGS | fsConstants.O_DIRECTORY);
  } finally {
    await Promise.all(ancestors.map(parent => parent.close()));
  }
}

async function readHead(path) {
  const file = await open(path, PRIVATE_READ_FLAGS);
  let head;
  try {
    const info = await file.stat();
    checkPrivateStat(info, "head");
    if (info.size > MAX_HEAD_BYTES) throw new Error("oversized file-state head");
    head = parsePayload(await readExactly(file, info.size, 0));
  } finally { await file.close(); }
  if (!head || typeof head !== "object" || Array.isArray(head)) throw new Error("invalid file-state head");
  const fields = Object.keys(head).sort().join(",");
  if (fields !== "digest,offset,sequence" && !(fields === "digest,offset,sequence,slots" && typeof head.slots === "boolean")) {
    throw new Error("invalid file-state head");
  }
  const parsed = {
    sequence: safeInteger(head.sequence, "head sequence"),
    offset: safeInteger(head.offset, "head offset"),
    digest: digestBytes(head.digest, "head digest"),
    slots: head.slots === true,
  };
  if (parsed.sequence === 0 || parsed.offset === 0) throw new Error("invalid file-state head");
  return parsed;
}

function digestRecord(generation, previous, sequence, payload) {
  const sequenceBytes = Buffer.alloc(8);
  sequenceBytes.writeBigUInt64BE(BigInt(sequence));
  const lengthBytes = Buffer.alloc(8);
  lengthBytes.writeBigUInt64BE(BigInt(payload.length));
  return createHash("sha256")
    .update(Buffer.from("cortex-file-state-v1\0"))
    .update(generation, "ascii")
    .update(sequenceBytes)
    .update(lengthBytes)
    .update(previous)
    .update(payload)
    .digest();
}

function parseRecordPrefix(prefix) {
  const text = prefix.toString("latin1");
  const match = /^\[(0|[1-9][0-9]*),(0|[1-9][0-9]*),"([0-9a-f]{64})",$/.exec(text);
  if (!match) throw new Error("invalid file-state record prefix");
  return {
    sequence: safeInteger(Number(match[1]), "record sequence"),
    length: safeInteger(Number(match[2]), "record length"),
    fingerprint: match[3],
  };
}

const sameCursor = (a, b) => a.sequence === b.sequence && a.offset === b.offset && a.digest.equals(b.digest);

async function readRecord(file, generation, cursor, start, limit, maxPayload) {
  if (start >= limit) throw new Error("invalid file-state record prefix");
  const bytes = await readExactly(file, Math.min(MAX_RECORD_PREFIX, limit - start), start);
  let commas = 0, prefixLength = 0;
  for (; prefixLength < bytes.length; prefixLength += 1) {
    if (bytes[prefixLength] === 0x2c && ++commas === 3) { prefixLength += 1; break; }
  }
  if (commas !== 3) throw new Error("invalid file-state record prefix");
  const position = start + prefixLength;
  const metadata = parseRecordPrefix(bytes.subarray(0, prefixLength));
  if (metadata.length === 0 || metadata.length > maxPayload || cursor.sequence + 1 !== metadata.sequence) {
    throw new Error("invalid file-state record boundary");
  }
  const end = position + metadata.length + 2;
  const offset = cursor.offset + (end - start);
  if (!Number.isSafeInteger(end) || end > limit || !Number.isSafeInteger(offset)) {
    throw new Error("file-state record exceeds committed head");
  }
  const payload = await readExactly(file, metadata.length, position);
  const suffix = await readExactly(file, 2, position + metadata.length);
  if (!suffix.equals(Buffer.from("]\n")) || payload.includes(0x0a)) throw new Error("invalid file-state record suffix");
  const fingerprint = digestRecord(generation, cursor.digest, metadata.sequence, payload).toString("hex");
  if (fingerprint !== metadata.fingerprint) throw new Error("file-state record checksum mismatch");
  return { next: { sequence: metadata.sequence, offset, digest: Buffer.from(fingerprint, "hex") }, payload };
}

async function latestSlot(generationRoot) {
  let sequence = 0;
  for await (const entry of await opendir(generationRoot)) {
    const name = entry.name;
    if (!name.startsWith("slot-") || /^slot-[0-9a-f]{64}\.next$/.test(name)) continue;
    const match = /^slot-([0-9]{20})$/.exec(name);
    if (!match) throw new Error("invalid file-state slot name");
    const value = safeInteger(Number(match[1]), "slot sequence");
    if (value === 0) throw new Error("invalid file-state slot sequence");
    sequence = Math.max(sequence, value);
  }
  return sequence;
}

async function readSlot(generationRoot, generation, cursor) {
  const name = `slot-${String(cursor.sequence + 1).padStart(20, "0")}`;
  const file = await open(join(generationRoot, name), PRIVATE_READ_FLAGS);
  try {
    const info = await file.stat();
    checkPrivateStat(info, "slot");
    if (info.size > MAX_SLOT_BYTES) throw new Error("oversized file-state slot");
    const record = await readRecord(file, generation, cursor, 0, info.size, MAX_SEGMENT_REFERENCE_BYTES);
    if (record.next.offset - cursor.offset !== info.size
        || !record.payload.subarray(0, SEGMENT_REFERENCE_START.length).equals(SEGMENT_REFERENCE_START)) {
      throw new Error("invalid file-state slot record");
    }
    return record;
  } finally { await file.close(); }
}

function parsePayload(payload) {
  try { return JSON.parse(utf8.decode(payload)); }
  catch { throw new Error("invalid file-state payload"); }
}

async function resolveTaskSegment(generationRoot, referenceBytes, segmentEnds) {
  if (referenceBytes.length > MAX_SEGMENT_REFERENCE_BYTES) {
    throw new Error("oversized file-state task segment reference");
  }
  const { task_segment: key, offset, length, sha256 } = parsePayload(referenceBytes);
  // Match the exact reference emitted by the writer, including unique fields.
  if (typeof key !== "string" || key.length !== 64 || !/^[0-9a-f]{64}$/.test(key)
      || typeof sha256 !== "string" || sha256.length !== 64 || !/^[0-9a-f]{64}$/.test(sha256)
      || !referenceBytes.equals(Buffer.from(JSON.stringify({ task_segment: key, offset, length, sha256 })))) {
    throw new Error("invalid file-state task segment reference");
  }
  const end = offset + length + 1;
  if (!Number.isSafeInteger(offset) || offset !== (segmentEnds.get(key) ?? 0)
      || !Number.isSafeInteger(length) || length < 1 || length > MAX_DELTA_BYTES
      || !Number.isSafeInteger(end)) {
    throw new Error("invalid file-state task segment boundary");
  }
  const file = await open(join(generationRoot, `task-${key}.jsonl`), PRIVATE_READ_FLAGS);
  try {
    const info = await file.stat();
    checkPrivateStat(info, "task segment");
    if (info.size < end) throw new Error("truncated committed file-state task segment");
    const bytes = await readExactly(file, length + 1, offset);
    const payload = bytes.subarray(0, length);
    if (bytes[length] !== 0x0a || payload.includes(0x0a)
        || createHash("sha256").update(payload).digest("hex") !== sha256) {
      throw new Error("invalid file-state task segment payload");
    }
    segmentEnds.set(key, end);
    return { bytes: payload, key };
  } finally { await file.close(); }
}

// Keep only the columns needed by activity::Update::validate and
// cortex_history_next(root, 0). History rows can also change in ordinary deltas.
const activityColumns = new Map([
  ["acp_host_sessions", ["rowid", "session_id", "task_id"]],
  ["workspace_executions", ["rowid", "acp_session_id", "runtime_task_id"]],
  ["host_transcript", ["id", "session_id", "seq"]],
  ["host_updates", ["rowid", "session_id", "seq"]],
]);

function trackActivity(batch, history) {
  for (const table of batch.tables) {
    const fields = activityColumns.get(table?.name);
    if (!fields) continue;
    const target = history.get(table.name);
    const indexes = fields.map(field => table.columns.indexOf(field));
    for (const key of table.touched) {
      if (key.length !== 1 || !Number.isSafeInteger(key[0]?.integer)) throw new Error("invalid activity key");
      target.delete(key[0].integer);
    }
    for (const row of table.rows) {
      const [id, session, value] = indexes.map(index => decodeCell(row[index]));
      if (!Number.isSafeInteger(id) || target.has(id) || typeof session !== "string"
          || (fields[2] === "seq" && !Number.isSafeInteger(value))) throw new Error("invalid activity row");
      target.set(id, { session, value });
    }
  }
}

function activityDelta(activity, bytes, key, history) {
  const { task_activity: task, seed, at, rows } = activity;
  const nonempty = s => typeof s === "string" && s.length > 0;
  const invalid = () => { throw new Error("invalid file-state task activity"); };
  if (!nonempty(task) || createHash("sha256").update(task).digest("hex") !== key
      || typeof seed !== "string" || seed.length !== 32 || !/^[a-f0-9]+$/i.test(seed)
      || !nonempty(at) || !Array.isArray(rows) || !rows.length || rows.length > 64) invalid();
  const sessions = new Map();
  for (const { session, value } of history.get("acp_host_sessions").values()) {
    if (value === task) sessions.set(session, -1);
  }
  for (const { session, value } of history.get("workspace_executions").values()) {
    if (value !== task) sessions.delete(session);
  }
  let id = 0;
  for (const name of ["host_transcript", "host_updates"]) {
    for (const [rowid, { session, value }] of history.get(name)) {
      if (name === "host_updates") id = Math.max(id, rowid);
      if (sessions.has(session)) sessions.set(session, Math.max(sessions.get(session), value));
    }
  }
  const updates = [];
  const canonical = rows.map(row => {
    const { session, seq, body, created } = row ?? {};
    if (!nonempty(session) || !Number.isSafeInteger(seq) || seq !== sessions.get(session) + 1
        || !nonempty(body) || !nonempty(created) || !Number.isSafeInteger(++id)) invalid();
    try { JSON.parse(body); } catch { invalid(); }
    sessions.set(session, seq);
    updates.push([{ integer: id }, { text: session }, { integer: seq }, { text: body }, { text: created }]);
    return { session, seq, body, created };
  });
  // Match the exact Rust writer, rejecting extra and duplicate fields.
  if (!bytes.equals(Buffer.from(JSON.stringify({ task_activity: task, seed, at, rows: canonical })))) invalid();
  return { snapshot: false, tables: [{
    name: "host_updates", columns: ["rowid", "session_id", "seq", "update_json", "created_at"],
    touched: [], rows: updates,
  }] };
}

function copyProjection(projection) {
  return {
    cursor: projection?.cursor ?? { sequence: 0, offset: 0, digest: ZERO_DIGEST },
    tasks: new Map(projection?.tasks),
    events: new Map(projection?.events),
    segmentEnds: new Map(projection?.segmentEnds),
    history: new Map([...activityColumns.keys()].map(name => [name, new Map(projection?.history.get(name))])),
  };
}

async function applyRecord(generationRoot, projection, { next, payload }, previousTail, slot = false) {
  const { tasks, events, segmentEnds, history } = projection;
  const snapshot = next.sequence === 1;
  const { bytes, key } = !snapshot && payload.subarray(0, SEGMENT_REFERENCE_START.length).equals(SEGMENT_REFERENCE_START)
    ? await resolveTaskSegment(generationRoot, payload, segmentEnds)
    : { bytes: payload };
  const parsed = parsePayload(bytes);
  const activity = parsed && Object.hasOwn(parsed, "task_activity");
  if (slot && !activity) throw new Error("invalid file-state slot activity");
  const batch = activity ? activityDelta(parsed, bytes, key, history) : parsed;
  if (batch?.snapshot !== snapshot) throw new Error("invalid file-state snapshot position");
  if (next.sequence === previousTail?.sequence && !sameCursor(next, previousTail)) {
    throw new Error("file-state committed tail changed");
  }
  applyFileStateBatch(batch, tasks, events);
  trackActivity(batch, history);
  projection.cursor = next;
}

async function readGeneration(generationRoot, generation, head, checkpoint, previousTail) {
  const folded = copyProjection(checkpoint);
  const log = await open(join(generationRoot, "transactions.jsonl"), PRIVATE_READ_FLAGS);
  try {
    const info = await log.stat();
    checkPrivateStat(info, "transaction log");
    if (info.size < head.offset || folded.cursor.offset > head.offset) throw new Error("invalid file-state committed range");
    while (folded.cursor.offset < head.offset) {
      const { cursor } = folded;
      const maxPayload = cursor.sequence === 0 ? Infinity : MAX_DELTA_BYTES;
      const record = await readRecord(log, generation, cursor, cursor.offset, head.offset, maxPayload);
      if (record.next.sequence > head.sequence) throw new Error("file-state record exceeds committed head");
      await applyRecord(generationRoot, folded, record, previousTail);
    }
  } finally { await log.close(); }
  if (!sameCursor(folded.cursor, head)) throw new Error("file-state head verification failed");

  const slot = await latestSlot(generationRoot);
  if (!head.slots && slot !== 0) throw new Error("file-state slots require an enabled head");
  const last = Math.max(head.sequence, slot);
  if (last < (previousTail?.sequence ?? 0)) throw new Error("file-state committed tail regressed");
  const projection = last === head.sequence ? folded : copyProjection(folded);
  while (projection.cursor.sequence < last) {
    const record = await readSlot(generationRoot, generation, projection.cursor);
    await applyRecord(generationRoot, projection, record, previousTail, true);
  }
  return { folded, projection };
}

export class FileStateReader {
  constructor(stateRoot) {
    this.stateRoot = stateRoot;
    this.generation = null;
    this.folded = null;
    Object.assign(this, copyProjection());
  }

  async read(generation) {
    if (typeof generation !== "string" || generation.length !== 32 || !/^[0-9a-f]{32}$/.test(generation)) {
      throw new Error("invalid file-state generation");
    }
    const sameGeneration = this.generation === generation;
    const checkpoint = sameGeneration ? this.folded : null;
    const previousTail = sameGeneration ? this.cursor : null;
    const generationDirectory = await openGeneration(this.stateRoot, generation);
    try {
      checkPrivateStat(await generationDirectory.stat(), "generation directory", true);
      const generationRoot = descriptorPath(generationDirectory);
      const headPath = join(generationRoot, "head");
      for (let attempt = 0; attempt < MAX_FOLD_ATTEMPTS; attempt += 1) {
        const head = await readHead(headPath);
        let result, failure;
        try {
          result = await readGeneration(generationRoot, generation, head, checkpoint, previousTail);
        } catch (error) { failure = error; }
        // A fold can unlink any listed slot after replacing the physical head.
        // Validate that both the prefix and the slot listing used the same head.
        const current = await readHead(headPath);
        if (!sameCursor(head, current) || head.slots !== current.slots) continue;
        if (failure) throw failure;
        this.generation = generation;
        this.folded = result.folded;
        Object.assign(this, result.projection);
        return {
          tasks: [...this.tasks.values()].map(({ task_id, state }) => ({ task_id, state })),
          events: [...this.events.values()].sort((a, b) => a.id - b.id),
        };
      }
      throw new Error("file-state head changed during read");
    } finally { await generationDirectory.close(); }
  }
}

async function main() {
const run = promisify(execFile);
const env = process.env;
const need = name => { if (!env[name]) throw new Error(`missing ${name}`); return env[name]; };
const projectsRoot = need("CWQ_PROJECTS");
const socketPath = need("CWQ_SOCKET");
const window = need("CWQ_WINDOW");
const evidence = need("CWQ_EVIDENCE");
const state = need("CWQ_STATE");
const display = need("DISPLAY");
const [mode, ...rest] = process.argv.slice(2);
const expectArg = rest.find(a => a.startsWith("--expect="));
const expect = expectArg ? expectArg.slice("--expect=".length) : "classified";
const allSteps = rest.filter(a => !a.startsWith("--expect="));
// STEPs after a lone `--` run once the observed task has finished (scenario modes only).
const split = allSteps.indexOf("--");
const steps = split < 0 ? allSteps : allSteps.slice(0, split);
const afterSteps = split < 0 ? [] : allSteps.slice(split + 1);
const log = line => console.log(line);

function rpc(method, params, timeoutMs = 30000) {
  return new Promise((ok, fail) => {
    const socket = createConnection(socketPath);
    let data = Buffer.alloc(0);
    const timer = setTimeout(() => { socket.destroy(); fail(new Error(`rpc timeout ${method}`)); }, timeoutMs);
    socket.on("error", error => { clearTimeout(timer); fail(error); });
    socket.on("connect", () => {
      const body = Buffer.from(JSON.stringify({ jsonrpc: "2.0", id: "drv", method, params }));
      const header = Buffer.alloc(4);
      header.writeUInt32BE(body.length);
      socket.write(Buffer.concat([header, body]));
    });
    socket.on("data", chunk => {
      data = Buffer.concat([data, chunk]);
      if (data.length < 4 || data.length < data.readUInt32BE(0) + 4) return;
      clearTimeout(timer);
      socket.destroy();
      const reply = JSON.parse(data.subarray(4, 4 + data.readUInt32BE(0)));
      if (reply.error) fail(new Error(`rpc refused ${method}: ${reply.error.message}`)); else ok(reply.result);
    });
  });
}

const x = (...args) => run("xdotool", args, { timeout: 20000 });
async function shot(name) {
  const file = join(evidence, `${name}.png`);
  await run("ffmpeg", ["-nostdin", "-v", "error", "-y", "-f", "x11grab", "-i", display, "-frames:v", "1", "-update", "1", file],
    { timeout: 20000 });
  log(`screenshot ${name}.png`);
}
async function step(spec) {
  const at = spec.indexOf(":");
  const [kind, arg] = at < 0 ? [spec, ""] : [spec.slice(0, at), spec.slice(at + 1)];
  if (kind === "click" || kind === "dblclick") {
    const [px, py] = arg.split(",").map(Number);
    await x("mousemove", "--window", window, String(px), String(py));
    await delay(150);
    await x("click", ...(kind === "dblclick" ? ["--repeat", "2", "--delay", "80"] : []), "1");
    await delay(700);
  } else if (kind === "key") {
    await x("key", arg);
    await delay(500);
  } else if (kind === "type") {
    await x("type", "--delay", "40", arg.replaceAll("_", " ").replaceAll("@PROJECTS@", projectsRoot));
    await delay(400);
  } else if (kind === "shot") {
    await shot(arg);
  } else if (kind === "sleep") {
    await delay(Number(arg));
  } else throw new Error(`unknown step ${kind}`);
}

async function registerProject(viaWindow) {
  const root = join(projectsRoot, "adaptive-auto");
  await mkdir(root, { recursive: true, mode: 0o700 });
  const git = (...args) => run("git", ["-c", "user.name=Qualification", "-c", "user.email=qualification@example.invalid", ...args], { cwd: root });
  await git("init", "-q", "-b", "main");
  await writeFile(join(root, "README.md"), "# Adaptive Auto qualification\n\nA disposable project.\n");
  await git("add", "README.md");
  await git("commit", "-q", "-m", "Initial commit");
  // The window registers the folder itself when the steps do (`-ui` modes): its capability list is read
  // when a project is added through it, which a registration made behind its back does not trigger.
  if (viaWindow) return null;
  const project = await rpc("projects.register", { root, displayName: "Adaptive Auto qualification" });
  await rpc("projects.activate", { projectId: project.projectId });
  for (let i = 0; i < 300; i++) {
    if ((await rpc("projects.status", { projectId: project.projectId })).ready) { log("project ready"); return project.projectId; }
    await delay(100);
  }
  throw new Error("project did not activate");
}

function storePath() {
  const found = [];
  const walk = dir => {
    for (const name of readdirSync(dir)) {
      const path = join(dir, name);
      const info = statSync(path);
      if (info.isDirectory()) walk(path); else if (name === "cortex.sqlite3") found.push(path);
    }
  };
  walk(state);
  if (found.length !== 1) throw new Error(`expected one project store, found ${found.length}`);
  return found[0];
}

async function scenario(projectId) {
  // The task was created and started through the rendered window by the UI steps; observe it here.
  void projectId;
  const began = Date.now();
  const deadline = began + 20 * 60_000;
  const database = storePath();
  const fileState = new FileStateReader(dirname(database));
  let tasks = [], events = [], routes = 0, done = false, taskState = "unknown", shots = 0, readFailed = false;
  while (Date.now() < deadline) {
    await delay(5000);
    let db;
    try {
      db = new DatabaseSync(database, { readOnly: true });
      const version = db.prepare("PRAGMA user_version").get().user_version;
      if (version === 13) {
        // Format 13 keeps only its generation selector in SQLite. Read the committed
        // file-state prefix and verify every record in the new range before using it.
        const selected = db.prepare("SELECT generation FROM file_state_marker WHERE singleton=1").get();
        if (!selected?.generation) throw new Error("missing selected file-state generation");
        const snapshot = await fileState.read(selected.generation);
        tasks = snapshot.tasks;
        events = snapshot.events
          .filter(row => ["NATIVE_COORDINATOR_ROUTE", "NATIVE_COORDINATOR_ESCALATED", "NATIVE_TASK_SETTINGS"].includes(row.type))
          .map(row => ({ id: row.id, task_id: row.task_id, type: row.type, payload: JSON.parse(row.payload_json) }));
      } else if (version === 12 || version === 14) {
        // Formats 12 and 14 keep runtime tasks and events in compact SQLite tables; format 14 history
        // (host_transcript/host_updates) needs the Core index and is not read here.
        tasks = db.prepare("SELECT task_id, state FROM runtime_tasks ORDER BY created_at").all();
        // Route pins and task settings only: route metadata and the resolution with its reason, no credentials or task text.
        events = db.prepare("SELECT id, task_id, type, payload_json FROM runtime_events WHERE type IN ('NATIVE_COORDINATOR_ROUTE','NATIVE_COORDINATOR_ESCALATED','NATIVE_TASK_SETTINGS') ORDER BY id").all()
          .map(row => ({ id: row.id, task_id: row.task_id, type: row.type, payload: JSON.parse(row.payload_json) }));
      } else {
        throw new Error("unsupported store format for scenario observation");
      }
      routes = events.filter(e => e.type === "NATIVE_COORDINATOR_ROUTE").length;
      taskState = tasks.length === 1 ? tasks[0].state : tasks.length === 0 ? "none" : "several";
      done = tasks.length === 1 && TERMINAL.includes(taskState);
      readFailed = false;
    } catch (error) { readFailed = true; log(`store read: ${error.code ?? "error"}`); } finally { db?.close(); }
    if (taskState === "none" && Date.now() - began > 120_000) {
      await shot("task-never-started");
      throw new Error("no task was created by the Start control within two minutes");
    }
    shots += 1;
    if (shots % 6 === 0 || done) await shot(`task-observe-${String(shots).padStart(3, "0")}-${taskState.toLowerCase()}-pins${routes}`);
    if (done) break;
  }
  // A route pin holds route metadata only (route id, parameters, the resolution and its reason): no credentials.
  const pins = events.filter(e => e.type === "NATIVE_COORDINATOR_ROUTE" && tasks.length === 1 && e.task_id === tasks[0].task_id).map(e => e.payload);
  // Runtime moves (escalation / availability fallback) carry the new pin and a bounded reason; the verdict judges the final route in event order.
  const moves = events.filter(e => e.type === "NATIVE_COORDINATOR_ESCALATED" && tasks.length === 1 && e.task_id === tasks[0].task_id)
    .map(e => ({ id: e.id, kind: e.payload?.kind, trigger: e.payload?.trigger, pin: e.payload?.pin, from: e.payload?.from, to: e.payload?.to }));
  await writeFile(join(evidence, "route-pins.json"), JSON.stringify({ done, taskState, pins, moves }, null, 2));
  const verdict = judge({ expect, timedOut: !done || readFailed, tasks, events });
  await writeFile(join(evidence, "verdict.json"), JSON.stringify(verdict, null, 2));
  log(`route pins: ${routes}, task state: ${taskState}`);
  log(`verdict: ${verdict.pass ? "PASS" : "FAIL"} expect=${verdict.expect} outcome=${verdict.outcome}`);
  for (const reason of verdict.failures) log(`  - ${reason}`);
  return verdict;
}

if (!["explore", "scenario", "explore-ui", "scenario-ui"].includes(mode)) throw new Error("mode must be explore, scenario, explore-ui or scenario-ui");
if (!["classified", "fallback"].includes(expect)) throw new Error("--expect must be classified or fallback");
const projectId = await registerProject(mode.endsWith("-ui"));
await delay(3000);
await shot("00-after-register");
for (const spec of steps) await step(spec);
let verdict = null;
if (mode.startsWith("scenario")) {
  verdict = await scenario(projectId);
  for (const spec of afterSteps) await step(spec);
}
await shot("99-final");
log("driver done");
// The paid scenario is only a pass when the observed journey matches the expected outcome.
if (verdict && !verdict.pass) process.exitCode = 1;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main();
