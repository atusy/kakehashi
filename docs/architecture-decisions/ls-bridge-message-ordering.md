# LS Bridge Message Ordering

Send everything on a connection through a single FIFO queue and a single writer,
and queue a virtual-document request only right behind the text it was made for.
Leave the handling of superseded requests to clients and servers.

A server answers for the text it holds, so a request that overtakes its edit gets
a wrong answer that looks right. An earlier design had separate paths for
notifications and requests, which allowed overtaking, and startup timers that
said nothing about readiness.

- **Text before request.** FIFO alone is not enough, because a request can be
  queued before its edit. The bridge first sends the current text if needed, and
  fails an outdated request that would take the server back to older text.
- **A broken writer fails the connection.** Its stdin is lost, so restarting only
  the writer would leave the connection hanging silently.
- **The queue is bounded and never blocks senders.** When it is full, requests
  fail and notifications are dropped; later text repairs a lost edit. A request
  from the server must be refused at once or stay answerable, because dropping
  its answer would leave the server waiting forever. If even the refusal cannot be
  sent in time, the connection fails.
- **Connection state decides what may be sent.** Only handshake traffic precedes
  the `initialize` response. Becoming `Ready`, sending `initialized`, and
  releasing held notifications form one step. Competing ways out of
  `Initializing` are conditional, and the first to commit wins.
- **Edits and settings are not held for startup.** `didOpen` carries the text of
  the time it is sent, and only the latest settings are sent.
- **Errors use `RequestFailed`, not `ServerNotInitialized`**, because kakehashi,
  the server the editor talks to, is initialized.
- **Cancellation** skips a queued request. Once writing has started, it is
  forwarded through the same queue.

Three parts are not implemented: the single `Ready` step with held notifications,
refusing server requests up front (or failing the connection if that is
impossible), and conditional transitions for handshake timeouts and failures. The [message ordering specification](../specs/ls-bridge-message-ordering.md)
covers current behavior and the limits of the text rule.

## Trade-offs

Fast typing in a very large document can leave requests unanswered, and clients
that do not cancel cause extra work. Dropping superseded requests in the bridge
would mean guessing what is stale; it can be added if profiling shows overload.
Queueing requests during startup was deferred, since they may be stale by the
time the server is ready.

## Related Decisions

- [ls-bridge-async-connection](ls-bridge-async-connection.md)
- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
- [host-document-bridge](host-document-bridge.md)
- [per-document-parse-scheduler](per-document-parse-scheduler.md)
- [bridge-client-control-protocol](bridge-client-control-protocol.md) — needs
  notifications held until a server is ready
