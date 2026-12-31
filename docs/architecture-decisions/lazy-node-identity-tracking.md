# Lazy Node Identity Tracking

Give a node an opaque ULID when it is first requested, and end that identity when
an edit covers the node's start. Other edits move or resize its recorded range.

Every edit produces a new Tree-sitter tree, but clients holding a node and the
bridge holding a virtual document need identities that survive. An identity must
stay correct or end; it must never move to another node.

Where a node begins is the best available sign of which node it is. Ending every
identity that overlaps an edit would lose a code block whenever its contents
change, and matching old and new trees by structure is expensive and has no clear
rule for sameness. Assigning on demand keeps memory proportional to the nodes in
use.

Within a document, a node is keyed by its range, kind, and layer. The layer is
the whole parse scope: language, depth, and exact included ranges. Language alone
cannot separate Markdown inside Markdown, and overlapping regions can share both
language and depth.

## Bridge regions

A new region identity makes a language server reopen the document and analyze it
from scratch. Typing at the first column of a block must not cause that, so for
regions an edit only predicts the range and the next parse decides which identity
continues. When a block is split, no part inherits the identity, because cached
diagnostics move with it and could be about the other part.

A kept identity says which region it is, not that its text is unchanged. Answers
for older text must be refused by checking the text or version.

## Trade-offs

Editing a node's opening delimiter or changing how injections nest ends identities,
even if the nodes look unchanged to the user. Splitting or joining blocks reopens their virtual
documents.

## Decision–Implementation Gap

Text inserted exactly at a node's start should end the identity only if that start
changes in the new tree. The tracker cannot see the new tree at that point, so it
always ends the identity. This may end too many, but never keeps a wrong one.

The [node identity specification](../specs/lazy-node-identity-tracking.md) lists
the rules for each kind of edit and the known limits.

## Related Decisions

- [node-reference-protocol](node-reference-protocol.md)
- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
