# Cross-Layer Result Aggregation

## Context and Problem Statement

An answer for a position in a code block can come from the block's servers, from
the host language's servers, or from Tree-sitter. Ranking them all in one list
would mix two kinds of names: servers, which users name freely, and layers, which
kakehashi defines. A server could collide with a layer, a misspelled layer would
pass as an unknown server, and the configuration of one target would decide when
other targets are consulted.

## Decision

Split aggregation into two independent stages. Each bridge target first combines
the answers of its own servers. A second stage then combines the layers `virt`,
`host`, and `native`, without knowing which servers contributed.

## Consequences

The split lets the two stages follow different strategies. Formatters for
one target usually compete, so one should win. The host and its regions cover
different text, so their formatting results can complement each other.

The cost is a second place to configure priorities. The layer stage also cannot
rank an individual injection language against the host. If that need is proven,
it belongs to the bridge target of that language, not to the layer order.

## Considered Options

Reserved server names such as `_self`, or tagged entries such as
`host:marksman`, would need only one list, but would put cross-layer dispatch
back into the configuration of a single target.

## More Information

See [Layer ordering](../specs/aggregation-priorities-wildcard.md#layers) and
the [configuration guide](../README.md).

### Related Decisions

- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md)
- [host-document-bridge](host-document-bridge.md)
- [concatenated-formatting-pipeline](concatenated-formatting-pipeline.md)
