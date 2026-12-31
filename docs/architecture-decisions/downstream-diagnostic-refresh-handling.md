# Downstream Diagnostic Refresh Handling

When a downstream server sends `workspace/diagnostic/refresh`, kakehashi always
accepts it, pulls and publishes wherever `pullFallback` is on, and forwards the
refresh only if the editor supports it and may be missing something. Accepting
promises nothing, since the response carries no data.

A server that only supports pulling never pushes, so its findings are published
only if kakehashi pulls them. The editor cannot be relied on for this: its
`refreshSupport` says that it accepts the request, not that it will pull. The pull
therefore ignores editor capabilities, and it covers all open documents because a
refresh names none.

Forwarding waits for that pull. If the pull covered everything the editor would ask
for and found no change, the refresh stops there. Forwarding it anyway would make the
editor pull, which makes the server analyze, which can cause another refresh. When
coverage is in doubt, the refresh is forwarded: a needless one costs a round trip, a
missing one hides diagnostics. Editors without support never get one, since they
might leave it pending for good.

Refreshes from all servers are paced together per editor connection, with a maximum
wait so that a busy server cannot postpone them forever. Timing is
[configurable](../README.md).

## Trade-offs

- A real change can be pulled twice, by kakehashi and by the editor. Users whose
  editor pulls can turn `pullFallback` off.
- With `pullFallback` off and no refresh support in the editor, diagnostics go stale.
  The default is therefore on.
- Where the pull cannot cover the editor's view, every refresh is forwarded and the
  loop remains possible. Backing off in that case is not implemented.

## Related Decisions

- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md)
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
