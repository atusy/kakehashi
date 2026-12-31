# Node Reference Protocol

Expose the server's syntax trees through small operations on opaque node handles.
A client can select an enclosing function or follow a node while typing without
bundling Tree-sitter or repeating the server's parsing and injection logic.

## `NodeInfo` Type

Positions become stale on the next edit. Give the node an identity that can
survive edits instead. Return only that identity and the node kind on navigation;
fetching ranges, text and other properties separately keeps traversal cheap.

Mirror Tree-sitter's accessors so clients need not learn a second vocabulary.
Choose a language layer at entry and keep navigation inside it. Crossing from
an injected tree to its host implicitly would leave clients guessing which
language they are navigating.

The cost is extra round trips for clients reading many nodes. Query results can
carry properties in bulk instead (see captures-protocol). Retaining identities
also costs memory, so discard them when they end rather than keeping a history
to explain failed lookups.

See the [node reference specification](../specs/node-reference-protocol.md) for
layers, coordinates, boundaries, navigation and failed lookups.

## Related Decisions

- [lazy-node-identity-tracking](lazy-node-identity-tracking.md)
- [captures-protocol](captures-protocol.md)
