//! `completionItem/resolve`: route the request to the single downstream server
//! identified by the Kakehashi envelope stored in `CompletionItem.data` during
//! the original completion fan-out. Uses `send_request()` for FIFO ordering
//! through the single writer task (ls-bridge-message-ordering).
//!
//! The caller supplies current text and geometry under the document side effect lock.
//! Sync and resolve are enqueued together, then the lock is released before
//! waiting for the reply. This prevents a resolve from overtaking the edit's
//! deferred downstream synchronization. The sync opens the document if the server
//! does not have it, because an item may outlive the process that made it.
//!
//! An item served from a prepared document goes without its edits and takes
//! back only what holds no position — and the additional edits its answer
//! adds (an auto-import), while the host is the text the item was listed
//! on and its server still holds the text it listed it from (see
//! `LanguageServerPool::text_listed_on`).
//!
//! Two paths share that degradation. The VIRT path translates coordinates and
//! additionally serves the unresolved item when the resolved primary edit is
//! unsafe for the injection region — escapes it, breaks per-line prefixes, or
//! merges content into the closing fence (see `transform_completion_item`). The
//! HOST path (#958) forwards verbatim: its item is already in host
//! coordinates, so neither the translation nor that region guard applies.

use std::future::Future;
use std::io;
use std::sync::Arc;

use log::{debug, warn};
use tower_lsp_server::ls_types::{CompletionItem, CompletionTextEdit, Position, TextEdit};
use url::Url;

use super::super::pool::{
    ConnectionHandle, ConnectionHandleSender, ConnectionKey, ConnectionState, LanguageServerPool,
    UpstreamId,
};
use super::super::protocol::{
    JsonRpcRequest, PreparedMap, RegionOffset, RequestId, place_text_edits_in_region,
    response_has_jsonrpc_error, rewritten_text_edits, text_edits_as_written,
    translate_host_range_to_virtual, translate_virtual_edits_beside_host_mains,
};
use super::completion::{
    KakehashiEnvelope, place_as_is_additional_edits, strip_envelope, transform_completion_item,
};
use super::did_open::LifecycleCleanup;
use super::host::{HostDocument, sync_host_document};
use crate::config::settings::WorkspaceSettings;
use crate::config::{
    merge_bridge_server_configs, resolve_with_wildcard, settings::BridgeServerConfig,
};
use crate::lsp::bridge::actor::RouterCleanupGuard;
use crate::lsp::bridge::envelope::nests_reserved_key;
use crate::lsp::bridge::{HostRevision, RequestText, VirtualDocumentUri};

/// Resolve text and coordinates as read under the side effect lock. Until sync +
/// enqueue, the lock keeps other senders and a close out, but not an edit.
/// The preparer is awaited only after connection acquisition.
pub(crate) struct CompletionResolveDocument {
    pub(crate) host_uri: Url,
    pub(crate) language_id: String,
    pub(crate) text: RequestText,
    pub(crate) geometry: Option<(RegionOffset, Position)>,
    pub(crate) revision: HostRevision,
    pub(crate) side_effect_guard: tokio::sync::OwnedMutexGuard<()>,
}

/// The document is being opened, closed or reopened on a server right now, or
/// such a change is waiting its turn, so the resolve was not sent. No lock is
/// held any more: [`LanguageServerPool::wait_for_host_lifecycle`] and dispatch
/// again with a newly captured document.
#[derive(Debug)]
pub(crate) struct LifecycleBusy;

impl LanguageServerPool {
    /// Wait until the lifecycle changes of `host_uri` that are running or
    /// already queued are done. Another one can follow at once, so this
    /// promises nothing about what the caller finds afterwards.
    ///
    /// The caller must not hold the document's side effect lock: close takes that
    /// lock first and then waits for the same lifecycle lock.
    pub(crate) async fn wait_for_host_lifecycle(&self, host_uri: &Url) {
        let Some(lifecycle) = self.existing_host_lifecycle_lock(host_uri) else {
            return;
        };
        // A close that finishes during the wait leaves the lock behind,
        // because this wait still refers to it.
        let _cleanup = LifecycleCleanup {
            pool: self,
            host_uri,
            lifecycle: &lifecycle,
        };
        drop(lifecycle.read().await);
    }

    /// Route a `completionItem/resolve` request to the origin downstream server.
    ///
    /// Strips the Kakehashi envelope to identify the origin server, looks up
    /// the server config from `settings`, and delegates to whichever path the
    /// envelope's layer selects: `send_host_completion_resolve` (verbatim) for
    /// a host-layer item, `send_completion_resolve_request` (coordinate
    /// translation + region guard) otherwise. If any routing step fails (no
    /// envelope, server not configured), the item is returned as-is.
    /// `document` captures current text and geometry after connection setup;
    /// the side effect guard is consumed by transport and released after enqueue.
    /// `Err` leaves it to the caller whether to try again.
    pub(crate) async fn dispatch_completion_resolve(
        &self,
        mut item: CompletionItem,
        settings: &WorkspaceSettings,
        upstream_id: Option<UpstreamId>,
        document: impl Future<Output = Option<CompletionResolveDocument>>,
    ) -> Result<CompletionItem, LifecycleBusy> {
        // Extract envelope — if absent, this item wasn't produced by Kakehashi
        let Some(envelope) = strip_envelope(&mut item) else {
            return Ok(item);
        };

        // Look up the server config for the origin server. A server that is
        // no longer configured, or that the user has since disabled, must
        // not be respawned just to resolve a stale item. Check the
        // allocation-free predicate first to fail fast, before paying for
        // resolve_with_wildcard's full config clone/merge.
        if !crate::config::is_server_spawnable(&settings.language_servers, &envelope.origin) {
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        }
        let Some(config) = resolve_with_wildcard(
            &settings.language_servers,
            &envelope.origin,
            merge_bridge_server_configs,
        ) else {
            // Structurally unreachable: is_server_spawnable already
            // confirmed the origin key exists (and isn't the wildcard), so
            // resolve_with_wildcard's only None case (both wildcard and
            // specific missing) can't happen here. Kept as a defensive
            // fallback rather than an unwrap.
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        };

        // Host-layer items are already in host coordinates — route their
        // resolve to the host server VERBATIM (no translation, #958). A genuine
        // host envelope has no region identity; requiring that blocks a client
        // flipping `host_layer` on a virt envelope to skip translation.
        if envelope.is_host_layer() {
            return self
                .send_host_completion_resolve(&config, item, envelope, upstream_id, document)
                .await;
        }

        self.send_completion_resolve_request(&config, item, envelope, upstream_id, document)
            .await
    }

    /// Route a HOST-layer `completionItem/resolve` back to its host server
    /// VERBATIM: the item is already in host coordinates, so nothing is
    /// translated and the injection-region edit guard — which has no region to
    /// judge against here — does not run. Fails soft (returns the item
    /// unresolved, envelope restored) at every step.
    async fn send_host_completion_resolve(
        &self,
        server_config: &BridgeServerConfig,
        mut item: CompletionItem,
        envelope: KakehashiEnvelope,
        upstream_id: Option<UpstreamId>,
        document: impl Future<Output = Option<CompletionResolveDocument>>,
    ) -> Result<CompletionItem, LifecycleBusy> {
        let server_name = &envelope.origin;
        // `host_uri` comes from client-supplied `data` (the resolve params echo
        // the item's envelope), so an unparseable value fails soft rather than
        // falling through to `get_or_create_connection(.., None)`, whose `None`
        // document hint routes to the rootless client-fallback key (the shared
        // instance for a `preferSharedInstance` server). The bridge only ever
        // mints a valid `Url::as_str()` here, so a parse failure means
        // a corrupt or foreign envelope. This rejects only UNPARSEABLE strings:
        // a well-formed non-file URL parses, then fails root resolution and
        // lands on that same rootless key anyway — the host path is fail-soft
        // throughout, so that costs a wasted round trip, not correctness.
        let Ok(host_url) = Url::parse(&envelope.host_uri) else {
            warn!(
                target: "kakehashi::bridge",
                "completionItem/resolve (host): envelope host_uri {:?} is not a valid URL; ignoring",
                envelope.host_uri
            );
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        };
        let handle = match self
            .get_or_create_connection(server_name, server_config, Some(&host_url))
            .await
        {
            Ok(h) => h,
            Err(e) => {
                warn!(
                    target: "kakehashi::bridge",
                    "completionItem/resolve (host): failed to connect to {server_name}: {e}"
                );
                re_envelope_item(&mut item, &envelope);
                return Ok(item);
            }
        };
        if !handle.has_capability("completionItem/resolve") {
            // Two ways here. The payload nests the reserved key: as far as
            // this branch can tell, the origin never advertised resolve and
            // the wrap existed only to nest it — steady state, so every
            // client resolve of that item that clears the gates above
            // lands here; say so quietly. Otherwise the origin did advertise
            // and a respawn or dynamic unregister withdrew the capability
            // under the item: anomalous.
            if nests_reserved_key(item.data.as_ref()) {
                debug!(
                    target: "kakehashi::bridge",
                    "completionItem/resolve (host): {server_name:?} does not advertise resolveProvider; the item was \
                     enveloped only to nest a reserved-key payload; returning unresolved"
                );
            } else {
                warn!(
                    target: "kakehashi::bridge",
                    "completionItem/resolve (host): {server_name:?} no longer advertises resolveProvider; returning unresolved"
                );
            }
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        }

        if let Err(error) = self.prepare_host_open(&host_url, &handle).await {
            debug!(target: "kakehashi::bridge", "completionItem/resolve (host): {error}; returning unresolved");
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        }
        let Some(document) = document.await else {
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        };
        // Host coordinates throughout: the item goes out as served (minus the
        // envelope, already stripped) and the resolved reply needs no
        // translation on the way back.
        match self
            .send_completion_resolve_on_handle(
                &handle,
                item.clone(),
                upstream_id,
                &envelope,
                document,
            )
            .await?
        {
            Some(mut resolved) => {
                re_envelope_item(&mut resolved, &envelope);
                Ok(resolved)
            }
            None => {
                re_envelope_item(&mut item, &envelope);
                Ok(item)
            }
        }
    }

