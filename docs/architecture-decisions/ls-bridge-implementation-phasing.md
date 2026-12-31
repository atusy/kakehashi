# LS Bridge Implementation Phasing

Build the bridge in independently useful stages. A single-server bridge can
serve editors before recovery and aggregation are complete. More importantly,
the basic transport should not depend on either feature.

1. Establish ordering, cancellation and bounded shutdown for one server.
2. Isolate failures. In particular, a broken configuration should not turn a
   stream of editor requests into an unbounded series of restarts. Back off
   rather than permanently abandoning the server.
3. Compose several servers for one language. Fan-out depends on the transport
   and benefits from recovery, but does not require a specific restart policy.

These phases describe dependencies, not a release schedule. They let us change
one recovery policy without changing how results are combined.

## Related Decisions

- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
- [ls-bridge-timeout-hierarchy](ls-bridge-timeout-hierarchy.md)
