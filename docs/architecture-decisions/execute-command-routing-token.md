# Execute Command Routing Token

`workspace/executeCommand` names a command but no document, and its arguments
are opaque. When several servers, or several instances of one server, offer
commands, kakehashi cannot tell from the request which process should run it.
Guessing could apply a command to the wrong project.

The command name sent to the editor therefore carries its own route: the
downstream connection, identified by server and workspace root, and the server's
original command. This is the identity by which connections are pooled, so the
route outlives any single process and the number of names stays bounded enough to
register them with the editor.

Embedding the host document's URI was tried earlier. It made the set of names
unlimited, so some clients silently ignored the unregistered commands, and it
tied commands to documents that can change or close. A short handle would
instead need a lookup table whose entries could go stale or come to mean another
command.

Because the name identifies only a connection, it cannot restore the documents a
restarted server needs. That belongs to the respawn, and commands must wait for
it.

Names are also unauthenticated input. This is acceptable only while they come
from the editor that configures the servers; any other source would require
authentication.

See the [specification](../specs/execute-command-routing-token.md).

## Related Decisions

- [respawn-reopen-derives-its-targets](respawn-reopen-derives-its-targets.md)
- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
