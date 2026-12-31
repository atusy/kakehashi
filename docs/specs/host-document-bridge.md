# Host Document Bridge Specification

**Availability**: implemented, except where marked. For the rationale, see the
[host-document-bridge decision](../architecture-decisions/host-document-bridge.md).
For the configuration, see
[Bridge Configuration](../README.md#bridge-configuration).

A **host** result comes from a server of the document's own language, a **virtual**
result from a server of an embedded block.

## Save events

| Method | Host servers | Virtual documents | Sent to servers that declare |
|---|---|---|---|
| `textDocument/willSave` | yes | yes | `textDocumentSync.willSave` |
| `textDocument/didSave` | yes | yes | `textDocumentSync.save` |
| `textDocument/willSaveWaitUntil` | yes | not implemented | `textDocumentSync.willSaveWaitUntil` |

`willSave` and `didSave` go only to servers that already have the document open. They
never start a server. Host servers get the real URI, virtual documents their virtual
one. The `reason` is passed on unchanged.

`didSave` contains the text if the server's static `save.includeText` is `true`. A
server that registers for `didSave` only dynamically does not get it.

Text that a server lacks is sent before `didSave`:

- **Host**: the server gets the saved text first, unless it already has a later one.
  It gets `didSave` in both cases.
- **Virtual**: if another edit arrives before the saved text could be sent, `didSave`
  is sent only where the server already has exactly the saved text. Otherwise it is
  dropped; the next save is announced as usual. A document at rest is not affected.

`willSaveWaitUntil` uses the first non-empty answer in `priorities` order. After 5
seconds, or on an invalid answer, the document is saved without edits.

The editor sees these capabilities:

| Capability | Advertised |
|---|---|
| `save`, with `includeText: false` | always |
| `willSave` | if a bridge server can run |
| `willSaveWaitUntil` | if a language enables host bridging |

## When results expire

Some results are completed by a second request. kakehashi checks that they still
apply, before it asks the server and again when the reply arrives. Closing and
reopening the document always makes them stale.

| Request | Also stale after | If stale |
|---|---|---|
| `completionItem/resolve` | the block moved or changed its language; an edit while the request was running | the item, unresolved |
| `codeAction/resolve` | any edit | `RequestFailed` |
| `codeLens/resolve`, `documentLink/resolve` | the block moved or its text changed; the server was replaced | the item, unresolved |
| `inlayHint/resolve` | any edit; the server was replaced | the hint, unresolved |
| `callHierarchy/*Calls`, `typeHierarchy/supertypes`, `typeHierarchy/subtypes` | any edit; the server was replaced | `null` |

- Conditions about a block apply to virtual results only. A host code lens or link
  survives edits and is resolved against the current text.
- Completion lists are meant to survive typing, so an edit before the request does
  not make an item stale.
- Completion and code actions may be resolved by a replaced server, which gets the
  document first. The server must still be selected by the current settings.
- If a parse is under way, the check waits for it briefly. If that takes too long, the
  block counts as moved.
- In regions that are not contiguous, completions, inlay hints, code actions, and
  hierarchy items are not resolved, because an edit could overwrite the text between
  the pieces.

A server that does not support resolving gets no such request; its items are returned
as they are. kakehashi keeps its own routing data under `data.kakehashi` and restores
the server's `data` before asking it.
