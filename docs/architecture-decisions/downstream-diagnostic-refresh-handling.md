# Downstream Diagnostic Refresh Handling

An editor can accept a diagnostic refresh without ever pulling diagnostics.
A pull-only server then has findings nobody will see. Simply forwarding every
refresh can also cause a loop: the editor pulls, the server analyzes, and
analysis triggers another refresh.

Let the bridge act as a diagnostic client in its own right. Separate collecting
results downstream from deciding whether the editor should refresh. When the
bridge pulls on the editor's behalf, use the coverage and result of that pull
to suppress redundant refreshes, not the editor's advertised capability.

When coverage is uncertain, prefer an extra pull to hiding a change. This can
duplicate work and cannot rule out loops for views the bridge cannot cover.

See [Refresh requests](../specs/push-propagation-diagnostic-forwarding.md#refresh-requests) and
[Configuration](../README.md).

## Related Decisions

- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md)
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
