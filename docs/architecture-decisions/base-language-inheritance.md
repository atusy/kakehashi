# Base Language Inheritance

## Context and Problem Statement

Variants such as `rmd` and `qmd` were once `aliases` listed by `markdown`. That put
the relationship in the wrong place: two parents could claim the same alias, adding
a variant meant editing its parent, and a variant had no entry of its own to hold
different bridge settings.

## Decision

Let the variant own the relationship. Each variant is a language in its own right,
names a single parent with `base`, and overrides only what differs. Because language
names are unique keys, conflicting claims cannot be expressed.

Inherited values are more specific than general defaults, so the base chain must be
resolved before `_` fills the gaps. A broken chain must stay a local problem: a
cycle is reported and cut, and unrelated languages keep working.

## Consequences

Simple aliases become more verbose, and long chains obscure where a value came from.
A variant's identity also no longer matches its parser's: the library exports a
symbol named after its own language, so loading it requires knowing the base.

## Considered Options

Several parents would need precedence rules that are hard to follow. Keeping
`aliases` alongside `base` would preserve the conflicts.

## More Information

See the [specification](../specs/configuration-merging-strategy.md#base-languages) and
the [user guide](../README.md).

### Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md): merging layers
- [wildcard-config-inheritance](wildcard-config-inheritance.md): the meaning of `_`
- [language-detection-fallback-chain](language-detection-fallback-chain.md): how a
  base takes part in detection
- [deprecation-removal-deadlines](deprecation-removal-deadlines.md): the end of
  `aliases`
