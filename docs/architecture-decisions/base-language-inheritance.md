# Base Language Inheritance

Let a language variant name a single parent with `base` and inherit its parser,
queries, bridge settings, and other fields. The variant stays a language in its own
right and overrides only what differs.

Variants such as `rmd` and `qmd` used to be `aliases` of `markdown`. Two languages
could claim the same alias, an alias could not have its own bridge settings, and
adding a variant meant editing the parent. With `base`, the variant owns the
declaration, and language names are unique keys.

Chains may have several levels. Merge configuration layers first, resolve the base
chain in phase 2, and only then apply the `_` entries inside the result. Otherwise
a default can mask a more specific inherited value. `_` is also the usual last base of a chain. A language that names
itself ends the chain there and so opts out of `_`. An empty string could have
marked the end, but is easily confused with an omitted `base`.

A cycle is reported and cut instead of preventing startup, so that one mistake does
not take down unrelated languages.

## Trade-offs

A plain alias takes more to write, and long chains make the origin of a value harder
to see. Loading a parser for a variant also requires knowing the base, because the
library exports a symbol named after its own language.

Keeping `aliases` next to `base` would have preserved the conflicts and left two
mechanisms for one concept. Several parents would need precedence rules that are
hard to follow, and `bridge` already covers embedded languages.

`aliases` no longer has any effect. The key is accepted until its removal only to point
users to the migration.

The [specification](../specs/configuration-merging-strategy.md#base-languages)
defines chains, parser and query lookup, and migration from `aliases`. The
[user guide](../README.md) covers the setting.

## Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md): merging layers
- [wildcard-config-inheritance](wildcard-config-inheritance.md): the meaning of `_`
- [language-detection-fallback-chain](language-detection-fallback-chain.md): how a
  base takes part in detection
- [deprecation-removal-deadlines](deprecation-removal-deadlines.md): the end of
  `aliases`
