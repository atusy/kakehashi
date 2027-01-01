# HTTP Archive Primary Source Acquisition

## Context and Problem Statement

Installing a parser needs the files of one revision, not a repository. Fetching them
with Git makes every user install another tool and spends time on protocol
round-trips and metadata that is never used. Yet parsers can be hosted anywhere, so
no single archive service covers them all.

## Decision

Separate acquiring a source from building it. Acquisition prefers an HTTP archive
where GitHub hosts the parser, and uses `git clone` for other hosts or when the
download fails. Either way it hands over a source directory, possibly a subdirectory
of a monorepo. Later steps depend only on that directory and never on how it was
obtained.

## Consequences

Both paths must be kept working. The archive path also adds unpacking dependencies
and relies on how GitHub names archive URLs and their root directories.

## Considered Options

Using Git alone would leave one path to maintain but slow down the common case and
make Git mandatory. Using archives alone would exclude parsers hosted elsewhere and
leave no recourse when a download fails.

## Related Decisions

- [replace-tree-sitter-cli-with-loader](replace-tree-sitter-cli-with-loader.md): how
  the source is compiled
