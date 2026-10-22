//! didSave notification handler for Kakehashi.

use tower_lsp_server::ls_types::DidSaveTextDocumentParams;

use super::super::{Kakehashi, uri_to_url};
use crate::lsp::lsp_impl::snapshot_read::SnapshotWait;
use crate::lsp::lsp_impl::text_ingress::save_on_arrival;

const VIRTUAL_SAVE_SETTLE_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);

async fn saved_parse_is_current(
    server: &Kakehashi,
    uri: &url::Url,
    incarnation: u64,
    content_version: u64,
) -> bool {
    // The next edit does not wait for this handler, and may be stored already.
    // No parse of the saved version will be current then, nor after a settings
    // reload, and the handlers and readers that take their turn behind the save wait
    // for this answer.
    let overtaken = server
        .documents
        .get(uri)
        .filter(|document| {
            document.incarnation() == incarnation && document.content_version() == content_version
        })
        .map_or_else(crate::cancel::CancelToken::already_cancelled, |document| {
            document.version_cancel_token()
        });
    let settle = tokio::select! {
        biased;
        () = overtaken.cancelled() => None,
        settle = tokio::time::timeout(
            VIRTUAL_SAVE_SETTLE_BUDGET,
            server.wait_for_current_snapshot(uri, VIRTUAL_SAVE_SETTLE_BUDGET),
        ) => Some(settle),
    };
    let outcome = match settle {
        Some(Ok(SnapshotWait::Current(snapshot)))
            if snapshot.incarnation == incarnation
                && snapshot.parsed_version == content_version =>
        {
            return true;
        }
        Some(Ok(SnapshotWait::Current(_))) => "saved-lineage-mismatch",
        Some(Ok(SnapshotWait::Stale)) => "stale",
        Some(Ok(SnapshotWait::Unparsed)) => "unparsed",
        Some(Ok(SnapshotWait::Gone)) => "gone",
        Some(Err(_)) => "timeout",
        None => "overtaken",
    };
    log::debug!(
        target: "kakehashi::synthetic_diag",
        "no current parse for the virtual didSave: uri={uri} saved_incarnation={incarnation} \
         saved_content_version={content_version} settle_budget_ms={} outcome={outcome}",
        VIRTUAL_SAVE_SETTLE_BUDGET.as_millis(),
    );
    false
}

impl Kakehashi {
    /// Handle textDocument/didSave notification.
    ///
    /// pull-first-diagnostic-forwarding Phase 2: Triggers synthetic diagnostic push.
    /// Collects diagnostics from downstream servers and publishes via publishDiagnostics.
    pub(crate) async fn did_save_impl(&self, params: DidSaveTextDocumentParams) {
        let lsp_uri = params.text_document.uri;

        // Convert ls_types::Uri to url::Url for internal use
        let Ok(uri) = uri_to_url(&lsp_uri) else {
            log::warn!("Invalid URI in didSave: {}", lsp_uri.as_str());
            crate::lsp::reclaim_current_writer_sequence();
            return;
        };

        log::debug!(
            target: "kakehashi::synthetic_diag",
            "didSave received for {}",
            uri
        );

        // The saved text is the one that was current when the save arrived; a
        // later edit may be stored already. Every recipient must first receive
        // any pending full-text didChange on the same downstream queue.
        let side_effect_lock = self.documents.side_effect_lock(&uri);
        let side_effect_guard = side_effect_lock.lock().await;
        let ingress = self.text_ingress();
        let saved_document = match save_on_arrival() {
            Some(slot) => slot
                .get()
                .and_then(|saved| ingress.saved_revision(&uri, saved)),
            None => ingress.current_text(&uri),
        };

        // Forward didSave to both bridge layers, in host-before-virt order.
        // Each path only touches an already-open document. The downstream
        // notification includes this tracked saved text when requested (#357).
        let pool = self.bridge.pool_arc();
        if let Some(saved) = &saved_document {
            pool.sync_and_notify_host_did_save(
                &uri,
                &saved.text,
                crate::lsp::bridge::HostRevision {
                    incarnation: saved.incarnation,
                    content_version: saved.content_version,
                },
            )
            .await;
        }
        drop(side_effect_guard);
        if saved_document.is_none() {
            self.documents
                .remove_side_effect_lock_if_unshared(&uri, &side_effect_lock);
            crate::lsp::reclaim_current_writer_sequence();
        }

        // A didChange reparses and refreshes virtual documents off-ingress.
        // Settle that pipeline explicitly before the virtual didSave;
        // otherwise an immediate save can overtake its projected didChange and
        // run the downstream save hook against stale fragment text. If the
        // bounded settle fails, only servers that have the saved text already
        // get the didSave, rather than violate that contract.
        if let Some(saved) = &saved_document {
            let is_current =
                saved_parse_is_current(self, &uri, saved.incarnation, saved.content_version).await
                    && self
                        .forward_virtual_did_save_for_saved_version(
                            &pool,
                            &uri,
                            saved.incarnation,
                            saved.content_version,
                        )
                        .await;
            if !is_current {
                self.forward_virtual_did_save_of_overtaken_text(&pool, &uri, &saved.text);
            }
        }

        // Register diagnostic collection immediately, but keep its parse wait
        // off-ingress. This preserves the saved-version trigger even when
        // parsing exceeds the virtual forwarding budget, while a later save,
        // edit, close, or shutdown can still supersede the background task.
        if let Some(saved) = saved_document {
            self.diagnostic_scheduler()
                .spawn_synthetic_diagnostic_task_when_current(
                    uri,
                    saved.incarnation,
                    saved.content_version,
                );
        }

        self.notifier().log_info("file saved!").await;
    }

