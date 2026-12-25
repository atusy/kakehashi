# Lazy Node Identity Tracking

**Related Decisions**:
- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md) — Virtual document model for injection regions
- [node-reference-protocol](node-reference-protocol.md) — Protocol exposing tracked node identities to clients

## Context and Problem Statement

Tree-sitter nodes are ephemeral—they are tied to the lifetime of their parent `Tree` and become invalid after incremental parsing. However, several features require stable node identities across edits:

1. **Bridge virtual documents**: Tracking which injection region a request belongs to
2. **Semantic analysis**: Correlating nodes across multiple LSP operations
3. **Debugging/logging**: Consistent node references in traces

The question is: how do we assign stable identifiers to Tree-sitter nodes that survive incremental parsing?

## Decision Drivers

* **Memory efficiency**: Large documents may have thousands of nodes; tracking all is prohibitive
* **Correctness**: Identifiers must remain valid or be explicitly invalidated after edits
* **Container stability**: Parent nodes (e.g., code blocks) should retain identity when only their contents change
* **Simplicity**: Avoid complex graph diffing algorithms
* **Lifecycle alignment**: Easy cleanup when documents close (`didClose`)

## Considered Options

1. **Eager assignment**: Assign IDs to all nodes on parse
2. **Position-based tracking**: Use `(start_byte, end_byte)` as implicit identity
3. **AST diffing with tree matching**: Match nodes across old/new trees using structural similarity
4. **Lazy assignment with range-overlap invalidation**: Assign IDs on-demand, invalidate any node overlapping the edit range
5. **Lazy assignment with START-priority boundary-based invalidation**: Assign IDs on-demand, invalidate only nodes whose START boundary is inside the edit range

## Decision Outcome

**Chosen option**: "Lazy assignment with START-priority boundary-based invalidation" (Option 5), because it balances memory efficiency (only tracked nodes consume resources), correctness (nodes with changed START boundaries are invalidated), and container stability (parent nodes retain identity when only their contents change).

### Key Behaviors

1. **Lazy assignment**: IDs are assigned only when requested (e.g., `node.id()`)
2. **ULID format**: Universally Unique Lexicographically Sortable Identifiers
3. **START-priority invalidation**: Only nodes whose START position changes (inside the old edit range) are invalidated
4. **Container preservation**: Parent nodes that contain the edit range retain their ID
5. **Per-document storage**: `NodeTracker` lifecycle matches `Document` for easy `didClose` cleanup

### Invalidation Strategy: START-Priority

