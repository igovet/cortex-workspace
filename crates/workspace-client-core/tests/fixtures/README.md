# Workspace client protocol fixtures

`board-snapshot.json` is a synthetic native 2/mapping 2 result body (server to
client, `native.board.snapshot`), modeled on `read::BoardSnapshotReply` and the
machine service's saved product board. The fixture peer adds the request's
actual JSON-RPC response ID. The transport tests validate the typed reply,
embedded Task schema, project identity and board watermark. The adjacent local
service test exercises the same route with a live disposable Dev store. No
owner data, account, model call, or captured traffic is used.
