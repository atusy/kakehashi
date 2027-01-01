//! Eager didOpen notification handling for bridge connections.
//!
//! This module provides eager opening of virtual documents on downstream
//! language servers when injection regions are detected during `did_open`
//! or `did_change` processing.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use super::super::RequestText;
use super::super::pool::{
    ConnectionHandleSender, ConnectionKey, ConnectionState, INIT_TIMEOUT_SECS, LanguageServerPool,
};
use super::super::protocol::VirtualDocumentUri;
use super::super::protocol::{RoutingLanguageServer, RoutingParams, RoutingTextDocument};
use futures::{StreamExt, stream::FuturesUnordered};

/// Whether an eager open did what the caller asked for.
///
/// Only a caller that named a `connection` can act on the difference, but the
/// value is returned unconditionally so the compiler forces every caller to
/// decide (`let _ =` is an explicit "I open wherever it lands").
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub(crate) enum OpenOutcome {
    /// The open ran on the connection the caller expected (or the caller named
    /// none). Documents it could open are enqueued.
    Opened,
    /// This host supplies nothing for the named connection — it routes to a
    /// different one, or none of its injections bridge to that server.
    ///
    /// NOT a failure. The respawn re-open asks this of every open document, and
    /// for most of them the answer is "not mine": a markdown file with no lua
    /// fence, or one under a different workspace root. Counting those as failed
    /// repairs would hold the barrier shut on every respawn.
    NotApplicable,
    /// The open was applicable — this host does belong to the named connection
    /// — but did not happen: the connection is gone, the document moved to a
    /// new lifetime, or the handle was replaced mid-loop. The caller repairing
    /// that connection must report failure; it is still missing documents.
    NotOpened,
}

/// Preconditions that must still hold when an eager open reaches enqueue.
pub(crate) struct OpenExpectation<'a> {
    /// The document lifetime the injections were resolved under; a close+reopen
    /// in between invalidates them.
    pub(crate) incarnation: u64,
    /// The connection this open is FOR, when the caller is repairing a specific
    /// one — the respawn re-open is claimed under a key and its barrier signals
    /// for that key.
    ///
    /// Naming it does two things the `None` case does not: the open is ACQUIRED
    /// by that key rather than by whatever the host routes to (a config change
    /// that re-roots the host would otherwise repair a different connection
    /// while the claimed one stays empty and its barrier reports success), and
    /// the host is first checked to actually belong there, so a caller may ask
    /// about a host without risking an open on the wrong connection.
    ///
    /// `None` opens wherever the host routes now, spawning if needed, which is
    /// what every other caller wants.
    pub(crate) connection: Option<&'a ConnectionKey>,
    /// Expected key for a normal eager batch. Unlike `connection`, this does
    /// not force a ready-only repair; it rejects a race that reacquires a
    /// different key after the group was formed.
    pub(crate) expected_connection: Option<ConnectionKey>,
    /// A respawn repair must still describe the revision it resolved. Ordinary
    /// deferred opens instead take their content from the latest-content cache.
    pub(crate) revision: Option<OpenRevision<'a>>,
}

/// Caller-owned document access for a revision-bound repair. Routing-provider
/// requests and connection acquisition finish before the side effect lock is taken.
/// Queue-time workspace-folder announcements and connection liveness checks
/// stay inside the edit/lifecycle critical section with the document enqueue.
pub(crate) struct OpenRevision<'a> {
    pub(crate) content_version: u64,
    pub(crate) side_effect_lock: &'a tokio::sync::Mutex<()>,
    /// The caller also rejects retired query generations and reloads in progress.
    pub(crate) read: &'a (dyn Fn() -> Option<super::super::HostRevision> + Send + Sync),
}

pub(super) struct LifecycleCleanup<'a> {
    pub(super) pool: &'a LanguageServerPool,
    pub(super) host_uri: &'a url::Url,
    pub(super) lifecycle: &'a Arc<tokio::sync::RwLock<()>>,
}

impl Drop for LifecycleCleanup<'_> {
    fn drop(&mut self) {
        if self.pool.current_host_incarnation(self.host_uri).is_none() {
            self.pool
                .remove_host_lifecycle_lock_if_unshared(self.host_uri, self.lifecycle);
        }
    }
}

impl LanguageServerPool {
    /// Await host synchronization on an existing, exact connection. Unlike an
    /// eager batch this work is not cancelled by a debounced edit, and its result
    /// can therefore complete the connection's re-open barrier (#1116).
    pub(crate) async fn reopen_host_document(
        &self,
        key: &ConnectionKey,
        config: &crate::config::settings::BridgeServerConfig,
        doc: &super::host::HostDocument<'_>,
        read: super::host::HostResolveReader<'_>,
        admit: &(dyn Fn() -> bool + Sync),
    ) -> OpenOutcome {
        // Another root's eager open can hold its host lifecycle lock for an
        // entire handshake. Exclude that document before waiting, so its
        // unrelated initialization cannot consume this connection's barrier.
        // This is read-only; repeat the routing check under the lifecycle lock
        // below before sending, because a route can change while we wait.
        if self.host_routing_by_server(doc.uri, key.server()) == Some(false)
            || self
                .resolved_connection_key(key.server(), config, doc.uri)
                .await
                != *key
        {
            return OpenOutcome::NotApplicable;
        }
        let lifecycle = self.host_lifecycle_lock(doc.uri);
        let _cleanup = LifecycleCleanup {
            pool: self,
            host_uri: doc.uri,
            lifecycle: &lifecycle,
        };
        let _guard = lifecycle.write().await;
        if !admit()
            || self.current_host_incarnation(doc.uri) != doc.revision.map(|r| r.incarnation)
            || !self.accepts_host_language(doc.uri, doc.language_id)
        {
            return OpenOutcome::NotOpened;
        }
        if self.host_routing_by_server(doc.uri, key.server()) == Some(false) {
            return OpenOutcome::NotApplicable;
        }
        let (routed, announce) = self
            .resolved_connection_key_and_marker(key.server(), config, doc.uri)
            .await;
        if &routed != key {
            return OpenOutcome::NotApplicable;
        }
        let Some(handle) = self
            .ready_connection_by_key_for_config(key, Some(config))
            .await
        else {
            return OpenOutcome::NotOpened;
        };
        if let Some(marker) = announce
            && self.announce_shared_root(&handle, &marker).await.is_err()
        {
            return OpenOutcome::NotOpened;
        }
        if self
            .apply_host_routing_workspace_folders(doc.uri, key.server(), &handle)
            .await
            .is_err()
        {
            return OpenOutcome::NotOpened;
        }
        let connections = self.connections().await;
        if !connections.get(key).is_some_and(|current| {
            Arc::ptr_eq(current, &handle) && current.state() == ConnectionState::Ready
        }) {
            return OpenOutcome::NotOpened;
        }
        let mut docs = self.host_documents().await;
        let Some(current) = read(doc.uri) else {
            return OpenOutcome::NotApplicable;
        };
        if !admit()
            || Some(current.revision.incarnation) != doc.revision.map(|r| r.incarnation)
            || current.language_id != doc.language_id
        {
            return OpenOutcome::NotOpened;
        }
        if self.host_routing_by_server(doc.uri, key.server()) == Some(false)
            || self.is_host_routing_suppressed(doc.uri, key)
        {
            return OpenOutcome::NotApplicable;
        }
        let current = super::host::HostDocument {
            uri: doc.uri,
            language_id: &current.language_id,
            text: &current.text,
            revision: Some(current.revision),
        };
        match super::host::sync_host_document(
            &mut ConnectionHandleSender(&handle),
            &mut docs,
            &current,
            None,
            key,
        )
        .await
        {
            Ok(()) => OpenOutcome::Opened,
            Err(_) => OpenOutcome::NotOpened,
        }
    }

