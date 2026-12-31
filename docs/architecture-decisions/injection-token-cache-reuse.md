# Injection Token Cache Reuse

Cache semantic tokens per injected region, so that an edit in one block does not
retokenize the others. Reuse region discovery only for the tree it came from.

A whole-document token cache misses on every keystroke. For a one-character edit
in Markdown with 150 blocks, tokenizing the regions took 1.7 ms of 4.9 ms. A
stale hit shows wrong colors, which is worse than a slow answer, so each cached
result is bound to exactly what it was derived from.

- **Cache before overlap resolution, in region-relative coordinates.** Final
  tokens have lost the priorities needed to resolve overlaps at region edges.
- **Key by content and resolved language, valid for one query and settings
  generation.** Clearing the cache on reload is not enough, because a computation
  already running could store its old result afterwards.
- **Reuse only regions that move as a whole.** Their content starts at column 0,
  has no host prefix such as `> `, and is not part of an `injection.combined`
  group. Combined regions are parsed together, so an edit in one can change the
  tokens of another whose text is unchanged.
- **Rediscover regions for every new tree.** Discovery is what notices added,
  removed, or split blocks. Matching by a text hash would not identify the tree
  that the ranges came from.
- **Never reuse incomplete results.** A grammar or query that is not loaded looks
  like a region without tokens; caching that would leave it uncolored after the
  grammar arrives.

## Trade-offs

Host tokens, discovery, and overlap resolution are still computed for every edit,
so the gain matters mostly in documents with many blocks. Quoted, indented, and
combined regions do not benefit. Cached data takes memory while the document is
open.

## Related Decisions

- [semantic-token-overlap-resolution](semantic-token-overlap-resolution.md)
- [parse-snapshot-architecture](parse-snapshot-architecture.md)
