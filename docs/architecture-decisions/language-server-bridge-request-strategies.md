# Language Server Bridge Request Strategies

## Context and Problem Statement

A language server sees an injected region as a complete document. It does not
know that the host puts `> ` before each line, or that other text surrounds the
region. An edit that is correct in its view can therefore damage the host
document. A misplaced hover, by contrast, is only a nuisance.

Some regions also have the host's layout in their own text. The lines of a YAML
block scalar, a `<script>` or a Nix string are indented as a whole, and the
server sees that as part of the code. A formatter lays the code out from column
0, and there the YAML block ends. Giving the indentation back to all lines is no
way out: code behind a comment such as `// deno-fmt-ignore` comes back with it
still, and would move to the right on every format.

## Decision

Only the bridge knows both sides, so it is responsible for the safety of every
result that crosses the boundary. How strict it is depends on what a wrong
answer costs. Read-only results are translated, and locations that can no longer
be mapped are dropped. For edits to the region, the goal is to reject any change
that cannot be shown to preserve surrounding host text. The checks have
[known limits](../specs/language-server-bridge-request-strategies.md#known-limits).

Prefer to reject a partly safe edit as a whole, because
applying the safe part could lose or duplicate text. Exceptions need a part that
is useful and harmless on its own, such as a completion without its import.

Indentation that the lines of a region share stays in the text the server sees.
The bridge gives it back to a formatting answer that took it off. Some lines
still have it, such as those of a string that the formatter left alone, and must
not get it twice. The grammar of the region's own language tells which, without
rules for the node names of each language. Code that the formatter was told to
ignore reads like code that it indented, so the layout of the code around it
tells the two apart. Where nothing tells whether a string was left alone, or
code behind a comment, the answer is refused: a block left as it was is better
than a broken one, or one that moves on each run. The specification has
[the rules](../specs/language-server-bridge-request-strategies.md#indentation-that-belongs-to-the-region).

## Consequences

The cost is that some valid edits are refused, automatic imports can be missing,
and every method that returns edits must pass through this check.

Blocks with an indentation of their own can be formatted without breaking the
host. Whether they are can depend on an installed parser, and parsing becomes
part of answering the request. Users see only a block that stays unformatted, so
a refusal has to name its reason in the log. Giving indentation back covers
formatting only. Other edits can still add a line at column 0 and end such a
block.

Ordinary code behind a comment can be refused as well, which its author can
avoid by indenting it once by hand. Ignored code can still move on each format
where neither the layout beside it nor a comment right ahead of it tells, as
when an attribute says to ignore it.

## Considered Options

Translating positions and trusting the server would be simpler and would reject
fewer edits, but errors would silently corrupt documents. Guessing a host prefix
from repeated text has the same flaw, since the repetition may be content.
Shared indentation is not such a guess: it is given back only where the region
opens behind other host text and the formatter took it off.

Taking the indentation off before the server sees the text would leave a formatter
nothing to remove. But the server would then have another text than the client,
and all positions are about the client's.

Refusing every answer with a line that may have been left alone would need no
grammar. It would leave most nested code unformatted, because such a line looks
like code that the formatter indented to its old column.

Ignored code could also be found by a list of the comments that formatters know.
The layout needs no such list, and also finds code that was left alone for any
other reason. Refusing code that nothing can be compared with even without a
comment would be stricter, but would leave most code unformatted that was not
indented before.

## More Information

See [Language Features](../language-features.md).

### Related Decisions

- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
- [concatenated-formatting-pipeline](concatenated-formatting-pipeline.md)
- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md)
