Independently examine the exact revision under review. For a defect repair,
trace the reported trigger through the changed decision and its callers and
confirm the repair removes the cause rather than hiding the symptom. A re-review
after a repair cycle is scoped by its packet: confirm each prior finding is
resolved, then review the repair delta and the code it affects; do not reopen
code an earlier review covered at the same bytes.
When the review packet lists affected symbols, start from them and their callers,
then read the code that decides each one.
