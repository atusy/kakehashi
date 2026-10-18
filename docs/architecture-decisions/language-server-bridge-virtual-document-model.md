# Language Server Bridge Virtual Document Model

## Implementation Status

Isolated virtual documents remain the default. Query-authored
`#set! injection.combined` patterns are implemented: captures from the same
query pattern and language share one bridge virtual document, with host-only
gaps masked by coordinate-preserving whitespace. The separately proposed
user-facing `isolation=false` configuration remains deferred.

## Context

When bridging LSP requests for injection regions (see language-server-bridge), we need to represent injection content to language servers. A host document may contain multiple injection regions of the same language (e.g., multiple Rust code blocks in Markdown).

The key question: **Should multiple injections of the same language be isolated (each in its own virtual document), or combined into a single virtual document?**

This decision affects:
- Symbol conflict handling (multiple `fn main()` definitions)
- Cross-block reference resolution
- Offset translation complexity
- Compatibility with different use cases (documentation vs. literate programming)

## Decision

**Isolate injections by default (`isolation: true`), with a proposed (deferred) configurable non-isolated mode (`isolation: false`) for literate programming.**

### Isolated Mode (Default: `isolation: true`)

Each injection region becomes its own virtual document:

```
Host: file:///docs/tutorial.md
  │
  ├─▶ kakehashi:///docs/tutorial.md#injection-0.rs  (lines 5-10)
  ├─▶ kakehashi:///docs/tutorial.md#injection-1.rs  (lines 20-25)
  └─▶ kakehashi:///docs/tutorial.md#injection-2.rs  (lines 40-50)
```

#### Why Isolation by Default

| Consideration | Isolated (`true`) | Non-Isolated (`false`) |
|---------------|-------------------|------------------------|
| **Conflicts** | ✅ No conflicts—each block can have `fn main()` | ❌ Duplicate symbols cause errors |
| **Documentation patterns** | ✅ Matches reality—examples are standalone | ❌ Assumes literate programming |
| **Offset mapping** | ✅ Simple—contiguous region → contiguous virtual | ❌ Complex—non-contiguous gaps |
| **Cross-block refs** | ⚠️ Only when the downstream indexes every opened document (navigation results are then mapped back to the other block) | ✅ Would work if combined |

Real-world documentation code blocks are typically **independent examples** that would conflict if combined.

### Non-Isolated Mode (Proposed configuration: `isolation: false` — deferred)

For literate programming workflows, non-isolated mode would concatenate all injections of the same language into a single virtual document. (Query-controlled `injection.combined` ships today; this user-facing configuration remains deferred — see the note below.)

#### Fine-Grained Control: (Host, Injection) Pairs

The appropriate isolation behavior depends on **both** the host document and the injection language:

| Host | Injection | Use Case | Isolation |
|------|-----------|----------|-----------|
| Markdown | Python | Documentation examples | `true` |
| Markdown | Rust | Documentation examples | `true` |
| Org-mode | Python | Literate programming (`:tangle`) | `false` |
| `.lhs` | Haskell | Literate Haskell | `false` |

The same injection language (e.g., Python) may need different isolation behavior in different host contexts.

**Note**: Query-controlled `injection.combined` is supported independently of
this proposed configuration. User-configurable `isolation=false` remains
deferred; when added, configuration can specify isolation per `(host,
injection)` pair:

```toml
# Global default: isolate all injections
[languages._.bridge._]
enabled = true
isolation = true

[languages.markdown]
# ...

[languages.org.bridge._]
# Org-mode: disable isolation for literate programming
isolation = false
```

The `_` wildcard matches any host or injection language, enabling layered defaults (see wildcard-config-inheritance):

| Host | Bridge Config | Meaning |
|------|---------------|---------|
| `languages._.bridge._` | `isolation = true` | Global default for all pairs |
| `languages._.bridge.haskell` | `isolation = false` | Default for Haskell in any host |
| `languages.org.bridge._` | `isolation = false` | Default for any injection in org-mode |
| `languages.org.bridge.python` | `isolation = false` | Specific (host, injection) pair |

Precedence: **specific pair > host default > injection default > global default**

Note: In the deferred proposal, the `isolation` field would be configured per **host/injection pair** within the `bridge` map, not per server. The same server would handle both modes—only the virtual document structure differs.

| Isolation | Use Case | Behavior |
|-----------|----------|----------|
| `true` (default) | Documentation, tutorials | Each injection → independent virtual document |
| `false` | Literate programming (`.lhs`, org-mode tangling) | All injections of same language → single virtual document |

Remaining considerations for configurable non-isolated mode:
- The query-controlled implementation already inserts coordinate-preserving
  whitespace for host-only gaps. A configurable mode must define equivalent
  grouping boundaries without query pattern identity.
- Handle conflicting symbols gracefully (report as diagnostics from kakehashi, not language server)
- Consider block ordering annotations for explicit concatenation order

For non-contiguous combined documents, read-only bridge features remain
available. Edit-producing methods are disabled until edit translation can
validate the individual allowed host spans rather than only the combined
document's outer range; this prevents masked gaps from becoming edits over
real host text. A document prepared through virtual-document-prepare-protocol
is closed to edit-producing methods as well, contiguous or not, but for
completion, inlay hints and color presentations: they stay available on a
contiguous prepared document, their edits mapped back through its prepared
map.

