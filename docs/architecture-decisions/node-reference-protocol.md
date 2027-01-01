# Node Reference Protocol

## Context and Problem Statement

Clients need to select an enclosing function or follow a node while typing.
Positions become stale on the next edit. Parsing on the client would require
bundling Tree-sitter and repeating the server's parsing and injection logic.

## Decision

Expose the server's syntax trees through small operations on opaque node handles.

### `NodeInfo` Type

Give each node an identity that can survive edits. Return only that identity
and the node kind on navigation; fetching ranges, text and other properties
separately keeps traversal cheap.

Mirror Tree-sitter's accessors so clients need not learn a second vocabulary.
Choose a language layer at entry and keep navigation inside it. Crossing from
an injected tree to its host implicitly would leave clients guessing which
language they are navigating.

## Consequences

The cost is extra round trips for clients reading many nodes. Query results can
carry properties in bulk instead (see captures-protocol). Retaining identities
also costs memory, so discard them when they end rather than keeping a history
to explain failed lookups.

## More Information

See the [node reference specification](../specs/node-reference-protocol.md) for
layers, coordinates, boundaries, navigation and failed lookups.

### Related Decisions

- [lazy-node-identity-tracking](lazy-node-identity-tracking.md)
- [captures-protocol](captures-protocol.md)
