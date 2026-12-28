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
or formatting. `workspace/applyEdit` is refused for it.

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

## Indentation that belongs to the region

A region that opens behind a delimiter in the middle of a host line (YAML's `|`, a
`<script>` tag, Nix's `''`) has the indentation of its lines in its text. This is not
a line prefix: no column is recorded for it, and the server sees it as part of the
code. A formatter lays the code out from column 0, where a YAML block ends.

The indentation is not taken off before the server sees the text. It is given back
when a formatting answer (full, range or on-type) or the result of the `concatenated`
pipeline has taken it off:

- **Which indentation**: the spaces and tabs that all lines of text after the first
  begin with, character for character. The first line is the delimiter's, and stays as
  it is, unless only indentation is ahead of it.
- **Which regions**: those that open behind other host text. A Markdown fence opens at
  the start of a line. If its code is indented as a whole, that is the code's own
  indentation, and a formatter may remove it. A region behind indentation alone (an
  HTML block in a list item) counts with that indentation.
- **Which lines**: when every line still has it, none. Otherwise all lines the
  formatter had a say in. In full formatting these are all lines, in range formatting
  those in the range, and in range and on-type formatting those whose indentation an
  edit changes. A line in the range that the answer leaves out is where the formatter
  wants it.
- **Lines left alone**: a formatter does not touch the later lines of a string, so
  they still have the indentation and must not get it twice. In the text such a line
  looks the same as code that the formatter indented to its old column. The grammar of
  the region's language tells them apart: a line stays when its indentation is inside
  a token that the original has in the same form. No node names are needed. The
  grammar is asked only if there is such a line. A comment that opens a line on the
  column it had before was moved as a whole, as most formatters do; a formatter that
  leaves comments alone then has its later lines moved once.
- **Ignored code**: a comment can tell a formatter to leave the next statement alone
  (`// deno-fmt-ignore`) or whole lines (`-- stylua: ignore start`). Those lines come
  back as they were, with the indentation, and so may code that was indented to its
  old column. No list of such comments is kept. The layout tells the two apart: laid
  out, nodes of one kind next to each other are on one column, and a closing bracket
  is not between the column of its opening line and that of the lines within. (What
  opens behind a sign, as in `? {`, is closed on a column of its own and says
  nothing.) Where that does not hold, the lines stay. Where there is nothing to
  compare with, a run of such lines with a comment at or right ahead of its start is
  not known to be laid out, and any other run is.

An answer is refused whole when

- it changes text on the delimiter's line. That may not be code: `|-` leaves the `-`
  in the region;
- the first line of text was among the least indented and no longer is, for a YAML
  block takes its indentation from that line;
- a line it left alone comes once more behind it. An indented `EOF` does not end a
  heredoc for the formatter, and shfmt writes a second one. A closing word such as
  `fi`, put on lines of its own at two depths, can look the same and is then refused
  as well;
- a line is on a column that the original has lines on, and nothing tells whether it
  was left alone: there is no grammar for the language, it takes too long or does not
  parse the text; the formatter changed the string the line is in; or that string
  opens a line on the column it had;
- code behind a comment came back as it was, and nothing tells whether it was ignored.
  Ordinary code is refused by this only where the formatter indents it by exactly as
  much as the block is, such as a body that was not indented at all, or where the
  block has the same lines once more, less deep.

### Limits of restoring indentation

- A block that opens at the start of a line of its own, which a custom query can
  produce, cannot be told from a fence and gets nothing back.
- Range formatting does not notice a loss when all lines it wrote are still at least
  as deep as the shared indentation: they are then too far left, but in the block.
- Range formatting that keeps a part of the indentation gets all of it on top.
- The HTML grammar leaves blanks out of its text nodes, so a line of a `<pre>` that
  begins with a tag is not known to be text, and moves. So does a line of a string
  that has nothing but blanks or lone signs between two escape sequences.
- A second heredoc end that is made of brackets, commas or semicolons only, or that
  the original has once more in another layout, is not noticed and stays.
- Ignored code still moves with each formatting where nothing beside it tells and no
  comment is right ahead of it: when an attribute says to ignore it, or a comment
  inside brackets of its own, as in JSX.
- Ignored code that is by chance on the column its neighbours are laid out on moves
  with them, once.
- A formatter that indents the lines of a folded block (`>`) or splits them changes
  what YAML folds them into.
- Only formatting is covered: a line that a rename, a code action, a completion or an
  inlay hint adds at column 0 still ends such a block.

## Possible extensions, not implemented

Editors with refresh support could show Tree-sitter tokens first and later
refine them with server results. Combining several servers' answers for
completion, hover or references is also a possible extension.
