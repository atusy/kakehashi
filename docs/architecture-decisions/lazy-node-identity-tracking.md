# Lazy Node Identity Tracking

## Context and Problem Statement

Every edit produces a new Tree-sitter tree, but clients hold nodes and the bridge
holds virtual documents across edits. If an identity silently moves to another
node, a client acts on the wrong code. If identities end too readily, typing in a
code block makes its language server reopen the document and start over.

## Decision

Track identity outside the tree. The tracker assigns an
opaque identity when a node is first requested, so memory follows the nodes in
use rather than the size of the tree. It carries identities across edits by
position: a node continues while its start survives, and its identity ends when an
edit covers that start. When the evidence is unclear, the identity ends.

Identity is scoped to the whole parse layer, including its exact included ranges.
Language and depth alone cannot separate overlapping regions or Markdown inside
Markdown.

For bridge regions, the edit only predicts where a region went, and the next parse
decides which identity continues. Typing at the start of a block thus need not
reopen its document. An identity says which region this is, not that its text is
unchanged, so consumers must check separately that an answer is current.

## Consequences

Some nodes that look unchanged to the user still lose their identity, for example
when their opening delimiter is edited. Splitting or joining blocks reopens their
virtual documents.

## Considered Options

Ending every identity that overlaps an edit would be simpler, but would lose a
block whenever its contents change. Matching old and new trees by structure is
expensive and has no clear rule for sameness.

## More Information

See the [specification](../specs/lazy-node-identity-tracking.md).

### Related Decisions

- [node-reference-protocol](node-reference-protocol.md)
- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
