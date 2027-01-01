# Virtual Document Prepare Protocol

**Experimental.**

## Context and Problem Statement

Embedded code is often not valid in its own language as it is written. The
shell script in a Nix string is indented by Nix, and its interpolations
(`${pkgs.hello}`) belong to Nix. kakehashi masks an interpolation with blanks to
keep positions, so a server sees `x=      /bin` and reports errors that nobody
can fix.

No fixed mask would do. What to put there depends on the host language, the
embedded language and the place: `0` is a good placeholder in JSON, `None` in
Python. Rules for it in kakehashi cover only the cases somebody thought of.

## Decision

Let a language server that the user names, the **peer**, rewrite the text of a
block before other servers see it. The peer owns the rules for the text.
kakehashi keeps translating all positions itself, and refuses an answer that
would make that impossible.

Being named is what makes a server the peer. It does not advertise the method,
and the general aggregation default does not name it, because the servers there
are listed to answer the editor.

Servers get a block only as its peer prepared it. Until an answer is in, they
keep the text they have. If the peer fails, nobody gets the block: sending it as
it is would bring the false errors back.

Two texts now stand for one block, so bind every text, and every position in it,
to the answer it was made from. Equal text proves nothing: two answers can yield
the same text, and a masked gap can look like blanks that were typed. These
constraints hold for any implementation:

- Send a text only if it comes from the answer the block has now. A request can
  be older than an edit, new settings, or the naming of the peer, and would
  otherwise bring an old text back.
- Whoever read the host earlier must not decide for whoever read it later, also
  if the later one found that the block needs no peer. Otherwise a slow request
  asks again about a text that is gone.
- Translate what a server says by the answer its text was made from.
- Move a server's diagnostics with the host even if its text stays the same. It
  has nothing new to push then.
- Run a pass again if it asked too late. It has seen nothing, and nothing else
  would open the block before the next edit.

Keep everything that would become an edit closed for these blocks until edits
can be translated. For the same reason, blocks without host text inside them are
not prepared for now: they have completion, formatting and rename today, and
would lose them.

## Consequences

**Positive:**

- Servers see valid code in strings with interpolations. Their false errors go,
  and hover and navigation work behind the first gap.
- The rules are the user's code.

**Negative:**

- A document's servers depend on one more process, and wait for it on each edit
  of the block.
- Every path that compares or translates text has to know which of the two texts
  it holds.
- A misspelt name leaves blocks unsent, with a warning, unless a server named
  beside it serves the language.

**Neutral:**

- The peer serves the block's language, so it also gets its documents and takes
  part in other methods, unless their `priorities` leave it out.

## Considered Options

### Directives in the injection queries

Proposed in two contributions (#1082, #1083). Not chosen: they cover fixed
cases, and read as if they changed highlighting too.

### Dedenting built into kakehashi

Not chosen: the peer can do it, and the rule differs between host languages.

### Any server that advertises the method is the peer

Not chosen: the first document of each language would wait for all servers to
start, and answers would have to be withdrawn whenever a server comes or goes.

### Sending the block as it is when the peer fails

Not chosen: the false errors would come and go with the peer.

### Preparing every block at once

Put off until edits are translated, see [Decision](#decision).

## More Information

See the [specification](../specs/virtual-document-prepare-protocol.md) for the
request, the handling of failures, and current limits.

### Related Decisions

- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md) —
  the virtual documents this protocol presents, and the masks that stand for host
  text in them
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md) — which text a
  server has when it gets a request
- [push-propagation-diagnostic-forwarding](push-propagation-diagnostic-forwarding.md) —
  the cache that pushed diagnostics are placed from
- [bridge-routing-protocol](bridge-routing-protocol.md) — the sibling request, and
  the other method key that inherits nothing from `_`
