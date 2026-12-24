//! didChange notification handler for Kakehashi.

use tower_lsp_server::ls_types::DidChangeTextDocumentParams;

use super::super::{Kakehashi, uri_to_url};
use crate::language::node_tracker::EditInfo;
use crate::lsp::text_sync::apply_content_changes_with_edits;

impl Kakehashi {
    pub(crate) async fn did_change_impl(&self, params: DidChangeTextDocumentParams) {
        let lsp_uri = params.text_document.uri;

        // Convert ls_types::Uri to url::Url for internal use
        let Ok(uri) = uri_to_url(&lsp_uri) else {
            log::warn!("Invalid URI in didChange: {}", lsp_uri.as_str());
            return;
        };

        // Serialize edits to this document, acquired as the FIRST `.await` of
        // the handler. `didChange` handlers are dispatched concurrently and the
        // read-of-old-text → reparse → persist cycle below is not atomic, so
        // without this a later edit can read the same stale base text as an
        // earlier one and apply its range to the wrong state (corrupting the
        // text, and — before clamping — panicking in `replace_range`). Taking
        // the lock before any other `.await` removes the known pre-lock yield,
        // so handlers acquire it in first-poll order. That is a strong practical
        // mitigation, not a hard guarantee of JSON-RPC wire order (tower-lsp
        // first-polls buffered futures); hard ingress-level ordering is tracked
        // in https://github.com/atusy/kakehashi/issues/342. Other documents are
        // unaffected.
        let edit_lock = self.documents.edit_lock(&uri);
        let _edit_guard = edit_lock.lock().await;

        // Stop both the timer body and any already-registered collection from
        // the previous edit before advancing the document version.
        self.debounced_diagnostics.cancel(&uri);
        // A save-triggered pull owns the exact saved incarnation/version. Abort
        // it before changing the document so it cannot publish that old result
        // after this edit. The later post-parse debounce installs the replacement.
        self.synthetic_diagnostics.remove_document(&uri);

        self.notifier()
            .log_trace(format!("[DID_CHANGE] START uri={}", uri))
            .await;

        // Retrieve the stored document's current text (the base for the diff). The
        // language is re-detected by the off-ingress reparse from the stored
        // `language_id`, so it is not needed here.
        let old_text = {
            let doc = self.documents.get(&uri);
            match doc {
                // `text_arc()` is a refcount bump, not a full copy of the pre-edit
                // text — cheap on every keystroke (#498).
                Some(d) => d.text_arc(),
                None => {
                    self.notifier()
                        .log_warning("Document not found for change event")
                        .await;
                    // We created an edit-lock entry above for a document that
                    // doesn't exist (a stray/reordered notification). Drop it so
                    // the map can't grow unboundedly from such notifications.
                    self.documents
                        .remove_edit_lock_if_unshared(&uri, &edit_lock);
                    return;
                }
            }
        };

        // Apply content changes and build tree-sitter edits
        let (text, edits) = apply_content_changes_with_edits(&old_text, params.content_changes);

        // lazy-node-identity-tracking: Apply START-priority invalidation to node tracker.
        // Use InputEdits directly for precise invalidation when available,
        // fall back to diff-based approach for full document sync.
        //
        // This must be called AFTER content changes are applied (so we have new
        // text) but BEFORE the version bump stales the tree and the off-ingress
        // reparse is scheduled (so node-position sync happens against the
        // pre-edit state).
        let invalidated_ulids = if edits.is_empty() {
            // Full document sync: no InputEdits available, reconstruct from diff
            self.bridge.apply_text_diff(&uri, &old_text, &text)
        } else {
            // Incremental sync: use InputEdits directly (precise, no over-invalidation)
            let edit_infos: Vec<EditInfo> = edits.iter().map(EditInfo::from).collect();
            self.bridge.apply_input_edits(&uri, &edit_infos)
        };

        // No pre-edit injection-token-cache invalidation: the cache is
        // content-addressed, so an edited region simply misses under its new
        // content hash and the old entry is swept by the reparse's populate.

        // Apply the edit to the store synchronously, here under the edit lock
        // (per-document-parse-scheduler ADR). The content-version bump makes the
        // published snapshot non-current, so `Document::tree` / `snapshot()` read
        // as absent until the reparse lands: a virt/native reader sees *no* tree
        // (empty fallback) rather than a stale one that predates this edit —
        // turning the #342/#374 stale-tree race into benign emptiness — while
        // `latest_snapshot` readers keep serving the stale-but-consistent
        // snapshot. The document exists (checked above) and the edit lock
        // serializes didClose, so this update is in-place, not a resurrection.
        //
        // The pre-edit tree is NOT discarded: `edits` are logged so the off-ingress
        // reparse's incremental seed (`Document::incremental_seed`, read only by
        // `reparse_latest`, never by readers) can replay them onto the published
        // tree, so a single edit reparses incrementally rather than from scratch.
        // A full-text sync (`edits` empty) forbids seeding and parses from
        // scratch (#348).
        let ticket = crate::lsp::current_writer_ticket();
        self.documents.apply_edit(&uri, text, &edits);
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
        // Stop the previous parse's eager-open batch first. A task still waiting
        // for downstream readiness has not registered host_to_virtual state yet;
        // without cancellation it could resume after this close and open an old
        // ULID that the new parse will never own or invalidate.
        self.bridge.cancel_eager_open(&uri);
        // Send didClose notifications to downstream LSs for orphaned docs. Stays in
        // the handler (text-derived). It closes the **invalidated** (old) region
        // ulids, whereas the scheduler loop's forward targets the **current** region
        // ulids — disjoint virtual documents — so even though the off-ingress loop
        // can forward a later edit's content before an earlier edit's close
        // completes, the two never act on the same downstream document.
        self.injection_coordinator()
            .close_invalidated_virtual_docs(&uri, &invalidated_ulids)
            .await;

        // Schedule the OFF-INGRESS reparse: this replaces the inline parse_document,
        // the post-parse process_injections (didChange forwarding + injected-language
        // processing + eager bridge spawn), the geometry re-merge republish, AND the
        // debounced diagnostic — all of which need the fresh tree and so run in the
        // spawned, coalescing parse loop instead of holding the writer ticket.
        //
        // The debounced diagnostic in particular MUST run post-parse, not here: this
        // handler just made the tree stale, and `prepare_diagnostic_snapshot` returns
        // `None` without one (`Document::snapshot()` requires a tree). A `None`
        // snapshot makes the debounce a no-op, skipping the on-edit host re-sync
        // (#431) that keeps a push-only `_self` host server's diagnostics following
        // edits. The handler returns without waiting on the parse.
        self.schedule_reparse(uri, ticket);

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
