# Lifecycle model checks

TLC explores four finite TLA+ models. Each model emits a relation of inputs
and expected decisions. The Rust differential tests read those expectations
and call the real transition code. The comparison covers the exported
projections. It does not establish equivalence of all database histories.

## Reproduce the reference tables

Run from the checkout root with Bash, GNU timeout, Java 17 and the usual
shell tools. The [runner](check.sh) downloads the
[official TLC v1.8.0 prerelease](https://github.com/tlaplus/tlaplus/releases/tag/v1.8.0)
to private project scratch. For offline use, set `TLA2TOOLS_JAR` to an
absolute path. Both paths check the SHA-256 of TLC revision `5e4bb0c` before
launch. A changed asset or unavailable tool fails the check.

```bash
timeout --kill-after=5 540 bash docs/project/spec/check.sh
```

The runner uses one worker, a 512 MiB Java heap and a 120-second limit per
model. It retains logs and input hashes in the printed evidence directory,
then removes the tool copy and state files. Check each search for zero errors
and an empty queue. The runner compares each sorted, unique TSV with the
checked-in reference byte for byte. To update a relation after a policy
change, run with `--write` and the affected model names, review the diff,
then rerun the comparison and the [lifecycle tests](../verification.md).

The offline lifecycle gate runs `bash docs/project/spec/check.sh --check-pins`
before Cargo. It checks the complete [SHA-256 list](lifecycle.sha256) for
the runner, four models, their configurations and the reference tables.
Only a full TLC run regenerates that list. With model names, `--write`
replaces just those tables and compares every other table before updating
the hashes. The offline check detects drift. CI still runs TLC independently
to verify the relations.

Direct release qualification stages the source and container recipe outside
the writable build output. It runs the gate against the read-only staged
source with private Cargo outputs. The service requires a Git checkout
for source launches, so the driver initializes an empty repository in this
copy with isolated Git settings. It verifies the copy and removes that
repository before packaging. The driver checks the staged paths,
modes and content after qualification and again after the container exits.
The build manifest records their digest in `source_qualification` alongside
the artifact hashes. Its `frozen_lifecycle` receipt includes the build stamp,
input digest, exact selectors and SHA-256 of each checked stdout stream.
The `verified_source` route records the digest of the supplied source manifest
and checks the staged inputs against it. Its tests run in the in-app verifier
sandbox, outside the host package driver.

| Model | Initial states | Distinct reachable states | Reference rows |
| --- | ---: | ---: | ---: |
| [Lifecycle](Lifecycle.tla) | 1 | 498 | [1,575](Lifecycle.tsv) |
| [ReviewTransition](ReviewTransition.tla) | 128 | 384 | [256](ReviewTransition.tsv) |
| [RestartTransition](RestartTransition.tla) | 29,952 | 123,264 | [847](RestartTransition.tsv) |
| [ReceiptTransition](ReceiptTransition.tla) | 736 | 1,472 | [736](ReceiptTransition.tsv) |

## Task phases

The [phase policy](../../../crates/cortex-core/src/lifecycle/transition/task.rs)
distinguishes a graph edge from a command admitted after domain checks.
The [phase comparison](../../../crates/cortex-core/tests/lifecycle_differential.rs)
evaluates all 15 source phases against 105 actions per phase.
Each row holds the source, action and resulting phase or `REJECT`. An
unchanged phase can represent a valid no-op. The six target families each
include all 15 phases, including invalid saved phases.

* `GRAPH_` checks the phase graph. `DOMAIN_` assumes the caller has checked
  the required evidence. `REQUEST_` uses the ordinary request path with
  foundation guards, no baseline, no review waiver and no certification.
  A blocked request uses the technical failure `worker_failed`.
* `RESUME_`, `RESUME_UNKNOWN_` and `RESTORE_QUESTION_` check saved phases.
  An unresolved effect forces recovery on resume.
* The remaining 15 commands cover start, pause, interruption, cancellation,
  reopening with and without a closed result, explicit rework, certification
  with and without evidence, a recovery barrier, asking a question, returning
  to planning, starting authorized verification and upgrading an eligible
  runtime pause.

The temporal search starts at creation. Its normal route proceeds through
planning, execution, independent review, verification and reconciliation.
Alternative steps cover direct answers, recovery, repair, owner controls,
waits and reopening. The model permits **three alternative steps in total**
per behavior, including interruptions or owner interventions. This bound
limits the search only. The command matrix has no path-length restriction.

[Safety properties](Lifecycle.cfg) constrain entry to completion, protect
terminal phases and owner pauses, require exact resume when safe and refuse
unqualified requests for execution, skipped review or completion. Verification
can return to planning for a coordinator-led repair. From `PLAN_READY` only
`START_AUTHORIZED_VERIFICATION` can enter `VERIFYING`. This command assumes
that the runtime has checked the coordinator decision and the review binding.
Both ordinary requests
and domain writes reject a direct jump from verification to execution. Upgrading
a pause requires a runtime origin. The model treats external authorization
for rework, the identity of restored questions and stage-specific evidence
for domain commands as input assumptions.

Liveness assumes that a continuously enabled normal step eventually runs
and that its evidence becomes available. Every modeled behavior eventually
stays terminal, paused or waiting for the owner. With no alternative steps
the normal route completes. The owner may leave a wait unresolved forever.
No elapsed-time guarantee, observation of a live driver, external service
availability or progress under unlimited new interruptions follows from
these properties.

## Review and worker recovery

* [Review](ReviewTransition.cfg) covers two packet names for one accepted
  execution. A name can be replaceable, protected, both or absent. Both
  targets and all combinations of parallelism and path presence are checked.
  The export compares retirement, replacement, reason and queue decisions
  in canonical name order, then repeats the observation. Protected rows
  survive and replay issues no second queue command.
* [Restart](RestartTransition.cfg) covers one stopped attempt, four binding
  cases, two Boolean authority facts, all 13 ordered question batches of
  length zero to two and three sibling verdicts. Each snapshot crosses 48
  abstract receipt combinations. Owner answers can arrive in either order
  across a wait. Each changed snapshot has an evaluation and a replay.
  Stale questions cannot bind. An exact unanswered question holds the
  attempt. Answers persist through the first eligible replacement claim.
  The export isolates question decisions in 624 snapshots and 223 individual
  answer events. Single dispatch assumes atomic consumption of the stopped
  attempt and the other scheduling gates satisfied.
* [Receipts](ReceiptTransition.cfg) checks 46 operation and witness pairs
  against all 16 combinations of restart, completion, settlement and
  uncertainty. An unknown command effect cannot authorize retry. Only a
  qualifying non-command effect can use runtime revalidation.

The [Rust comparisons](../../../crates/cortex-core/tests/transition_differential.rs)
check the exported projections for these three models. Receipt parsing,
database isolation, process termination and actual answer delivery require
their own integration evidence.
