# Bridge Peer Protocol

Let a downstream server discover other running downstream connections and send
them requests through kakehashi. The API stays behind the experimental opt-in
until its shape settles; see the
[specification](../specs/bridge-peer-protocol.md).

A meta-server such as tsudoi may inspect a project and choose denols to format
one TypeScript file and `oxfmt --lsp` for another, but both are kakehashi's
private connections. Routing through the editor would require support in every
editor and expose connection and virtual-document details to it.

Only live connections are peers. Discovery starts no server and opens no
document, so it does not become a second routing or spawn policy. Starting
servers on request is rejected for now because discovery cannot supply the
required root, settings, and lifecycle decision. Peers are connection slots,
since a server name is ambiguous when each root has its own connection.

Requests are forwarded untranslated: the caller uses the target's document
identities and coordinates. Methods that control the connection's lifecycle are
refused, as are partial results, which could never reach the caller. Editor-facing
control methods stay unavailable to downstream servers, and peer methods to
editors.

Unlike the pass-through proposed in bridge-client-control-protocol, peer requests
have a deadline and count toward liveness. A per-caller limit bounds work left by
silent targets. Cancellation must reach the matching inner request even while it
is being sent. A stalled write may fail the target only after the write itself
has had a full deadline; counting queue time would kill busy but healthy
connections.

## Trade-offs

Every configured server can reach every other running one, so users must trust
them all. A caller can desynchronize a target, and a stalled peer write can fail
the connection for the editor too. Dormant servers cannot be selected.

## Related Decisions

- [bridge-client-control-protocol](bridge-client-control-protocol.md)
- [bridge-routing-protocol](bridge-routing-protocol.md)
- [ls-bridge-message-ordering](ls-bridge-message-ordering.md)
- [ls-bridge-timeout-hierarchy](ls-bridge-timeout-hierarchy.md)
