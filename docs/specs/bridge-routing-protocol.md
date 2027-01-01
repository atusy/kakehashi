# Bridge Routing Protocol Specification

**Availability**: partially implemented. The first sections describe current
behavior; [Proposed behavior](#proposed-behavior) lists what is missing. For the
rationale, see the
[bridge-routing-protocol decision](../architecture-decisions/bridge-routing-protocol.md).

`kakehashi/bridge/routing` is a request from kakehashi to a downstream language
server, sent before a document is opened downstream. It does not need the
experimental opt-in.

## Negotiation

- kakehashi always announces
  `initialize.params.capabilities.experimental.kakehashi.bridgeRouting: true` to
  downstream servers.
- A server opts in with
  `capabilities.experimental.kakehashi.bridgeRouting: true` in its initialize
  result. Other servers are never asked.
- If a server answers `MethodNotFound` (`-32601`), kakehashi stops asking on that
  connection.

## Request

```typescript
type RoutingParams = {
  textDocument: {
    uri: string;         // as the downstream server sees it
    languageId: string;
    host?: { uri: string; languageId: string }; // only for injections
  };
  // the servers this decision is about
  languageServers: Record<string, {
    languages: string[];
    workspaceMarkers: (string | string[])[];
    preferSharedInstance: boolean;
  }>;
};
```

An injection's `uri` is virtual: treat it as an opaque identifier and use `host`
for decisions based on paths. `languageServers` lists the servers that can be
started and handle the document's language, with inherited configuration resolved.

## Answer

```typescript
type RoutingResult = null | {
  routing: Record<string, {
    enabled?: boolean;
    workspaceFolders?: string[] | null; // folder URIs
  }>;
};
```

| Answer for a server | Effect |
|---|---|
| no entry, or `enabled` absent or `true` | kakehashi decides as usual |
| `enabled: false` | the document is not opened on this server |
| `workspaceFolders` absent or `null` | kakehashi chooses the root as usual |
| `workspaceFolders: []` | the document uses the server's shared connection; if that has to be started, it starts without a root |
| `workspaceFolders: ["file:///…", …]` | on a shared connection that supports folder changes, the folders are added to it |

Entries for unknown servers are ignored. A `null` or malformed result and an error
all mean "no opinion".

This keeps a document away from `tsgo` and leaves all other servers alone:

```json
{ "routing": { "tsgo": { "enabled": false } } }
```

## Current behavior

- Host documents (with `bridge._self` enabled) and virtual documents are decided
  separately.
- Only servers listed in `languageServers` for the document can act as providers.
  They are started, or awaited, with their ordinary root first, so
  `enabled: false` prevents the open but not the start.
- Providers are asked one at a time as they become ready. The first valid answer
  other than `null` decides for all servers, even if its `routing` is empty.
- Each request times out after 3 seconds and is then cancelled. The decision also
  waits for every listed server to become ready or fail.
- Added folders come on top of the ordinary root. They have no effect on per-root
  connections. Text that is not a URI is skipped, but folders are otherwise not
  checked.
- A decision is kept until the document closes. It is made again when the host
  document's language changes, or when a server without a recorded decision becomes
  a candidate.
- Re-opening a document after a server restart also asks if no decision was
  recorded. For an injection, `languageServers` then lists only the server being
  restored.

`forceStart` is available for starting a server without a document; see
[`languageServers`](../README.md#languageservers).

## Proposed behavior

Unless noted, none of the following is implemented yet.

**Providers**

- Any configured server can be a provider, so a policy server needs no document
  language:

  ```toml
  [languageServers.policy-server]
  cmd = ["my-policy-server"]
  languages = []     # never receives documents
  forceStart = true  # nothing else would start it
  ```

- Providers are asked concurrently, in the order given by `priorities`. `"*"`
  stands for all others, whichever answers first. `[]` turns routing off for the
  language. Host documents use the entry under `bridge._self`.

  ```toml
  [languages._.bridge._.aggregation."kakehashi/bridge/routing"]
  priorities = ["policy-server", "*"]
  ```

  Configuration already accepts this key, without inheriting from
  `aggregation."_"`, but it has no effect on routing yet. Aggregation fields other
  than `priorities` will not apply to it.
- The highest-priority answer with at least one usable entry decides. An entry is
  usable if it sets `enabled`, or if it has valid, non-`null` `workspaceFolders`.
  An answer with more entries than the request's `languageServers` is discarded.
- A provider that is still initializing is awaited only if it is known to support
  routing, is named in `priorities`, or has `forceStart`.
- One deadline of a few seconds covers the whole decision. When it expires, the
  answers received so far are used.
- Re-opening documents after a server restart never asks.

**Folders**

- On a per-root connection, the first folder replaces the root. The others are
  ignored with a warning.
- Each folder that is used must be a `file:` URI of an existing directory, at or
  below a client workspace folder or the root kakehashi would have chosen. Symlinks
  are resolved before comparing. An entry with an invalid folder or too many folders
  is dropped with a warning.

**Interaction with other features**

- Slots stopped through the proposed
  [client control protocol](bridge-client-control-protocol.md) stay stopped,
  whatever the answer says.
- Decisions and their effect on each server are logged.
