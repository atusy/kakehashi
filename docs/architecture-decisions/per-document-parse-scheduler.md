# Per-Document Parse Scheduler

## Context and Problem Statement

When parsing is part of handling a message, a burst of edits pays for a parse per
keystroke, and a compiler that hangs while installing a parser blocks everything
behind it, even the close. If several places can also store a parse result, a late
one can bring back a closed document.

## Decision

Give each document a scheduler that owns its parsing, separate from
message handling. It runs one parse at a time and combines the edits that arrive
meanwhile into the next. It accepts a result only for the document lifetime it was
computed for, and each opening starts a new lifetime, so late work cannot affect a
closed or reopened document.

The scheduler does not own the text or serve reads. Text stays in the shared
store, and readers use the published snapshot, so they neither queue behind a
parse nor start their own. An actor owning the text would order edits by design,
but would add a mailbox and a lifecycle that readers bypass anyway. If it also
answered reads, they would wait behind parses.

Parser installation outlives any one document and is shared between them, so
closing one does not cancel it for the others. Compilation runs in a process group
that can be killed, because a timeout alone would stop the waiting but leave the
compiler running. Moving only installation out of message handling would still let
ordinary parses block it.

## Consequences

Scheduling and cancellation become explicit code to maintain, and work that
depends on a parse must check that its result still applies. Under constant
typing, the parse can trail the text until the typing stops.

## More Information

See the [specification](../specs/parse-snapshot-architecture.md).

### Related Decisions

- [parse-snapshot-architecture](parse-snapshot-architecture.md)
- [parse-decoupled-document-lifecycle](parse-decoupled-document-lifecycle.md)
- [replace-tree-sitter-cli-with-loader](replace-tree-sitter-cli-with-loader.md)
