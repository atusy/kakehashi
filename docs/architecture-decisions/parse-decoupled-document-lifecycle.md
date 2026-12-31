# Parse-Decoupled Document Lifecycle

Gate each feature only on what it needs. Requests to the host document's own
language servers need its text and language name, so they work as soon as the
document is open. Requests inside embedded regions, and native features such as
highlighting, also need a tree.

Language servers used to be attached only after the parser was installed, the
document parsed, and its injections processed, although attachment uses none of
those results. Markdown files with many code blocks waited 120–310 ms, and a hung
parser installation blocked host features indefinitely. Edits had the same
problem, because their text was stored only after the parse.

Host work therefore starts when the document is registered, and an edit is stored
before its parse is scheduled. Two constraints follow:

- **An open document does not imply a tree.** Code reached from the host
  attachment must not assume that a parse has happened or will ever succeed.
- **A server must see a document opened before it sees it changed.** One place
  decides, per document and connection, whether to send an open or a change, and
  queues the message in the same step. Attaching earlier then cannot reorder them.

This could have waited for per-document-parse-scheduler, but it is small,
independent, and has the greater effect for users.

## Trade-offs

Host and parse work now run concurrently, so every handler change has to consider
their order. Message order is guaranteed, but not that a delayed task sends the
newest text. Features that need a tree do not become faster; the
[snapshot freshness specification](../specs/parse-snapshot-architecture.md)
describes how they wait.

## Related Decisions

- [per-document-parse-scheduler](per-document-parse-scheduler.md)
- [host-document-bridge](host-document-bridge.md)
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
