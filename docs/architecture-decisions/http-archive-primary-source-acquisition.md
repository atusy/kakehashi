# HTTP Archive Primary Source Acquisition

Download parser sources as an HTTP archive where GitHub hosts them, and fall back to
`git clone` for other hosts and failed downloads.

Installing a parser needs only the files of one revision. Git adds a tool that users
must have, protocol round-trips, and repository metadata that is never used. GitHub
hosts the vast majority of parsers and serves each revision as an archive at a
predictable URL.

Later steps must not depend on how the source was acquired. They work on a source
directory, which may be a subdirectory of a monorepo.

The cost is two acquisition paths that both have to work, dependencies for unpacking
archives, and reliance on how GitHub names archive URLs and their root directory.
Git alone would keep one path, but require git from everyone and slow down the common
case. Archives alone would exclude parsers hosted elsewhere and leave no alternative
when a download fails.

## Related Decisions

- [replace-tree-sitter-cli-with-loader](replace-tree-sitter-cli-with-loader.md): how
  the source is compiled
