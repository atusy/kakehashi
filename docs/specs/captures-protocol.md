# Captures Protocol Specification

This document describes the implemented behavior of `kakehashi/captures/*` that a
client or a maintainer needs beyond the user-facing description in
[Language Features § Captures](../language-features.md#captures). The reasons are in
the [captures-protocol ADR](../architecture-decisions/captures-protocol.md).

## Result shapes

| Method | Parameters | Result |
|---|---|---|
| `kakehashi/captures/full` | `textDocument`, `kind`, `injection?` | `CapturesResult \| null` |
| `kakehashi/captures/full/delta` | `textDocument`, `kind`, `previousResultId` | `CapturesResult \| CapturesDelta \| null` |
| `kakehashi/captures/range` | `textDocument`, `kind`, `range`, `injection?` | `{ matches, skipped } \| null` |

The types are defined in [Language Features](../language-features.md#captures).

`(language, patternIndex)` identifies a pattern; `patternIndex` alone does not,
because every layer compiles its own query. The order of `matches` is
deterministic, and deltas depend on it. `skipped` is sorted by language, then by
position in the query. A delta does not carry `skipped`; the client keeps the list
from its last full result.

## Kind resolution

`kind` must match `[A-Za-z0-9_-]+`. Anything else, including path separators, is
rejected with `InvalidParams` before a file is looked up.

A valid kind resolves to `queries/<language>/<kind>.scm` on the search paths, with
the same [modelines](../README.md#query-modelines) as other queries. For each
language in the request, the outcome is one of:

| Query file | Effect |
|---|---|
| Compiles | Its matches are returned. |
| Compiles in part | The valid patterns run; the others are listed in `skipped`. |
| Has no usable pattern | No matches. The errors appear in `skipped` if another language compiled the kind; otherwise the result is `null`. |
| Missing or unreadable | The language contributes nothing. |

A kind that compiles but matches nothing gives an empty `matches`, not `null`.

## The `injection` parameter

`injection` is a boolean and defaults to `false`. Unlike `kakehashi/node`, it does
not accept a layer number.

- `false` queries the host tree only.
- `true` visits the host first, then the injected regions by start position. Regions
  nested in a region are visited before its next sibling. Nesting is followed up to
  10 levels.

Each layer uses the kind file of its own language, so the kind is available as soon
as one visited language has a usable file. Regions whose grammar is not loaded are
left out, and a later request includes them once the grammar is installed. With
`range`, regions outside the range are skipped along with everything nested in them.

## Delta semantics

The server remembers one result per document, kind, and injection mode. Each
successful `full` or `full/delta` replaces it and returns a new `resultId`.
`full/delta` takes no `injection`, because the previous result determines the mode:

| `previousResultId` | Response |
|---|---|
| Is the remembered result of a mode | A delta in that mode |
| Is unknown, and one mode has a remembered result | A full result in that mode |
| Is unknown, and both or neither mode has one | `null` |

A request that another one overtakes may also get a full result, or `null` if the
mode has become ambiguous. Clients should therefore handle all three response types.

A delta has no edit if nothing changed, and one edit otherwise. The edit replaces
everything between the common beginning and the common end of the two match lists.
Matches are compared as a whole, including node ids, ranges, and metadata.

For example, this replaces the fourth match and adds one after it:

```json
{ "resultId": "42", "edits": [{ "start": 3, "deleteCount": 1, "data": [{}, {}] }] }
```

(`{}` stands for a whole match.)

Closing the document discards its remembered results, and a reopened document
starts over. `range` has no `resultId` and does not affect them.

## Freshness

Results are computed only for the current text:

- `full` and `full/delta` wait up to 10 seconds for the parse of the latest edit.
- `range` does not wait for an edit to be parsed and returns `null` instead.
- All three wait up to 15 seconds for the first parse of a document.

If the text or the query settings change while `full` or `full/delta` is computing,
the result is dropped and the response is `null`.

## Null vs. error semantics

`null` means that there is nothing to return now:

- the document is not open, or has no known language or tree;
- no visited language has a usable file for the kind;
- the result would not be for the current text;
- a delta cannot determine its mode;
- a newer request took over the computation.

After `null` from `full/delta`, call `full`. If `full` returns `null`, a parse
may finish without another edit. Schedule a bounded retry with a delay; there
is no server-side refresh. Avoid a tight loop: the kind may not exist.

Only a malformed `kind` (`InvalidParams`) and a request cancelled by the client
(`RequestCancelled`) are reported as errors by these rules.
