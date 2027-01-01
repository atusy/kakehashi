# Bridge Timeouts: Specification

**Availability**: the first table describes current behavior, and the second lists what is proposed. None of the values are configurable. For the rationale, see the [timeout hierarchy decision](../architecture-decisions/ls-bridge-timeout-hierarchy.md).

## Current timeouts

| Timeout | Value | Starts | When it expires |
|---|---|---|---|
| Initialization | 30 s | when the handshake begins | the connection fails |
| Liveness | 60 s | when a ready server owes an answer; restarts with every complete message from it | the connection and all its pending requests fail |
| Global shutdown | 10 s | when kakehashi shuts down | the remaining servers are terminated by force, which takes up to 3 s more |
| Response cap | 30 s | when kakehashi starts to wait for an answer | that request fails; the connection stays |
| Routing request | 3 s | with each `kakehashi/bridge/routing` request | the request is cancelled and the provider counts as silent |
| Answer to a server's request | 5 s | when the outgoing queue is full | the answer is dropped with a warning |
| Stuck write of a cancelled request between servers | 30 s | when the writer picks up the request | the connection fails and its process is killed |
| Shutdown of a connection replaced after a configuration change | 3 s | when it is replaced | the shutdown is aborted, which kills the process, and the connection counts as closed |

Some methods have a shorter limit of their own. Pull diagnostics, `concatenated` formatting, and `willSaveWaitUntil` each use 5 seconds.

Liveness and the response cap can run at the same time. Shutdown stops the liveness timeout, but not a response cap that is already running. The initialization timeout also keeps running, although the decision calls for stopping it.

A failed connection can be replaced the next time the server is needed. See [the README](../README.md#languageservers) for automatic restarts.

## Proposed timeouts

| Timeout | Intended value | Behavior |
|---|---|---|
| Aggregation | 2 to 5 s | applies when at least two servers work on one request, and returns the results so far |
| Whole routing decision | a few seconds | covers all providers and folder validation, see the [routing specification](bridge-routing-protocol.md) |
| Checking a routed folder again before reusing it | not decided | never exceeds the limit of the request that needs it; bounds the wait, not the file system call itself |
| Stopping or restarting one server | 5 to 15 s | see the [client control specification](bridge-client-control-protocol.md) |
| Forced termination at shutdown | about 20% of the shutdown timeout | runs within the shutdown timeout instead of after it |

Requests for routing and requests passed through from the editor should not count toward liveness. Routing requests currently do.
