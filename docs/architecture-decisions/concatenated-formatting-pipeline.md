# Concatenated Formatting Pipeline

With `strategy = "concatenated"`, the formatters of an injection region run one
after another, each on the previous one's output. Their combined result reaches
the editor as a single edit that replaces the region.

Users chain tools such as `isort` and `black` over the same text. For diagnostics,
`concatenated` joins result lists, but two whole-document formatters always
overlap, and LSP forbids overlapping edits. Running them in sequence avoids any
merge and makes the result depend on configuration rather than timing.

- The pipeline is opt-in; formatting otherwise stays `preferred`. Its steps are the
  servers named in `priorities`, in that order. `"*"` has no reproducible order, so
  it cannot stand for a step.
- Each server runs once. One that fails is skipped, and all steps share one time
  budget so that the request ends before the editor gives up on it.
- The first step uses region boundaries from a completed parse, because outdated ones
  would corrupt the host.
- Intermediate text lives only in scratch documents. The editor has not applied it,
  so no document that other requests rely on may hold it. Scratch documents keep the
  host's directory and the language's file extension, by which servers find their
  configuration and parser.
- The final edit must restore the host's line prefixes. If it cannot, the region
  stays unformatted.
- Range formatting stays `preferred`, because each step would shift the selection.

The [specification](../specs/concatenated-formatting-pipeline.md) covers server
selection, limits, and prefixes.

## Trade-offs

Latency is the sum of all steps, and replacing the whole region makes undo coarser
and can disturb the cursor and folds. A minimal diff could reduce that later
without a configuration change. Skipped formatters appear only in the log.

Requesting edits in parallel and stacking them would be faster for small edits, but
whole-document formatters would always conflict, and retrying could oscillate
between two of them.

## Related Decisions

- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md)
- [cross-layer-aggregation](cross-layer-aggregation.md)
- [language-server-bridge-request-strategies](language-server-bridge-request-strategies.md)
