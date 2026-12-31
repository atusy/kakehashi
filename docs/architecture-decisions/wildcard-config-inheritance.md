# Wildcard Config Inheritance

In maps keyed by language, server, or method, let the `_` entry supply defaults that
other entries inherit field by field, with the specific entry winning.

Many entries share most of their settings. Configuration layers combine sources, not
entries within one map, so common values would otherwise be repeated. With `_`, a user
can enable bridging for all languages and disable a single pair.

Wildcards are resolved after the layers are merged, so a specific value from a lower
layer wins over a `_` value from a higher one. Nested maps are resolved from the
outside in. Omitting a field inherits, and an empty value states "none", since an entry
could not clear what it inherits otherwise. For servers, `_` is only a template and
never a server itself. For languages, it is the usual end of the `base` chain.

## Exceptions

Each exception weakens the rule and needs a reason:

- `bridge._self.enabled` never inherits. Bridging the host document needs explicit
  consent, which a default meant for injections must not give.
- `kakehashi/bridge/routing` does not inherit from `aggregation._`. Existing entries
  there list language servers and would silently exclude every routing provider. The
  cost is that a deliberate restriction there does not reach routing either. The key
  already resolves this way, but ordering providers by it is only proposed.

## Trade-offs

Users have to understand merging across layers and within a map to predict a value, and
`_` cannot be the name of a language or server.

The [specification](../specs/configuration-merging-strategy.md) defines the resolution
order, and the [user guide](../README.md) covers the settings.

## Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md): merging layers
- [base-language-inheritance](base-language-inheritance.md): the `base` chain
- [host-document-bridge](host-document-bridge.md): why host bridging is opt-in
- [bridge-routing-protocol](bridge-routing-protocol.md): routing providers
