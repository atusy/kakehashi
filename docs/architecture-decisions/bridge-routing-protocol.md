# Bridge Routing Protocol

Let project tooling refine where kakehashi opens each host or virtual document.
A static configuration cannot always tell which subproject owns a file or which
servers should see it. Asking servers that know the project avoids embedding a
scripting runtime or repeating project logic in every editor.

## Limits on authority

Routing can narrow the configured choices or select workspace folders within
allowed roots. It cannot enable a disabled server, undo a user stop or grant
access to an unrelated workspace. Keep commands and settings private: sending
them would disclose sensitive information and tie providers to our schema.

Keep one connection per server name for each document. Decide at open time and
keep the decision until close. It can go stale, but this avoids moving live
documents between servers mid-session.

## Slow or conflicting providers

Ask concurrently under one deadline so delays do not accumulate. Prefer an
explicit provider order over a race, independent of normal feature priorities.
Fall back to ordinary routing when nobody answers: this is a routing mechanism,
not access control. A faulty provider can still suppress useful servers.

Delay only the downstream open. Recheck the current text, configuration and
lifetime when the answer arrives so an old decision cannot resurrect a document.

This design is partially implemented. The [routing specification](../specs/bridge-routing-protocol.md)
separates available behavior from proposals, including provider ordering.

## Related Decisions

- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md)
- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
- [language-server-bridge](language-server-bridge.md)
- [bridge-client-control-protocol](bridge-client-control-protocol.md)
