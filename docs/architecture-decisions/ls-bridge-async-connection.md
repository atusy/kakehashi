# LS Bridge Async Connection

## Context and Problem Statement

A language server can fall silent at any time, even halfway through a message. A
thread blocked on its output cannot notice a shutdown request or an expired
timeout, so one stuck server could hold up the bridge.

## Decision

Give each connection one async reader task and one async writer task. The reader
waits for output, shutdown, and timeouts together, and owns the read side of the
connection. This puts three responsibilities in one place:

- **Partial frames belong to the connection, not to a single read.** An
  interrupted read can then resume without losing its place and blaming a healthy
  server for bad framing.
- **Pending requests end with the reader.** Registration is atomic with its
  cleanup, so no request can slip in and wait for a reply that nobody will read.
- **Judging the server happens where messages are decoded.** Only there can a
  stalled frame be told from progress, or an oversized one be refused before it
  exhausts memory.

**Proposed:** bound cleanup itself, so that it cannot keep a dead connection
from reaching its terminal state.

## Consequences

Every parser on the read path must be safe to cancel. Failing the connection
on an oversized frame also means that a legitimate server exceeding the limit
will fail repeatedly.

## Considered Options

A blocking thread per server would keep the parsing code simpler, but it would sit
mostly idle and still need a separate way to be interrupted.

## More Information

See [Frame limits](../specs/ls-bridge-message-ordering.md#incoming-frames).

### Related Decisions

- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
- [ls-bridge-timeout-hierarchy](ls-bridge-timeout-hierarchy.md)
- [bridge-client-control-protocol](bridge-client-control-protocol.md)
