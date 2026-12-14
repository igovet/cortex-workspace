# Settings assistant (Auto configuration)

Source: `crates/workspace-service/src/machine/settings_assistant.rs` (state, tools, actions, undo),
`settings_assistant_preset.rs` (the preset compiler and MCP usage narrowing),
`settings_assistant_preview.rs` (preview, binding and confirmation),
`crates/workspace-service/src/machine/routing_cleanup.rs` (stale-model cleanup),
`crates/workspace-service/src/short_text_engine/assistant.rs` (the engine run and its verified tool channel),
`crates/workspace-service/src/native_routes.rs` (`RouteResolver::assistant_route`, `manual_assistant_models`),
`packages/workspace-ui/src/auto-config.tsx` and `packages/workspace-ui/src/port/settings-assistant.ts` (panel and port).

**Auto configuration** lets the owner state a goal, or write what they want changed, and get a complete, validated model
configuration built from the models they selected and the plans of the connected accounts, review it against the current
settings and the saved `infinity` profile, and apply it only after an explicit confirmation. A first free-text message
starts from Balanced when no goal is remembered; a later message refines the proposal with the help of a model. It belongs
to the machine: it is not a task, a sprint or a project, and it is never listed in a project, a sidebar or a project's
history.

## Window

The **Auto configuration** button sits in the profile bar at the top of every Settings section (Defaults, Models,
Routing, Availability and the others), next to **Save as new...**. It opens a floating chat panel with the side chat's
behavior: drag it by its header, resize from the corner, collapse it to a pill with Esc or the minus (the pill reads
**Auto configuration (n)**), close it with the cross; on a phone it is a bottom sheet. Place and state are remembered
locally (`cw.ws.autoConfig`). The header says **Not part of any project**. The button is disabled with its reason while
the machine is offline, and absent where the port has no settings assistant.

The chat starts in two steps. **Step 1** asks which models take part in orchestration: a checkbox list of every model
switched on in Models, grouped by engine with the engine's connection status, all ticked by default (an engine without a
connection, a sign-in or in use is shown with its reason and its models cannot be ticked). Selected OpenCode models
carry an extra **OpenCode in automatic routing** choice: by default they stay available for manual choice only. A tick
is a request for automatic routing, fallbacks and pins; the goal decides the actual membership, and the preview reports
what it automates. **Step 2** is the goal or a free-text message. The selection is a structured input of the start and
message calls (`models: [{engine, id}]`, plus `automationModels` for the OpenCode opt-in), validated against the
switched-on models (`model_not_switched_on`, `invalid_models` for an empty or malformed
list; `invalid_automation_opt_in` for anything but a selected, enabled, not denied OpenCode model), stored on the chat
and on each exchange, and shown in the history ("N models selected", expandable). **Change models** next to the goal
chips reopens the list; the new selection applies with the next goal chip or message. The models' `enabled` lists in
Models are never touched. On a phone the picker is part of the bottom sheet with larger tap targets.

## Goals and presets

The goal is one of three. Choosing a goal chip compiles the proposal locally and deterministically from the observed
model catalogue; no model runs and nothing is spent.

| Goal | Preset id | Intent |
| --- | --- | --- |
| Minimal spend first, but quality must stay above average | `saving` | Flagship models (Opus, astra) are left out of automation; terra, luna and haiku carry the work, Sonnet reviews and is the backup for Codex implementation only when the primary is unavailable or excluded; efforts stay low to medium; coordinator terra or sol on medium effort. |
| Balance between quality and spend | `balanced` | Codex implements, Claude Sonnet reviews, analyses and plans, Opus and astra design and consult; coordinator Opus or sol on medium effort. |
| Quality first, spend doesn't matter | `quality` | The strongest models plan, design and review (flagship planning, design and consultation are the only generated work allowed to use `max`); the light and standard models (haiku, luna, terra) are left out of automation and stay manual-only while at least two deep or flagship models remain; coordinator astra or Opus on high effort. |

