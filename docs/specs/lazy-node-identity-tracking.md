# Node Identity Specification

This document describes how node and region identities behave across edits, as
implemented. The reasons are in the
[lazy-node-identity-tracking ADR](../architecture-decisions/lazy-node-identity-tracking.md).

Offsets are UTF-8 bytes in the text before the edit. An edit replaces
`[edit.start, edit.old_end)`. Several edits in one change apply one after another.

## Nodes

| Node relative to the edit | Identity |
|---|---|
| Ends at or before the edit | Kept, unchanged |
| Starts before the edit and ends after it | Kept, end adjusted |
| Starts before the edit and ends inside it | Kept, end moved to the end of the edit |
| Starts inside the edit | Ended |
| Starts at or after the end of a replacement or deletion | Kept, moved |
| Starts exactly where text is inserted | Ended (see the ADR's gap section) |

For example, replacing the text inside this block keeps the identities of the
`fenced_code_block` and of the paragraph below it. It ends the identity of a node that
begins inside the replaced text.

````markdown
```python
print("hello")
```

More text
````

A kept identity resolves only if the current tree has a node with the adjusted range
and the same kind, in the same layer. Otherwise the lookup finds nothing, even though
no edit ended the identity.

For a node in an injected tree, the layer has to match as well: language, depth, and
included ranges after adjustment. Replacing the start of one of the layer's included
ranges ends every identity in that layer.

Closing the document ends all of its identities. Reopening it issues new ones, also for
nodes at the same positions.

## Bridge regions

An edit moves the recorded range of a region. Text inserted at either edge is counted as
part of the region until the next parse. The identity ends at once if a single edit
covers the whole region, or all of it except the last byte, or if several regions of one
kind and layer end up with the same range.

The next parse then assigns identities to the regions of the new tree:

1. A region at exactly the recorded range keeps the identity.
2. An unmatched region takes over an unmatched identity of the same kind and layer if
   the two overlap each other and no other region, and if only whitespace was lost at
   the edges.
3. Every other region gets a new identity, and identities without a region are dropped.

A parse that was overtaken by an edit, a close, or a reload of the queries does not
change any identity.

### Known limits

- Regions are matched by position, not by content. A block whose text is replaced by
  several edits keeps its identity, and its server sees a change of the document.
- Deleting the only character of a block ends its identity.
- A request that resolves regions before the next parse uses exact ranges only, so it
  can issue a new identity where the parse would have kept the old one.
- A virtual document that was closed while its region kept the identity reopens under
  the same URI, and its versions start over. A versioned edit from before the close can
  therefore pass a version check.

Some answers cannot be recognized as computed for older text:

- unversioned edits and `window/showDocument` selections that arrive after the new text
  was sent;
- positions inside command arguments, which only the server understands;
- a completion item from an older list, which is resolved with its original range while
  the block still starts at the same place;
- pushed diagnostics, which move along with the block until the server's next push.
