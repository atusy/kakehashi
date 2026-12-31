# Downstream Settings Propagation Specification

**Availability**: implemented. For the rationale, see the
[downstream-settings-propagation decision](../architecture-decisions/downstream-settings-propagation.md).

This covers the settings kakehashi gives to downstream servers. For the settings it
asks the editor for, see
[Live configuration updates](../README.md#live-configuration-updates).

## Configuration

```toml
[languageServers.rust-analyzer]
cmd = ["rust-analyzer"]
languages = ["rust"]

[languageServers.rust-analyzer.settings.rust-analyzer.cargo]
features = ["foo"]
```

| Field | Delivered | A change takes effect |
|---|---|---|
| `initializationOptions` | in `initialize` | when the connection is replaced, at its next use |
| `settings` | by notification and on request | while the server runs |

kakehashi does not interpret `settings`. Configuration layers are merged deeply, so
a project can override a single nested key.

## `workspace/configuration`

The capability is advertised only to servers that have `settings` when they start.
The answer has one element per requested item, in the same order. The server's
`settings` value is the root of the lookup:

| `section` | Result |
|---|---|
| omitted, `null`, or `""` | the whole value |
| `"rust-analyzer.cargo"` | the value at `rust-analyzer`, then `cargo` |
| a missing key, an empty path segment, or a path into an array or scalar | `null` |

`scopeUri` is ignored: one value answers every scope.

## `workspace/didChangeConfiguration`

The notification carries the whole value: `{ "settings": <value> }`.

- **At startup** it is sent once after `initialized`, before any document is
  opened. A server without `settings` gets none.
- **On change** it goes to running servers whose own value changed. If the value was
  removed, `settings` is `null`.
- **During the handshake** nothing is sent. The startup notification then carries the
  latest value.

Delivery is best effort. A lost notification is not repeated until the next change
or restart.
