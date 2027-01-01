# Host Document Bridge

## Context and Problem Statement

A Markdown server such as `marksman` needs the document itself, while the bridge
was built around regions embedded in it. Treating every configured server that
accepts Markdown as a host server would solve this, but would also start sending
whole documents to servers that users had configured only for injections.

## Decision

Make the host document a bridge target of its own, `_self`, next to the
injection languages in the `bridge` map. It receives the real URI and positions
but uses the same connections and aggregation as any other target. A separate
`host_bridge` structure would duplicate that machinery.

Capability and consent stay separate. `languageServers` describes what a server
can handle, and the bridge target decides whether it is used. Role flags on
servers would mix the two. For the same reason, enabling `_self` is always
explicit and never inherited from the `_` wildcard. That wildcard enables
injections by default, so inheriting it would turn on host bridging for every
language.

## Consequences

The cost is that a forgotten opt-in yields neither results nor an error. If the
editor also runs the same server directly, its work and results are duplicated,
which kakehashi does not detect.

## More Information

See the [specification](../specs/host-document-bridge.md).

### Related Decisions

- [language-server-bridge](language-server-bridge.md)
- [cross-layer-aggregation](cross-layer-aggregation.md)
- [wildcard-config-inheritance](wildcard-config-inheritance.md)
