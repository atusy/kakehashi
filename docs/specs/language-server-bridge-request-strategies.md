# Language Server Bridge Request Strategies Specification

This describes current behavior only. For the target design, see the
[language-server-bridge-request-strategies decision](../architecture-decisions/language-server-bridge-request-strategies.md).
For each method, see [Language Features](../language-features.md#bridged-features).

This describes how answers about an embedded region are translated to the host
document. Answers from host servers (`bridge._self`) are already in host coordinates
and are not changed this way.

## Position mapping

| Result | Mapped |
|---|---|
| `Location`, `LocationLink` | targets in the region; `originSelectionRange` always |
| `Hover`, `DocumentHighlight` | the range |
| `CompletionItem` | the edit ranges, including `additionalTextEdits` |
| `WorkspaceEdit` | edits to the region's virtual document, which are moved to the host document |
| `Diagnostic` | the range, and `relatedInformation` in the same host |

Ranges in real files are passed on unchanged.

What happens to a result that points to **another region**:

| Result | Handling |
|---|---|
| definition, declaration, type definition, implementation, references | mapped to that region's host |
| rename | that part of the edit is left out |
| code action | the action is refused |
| call and type hierarchy | the item is left out |
| `relatedInformation` | the entry is left out |

A location in another region is dropped if its document is closed, its region is gone,
the server had not yet received the region's current text, or the range is not within
the region. This happens before servers are ranked, so a server left without results
does not win over the next one.

**Known gap**: `relatedInformation` in the diagnostics sent *to* a server with a code
action request is not translated.

## Unsafe edits

An edit is safe if it stays in the region, keeps the host's line prefixes, and does
not write onto the line of a closing fence. The edits of one array are accepted or
refused together.

| Edit | If unsafe |
|---|---|
| formatting | the whole answer is dropped |
| the completion's own insertion | the item is dropped; on resolve, the unresolved item is returned |
| `additionalTextEdits`, inlay hint `textEdits` | the array is dropped; the item, color presentation, or hint is kept |
| a color presentation's own edit | the presentation is dropped |
| rename | the whole rename is refused |
| code action | disabled if the client has `disabledSupport`; otherwise dropped, or `RequestFailed` on resolve |
| `workspace/applyEdit` | answered with `applied: false` |

A `WorkspaceEdit` is also refused if it creates, renames, or deletes a virtual
document. Edits to the host document itself must stay within the region. The versions
servers give for documents are not passed on.

A region joined from separate pieces (`injection.combined`) with host text between them
gets no completion, code actions, color presentations, inlay hints, linked editing, rename,
or formatting. `workspace/applyEdit` is refused for it. For a region whose text a peer
rewrites, see the [prepare protocol](virtual-document-prepare-protocol.md#coordinates).

## Line prefixes

A region has **one prefix** if every line with text has the same host text ahead of
it, made of `>` markers and whitespace only. The region's lines must otherwise match
the host's exactly. A query that leaves out other text, such as a comment leader,
leaves the region without a prefix.

With one prefix, edits are rewritten:

- An added line gets the prefix. If it is empty, it gets the prefix without trailing
  whitespace, unless text might follow on that line.
- The line on which a multi-line edit ends keeps its prefix.
- Text put on a blank line with a shorter prefix, such as `>`, gets the rest of it.
- An edit that reaches the end of the region must end with a line break, so that the
  closing fence keeps its line.

This applies to formatting with `preferred`, `additionalTextEdits`, inlay hint
`textEdits`, and the region's own edits in a `WorkspaceEdit`. The `concatenated`
formatting pipeline has
[its own rules](concatenated-formatting-pipeline.md#output).

Edits that would break a prefix are refused instead of rewritten for

- a completion's own insertion, since the editor may indent it, and color
  presentations;
- the ranges of `linkedEditingRange` and `prepareRename`, which must also end before
  the line of the closing fence;
- edits a server addressed to the host document;
- a `WorkspaceEdit` whose edits for the document come in several
  `TextDocumentEdit`s, or beside edits to the host document or file operations;
- regions without one prefix;
- regions with a line that ends in a lone CR.

### Known limits

- Host text that a query leaves out in the middle of a line, such as a Make recipe's
  `$(T)`, is not checked for edits outside the `concatenated` pipeline. An edit can
  overwrite it, and positions behind it on that line are off.
- In a block written `>a` instead of `> a`, added lines also follow the bare `>`.
  Markdown counts one space after `>` as part of the marker, so indented lines lose a
  space.
- An edit can produce a line that closes the fence early. This is not checked.
- A fence that is never closed and holds a single line looks like a region without
  prefixes, so lines added there get none.

## Possible extensions, not implemented

Editors with refresh support could show Tree-sitter tokens first and later
refine them with server results. Combining several servers' answers for
completion, hover or references is also a possible extension.
