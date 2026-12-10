import { render } from "solid-js/web";
import { afterEach, beforeEach, expect, it } from "vitest";
import { emptyWorkspace, LOCAL_MACHINE_ID } from "@cortex/workspace-domain";
import { Workspace } from "../src";
import { lastRoute, rememberRoute } from "../src/newtask";
import { flush, projection, scriptedPort, withTask } from "./support";

// The new-task page starts from the owner's last route or the profile's coordinator, never from whichever model is listed first.
let dispose: (() => void) | undefined;
beforeEach(() => { localStorage.clear(); sessionStorage.clear(); });
afterEach(() => { dispose?.(); document.body.innerHTML = ""; });
const settle = async () => { for (let i = 0; i < 8; i++) await flush(); };

function world() {
  const s = withTask(emptyWorkspace(), "Work");
  s.machines[0].connection = "connected";
  const config = s.machines[0].config;
  config.surfaces.user_defaults.coordinator = null;
  config.surfaces.user_defaults.routeDefault = null;
  config.setup["claude-agent-acp"].status = "connected";
  config.setup["codex-acp"].status = "connected";
  config.surfaces.routing.engines["claude-agent-acp"].enabled = ["opus"];
  config.surfaces.routing.engines["codex-acp"].enabled = ["luna", "terra"];
  config.catalogue["claude-agent-acp"].models = [{ id: "opus", label: "Opus 5.5", efforts: ["medium", "high"], observed: true }];
  config.catalogue["codex-acp"].models = [
    { id: "luna", label: "6 Luna", efforts: ["low", "medium"], observed: true },
    { id: "terra", label: "6 Terra", efforts: ["low", "medium"], observed: true },
  ];
  return s;
}
/** The profile's Coordinator models in order; the first is the one it names for new work. */
const profile = (...models: ["claude-agent-acp" | "codex-acp", string][]) => models.map(([engine, model]) => ({ engine, model, tiers: { standard: { min: engine === "codex-acp" ? "low" : "medium", max: "medium" } } }));
async function open(state: ReturnType<typeof world>) {
  const s = scriptedPort({ capabilities: { everything: true, operations: [] } });
  history.replaceState(null, "", `/m/${LOCAL_MACHINE_ID}/new?project=p`);
  const root = document.createElement("div"); document.body.append(root);
  dispose = render(() => <Workspace port={s.port} />, root);
  await settle(); s.emit(projection("1", state)); await settle();
  return s;
}
const shown = () => document.querySelector("[data-route-model]")?.textContent;

it("starts from the profile's first coordinator model, not the first model listed", async () => {
  const state = world();
  state.machines[0].config.surfaces.routing.coordinatorModels = profile(["codex-acp", "terra"], ["codex-acp", "luna"], ["claude-agent-acp", "opus"]);
  await open(state);
  expect(shown()).toBe("6 Terra");
});

it("starts from the route the owner last chose on this machine while it is still offered", async () => {
  const state = world();
  state.machines[0].config.surfaces.routing.coordinatorModels = profile(["codex-acp", "terra"], ["codex-acp", "luna"], ["claude-agent-acp", "opus"]);
  rememberRoute(LOCAL_MACHINE_ID, { model: "luna", effort: "low", mode: "guarded", language: "auto" });
  await open(state);
  expect(shown()).toBe("6 Luna");
});

it("ignores a remembered route the machine no longer offers", async () => {
  const state = world();
  state.machines[0].config.surfaces.routing.coordinatorModels = profile(["codex-acp", "terra"], ["codex-acp", "luna"], ["claude-agent-acp", "opus"]);
  rememberRoute(LOCAL_MACHINE_ID, { model: "gone", effort: "low", mode: "guarded", language: "auto" });
  await open(state);
  expect(shown()).toBe("6 Terra");
});

it("keeps the remembered route per machine and drops anything malformed", () => {
  rememberRoute("m1", { model: "luna", effort: "medium", mode: "guarded", language: "auto" });
  expect(lastRoute("m1")).toEqual({ model: "luna", effort: "medium" });
  expect(lastRoute("m2")).toBeUndefined();
  localStorage.setItem("cw.new.route.m3", JSON.stringify({ model: 3 }));
  expect(lastRoute("m3")).toBeUndefined();
});
