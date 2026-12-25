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

**Zero-length edits**: When `edit.start == edit.old_end`, preserve identity **only if** the node's START in the new tree is unchanged from the old tree. Without the new tree, a node id an insert touches at its START is invalidated. A bridge injection region is instead kept at its START and grown by the insert, and the region batch below confirms it against the new tree.

**Kind stability**: If a node's kind changes (even with the same START), invalidate the identity.

**Position sync requirement**: When identities are preserved, the node's positional data must be re-synchronized with the **new tree** rather than reusing stale old-tree coordinates.

For bridge injection regions the populate pass does this whenever its batch mints the reparsed tree's regions first (a batch the latch refuses leaves identity to the next one, and requests then mint inline by exact key). Its mint batch holds every region the reparsed tree has, and an edit-adjusted key can miss its node: an insert exactly at a node's END leaves the key's end in place while the node grows (a line added above a closing code fence), and a text diff knows nothing of the new tree. A batch key that matches no tracked key takes over the one tracked key that matches no batch key when both share START, kind and layer and an edit since the last batch began at the tracked key's end: that is the edit the adjusted key mispredicts, and without one a longer node at the same START is another node the query now captures (edits that keep every length can move a capture from an inner expression to the outer one). With more than one candidate on either side, or a batch key that ends before the tracked one (a new region that took the START while the old one moved on), no pairing is trusted and the batch mints anew. Nor is one trusted across a query reload: a replaced injection query can capture another node at the same START with no edit at all (the outer of two nested expressions), so only a batch of the same settings generation as the last one re-keys. The batch then retires every region key it does not hold, so a key an inline mint left at shifted coordinates, or one a region left when minted anew, cannot stand as a second candidate at a START in a later batch. Node ids clients hold (node-reference-protocol) are not re-synchronized: only the region batch knows the full set it pairs against.

This is the parse pass's batch only (`OtherNamedLayers::Retire`). Regions can also be resolved outside a parse, for example when an injection pass or a diagnostic pull finds none on the snapshot. Such a resolution may not name every region, and may still use the query from before a reload. It therefore only looks up or mints the ids of the regions it names (`OtherNamedLayers::Keep`), and neither re-keys nor retires anything. Normally the parse pass's batch has run before, because the tree is published after it, and the ids are found by exact key. If that batch was refused for this text (another document closed or a reload began during the pass), a region whose key the edit mispredicted gets a new id there. The next batch confirms that id if the region still matches its key, and retires the old one. If another edit at the region's end comes first, both keys are candidates, and the region gets one more new id. Each new id costs a reopening of the virtual document, but the resolution hands no id on.

This matches AST semantics: a `fenced_code_block` remains the "same" block when you edit its contents, because the opening ``` marker (START) defines the block's identity.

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

Both maps are kept in sync on `get_or_create`, `apply_input_edits`, the region batch's re-key and retirement, layer and scope reconciliation, and `didClose`. The reverse direction is required because clients hold ULIDs as opaque references and have no way to reconstruct positions on their own.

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
- **Correct invalidation**: Nodes whose START lies inside the old edit range are explicitly removed
- **Clean node lifecycle**: node-ID entries die with `Document` on `didClose`;
  only the bounded-per-URI lifecycle marker described above remains
- **AST-aligned semantics**: START-based identity matches structural intuition

### Negative

- **Lookup table rebuild**: After edit, reverse lookup must be rebuilt
- **Nested nodes**: Multiple nodes at same position require the `(start, end, kind, layer)` tuple for uniqueness (see [Node Uniqueness Key](#node-uniqueness-key))
- **Injection restructuring churn**: a changed language, depth, or included-range geometry that no longer matches the shifted tree scope makes held IDs resolve to `null`; clients re-acquire them. Edits at a scope boundary also retire its interior IDs.
- **START edits invalidate**: Editing a code block's opening delimiter invalidates its ID
- **START shifts outside range**: Nodes whose START shifts due to earlier edits are preserved
- **Identity is a prediction the tree can overrule**: a key is adjusted from the edit alone. A region whose START the tree moves (text typed at its START that the tree places before the node, a whole-document replacement that re-indents it), or one the region batch cannot pair unambiguously, is minted under a new ID; the old pair is named by no edit and is retired by a region batch (usually the very batch that mints its successor; a later one when that batch was refused and a request minted inline) or by `didClose`. Whatever holds a resource per ID must therefore ask the current tree which IDs exist rather than wait to be told one ended: the bridge closes the virtual documents of regions its injection pass no longer finds
- **Node ids still end on a START insert**: outside bridge regions, an insert at a node's START invalidates it even when the new tree keeps that START, and an insert at its END leaves a key the new tree may not match
- **A region id can pass between nested captures of one kind**: identity is inferred from positions, not read from the tree. A query that captures nested nodes of one kind at one START (an expression and its parent) can, after an edit at the inner one's end or a START insert, hand the inner region's id to the outer node, though the inner node still exists uncaptured. This is accepted: a virtual document is synchronized with its region's whole text on every change, so the server receives the outer node's exact text as an edit of the document and holds exactly one document per live region; nothing stale or duplicated survives. Telling a grown node from a newly captured ancestor would need the tracker to read the tree, and injection queries capture content nodes (fences, strings, raw blocks), which do not nest this way.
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
| **Invalidation** | START-priority boundary-based |
| **Storage** | Per-document |
| **Indexing** | Bidirectional (`PositionKey ↔ Ulid`) |
| **Core rule** | `node.start ∉ [edit.start, edit.old_end)` → identity preserved |
| **Invalidate vs not-found** | Indistinguishable by design (no tombstone) |
