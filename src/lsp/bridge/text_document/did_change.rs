//! didChange notification handling for bridge connections.
//!
//! This module provides didChange notification forwarding for downstream language servers,
//! propagating document changes from host documents to their virtual documents.
//!
//! # Single-Writer Loop (ls-bridge-message-ordering)
//!
//! This handler uses `send_notification()` to queue didChange notifications via the
//! channel-based writer task. This replaces the previous `tokio::spawn` fire-and-forget
//! pattern that could violate FIFO ordering.

use std::str::FromStr;
use std::sync::Arc;

use tower_lsp_server::ls_types::{
    DidChangeTextDocumentParams, TextDocumentContentChangeEvent, Uri,
    VersionedTextDocumentIdentifier,
};
use url::Url;

use super::super::pool::{
    BlockText, ConnectionHandle, ConnectionState, LanguageServerPool, NotificationSendResult,
};
use super::super::prepare::{Forwarded, Question};
use super::super::protocol::{JsonRpcNotification, VirtualDocumentUri};

impl LanguageServerPool {
    /// Send `didChange` to every already-opened virtual document for `host_uri`,
    /// skipping those that a peer prepares ([`Self::forward_prepared_block`]) and
    /// injections that haven't been opened yet (`didOpen` happens on
    /// their first request). Uses full content sync for simplicity. Returns
    /// false if any attempted enqueue fails, leaving its sent fingerprint old
    /// so a synchronization waiter can retry, or if a peer was asked about a
    /// block meanwhile, whose text this pass then has not sent.
    ///
    /// Notifications go through `send_notification()` (single writer task,
    /// ls-bridge-message-ordering) for FIFO order — fire-and-forget but no reordering.
    // TODO: switch to TextDocumentSyncKind::Incremental for large documents.
    pub(crate) async fn forward_didchange_to_opened_docs(
        &self,
        host_uri: &Url,
        incarnation: u64,
        injections: &[crate::lsp::bridge::coordinator::BridgeInjection],
    ) -> bool {
        // Convert host_uri to lsp_types::Uri for bridge protocol functions
        let host_uri_lsp = match crate::lsp::lsp_impl::url_to_uri(host_uri) {
            Ok(uri) => uri,
            Err(e) => {
                log::warn!(
                    target: "kakehashi::bridge",
                    "Failed to convert host URI, skipping didChange: {}",
                    e
                );
                return false;
            }
        };

        let mut synchronized = true;
        // For each injection, check if it's actually opened and send didChange
        for injection in injections {
            if injection.question.is_some() {
                continue;
            }
            // Publish the latest content even when no downstream document is
            // open yet. An eager open may still be awaiting the server
            // handshake with an older snapshot; its didOpen consumes
            // this value after taking the per-document transition. Keep the
            // value after didOpen so a respawned server also reopens from the
            // latest host content; unchanged edits avoid replacing it. A
            // request that waited as long is checked against it instead, and
            // does not open the document if its own text is older.
            self.record_latest_virtual_content(
                host_uri,
                incarnation,
                &injection.language,
                &injection.region_id,
                &injection.content,
            );
            let virtual_uri =
                VirtualDocumentUri::new(&host_uri_lsp, &injection.language, &injection.region_id);

            let forwarded = self
                .forward_block(host_uri, &virtual_uri, (&injection.content).into(), None)
                .await;
            synchronized &= forwarded == Forwarded::Done;
        }
        synchronized
    }

