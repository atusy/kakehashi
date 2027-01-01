# Push-Propagation Diagnostic Forwarding Specification

This describes current behavior only. For the target design, see the
[push-propagation-diagnostic-forwarding decision](../architecture-decisions/push-propagation-diagnostic-forwarding.md).
For an overview, see [Diagnostics](../language-features.md#diagnostics).

kakehashi **publishes** diagnostics on its own and **answers pulls** from the editor. A
server counts as *pull-driven* while it offers `textDocument/diagnostic`, statically or by
registration, and as *push-driven* otherwise.

## Fallback settings

Both belong to a bridge target's `aggregation`, are `true` by default, and are merged
between layers like the other fields there.

| Setting | Method key | If `true` |
|---|---|---|
| `pullFallback` | `textDocument/publishDiagnostics` | pull-driven servers are pulled on document events, and the results are published |
| `pushFallback` | `textDocument/diagnostic` | the latest pushes of push-driven servers are added to the answer to a pull |

```toml
# Do not pull for publishing; the editor pulls by itself.
[languages.markdown.bridge.python.aggregation."textDocument/publishDiagnostics"]
pullFallback = false
```

With `pullFallback = false`, a pull-driven server's own pushes can still be
published. A pull result for a sibling region can suppress them, though: the
pull result is stored for the entire host. A crash clears the server's pushed
results but not its contribution to that pull result, which can remain until
the next host-event pull.

## Which pushes are used

- The server must be admitted by the `priorities` of the key for the path:
  `textDocument/publishDiagnostics` for publishing, `textDocument/diagnostic` for pulls.
  Their order, `strategy`, and `maxFanOut` do not apply to pushes.
- If pulled results are being published for the document, pushes from pull-driven servers
  are left out.
- A changed setting applies to pushes that are already stored.

Duplicates are kept, and the order of the result is stable. In `relatedInformation`,
locations in the same host are translated, locations in virtual documents are removed, and
locations in other files are unchanged.

A region's diagnostics are placed in the host with the bridge's usual
[position mapping](language-server-bridge-request-strategies.md#position-mapping),
which accounts for line prefixes and for host text left out of a line.

## Pacing

```toml
[features."textDocument/publishDiagnostics"]
debounceMs = 100
maxWaitMs = 1000
```

The first change is published at once. Later ones are combined until there has been no
change for `debounceMs`, or until `maxWaitMs` has passed. Each document is paced
separately. Closing a document clears its diagnostics at once. Answers to pulls are not
delayed.

## Turning off publishing

```toml
[languages.markdown.layers.aggregation."textDocument/publishDiagnostics"]
priorities = []
```

This stops all publishing for the host language, except for clearing a document when it is
closed. `workspace/diagnostic/refresh` is still sent. A list that names some layers does
not stop publishing.

- Use it only with editors that support both `textDocument/diagnostic` and
  `workspace/diagnostic/refresh`. Others would show missing or outdated diagnostics.
- Do not set it on `_`. That turns off every method, not only this one.
- Do not use it for a language with a push-driven host server (`bridge._self`). Such a
  server would no longer get the text after each edit.
- Set it before the editor starts. If it is set during a session, diagnostics that were
  already published stay until the document is closed.

## Unchanged reports

Answers to `textDocument/diagnostic` have a `resultId` derived from their content. If the
editor sends the same id as `previousResultId`, the answer is an `unchanged` report without
items.

kakehashi does the same with servers. It sends the last `resultId` it got and reuses the
stored items if the server answers `unchanged`. They are placed at the region's current
position.

## Refresh requests

See [why the bridge pulls on refresh](../architecture-decisions/downstream-diagnostic-refresh-handling.md).
The bridge acknowledges downstream `workspace/diagnostic/refresh` and pulls
for publishing across open documents where `pullFallback` is enabled (the
default). This does not require the editor to support refresh.

Only editors advertising refresh support receive a forwarded request. It is
skipped when the pull covered the editor's view and found no change. Requests
are paced together per editor connection, with a maximum wait. With fallback
and editor refresh both off, the editor can miss changes.
