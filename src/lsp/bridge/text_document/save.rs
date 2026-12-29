//! willSave / didSave notification fan-out to virtual-document servers (#357).
//!
//! willSave and didSave concern the *host* document, but virt-bridge servers
//! only know the per-injection virtual documents projected from it. We forward
//! these save-time notifications to every virtual document currently open for
//! the host, rewriting the URI to the **virtual** one, so a virt server that
//! opts into save hooks can react to the host save.
//!
//! Notifications only — `willSaveWaitUntil` stays host-only: its returned edits
//! would need virtual→host translation and cross-region aggregation that overlap
//! the concatenated formatting pipeline (see host-document-bridge).
//!
//! Fire-and-forget: only servers that already have the virtual document open and
//! that advertise the capability are notified; no lazy spawn.

use tower_lsp_server::ls_types::TextDocumentSaveReason;
use url::Url;

use crate::document::DiscoveredBridgeRegion;

use super::super::pool::{
    ConnectionHandle, ConnectionState, LanguageServerPool, NotificationSendResult,
};
use super::super::protocol::{JsonRpcNotification, VirtualDocumentUri};

/// Enqueue a didSave unless the didChange it follows (`None`: none needed)
/// was not queued — refused, its text revoked (`Some(None)`), or dropped —
/// or the text the save was admitted with is `revoked` since (or
/// superseded by a newer answer for its input on the connection): no
/// didChange tells, but the save (and the text it may carry) is of an
/// answer the connection must not be given.
fn enqueue_did_save_if_content_synced(
    did_change: Option<Option<NotificationSendResult>>,
    revoked: bool,
    enqueue_did_save: impl FnOnce() -> NotificationSendResult,
) -> Option<NotificationSendResult> {
    if revoked
        || did_change
            .is_some_and(|outcome| !matches!(outcome, Some(NotificationSendResult::Queued)))
    {
        return None;
    }
    Some(enqueue_did_save())
}

fn virtual_did_save(
    virtual_uri: &str,
    included_text: Option<&str>,
) -> JsonRpcNotification<serde_json::Value> {
    let mut params = serde_json::json!({ "textDocument": { "uri": virtual_uri } });
    if let Some(text) = included_text {
        params["text"] = text.into();
    }
    JsonRpcNotification::new("textDocument/didSave", params)
}

impl LanguageServerPool {
    /// Forward `textDocument/willSave` to every open virtual document of
    /// `host_uri`, on each live server that advertises `willSave` (#357). The
    /// host `reason` is forwarded verbatim; only the URI is rewritten to the
    /// virtual document the downstream server knows.
    pub(crate) async fn forward_will_save_to_virtual_docs(
        &self,
        host_uri: &Url,
        reason: TextDocumentSaveReason,
    ) {
        self.forward_save_notification_to_virtual_docs(
            host_uri,
            "textDocument/willSave",
            |handle| handle.has_capability("textDocument/willSave"),
            |virtual_uri| {
                serde_json::json!({ "textDocument": { "uri": virtual_uri }, "reason": reason })
            },
        )
        .await;
    }

