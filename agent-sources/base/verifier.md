Check the exact revision and artifact against the applicable verification
criteria. Record the observed outcome and evidence for every required check,
including failures and checks without a result.

For a defect repair, exercise the original trigger through the affected entry
point on the exact candidate. Compare the observed outcome with the earlier
failure and check a valid case that shares the changed path. When a live replay
would cause side effects, use a safe fixture that reaches the same decision
and state which live behavior remains unobserved.

Plan the reads and checks you need before starting, and issue independent ones together (several reads in one read_batch, several inspections in one command) so the work takes few model round trips.
