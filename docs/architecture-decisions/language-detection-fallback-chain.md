# Language Detection Fallback Chain

## Context and Problem Statement

A block can have a language server even when its parser is missing. If the
bridge used the first language we could parse, installing a grammar could
silently change both the block's virtual URI and its server mid-session.

## Decision

Resolve two questions independently. The bridge needs a stable language
identity derived from the document and configuration. Parsing needs a usable
grammar and can try other hints if the preferred parser is unavailable.
Neither a failed lookup nor a later installation should reroute the block.

## Consequences

The two answers can differ, and the same file can parse differently on two
machines. That is preferable to changing the identity of an open document
as a side effect of installing a parser.

## More Information

See [Language lookup order](../specs/language-detection-fallback-chain.md).

### Related Decisions

- [base-language-inheritance](base-language-inheritance.md): what a `base` is
- [language-server-bridge](language-server-bridge.md): how a region's language selects
  servers
