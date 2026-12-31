# Startup Configuration Validation

When a configuration file is unusable at startup, stop `format` and `diagnose` before
they produce output, but let the LSP server show the failure and start with the files
that did load.

Broken files could be ignored with at most a log entry, so kakehashi silently ran on
defaults ([#731](https://github.com/atusy/kakehashi/issues/731)). The CLI often runs
unattended, where a clean result computed on defaults would be believed. In an editor,
a partly configured server is better than none, and most editors do not retry a
rejected `initialize`. Strictness therefore depends on the frontend, not on whether a
file was discovered or named explicitly.

A default location without a file is not an error, but a missing file that was named
explicitly is. Startup reads each file only once, so that the content it judged is the
content that takes effect.

This covers files at startup only. Client settings and updates at runtime keep their
own rules.

## Trade-offs

The same file can stop a CLI run and only cause a message in the editor. A half-edited
project file fails CLI runs until it is fixed, and repairing an explicit file that the
server skipped takes a restart. Tolerating discovered files everywhere would keep
failures hidden, and rejecting every broken file would leave editors without a server.

The [user guide](../README.md) describes which files count as unusable.

## Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md): how the loaded
  files are combined