    /// Enqueue opens for resolved virtual documents so analysis can start
    /// before the first request. A revision expectation also synchronizes
    /// changed content on documents already open on this connection.
    ///
    /// Return `NotOpened` when a required enqueue fails or the expected
    /// document/connection becomes stale. Individual enqueue failures allow
    /// other injections to proceed, but the batch remains incomplete.
    pub(crate) async fn eager_open_virtual_documents(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        host_uri: &url::Url,
        host_uri_lsp: &tower_lsp_server::ls_types::Uri,
        expect: OpenExpectation<'_>,
        injections: Vec<crate::lsp::bridge::coordinator::BridgeInjection>,
    ) -> OpenOutcome {
        let OpenExpectation {
            incarnation: expected_incarnation,
            connection: expected_key,
            expected_connection,
            revision,
        } = expect;
        // Routing decisions for injected documents are cached by virtual URI.
        // Use one of those URIs for connection acquisition; resolving from the
        // host URI would miss an explicit `workspaceFolders: []` answer.
        let routing_uri = injections
            .first()
            .and_then(|injection| {
                let virtual_uri = VirtualDocumentUri::new(
                    host_uri_lsp,
                    &injection.language,
                    &injection.region_id,
                );
                url::Url::parse(&virtual_uri.to_uri_string()).ok()
            })
            .unwrap_or_else(|| host_uri.clone());
        // A caller repairing a NAMED connection is acquired BY KEY. Resolving
        // from `host_uri` would find whatever that host routes to *now*, which
        // after a re-rooting config change is a different connection — and then
        // the named one, the one whose barrier is about to be signalled and whose
        // token a routed command carries, is never repaired at all. Ready-only
        // and never spawning: this repairs a connection that exists, and a named
        // connection that has since died has nothing to restore.
        let handle = match expected_key {
            Some(key) => {
                // Does this host belong to the connection being repaired?
                // Acquiring by key cannot answer that: the lookup succeeds for
                // the key no matter which host asked, so a caller sweeping
                // several hosts would open documents rooted elsewhere onto this
                // connection. Resolve where the host actually routes and
                // compare. Read-only — unlike the `None` arm below it never
                // spawns, so asking about a host that belongs to some other
                // root cannot bring that root's server up.
                let (routes_to, announce) = self
                    .resolved_connection_key_and_marker(server_name, server_config, &routing_uri)
                    .await;
                if &routes_to != key {
                    log::debug!(
                        target: "kakehashi::bridge",
                        "Eager open: {host_uri} routes to {routes_to}, not the \
                         requested {key}; it supplies nothing for that connection"
                    );
                    return OpenOutcome::NotApplicable;
                }
                match self
                    .ready_connection_by_key_for_config(key, Some(server_config))
                    .await
                {
                    // A shared connection may not know this host's root yet —
                    // a respawned one regrows its folders, and a consolidated
                    // divert's root was never announced to it. The ordinary
                    // acquire announces before the caller's didOpen; a repair
                    // by key must do the same, or the server analyzes the
                    // region outside every workspace folder it knows.
                    Some(handle) => {
                        if let Some(marker) = announce
                            && let Err(e) = self.announce_shared_root(&handle, &marker).await
                        {
                            log::debug!(
                                target: "kakehashi::bridge",
                                "Eager open: could not announce {host_uri}'s root on {key}: {e}"
                            );
                            return OpenOutcome::NotOpened;
                        }
                        handle
                    }
                    None => {
                        log::debug!(
                            target: "kakehashi::bridge",
                            "Eager open: connection {key} is gone; nothing to repair for \
                             {} injections",
                            injections.len()
                        );
                        return OpenOutcome::NotOpened;
                    }
                }
            }
            // Open wherever this host routes now, spawning if needed.
            None => match self
                .get_or_create_connection_wait_ready(
                    server_name,
                    server_config,
                    Some(&routing_uri),
                    Duration::from_secs(INIT_TIMEOUT_SECS),
                )
                .await
            {
                Ok(h) => {
                    let capability_fallback = if let Some(expected) =
                        expected_connection.as_ref().filter(|expected| {
                            h.key() != *expected && expected.is_shared() && !h.key().is_shared()
                        }) {
                        // A shared connection can legitimately divert to a
                        // per-root key after it is Ready but lacks
                        // workspace-folder change support. Confirm that the
                        // routing decision itself is still the expected
                        // shared key before accepting that fallback.
                        self.resolved_connection_key(server_name, server_config, &routing_uri)
                            .await
                            == *expected
                    } else {
                        false
                    };
                    if expected_connection
                        .as_ref()
                        .is_some_and(|expected| h.key() != expected)
                        && !capability_fallback
                    {
                        log::debug!(
                            target: "kakehashi::bridge",
                            "Eager open: routing changed from expected {} to {}",
                            expected_connection.as_ref().unwrap(),
                            h.key()
                        );
                        return OpenOutcome::NotApplicable;
                    }
                    h
                }
                Err(e) => {
                    log::debug!(
                        target: "kakehashi::bridge",
                        "Eager open: server {} not ready, skipping didOpen for {} injections: {}",
                        server_name,
                        injections.len(),
                        e
                    );
                    return OpenOutcome::NotOpened;
                }
            },
        };

        // The by-key lookup returns the connection stored under that key, so
        // comparing `handle.key()` to `expected_key` again could never fail —
        // the question that CAN fail ("does this host route here?") is asked
        // above, before the lookup.
        let connection_key = handle.key().clone();
        let mut sender = ConnectionHandleSender(&handle);
        // Every injection's didOpen must actually be enqueued before this counts
        // as a completed open.
        let mut enqueued_all = true;

        let Some(lifecycle) = self.existing_host_lifecycle_lock(host_uri) else {
            // The host closed underneath us; nothing to open.
            return OpenOutcome::NotOpened;
        };
        let _lifecycle_cleanup = LifecycleCleanup {
            pool: self,
            host_uri,
            lifecycle: &lifecycle,
        };
        let is_superseded = || {
            revision.as_ref().is_some_and(|revision| {
                (revision.read)()
                    != Some(super::super::HostRevision {
                        incarnation: expected_incarnation,
                        content_version: revision.content_version,
                    })
            })
        };
        // Waited for before any lock is taken, because an edit needs those, and side
        // by side, so that a block the peer is slow with holds up no other.
        let mut prepared: FuturesUnordered<_> = injections
            .into_iter()
            .map(|injection| async move {
                let prepared = match &injection.question {
                    Some(question) => Some(question.prepared().await),
                    None => None,
                };
                (injection, prepared.transpose())
            })
            .collect();
        while let Some((injection, prepared)) = prepared.next().await {
            let Ok(prepared) = prepared else {
                // Without a text there is nothing to open. If the question was
                // replaced, the pass that asked it is run again.
                enqueued_all &= injection.question.is_some_and(|it| it.has_failed());
                continue;
            };
            let prepared_text = prepared.map(|prepared| {
                RequestText::prepared(
                    injection.content.as_str().into(),
                    crate::cancel::CancelToken::default(),
                    Some(prepared),
                )
            });
            // Hold the host cache guard through didOpen. didClose/reopen replaces
            // this entry, so it either linearizes after this open (and closes the
            // tracked virtual document) or wins first and makes this stale batch
            // stop without opening old content.
            // EXCLUSIVE: this opens virtual documents, so it must linearize
            // against close/reopen the same way the transitions do.
            //
            // A host request or another server's handshake can hold it for as
            // long as `INIT_TIMEOUT_SECS`. A repair must not wait for it while it
            // holds the side effect lock: the document's parses, saves and diagnostics
            // would wait as long. It therefore waits for each lock without
            // holding the other. Once it has waited for the lifecycle lock it
            // keeps it, or overlapping host requests could keep it out for good,
            // and only tries the side effect lock, because open and close take the two in
            // the other order. If the side effect lock is busy just then, it starts over.
            let (_side_effect_guard, lifecycle_guard) = match revision.as_ref() {
                Some(revision) => loop {
                    let side_effect_guard = revision.side_effect_lock.lock().await;
                    if is_superseded() {
                        return OpenOutcome::NotOpened;
                    }
                    if let Ok(lifecycle_guard) = lifecycle.try_write() {
                        break (Some(side_effect_guard), lifecycle_guard);
                    }
                    drop(side_effect_guard);
                    let lifecycle_guard = lifecycle.write().await;
                    if is_superseded() {
                        return OpenOutcome::NotOpened;
                    }
                    if let Ok(side_effect_guard) = revision.side_effect_lock.try_lock() {
                        break (Some(side_effect_guard), lifecycle_guard);
                    }
                },
                None => (None, lifecycle.write().await),
            };
            let current_incarnation = self.current_host_incarnation(host_uri);
            if current_incarnation != Some(expected_incarnation) {
                drop(lifecycle_guard);
                // The document was reopened under a new lifetime; these
                // injections are stale. Nothing further is opened.
                return OpenOutcome::NotOpened;
            }
            let virtual_uri =
                VirtualDocumentUri::new(host_uri_lsp, &injection.language, &injection.region_id);
            let Ok(routing_uri) = url::Url::parse(&virtual_uri.to_uri_string()) else {
                enqueued_all = false;
                drop(lifecycle_guard);
                continue;
            };
            if self
                .host_routing_by_server(&routing_uri, server_name)
                .is_some_and(|enabled| !enabled)
            {
                drop(lifecycle_guard);
                continue;
            }
            // This applies an already-decided route through notifications; it
            // does not await a routing-provider response. Keep these enqueues
            // serialized with the following document open and host close. Both
            // this operation and the open below need the pool's connection lock
            // to reject a replaced handle before sending.
            if let Err(error) = self
                .apply_host_routing_workspace_folders(&routing_uri, server_name, &handle)
                .await
            {
                log::debug!(
                    target: "kakehashi::bridge::routing",
                    "Failed to apply virtual routing workspace folders for {} on {}: {}",
                    routing_uri,
                    server_name,
                    error
                );
                enqueued_all = false;
                drop(lifecycle_guard);
                continue;
            }

            // Verify `handle` is still the pool's LIVE connection for its key and
            // claim + didOpen this ONE injection under the `connections` lock,
            // then release before the next iteration — the same respawn guard the
            // request (execute.rs) and host (host.rs) paths use, scoped per
            // injection so the (best-effort, possibly many-region) eager open
            // never holds the pool lock across the whole loop and stalls
            // unrelated requests/spawns/cancels. Without the guard, a concurrent
            // respawn (get_or_create's SpawnNew branch) that purged this key's
            // tracker could let a claim through the dead handle, marking the doc
            // open while the fresh process never received the didOpen. Lock order
            // connections → document tracker matches the respawn purge. If a
            // respawn replaced the handle mid-loop, stop: the purge lets the next
            // real request re-open cleanly.
            let connections = self.connections().await;
            if !connections.get(&connection_key).is_some_and(|current| {
                Arc::ptr_eq(current, &handle) && current.state() == ConnectionState::Ready
            }) {
                log::debug!(
                    target: "kakehashi::bridge",
                    "Eager open: connection {} replaced mid-loop; stopping",
                    connection_key
                );
                // A respawn replaced the handle; the purge lets the next real
                // request re-open cleanly, but THIS open did not finish.
                return OpenOutcome::NotOpened;
            }

            // Neither edits nor reloads wait for the side effect lock. Recheck after the awaited
            // locks, before this connection can receive old snapshot content.
            if is_superseded() {
                return OpenOutcome::NotOpened;
            }

            let opened = if let Some(text) = &prepared_text {
                self.ensure_document_holds_request_text(
                    &mut sender,
                    host_uri,
                    &virtual_uri,
                    text,
                    &connection_key,
                )
                .await
            } else if revision.is_some() {
                self.ensure_document_opened_from_snapshot(
                    &mut sender,
                    host_uri,
                    &virtual_uri,
                    &injection.content,
                    &connection_key,
                )
                .await
            } else {
                self.ensure_document_opened(
                    &mut sender,
                    host_uri,
                    &virtual_uri,
                    &injection.content,
                    &connection_key,
                )
                .await
            };
            // The query set can also change while opening. The connection
            // guard orders sends, but a changed query set is not caught up.
            if is_superseded() {
                return OpenOutcome::NotOpened;
            }

            if let Err(e) = opened {
                log::debug!(
                    target: "kakehashi::bridge",
                    "Eager open: failed to open {} on {}: {}",
                    virtual_uri.to_uri_string(),
                    server_name,
                    e
                );
                // Keep opening the rest — one region failing does not make the
                // others unopenable — but do NOT report success. A claim that
                // did not settle, a full outbound queue, or a claim invalidated
                // mid-enqueue each mean this connection is missing a document it
                // should have, and a caller repairing it must hear so: that is
                // exactly the state in which releasing a command produces the
                // out-of-order delivery the barrier exists to prevent.
                enqueued_all = false;
            }
        }
        if enqueued_all {
            OpenOutcome::Opened
        } else {
            OpenOutcome::NotOpened
        }
    }

