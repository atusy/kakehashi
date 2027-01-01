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

Ranges in real files are passed on unchanged. Positions behind host text that a query
left out of a line are [shifted by its width](#positions).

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

An edit is safe if it stays in the region, keeps the host's line prefixes, does not
write onto the line of a closing fence, and spares
[text left out of a line](#text-left-out-of-a-line). The edits of one array are
accepted or refused together.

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
document. Edits to the host document itself must stay within the region and spare the
text left out of its lines. The versions servers give for documents are not passed on.

A region joined from separate pieces (`injection.combined`) with host text between them
gets no completion, code actions, color presentations, inlay hints, linked editing, rename,
or formatting. `workspace/applyEdit` is refused for it. The same goes for a region with
[left-out text that moves its lines](#text-that-moves-lines).

## Line prefixes

A region has **one prefix** if every line with text has the same host text ahead of
it, made of `>` markers and whitespace only. The region's lines must otherwise match
the host's exactly. A query that leaves out other text, such as a comment leader or
[text inside a line](#text-left-out-of-a-line), leaves the region without one prefix.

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

## Text left out of a line

A query can leave out host text beside the region's own, such as the `$(T)` of a Make
recipe or a shell expansion in a heredoc. The server is not told. It sees
`echo $(T) y` as `echo  y`, so both sides of the text are one place to it.

Text at the start of a line counts as a line prefix instead if it consists of `>`
and whitespace, or ends in whitespace, as `// ` does.

### Positions

What is behind the text on its line is shifted by the text's width, in both
directions and for every feature.

| In the region, at the text's place | In the host |
|---|---|
| start of a range | behind the text |
| end of a range | ahead of the text, so that a word on one side does not take it in |
| a single position | behind the text |
| a type's inlay hint | ahead of the text, with the name it belongs to |
| an empty `selectionRange` | within the `range` it belongs to |

A host position inside the text is not in the region.

### Edits

An edit that stays on one side of the text is applied. An edit is refused, with all
the edits it came with, if

- its range contains or overlaps the text;
- it only inserts at the text's place, since the side is unknown. If nothing of the
  region is behind the text, there is only one side, and the insertion is allowed;
- it reaches the text and leaves another kind of character beside it: whitespace, a
  line break, or other text. `-c $(T)` and `-c$(T)` are different commands, but a
  formatter that trims the end of a line does not know that something follows. An
  edit that only removes text there counts as such a change, because it does not say
  what ends up beside the text;
- it overlaps another edit;
- the edits for the region come in more than one array. Arrays apply one after
  another, so the positions in a later one refer to text that was never checked.

This applies to formatting, `additionalTextEdits`, the edits of inlay hints and color
presentations, and a `WorkspaceEdit`, whether it addresses the region or the host
document. The `concatenated` formatting pipeline replaces the whole region and has
[its own rules](concatenated-formatting-pipeline.md#output). A selection that
contains nothing of the region is not formatted, because some servers format the
line around an empty range.

### Completions

A completion's own insertion may go right beside the text, because the caret tells
which side is meant. It goes to the caret's side, whatever then stands beside the
text, and stays there when the item is resolved.

An item is dropped if

- its range contains the text or is not around the caret;
- it has no range, and the word around the caret may include such text, as right
  behind or ahead of `$x`. The editor would replace its own word, and some editors
  also replace the part behind the caret.

If the region has changed by the time an item is resolved, only its description is
taken from the answer, not its edits.

### Renames and linked edits

A `prepareRename` or `linkedEditingRange` answer is dropped if one of its ranges
contains the text, since one name to the server is not one name in the host. It is
also dropped if the caret is in none of the ranges. The server then took the name on
the other side of the text. For the same reason, a rename from a caret right at the
text is refused if none of its edits is at the caret.

### Text that moves lines

Left-out text moves the region's lines if it holds a line break ahead of more of the
region's own text, or if it stands between a CR and an LF, which are one line break
to the server. Such a region gets none of the features that return edits, as listed
under [Unsafe edits](#unsafe-edits). Formatting logs that the region was skipped.

## Known limits

Line prefixes:

- In a block written `>a` instead of `> a`, added lines also follow the bare `>`.
  Markdown counts one space after `>` as part of the marker, so indented lines lose a
  space.
- An edit can produce a line that closes the fence early. This is not checked.
- A fence that is never closed and holds a single line looks like a region without
  prefixes, so lines added there get none.

Text left out of a line:

- Positions behind text that moves lines are wrong for the features that only read.
- If a server ends a range behind the end of its line, and the host has left-out text
  at that end, the range takes it in. A diagnostic is then underlined too far.
- If a formatter trims whitespace next to the text, its whole answer is refused,
  though the rest of it may be sound.
- An edit of whole lines is refused if the line behind them opens with such text. The
  text is counted into that line's offset, as a prefix is.
- Typing also changes the region, so edits that a completion item only gets when it is
  resolved, such as an import, are often lost.

Edits addressed to the host document:

- The host document is recognized by its exact URI. Under another spelling, such as
  `%4D` for `M`, an edit passes for one of another file. This affects every region.
- A `workspace/applyEdit` that names no virtual document is relayed unchanged, so its
  edits to the host document are not checked.

## Possible extensions, not implemented

Editors with refresh support could show Tree-sitter tokens first and later
refine them with server results. Combining several servers' answers for
completion, hover or references is also a possible extension.
