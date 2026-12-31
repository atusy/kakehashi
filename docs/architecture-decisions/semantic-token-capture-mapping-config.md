# Semantic Token Capture Mapping Config

Configure the mapping from captures to semantic token types under
`features."textDocument/semanticTokens".captureMappings`, keyed by language and then
by capture name.

The former top-level `captureMappings` looked like a mapping shared by every consumer
of captures. Only its `highlights` part had an effect, and only on semantic tokens.
Naming the setting after the LSP method it governs shows its scope, and dropping the
level for query kinds removes parts that do nothing.

Protocols that expose raw captures, such as `kakehashi/captures/full`, must stay
independent of this mapping. Layers and the `_` language work as for other settings.

The former spelling is deprecated. Until it is removed, both have to be read, and the
new one wins within a layer. The unused `folds` part has no replacement.

Documenting the narrow use of the old setting would have spared users the migration,
but its name would keep promising too much. The shorter `features.semanticTokens`
would break the convention that feature keys are LSP method names.

The [specification](../specs/configuration-merging-strategy.md#capture-mappings) defines
lookup, merging, and the former spelling. The [user guide](../README.md) covers the
setting.

## Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md): merging layers
- [wildcard-config-inheritance](wildcard-config-inheritance.md): the `_` language
- [deprecation-removal-deadlines](deprecation-removal-deadlines.md): when the former
  spelling is removed