    /// Bring every eligible open virtual document to `injections`' current
    /// content and enqueue its didSave under the same per-document transition,
    /// attaching the projected text when the server requests it. A failed
    /// didChange enqueue suppresses didSave for that target, so a queue becoming
    /// writable between the two cannot expose a stale save hook.
    ///
    /// Returns the regions whose save some connection was refused because
    /// their answer was revoked or superseded there since it was looked up:
    /// they still miss this save (empty without the prepare layer).
    pub(crate) async fn sync_and_forward_did_save_to_virtual_docs(
        &self,
        host_uri: &Url,
        incarnation: u64,
        injections: &[crate::lsp::bridge::coordinator::BridgeInjection],
    ) -> Vec<String> {
        let mut refused = Vec::new();
        let Ok(host_uri_lsp) = crate::lsp::lsp_impl::url_to_uri(host_uri) else {
            return refused;
        };

        for injection in injections {
            self.record_latest_virtual_content(
                host_uri,
                incarnation,
                &injection.language,
                &injection.region_id,
                injection.sent(),
            );
            let virtual_uri =
                VirtualDocumentUri::new(&host_uri_lsp, &injection.language, &injection.region_id);
            let connection_keys = self.connections_opening_or_opened(&virtual_uri).await;

            for connection_key in connection_keys {
                // Keep the current-generation map guard through transition,
                // tracker validation, and both enqueues. Replacement purges
                // tracker state while holding this same guard; releasing it
                // early would make an unregistered target look unchanged and
                // could send didSave to the invalidated process.
                let connections = self.connections().await;
                let Some(handle) = connections
                    .get(&connection_key)
                    .filter(|handle| handle.state() == ConnectionState::Ready)
                    .cloned()
                else {
                    continue;
                };
                let Some(include_text) = handle.did_save_include_text() else {
                    continue;
                };
                let transition = self.open_transition_lock(&virtual_uri, &connection_key);
                let transition_guard = transition.lock().await;
                if !self.is_document_opened_on_connection(&virtual_uri, &connection_key) {
                    drop(transition_guard);
                    self.remove_open_transition_lock_if_unshared(
                        &virtual_uri,
                        &connection_key,
                        &transition,
                    );
                    continue;
                }

                let content = injection.sent();
                let did_change = self
                    .increment_version_if_content_changed(&virtual_uri, &connection_key, content)
                    .await
                    .map(|change| {
                        self.send_didchange_recorded(
                            &handle,
                            &virtual_uri,
                            &connection_key,
                            content,
                            change,
                        )
                    });

                let notification = virtual_did_save(
                    &virtual_uri.to_uri_string(),
                    include_text.then_some(injection.content.as_str()),
                );
                // Read after every await, with none before the enqueue. An
                // answer taken before the one the connection holds for the
                // same input (sent meanwhile by a request opening the
                // document under a newer epoch) is not sent, nor is its save.
                let revoked = content.map.is_some_and(|map| map.revoked())
                    || (content.map.is_some()
                        && self
                            .held_text(&virtual_uri.to_uri_string(), &connection_key)
                            .is_some_and(|held| {
                                crate::lsp::bridge::protocol::PreparedMap::taken_before(
                                    content.map,
                                    held.map.as_ref(),
                                )
                            }));
                let _ = enqueue_did_save_if_content_synced(did_change, revoked, || {
                    handle.send_notification(notification)
                });
                drop(transition_guard);
                drop(connections);
                if revoked && refused.last() != Some(&injection.region_id) {
                    refused.push(injection.region_id.clone());
                }
            }
        }
        refused
    }

    /// Enqueue the didSave of a text that is no longer the document's current
    /// one, for each region whose server was last sent exactly the saved content.
    /// A prepared text stands for it through an answer not revoked since, and
    /// is the text a didSave asking for one carries.
    ///
    /// Sends no content, so it cannot take a server back to an older one. Whoever
    /// sends content holds the document's transition until that is recorded, so
    /// under the transition the record is what the didSave will follow.
    ///
    /// The next edit and the requests behind it wait for the caller. This
    /// therefore waits neither for the connections nor for a transition, which
    /// others keep while they wait themselves: a region for which one of them is
    /// taken is left out.
    /// Requests of other documents need the connections as well, so they are
    /// given back after each region.
    pub(crate) fn forward_did_save_to_docs_holding_saved_content(
        &self,
        host_uri: &Url,
        saved_regions: &[DiscoveredBridgeRegion],
    ) {
        let Ok(host_uri_lsp) = crate::lsp::lsp_impl::url_to_uri(host_uri) else {
            return;
        };
        let accepts_save = |handle: &&std::sync::Arc<ConnectionHandle>| {
            handle.state() == ConnectionState::Ready && handle.did_save_include_text().is_some()
        };
        let has_recipient = self
            .try_connections()
            .is_some_and(|connections| connections.values().any(|handle| accepts_save(&handle)));
        if !has_recipient {
            return;
        }
        for region in saved_regions {
            let virtual_uri =
                VirtualDocumentUri::new(&host_uri_lsp, &region.language, &region.region_id);
            // Held over the check and the send, so that the connection is not
            // replaced in between.
            let Some(connections) = self.try_connections() else {
                continue;
            };
            for connection_key in self.get_all_connections_for_virtual_uri(&virtual_uri) {
                let Some(handle) = connections.get(&connection_key).filter(accepts_save) else {
                    continue;
                };
                let transition = self.open_transition_lock(&virtual_uri, &connection_key);
                if let Ok(_transition_guard) = transition.try_lock() {
                    let uri = virtual_uri.to_uri_string();
                    let generation = self.document_connection_generation(&connection_key);
                    // A version counted past the record is of a send not
                    // recorded yet, or never: what the server holds is not
                    // known.
                    let sent = self
                        .last_sent(&uri, &connection_key, generation)
                        .filter(|sent| {
                            self.try_document_version(&uri, &connection_key) == Some(sent.version())
                        });
                    if let Some(text) = sent
                        .as_ref()
                        .and_then(|sent| sent.saved_text(&region.content))
                    {
                        let include_text = handle.did_save_include_text() == Some(true);
                        handle.send_notification(virtual_did_save(
                            &uri,
                            include_text.then_some(text),
                        ));
                    }
                }
                self.remove_open_transition_lock_if_unshared(
                    &virtual_uri,
                    &connection_key,
                    &transition,
                );
            }
        }
    }

