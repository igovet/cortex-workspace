---
name: tool-discipline
description: Shared discipline for available tools, complete evidence and safe delivery.
---

# Tool discipline

The runtime owns all delegation; native subagents are disabled. Read each tool's complete live description and schema
before first use and after context loss; argument contracts live there, not in
skills.

Plan the reads and checks you need, then issue independent ones together
(parallel calls, or several reads in one `read_batch`) so the work takes few
round trips; sequence dependent reads and mutations.
Reuse retained results while relevant state is unchanged.
A timeout or a wish to reconfirm does not justify another call. A `read_batch` reply is per item: a deferred, failed or unrun item stays incomplete.

Inspect success, errors and truncation before relying on a result; truncated
output is incomplete evidence. Retain acknowledged identifiers and
never replay a mutation for reassurance.

Correct a refused call only when its reply makes the fix unambiguous. An access,
role, scope or policy refusal is a decision: never reach the same effect another
way; request authorization through the runtime or report the blocker. A missing
or stale file-read precondition is not a refusal: read the current target and
re-propose the edit.
