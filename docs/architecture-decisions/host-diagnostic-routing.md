# Use the Host Route to Attribute Pushed Diagnostics

**Proposed.**

## Context and Problem Statement

The bridge should accept diagnostics only from the servers selected for
an open document. A parser reload should neither silence those servers
nor let a different server report diagnostics for the document.

Today the receiver tries to detect the language again when a server sends
`publishDiagnostics`. Suppose a client opens `example.lua` as Rust. The
Rust server can report diagnostics before the Rust parser loads. If only
the Lua parser is available, the receiver can follow the file extension,
discard Rust diagnostics and accept Lua diagnostics instead. With neither
parser available, it can mistake the open document for a closed one.

The same gap occurs when a settings reload temporarily removes a parser.
Reparsing cannot recover a discarded push: the server need not repeat it.

## Decision

Use the client's `languageId` to select host language servers. The bridge
resolves configured aliases and selects the servers enabled for that language.
Infer the host language only when the client supplies no specific language
(for example, `plaintext`). A fallback grammar never selects a different
host server. If no server is configured for the declared language, there
is no host contribution.

Keep this route with the open document. Establish it before a server can
respond to `didOpen`. Use it both to admit pushes and to filter stored
contributions when publishing again. Neither reader should run the parser
fallback chain.

Keep the identity stable across parser loads, failures and edits that merely
invalidate the tree. Do not freeze permissions with it. Reconcile the route
when the bridge changes its selection. Disabling `_self` or reassigning a
server must invalidate the old contribution even if the connection survives.
Use the current aggregation policy when publishing. Closing the document
ends the route; reopening the same URI starts a new one.

## Consequences

A parser reload cannot silently transfer ownership to a different server.
The bridge now has to expose a consistent view of the document lifetime,
routing language and eligible servers. A push checked against a superseded
route must not be committed to its replacement. This does not let us tell
two unversioned messages apart on the same connection after a reopen.

## Considered Options

- **Wait for parsing.** A push-only server can report before a parser exists,
  and parsing might never succeed.
- **Remember retiring parsers.** This narrows the reload gap but does not
  handle the first open. It also leaves two places deciding who owns a file.
- **Cache the initial server list.** This handles parser churn but ignores
  genuine changes in configuration.

## More Information

See the [current diagnostic forwarding rules](../specs/push-propagation-diagnostic-forwarding.md).

### Related Decisions

- [Host Document Bridge](host-document-bridge.md) makes `_self` an explicit choice.
- [Parse-Decoupled Document Lifecycle](parse-decoupled-document-lifecycle.md) lets host work start before parsing.
- [Language Detection Fallback Chain](language-detection-fallback-chain.md) separates bridge identity from grammar selection.
