# Deprecation Removal Deadlines

## Context and Problem Statement

"May be removed in a future release" gives users nothing to plan with and
maintainers no reason to act. Deprecated configuration paths can then survive
indefinitely, because no part of the project knows when they are due.

## Decision

Record the removal version in the code that declares the deprecation, and let the
build compare it with the version being built. Once the deadline is reached, the
build fails while the declaration remains. Raising the major version thus reveals
what is due, locally as well as in CI.

User-facing notices must name the version that the build enforces, or the promise
and the check can drift apart. The declaration and the old behavior must also be
removed together, since deleting only the declaration would silence the check and
keep the path.

## Consequences

Every deprecation needs a deadline up front, and a major version can be held up
until all due paths are gone.

## Considered Options

A manual audit is easy to forget. Scanning comments in CI has no firm tie to the
code and lets a local build pass when the release is already blocked.

## More Information

See [Removal schedule](../specs/configuration-merging-strategy.md#deprecations).

### Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md): the top-level
  `autoInstall`
- [semantic-token-capture-mapping-config](semantic-token-capture-mapping-config.md):
  the top-level `captureMappings`
- [base-language-inheritance](base-language-inheritance.md): `aliases`
- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md):
  `rootMarkers`
