# Captures Protocol

Expose query results through `kakehashi/captures/full`, `full/delta`, and
`range`, modeled on LSP semantic tokens. The server owns the queries; a client
names only a `kind`, which resolves to a query file on the search paths, so a new
kind needs no code change.

Sticky context, folds, and textobjects need whole query matches and ask again on
every cursor move, scroll, and edit. The earlier `kakehashi/query` took query
text from the client, which resent it each time and gave the server nothing
stable to cache or compare. It is replaced rather than kept alongside, because
its real consumers all use named assets.

- **Results are grouped by match.** A flat array would lose which captures, such
  as `@context` and `@context.end`, belong together. Capture names are the
  query's own, unaffected by semantic-token mappings.
- **Nodes are ordinary node handles with inline ranges**, so a bulk result needs
  no request per node.
- **Injection is a choice between the host and all layers.** The layer numbers of
  `kakehashi/node` index layers under a cursor and mean nothing across a whole
  document, where regions are siblings.
- **Deltas are positional** and rely on a deterministic match order. With deltas by
  node identity, clients would have to rebuild that order. A delta keeps the
  injection mode of the result it continues, or is `null` if the mode cannot be
  determined; guessing could silently return the wrong layers.
- **There is no result limit.** Silent truncation would corrupt later deltas;
  `range` is the way to ask for less.

## Trade-offs

Deltas save bandwidth, not computation. Trying out a query requires a file on a
search path, and clients must answer a `null` delta by requesting `full`.

A failing predicate discards the whole match, as in Neovim's `iter_matches`,
whereas highlighting filters per capture.

The [captures specification](../specs/captures-protocol.md) defines resolution,
ordering, deltas, and `null`.

## Related Decisions

- [node-reference-protocol](node-reference-protocol.md)
- [capture-text-metadata](capture-text-metadata.md)
- [parse-snapshot-architecture](parse-snapshot-architecture.md)
