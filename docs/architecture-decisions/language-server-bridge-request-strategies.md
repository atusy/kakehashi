# Language Server Bridge Request Strategies

> The single-LS, per-method strategies defined here remain in effect. Multi-LS
> routing, aggregation, and initialization-window handling are covered by
> ls-bridge-message-ordering and
> ls-bridge-server-pool-coordination.

## Decision–Implementation Gap

10 of the 11 per-method strategies described below are implemented
(definition, hover, signatureHelp, completion, references, rename,
codeAction, formatting, documentHighlight, diagnostics). Bridged semantic
tokens remain unimplemented (native tree-sitter tokens are served, but
downstream-server tokens are not fetched or merged).

## Context

When bridging LSP requests for injection regions (see language-server-bridge), different LSP methods have different characteristics:

| Method | Latency Sensitivity | kakehashi Capability | Language Server Value |
|--------|---------------------|--------------------------|----------------------|
| Semantic Tokens | High (visual feedback) | Good (Tree-sitter highlights) | Better (type-aware) |
| Go-to-Definition | Medium | Local only (locals.scm) | Cross-file resolution |
| Completion | High (typing flow) | None | Full |
| Hover | Low | None | Full |
| Diagnostics | Low (background) | None | Full |

A single bridge strategy doesn't fit all methods. We need per-method strategies that balance latency, correctness, and user experience.

### Injection Isolation Constraint

**Critical insight**: Injection regions are isolated code fragments with no
relationship to OTHER VIRTUAL REGIONS — each is analyzed on its own. Real
files on disk (library sources, workspace files) remain valid targets. This
affects how we handle features that can return cross-file results. The one
exception is navigation: a server that indexes every opened document can
answer goto or references with another region's virtual URI, and those
read-only locations are mapped onto that region's host (edits never are).

```
┌─────────────────────────────────────────────────────────────────┐
│  Host Document: tutorial.md                                     │
│                                                                 │
│  ┌─────────────────────┐    ┌─────────────────────────────────┐ │
│  │ ```rust             │    │ External crate file             │ │
│  │ use serde::Serialize│    │ (serde/lib.rs)                  │ │
│  │                     │    │                                 │ │
│  │ #[derive(Serialize)]│    │ This file does NOT exist in     │ │
│  │ struct Foo { ... }  │    │ our virtual workspace!          │ │
│  │ ```                 │    │                                 │ │
│  └─────────────────────┘    └─────────────────────────────────┘ │
│         │                              ▲                        │
│         │  go-to-definition            │                        │
│         │  on "Serialize"              │                        │
│         └──────────────────────────────┘                        │
│                                                                 │
│  Result: Location in serde crate → KEPT (real file on disk);   │
│  OTHER VIRTUAL-REGION locations: mapped (navigation) or         │
│  filtered (edits)                                               │
│                                                                 │
└─────────────────────────────────────────────────────────────────┘
```

## Decision

**Implement different bridge strategies based on LSP method characteristics, with careful handling of cross-file results and edit operations.**

### Strategy 1: Parallel Fetch with Progressive Refinement

**Applies to**: `textDocument/semanticTokens/full`, `textDocument/semanticTokens/range`

```
                    ┌─────────────────────────────┐
 Request ──────────▶│      kakehashi          │
                    │  ┌─────────────────────┐    │
                    │  │ Tree-sitter tokens  │────│───▶ Immediate response
                    │  │ (local, fast)       │    │     (use if bridge slow)
                    │  └─────────────────────┘    │
                    │           ▼                 │
                    │  ┌─────────────────────┐    │
                    │  │ Bridge to server    │────│───▶ rust-analyzer
                    │  │ (async)             │    │
                    │  └─────────────────────┘    │
                    │           │                 │
                    │           ▼                 │
                    │  ┌─────────────────────┐    │
                    │  │ Merge results       │────│───▶ Final response
                    │  │ (prefer bridged)    │    │     (replaces initial)
                    │  └─────────────────────┘    │
                    └─────────────────────────────┘
```

**Behavior**:
1. Fetch Tree-sitter tokens and bridged tokens **in parallel**
2. If bridged response arrives first → use it directly
3. If Tree-sitter response arrives first → return it immediately as provisional response
4. When bridged response arrives → send updated tokens (via `textDocument/semanticTokens/full` refresh mechanism)

