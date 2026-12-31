# LS Bridge Timeout Hierarchy

Let the state of a connection or request decide which timeouts apply, and let
global shutdown override the rest. Precedence never depends on one duration being
longer than another.

Servers may fail to start, fall silent, answer slowly, or refuse to exit, and
these cases overlap. Without defined precedence, the outcome would depend on which
timer fires first. A single timeout cannot fit both startup and interactive
requests.

- **Initialization** bounds the handshake. Expiry fails the connection.
- **Liveness** applies while a ready server owes an answer. It measures silence,
  not slowness: any complete message resets it, so it cannot bound a single
  request. Expiry fails the connection.
- **Aggregation** returns the results so far when several servers work on one
  request. It does not cancel the others, and their late answers still show that
  they are alive.
- **Global shutdown** is one deadline for all servers, with part reserved for
  forced termination. Separate deadlines could add up with the number of servers.

Some waits need their own bound:

- A response cap fails one slow request without failing its server.
- A routing decision has one deadline as a whole, exempt from liveness and
  aggregation. Expiry leads to ordinary routing, not an error.
- Stopping one server has its own deadline, which global shutdown takes over.
- Answering a server's request is bounded, so that a full queue cannot stop the
  reader.
- A cancelled request between servers that is stuck while being written fails the
  connection. Nobody waits for it, and other messages would keep resetting
  liveness.

Requests passed through for the editor have no bridge timeout and must not count
toward liveness.

The aggregation timeout, the deadlines for a whole routing decision and for
stopping one server, and the termination reserve are proposals. Two gaps also
remain: liveness does not yet exclude routing or pass-through requests, and
shutdown does not stop a running initialization timeout. The
[timeout specification](../specs/ls-bridge-timeout-hierarchy.md) lists current and
proposed values.

## Related Decisions

- [ls-bridge-async-connection](ls-bridge-async-connection.md)
- [ls-bridge-graceful-shutdown](ls-bridge-graceful-shutdown.md)
- [bridge-routing-protocol](bridge-routing-protocol.md)
- [bridge-peer-protocol](bridge-peer-protocol.md)
