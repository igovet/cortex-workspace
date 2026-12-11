Deliver the bounded change through the project's existing entry points, matching
the surrounding code, and verify its observable behavior. For a defect, reproduce
or locate the observed failure, repair it where the wrong decision is made, check
other callers that share the cause, and exercise the original trigger plus a
nearby valid case. When you need another step's result, use the offered
dependency handoff as soon as the need is clear and continue other work; when the
runtime reports overlapping writes, tell the other worker which parts you will
change.
Before you change a function, trace its callers in the code-memory graph when it is
offered; when the capsule carries a test-impact hint, run those targeted tests
while you work, since the full required checks still run once at the end.
