// No-paid checks of the Adaptive Auto Dev scenario verdict: `node --test scripts/qualify-dev-auto-verdict.test.mjs`.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { appendFile, link, mkdir, mkdtemp, readFile, rename, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { judge } from "./qualify-dev-auto-verdict.mjs";
import { applyFileStateBatch, FileStateReader } from "./qualify-dev-auto-driver.mjs";

const selection = { engine: "codex-acp", model: "gpt-6.2-sol", effort: "medium", sufficient: true };
const pin = (id, over = {}, cls = {}) => ({
  id, task_id: "t1", type: "NATIVE_COORDINATOR_ROUTE",
  payload: {
    route_id: "xr_1", parameters: { thought_level: "medium" },
    resolution: {
      source: "auto", strategy: "balanced", selection,
      difficulty: { tier: "standard", target_effort: "medium" },
      classification: { origin: "llm", intent: "investigation", confidence: 0.8, reason_codes: ["single_file"], ...cls },
      ...over,
    },
  },
});
const settings = (mode = "auto") => ({ id: 1, task_id: "t1", type: "NATIVE_TASK_SETTINGS", payload: { settings: { coordinator: { mode } } } });
const done = [{ task_id: "t1", state: "COMPLETED" }];
const fallbackPin = (id, code) => pin(id, { source: "auto_fallback" }, { origin: "fallback", confidence: 0, intent: "other", reason_codes: [code] });

test("a completed task whose final pin is the classifier's passes", () => {
  const v = judge({ tasks: done, events: [settings(), pin(2, { source: "auto_provisional" }, { origin: "fallback", confidence: 0, intent: "other", reason_codes: ["classifier_unavailable"] }), pin(3)] });
  assert.deepEqual(v.failures, []);
  assert.equal(v.pass, true);
  assert.equal(v.outcome, "classified");
  assert.equal(v.pins, 2);
});

test("a fallback pin never passes the classified expectation and keeps its category", () => {
  const v = judge({ tasks: done, events: [settings(), pin(2, { source: "auto_provisional" }), fallbackPin(3, "classifier_engine_error")] });
  assert.equal(v.pass, false);
  assert.equal(v.outcome, "fallback:classifier_engine_error");
  assert.ok(v.failures.some(f => f.includes("not auto")));
});

test("the fast path and a cache hit are not classifier evidence", () => {
  for (const origin of ["fast_path", "cache"]) {
    const v = judge({ tasks: done, events: [settings(), pin(2, {}, { origin })] });
    assert.equal(v.pass, false, origin);
    assert.equal(v.outcome, origin);
  }
});

test("a pending, failed or cancelled task cannot pass, nor can a missed deadline", () => {
  for (const state of ["EXECUTING", "FAILED", "CANCELLED", "BLOCKED", "REVIEWING"]) {
    const v = judge({ tasks: [{ task_id: "t1", state }], events: [settings(), pin(2)] });
    assert.equal(v.pass, false, state);
  }
  assert.equal(judge({ tasks: done, events: [settings(), pin(2)], timedOut: true }).pass, false);
});

test("zero pins, zero tasks, several tasks and a manual task fail", () => {
  assert.equal(judge({ tasks: done, events: [settings()] }).pass, false);
  assert.equal(judge({ tasks: [], events: [] }).pass, false);
  assert.equal(judge({ tasks: [{ task_id: "t1", state: "COMPLETED" }, { task_id: "t2", state: "COMPLETED" }], events: [settings(), pin(2)] }).pass, false);
  assert.equal(judge({ tasks: done, events: [settings("manual"), pin(2)] }).pass, false);
});

test("pins of another task are ignored", () => {
  const other = { ...pin(5), task_id: "t2" };
  assert.equal(judge({ tasks: done, events: [settings(), other] }).pass, false);
});

