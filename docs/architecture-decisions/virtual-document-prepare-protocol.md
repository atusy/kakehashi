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

Show the peer all the host text within the span of a joined document, even where
the virtual document drops it. At the start of a line it can be an interpolation
or a prefix such as `///`. kakehashi knows only which text is injected, so the
peer tells them apart by the text. One that the peer leaves alone changes nothing.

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

Map edits back through the same map. The server never saw the indentation that
the peer removed, so every line an edit adds must regain it. Refuse an edit when
this has no single right result, as when it adds lines among unevenly dedented
ones, or when it reaches host text that the prepared document does not show.
Check edits that the editor applies together as one set.

Every method whose answers are edits is open on this basis, and so is a server's
own `workspace/applyEdit`, if the document has no gaps. With gaps, all of them
stay closed.

Read a formatter's answer as the text it leaves, not edit for edit. Write the
original text that corresponds to it first. Lines the answer left alone stay as
the host has them, and every other line regains the indentation the peer removed
from the content. Then send the differences from that text as edits. A comparison
thus decides only how small the edits are, never where text goes, apart from the
whitespace on blank lines. Bound it by counted work, not by time, so that an
answer maps to the same edits on any machine.

Replay a workspace edit, such as a rename's or a code action's, on the prepared
text. A change within one line keeps its range. A change that reaches across
lines is read as a formatter's answer is, but only on the lines it reaches.
Refuse the whole workspace edit if any change to the region cannot be placed.

Drop an answer's edits once the host was edited after the request, even though
unprepared documents tolerate stale ones. How an edit maps back depends on the
whole text, so a stale one could land in indentation that the server never saw.
Judge this where an answer is chosen, not as each reply arrives. Otherwise a
server ranked lower could win against the configured order.

Check a completion snippet as its expansion, and offer it only in a form that
every editor expands alike: one line, no tab, plain tabstops and placeholders. An
editor inserts the expansion, not the snippet's source, and editors differ on the
rest of the syntax. Send a snippet that is only literal text as plain text.

Take the edits that a completion item's resolve adds, such as an automatic import,
only if the host and the server's text are the ones the item was listed on. Such
edits are applied beside a main edit that already went out, so the two must fit
together in one text that the map describes.

Judge every method's answer by one rule, and at once. Its edits are kept exactly
while the host is the revision that the request read and the peer has not failed
since. They were mapped into that revision, so nothing else can misplace them,
and there is nothing to wait for. Another layer's answer stands in for a dropped
one only on an unmoved host. Otherwise answer with an error, not with an empty
result, which would read as nothing to do. Completion and inlay hints are asked
again as the user types, so they answer without an error: completion offers no
items, and inlay hints stay without their edits.

## Consequences

Presentation policies live in user code instead of kakehashi and its query
vocabulary. Read-only features, such as hover, definitions, diagnostics, and
folding, work on embedded code that servers could not parse as written. So do
completion, formatting, rename, and code actions, whose edits regain the
indentation the peer removed.

The cost is waiting. Every new version of a document needs a round trip to the
peer before servers see it. A language's first document also waits for the
handshakes of its servers, even if none of them prepares anything.

While its peer fails, a document gets no answers from its servers. The peer must
be bridged for the languages it prepares, so it receives their documents too, and
keeping it out of other methods takes `priorities`. One bridged for every
language prepares every injection it can unless `priorities` restrict it.

Dropping edits rather than misplacing them costs availability. While the user
types, completions can be absent and inlay hints can lack their edits until the
editor asks again. Snippets with tabstops that break a line or hold a tab, and
those with choices or variables, are lost, whatever the editor declares. A code
action resolves only while its server still holds the text it was listed on. A
document with gaps gets no edits at all.

Automatic imports that a server defers to `completionItem/resolve` arrive only if
the editor resolves an item before the user types on. Editors that resolve the
highlighted item get them for a list just shown. Those that resolve after
inserting the accepted item, such as Neovim's built-in completion, never do.
Lifting this would take a way to tell which positions of a deferred edit survive
the typing.

