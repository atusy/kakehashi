# Execute Command Routing Token Specification

**Availability**: implemented. For the rationale, see the
[execute-command-routing-token decision](../architecture-decisions/execute-command-routing-token.md).

Commands in results from downstream servers, such as code actions and inlay hints,
get a name that identifies the connection they came from. Clients should treat the
name as opaque and not store it across versions of kakehashi.

## Format

```text
kakehashi|{root_tag}|{server}|{root}|{command}
```

| Part | Content |
|---|---|
| `root_tag` | `m`: root found by a workspace marker; `c`: the client's root; `s`: shared instance |
| `server` | the key in `languageServers` |
| `root` | the root URI for `m`; empty for `c` and `s` |
| `command` | the server's own command: everything after the fourth `\|` |

In `server` and `root`, `%` is written as `%25` and `|` as `%7C`. `command` is not
escaped. A `%20` in a root therefore appears as `%2520`:

```text
kakehashi|m|pyright|file:///my%2520project|pyright.organizeImports
kakehashi|c|pyright||pyright.organizeImports
```

A name with another tag, any other use of `%` in `server` or `root`, or a root that
does not fit its tag is not a routing token.

## Dispatch

1. A name that a server registered itself is matched first.
   - One running server offers it: the command goes there.
   - Several do: it is refused with a warning. The encoded name selects one of them.
   - None does, but exactly one can be restarted: that one is reconnected.
   - The same text is also an encoded name: it is refused with a warning.
2. Otherwise an encoded name goes to exactly the connection it names, which is
   reconnected if necessary. The server must have an entry of its own in
   `languageServers` that can be started; the `_` wildcard is not enough.

If the connection is still getting its documents back after a restart, the command
waits for that. If that does not complete in time, the command is not sent and the
result is `null`. A shared instance (`s`) that has died is not restarted from its
name.

Arguments and the result are passed on unchanged. Positions in the arguments stay in
the server's own coordinates.

## Registration

`executeCommandProvider.commands` is empty in the `initialize` result. If the client
supports dynamic registration for `workspace/executeCommand`, the commands each
server lists at startup are registered as connections become ready, both under their
own name and under the encoded one. The registration id is
`kakehashi/executeCommand/<name>`.

Commands a server does not list at startup are not registered. They still work in
clients that also run unregistered commands.

Neovim does not declare this support by default, so its users have to enable
`workspace.executeCommand.dynamicRegistration` in the client capabilities.
