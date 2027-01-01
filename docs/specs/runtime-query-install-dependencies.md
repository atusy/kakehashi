# Runtime Query Install Dependencies

How LSP auto-install repairs missing query parents. See
[Query modelines](../README.md#query-modelines) for which files are read and
which parents are downloaded, and the
[decision record](../architecture-decisions/runtime-query-install-dependencies.md)
for the reasons.

## What is repaired

A language is checked if auto-install is enabled for it and the parser in use is
the one installed in the data directory. A language whose `queries` setting is
present, even as an empty list, is not checked, because the loader does not read
the search paths for it.

A repair installs under the name of the language that was checked. A `base`
setting does not redirect it, so a base language has to be installed or repaired
under its own name.

## When it is checked

- A host language is checked each time a document is opened.
- An injected language is checked when a document is first processed.
- After a reload, each language is checked once more. A settings change or a
  successful installation causes a reload. Ordinary edits do not repeat the check.
- After a failed repair, the language is not checked again until the next reload,
  even if another document is opened.
- If another install or uninstall holds a language of the chain, nothing is
  concluded, and a later pass checks again.

Editing an overlay triggers neither a check nor an installation.

## Concurrent requests

Requests for the same language share one installation if their search paths are
the same. A request with different search paths waits, and then evaluates its own
dependencies. An installation keeps the search paths it started with, even if
the settings change meanwhile.

## Symbolic links

Links are judged by what they resolve to at the time of the check:

- A query file on a search path that resolves into the managed directory of the
  same language is the managed copy, not a second source.
- Any other readable file is a runtime source, including one that resolves to
  the managed file of another language.

Links whose meaning the installation itself changes are not supported. Examples
are a managed directory that is a link into a search path, and a runtime link to
a managed file that the same installation is about to create. Such layouts may
need another attempt, or the link removed.
