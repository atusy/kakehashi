# LS Bridge Message Ordering

## Context and Problem Statement

When a hover overtakes an edit, the server answers for the wrong text. The
answer can look perfectly plausible. Separate paths for notifications and
requests allow this race, and a startup delay cannot establish readiness.

## Decision

Serialize outgoing messages through one bounded FIFO and one writer per
connection. Ordering writes alone is insufficient: the bridge must also
queue a virtual document's text before the request that depends on it. If
that would roll the server back, prefer losing the answer.

A text that a peer prepares
([virtual-document-prepare-protocol](virtual-document-prepare-protocol.md))
needs a stricter rule. The peer can give two answers for one revision of the
host, and nothing in the request says which is newer. A request therefore
never sends a prepared text to a server that has the document open. It waits,
for a limited time, for the forwarding to send it.

The connection owns admission as well as ordering. A failed writer makes
the connection unusable. A full queue must not stall unrelated work, and
accepting a server request must leave a way to reply. Otherwise the bridge
can strand its peer by dropping the answer.

**Proposed:** make readiness and release of held notifications one transition,
with competing handshake outcomes unable to overwrite it. Refuse server
requests up front if a reply cannot be guaranteed; fail the connection if
even the refusal cannot be sent.

## Consequences

This trades some answers during rapid edits for consistency. The bridge
cannot tell when an editor has moved on, so it may still do obsolete work.

## More Information

See the [specification](../specs/ls-bridge-message-ordering.md).

### Related Decisions

- [ls-bridge-async-connection](ls-bridge-async-connection.md)
- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
- [host-document-bridge](host-document-bridge.md)
- [per-document-parse-scheduler](per-document-parse-scheduler.md)
- [bridge-client-control-protocol](bridge-client-control-protocol.md) — needs
  notifications held until a server is ready
- [virtual-document-prepare-protocol](virtual-document-prepare-protocol.md)