    /// Sync the real host document to a `_self` host-bridge server
    /// (host-document-bridge) outside any request: `sync_host_document` sends
    /// `didOpen` the first time, a full-text `didChange` when the text changed
    /// since the last sync, and nothing when it did not. Both the eager open on
    /// host `didOpen` (#429) and the debounced on-edit re-sync (#431) run through
    /// here, so a push-only host server (no `textDocument/diagnostic` support)
    /// analyzes and pushes diagnostics for the current text without waiting for
    /// a host-bridged request. Fire-and-forget: failures are logged at debug and
    /// never propagated.
    /// `doc.revision` must be `Some`: the lifetime the sync was scheduled in.
    pub(crate) async fn eager_open_host_document(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        doc: &super::host::HostDocument<'_>,
        live_text_reader: Option<super::host::HostTextReaderRef<'_>>,
    ) {
        let host_uri = doc.uri;
        let lifecycle = self.host_lifecycle_lock(host_uri);
        let _lifecycle_guard = lifecycle.write().await;
        if !self.accepts_host_language(host_uri, doc.language_id) {
            return;
        }
        let handle = match self
            .get_or_create_connection_wait_ready(
                server_name,
                server_config,
                Some(host_uri),
                Duration::from_secs(INIT_TIMEOUT_SECS),
            )
            .await
        {
            Ok(h) => h,
            Err(e) => {
                log::debug!(
                    target: "kakehashi::bridge",
                    "Eager host sync: server {} not ready for {}: {}",
                    server_name,
                    host_uri,
                    e
                );
                return;
            }
        };

        // Borrow the key (no clone) — both `connections.get` and `sync_host_document`
        // take it by reference, like `execute_host_request`.
        let connection_key = handle.key();
        if let Some(enabled) = self.host_routing_by_server(host_uri, server_name) {
            if enabled {
                self.set_host_routing_decided(host_uri, connection_key);
            } else {
                self.set_host_routing_suppressed(host_uri, connection_key);
                return;
            }
        }
        if let Err(error) = self
            .apply_host_routing_workspace_folders(host_uri, server_name, &handle)
            .await
        {
            log::debug!(
                target: "kakehashi::bridge::routing",
                "Failed to apply routing workspace folders for {} on {}: {}",
                host_uri,
                server_name,
                error
            );
            return;
        }
        // Serialize the routing decision with lazy host sync. A request that
        // arrives while routing is in flight must not open the document before
        // the eager path can honor a suppressing answer.
        // The host-layer eager open is the first live consumer of the
        // downstream routing protocol. The provider-selection and decision
        // cache layers will widen this projection; this initial slice already
        // makes an advertised server able to suppress its own document open.
        let workspace_markers = server_config
            .workspace_markers
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|marker| serde_json::to_value(marker).expect("RootMarker is serializable"))
            .collect();
        let routing_params = RoutingParams {
            text_document: RoutingTextDocument {
                uri: host_uri.to_string(),
                language_id: doc.language_id.to_string(),
                host: None,
            },
            language_servers: BTreeMap::from([(
                server_name.to_string(),
                RoutingLanguageServer {
                    languages: server_config.languages.clone().unwrap_or_default(),
                    workspace_markers,
                    prefer_shared_instance: server_config.prefer_shared_instance.unwrap_or(false),
                },
            )]),
        };
        let already_open = self
            .is_host_document_opened_on_connection(host_uri, connection_key)
            .await;
        if !already_open && !self.is_host_routing_decided(host_uri, connection_key) {
            match handle.request_routing(routing_params).await {
                Ok(Some(answer)) => {
                    let connections = self.connections().await;
                    if !connections.get(connection_key).is_some_and(|current| {
                        Arc::ptr_eq(current, &handle) && current.state() == ConnectionState::Ready
                    }) {
                        return;
                    }
                    if answer
                        .routing
                        .get(server_name)
                        .and_then(|entry| entry.enabled)
                        != Some(false)
                    {
                        // The current connection remains eligible to receive
                        // the normal eager open below.
                        self.set_host_routing_decided(host_uri, connection_key);
                    } else {
                        self.set_host_routing_suppressed(host_uri, connection_key);
                        log::debug!(
                            target: "kakehashi::bridge::routing",
                            "Routing provider suppressed host document {} on {}",
                            host_uri,
                            server_name
                        );
                        return;
                    }
                }
                Ok(_) => self.set_host_routing_decided(host_uri, connection_key),
                Err(error) => {
                    self.set_host_routing_decided(host_uri, connection_key);
                    log::debug!(
                        target: "kakehashi::bridge::routing",
                        "Routing query failed for {} on {}: {}",
                        host_uri,
                        server_name,
                        error
                    );
                }
            }
        }
        // Sync (didOpen, didChange, or nothing) under the `connections` +
        // `host_documents` locks in that order, with the live-handle
        // `Arc::ptr_eq` check — identical to `execute_host_request`, so a
        // concurrent respawn purge cannot interleave and leave sync state the
        // replacement never saw.
        let connections = self.connections().await;
        if !connections.get(connection_key).is_some_and(|current| {
            Arc::ptr_eq(current, &handle) && current.state() == ConnectionState::Ready
        }) {
            // Replaced, or failing, since wait-ready. The purge that precedes any
            // replacement arms its re-open, which brings the new connection up to
            // date; a later eager re-sync or a request's lazy sync covers
            // anything it misses.
            return;
        }
        // Under the lifecycle lock, right before the sync: a task of a
        // superseded batch that unparks after a close and reopen would
        // otherwise open the reopened document under the lifetime's old
        // language (identical text lets the new batch fingerprint-dedup and
        // never correct it).
        if self.current_host_incarnation(host_uri) != doc.revision.map(|r| r.incarnation) {
            log::debug!(
                target: "kakehashi::bridge",
                "Eager host sync: {} was closed or reopened since this sync was scheduled; skipping",
                host_uri
            );
            return;
        }
        let mut docs = self.host_documents().await;
        let mut sender = ConnectionHandleSender(&handle);
        if let Err(e) = super::host::sync_host_document(
            &mut sender,
            &mut docs,
            doc,
            live_text_reader,
            connection_key,
        )
        .await
        {
            log::debug!(
                target: "kakehashi::bridge",
                "Eager host sync: sync failed or was refused for {} on {}: {}",
                host_uri,
                server_name,
                e
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::pool::test_helpers::*;
    use super::super::super::pool::{ConnectionState, LanguageServerPool};
    use super::super::super::protocol::VirtualDocumentUri;
    use super::{OpenExpectation, OpenOutcome};

    #[cfg(unix)]
    mod host_reopen {
        use super::*;
        use crate::lsp::bridge::text_document::host::{HostDocument, HostResolveSnapshot};
        use crate::lsp::bridge::{ConnectionKey, HostRevision};
        use std::sync::Arc;
        use url::Url;

        async fn fixture() -> (LanguageServerPool, ConnectionKey, BridgeServerConfig, Url) {
            let pool = LanguageServerPool::new();
            let key = ConnectionKey::for_server("host-server");
            let mut config = devnull_config_for_language("host-language");
            config.workspace_markers = Some(Vec::new());
            let uri = test_host_uri("host_reopen");
            pool.open_host_incarnation(&uri, 1).await;
            pool.insert_connection(
                create_handle_with_key(ConnectionState::Ready, key.clone()).await,
            )
            .await;
            (pool, key, config, uri)
        }

        fn document(uri: &Url, incarnation: u64) -> HostDocument<'_> {
            HostDocument {
                uri,
                language_id: "host-language",
                text: "original text",
                revision: Some(HostRevision {
                    incarnation,
                    content_version: 1,
                }),
            }
        }

        fn snapshot(incarnation: u64, version: u64, text: &str) -> HostResolveSnapshot {
            HostResolveSnapshot {
                text: Arc::from(text),
                language_id: "host-language".to_string(),
                revision: HostRevision {
                    incarnation,
                    content_version: version,
                },
            }
        }

        #[tokio::test]
        async fn unrelated_host_lifecycle_does_not_delay_connection_repair() {
            let (pool, routed, config, uri) = fixture().await;
            let other = ConnectionKey::new("host-server", Some("file:///other-root".into()));
            pool.insert_connection(
                create_handle_with_key(ConnectionState::Ready, other.clone()).await,
            )
            .await;
            // An eager open on this host holds the lifecycle lock throughout
            // its handshake. Repairing another root must not wait for it.
            let lifecycle = pool.host_lifecycle_lock(&uri);
            let _blocked = lifecycle.write().await;
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                pool.reopen_host_document(
                    &other,
                    &config,
                    &document(&uri, 1),
                    &|_| Some(snapshot(1, 1, "original text")),
                    &|| true,
                ),
            )
            .await
            .expect("an unrelated lifecycle must not consume the repair barrier's wait");
            assert_eq!(outcome, OpenOutcome::NotApplicable);
            assert!(
                !pool
                    .is_host_document_opened_on_connection(&uri, &other)
                    .await
            );
            assert!(
                !pool
                    .is_host_document_opened_on_connection(&uri, &routed)
                    .await
            );
        }

        #[tokio::test]
        async fn repair_does_not_open_a_host_on_another_root() {
            let (pool, routed, config, uri) = fixture().await;
            let other = ConnectionKey::new("host-server", Some("file:///other-root".into()));
            pool.insert_connection(
                create_handle_with_key(ConnectionState::Ready, other.clone()).await,
            )
            .await;
            let outcome = pool
                .reopen_host_document(
                    &other,
                    &config,
                    &document(&uri, 1),
                    &|_| Some(snapshot(1, 1, "original text")),
                    &|| true,
                )
                .await;
            assert_eq!(outcome, OpenOutcome::NotApplicable);
            assert!(
                !pool
                    .is_host_document_opened_on_connection(&uri, &other)
                    .await
            );
            assert!(
                !pool
                    .is_host_document_opened_on_connection(&uri, &routed)
                    .await
            );
            assert_eq!(pool.connections().await.len(), 2, "repair must not spawn");
        }

        #[tokio::test]
        async fn cached_server_and_connection_suppression_each_prevent_host_open() {
            for by_server in [true, false] {
                let (pool, key, config, uri) = fixture().await;
                if by_server {
                    pool.set_host_routing_by_server(&uri, key.server(), false);
                } else {
                    pool.set_host_routing_suppressed(&uri, &key);
                }
                let outcome = pool
                    .reopen_host_document(
                        &key,
                        &config,
                        &document(&uri, 1),
                        &|_| Some(snapshot(1, 1, "original text")),
                        &|| true,
                    )
                    .await;
                assert_eq!(outcome, OpenOutcome::NotApplicable, "by_server={by_server}");
                assert!(!pool.is_host_document_opened_on_connection(&uri, &key).await);
            }
        }

        #[tokio::test]
        async fn a_closed_and_reopened_host_rejects_the_old_lifetime() {
            let (pool, key, config, uri) = fixture().await;
            pool.close_host_incarnation(&uri, 1).await;
            pool.open_host_incarnation(&uri, 2).await;
            let read = |_: &Url| Some(snapshot(2, 1, "new lifetime"));
            assert_eq!(
                pool.reopen_host_document(&key, &config, &document(&uri, 1), &read, &|| true)
                    .await,
                OpenOutcome::NotOpened
            );
            assert!(!pool.is_host_document_opened_on_connection(&uri, &key).await);
            assert_eq!(
                pool.reopen_host_document(&key, &config, &document(&uri, 2), &read, &|| true)
                    .await,
                OpenOutcome::Opened
            );
            assert!(pool.is_host_document_opened_on_connection(&uri, &key).await);
        }

        #[tokio::test]
        async fn settings_changed_before_the_send_prevent_host_open() {
            use std::sync::atomic::{AtomicBool, Ordering};
            let (pool, key, config, uri) = fixture().await;
            let current_settings = AtomicBool::new(true);
            let read = |_: &Url| {
                current_settings.store(false, Ordering::SeqCst);
                Some(snapshot(1, 1, "original text"))
            };
            let admit = || current_settings.load(Ordering::SeqCst);
            assert_eq!(
                pool.reopen_host_document(&key, &config, &document(&uri, 1), &read, &admit)
                    .await,
                OpenOutcome::NotOpened
            );
            assert!(!pool.is_host_document_opened_on_connection(&uri, &key).await);
        }

        #[tokio::test]
        async fn an_absent_or_dead_connection_is_not_spawned_by_host_repair() {
            for state in [None, Some(ConnectionState::Failed)] {
                let pool = LanguageServerPool::new();
                let key = ConnectionKey::for_server("host-server");
                let mut config = devnull_config_for_language("host-language");
                config.workspace_markers = Some(Vec::new());
                let uri = test_host_uri("host_reopen_unavailable");
                pool.open_host_incarnation(&uri, 1).await;
                if let Some(state) = state {
                    pool.insert_connection(create_handle_with_key(state, key.clone()).await)
                        .await;
                }
                assert_eq!(
                    pool.reopen_host_document(
                        &key,
                        &config,
                        &document(&uri, 1),
                        &|_| { Some(snapshot(1, 1, "original text")) },
                        &|| true
                    )
                    .await,
                    OpenOutcome::NotOpened,
                    "state={state:?}"
                );
                assert!(!pool.is_host_document_opened_on_connection(&uri, &key).await);
                let connections = pool.connections().await;
                assert_eq!(connections.len(), usize::from(state.is_some()));
                if let Some(state) = state {
                    assert_eq!(connections.get(&key).unwrap().state(), state);
                }
            }
        }

        #[tokio::test]
        async fn host_repair_sends_current_text_instead_of_the_scheduled_snapshot() {
            let (pool, key, config, uri) = fixture().await;
            let read = |_: &Url| Some(snapshot(1, 2, "edited while waiting"));
            assert_eq!(
                pool.reopen_host_document(&key, &config, &document(&uri, 1), &read, &|| true)
                    .await,
                OpenOutcome::Opened
            );
            assert!(pool.is_host_document_opened_on_connection(&uri, &key).await);
            assert_eq!(
                pool.host_document_version(&uri, key.server()).await,
                Some(1)
            );
            // A later sync of the same current text must be a no-op. If the
            // repair sent its old snapshot, this would enqueue didChange v2.
            let current = HostDocument {
                text: "edited while waiting",
                revision: Some(HostRevision {
                    incarnation: 1,
                    content_version: 2,
                }),
                ..document(&uri, 1)
            };
            pool.eager_open_host_document(key.server(), &config, &current, None)
                .await;
            assert_eq!(
                pool.host_document_version(&uri, key.server()).await,
                Some(1)
            );
        }
    }

