# Configuration Merging Strategy

Merge configuration from built-in defaults, the user's file, the project's file, and
the client, with later sources winning. Maps merge by key, and lists are replaced as
a whole.

This lets kakehashi run without configuration, keeps personal settings out of every
project, and lets a project commit its own. Sources closer to the current session
rank higher. Files named on the command line replace both discovered files.

A file may name base files, which are merged right before it. Base files cannot name
further ones, which avoids rules for cycles, depth, and duplicates. Client settings
cannot name any, so that they never make the server read more files.

## Constraints

- Relative paths are resolved against their own source before merging. Afterwards
  their origin is lost, and only the server's working directory would be left. Client
  paths are resolved again from the original settings when the workspace root changes.
- Variables are expanded once, after merging, because a second pass would read the
  `$$` escape twice. Path resolution must not alter what expansion sees.
- Omitted means inherit, and empty means clear. The top-level `languages` map cannot
  be cleared, because how to disable a language as a whole is undecided.
- Paths are checked per file, since a later layer can hide a broken one. Rules
  between fields are checked on the merged result, since a file may set only half.
- Unknown keys in a file are not fatal, so that versions of kakehashi can share it.
- A built-in default must not outrank a user's choice through a more specific key.

## Trade-offs

Replacing lists is predictable, but changing one query file means listing the others
again. Four layers make the origin of a value harder to find, and a scalar cannot be
returned to unset. All query files share one `queries` list, because a field per kind
would change the schema with every new kind.

Replacing whole entries would force users to repeat unrelated fields. Environment
variables suit nested settings poorly, but could be added for single values.

The [specification](../specs/configuration-merging-strategy.md) lists the rule for
each setting, and the [user guide](../README.md) covers the settings themselves.

## Related Decisions

- [startup-configuration-validation](startup-configuration-validation.md): unusable
  files
- [wildcard-config-inheritance](wildcard-config-inheritance.md): defaults within a map
- [base-language-inheritance](base-language-inheritance.md): inheritance between
  languages
- [downstream-settings-propagation](downstream-settings-propagation.md): client
  settings and downstream servers
