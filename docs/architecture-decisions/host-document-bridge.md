# Host Document Bridge

The reserved key `_self` in a language's `bridge` map makes the host document a bridge
target of its own. Servers such as `marksman` then receive the real document, with its
real URI and positions, and one connection can serve both hosts and injections. Every
bridged method is covered except semantic tokens, which are native only.

Host bridging is off until `bridge._self.enabled = true`. `languageServers` says what a
server can handle; `languages.*.bridge` says whether it is used. Configuring a server
is therefore not consent, and existing setups keep working as before.

Using the `bridge` map keeps the structure and inheritance of other targets, which a
separate `host_bridge` field would duplicate. Role flags on servers would mix
capability with per-language policy.

## `enabled` does not inherit

`_self.enabled` never inherits from `_`, and a missing value means off. `_` enables
injections by default, so inheriting it would turn on host bridging for every
language, including for servers that accept any language. `_self.aggregation` inherits
as usual. Any later field under `_self` should inherit too, unless the default for
injections would be wrong for a host.

## Consistency

A result completed later is used only while the document, and where it matters the
server process, are still the ones it was made for. A save is never announced for
older text: a virtual document whose saved text cannot be sent in time misses that
`didSave`, because holding back later edits would answer requests for the wrong text.
`willSaveWaitUntil` is limited to host servers; for regions it is not implemented.
Details are in the [specification](../specs/host-document-bridge.md).

## Trade-offs

Forgetting `enabled = true` produces neither results nor an error. If the editor also
runs the same server directly, it is used twice, which kakehashi does not detect.
Documents are synchronized as full text; forwarding incremental changes remains an
option if that proves too slow.

## Related Decisions

- [language-server-bridge](language-server-bridge.md)
- [cross-layer-aggregation](cross-layer-aggregation.md)
- [wildcard-config-inheritance](wildcard-config-inheritance.md)
