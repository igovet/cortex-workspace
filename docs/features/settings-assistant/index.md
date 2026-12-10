# Settings assistant (Auto configuration)

Source: `crates/workspace-service/src/machine/settings_assistant.rs` (state, tools, actions, undo),
`crates/workspace-service/src/short_text_engine/assistant.rs` (the engine run and its verified tool channel),
`crates/workspace-service/src/native_routes.rs` (`RouteResolver::assistant_route`),
`packages/workspace-ui/src/auto-config.tsx` and `packages/workspace-ui/src/port/settings-assistant.ts` (panel and port).

**Auto configuration** lets the owner state a goal and have a model reconfigure the machine's model settings from the
plans of the connected accounts, then refine the result in free text. It belongs to the machine: it is not a task, a
sprint or a project, and it is never listed in a project, a sidebar or a project's history.

## Window

The **Auto configuration** button sits in the profile bar at the top of every Settings section (Defaults, Models,
Routing, Availability and the others), next to **Save as new...**. It opens a floating chat panel with the side chat's
behavior: drag it by its header, resize from the corner, collapse it to a pill with Esc or the minus (the pill reads
**Auto configuration (n)**), close it with the cross; on a phone it is a bottom sheet. Place and state are remembered
locally (`cw.ws.autoConfig`). The header says **Not part of any project**. The button is disabled with its reason while
the machine is offline, and absent where the port has no settings assistant.

The chat starts in two steps. **Step 1** asks which models take part in orchestration: a checkbox list of every model
switched on in Models, grouped by engine with the engine's connection status, all ticked by default (an engine without a
connection, a sign-in or in use is shown with its reason and its models cannot be ticked). **Step 2** is the goal. The
selection is a structured input of the start message (`models: [{engine, id}]`), validated against the switched-on models
(`model_not_switched_on`, `invalid_models` for an empty or malformed list), stored on the chat and on each exchange, and
shown in the history ("N models selected", expandable). **Change models** next to the goal chips reopens the list; the
new selection applies with the next goal chip or message. The models' `enabled` lists in Models are never touched. On a
phone the picker is part of the bottom sheet with larger tap targets.

The goal is one of three:

| Goal | Automatic selection of the assistant's own model |
| --- | --- |
| Minimal spend first, but quality must stay above average | `fast` strategy, normal-complexity work |
| Balance between quality and spend | `balanced` strategy, normal-complexity work |
| Quality first, spend doesn't matter | `quality` strategy, high-complexity work |

