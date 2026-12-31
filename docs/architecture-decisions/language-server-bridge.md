# Language Server Bridge

kakehashi is a language server to the editor and a client to other language servers. It
gives them embedded code as documents and translates positions in both directions.

Editors attach servers to files, so a Rust block in Markdown gets no type-aware
features. kakehashi already knows where such regions are and what language they
contain.

- Only configured commands run, and without a shell. Opening a document must never
  decide which programs start, which rules out detecting servers automatically.
- Servers are configured by name, apart from languages, because one server can cover
  several languages and one language can use several servers.
- Connections are shared and started when a region is found. Startup can take seconds,
  and waiting for the first request would put that delay where the user notices it.
- A server is ready once the LSP handshake completes. Nothing in the protocol reliably
  announces the end of indexing, and many servers send neither diagnostics nor progress
  for valid code.
- A failing server costs only its own answers. Waits are bounded, crashed servers are
  started again, and native features keep working.
- kakehashi knows nothing about particular servers. Project setup goes through their own
  options, such as `linkedProjects` for `rust-analyzer`.

The cost is that some servers run without ever being asked, and a request during indexing can come back
empty. Servers that need a project are of little use until the user configures one.
Problems are harder to trace through two servers.

For usage, see the [configuration guide](../README.md) and
[Language Features](../language-features.md).

## Related Decisions

- [language-server-bridge-virtual-document-model](language-server-bridge-virtual-document-model.md)
- [language-server-bridge-request-strategies](language-server-bridge-request-strategies.md)
- [host-document-bridge](host-document-bridge.md)
- [ls-bridge-server-pool-coordination](ls-bridge-server-pool-coordination.md)
