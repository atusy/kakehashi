# Execute Command Routing Token

A command name sent to the editor identifies the downstream connection it came from,
by server and workspace root, and carries the server's own command. Restoring
documents after a restart is the job of the respawn, not of the command.

`workspace/executeCommand` carries no document, and its arguments are opaque, so only
the name can tell kakehashi which process to use. An earlier format embedded the host
document's URI. That made the set of names unlimited, so they could not be registered
and some clients silently ignored them. It also tied commands to documents that can
change or close, and repaired servers while the user waited.

- Names follow the identity by which connections are pooled, so there is one per
  connection and command. They describe themselves; a short handle would need a
  lookup table and could go stale or come to mean another command.
- A command waits, for a bounded time, until a replaced server has its documents
  back. If that fails, the command is dropped: the user can repeat it, while running
  it could produce a confusing server error.
- An ambiguous command is refused visibly rather than run on the wrong server.

The [specification](../specs/execute-command-routing-token.md) defines the format,
dispatch, and registration.

## Trade-offs

Any request path that relies on restored documents without opening them must also wait
for the repair. The name of a shared connection has no root, so it cannot revive one
that has died. Registration needs dynamic support in the client and covers only
commands that servers list at startup.

Names are unauthenticated input. That is acceptable because the same editor
configures the servers, and a name must match a configured one. Names from any other
source would need authentication.

## Related Decisions

- [respawn-reopen-derives-its-targets](respawn-reopen-derives-its-targets.md)
- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
