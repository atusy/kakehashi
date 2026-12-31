# LS Bridge Async Connection

Run each downstream server through `tokio::process`, with one async reader task
and one async writer task per connection. The reader waits for messages,
shutdown, and timeouts at once, so a silent server can always be interrupted.

One blocking thread per server would keep the reading code simpler, but a blocked
read never sees a shutdown flag, and each thread would mostly sit idle. Async tasks
also fit the tower-lsp handlers, which already require tokio.

Multiplexing is safe only under these constraints:

- **An interrupted read loses nothing.** Partial-frame state outlives the read.
  Otherwise the reader would resume mid-message and blame a healthy server for
  bad framing. Every parser on this path must stay safe to interrupt.
- **Every pending request ends when the reader exits.** Registration is atomic
  with cleanup, so a request is either failed by it or refused. Cleanup is
  time-limited and must not keep the connection from its terminal state.
- **Liveness follows decoded messages, not bytes**, so a server that stalls
  mid-frame is still caught. It runs only on a ready connection with outstanding
  requests, and ignores pass-through requests, which have no bridge timeout.
- **Bound incoming frames as they arrive.** A partial header can grow forever,
  and an oversized body can exhaust memory. Fail the connection rather than
  trying to drain a frame that may never finish. This also means a legitimate
  server exceeding the [framing limits](../specs/ls-bridge-message-ordering.md#incoming-frames)
  will fail repeatedly.

Bounded cleanup and the pass-through exception are still proposals.

## Related Decisions

- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
- [ls-bridge-timeout-hierarchy](ls-bridge-timeout-hierarchy.md)
- [bridge-client-control-protocol](bridge-client-control-protocol.md)
