//! didClose notification handler for Kakehashi.

use tower_lsp_server::ls_types::DidCloseTextDocumentParams;

use super::super::{Kakehashi, uri_to_url};

impl Kakehashi {
    #[cfg(test)]
    pub(in crate::lsp::lsp_impl) async fn clear_document_state_on_close(
        &self,
        uri: &url::Url,
    ) -> Option<u64> {
        let side_effect_lock = self.documents.side_effect_lock(uri);
        let side_effect_guard = side_effect_lock.lock().await;
        let closing_incarnation = self.clear_document_state_on_close_locked(uri).await;
        drop(side_effect_guard);
        self.documents
            .remove_side_effect_lock_if_unshared(uri, &side_effect_lock);
        closing_incarnation
    }

    async fn clear_document_state_on_close_locked(&self, uri: &url::Url) -> Option<u64> {
        let closing_incarnation = self.documents.get(uri).map(|doc| doc.incarnation());
        if let Some(incarnation) = closing_incarnation {
            self.bridge.close_host_incarnation(uri, incarnation).await;
        }
        // Results are stored in one step with a check that the document is still
        // open, see `DocumentStore::if_current`. Clearing after the removal
        // therefore leaves nothing behind: a store came first and is cleared, or
        // finds the document gone.
        self.documents.remove_preserving_side_effect_lock(uri);
        self.captures_cache.retain(|key, _| key.0 != *uri);
        self.captures_walk_cache.retain(|key, _| key.0 != *uri);
        self.cancel_captures_walks_for_document(uri);
        self.cache.remove_document(uri);
        // The match cache uses insert-then-verify. Clearing after document
        // removal ensures a straggler either inserted before this clear or
        // observes the closed document and self-removes.
        self.captures_match_cache.clear_document(uri);
        closing_incarnation
    }

    async fn close_document_lifecycle(
        &self,
        uri: &url::Url,
        after_remove: impl std::future::Future<Output = ()>,
    ) {
        let side_effect_lock = self.documents.side_effect_lock(uri);
        let side_effect_guard = side_effect_lock.lock().await;
        let closing_incarnation = self.clear_document_state_on_close_locked(uri).await;
        after_remove.await;

        if let Some(closing_incarnation) = closing_incarnation {
            self.bridge.cleanup(uri, closing_incarnation);
        }
        // `None` means another teardown already removed the document. Do not
        // invent a maximal incarnation and wipe the tracker: a reopen can land
        // between that absent observation and here, and its newer published IDs
        // must survive. The first teardown already installed the close marker,
        // which rejects any later stale mint, so skipping is leak-safe.
        self.synthetic_diagnostics.remove_document(uri);
        self.debounced_diagnostics.cancel(uri);
        self.bridge.cancel_eager_open(uri);
        self.bridge.cancel_host_eager_open(uri);
        self.bridge.forget_prepared_host(uri);

        let closed_docs = self.bridge.close_host_document(uri).await;
        if !closed_docs.is_empty() {
            log::debug!(
                target: "kakehashi::bridge",
                "Closed {} virtual documents for host {}",
                closed_docs.len(),
                uri
            );
        }

        super::super::coordinator::DiagnosticPublisher::new(self)
            .clear_host(uri)
            .await;
        self.bridge.pool_arc().close_host_bridge_document(uri).await;

        drop(side_effect_guard);
        self.documents
            .remove_side_effect_lock_if_unshared(uri, &side_effect_lock);
    }

