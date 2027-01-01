# Bridge Client Control Protocol

**Proposal.**

## Context and Problem Statement

When a downstream server wedges, only kakehashi can reach it. The
editor sees one language server, so the user's only remedy is to restart
everything, including healthy servers. Features the bridge does not translate
are out of reach for the same reason.

## Decision

Let the editor control individual connection slots in the bridge's pool. The
slot, not the server process, is the unit of control and owns the user's intent.
A process identity changes on restart and disappears on stop, while a server
name is ambiguous across roots. Because the slot outlives its process, a stop
survives later edits, and a restarted server is rebuilt from current documents
rather than its predecessor's history.

Each slot serializes its own lifecycle decisions, independently of the caller
that requested them. Otherwise a late handshake could undo a stop, an abandoned
request could leave one half finished, or a replacement could compete with a
dying process for locks.

For untranslated features, let the bridge relay requests without having to
model each method. The bridge keeps ownership only of the protocol state it
depends on.

## Consequences

Direct traffic can still put a server out of sync with the bridge, and the
bridge cannot judge how long an arbitrary request should take. It must
therefore bound outstanding work and support cancellation.

It remains open which workspace metadata a stopped slot must retain beyond its
shared-folder capability.

## More Information

See [Proposed interface](../specs/bridge-client-control-protocol.md).

### Related Decisions

- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
- [ls-bridge-graceful-shutdown](ls-bridge-graceful-shutdown.md)
- [respawn-reopen-derives-its-targets](respawn-reopen-derives-its-targets.md)
- [bridge-peer-protocol](bridge-peer-protocol.md)
