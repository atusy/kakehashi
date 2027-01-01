# LS Bridge Server Pool Coordination

## Context and Problem Statement

Keying connections by language would duplicate a server shared by TypeScript
and TSX. Keying them by server name alone would send different projects to
the same root.

## Decision

Pool connections by server name and workspace root. Share across roots only
by explicit choice: advertising folder support does not mean a server handles
changes well. Let connections start and fail independently so the slowest
server cannot hold up the others. Combine results above the pool, where a
partial answer can still be useful.

Separate the lifetime of a pool entry from the process serving it. A
replacement inherits no open documents. Recovery should follow the documents
that need the server, not the next request: otherwise untouched documents
could lose diagnostics indefinitely. A follow-up that can survive a restart
needs a document identity rather than just a process handle.

Start connections when a region is found so the first request need not pay
for startup. Use handshake completion rather than waiting for indexing:
there is no reliable signal for that. Early answers may therefore be empty.

## Consequences

Isolation costs processes. Sharing reduces that cost but makes projects
depend on one server's handling of folder changes.

## More Information

See the [specification](../specs/ls-bridge-server-pool-coordination.md) and
[README](../README.md).

### Related Decisions

- [language-server-bridge](language-server-bridge.md)
- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md)
- [respawn-reopen-derives-its-targets](respawn-reopen-derives-its-targets.md)
- [bridge-routing-protocol](bridge-routing-protocol.md)
