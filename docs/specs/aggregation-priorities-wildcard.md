# Aggregation Priorities Wildcard

Details of the server-level `priorities` list that the
[bridge configuration](../README.md#bridge-configuration) guide leaves out. See
the [decision record](../architecture-decisions/aggregation-priorities-wildcard.md)
for the reasons.

## Expansion

- Only the first `"*"` counts. Further ones are ignored.
- A repeated server name keeps its first position.
- A name that matches no candidate server is ignored and logged at debug level.
  This is not always a mistake: a list inherited from `bridge._` can name servers
  that exist only for other injection languages.
- `maxFanOut` counts servers after the expansion, in list order. It can cut the
  group behind `"*"` short.

## Strategies

| Strategy | Listed servers | Servers behind `"*"` |
|---|---|---|
| `preferred` | The first non-empty response in list order wins | Compete at that position, and the first non-empty response wins |
| `concatenated`, merging responses | All responses are collected in list order | Included at that position |
| `concatenated`, formatting pipeline | Run one after another in list order | Ignored |

A method can apply its own order to the collected responses afterwards.

The formatting pipeline needs at least one server name. See
[which servers run](concatenated-formatting-pipeline.md#which-servers-run) for what
happens without one.

## Layers

[Layer aggregation](../architecture-decisions/cross-layer-aggregation.md) is
configured per method under `languages.<lang>.layers.aggregation`. Its priority
list admits only the listed layers; `[]` disables the method. The default order
is `virt`, `host`, `native`. Only the deepest applicable injection participates.
Listing `host` does not enable host bridging.

With `preferred`, layers can be queried concurrently but the highest-ranked
non-empty answer wins. Diagnostics, code actions and formatting default to
`concatenated` across layers. For formatting, the host runs on the regions'
output. Semantic tokens and pushed diagnostics do not follow this ranking.
