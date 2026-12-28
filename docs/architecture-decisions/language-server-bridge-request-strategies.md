# Language Server Bridge Request Strategies

## Context and Problem Statement

A language server sees an injected region as a complete document. It does not
know that the host puts `> ` before each line, or that other text surrounds the
region. Nor does it know of host text that the query left out of a line: of
`echo $(T) y` in a Make recipe, a shell server sees `echo  y`. An edit that is
correct in its view can therefore damage the host document. A misplaced hover, by
contrast, is only a nuisance.

## Decision

Only the bridge knows both sides, so it is responsible for the safety of every
result that crosses the boundary. How strict it is depends on what a wrong
answer costs. Read-only results are translated, and locations that can no longer
be mapped are dropped. For edits to the region, the goal is to reject any change
that cannot be shown to preserve surrounding host text. The checks have
[known limits](../specs/language-server-bridge-request-strategies.md#known-limits).

Hold each edit to the [text left out of a line](../specs/language-server-bridge-request-strategies.md#text-left-out-of-a-line),
instead of closing the region to edits. To the server both sides of such text are
one place. Apply an edit only when it is known to be on one side and to leave the
same kind of character beside the text. Refuse any other rather than guess a side.
Only a completion's own insertion may go right beside such text, because the caret
tells which side the user chose.

Prefer to reject a partly safe edit as a whole, because
applying the safe part could lose or duplicate text. Exceptions need a part that
is useful and harmless on its own, such as a completion without its import.

## Consequences

The cost is that some valid edits are refused, automatic imports can be missing,
and every method that returns edits must pass through this check. A formatter that
trims whitespace next to left-out text has its whole answer refused, though the
rest of it may be sound.

## Considered Options

Translating positions and trusting the server would be simpler and would reject
fewer edits, but errors would silently corrupt documents. Guessing a host prefix
from repeated text has the same flaw, since the repetition may be content.

Treating a region with text left out of a line as one with gaps would close it to
all edits, which is simpler. But the prefix of a blockquote's line is a gap as
well, and a rename or a completion on one side of the text is safe.

Showing the server a placeholder, such as `xxxx` for `$(T)`, would let edits be
matched up again. But no placeholder is right in every language, and a diagnostic
about it would be noise.

## More Information

See [Language Features](../language-features.md).

### Related Decisions

- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
- [concatenated-formatting-pipeline](concatenated-formatting-pipeline.md)
- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md)
