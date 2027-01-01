# Startup Configuration Validation

## Context and Problem Statement

A clean CLI report can be misleading if a broken configuration silently
made the tool use defaults ([#731](https://github.com/atusy/kakehashi/issues/731)).
But refusing to initialize can leave an editor without a server for the
whole session.

## Decision

Separate detecting configuration failures from deciding whether to proceed.
The loader should report what failed, checking each file from the same read
that supplies its settings and checking cross-field constraints after merging.
The frontend can then decide whether a partial configuration is useful.

## Consequences

This keeps unattended runs from presenting unreliable results while allowing
an editor to report the problem and remain available. The cost is that the
same error has different consequences depending on how kakehashi starts.

## More Information

See [Startup failures](../specs/configuration-merging-strategy.md#startup-failures) and
the [user guide](../README.md).

### Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md): how the loaded
  files are combined