    /// Send a `completionItem/resolve` request to the downstream server that
    /// produced the item, re-enveloping the resolved item for return to the client.
    ///
    /// Always returns the item. All failure modes (connection error, timeout, parse
    /// failure, missing capability) return the original item with its envelope
    /// restored so the client can still use the basic completion item.
    async fn send_completion_resolve_request(
        &self,
        server_config: &BridgeServerConfig,
        mut item: CompletionItem,
        envelope: KakehashiEnvelope,
        upstream_id: Option<UpstreamId>,
        document: impl Future<Output = Option<CompletionResolveDocument>>,
    ) -> Result<CompletionItem, LifecycleBusy> {
        let server_name = &envelope.origin;
        // Route to the SAME `(server, root)` connection the completion request
        // ran on (#382): the envelope carries the originating host URI, which
        // resolves to the same connection key. Without it (legacy envelope with
        // an empty host_uri), this falls back to the server's client-root
        // connection (its shared instance for a `preferSharedInstance` server)
        // — a different process in a multi-root monorepo of per-root servers.
        // The origin
        // is normally already pooled by the completion request that produced the
        // item; only if it died in between does this respawn.
        let Ok(host_uri) = Url::parse(&envelope.host_uri) else {
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        };
        if envelope
            .incarnation
            .is_some_and(|expected| self.current_host_incarnation(&host_uri) != Some(expected))
        {
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        }
        let handle = match self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                &host_uri,
                &envelope.injection_language,
                &envelope.region_id,
            )
            .await
        {
            Ok(h) => h,
            Err(e) => {
                warn!(
                    target: "kakehashi::bridge",
                    "completionItem/resolve: failed to connect to {}: {}",
                    server_name, e
                );
                re_envelope_item(&mut item, &envelope);
                return Ok(item);
            }
        };

        if !handle.has_capability("completionItem/resolve") {
            // Two ways here. The payload nests the reserved key: as far as
            // this branch can tell, the origin never advertised resolve and
            // the wrap existed only to nest it — steady state, so every
            // client resolve of that item that clears the gates above
            // lands here; say so quietly. Otherwise the origin did advertise
            // and a respawn or dynamic unregister withdrew the capability
            // under the item: anomalous.
            if nests_reserved_key(item.data.as_ref()) {
                debug!(
                    target: "kakehashi::bridge",
                    "completionItem/resolve: {server_name:?} does not advertise resolveProvider; the item was \
                     enveloped only to nest a reserved-key payload; returning unresolved"
                );
            } else {
                warn!(
                    target: "kakehashi::bridge",
                    "completionItem/resolve: {server_name:?} no longer advertises resolveProvider; returning unresolved"
                );
            }
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        }

        let Some(document) = document.await else {
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        };
        let Some((offset, region_end)) = document.geometry.clone() else {
            re_envelope_item(&mut item, &envelope);
            return Ok(item);
        };

        // The original host-coordinate `item` is kept untouched for the
        // fail-soft returns below; the outgoing clone carries virtual ranges.
        // Its ranges were produced under the ENVELOPE's offset, so that is
        // what maps them back to virtual coordinates — the live offset (a
        // later blockquote marker edited from `> ` to `>` changes a later
        // line's column while the start stays) belongs to the reply, which
        // the downstream computes against the virtual text as it is now.
        //
        // An item minted from a prepared document goes without its edits:
        // the map their ranges came through is not carried to map them back.
        let prepared = envelope.offset.prepared;
        let outgoing = if prepared {
            prepared_completion_resolve_item(&item)
        } else {
            prepare_completion_resolve_item(&item, &envelope)
        };
        // What its answer adds is placed only through the text the item was
        // listed on, read here under the side effect lock `document` holds: no
        // other text is sent before the request is queued. The handler refuses
        // the answer if the host moved meanwhile.
        let listed = prepared
            .then(|| self.text_listed_on(&host_uri, &envelope, handle.key(), document.revision))
            .flatten();

        match self
            .send_completion_resolve_on_handle(&handle, outgoing, upstream_id, &envelope, document)
            .await?
        {
            // Nothing else its answer says of positions is read: the item
            // served stays, with what the answer fills in beside its edits.
            Some(resolved) if prepared => {
                self.take_prepared_answer(
                    &mut item,
                    resolved,
                    listed,
                    handle.key(),
                    offset,
                    region_end,
                );
                re_envelope_item(&mut item, &envelope);
                Ok(item)
            }
            Some(mut resolved) => {
                let written =
                    text_edits_as_written(resolved.additional_text_edits.as_ref(), &offset);
                // Only an unprepared region gets here, so the client's insert
                // mode, which only a prepared edit consults, does not matter.
                if transform_completion_item(
                    &mut resolved,
                    &offset,
                    region_end,
                    None,
                    super::completion::ClientInsertMode::default(),
                ) {
                    // A client may resolve this result again. Its ranges now
                    // use the live geometry, so their next inverse mapping
                    // must use that same geometry rather than the producer's
                    // — and the edits it was answered with, if they were
                    // rewritten, are the ones to send back then.
                    let mut resolved_envelope = envelope;
                    resolved_envelope.offset = (&offset).into();
                    resolved_envelope.region_end = Some((region_end.line, region_end.character));
                    // Without any, the client may go on holding the edits it
                    // has, which are those the envelope remembers.
                    if let Some(served) = &resolved.additional_text_edits {
                        resolved_envelope.written_additional_text_edits =
                            rewritten_text_edits(written, Some(served), &offset);
                    }
                    re_envelope_item(&mut resolved, &resolved_envelope);
                    Ok(resolved)
                } else {
                    // The resolved primary edit is unsafe for the injection
                    // region — serve the original (already host-translated,
                    // guard-passed) item instead of a corrupting one.
                    warn!(
                        target: "kakehashi::bridge",
                        "completionItem/resolve: resolved item from {} carries an edit unsafe for the injection region; serving unresolved item",
                        server_name
                    );
                    re_envelope_item(&mut item, &envelope);
                    Ok(item)
                }
            }
            None => {
                re_envelope_item(&mut item, &envelope);
                Ok(item)
            }
        }
    }

    /// The prepared text an item minted from a prepared document was
    /// listed on, while its edits can still be read beside what a resolve
    /// adds: the host is the text the list was computed against (`now`,
    /// read with the text the resolve syncs), and the item's server still
    /// holds the text it computed the list on. `None` otherwise, and for
    /// an item whose envelope names neither: the resolve then brings only
    /// what holds no position.
    fn text_listed_on(
        &self,
        host_uri: &Url,
        envelope: &KakehashiEnvelope,
        connection_key: &ConnectionKey,
        now: HostRevision,
    ) -> Option<ListedText> {
        let listed_on = envelope.listed_on?;
        if envelope.incarnation != Some(now.incarnation)
            || listed_on.content_version != now.content_version
        {
            return None;
        }
        let host = crate::lsp::lsp_impl::url_to_uri(host_uri).ok()?;
        let virtual_uri =
            VirtualDocumentUri::new(&host, &envelope.injection_language, &envelope.region_id)
                .to_uri_string();
        let map = self.map_held_at(&virtual_uri, connection_key, Some(listed_on.generation))?;
        Some(ListedText {
            virtual_uri,
            generation: listed_on.generation,
            map,
        })
    }

    /// Take from `resolved`, the answer to the resolve of `item` served
    /// from a prepared document, what it fills in: what holds no position
    /// (see [`take_position_free_fields`]), and the additional edits it
    /// adds, placed beside the item's own (see [`place_added_edits`]) — the
    /// latter only when the answer was computed on `listed`, the text the
    /// item was listed on: read before the request was queued, held as it
    /// was queued, and still held now its reply is in (generations only
    /// grow), its map not revoked since. `offset` places the region in the
    /// host as it is now.
    fn take_prepared_answer(
        &self,
        item: &mut CompletionItem,
        mut resolved: CompletionItem,
        listed: Option<ListedText>,
        connection_key: &ConnectionKey,
        offset: RegionOffset,
        region_end: Position,
    ) {
        let added = resolved.additional_text_edits.take();
        take_position_free_fields(item, resolved);
        if let Some(listed) = listed.filter(|listed| self.still_holds(listed, connection_key)) {
            place_added_edits(item, added, &offset.with_prepared(listed.map), region_end);
        }
    }

    /// Whether `connection_key` still holds `listed`, its map not revoked:
    /// read once a resolve's reply is in, it tells the reply was computed
    /// on that text.
    fn still_holds(&self, listed: &ListedText, connection_key: &ConnectionKey) -> bool {
        !listed.map.revoked()
            && self
                .map_held_at(&listed.virtual_uri, connection_key, Some(listed.generation))
                .is_some()
    }

    /// Transport half of `completionItem/resolve`, shared by the virt and host
    /// paths: register for cancel forwarding, send `outgoing` on `handle`, and
    /// parse the reply. `Ok(None)` on every failure (registration, send,
    /// transport, error/malformed response) — the callers own the fail-soft
    /// policy of returning the unresolved item with its envelope restored.
    ///
    /// The upstream registry entry is removed on every `return` here, but that
    /// is NOT RAII — a future dropped at the response await skips it. The
    /// `UpstreamRegistrySweepGuard` in `completion_resolve_impl` covers that
    /// case (this dispatch is called directly, not through `run_layer_race`,
    /// so it has no walk-level sweep above it).
    async fn send_completion_resolve_on_handle(
        &self,
        handle: &Arc<ConnectionHandle>,
        outgoing: CompletionItem,
        upstream_id: Option<UpstreamId>,
        envelope: &KakehashiEnvelope,
        document: CompletionResolveDocument,
    ) -> Result<Option<CompletionItem>, LifecycleBusy> {
        // Route per-connection cancel state by this handle's pool key (#382) —
        // the same connection the completion ran on, recovered from the
        // envelope's host URI by the caller.
        let connection_key = handle.key();
        // The side effect lock must not park behind a lifecycle writer waiting for
        // another downstream reply. Reordering these locks would conflict
        // with close (side effect -> lifecycle); contention therefore gives the
        // side effect lock back and leaves the waiting to the caller.
        let Some(lifecycle) = self.existing_host_lifecycle_lock(&document.host_uri) else {
            return Ok(None);
        };
        let Ok(lifecycle) = lifecycle.try_read_owned() else {
            return Err(LifecycleBusy);
        };
        if self.current_host_incarnation(&document.host_uri) != Some(document.revision.incarnation)
        {
            return Ok(None);
        }

        // Register in the upstream request registry FIRST for cancel lookup.
        if let Some(ref id) = upstream_id {
            self.register_upstream_request_for_handle(id.clone(), handle);
        }

        let (request_id, response_rx) = match handle
            .register_request_with_upstream(upstream_id.clone())
        {
            Ok(pair) => pair,
            Err(e) => {
                warn!(
                    target: "kakehashi::bridge",
                    "completionItem/resolve: failed to register request on {connection_key:?}: {e}"
                );
                if let Some(ref id) = upstream_id {
                    self.unregister_upstream_request(id, connection_key);
                }
                return Ok(None);
            }
        };

        let request = build_completion_resolve_request(outgoing, request_id);
        let mut router_guard = RouterCleanupGuard::new(Arc::clone(handle.router()), request_id);

        let queued = async {
            let virtual_uri = if envelope.is_host_layer() {
                None
            } else {
                let uri = crate::lsp::lsp_impl::url_to_uri(&document.host_uri)
                    .map_err(|error| io::Error::other(error.to_string()))?;
                let virtual_uri =
                    VirtualDocumentUri::new(&uri, &document.language_id, &envelope.region_id);
                let routing_uri = Url::parse(&virtual_uri.to_uri_string())
                    .map_err(|error| io::Error::other(error.to_string()))?;
                if self.host_routing_by_server(&routing_uri, connection_key.server()) == Some(false)
                {
                    return Err(io::Error::other("virtual completion routing changed"));
                }
                // Before `connections`, which it takes itself.
                self.apply_host_routing_workspace_folders(
                    &routing_uri,
                    connection_key.server(),
                    handle,
                )
                .await?;
                Some(virtual_uri)
            };
            // Pin the generation through sync and enqueue, matching the normal
            // request path and excluding concurrent connection replacement.
            let connections = self.connections().await;
            if !connections.get(connection_key).is_some_and(|live| {
                Arc::ptr_eq(live, handle) && live.state() == ConnectionState::Ready
            }) {
                return Err(io::Error::other(
                    "completion origin was replaced or retired",
                ));
            }
            if let Some(virtual_uri) = &virtual_uri
                && envelope.offset.prepared
            {
                // An item minted from a prepared document resolves from the
                // prepared text its server holds, which must be the one made
                // from the region's current text: nothing is sent to bring
                // it there (the lifecycle pass alone sends prepared texts),
                // so until it is, the item stays unresolved.
                self.queue_if_holding_text_prepared_from(
                    &document.host_uri,
                    virtual_uri,
                    connection_key,
                    &document.text,
                    || handle.send_request(request, request_id),
                )
                .ok_or_else(|| {
                    io::Error::other("completion document does not hold its current prepared text")
                })?
                .map_err(io::Error::from)?;
            } else if let Some(virtual_uri) = virtual_uri {
                self.ensure_document_holds_request_text(
                    &mut ConnectionHandleSender(handle),
                    &document.host_uri,
                    &virtual_uri,
                    &document.text,
                    // An item minted as is: its text as is.
                    None,
                    connection_key,
                )
                .await?;
                handle
                    .send_request(request, request_id)
                    .map_err(io::Error::from)?;
            } else {
                if !self.accepts_host_language(&document.host_uri, &document.language_id)
                    || self.is_host_routing_suppressed(&document.host_uri, connection_key)
                {
                    return Err(io::Error::other("host completion routing changed"));
                }
                let mut docs = self.host_documents().await;
                sync_host_document(
                    &mut ConnectionHandleSender(handle),
                    &mut docs,
                    &HostDocument {
                        uri: &document.host_uri,
                        language_id: &document.language_id,
                        text: &document.text,
                        revision: Some(document.revision),
                    },
                    None,
                    connection_key,
                )
                .await?;
                handle
                    .send_request(request, request_id)
                    .map_err(io::Error::from)?;
            }
            Ok::<_, io::Error>(())
        }
        .await;
        // Editing, close/reopen, and background forwarding must be able to
        // proceed while the origin computes the reply.
        drop(document.side_effect_guard);
        drop(lifecycle);
        if let Err(error) = queued {
            debug!(target: "kakehashi::bridge", "completionItem/resolve: {error}; returning unresolved");
            if let Some(ref id) = upstream_id {
                self.unregister_upstream_request(id, connection_key);
            }
            return Ok(None);
        }

        let response = handle.wait_for_response(request_id, response_rx).await;
        router_guard.disarm();

        // Unregister from the upstream request registry regardless of result
        if let Some(ref id) = upstream_id {
            self.unregister_upstream_request(id, connection_key);
        }

        match response {
            // A matched reply remains usable even if its connection retired.
            // The handler still checks document freshness before returning it.
            Ok(response) => Ok(parse_completion_resolve_response(response)),
            Err(e) => {
                warn!(
                    target: "kakehashi::bridge",
                    "completionItem/resolve failed on {connection_key:?}: {e}"
                );
                Ok(None)
            }
        }
    }
}

