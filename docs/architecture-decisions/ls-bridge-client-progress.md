# LS Bridge Client Progress

Show the editor one progress lifecycle per request, produced the same way as the
result: follow a single server under `preferred`, and let the bridge report for
all of them under `concatenated`.

An editor request may carry tokens for progress and for partial results, yet fan
out to several servers. Relaying everything would mix several `Begin`/`End`
pairs and deliver result chunks out of order.

- **`preferred`** follows the top-priority server if it is named, and moves to
  the next named server when that one returns nothing. The `"*"` group is a
  race, so nobody knows in advance whose title would be right, and it supplies
  no progress. A lone server is always relayed.
- **`concatenated`** shows a neutral title and how many servers have answered,
  and only when some results arrive before others. Borrowing one server's title
  would mislead once that server finished first.
- **Every `Begin` gets exactly one `End`**, from the bridge if necessary.
- **Partial results are translated and ordered like final ones.** Results already
  shown are never replaced by another server's. If the winner fails after
  streaming, what it sent becomes the result, even if incomplete.

Only `workDoneToken` for a fixed server in injected regions is supported today.
Moving to the next server, `concatenated` progress, partial results, and host
documents remain proposals. See the
[client progress specification](../specs/ls-bridge-client-progress.md).

## Trade-offs

LSP cannot change a title after `Begin`, so an earlier server's title remains
after a fall-through, and `concatenated` hides details such as "indexing 45%".

Stripping the tokens would be simplest, but loses progress the editor asked for.
Following the first responder or the first `Begin` may show the wrong server's
work, and merging unrelated titles and percentages yields nothing meaningful.

## Related Decisions

- [ls-bridge-work-done-progress](ls-bridge-work-done-progress.md)
- [language-server-bridge-request-strategies](language-server-bridge-request-strategies.md)
- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md)