    #[rstest::rstest]
    #[case::current(1, 0, false, OpenOutcome::Opened, true)]
    #[case::superseded(2, 0, false, OpenOutcome::NotOpened, false)]
    #[case::reload_before_enqueue(1, 2, false, OpenOutcome::NotOpened, false)]
    #[case::reload_during_enqueue(1, 3, false, OpenOutcome::NotOpened, true)]
    // A region whose route is disabled skips the enqueue-time checks, so only
    // the check made on first taking the side effect lock can reject a stale repair.
    #[case::current_unrouted(1, 0, true, OpenOutcome::Opened, false)]
    #[case::superseded_unrouted(2, 0, true, OpenOutcome::NotOpened, false)]
    #[tokio::test]
    async fn repair_checks_content_revision_under_the_side_effect_lock(
        #[case] current_version: u64,
        #[case] reject_read: usize,
        #[case] unrouted: bool,
        #[case] expected: OpenOutcome,
        #[case] opened: bool,
    ) {
        let pool = LanguageServerPool::new();
        let key = crate::lsp::bridge::ConnectionKey::for_server("test-server");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(handle).await;
        let host_uri = test_host_uri("revision_repair");
        let uri = url_to_uri(&host_uri);
        pool.open_host_incarnation(&host_uri, 1).await;
        if unrouted {
            let routing_uri = url::Url::parse(
                &VirtualDocumentUri::new(&uri, "lua", TEST_ULID_LUA_0).to_uri_string(),
            )
            .unwrap();
            pool.set_host_routing_by_server(&routing_uri, "test-server", false);
        }
        let side_effect_lock = tokio::sync::Mutex::new(());
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let read = || {
            let count = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if count == reject_read {
                return None;
            }
            assert!(
                side_effect_lock.try_lock().is_err(),
                "revision must be checked while edits are serialized"
            );
            Some(crate::lsp::bridge::HostRevision {
                incarnation: 1,
                content_version: current_version,
            })
        };
        let outcome = pool
            .eager_open_virtual_documents(
                "test-server",
                &devnull_config(),
                &host_uri,
                &uri,
                OpenExpectation {
                    incarnation: 1,
                    connection: Some(&key),
                    expected_connection: None,
                    revision: Some(super::OpenRevision {
                        content_version: 1,
                        side_effect_lock: &side_effect_lock,
                        read: &read,
                    }),
                },
                vec![super::super::super::coordinator::BridgeInjection {
                    language: "lua".into(),
                    region_id: TEST_ULID_LUA_0.into(),
                    content: "print('old')".into(),
                    question: None,
                }],
            )
            .await;
        assert_eq!(outcome, expected);
        assert_eq!(
            pool.is_document_opened_on_connection(
                &VirtualDocumentUri::new(&uri, "lua", TEST_ULID_LUA_0),
                &key,
            ),
            opened
        );
        assert!(
            side_effect_lock.try_lock().is_ok(),
            "repair must release the side effect lock"
        );
    }

