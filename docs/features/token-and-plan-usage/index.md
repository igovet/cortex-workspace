# Token and provider plan usage

> Status: migrated from the former ACP reference. Statements were not re-verified line by line against source in this pass; claims without a source path are unverified until reviewed. The former Python runtime was removed on 2026-11-16: references to its modules and tests were dropped, and statements that cited them describe behavior carried from that implementation that has not been re-verified against the Rust runtime.

Cortex attempts one immutable `usage_records` insert per successfully sent,
task-bound engine ACP `session/prompt` frame. Coordinator and worker prompts,
continuations, and real retries are separate calls. Each row is tied to the
task, execution attempt, and configured session, with a sequence starting at 1
for that session. Launch/configuration without a sent prompt, taskless short
text, and model requests internal to an adapter are not counted.

Workspace task spend sums the reported token counts by configured engine and
model. It counts a settled prompt once even when that prompt also has a usage
row; a sent prompt without a settle event is counted from its row. A missing
or invalid report is **unknown**; an explicit reported zero is **0**. The
total uses `totalTokens` when reported, otherwise it adds the reported input,
output, cache-read and cache-write counters. Reasoning tokens are not added
again. A known subtotal does not establish total consumption or cost.

Without a valid context snapshot it says **Context unavailable**, independently of token totals. OpenCode workers instead explain **Context unknown until turn end**: the inspected OpenCode 2.2.0 adapter reports context only when the prompt finishes and its provider-error path skips that update. The explanation remains after an error without a snapshot; real context replaces it with the normal meter. Missing context is never zero or inferred from cumulative tokens.

The custom worker card and worker page also display **plan usage N% (at route selection)** from the retained routing decision, not live provider subscription windows. Unknown selection usage stays explicit; for OpenCode the text explains that provider plan usage is not reported to Cortex and suggests checking the provider's account usage page. No quota reader, credential access or network request is added by this display. Source:

## Coverage and interrupted turns

The driver records only the normalized token report from the exact final
response it observes. Intermediate `usage_update.used/size` values describe
context occupancy, not expenditure. If the transport closes or the prompt is
interrupted without that response, the row has basis `unknown`, no token data
and no stop reason. A refused prompt with a valid final report still contributes
only one call. A worker can publish an accepted result before its adapter's final
response; losing the response records an unknown prompt, not a failed result.

Usage recording is best effort on a separate store transaction. An accounting error logs a sanitized diagnostic and may leave a missing row; it does not change settlement, re-dispatch a prompt, or roll back an accepted result. The Rust driver adds no post-result settlement wait. Its existing active-worker revocation loop polls every second, allows 10 seconds after first observing revocation before requesting cancellation, then waits up to 25 seconds for the prompt to end. Neither this accounting nor a missing response changes those bounds, capacity release, or completion. Historical rows are not rewritten or backfilled.

## Adapter token semantics

The runtime keeps recognized nonnegative, exactly representable integer
counters (`inputTokens`, `outputTokens`, `cachedReadTokens`,
`cachedWriteTokens`, `thoughtTokens`, `totalTokens`) from the final
`PromptResponse.usage` only. Unrecognized fields such as cost and cumulative
metadata do not enter the record. A recognized but invalid counter (including
a numeric string) invalidates the report. A reasoning counter on its own
does not establish a prompt total. What the reported counters cover is
adapter-specific. The following are historical bundle observations for the
named versions, not a claim of coverage for every installed adapter:

| Adapter | Scope of `PromptResponse.usage` | Field meaning |
| --- | --- | --- |
| claude-agent-acp 0.78.0 | The whole turn: the adapter sums every model result of the turn into a per-turn accumulator (`sessionUsage`). | `inputTokens` excludes cache; `cachedReadTokens`/`cachedWriteTokens` are cache reads/writes; `totalTokens` is the sum of the four; no `thoughtTokens` (thinking is billed inside output). |
| codex-acp 1.12.0 | Only the turn's **last model request**: `buildPromptUsage(sessionState.lastTokenUsage)`, where `lastTokenUsage` is Codex's `thread/tokenUsage/updated` `tokenUsage.last`. The cumulative `tokenUsage.total` is kept only for the adapter's `/status` text and never reaches ACP. | `inputTokens` = Codex input minus cached input; `cachedReadTokens` = cached input; `outputTokens` and `thoughtTokens` (reasoning output) of that one request; `totalTokens` as Codex reports it. |

