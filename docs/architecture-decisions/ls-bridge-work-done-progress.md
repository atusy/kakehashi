# LS Bridge Work Done Progress

## Context and Problem Statement

Two servers can choose the same progress token. Forwarding it unchanged can
close the wrong indicator or cancel work in another server. Even a unique
token can leave an indicator stuck when its server crashes.

## Decision

Let the bridge own the identity and lifetime of server-initiated progress
in the editor. Keep a mapping per connection between the server's tokens
and editor-wide names. That same mapping routes cancellation back to the
right server and tells the bridge what to close when the connection ends.
Graceful shutdown alone misses crashes, and the editor cannot see them.

Track what the editor has actually seen, not just what a server has created.
Some servers allocate thousands of tokens while typing. Delaying announcement
until there is work worth displaying keeps those allocations local.

## Consequences

The bridge must retain state until completion or disconnect. Hidden work
cannot be cancelled from the editor, and closing an abandoned indicator
cannot tell the user whether the work succeeded.

## More Information

See [Server-initiated progress](../specs/ls-bridge-progress-disconnect-cleanup.md).

### Related Decisions

- [ls-bridge-client-progress](ls-bridge-client-progress.md) — progress for tokens
  that the editor provides
