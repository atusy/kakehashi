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

An edit is safe if it stays in the region, keeps the host's line prefixes, does
not write onto the line of a closing fence, and spares
[text left out of a line](#text-left-out-of-a-line). The edits of one array are accepted or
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
document. Edits to the host document itself must stay within the region and
spare text left out of it. The versions
servers give for documents are not passed on.

A region joined from separate pieces (`injection.combined`) with host text between them
gets no completion, code actions, color presentations, inlay hints, linked editing, rename,
or formatting. `workspace/applyEdit` is refused for it. The same goes for a region
with [left-out text](#text-left-out-of-a-line) that moves its lines.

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

- In a block written `>a` instead of `> a`, added lines also follow the bare `>`.
  Markdown counts one space after `>` as part of the marker, so indented lines lose a
  space.
- An edit can produce a line that closes the fence early. This is not checked.
- A fence that is never closed and holds a single line looks like a region without
  prefixes, so lines added there get none.

## Text left out of a line

A query can leave host text out beside the region's own: the `$(T)` of a Make
recipe, a shell expansion in a heredoc. The server is not told. `echo $(T) y`
is `echo  y` to it, and what stands on the two sides is one text.

Discovery records where such a text was, how wide it is and which kind of
character the region has on either side of it: whitespace, a line break, or
other text. Whitespace and `>` ahead of a line's own text, and a leader ending
in whitespace (`// `), are line prefixes instead and follow the rules above.

**Positions.** What stands behind the text on its line is moved by its width, in
both directions, for every feature. The place where it stood is one position to
the server and two in the host. A range starts behind it and ends ahead of it,
so that a word on one side does not take it in; a lone position is the one
behind, but for a type's inlay hint, which belongs to the name ahead of it. An
empty `selectionRange` is moved into the `range` it is of. A host position inside
the text is not in the region.

**Edits.** An edit on one side is applied. It is refused, with all the edits it
came with, when

- its range takes the text in or overlaps it,
- it only inserts at the text's place, for nothing tells which side was meant.
  Where nothing of the region is behind the text there is one side only,
- it ends or starts right at the text and leaves another kind of character there
  than before. `-c $(T)` and `-c$(T)` are different commands, and the formatter
  that trims the end of a line does not know that something follows. An edit
  that only takes text away there does not say what comes to stand beside it,
  and counts as a change,
- it overlaps another one, or the block's edits come in more than one array.
  Arrays apply one after another, so a later one has positions in a text that
  was never checked.

A completion's own insertion is the exception: the caret tells the side. It goes
to the caret's, whatever then stands beside the text, for the user chose it, and
stays there when the item is resolved; if the block has changed by then, only what
describes the item is taken from the answer, no edits. An item whose range takes the text in, or
is not around the caret, is dropped. So is one without a range where the word around
the caret may have such text in it, as right behind `$x` or ahead of it: the editor
would replace its own word, and some replace the part behind the caret as well.

This holds for all edits in the region: the formatting family, the additional
edits of a completion, the edits of an inlay hint or a color presentation, and
`WorkspaceEdit`s, whether the server addressed them to the block or to the host. A
`prepareRename` or `linkedEditingRange` range with the text inside it is no
answer, for one name to the server is not one in the host. Nor are these if the
caret is in none of the ranges, or a rename from a caret right at the text: the
server then took the name on the other side of it. The `concatenated`
pipeline replaces a region as a whole, so it can only spare text that opens a
later line which comes out unchanged and in its place, or is behind the last one
([output](concatenated-formatting-pipeline.md#output)). A selection that has nothing of the region in
it is not formatted: some servers format the line around an empty range.

A text left out that holds a line break, ahead of other text of the region, moves
whole lines, and a region records one column per line of the host's. So does one
between a CR and an LF, which are one line break to the server. Such a region does
count as not contiguous, which closes the methods that bring edits; formatting says
so in the log. **Known limits:**

- Positions behind that line break are still wrong for the methods that only read.
- A range that a server ends behind the end of its line, where the host has such text
  at that end, takes the text in: a diagnostic is then underlined too far.
- A formatter that trims whitespace next to the text has its whole answer refused,
  though the rest of it may be sound.
- An edit of whole lines ahead of one that such text opens is refused, for that
  text is a width ahead of the line's own, as a prefix is.
- Typing changes the block too, so the edits that a completion item only gets when it
  is resolved (an import) are often lost in such a block.
- An edit addressed to the host is known by the exact URI. Under another spelling of
  it (`%4D` for `M`) it passes for one of another file, in every region.
- A `workspace/applyEdit` that names no virtual document is relayed as it comes,
  so an edit of the host's text by a server is not checked there.

## Possible extensions, not implemented

Editors with refresh support could show Tree-sitter tokens first and later
refine them with server results. Combining several servers' answers for
completion, hover or references is also a possible extension.
