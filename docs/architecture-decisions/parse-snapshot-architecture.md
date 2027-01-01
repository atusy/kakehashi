# Parse Snapshot Architecture

## Context and Problem Statement

An edit must not wait for parsing, but a feature must never combine the current
text with a tree built from different text. A slow parse used to delay unrelated
requests and even prevent timers from firing.

## Decision

Treat the document as versioned input and the parse as a derived, immutable
snapshot.

### 1. The document holds inputs only

Apply edits in arrival order to the text and advance its version. Keep the
language and an identity for this open lifetime with the inputs. Derive the
next parse from the published snapshot and subsequent edits, rather than
maintaining a second tree that could diverge.

### 2. Parsing publishes a versioned snapshot

Publish the text, tree and regions together. Reject results from a previous
lifetime or older than the published version: a late parse must neither revive
a closed document nor roll one back. At the same version a tree may fill a
missing result. Publish completion even without a tree so readers stop waiting.
Attach late region results only to the snapshot they came from. Follow-up work
must check that publication succeeded and still applies.

### 3. Readers use one current snapshot

Readers never parse on demand. Serving stale highlighting and refreshing it
later put colors in the wrong places: editors applied the answer to the text
on screen. Prefer an omitted answer to a misplaced one.

Let replaceable work such as full highlighting wait asynchronously. Give
deliberate actions such as rename a bounded chance to succeed, but don't make
interactive position queries wait for a slow parse. The [freshness specification](../specs/parse-snapshot-architecture.md)
describes how individual requests behave.

### 4. Tree work shares a bounded compute pool

Reserve capacity for message handling by moving tree work to one bounded pool.
Cancelling superseded work saves resources; publication checks, not cancellation,
guarantee correctness.

## Consequences

A large document can still delay other parses, and clients may not retry
missed requests.

## Related Decisions

- [per-document-parse-scheduler](per-document-parse-scheduler.md)
- [parse-decoupled-document-lifecycle](parse-decoupled-document-lifecycle.md)
- [lazy-node-identity-tracking](lazy-node-identity-tracking.md)
- [injection-token-cache-reuse](injection-token-cache-reuse.md)
