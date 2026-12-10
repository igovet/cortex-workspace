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
import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { DatabaseSync } from "node:sqlite";
import { readdirSync, statSync } from "node:fs";
import { judge, TERMINAL } from "./qualify-dev-auto-verdict.mjs";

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
  let tasks = [], events = [], routes = 0, done = false, taskState = "unknown", shots = 0, readFailed = false;
  while (Date.now() < deadline) {
    await delay(5000);
    const db = new DatabaseSync(storePath(), { readOnly: true });
    try {
      tasks = db.prepare("SELECT task_id, state FROM runtime_tasks ORDER BY created_at").all();
      // Route pins and task settings only: route metadata and the resolution with its reason, no credentials or task text.
      events = db.prepare("SELECT id, task_id, type, payload_json FROM runtime_events WHERE type IN ('NATIVE_COORDINATOR_ROUTE','NATIVE_COORDINATOR_ESCALATED','NATIVE_TASK_SETTINGS') ORDER BY id").all()
        .map(row => ({ id: row.id, task_id: row.task_id, type: row.type, payload: JSON.parse(row.payload_json) }));
      routes = events.filter(e => e.type === "NATIVE_COORDINATOR_ROUTE").length;
      taskState = tasks.length === 1 ? tasks[0].state : tasks.length === 0 ? "none" : "several";
      done = tasks.length === 1 && TERMINAL.includes(taskState);
      readFailed = false;
    } catch (error) { readFailed = true; log(`store read: ${error.code ?? "error"}`); } finally { db.close(); }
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