**Rationale**: Users see instant syntax highlighting from Tree-sitter while richer type-aware tokens arrive asynchronously.

### Strategy 2: Full Delegation with Response Filtering

**Applies to**: `textDocument/definition`, `textDocument/declaration`,
`textDocument/typeDefinition`, `textDocument/implementation`,
`textDocument/references`, `textDocument/hover`, `textDocument/signatureHelp`

```
Request (cursor in injection) ──▶ Forward to language server
                                         │
                                         ▼
                                  Transform response
                                  (translate same-region virtual URIs,
                                   keep real-file URIs untranslated, keep
                                   other virtual-region URIs verbatim)
                                         │
                                         ▼
                                  Map other regions (goto family and
                                  references, per server before fan-in)
                                  (other-region targets → their host;
                                   dropped when untrustworthy)
```

**Per-Method Details**:

#### textDocument/definition (and declaration / typeDefinition / implementation, via the shared goto transformer)

| Aspect | Handling |
|--------|----------|
| Input | Position (host → virtual translation) |
| Output | Location[] (a scalar downstream Location is normalized to a vector) or LocationLink[] (for link-capable clients) |
| Cross-file | Real-file targets preserved (incl. host-URI targets, not containment-checked); targets addressed to OTHER regions' virtual URIs are mapped onto their region's host, or dropped (see below) |
| Position mapping | Range start/end: virtual → host (an other-region target through its own region's live geometry). Known gap: a LocationLink whose target is a real/host URI passes through whole, leaving its `originSelectionRange` (a source-document range) in virtual coordinates |

#### textDocument/references

| Aspect | Handling |
|--------|----------|
| Input | Position + includeDeclaration flag |
| Output | Location[] |
| Cross-file | Real-file locations preserved (incl. host-URI, not containment-checked); locations addressed to OTHER regions' virtual URIs are mapped onto their region's host, or dropped (see below) |
| Position mapping | Own-virtual-URI locations' ranges: virtual → host; other-region locations through their own region's live geometry; real/host-URI locations keep their ranges unchanged |

**Important**: References may return many locations. Real-file locations pass
through as-is. A location in ANOTHER injection region — of this host or of
another open document — is mapped onto that region's host, because a server
that indexes every opened document (R's languageserver) answers across code
chunks. Each server's answer is mapped before the preferred fan-in judges it,
so a server whose other-region hits are all dropped does not win over the next
server. A target is dropped when it cannot be trusted: its virtual URI names
no open document, its region no longer resolves, its region lives in the
requesting host and that host was edited after the request resolved its own
region, the answering connection did not last receive the region's live
content before the request was enqueued (a later edit or a pending sync means
the answer describes other text), or its range does not lie within the region's
content. A target in another host is checked against that host's own text, so
an edit to the requesting host alone does not drop it.

#### textDocument/hover

| Aspect | Handling |
|--------|----------|
| Input | Position |
| Output | Hover (contents + optional range) |
| Cross-file | N/A (single location response) |
| Position mapping | Range only (if present) |

Simplest delegation—no filtering needed, minimal translation.

#### textDocument/signatureHelp

| Aspect | Handling |
|--------|----------|
| Input | Position + trigger context |
| Output | SignatureHelp (signatures + active parameter) |
| Cross-file | N/A |
| Position mapping | None needed |

No position information in response—pass through directly.

### Strategy 3: Delegation with Edit Filtering

**Applies to**: `textDocument/completion`, `completionItem/resolve`,
`textDocument/rename`, `textDocument/codeAction`, `textDocument/formatting`,
`textDocument/rangeFormatting`, `textDocument/onTypeFormatting`,
`textDocument/inlayHint` and `inlayHint/resolve` (their `textEdits`),
`textDocument/colorPresentation`, `textDocument/linkedEditingRange` and
`textDocument/prepareRename` (their ranges)

These methods return edits that must be carefully validated.

#### Line prefixes in edits

A region nested in a host container has host text ahead of its content on
every line: a blockquote's `> `, a list item's indentation. Range translation
skips that text, but an edit's new text is the server's, written for a
document without it. A new text that adds a line would leave the line outside
the container, and a range spanning lines takes the prefix of every line after
its first with it.

Such an edit is rewritten, not refused, when the region has **one prefix**:
every line holding text carries the same host text ahead of it, made of `>`
markers and whitespace only. The prefixes are read by comparison: each
line of the region must be the host's line behind its prefix, character for
character, and nothing but a prefix may follow the last one. Text of any other
kind that a query left out of the region — a comment leader ahead of a line, an
expansion in the middle or at the end of one — is the host's own: it is never
repeated, and a region with such text has no prefix at all, for a line added
beside it could tear it from what it belongs to. That every line has the same
text ahead of it is no evidence to the contrary: a string whose lines all open
with an escape its query excludes looks just like that.

The comparison is made when an edit is first placed in a region, from the
snapshot the region was read from. It is not part of discovery, which visits
every region on every change of the host.

With one prefix:

- A line the edit adds takes the prefix. Left empty, it takes the prefix
  without its trailing whitespace (`>`, or nothing in a list item), as the host
  writes its own blank lines. The one exception is an empty line inserted at the
  end of a line, or beside another edit at the start of one: the edit does not
  tell that nothing follows, and the prefix stays whole.
- The line the edit's range ends on takes the prefix as well. When the new
  text ends with a line break right at that line's start, the line is left as
  it was instead, behind the prefix it had.
- Text landing on a blank line whose prefix is that shorter form brings the
  rest of the prefix with it, and replaces a prefix that does not begin the
  region's (a tab where the lines of text have spaces, a marker indented
  differently). This is the one rewrite
  of edits that break no prefix by their widths: behind the shorter form the
  text would leave the list item, or lose a space to the blockquote's marker.
  Every other edit that breaks no prefix is relayed as the server wrote it.
- The line after the region's final line break is the host's (a closing fence
  behind a prefix the region does not record). An edit reaching it must end
  with a line break, lines added right there take the prefix from their first
  character, and an edit removing whole lines up to it takes their first prefix
  out too.

The prefix may be a bare marker, in a block written `>a` rather than `> a`. Added
lines, and text on the block's blank `>` lines, then stand right behind it, as
the server wrote them. **Known limit:** Markdown counts the first space behind
`>` as the marker's (its grammar here, a whole tab), so an indented line written
there loses it. That is a rule of Markdown, not of every host with such a
prefix, so no space is added and no edit refused for it; the lost character
shows in the diff. Two things can follow. Where other lines of text stay behind
the bare `>`, the block no longer has one prefix, and later edits that add a line
to it, or put text on a blank `>` line, are refused as below. And a line of
exactly four spaces and a closing fence's characters is left with three, which
Markdown reads as the closing fence.

The rewrite applies wherever the editor applies an edit's new text as written:
the formatting family under `preferred`, completion `additionalTextEdits`,
inlay-hint `textEdits`, and the request's own edits in a `WorkspaceEdit`
(rename, code actions including `codeAction/resolve`, `workspace/applyEdit`).
The edits of one array are rewritten one by one, each against the document as
it stands. Two rewrites lean on a line's prefix being in the host as it is —
completing a blank line's prefix, and taking a prefix out with trailing whole
lines — and are refused when another edit of the array is on that line, unless
all of them insert whole lines ahead of it.

The one edit the `concatenated` formatting pipeline makes of a whole region is
not rewritten by these rules. It reads the prefixes by the same comparison, but
puts them back by a rule of its own, since it knows every line of the result
(concatenated-formatting-pipeline). Neither a lone CR nor the unclosed fence of
the second gap below stops it.

`completionItem/resolve` and `inlayHint/resolve` send an item back to its
server. The envelope of an item with rewritten edits keeps them as the server
wrote them, and those are sent: a server that fills fields into what it was sent
would otherwise answer with the prefixes in its text, to be given them again.

Everywhere else the earlier rule stands — an edit that would break a prefix is
refused whole, never clamped:

- **A completion item's own insertion** (and a color presentation's edits).
  The editor indents the lines after the first by `insertTextMode`, whose
  default is the client's, so no rewritten text is right for every client. An
  insertion of one line is relayed as it is, also on a blank line with a shorter
  prefix, where it lands like text typed at the cursor.
