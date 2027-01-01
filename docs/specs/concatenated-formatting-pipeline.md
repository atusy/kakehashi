# Concatenated Formatting Pipeline Specification

**Availability**: implemented. For the rationale, see the
[concatenated-formatting-pipeline decision](../architecture-decisions/concatenated-formatting-pipeline.md).
For what users see, see [Formatting](../language-features.md#formatting).

```toml
# Format Python blocks in Markdown with black, then isort.
[languages.markdown.bridge.python.aggregation."textDocument/formatting"]
strategy = "concatenated"
priorities = ["black", "isort"]
```

The pipeline applies to `textDocument/formatting` within one injection region.
`textDocument/rangeFormatting` reads the same key but always uses `preferred`.

## Which servers run

| Configuration | Result |
|---|---|
| `priorities = []` or `maxFanOut = 0` | The region is not formatted, whatever the strategy |
| `strategy` is not `concatenated` | `preferred` |
| `priorities` names no server (only `"*"`, also the default) | `preferred`, with a warning when settings are applied |
| `priorities` names servers, but none is configured | The region is not formatted |
| `priorities` names configured servers | They run in that order; a `"*"` beside them is ignored |

A pipeline runs at most 64 servers. `maxFanOut` can lower that limit.

## Steps

What a step sends depends on the server's capabilities:

| Capability | Request |
|---|---|
| `documentFormattingProvider` | `textDocument/formatting` |
| only `documentRangeFormattingProvider` | `textDocument/rangeFormatting` over the whole region |
| neither | none; the step is skipped |

`null` or an empty list from a capable server means that the text is already
formatted. A server that fails or times out is skipped, and the next one gets the
text as it was.

Each region has a 5-second budget for pipeline steps. Waiting for a scratch
slot consumes this budget but has no timeout of its own, so the total wait
can exceed 5 seconds. Each step may use what is left. Once less than 50 ms remain, the remaining
steps are skipped. A step that times out is cancelled downstream with
`$/cancelRequest`.

## Scratch documents

Every step opens a document of its own. Its URI is the region's virtual URI with a
suffix on the region id:

```text
{host_dir}/kakehashi-virtual-uri-{region_id}-kakehashi-scratch-{run}-{step}.{ext}
```

If the host has no directory, as for `untitled:`, the URI starts with
`kakehashi:///virtual/{encoded_host}/` instead of `{host_dir}/`.

Tools that watch paths can recognize these names by `kakehashi-virtual-uri-`.
`textDocument/publishDiagnostics` for a scratch URI is discarded. At most 256 runs
hold scratch documents at a time; further ones wait. All scratch documents of a
run are closed when it ends, also when it is cancelled.

## Output

If the final text equals the original, there is no edit. Otherwise there is one
edit that replaces the region and puts the host's line prefixes back. A prefix is
the host text ahead of a line, such as `> ` or a list item's indentation.

- **Same number of lines**: each line keeps the prefix of the line it replaces.
  Text landing on a blank line that has a shorter prefix gets the shared prefix
  instead.
- **Different number of lines**: every line gets the prefix that all lines of text
  share, which must consist of `>` markers and indentation.
- **Empty lines** get the prefix without trailing whitespace. The last line keeps
  it whole where host text follows.
- **The first line** already has its prefix in the host. The edit covers that
  prefix only if the line needs a different one.
- **A region that opens after a delimiter** on its first line, with no prefixes on
  the others, gets none on added lines either.

The region is left unformatted when

- it was joined from separate pieces (`injection.combined`) with host text between
  them;
- a query [left out host text](language-server-bridge-request-strategies.md#text-left-out-of-a-line)
  other than a line prefix, and that text is
  - in the middle of a line, such as a Make recipe's `$(T)`, or where the region
    opens, because the replacement would overwrite it;
  - at the start of a later line, and the number of lines changes or that line does
    not come out unchanged and in its place;
  - behind the last line, and
    [another kind of character](language-server-bridge-request-strategies.md#edits)
    ends up beside it, or the number of lines changes to more than one;
- a line needs the shared prefix, but the lines of text do not share one;
- removing a line would remove host text ahead of it that is not a prefix;
- the host text behind the region, such as a closing fence, would move up onto a
  line of text.

**Known limit**: a query can include the container's prefixes in the region, as
for an HTML block in a list item. Formatters then see that indentation as part of
the text and may remove it, which can move lines out of the container.
