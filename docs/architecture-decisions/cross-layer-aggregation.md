# Cross-Layer Result Aggregation

Results are combined in two independent stages: first among the servers of one
bridge target, then across the layers `virt` (injection servers), `host` (the host
language's servers), and `native` (Tree-sitter). The second stage is configured per
method under `languages.<lang>.layers.aggregation`.

Server names are chosen by users, while layers are a closed set. Keeping them in
separate fields avoids name collisions and turns a misspelled layer into a
configuration error. Reserved names such as `_self` in a server list, or tagged
entries such as `host:marksman`, would mix the two and put dispatch policy into the
configuration of one target.

- Layer `priorities` is an ordered allowlist, like its server counterpart: unlisted
  layers do not take part, and `[]` turns the method off. An implicit fallback would
  make a layer impossible to leave out.
- The default order is `virt`, `host`, `native`, innermost first. Listing `host`
  does not enable it; `bridge._self.enabled` remains the only opt-in.
- `preferred` follows priority, not arrival. Layers are asked concurrently, but a
  lower one wins only once the higher ones have come up empty.
- Diagnostics, code actions, and formatting default to `concatenated` across layers,
  which complement each other. For formatting, the host formatter runs on the text
  the regions produced. Within one target, formatters compete, so `preferred` stays
  the default there.
- Among nested injections, the deepest wins; this is not configurable.

Pushed diagnostics answer no request and are not ranked. Semantic tokens stay
outside this mechanism.

Asking concurrently limits latency but loads servers whose answers may go unused.
Promoting one layer means restating the others. Injection languages cannot be ranked
individually against the host; if that need is proven, it belongs on
`bridge.<language>`, not in `priorities`.

See the [configuration guide](../README.md) for usage.

## Related Decisions

- [aggregation-priorities-wildcard](aggregation-priorities-wildcard.md)
- [host-document-bridge](host-document-bridge.md)
- [concatenated-formatting-pipeline](concatenated-formatting-pipeline.md)
