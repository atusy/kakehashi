# Bridge Routing Protocol

## Context and Problem Statement

Static configuration cannot always tell which subproject owns a file or which
servers should see it. Project tooling often can, but the bridge must choose
before it opens the document downstream. Embedding a scripting runtime in
kakehashi or repeating project logic in every editor would put that knowledge
in the wrong place.

## Decision

Ask downstream servers for project knowledge, but keep configuration,
connection ownership and document lifetimes in the bridge. A provider should
only narrow the configured choices. It need not see commands or settings.
Fall back to ordinary routing if nobody answers.

Decide at open time and keep the choice for the document's lifetime. Only
downstream opening should wait, and a late answer must not resurrect a closed
document.

**Proposed limits:** constrain provider-selected folders to allowed roots and
resolve conflicts by explicit provider order, independent of feature priority.
A race would make routing depend on timing. These limits are design goals,
not guarantees of the current implementation.

## Consequences

Routing is a hint, not access control. A faulty provider can suppress useful
servers. Keeping the choice fixed avoids moving live documents between servers
but lets decisions go stale.

## More Information

See [Current routing and proposals](../specs/bridge-routing-protocol.md).

### Related Decisions

- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md)
- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
- [language-server-bridge](language-server-bridge.md)
- [bridge-client-control-protocol](bridge-client-control-protocol.md)
