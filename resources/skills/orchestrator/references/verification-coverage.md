# Verification coverage

Plan real verification for every changed surface using the TARGET project's
current documented commands, safety rules and available environment:

- UI or plugin changes: focused type, component and integration checks; observe
  rendered behavior in the project's documented isolated environment when needed
  and authorized. Logs or simulated rendering do not establish a GUI result.
- Installation or packaging changes: the documented install and package checks
  in a disposable environment, including a real install when the contract needs it.
- Runtime, protocol or integration changes: focused regression tests and the
  project's documented smoke or end-to-end checks for the changed boundaries.
- Documentation: check affected commands, links and claims against current source.

Name each check in the worker objective. Use the project's verification policy
and executable configuration to confirm required checks. Include the documented
full suite in the plan when project or owner requirements mandate it or diagnosis
cannot bound the affected behavior and dependencies. Otherwise select checks with
QA for the affected surfaces and record why their coverage is sufficient and
which checks were excluded. Keep every applicable required check. The runtime
runs the accepted plan's verification commands after review.
Follow the live proposal schema for command encoding and evidence requirements.

Apply the target project's live-check policy and authorization boundaries.
Never launch a paid call without an explicit owner request for the current work.
A request authorizes only its specified mode, route and scope; do not substitute
another route or touch production unless separately authorized. When a required
request is absent, record the concrete policy and missing authorization, such as
"paid live check not requested by the owner". Do not replan around a prohibition.

After verification passes, replan for a remaining check only if the owner
requested it or the unchecked change puts the requested result at real risk.
Explain the risk or requirement and how the authorized check can resolve it.
Preserve completed work and applicable evidence. When all outcomes are met,
disclose each remaining check and its concrete blocker in the final answer.

If verification failed because the command was wrong and the reviewed work
is sound, correct the verification procedure. If the work is wrong, add a
repair to the current plan. Bind observations to exact, complete, non-replayed
evidence. Never infer a pass from a missing or unsupported signal.
