# LS Bridge Timeout Hierarchy

## Context and Problem Statement

A chatty server can leave one request unanswered forever. Conversely, a slow
answer is not evidence that the connection has failed. A single timer cannot
distinguish these cases, and competing timers make failure handling depend on
which duration happens to be shorter.

## Decision

Scope each deadline to the resource at stake. Bound a caller's wait without
tearing down a healthy server. Judge initialization and liveness at the
connection, where complete messages are visible. Let global shutdown take
precedence over both, with one budget regardless of how many servers run.

## Consequences

Each new wait needs an explicit owner and a decision about what survives
expiry. In particular, an unbounded pass-through request must not by itself
make a server look dead. The linked specification separates the target from
current limits and exceptions.

## More Information

See the [specification](../specs/ls-bridge-timeout-hierarchy.md).

### Related Decisions

- [ls-bridge-async-connection](ls-bridge-async-connection.md)
- [ls-bridge-graceful-shutdown](ls-bridge-graceful-shutdown.md)
- [bridge-routing-protocol](bridge-routing-protocol.md)
- [bridge-peer-protocol](bridge-peer-protocol.md)