#### Feature-Specific Isolation Overrides

Even when non-isolated mode is requested (`isolation: false`), some features may internally use isolated virtual documents for performance or error isolation (e.g., `semanticTokens` benefits from smaller documents and tolerates syntax errors in individual blocks). Features requiring cross-block context (e.g., `diagnostics`, `goToDefinition`) should respect the user's isolation setting.

### Virtual Document Identity

Stable identity across edits is desirable—it allows language servers to maintain state (diagnostics, symbol caches) for each injection. However, Tree-sitter node IDs may persist across incremental parses only if reused, and reuse is not guaranteed. Simple URI schemes have limitations:

| Scheme | Problem |
|--------|---------|
| Index-based (`#injection-2`) | Shifts when blocks inserted/deleted above |
| Byte-offset (`#@500-650`) | Shifts when content changes above |
| Content hash | Changes on any edit to the block |

Possible approaches:
- **User-provided labels**: Use `#| label: my-block` (Quarto/Rmd) as stable ID when present
- **Heuristic matching**: Match "similar" injections across parses (same language, overlapping range) and assign persistent IDs
- **Accept instability**: URI changes trigger close/reopen; simple but loses server-side state

The choice affects implementation complexity vs. user experience. This decision does not prescribe a specific scheme.

### Virtual Document Materialization

Virtual documents may be **logical** (in-memory only) or **materialized** (written to disk), depending on language server requirements:

```
┌─────────────────────────────────────────────────────────────────┐
│                    Virtual Document Model                        │
├─────────────────────────────────────────────────────────────────┤
│                                                                  │
│  Injection Content ──┬──▶ Logical Virtual Document              │
│                      │    (in-memory, didOpen only)             │
│                      │    For: pyright, typescript-ls           │
│                      │                                          │
│                      └──▶ Materialized Virtual Document         │
│                           (temp file on disk + project files)   │
│                           For: rust-analyzer, gopls             │
│                                                                  │
└─────────────────────────────────────────────────────────────────┘
```

**Why materialization is sometimes required**: Some language servers (notably rust-analyzer) index from the filesystem rather than relying solely on `didOpen` content. They return `null` for queries when files don't exist on disk or lack project context.

For materialized documents:
- Create temporary project structure (see language-server-bridge § Workspace Provisioning)
- Write injection content to real file
- Use real file URI in LSP communication
- Clean up on document close or server shutdown

### Virtual Document Lifecycle

1. **Creation**: When injection region is first parsed, create virtual document
2. **Materialization** (if required): Write to temp file with project structure
3. **URI**: Unique identifier—either virtual scheme or real temp file path
4. **Registration**: Send `textDocument/didOpen` to language server
5. **Wait for indexing**: For materialized documents, wait for `publishDiagnostics`
6. **Sync**: On host document change, send `textDocument/didChange` (or rewrite temp file)
7. **Save hooks** (#357): On host `willSave`/`didSave`, fan the notification out to every open virtual document (URI rewritten to the virtual one), gated per-server on `willSave` / `save` capability — see host-document-bridge. `willSaveWaitUntil` is host-only.
8. **Cleanup**: Send `textDocument/didClose` and delete temp files when injection is removed or host closes

### Server Process Sharing

One language server process handles **all virtual documents** for that language, minimizing resource usage while maintaining isolation between code blocks.

## Consequences

### Positive

- **No symbol conflicts**: Independent blocks can have duplicate symbols
- **Simple offset translation**: One-to-one mapping between injection and virtual document
- **Matches common patterns**: Documentation examples work out of the box
- **Future flexibility**: Merged mode can be added without breaking existing behavior
- **Server compatibility**: Materialization handles servers requiring real files

### Negative

- **Limited cross-block navigation**: Go-to-definition and references reach another block only when the downstream indexes every opened document; kakehashi then maps the result back to that block
- **Many virtual URIs**: Large documents with many injections create many virtual documents
- **Disk overhead**: Materialized documents use temp disk space
- **Non-isolated mode complexity**: Future implementation requires line number preservation logic

### Neutral

- **Configuration required for literate programming**: Users must opt-in to non-isolated mode (`isolation: false`)
- **Different behavior per language**: Some languages may use isolated mode, others non-isolated

## Implementation Phases

### Phase 1: Isolated Mode Only (Complete)
- [x] Virtual document creation and lifecycle
- [x] Materialization for rust-analyzer
- [x] Server process sharing
- [x] Per-host bridge filtering via `languages.*.bridge` map

### Phase 2: Non-Isolated Mode (Future)
- [ ] Configuration of `isolation` field in `languages.*.bridge.*`
- [ ] Concatenation of same-language injections into single virtual document when `isolation: false`
- [ ] Placeholder line insertion for line number preservation
- [ ] Conflict detection and reporting

## Related Decisions

- [language-server-bridge](language-server-bridge.md): Core LSP bridge architecture
- [language-server-bridge-request-strategies](language-server-bridge-request-strategies.md): Per-method bridge strategies
- [virtual-document-prepare-protocol](virtual-document-prepare-protocol.md): A peer rewrites virtual documents (dedent, gap placeholders) before downstream servers see them