The Codex figure is therefore a lower bound for a turn with several model
requests: its input side approximates the final context size and its output is
only the closing message (often a few dozen tokens even when earlier requests
wrote long tool arguments). `cachedReadTokens: 0` with a large `inputTokens` is
a last request that missed the provider cache, not a mapping error. Cortex
cannot recover the per-turn sum from the ACP surface: Codex's streaming
`usage_update` carries only `used`/`size` (the last request's total against the
context window), so summing it would be an estimate, never an engine report.
Codex rows keep basis `engine_reported` because the engine did report them;
compare Codex and Claude token totals only with this scope difference in mind.

## Claude plan usage: the local `/usage` CLI

The service learns a Claude connection's weekly plan windows from the installed Claude Code CLI's own local `/usage` command: `claude -p /usage --output-format json --restricted --strict-mcp-config --no-session-persistence`. The executable is the verified native Claude Code of the qualified adapter that sessions run (the one `auth status` uses). It runs with a cleared environment: the owner's real `HOME`, absolute `PATH` entries, `LANG`/`LC_ALL` when set, `CLAUDE_CONFIG_DIR` set to the connection's own verified native directory (`~/.claude` when referenced, `claude-config` under the connection's private state when owned; a symlinked, shared, non-private or unexpected directory is never used) and `TZ=UTC`, so the printed reset times are parseable without a time zone table. It runs from an empty private working directory in its own process group, with a 20-second deadline after which the group is killed, and with stdin closed. No credential is copied and nothing logs in. `--restricted --strict-mcp-config --no-session-persistence` are installed-CLI flags (checked with `claude --help`) that drop project/user settings and MCP servers for this call and keep it out of saved sessions, without touching native-account authentication.

`/usage` is a local command: it starts no model turn. Its result is trusted only when the parsed JSON has `type: "result"`, `subtype: "success"`, `is_error: false`, `local_command: "usage"`, `num_turns: 0`, `total_cost_usd: 0`, all four token counts in `usage` equal to 0, `duration_api_ms` 0 when present and an empty `modelUsage` when present (checked on installed Claude Code 2.1.323 and 2.1.325, 2026-11-17). Anything else is discarded and every window stays as it was. Only exact lines `Current week (all models): N% used · resets Mon D, H[:MM]am (UTC)` and `Current week (<Model>): …` become windows: all models is `seven_day`, `Fable` is `seven_day_fable` (another plain model name maps the same way). The percentage must be 0 to 100 and the reset must be a real UTC date in the next eight days; a line that does not match exactly reports nothing for its window, never a guessed reset or zero, and a window reported twice discards the whole result. A `Current session` line and the tips that follow are ignored. A successful read is a complete snapshot: a window an earlier read wrote that this one no longer reports is removed; windows of other sources are kept, and a newer observation of a window is never replaced by an older one.

Each connection is read at most once per 5 minutes, failures included (`<state>/cortex/quota/<id>.cli-probe.json` records the last check), serialized by a nonblocking per-connection lock so concurrent processes never run it twice at once. Results go to the private `<state>/cortex/quota/<id>.json` cache (owner-only directory and file, atomic replacement); a cache that cannot be read safely is never overwritten. The read is started in the background on demand and never awaited by a settings read: a settings read, every resolver load and the Workspace service's own 60-second ticker (see "Renewal of credit evidence" below) ask for one pass over the due connections, Codex first, one after another. At most one pass runs per state root and two passes start at least 15 seconds apart however many requests arrive; a process that binds no renewer (the standalone stdio agent) starts no engine CLI. A connection is therefore read again five minutes and at most one pass (plus the reads before it) after its last read, at the next request (the ticker asks every 60 seconds). While its window is visible, the Workspace app times its next settings read 45 seconds after the oldest shown snapshot is due again (asking again every 30 seconds for up to two minutes when it is late, and on its first read or on returning from a hidden window once more 30 seconds later for a snapshot already overdue), so a shown limit is at most about six minutes old and the app reads settings about once per snapshot. A connection that stops reporting falls back to the plain 5-minute read, never a faster one. `CORTEX_WORKSPACE_USAGE_REFRESH=off` disables the loop. No `rate_limit_event` from a session is recorded.

Settings carry each Claude weekly window by itself (`windows`: name, used percentage, reset time and observation time), next to the existing combined row. Workspace shows the general window and the Fable window separately, each "Not reported" when absent. Legacy `five_hour` windows are excluded from quota percentages, reset times, hot/exhausted routing decisions and current window display, even if an owner association names that window. Only the remaining reported windows count; when none are usable, usage stays unavailable, never inferred hot or zero. Real engine refusals still use the existing bounded availability handling.

The default (no-paid) suite never runs a real CLI: the parser, cadence, lock and cache rules are tested with fixture outputs and fake runners (`crates/workspace-service/tests/usage_refresh.rs`).

The automated tests verify per-call aggregation, cache-inclusive fallback totals, and unknown-call disclosure.

## Codex weekly display

Workspace reads Codex's retained rollout rate-limit windows without a model call, and also refreshes them with the Codex app server's `account/rateLimits/read` account request, which starts no thread or turn (present in installed Codex 0.166.0; checked 2026-11-17: no rollout file was created). The service runs the verified native Codex launcher of the qualified adapter as `codex app-server` with the owner's real `HOME` and the connection's own verified `CODEX_HOME`, sends only `initialize`, `initialized` and `account/rateLimits/read` (with `excludeResetCreditDetails`), and kills the process group after the answer or a 20-second deadline. Only the documented `rateLimits` shape for limit id `codex` is trusted (`usedPercent` 0 to 100, positive `windowDurationMins`, integer `resetsAt`); an error or any other shape changes nothing, and an expired window is not reported. Its `primary`/`secondary` windows are cached under the same names, cadence, lock and private cache as Claude's. For display the newer observation wins: a rollout's own line timestamp against the read time. A cached value without a recorded read is never substituted. The quota reader preserves each window's reported `window_minutes` as optional `windowMinutes` display metadata. Only a positive integer duration of 10080 minutes qualifies for the weekly display, in either the `primary` or `secondary` slot. Slot names alone are insufficient: some accounts report their weekly limit as `primary` with no secondary window. Missing duration, short windows and expired windows are not presented as weekly usage. The original slot names and routing quota associations are unchanged; routing still reads the rollout.

## Model applicability is owner data

Reported window labels do not imply a model family. Routing consumers apply exact `quota_windows` associations from the winning routing file. Unmapped labels conservatively apply to every model; unknown numeric evidence is never zero. Shared and scoped windows keep their original timestamps, expiry and latest-observation/cache behavior. A window whose `resets_at` has passed no longer counts as used: it is unknown until the engine reports its replacement, and it is never treated as zero. Raw status lists remaining reported live windows (excluding Claude's retired session window and paid overage) without estimating model headroom. See [exact quota-window associations](../../configuration.md#exact-quota-window-associations). The implementation and fake CLI/cache tests do not establish a current live quota observation or production adoption.

## Provider credits and plan usage

Some plans let an engine keep working on purchased credits after the plan window
reaches 100 %. Codex rollout files carry this under `rate_limits.credits` as
`has_credits` (boolean), `unlimited` (boolean) and `balance` (a decimal string).
The quota reader keeps all three as observed (a balance that is malformed stays
as reported; the reader decides nothing). Nothing else is inferred. A
malformed or null `credits` value, or one without both boolean flags, is recorded as an
explicit *unknown* credit observation: it decides nothing itself, but it is an
observation (see below), unlike a record with no `credits` field at all.
Two Codex sources carry this signal: the rollout files and the authenticated read of
the Codex app server (`account/rateLimits/read`, see "Authenticated read" below). Their
precedence is fixed ("Source precedence" below); another engine's cache is never read
for it.

Purchased credits lift the plan's 100 % limit while they remain: the owner's
decision is that a route whose plan is full keeps working on its credits. The
provider publishes its credit rates per million tokens, per model, speed and cache
use, plus an estimate for a typical task (for GPT-6.2 Sol, "2–15 credits"); see its
[credit rates](https://learn.chatgpt.com/docs/pricing#token-rates). It publishes no
bound on what a task can cost, so Cortex uses no floor, typical-task figure or
earlier success: a balance of 1, 15 or a million credits all decide the same, and
when the balance is spent the provider reports no credits and the route is excluded
again. Credits count as **sufficient** when the provider reports `unlimited`
together with `has_credits` true, or `has_credits` true with a finite positive
balance. A valid balance is a JSON
number or a plain decimal string (digits with an optional fraction and optional
leading minus); `NaN`, `inf`, exponent or hex forms, an empty string and non-numeric
types are not valid. The states are:

- **sufficient**: `unlimited` with `has_credits` true (basis `unlimited`), or
  `has_credits` true with a finite positive balance (basis `balance`). This is the
  state that covers a route, and only for the observation's own connection.
- **none**: `has_credits` false without `unlimited` and without a positive balance.
- **unknown**: no credit signal, non-boolean flags, or a contradictory or malformed
  combination (`unlimited` without `has_credits`; a positive balance with
  `has_credits` false; `has_credits` with a zero, negative, missing, malformed or
  non-finite balance). Unknown never counts as sufficient.

The bounded rollout scan reads one observation contract for a connection's files and
its two Codex homes (the owner's native home and the connection's private `CODEX_HOME`):

- **Scope.** A record's scope is its `limit_id`. A record without a string ID is
  *unidentified*: its own scope, never assumed to belong to any explicit ID and never
  joined with one. Observations of different scopes are never combined, in one home or
  across homes.
- **Per-window exhaustion.** Exhaustion is judged per window, not per selected scope.
  A window is dropped on its own only when it is expired (its reset has passed) or
  invalid (a percentage outside 0-100); dropping one window never erases another, so
  an expired or invalid window of a newer scope cannot hide a still-live 100 % window
  of an older one. Every window that remains, from either home or from the
  authenticated Codex CLI usage cache, keeps the route excluded at 100 % unless credits
  observed for the **same** scope cover it: explicit IDs must match, an unidentified
  scope matches only unidentified records, and the CLI cache window belongs to the
  default `codex` scope. A scope with credits only (even the newest record) has no
  window, so another scope's credit line (for example unlimited credits) can neither
  erase a window's 100 % nor give it headroom. Routing reads every scope; the flat
  Settings view is one whole scope, the one whose **usable** window (not expired, 0-100 %)
  was observed last, the authenticated-read cache included, so an expired window of
  another scope cannot hide a live cached one and no field is ever mixed between two
  scope IDs. With no usable window anywhere, the newest scope with a plan window is
  shown (and its expired windows are dropped by the display).
- **Order.** Records are ordered by their parsed timestamp, never by file modification
  time, which only chooses the bounded set of files read (at most the newest ten files
  of the two newest day directories, each read from its last 256 KiB; files of equal
  modification time are ordered by path before the cut, so the set never depends on
  directory order). A timed record
  outranks an untimed one; equal or missing times fall back to a deterministic position
  (file path order, then line). Across the two homes the later record time wins and a
  tie keeps the native home.
- **Per field.** Each live window (`primary`, `secondary`) and the credit signal keep
  their own newest observation inside their scope, so a sparse record (credits
  only, or one window only) neither erases an older record's still-live window nor hides
  its own credit signal, and a later primary-only observation in one home keeps the other
  home's still-live secondary window.
- **Authenticated read.** The Codex app server answers `account/rateLimits/read` with
  the credit state of the same bucket as its windows (`credits`: `hasCredits`,
  `unlimited`, `balance`). The parser keeps it with the windows, and the cache stores
  it with its read time as the `credits` entry of the default `codex` scope, independent
  of the windows. A response that is a credit-only bucket (no `primary` or `secondary`
  key) updates the credit state and removes no window. A response with no recognizable
  snapshot at all (an empty object, only unknown keys) is no observation: it is refused
  and leaves windows and credits as they were. Only a recognized snapshot (a bucket that
  names `primary` or `secondary`, null included) removes a cached window it no longer
  reports. Window validation is per window: after the response and
  its scope (`limitId` absent, null or `codex`) are validated, one unreadable window
  (a percentage over 100 or not an integer, a zero duration, a non-numeric reset) is
  dropped on its own, its readable sibling is kept and the older cached value of the
  unreadable window stays (fail closed). A response whose present windows are all
  unreadable says nothing about which windows exist, so it removes none and renews none
  of them; its `credits` key, when present, is still an observation of the same bucket
  (explicit none, null, malformed, finite or unlimited all replace the credit state at
  the read time), and without a `credits` key such a response is refused and leaves the
  cache as it was.
- **Source precedence (credits, per scope).** An authenticated credit observation is
  authoritative for the default `codex` scope and a rollout line never overrides it,
  whatever the line's time: the pinned Codex client copies earlier credit flags into
  later snapshots and the rollout writer stamps the line when it writes it, so a
  line's time cannot tell a fresh provider report from a replayed one. Rollout credits
  apply to that scope only while no authenticated credit state is known for it
  (rollout-only accounts behave exactly as before), and to every other scope always.
  Consequently an explicit no-credit, null or malformed authenticated state, even in a
  response without a single readable window, withdraws
  unlimited rollout credits and later rollout lines cannot restore them, an explicit
  unlimited authenticated state stays covered when a later rollout line carries copied
  no-credit flags, and an omitted `credits` key observes nothing (the older
  authenticated state stands). Authenticated credit state older than
  `CREDITS_MAX_AGE_SECONDS` (three refresh periods, 900 s) is **unknown**: it covers
  nothing and does not fall back to a rollout, so a provider that stops reporting
  credits cannot leave a stale unlimited state standing.
- **Credit state.** A record's credit field is *absent* (no `credits` key: nothing was
  observed and the older signal stands), *unknown* (a null or malformed value or one
  without both boolean flags: a newer observation that displaces an older unlimited
  signal, and decides nothing) or *known* (the flags as reported).

A window that has reset (its reset time has passed) no longer applies. A line's
timestamp is when the line was written, not proof of when the provider observed or
refreshed its credits: the pinned Codex client can copy earlier credits into a newer
snapshot, so the timestamp only orders observations; it is never evidence of provider
freshness. An untimed observation never beats a timed one, a line without windows never
invents headroom, and another connection's home is never read.

Three rules use the credit state, at three different usage levels, and they are
independent:

- **Below 95 %** credits change nothing: the route is ranked by its real usage.
- **From 95 % up to (not including) 100 %** (hot) sufficient credits neutralize the hot
  ranking: the route is not demoted as hot and its percentage is not compared (below).
  Without sufficient credits it stays hot at its real percentage.
- **At 100 %** sufficient credits keep the route eligible; without them the plan
  excludes it.

Credits apply per scope, and so does ranking. A scope whose hot plan its own
sufficient credits cover is moot as a whole: none of its percentages is a ranking
value. Every other live window, in any applicable scope, is: an uncovered 97 % next to
a covered 100 % ranks the route at 97 % (against a rival at 98 %, the route leads), an
uncovered cool window ranks the route on that window, and an uncovered 100 % still
excludes it. Only a route whose every live window belongs to covered hot scopes is
*covered* and takes the neutral usage below. The reported percentage (`used_percent`,
`usedPercent`) is always the raw maximum over the live windows, and the menu band
follows the comparable percentages. The route menu, the coordinator Auto selection, the
worker and review ranking and the auxiliary short-text route share this one value.

One assessment serves one decision. The route menu row, coordinator Auto,
automatic worker and review routing and escalation each read the provider
observation once per route and derive eligibility, band, the raw display percentage,
the credit state and the display flag from that single result, so a row can never
pair `available` with the credit state of another read. The **display flag**
(`creditCovered`, `credit_covered`) is separate from the ranking: it says that the window
behind the displayed maximum is hot and covered by its own scope's credits (an
uncovered window wins a tie), so a covered 100 % shows its credit explanation even when
an uncovered window of another scope is what ranks the route. It reaches the saved
coordinator and escalation resolutions and Workspace.

A provider refusal hold is a separate rule that credits never touch (see "Holds"
below).

When credits are sufficient, an engine at or above 95 % plan usage is not
excluded and is not demoted as hot, and it is not unknown either. Its plan
percentage is simply not compared: a covered route neither leads nor trails the
other engines on usage, whether they are cooler, hotter or unobserved. In a
comparison of routes that are otherwise equal, the covered route takes the neutral
usage of the others (the lower median of the usage of the routes that are not
covered; with none known it ranks like an unknown one), and ties fall to the
configured order. The order stays total, and the routes that can still be compared
keep their usage order among themselves: with three equivalent accounts at 60 %, 10 %
and covered, the 10 % account still beats the 60 % one, and the covered account never
decides between them. No figure of its own is invented for the covered route: the
record keeps its real percentage. The rule is shared by the coordinator Auto
selection, the alternate coordinator, the explicit user-requested and pinned routes
and the choice of the auxiliary short-text route, and it holds for automatic worker
and review ranking too: there a covered account takes the neutral usage of the other
candidates of its scope, so the usage order of the other accounts stays in force. The
comparison is still inactive when a candidate of the scope has an unobserved
percentage (unknown is not zero), or when no candidate has one that can be compared.
With no credits, unknown credits (including an aged or unobserved credit state) or a
spent balance, the existing behavior is unchanged: a window at 100 % excludes the route. The plan percentage is never altered by credits. An
owner's explicit policy, pins and explicit model requests keep their precedence.

### Holds

A provider refusal hold is created only from a typed provider refusal (Codex
`usageLimitExceeded` for quota, `rateLimitExceeded` for rate), never from a plan
usage percentage, either as a live hold of one exact route (engine, connection and
model) or as the durable refusal event the route menu and Auto checkpoints read.
**Provider credits never lift it, whatever they say and whenever the rollout line
carrying them was written.** A refusal is direct evidence that the call was refused
with whatever credits were in place, and a rollout line proves neither that the
provider observed its credits after the refusal nor for which scope. The same rule
applies everywhere the hold is read: the route menu, Auto and alternate coordinator
selection, escalation, automatic worker and review selection (including its live
holds), managed admission, and the reservation recheck made under the hold lock just
before a launch. A hold ends by expiry (the provider's reset or retry hint, or the
capped backoff) and the existing single probe: the first launch after expiry probes,
others wait, and a probe settles only its own hold. A rate hold and a quota hold of one
route keep the later of their deadlines, so a short quota refusal never shortens an
earlier long rate one. A hold is not cleared by a successful call of another request or
by the plan percentage. Usage-based eligibility is a different rule: a route whose
plan is at 100 % with sufficient credits stays eligible on usage alone, and a
provider-refusal hold on that same route still keeps it out until it ends. Cortex
reads no billing or account data for either; only the provider's own typed refusal
and rollout observation count.

The route menu keeps the raw plan percentage in `used_percent`, reports the band
`covered` for such a route, and adds `quota.credits` (`sufficient` or `none`) when
the provider's signal is usable; an unknown state adds nothing. For `sufficient` it
adds `quota.credits_basis` (`unlimited` or `balance`), so a diagnostic shows whether
the route stays eligible on an unlimited plan or on a remaining purchased balance.
An Auto resolution and a
sprint route likewise record the provider's real percentage with a credit marker
(`credit_covered`, `creditCovered`), and Workspace words it as "covered by provider
credits" instead of spare room in the limit. Workspace shows it so the owner can see why a route at 100 % is still
offered.

## Renewal of credit evidence

Authenticated credit state older than 900 s is unknown, and only an authenticated
read makes it current. Routing never performs that read itself: **every routing
decision and every projection reads only the cached usage and credit evidence, and
none of them waits for a provider or calls one.** Credit evidence that has outlived
its lifetime counts as unknown, so it is not covered and the existing exhaustion
behavior applies (nothing is assumed, the route fails closed). Renewal belongs to
one background pass in `native_routes/credit_renewal.rs`.

- **Decisions** (coordinator Auto and its escalation and admission checks, automatic
  worker and review routes, the recommendation menu and previews, sprint routes, the
  held-route health check, auxiliary short-text routes) and **projections** (the
  resolver loaders, the Settings read and the validation of a Settings save,
  including its Auxiliary Models projection, listings and authentication views) use
  the cache as it is. A decision never delays Settings, and a slow, failing or
  held provider can never stall a decision.
- **One snapshot per pass.** A selection pass reads each connection's evidence once
  and judges every model of that account on one evaluation clock, so two models of
  one account can never be ranked on different observations. Typed provider holds
  are applied before usage is read where that is cheap, and a held route stays
  excluded.

The background pass:

- **Who asks.** The Workspace service binds its reader at start
  (`credit_renewal::bind_service`), asks for a pass at once and then every 60 seconds
  (`credit_renewal::TICK`) for as long as it runs, so evidence is renewed without any
  decision or Settings read. Resolver loads and Settings reads ask as well. A request
  returns at once.
- **Cadence.** A connection is read at most once per 5 minutes
  (`REFRESH_AFTER_SECONDS = 300`), failures and omitted credits included (that is its
  backoff). One pass runs at a time per state root, two passes start at least 15
  seconds apart however many requests arrive, and a pass stops starting reads after
  60 seconds. It reads the due connections one after another, Codex first, under each
  connection's own lock and probe; the cadence is judged again on a fresh clock once
  the lock is held, so a peer's read that finished meanwhile costs no second provider
  read, and a connection another process is reading is not read again.
- **Expiry.** Authenticated credit evidence expires after 900 s
  (`CREDITS_MAX_AGE_SECONDS = 3 * 300`). The cadence is a third of it, so a healthy
  Workspace reads each connection about three times before its evidence expires, even
  when the first attempt fails. Only a cold start with aged evidence, a stopped service,
  a failing provider or a missing CLI leaves evidence expired, and then the route is
  excluded exactly as without credits until the next successful read.
- **Precedence.** A newer cached CLI window outranks an older response in both
  directions: a response never replaces a cache entry observed after its request was
  sent, and a response that omits a window never deletes one observed after its
  request was sent. Expiry stays fail-closed (900 s, authenticated evidence only), and
  the cost journal still receives only windows an authenticated response newly supplied.
  A read that its host cut short at shutdown records no probe, so it does not hold the
  next read off for a cadence.
- **Isolation.** Each connection has its own cache, probe and lock, shared by every
  process that reads the state root; one connection's failure or slowness never gates
  another. Credit state never crosses connections, accounts or channels (the reads
  use the registry and native account directory of the resolved roots only), a lock
  loser never publishes an observation, and a late response never replaces a cache
  entry observed after its request was sent. Typed provider refusals, managed
  admission and finite-balance policy are untouched.
- **Only the Workspace service renews.** The service is the only reader. With no
  Workspace running, covering credits therefore lapse 900 s after the last service
  read; see the decision in [decisions](../../project/decisions.md#credit-observation-model).
  A state root with no reader is never renewed, and `CORTEX_WORKSPACE_USAGE_REFRESH=off`
  disables every read.

The shape of the real Codex response (`hasCredits`, `unlimited`, `balance`) is
evidenced by fixtures only (the tests use fake provider readers and fixture outputs);
a different live shape reads as unknown and fails closed. No
live account was read.

## Plan pace against unlimited models

The same journal's weekly-window readings also give the average share of a plan's
weekly limit consumed per day. When the owner marks providers or models unlimited,
routing compares each limited plan's remaining percentage and reset time with that
average (the default share of a seven-day week, about 14% a day, until a full day of
one window epoch is observed) to decide whether the plan can still carry today's
work. See [model availability and plan pace](../routing-and-fallback/index.md#model-availability-and-plan-pace).

## Observed relative cost per model and effort

Auto routing compares models by how much of a provider's weekly limit window
they actually consume. Cortex appends finished-prompt records (connection,
model, effort and engine-reported total tokens) and weekly-window readings to a
private machine-level journal, `cortex/routing-cost.jsonl` under the state root.
The journal is not part of any project store, is written best effort and is
compacted past 1 MiB. Only a weekly window that an authenticated read newly
supplied is a reading: a window the cache merely kept (a credit-only response, an
unreadable or omitted sibling, a read that failed or was refused, or a stale cached
copy) is never journaled as a new sample, so it cannot make one genuine interval
containing two models look like two attributable ones.

A reading carries the span in which the provider took its snapshot: from the moment
the request was sent (`s`) to the moment its response was received (`t`), because no
response carries its own observation time. The cache stamps an accepted window with
the receipt time, and a response never replaces a cache entry observed after its
request was sent. A window's increase between two readings of the same reset epoch
is attributed only when a single model produced the prompts in between, and an
interval is discarded when a prompt of that connection finished inside the span of
either of its readings (the snapshot may have preceded it or followed it, whichever
model ran it); the neighbouring interval that shares that reading is discarded with
it. A journal line without a span (written before spans were recorded) is ignored.
The scheduling time of a read (cadence and backoff) is separate from both.
A model has a cost only after at least 8 attributable intervals on 2 different
days with at least 5 percentage points of increase, and an effort needs 8
prompts for its mean token count. The rolling window is 14 days.

Below those gates the cost is unknown, never zero, and selection falls back to
the ordinal cold-start rule described in
[coordinator Auto routing](../routing-and-fallback/index.md#cheapest-sufficient-route).
The figure is a relative share of consumption within one engine. It is not a
price, is per prompt rather than per completed task, and is affected by usage
outside Cortex, by percentage quantisation and by the different token reporting
of Codex (last model request) and Claude (whole turn).

## OpenKodo subscription usage

OpenKodo (`openkodo.ai`) is an OpenCode provider recognised only by the host of
its configured `baseURL` in the effective OpenCode configuration (`api.openkodo.ai`),
never by the provider's name. Its public documentation lists no usage or billing
endpoint; the usage shown in the OpenKodo dashboard is read by the OpenKodo Magpie
plugin from `GET /api/plugin/usage` with `Authorization: Bearer <key>` (the key is
the provider's `ok_live_...` key, which is the only credential used and is found as
described below; it is never copied, logged or shown). The read returns percentages
and reset times for the plan period and the 5-hour and 7-day windows
(`plan_used_pct`, `window_5h_used_pct`, `window_7d_used_pct`, `period_end`,
`resets_5h_at`, `resets_7d_at`). The endpoint is not part of a published API
reference, so a changed shape shows as an unknown window, never a guessed one.

The read runs only for an explicitly configured, enabled provider (a disabled or
removed provider shows nothing and keeps no cache), at most once a minute per key,
without a model turn, and feeds the same plan-window observations that routing and
Auto use for Codex and Claude. See `crates/workspace-service/src/machine/openkodo_usage.rs`.

An enabled OpenKodo provider always has a row in the sidebar usage line and the limits popover. When no key can be found for it, or the first read has not returned yet, the row shows each window as "Unavailable" with a specific line instead of "Not reported by the provider": "Usage unavailable: sign-in needed" (no usable `ok_live_` key, or the provider answered 401 or 403), "Usage unavailable: provider setup not supported" (the OpenCode provider entry has headers, an `api` override, unsupported options or a model-level endpoint, header or option override, so no key is sent for it) or "Usage unavailable: provider error" (the request failed, returned another status or an unusable body). The state is recorded as a short code in the private cache and in the row, never a value. Without a key no request is sent, and the provider stays listed. A model's OpenCode 2 reasoning `variants` (a list of `{id, body}` request-body sets) are not an override.

The key is looked up in this order, following OpenCode's own connection resolution (a stored credential is listed before the provider's environment variables), and the first source that yields an `ok_live_...` key wins: (1) a plain `apiKey` in the provider's configuration (when present it is the only source consulted); (2) the provider id's stored API-key credential in OpenCode 2's SQLite credential store, the `credential` table of `$XDG_DATA_HOME/opencode/opencode.db` (default `~/.local/share/opencode/opencode.db`), whose `value` is `{"type":"key","key":...}`: the database is opened read-only with a 250 ms busy timeout, a symlinked or unreadable file is ignored, only this provider's rows are read, and the active credential is chosen first, otherwise the newest (OpenCode's own selection); (3) the `type: "api"` entry for the provider id in OpenCode's legacy credential file, `$XDG_DATA_HOME/opencode/auth.json`; (4) the first set, non-empty variable of the provider's `env` list, read from the service's own process environment (the environment passed to the OpenCode engine is a separate allowlist and is not used). The provider's endpoint settings may be written under `providers.<id>.settings` or `providers.<id>.options` (or the legacy `provider.<id>.options`); a key present in both with different values is ambiguous and the provider is not read, and the host check below is unchanged. The owner approved this read on 2026-12-10. The key goes only to the fixed `https://api.openkodo.ai/api/plugin/usage` endpoint, and only for a provider whose configured `baseURL` is the https `api.openkodo.ai` host without credentials, port, query or fragment; because the destination is fixed rather than taken from configuration, a plugin directory or system configuration file that rewrites OpenCode's route does not stop the read. The key is never placed in a usage row, cache file content, log, error or diagnostic.

The OpenKodo usage reader also keeps the response's `plan` name (short plain text, only from an `api_version` 1 response) in its private cache. It is not shown as usage; the service maps it to the plan's published concurrent-request limit as an automatic session-slot limit (see Automatic limits in routing and fallback).
