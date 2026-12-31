# Push-Propagation Diagnostic Forwarding

kakehashi keeps the latest diagnostics of every server for each region and for the host
document, and delivers them combined. Any change leads to a publish of the complete
set, and pulls from the editor are answered as well.

Pulling only after edits misses what servers find in their own time, such as build
results. Pushes cannot be passed on unchanged either: a publish replaces all diagnostics
of a URI, so regions sharing the host's URI would erase each other's.

- A push replaces only its own server's part for that document. The combined result does
  not depend on arrival order.
- Region diagnostics are stored in region coordinates and placed in the host on
  delivery, so they move with edits above them. While positions are unknown, nothing is
  published; leaving regions out would make their diagnostics flicker.
- Diagnostics of closed documents, vanished regions, and crashed servers are removed.
- Publishes are paced per document, with a maximum wait.

## Sources and fallbacks

Each server has one native source, so that findings are not counted twice: it is pulled
if it declares pull support and is expected to push otherwise. Publishing would then miss
pulled servers, and pull answers would miss pushing ones. `pullFallback` and
`pushFallback` fill these gaps and are on by default. Users whose editor pulls can turn
off publishing to avoid seeing diagnostics twice. See the
[specification](../specs/push-propagation-diagnostic-forwarding.md) for the settings.

## Not implemented

All admitted pushes are combined today. The target is to apply `concatenated` and
`preferred` to pushes per region. `preferred` would show one server's findings: a named
server takes over as soon as it has some, servers behind `"*"` do not displace each
other, and an empty result falls through to the next server.

## Trade-offs

After an edit, a finding can briefly describe older text. Hiding it until the server
catches up could hide it for good if the server does not push again.

Pulled results are stored for the host as a whole. If only some servers are pulled, a push
from another pull-capable server can be hidden; storing results per region and server
would fix this.

## Related Decisions

- [downstream-diagnostic-refresh-handling](downstream-diagnostic-refresh-handling.md)
- [cross-layer-aggregation](cross-layer-aggregation.md)
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
