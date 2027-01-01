# Configuration Merging Strategy

## Context and Problem Statement

Personal preferences, project conventions, and editor settings have different
owners. Forcing them into one source would leak personal settings into projects or
make every user repeat shared ones. Combining them, however, erases where each value
came from, and some values cannot be interpreted without that.

## Decision

Keep each source as a separate layer, and merge the layers into one configuration
that the rest of kakehashi reads. Layers closer to the current session win. Maps
merge by key so that a layer states only what it changes, while lists are replaced
as a whole.

What a step needs to know determines its place:

- Relative paths are resolved and checked within each layer, while their origin is
  known and before another layer can hide a broken one.
- Variables are expanded once, after merging, since a second pass would misread
  escapes.
- Rules between fields are checked on the merged result, since one layer may supply
  only half of a valid setting.

Files may name base files, but only one level deep, which avoids rules for cycles
and duplicates. Client settings cannot, so they never cause further file reads.

## Consequences

Replacing lists is predictable, but extending one means repeating it. With several
layers, the origin of a value is also harder to trace.

## More Information

See the [specification](../specs/configuration-merging-strategy.md) and
the [user guide](../README.md).

### Related Decisions

- [startup-configuration-validation](startup-configuration-validation.md): unusable
  files
- [wildcard-config-inheritance](wildcard-config-inheritance.md): defaults within a map
- [base-language-inheritance](base-language-inheritance.md): inheritance between
  languages
- [downstream-settings-propagation](downstream-settings-propagation.md): client
  settings and downstream servers