    /// Forward the save to `uri`'s virtual documents, but only while the
    /// document still carries the saved lineage. The regions are read for a
    /// current parse only, and the side effect lock keeps a pass for a later edit from
    /// sending before the save is queued, so the save never follows later text.
    /// Returns whether the document did carry it.
    async fn forward_virtual_did_save_for_saved_version(
        &self,
        pool: &std::sync::Arc<crate::lsp::LanguageServerPool>,
        uri: &url::Url,
        saved_incarnation: u64,
        saved_content_version: u64,
    ) -> bool {
        let side_effect_lock = self.documents.side_effect_lock(uri);
        let side_effect_guard = side_effect_lock.lock().await;
        let current_lineage = self
            .documents
            .get(uri)
            .map(|document| (document.incarnation(), document.content_version()));
        let is_current = current_lineage == Some((saved_incarnation, saved_content_version));
        if is_current {
            let injection = self.injection_coordinator();
            if let Some((host_language, Some(injections))) =
                injection.bridge_injections_holding(uri)
            {
                // Holding the documents on their inputs, as the lifecycle
                // pass does, it publishes their holds as the pass would: an
                // input it moved onto (a failure under a new epoch, say) is
                // held for requests and lazy opens before any pass runs.
                let pass_held =
                    injection.publish_holds(uri, saved_incarnation, &host_language, &injections);
                injection.close_unprepared_held(uri, &pass_held).await;
                // Held documents (waiting for their prepare answers, or answered
                // unusably) are not sent, their save included: it is forwarded
                // to each whose prepared text is sent while the host is still at
                // the saved version (one answered unusably never is).
                // Nothing is held without the prepare layer: no scan.
                let prepares = pool.prepares();
                let held: Vec<String> = if prepares {
                    injections
                        .iter()
                        .filter(|injection| injection.held)
                        .map(|injection| injection.region_id.clone())
                        .collect()
                } else {
                    Vec::new()
                };
                if !held.is_empty() {
                    self.bridge
                        .hold_save(uri, saved_incarnation, saved_content_version, held);
                }
                let injections =
                    crate::lsp::lsp_impl::coordinator::sendable_injections(prepares, injections);
                // This save reaches the regions sent now: an earlier one of
                // this version they missed while held is not owed them too.
                if prepares {
                    self.bridge.settle_held_save(
                        uri,
                        saved_incarnation,
                        saved_content_version,
                        injections
                            .iter()
                            .map(|injection| injection.region_id.as_str()),
                    );
                }
                pool.sync_and_forward_did_save_to_virtual_docs(uri, saved_incarnation, &injections)
                    .await;
            }
        }
        drop(side_effect_guard);
        // `side_effect_lock` get-or-inserts, so a close during the settle leaves this
        // path holding an entry the closed document will never reclaim.
        if current_lineage.is_none() {
            self.documents
                .remove_side_effect_lock_if_unshared(uri, &side_effect_lock);
        }
        is_current
    }

