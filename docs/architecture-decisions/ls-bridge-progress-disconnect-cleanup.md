# LS Bridge Progress Disconnect Cleanup

When a server connection ends while kakehashi keeps running, send the missing
`End` for all server-initiated progress that the editor has seen begin.

A server that crashes, is replaced, or is stopped can no longer send `End`. The
editor would keep showing work that nobody does, and some editors offer no way to
dismiss it. LSP requires an `End` for every `Begin`, and only the bridge is left
to send it.

The bridge therefore remembers which progress is open. Tokens that never began,
or that the editor rejected, have nothing to close. The `End` carries no message,
because the bridge does not know whether the work was finished. The editor cannot
tell either, but a cleared indicator is better than a stuck one.

Cleaning up only on graceful shutdown would miss crashes, where work is most
likely to be abandoned. Editors cannot be relied on to time out, since LSP defines
no such timeout. `window/workDoneProgress/cancel` does not help either: it goes
from the editor to the server.

## Related Decisions

- [ls-bridge-work-done-progress](ls-bridge-work-done-progress.md)
- [ls-bridge-client-progress](ls-bridge-client-progress.md) — ends progress for
  tokens that the editor provides
