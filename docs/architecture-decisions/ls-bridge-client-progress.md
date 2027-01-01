# LS Bridge Client Progress

## Context and Problem Statement

One editor request may fan out to several servers, but its progress token allows
only one lifecycle. If every server reported to it directly, the editor would see
competing `Begin`s, an `End` while others still work, and partial results out of
order.

## Decision

Let the component that combines the results also own the editor's tokens. Servers
report to it, never straight to the editor. Only it knows whose answer counts, so
only it can keep progress consistent with the final result:

- When one server's answer is selected, progress follows that selection. Where
  servers race, no one can be followed until the race is over, so none is shown.
- When answers are combined, no server speaks for the whole, so the bridge reports
  its own neutral progress.
- Partial results pass through the same translation and ordering as final ones.
  Once shown, they commit the request to that server, even if it later fails.

**Proposed beyond the fixed-server case:** changing the selected server,
combining progress and streaming partial results.

## Consequences

The bridge must close every lifecycle it opens, even when a server does not.
Combined progress hides detail from individual servers, and a title already
shown cannot change when the selection moves on. Streaming can also leave the
editor with an incomplete result.

## Considered Options

Following the first server to report needs less coordination, but may show the work
of one whose answer is discarded. Stripping the tokens avoids the conflict by
losing progress the editor asked for.

## More Information

See [Client progress and availability](../specs/ls-bridge-client-progress.md).

### Related Decisions

- [ls-bridge-work-done-progress](ls-bridge-work-done-progress.md)
- [language-server-bridge-request-strategies](language-server-bridge-request-strategies.md)
- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md)
