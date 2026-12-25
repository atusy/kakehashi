//! didChange notification handler for Kakehashi.

use tower_lsp_server::ls_types::DidChangeTextDocumentParams;

use super::super::text_ingress::change_on_arrival;
use super::super::{Kakehashi, uri_to_url};

impl Kakehashi {
    pub(crate) async fn did_change_impl(&self, params: DidChangeTextDocumentParams) {
        let lsp_uri = params.text_document.uri;

        // Convert ls_types::Uri to url::Url for internal use
        let Ok(uri) = uri_to_url(&lsp_uri) else {
            log::warn!("Invalid URI in didChange: {}", lsp_uri.as_str());
            return;
        };

        // The text changed when this message arrived. What is left waits for
        // the edit lock, behind a pass that may be sending to the virtual
        // documents closed below.
        let edit_lock = self.documents.edit_lock(&uri);
        let _edit_guard = edit_lock.lock().await;

        self.notifier()
            .log_trace(format!("[DID_CHANGE] START uri={}", uri))
            .await;

        let on_arrival = change_on_arrival();
        let applied_here;
        let applied = match &on_arrival {
            Some(slot) => slot.get(),
            None => {
                applied_here = self.text_ingress().apply_change(
                    &uri,
                    params.content_changes,
                    crate::lsp::current_writer_ticket(),
                );
                applied_here.as_ref()
            }
        };
        // The document is also gone if the edit arrived while the close before it
        // was still waiting.
        let is_open = self.documents.get(&uri).is_some();
        let Some(applied) = applied.filter(|_| is_open) else {
            self.notifier()
                .log_warning("Document not found for change event")
                .await;
            // We created an edit-lock entry above for a document that
            // doesn't exist (a stray/reordered notification). Drop it so
            // the map can't grow unboundedly from such notifications.
            self.documents
                .remove_edit_lock_if_unshared(&uri, &edit_lock);
            return;
        };
        // The requests behind this edit can read the document now; the rest of
        // this handler does not change its text.
        crate::lsp::mark_current_edit_applied();

        // NOTE: We intentionally do NOT invalidate the semantic token cache here.
        // The cached tokens (with their result_id) are needed for delta calculations.
        // When semanticTokens/full/delta arrives with previousResultId, we look up
        // the cached tokens to compute the delta. If we invalidated here, the delta
        // request would always fall back to full tokenization.
        //
        // The cache is validated at lookup time via result_id matching, so stale
        // tokens won't be returned for mismatched result_ids.

        // lazy-node-identity-tracking: Close invalidated virtual documents.
        // Send didClose notifications to downstream LSs for orphaned docs. Stays in
        // the handler (text-derived). It closes the **invalidated** (old) region
        // ulids, whereas the scheduler loop's forward targets the **current** region
        // ulids — disjoint virtual documents — so even though the off-ingress loop
        // can forward a later edit's content before an earlier edit's close
        // completes, the two never act on the same downstream document.
        self.injection_coordinator()
            .close_invalidated_virtual_docs(&uri, &applied.invalidated)
            .await;

        // The reparse was scheduled together with the text. Everything that
        // needs the fresh tree runs in its loop: forwarding to the virtual
        // documents, injected-language processing, the geometry re-merge and the
        // debounced diagnostic. Without a current tree that diagnostic would be a
        // no-op and skip the on-edit host re-sync (#431).

        // NOTE: We intentionally do NOT call semantic_tokens_refresh() here.
        // LSP clients already request new tokens after didChange (via semanticTokens/full/delta).
        // Calling refresh would be redundant and can cause deadlocks with synchronous clients
        // like vim-lsp on Vim, which cannot respond to server requests while processing.

        self.notifier().log_info("file changed!").await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::LspService;
    use tower_lsp_server::ls_types::{
        TextDocumentContentChangeEvent, VersionedTextDocumentIdentifier,
    };

    #[tokio::test]
    async fn did_change_aborts_an_in_flight_saved_diagnostic() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = url::Url::parse("file:///test/edit-after-save.md").unwrap();
        let incarnation = server.documents.insert(
            uri.clone(),
            "# saved\n".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let content_version = server.documents.get(&uri).unwrap().content_version();
        server
            .diagnostic_scheduler()
            .spawn_synthetic_diagnostic_task_when_current(
                uri.clone(),
                incarnation,
                content_version,
            );
        assert!(server.synthetic_diagnostics.has_active_task(&uri));

        server
            .did_change_impl(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "# edited\n".to_string(),
                }],
            })
            .await;

        assert!(
            !server.synthetic_diagnostics.has_active_task(&uri),
            "didChange must supersede the saved-version pull before editing"
        );
    }

    /// A parse publishes its tree and then resolves the languages of the
    /// document's regions. The reparse of the next edit waits for that to end,
    /// so it must end once the text is outdated, however long it would take.
    /// Otherwise the document has no current tree, and requests that wait for
    /// one only briefly, such as `completionItem/resolve`, give up.
    #[tokio::test]
    async fn an_edit_is_parsed_while_the_previous_text_is_still_being_resolved() {
        use crate::config::WorkspaceSettings;
        use crate::lsp::lsp_impl::snapshot_read::SnapshotWait;
        use futures::StreamExt;
        use std::time::Duration;

        let (service, socket) = LspService::new(Kakehashi::new);
        // Unread messages to the client would block the handlers.
        tokio::spawn(socket.for_each(|_| std::future::ready(())));
        let server = service.inner();
        // Regions are resolved only when a server is configured that could
        // use them.
        server.settings_manager.apply_settings(WorkspaceSettings {
            auto_install: false,
            language_servers: std::collections::HashMap::from([(
                "unused".to_string(),
                serde_json::from_value(serde_json::json!({
                    "cmd": ["unused"],
                    "languages": ["unused"]
                }))
                .expect("valid server config"),
            )]),
            ..Default::default()
        });
        let grammar: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &grammar,
            "(fenced_code_block (info_string (language) @injection.language) \
             (code_fence_content) @injection.content)",
        )
        .expect("valid injection query");
        server
            .language
            .language_registry_for_parallel()
            .register("markdown".to_string(), grammar);
        server
            .language
            .query_store()
            .insert_injection_query("markdown".to_string(), std::sync::Arc::new(query));
        let uri = url::Url::parse("file:///test/edit-during-resolution.md").unwrap();
        server.documents.insert(
            uri.clone(),
            "# text\n".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let edit = |version: i32, text: &str| {
            server.did_change_impl(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
                    version,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            })
        };
        // Bounds a failure only; the waits end with the publish.
        let limit = Duration::from_secs(10);

        // No syntax is named like this, so the language of the block is looked
        // for in its first line, and that scan does not end by itself.
        let hold = crate::language::heuristic::hold_first_line_scan("held by the edit test");
        edit(2, "```no-such-language\nheld by the edit test\n```\n").await;
        assert!(
            matches!(
                server.wait_for_current_snapshot(&uri, limit).await,
                SnapshotWait::Current(_)
            ),
            "the tree is published before the regions are resolved"
        );
        tokio::time::timeout(limit, hold.scan_running())
            .await
            .expect("the block's first line must be scanned");

        edit(3, "```no-such-language\nanother line\n```\n").await;
        assert!(
            matches!(
                server.wait_for_current_snapshot(&uri, limit).await,
                SnapshotWait::Current(_)
            ),
            "the next edit must not wait for the outdated text's regions"
        );
    }
}
