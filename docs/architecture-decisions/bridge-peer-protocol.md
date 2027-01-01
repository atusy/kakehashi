# Bridge Peer Protocol

**Experimental.**

## Context and Problem Statement

A meta-server such as tsudoi may choose denols to format one TypeScript file
and `oxfmt --lsp` for another. Both are private connections of kakehashi, so
tsudoi can neither see nor call them. Going through the editor would require every
editor to understand bridge connections and virtual documents.

## Decision

Make kakehashi the broker between its downstream servers. It owns the
connections, so it handles discovery, forwarding and cancellation; the calling
server owns the choice of peer and speaks in the target's own document
identities and coordinates. Peers are connection slots, since a server name is
ambiguous when each root has its own connection.

Brokering stays separate from routing and spawning. Only live connections are
peers, and discovery neither starts servers nor opens documents. Starting them
on request is rejected for now because discovery cannot supply the required
root, settings and lifecycle decision. Lifecycle control also stays out of
peers' reach, so one server cannot shut down another through the broker.

## Consequences

Peers share the connection the editor uses, so the broker must bound each
caller's outstanding work and distinguish a stalled target from a busy one.
Even so, a stalled peer write can fail the connection for the editor too.
Every configured server can reach every other running one and may
desynchronize it, so users must trust them all. Dormant servers cannot be
selected.

## More Information

See the [specification](../specs/bridge-peer-protocol.md).

### Related Decisions

- [bridge-client-control-protocol](bridge-client-control-protocol.md)
- [bridge-routing-protocol](bridge-routing-protocol.md)
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
- [ls-bridge-timeout-hierarchy](ls-bridge-timeout-hierarchy.md)
