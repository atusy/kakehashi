# Language Detection Fallback Chain

## Context and Problem Statement

Installing a parser should not change an embedded block's virtual URI or
which server handles it. For a host document, a missing parser should not
override the language the client declared.

A block can have a language server even when its parser is missing. If the
bridge used the first language it could parse, installing a grammar could
silently change both the block's virtual URI and its server mid-session.

For example, a client opens `example.lua` as Rust. If the Rust parser is
not installed, the current fallback chain can pick Lua from the extension.
The same document can then be parsed as Rust on one machine and as Lua on
another, even though both clients declared Rust.

## Decision

Resolve two questions independently. The bridge needs a stable language
identity derived from the document and configuration. Parsing an embedded
region can try other hints if the preferred grammar is unavailable. Neither
a failed lookup nor a later installation should reroute the block.

**Proposed for host documents:** Match the client's declared language to a
parser before checking whether that parser is ready. Count configured and
local parsers as well as known installable parsers. If Rust matches but is
not installed, leave the document unparsed until Rust is available. Do not
parse it as Lua just because a Lua parser is ready.

Try the filename or first line only if no parser matches the declaration
or the client gives no specific language. For example, a custom language
with no known parser can still use a grammar inferred from the filename.
That grammar must not change the host servers. If the catalog cannot be
checked, the match is unknown, not absent.

## Consequences

The two answers can differ, and the same file can parse differently on two
machines. That is preferable to changing the identity of an open document
as a side effect of installing a parser.

Under the proposal, a host may temporarily lack syntax features even when
another parser is installed. Server selection need not wait for a catalog
lookup or a parser download.

## More Information

For current behavior, see [Language lookup order](../specs/language-detection-fallback-chain.md).

### Related Decisions

- [base-language-inheritance](base-language-inheritance.md): what a `base` is
- [language-server-bridge](language-server-bridge.md): how a region's language selects
  servers
- [Host Diagnostic Routing](host-diagnostic-routing.md) proposes using the host route for pushed diagnostics.
