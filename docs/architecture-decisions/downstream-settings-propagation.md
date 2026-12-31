# Downstream Settings Propagation

Each downstream server has an opaque `settings` value in kakehashi's merged
configuration. kakehashi is the authority for it, and serves the same value by
notification and on request.

`initializationOptions` reaches a server only at startup, and servers are split
between listening for `workspace/didChangeConfiguration` and asking with
`workspace/configuration`. Requests cannot be forwarded, because the editor
configures kakehashi and not the servers behind it.

- Only servers with `settings` are offered the pull. One configured through
  `initializationOptions` alone could ask, get `null`, and lose its configuration.
- Only servers whose value changed are notified.
- One process resolves one settings snapshot, that of the workspace root the client
  selected. Settings per folder or document are not supported; they would first
  require deciding how scopes share parsers, connections, installs, and caches.

The [specification](../specs/downstream-settings-propagation.md) covers lookup and
notification.

## kakehashi's own settings

Where the editor supports it, kakehashi asks for its own configuration in the same
way. Unlike pushes, which accumulate, an answer replaces the previous one, so settings
removed in the editor fall back to lower layers. `null` counts as an empty answer, because common clients send it for
an unset section; ignoring it would keep the settings of a project the user has left.

An error, a timeout, or an invalid answer keeps the last known one, as does waiting
for a new root's answer. Withdrawing it early would restart servers on every folder
switch, so that happens only if the new project's files are not valid together with
it.

## Trade-offs

A client that answers `null` because of a failure also withdraws its settings. A
server started without `settings` needs a restart before it can ask for them. A lost
notification leaves a server that only listens behind until the next change or
restart.

## Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md)