test("an incomplete resolution, an unsufficient route or a changed effort fails", () => {
  assert.equal(judge({ tasks: done, events: [settings(), pin(2, { selection: { ...selection, sufficient: false } })] }).pass, false);
  assert.equal(judge({ tasks: done, events: [settings(), pin(2, { selection: { ...selection, effort: "high" } })] }).pass, false);
  assert.equal(judge({ tasks: done, events: [settings(), pin(2, { selection: { engine: "codex-acp" } })] }).pass, false);
  assert.equal(judge({ tasks: done, events: [settings(), pin(2, {}, { confidence: 0 })] }).pass, false);
});

test("a later escalation pin is not the classifier's expected final pin", () => {
  const v = judge({ tasks: done, events: [settings(), pin(2), pin(3, { source: "escalation" })] });
  assert.equal(v.pass, false);
  assert.equal(v.outcome, "escalated:classified");
});

const move = (id, kind, pinOver = {}) => ({
  id, task_id: "t1", type: "NATIVE_COORDINATOR_ESCALATED",
  payload: { auto: true, kind, trigger: "x", pin: { route_id: "xr_2", parameters: { thought_level: "high" }, resolution: { source: "escalation", selection: { ...selection, effort: "high" }, difficulty: { tier: "deep" }, classification: { origin: "llm", intent: "investigation", confidence: 0.8, reason_codes: [] }, ...pinOver } } },
});

test("a later real escalation or availability move replaces the classifier's route and fails", () => {
  for (const kind of ["effort", "model", "availability"]) {
    const v = judge({ tasks: done, events: [settings(), pin(2), move(3, kind)] });
    assert.equal(v.pass, false, kind);
    assert.equal(v.outcome, "escalated:classified");
    assert.equal(v.moves, 1);
    assert.ok(v.failures.some(f => f.includes("replaced")));
  }
  // A move recorded before the final pin does not hide that pin.
  assert.equal(judge({ tasks: done, events: [settings(), pin(2), move(3, "effort"), pin(4)] }).pass, true);
});

test("the fallback expectation passes only for a recorded category on a completed task", () => {
  for (const code of ["classifier_no_route", "classifier_launch_failed", "classifier_engine_error", "classifier_timeout"]) {
    const v = judge({ expect: "fallback", tasks: done, events: [settings(), fallbackPin(2, code)] });
    assert.equal(v.pass, true, code);
    assert.equal(v.outcome, `fallback:${code}`);
  }
  assert.equal(judge({ expect: "fallback", tasks: done, events: [settings(), pin(2)] }).pass, false);
  assert.equal(judge({ expect: "fallback", tasks: [{ task_id: "t1", state: "FAILED" }], events: [settings(), fallbackPin(2, "classifier_timeout")] }).pass, false);
  assert.equal(judge({ expect: "bogus", tasks: done, events: [settings(), pin(2)] }).pass, false);
});

test("the file-backed driver projection applies v13 snapshots and committed row changes", () => {
  const tasks = new Map(), events = new Map();
  const text = value => ({ text: value });
  const integer = value => ({ integer: value });
  applyFileStateBatch({ snapshot: true, tables: [
    { name: "runtime_events", columns: ["id", "task_id", "type", "actor", "payload_json", "created_at"], touched: [], rows: [
      [integer(1), text("task-1"), text("NATIVE_COORDINATOR_ROUTE"), text("runtime"), text('{"resolution":{"source":"auto"}}'), text("now")],
    ] },
    taskBatch("task-1", "EXECUTING", true).tables[0],
  ] }, tasks, events);
  assert.deepEqual(tasks.get(1), { task_id: "task-1", state: "EXECUTING" });
  assert.equal(events.get(1).type, "NATIVE_COORDINATOR_ROUTE");

  applyFileStateBatch({ snapshot: false, tables: [
    taskBatch("task-1", "COMPLETED").tables[0],
    { name: "runtime_events", columns: ["id", "task_id", "type", "actor", "payload_json", "created_at"], touched: [[integer(1)]], rows: [] },
  ] }, tasks, events);
  assert.equal(tasks.get(1).state, "COMPLETED");
  assert.equal(events.has(1), false);
});

