# LS Bridge Server Pool Coordination

Keep one connection per server name and workspace root, start servers in
parallel, and use each as soon as it is ready. A fault should cost only what is
actually broken.

One session may need different servers per embedded language, several for one
language, and the same one for several projects. Keying by language would
duplicate a server shared by TypeScript and TSX, while keying by server name alone
would give every project but the first the wrong root. Starting servers in
sequence, or waiting for all of them, would let the slowest hold up the rest.

## Connections and documents

- Documents without a root share a fallback connection.
- Sharing a process across roots is opt-in through `preferSharedInstance`. If a
  server does not support folder changes, documents with their own root get one
  process per root. Support announced late moves them to the shared process.
- Follow-ups such as `completionItem/resolve` name no document, so the bridge
  stores it with the item and uses that document's current connection, even after
  a restart.
- A document counts as closed until `didOpen` is sent, and again once its process
  ends.

## Failures

- Crashed servers restart without waiting for a request. Otherwise diagnostics
  would stay gone for documents that nobody edits. Attempts are limited, and only
  servers that a document still needs come back.
- A malformed feature capability is dropped with a warning. Rejecting the server
  would lose its working features, and ignoring all capabilities would hide the
  reason. An unsupported position encoding does reject the server, because every
  translated position would be wrong.
- When several servers work on one request, a full queue affects only its own
  server, and partial results are better than none. Waiting for them together
  should be limited in time, and a missing provider reported clearly.

The aggregation time limit and its errors are proposals, as is a limit on
respawns caused by requests (see ls-bridge-implementation-phasing). The
[server pool specification](../specs/ls-bridge-server-pool-coordination.md) has
the details, and the [README](../README.md) covers configuration.

## Trade-offs

Each new root adds a process, and idle ones are never stopped. A shared process
instead collects folders for the whole session, and a server that announces
folder support but handles it badly will misbehave when shared.

## Related Decisions

- [language-server-bridge](language-server-bridge.md)
- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md)
- [respawn-reopen-derives-its-targets](respawn-reopen-derives-its-targets.md)
- [bridge-routing-protocol](bridge-routing-protocol.md)
