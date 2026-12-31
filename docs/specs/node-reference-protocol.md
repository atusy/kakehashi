# Node Reference Protocol Specification

This document describes the implemented rules of `kakehashi/node*` that need more detail than
[Language Features § `kakehashi/*` methods](../language-features.md#kakehashi-methods), which
lists the methods and their results. The reasons are in the
[node-reference-protocol ADR](../architecture-decisions/node-reference-protocol.md).

## Position Encoding

- Methods that take or return a `Position` always use UTF-16, also if the client offers other
  encodings.
- Methods with `byte` in their name, and `kakehashi/node/byteRange`, use UTF-8 offsets into the
  host document, also for nodes in an injected tree.

## Half-Open Intervals

`kakehashi/node` returns the smallest node, named or anonymous, that contains the position in the
selected layer. A node contains its start but not its end. An injected layer follows the same
rule for each of its included ranges, so text that is left out of it, such as the `> ` of a
quoted code block, does not belong to that layer.

### End-of-Document Exception

At the end of a document that is not empty, a node that ends there does contain the position, and
the smallest such node is returned. The position itself is not moved. An empty document, a position
beyond the end, and a tree whose root ends earlier give `null`.

### Difference from bridged requests

Completion, signature help, linked editing, and on-type formatting ask where the user is typing.
For them, a cursor directly behind an embedded region also counts as inside, if

- no other region contains the position, and
- the region ends in the middle of a line or at the end of the document.

A cursor on the closing fence of a code block is therefore outside for these requests, too. All other
bridged requests use half-open ranges. Bridged requests also treat a region as one continuous range,
including text such as `> ` that `kakehashi/node` leaves out.

## The `injection` Parameter

With the layers at the position as `[host, 1, 2, …, deepest]`:

| Value | Layer |
|---|---|
| absent, `false`, `0` | host |
| `true` | deepest, which is the host if nothing is embedded |
| `n > 0` | exactly layer `n` |
| `n < 0` | counted from the deepest, which is `-1` |

A number without a matching layer gives `null`. So do an explicit `null`, a fraction, and any other
type.

A request for an injected layer can wait while a missing grammar for that position is loaded or
installed.

## Navigation Methods

Results belong to the same tree as the given node. The root of an injected tree has no parent or
siblings, even if a host node has the same range and kind. Children are returned in document order.

### Empty children

`children`, `namedChildren`, and `childrenByFieldName` return `[]` if the node has no matching
children, and `null` only if `id` cannot be resolved.

### Lookup by range

- `firstChildForByte` returns `null` for a byte outside the node.
- The range lookups require `node.start ≤ start ≤ end ≤ node.end` and return `null` otherwise.
- In an injected tree, the queried byte, or the first and last byte of a queried range, must belong to
  the layer. A range may span text that is left out in between.
- The lookups by `Position` return `null` for a position that does not exist, such as one behind the
  end of a line.

### Child with descendant

`kakehashi/node/childWithDescendant` takes `{ textDocument, id, descendantId }` and returns the direct
child of `id` that is or contains `descendantId`. The result is `null` if the nodes belong to different
layers, are unrelated, or are the same.

### Field names

`fieldNameForChild` and `fieldNameForNamedChild` return `{ "fieldName": null }` for a child without a
field or an index without a child. A plain `null` means that `id` cannot be resolved.

## Invalidate vs Not-Found

Methods that take an `id` return `null` alike if

- an edit ended the identity;
- the current tree has no such node anymore;
- the `id` was never issued for this document;
- the document is not open.

An `id` stays usable across edits under the rules of the
[node identity specification](lazy-node-identity-tracking.md). Closing the document ends all of its
identities.

A request takes every edit into account that the client sent before it. If the current text is not parsed when the
request looks up the tree, the answer is `null` as well. Only the first parse of a document is waited
for. The node can then still exist, so a client may try the same `id` again before it acquires a new one.

## Proposed: `namedOnly`

This parameter is **not available yet**. `kakehashi/node` is planned to accept `namedOnly`, a boolean
that defaults to `false`. With `true`, it would return the smallest *named* node in the layer that
`injection` selects.

The result would be the same as following `parent` from the smallest node to the first named one, but
in one request and without creating identities for the nodes in between.
