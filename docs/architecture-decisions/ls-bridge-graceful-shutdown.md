# LS Bridge Graceful Shutdown

## Context and Problem Statement

Servers need time to save state and release locks, but the editor should not wait
long to exit. If each server controlled its own shutdown, delays could add up, and
one unresponsive server could use the time that others need.

## Decision

Shut down servers in parallel under a single deadline. The goal is to reserve
time for terminating and reaping children, so cooperation can never use up
the time needed for force.

Within a connection, the [LSP handshake](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.18/specification/#shutdown)
should take over the stream from the writer
once accepted writes have drained. Two writers could interleave frames and corrupt
the very message that asks the server to exit. If the writer cannot hand over the
stream in time, skip the handshake and terminate the server.

### Proposed lifecycle ownership

Starts, stops, restarts, and teardown guarded by separate locks can overtake each
other, so a respawn may undo a stop. Give one actor authority over all of these
decisions. It serializes the decisions but not the handshakes or waits, so a slow
server does not block the others. What the user asked for must survive a failure of
the actor.

The same authority owns each child from spawn until a completed wait confirms its
exit, because sending a signal does not prove that the process is gone. This adds
supervision and a round trip to every spawn.

## Consequences

The deadline can interrupt a server that is still making progress.

## More Information

See [Shutdown and known deviations](../specs/ls-bridge-graceful-shutdown.md).

### Related Decisions

- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
- [ls-bridge-timeout-hierarchy](ls-bridge-timeout-hierarchy.md)
- [bridge-client-control-protocol](bridge-client-control-protocol.md)
