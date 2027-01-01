# Semantic Token Capture Mapping Config

## Context and Problem Statement

A capture name belongs to a query. Its interpretation as a semantic token
belongs to one consumer. Putting that mapping on captures themselves makes
a highlighting preference look like a change to the data other clients read.

## Decision

Keep raw captures independent of presentation. Resolve the mapping in the
semantic token feature, with its configuration scoped to that feature. A
client asking for captures can then use the same query without inheriting
the editor's highlighting choices.

## Consequences

During migration, kakehashi must understand both the old global setting and
the feature-specific setting.

## Considered Options

Documenting the old global setting would avoid a migration, but would keep
suggesting that unrelated consumers share a vocabulary.

## More Information

See [Mapping keys and migration](../specs/configuration-merging-strategy.md#capture-mappings) and
the [user guide](../README.md).

### Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md): merging layers
- [wildcard-config-inheritance](wildcard-config-inheritance.md): the `_` language
- [deprecation-removal-deadlines](deprecation-removal-deadlines.md): when the former
  spelling is removed
