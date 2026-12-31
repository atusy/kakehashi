# Respawn Re-open Derives Its Targets

When a server process is replaced, kakehashi reopens the documents that belong to the
connection now, derived from current state. It remembers only that the connection is owed
a repair.

An earlier design replayed a list of what the old process had open. That list needed
fixing whenever documents closed, roots changed, or a second process died. It was also
empty if the process had died before opening anything, so the replacement silently got
nothing. Filtering the list would not help, since it would still lack documents opened
later.

- Every replacement is owed a repair, whatever the old process held. A first start is
  not.
- Every open document is considered, its regions and host layer separately, since they
  can use different servers. The host layer does not wait for a parse.
- Belonging depends on both server and root; by language alone, processes for two roots
  would get each other's documents. A recorded routing decision takes precedence over
  settings and workspace markers.
- Configuration rules out documents before any wait for a parse, so that those that
  cannot belong do not delay waiting commands.
- Checking a document never starts a server. Documents are opened on exactly the replaced
  connection, because waiting commands depend on that one.

## Completeness

A repair is incomplete only if a document that belongs could not be opened, or if its
text, queries, or regions were not current or known. "Does not belong" is the usual
outcome; treating it as failure would block commands after nearly every restart.
Incomplete repairs are retried in the background for a limited time and must not block
later commands for good.

## Trade-offs

- The cost grows with the number of open documents, not with what the connection held.
- If a document's root changes, for example through a new workspace marker, it is not
  reopened on a replacement of its old server, and commands for the old root fail.
  Recorded routing decisions prevent this.
- A document wrongly judged as not belonging goes unnoticed, so the early check by
  configuration lets doubtful ones through.
- A document that can never be parsed can cause a command to be dropped needlessly.

## Related Decisions

- [execute-command-routing-token](execute-command-routing-token.md)
- [bridge-routing-protocol](bridge-routing-protocol.md)
- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
