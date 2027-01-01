# Language Server Bridge Virtual Document Model

## Context and Problem Statement

Code blocks in documentation are mostly independent examples. If all blocks of a
language were joined into one document, two examples that each define `main`
would conflict, and a syntax error in one could break analysis of the others.

## Decision

Give each injection region its own in-memory virtual document by default,
with an identity that survives edits where possible. This confines errors to
their block, keeps position mapping local, and lets servers retain their state.
Identity cannot rest on an index or content hash, which would change with
ordinary edits.

Literate programs need the opposite, because their blocks form one program. That
is knowledge about the document format, so the injection query declares it with
`injection.combined`. Replace intervening host text with whitespace to preserve
positions. Withhold edits from joined documents with gaps
between their regions, because an edit across a gap could overwrite host text
that the server never saw.

A peer may also rewrite a virtual document before servers see it
([virtual-document-prepare-protocol](virtual-document-prepare-protocol.md)).
No edit can be mapped back through the rewritten text, so withhold edits from
such a document as well, joined or not. Inlay hints may still be shown on a
contiguous one, without their edits.

**Proposed:** joining could also be configured per pair of host and injection
language, since Python is an example in Markdown but part of a program in Org
mode. Grouping, conflicts, and block order remain open. Servers that require
files could get materialized ones, as an exception for each such server.

## Consequences

The cost is many open documents for a large host. Definitions in other blocks
are found only by servers that index all open documents, and servers that need
real files may return nothing.

## Considered Options

Writing regions to disk was tried first. Most servers accept in-memory
documents, while files need cleanup and expose content.

## Related Decisions

- [language-server-bridge](language-server-bridge.md)
- [language-server-bridge-request-strategies](language-server-bridge-request-strategies.md)
- [lazy-node-identity-tracking](lazy-node-identity-tracking.md)
- [virtual-document-prepare-protocol](virtual-document-prepare-protocol.md)