    /// Forward the save although a later edit is stored, to the virtual documents
    /// whose servers still have the saved text. This is the case when the save had
    /// to wait behind the pass that sent it to them, mostly the one for the edit
    /// right before the save.
    ///
    /// The later edit is not parsed yet, or its regions would be published here
    /// instead of those of the saved text, and the save is dropped.
    fn forward_virtual_did_save_of_overtaken_text(
        &self,
        pool: &crate::lsp::LanguageServerPool,
        uri: &url::Url,
        saved_text: &std::sync::Arc<str>,
    ) {
        let Some(snapshot) = self
            .documents
            .latest_snapshot(uri)
            .and_then(|view| view.slot.snapshot)
            // An edit always stores a new text, even if it reads the same.
            .filter(|snapshot| std::sync::Arc::ptr_eq(&snapshot.text, saved_text))
        else {
            return;
        };
        let generation = self.cache.semantic_token_generation();
        if let Some(regions) = snapshot.regions_for_generation(generation) {
            pool.forward_did_save_to_docs_holding_saved_content(uri, &regions.bridge);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::LspService;

    /// A save holding the documents on its inputs publishes their holds as
    /// the lifecycle pass would: one it moves onto a failed input (under a
    /// new epoch, before any pass ran) is held as failed for requests and
    /// lazy opens at once.
    #[tokio::test]
    async fn a_save_publishes_the_holds_of_the_inputs_it_moves_onto() {
        use std::sync::Arc;
        let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = LspService::new(|client| {
            Kakehashi::with_cancel_forwarder(
                client,
                Arc::clone(&pool),
                crate::lsp::CancelForwarder::new(Arc::clone(&pool)),
            )
        });
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".into(), language.clone());
        server.language.query_store().insert_injection_query(
            "rust".into(),
            Arc::new(
                tree_sitter::Query::new(
                    &language,
                    r#"((string_literal) @injection.content (#set! injection.language "rust"))"#,
                )
                .unwrap(),
            ),
        );
        server
            .bridge
            .prepare_settings_changed(&Arc::new(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: [(
                    "peer".to_string(),
                    crate::lsp::bridge::test_helpers::devnull_config_for_language("rust"),
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            }));
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = url::Url::parse("file:///saved.rs").unwrap();
        let text = r#"fn main() { let x = "a"; }"#;
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let (incarnation, content_version) = {
            let document = server.documents.get(&uri).unwrap();
            (document.incarnation(), document.content_version())
        };

        pool.open_host_incarnation(&uri, incarnation).await;
        pool.record_prepare_advertisement(
            &crate::lsp::bridge::ConnectionKey::for_server("peer"),
            true,
        );
        let region = {
            let tree = parser.parse(text, None).unwrap();
            let query = server.language.injection_query("rust").unwrap();
            crate::language::injection::InjectionResolver::resolve_all(
                &server.language,
                server.bridge.node_tracker(),
                &uri,
                &tree,
                text,
                &query,
                incarnation,
            )
            .remove(0)
        };
        let target = server.bridge.prepare_target("rust", "rust").unwrap();
        server.bridge.answer_prepare_for_test(
            &target,
            crate::lsp::bridge::PrepareInput {
                host_uri: &uri,
                host_language: "rust",
                injection_language: "rust",
                region_id: &region.region.region_id,
                virtual_text: &region.virtual_content,
                gaps: &[],
            },
            crate::lsp::bridge::PrepareAnswer::Unusable,
            false,
        );
        let failed = || pool.prepare_failed(&uri, "rust", &region.region.region_id, None);
        assert!(!failed());
        server
            .forward_virtual_did_save_for_saved_version(&pool, &uri, incarnation, content_version)
            .await;
        assert!(failed());
    }

    /// A save resolves its regions holding them on the saved text, as the
    /// lifecycle pass does: that text's answer then syncs the host and
    /// replays the save, even when it lands before the edit's own pass.
    #[tokio::test]
    async fn a_save_holds_its_held_regions_on_the_saved_text() {
        use std::sync::Arc;
        let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = LspService::new(|client| {
            Kakehashi::with_cancel_forwarder(
                client,
                Arc::clone(&pool),
                crate::lsp::CancelForwarder::new(Arc::clone(&pool)),
            )
        });
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".into(), language.clone());
        server.language.query_store().insert_injection_query(
            "rust".into(),
            Arc::new(
                tree_sitter::Query::new(
                    &language,
                    r#"((string_literal) @injection.content (#set! injection.language "rust"))"#,
                )
                .unwrap(),
            ),
        );
        server
            .bridge
            .prepare_settings_changed(&Arc::new(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: [(
                    "peer".to_string(),
                    crate::lsp::bridge::test_helpers::devnull_config_for_language("rust"),
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            }));
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = url::Url::parse("file:///saved.rs").unwrap();
        let text = r#"fn main() { let x = "a"; }"#;
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let (incarnation, content_version) = {
            let document = server.documents.get(&uri).unwrap();
            (document.incarnation(), document.content_version())
        };

        server
            .forward_virtual_did_save_for_saved_version(&pool, &uri, incarnation, content_version)
            .await;

        let held = server
            .bridge
            .take_held_save(&uri)
            .expect("the held region misses the save");
        assert_eq!(held.region_ids.len(), 1);
        let region_id = held.region_ids.iter().next().unwrap();
        assert!(
            server
                .bridge
                .prepare_region(&uri, "rust", region_id)
                .prepared,
            "the save holds the region on the saved text"
        );
    }

    /// A later save of the same version that reaches a region once held
    /// (its answer in since) settles the save that region missed: the
    /// resync does not forward that one to it again.
    #[tokio::test]
    async fn a_later_save_reaching_a_region_settles_what_it_missed() {
        use std::sync::Arc;
        let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = LspService::new(|client| {
            Kakehashi::with_cancel_forwarder(
                client,
                Arc::clone(&pool),
                crate::lsp::CancelForwarder::new(Arc::clone(&pool)),
            )
        });
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".into(), language.clone());
        server.language.query_store().insert_injection_query(
            "rust".into(),
            Arc::new(
                tree_sitter::Query::new(
                    &language,
                    r#"((string_literal) @injection.content (#set! injection.language "rust"))"#,
                )
                .unwrap(),
            ),
        );
        server
            .bridge
            .prepare_settings_changed(&Arc::new(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: [(
                    "peer".to_string(),
                    crate::lsp::bridge::test_helpers::devnull_config_for_language("rust"),
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            }));
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = url::Url::parse("file:///saved.rs").unwrap();
        let text = r#"fn main() { let x = "a"; }"#;
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let (incarnation, content_version) = {
            let document = server.documents.get(&uri).unwrap();
            (document.incarnation(), document.content_version())
        };

        server
            .forward_virtual_did_save_for_saved_version(&pool, &uri, incarnation, content_version)
            .await;
        let held = server
            .bridge
            .take_held_save(&uri)
            .expect("the held region misses the save");
        let region_id = held.region_ids.iter().next().unwrap().clone();
        server.bridge.hold_save(
            &uri,
            held.incarnation,
            held.content_version,
            held.region_ids,
        );
        // Its answer lands: the region is no longer held.
        let region = {
            let tree = parser.parse(text, None).unwrap();
            let query = server.language.injection_query("rust").unwrap();
            crate::language::injection::InjectionResolver::resolve_all(
                &server.language,
                server.bridge.node_tracker(),
                &uri,
                &tree,
                text,
                &query,
                incarnation,
            )
            .remove(0)
        };
        assert_eq!(region.region.region_id, region_id);
        let target = server.bridge.prepare_target("rust", "rust").unwrap();
        server.bridge.answer_prepare_for_test(
            &target,
            crate::lsp::bridge::PrepareInput {
                host_uri: &uri,
                host_language: "rust",
                injection_language: "rust",
                region_id: &region_id,
                virtual_text: &region.virtual_content,
                gaps: &[],
            },
            crate::lsp::bridge::PrepareAnswer::AsIs,
            true,
        );
        assert!(
            !server
                .bridge
                .prepare_region(&uri, "rust", &region_id)
                .prepared
        );

        server
            .forward_virtual_did_save_for_saved_version(&pool, &uri, incarnation, content_version)
            .await;

        assert_eq!(server.bridge.take_held_save(&uri), None);
    }

    #[tokio::test(start_paused = true)]
    async fn virtual_save_settle_obeys_the_real_time_budget_when_unparsed() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = url::Url::parse("file:///test/unparsed-save.md").unwrap();
        server.documents.insert(
            uri.clone(),
            "# unparsed".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let document = server.documents.get(&uri).unwrap();
        let incarnation = document.incarnation();
        let content_version = document.content_version();
        drop(document);

        let started = tokio::time::Instant::now();
        assert!(
            !saved_parse_is_current(server, &uri, incarnation, content_version).await,
            "an unparsed document cannot vouch for virtual save content"
        );
        assert_eq!(started.elapsed(), VIRTUAL_SAVE_SETTLE_BUDGET);
    }

    #[tokio::test(start_paused = true)]
    async fn virtual_save_settle_ends_with_the_next_edit() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = url::Url::parse("file:///test/overtaken-save.md").unwrap();
        let incarnation = server.documents.insert(
            uri.clone(),
            "# saved".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let edit = || {
            server
                .documents
                .apply_edit(&uri, "# edited".to_string(), &[], || ())
        };
        let delay = std::time::Duration::from_millis(10);

        let started = tokio::time::Instant::now();
        let (is_current, ()) = tokio::join!(
            saved_parse_is_current(server, &uri, incarnation, 0),
            async {
                tokio::time::sleep(delay).await;
                edit();
            }
        );
        assert!(!is_current);
        assert_eq!(started.elapsed(), delay);

        // The edit was there first.
        assert!(!saved_parse_is_current(server, &uri, incarnation, 0).await);
        assert_eq!(started.elapsed(), delay);
    }

    #[tokio::test(start_paused = true)]
    async fn unparsed_did_save_handler_has_a_bounded_total_settle_time() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = url::Url::parse("file:///test/unparsed-handler-save.md").unwrap();
        server.documents.insert(
            uri.clone(),
            "# unparsed".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let params = DidSaveTextDocumentParams {
            text_document: tower_lsp_server::ls_types::TextDocumentIdentifier {
                uri: crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
            },
            text: None,
        };

        let started = tokio::time::Instant::now();
        server.did_save_impl(params).await;
        assert!(
            started.elapsed() <= VIRTUAL_SAVE_SETTLE_BUDGET,
            "diagnostic parse waiting must stay off the ingress writer"
        );
    }

    #[tokio::test]
    async fn closed_document_virtual_save_reclaims_its_side_effect_lock() {
        // A close that lands after the settle vouched for the saved parse
        // leaves this path minting a side effect lock entry for a URI that no
        // longer has a document, and no other path reclaims it: the
        // background diagnostic waiter bails out before its own reclaim, and
        // `remove_preserving_side_effect_lock` retains the entry on purpose.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = url::Url::parse("file:///test/closed-virtual-save.md").unwrap();
        let pool = server.bridge.pool_arc();

        server
            .forward_virtual_did_save_for_saved_version(&pool, &uri, 1, 1)
            .await;

        assert!(
            !server.documents.has_side_effect_lock(&uri),
            "a save for a closed document must not retain its side effect lock entry"
        );
    }

    #[tokio::test]
    async fn missing_document_did_save_reclaims_its_side_effect_lock() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = url::Url::parse("file:///test/missing-save.md").unwrap();
        let params = DidSaveTextDocumentParams {
            text_document: tower_lsp_server::ls_types::TextDocumentIdentifier {
                uri: crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
            },
            text: None,
        };

        server.did_save_impl(params).await;

        assert!(!server.documents.has_side_effect_lock(&uri));
    }
}
