# Snapshot Freshness Specification

This document describes how requests behave while the tree of a document is older than its text, as
implemented. The reasons are in the
[parse-snapshot-architecture ADR](../architecture-decisions/parse-snapshot-architecture.md).

A snapshot is *current* if it was parsed from the latest text the server has received.

## Order of edits and requests

Edits change the text in the order they arrive, without waiting for a parse, so a request is never answered for a
text that lacks an edit sent before it, with the one exception below. If the request has to wait, a later edit can already be included.

Some requests, such as semantic tokens, captures, formatting, and rename, also wait until the handling of all
earlier changes to the document has finished. This does not include the parse. Others, such as hover and
completion, wait only if an edit follows an opening that is still being handled, and for at most 200 ms. The edit
may then not be applied yet when they are answered.

## Waiting for a parse

Requests that need a tree generally wait up to 15 seconds for the first parse.
`selectionRange` instead shares one 500 ms deadline across language loading
and snapshot waiting, even for the first parse. After the first parse, the
wait and the answer depend on the request:

| Request | Wait for a current snapshot | Otherwise |
|---|---|---|
| `semanticTokens/full`, `full/delta` | 10 s | `ContentModified` |
| `semanticTokens/range` | none | `ContentModified` |
| `formatting`, `rangeFormatting` | 500 ms | `ContentModified` |
| `selectionRange` | 500 ms | `ContentModified` |
| `kakehashi/captures/full`, `full/delta` | 10 s | `null` |
| `kakehashi/captures/range` | none | `null` |
| `kakehashi/node*` | none | `null` |
| Bridged requests at a position or range, such as hover, completion, and rename | 200 ms | No result from embedded regions |
| `documentSymbol`, `documentLink`, `documentColor`, `foldingRange`, `codeLens` | 200 ms | No result from embedded regions |
| `textDocument/diagnostic` | 200 ms | No result from embedded regions |

`ContentModified` is the LSP error `-32801`. The specification does not require clients to repeat such a
request.

If a document has no snapshot after the first wait, semantic tokens are empty and `selectionRange` is `null`.

Answers from the host document's own language servers need only the text, so a missing tree does not suppress
them.

## Requests that no longer matter

A client that cancels a waiting semantic token or full captures request gets `RequestCancelled`. If a newer
request replaces it, the older one gets an empty answer without an error.

If semantic tokens could not be served for the current text, the server asks clients that support it to
refresh them once the parse has finished.

## Reloads

A reload of settings or queries that affects open documents makes their snapshots outdated in the same way as an
edit, until the documents have been parsed again. Requests that collect results from all embedded regions return
`ContentModified` if the regions cannot be read consistently during the reload. If results of several layers are
combined with the `preferred` strategy, another layer can still answer.

A finished parser installation does not outdate the snapshots of other documents.