    pub(crate) async fn did_close_impl(&self, params: DidCloseTextDocumentParams) {
        let lsp_uri = params.text_document.uri;

        // Convert ls_types::Uri to url::Url for internal use
        let Ok(uri) = uri_to_url(&lsp_uri) else {
            log::warn!("Invalid URI in didClose: {}", lsp_uri.as_str());
            return;
        };

        // Remove the document from the store when it's closed.
        // This ensures that reopening the file will properly reinitialize everything.
        //
        // The document's lock is held from the removal through every URI-scoped
        // teardown below, and its entry is kept meanwhile: didOpen takes the same
        // lock before inserting the next lifetime, and a pass that is still
        // sending for this one finishes first.
        self.close_document_lifecycle(&uri, std::future::ready(()))
            .await;

        self.notifier().log_info("file closed!").await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::config::WorkspaceSettings;
    use tokio::sync::Notify;
    use tokio::time::{Duration, timeout};
    use tower_lsp_server::LspService;
    use tower_lsp_server::ls_types::{DidOpenTextDocumentParams, TextDocumentItem};
    use url::Url;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_clears_captures_that_are_stored_meanwhile() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let service = Arc::new(service);
        let server = service.inner();
        let uri = Url::parse("file:///test/captures-stored-during-close").unwrap();
        server
            .documents
            .insert(uri.clone(), "text".to_string(), None, None);
        let incarnation = server.documents.get(&uri).unwrap().incarnation();

        let close = tokio::task::block_in_place(|| {
            server.documents.if_current(&uri, incarnation, 0, || {
                let (started, start) = std::sync::mpsc::channel();
                let close = tokio::spawn({
                    let (service, uri) = (Arc::clone(&service), uri.clone());
                    async move {
                        started.send(()).unwrap();
                        service.inner().clear_document_state_on_close(&uri).await
                    }
                });
                // The close goes as far as it can before the result is stored.
                start.recv().unwrap();
                std::thread::sleep(Duration::from_millis(100));
                server
                    .captures_cache
                    .entry((uri.clone(), "highlights".to_string()))
                    .or_default()[0] = Some(("result".to_string(), Arc::new(Vec::new())));
                close
            })
        });
        let closed = close.expect("the document is open").await.unwrap();

        assert_eq!(closed, Some(incarnation));
        assert!(server.captures_cache.is_empty(), "nothing may stay behind");
    }

    #[tokio::test]
    async fn fast_reopen_waits_for_complete_did_close_cleanup() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let service = Arc::new(service);
        let server = service.inner();
        server.settings_manager.apply_settings(WorkspaceSettings {
            auto_install: false,
            ..Default::default()
        });
        let uri = Url::parse("file:///test/close-cleanup-fast-reopen").unwrap();
        server
            .documents
            .insert(uri.clone(), "old".to_string(), None, None);

        let cleanup_paused = Arc::new(Notify::new());
        let release_cleanup = Arc::new(Notify::new());
        let close = {
            let service = Arc::clone(&service);
            let uri = uri.clone();
            let cleanup_paused = Arc::clone(&cleanup_paused);
            let release_cleanup = Arc::clone(&release_cleanup);
            tokio::spawn(async move {
                service
                    .inner()
                    .close_document_lifecycle(&uri, async move {
                        cleanup_paused.notify_one();
                        release_cleanup.notified().await;
                    })
                    .await;
            })
        };
        cleanup_paused.notified().await;
        assert!(server.documents.get(&uri).is_none());

        let reopen_started = Arc::new(Notify::new());
        let reopen = {
            let service = Arc::clone(&service);
            let uri = uri.clone();
            let reopen_started = Arc::clone(&reopen_started);
            tokio::spawn(async move {
                service
                    .inner()
                    .did_open_impl_with_lock_probe(
                        DidOpenTextDocumentParams {
                            text_document: TextDocumentItem {
                                uri: crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
                                language_id: "plaintext".to_string(),
                                version: 1,
                                text: "new".to_string(),
                            },
                        },
                        async move { reopen_started.notify_one() },
                    )
                    .await;
            })
        };
        reopen_started.notified().await;
        assert!(
            server.documents.get(&uri).is_none(),
            "reopen must not expose new state during old-lifetime cleanup"
        );

        release_cleanup.notify_one();
        timeout(Duration::from_secs(1), async {
            loop {
                if server
                    .documents
                    .get(&uri)
                    .is_some_and(|doc| doc.text() == "new")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reopen should proceed after cleanup releases the lock");

        close.abort();
        reopen.abort();
        for (name, task) in [("didClose", close), ("didOpen", reopen)] {
            if let Err(error) = task.await {
                assert!(error.is_cancelled(), "{name} task panicked: {error}");
            }
        }
    }
}
