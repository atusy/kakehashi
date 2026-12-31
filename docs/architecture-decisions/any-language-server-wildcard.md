# Any-Language Server Wildcard

Grammar checkers and typo linters work on any language, but a server that must list
its languages cannot cover injected ones that are unknown until a document opens.
Simply matching such a server to everything would expose documents that the user
never agreed to share.

Keep three kinds of knowledge apart. The server's entry says what it can handle,
and only there does the wildcard apply. The host language's settings say whether
its document may be bridged and which languages are excluded. Server selection then
works within those limits. A wildcard therefore widens capability without granting
consent.

The wildcard must be explicit. Omission already means inheritance, and if an empty
list meant "everything", removing its last entry would silently expose every
document.

Virtual documents follow the matching regions rather than requests, because a
server that only pushes diagnostics would otherwise never see them. The cost is
potentially hundreds of open virtual documents for one host.

See the [specification](../specs/any-language-server-wildcard.md) and
the [user guide](../README.md).

## Related Decisions

- [language-server-bridge](language-server-bridge.md): how servers are selected
- [host-document-bridge](host-document-bridge.md): consent for host documents
- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md): `"*"` in
  `priorities`