- **A range without new text**: the ranges of `linkedEditingRange`, and the
  range `prepareRename` offers for renaming. The editor types into linked
  ranges itself, so their text never passes through the bridge to be
  rewritten or checked. A rename's edits do pass through it, but the range
  offered beforehand tells the editor what the rename replaces, and is the
  name it offers without a placeholder. Either range must stay inside the
  region, take no prefix with it, and end before the closing fence's row,
  which typed text without a line break would join to the content; in this
  one rule the region needs no prefix. Otherwise there is no answer, for
  linked editing not even for the other ranges: editing only some
  occurrences would let them drift apart.
- **An edit a server addressed to the host document itself.** It is in host
  coordinates, and nothing tells whether its text already carries the
  prefixes.
- **Edits spread over several `TextDocumentEdit`s for the document.** Those
  apply one after another, so the later ones are not positioned in the
  document the prefixes were read from.
- **The request's own edits beside ones the server addressed to the host
  document**, or beside a file operation. They would share an array or a
  sequence with edits the rewrite never read, or follow an operation that may
  leave another document under that URI. An array without edits is none.
- **A region without one prefix** (lines of text behind different prefixes, such
  as a lazy continuation line). Where all of them are markers and indentation
  but not the same (a list item indented by tabs here and by spaces there), text
  on a blank line whose prefix begins with none of theirs, or is a bare `>`, is
  refused as well: what it lacks is not known. So is text at the start of a line
  in a region of blank lines only, once the closing fence or a marker shows that
  it is in a container. Behind whitespace of the region's own, the container has
  all of its prefix, there as in any region, and the text goes out as written.
