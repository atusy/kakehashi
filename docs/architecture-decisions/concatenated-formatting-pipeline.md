# Concatenated Formatting Pipeline

## Context and Problem Statement

Users chain formatters such as `isort` and `black` over the same code. If each
formats the original text independently, both return edits covering the whole
region. LSP forbids overlapping edits, and no general merge can recover what the
two tools would have produced together.

## Decision

Compose formatters as a sequential pipeline in kakehashi, which owns the text
between steps. Each server formats the previous server's output, and only the
final result is translated back to the host, as one replacement of the region.
The configured order determines the result, not response timing.

Intermediate text is a state the editor has never applied. It lives in scratch
documents, separate from the virtual documents that serve other requests.
Otherwise, a concurrent hover or diagnostic would be answered for text that does
not exist in the editor. Host knowledge, such as line prefixes, stays out of the
pipeline and is restored once at its end. So is the indentation that a region's
lines share and a formatter takes off, as in every formatting answer (see
[language-server-bridge-request-strategies](language-server-bridge-request-strategies.md)).
If restoring is impossible, the region is left unformatted.

## Consequences

The cost is latency that adds up over all steps. Replacing the whole region also
makes undo coarser and can disturb the cursor and folds.

## Considered Options

Requesting edits in parallel and stacking those that do not overlap would be
faster for small edits. Whole-document formatters would still always conflict,
and retrying could oscillate between two of them.

## More Information

See the [specification](../specs/concatenated-formatting-pipeline.md).

### Related Decisions

- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md)
- [cross-layer-aggregation](cross-layer-aggregation.md)
- [language-server-bridge-request-strategies](language-server-bridge-request-strategies.md)
