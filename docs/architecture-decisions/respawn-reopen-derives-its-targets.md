# Respawn Re-open Derives Its Targets

## Context and Problem Statement

A replacement server process starts with no open documents, so requests and
commands fail until they are restored. An earlier design replayed a list of what
the old process had open. The list had to be corrected whenever documents
closed, roots changed, or another process died. If the process died before
opening anything, the list was empty and the replacement silently got nothing.

## Decision

Record only that a replaced connection is owed a repair. Derive which documents
to reopen from current state: the open documents, their regions, and the server
and root each one routes to. This avoids maintaining a second list that could
drift from the real one. Filtering the old list would not be enough, since it
would still lack documents opened later.

The repair belongs to the replaced connection, not to the request that happens
to need it. Commands wait for that connection's repair, so documents must be
reopened on exactly that connection, and checking whether a document belongs
must not start other servers.

## Consequences

The cost grows with the number of open documents rather than with what the old
process held. Correctness also depends on routing: a document wrongly judged not
to belong goes unnoticed, and one whose root has changed is not reopened on its
former server.

## More Information

See [Reopening documents](../specs/ls-bridge-server-pool-coordination.md#reopening-documents).

### Related Decisions

- [execute-command-routing-token](execute-command-routing-token.md)
- [bridge-routing-protocol](bridge-routing-protocol.md)
- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
