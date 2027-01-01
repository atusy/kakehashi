# Language Server Bridge Request Strategies

## Context and Problem Statement

A language server sees an injected region as a complete document. It does not
know that the host puts `> ` before each line, or that other text surrounds the
region. An edit that is correct in its view can therefore damage the host
document. A misplaced hover, by contrast, is only a nuisance.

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

## Consequences

The cost is that some valid edits are refused, automatic imports can be missing,
and every method that returns edits must pass through this check.

## Considered Options

Translating positions and trusting the server would be simpler and would reject
fewer edits, but errors would silently corrupt documents. Guessing a host prefix
from repeated text has the same flaw, since the repetition may be content.

## More Information

See [Language Features](../language-features.md).

### Related Decisions

- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
- [concatenated-formatting-pipeline](concatenated-formatting-pipeline.md)
- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md)
