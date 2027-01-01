# Language Server Bridge

## Context and Problem Statement

Editors attach language servers to files. A Rust block in a Markdown file
therefore gets no type-aware features, although a capable server may be
installed. The editor does not know the block exists, and the server cannot read
Markdown.

## Decision

Put kakehashi between the editor and the language servers. It acts as a server
to the editor and a client to other language servers. It already knows where
embedded regions are and what language they contain, so it can present regions
as documents and translate positions in both directions. Neither side needs to
understand injections.

kakehashi owns the regions, the translation, and the connections. Language
knowledge stays in the servers, and project setup stays in their own options.
Servers are configured independently of languages, because one server can cover
several languages and one language can use several servers.

Two constraints follow from this position. Opening a document must never decide
which programs run, so start only configured commands, without a shell.
A downstream failure must also stay contained: it may cost that server's
answers, but not kakehashi's native features.

Keep transport independent of recovery and aggregation. A single connection
must preserve ordering, cancellation and bounded shutdown on its own. A broken
configuration should not turn editor requests into unbounded restarts, but
changing the recovery policy should not change how answers are combined.

## Consequences

The cost is an extra process boundary. Problems are harder to trace through two
servers, and servers that need a project remain of little use until the user
configures one.

## More Information

See the [configuration guide](../README.md) and
[Language Features](../language-features.md).

### Related Decisions

- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
- [language-server-bridge-request-strategies](language-server-bridge-request-strategies.md)
- [host-document-bridge](host-document-bridge.md)
- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