    /// In line for the lifecycle lock, it would hold up every later request.
    #[tokio::test]
    async fn repair_of_a_superseded_text_does_not_wait_for_a_host_request() {
        let pool = LanguageServerPool::new();
        let key = crate::lsp::bridge::ConnectionKey::for_server("test-server");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(handle).await;
        let host_uri = test_host_uri("superseded_behind_request");
        pool.open_host_incarnation(&host_uri, 1).await;
        let side_effect_lock = tokio::sync::Mutex::new(());
        let read = || {
            Some(crate::lsp::bridge::HostRevision {
                incarnation: 1,
                content_version: 2,
            })
        };

        let lifecycle = pool.host_lifecycle_lock(&host_uri);
        let _host_request = lifecycle.read().await;
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pool.eager_open_virtual_documents(
                "test-server",
                &devnull_config(),
                &host_uri,
                &url_to_uri(&host_uri),
                OpenExpectation {
                    incarnation: 1,
                    connection: Some(&key),
                    expected_connection: None,
                    revision: Some(super::OpenRevision {
                        content_version: 1,
                        side_effect_lock: &side_effect_lock,
                        read: &read,
                    }),
                },
                vec![super::super::super::coordinator::BridgeInjection {
                    language: "lua".into(),
                    region_id: TEST_ULID_LUA_0.into(),
                    content: "print('old')".into(),
                    question: None,
                }],
            ),
        )
        .await
        .expect("the repair must not wait for the request");
        assert_eq!(outcome, OpenOutcome::NotOpened);
    }

    #[tokio::test]
    async fn repair_does_not_hold_the_side_effect_lock_while_a_host_request_runs() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let key = crate::lsp::bridge::ConnectionKey::for_server("test-server");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(handle).await;
        let host_uri = test_host_uri("repair_behind_request");
        let uri = url_to_uri(&host_uri);
        pool.open_host_incarnation(&host_uri, 1).await;
        let side_effect_lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));

        let lifecycle = pool.host_lifecycle_lock(&host_uri);
        let host_request = lifecycle.read().await;
        let repair = tokio::spawn({
            let (pool, side_effect_lock) = (pool.clone(), side_effect_lock.clone());
            async move {
                let read = || {
                    Some(crate::lsp::bridge::HostRevision {
                        incarnation: 1,
                        content_version: 1,
                    })
                };
                pool.eager_open_virtual_documents(
                    "test-server",
                    &devnull_config(),
                    &host_uri,
                    &uri,
                    OpenExpectation {
                        incarnation: 1,
                        connection: Some(&key),
                        expected_connection: None,
                        revision: Some(super::OpenRevision {
                            content_version: 1,
                            side_effect_lock: &side_effect_lock,
                            read: &read,
                        }),
                    },
                    vec![super::super::super::coordinator::BridgeInjection {
                        language: "lua".into(),
                        region_id: TEST_ULID_LUA_0.into(),
                        content: "print('repaired')".into(),
                        question: None,
                    }],
                )
                .await
            }
        });
        // A second reader is refused once the repair queues for the write side.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while lifecycle.try_read().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the repair waits for the lifecycle lock");

        drop(
            tokio::time::timeout(std::time::Duration::from_secs(1), side_effect_lock.lock())
                .await
                .expect(
                    "the side effect lock must stay free while the repair waits for the request",
                ),
        );

        // The next host request is in line already, and is as slow as this one.
        let mut next_request = std::pin::pin!(lifecycle.read());
        assert!(futures::poll!(next_request.as_mut()).is_pending());
        drop(host_request);
        let repaired = tokio::time::timeout(std::time::Duration::from_secs(5), repair)
            .await
            .expect("the repair must not go to the end of the line again");
        assert_eq!(repaired.unwrap(), OpenOutcome::Opened);
    }

    /// Test that eager_open_virtual_documents marks virtual documents as opened.
    ///
    /// Given a ready server and injection data, calling eager_open_virtual_documents
    /// should result in each virtual document being marked as opened in DocumentTracker.
    #[tokio::test]
    async fn eager_open_marks_documents_as_opened() {
        let pool = LanguageServerPool::new();
        let config = devnull_config();
        let server_name = "test-server";

        // Pre-create a ready connection so eager_open_virtual_documents finds it
        let handle = create_handle_with_key(
            ConnectionState::Ready,
            crate::lsp::bridge::ConnectionKey::for_server(server_name),
        )
        .await;
        pool.insert_connection(handle).await;

        let host_uri = test_host_uri("eager_open");
        let host_uri_lsp = url_to_uri(&host_uri);
        pool.open_host_incarnation(&host_uri, 1).await;

        use super::super::super::coordinator::BridgeInjection;
        let injections = vec![
            BridgeInjection {
                language: "lua".to_string(),
                region_id: TEST_ULID_LUA_0.to_string(),
                content: "print('hello')".to_string(),
                question: None,
            },
            BridgeInjection {
                language: "lua".to_string(),
                region_id: TEST_ULID_LUA_1.to_string(),
                content: "print('world')".to_string(),
                question: None,
            },
        ];

        let outcome = pool
            .eager_open_virtual_documents(
                server_name,
                &config,
                &host_uri,
                &host_uri_lsp,
                OpenExpectation {
                    incarnation: 1,
                    connection: None,
                    expected_connection: None,
                    revision: None,
                },
                injections,
            )
            .await;
        assert_eq!(outcome, OpenOutcome::Opened);

        // Verify both virtual documents are marked as opened
        let vuri_0 = VirtualDocumentUri::new(&host_uri_lsp, "lua", TEST_ULID_LUA_0);
        let vuri_1 = VirtualDocumentUri::new(&host_uri_lsp, "lua", TEST_ULID_LUA_1);

        assert!(
            pool.is_document_opened(&vuri_0),
            "First virtual document should be marked as opened"
        );
        assert!(
            pool.is_document_opened(&vuri_1),
            "Second virtual document should be marked as opened"
        );
    }

    /// A host that has been re-rooted away from the connection being repaired
    /// supplies nothing for it — and the connection is left EMPTY rather than
    /// propped up with a document that no longer belongs to it.
    ///
    /// This is a deliberate consequence of deriving. The remembered-list design
    /// re-opened such a host on the claimed connection anyway, because the list
    /// asserted the host had been its document. Derived, current settings are
    /// the authority: the host now routes elsewhere, so this connection's
    /// correct contents are nothing, and `done` reporting success for an empty
    /// connection is accurate rather than a lie. A command still in flight
    /// against the old root fails downstream instead — the same outcome the
    /// routing ADR already accepts for a token naming a root no open document
    /// sits under.
    #[tokio::test]
    async fn a_rerooted_host_is_not_reopened_on_the_connection_it_left() {
        let pool = LanguageServerPool::new();
        let server_name = "lua_ls";
        let config = crate::lsp::bridge::pool::test_helpers::devnull_config_for_language("lua");

        // The connection the purge claimed, rooted where the host no longer
        // resolves to. It is present and Ready, so only routing refuses it.
        let claimed = crate::lsp::bridge::ConnectionKey::new(
            server_name,
            Some("file:///claimed".to_string()),
        );
        let handle = create_handle_with_key(ConnectionState::Ready, claimed.clone()).await;
        pool.insert_connection(handle).await;

        let host_uri = test_host_uri("eager_open_named_connection");
        let host_uri_lsp = url_to_uri(&host_uri);
        pool.open_host_incarnation(&host_uri, 1).await;

        use super::super::super::coordinator::BridgeInjection;
        let outcome = pool
            .eager_open_virtual_documents(
                server_name,
                &config,
                &host_uri,
                &host_uri_lsp,
                OpenExpectation {
                    incarnation: 1,
                    connection: Some(&claimed),
                    expected_connection: None,
                    revision: None,
                },
                vec![BridgeInjection {
                    language: "lua".to_string(),
                    region_id: TEST_ULID_LUA_0.to_string(),
                    content: "print('hello')".to_string(),
                    question: None,
                }],
            )
            .await;

        assert_eq!(outcome, OpenOutcome::NotApplicable);
        let vuri = VirtualDocumentUri::new(&host_uri_lsp, "lua", TEST_ULID_LUA_0);
        assert!(
            !pool.is_document_opened_on_connection(&vuri, &claimed),
            "a host that routes elsewhere must not be opened here"
        );
    }

    /// A repair BY KEY on a shared connection announces the host's root
    /// before opening, as the ordinary acquire does: a consolidated divert's
    /// root, or one a respawned shared instance has not regrown, is otherwise
    /// opened outside every folder the server knows (#968).
    #[tokio::test]
    async fn a_repair_on_the_shared_connection_announces_the_hosts_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let host_uri = url::Url::from_file_path(root.join("doc.md")).unwrap();
        let host_uri_lsp = url_to_uri(&host_uri);
        let pool = LanguageServerPool::new();
        let server_name = "lua_ls";
        let config = crate::config::settings::BridgeServerConfig {
            prefer_shared_instance: Some(true),
            ..crate::lsp::bridge::pool::test_helpers::devnull_config_for_language("lua")
        };
        let shared_key = crate::lsp::bridge::ConnectionKey::shared(server_name);
        let handle = create_handle_with_key(ConnectionState::Ready, shared_key.clone()).await;
        handle
            .dynamic_capabilities()
            .register(vec![tower_lsp_server::ls_types::Registration {
                id: "folders".to_string(),
                method: "workspace/didChangeWorkspaceFolders".to_string(),
                register_options: None,
            }]);
        pool.insert_connection(std::sync::Arc::clone(&handle)).await;
        pool.open_host_incarnation(&host_uri, 1).await;

        use super::super::super::coordinator::BridgeInjection;
        let outcome = pool
            .eager_open_virtual_documents(
                server_name,
                &config,
                &host_uri,
                &host_uri_lsp,
                OpenExpectation {
                    incarnation: 1,
                    connection: Some(&shared_key),
                    expected_connection: None,
                    revision: None,
                },
                vec![BridgeInjection {
                    language: "lua".to_string(),
                    region_id: TEST_ULID_LUA_0.to_string(),
                    content: "print('hello')".to_string(),
                    question: None,
                }],
            )
            .await;

        assert_eq!(outcome, OpenOutcome::Opened);
        let root_uri = url::Url::from_directory_path(&root).unwrap();
        let folders = handle.workspace_folders().snapshot().unwrap_or_default();
        assert!(
            folders.iter().any(|folder| {
                crate::lsp::bridge::root_markers::same_root_uri(
                    folder.uri.as_str(),
                    root_uri.as_str(),
                )
            }),
            "the host's marker root must be announced before its didOpen; got {folders:?}"
        );
    }

    /// A named connection that has since died has nothing to restore, and the
    /// caller must learn that: releasing a command onto it would hit an empty
    /// process.
    #[tokio::test]
    async fn eager_open_reports_not_opened_when_the_named_connection_is_gone() {
        let pool = LanguageServerPool::new();
        let server_name = "lua_ls";
        let config = crate::lsp::bridge::pool::test_helpers::devnull_config_for_language("lua");
        let host_uri = test_host_uri("eager_open_named_gone");
        let host_uri_lsp = url_to_uri(&host_uri);
        pool.open_host_incarnation(&host_uri, 1).await;

        use super::super::super::coordinator::BridgeInjection;
        let injections = vec![BridgeInjection {
            language: "lua".to_string(),
            region_id: TEST_ULID_LUA_0.to_string(),
            content: "print('hello')".to_string(),
            question: None,
        }];

        // The key this host routes to (client-root fallback, no marker above
        // `/test`), with NO connection under it. Naming a key the host does not
        // route to would be refused by the routing filter first and never reach
        // the acquisition this test is about.
        let gone = crate::lsp::bridge::ConnectionKey::for_server(server_name);
        let outcome = pool
            .eager_open_virtual_documents(
                server_name,
                &config,
                &host_uri,
                &host_uri_lsp,
                OpenExpectation {
                    incarnation: 1,
                    connection: Some(&gone),
                    expected_connection: None,
                    revision: None,
                },
                injections,
            )
            .await;

        assert_eq!(
            outcome,
            OpenOutcome::NotOpened,
            "a gone connection must report failure, not success"
        );
        let vuri = VirtualDocumentUri::new(&host_uri_lsp, "lua", TEST_ULID_LUA_0);
        assert!(
            !pool.is_document_opened(&vuri),
            "and must not have opened anything anywhere"
        );
    }

    /// A named connection is not enough on its own: the host must actually
    /// route there.
    ///
    /// Acquiring by key always succeeds for a key the pool holds, whichever
    /// host asked — so without this check a caller sweeping candidate hosts
    /// would open documents belonging to one root onto a connection serving
    /// another. The connection here is present and `Ready`, so the by-key
    /// acquisition WOULD hand it over; only the routing question refuses.
    #[tokio::test]
    async fn an_open_is_refused_for_a_connection_the_host_does_not_route_to() {
        let pool = LanguageServerPool::new();
        let config = devnull_config();
        let server_name = "test-server";

        // The host sits under no marker root, so it routes to the client
        // fallback — never to this marker-rooted key.
        let elsewhere = crate::lsp::bridge::ConnectionKey::new(
            server_name,
            Some("file:///elsewhere".to_string()),
        );
        let handle = create_handle_with_key(ConnectionState::Ready, elsewhere.clone()).await;
        pool.insert_connection(handle).await;

        let host_uri = test_host_uri("routes_elsewhere");
        let host_uri_lsp = url_to_uri(&host_uri);
        pool.open_host_incarnation(&host_uri, 1).await;

        use super::super::super::coordinator::BridgeInjection;
        let outcome = pool
            .eager_open_virtual_documents(
                server_name,
                &config,
                &host_uri,
                &host_uri_lsp,
                OpenExpectation {
                    incarnation: 1,
                    connection: Some(&elsewhere),
                    expected_connection: None,
                    revision: None,
                },
                vec![BridgeInjection {
                    language: "lua".to_string(),
                    region_id: TEST_ULID_LUA_0.to_string(),
                    content: "print('hello')".to_string(),
                    question: None,
                }],
            )
            .await;

        assert_eq!(outcome, OpenOutcome::NotApplicable);
        assert!(
            !pool.is_document_opened(&VirtualDocumentUri::new(
                &host_uri_lsp,
                "lua",
                TEST_ULID_LUA_0
            )),
            "nothing may be opened on a connection this host does not route to"
        );
    }

    /// The mirror of the above: when the host DOES route to the named
    /// connection, naming it opens exactly as an unnamed open would.
    #[tokio::test]
    async fn an_open_for_the_connection_the_host_routes_to_proceeds() {
        let pool = LanguageServerPool::new();
        let config = devnull_config();
        let server_name = "test-server";

        let routed_key = crate::lsp::bridge::ConnectionKey::for_server(server_name);
        let handle = create_handle_with_key(ConnectionState::Ready, routed_key.clone()).await;
        pool.insert_connection(handle).await;

        let host_uri = test_host_uri("routes_here");
        let host_uri_lsp = url_to_uri(&host_uri);
        pool.open_host_incarnation(&host_uri, 1).await;

        use super::super::super::coordinator::BridgeInjection;
        let outcome = pool
            .eager_open_virtual_documents(
                server_name,
                &config,
                &host_uri,
                &host_uri_lsp,
                OpenExpectation {
                    incarnation: 1,
                    connection: Some(&routed_key),
                    expected_connection: None,
                    revision: None,
                },
                vec![BridgeInjection {
                    language: "lua".to_string(),
                    region_id: TEST_ULID_LUA_0.to_string(),
                    content: "print('hello')".to_string(),
                    question: None,
                }],
            )
            .await;

        assert_eq!(outcome, OpenOutcome::Opened);
        assert!(pool.is_document_opened(&VirtualDocumentUri::new(
            &host_uri_lsp,
            "lua",
            TEST_ULID_LUA_0
        )));
    }

    /// Test that eager_open_virtual_documents is idempotent.
    ///
    /// Calling it twice with the same injections should not cause errors or
    /// duplicate didOpen notifications. The second call should be a no-op
    /// for already-opened documents.
    #[tokio::test]
    async fn eager_open_is_idempotent() {
        let pool = LanguageServerPool::new();
        let config = devnull_config();
        let server_name = "test-server";

        let handle = create_handle_with_key(
            ConnectionState::Ready,
            crate::lsp::bridge::ConnectionKey::for_server(server_name),
        )
        .await;
        pool.insert_connection(handle).await;

        let host_uri = test_host_uri("idempotent");
        let host_uri_lsp = url_to_uri(&host_uri);
        pool.open_host_incarnation(&host_uri, 1).await;

        use super::super::super::coordinator::BridgeInjection;
        let injections = vec![BridgeInjection {
            language: "lua".to_string(),
            region_id: TEST_ULID_LUA_0.to_string(),
            content: "print('hello')".to_string(),
            question: None,
        }];

        // First call - should open the document
        let outcome = pool
            .eager_open_virtual_documents(
                server_name,
                &config,
                &host_uri,
                &host_uri_lsp,
                OpenExpectation {
                    incarnation: 1,
                    connection: None,
                    expected_connection: None,
                    revision: None,
                },
                injections.clone(),
            )
            .await;
        assert_eq!(outcome, OpenOutcome::Opened);

        let vuri = VirtualDocumentUri::new(&host_uri_lsp, "lua", TEST_ULID_LUA_0);
        assert!(
            pool.is_document_opened(&vuri),
            "Should be opened after first call"
        );

        // Second call - should be a no-op (idempotent)
        let outcome = pool
            .eager_open_virtual_documents(
                server_name,
                &config,
                &host_uri,
                &host_uri_lsp,
                OpenExpectation {
                    incarnation: 1,
                    connection: None,
                    expected_connection: None,
                    revision: None,
                },
                injections,
            )
            .await;
        assert_eq!(
            outcome,
            OpenOutcome::Opened,
            "an idempotent re-open still reports the connection as open"
        );

        assert!(
            pool.is_document_opened(&vuri),
            "Should still be opened after second call"
        );
    }
}
