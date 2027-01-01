# Replace tree-sitter-cli with Loader

## Context and Problem Statement

Compiling parsers through `tree-sitter-cli` made users install a developer tool,
typically with a Rust toolchain, just to use an LSP server. It also left kakehashi
to interpret failures from command output.

## Decision

Depend on the `tree-sitter-loader` library instead. Knowledge of headers, external
scanners, and platform flags stays with the tree-sitter project, while kakehashi
receives structured errors. Users need only a C compiler.

The library does not expose the compiler process or offer a timeout, so a hung
compile could block an installation forever. kakehashi must therefore own the
lifetime of the compilation: it runs behind a boundary where kakehashi can end both
the library call and the compiler it started.

## Consequences

Delegating the build conventions to the loader costs an extra isolation boundary
and brings in highlighting and tags dependencies that kakehashi does not use.

## Considered Options

Calling the C compiler directly would let kakehashi stop it without the extra
boundary, but kakehashi would have to track tree-sitter's build conventions
itself.

## Related Decisions

- [http-archive-primary-source-acquisition](http-archive-primary-source-acquisition.md):
  how the source is acquired
- [per-document-parse-scheduler](per-document-parse-scheduler.md): why installations
  need a deadline
