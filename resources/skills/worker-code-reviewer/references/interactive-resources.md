# Interactive resources

Use only a browser, device, emulator, port, server or application session created
for or named by this assignment; a surface owned by another assignment is
unavailable, so never inspect global processes, ports or tabs to find one. Use
the live tool state and receipts to select, create or reuse only owned resources.

Observe that a service is ready before depending on it, and inspect the current
state after an interaction before claiming its effect; do not reuse
snapshot-local handles after the state changed. Follow a running handle to its
terminal receipt through the runtime's wait or the resource's own completion
operation instead of launching an equivalent one; if it cannot finish in time,
close only that handle and report the check unverified. Before publishing, leave
no owned watcher, server or helper running.