    /// Shared fan-out: snapshot the host's open virtual docs and send `method`
    /// to each live/Ready connection accepted by `supports`, with the params
    /// built per virtual document by `build_params` (the virtual URI is the
    /// document the downstream server actually knows).
    ///
    /// The `host_to_virtual` list is snapshotted under its own lock, which is
    /// released before `connections` is taken — so each send is guarded against
    /// a stale target by holding `connections` across the liveness recheck AND
    /// the send (order `connections` → tracker, matching the respawn purge in
    /// `pool.rs`):
    /// - `connections` is taken once after the snapshot and held across the
    ///   whole loop — no `.await` happens inside it. While it is held a respawn
    ///   purge cannot interleave, so a replacement process can never be installed
    ///   between the recheck and the send (a reverse-index check alone would NOT
    ///   close this — the purge could swap in a fresh Ready handle that never
    ///   opened the doc);
    /// - the handle must be the current `Ready` one and pass `supports` (cheap
    ///   checks, done first);
    /// - the `(virtual_uri, connection)` pair must STILL be in the **live**
    ///   reverse index ([`Self::is_virtual_doc_open_on_connection`]) — dropping a
    ///   doc a concurrent `didClose` removed (best-effort, the same accepted
    ///   TOCTOU `forward_didchange_to_opened_docs` has). This (cheap, but a
    ///   tracker lookup) runs last so it is skipped for un-Ready/unsupported docs.
    ///
    /// `send_notification` is a non-blocking queue write (FIFO single-writer
    /// loop, ls-bridge-message-ordering), so holding `connections` across the
    /// batch is cheap — the same discipline as `notify_host_will_save`.
    async fn forward_save_notification_to_virtual_docs(
        &self,
        host_uri: &Url,
        method: &'static str,
        supports: impl Fn(&ConnectionHandle) -> bool,
        build_params: impl Fn(&str) -> serde_json::Value,
    ) {
        let docs = self.host_virtual_docs(host_uri).await;
        // Common path (saving a file with no open injections): skip the
        // `connections` lock entirely.
        if docs.is_empty() {
            return;
        }
        let connections = self.connections().await;
        for doc in docs {
            // Cheap checks first: the current Ready handle that supports this
            // notification (all under the held `connections` lock, purge excluded).
            let Some(handle) = connections.get(&doc.connection_key) else {
                continue;
            };
            if handle.state() != ConnectionState::Ready || !supports(handle) {
                continue;
            }
            // Compute the virtual URI string once and reuse it for both the
            // liveness recheck and the notification params.
            let virtual_uri = doc.virtual_uri.to_uri_string();
            // Then the liveness recheck: only send if this connection STILL has
            // this virtual doc open (membership test, no reverse-index Vec clone).
            if !self.is_virtual_doc_open_on_connection(&virtual_uri, &doc.connection_key) {
                continue;
            }
            let notification = JsonRpcNotification::new(method, build_params(&virtual_uri));
            handle.send_notification(notification);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Arc;

    use super::*;
    use crate::lsp::bridge::coordinator::BridgeInjection;
    use crate::lsp::bridge::pool::{ConnectionKey, test_helpers};

    #[test]
    fn queue_full_did_change_suppresses_textless_did_save() {
        let did_save_enqueued = Cell::new(false);
        let result = enqueue_did_save_if_content_synced(
            Some(Some(NotificationSendResult::QueueFull)),
            false,
            || {
                did_save_enqueued.set(true);
                NotificationSendResult::Queued
            },
        );

        assert!(result.is_none());
        assert!(
            !did_save_enqueued.get(),
            "didSave must not be attempted after its prerequisite didChange was dropped"
        );
    }

    /// A save whose text was revoked since it was admitted, unchanged since
    /// the last sync (no didChange needed, none to refuse), sends no didSave:
    /// it would follow, and may carry, an answer the peer no longer gives.
    #[test]
    fn a_revoked_text_suppresses_did_save_though_unchanged() {
        let did_save_enqueued = Cell::new(false);
        let enqueue = || {
            did_save_enqueued.set(true);
            NotificationSendResult::Queued
        };
        assert!(enqueue_did_save_if_content_synced(None, true, enqueue).is_none());
        assert!(!did_save_enqueued.get());
        assert!(enqueue_did_save_if_content_synced(None, false, enqueue).is_some());
        assert!(did_save_enqueued.get());
    }

    /// The save loop sends no didSave for a text its peer revoked since it
    /// was taken, unchanged since the last sync (no didChange either), and
    /// does for one that stands.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_sends_no_did_save_for_a_revoked_unchanged_text() {
        use crate::lsp::bridge::protocol::{Revocation, VirtualLayout, apply_prepare_result};
        for revoked in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let wire = dir.path().join("wire");
            let pool = Arc::new(LanguageServerPool::preparing());
            let key = ConnectionKey::for_server("save");
            let handle = test_helpers::create_recording_handle(key.clone(), &wire).await;
            pool.insert_connection(Arc::clone(&handle)).await;
            let host_uri = Url::parse("file:///test/save-revoked.md").unwrap();
            let revocation = Arc::new(Revocation::default());
            let mut map =
                apply_prepare_result("print(1)", &VirtualLayout::single("print(1)"), None)
                    .unwrap()
                    .map;
            Arc::get_mut(&mut map)
                .unwrap()
                .set_revocation(Arc::clone(&revocation));
            let injection = BridgeInjection {
                language: "lua".to_string(),
                region_id: ulid::Ulid::generate().to_string(),
                content: "print(1)".to_string(),
                held: false,
                prepared: Some(Arc::clone(&map)),
            };
            let virtual_uri = VirtualDocumentUri::new(
                &crate::lsp::lsp_impl::url_to_uri(&host_uri).unwrap(),
                &injection.language,
                &injection.region_id,
            );
            pool.register_opened_document(&host_uri, &virtual_uri, &key)
                .await;
            pool.record_sent_for_test(&virtual_uri, &key, injection.sent());
            if revoked {
                revocation.revoke(u64::MAX);
            }
            let _ = pool
                .sync_and_forward_did_save_to_virtual_docs(&host_uri, 1, &[injection])
                .await;
            let sent = test_helpers::sent_before_marker(&handle, &wire).await;
            assert!(!sent.contains("textDocument/didChange"), "{sent}");
            assert_eq!(sent.contains("textDocument/didSave"), !revoked, "{sent}");
        }
    }

