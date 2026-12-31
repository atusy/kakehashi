# Deprecation Removal Deadlines

Give every deprecated configuration path a major version that must remove it, and
fail any build of that version or a later one while the path is still declared.

A notice such as "may be removed in a future release" gives users nothing to plan
with, and nothing stops the old path from staying forever. An enforced deadline
settles both.

Paths deprecated in v0 stay accepted throughout v1 and are removed in v2. Later
deprecations declare their own deadlines. Fallbacks that are not deprecated are out
of scope.

Notices must name the same version that the build enforces, so that users are
promised neither more nor less. Meeting a deadline means removing the old behavior
together with its declaration. Deleting only the declaration would silence the check
and keep the path.

## Trade-offs

Every deprecation needs a removal version up front, and a major version bump can be
blocked until several paths are gone. In return, raising the version lists what is
due, in local builds as well as in CI.

Recording only the deprecating version does not say when support ends. A manual audit
is easy to forget. Scanning comments in CI relies on text with no firm tie to the
code, and lets a local build pass although the release is already blocked.

## Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md): the top-level
  `autoInstall`
- [semantic-token-capture-mapping-config](semantic-token-capture-mapping-config.md):
  the top-level `captureMappings`
- [base-language-inheritance](base-language-inheritance.md): `aliases`
- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md):
  `rootMarkers`
