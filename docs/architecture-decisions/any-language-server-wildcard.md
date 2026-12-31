# Any-Language Server Wildcard

Let language-independent servers declare a wildcard capability. Grammar
checkers and typo linters can then see injected languages that are not even
known until the document opens.

Keep capability separate from consent and selection. A wildcard must neither
opt a host document into bridging nor override a language exclusion. Use an
explicit marker: omission already means inheritance, and treating an empty
list as universal could expose every document when the last entry is removed.

Open matching regions eagerly so servers that only push diagnostics can do
their work without waiting for a request. This can mean hundreds of virtual
documents for one host. Close them when the user disables the language.

The [specification](../specs/any-language-server-wildcard.md) covers changes to open
documents, and the [user guide](../README.md) covers the bridge settings.

## Related Decisions

- [language-server-bridge](language-server-bridge.md): how servers are selected
- [host-document-bridge](host-document-bridge.md): consent for host documents
- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md): `"*"` in
  `priorities`
