# Language Server Shutdown: Specification

**Availability**: this describes current behavior. [Known deviations](#known-deviations) lists where it falls short of the [graceful shutdown decision](../architecture-decisions/ls-bridge-graceful-shutdown.md).

## Sequence

When kakehashi shuts down, it stops starting new servers and shuts down all connections in parallel. For each one:

1. The connection becomes `Closing`, and its liveness timer stops.
2. The outgoing queue stops accepting messages. Messages already in it are sent in order.
3. `shutdown` is sent, and its response is awaited.
4. `exit` is sent.
5. The process is terminated. On Unix, it gets SIGTERM, and SIGKILL if it is still running 2 seconds later. Windows terminates it immediately.
6. The connection becomes `Closed`.

If the writer is no longer available, steps 3 to 5 are skipped. The process was then already told to terminate when the writer was dropped, but its exit is not confirmed.

All connections share one limit of 10 seconds, which is not configurable. Connections that are not done by then are terminated by force, which takes up to 3 more seconds.

A connection that is replaced because its configuration changed goes through the same steps, with a limit of 3 seconds.

## Known deviations

**Defects**

- A server that has not answered `initialize` yet is sent `shutdown`, and possibly `exit`. LSP allows neither at that point. Such a server should be terminated directly.
- A `Failed` connection only changes to `Closed`. The shutdown pass neither terminates its process nor confirms its exit. A process that is still running is killed only when the connection's writer is dropped.

**Not built or incomplete**

- There is no lifecycle actor, no `stop` or `restart` for a single server, and no record of processes whose termination is unconfirmed.
- `exit` is followed by termination right away. The server gets no time to exit on its own, apart from the 2 seconds after SIGTERM.
- Forced termination runs after the 10 seconds instead of within them.
- A handshake that times out or fails can overwrite the state of a connection that is already shutting down.
- A `Closing` connection does not refuse messages until its queue stops accepting them.
- Requests that are still pending usually fail with `InternalError` (-32603) instead of `RequestFailed` (-32803) and "bridge: connection closing". Callers cannot tell a shutdown from a crash.