A region that its peer dedented unevenly cannot be formatted through it, since
the content has no single indentation to regain. The usual dedent rules are even,
except for a code fence that is indented more than some of its lines.
`kakehashi format` reports such a region as failed unless another server formats
it. No answer is refused for its size, but a large rewrite can replace whole
lines, so an editor loses the marks and folds on them. A whitespace-only line that
the answer changes takes the answer's whitespace, not the host's.

On an unevenly dedented region, a rename, code action, or `workspace/applyEdit`
that adds, removes, or rewrites lines is refused too. Edits within a line, such as
a rename's, still work. Edits with change annotations must keep their identity,
so they work only within lines. A workspace edit that changes both the host
document and a prepared region can be refused, since the two cannot always be read
as one set.

An unversioned `workspace/applyEdit` can still be misplaced. It maps through the
text last sent to its server, and nothing tells whether the server had read that
text when it computed the edit.

An edit that the editor sent but kakehashi has not applied yet is not seen, as
with any answer, so a stale edit can still go out in that window. An editor may
show an error where an unprepared document would get a stale answer.

A document the peer leaves unchanged keeps its completions as they are, snippets
included, but it still waits for the peer like any other.

The peer sees only the segments, not the whole host document. One that needs
more context can be configured as a host-document server as well. Host text
that the injection query includes in the content cannot be protected.

A joined document with a prefix on every line, such as doc comments, sends two more
segments per line. A peer that replaces every gap without reading it puts a
placeholder before each of those lines. A document injected from a single capture
still drops its prefixes, and any interpolation at a line start, unseen.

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

### A segment type of its own for host text opening a line

A third type would spare prefixes from a peer that replaces every gap. But it
would name where the text stands, not what it is. A `///` and a `${…}` at the
start of a line would carry it alike, so the peer would still decide by the text.
The segments already tell where a gap stands.

### Telling line prefixes from interpolations by the syntax tree

A prefix is often a child of the captured node, and an interpolation a sibling.
But doc comments joined line by line leave their `///` between captures, and a
string captured whole keeps its interpolations inside. A guess would present some
prefixes and hide some interpolations, by a rule that no peer could read from the
request.

### Mapping each difference in a formatter's answer as one edit

An earlier design compared the answer with the prepared text and mapped each
difference on its own. The indentation that a line regained then depended on how
the comparison had aligned the lines. Making this safe took eight stages of
pairing lines, and refusals wherever two readings gave different host text. A
15 MB answer took 1.5 GB of memory before it was refused. Over 253,804 generated
answers, both designs left the same host text except on whitespace-only lines, 8%
of the answers. Writing the text first maps another 3% and refuses none that the
earlier design mapped.

### Keeping the range of every edit in a workspace edit

Mapping each edit on its own, as for completions, is simpler than replaying. But
servers send the same change in several forms, and the longer ones rewrite lines
that did not change. A property test compared the candidates on 6000 generated
cases, without those where no edit tells which of several blank lines went. On
evenly dedented documents, replaying gave 1835 exact results and none wrong or
refused. Keeping ranges gave 318 wrong results there and 8 refusals. On unevenly
dedented documents, it placed many edits that replaying refuses, but 548 wrongly.

### Rewriting a workspace edit as one whole text

Applying the whole edit and rewriting the region from the result would treat it
like a formatter's answer. But this loses what the edits state. When one of two
alike lines is deleted, the comparison can pick the other. The same test gave 2
wrong results on evenly dedented documents.

### Snippets breaking lines for an editor declaring it inserts as is

A multi-line snippet could regain the removed indentation on its lines and go to
an editor that declares `insertTextModeSupport` with `asIs`. But the declaration
does not reach the snippet engine. mini.completion declares it, yet expands
through engines that indent the later lines by the cursor line anyway, so the
indentation would be doubled. No declaration tells which editors keep a snippet
as is.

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
