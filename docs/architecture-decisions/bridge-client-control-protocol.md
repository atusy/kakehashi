# Bridge Client Control Protocol

**Proposal.** Give editors direct control of individual downstream connections.
Users should be able to recover a wedged server or use an untranslated feature
without restarting kakehashi or giving up injection support.

## Address a slot, not a process

A server name may have several roots. A process ID would change on restart and
leave stopped servers unaddressable. Use the pool's connection identity instead.
A stop must survive ordinary edits; a deliberate restart should reopen documents
from current state rather than replaying the old process's history.

Serialize lifecycle decisions for each slot. A late handshake must not undo a
stop, and starting a replacement before confirming exit risks competing for
locks. Cancelling a caller's wait must not leave a stop half finished.

## Pass-through

Protect protocol state owned by the bridge, but otherwise let the editor speak
to the server directly. The bridge cannot infer a deadline for an arbitrary
method. Bound outstanding work and support cancellation instead. Direct access
can still put the server out of sync with the bridge.

It remains open which workspace metadata a stopped slot must retain beyond its
shared-folder capability. See the [proposed interface](../specs/bridge-client-control-protocol.md);
these methods are not available yet.

## Related Decisions

- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
- [ls-bridge-graceful-shutdown](ls-bridge-graceful-shutdown.md)
- [respawn-reopen-derives-its-targets](respawn-reopen-derives-its-targets.md)
- [bridge-peer-protocol](bridge-peer-protocol.md)
