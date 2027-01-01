# Parse-Decoupled Document Lifecycle

## Context and Problem Statement

Attaching the host document's language servers only after its parser is installed
and its injections are processed makes them wait for results they never use. A
slow parse delays every host feature, and a hung parser installation blocks them
indefinitely. Edits suffer in the same way if their text is stored only after the
parse.

## Decision

Give the document's text and language name a lifecycle independent of the tree.
Registering a document is enough to start host work, and an edit is stored before
its parse is scheduled. Only features that read the tree, such as highlighting
and requests inside embedded regions, depend on parsing.

Host and parse work now run concurrently, so finishing one no longer orders the
other. A server must still see a document opened before it sees it changed. A
single owner per document and connection therefore decides whether to send an open
or a change, and queues the message in the same step. Separate checks and sends
could be reordered by a concurrent edit.

## Consequences

An open document does not imply a tree. Code reached from host attachment must
not assume that a parse has happened or will ever succeed.

Ordering opens and changes does not guarantee that a delayed task sends the
newest text. Every change to a handler now has to consider both paths. Features
that need a tree do not become faster.

## More Information

See the [specification](../specs/parse-snapshot-architecture.md).

### Related Decisions

- [per-document-parse-scheduler](per-document-parse-scheduler.md)
- [host-document-bridge](host-document-bridge.md)
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
