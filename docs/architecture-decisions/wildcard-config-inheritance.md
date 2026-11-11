# Wildcard Config Inheritance

## Context and Problem Statement

Languages, servers, and methods often share most of their settings. Configuration
layers cannot remove that repetition, because they combine sources rather than
entries within a map. Filling in shared defaults inside each layer would cause
another problem: a default from a higher layer would look like a specific choice and
override a real one below it.

## Decision

Keep shared defaults as a separate `_` entry until all layers are merged, and only
then let other entries inherit from it field by field. A specific value therefore
wins over a default, whichever layer either came from.

Inheritance must stop where a default would change meaning:

- Bridging a host document requires explicit consent, so `bridge._self.enabled` does
  not inherit from a default meant for injections.
- `aggregation._` names language servers, not routing providers. If
  `kakehashi/bridge/routing` inherited it, existing lists would silently exclude
  every provider. Ordering providers by that key is still only a proposal.

While it is experimental, `kakehashi/virtualDocument/prepare` reads its own
entry or nothing in the same way (virtual-document-prepare-protocol), for the
opposite hazard: the shipped `aggregation."_"` entry says
`priorities = ["*"]`, and inheriting it would make every server bridged for a
language a prepare candidate, behind whose handshake the language's documents
are held. Its `priorities` default to `[]` for the same reason.

## Consequences

Users must follow inheritance both across layers and within a map to predict a value.
The name `_` is also no longer available for a language or server, and a deliberate
restriction in `aggregation._` does not reach routing.

## More Information

See the [specification](../specs/configuration-merging-strategy.md) and
the [user guide](../README.md).

### Related Decisions

- [configuration-merging-strategy](configuration-merging-strategy.md): merging layers
- [base-language-inheritance](base-language-inheritance.md): the `base` chain
- [host-document-bridge](host-document-bridge.md): why host bridging is opt-in
- [bridge-routing-protocol](bridge-routing-protocol.md): routing providers
