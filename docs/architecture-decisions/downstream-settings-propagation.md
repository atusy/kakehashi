# Downstream Settings Propagation

## Context and Problem Statement

Downstream servers expect their client to supply settings, but the editor
configures kakehashi and does not know the servers behind it. Forwarding a
server's `workspace/configuration` request to the editor would therefore ask a
party that has no answer. Relying on `initializationOptions` alone would leave
running servers with outdated settings.

## Decision

kakehashi is the settings authority for its downstream servers. Its merged
configuration holds an opaque value for each server, and notifications and
answers to requests both draw on that value. Servers that listen and servers
that ask thus see the same settings, and kakehashi needs no knowledge of what
they mean.

Each kakehashi process resolves one settings snapshot, for a single workspace
root.

## Consequences

Settings per folder or document would first require deciding how scopes share
parsers, connections, installs, and caches. Until then, workspaces whose folders
need different settings are not supported.

## More Information

See the [specification](../specs/downstream-settings-propagation.md).

### Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md)
