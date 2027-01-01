# Virtual Document Prepare Protocol

**Experimental.**

## Context and Problem Statement

Embedded code is often not valid in its own language as written. A Nix
indented string strips its common indentation, so the bash inside `''…''` is
indented by the host, not by the script. Its interpolations
(`${toString cfg.port}`) leave holes that a JSON or Python server sees as
syntax errors.

The right repair depends on the host language, the embedded language, and the
syntactic context. Nix's dedent rule is not Python's `textwrap.dedent`, and the
placeholder for `${…}` is `0` in JSON, `None` in Python, and `$1` in SQL.
kakehashi cannot anticipate every case. Yet whoever rewrites the text also
breaks the positions servers report, and off-the-shelf servers cannot
translate them back.

## Decision

Ask a peer how to present each virtual document before any downstream server
sees it, and keep all coordinate bookkeeping in kakehashi. The peer is any
language server that advertises the request. tsudoi-language-server is the
intended one, since its handlers are user code. Queries still decide *what* is
injected and combined; the peer decides *how* it is presented.

The peer answers segment by segment. It may only delete whitespace from
injected text, as indentation or as blank lines at the document's edges, and
replace the host text between injected parts. Such an answer states how the
prepared text corresponds to the original, so kakehashi never has to guess.
Refuse an answer of any other shape.

Choose the peer with the aggregation settings every method uses, always as
`preferred`: the first candidate that advertises the request is the peer, and
its answer stands.

Coordinates must stay describable at every moment:

- Once a pair has a peer, servers see prepared text only. If the peer fails,
  the document is not sent. If no candidate offers to prepare it or can start,
  it is sent as is.
- The text a connection was last sent decides how its coordinates translate,
  not the URI or the region. Connections of one region can hold different
  texts at the same time.
- A request reaches a server only while the server holds the text that the
  request's coordinates describe.
- An answer is valid only under the configuration it was asked in. A failure
  also revokes the maps already in use for the same input.
- Waiting for the peer must not stall the processing of host edits.

Edits are not mapped back through a prepared document, so methods whose
answers are edits are not available on one.

## Consequences

Presentation policies live in user code instead of kakehashi and its query
vocabulary. Read-only features, such as hover, definitions, diagnostics, and
folding, work on embedded code that servers could not parse as written.

The cost is waiting. Every new version of a document needs a round trip to the
peer before servers see it. A language's first document also waits for the
handshakes of its servers, even if none of them prepares anything.

While its peer fails, a document gets no answers from its servers. The peer must
be bridged for the languages it prepares, so it receives their documents too, and
keeping it out of other methods takes `priorities`. One bridged for every
language prepares every injection it can unless `priorities` restrict it.

Completion, code actions, rename, formatting, and other edits are lost on
prepared documents. Inlay hints remain, but without their edits.

The peer sees only the segments, not the whole host document. One that needs
more context can be configured as a host-document server as well. Host text
that the injection query includes in the content cannot be protected.

## Considered Options

### Query directives (#1082, #1083)

Two contributions proposed `#set! injection.dedent` and `@injection.gap` with
`injection.gap-placeholder`. Each policy would need its own directive, fixed per
query, and would still cover only the cases someone thought of. The names also
suggest an effect on every consumer of injections, including highlighting.

### Answer with the whole prepared text

kakehashi would have to infer the correspondence by diffing, which is ambiguous
wherever the peer's text repeats the original.

### Deleting any blank line, or inserting text into content

Deleting a blank line between lines that stay would leave a line break of the
host without a position of its own. No host string drops interior blank lines
anyway, and in some languages (HTTP, Markdown) they carry meaning. Inserted
text would stand for no position in the original.

### Gap replacements of the original width

Keeping each gap's line count and width would let the existing column offsets
translate positions directly. But it pads placeholders with spaces that the
server sees, and it cannot express removing a Nix escape or collapsing a fence.

### Presenting stripped host text as gaps

An interpolation that opens a host line is stripped like a line prefix, so it
cannot take a placeholder. Presenting stripped text as a gap of no width would
allow one. But nothing in the injection tells such an interpolation from a
prefix such as a blockquote's `> `. Every prefixed document would be split at
each line, and no blank line would be at its edge any more, for the sake of a
line that reads to servers as it does without a peer.

### The downstream server prepares its own documents

A server that wants dedented input can dedent internally, but then it also has
to translate its coordinates back. Off-the-shelf servers cannot. The protocol
exists so that the peer that presents is not the server that analyzes.

### Naming the peer at the prepare key alone

Exempting the key from the `"_"` method entry and defaulting it to `[]` would
avoid waiting for handshakes until a peer is named. But the key would then have
rules no other method has, and an `aggregation."_"` allowlist would reach every
method but this one. `[]` opts a pair out instead.

### Fall through to the next advertising candidate

A flaky peer could then switch which preparation servers see from one version to
the next.

### Send unprepared text when the peer fails

A server would alternate between two shapes of the same document, and nothing on
the wire tells it which one it holds. A peer that wants this fallback can answer
`null`.

### Forgetting answers when something changes

Each kind of change would need its own hook to find and drop the answers it
affects, and to revoke attempts in flight. Reading every answer together with
one configuration epoch makes all such changes one move. Only a peer's failure
also has to reach maps already given out, so it alone revokes them.

## More Information

See the [specification](../specs/virtual-document-prepare-protocol.md).

### Related Decisions

- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md):
  the virtual documents this protocol presents, including `injection.combined`
  and its coordinate-preserving masks
- [bridge-routing-protocol](bridge-routing-protocol.md): the sibling request from
  kakehashi to downstream servers
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md): the order on each
  connection that held documents must keep
- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md):
  pushed diagnostics, placed through what their connection held
- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md): how the
  peer's `priorities` are read
