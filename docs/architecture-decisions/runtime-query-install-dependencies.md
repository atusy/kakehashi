# Runtime Query Install Dependencies

Make LSP auto-install follow the `inherits` modelines of all query files that the
loader reads, including the user's overlays, and install every parent they name.

The loader searches every configured path, but auto-install only looked at the data
directory. An installation could succeed and still leave a query that does not load,
because a parent named by an overlay was missing
([#1059](https://github.com/atusy/kakehashi/issues/1059)).

## Constraints

- External files belong to the user. They supply only dependency names, never download
  URLs, and are never overwritten.
- Parents are collected per language, over highlights and injections together, and
  installed even if a search path has a copy, since that copy may lack query kinds. A
  search path may stand in only for a parent that upstream does not publish, and only
  with a base highlights query. An overlay alone lacks the patterns it extends.
- An installation is complete only if these parents are present. Judging it by the data
  directory alone would skip the repair.
- Only a 404 means that upstream has no such file. Any other failure fails the
  installation. Otherwise the language would count as complete and never be repaired.
- A failed dependency leaves the requested language's parser and queries untouched.
- `kakehashi language install` considers only the data directory, because it does not
  read the configuration.

## Trade-offs

User files can now trigger downloads, although users can turn off auto-install. The
union may fetch more than one query kind needs, and may fail offline over a parent
that is not strictly required. Leaving external parents to the user would avoid this,
but keep the installer and the loader in disagreement.

Tracking completeness per query kind would be more precise, but staging and the checks
before publication would have to change with it. That remains an open design question
([#1060](https://github.com/atusy/kakehashi/issues/1060)).

The [specification](../specs/runtime-query-install-dependencies.md) covers when repairs
run, and the [user guide](../README.md) covers query modelines.
