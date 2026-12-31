# Semantic Token Overlap Resolution

Captures overlap when nodes nest, and when a host and an injected language both
describe the same text. LSP does not allow overlapping tokens by default, but keeping
only one token would also lose highlighting where nothing else covers it.

No collector can settle this alone. Injected tokens are collected in parallel, and
none of the collectors sees the others' results. Let them emit overlapping tokens,
and give a single step after collection sole responsibility for splitting them into
a sequence without overlaps.

Preserve each token's origin until that step. A host capture inside injected
code can be wrong, not just less specific. An outer heading around bold text,
by contrast, should survive on both sides of the inner token.

Query priorities alone can pick a winner but cannot split tokens or work across
injections. Code interpolated into strings is recognized from existing captures and
the tree. This avoids upkeep for every language, but can misjudge what is code.

Each position carries only one token type, so bold text in a heading loses its
heading type. Whether to keep nested tokens for clients that declare
`overlappingTokenSupport` is still open. It depends on how editors display overlaps
and combine them with `augmentsSyntaxTokens`.

See the [specification](../specs/semantic-token-overlap-resolution.md).

## Related Decisions

- [semantic-token-capture-mapping-config](semantic-token-capture-mapping-config.md): how
  captures become token types
- [injection-token-cache-reuse](injection-token-cache-reuse.md): reusing tokens of
  unchanged regions
