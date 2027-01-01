# Push-Propagation Diagnostic Forwarding

## Context and Problem Statement

Several regions and servers contribute diagnostics to one host document, but
`textDocument/publishDiagnostics` replaces everything known for a URI. Passing
pushes through would make regions and servers erase each other's findings.
Relying only on pulls after edits would miss what servers discover in their own
time, such as build results.

## Decision

Let kakehashi maintain diagnostic state between the servers and the
editor. Each push replaces only the part belonging to its server and document,
and the editor always receives a set combined from all parts. A late or repeated
push cannot remove another server's findings.

Region diagnostics are stored in region coordinates and placed in the host only
on delivery. Edits above a region then move its diagnostics without waiting for
the server to report again. Owning this state also means ending it: diagnostics
must disappear with their document, region, or server.

**Proposed:** give pulled results the same per-region, per-server ownership.
A host-wide pull result cannot be retired one server at a time and can hide
another server's push. Apply aggregation policy at the same granularity.

## Consequences

The cost is that stored findings can briefly describe older text. Hiding them
until the server catches up could hide them for good, because a server is not
obliged to push again.

## More Information

See the [specification](../specs/push-propagation-diagnostic-forwarding.md).

### Related Decisions

- [downstream-diagnostic-refresh-handling](downstream-diagnostic-refresh-handling.md)
- [cross-layer-aggregation](cross-layer-aggregation.md)
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
- [Host Diagnostic Routing](host-diagnostic-routing.md) proposes how to identify the servers that can contribute host pushes.
