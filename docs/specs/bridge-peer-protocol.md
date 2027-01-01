# Bridge Peer Protocol Specification

**Availability**: implemented, experimental. For the rationale, see the
[bridge-peer-protocol decision](../architecture-decisions/bridge-peer-protocol.md).

These requests go from a downstream language server to kakehashi. They are not
registered on the editor-facing service.

| Method | Params | Result |
|---|---|---|
| `kakehashi/bridge/peer` | `{ textDocument?: TextDocumentIdentifier, name?: string }` | `Peer[]` |
| `kakehashi/bridge/peer/request` | `{ id: string, method: string, params?: object \| array }` | `ForwardResult` |

## Opting in

Start kakehashi with `KAKEHASHI_EXPERIMENTAL=true` (exactly `true`). Downstream
servers then see
`initialize.params.capabilities.experimental.kakehashi.bridgePeer: true`.
Otherwise the flag is absent, even if the editor supplies it, and both methods
return `MethodNotFound` (`-32601`).

## Discovery

```typescript
type Peer = {
  name: string;                        // key in `languageServers`
  id: string;                          // opaque; echo it back, never parse it
  workspaceFolders: WorkspaceFolder[]; // [] when the connection has none
};
```

The result holds the running connections other than the caller's own, sorted by
`id`. The filters combine with AND:

- `name` matches the configured server name exactly.
- `textDocument` keeps peers that have this document open: the URI as the
  downstream server sees it (including a virtual URI), or the host document of an
  injection they have open. A document that is not open matches nothing.

Omit a filter to leave it out; an explicit `null` is `InvalidParams`.

An `id` names a connection slot, so it stays valid when the process behind it is
replaced under the same server and root.

## Requests

The target receives `method` and `params` unchanged under a new request id. An
omitted `params` stays omitted. URIs and positions are not translated,
capabilities are not checked, and documents are not opened.

```typescript
type ForwardResult =
  | { result: LSPAny }         // present even when null
  | { error: ResponseError };  // the target's own error
```

An error from the target is therefore a *successful* outer result. The outer
request fails only when kakehashi could not complete the forwarding.

These inner requests are refused:

- `initialize`, `initialized`, `shutdown`, `exit`, and `$/cancelRequest`
- `params` with a `partialResultToken`, at the top level or in an element of an
  array

Progress for a caller-supplied `workDoneToken` is not routed to the caller.

### Cancellation and limits

- To cancel, cancel the outer request. It fails with `RequestCancelled`
  (`-32800`). kakehashi drops the inner request if it is still queued, and
  otherwise sends the target a best-effort `$/cancelRequest`.
- A request fails after 30 seconds without an answer. It also counts toward the
  target connection's liveness timeout.
- A caller can have 64 peer requests awaiting settlement. A cancelled or timed
  out request that was already sent keeps its place until the target answers or
  kakehashi gives up on it.
- If the caller has stopped waiting and the write to the target is still
  incomplete 30 seconds after it began, kakehashi fails the target connection and
  every request pending on it. A target that reads one very large message slowly
  is affected as well, because only completion of the whole message is visible.

## Errors

Malformed outer params, an empty `method`, and inner `params` that are neither an
object nor an array fail with `InvalidParams` (`-32602`). Unknown members of the
outer params are ignored. Other failures use `RequestFailed` (`-32803`) with a
`data.reason`:

| `data.reason` | Meaning |
|---|---|
| `unknownPeer` | the id is unknown, is the caller's own, or is not running |
| `methodDenied` | the inner method controls the connection lifecycle |
| `partialResultsUnsupported` | the inner params carry a `partialResultToken` |
| `forwardFailed` | the inner request could not be queued |
| `tooManyRequests` | the caller already has 64 requests awaiting settlement |
| `connectionLost` | the target connection ended before answering |
| `requestTimeout` | the target did not answer in time |
| `malformedResponse` | the target's answer is not a valid response |
