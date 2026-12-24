# Bridge Message Ordering: Specification

**Availability**: this describes current behavior unless a section says otherwise. For the rationale, see the [message ordering decision](../architecture-decisions/ls-bridge-message-ordering.md).

## Connection states

| State | Meaning | Next |
|---|---|---|
| `Initializing` | process started, handshake in progress | `Ready`, `Failed`, `Closing` |
| `Ready` | accepts requests | `Failed`, `Closing` |
| `Failed` | handshake or connection failed; the next use of the server may replace it | `Closed` |
| `Closing` | shutting down, see the [shutdown specification](ls-bridge-graceful-shutdown.md) | `Closed` |
| `Closed` | finished | — |

Most requests fail right away while a server is initializing. Diagnostics, formatting, `workspace/executeCommand`, and opening documents wait for it instead, within their own limits.

## Text of a request

A request for a virtual document is queued only behind the text it was made for. "Current" means that the host document has not been edited, reloaded, or closed since the request read it.

| The server | The request's text | What is queued |
|---|---|---|
| holds the request's text | any | the request |
| holds other text, or an edit was dropped | current | `didChange`, then the request |
| holds other text, or an edit was dropped | outdated | nothing; the request fails |
| has not opened the document | current | `didOpen` with the request's text, then the request |
| has not opened the document | outdated, and different text was last forwarded for the block | nothing; the request fails |
| has not opened the document | outdated, and the same or no text was last forwarded | `didOpen` with the request's text, then the request |

Because of the first row, an edit in another block, or one that was undone, does not cost a request its answer.

A block whose text a peer prepares (see the [prepare protocol decision](../architecture-decisions/virtual-document-prepare-protocol.md)) differs in two ways:

- The text last forwarded is compared by the virtual text it was made from, because the same block can be forwarded prepared and as it is.
- A request never sends its prepared text to a server that has the document open. The peer can give two answers for one revision of the host, and "current" does not say which is newer. Such a request waits, for a limited time, until the forwarding has sent its text, and fails otherwise. Nor does a request for a text as it is replace a prepared text.

A failure here counts only for that server. Another server or layer can still answer. Without any other answer, the client sees `null` for a request such as hover. A result collected from several blocks, such as diagnostics or links, lacks that block until the client asks again.

Requests for the host document follow the [host document bridge decision](../architecture-decisions/host-document-bridge.md).

## Document notifications

| Notification | Document not open on the server | Document open |
|---|---|---|
| `didOpen` | sent with the text of that time | not expected |
| `didChange`, `didSave`, `willSave` | dropped | forwarded |
| `didClose` | not sent | forwarded |

## Full queue

Up to 4096 messages can wait for one server. Beyond that:

- A request fails with `RequestFailed`.
- A notification is dropped with a warning in the log. A dropped edit is repaired by the next edit, by a save that is forwarded to the server, or by the next request for that block and the current text.

An answer to a request from the server waits up to 5 seconds for room, and is then dropped with a warning. The decision calls for refusing such requests up front, which is not implemented.

## Cancellation

| The request is | Effect of `$/cancelRequest` |
|---|---|
| queued | the request is skipped, and the server gets nothing |
| being written, or sent | `$/cancelRequest` is sent to the server |

For requests that go through the shared layer dispatch, such as hover, the editor gets `RequestCancelled` (-32800) right away, without waiting for the server. A later answer from the server is not used.

A request that was sent to several servers is cancelled on each of them. A cancellation for a connection that is not ready is dropped.

## Errors

| Situation | Message |
|---|---|
| The server is initializing | `bridge: downstream server initializing` |
| The connection is shutting down | `bridge: connection closing` |
| The queue is full | `bridge: request queue full` |
| kakehashi's handshake task panicked three times in a row | `bridge: server disabled after repeated handshake failures` |

These are failures of a single server. The editor sees one only if nothing else answers and the method reports errors.

When a connection is lost, pending requests fail with `InternalError` (-32603). A request that was cancelled while queued keeps `RequestCancelled`.

## Limits

The text rule compares texts inside kakehashi. It does not cover the following cases.

- **Fast typing in a very large document.** The next edit can arrive before a request is queued, while the server still holds older text, and the request then fails. With 13,000 blocks and a key every 50 ms, 13 of 120 hovers came back empty. With 2,001 blocks and a key every 20 ms, it was 2 of 300.
- **An edit right after reopening a document.** Requests such as hover and completion wait up to 200 ms for the reopening, and then use the text that is there, which may be from before the close.
- **A client that moves on** after sending the request. Only the client knows.
- **A configuration reload while an edit is being forwarded.** Older block text can return until the document is parsed again.
- **A parser installation that changes where a block ends.** A request made before it can send the old extent. The next request or edit corrects this.
- **A block that is removed.** Its `didClose` can arrive between the text and the request.
- **Other blocks.** The server may still hold old text for blocks that the request is not about.

Some requests are not tied to a block's text in the same way:

- **`workspace/executeCommand`** does not say which text it is about. It waits up to 1 second for earlier edits to be sent to the servers of the blocks, but not for the servers of the host document. While the command runs, an unversioned `workspace/applyEdit` for text that arrived later may be refused.
- **Resolving a code lens or document link** of a block is refused if the block's text has changed since. For the host document, the server gets the current text first.
- **Resolving an inlay hint, and following calls or types**, are refused if the host document has changed since.
- **Resolving a code action** is also refused in that case. Otherwise the server is brought to that text first.
- **Resolving a completion item** uses the current text, because a completion list outlives edits.

## Incoming frames

A header line is limited to 8 KiB, the complete header block to 32 KiB, and
`Content-Length` to 256 MiB. Exceeding any limit fails the connection. See the
[async connection decision](../architecture-decisions/ls-bridge-async-connection.md)
for the rationale.
