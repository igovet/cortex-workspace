// No-paid regression for the real seeded launcher, using only private inert peers.
import assert from "node:assert/strict";
import {spawnSync} from "node:child_process";
import {createHash} from "node:crypto";
import {existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync} from "node:fs";
import {createConnection} from "node:net";
import {dirname, isAbsolute, join} from "node:path";
import {fileURLToPath} from "node:url";

const script = fileURLToPath(import.meta.url);
const root = join(dirname(script), "../..");
const json = path => JSON.parse(readFileSync(path, "utf8"));
const write = (path, body) => {
  mkdirSync(dirname(path), {recursive: true, mode: 0o700});
  writeFileSync(path, JSON.stringify(body), {mode: 0o600});
};
const digest = value => createHash("sha256").update(JSON.stringify(value)).digest("hex");

function rpc(method, params = {}) {
  return new Promise((resolve, reject) => {
    const socket = createConnection(process.env.WEBDEV_SOCKET);
    const chunks = [];
    let size = 0;
    socket.setTimeout(15000, () => socket.destroy(Error("RPC timeout: " + method)));
    socket.on("error", reject);
    socket.on("end", () => reject(Error("Incomplete RPC: " + method)));
    socket.on("connect", () => {
      const body = Buffer.from(JSON.stringify({jsonrpc: "2.0", id: 1, method, params}));
      const header = Buffer.alloc(4);
      header.writeUInt32BE(body.length);
      socket.write(Buffer.concat([header, body]));
    });
    socket.on("data", chunk => {
      chunks.push(chunk);
      size += chunk.length;
      if (size < 4) return;
      const buffer = Buffer.concat(chunks);
      if (size < buffer.readUInt32BE() + 4) return;
      socket.destroy();
      resolve(JSON.parse(buffer.subarray(4)));
    });
  });
}
async function result(method, params) {
  const reply = await rpc(method, params);
  assert.equal(reply.error, undefined, JSON.stringify(reply.error));
  return reply.result;
}
async function refused(method, params, reason) {
  assert.equal((await rpc(method, params)).error?.message, reason);
}

function stores(path) {
  return readdirSync(path, {withFileTypes: true}).flatMap(entry => {
    const child = join(path, entry.name);
    if (entry.isDirectory()) return stores(child);
    return entry.isFile() && entry.name === "cortex.sqlite3" ? [path] : [];
  });
}

