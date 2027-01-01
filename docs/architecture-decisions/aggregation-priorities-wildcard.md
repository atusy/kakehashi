# Aggregation Priorities Wildcard

## Context and Problem Statement

The same priority list used to mean two things. Where it expressed a preference,
unlisted servers still took part as fallbacks. In a formatting pipeline, unlisted
servers were excluded. The list alone could not tell a user which servers would
see a document.

## Decision

Make the list the sole authority on participation, for servers and for layers.
A strategy decides how to combine the participants, but cannot admit one that the
list leaves out. Installed servers are an open-ended set, so the server list has a
wildcard for "the rest". Layers are a fixed set and need none.

## Consequences

Existing lists written as preferences now exclude the servers they omit. The
wildcard also carries no order among its members, so reproducible formatting still
requires naming servers explicitly.

## Considered Options

A separate exclusion list would split participation between two settings, and
still not say where the remaining servers rank.

## More Information

See the [specification](../specs/aggregation-priorities-wildcard.md) and
the [user guide](../README.md).

### Related Decisions

- [concatenated-formatting-pipeline](concatenated-formatting-pipeline.md): the
  pipeline whose allowlist this generalizes
- [cross-layer-aggregation](cross-layer-aggregation.md): the same rule over layers
- [any-language-server-wildcard](any-language-server-wildcard.md): `"*"` in
  `languages`