    /// A save carrying an older answer for the same input than the one its
    /// connection holds (taken before the epoch moved, while a request
    /// opened the document with the newer one) sends neither its text nor
    /// its didSave: the input's answer never moves backwards. A newer
    /// answer is sent, its save too.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_sends_nothing_for_an_older_answer_than_the_one_held() {
        use crate::lsp::bridge::protocol::{Revocation, VirtualLayout, apply_prepare_result_at};
        for save_is_older in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let wire = dir.path().join("wire");
            let pool = Arc::new(LanguageServerPool::preparing());
            let key = ConnectionKey::for_server("save");
            let handle = test_helpers::create_recording_handle(key.clone(), &wire).await;
            pool.insert_connection(Arc::clone(&handle)).await;
            let host_uri = Url::parse("file:///test/save-older.md").unwrap();
            // Both answers are for one input: they share what revokes them.
            let revocation = Arc::new(Revocation::default());
            let answer = |text: &str, taken| {
                let mut map =
                    apply_prepare_result_at(text, &VirtualLayout::single(text), None, taken)
                        .unwrap()
                        .map;
                Arc::get_mut(&mut map)
                    .unwrap()
                    .set_revocation(Arc::clone(&revocation));
                map
            };
            let older = ("print(1)", answer("print(1)", 10));
            let newer = ("print(2)", answer("print(2)", 30));
            let (held, saved) = if save_is_older {
                (newer, older)
            } else {
                (older, newer)
            };
            let region_id = ulid::Ulid::generate().to_string();
            let virtual_uri = VirtualDocumentUri::new(
                &crate::lsp::lsp_impl::url_to_uri(&host_uri).unwrap(),
                "lua",
                &region_id,
            );
            pool.register_opened_document(&host_uri, &virtual_uri, &key)
                .await;
            pool.record_sent_for_test(
                &virtual_uri,
                &key,
                crate::lsp::bridge::pool::SentText {
                    text: held.0,
                    map: Some(&held.1),
                },
            );
            let injection = BridgeInjection {
                language: "lua".to_string(),
                region_id: region_id.clone(),
                content: saved.0.to_string(),
                held: false,
                prepared: Some(Arc::clone(&saved.1)),
            };
            let refused = pool
                .sync_and_forward_did_save_to_virtual_docs(&host_uri, 1, &[injection])
                .await;
            // The refused region still misses the save.
            let expected: &[String] = if save_is_older { &[region_id] } else { &[] };
            assert_eq!(refused, expected);
            let sent = test_helpers::sent_before_marker(&handle, &wire).await;
            assert_eq!(
                sent.contains("textDocument/didChange"),
                !save_is_older,
                "{sent}"
            );
            assert_eq!(
                sent.contains("textDocument/didSave"),
                !save_is_older,
                "{sent}"
            );
        }
    }

    #[tokio::test]
    async fn virtual_save_holds_connection_generation_through_transition() {
        let pool = Arc::new(LanguageServerPool::new());
        let key = ConnectionKey::for_server("save");
        let handle = test_helpers::create_handle_accepting_textless_did_save(key.clone()).await;
        pool.insert_connection(handle).await;

        let host_uri = Url::parse("file:///test/save.md").unwrap();
        let injection = BridgeInjection {
            language: "lua".to_string(),
            region_id: ulid::Ulid::generate().to_string(),
            content: "print(1)".to_string(),
            held: false,
            prepared: None,
        };
        let host_uri_lsp = crate::lsp::lsp_impl::url_to_uri(&host_uri).unwrap();
        let virtual_uri =
            VirtualDocumentUri::new(&host_uri_lsp, &injection.language, &injection.region_id);
        pool.register_opened_document(&host_uri, &virtual_uri, &key)
            .await;
        pool.record_sent_for_test(&virtual_uri, &key, (&injection.content).into());

        let transition = pool.open_transition_lock(&virtual_uri, &key);
        let transition_guard = transition.lock().await;
        let task_pool = Arc::clone(&pool);
        let task_injection = injection.clone();
        let task_uri = host_uri.clone();
        let task = tokio::spawn(async move {
            task_pool
                .sync_and_forward_did_save_to_virtual_docs(&task_uri, 1, &[task_injection])
                .await;
        });

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            if tokio::time::timeout(std::time::Duration::from_millis(10), pool.connections())
                .await
                .is_err()
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "save task never acquired the connection-generation guard"
            );
            tokio::task::yield_now().await;
        }

        drop(transition_guard);
        task.await.expect("save task must finish");
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), pool.connections())
                .await
                .is_ok(),
            "connection guard must release after the combined save transition"
        );
    }

    /// What the server was sent before a save that a later edit overtook.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case::the_saved_text(&["saved"], true)]
    #[case::the_saved_text_after_an_older_one(&["older", "saved"], true)]
    #[case::an_older_text(&["older"], false)]
    #[case::a_newer_text(&["saved", "newer"], false)]
    #[tokio::test]
    async fn an_overtaken_save_follows_only_the_saved_text(
        #[case] sent: &[&str],
        #[case] expected: bool,
    ) {
        let server = RecordingServer::holding(sent).await;
        assert_eq!(server.save_overtaken("saved").await, expected);
    }

    /// An overtaken save to a server asking for the text carries the saved
    /// text it was sent as is.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_overtaken_save_carries_the_saved_text_sent_as_is() {
        let server = RecordingServer::holding_with_save(
            serde_json::json!({ "includeText": true }),
            &["saved"],
        )
        .await;
        server.forward_overtaken("saved");
        let received = server.received().await;
        assert!(received.contains("textDocument/didSave"), "{received}");
        assert!(received.contains(r#""text":"saved""#), "{received}");
    }

    /// A server last sent a text prepared from the saved content holds the
    /// prepared text, not the saved one: an overtaken save asking for the
    /// text carries the prepared text, and none follows an answer revoked
    /// since.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case::with_text(serde_json::json!({ "includeText": true }), false, Some(r#""text":"x = 1""#))]
    #[case::without_text(serde_json::json!(true), false, Some("textDocument/didSave"))]
    #[case::with_text_of_a_revoked_answer(serde_json::json!({ "includeText": true }), true, None)]
    #[case::without_text_of_a_revoked_answer(serde_json::json!(true), true, None)]
    #[tokio::test]
    async fn an_overtaken_save_of_a_prepared_text_follows_the_prepared_text(
        #[case] save: serde_json::Value,
        #[case] revoked: bool,
        #[case] expected: Option<&str>,
    ) {
        use crate::lsp::bridge::protocol::{Revocation, VirtualLayout, apply_prepare_result};
        let saved = "  x = 1";
        let with_text = save.get("includeText").is_some();
        let server = RecordingServer::holding_with_save(save, &[saved]).await;
        let dedent = serde_json::from_value(serde_json::json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let mut prepared =
            apply_prepare_result(saved, &VirtualLayout::single(saved), Some(dedent)).unwrap();
        let revocation = Arc::new(Revocation::default());
        Arc::get_mut(&mut prepared.map)
            .unwrap()
            .set_revocation(Arc::clone(&revocation));
        server.pool.record_sent_for_test(
            &server.virtual_uri,
            &server.key,
            crate::lsp::bridge::pool::SentText {
                text: &prepared.text,
                map: Some(&prepared.map),
            },
        );
        if revoked {
            revocation.revoke(u64::MAX);
        }

        server.forward_overtaken(saved);
        let received = server.received().await;
        match expected {
            Some(expected) => assert!(received.contains(expected), "{received}"),
            None => assert!(!received.contains("textDocument/didSave"), "{received}"),
        }
        assert!(!received.contains(r#""text":"  x = 1""#), "{received}");
        assert!(with_text || !received.contains(r#""text":"#), "{received}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_overtaken_save_skips_a_text_whose_send_failed() {
        let server = RecordingServer::holding(&["saved"]).await;
        let (virtual_uri, key) = (&server.virtual_uri, &server.key);
        // Counted up for a send that is never recorded.
        server
            .pool
            .increment_version_if_content_changed(virtual_uri, key, "newer")
            .await
            .expect("a new content");

        assert!(!server.save_overtaken("saved").await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_overtaken_save_skips_a_replaced_process_until_it_has_the_saved_text() {
        let server = RecordingServer::holding(&["saved"]).await;
        server.pool.replace_process_for_test(&server.key).await;
        assert!(!server.save_overtaken("saved").await);

        server.open("saved").await;
        assert!(server.save_overtaken("saved").await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_overtaken_save_waits_for_no_lock() {
        let server = RecordingServer::holding(&["saved"]).await;

        let connections = server.pool.connections().await;
        server.forward_overtaken("saved");
        drop(connections);
        let transition = server
            .pool
            .open_transition_lock(&server.virtual_uri, &server.key);
        let transitioning = transition.lock().await;
        server.forward_overtaken("saved");
        drop(transitioning);
        assert!(!server.has_received_a_save().await);

        assert!(server.save_overtaken("saved").await);
    }

    /// A server with one open virtual document that records what it is sent.
    #[cfg(unix)]
    struct RecordingServer {
        pool: LanguageServerPool,
        host_uri: Url,
        virtual_uri: VirtualDocumentUri,
        key: ConnectionKey,
        handle: Arc<ConnectionHandle>,
        received: std::path::PathBuf,
        _dir: tempfile::TempDir,
    }

    #[cfg(unix)]
    impl RecordingServer {
        async fn holding(contents: &[&str]) -> Self {
            Self::holding_with_save(serde_json::json!(true), contents).await
        }

        /// [`Self::holding`] for a server whose `save` sync option is `save`.
        async fn holding_with_save(save: serde_json::Value, contents: &[&str]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let received = dir.path().join("received");
            let key = ConnectionKey::for_server("save");
            let command = ["sh", "-c", "cat > \"$0\"; :", received.to_str().unwrap()];
            let (handle, _pid) = test_helpers::create_handle_with_command(
                ConnectionState::Ready,
                key.clone(),
                command.map(str::to_string).to_vec(),
                Some(
                    serde_json::from_value(
                        serde_json::json!({ "textDocumentSync": { "save": save } }),
                    )
                    .unwrap(),
                ),
            )
            .await;
            let pool = LanguageServerPool::new();
            pool.insert_connection(Arc::clone(&handle)).await;
            let host_uri = test_helpers::test_host_uri("overtaken");
            let virtual_uri = VirtualDocumentUri::new(
                &test_helpers::url_to_uri(&host_uri),
                "lua",
                test_helpers::TEST_ULID_LUA_0,
            );
            let server = Self {
                pool,
                host_uri,
                virtual_uri,
                key,
                handle,
                received,
                _dir: dir,
            };
            let (opened, changes) = contents.split_first().unwrap();
            server.open(opened).await;
            for content in changes {
                server
                    .pool
                    .forward_content_for_test(&server.virtual_uri, &server.key, content)
                    .await
                    .expect("a new content");
            }
            server
        }

        async fn open(&self, content: &str) {
            self.pool
                .open_document_with_content_for_test(
                    &self.host_uri,
                    &self.virtual_uri,
                    &self.key,
                    content,
                )
                .await;
        }

        fn forward_overtaken(&self, content: &str) {
            self.pool.forward_did_save_to_docs_holding_saved_content(
                &self.host_uri,
                &[DiscoveredBridgeRegion {
                    language: "lua".to_string(),
                    region_id: self.virtual_uri.region_id().to_string(),
                    content: content.to_string(),
                    gaps: Default::default(),
                }],
            );
        }

        async fn save_overtaken(&self, content: &str) -> bool {
            self.forward_overtaken(content);
            self.has_received_a_save().await
        }

        async fn has_received_a_save(&self) -> bool {
            self.received().await.contains("textDocument/didSave")
        }

        /// Everything the server was sent so far.
        async fn received(&self) -> String {
            let end = ulid::Ulid::generate().to_string();
            self.handle
                .send_notification(JsonRpcNotification::new("test/end", &end));
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let received = std::fs::read_to_string(&self.received).unwrap_or_default();
                if received.contains(&end) {
                    return received;
                }
                assert!(tokio::time::Instant::now() < deadline, "nothing arrives");
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        }
    }
}
