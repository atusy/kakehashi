# Any-Language Server Wildcard

What happens to open documents when settings change which servers handle an
injected language. This applies to every server, but matters most with
`languages = ["*"]`. See
[bridge configuration](../README.md#bridge-configuration) for the settings, and
the [decision record](../architecture-decisions/any-language-server-wildcard.md)
for the reasons.

## Changing the selection at runtime

A region is open on every server that current settings select for its language.
When a settings change deselects a server, for example with
`languages.<host>.bridge.<lang>.enabled = false`:

- The server receives `textDocument/didClose` for the affected regions. No edit
  is needed.
- The diagnostics it pushed for them are removed. Those of other servers for the
  same region stay.
- Clients that pull diagnostics are asked to pull again.

Selecting the server again reopens the regions, also without an edit.

Leaving a server out of `priorities` does not deselect it. The region stays open
on that server, and what it pushes is filtered out per method.

## Limits

- A request, or a reopen after a server restart, that selected the server just
  before the change can still open a region afterwards. The next pass over the
  document closes it again.
- Host documents are not closed. Turning off `bridge._self` removes the
  diagnostics of its servers from later results, but the document stays open on
  them.

## The language name `*`

`"*"` is reserved as an element of `languages`. A hand-written injection query or
a code fence can produce a language that is literally named `*`. A server cannot
be limited to that language.
