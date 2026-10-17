//! didClose notification handling for bridge connections.
//!
//! Cleans up when host documents are closed, when regions are invalidated,
//! change language or are gone from the reparsed tree, and when settings stop
//! selecting a server for a region.
//! Notifications are queued via the channel-based writer task (ls-bridge-message-ordering) for
//! FIFO ordering.

use std::io;
use std::sync::Arc;
use ulid::Ulid;
use url::Url;

use super::super::pool::{
    ConnectionHandle, ConnectionKey, ConnectionState, LanguageServerPool, NotificationSendResult,
    OpenedVirtualDoc,
};
use super::super::protocol::{VirtualDocumentUri, build_didclose_notification};

/// Which routing decisions a close forgets.
#[derive(Clone, Copy)]
enum RoutingForget {
    /// Every server's decision for the URI: the region itself is gone or
    /// replaced, so every copy of it is being closed.
    WholeUri,
    /// Only the closed connection's: other servers keep serving the same
    /// region (or stay routed away from it), and their decisions still hold.
    ThisConnection,
}

impl LanguageServerPool {
    /// Send a didClose notification for a virtual document.
    ///
    /// The connection is NOT closed after sending — it stays available for other
    /// documents. Uses the channel-based single-writer loop (ls-bridge-message-ordering) for FIFO
    /// ordering. Returns `Ok(())` on success or when no connection exists for the
    /// server (nothing to do).
    #[cfg(test)]
    pub(crate) async fn send_didclose_notification(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> io::Result<()> {
        let handle = self.connection_for_didclose(connection_key).await;
        Self::send_didclose_notification_to(handle.as_ref(), virtual_uri)
    }

    async fn connection_for_didclose(
        &self,
        connection_key: &ConnectionKey,
    ) -> Option<Arc<ConnectionHandle>> {
        let connections = self.connections().await;
        connections
            .get(connection_key)
            .filter(|handle| handle.state() == ConnectionState::Ready)
            .cloned()
    }

    fn send_didclose_notification_to(
        handle: Option<&Arc<ConnectionHandle>>,
        virtual_uri: &VirtualDocumentUri,
    ) -> io::Result<()> {
        let Some(handle) = handle else {
            return Ok(());
        };
        let uri_string = virtual_uri.to_uri_string();
        // Build and send the didClose notification via single-writer loop (ls-bridge-message-ordering)
        let Some(notification) = build_didclose_notification(&uri_string) else {
            return Ok(());
        };

        match handle.send_notification(notification) {
            NotificationSendResult::Queued => Ok(()),
            NotificationSendResult::QueueFull => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "bridge: didClose notification queue full",
            )),
            NotificationSendResult::ChannelClosed => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "bridge: didClose notification channel closed",
            )),
            NotificationSendResult::SerializationFailed => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bridge: failed to serialize didClose notification",
            )),
        }
    }

    /// Close a single scratch virtual document by URI: send didClose and remove
    /// it from all tracking state for `connection_key` (the `host_to_virtual`
    /// registration, plus the version/opened/reverse-index entries that
    /// `untrack_document` clears). A scratch URI is only ever opened against the
    /// one connection formatting that step, so per-connection untracking is complete.
    ///
    /// Used by the concatenated formatting pipeline, which opens a throwaway
    /// scratch virtual document per step (a unique URI carrying the accumulated
    /// text). The handler closes these from a single cancel-safe cleanup guard
    /// (a `Drop` that runs on a detached task) rather than per step. A queued
    /// close removes tracking; an enqueue failure retires the connection so its
    /// entire document namespace can be reopened coherently
    /// (concatenated-formatting-pipeline
    /// Decision point 7).
    ///
    /// The scratch URI is addressed directly (by URI + host) rather than looked
    /// up via the `host_to_virtual` ULID scan that
    /// [`close_invalidated_docs`](Self::close_invalidated_docs) uses. But it IS
    /// registered under its host document: `ensure_document_opened` calls
    /// `register_opened_document`, which inserts the scratch URI into
    /// `host_to_virtual` (alongside `document_versions`, `opened_documents`, and
    /// the reverse index). `untrack_document` alone does NOT remove the
    /// `host_to_virtual` entry, so we must also call `unregister_virtual_doc` —
    /// otherwise the scratch URI lingers in `host_to_virtual` until the host doc
    /// closes and gets a redundant second didClose then. Best-effort: a didClose
    /// failure is logged but never surfaced, since the pipeline must not fail on
    /// cleanup.
    pub(crate) async fn close_scratch_document(
        &self,
        host_uri: &Url,
        scratch_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) {
        let handle = self.connection_for_didclose(connection_key).await;
        let transition = self.open_transition_lock(scratch_uri, connection_key);
        let transition_guard = transition.lock().await;
        // Idempotent close: if the scratch document is no longer open, a
        // concurrent cleanup (e.g. `close_host_document`) already closed and
        // untracked it, so another `didClose` would be a redundant notification
        // the downstream server may warn about. Nothing left to do.
        if !self.is_document_opened(scratch_uri) {
            drop(transition_guard);
            self.remove_open_transition_lock_if_unshared(scratch_uri, connection_key, &transition);
            return;
        }
        // Enqueue didClose before removing the URI's tracking provenance. This
        // keeps request admission ordered with the downstream wire state: a
        // request that no longer observes this URI can only be enqueued after
        // didClose. The send itself is synchronous, so there is no cancellation
        // point between the open-state check and enqueue. A concurrent host close
        // may still enqueue a harmless duplicate close, while the detached
        // `ScratchCleanupGuard` ensures the async cleanup below completes even if
        // the original dispatch future is cancelled.
        if let Err(e) = Self::send_didclose_notification_to(handle.as_ref(), scratch_uri) {
            log::warn!(
                target: "kakehashi::bridge",
                "Failed to send didClose for scratch document {}: {}",
                scratch_uri.to_uri_string(), e
            );
            drop(transition_guard);
            self.remove_open_transition_lock_if_unshared(scratch_uri, connection_key, &transition);
            if let Some(handle) = handle {
                self.invalidate_connection_after_didclose_failure(connection_key, &handle)
                    .await;
            }
            return;
        }
        // `untrack_document` does not touch `host_to_virtual`, so remove the
        // registration added by `ensure_document_opened` explicitly.
        self.unregister_virtual_doc(host_uri, scratch_uri).await;
        self.untrack_document(scratch_uri, connection_key).await;
        drop(transition_guard);
        self.remove_open_transition_lock_if_unshared(scratch_uri, connection_key, &transition);
    }

    /// Close a single virtual document: send didClose and remove from tracking.
    ///
    /// This is the core cleanup operation used by both `close_host_document`
    /// and `close_invalidated_docs`. An enqueue failure invalidates the exact
    /// connection and purges its generation, preventing orphaned downstream and
    /// provenance state from accumulating.
    pub(crate) async fn close_single_virtual_doc(&self, doc: &OpenedVirtualDoc) {
        self.close_virtual_doc(doc, RoutingForget::WholeUri).await;
    }

    async fn close_virtual_doc(&self, doc: &OpenedVirtualDoc, forget: RoutingForget) {
        if let Ok(uri) = url::Url::parse(&doc.virtual_uri.to_uri_string()) {
            match forget {
                RoutingForget::WholeUri => self.clear_host_routing_suppression(&uri),
                RoutingForget::ThisConnection => {
                    self.clear_virtual_routing_for_connection(&uri, &doc.connection_key)
                }
            }
        }
        let handle = self.connection_for_didclose(&doc.connection_key).await;
        let transition = self.open_transition_lock(&doc.virtual_uri, &doc.connection_key);
        let transition_guard = transition.lock().await;
        if self.document_connection_generation(&doc.connection_key) != doc.connection_generation {
            drop(transition_guard);
            self.remove_open_transition_lock_if_unshared(
                &doc.virtual_uri,
                &doc.connection_key,
                &transition,
            );
            return;
        }
        if let Err(e) = Self::send_didclose_notification_to(handle.as_ref(), &doc.virtual_uri) {
            log::warn!(
                target: "kakehashi::bridge",
                "Failed to send didClose for {}: {}",
                doc.virtual_uri.to_uri_string(), e
            );
            drop(transition_guard);
            self.remove_open_transition_lock_if_unshared(
                &doc.virtual_uri,
                &doc.connection_key,
                &transition,
            );
            if let Some(handle) = handle {
                self.invalidate_connection_after_didclose_failure(&doc.connection_key, &handle)
                    .await;
            }
            return;
        }
        // Use the connection key from OpenedVirtualDoc for per-connection tracking
        self.untrack_document(&doc.virtual_uri, &doc.connection_key)
            .await;
        self.invalidate_diagnostic_document(&(
            doc.connection_key.clone(),
            doc.virtual_uri.to_uri_string(),
        ));
        drop(transition_guard);
        self.remove_open_transition_lock_if_unshared(
            &doc.virtual_uri,
            &doc.connection_key,
            &transition,
        );
    }

    /// Close all virtual documents associated with a host document, returning them.
    ///
    /// Successful didClose enqueues leave downstream connections open for other
    /// documents. An enqueue failure instead retires the affected connection so
    /// its next acquisition can reopen a coherent document namespace.
    pub(crate) async fn close_host_document(&self, host_uri: &Url) -> Vec<OpenedVirtualDoc> {
        // Fence even a first pull that snapshotted before its downstream
        // didOpen became visible in the tracker.
        self.invalidate_diagnostic_host(host_uri);
        // Whatever prepared texts its documents' connections held, the
        // host's regions closed before it included, describe nothing now.
        self.forget_prepared_history(host_uri);
        // 1. Remove and get all virtual docs for this host
        let virtual_docs = self.remove_host_virtual_docs(host_uri).await;

        if virtual_docs.is_empty() {
            return vec![];
        }

        // 2. For each virtual doc: send didClose and remove from document_versions
        for doc in &virtual_docs {
            self.close_single_virtual_doc(doc).await;
        }

        virtual_docs
    }

    /// Close invalidated virtual documents (Phase 3).
    ///
    /// When region IDs are invalidated by edits, their virtual documents become
    /// orphaned in downstream LSs. Matching docs are atomically removed from
    /// tracking and sent didClose (best effort); docs never opened are skipped.
    pub(crate) async fn close_invalidated_docs(&self, host_uri: &Url, invalidated_ulids: &[Ulid]) {
        self.clear_invalidated_virtual_contents(host_uri, invalidated_ulids);
        // Atomically remove matching docs from host_to_virtual
        let to_close = self
            .remove_matching_virtual_docs(host_uri, invalidated_ulids)
            .await;

        if to_close.is_empty() {
            // All invalidated ULIDs were never opened - nothing to close
            return;
        }

        // Send didClose and clean up tracking for each closed doc
        for doc in to_close {
            self.close_single_virtual_doc(&doc).await;
        }
    }

    /// Close the old language-bearing URI when a live region keeps its ULID but
    /// resolves to a different language after an edit.
    pub(crate) async fn close_replaced_docs(
        &self,
        host_uri: &Url,
        injections: &[crate::lsp::bridge::coordinator::BridgeInjection],
    ) -> std::collections::HashSet<String> {
        let expected_languages = injections
            .iter()
            .map(|injection| (injection.region_id.as_str(), injection.language.as_str()))
            .collect();
        let to_close = self
            .remove_replaced_virtual_docs(host_uri, &expected_languages)
            .await;
        self.clear_replaced_virtual_contents(host_uri, &to_close);
        let replaced_regions = to_close
            .iter()
            .map(|doc| doc.virtual_uri.region_id().to_string())
            .collect();
        for doc in to_close {
            self.close_single_virtual_doc(&doc).await;
        }
        replaced_regions
    }

    /// Close the host's virtual documents whose region is not among
    /// `live_regions`, the regions the current tree has, returning the region
    /// ids closed.
    ///
    /// Derived, not remembered: [`Self::close_invalidated_docs`] closes what an
    /// edit is known to end, but a region's identity across an edit is a
    /// prediction of where its node lands, and the reparsed tree decides. A
    /// node that grew at its end, or one a whole-document replacement moved,
    /// is minted under a new id while the old id stays tracked — no edit ever
    /// names it, so only asking every open document "does your region still
    /// exist?" finds it.
    ///
    /// The forwarded text of every region outside `live_regions` goes too,
    /// whether or not a document was open for it.
    ///
    /// A formatting scratch document is left to its pipeline, which closes it
    /// whatever became of the region it was copied from.
    pub(crate) async fn close_orphaned_docs(
        &self,
        host_uri: &Url,
        live_regions: &std::collections::HashSet<&str>,
    ) -> std::collections::HashSet<String> {
        self.retain_live_virtual_contents(host_uri, live_regions);
        let to_close = self
            .take_host_virtual_docs_where(host_uri, |doc| {
                let region_id = doc.virtual_uri.region_id();
                !live_regions.contains(region_id)
                    && !region_id.contains(VirtualDocumentUri::SCRATCH_ID_MARKER)
            })
            .await;
        let orphaned = to_close
            .iter()
            .map(|doc| doc.virtual_uri.region_id().to_string())
            .collect();
        for doc in to_close {
            self.close_single_virtual_doc(&doc).await;
        }
        orphaned
    }

    /// Close the host's virtual documents whose connection's server is no
    /// longer selected for them, returning what was closed. Also what closes
    /// held documents a server holds unprepared (`is_selected` then names the
    /// copies to keep: see `BridgeCoordinator::close_unprepared_held_docs`).
    ///
    /// Selection is a settings question, so nothing about the region itself
    /// changes: the region stays live and its latest contents stay recorded,
    /// since other servers may still hold it and a later re-selection reopens
    /// from those recorded contents. A formatting scratch document is taken
    /// too when its server is deselected mid-request; that step's request then
    /// fails against the closed document, and the pipeline's own cleanup finds
    /// it already closed.
    pub(crate) async fn close_deselected_docs(
        &self,
        host_uri: &Url,
        mut is_selected: impl FnMut(&OpenedVirtualDoc) -> bool,
    ) -> Vec<OpenedVirtualDoc> {
        let to_close = self
            .take_host_virtual_docs_where(host_uri, |doc| !is_selected(doc))
            .await;
        for doc in &to_close {
            self.close_virtual_doc(doc, RoutingForget::ThisConnection)
                .await;
        }
        to_close
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::bridge::pool::test_helpers::{create_handle_with_key, url_to_uri};

    /// Closing a host forgets which of its documents any connection was ever
    /// sent a prepared text of — a region closed before it included — under
    /// the host URI as the tracker spells it (percent-encoded here).
    #[tokio::test]
    async fn closing_a_host_forgets_its_prepared_history() {
        use crate::lsp::bridge::pool::{Observed, Presentation, RegionPrepare, SentText};
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let pool = LanguageServerPool::preparing();
        let host = Url::parse("file:///test/a b.md").unwrap();
        let virtual_uri =
            VirtualDocumentUri::new(&url_to_uri(&host), "lua", "01J0000000000000000000000A");
        let uri = virtual_uri.to_uri_string();
        let key = ConnectionKey::for_server("lua");
        let map = apply_prepare_result("a", &VirtualLayout::single("a"), None)
            .unwrap()
            .map;
        pool.record_sent_for_test(
            &virtual_uri,
            &key,
            SentText {
                text: "a",
                map: Some(&map),
            },
        );
        // The region closed: its record goes, the history stays.
        pool.untrack_document(&virtual_uri, &key).await;
        // Coordinates read while it held as is, placed now: the history says
        // they may be a prepared text's.
        let placed = || {
            pool.presentation(
                &uri,
                &key,
                Observed::AsIsThen,
                RegionPrepare::default(),
                "a",
            )
        };
        assert!(matches!(placed(), Presentation::Unavailable));

        pool.close_host_document(&host).await;
        assert!(matches!(placed(), Presentation::AsIs));
    }

    /// `close_scratch_document` untracks a directly-addressed scratch virtual
    /// document.
    ///
    /// The concatenated formatting pipeline opens a throwaway scratch document
    /// per step (a unique URI registered in `host_to_virtual` under its host,
    /// like any virtual doc) and must be able to close + untrack it by URI alone
    /// — without going through the `host_to_virtual` ULID scan that
    /// `close_host_document` uses. This guards the
    /// scratch lifecycle that isolates the pipeline's speculative state
    /// (concatenated-formatting-pipeline Decision point 7).
    #[tokio::test]
    async fn close_scratch_document_untracks_directly_addressed_doc() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        // A scratch URI uses a step-suffixed region_id, distinct from the
        // canonical region's virtual document.
        let scratch_uri =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "REGION-scratch-0");

        // Simulate the per-step didOpen having registered the scratch doc.
        pool.register_opened_document(&host_uri, &scratch_uri, &ConnectionKey::for_server("black"))
            .await;
        assert!(
            pool.is_document_opened(&scratch_uri),
            "scratch doc should be tracked after register"
        );

        // No connection exists for "black", so the didClose send is a no-op,
        // but the untrack must still happen so the scratch doc never lingers.
        pool.close_scratch_document(&host_uri, &scratch_uri, &ConnectionKey::for_server("black"))
            .await;

        assert!(
            !pool.is_document_opened(&scratch_uri),
            "scratch doc must be untracked after close_scratch_document"
        );

        // Idempotent: a second close (the scratch doc is already gone, e.g. a
        // concurrent close_host_document beat the per-step/sweep cleanup) is a
        // safe no-op rather than a redundant didClose.
        pool.close_scratch_document(&host_uri, &scratch_uri, &ConnectionKey::for_server("black"))
            .await;
        assert!(
            !pool.is_document_opened(&scratch_uri),
            "second close must remain a no-op"
        );
    }

    /// Deselecting one server's copy of a virtual document must leave the
    /// routing decisions of the other servers on that URI alone: those still
    /// serve (or were routed away from) the same region, and forgetting a
    /// "routed away" answer lets a request lazily open that server again.
    #[tokio::test]
    async fn close_deselected_docs_keeps_sibling_servers_routing() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "REGION");
        let routing_uri = Url::parse(&virtual_uri.to_uri_string()).unwrap();
        for server in ["ruff", "pyright"] {
            pool.register_opened_document(
                &host_uri,
                &virtual_uri,
                &ConnectionKey::for_server(server),
            )
            .await;
        }
        pool.set_host_routing_by_server(&routing_uri, "pyright", true);
        pool.set_host_routing_decided(&routing_uri, &ConnectionKey::for_server("pyright"));
        pool.set_host_routing_by_server(&routing_uri, "mypy", false);
        pool.set_host_routing_suppressed(&routing_uri, &ConnectionKey::for_server("mypy"));
        pool.set_host_routing_by_server(&routing_uri, "ruff", true);

        let closed = pool
            .close_deselected_docs(&host_uri, |doc| doc.connection_key.server() != "ruff")
            .await;

        assert_eq!(closed.len(), 1);
        assert_eq!(pool.host_routing_by_server(&routing_uri, "ruff"), None);
        assert_eq!(
            pool.host_routing_by_server(&routing_uri, "pyright"),
            Some(true)
        );
        assert!(pool.is_host_routing_decided(&routing_uri, &ConnectionKey::for_server("pyright")));
        assert_eq!(
            pool.host_routing_by_server(&routing_uri, "mypy"),
            Some(false)
        );
        assert!(pool.is_host_routing_suppressed(&routing_uri, &ConnectionKey::for_server("mypy")));
        assert_eq!(
            pool.get_all_connections_for_virtual_uri(&virtual_uri),
            vec![ConnectionKey::for_server("pyright")]
        );
    }

    /// `close_scratch_document` removes the scratch URI from `host_to_virtual`.
    ///
    /// `ensure_document_opened` registers every virtual URI (scratch included)
    /// in `host_to_virtual` via `register_opened_document`. `untrack_document`
    /// alone does not clear that map, so without the extra `unregister_virtual_doc`
    /// the scratch URI would linger under its host until the host doc closes —
    /// where it would receive a redundant second didClose. This guards that the
    /// scratch lifecycle leaves no `host_to_virtual` residue.
    #[tokio::test]
    async fn close_scratch_document_removes_host_to_virtual_registration() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let scratch_uri =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "REGION-scratch-0");

        // Same path ensure_document_opened takes: register under the host.
        pool.register_opened_document(&host_uri, &scratch_uri, &ConnectionKey::for_server("black"))
            .await;
        assert_eq!(
            pool.get_all_connections_for_virtual_uri(&scratch_uri),
            vec![ConnectionKey::for_server("black")],
            "scratch doc should be reachable via host_to_virtual after register"
        );

        pool.close_scratch_document(&host_uri, &scratch_uri, &ConnectionKey::for_server("black"))
            .await;

        // After close, the host_to_virtual registration is gone: closing the
        // host document must NOT surface the scratch doc again (no double-close).
        let remaining = pool.close_host_document(&host_uri).await;
        assert!(
            remaining
                .iter()
                .all(|d| d.virtual_uri.to_uri_string() != scratch_uri.to_uri_string()),
            "scratch doc must not linger in host_to_virtual after close_scratch_document"
        );
    }

    #[tokio::test]
    async fn close_scratch_document_purges_connection_when_enqueue_fails() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let scratch_uri =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "REGION-scratch-0");
        let key = ConnectionKey::for_server("black");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&handle)).await;
        pool.register_opened_document(&host_uri, &scratch_uri, &key)
            .await;
        handle.cancel_writer_for_test().await;

        pool.close_scratch_document(&host_uri, &scratch_uri, &key)
            .await;

        assert!(!pool.is_document_opened(&scratch_uri));
        assert!(pool.connections().await.get(&key).is_none());
    }

    #[tokio::test]
    async fn close_virtual_document_purges_connection_when_enqueue_fails() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "REGION");
        let key = ConnectionKey::for_server("lua_ls");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&handle)).await;
        pool.register_opened_document(&host_uri, &virtual_uri, &key)
            .await;
        let doc = pool
            .host_virtual_docs(&host_uri)
            .await
            .into_iter()
            .next()
            .expect("registered document should be available for close");
        handle.cancel_writer_for_test().await;
        assert_eq!(handle.state(), ConnectionState::Ready);
        assert_eq!(
            pool.document_connection_generation(&key),
            doc.connection_generation
        );
        assert_eq!(
            pool.send_didclose_notification(&virtual_uri, &key)
                .await
                .expect_err("closed writer must reject didClose")
                .kind(),
            io::ErrorKind::BrokenPipe
        );

        pool.close_single_virtual_doc(&doc).await;

        assert!(!pool.is_document_opened(&virtual_uri));
        assert!(pool.connections().await.get(&key).is_none());
    }

    #[tokio::test]
    async fn didclose_failure_invalidates_the_exact_ready_connection() {
        use futures::FutureExt;

        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "REGION");
        let key = ConnectionKey::for_server("lua_ls");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&handle)).await;
        pool.register_opened_document(&host_uri, &virtual_uri, &key)
            .await;
        let host_documents = pool.host_documents().await;
        let mut invalidation =
            std::pin::pin!(pool.invalidate_connection_after_didclose_failure(&key, &handle));

        assert!(
            invalidation.as_mut().now_or_never().is_none(),
            "invalidation should wait for host-document cleanup"
        );
        assert_eq!(
            handle.state(),
            ConnectionState::Failed,
            "cancellation during cleanup must leave the connection retryable"
        );
        drop(host_documents);
        assert!(invalidation.await);

        assert!(!pool.is_document_opened(&virtual_uri));
        assert!(pool.connections().await.get(&key).is_none());
    }

    #[tokio::test]
    async fn delayed_close_failure_does_not_invalidate_a_replacement() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("lua_ls");
        let failed = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&failed)).await;
        let generation = pool.document_connection_generation(&key);
        let replacement = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&replacement)).await;

        assert!(
            !pool
                .invalidate_connection_after_didclose_failure(&key, &failed)
                .await,
            "delayed cleanup must reject a replaced handle"
        );

        let connections = pool.connections().await;
        assert!(
            connections
                .get(&key)
                .is_some_and(|current| { Arc::ptr_eq(current, &replacement) })
        );
        assert_eq!(pool.document_connection_generation(&key), generation);
    }

    #[tokio::test]
    async fn cancelled_close_recovery_still_retires_the_failed_process() {
        use futures::FutureExt;

        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("lua_ls");
        let failed = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&failed)).await;
        failed.cancel_writer_for_test().await;
        let host_documents = pool.host_documents().await;
        // Boxed rather than `pin!`: dropping a stack-pinned `Pin<&mut _>` would
        // leave the future alive until scope end, so it would never be cancelled.
        let mut invalidation =
            Box::pin(pool.invalidate_connection_after_didclose_failure(&key, &failed));

        assert!(invalidation.as_mut().now_or_never().is_none());
        assert_eq!(failed.state(), ConnectionState::Failed);
        drop(invalidation);
        drop(host_documents);

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while failed.state() != ConnectionState::Closed {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached teardown must close the failed handle after cleanup cancellation");
    }

    /// A scratch URI is distinct from the canonical region URI, so an
    /// already-open canonical document does NOT suppress the scratch `didOpen`.
    ///
    /// This is the crux of the stale-content fix: when the canonical region
    /// document is already open for a server (e.g. after a prior hover), the
    /// formatting step targets a *different* URI, so `ensure_document_opened`
    /// (gated on `is_document_opened`) still sends a fresh `didOpen` carrying the
    /// current accumulated text rather than reusing the stale open document.
    #[tokio::test]
    async fn scratch_uri_is_not_suppressed_by_open_canonical_document() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let canonical_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "REGION");
        let scratch_uri =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", "REGION-scratch-0");

        // Canonical region document already open downstream (the bug trigger).
        pool.register_opened_document(
            &host_uri,
            &canonical_uri,
            &ConnectionKey::for_server("black"),
        )
        .await;

        assert!(
            pool.is_document_opened(&canonical_uri),
            "canonical doc is open"
        );
        assert!(
            !pool.is_document_opened(&scratch_uri),
            "scratch doc must be seen as NOT open so a fresh didOpen carries the current text"
        );
    }
}
