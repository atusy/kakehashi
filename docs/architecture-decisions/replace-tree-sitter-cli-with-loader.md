# Replace tree-sitter-cli with Loader

Compile parsers with the `tree-sitter-loader` library, so that users need a C compiler
but neither `tree-sitter-cli` nor a Rust toolchain.

The CLI was typically installed with `cargo install`, which is a lot to ask of someone
who only wants an LSP server. The library is maintained by the tree-sitter project,
handles headers, external scanners, and platform flags, and reports structured errors
instead of output to parse.

It exposes neither the compiler process nor a timeout. Compilation therefore has to
run where kakehashi can end it together with the compiler, so that a hung compile
cannot block an installation forever.

The library also brings in highlighting and tags dependencies that kakehashi does not
use. Calling the C compiler directly would avoid them, but kakehashi would have to
keep up with tree-sitter's headers, scanners, and platform flags itself.

## Related Decisions

- [http-archive-primary-source-acquisition](http-archive-primary-source-acquisition.md):
  how the source is acquired
- [per-document-parse-scheduler](per-document-parse-scheduler.md): why installations
  need a deadline
