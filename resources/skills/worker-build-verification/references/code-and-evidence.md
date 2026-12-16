# Code and evidence discovery

When an external code-index MCP server is attached, use its tools first for code
questions (definitions, callers, dependencies, impact, implementation reads) and
repository search for literal text, configuration and paths the index does not
cover. Its operations belong to that server, never to Cortex: use one only when
your session lists it there. Select the indexed project whose full root path
matches the exact workspace, not another worktree; if none matches and indexing
is among your granted tools, try once for the exact root, and otherwise record
the limitation and use bounded repository reads. An indexer may reject a linked
worktree; record the error and fall back instead of retrying variations.

Graph results are derived: confirm consequential findings against current
source, and treat empty results or skipped files as unknown, not absent. In a
code-investigation report, name the index used or the limitation that forced
the source fallback.

Read reports only through Cortex `read_report`, never through the index server
or a file tool, and record the source and artifact revisions you relied on.
