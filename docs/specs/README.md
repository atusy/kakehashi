# Behavior and protocols

Start with [configuration](../README.md#configuration) or [editor features](../language-features.md).
These notes cover details that do not fit those guides. They describe behavior,
not commitments to keep it unchanged. Proposals are not available features.
For the design rationale, follow the link in each note to its decision record.

## Configuration and installation

- [Merging configuration layers](configuration-merging-strategy.md)
- [Language detection and fallback](language-detection-fallback-chain.md)
- [Installing inherited queries](runtime-query-install-dependencies.md)
- [Servers that match every language](any-language-server-wildcard.md)
- [Wildcard priority and result ordering](aggregation-priorities-wildcard.md)

## Parsing and syntax queries

- [Snapshot freshness while editing](parse-snapshot-architecture.md)
- [Node lookup and navigation](node-reference-protocol.md)
- [Node identity across edits](lazy-node-identity-tracking.md)
- [Capture requests and deltas](captures-protocol.md)
- [Bindings queries and name resolution](lexical-name-resolution.md)
- [Overlapping semantic tokens](semantic-token-overlap-resolution.md)

## Language server bridge

- [Client control (proposal)](bridge-client-control-protocol.md)
- [Peer requests (experimental)](bridge-peer-protocol.md)
- [Routing providers (partially implemented)](bridge-routing-protocol.md)
- [Preparing virtual documents (experimental)](virtual-document-prepare-protocol.md)
- [Host documents and save events](host-document-bridge.md)
- [Position mapping and edits](language-server-bridge-request-strategies.md)
- [Formatting with several servers](concatenated-formatting-pipeline.md)
- [Command routing](execute-command-routing-token.md)
- [Settings updates](downstream-settings-propagation.md)
- [Diagnostic forwarding](push-propagation-diagnostic-forwarding.md)
- [Client-requested progress](ls-bridge-client-progress.md)
- [Server-initiated progress and disconnects](ls-bridge-progress-disconnect-cleanup.md)
- [Message ordering](ls-bridge-message-ordering.md)
- [Connection pooling](ls-bridge-server-pool-coordination.md)
- [Timeouts](ls-bridge-timeout-hierarchy.md)
- [Shutdown](ls-bridge-graceful-shutdown.md)