Every goal produces, from the selected models, one complete routing proposal covering:

- **Providers and automatic lists.** A subscription engine (Claude or Codex) enters `providers` and gets an `auto` list
  when the goal leaves at least one of its selected models automatic; an engine whose every selected model is left manual
  does not enter `providers`. OpenCode models enter only through the explicit opt-in; otherwise they are
  not given tiers, work or quota windows and stay manual-only. The goal also decides the membership: Spend first leaves
  the flagships out, Quality first leaves the light and standard models out (unless fewer than two deep or flagship
  models are selected, or a custom proposal names one as a primary), and Balanced keeps every eligible model. A model
  left out gets no tiers, work or quota entry, and a quota window exists only while at least one automatic model is a
  member of it (Quality first therefore has no `seven_day_haiku` window).
- **Work distribution.** Each of the 14 work kinds (implementation and its backend, frontend and frontend-design forms,
  operations, debugging, testing, investigation, review, design, writing, planning, analysis, consultation) gets an explicit
  primary model and a backup. The backup is stored as a generated `preferred_when` condition on the backup model that names
  the primary it covers, not as an equal preference. A kind with no eligible model is refused (`uncovered_work`,
  `uncovered_backup`).
- **Coordinator.** The default coordinator and the `coordinator_models` list, each with per-tier effort ranges
  (`insufficient_coordinator_models` when the selection lacks a model that advertises the goal's effort).
- **Tiers and efforts.** Each automatic model gets tiers by class (light, standard, deep, flagship), a tier effort range,
  an effort ladder, an effort floor and a maximum effort inside its observed efforts. Light models never exceed the
  second effort step; flagship models have no `low` floor; `max` effort is reserved for flagships, and only the
  flagship tier's emitted range can name it. In a generated profile the runtime also limits `max` by the kind of work:
  it is allowed only on the flagship tier for planning, design and consultation; review (including an escalated
  review), implementation and every other work kind stay below it even when the requested effort names `max`, and such
  a pinned or owner-requested `max` is refused (`pinned_effort_unavailable`, `user_requested_effort_unavailable`).
  A hand-written profile without the generated marker keeps its own effort choices
  (`insufficient_model_efforts`, `model_not_in_catalog` when the catalogue does not observe a selected model).
- **Quota windows.** One window per observed provider window. When that passive view carries only Claude's shared
  weekly window, validated separate family windows from the saved `infinity` reference (`seven_day_opus`,
  `seven_day_sonnet`, `seven_day_haiku`) are kept next to it, with only the automatic models of that exact family. An
  observed window is never overwritten, and one reference snapshot, checked against the same revision as the
  comparison, supplies the mapping. That mapping is configured routing, not a usage reading or a plan entitlement:
  unselected, switched-off, unknown or wrong-family reference entries are not copied, an empty family window is not
  resurrected (Quality first without Haiku, or the obsolete `fable` window), and a reference family that cannot be
  matched refuses the proposal (`quota_family_mapping_unavailable`) instead of silently keeping one shared window.
- **Auxiliary models and connection limits.** Auxiliary jobs use the lightest model of the goal's automatic pool, never a
  selected model the goal leaves manual-only (Quality first therefore uses the lightest deep or flagship model, not
  `haiku`, `luna` or `terra`), and the effort is that model's lowest generated effort. Connection session limits
  are capped (1, 2 or 4 for spend, balance, quality) for qualified, connected connections of the engines in `providers`;
  an existing lower limit is kept and a limit is never raised.
- **MCP usage policy.** See [Configured MCP usage](#configured-mcp-usage).

The runtime validates every generated section before it is shown. It refuses a proposal that names an unselected, switched
off or missing model, that leaves a work kind without a provider, that gives a model outside `providers` tiers, work or
quotas, or whose three goals are not meaningfully different for the chosen models (`presets_not_distinct`: fewer than
three different primaries, or a different coordinator without two different primaries or two different automatic models).
Pick more diverse subscription models in that case. A generated auxiliary job outside the automatic pool is refused as
`invalid_generated_section` (`auxiliary_outside_automatic_pool`) before any preview is staged.

### Choosing the assistant model

The model that reads and answers free-text messages is independent of the routing the goal produces. The composer has an
**Assistant model** menu in the style of the normal chat's model list: **Auto** (the default) or one exact Claude or Codex
model offered by `model_choices` (`invalid_assistant_model` for anything else). **Auto** uses the existing automatic
coordinator selection ([Auto routing](../routing-and-fallback/index.md#coordinator-auto-routing)) on the machine's own
routing for the chat's remembered goal (balanced when none); an explicit model is used as chosen, or the message is refused
with `assistant_explicit_model_unavailable` when it cannot run, never replaced by another model. When Auto finds no
selectable model the chat says so (`assistant_no_route`) and nothing runs. The choice does not change which models the
generated profile uses. Goal chips never run a model.

## Preview, comparison and confirmation

A goal, a first free-text message (which starts from Balanced when the chat remembers no goal), or an accepted model
proposal produces a **Preview** card, not a change. It shows:

- the generated work table (primary, backup, reason and backup condition per work kind), the coordinator and short reasons;
- a table of sections (`routing`, `model_availability`, `auxiliary_models`, `user_defaults`, `mcp_policy`,
  `connection_limits`) compared with the **current settings** (change counts, value-level differences, redacted for MCP
  and connection details) and with the saved **`infinity`** profile (routing section by section, coordinator, MCP delta and
  connection limits). Each section is `changed`, `unchanged`, `preserved` (configured MCP policy that the goal leaves
  as it is) or `global_only_not_saved`. When `infinity` is absent the comparison reads `reference_absent`;
- the target: the **active settings** (the default, saved into the active profile too), **Save as a new profile**, or
  **Replace the saved profile** when it already exists.

The preview is bound to the settings revisions, the profile revisions, the catalogue and the exact input. **Confirm**
recomputes it first and applies only when everything is still identical; otherwise it is refused as `preview_stale`
(or `preview_apply_refused` with the surface's own reason) and nothing is written. Generating a preview never writes
settings or profiles. A new message, goal or **Clear** discards an unconfirmed preview without applying anything;
the composer says a message replaces the pending preview. A preview is consumed by its first confirmation.

Targets and their rules:

- **Active settings.** Written through the Settings save paths in a fixed order under their own revision checks; if one
  write is refused the surfaces already written are restored. Refused while `infinity` is the active profile
  (`protected_reference`).
- **Inactive named profile.** Creates or, with explicit replacement, replaces a profile (lowercase letters, digits and
  dashes, up to 48 characters; at most 32 profiles) without activating it and without touching the active settings or
  `infinity`. The name `infinity` is never accepted (`protected_reference`); the active profile cannot be replaced this way
  (`profile_is_selected`); an existing name needs the replacement choice (`profile_exists`).
- **Unsaved sections.** `model_availability` and `auxiliary_models` are machine-wide and are not part of a saved profile.
  For a named profile they are reported as `global_only_not_saved` and are not written.

### Read-only machine comparison

An authenticated local Settings client can compare a preset without opening the chat or staging an on-screen **Preview**.
It supplies an explicit goal (`saving`, `balanced` or `quality`) and a nonempty selection of enabled, catalogued
models. The action does not use a model or accept a custom free-text goal. It defaults to the active settings and no
OpenCode automation; the caller can name an inactive profile as the intended target and explicitly opt selected OpenCode
models into automation. The named target affects the proposal, not the comparison baselines: those remain the current
settings and `infinity`. If `infinity` is missing, the result says so rather than substituting another profile.

The result shows the same six sections, work assignments, coordinator and reasons as the on-screen preview, with MCP
counts and connection slots instead of private configuration details. It does not change chat history, replace a pending
preview, or save or activate a profile. There is no preview ID to **Confirm**; applying still requires a separate staged
preview and owner confirmation. See the [machine request and response](../../cortex-workspace/protocol.md#read-only-settings-comparison).

### Configured MCP usage

The generator may narrow existing MCP usage settings of already configured servers and nothing else. It starts from the
validated, revision-checked MCP registry and changes only existing `allowed_tools`, `always_load_tools` and `network` values:

| Goal | What changes |
| --- | --- |
| Minimal spend | Preloaded tools are cleared; an enabled network setting is turned off; grants are limited to the tools the owner already marked read-only, but only when that leaves a valid nonempty allowlist (otherwise the grants stay). |
| Balance | Preloads are limited to existing read-only tools; grants and network are unchanged. |
| Quality first | Grants, preloads and network are unchanged. |

It never adds a server, tool, permission, role, engine, launch command, argument, environment value, path, endpoint or
credential, never enables a server or the network, and never touches `enabled`. A registry that cannot be validated, or a
proposal that would expand a value, is refused with nothing written. An empty registry still yields an **unchanged** MCP
section with zero changed servers (the row shows **No change**); the preview's reasons separately say "not applicable: no
configurable servers are registered". Active applies keep every other registry value
(launch configuration and unknown metadata) as it was; a named profile stores the existing launch-free portable form of the
policy. Comparisons expose only counts of changed servers, never server names, tool names or launch data.

### Undo

The service keeps the previous values of the last 12 applies. **Undo** restores them, but only while every touched surface
and profile still has the revision the apply wrote; if anything changed since, the undo is refused
(`settings_changed_since`) and nothing is overwritten. Undoing an active apply restores the settings (and the active
profile it saved into). Undoing a named create removes the created profile; undoing a replacement restores the previous
profile content. Active settings and `infinity` are not changed by named-profile writes or their undo.

## Free-text refinement

A message can be written at any time ("keep Opus for review only", "use Codex for design"), including as the first
thing after the model selection; without a remembered goal it starts from Balanced. A message sent while a preview is
pending refines the proposal and discards that unconfirmed preview without applying it. Messages hold up to 4,000
characters; one reply is written at a time. The reply is written by a hardened ACP session with no shell, edit,
network, delegation or project tool. Its only tools are the assistant's own, served over the same verified broker channel
task sessions use (private socket, one-time token, peer-process check; `crates/cortex-engine/src/broker.rs`), advertised
with schemas and property descriptions:

| Tool | Does |
| --- | --- |
| `read_settings` | The routing, model availability, auxiliary model and default surfaces, each surface's revision, the saved profiles and the chat's target. |
| `read_models` | The models the owner selected per engine: route ids, labels, efforts, context windows and whether they were observed. Switched-off models are not listed. |
| `read_plans` | Each connected account's engine, provider, plan tier where known, usage windows, weekly pace and slot use. |
| `propose_configuration` | Prepares a preview only: one of the three preset goals as the base plus optional exact `{engine, model}` primaries for named work kinds. It never changes Settings or profiles. |

A routing or auxiliary value that reaches the owner's own validation (`model_outside_automatic_pool`,
`auxiliary_outside_automatic_pool`) is refused, never silently rewritten, when it newly gives a model outside the
automatic provider pool (not in its engine's `auto` list, or the engine is not in `providers`) tiers, preferred work, a
`preferred_when` condition, tier efforts or a quota window, or newly assigns an auxiliary job to such a model. The error
names each model and field; remove the entries to keep the model manual-only, or list the model under
`models.<engine>.auto`. A legacy field a saved configuration already carries and the proposal leaves unchanged is not a new
proposal: it is cleared on save, as before, and reported as normalized.

`apply_configuration` is refused with `owner_confirmation_required`: only the owner's **Confirm** on the preview applies
anything. The model cannot submit routing, MCP or connection values of its own; a work override must name an automatically
eligible selected model (`invalid_work_override`). Custom proposals are validated like presets, except that the
distinctness check between goals is skipped when the proposal really changes a primary. An omitted, `null`, empty or
redundant `work` map (every named primary is already the goal's own primary) is the unmodified base preset and is checked
like a plain goal. No tool output contains credentials, tokens, launch commands, environments,
endpoints or absolute paths (a scrub removes secret-named fields and key-like text from every reply; like every filter it
cannot recognize every secret).

## Model cleanup

Turning a model off, or the provider no longer offering it, removes the references to it everywhere in the owner's model
configuration; the generator and the assistant never see or keep a stale model.

- **When.** In the same transaction as the Settings → Models save that removes the model from an engine's `enabled`
  list; after a model catalogue refresh in which every known connection of the engine answered completely and the model is
  gone; and once at the first start of a version that has this cleanup, for existing settings and saved profiles
  (including `infinity`, whose only permitted change is this cleanup). At that first start a disable made before events
  were recorded counts when the machine `routing.json` has an explicit `enabled` list that no longer names an exact id
  that the applied profile still lists (see [evidence](../routing-and-fallback/index.md#auto-configuration) in the
  routing page); a profile that merely selects fewer models, a missing list, a family or wildcard and an unobserved or
  partial inventory delete nothing, and an old state without that distinction is kept as it is. Profile activation and
  capture reconcile with that established evidence and never infer deletion from a local selection. Re-enabling a model does
  not restore the removed references.
- **Where.** The active routing and every saved profile: `enabled`, each engine's `auto`, `tiers` and `policy`
  (including generated backup conditions that name the model), top-level `tiers`, `auto_allow`, `pin`, `deny` and
  `engine_affinity` entries that name the exact model (families and `<engine>/*` are kept unless the whole family is gone),
  `coordinator_models`, quota windows (the model is removed from a window and a window left empty is removed), and the
  default coordinator. A removed default coordinator is replaced by the next valid, enabled, not denied entry of
  `coordinator_models`, without inheriting the removed route's parameters; when none exists the default coordinator is
  left unset.
- **Visibility.** Each cleanup writes a short notice kept in `model-cleanup.json` and returned as `modelCleanupHistory`
  by `config.read`; the panel lists it as "Removed N references to <model> (<engine>) in profiles ... and the active
  settings."
- **Safety.** The change of all files is journaled and recovered after a crash (`machine_outcome_unknown` is reported
  if a committed cleanup could not be installed; do not retry). Pinned task snapshots under `profile-snapshots` are
  immutable and are never rewritten.

## Storage

The chat lives in the machine's private state: `<state>/settings-assistant/chat.json` (0600, under
`settings-assistant.lock`), the newest 60 exchanges and 12 undoable applies. It is never written to a project store, never
read by a task, sprint or coordinator, and never shown in a project; `machine.call` `settings.assistant` is a
machine-level operation (no `projectId`) that remote devices are not offered. A running exchange left by a service
restart reads as interrupted. Private working folders (`settings-assistant/home`, `settings-assistant/run`) hold only the
session's scratch and the broker's socket.

## Limits

- OpenCode routes cannot run the assistant (they ask for every tool call and have no restricted mode): an OpenCode model is
  not offered in the Assistant model menu, and automatic selection never lands there. OpenCode models can still be
  selected for the generated profile, but only with the explicit opt-in.
- Presets know the model families listed in the compiler (Claude Opus, Sonnet, Haiku; Codex astra, sol, terra, luna;
  OpenCode only by opt-in). A selection without a classified model, without a second eligible model for a backup, or
  without a model able to coordinate at the goal's effort is refused instead of guessed.
- There is no preview of `model_availability` and `auxiliary_models` in a named profile because those sections are not
  saved in profiles; they change only with an active apply.
- Plan tiers appear only where the account's plan is observed (for example OpenKodo); the model is told nothing else.
- Models propose; the service validates, shows the difference and saves only on the owner's confirmation. A model's
  description of what it did is only as true as the preview beside it.
