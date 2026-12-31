# Semantic Token Overlap Resolution

Return semantic tokens that never overlap, by splitting outer tokens around more
specific ones in a single step after all tokens are collected.

Captures overlap when nodes nest, as with bold text in a heading, and when a host
captures code that an injected language captures too. By default, LSP does not allow
overlapping tokens. Discarding all but one would lose the outer token even where
nothing covers it.

## Rules

- **Injected code replaces the host's view of it**, which is wrong there and not just
  less specific. Host tokens inside a region are removed only if the region produced
  tokens, so that a block in an unknown language keeps its highlighting. Host tokens
  that cover a region exactly or reach beyond it may still apply.
- **Elsewhere, the most specific token wins**, unless a query sets a priority. The
  outer token remains around it.
- **Code interpolated into a string is cut out of the string.** Its spaces and
  punctuation often have no token, so the string would show through. The extent is
  inferred from existing captures and the tree, which needs no list of languages and
  works with users' queries, but can mistake text for code or the reverse.

## Trade-offs

A position carries one token type, so bold text in a heading is no longer marked as
heading. The rules at the edges of regions are subtle.

Query priorities alone choose a winner but do not split, and do not work across
injections. Splitting during collection is not possible, because injected tokens are
collected in parallel. Returning a layer per injection has no counterpart in LSP. For
interpolation, node lists or extra queries would need upkeep for every language.

## Open Question

For clients that declare `overlappingTokenSupport`, keeping nested tokens unsplit could
preserve both heading and bold. Host tokens in injected code would still have to go.
This depends on how editors display overlaps and combine them with
`augmentsSyntaxTokens`. Until it is decided, tokens never overlap for any client.

The [specification](../specs/semantic-token-overlap-resolution.md) has the exact rules
and known limits.

## Related Decisions

- [semantic-token-capture-mapping-config](semantic-token-capture-mapping-config.md): how
  captures become token types
- [injection-token-cache-reuse](injection-token-cache-reuse.md): reusing tokens of
  unchanged regions