The model that runs the assistant is chosen by the existing automatic coordinator selection
([Auto routing](../routing-and-fallback/index.md#coordinator-auto-routing)) on the machine's own routing, for that
strategy: no project, task or per-task route is involved. When no model is selectable the chat says so (`assistant_no_route`)
and nothing runs. The strategy is remembered for the chat: any later message the owner writes runs on it, and the three
goal chips above the message field start the configuration again on another goal.

Anything can be written at any time ("keep Opus for review only", "I dislike the new coordinator, use the other
account"). The model reads the current settings again, changes what was asked and keeps everything else. Messages hold up
to 4,000 characters; one reply is written at a time.

## What the model can do

The reply is written by a hardened ACP session with no shell, edit, network, delegation or project tool. Its only tools
are the assistant's own, served over the same verified broker channel task sessions use (private socket, one-time token,
peer-process check; `crates/cortex-engine/src/broker.rs`), advertised with schemas and property descriptions:

| Tool | Does |
| --- | --- |
| `read_settings` | The routing, model availability, auxiliary model and default surfaces, each surface's revision, the saved profiles and the chat's target. |
| `read_models` | The models the owner switched on (Settings, Orchestration, Models) per engine: route ids, labels, efforts, context windows, observed models, and the providers availability rules can name. Models that are switched off are not listed; an engine with none on is reported as having no usable models. |
| `read_plans` | Each connected account's engine, provider, plan tier where known, usage windows, weekly pace and slot use. |
| `validate_configuration` | Checks a proposal against the Settings save rules without changing anything; each surface says valid, or the exact reason. |
| `apply_configuration` | Applies a configuration through the Settings save path, or refuses with the exact reason. |

Only switched-on models are used, and of those only the owner's selection. The switch is each engine's `enabled` list in the routing surface (the Models page);
an empty list means no model of that engine is on. Validate and apply refuse a routing value that changes any
engine's `enabled` list (`enabled_models_are_the_owners`) and any auto list, tier, pin, coordinator model,
auxiliary model, default coordinator or model availability rule that names a model that is off
(`model_not_switched_on`, naming the models). Provider availability rules stay allowed.

### Coverage of the owner's selection

Validate and apply enforce, on every proposed `routing` value (the runtime, not the prompt):

- every selected model is Automatic (listed in its engine's auto list) with at least one tier, on an engine in
  `providers` and not refused by a `deny` entry; otherwise `selected_models_not_engaged`, naming each model and the
  field that fixes it (`models.<engine>.auto`, `models.<engine>.tiers.<id>`);
- no switched-on model the owner left out is automatic, a coordinator model or pinned
  (`unselected_model_engaged`); a model that is off is refused as before (`model_not_switched_on`);
- what the models outside automatic routing still carry is normalized before the save: their tiers, preferred work,
  preferred-when condition and tier efforts are cleared, so the saved file has no problem the Settings page would flag.
  The apply reply lists it as `normalized`. Only assistant applies normalize; the regular Settings save refuses an
  invalid shape.

`read_models` lists only the selected models (and `selectedModels`); `read_settings` returns `selectedModels` too. The goals
engage all selected models: spend first favours lighter and cheaper models and gives heavier ones the roles where they earn
their cost, quality first gives the strongest models planning and review and the others routine work, balanced fits each
model to its work.

### Validation parity

A model outside its engine's `auto` list (an omitted list means none is automatic) cannot carry `preferred_for` or
`preferred_when`. Reading never refuses this shape; every routing save, the assistant's apply and profile save, create and
activation clear both fields from such models before validating, and the Engines and models page shows the cleared view and
clears them itself when Automatic is turned off (`normalizeRules`).

Editable surfaces are `routing`, `model_availability`, `auxiliary_models`, `user_defaults`, `mcp_policy` (per MCP server:
`allowedTools`, `readOnlyTools`, `coordinatorTools`, `alwaysLoadTools`, `roles`, `engines`, and `network`, which can
only be turned off; saved through the registry save, so launch commands, arguments, environment, paths and `enabled`
stay untouched) and `connection_limits` (`maxConcurrentSessions` per connection, 1 to 64, saved through the connection
action). Within routing, each selected model's tiers, `tierEfforts`, `effortLadder`, `preferredFor` and `preferredWhen`
(the per-model instruction text; there is no other free-form prompt field), the coordinator models, pins, quota windows,
providers and deny entries are set. Accounts, credentials and MCP launch details cannot be changed, and no tool output contains credentials, tokens, launch commands,
environments, endpoints or absolute paths (a scrub removes secret-named fields and key-like text from every reply; like
every filter it cannot recognize every secret).

### Apply semantics

- `apply_configuration` takes the revisions `read_settings` returned (`based_on`). A surface that changed since is
  refused with `settings_changed_since_read`; nothing is overwritten.
- A run configures everything: previous values are reconsidered, not preserved. The first apply of a chat must name
  every surface (`mcp_policy` and `connection_limits` when the machine has any). Every apply is also checked for
  completeness against the owner's selection and refused with `configuration_incomplete` and an itemized list when a
  selected model lacks a tier, `preferredFor` or an effort setting inside its advertised efforts, no selected model
  coordinates, an auxiliary job names no selected model, or the default coordinator is neither Auto nor a selected model.
  The reply carries a `configured` summary per model and per surface.
- Every surface is checked first (`routing` through the save's own preparation, which writes nothing; the others
  structurally). A refusal names the surface, its code and the reason.
- Surfaces are written in a fixed order (routing, availability, auxiliary models, defaults) with `config.save`, the very
  path the Settings screens use, under its own revision check. If one write is refused, the surfaces already written are
  restored and the reply says so (`Nothing was changed.`).
- The apply goes to the active settings and, when a profile is active, is saved into it. With **Save as a new profile**
  ticked it creates that profile instead (lowercase letters, digits and dashes, unused name). A profile step that fails
  is reported; the settings stay applied.
- The chat shows each apply as a before and after table (leaf paths, up to 240 changes) with **Undo**.

### Undo

The service keeps the previous values of the last 12 applies. **Undo** restores them through the same save path, but only
while every surface still has the revision the apply wrote; if the owner or anything else changed a surface since, the
undo is refused (`settings_changed_since`) and nothing is overwritten. The profile the apply saved into is saved again;
a profile it created is deleted (kept, and said so, if it is active).

## Storage

The chat lives in the machine's private state: `<state>/settings-assistant/chat.json` (0600, under
`settings-assistant.lock`), the newest 60 exchanges and 12 undoable applies. It is never written to a project store, never
read by a task, sprint or coordinator, and never shown in a project; `machine.call` `settings.assistant` is a
machine-level operation (no `projectId`) that remote devices are not offered. A running exchange left by a service
restart reads as interrupted. Private working folders (`settings-assistant/home`, `settings-assistant/run`) hold only the
session's scratch and the broker's socket.

## Limits

- OpenCode routes cannot run the assistant (they ask for every tool call and have no restricted mode): the reply fails with
  `engine_unavailable` when automatic selection lands there. Claude and Codex routes run it.
- Plan tiers appear only where the account's plan is observed (for example OpenKodo); the model is told nothing else.
- Models propose; the service validates and saves. A model's description of what it did is only as true as its
  `apply_configuration` reply, which is why the exact difference is shown beside it.
