// One explicit, owner-requested light route for the disposable web loop.
const engine = "codex-acp", model = "gpt-6-luna", effort = "high";
const jobs = ["title", "sprint_title", "commit", "squash", "push", "question_translation", "task_classification"];
const only = (items, expected) => Array.isArray(items) && items.length === 1 && items[0] === expected;
const contains = (items, expected) => Array.isArray(items) && items.includes(expected);

export function selectLuna(files) {
  const r = files["routing.json"], defaults = files["defaults.json"]?.defaults;
  const models = r?.models?.[engine], policy = models?.policy?.[model];
  const light = policy?.tier_efforts?.light;
  const allowed = ["low", "medium", "high", "xhigh", "max"];
  const permits = (min, max) => allowed.includes(min) && allowed.indexOf(min) <= allowed.indexOf(effort)
    && allowed.indexOf(max) >= allowed.indexOf(effort);
  if (r?.model_policy_version !== 2 || !defaults || defaults.route_id || defaults.route_connection_id || defaults.route_model
      || !contains(r.enabled?.[engine], model) || !contains(models?.auto, model)
      || (r.providers !== undefined && !contains(r.providers, engine))
      || (r.deny !== undefined && (!Array.isArray(r.deny) || r.deny.some(t => !["claude-agent-acp/*", "opencode/*"].includes(t))))
      || Object.keys(r.pin ?? {}).length || Object.keys(r.engine_affinity ?? {}).length
      || !(models.tiers?.[model] === "light" || contains(models.tiers?.[model], "light"))
      || !permits(light?.min, light?.max) || !permits(policy.effort_floor, policy.max_effort)
      || !contains(policy.effort_ladder, effort))
    throw Error("Luna-only requires an enabled automatic Codex light route supporting high effort");
  const registry = files["connections.json"];
  const native = Object.entries(registry?.connections ?? {}).filter(([, c]) =>
    c.engine === engine && c.auth_mode === "native_account");
  if (native.length !== 1) throw Error("Luna-only requires one existing native Codex connection");
  registry.connections = Object.fromEntries(native);
  registry.auto_connect_disabled = [...new Set([...(registry.auto_connect_disabled ?? []), "claude-agent-acp", "opencode"])];
  const range = { min: effort, max: effort };
  // Mandatory review needs a listed model even when no other route exists.
  // The runtime still assigns a fresh reviewer session and checks its evidence.
  const preferred = [...new Set([...(policy.preferred_for ?? []), "review"])];
  r.providers = [engine];
  r.auto_allow = [];
  r.enabled = { [engine]: [model], "claude-agent-acp": [], opencode: [] };
  r.models = { [engine]: { auto: [model], tiers: { [model]: "light" }, policy: {
    [model]: { ...policy, preferred_for: preferred, effort_floor: effort, max_effort: effort,
      effort_ladder: [effort], tier_efforts: { light: range } }
  } } };
  r.coordinator_models = [{ engine, model, tiers: { light: range } }];
  defaults.coordinator = { engine, model, parameters: { thought_level: effort } };
  defaults.parameters = { ...defaults.parameters, thought_level: effort };
  files["auxiliary-models.json"] = Object.fromEntries(jobs.map(job => [job, { engine, model, effort }]));
  // A named profile can override the working files when a task is pinned.
  delete files["routing-profiles.json"];
}

// In addition to the shared observed-catalogue, login and coordinator checks.
export function lunaOnly(surfaces) {
  const { routing: r, auxiliary_models: auxiliary } = surfaces;
  const e = r?.engines?.[engine];
  return only(r?.providers, engine) && r.coordinatorModels?.length === 1
    && only(e?.enabled, model) && only(e.auto, model) && only(e.tiers?.[model], "light")
    && contains(e.policy?.[model]?.preferredFor, "review")
    && ["opencode", "claude-agent-acp"].every(other =>
      r.engines[other]?.enabled?.length === 0 && r.engines[other]?.auto?.length === 0)
    && jobs.every(job => auxiliary?.[job]?.engine === engine && auxiliary[job].model === model
      && auxiliary[job].effort === effort);
}
