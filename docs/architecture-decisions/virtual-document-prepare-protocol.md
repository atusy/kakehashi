# Virtual Document Prepare Protocol

**Related Decisions**:
- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md) — the virtual documents this protocol presents, and the masks that stand for host text in them
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md) — which text a server has when it gets a request
- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md) — the cache that pushed diagnostics are placed from
- [bridge-routing-protocol](bridge-routing-protocol.md) — the sibling request, and the other method key that inherits nothing from `_`

## Context

Embedded code is often not valid in its own language as it is written. The
shell script in a Nix string is indented by Nix, and its interpolations
(`${pkgs.hello}`) belong to Nix. kakehashi masks an interpolation with blanks to
keep positions, so a server sees `x=      /bin` and reports errors that nobody
can fix.

What to do about it depends on the host language, the embedded language and the
place: `0` is a good placeholder in JSON, `None` in Python. Two contributions
proposed query directives for it (#1082, #1083). Such rules in kakehashi
cover only the cases somebody thought of.

## Decision

A language server that the user names, the **peer**, rewrites the text of a block
before other servers see it. kakehashi asks it with
`kakehashi/virtualDocument/prepare`, and translates all positions itself.

Three words are used below. A **gap** is host text inside a block that is not
injected. The **block's own text** is the text kakehashi builds, with a mask for
each gap. The **prepared text** is what the peer makes of it.

### Who is asked

```toml
[languages.nix.bridge._.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["tsudoi"]
```

- The peer is the first server in `priorities` that is configured and serves the
  block's language. A `"*"` names nobody.
- If nobody is named, nothing is asked. The method key does not inherit from the
  `_` method entry, whose servers are listed there to answer the editor.
  It does inherit along the language axis.
- The peer does not advertise the method. The user has named it.
- Everything here needs `KAKEHASHI_EXPERIMENTAL=true`.
- Only blocks with a gap that is visible in the block's own text are prepared.
  Others are sent as they are (see Decision–Implementation Gap).

### The request

```typescript
interface VirtualDocumentPrepareParams {
  textDocument: { uri: DocumentUri; languageId: string; version: integer };
  hostTextDocument: { uri: DocumentUri; languageId: string };
  // The block in order. `content` is the injected text, or the gap's host text.
  segments: { type: "content" | "gap"; content: string }[];
}

type VirtualDocumentPrepareResult = {
  // As many as in the request, with the same types in the same order.
  segments: (
    | { type: "content"; changes?: TextEdit[] }
    | { type: "gap"; content?: string }
  )[];
} | null;
```

- `null` leaves the block as it is.
- `changes` are relative to their segment, and may only delete: whitespace that
  begins a line, or whole blank lines at the start or the end of the block. Blank
  lines at the end go only together with the indentation of the last line. A blank
  line beside a gap that starts or ends a line is inside the block, and stays.
- `content` of a gap replaces its mask by any text. Without it the mask stays.
- An answer that would join a CR and a LF into one line break is invalid, as is a
  change that splits a CRLF: positions could not be translated.
- An answer with other segments or other changes is invalid as well. Fields that are
  not listed here are ignored.

### What servers get

- A block with a peer is sent only as its peer prepared it. Until the answer is
  in, servers keep the text they have.
- If the peer fails, the block is sent to nobody. It is closed where it is open,
  its diagnostics are taken back, and a warning says why, once for each reason. An
  error or an invalid answer (`RequestFailed` as well) stands until the block or
  the settings change, and so does a peer that is not configured or is disabled. If the peer did not answer, or answered `RequestCancelled`,
  `ContentModified` or `ServerCancelled`, the next edit of the host asks again.
- A request of the editor waits up to 5 seconds for the answer. A server's command
  that follows an edit waits for it within the time it waits for any edit.
- A save that comes while the peer works, or that an edit overtakes, is not passed
  on.

### What comes back

Positions, ranges and diagnostics are translated from the prepared text to the
host. The start of what replaces a gap is the gap's start, and its end the gap's
end. A position of the editor inside a gap or in deleted text has no place in the
prepared text, and gets an empty answer. In a block that the peer leaves as it is,
the blanks of a gap are text like any other, as without a peer.

What would become an edit is closed: a block with gaps is not contiguous, and
the bridge already offers none of those methods there (see
language-server-bridge-virtual-document-model). A block that its peer changed is closed as well to the resolve of code lenses and document
links, to locations from another block, to selections in `window/showDocument`,
and to `workspace/applyEdit`.

## Invariants

> The invariants below are normative; the mechanisms that satisfy them are
> deliberately unspecified.

- A text is sent only if it comes from the answer the block has now. A request can
  be older than an edit, than new settings, or than the peer being named, and
  would otherwise bring an old text back.
- Whoever read the host earlier must not decide for whoever read it later, also
  if the later one found that the block needs no peer. Otherwise a slow request
  asks again about a text that is gone.
- Everything a server says is translated by the answer its text was made from. The
  same text can come from two answers: a gap that grows by a line keeps its
  placeholder.
- A server whose text stays the same over an edit has nothing new to push. Its
  diagnostics still have to move with the host.
- A masked gap can look like blanks that were typed. An equal text therefore does
  not show that a block is unchanged; only the origin of the text does.
- A pass that asked too late has seen nothing, and is run again. Nothing else
  would open the block before the next edit.

## Considered Options

- **Directives in the injection queries** (#1082, #1083). Not chosen: they cover
  fixed cases, and read as if they changed highlighting too.
- **Dedenting built into kakehashi.** Not chosen: the peer can do it, and
  the rule differs between host languages.
- **Any server that advertises the method is the peer.** Not chosen: the first
  document of each language would wait for all servers to start, and answers
  would have to be withdrawn whenever a server comes or goes. Now a misspelt name
  leaves blocks unsent, with a warning, unless a server named beside it serves the
  language.
- **Send the block as it is when the peer fails.** Not chosen: the false errors
  would come and go with the peer.
- **Prepare every block at once.** Put off: blocks without gaps have completion,
  formatting and rename today, and would lose them until edits are translated.

## Consequences

### Positive

- Servers see valid code in strings with interpolations. Their false errors go,
  and hover and navigation work behind the first gap.
- The rules are the user's code.

### Negative

- A document's servers depend on one more process, and wait for it on each edit
  of the block.
- Two texts stand for one block, so every path that compares or translates has to
  know which one it holds.

### Neutral

- The peer serves the block's language, so it also gets its documents and takes part
  in other methods, unless their `priorities` leave it out.

## Decision–Implementation Gap

- Blocks without a gap are not prepared yet, nor is a gap presented that has no width in
  the block's own text: an interpolation that begins a host line, or a prefix such
  as `> `. A line that begins with one reaches servers without it, as before.
- After a failure that may pass, only an edit asks again.
- A request gives up on a peer that takes more than 5 seconds to start. Servers then
  get the block once it is up, but diagnostics that are pulled are asked for again
  only after an edit or a save.
- If new settings change an answer that servers already have, those that no request
  asks get the new one with the next edit.
- The peer is asked before the block's routing is known
  ([bridge-routing-protocol](bridge-routing-protocol.md)). The first question about
  a block can therefore reach the peer's instance for another workspace folder.
- If the last gap of a block is replaced by exactly what the peer had put there, its
  servers keep their text while the peer is no longer asked. Pushed diagnostics
  behind that place stay where they were until the server pushes again.
- If a block is closed for a failure and opened again by the edit right after it, a
  diagnostic pushed before the failure can still come in and be shown, and the
  clean-up of the failure can take one pushed after it. Either lasts until the
  server pushes again.
- The closed methods are to be opened one by one, once edits are translated.
