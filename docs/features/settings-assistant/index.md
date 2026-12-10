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

The first message is one of three goals:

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

Only switched-on models are used. The switch is each engine's `enabled` list in the routing surface (the Models page);
an empty list means no model of that engine is on. Validate and apply refuse a routing value that changes any
engine's `enabled` list (`enabled_models_are_the_owners`) and any auto list, tier, pin, coordinator model,
auxiliary model, default coordinator or model availability rule that names a model that is off
(`model_not_switched_on`, naming the models). Provider availability rules stay allowed.

Editable surfaces are `routing`, `model_availability`, `auxiliary_models` and `user_defaults`. Accounts, connections,
credentials and MCP servers cannot be changed, and no tool output contains credentials, tokens, launch commands,
environments, endpoints or absolute paths (a scrub removes secret-named fields and key-like text from every reply; like
every filter it cannot recognize every secret).

### Apply semantics

- `apply_configuration` takes the revisions `read_settings` returned (`based_on`). A surface that changed since is
  refused with `settings_changed_since_read`; nothing is overwritten.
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