/// Build a JSON-RPC `completionItem/resolve` request.
///
/// The `completionItem/resolve` method is unique: its params is the
/// `CompletionItem` itself (not a wrapper struct), per the LSP spec.
fn build_completion_resolve_request(
    item: CompletionItem,
    request_id: RequestId,
) -> JsonRpcRequest<CompletionItem> {
    JsonRpcRequest::new(request_id.as_i64(), "completionItem/resolve", item)
}

/// Parse a JSON-RPC resolve response into a `CompletionItem`.
///
/// Returns `None` for null results, missing results, and deserialization failures.
fn parse_completion_resolve_response(mut response: serde_json::Value) -> Option<CompletionItem> {
    if response_has_jsonrpc_error(&response, "completionItem/resolve") {
        return None;
    }
    let result = response.get_mut("result").map(serde_json::Value::take)?;
    if result.is_null() {
        return None;
    }
    serde_json::from_value(result).ok()
}

/// Build the outgoing `completionItem/resolve` item from a SERVED one:
/// a clone with its edit ranges restored to VIRTUAL coordinates (the served
/// item is host-translated; a downstream that echoes the ranges verbatim
/// would otherwise get them re-translated on the way back — a double shift
/// the safety guard can't always catch). Mirrors the codeAction resolve path.
/// The HOST path has no such translation to undo and skips this entirely.
fn prepare_completion_resolve_item(
    item: &CompletionItem,
    envelope: &KakehashiEnvelope,
) -> CompletionItem {
    let mut outgoing = item.clone();
    translate_item_ranges_host_to_virtual(&mut outgoing, &RegionOffset::from(&envelope.offset));
    // Edits the bridge rewrote to keep the region's line prefixes go back as
    // the server wrote them, not as they were served — if the client still
    // has them: the server may answer with what it is sent. Not only while the
    // text is the one they were written for: like the ranges above, they are
    // what the client holds and applies either way, and typing between
    // completion and resolve is the usual case.
    if let (Some(edits), Some(written)) = (
        &mut outgoing.additional_text_edits,
        &envelope.written_additional_text_edits,
    ) && !edits.is_empty()
    {
        edits.clone_from(written);
    }
    outgoing
}

/// Build the outgoing `completionItem/resolve` item from one served from a
/// prepared document: a clone without its edits. Their ranges are host
/// positions the prepared text's map gave them, and their text was
/// re-indented on the way; no map undoes either, and ranges of another
/// text are not what the server sent. It resolves from its own `data`.
fn prepared_completion_resolve_item(item: &CompletionItem) -> CompletionItem {
    let mut outgoing = item.clone();
    outgoing.text_edit = None;
    outgoing.additional_text_edits = None;
    outgoing
}

/// Take from a resolve's answer what it fills in that holds no position:
/// `documentation` and `detail`, the two LSP lets every server defer.
/// Everything else stays as the item was served: its main edit must not
/// change on resolve, a command's arguments would be read in the prepared
/// text's coordinates, and the insert format and mode were settled against
/// the map when it was minted. (The additional edits an answer adds are
/// the caller's to place, see `place_added_edits`.)
fn take_position_free_fields(item: &mut CompletionItem, resolved: CompletionItem) {
    if resolved.documentation.is_some() {
        item.documentation = resolved.documentation;
    }
    if resolved.detail.is_some() {
        item.detail = resolved.detail;
    }
}

/// The prepared text a completion item was listed on (see
/// `LanguageServerPool::text_listed_on`): where its server holds it, its
/// generation, and the map it was held with.
struct ListedText {
    virtual_uri: String,
    generation: u64,
    map: Arc<PreparedMap>,
}

/// Give `item`, served from a prepared document, the additional edits its
/// resolve's answer `added`, mapped back through `offset`'s map beside the
/// main edit it went out with (see
/// `translate_virtual_edits_beside_host_mains`), as the one set the editor
/// applies. All or nothing, as at listing: they stay out when
///
/// - the item was served with additional edits of its own — it deferred
///   none, and whether the answer's stand for them or beside them is not
///   told (the request went without them);
/// - it has no main edit: the editor inserts its text over a range it
///   picks, which nothing can be checked beside;
/// - the map refuses them beside the main edit, or a member is unsafe for
///   the injection region: it cannot be placed behind the region's line
///   prefixes (see `place_text_edits_in_region`), as at listing.
///
/// On a document the peer left as it is (see
/// `PreparedMap::changes_nothing`) only the first and the region's checks
/// hold: nothing there is mapped beside anything.
///
/// The item is kept either way: its main edit still applies, though
/// possibly without its auto-import — availability over fidelity, never an
/// edit placed where its server did not mean it.
fn place_added_edits(
    item: &mut CompletionItem,
    added: Option<Vec<TextEdit>>,
    offset: &RegionOffset,
    region_end: Position,
) {
    let Some(mut added) = added.filter(|added| !added.is_empty()) else {
        return;
    };
    if item
        .additional_text_edits
        .as_ref()
        .is_some_and(|served| !served.is_empty())
    {
        return;
    }
    // A document the peer left as it is: the added edits are the virtual
    // document's own, with no indentation to regain and no main edit whose
    // mapping they could disagree with. They go as a document as is sends
    // them, all or nothing by the region's checks.
    if offset
        .prepared()
        .is_some_and(|prepared| prepared.changes_nothing())
    {
        if place_as_is_additional_edits(&mut added, offset, region_end) {
            item.additional_text_edits = Some(added);
        } else {
            warn!(
                target: "kakehashi::bridge",
                "completionItem/resolve: dropped the additionalTextEdits ({}) an item's resolve added: a member is unsafe for the injection region",
                added.len()
            );
        }
        return;
    }
    let mains: Vec<TextEdit> = match &item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) => vec![edit.clone()],
        Some(CompletionTextEdit::InsertAndReplace(edit)) => [edit.insert, edit.replace]
            .into_iter()
            .map(|range| TextEdit {
                range,
                new_text: edit.new_text.clone(),
            })
            .collect(),
        None => Vec::new(),
    };
    // Placed behind the region's line prefixes, as the additional edits of
    // an item listed there are.
    if !mains.is_empty()
        && translate_virtual_edits_beside_host_mains(&mut added, &mains, offset)
        && place_text_edits_in_region(added.iter_mut(), offset, region_end).is_ok()
    {
        item.additional_text_edits = Some(added);
        return;
    }
    warn!(
        target: "kakehashi::bridge",
        "completionItem/resolve: dropped the additionalTextEdits ({}) an item's resolve added: the item has no edit of its own to place them beside, or a member does not map back through its prepared document beside it or is unsafe for the injection region",
        added.len()
    );
}

