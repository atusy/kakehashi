# Virtual Document Prepare Protocol Specification

**Availability**: implemented, experimental. Everything here needs
`KAKEHASHI_EXPERIMENTAL=true`. For the rationale, see the
[virtual-document-prepare-protocol decision](../architecture-decisions/virtual-document-prepare-protocol.md).
For the setup, see the
[configuration guide](../README.md#preparing-virtual-documents-experimental).

`kakehashi/virtualDocument/prepare` is a request from kakehashi to a downstream
language server, the **peer**. The peer rewrites the text of a block before other
servers see it, and kakehashi translates all positions.

- A **gap** is host text inside a block that is not injected.
- The **block's own text** is the text kakehashi builds, with a mask for each gap.
- The **prepared text** is what the peer makes of it.

## Who is asked

```toml
[languages.nix.bridge._.aggregation."kakehashi/virtualDocument/prepare"]
priorities = ["tsudoi"]
```

- The peer is the first server in `priorities` that is configured and serves the
  block's language. A `"*"` names nobody.
- If nobody is named, nothing is asked. The method key does not inherit from the
  `_` method entry. It does inherit along the language axis.
- The peer does not advertise the method.
- Only blocks with a gap that is visible in the block's own text are prepared.
  Others are sent as they are (see [Current limits](#current-limits)).

## Request

```typescript
interface VirtualDocumentPrepareParams {
  textDocument: { uri: DocumentUri; languageId: string; version: integer };
  hostTextDocument: { uri: DocumentUri; languageId: string };
  // The block in order. `content` is the injected text, or the gap's host text.
  segments: { type: "content" | "gap"; content: string }[];
}
```

## Answer

```typescript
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

## What servers get

A block with a peer is sent only as its peer prepared it. Until the answer is in,
servers keep the text they have.

If the peer fails, the block is sent to nobody. It is closed where it is open, its
diagnostics are taken back, and a warning says why, once for each reason.

| Failure | The peer is asked again |
|---|---|
| an error (`RequestFailed` as well) or an invalid answer | when the block or the settings change |
| the peer is not configured or is disabled | when the block or the settings change |
| no answer, or `RequestCancelled`, `ContentModified` or `ServerCancelled` | with the next edit of the host |

- A request of the editor waits up to 5 seconds for the answer. A server's command
  that follows an edit waits for it within the time it waits for any edit.
- A save that comes while the peer works, or that an edit overtakes, is not passed
  on.

[Message ordering](ls-bridge-message-ordering.md#text-of-a-request) says which
requests go out while the answer changes.

## What comes back

Positions, ranges and diagnostics are translated from the prepared text to the
host, by the answer that the server's text was made from. The same text can come
from two answers: a gap that grows by a line keeps its placeholder. Diagnostics
move with the host also if an edit leaves the server's text as it was.

- The start of what replaces a gap is the gap's start, and its end the gap's end.
- A position of the editor inside a gap or in deleted text has no place in the
  prepared text, and gets an empty answer.
- In a block that the peer leaves as it is, the blanks of a gap are text like any
  other, as without a peer.

What would become an edit is closed. The bridge offers none of those methods in a
block with gaps, with or without a peer (see
[unsafe edits](language-server-bridge-request-strategies.md#unsafe-edits)). A block
that its peer changed is also closed to

- the resolve of code lenses and document links,
- locations from another block,
- selections in `window/showDocument`,
- `workspace/applyEdit`.

## Current limits

- Blocks without a gap are not prepared yet, nor is a gap presented that has no width
  in the block's own text: an interpolation that begins a host line, or a prefix such
  as `> `. A line that begins with one reaches servers without it, as before.
- After a failure that may pass, only an edit asks again.
- A request gives up on a peer that takes more than 5 seconds to start. Servers then
  get the block once it is up, but diagnostics that are pulled are asked for again
  only after an edit or a save.
- If new settings change an answer that servers already have, those that no request
  asks get the new one with the next edit.
- The peer is asked before the block's [routing](bridge-routing-protocol.md) is
  known. The first question about a block can therefore reach the peer's instance for
  another workspace folder.
- If the last gap of a block is replaced by exactly what the peer had put there, its
  servers keep their text while the peer is no longer asked. Pushed diagnostics
  behind that place stay where they were until the server pushes again.
- If a block is closed for a failure and opened again by the edit right after it, a
  diagnostic pushed before the failure can still come in and be shown, and the
  clean-up of the failure can take one pushed after it. Either lasts until the
  server pushes again.
- The closed methods are to be opened one by one, once edits are translated.