- **A region with a lone CR ending a line, or the line ahead of it.** An added
  LF could join the CR into one line break. A new text ending in a lone CR is
  refused wherever its lines would need a prefix: right ahead of an LF it adds
  no line — the two read as one CRLF, as when a formatter turns LF into CRLF —
  and the offsets do not tell what stands behind the range.

Two gaps are open. An edit can leave a line that closes the fence early, by its
own text or by joining two lines (`~~` and `~` in a `~~~` fence). A block at the
top level takes the same edit with the same result (but for a line that loses
its first space to a bare marker, above), and what closes a region is the
grammar's to know, so nothing is checked. The other is a fence that nothing
closes, holding a single line of text (`> ```lua` and `> a` at the end of the
document). The grammar excludes nothing from such a region, so it looks like one
that opens after a delimiter on its line, whose further lines have no prefix,
and a line added there gets none.

#### textDocument/completion

```
┌─────────────────────────────────────────────────────────────────┐
│                    Completion Response                          │
├─────────────────────────────────────────────────────────────────┤
│                                                                 │
│  CompletionItem {                                               │
│    label: "HashMap",                                            │
│    textEdit: { range: ..., newText: "HashMap" },                │
│      ──▶ VALIDATE (region-safety), then TRANSLATE               │
│    additionalTextEdits: [                                       │
│      { range: {0,0}-{0,0}, newText: "use std::...\n" }          │
│    ]  ──▶ VALIDATE as one atomic set: TRANSLATE all, or         │
│        DROP the whole array if any member is unsafe             │
│  }                                                              │
│                                                                 │
└─────────────────────────────────────────────────────────────────┘
```

**additionalTextEdits Problem**:

When completing `HashMap`, rust-analyzer wants to add an import:
```rust
// additionalTextEdit wants to insert at line 0:
use std::collections::HashMap;

fn main() {
    let m = HashMap::new();  // ← completion here
}
```

Line 0 of the virtual document maps to the injection start line in the host —
**inside the code fence**. For a standalone snippet that IS the right spot;
whether it is what the user wants depends on the injection.

**Implemented policy** (fail-closed, atomic):

- The primary `textEdit`/`InsertReplaceEdit` (or the insertText/label
  fallback, and snippet variables whose client-side expansion is unknowable)
  is validated against the injection region — containment, per-line prefix
  preservation, and the fence-boundary rule. An unsafe primary drops the
  whole item at completion time; at `completionItem/resolve` time the unsafe
  resolved response is discarded and the original (already-validated)
  unresolved item is served instead.
- `additionalTextEdits` are given their line prefixes (above) and validated
  as one atomic set: any member that stays unsafe drops the entire array
  (never a subset — the array can carry paired halves of one operation). The
  item is kept; its primary insertion stays mechanically applicable, though
  possibly semantically incomplete without its auto-import (availability over
  fidelity, with a warn log).
- The same holds for inlay-hint `textEdits` (the hint is kept, its
  accept-edit set drops whole; where `inlayHint/resolve` answers with a
  rejected set, the eager one stays in place). Color presentations are only guarded (an
  unsafe explicit or implicit label-replacement edit drops the presentation;
  unsafe additionalTextEdits drop as an array).

#### textDocument/rename

| Aspect | Handling |
|--------|----------|
| Input | Position + newName |
| Output | WorkspaceEdit (changes across files) |
| Cross-file | Edits of other real files preserved (shared WorkspaceEdit transform); host-URI edits relayed as they come when they stay inside the region and keep its line prefixes, else the result is rejected; edits keyed to OTHER regions' virtual URIs filtered |
| Position mapping | Own-virtual-URI TextEdit ranges: virtual → host; real/host-URI edits keep their ranges unchanged |

Rename can affect multiple files. Real-file edits (a project-aware server's
cross-file rename) are preserved — content and ranges untouched, though
bridge-local `TextDocumentEdit.version` values are cleared before relaying —
while entries addressed to other regions' virtual URIs (meaningless to the
editor) are FILTERED out with usable siblings surviving. The request's own
edits are given their line prefixes (above). The whole result is
rejected only when an edit fails the region-safety guards or the edit carries
a create/rename/delete file operation referencing ANY virtual URI (including
the request's own) — dropping just the op would misdirect the ordered
`documentChanges` that follow it.

#### textDocument/codeAction

| Aspect | Handling |
|--------|----------|
| Input | Range + context (in-region diagnostics, translated) |
| Output | (CodeAction \| Command)[] — bare Commands are bridged too, their names encoded for executeCommand routing |
| Cross-file | Real-file edits and file operations are PRESERVED; rejected are: edits touching a foreign injection region, virtual-URI file operations, and host-document edits escaping the source region — surfaced as a disabled action for `disabledSupport` clients; without that capability, dropped in the initial response, and reported as `RequestFailed` on `codeAction/resolve` |
| Position mapping | Action edit ranges (shared WorkspaceEdit transform: own virtual URI translated, real URIs pass unchanged, foreign virtual entries filtered/rejected) and diagnostics' primary ranges — diagnostic `relatedInformation` locations are NOT translated (known gap) |

#### textDocument/formatting / rangeFormatting / onTypeFormatting

| Aspect | Handling |
|--------|----------|
| Input | Options (or range for `textDocument/rangeFormatting`) |
| Output | TextEdit[] |
| Cross-file | N/A (single document) |
| Position mapping | All edit ranges |
| Multi-server | full formatting: `preferred` by default, `concatenated` opts into a sequential pipeline over `priorities` (also the membership allowlist — unlisted servers do not run). `textDocument/rangeFormatting`: `preferred` only |

Formatting responses are validated per edit (virtual-EOF bounds, region
containment, line prefixes — given where the rule above applies —,
fence-boundary rule) and dropped **whole** when any edit stays unsafe — a
formatter answer is one atomic diff, so applying only its safe edits could
duplicate or lose content.
For multiple servers, the `concatenated`
behavior does **not** concatenate edit lists (that would overlap); it runs a
sequential formatter pipeline over `priorities`, which is both the
**membership allowlist** (servers not listed do not run) and the application order. This
applies to **full formatting only** — `textDocument/rangeFormatting` always uses `preferred`, even though it
shares the `textDocument/formatting` config key. See
concatenated-formatting-pipeline.

### Strategy 4: Background Collection

**Applies to**: `textDocument/publishDiagnostics`

Note: spontaneous pushes bypass the aggregation strategy machinery on the
proactive republish path — the diagnostic cache concatenates them across the
servers the `textDocument/publishDiagnostics` `priorities` admits (#916),
suppressing push slots from pull-capable servers in favor of
pull results while the pull layer is active (in mixed configurations this
can suppress a push whose server was not itself pulled). Cached pushes
answering a client pull via `pushFallback` fold in only push-driven servers'
slots admitted by the `textDocument/diagnostic` `priorities`, under
cross-layer priorities/strategy — the server-level order and `maxFanOut` are
not reapplied. Configured
`_self` host-server pushes carry the real host URI and host-relative ranges,
so they are republished as-is (no URI filtering or translation step applies
to them).

```
                    ┌─────────────────────────────┐
 (No request)       │      kakehashi          │
                    │                             │
 Document Change ──▶│  Notify language servers    │
                    │           │                 │
                    │           ▼                 │
                    │  ┌─────────────────────┐    │
                    │  │ Collect diagnostics │◀───│──── rust-analyzer
                    │  │ from all servers    │    │
                    │  └─────────────────────┘    │
                    │           │                 │
                    │           ▼                 │
                    │  ┌─────────────────────┐    │
                    │  │ Filter by URI       │    │
                    │  │ Translate ranges    │────│───▶ publishDiagnostics
                    │  │ Merge (concatenate) │    │     to editor
                    │  └─────────────────────┘    │
                    └─────────────────────────────┘
```

**Behavior**:
- Language servers push diagnostics asynchronously
- VIRTUAL-region pushes: filtered to the virtual document URI; primary
  diagnostic ranges translated to host coordinates (`relatedInformation`:
  virtual-URI entries dropped, same-host entries translated, other real-file
  entries unchanged)
- `_self` HOST pushes: real host URI and host-relative ranges, republished
  as-is (no filtering or translation step)
- Concatenate diagnostics from multiple servers (multiplicity preserved — no
  deduplication)
- Forward combined diagnostics to the editor with host document URI

### Position Mapping Summary

| Response Type | Fields to Map |
|---------------|---------------|
| Location | uri (the request's own virtual URI rewrites to host; real/host URIs pass unchanged), range |
| Location[] | Each location |
| LocationLink[] | Links targeting the request's own virtual URI: target ranges + originSelectionRange translated; links targeting real/host URIs pass through WHOLE — originSelectionRange stays virtual (known gap) |
| Hover | range (if present) |
| CompletionItem | textEdit.range (or InsertReplaceEdit's insert + replace), additionalTextEdits[].range |
| TextEdit | range |
| WorkspaceEdit | The request's own virtual-URI entries (re-keyed + translated); real-URI entries pass unchanged; foreign virtual entries filtered or reject the edit |
| Diagnostic | range; relatedInformation[].location: virtual-URI entries dropped, same-host entries translated, other real files unchanged |
| CodeAction | Contained edits, same conditional rule |

### Multi-Server Merging Rules

When multiple servers are configured for a language:

| Method | Merging Strategy (as implemented; rows marked *aspirational* never shipped) |
|--------|------------------|
| Semantic Tokens | *Aspirational* — bridged semantic tokens are unimplemented |
| Go-to-Definition | `preferred`: first non-empty result (query in `priorities` order) |
| Find References | `preferred` by default (first non-empty); *concatenate + dedupe is aspirational* |
| Completion | `preferred` by default (first non-empty); *list merging is aspirational* |
| Hover | `preferred` by default (first non-empty); *content concatenation is aspirational* |
| Diagnostics | `concatenated` by default — multiplicity preserved, no dedup |
| Code Actions | `concatenated` by default: every server's actions in one menu, titles suffixed with "— {server}", no dedup of same-named actions (deliberate), at most one `isPreferred` kept |
| Formatting | `preferred` (first non-empty) by default; `concatenated` runs a sequential pipeline over `priorities` (which is also the membership allowlist — servers not listed do not run) — full formatting only. `textDocument/rangeFormatting` stays on `preferred` (concatenated-formatting-pipeline) |

`priorities` lists follow the ordered-allowlist semantics of
aggregation-priorities-wildcard: listed servers run in order, a `"*"` element
stands for the unlisted rest, and absence of the list means `["*"]`.

## Consequences

### Positive

- **Optimized UX per feature**: Each method gets the strategy that best fits its characteristics
- **Fast visual feedback**: Semantic tokens appear instantly via parallel fetch
- **Accurate navigation**: Go-to-definition uses authoritative language server
- **Safe editing**: Unrepresentable edits (foreign injection regions, virtual-URI file operations, region-escaping host edits) are rejected to prevent corruption; real cross-file edits pass through
- **Comprehensive diagnostics**: Aggregated from multiple sources

### Negative

- **Implementation complexity**: Four different strategies to implement and maintain
- **Feature limitations**: Some features degraded (auto-imports may be dropped when unsafe for the region)
- **Inconsistent latency**: Some features instant (semantic tokens), others have server latency
- **Refresh mechanism dependency**: Progressive refinement requires editor support for token refresh

### Neutral

- **Per-method configuration**: shipped — `bridge.<lang>.aggregation` overrides priorities/maxFanOut per LSP method, and strategy for the methods that consume it (diagnostics, code actions, full formatting; every other method dispatches `preferred` regardless — see aggregation-priorities-wildcard)
- **Server capability detection**: Some servers may not support all methods; need graceful degradation

## Implementation Status

The following table is a SELECTED-FEATURE summary of the bridged LSP methods
this ADR discusses in detail (the goto family rows stand for
definition/declaration/typeDefinition/implementation, which share one
transformer). The full, user-facing feature list — documentLink,
documentSymbol, prepareRename, documentColor, moniker, codeLens/resolve,
foldingRange, linkedEditingRange, … — lives in `docs/language-features.md`.

| Feature | Status | Notes |
|---------|--------|-------|
| definition (+ declaration / typeDefinition / implementation) | ✅ Implemented | Shared goto transformer; real-file URIs kept, cross-region virtual URIs mapped onto their own region (dropped when that region is stale or the range escapes it) |
| hover | ✅ Implemented | Pass-through with position translation |
| signatureHelp | ✅ Implemented | Pass-through |
| completion | ✅ Implemented | Fail-closed edit guards; atomic additionalTextEdits drop |
| completionItem/resolve | ✅ Implemented | Envelope-routed (virt and host layers); an unsafe resolved PRIMARY edit serves the unresolved item, unsafe additionalTextEdits drop as an atomic set. Host-layer items forward verbatim — already host coordinates, so no translation and no region guard (the lifetime stamp still gates them, and a reply the document was edited under in flight is refused) |
| references | ✅ Implemented | Real-file URIs kept, cross-region virtual URIs mapped as for definition |
| type hierarchy prepare/supertypes/subtypes | ✅ Implemented | Preferred host/virt preparation; both expansion directions route to the exact producer and preserve recursive item provenance |
| rename | ✅ Implemented | With workspace edit validation |
| codeAction | ✅ Implemented | Edit-carrying, lazy (`codeAction/resolve` routed to the origin server), command-carrying (`workspace/executeCommand` name-routing + palette dispatch), host layer, multi-region menu merge; strict edit validation (cross-region / region bounds incl. per-line prefix floor) |
| formatting | ✅ Implemented | Whole-response atomic drop on unsafe edits |
| rangeFormatting | ✅ Implemented | Shares the formatting guards |
| onTypeFormatting | ✅ Implemented | Shares the formatting guards |
| inlayHint | ✅ Implemented | Unsafe accept-edit sets dropped whole; hint kept; `inlayHint/resolve` edits pass the same guard |
| documentColor | ✅ Implemented | Whole-document host/virt results follow the configured layer strategy |
| colorPresentation | ✅ Implemented | Host edits pass through verbatim, unsafe virtual presentations are dropped |
| documentHighlight | ✅ Implemented | Strategy-2 shape (single-document, position-mapped) |
| diagnostics | ✅ Implemented | Push + pull with host translation |
| semanticTokens | ❌ Not bridged | Native tree-sitter tokens ARE served (semantic-token-overlap-resolution); downstream-server tokens are not fetched or merged — doing so would enable the parallel fetch strategy |

### Original Implementation Priority

The original priority order (for reference):

| Priority | Feature | Complexity | User Value |
|----------|---------|------------|------------|
| 1 | hover | Low | High |
| 2 | signatureHelp | Low | High |
| 3 | completion | High | Very High |
| 4 | references | Medium | Medium |
| 5 | documentHighlight | Low | Medium |
| 6 | diagnostics | Medium | High |
| 7 | formatting | Medium | Medium |
| 8 | rename | High | Low (for injections) |
| 9 | codeAction | High | Medium |

## Related Decisions

- [language-server-bridge](language-server-bridge.md): Core LSP bridge architecture
- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md): How injections are represented as virtual documents
- [concatenated-formatting-pipeline](concatenated-formatting-pipeline.md): Multi-server formatting via a sequential pipeline (`strategy: "concatenated"`)
- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md): Ordered-allowlist semantics and the `"*"` element for `priorities` lists
- [cross-layer-aggregation](cross-layer-aggregation.md): How native/host/virt layer results combine, one level above the per-target strategies defined here
- [bridge-routing-protocol](bridge-routing-protocol.md): Routing-provider selection dispatches `preferred` (concurrent fan-out, priority fan-in) under a non-LSP method key
