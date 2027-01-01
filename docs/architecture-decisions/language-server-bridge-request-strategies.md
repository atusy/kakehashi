# Language Server Bridge Request Strategies

## Context and Problem Statement

A language server sees an injected region as a complete document. It does not
know that the host puts `> ` before each line, or that other text surrounds the
region. Nor does it know about text that a query left out in the middle of a line:
a shell server sees `echo $(T) y` in a Make recipe as `echo  y`. An edit that is
correct in its view can therefore damage the host document. A misplaced hover, by
contrast, is only a nuisance.

## Decision

Only the bridge knows both sides, so it is responsible for the safety of every
result that crosses the boundary. How strict it is depends on what a wrong
answer costs. Read-only results are translated, and locations that can no longer
be mapped are dropped. For edits to the region, the goal is to reject any change
that cannot be shown to preserve surrounding host text. The checks have
[known limits](../specs/language-server-bridge-request-strategies.md#known-limits).

Text left out of a line does not by itself close the region to edits. Only text
that moves the region's lines does, as in [joined documents with
gaps](language-server-bridge-virtual-document-model.md). Otherwise, check each
edit against the text. Both sides of such text are one place to the server, so
apply an edit only when it clearly belongs to one side and does not change what
kind of character stands beside the text. If in doubt, refuse it rather than
guess. The exception is a completion's own insertion, because the caret shows
which side the user chose. The
[specification](../specs/language-server-bridge-request-strategies.md#text-left-out-of-a-line)
has the exact rules.

Prefer to reject a partly safe edit as a whole, because
applying the safe part could lose or duplicate text. Exceptions need a part that
is useful and harmless on its own, such as a completion without its import.

## Consequences

The cost is that some valid edits are refused, automatic imports can be missing,
and every method that returns edits must pass through this check. Beside text left
out of a line, a formatter that trims whitespace has its whole answer refused. An
import that a completion receives only when it is resolved is often lost there,
because the user has typed on by then.

## Considered Options

Translating positions and trusting the server would be simpler and would reject
fewer edits, but errors would silently corrupt documents. Guessing a host prefix
from repeated text has the same flaw, since the repetition may be content.

For text left out of a line, refusing all edits to the region would be simpler, as
for joined regions with gaps. But a blockquote's line prefix is a gap as well, and
a rename or completion on one side of the text is safe. Showing the server a
placeholder, such as `xxxx` for `$(T)`, would let edits be matched up again. But no
placeholder is right in every language, and diagnostics about it would be noise.

## More Information

See [Language Features](../language-features.md).

### Related Decisions

- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
- [concatenated-formatting-pipeline](concatenated-formatting-pipeline.md)
- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md)
