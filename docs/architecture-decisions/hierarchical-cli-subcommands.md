# Hierarchical CLI Subcommands

Group commands that manage a resource as `kakehashi <resource> <action>`, for example
`kakehashi language install`. Running `kakehashi` alone starts the LSP server.

The CLI began with flat commands such as `install` and `list-languages`. As commands
for status, uninstallation, and configuration files were added, names would have
become ambiguous: `status` could mean a language or the server. Grouping gives each
resource its own namespace, and lets help and shell completion show related actions
together. `kubectl`, `docker`, and `gh` have made similar structures familiar.

The cost is longer commands and a break for scripts that use the flat ones. That was
acceptable while the project had few users.

The [user guide](../README.md) describes the available commands.