const hash = bytes => createHash("sha256").update(bytes).digest("hex");
const taskBatch = (taskId, state, snapshot = false, rowid = 1) => ({
  snapshot, tables: [{
    name: "runtime_tasks",
    columns: ["rowid", "task_id", "state", "revision", "goal", "plan_json", "synthesis",
      "review_cycle", "blocker", "created_at", "updated_at"],
    touched: snapshot ? [] : [[{ integer: rowid }]],
    rows: [[{ integer: rowid }, { text: taskId }, { text: state }, { integer: 1 }, { text: "goal" },
      "null", "null", { integer: 0 }, "null", { text: "now" }, { text: "now" }]],
  }], sequences: null,
});

async function fileStateFixture(t) {
  const root = await mkdtemp(join(tmpdir(), "cortex-verdict-"));
  t.after(() => rm(root, { force: true, recursive: true }));
  const generation = "1234".repeat(8);
  const base = join(root, "file-state");
  const directory = join(base, generation);
  await mkdir(base, { mode: 0o700 });
  await mkdir(directory, { mode: 0o700 });
  const log = join(directory, "transactions.jsonl");
  const slotPath = sequence => join(directory, `slot-${String(sequence).padStart(20, "0")}`);
  const slots = [];
  let sequence = 0, offset = 0, previous = Buffer.alloc(32);
  return {
    reader: new FileStateReader(root),
    generation,
    segmentPath: key => join(directory, `task-${key}.jsonl`),
    slotPath,
    stagedSlotPath: join(directory, `slot-${"ab".repeat(32)}.next`),
    async record(value, { slot = false } = {}) {
      const payload = Buffer.from(JSON.stringify(value));
      const fields = Buffer.alloc(16);
      fields.writeBigUInt64BE(BigInt(++sequence));
      fields.writeBigUInt64BE(BigInt(payload.length), 8);
      previous = createHash("sha256").update("cortex-file-state-v1\0").update(generation)
        .update(fields).update(previous).update(payload).digest();
      const record = Buffer.concat([Buffer.from(`[${sequence},${payload.length},"${previous.toString("hex")}",`),
        payload, Buffer.from("]\n")]);
      if (slot) {
        const path = slotPath(sequence);
        await writeFile(path, record, { mode: 0o600 });
        slots.push(path);
      } else {
        await appendFile(log, record, { mode: 0o600 });
        offset += record.length;
      }
    },
    async fold() {
      for (const path of slots) {
        const bytes = await readFile(path);
        await appendFile(log, bytes);
        offset += bytes.length;
      }
      return () => Promise.all(slots.splice(0).map(path => rm(path)));
    },
    async publish({ slots: enabled = false } = {}) {
      const head = { sequence, offset, digest: [...previous], ...(enabled ? { slots: true } : {}) };
      await writeFile(join(directory, "head.next"), JSON.stringify(head), { mode: 0o600 });
      await rename(join(directory, "head.next"), join(directory, "head"));
    },
  };
}

function segment(taskId, batch, offset) {
  const payload = Buffer.from(JSON.stringify(batch));
  const reference = { task_segment: hash(taskId), offset, length: payload.length, sha256: hash(payload) };
  return { reference, bytes: Buffer.concat([payload, Buffer.from("\n")]) };
}

function activitySnapshot(execution = "a") {
  const snapshot = taskBatch("a", "EXECUTING", true);
  snapshot.tables.push(
    { name: "acp_host_sessions", columns: ["rowid", "session_id", "task_id"], touched: [],
      rows: [[{ integer: 1 }, { text: "s" }, { text: "a" }]] },
    { name: "workspace_executions", columns: ["rowid", "acp_session_id", "runtime_task_id"], touched: [],
      rows: [[{ integer: 1 }, { text: "s" }, { text: execution }]] },
    { name: "host_transcript", columns: ["id", "session_id", "seq"], touched: [],
      rows: [[{ integer: 19 }, { text: "s" }, { integer: 2 }]] },
    { name: "host_updates", columns: ["rowid", "session_id", "seq"], touched: [],
      rows: [[{ integer: 8 }, { text: "s" }, { integer: 1 }]] },
  );
  return snapshot;
}

