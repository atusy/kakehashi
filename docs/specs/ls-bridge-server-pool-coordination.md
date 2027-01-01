# Bridge Server Pool: Specification

**Availability**: this describes current behavior, except for [Proposed behavior](#proposed-behavior). For the rationale, see the [server pool decision](../architecture-decisions/ls-bridge-server-pool-coordination.md).

[Bridge configuration](../README.md#bridge-configuration) covers workspace roots, `preferSharedInstance`, restarts after a crash, priorities, and strategies. Document notifications and errors are covered by the [message ordering specification](ls-bridge-message-ordering.md).

## Choosing a connection

| Document | Connection |
|---|---|
| has a workspace root of its own | one per server and root |
| has none | one per server, shared by all such documents |
| any, with `preferSharedInstance` | one per server, if the server supports folder changes |

A server supports folder changes if one of these applies:

- It announces `workspace.workspaceFolders` with `supported: true` and `changeNotifications: true`.
- It has a current registration for `workspace/didChangeWorkspaceFolders`. A string in `changeNotifications` counts as one, and the server can withdraw it.

If the server does not support them, documents with their own root get one process per root, while the others stay on the shared connection. When support is registered later, those processes are retired, and their documents are re-opened on the shared connection.

## Follow-up requests

These requests name no document, so kakehashi stores where an item came from in its `data`:

- `completionItem/resolve`, `codeAction/resolve`, `codeLens/resolve`, `documentLink/resolve`, `inlayHint/resolve`
- incoming and outgoing calls, supertypes, and subtypes

Clients must return `data` unchanged, as LSP requires.

Completion items and code actions are resolved by the current connection for the document, even if the server has restarted since. When that does not work:

- A completion item is returned as it was.
- A code action without an edit, command, or reason for being disabled fails with `RequestFailed`, so that the client can ask for new actions.

## Malformed `initialize` responses

| Problem | Effect |
|---|---|
| A feature capability is malformed, such as `hoverProvider` | that capability is dropped with a warning, and the others are kept |
| `capabilities` is missing or `null` | the server continues without capabilities |
| The result or `capabilities` is not an object | initialization fails |
| `positionEncoding`, or the older `offsetEncoding`, is not `utf-16` | initialization fails |

An encoding that is missing or `null` counts as UTF-16.

## Forwarded messages

`window/logMessage` and `window/showMessage` from servers reach the editor with the prefix `[kakehashi:<server>]`. Log messages are filtered by [`features."window/logMessage".logLevel`](../README.md#configuration-options), while shown messages are not. Up to 256 messages can wait to be delivered. Beyond that, new ones are dropped.

## Reopening documents

See [why recovery uses current documents](../architecture-decisions/respawn-reopen-derives-its-targets.md).
On replacement, host and region targets are considered separately. Recorded
routing takes precedence over settings and workspace markers. Host attachment
does not wait for parsing. Checking membership does not start other servers.

A document belonging elsewhere is not a failure. A document whose regions
cannot be determined can leave the repair incomplete. In particular, if parsing
has settled without a tree, the sweep can end without scheduling another one.
A later parse may reopen the regions. Commands waiting for repair can be lost.

## Proposed behavior

When several servers work on one request, waiting for them would be limited in time. If at least one has answered by then, its result is returned, marked as incomplete where LSP allows it, for example with `isIncomplete: true` for completions. Otherwise the request fails with `RequestFailed` and one of these messages:

| Situation | Message |
|---|---|
| Nobody answered in time | `bridge: aggregation timeout, no responses received` |
| Every server returned an error | `bridge: all downstream servers failed` |
| No server is configured for the method | `bridge: no provider for {method} in {language}` |