    /// Send the servers that have a block's document open, or are opening it,
    /// its new text, which comes from `question` if a peer prepares it.
    pub(in crate::lsp::bridge) async fn forward_block(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        text: BlockText<'_>,
        question: Option<&Arc<Question>>,
    ) -> Forwarded {
        let mut forwarded = Forwarded::Done;
        // Include pre-send claims, then serialize behind their didOpen
        // transition. Otherwise an edit in the claim→enqueue window would
        // be dropped and the downstream document could remain stale.
        // Multiple servers may handle the same language (e.g., emmylua and
        // lua_ls), and one server may back several workspace roots (#382).
        let connection_keys = self.connections_opening_or_opened(virtual_uri).await;

        for connection_key in connection_keys {
            // Match didOpen's connections→transition order. Hold the map only
            // until this generation owns the transition: a respawn also waits
            // on that transition before purging the old generation, so the
            // cloned handle stays pinned without blocking unrelated map users
            // during the version/fingerprint awaits below.
            let connections = self.connections().await;
            let Some(handle) = connections
                .get(&connection_key)
                .filter(|handle| handle.state() == ConnectionState::Ready)
                .cloned()
            else {
                continue;
            };
            let transition = self.open_transition_lock(virtual_uri, &connection_key);
            let transition_guard = transition.lock().await;
            drop(connections);
            if !self.is_document_opened_on_connection(virtual_uri, &connection_key) {
                drop(transition_guard);
                self.remove_open_transition_lock_if_unshared(
                    virtual_uri,
                    &connection_key,
                    &transition,
                );
                continue;
            }

            if !self.may_send(host_uri, virtual_uri, question) {
                forwarded = Forwarded::Overtaken;
                continue;
            }

            // Per-connection filter (returns None if this connection hasn't
            // registered the doc) AND content guard: skip the re-send when this
            // region's extracted content is unchanged since the last didChange to
            // this connection, so a position-only host edit doesn't re-analyze
            // every region (#422). Mirrors the host path's fingerprint guard.
            let Some(version) = self
                .increment_version_if_content_changed(virtual_uri, &connection_key, text)
                .await
            else {
                continue;
            };

            // Send didChange notification via single-writer loop (ls-bridge-message-ordering).
            // This is non-blocking and maintains FIFO ordering.
            let send_result = Self::send_didchange_for_virtual_doc(
                &handle,
                &virtual_uri.to_uri_string(),
                text,
                version,
            );
            // Record the fingerprint ONLY on a confirmed enqueue (#422): a dropped
            // send (full/closed queue) must leave no fingerprint for this content
            // so the next edit or request re-sends, rather than marking content
            // the server never received.
            if matches!(send_result, NotificationSendResult::Queued) {
                self.record_sent_content_fingerprint(virtual_uri, &connection_key, text, version)
                    .await;
            } else {
                self.take_back_unsent_version(virtual_uri, &connection_key, version);
                forwarded = Forwarded::NotQueued;
            }
            drop(transition_guard);
        }
        forwarded
    }

    /// Send a didChange notification for a virtual document, returning the
    /// enqueue outcome.
    ///
    /// Uses the channel-based single-writer loop (ls-bridge-message-ordering): non-blocking, and
    /// if the queue is full the notification is dropped with a warning log. The
    /// returned [`NotificationSendResult`] lets the caller record the content
    /// fingerprint only on a confirmed `Queued` enqueue (#422).
    pub(super) fn send_didchange_for_virtual_doc(
        handle: &Arc<ConnectionHandle>,
        virtual_uri: &str,
        content: BlockText<'_>,
        version: i32,
    ) -> NotificationSendResult {
        let uri = match Uri::from_str(virtual_uri) {
            Ok(u) => u,
            Err(e) => {
                log::warn!(
                    target: "kakehashi::bridge",
                    "Skipping didChange for invalid URI '{}': {}", virtual_uri, e
                );
                // Nothing was enqueued; treat as a non-`Queued` outcome so the caller
                // does not record a fingerprint for content the server never received.
                return NotificationSendResult::SerializationFailed;
            }
        };

        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier::new(uri, version),
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: content.text().to_string(),
            }],
        };

        let notification = JsonRpcNotification::new("textDocument/didChange", params);

        // Send via the single-writer loop (non-blocking, fire-and-forget).
        handle.send_notification(notification)
    }
}