const update = seq => ({ session: "s", seq, body: '{"text":"проверка"}', created: "now" });
const activity = (...rows) => ({ task_activity: "a", seed: "ab".repeat(16), at: "now", rows });

test("the reader applies activity slots once before and after the same bytes are folded", async t => {
  const f = await fileStateFixture(t);
  await f.record(activitySnapshot());
  await f.publish({ slots: true });
  const first = segment("a", activity(update(3)), 0);
  const second = segment("a", activity(update(4)), first.bytes.length);
  await writeFile(f.segmentPath(first.reference.task_segment), Buffer.concat([first.bytes, second.bytes]), { mode: 0o600 });
  await f.record(first.reference, { slot: true });
  await f.record(second.reference, { slot: true });
  await writeFile(f.stagedSlotPath, "unfinished", { mode: 0o600 });
  await f.reader.read(f.generation);
  assert.equal(f.reader.cursor.sequence, 3);
  assert.deepEqual(f.reader.history.get("host_updates").get(10), { session: "s", value: 4 });

  const cleanSlots = await f.fold();
  await f.record(taskBatch("a", "COMPLETED"));
  const before = await f.reader.read(f.generation);
  assert.equal(before.tasks[0].state, "EXECUTING");
  await f.publish({ slots: true });
  assert.equal((await f.reader.read(f.generation)).tasks[0].state, "COMPLETED");
  await cleanSlots();
  assert.equal((await f.reader.read(f.generation)).tasks[0].state, "COMPLETED");
  assert.equal(f.reader.cursor.sequence, 4);
  assert.equal(f.reader.history.get("host_updates").size, 3);
});

test("the reader rejects gaps, unsafe files and incorrect activity in the virtual tail", async t => {
  for (const kind of ["disabled", "name", "gap", "symlink", "links", "oversized", "trailing", "checksum",
    "ordinary", "inline", "lost"]) {
    await t.test(kind, async caseTest => {
      const f = await fileStateFixture(caseTest);
      await f.record(activitySnapshot());
      await f.publish({ slots: kind !== "disabled" });
      await f.reader.read(f.generation);
      const { reference, bytes } = segment("a", kind === "ordinary" ? taskBatch("a", "COMPLETED") : activity(update(3)), 0);
      await writeFile(f.segmentPath(reference.task_segment), bytes, { mode: 0o600 });
      await f.record(kind === "inline" ? activity(update(3)) : reference, { slot: true });
      const path = f.slotPath(2);
      if (kind === "name") await rename(path, `${path}.invalid`);
      if (kind === "gap") await rename(path, f.slotPath(3));
      if (kind === "symlink") {
        await rename(path, f.stagedSlotPath);
        await symlink(f.stagedSlotPath, path);
      }
      if (kind === "links") await link(path, f.stagedSlotPath);
      if (kind === "oversized") await writeFile(path, Buffer.alloc(387));
      if (kind === "trailing") await appendFile(path, "\n");
      if (kind === "checksum") {
        const record = await readFile(path);
        const digestIndex = record.indexOf(0x22) + 1;
        record[digestIndex] = record[digestIndex] === 0x61 ? 0x62 : 0x61;
        await writeFile(path, record);
      }
      if (kind === "lost") {
        await f.reader.read(f.generation);
        await rm(path);
      }
      await assert.rejects(f.reader.read(f.generation), /file-state|ENOENT|ELOOP/);
      assert.equal(f.reader.cursor.sequence, kind === "lost" ? 2 : 1);
      assert.equal(f.reader.tasks.get(1).state, "EXECUTING");
    });
  }
});

