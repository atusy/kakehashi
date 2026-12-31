# Language Server Bridge Virtual Document Model

Each injection region is given to language servers as a separate in-memory document.
Regions are joined into one document only on request.

Documentation mostly contains independent examples, which may each define `main` and
would conflict if joined. Separate documents also keep errors in their block and make
positions easy to map. Literate programs need the opposite, so a query can join the
regions of a pattern with `#set! injection.combined`. Host text between them becomes
whitespace, which keeps positions valid.

- Joined documents with gaps get no requests that produce edits. An edit across a gap
  would overwrite host text the server never saw.
- A document keeps its identity across edits where possible, so that servers keep their
  state. An index or content hash in the URI would change too often.
- One server process serves all documents that share its workspace.

Writing regions to disk was the first approach. It was replaced because most servers
accept documents in memory, while files need cleanup and expose content.

## Proposed, not implemented

- An `isolation` setting per host and injection language, such as
  `languages.org.bridge.python`, could join regions by configuration. The pair matters:
  Python is an example in Markdown but part of a program in Org mode. How to group
  regions, report conflicting definitions, and order blocks is still open.
- Servers that work only with files could get materialized ones. This would be a
  per-server exception, never the default, and the files must be cleaned up.

## Trade-offs

A host with many regions opens many documents. Definitions in other blocks are found
only by servers that index every open document, and servers that need real files may
return nothing.

## Related Decisions

- [language-server-bridge](language-server-bridge.md)
- [language-server-bridge-request-strategies](language-server-bridge-request-strategies.md)
- [lazy-node-identity-tracking](lazy-node-identity-tracking.md)