/// Translate a served (host-coordinate) item's edit ranges back to virtual
/// coordinates before forwarding it in a `completionItem/resolve` request —
/// the inverse of `transform_completion_item`'s range translation.
fn translate_item_ranges_host_to_virtual(item: &mut CompletionItem, offset: &RegionOffset) {
    if let Some(text_edit) = &mut item.text_edit {
        match text_edit {
            tower_lsp_server::ls_types::CompletionTextEdit::Edit(edit) => {
                translate_host_range_to_virtual(&mut edit.range, offset);
            }
            tower_lsp_server::ls_types::CompletionTextEdit::InsertAndReplace(edit) => {
                translate_host_range_to_virtual(&mut edit.insert, offset);
                translate_host_range_to_virtual(&mut edit.replace, offset);
            }
        }
    }
    if let Some(additional_edits) = &mut item.additional_text_edits {
        for edit in additional_edits.iter_mut() {
            translate_host_range_to_virtual(&mut edit.range, offset);
        }
    }
}

/// Restore the envelope into a resolved item's `data` field.
///
/// The resolved item may have its own `data` (from the downstream's resolve
/// response). We wrap it again so that future resolves can still be routed.
fn re_envelope_item(item: &mut CompletionItem, envelope: &KakehashiEnvelope) {
    // The offset as a fresh mint writes it, keeping the prepared mark (see
    // `EnvelopeOffset::rewritten`), as every carrier re-envelopes. The layer
    // is kept too: a host-layer item resolved once must still take the host
    // path on the client's NEXT resolve of it.
    let offset = envelope.offset.rewritten();
    // Field by field: `..envelope.clone()` would clone `inner`, the
    // server's whole data payload, only to drop it.
    let rebuilt = KakehashiEnvelope {
        origin: envelope.origin.clone(),
        injection_language: envelope.injection_language.clone(),
        incarnation: envelope.incarnation,
        host_uri: envelope.host_uri.clone(),
        region_id: envelope.region_id.clone(),
        inner: None,
        offset,
        region_end: envelope.region_end,
        written_additional_text_edits: envelope.written_additional_text_edits.clone(),
        host_layer: envelope.host_layer,
        listed_on: envelope.listed_on,
    };
    let inner = item.data.take();
    item.data = Some(crate::lsp::bridge::envelope::wrap_envelope(&rebuilt, inner));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::bridge::envelope::ENVELOPE_KEY;
    use crate::lsp::bridge::pool::SentText;
    use crate::lsp::bridge::text_document::completion::envelope_host_item;
    use serde_json::json;
    use tower_lsp_server::ls_types::CompletionItem;

    use crate::lsp::bridge::text_document::completion::{EnvelopeOffset, extract_envelope};

    fn test_envelope() -> KakehashiEnvelope {
        KakehashiEnvelope {
            origin: "lua-ls".to_string(),
            injection_language: "markdown".to_string(),
            incarnation: Some(1),
            host_uri: "file:///test/doc.md".to_string(),
            region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
            inner: Some(json!({"resolve_id": 99})),
            offset: EnvelopeOffset {
                line: 5,
                column: 0,
                line_column_offsets: None,
                prepared: false,
            },
            region_end: Some((9, 0)),
            written_additional_text_edits: None,
            host_layer: false,
            listed_on: None,
        }
    }

    #[test]
    fn a_refused_resolve_keeps_the_prepared_mark() {
        use crate::lsp::bridge::text_document::completion::ListedOn;
        let mut envelope = test_envelope();
        envelope.offset.prepared = true;
        envelope.listed_on = Some(ListedOn {
            content_version: 7,
            generation: 12,
        });
        let mut item = CompletionItem {
            label: "x".to_string(),
            data: Some(json!({"resolve_id": 99})),
            ..Default::default()
        };
        re_envelope_item(&mut item, &envelope);
        let back = extract_envelope(&item).expect("re-enveloped");
        assert!(back.offset.prepared);
        // With what it was listed on: a later resolve still reads it.
        assert_eq!(back.listed_on, envelope.listed_on);
        // As is, the envelope is written as before.
        let mut item = CompletionItem {
            label: "x".to_string(),
            data: Some(json!({"resolve_id": 99})),
            ..Default::default()
        };
        re_envelope_item(&mut item, &test_envelope());
        let back = extract_envelope(&item).expect("re-enveloped");
        assert!(!back.offset.prepared);
        assert_eq!(back.offset.line_column_offsets, Some(vec![0]));
        assert!(item.data.unwrap()[ENVELOPE_KEY].get("listed_on").is_none());
    }

    #[test]
    fn a_re_envelope_keeps_the_edits_as_the_server_wrote_them() {
        let mut envelope = test_envelope();
        envelope.written_additional_text_edits = Some(vec![tower_lsp_server::ls_types::TextEdit {
            range: Default::default(),
            new_text: "import\n".to_string(),
        }]);
        let mut item = CompletionItem {
            label: "x".to_string(),
            data: Some(json!({"resolve_id": 99})),
            ..Default::default()
        };
        re_envelope_item(&mut item, &envelope);
        let back = extract_envelope(&item).expect("re-enveloped");
        assert_eq!(
            back.written_additional_text_edits,
            envelope.written_additional_text_edits
        );
    }

    /// `text`, every line indented by two spaces, as a peer dedents it.
    fn dedented(text: &str) -> crate::lsp::bridge::protocol::PreparedDocument {
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let changes: Vec<_> = text
            .split('\n')
            .enumerate()
            .filter(|(_, line)| line.starts_with("  "))
            .map(|(line, _)| {
                json!({"range": {
                    "start": {"line": line, "character": 0},
                    "end": {"line": line, "character": 2}
                }, "newText": ""})
            })
            .collect();
        let answer =
            serde_json::from_value(json!({"segments": [{"type": "content", "changes": changes}]}))
                .unwrap();
        apply_prepare_result(text, &VirtualLayout::single(text), Some(answer)).unwrap()
    }

    fn text_edit(start: (u32, u32), end: (u32, u32), new_text: &str) -> TextEdit {
        TextEdit {
            range: tower_lsp_server::ls_types::Range::new(
                Position::new(start.0, start.1),
                Position::new(end.0, end.1),
            ),
            new_text: new_text.to_string(),
        }
    }

    /// A fenced block at host line 10, `  a\n  pa\n` dedented, and the
    /// item rewriting `pa` as it was served: its edit in host coordinates.
    fn served_from_a_prepared_block() -> (RegionOffset, Position, CompletionItem) {
        let offset = RegionOffset::new(10, 0).with_prepared(dedented("  a\n  pa\n").map);
        let item = CompletionItem {
            label: "Path".to_string(),
            text_edit: Some(CompletionTextEdit::Edit(text_edit(
                (11, 2),
                (11, 4),
                "Path",
            ))),
            ..Default::default()
        };
        (offset, Position::new(12, 0), item)
    }

    /// The edits a resolve's answer adds are placed beside the item as it
    /// was served: mapped back through the prepared text, re-indented.
    #[test]
    fn edits_a_resolve_adds_are_placed_beside_the_item_as_served() {
        let (offset, region_end, mut item) = served_from_a_prepared_block();
        let import = text_edit((0, 0), (0, 0), "import a\n");
        place_added_edits(&mut item, Some(vec![import.clone()]), &offset, region_end);
        let placed = vec![text_edit((10, 2), (10, 2), "import a\n  ")];
        assert_eq!(item.additional_text_edits, Some(placed.clone()));

        // Beside both ranges of an insert/replace edit.
        let (_, _, mut item) = served_from_a_prepared_block();
        item.text_edit = Some(CompletionTextEdit::InsertAndReplace(
            tower_lsp_server::ls_types::InsertReplaceEdit {
                new_text: "Path".to_string(),
                insert: text_edit((11, 2), (11, 3), "").range,
                replace: text_edit((11, 2), (11, 4), "").range,
            },
        ));
        place_added_edits(&mut item, Some(vec![import]), &offset, region_end);
        assert_eq!(item.additional_text_edits, Some(placed));
    }

    /// In a line-prefixed region the edits a resolve adds on a prepared
    /// document are placed behind the region's prefixes, as the additional
    /// edits of an item listed there are: an import line takes the `> `.
    #[test]
    fn edits_a_resolve_adds_on_a_prepared_document_take_the_region_prefixes() {
        let offset = RegionOffset::with_per_line_offsets(10, vec![2, 2, 0])
            .with_line_prefixes_for_test("> ", &[])
            .with_prepared(dedented("  a\n  pa\n").map);
        let region_end = Position::new(12, 0);
        let mut item = CompletionItem {
            label: "Path".to_string(),
            text_edit: Some(CompletionTextEdit::Edit(text_edit(
                (11, 4),
                (11, 6),
                "Path",
            ))),
            ..Default::default()
        };
        let import = text_edit((0, 0), (0, 0), "import a\n");
        place_added_edits(&mut item, Some(vec![import]), &offset, region_end);
        assert_eq!(
            item.additional_text_edits,
            Some(vec![text_edit((10, 4), (10, 4), "import a\n>   ")])
        );
    }

    /// On a document the peer left as it is (`null`, or an answer changing
    /// nothing) the edits a resolve adds are the virtual document's own:
    /// they are placed as a document as is places them, beside a main edit
    /// or without one, and dropped whole where a member is unsafe for the
    /// region.
    #[rstest::rstest]
    #[case::declined(None)]
    #[case::answered_unchanged(Some(json!({"segments": [{"type": "content"}]})))]
    fn edits_a_resolve_adds_on_a_document_left_as_it_is_are_placed_as_is(
        #[case] answer: Option<serde_json::Value>,
    ) {
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let text = "a\npa\n";
        let map = apply_prepare_result(
            text,
            &VirtualLayout::single(text),
            answer.map(|answer| serde_json::from_value(answer).unwrap()),
        )
        .unwrap()
        .map;
        let offset = RegionOffset::new(10, 0).with_prepared(map);
        let region_end = Position::new(12, 0);
        let import = text_edit((0, 0), (0, 0), "import a\n");
        let placed = Some(vec![text_edit((10, 0), (10, 0), "import a\n")]);

        // No main edit: the editor inserts the item's text where it asked,
        // as on a document never prepared.
        let mut item = CompletionItem {
            label: "Path".to_string(),
            ..Default::default()
        };
        place_added_edits(&mut item, Some(vec![import.clone()]), &offset, region_end);
        assert_eq!(item.additional_text_edits, placed);

        // Beside a main edit.
        let served = CompletionItem {
            label: "Path".to_string(),
            text_edit: Some(CompletionTextEdit::Edit(text_edit(
                (11, 0),
                (11, 2),
                "Path",
            ))),
            ..Default::default()
        };
        let mut item = served.clone();
        place_added_edits(&mut item, Some(vec![import.clone()]), &offset, region_end);
        assert_eq!(item.additional_text_edits, placed);

        // Line 2 is the empty last line. A column past its end still
        // means the end of that line, where a whole line fits.
        let mut item = served.clone();
        place_added_edits(
            &mut item,
            Some(vec![text_edit((2, 9), (2, 9), "x\n")]),
            &offset,
            region_end,
        );
        assert_eq!(
            item.additional_text_edits,
            Some(vec![text_edit((12, 0), (12, 0), "x\n")])
        );

        // A missing line must not become the document end, even when
        // the edit would fit there. One bad member drops the whole set.
        for bad in [
            text_edit((7, 0), (7, 0), "x"),
            text_edit((3, 0), (3, 0), "x\n"),
            text_edit((1, 0), (3, 0), ""),
            text_edit((2, 9), (2, 0), "x\n"),
        ] {
            let mut item = served.clone();
            place_added_edits(
                &mut item,
                Some(vec![import.clone(), bad]),
                &offset,
                region_end,
            );
            assert_eq!(item, served);
        }
    }

    /// What a resolve adds stays out, the item kept as it was served, when
    /// it cannot be placed beside the item's own edits.
    #[rstest::rstest]
    // Nothing added.
    #[case::none(None, |_: &mut CompletionItem| {}, 12)]
    #[case::empty(Some(vec![]), |_: &mut CompletionItem| {}, 12)]
    // Served with additional edits of its own: it deferred none.
    #[case::served_with_its_own(
        Some(vec![text_edit((0, 0), (0, 0), "import a\n")]),
        |item: &mut CompletionItem| {
            item.additional_text_edits = Some(vec![text_edit((10, 2), (10, 2), "import b\n  ")]);
        },
        12
    )]
    // No main edit: the editor inserts over a range it picks.
    #[case::no_main_edit(
        Some(vec![text_edit((0, 0), (0, 0), "import a\n")]),
        |item: &mut CompletionItem| item.text_edit = None,
        12
    )]
    // Meeting the main edit, which the map refuses.
    #[case::meets_the_main_edit(
        Some(vec![text_edit((1, 2), (1, 2), "z")]),
        |_: &mut CompletionItem| {},
        12
    )]
    // One member refused drops them all.
    #[case::one_member_refused(
        Some(vec![
            text_edit((0, 0), (0, 0), "import a\n"),
            text_edit((7, 0), (7, 0), "x"),
        ]),
        |_: &mut CompletionItem| {},
        12
    )]
    // Mapped, but past the region's end (it shrank to its first line).
    #[case::past_the_region(
        Some(vec![text_edit((1, 2), (1, 2), "z")]),
        |item: &mut CompletionItem| {
            item.text_edit = Some(CompletionTextEdit::Edit(text_edit((10, 2), (10, 3), "b")));
        },
        11
    )]
    fn edits_a_resolve_adds_stay_out_where_they_cannot_be_placed(
        #[case] added: Option<Vec<TextEdit>>,
        #[case] serve: fn(&mut CompletionItem),
        #[case] region_end_line: u32,
    ) {
        let (offset, _, mut item) = served_from_a_prepared_block();
        serve(&mut item);
        let served = item.clone();
        place_added_edits(&mut item, added, &offset, Position::new(region_end_line, 0));
        assert_eq!(item, served);
    }

    /// The text an item was listed on is read only while the host is the
    /// revision the list was computed against and its server still holds
    /// the text it computed the list on, unrevoked.
    #[test]
    fn the_text_an_item_was_listed_on_is_read_only_while_host_and_server_hold_it() {
        use crate::lsp::bridge::protocol::Revocation;
        use crate::lsp::bridge::text_document::completion::ListedOn;
        let pool = LanguageServerPool::preparing();
        let key = ConnectionKey::for_server("lua-ls");
        let mut envelope = test_envelope();
        envelope.offset.prepared = true;
        let host = Url::parse(&envelope.host_uri).unwrap();
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host).unwrap(),
            &envelope.injection_language,
            &envelope.region_id,
        );
        let mut listed = dedented("  a\n  pa\n");
        let revocation = Arc::new(Revocation::default());
        Arc::get_mut(&mut listed.map)
            .unwrap()
            .set_revocation(Arc::clone(&revocation));
        pool.record_sent_for_test(
            &virtual_uri,
            &key,
            SentText {
                text: &listed.text,
                map: Some(&listed.map),
            },
        );
        let generation = pool
            .held_text(&virtual_uri.to_uri_string(), &key)
            .unwrap()
            .generation;
        let now = HostRevision {
            incarnation: 1,
            content_version: 7,
        };
        // An item naming nothing it was listed on (its server held another
        // text as the list was read, or it was minted before this was
        // recorded).
        assert!(pool.text_listed_on(&host, &envelope, &key, now).is_none());
        envelope.listed_on = Some(ListedOn {
            content_version: 7,
            generation,
        });
        let text = pool
            .text_listed_on(&host, &envelope, &key, now)
            .expect("the text it was listed on");
        assert!(Arc::ptr_eq(&text.map, &listed.map));
        assert!(pool.still_holds(&text, &key));
        // The host edited since, or closed and reopened.
        for moved in [
            HostRevision {
                content_version: 8,
                ..now
            },
            HostRevision {
                incarnation: 2,
                ..now
            },
        ] {
            assert!(
                pool.text_listed_on(&host, &envelope, &key, moved).is_none(),
                "{moved:?}"
            );
        }
        // Its peer failed the text since the reply was asked for.
        revocation.revoke(u64::MAX);
        assert!(!pool.still_holds(&text, &key));
        // Another text sent since: neither read nor still held.
        let other = dedented("  a\n  pat\n");
        pool.record_sent_for_test(
            &virtual_uri,
            &key,
            SentText {
                text: &other.text,
                map: Some(&other.map),
            },
        );
        assert!(pool.text_listed_on(&host, &envelope, &key, now).is_none());
        let unrevoked = ListedText {
            virtual_uri: text.virtual_uri.clone(),
            generation: text.generation,
            map: dedented("  a\n  pa\n").map,
        };
        assert!(!pool.still_holds(&unrevoked, &key));
    }

    /// A prepared item's resolve brings what holds no position whatever
    /// its server holds by then, and the edits it adds only when it was
    /// answered on the text the item was listed on.
    #[test]
    fn a_prepared_answer_brings_its_added_edits_only_from_the_text_listed_on() {
        let pool = LanguageServerPool::preparing();
        let key = ConnectionKey::for_server("lua-ls");
        let envelope = test_envelope();
        let host = Url::parse(&envelope.host_uri).unwrap();
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host).unwrap(),
            &envelope.injection_language,
            &envelope.region_id,
        );
        let listed = dedented("  a\n  pa\n");
        let send = |document: &crate::lsp::bridge::protocol::PreparedDocument| {
            pool.record_sent_for_test(
                &virtual_uri,
                &key,
                SentText {
                    text: &document.text,
                    map: Some(&document.map),
                },
            );
        };
        send(&listed);
        let listed_text = || ListedText {
            virtual_uri: virtual_uri.to_uri_string(),
            generation: pool
                .held_text(&virtual_uri.to_uri_string(), &key)
                .unwrap()
                .generation,
            map: Arc::clone(&listed.map),
        };
        let answer = || CompletionItem {
            label: "Path".to_string(),
            detail: Some("class Path".to_string()),
            additional_text_edits: Some(vec![text_edit((0, 0), (0, 0), "import a\n")]),
            ..Default::default()
        };
        let take = |listed: Option<ListedText>| {
            let (_, region_end, mut item) = served_from_a_prepared_block();
            pool.take_prepared_answer(
                &mut item,
                answer(),
                listed,
                &key,
                RegionOffset::new(10, 0),
                region_end,
            );
            assert_eq!(item.detail.as_deref(), Some("class Path"));
            item.additional_text_edits
        };
        // Answered on the text listed on.
        let held = listed_text();
        assert_eq!(
            take(Some(listed_text())),
            Some(vec![text_edit((10, 2), (10, 2), "import a\n  ")])
        );
        // The item named no text, or its server was sent another while the
        // reply was awaited: the answer's edits are in no coordinates read.
        assert_eq!(take(None), None);
        send(&dedented("  a\n  pat\n"));
        assert_eq!(take(Some(held)), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn completion_resolve_does_not_hold_edits_behind_a_lifecycle_writer() {
        use crate::lsp::bridge::pool::test_helpers::create_handle_with_key;
        use crate::lsp::bridge::{ConnectionKey, ConnectionState};
        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua-ls"))
                .await;
        let envelope = test_envelope();
        let uri = Url::parse(&envelope.host_uri).unwrap();
        pool.open_host_incarnation(&uri, 1).await;
        let lifecycle = pool.existing_host_lifecycle_lock(&uri).unwrap();
        let _writer = lifecycle.write().await;
        let side_effect_lock = Arc::new(tokio::sync::Mutex::new(()));
        let document = CompletionResolveDocument {
            host_uri: uri,
            language_id: "markdown".into(),
            text: RequestText::detached("text"),
            geometry: None,
            revision: HostRevision {
                incarnation: 1,
                content_version: 1,
            },
            side_effect_guard: Arc::clone(&side_effect_lock).lock_owned().await,
        };
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            pool.send_completion_resolve_on_handle(
                &handle,
                CompletionItem::default(),
                None,
                &envelope,
                document,
            ),
        )
        .await
        .expect("a lifecycle writer must not park resolve while it holds the side effect lock");
        assert!(
            response.is_err(),
            "the caller must learn that it can try again"
        );
        assert!(side_effect_lock.try_lock().is_ok());
    }

    /// A matched reply remains usable when the connection retires after send.
    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_response_accepts_a_retired_producer_after_send() {
        use crate::lsp::bridge::pool::test_helpers::create_handle_with_command;
        use crate::lsp::bridge::{ConnectionKey, ConnectionState};
        let output = tempfile::NamedTempFile::new().unwrap();
        let key = ConnectionKey::for_server("lua-ls");
        let (handle, _) = create_handle_with_command(
            ConnectionState::Ready,
            key.clone(),
            vec![
                "sh".into(),
                "-c".into(),
                "cat > \"$1\"".into(),
                "sh".into(),
                output.path().to_str().unwrap().into(),
            ],
            None,
        )
        .await;
        let pool = Arc::new(LanguageServerPool::new());
        pool.insert_connection(Arc::clone(&handle)).await;
        let envelope = test_envelope();
        let uri = Url::parse(&envelope.host_uri).unwrap();
        pool.open_host_incarnation(&uri, 1).await;
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
            &envelope.injection_language,
            &envelope.region_id,
        );
        pool.ensure_document_opened(
            &mut ConnectionHandleSender(&handle),
            &uri,
            &virtual_uri,
            "text",
            &key,
        )
        .await
        .unwrap();
        let side_effect_lock = Arc::new(tokio::sync::Mutex::new(()));
        let document = CompletionResolveDocument {
            host_uri: uri,
            language_id: envelope.injection_language.clone(),
            text: RequestText::detached("text"),
            geometry: None,
            revision: HostRevision {
                incarnation: 1,
                content_version: 1,
            },
            side_effect_guard: Arc::clone(&side_effect_lock).lock_owned().await,
        };
        let upstream_id = UpstreamId::Number(77);
        let request = {
            let pool = Arc::clone(&pool);
            let handle = Arc::clone(&handle);
            let upstream_id = upstream_id.clone();
            tokio::spawn(async move {
                pool.send_completion_resolve_on_handle(
                    &handle,
                    CompletionItem {
                        label: "old".into(),
                        ..Default::default()
                    },
                    Some(upstream_id),
                    &envelope,
                    document,
                )
                .await
            })
        };
        let downstream_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(id) = handle
                    .router()
                    .lookup_downstream_ids(&upstream_id)
                    .into_iter()
                    .next()
                {
                    break id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("resolve request must be admitted");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !handle.router().is_sent(downstream_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("resolve request must be sent before retirement");

        handle.begin_shutdown();
        let _ = handle.router().route(json!({
            "jsonrpc": "2.0",
            "id": downstream_id.as_i64(),
            "result": { "label": "resolved" }
        }));

        assert_eq!(request.await.unwrap().unwrap().unwrap().label, "resolved");
    }

    /// The parse may already be current while deferred forwarding has not
    /// run. Seed exactly that state and observe the downstream wire order.
    #[cfg(unix)]
    #[tokio::test]
    async fn virtual_completion_syncs_before_resolve_and_releases_side_effect_lock() {
        use crate::lsp::bridge::pool::test_helpers::create_handle_with_command;
        use crate::lsp::bridge::{ConnectionKey, ConnectionState};
        let output = tempfile::NamedTempFile::new().unwrap();
        let key = ConnectionKey::for_server("lua-ls");
        let (handle, _) = create_handle_with_command(
            ConnectionState::Ready,
            key.clone(),
            vec![
                "sh".into(),
                "-c".into(),
                "cat > \"$1\"".into(),
                "sh".into(),
                output.path().to_str().unwrap().into(),
            ],
            None,
        )
        .await;
        let pool = LanguageServerPool::new();
        pool.insert_connection(Arc::clone(&handle)).await;
        let envelope = test_envelope();
        let uri = Url::parse(&envelope.host_uri).unwrap();
        pool.open_host_incarnation(&uri, 1).await;
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
            &envelope.injection_language,
            &envelope.region_id,
        );
        pool.ensure_document_opened(
            &mut ConnectionHandleSender(&handle),
            &uri,
            &virtual_uri,
            "old text",
            &key,
        )
        .await
        .unwrap();
        let side_effect_lock = Arc::new(tokio::sync::Mutex::new(()));
        let document = CompletionResolveDocument {
            host_uri: uri,
            language_id: envelope.injection_language.clone(),
            text: RequestText::detached("current text"),
            geometry: None,
            revision: HostRevision {
                incarnation: 1,
                content_version: 2,
            },
            side_effect_guard: Arc::clone(&side_effect_lock).lock_owned().await,
        };
        let upstream = UpstreamId::Number(123);
        let reply = pool.send_completion_resolve_on_handle(
            &handle,
            CompletionItem {
                label: "x".into(),
                ..Default::default()
            },
            Some(upstream.clone()),
            &envelope,
            document,
        );
        tokio::pin!(reply);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                _ = &mut reply => panic!("reply must still be pending"),
                guard = side_effect_lock.lock() => drop(guard),
            }
            // Releasing the side effect lock must not require a response. Once the
            // writer drains, the current text must precede the request.
            let wire = loop {
                let wire = std::fs::read_to_string(output.path()).unwrap();
                if wire.contains("completionItem/resolve") { break wire; }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            };
            let change = wire.find("textDocument/didChange").expect("current text must be synced");
            assert!(wire.contains("current text"), "{wire}");
            assert!(change < wire.find("completionItem/resolve").unwrap(), "{wire}");
            let ids = handle.router().lookup_downstream_ids(&upstream);
            assert_eq!(ids.len(), 1);
            assert_eq!(handle.router().route(json!({"jsonrpc": "2.0", "id": ids[0].as_i64(), "result": {"label": "x", "detail": "resolved"}})), crate::lsp::bridge::RouteResult::Delivered);
            assert_eq!(reply.await.unwrap().unwrap().detail.as_deref(), Some("resolved"));
        }).await.expect("sync and enqueue must not wait for the reply");
    }

    /// An item minted from a region's text as is resolves nothing once its
    /// connection holds a prepared text of the region: syncing the text as
    /// is would replace it, and the server's coordinates would then map
    /// through nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_sends_no_text_as_is_over_a_prepared_one() {
        use crate::lsp::bridge::pool::test_helpers::create_handle_with_command;
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        use crate::lsp::bridge::{ConnectionKey, ConnectionState};
        let output = tempfile::NamedTempFile::new().unwrap();
        let key = ConnectionKey::for_server("lua-ls");
        let (handle, _) = create_handle_with_command(
            ConnectionState::Ready,
            key.clone(),
            vec![
                "sh".into(),
                "-c".into(),
                "cat > \"$1\"".into(),
                "sh".into(),
                output.path().to_str().unwrap().into(),
            ],
            None,
        )
        .await;
        let pool = LanguageServerPool::preparing();
        pool.insert_connection(Arc::clone(&handle)).await;
        let envelope = test_envelope();
        let uri = Url::parse(&envelope.host_uri).unwrap();
        pool.open_host_incarnation(&uri, 1).await;
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
            &envelope.injection_language,
            &envelope.region_id,
        );
        let virtual_text = "  a";
        let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap();
        let sent = SentText {
            text: &prepared.text,
            map: Some(&prepared.map),
        };
        pool.ensure_document_opened(
            &mut ConnectionHandleSender(&handle),
            &uri,
            &virtual_uri,
            sent,
            &key,
        )
        .await
        .unwrap();
        let side_effect_lock = Arc::new(tokio::sync::Mutex::new(()));
        let document = CompletionResolveDocument {
            host_uri: uri,
            language_id: envelope.injection_language.clone(),
            text: RequestText::detached(virtual_text),
            geometry: None,
            revision: HostRevision {
                incarnation: 1,
                content_version: 2,
            },
            side_effect_guard: Arc::clone(&side_effect_lock).lock_owned().await,
        };
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pool.send_completion_resolve_on_handle(
                &handle,
                CompletionItem::default(),
                None,
                &envelope,
                document,
            ),
        )
        .await
        .expect("refused without waiting for a reply");
        assert!(reply.unwrap().is_none(), "left unresolved");
        let held = pool
            .held_text(&virtual_uri.to_uri_string(), &key)
            .expect("still held");
        assert!(held.map.is_some(), "the prepared text stays what it holds");
        let wire = std::fs::read_to_string(output.path()).unwrap();
        assert!(!wire.contains("textDocument/didChange"), "{wire}");
        assert!(!wire.contains("completionItem/resolve"), "{wire}");
    }

    /// An item minted from a prepared document resolves on the prepared
    /// text its connection holds, with nothing sent to the document first —
    /// but only while that text was prepared from the region's current one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_prepared_item_resolves_only_on_the_text_prepared_from_the_current_one() {
        use crate::lsp::bridge::pool::test_helpers::create_handle_with_command;
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        use crate::lsp::bridge::{ConnectionKey, ConnectionState};
        let output = tempfile::NamedTempFile::new().unwrap();
        let key = ConnectionKey::for_server("lua-ls");
        let (handle, _) = create_handle_with_command(
            ConnectionState::Ready,
            key.clone(),
            vec![
                "sh".into(),
                "-c".into(),
                "cat > \"$1\"".into(),
                "sh".into(),
                output.path().to_str().unwrap().into(),
            ],
            None,
        )
        .await;
        let pool = Arc::new(LanguageServerPool::preparing());
        pool.insert_connection(Arc::clone(&handle)).await;
        let mut envelope = test_envelope();
        envelope.offset.prepared = true;
        let uri = Url::parse(&envelope.host_uri).unwrap();
        pool.open_host_incarnation(&uri, 1).await;
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
            &envelope.injection_language,
            &envelope.region_id,
        );
        let virtual_text = "  a";
        let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap();
        pool.ensure_document_opened(
            &mut ConnectionHandleSender(&handle),
            &uri,
            &virtual_uri,
            SentText {
                text: &prepared.text,
                map: Some(&prepared.map),
            },
            &key,
        )
        .await
        .unwrap();
        let side_effect_lock = Arc::new(tokio::sync::Mutex::new(()));
        let document = |text: &str| {
            let side_effect_lock = Arc::clone(&side_effect_lock);
            let host_uri = uri.clone();
            let language_id = envelope.injection_language.clone();
            let text = RequestText::detached(text);
            async move {
                CompletionResolveDocument {
                    host_uri,
                    language_id,
                    text,
                    geometry: None,
                    revision: HostRevision {
                        incarnation: 1,
                        content_version: 2,
                    },
                    side_effect_guard: side_effect_lock.lock_owned().await,
                }
            }
        };

        // The region's text moved on, its prepared text not yet sent: the
        // connection still holds the one prepared before.
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pool.send_completion_resolve_on_handle(
                &handle,
                CompletionItem::default(),
                None,
                &envelope,
                document("  ab").await,
            ),
        )
        .await
        .expect("refused without waiting for a reply")
        .unwrap();
        assert!(reply.is_none(), "left unresolved");
        let wire = std::fs::read_to_string(output.path()).unwrap();
        assert!(!wire.contains("completionItem/resolve"), "{wire}");

        // The text it was prepared from: the resolve goes out, and nothing
        // else does.
        let document = document(virtual_text).await;
        let resolving = {
            let (pool, handle, envelope) = (Arc::clone(&pool), Arc::clone(&handle), envelope);
            tokio::spawn(async move {
                pool.send_completion_resolve_on_handle(
                    &handle,
                    CompletionItem::default(),
                    None,
                    &envelope,
                    document,
                )
                .await
            })
        };
        let wire = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let wire = std::fs::read_to_string(output.path()).unwrap();
                if wire.contains("completionItem/resolve") {
                    break wire;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the resolve is sent");
        assert!(!wire.contains("textDocument/didChange"), "{wire}");
        resolving.abort();
    }

    #[test]
    fn a_prepared_item_goes_to_its_resolve_without_its_edits() {
        let range = tower_lsp_server::ls_types::Range::default();
        let edit = tower_lsp_server::ls_types::TextEdit {
            range,
            new_text: "x".to_string(),
        };
        let item = CompletionItem {
            label: "x".to_string(),
            data: Some(json!({"id": 1})),
            text_edit: Some(tower_lsp_server::ls_types::CompletionTextEdit::Edit(
                edit.clone(),
            )),
            additional_text_edits: Some(vec![edit]),
            ..Default::default()
        };
        let outgoing = prepared_completion_resolve_item(&item);
        assert_eq!(
            outgoing,
            CompletionItem {
                label: "x".to_string(),
                data: Some(json!({"id": 1})),
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_prepared_items_resolve_takes_only_what_holds_no_position() {
        use tower_lsp_server::ls_types::{Documentation, InsertTextMode, Range, TextEdit};
        let edit = |text: &str| TextEdit {
            range: Range::default(),
            new_text: text.to_string(),
        };
        let served = CompletionItem {
            label: "x".to_string(),
            detail: Some("served".to_string()),
            text_edit: Some(tower_lsp_server::ls_types::CompletionTextEdit::Edit(edit(
                "served",
            ))),
            insert_text_mode: Some(InsertTextMode::AS_IS),
            ..Default::default()
        };
        let mut item = served.clone();
        take_position_free_fields(
            &mut item,
            CompletionItem {
                label: "y".to_string(),
                detail: Some("resolved".to_string()),
                documentation: Some(Documentation::String("docs".to_string())),
                text_edit: Some(tower_lsp_server::ls_types::CompletionTextEdit::Edit(edit(
                    "resolved",
                ))),
                additional_text_edits: Some(vec![edit("import")]),
                command: Some(tower_lsp_server::ls_types::Command {
                    title: "import".to_string(),
                    command: "import".to_string(),
                    arguments: None,
                }),
                insert_text_mode: Some(InsertTextMode::ADJUST_INDENTATION),
                ..Default::default()
            },
        );
        assert_eq!(
            item,
            CompletionItem {
                detail: Some("resolved".to_string()),
                documentation: Some(Documentation::String("docs".to_string())),
                ..served.clone()
            }
        );
        // What the answer leaves out stays as it was served.
        let mut item = served.clone();
        take_position_free_fields(&mut item, CompletionItem::default());
        assert_eq!(item, served);
    }

    // ==========================================================================
    // build_completion_resolve_request tests
    // ==========================================================================

    #[test]
    fn resolve_request_has_correct_structure() {
        let item = CompletionItem {
            label: "print".to_string(),
            data: Some(json!({"resolve_id": 99})),
            ..Default::default()
        };
        let request = build_completion_resolve_request(item, RequestId::new(7));

        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["jsonrpc"], "2.0");
        assert_eq!(json["id"], 7i64);
        assert_eq!(json["method"], "completionItem/resolve");
        assert_eq!(json["params"]["label"], "print");
        assert_eq!(json["params"]["data"]["resolve_id"], 99);
    }

    // ==========================================================================
    // parse_completion_resolve_response tests
    // ==========================================================================

    #[test]
    fn parse_response_happy_path() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": {
                "label": "print",
                "documentation": "Prints to stdout"
            }
        });
        let item = parse_completion_resolve_response(response).expect("should parse");
        assert_eq!(item.label, "print");
    }

    #[test]
    fn parse_response_null_result_returns_none() {
        let response = json!({"jsonrpc": "2.0", "id": 7, "result": null});
        assert!(parse_completion_resolve_response(response).is_none());
    }

    #[test]
    fn parse_response_missing_result_returns_none() {
        let response = json!({"jsonrpc": "2.0", "id": 7});
        assert!(parse_completion_resolve_response(response).is_none());
    }

    #[test]
    fn parse_response_error_field_returns_none() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "error": {"code": -32600, "message": "Invalid Request"}
        });
        assert!(parse_completion_resolve_response(response).is_none());
    }

    // ==========================================================================
    // re_envelope_item tests
    // ==========================================================================

    #[test]
    fn re_envelope_restores_routing_envelope() {
        let envelope = test_envelope();
        let mut item = CompletionItem {
            label: "print".to_string(),
            data: Some(json!({"new_data": true})),
            ..Default::default()
        };
        re_envelope_item(&mut item, &envelope);

        let extracted = extract_envelope(&item).expect("should have envelope");
        assert_eq!(extracted.origin, "lua-ls");
        // The resolved item's own data is preserved in inner
        assert_eq!(extracted.inner, Some(json!({"new_data": true})));
        // After round-trip (EnvelopeOffset → RegionOffset → EnvelopeOffset),
        // line_column_offsets is always populated.
        assert_eq!(
            extracted.offset,
            EnvelopeOffset {
                line: 5,
                column: 0,
                line_column_offsets: Some(vec![0]),
                prepared: false,
            }
        );
    }

    /// A host-layer item resolved ONCE must still route through the host path
    /// on the client's next resolve of it: `re_envelope_item` has to carry the
    /// layer marker across, or the second resolve silently takes the virt path
    /// and fails closed on a region that never existed. Two round trips —
    /// a single one passes even when the marker is dropped.
    #[test]
    fn re_envelope_preserves_the_host_layer_marker() {
        let mut item = CompletionItem {
            label: "./test".to_string(),
            ..Default::default()
        };
        crate::lsp::bridge::text_document::completion::envelope_host_item(
            &mut item,
            "tsudoi-ls",
            "file:///test/doc.txt",
            None,
        );

        for round in 1..=2 {
            let envelope = strip_envelope(&mut item).expect("should strip");
            assert!(
                envelope.is_host_layer(),
                "envelope must stay host-layer through resolve round {round}"
            );
            re_envelope_item(&mut item, &envelope);
        }
    }

    #[test]
    fn re_envelope_preserves_none_data() {
        let envelope = test_envelope();
        let mut item = CompletionItem {
            label: "print".to_string(),
            data: None,
            ..Default::default()
        };
        re_envelope_item(&mut item, &envelope);

        let extracted = extract_envelope(&item).expect("should have envelope");
        assert_eq!(extracted.inner, None);
    }

    // ==========================================================================
    // dispatch_completion_resolve integration tests
    // ==========================================================================

    /// Helper to create a completion item with a Kakehashi envelope.
    fn enveloped_item(server: &str) -> CompletionItem {
        enveloped_item_with_payload(server, json!({"resolve_id": 42}))
    }

    fn enveloped_item_with_payload(server: &str, payload: serde_json::Value) -> CompletionItem {
        let envelope = KakehashiEnvelope {
            origin: server.to_string(),
            injection_language: "markdown".to_string(),
            incarnation: Some(1),
            host_uri: "file:///test/doc.md".to_string(),
            region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
            inner: Some(payload.clone()),
            offset: EnvelopeOffset {
                line: 5,
                column: 0,
                line_column_offsets: None,
                prepared: false,
            },
            region_end: Some((9, 0)),
            written_additional_text_edits: None,
            host_layer: false,
            listed_on: None,
        };
        let mut item = CompletionItem {
            label: "print".to_string(),
            data: Some(payload),
            ..Default::default()
        };
        re_envelope_item(&mut item, &envelope);
        item
    }

    /// A pool whose only connection is a Ready `lua-ls` that advertises
    /// nothing, under the key both the virt lookup (no root marker under
    /// `/test`) and the host lookup resolve to, with the host incarnation the
    /// virt fixtures carry already open; plus settings that make `lua-ls`
    /// spawnable. Everything a resolve needs to reach the capability check.
    async fn pool_with_capability_less_origin() -> (LanguageServerPool, WorkspaceSettings) {
        let pool = LanguageServerPool::new();
        let key = crate::lsp::bridge::ConnectionKey::for_server("lua-ls");
        let handle = crate::lsp::bridge::test_helpers::create_handle_with_key(
            crate::lsp::bridge::ConnectionState::Ready,
            key,
        )
        .await;
        pool.insert_connection(handle).await;
        pool.open_host_incarnation(&Url::parse("file:///test/doc.md").unwrap(), 1)
            .await;
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "lua-ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["lua-language-server".to_string()]),
                ..Default::default()
            },
        );
        (pool, settings)
    }

    fn resolve_warnings_for(item: CompletionItem) -> (CompletionItem, Vec<String>) {
        use crate::lsp::bridge::test_logging::captured_warnings_for;
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        let mut resolved = None;
        let warnings = captured_warnings_for(|| {
            resolved = Some(runtime.block_on(async {
                let (pool, settings) = pool_with_capability_less_origin().await;
                pool.dispatch_completion_resolve(item, &settings, None, async { None })
                    .await
                    .unwrap()
            }));
        });
        (resolved.expect("dispatch ran"), warnings)
    }

    fn lost_capability_warning(w: &str) -> bool {
        w.contains("completionItem/resolve") && w.contains("no longer advertises resolveProvider")
    }

    /// dispatch returns item unchanged when it has no envelope.
    #[tokio::test]
    async fn dispatch_returns_non_envelope_item_unchanged() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let settings = WorkspaceSettings::default();
        let item = CompletionItem {
            label: "plain".to_string(),
            data: Some(json!({"custom": true})),
            ..Default::default()
        };

        let result = pool
            .dispatch_completion_resolve(item.clone(), &settings, None, async { None })
            .await
            .unwrap();
        assert_eq!(result.label, "plain");
        assert_eq!(result.data, Some(json!({"custom": true})));
    }

    /// dispatch re-envelopes and returns item when origin server is not in settings.
    #[tokio::test]
    async fn dispatch_re_envelopes_when_server_not_configured() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let settings = WorkspaceSettings::default(); // no language_servers configured

        let item = enveloped_item("nonexistent-ls");
        let result = pool
            .dispatch_completion_resolve(item, &settings, None, async { None })
            .await
            .unwrap();

        // Should be re-enveloped (routing info preserved for future attempts)
        let envelope = extract_envelope(&result).expect("should have envelope");
        assert_eq!(envelope.origin, "nonexistent-ls");
    }

    /// dispatch must not respawn a server the user has since disabled just
    /// to resolve a stale completion item — it should degrade the same way
    /// as "server not configured" (re-envelope, return unresolved).
    #[tokio::test]
    async fn dispatch_re_envelopes_when_origin_server_disabled() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "lua-ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["lua-language-server".to_string()]),
                enabled: Some(false),
                ..Default::default()
            },
        );

        let item = enveloped_item("lua-ls");
        let result = pool
            .dispatch_completion_resolve(item, &settings, None, async { None })
            .await
            .unwrap();

        let envelope = extract_envelope(&result).expect("should have envelope");
        assert_eq!(
            envelope.origin, "lua-ls",
            "a disabled server's item is returned unresolved, not respawned"
        );
    }

    /// A HOST-layer item whose origin cannot be CONNECTED to comes back
    /// unresolved with the layer marker intact, so the client's next resolve
    /// still routes through the host path instead of falling into the virt
    /// geometry gate.
    ///
    /// The origin must be spawnable for this to mean anything: with no config
    /// the dispatch returns at the `is_server_spawnable` gate, several branches
    /// above the host routing this is meant to exercise.
    #[tokio::test]
    async fn dispatch_re_envelopes_host_item_when_origin_cannot_be_reached() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "tsudoi-ls".to_string(),
            BridgeServerConfig {
                // Spawnable per config, unspawnable in fact — so the dispatch
                // reaches `send_host_completion_resolve` and fails there.
                cmd: Some(vec!["kakehashi-no-such-binary-958".to_string()]),
                ..Default::default()
            },
        );
        let mut item = CompletionItem {
            label: "./test".to_string(),
            data: Some(json!({"pathCompletion": "/tmp/test"})),
            ..Default::default()
        };
        crate::lsp::bridge::text_document::completion::envelope_host_item(
            &mut item,
            "tsudoi-ls",
            "file:///test/doc.txt",
            None,
        );

        let result = pool
            .dispatch_completion_resolve(item, &settings, None, async { None })
            .await
            .unwrap();

        let envelope = extract_envelope(&result).expect("should have envelope");
        assert_eq!(envelope.origin, "tsudoi-ls");
        assert!(
            envelope.is_host_layer(),
            "the marker must survive so the next resolve still takes the host path"
        );
        assert_eq!(
            envelope.inner,
            Some(json!({"pathCompletion": "/tmp/test"})),
            "and the downstream's own data must survive with it"
        );
    }

    /// The disabled gate must also apply when the server inherits `enabled:
    /// false` from the `_` wildcard rather than setting it directly.
    #[tokio::test]
    async fn dispatch_re_envelopes_when_origin_server_disabled_via_wildcard() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "_".to_string(),
            BridgeServerConfig {
                enabled: Some(false),
                ..Default::default()
            },
        );
        settings.language_servers.insert(
            "lua-ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["lua-language-server".to_string()]),
                ..Default::default()
            },
        );

        let item = enveloped_item("lua-ls");
        let result = pool
            .dispatch_completion_resolve(item, &settings, None, async { None })
            .await
            .unwrap();

        let envelope = extract_envelope(&result).expect("should have envelope");
        assert_eq!(
            envelope.origin, "lua-ls",
            "a server disabled via the wildcard default is not respawned either"
        );
    }

    // ==========================================================================
    // strip_envelope round-trip (used in lsp_impl layer)
    // ==========================================================================

    #[test]
    fn strip_then_re_envelope_round_trips() {
        // Simulate the lsp_impl → bridge flow:
        // 1. lsp_impl receives an item with a Kakehashi envelope (from completion fan-out)
        // 2. lsp_impl strips the envelope to get the downstream's original data
        // 3. bridge resolves the item and re-envelopes the result

        // Start with an item that already carries the Kakehashi envelope
        // (as produced by the completion fan-out)
        let envelope = test_envelope(); // inner: Some({"resolve_id": 99})
        let mut item = CompletionItem {
            label: "print".to_string(),
            data: None, // will be set by re_envelope_item below
            ..Default::default()
        };
        // Simulate what completion fan-out does: the item had data=None, now enveloped
        re_envelope_item(&mut item, &envelope);
        // item.data is now the envelope with inner=None (item originally had no data)

        // lsp_impl strips before forwarding to bridge (reveals downstream data = None here)
        let stripped = strip_envelope(&mut item).expect("should strip");
        assert_eq!(stripped.origin, "lua-ls");
        assert_eq!(item.data, None); // original downstream data restored

        // Simulate bridge receiving a resolved item with new documentation data
        item.data = Some(json!({"resolved": true}));

        // bridge re-envelopes after resolve
        re_envelope_item(&mut item, &stripped);
        let final_envelope = extract_envelope(&item).expect("should have envelope");
        assert_eq!(final_envelope.origin, "lua-ls");
        assert_eq!(final_envelope.inner, Some(json!({"resolved": true})));
        // After round-trip, line_column_offsets is always populated.
        assert_eq!(
            final_envelope.offset,
            EnvelopeOffset {
                line: 5,
                column: 0,
                line_column_offsets: Some(vec![0]),
                prepared: false,
            }
        );
    }

    #[test]
    fn resolve_forwards_edit_ranges_in_virtual_coordinates() {
        // The served item is host-translated (region at host line 5); the
        // outgoing resolve must restore virtual coordinates or a downstream
        // echoing the ranges verbatim gets them double-shifted on return.
        let item = CompletionItem {
            label: "print".to_string(),
            text_edit: Some(tower_lsp_server::ls_types::CompletionTextEdit::Edit(
                tower_lsp_server::ls_types::TextEdit {
                    range: tower_lsp_server::ls_types::Range {
                        start: Position {
                            line: 5,
                            character: 2,
                        },
                        end: Position {
                            line: 5,
                            character: 7,
                        },
                    },
                    new_text: "print".to_string(),
                },
            )),
            ..Default::default()
        };
        let envelope = test_envelope();

        // Go through the SAME request-preparation helper production uses, and
        // assert on the serialized request.
        let request = build_completion_resolve_request(
            prepare_completion_resolve_item(&item, &envelope),
            RequestId::new(7),
        );
        let wire = serde_json::to_value(&request).unwrap();

        assert_eq!(
            wire["params"]["textEdit"]["range"]["start"]["line"], 0,
            "the resolve request must carry VIRTUAL coordinates (host 5 → virtual 0): {wire}"
        );
        assert_eq!(wire["params"]["textEdit"]["range"]["end"]["line"], 0);
        // The served item stays host-translated for the fail-soft returns.
        let Some(tower_lsp_server::ls_types::CompletionTextEdit::Edit(edit)) = &item.text_edit
        else {
            panic!("edit variant preserved");
        };
        assert_eq!(edit.range.start.line, 5);
    }

    #[test]
    fn resolve_brings_back_no_edits_the_client_has_dropped() {
        let text_edit = |new_text: &str| tower_lsp_server::ls_types::TextEdit {
            range: Default::default(),
            new_text: new_text.to_string(),
        };
        let mut envelope = test_envelope();
        envelope.written_additional_text_edits = Some(vec![text_edit("import\n")]);
        let mut item = CompletionItem {
            additional_text_edits: Some(vec![text_edit("import\n> ")]),
            ..Default::default()
        };
        assert_eq!(
            prepare_completion_resolve_item(&item, &envelope).additional_text_edits,
            envelope.written_additional_text_edits
        );

        // A client may take a resolved item without edits for the whole item.
        for dropped in [None, Some(Vec::new())] {
            item.additional_text_edits = dropped.clone();
            assert_eq!(
                prepare_completion_resolve_item(&item, &envelope).additional_text_edits,
                dropped
            );
        }
    }

    /// The virt resolve path's capability miss is logged like the host one,
    /// without the host tag.
    #[test]
    fn dispatch_warns_and_re_envelopes_when_virt_origin_no_longer_resolves() {
        let (result, warnings) = resolve_warnings_for(enveloped_item("lua-ls"));
        let envelope = extract_envelope(&result).expect("envelope restored");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(envelope.inner, Some(json!({"resolve_id": 42})));
        assert!(result.detail.is_none(), "item stays unresolved");
        assert!(
            warnings
                .iter()
                .any(|w| lost_capability_warning(w) && !w.contains("(host)")),
            "the virt capability miss must be logged without the host tag: {warnings:?}"
        );
    }

    #[test]
    fn dispatch_warns_and_re_envelopes_when_host_origin_no_longer_resolves() {
        let mut item = CompletionItem {
            label: "print".to_string(),
            data: Some(json!({"resolve_id": 42})),
            ..Default::default()
        };
        envelope_host_item(&mut item, "lua-ls", "file:///test/doc.md", None);
        let (result, warnings) = resolve_warnings_for(item);
        let envelope = extract_envelope(&result).expect("envelope restored");
        assert!(
            envelope.is_host_layer(),
            "the host marker survives the round trip"
        );
        assert_eq!(envelope.inner, Some(json!({"resolve_id": 42})));
        assert!(result.detail.is_none(), "item stays unresolved");
        assert!(
            warnings
                .iter()
                .any(|w| lost_capability_warning(w) && w.contains("(host)")),
            "the host capability miss must be logged with the host tag: {warnings:?}"
        );
    }

    /// A payload that itself nests the reserved key tells the resolve side the
    /// envelope existed only to nest it: the capability miss is steady state
    /// for that origin and must not be reported as a lost capability, on
    /// either layer.
    #[test]
    fn dispatch_does_not_warn_for_a_reserved_key_wrap_on_the_virt_path() {
        let forged = json!({ ENVELOPE_KEY: { "origin": "forged" } });
        let (result, warnings) =
            resolve_warnings_for(enveloped_item_with_payload("lua-ls", forged.clone()));
        let envelope = extract_envelope(&result).expect("envelope restored");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(envelope.inner, Some(forged));
        assert!(result.detail.is_none(), "item stays unresolved");
        assert!(
            !warnings.iter().any(|w| lost_capability_warning(w)),
            "a reserved-key wrap is not a lost capability: {warnings:?}"
        );
    }

    #[test]
    fn dispatch_does_not_warn_for_a_reserved_key_wrap_on_the_host_path() {
        let forged = json!({ ENVELOPE_KEY: { "origin": "forged" } });
        let mut item = CompletionItem {
            label: "print".to_string(),
            data: Some(forged.clone()),
            ..Default::default()
        };
        envelope_host_item(&mut item, "lua-ls", "file:///test/doc.md", None);
        let (result, warnings) = resolve_warnings_for(item);
        let envelope = extract_envelope(&result).expect("envelope restored");
        assert!(envelope.is_host_layer());
        assert_eq!(envelope.inner, Some(forged));
        assert!(result.detail.is_none(), "item stays unresolved");
        assert!(
            !warnings.iter().any(|w| lost_capability_warning(w)),
            "a reserved-key wrap is not a lost capability: {warnings:?}"
        );
    }
}
