# Server-initiated progress and disconnects

See [why the bridge owns progress](../architecture-decisions/ls-bridge-work-done-progress.md).
For tokens supplied by the editor, see [client progress](ls-bridge-client-progress.md).

The bridge offers this feature only when the editor supports it. It answers a
server's `create` without waiting for the editor. Each connection has its own
token mapping, also used for cancellation in the opposite direction.

- A `Begin` with a title, message, percentage or cancel button triggers a
  `create` in the editor just before the `Begin`. A later `Begin` can qualify
  even if an earlier empty one did not. Reports alone do not qualify.
- When the server connection ends but the bridge stays up, the bridge sends a
  message-less `End` for each indicator still open in the editor. Tokens that
  never began or were rejected by the editor do not get one.