test("the reader validates task activity between ordinary deltas across committed heads", async t => {
  const f = await fileStateFixture(t);
  await f.record(activitySnapshot());
  const first = segment("a", activity(update(3), update(4)), 0);
  const second = segment("a", activity(update(5)), first.bytes.length);
  await writeFile(f.segmentPath(first.reference.task_segment), Buffer.concat([first.bytes, second.bytes]), { mode: 0o600 });
  await f.record(first.reference);
  await f.publish();
  assert.deepEqual(await f.reader.read(f.generation), { tasks: [{ task_id: "a", state: "EXECUTING" }], events: [] });
  assert.deepEqual(f.reader.history.get("host_updates").get(10), { session: "s", value: 4 });
  await f.record(second.reference);
  await f.record(taskBatch("a", "COMPLETED"));
  await f.publish();
  assert.deepEqual((await f.reader.read(f.generation)).tasks, [{ task_id: "a", state: "COMPLETED" }]);
  assert.deepEqual(f.reader.history.get("host_updates").get(11), { session: "s", value: 5 });
});

test("the reader rejects invalid task activity without advancing the committed projection", async t => {
  const valid = activity(update(3));
  for (const [kind, value] of Object.entries({
    inline: valid, foreignSegment: valid, foreignExecution: valid,
    foreignSession: activity({ ...update(3), session: "other" }),
    replay: activity(update(2)), gap: activity(update(3), update(5)),
    badJson: activity({ ...update(3), body: "{" }), extra: { ...valid, snapshot: false, tables: [] },
    empty: activity(), oversized: activity(...Array.from({ length: 65 }, (_, i) => update(i + 3))),
    badSeed: { ...valid, seed: "z".repeat(32) }, missingTime: { ...valid, at: "" },
  })) {
    await t.test(kind, async caseTest => {
      const f = await fileStateFixture(caseTest);
      await f.record(activitySnapshot(kind === "foreignExecution" ? "b" : "a"));
      await f.publish();
      await f.reader.read(f.generation);
      await f.record(taskBatch("a", "COMPLETED"));
      if (kind === "inline") await f.record(value);
      else {
        const { reference, bytes } = segment(kind === "foreignSegment" ? "b" : "a", value, 0);
        await writeFile(f.segmentPath(reference.task_segment), bytes, { mode: 0o600 });
        await f.record(reference);
      }
      await f.publish();
      await assert.rejects(f.reader.read(f.generation), /invalid file-state task activity/);
      assert.equal(f.reader.cursor.sequence, 1);
      assert.equal(f.reader.tasks.get(1).state, "EXECUTING");
      assert.equal(f.reader.segmentEnds.size, 0);
      assert.equal(f.reader.history.get("host_updates").size, 1);
    });
  }
});

test("the reader applies committed mixed records in order and ignores unpublished segment tails", async t => {
  const f = await fileStateFixture(t);
  const a = segment("a", taskBatch("a", "EXECUTING"), 0);
  const b = segment("b", taskBatch("b", "EXECUTING", false, 2), 0);
  const last = segment("a", taskBatch("a", "COMPLETED"), a.bytes.length);
  await writeFile(f.segmentPath(a.reference.task_segment), Buffer.concat([a.bytes, last.bytes]), { mode: 0o600 });
  await writeFile(f.segmentPath(b.reference.task_segment), b.bytes, { mode: 0o600 });
  await f.record(taskBatch("a", "PENDING", true));
  await f.record(a.reference);
  await f.record(taskBatch("a", "REVIEWING"));
  await f.record(b.reference);
  await f.publish();
  await f.record(last.reference);
  assert.deepEqual((await f.reader.read(f.generation)).tasks, [
    { task_id: "a", state: "REVIEWING" }, { task_id: "b", state: "EXECUTING" },
  ]);
  await f.publish();
  const current = await f.reader.read(f.generation);
  assert.equal(current.tasks.find(task => task.task_id === "a").state, "COMPLETED");
});

