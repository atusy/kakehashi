# Per-Document Parse Scheduler

Give each document a scheduler that parses its latest text apart from message
handling, while the text itself stays in the shared store. No parse, installation, or
compiler may hold up a document's messages.

Parsing used to be part of handling each message. A burst of edits paid for a parse
per keystroke, about 50 ms each in Markdown with 500 blocks. A compiler that hung
while installing a parser blocked everything after it, including the close. Several
places could also store a parse result, so a late one could bring back a closed
document.

- **One parse runs per document at a time.** Edits that arrive meanwhile are combined
  into one following parse. Incremental parsing is an optimization that correctness
  does not depend on.
- **Results are accepted only for the document lifetime they were computed for.** Each
  opening starts a new lifetime, so late work cannot affect a closed or reopened
  document.
- **Reads bypass the scheduler** and use the published snapshot. They must neither
  queue behind parses nor start their own.
- **Installation is shared between documents.** Closing one does not cancel it for the
  others.
- **The compile step runs in a process group that is killed at its deadline.** A
  timeout alone would stop the waiting, but leave the compiler running.

## Alternatives

Moving only the installation to a task, or only adding a deadline, would leave
ordinary parses blocking messages. An actor that owns the text would order edits by
design, but readers bypass it, and it adds an unbounded mailbox and a lifecycle of its
own. If it also answered reads, they would wait behind parses.

## Trade-offs

Scheduling and cancellation become explicit code to maintain, and work that depends on
a parse has to check that its result still applies. Under constant typing, the parse
can trail the text for as long as the typing continues. The
[snapshot freshness specification](../specs/parse-snapshot-architecture.md) describes
what requests see meanwhile.

## Related Decisions

- [parse-snapshot-architecture](parse-snapshot-architecture.md)
- [parse-decoupled-document-lifecycle](parse-decoupled-document-lifecycle.md)
- [replace-tree-sitter-cli-with-loader](replace-tree-sitter-cli-with-loader.md)
