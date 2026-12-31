# Client-Requested Progress: Specification

**Availability**: `workDoneToken` is supported for injected regions as described here. The parts under [Not supported yet](#not-supported-yet) are not. For the rationale, see the [client progress decision](../architecture-decisions/ls-bridge-client-progress.md).

This covers progress for a token that the editor sends with a request. Progress that a server starts on its own is covered by the [work-done progress decision](../architecture-decisions/ls-bridge-work-done-progress.md).

## Whose progress is shown

| Servers taking part | Progress shown |
|---|---|
| One | that server's, even if it was selected by `"*"` |
| Several, a named server has the highest priority | that server's |
| Several, `"*"` has the highest priority | none |

The chosen server receives a token minted by kakehashi, and its `$/progress` is relayed under the editor's token. The other servers receive no token. If the chosen server never sends `End` for a `Begin` that was relayed, for example because the request was cancelled, kakehashi sends it.

## Methods

"Announced" means that kakehashi sets `workDoneProgress` in its capabilities for the method. A client that follows LSP sends no token otherwise.

| Method | Announced | Regions |
|---|---|---|
| `textDocument/references` | yes | one |
| `textDocument/definition` | yes | one |
| `textDocument/declaration` | yes | one |
| `textDocument/rename` | yes | one |
| `textDocument/typeDefinition` | no | one |
| `textDocument/implementation` | no | one |
| `textDocument/prepareCallHierarchy` | no | one |
| `textDocument/prepareTypeHierarchy` | no | one |
| `textDocument/documentSymbol` | yes | shared |
| `textDocument/formatting` | yes | shared |
| `textDocument/rangeFormatting` | yes | shared |
| `textDocument/inlayHint` | yes | shared |
| `textDocument/codeLens` | no | shared |
| `textDocument/codeAction` | no | first only |

- **One**: the request concerns a single region.
- **Shared**: several regions report to one indicator. The first `Begin` wins, and only its source is shown. Its `End` closes the indicator, even while other regions are still working ([#1173](https://github.com/atusy/kakehashi/issues/1173)).
- **First only**: regions are asked one after another, and only the first receives the token.

## Not supported yet

- Partial results: `partialResultToken` is not passed on ([#439](https://github.com/atusy/kakehashi/issues/439)).
- Progress composed by kakehashi for `concatenated` requests ([#440](https://github.com/atusy/kakehashi/issues/440)).
- Moving to the next named server when the first returns nothing. The indicator ends with the request instead ([#438](https://github.com/atusy/kakehashi/issues/438)).
- Requests to the servers of the host document. Tokens are removed ([#441](https://github.com/atusy/kakehashi/issues/441)).
- Announcing support for type definitions and implementations ([#447](https://github.com/atusy/kakehashi/issues/447)), and for code lenses ([#457](https://github.com/atusy/kakehashi/issues/457)).
