# Captures Protocol

## Context and Problem Statement

Sticky context, folds, and textobjects need query results again on every cursor
move, scroll, and edit. When the client supplies the query text, as with the
earlier `kakehashi/query`, it resends the query each time, and the server has no
stable identity under which to cache a result or compare it with the next one.

## Decision

Let the server own the queries. A client names a kind, which the server
resolves to a query file on its search paths. That name gives successive results
a common identity, so the server can send deltas, and a new kind needs a file
rather than a code change. Client-supplied queries are replaced, not kept
alongside, because the real consumers all use named assets.

Results keep whole query matches instead of a flat list of captures. Only the
query knows that `@context` and `@context.end` belong together, and a client
could not reliably recover that from ranges. Nodes in a result are the same
handles that the node protocol uses, so there is no second notion of node
identity.

Deltas compare positions in a deterministic match order that the server
maintains. Deltas by node identity would make every client reconstruct that
order.

## Consequences

The server still computes the full result for each delta, so deltas save only
bandwidth. Trying out a query requires a file on a search path.

## More Information

See the [specification](../specs/captures-protocol.md).

### Related Decisions

- [node-reference-protocol](node-reference-protocol.md)
- [capture-text-metadata](capture-text-metadata.md)
- [parse-snapshot-architecture](parse-snapshot-architecture.md)
