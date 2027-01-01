# Runtime Query Install Dependencies

## Context and Problem Statement

The query loader and the auto-installer disagreed about what makes up a language's
queries. The loader read every configured search path, while the installer looked
only at the data directory. An installation could therefore succeed even though a
parent named by a user's overlay was missing and the query could not load.

## Decision

For highlights and injections, derive auto-install dependencies from the same
files the loader reads ([#1059](https://github.com/atusy/kakehashi/issues/1059)).
The installer follows their `inherits` modelines, and an installation counts as
complete only when the parents they name are available.

This gives user files influence over installation, so the boundary is strict: they
supply dependency names, never download URLs, and are never overwritten. A failed
dependency leaves the requested language's existing parser and queries untouched. An
uncertain download failure must not be recorded as a missing upstream file, or the
language would look complete and never be repaired.

## Consequences

Dependencies are combined across query kinds, so an installation may fetch, or fail
over, a parent that one kind does not need. Tracking completeness per kind would be
more precise but would also change staging and publication. That remains open
([#1060](https://github.com/atusy/kakehashi/issues/1060)).

## Considered Options

Leaving external parents to the user would keep user files from triggering
downloads, but preserve the disagreement.

## More Information

See the [specification](../specs/runtime-query-install-dependencies.md) and
the [user guide](../README.md).