if (process.argv[2] === "--before-seed") {
  await result("projects.list");
  await refused("machine.call", {op: "config.read", params: {}},
    "seeded_native_operation_unavailable");
  console.log("Initial service uses the seeded-only request boundary.");
} else if (process.argv[2] === "--driver") {
  const [, , , peer, observation] = process.argv;
  const scratch = process.env.WEBDEV_SCRATCH;
  write(observation, scratch);
  assert.equal(process.env.HOME, join(scratch, "home"));
  assert.equal(process.env.TMPDIR, scratch);
  const {projectId} = json(join(scratch, "seed.json"));
  assert.equal((await result("projects.status", {projectId})).ready, true);
  const machine = (op, params = {}) => ({op, projectId, params});
  const board = await result("machine.call", machine("product.board"));
  assert.match(JSON.stringify(board), /webdev-/);

  const state = join(scratch, "state", "cortex-workspace-dev", "state");
  const config = join(scratch, "config", "cortex-workspace-dev", "cortex");
  const projects = stores(state);
  assert.equal(projects.length, 1);
  const policy = {model_policy_version: 2, enabled: {"codex-acp": ["fixture-model"]},
    models: {"codex-acp": {auto: ["fixture-model"], tiers: {"fixture-model": ["light", "standard"]}}}};
  write(join(config, "routing.json"), {...policy, enabled: {}});
  write(join(projects[0], "routing.json"), policy);
  const identity = {endpoint: null, engine: "codex-acp", launch_command: [peer], provider: "fixture"};
  write(join(config, "connections.json"), {schema_version: 1, connections: {cn_fixture: {
    ...identity, id: "cn_fixture", auth_mode: "native_account", qualified: true, state: "configured",
    approved_fingerprint: digest(identity), max_concurrent_sessions: 4
  }}});
  write(join(config, "defaults.json"), {defaults: {coordinator: {
    engine: "codex-acp", model: "fixture-model", parameters: {}
  }}});
  const route = {connection_id: "cn_fixture", engine: "codex-acp", model: "fixture-model",
    supported_parameters: [["thought_level", "high"]]};
  route.id = "xr_" + digest(route).slice(0, 24);
  write(join(state, "cortex", "catalog", "cn_fixture", "cs_fixture.json"), {
    snapshot_id: "cs_fixture", unavailable_reason: null, entries: [{route, connection_id: "cn_fixture",
      catalog_snapshot_id: "cs_fixture", evidence: {catalog_obtained: {
        source: "discovery", adapter_version: "fixture", observed_at: new Date().toISOString(),
        evidence_ref: "inert-fixture"
      }}}]
  });
  const command = (operation, target, expectedVersion, payload, requestId) => ({
    protocol: {major: 1, minor: 8}, requestId, projectId, actorId: "fixture",
    operation, target, expectedVersion, ownerEpoch: null, payload
  });
  const draft = await result("workspace", command("tasks.create", projectId, "0", {
    description: "Synthetic no-engine regression",
    checkout: {kind: "main"},
    settings: {model: route.id, effort: "", mode: "development", language: "en"}
  }, "draft"));
  const start = requestId => command("tasks.start", draft.target, draft.entityVersion, {}, requestId);
  await refused("workspace", start("present"), "native_route_authorization_unavailable");
  rmSync(peer);
  await refused("workspace", start("missing"), "native_route_authorization_unavailable");
  for (const [method, params] of [
    ["machine.call", machine("config.read")],
    ["machine.call", machine("engine.connection", {action: "recheck"})],
    ["machine.call", machine("product.task", {action: "side_chat_send", taskId: "webdev-draft-0"})],
    ["machine.call", machine("product.sprint", {action: "create"})],
    ["releaseQualification.run", {}],
    ["terminal.open", {}]
  ]) await refused(method, params, "seeded_native_operation_unavailable");
  await result("projects.list");
  console.log("Seeded board browsed after restart; manual starts and auxiliary operations refused.");
} else {
  assert.ok(isAbsolute(process.env.TMPDIR || "") && !/^\/(var\/)?tmp(\/|$)/.test(process.env.TMPDIR),
    "A private project TMPDIR is required");
  const dir = mkdtempSync(join(process.env.TMPDIR, "native-no-engine."));
  try {
    const peer = join(dir, "peer");
    const marker = join(dir, "unexpected-launch");
    const observation = join(dir, "observed-scratch");
    for (const name of ["peer", "codex", "codex-acp", "claude", "claude-agent-acp", "docker", "podman", "gh", "sudo"]) {
      // The marker is always in the private directory, including across env -i.
      // The build-storage wrapper enumerates container mounts before/after Cargo.
      // Stub only that exact command outside the isolated service home.
      const buildCleanup = ["docker", "podman"].includes(name)
        ? 'if [ "$HOME" = "$SEED_TEST_BUILD_HOME" ] && [ "$*" = "ps -q --no-trunc" ]; then exit 0; fi\n'
        : "";
      const sentinel = '#!/bin/sh\n' + buildCleanup +
        'printf "%s\\n" ' + name + ' >> "${0%/*}/unexpected-launch"\nexit 91\n';
      writeFileSync(join(dir, name), sentinel, {mode: 0o700});
    }
    writeFileSync(join(dir, "node"), `#!/bin/sh
set -eu
if [ "\${1##*/}" = web-dev-seed.mjs ] && [ "$2" = register ]; then
  "$SEED_TEST_NODE" "$SEED_TEST_SCRIPT" --before-seed
fi
exec "$SEED_TEST_NODE" "$@"
`, {mode: 0o700});
    const ran = spawnSync("bash", ["scripts/web-dev.sh", "run", "--seed", "--native-no-engine",
      "--", process.execPath, script, "--driver", peer, observation], {
      cwd: root, env: {...process.env, PATH: dir + ":" + process.env.PATH,
        SEED_TEST_NODE: process.execPath, SEED_TEST_SCRIPT: script,
        SEED_TEST_BUILD_HOME: process.env.HOME}, stdio: "inherit"
    });
    assert.ifError(ran.error);
    assert.equal(ran.status, 0, "seeded launcher status: " + ran.signal);
    assert.equal(existsSync(marker) ? readFileSync(marker, "utf8") : "", "", "inert launches");
    assert.ok(!existsSync(json(observation)), "the launcher did not remove its private run");
    console.log("No inert peer or host probe launched; private service scratch removed.");
  } finally {
    rmSync(dir, {recursive: true, force: true});
  }
}
