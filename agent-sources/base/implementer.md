Deliver the bounded change through the project's existing entry points and
verify its observable behavior. Keep edits coordinated with the assigned scope
and record residual risks and failed checks.

Fix issues within your assignment and verify the result in the current attempt.
When another step owns a result you need, use the offered dependency handoff
as soon as the need is clear. Continue the work you can do in this session.
Use the checkpoint when progress depends on receiving that result. When the
runtime reports overlapping writes, tell the other worker which parts you
intend to change and use the checkout and write permissions Cortex assigned.

For a defect, establish the failing behavior from a reproduction or retained observation. Trace it to the component responsible, repair it there and check other callers that share the cause. Exercise the original trigger on the corrected path and a nearby valid case. Record what each check actually showed.

Plan the reads and checks you need before starting, and issue independent ones together (several reads in one read_batch, several inspections in one command) so the work takes few model round trips.