This is the rule for node IDs. Bridge regions deviate from it, see [below](#bridge-regions-the-tree-decides).

The key insight is that a node's **identity** is primarily tied to its **START boundary**. The START position defines "where this node begins" and is the primary anchor for identity. The END boundary can shift as contents change.

**Coordinate requirement**: `edit.start`/`edit.old_end` and `node.start` must be in the **same old-tree coordinate system** (e.g., Tree-sitter byte offsets). When edits originate in a different coordinate system (e.g., LSP positions), they must be converted before applying this rule.

```
                      edit range
                      |←──────→|
                      ↑        ↑
                   edit.start  edit.old_end

Node A: |←───────────────────────────→|  ✓ KEEP (adjust end)
Node B: |←────────────────→|              ✓ KEEP (end absorbed)
Node C:                |←────────────→|  ✗ INVALIDATE (start inside)
Node D:                  |←──→|          ✗ INVALIDATE (fully inside)
Node E:                          |←────→|  ✓ KEEP (adjust position)
Node F: |←──→|                             ✓ KEEP (unchanged)
```

All "KEEP" cases preserve the node's ULID. Position/size adjustments are applied as needed.

**Rule**: Using the **old tree** coordinates, a node's identity is preserved unless its START boundary **changes**. Invalidate only nodes whose START is inside `[edit.start, edit.old_end)` (i.e., nodes whose START is directly touched by the old edit range). This preserves nodes before **and after** the edit range (e.g., Node E), and avoids invalidating nodes when an edit occurs *at* their START but does not move it.

**Zero-length edits**: When `edit.start == edit.old_end`, preserve identity **only if** the node's START in the new tree is unchanged from the old tree.

**Kind stability**: If a node's kind changes (even with the same START), invalidate the identity.

**Position sync requirement**: When identities are preserved, the node's positional data must be re-synchronized with the **new tree** rather than reusing stale old-tree coordinates.

This matches AST semantics: a `fenced_code_block` remains the "same" block when you edit its contents, because the opening ``` marker (START) defines the block's identity.

### Bridge Regions: the Tree Decides

An injection region's ID keys the virtual document a downstream server holds. A new ID means that the server gets a `didClose` and a `didOpen` and analyzes the text from scratch, so typing in a block must not cost its ID. The START rule is too strict for that: text typed at the first column of a code block changes the block's text, not which block it is.

An edit alone does not say whether text put at an edge belongs to the region. For region keys, the edit therefore only moves the range, and widens it where it leaves an edge open: text inserted at either edge is included, but not text that replaced something next to the block, and a START that was replaced moves to the start of the edit. The tree can still have the region elsewhere, for example up to the next fence after the closing one was deleted. The ID ends there only if one edit covered the whole region, or all but its last byte, because what is there now is another text, or if several regions of one kind and layer land on the same range.

The parse pass then knows every region of the new tree. Its batch (`OtherNamedLayers::Retire`) pairs regions with tracked keys of the same kind and layer:

1. by exact key;
2. otherwise a region and a key that both lack a partner, if they overlap each other and no other region, and if the block lost no text at either edge. Every region counts as another one, whatever its kind and language and also if it has a partner. Text is lost if more than whitespace lies between an edge of the region and that of its key.

START plays no part here. It can move although the block is the same one: a new line behind the opening fence, or a first line deleted in a list or a comment. And it can stay although the text is another block's: when a block is pasted at the first byte of another one, the first part has the old START, while the old text is in the last.

A block that lost text at an edge may have been split, or its opener or closer may have moved. The bridge moves cached diagnostics along with the ID, and those of the lost part would then be shown on text they are not about, or twice. The other part need not be a region at once: while a split is typed, the rest is prose for a few keys. Closing the fence of a new block looks the same, so this opens the block anew once. So does adding or deleting the first line of a block in a quote, where a `> ` stays in front.

Everything else gets a new ID, and every region key outside the batch is dropped, so keys do not pile up as false candidates. The batch is refused before it changes anything if an edit or a close came after the pass began, if the pass belongs to an older lifetime of the document, or if a reload began or finished after the pass did. A pass that begins and ends while the queries are being swapped is not refused. It can end IDs that the new query would have kept, but it cannot pass one on to other text, and the reload has the documents it affects parsed again.

A batch from outside the parse pass (`OtherNamedLayers::Keep`) need not name every region. It uses exact keys only, and neither passes an ID on nor drops one.

**A kept ID does not vouch for text.** An answer computed for the old text can arrive after any edit, also one in the middle of a block, where the ID was always kept. A kept ID refuses no such answer. What can refuse it is a check of the block's text, the document version or the host revision. These have no such check, and an edit at the edge of a block now meets them like one in its middle always did:

- An unversioned edit, or the selection of a `window/showDocument`, that the server computed for the old text, but that arrives after the new text was sent. It cannot be told from a current one, even if the server has read the new text by then.
- Arguments of a command can carry positions, which only the server understands.
- A completion item from an older list is resolved with the range it had then, as long as the block starts at the same place.
- Pushed diagnostics are shown until the server's next push, moved along with the block. A server that checks only on open and save pushes at the next save.

Node IDs that clients hold (node-reference-protocol) follow the START rule only.

### Node Uniqueness Key

Multiple nodes can share the same START byte position (e.g., a `document` node, `section` node, and `paragraph` node all starting at byte 0). To ensure unique identification, the `NodeTracker` uses a composite key:

```
Key = (start_byte, end_byte, kind, layer)
```

| Field | Purpose |
|-------|---------|
| `start_byte` | Primary identity anchor (per START-priority rule) |
| `end_byte` | Disambiguates nested nodes at same start position |
| `kind` | Disambiguates nodes with identical spans but different types |
| `layer` | Disambiguates host vs injected nodes that share an identical span **and** kind (tree-scope token; `0` = host) |

**Example**: At position 0-100, three nodes might exist:
- `(0, 100, "document", 0)` → ULID_A
- `(0, 100, "section", 0)` → ULID_B
- `(0, 50, "paragraph", 0)` → ULID_C

All three have distinct keys and receive separate ULIDs.

#### Why `layer` is part of the key

`kind` alone was originally assumed sufficient to separate co-located nodes from
different injection layers — "a Markdown `code_fence_content` vs a Python
`module` differ by kind". That assumption breaks under **recursive same-language
injection**: a ```` ```markdown ```` block injected into a Markdown host produces
a `paragraph` (or any node kind) at the **same span and kind** in both the host
tree and the injected tree. Without `layer`, both collapse to one ULID, and
navigation (node-reference-protocol) can no longer
tell which language tree the ID belongs to — violating that protocol's per-layer
Scope rule. Adding `layer` makes the host and injected nodes distinct ULIDs,
eliminating this collision **within a single parse**. (It does not by itself make
a held ULID survive an edit that restructures the nesting — see the considered
options below and the "Injection restructuring churn" consequence.)

`layer` is **internal**: it lives only inside `PositionKey`. Clients receive an
opaque ULID and never see the layer, so its representation can change without any
protocol-visible effect.

**Scope — bridge regions and navigable nodes**: bridge injection alternatives
use their own named discriminators in the upper half of the numeric layer
space. Navigable injected trees use tokens below that boundary; host nodes
keep `0`. A bridge region's identity and an injected syntax tree's identity
serve different consumers and are not interchangeable.

##### Layer discriminator: considered options

1. **Language name** cannot distinguish recursive same-language layers or
   overlapping siblings parsed by the same grammar.
2. **Containing region ULID** follows a content node through edits, but a
   parsed tree can combine multiple regions or inherit excluded ranges from
   its ancestors. One region alone does not describe that tree's parse inputs.
3. **Injection depth** was the original choice. It distinguishes host and
   nested layers, but captures visits overlapping siblings at the same depth,
   whereas cursor selection chooses only the smallest containing region.
   Their identical node tuples could share an ID and resolve in the wrong
   sibling (#350).
4. **Resolved tree scope** is now chosen: `(language, depth, included byte
   ranges)`, with exact ranges rather than a hash-only identity. A URI-owned
   registry assigns an internal token to each scope. Equal scopes parse the
   same host text with the same grammar and included ranges; distinct siblings
   receive separate tokens even when their captured node tuples coincide.

Captures reserves a scope and mints its nodes under the same edit/lifetime
latch. A stale walk only looks up existing scopes and IDs. Cursor-based node
selection still chooses the smallest containing layer, but records its full
scope. Navigation resolves that scope among all current candidates, pruning
regions that do not contain its first included byte; it never substitutes the
smallest sibling. Host resolution remains a direct tree lookup.

The registry shifts scope ranges under the same lock as node coordinates.
Replacing an included range's start or collapsing its range retires that
scope and its nodes. Ordinary edits before a range shift it, and interior
edits update its end, preserving its token. A current injection query must
still produce the full shifted scope for a held ID to resolve. A changed
language, nesting depth, or included-range geometry therefore returns `null`
unless it matches the recorded scope.

Node coordinates and scope are read together. Tokens are not reused within a
URI lifetime, so a delayed navigation cannot mint into a different scope after
its old one is retired. If an edit makes two scopes equal, both existing tokens
remain resolvable and new mints choose one surviving token. Scopes without live
nodes are reclaimed during edit processing; closing the document releases the
URI registry. A current full-injection captures walk also retires scopes proven
absent from its tree geometry together with their node IDs. This
keeps repeated boundary changes from accumulating obsolete scopes whose interior
nodes survive ordinary edit adjustment. Geometry includes trees without the
requested kind query. Unavailable grammar/parse branches preserve scopes with
matching root geometry and possible descendants whose included ranges lie fully
within that branch; unrelated absent scopes can still be reclaimed. Range-only,
cancelled, and stale walks cannot prune. Edit, incarnation, query-generation,
and reload checks protect retirement. For documents with tracked injected scopes,
the node entry point also reconciles full geometry after edits or query-generation
changes, including requests that now select the host or an unavailable layer.
This reclaims removed trees even when their old ranges did not move. It reuses
the snapshot layer cache; repeated requests keep their cursor-local walk after
reconciliation succeeds for the current generation. A pending flag preserves
reconciliation while unknown branches retain otherwise absent scopes or a walk
loses final admission. The cost is one scope record
per distinct retained parse scope and range adjustment alongside node adjustment.

**Invalidation with composite keys**: node START-priority invalidation remains
unchanged. Position adjustment preserves the token while updating the scope's
ranges; scope-boundary invalidation also retires its interior node IDs. Clients
re-acquire after `null`, including when an edit changes injection nesting.

### Bidirectional Indexing

To support reverse lookups (e.g., `kakehashi/node/text` resolving `ULID → range`), `NodeTracker` MUST maintain a bidirectional index:

```
forward:  PositionKey → Ulid    (assignment / dedup)
reverse:  Ulid → PositionKey    (text/range resolution, parent/children navigation)
```

Both maps are kept in sync on `get_or_create`, `adjust_for_edits`, and `didClose`. The reverse direction is required because clients hold ULIDs as opaque references and have no way to reconstruct positions on their own.

Each pair also carries the document **incarnation** that minted it. `didClose`
passes the closing incarnation to `NodeTracker`; cleanup removes entries from
that lifetime while retaining entries with a newer incarnation. This matters
when a fast reopen parses and mints before the raced close reaches tracker
cleanup: pre-close ids still become indistinguishable from never-issued ids,
while ids already published by the reopened snapshot remain resolvable.
Incarnation is metadata, not part of the position uniqueness key, so a node at
the same position in a new lifetime receives a fresh ULID.
The tracker also records the URI's current open incarnation (or a lightweight
closed marker). This closes the post-cleanup window where a direct reader that
passed liveness before `didClose` could otherwise recreate an old-lifetime
entry; the closed marker contains no node IDs and is replaced on `didOpen`.
Markers are deliberately retained for the process lifetime: one `Url` plus one
optional `u64` per distinct URI ever closed (`O(U_closed)`), with no node IDs,
text, trees, or per-edit growth. Removing a marker would reopen the exact stale
direct-mint resurrection window it guards; a future bounded lifecycle-epoch
store may replace this conservative trade-off if URI churn becomes measurable.

**Invalidate semantics**: When a node's START falls inside the edit range, both entries are removed. After removal, the ULID is **indistinguishable from "never issued"** — by design, no tombstone is kept, so memory stays bounded to live nodes only.

## Example: Markdown Code Block

``````markdown
# Title

```python
print("hello")       ← EDIT HERE
```

More text
``````


**Edit**: Change `print("hello")` to `print("hello world")`

| Node | Condition | Result |
|------|-----------|--------|
| `fenced_code_block` | contains edit (START before edit) | ✓ KEEP |
| `code_fence_content` | fully inside edit | ✗ INVALIDATE |
| `paragraph` ("More text") | after edit | ✓ KEEP (position adjusted) |

**The code block's ID is preserved** even though its contents changed.

**Zero-length insert example**: Inserting text at the exact START of `code_fence_content` preserves identity only if the START in the new tree is unchanged.

## Consequences

### Positive

- **Memory efficient**: Only requested nodes are tracked (O(k) where k = tracked nodes)
- **Container stability**: Parent nodes retain ID when contents change
- **Continuity while typing**: A bridge region keeps its virtual document through most edits at its edges
- **Correct invalidation**: Nodes whose START lies inside the old edit range are explicitly removed
- **Clean node lifecycle**: node-ID entries die with `Document` on `didClose`;
  only the bounded-per-URI lifecycle marker described above remains
- **AST-aligned semantics**: START-based identity matches structural intuition

### Negative

- **Lookup table rebuild**: After edit, reverse lookup must be rebuilt
- **Nested nodes**: Multiple nodes at same position require the `(start, end, kind, layer)` tuple for uniqueness (see [Node Uniqueness Key](#node-uniqueness-key))
- **Injection restructuring churn**: a changed language, depth, or included-range geometry that no longer matches the shifted tree scope makes held IDs resolve to `null`; clients re-acquire them. Edits at a scope boundary also retire its interior IDs.
- **START edits invalidate**: Editing a code block's opening delimiter invalidates the ID of its node
- **START shifts outside range**: Nodes whose START shifts due to earlier edits are preserved
- **Identity is a prediction the tree can overrule**: a key is adjusted from the edit alone, and a lookup after the reparse matches only a node at exactly that key. A node id whose node the tree has elsewhere stays tracked until `didClose` but resolves to nothing. A bridge region that the batch cannot pair gets a new ID, and no edit names the old one. Whatever holds a resource per ID must therefore ask the current tree which IDs exist rather than wait to be told one ended: the bridge closes the virtual documents of regions its injection pass no longer finds
- **Splitting or joining blocks ends their IDs**: typing the closing fence of a new block does this once, because the unclosed block had run into the text behind it
- **Little text can be all of a block**: deleting the only character of a line that is a whole block ends the ID, and so does undoing the first text put into a blank block
- **Text inserted directly behind a block can end its ID**: the key includes that text. If the tree has it outside the block, it looks like text the block lost
- **Regions pair by position, not content**: a block whose text is replaced by several edits, or nearly all of it by one, keeps its ID. A last line break of one byte does not count, because selecting the lines of a block leaves it out. An indent in front of the closer, or a CRLF, does count. Its server receives the new text as a change of the document
- **A refused batch can cost an ID**: a request then resolves the regions by exact key. If text was put at an edge of a block and the tree has it outside, that mints a new ID before a pass can pair the old one
- **A closed document can return under its ID**: a document also closes while its region keeps the key, because the bridge was turned off for its language, the host's injection query is gone, or the batch that would have dropped the key was refused. When the region comes back, its document opens under the same URI with versions that start over, so a versioned edit from before the close passes the version check. Ending the ID would not be enough, because a region can return without any edit; the versions would have to continue
- **Injection region reordering**: When code blocks are inserted or deleted above tracked injection regions, those regions' container nodes are preserved (START unchanged), but their ordinal position changes. Systems relying on positional region IDs (e.g., `region-0`, `region-1`) must handle URI changes via close/reopen cycles

### Neutral

- **ULID choice**: Sortable and unique; could use UUID instead
- **Thread safety**: Requires synchronization (same as `Document` access)
- **Multiple edits**: This architecture extends naturally to batch edits by applying the same logic per edit

## Alternatives Considered

### Option 1: Eager Assignment

Assign IDs to all nodes when the tree is parsed.

* Bad, because **O(n) memory** for all nodes (large documents have 10,000+ nodes)
* Bad, because most IDs are never used

### Option 2: Position-Based Tracking

Use `(start_byte, end_byte)` as implicit identity without explicit IDs.

* Bad, because **no stable identity**—same position after edit could be different node
* Bad, because consumers cannot cache by ID

### Option 3: AST Diffing with Tree Matching

Use structural similarity algorithms to match nodes across old/new trees.

* Bad, because **computationally expensive** (tree matching is O(n²) or worse)
* Bad, because **semantic ambiguity**—what makes two nodes "the same"?

### Option 4: Lazy Assignment with Range-Overlap Invalidation

Invalidate any node whose range overlaps with the edit range.

* Bad, because **invalidates parent nodes**—editing inside a code block invalidates the block itself
* Bad, because **poor for container tracking**—injection regions lose ID on content edit

## Summary

| Aspect | Decision |
|--------|----------|
| **Assignment** | Lazy (on-demand) |
| **Identifier** | ULID |
| **Uniqueness key** | `(start_byte, end_byte, kind, layer)` |
| **Invalidation** | START-priority boundary-based; bridge regions: decided by the tree |
| **Storage** | Per-document |
| **Indexing** | Bidirectional (`PositionKey ↔ Ulid`) |
| **Core rule** | `node.start ∉ [edit.start, edit.old_end)` → node identity preserved |
| **Invalidate vs not-found** | Indistinguishable by design (no tombstone) |
