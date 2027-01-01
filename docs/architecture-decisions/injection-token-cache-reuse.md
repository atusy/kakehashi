# Injection Token Cache Reuse

## Context and Problem Statement

An edit in one code block should not retokenize every other block, but a cache of
the whole document's tokens misses on every keystroke. A finer cache risks
something worse than slowness: a stale hit shows wrong colors.

## Decision

Cache tokens per injected region, between tokenization and overlap
resolution. Entries use region-relative coordinates, so a region can move without
losing its tokens. Caching final tokens instead would lose the priorities needed
to resolve overlaps at region edges.

Each entry is bound to everything it was derived from: the content, the resolved
language, and the generation of queries and settings. Clearing the cache on
reload would not be enough, because a computation already running could store its
old result afterwards. Results computed without a needed grammar or query are not
cached, since they look the same as a region that has no tokens.

Region discovery stays outside this cache and belongs to a single tree. Only
discovery can notice that blocks were added, removed, or split, and a matching
text hash does not show that old ranges fit the new tree.

## Consequences

Reuse requires that a region's tokens depend on that region alone and move with
it as a whole. Quoted, indented, and combined regions do not qualify and are
always recomputed. Host tokens, discovery, and overlap resolution also remain a
cost of every edit, so the gain is mostly in documents with many blocks.

## Related Decisions

- [semantic-token-overlap-resolution](semantic-token-overlap-resolution.md)
- [parse-snapshot-architecture](parse-snapshot-architecture.md)
