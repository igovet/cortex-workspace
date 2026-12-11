# Markdown reports

Cortex stores immutable Markdown reports in the project's [private home store](../../project/storage.md#where-the-database-lives-and-how-it-moves). A worker can submit complete Markdown inline with its structured result;
the runtime publishes it through the same owned-draft immutable-report path.
Reviewers default to this inline route, retaining the shared decision brief and
explicit verdict. Alternatively, a caller creates a server-owned draft, edits
only the returned path and publishes it through the current attempt. Publication is idempotent and
retains the draft on failure for recovery. Every role writes report titles,
summaries, bodies and authored sprint deliverable prose in English, even when
the coordinator chat uses another language. This is not an owner decision.
A clear mismatch in report prose is refused so the author can correct it and
resubmit. Exact quotations and artifact data are preserved.

The runtime owns each task's one `pipeline.md`, which keeps the newest edition
first with older editions below. No model creates or edits it: `create_draft`
does not offer the pipeline template (the store still refuses it with
`runtime_owned_operation`). The runtime
publishes the first edition ("Initial pipeline", the pipeline template filled
with the owner's request and the coordinator route) before the first
coordinator turn, and a new "Runtime <STATE>" edition at each driver boundary
where the plan revision, task state, review cycle or number of open questions
changed. A runtime edition records the state, plan revision, original objective,
each assignment's status, dependencies and report reference, open questions, a
review waiver, the runtime verification outcome, the synthesis and a blocker.
Editions are derived from durable state, so a crash between a state change and
its edition is repaired at the next boundary. The coordinator reads the current
pipeline with `read_report` without arguments. Reports are evidence;
publication does not mean semantic acceptance, and the task decision event and
stored state give the recorded outcome. A task created before the runtime
published pipelines gets its first edition at its next boundary; earlier
history is not back-filled. See
[native runtime](../../project/native-runtime.md) for the exact rules.

Routine reports open with a decision brief, then record the result, changes,
checks, limitations and relevant evidence links. The implementation, verification
and pipeline templates leave incident decisions out by default.

## Report structure

The runtime, never the model, chooses a worker report's template
(`cortex_core::assignment_brief`): the profile's `report_template` in
`profiles.json` for an execution assignment, and for a review the `general`
template with three review sections. The assignment brief's `report` object
carries that skeleton: every `##` heading in order, one line on what belongs under
it and whether it is required. An inline report is published under that template.

| Template (roles) | Required sections |
| --- | --- |
| implementation (accessibility-fixer, backend-dev, data-engineer, devops-engineer, frontend-dev, fullstack-dev, mobile-dev, refactorer) | Changes; Verification; Risks and remaining work |
| investigation (debugger, explorer) | Evidence examined; Findings; Gaps and next steps |
| verification (accessibility-auditor, build-verification, performance-engineer, qa-engineer, security-auditor) | Executed checks; Failures and gaps; Assessment |
| planning (architect, database-architect, planner, ux-designer) | Evidence reviewed; Proposed work graph; Risks and open questions |
| documentation (technical-writer) | Documentation changes; Validation; Limits and follow-up |
| general (general, senior-consultant) | Evidence and work; Verification; Risks and remaining work |
| review (every review assignment; general template) | Verdict; Findings; Coverage (optional: Verification; Risks and remaining work) |

The other headings of each template are listed in the skeleton as optional.
For report structure, `result_submit` looks for each required heading: a level-two
heading with the exact English text, letter case and spacing free, outside fenced
code. It does not judge the content. A missing section is a correctable tool error
(`report_sections_missing`, `field` `report`, `missing` naming each heading);
nothing is recorded, and a corrected resubmission, with the same request key or a
new one, is a new payload. After two such refusals in one attempt the report is
accepted as it is and the result carries `report_structure`
`{"status":"REPORT_STRUCTURE_INCOMPLETE","missing":[...]}`, which the reviewer's
`review_packet`, a successor's `predecessor_reports` and the coordinator's capsule
show. A report template's own guidance comment line is refused
(`draft_guidance_remaining`); any other HTML comment is ordinary content. For a production
incident, the coordinator records an incident decision in the current pipeline;
the owner can include it in the final handoff when relevant.

Before replacing a server-owned draft, the runtime validates the exact draft
identity, ownership, unpublished state and required marker. A refusal is
recorded before the replacement is opened, so an invalid request cannot be
mistaken for a completed write. If the outcome of an earlier replacement is
uncertain, the runtime keeps that uncertainty and blocks certification or
automatic replay until the exact request can be reconciled. A hold caused by
that result does not suspend unrelated independent work; the held task remains
unresolved. An explicit owner close-as-is preserves the reviewed result and
records its verification limits without certifying the uncertain effect or
changing the close decision.

The additive Rust native host serves owned draft creation/replacement, immutable
publication and bounded report/draft reads through authenticated MCP channels.
Worker results can reference their own published report, not another principal's
report. Discovery and remaining limits are described in
[native runtime](../../project/native-runtime.md).

## Required inputs for an assignment

A plan node can require selected immutable reports through `required_reports`.
A `from_node` names a direct dependency in the same plan. The runtime resolves
that dependency's accepted result in the current revision to its report ID and
digest. An already published report in the same task can be named by its exact
`report_id` and `sha256`. The assignment brief shows the resolved materials.

The whole report is required by default. A `section` selects a half-open range
of zero-based Unicode scalar values. Use `read_report` with the report ID and
the section's `start`, then continue with each returned cursor as far as the
exclusive end. For the whole report, start at the beginning and follow the
cursors through the final page. Each page gives its start and exclusive end,
the number of characters remaining, and the next cursor to pass unchanged.
A null next cursor marks the final page. Each direct read produces an exact receipt.
An oversized page requests a smaller limit. Reads on another channel, skipped
page chains and incomplete ranges do not satisfy the requirement.

The runtime also delivers the required reports when the assignment is dispatched,
listed as `required_reports_delivered` in the brief, so the first submission does not
meet the refusal below. A whole report is delivered as a digest (at most 1 500
characters: conclusion, outcome, changed files, open blocker or remaining work,
verified checks, and the report's section headings with character ranges), built by
the runtime and never by a model, with a receipt recorded on the worker's own channel
and attempt for that exact edition; receiving the digest counts as reading the
report, except for the essential sections it names (the sections with open items,
each at most 6 000 characters), whose pages are delivered with it and recorded as
reads. A digest that had to drop content carries `truncated: true`, the original
size and the report to read. Read the full text any time with `read_report`
(`start` positions a section). A required section set by the plan is delivered as
pages, never as a digest, under a 16 000 character budget. A predecessor digest
(`predecessor_digest`) in the brief is context only and never counts as a read.

The worker receives an observation of outstanding required reads with the
assignment. Refresh it in `read_capsule` under `result_preflight.required_reports`.
For a whole report, use the saved `next_cursor`, or start at the beginning
when no linked page exists. For a section, fill the listed character ranges
and refresh for any further gaps. Satisfied requirements disappear while their
report binding and attempt remain valid. A replacement attempt reads the
material on its own channel. The same outstanding reads produce
`required_reports_unread` if a submission is attempted before they are complete.
That refusal names the missing reports and carries `inline_reads`: the digests of
whole reports not yet delivered and the current unread pages (a required section or
an essential section) read for the worker on its own channel exactly as `read_report`
records them, so the same submission passes next. Pages beyond the 16 000 byte
budget stay listed and the next refusal continues there; the second identical refusal is recorded with
the unread reports disclosed instead of repeated.
The runtime rechecks the immutable bytes on submission. If an exact input is
unavailable, the worker can report the blocker through its question route.
Other reports remain available for selective reading.

## Result submission arguments

`result_submit` rejects unknown fields such as `artifacts`, which belongs to
`write_report`. The gateway identifies the offending field path without echoing
its value. Where checks support command evidence, copy `tool_call_ref` verbatim
from the completed command response; do not add or replace a prefix.

A failed result with `tool_unavailable` must name the exact missing tool,
operation or host capability in `blocker.capability` and describe the observed
absence or refusal in `blocker.detail`. The runtime refuses an incomplete
blocker before publishing the result, so the worker can continue in the same
attempt or describe the actual obstacle.

An execution worker's `tool_unavailable` failure also needs a failure the
runtime observed in the same attempt: a failed tool call the engine reported
(other than `result_submit`), a refused channel tool call, a denied or cancelled
permission, a command diagnostic, a failed or nonzero command, an access request,
a resource or write-conflict wait, or a failed check cited in the result. Without
one, `result_submit` refuses with `capability_blocker_unobserved`: nothing ended
the assignment, its tools are available, and the worker continues in the same
session or names the exact call that failed. After two such refusals in one
attempt the claim is recorded as submitted, so the refusal never loops.

## Report reads

Report reads use bounded cursors and exact report identities. Workers receive
selected predecessor reports through context packets; they do not inspect
private store paths. The runtime records source revisions, candidate digests,
requirement revisions and attempt identity so stale evidence can be invalidated
without rewriting the original report.

A worker can also use `read_report` with the exact ID of a published report bound as an input to its current sprint task revision. Each page uses the verified producer report and its bound digest. Reopening the producer or changing the binding invalidates that access.

Whole-report requirements use a chain of continuation cursors from the
beginning. A positioned read can cover a required section. A whole-report refusal
identifies where the cursor chain stops and explains how to recover the cursor.
Late receipt of a correct predecessor page connects already-recorded successor pages.

When citing command evidence, include a bounded summary in the published
report. A reader can see that summary through `read_report`. A raw output ID
can be paged with `read_large_output` only within the authorized output scope.

### Reports from related Workspace items

Coordinators and workers select the published reports they need. Use the same `read_report` call for a report from any task in the current project or another registered Workspace project. The report ID selects the publication. An optional project ID disambiguates the lookup. The owner does not need to link each report in a message. Required input bindings and their verification continue to use the task's authenticated delivery path.

Each background page verifies the stored bytes against a committed edition and returns metadata from that edition. If an interrupted publication leaves the bytes unavailable or inconsistent, the read returns an error. Publication recovery runs on the writer. For a positioned first page, pass `report_id` and `start`. Continue with `next_cursor` as `cursor` and omit `start`. The two pagination fields are mutually exclusive in direct calls and in `read_batch`. A new pipeline edition invalidates cursors from the preceding edition.

Use `list_reports` with project scope to page the current project's published
reports and their producer task IDs. Use `read_workspace_item` for metadata
about registered projects, sprints and tasks. A Workspace task lookup also
returns its saved task version, which identifies the revision for an
[owner-approved draft edit](../../cortex-workspace/local-task-execution.md#agent-proposals-for-saved-tasks). Follow `next_cursor` with the
same item and the returned project ID. If an exact ID is ambiguous or there are
more than 16 projects to search for metadata, supply the exact project ID as well. Metadata lookups
exclude detached registrations, other owners and channels, pipelines, drafts,
source attachments, and logs. This operation does not satisfy a required report
read, bind a sprint input, or change tasks or projects.

The public operation contracts are the advertised tool schemas in `crates/cortex-engine/src/schema.rs`.
The focused lifecycle tests are in `crates/cortex-core/tests` (`publication.rs`, `publication_parity.rs`).