test("the reader clears mixed transaction keys before applying task images", async t => {
  const f = await fileStateFixture(t);
  await f.record(taskBatch("a", "EXECUTING", true));
  await f.record(taskBatch("b", "EXECUTING", false, 2));
  await f.publish();
  assert.equal((await f.reader.read(f.generation)).tasks.length, 2);
  const keys = taskBatch("a", "EXECUTING");
  keys.tables[0].rows = [];
  keys.tables[0].touched.push([{ integer: 2 }]);
  await f.record(keys);
  for (const [id, rowid] of [["a", 2], ["b", 1]]) {
    const batch = taskBatch(id, "REVIEWING", false, rowid);
    batch.tables[0].touched = [];
    const { reference, bytes } = segment(id, batch, 0);
    await writeFile(f.segmentPath(reference.task_segment), bytes, { mode: 0o600 });
    await f.record(reference);
  }
  await f.publish();
  assert.deepEqual((await f.reader.read(f.generation)).tasks, [
    { task_id: "a", state: "REVIEWING" }, { task_id: "b", state: "REVIEWING" },
  ]);
});

test("the reader retires a completed task on rowid replacement and deletion", async t => {
  const f = await fileStateFixture(t);
  await f.record(taskBatch("old", "COMPLETED", true, 42));
  await f.publish();
  assert.deepEqual((await f.reader.read(f.generation)).tasks, [{ task_id: "old", state: "COMPLETED" }]);
  await f.record(taskBatch("new", "EXECUTING", false, 42));
  await f.publish();
  assert.deepEqual((await f.reader.read(f.generation)).tasks, [{ task_id: "new", state: "EXECUTING" }]);
  const deletion = taskBatch("new", "COMPLETED", false, 42);
  deletion.tables[0].rows = [];
  await f.record(deletion);
  await f.publish();
  assert.deepEqual((await f.reader.read(f.generation)).tasks, []);
  deletion.tables[0].touched = [[{ text: "new" }]];
  await f.record(deletion);
  await f.publish();
  await assert.rejects(f.reader.read(f.generation), /invalid file-state row key/);
});

test("a failed committed segment leaves no projection or cursor changes", async t => {
  const f = await fileStateFixture(t);
  await f.record(taskBatch("a", "PENDING", true));
  await f.publish();
  await f.reader.read(f.generation);
  const a = segment("a", taskBatch("a", "EXECUTING"), 0);
  const last = segment("a", taskBatch("a", "COMPLETED"), a.bytes.length);
  const path = f.segmentPath(a.reference.task_segment);
  await writeFile(path, a.bytes, { mode: 0o600 });
  await f.record(a.reference);
  await f.record(last.reference);
  await f.publish();
  await assert.rejects(f.reader.read(f.generation), /truncated committed file-state task segment/);
  assert.equal(f.reader.cursor.sequence, 1);
  assert.equal(f.reader.tasks.get(1).state, "PENDING");
  const corrupted = Buffer.from(last.bytes);
  corrupted[corrupted.indexOf("COMPLETED")] = 0x58;
  await appendFile(path, corrupted);
  await assert.rejects(f.reader.read(f.generation), /invalid file-state task segment payload/);
  await writeFile(path, Buffer.concat([a.bytes, last.bytes]), { mode: 0o600 });
  assert.deepEqual((await f.reader.read(f.generation)).tasks, [{ task_id: "a", state: "COMPLETED" }]);
});

test("the reader refuses unsafe files and invalid references", async t => {
  for (const kind of ["symlink", "hard link", "missing", "bad offset", "bad key", "unknown field"]) {
    await t.test(kind, async caseTest => {
      const f = await fileStateFixture(caseTest);
      const { reference, bytes } = segment("a", taskBatch("a", "COMPLETED"), 0);
      const path = f.segmentPath(reference.task_segment);
      if (kind === "symlink" || kind === "hard link") {
        await writeFile(`${path}.other`, bytes, { mode: 0o600 });
        await (kind === "symlink" ? symlink : link)(`${path}.other`, path);
      }
      if (kind === "bad offset") reference.offset = 1;
      if (kind === "bad key") reference.task_segment = "../a";
      if (kind === "unknown field") reference.extra = true;
      await f.record(taskBatch("a", "PENDING", true));
      await f.record(reference);
      await f.publish();
      await assert.rejects(f.reader.read(f.generation), /file-state task segment|ELOOP|ENOENT/);
      assert.equal(f.reader.cursor.sequence, 0);
    });
  }
});
