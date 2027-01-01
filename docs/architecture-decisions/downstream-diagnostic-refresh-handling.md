# Downstream Diagnostic Refresh Handling

## Context and Problem Statement

An editor can accept a diagnostic refresh without ever pulling diagnostics.
A pull-only server then has findings nobody will see. Simply forwarding every
refresh can also cause a loop: the editor pulls, the server analyzes, and
analysis triggers another refresh.

## Decision

Let the bridge act as a diagnostic client in its own right. Separate collecting
results downstream from deciding whether the editor should refresh. When the
bridge pulls on the editor's behalf, use the coverage and result of that pull
to suppress redundant refreshes, not the editor's advertised capability.
When coverage is uncertain, prefer an extra pull to hiding a change.

## Consequences

The bridge can duplicate work and cannot rule out loops for views it cannot
cover.

## More Information

See [Refresh requests](../specs/push-propagation-diagnostic-forwarding.md#refresh-requests) and
[Configuration](../README.md).

### Related Decisions

- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md)
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
