// Host qualification and disposable Web preflight. Read the service's native settings wire;
// do not retain settings bodies, connection details or CLI authentication output.
import { connect } from "node:net";
import { setTimeout as delay } from "node:timers/promises";

const [path, engine, model, effort, mode] = process.argv.slice(2);
const maxFrame = 8 * 1024 * 1024; // workspace_protocol::FRAME_BYTES
let nextId = 0;
class GateFailure extends Error {}
const require = (condition, reason) => { if (!condition) throw new GateFailure(reason); };

async function machine(op, params = {}, timeoutMs = 10_000) {
  const id = ++nextId;
  const body = Buffer.from(JSON.stringify({ jsonrpc: "2.0", id, method: "machine.call", params: { op, params } }));
  const header = Buffer.alloc(4);
  header.writeUInt32BE(body.length);
  const socket = connect(path);
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    socket.destroy();
  }, timeoutMs);
  try {
    socket.on("connect", () => socket.write(Buffer.concat([header, body])));
    let frame = Buffer.alloc(0);
    for await (const chunk of socket) {
      frame = Buffer.concat([frame, chunk]);
      if (frame.length < 4) continue;
      const size = frame.readUInt32BE();
      require(size > 0 && size <= maxFrame && frame.length <= size + 4, "invalid_settings_frame");
      if (frame.length !== size + 4) continue;
      const reply = JSON.parse(frame.subarray(4).toString("utf8"));
      require(reply.jsonrpc === "2.0" && reply.id === id && !reply.error, "invalid_settings_rpc_reply");
      const result = reply.result;
      const safeCode = typeof result?.code === "string" && /^[a-z][a-z0-9_]{0,63}$/.test(result.code)
        ? result.code : "machine_operation_refused";
      require(result?.ok === true && result.result, safeCode);
      return result.result;
    }
    throw new GateFailure("incomplete_settings_frame");
  } catch (error) {
    if (timedOut) throw new GateFailure(id === 1 ? "initial_config_read_timeout" : "settings_rpc_timeout");
    if (error instanceof GateFailure) throw error;
    throw new GateFailure(error instanceof SyntaxError ? "invalid_settings_json" : "settings_socket_failed");
  } finally {
    clearTimeout(timer);
    socket.destroy();
  }
}

try {
  require(!Object.hasOwn(process.env, "CORTEX_ROUTING"), "inherited_routing_override");
  const web = mode === "--web-luna-only";
  require(!mode || (web && engine === "codex-acp" && model === "gpt-6-luna" && effort === "high"
    && path === process.env.WEBDEV_SCRATCH + "/run/cortex-workspace-dev/service.sock"), "invalid_probe_mode");
  const checkSelection = web ? (await import("./web-dev-luna.mjs")).lunaOnly : null;
  // The checkout service binds the socket before it finishes startup. Keep
  // this one read outstanding through cold startup without resending it.
  const initial = await machine("config.read", {}, web ? 60_000 : 10_000);
  require(initial.config && !initial.config.unavailable && initial.config.files?.invalidRouting === false,
    "machine_settings_unavailable");
  console.log("machine config.read=ok");
  // The service verifies its bundled native Codex binary's login-status exit
  // and registers only this run's connection. Catalogue discovery sends no prompt.
  // The Web launcher already checked native login and copied existing connections.
  if (!web) {
    await machine("engine.connection", { action: "recheck", engine });
    console.log("native login status exit=0 engine=" + engine + " (service recheck)");
  }

  const deadline = Date.now() + 65_000;
  for (;;) {
    const { config, catalogueRefresh } = await machine("config.read", {}, web ? 30_000 : 10_000);
    require(config && !config.unavailable && config.files?.invalidRouting === false, "machine_settings_unavailable");
    const { routing, user_defaults: defaults } = config.surfaces ?? {};
    if (web) require(checkSelection(config.surfaces), "unexpected_web_model_selection");
    require(routing?.engines?.[engine]?.enabled?.includes(model), "coordinator_model_not_enabled");
    const light = routing.coordinatorModels?.find(row => row.engine === engine && row.model === model)?.tiers?.light;
    require(light?.min === effort, "coordinator_light_effort_not_permitted");
    require(defaults?.routeDefault === null && defaults.coordinator?.engine === engine
      && defaults.coordinator.model === model && defaults.coordinator.parameters?.thought_level === effort,
    "unexpected_coordinator_default");

    const catalog = config.catalogue?.[engine];
    const matches = catalog?.models?.filter(row => row.id === model) ?? [];
    const row = matches[0];
    if (catalogueRefresh?.running === false && catalogueRefresh.failed?.length === 0
      && config.setup?.[engine]?.status === "connected" && catalog?.failed === false
      && Number.isFinite(catalog.observedAt) && catalog.observedAt > 0
      && matches.length === 1 && row.observed === true
      && row.efforts?.includes(effort) && row.efforts.includes(light.max)
      && /^xr_[0-9a-f]{24}$/.test(row.routeId)
      && !routing.deny.some(token => [model, row.routeId, engine + "/" + model, engine + "/*"].includes(token))) {
      const observedQuota = (config.quotaObserved?.[engine] ?? [])
        .map(reading => reading.percent).filter(percent => Number.isFinite(percent));
      console.log("effective catalogue=observed route=" + engine + "/" + model + " id=" + row.routeId);
      console.log("portable coordinator default=matches effort=" + effort);
      // quotaObserved is historical usage from the settings projection. It is
      // not an authoritative provider hold: Codex can report purchased credits
      // while a plan window is at 100%, and the runtime's route policy resolves
      // that live credit signal. Readiness already verified the live connection,
      // catalogue and route/default contract above, so a stale 100% window must
      // not reject an otherwise usable light route here.
      console.log("native quota=" + (observedQuota.length ? "observed" : "not_observed"));
      break;
    }
    require(Date.now() < deadline, "effective_catalogue_or_default_unverified");
    await delay(1_000);
  }
} catch (error) {
  // Never print diagnostics containing a socket response or credentials.
  console.error("settings readiness refused: " + (error instanceof GateFailure ? error.message : "settings_probe_failed"));
  process.exitCode = 1;
}
