# LS Bridge Graceful Shutdown

Shut down servers in parallel under one deadline. Give each cooperative server
an exclusive chance to finish the [LSP shutdown handshake](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.18/specification/#shutdown)
so it can save state and release locks. Waiting for pending replies, or giving
each server a separate deadline in turn, lets slow servers delay editor exit.

Drain accepted writes before the handshake: interleaved frames corrupt the
stream. Skip the handshake if the writer cannot yield in time or initialization
has not succeeded. Reserve time to terminate and reap unresponsive children,
even at the cost of interrupting a server that is still making progress.

## Proposed lifecycle ownership

Give one actor authority over starts, stops, restarts and teardown. Separate
locks left races in which a respawn could undo a stop. Serialize decisions,
not the handshakes or waits, and keep user intent across actor failures.
This adds supervision and a round trip to each spawn.

Track each child from spawn until a completed wait confirms exit. A signal is
not proof. Only kakehashi's own exit can end this responsibility earlier.

See the [shutdown specification](../specs/ls-bridge-graceful-shutdown.md) for
current behavior and where it falls short of this design.

## Related Decisions

- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
- [ls-bridge-timeout-hierarchy](ls-bridge-timeout-hierarchy.md)
- [bridge-client-control-protocol](bridge-client-control-protocol.md)
