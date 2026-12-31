# Bridge Client Control Protocol: Proposed Specification

**Availability**: proposed. None of these methods exist yet, and details may
change before they ship. For the rationale, see the
[bridge-client-control-protocol decision](../architecture-decisions/bridge-client-control-protocol.md).

These methods would go from the editor to kakehashi. The initialize result would
announce them as `capabilities.experimental.kakehashi.bridgeClient: true`.

| Method | Params | Result |
|---|---|---|
| `kakehashi/bridge/client` | `{ textDocument?, name? }` | `Client[]` |
| `kakehashi/bridge/client/request` | `{ id, method, params? }` | `ForwardResult` |
| `kakehashi/bridge/client/notify` (notification) | `{ id, method, params? }` | none |
| `kakehashi/bridge/client/documents` | `{ id, documentSelector? }` | `OpenDocument[]` |
| `kakehashi/bridge/client/serverInfo` | `{ id }` | `ServerInfo \| null` |
| `kakehashi/bridge/client/serverCapabilities` | `{ id }` | `{ static: ServerCapabilities, dynamic: Registration[] }` |
| `kakehashi/bridge/client/workspaceFolders` | `{ id }` | `WorkspaceFolder[]` |
| `kakehashi/bridge/client/stop` | `{ id }` | `null` |
| `kakehashi/bridge/client/restart` | `{ id }` | `null` |

## Listing clients

```typescript
type Client = {
  name: string;  // key in `languageServers`
  id: string;    // opaque; echo it back, never parse it
  status: "starting" | "running" | "stopping" | "stopped" | "failed";
};
```

| Status | Meaning |
|---|---|
| `starting` | the process is being spawned or initialized |
| `running` | ready for requests |
| `stopping` | shutting down, or termination is not confirmed yet |
| `stopped` | stays down until `restart`, after a `stop` or a restart that could not produce a connection |
| `failed` | the connection failed; a later use of the server may replace it |

The filters combine with AND, and without filters all clients are listed.

- `name` matches the configured server name.
- `textDocument` keeps the clients that the document or its injections are routed
  to, including one whose start failed. A document that is not open matches
  nothing, and neither does a route that is still being decided.

The id would be the pool's readable connection key, for example `lua`,
`tsgo@file:///repo/a`, or `tsgo#shared`. To keep it unambiguous, server names
containing `@` or `#` would be rejected with a notice.

## Pass-through

`method` and `params` are forwarded unchanged: no URI or position translation, no
capability check, and no document tracking. Inner `params` must be an object, an
array, or absent. `initialize`, `initialized`, `shutdown`, `exit`, and
`$/cancelRequest` are denied.

```typescript
type ForwardResult =
  | { result: LSPAny }         // present even when null
  | { error: ResponseError };  // the server's own error
```

- There is no timeout. Cancelling the outer request fails it with
  `RequestCancelled` (`-32800`) and cancels the inner one.
- The number of concurrent requests per connection is limited.
- `request` always sends a request and `notify` always sends a notification, even
  if the method is of the other kind.
- `notify` never reports an error. A message that is denied, malformed, or
  addressed to a client that is not `running` is dropped and logged.
- Messages the server sends in response, such as progress or
  `workspace/applyEdit`, follow normal bridge handling and are not returned to the
  caller. A `workDoneToken` may collide with one of the bridge's own.

## Inspection

```typescript
type OpenDocument = {
  uri: string;       // as the downstream server sees it
  languageId: string;
  version: number;
  hostUri?: string;  // set for injections
};
```

- `documents` lists the documents the bridge opened, not those opened through
  pass-through. `documentSelector` matches `language`, `scheme`, and a string
  `pattern`; relative patterns and notebook filters are `InvalidParams`. A
  `stopped` client returns `[]`.
- `serverInfo` is `null` when the server provided no usable value.
- `serverCapabilities` returns the capabilities the bridge understood at
  initialization, not a copy of the server's message, plus the active dynamic
  registrations.
- `workspaceFolders` returns the connection's current folders, possibly `[]`.

Apart from `documents` on a `stopped` client, these requests fail unless the client
is `running`.

## Stop and restart

`stop` returns `null` once the process is confirmed gone, and also when the client
is already stopped. A running server gets the normal shutdown handshake, followed
by forced termination at a deadline. A server that is still initializing is
terminated directly. If termination cannot be confirmed in time, `stop` fails with
`stopFailed` and the client stays `stopping` until it is.

Both `stop` and `restart` accept a `starting` or `failed` client, so a server that
keeps failing can be stopped for good. While a client is `stopping`, they fail with
`clientNotReady`, or with `clientRestarting` during a restart.

`restart` stops the client if needed, starts it again under the same id with the
current configuration, and returns `null` once it is ready. Afterwards:

- Open documents are restored in the background, so `documents` may be incomplete
  for a moment.
- A shared connection starts with the client's primary root, if there is one, and
  regains other folders as documents need them.
- If the restart fails, a server that is still configured keeps its id. The client
  is then `failed`, `stopped`, or `stopping`.

Cancelling either request does not undo the operation. Stopped clients are
forgotten when kakehashi exits or when their server is removed from the
configuration.

## Errors

Inner `params` of the wrong shape fail with `InvalidParams` (`-32602`). Other
failures use `RequestFailed` (`-32803`) with a `data.reason`:

| `data.reason` | Meaning |
|---|---|
| `unknownClient` | no client has this id |
| `clientNotReady` | the client's state, given in `data.status`, does not allow this request |
| `clientStopped` | the client is `stopped`; `restart` revives it |
| `clientRestarting` | a restart is in progress |
| `stopFailed` | `stop` could not confirm that the process ended |
| `restartFailed` | `restart` did not produce a ready client; the message names the cause |
| `methodDenied` | the inner method is not allowed |
| `passThroughLimit` | too many pass-through requests are in flight |
| `forwardFailed` | the inner request could not be sent |
| `connectionLost` | the connection ended after the inner request was sent |
| `malformedResponse` | the server's answer is not a valid response |
