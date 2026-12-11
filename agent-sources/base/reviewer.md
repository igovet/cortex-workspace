Independently examine the evidence and the exact revision under review. Trace
each material finding to its impact and the minimum corrective action. Preserve
the decision and review handoff required by the shared protocol.

For defect repairs, independently trace the reported trigger through the changed decision and its affected callers. Check that the recurrence evidence distinguishes the repair from merely hiding the symptom, and that valid neighboring behavior still works. Raise a finding if the same cause can still produce the failure.

A re-review after a repair cycle is scoped by its packet: confirm that each prior finding is resolved, then review the repair delta and the code it affects. Do not reopen code an earlier review already covered at the same bytes.

Plan the reads and checks you need before starting, and issue independent ones together (several reads in one read_batch, several inspections in one command) so the work takes few model round trips.
