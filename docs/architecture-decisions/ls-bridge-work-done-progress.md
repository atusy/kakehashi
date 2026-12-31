# LS Bridge Work Done Progress

Give every server-initiated progress token a name that is unique for the editor,
and announce it only when its `Begin` has something to show.

Servers choose tokens independently. If two chose the same one, the `End` of one
could close the other's progress, and a cancellation could stop the wrong work.
Some servers also create a token for every analysis pass without any content:
basedpyright started 8,134 in one minute of typing, and each `create` sent to the
editor competes with real responses.

- **Renaming** is per connection. Cancellations return to the right server under
  its original token.
- **Servers are answered at once.** They are offered this feature only if the
  editor supports it, so waiting for the editor would add delay for little gain.
- **`Begin` decides.** It is announced if it has a title, message, percentage, or
  cancel button, with `create` sent just before it. Reports do not change this:
  nearly all of basedpyright's carried a message, so counting them would bring the
  flood back. A later `Begin` with content is announced then.

## Trade-offs

Work that begins without content stays invisible and cannot be cancelled from the
editor, even if its reports have content. If a server never sends `End`, its
mapping remains until the connection closes.

## Related Decisions

- [ls-bridge-client-progress](ls-bridge-client-progress.md) — progress for tokens
  that the editor provides
- [ls-bridge-progress-disconnect-cleanup](ls-bridge-progress-disconnect-cleanup.md)
