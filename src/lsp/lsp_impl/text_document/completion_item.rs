//! completionItem/resolve implementation for Kakehashi.
//!
//! Routes the resolve request to the single downstream server that produced
//! the completion item, identified by the Kakehashi envelope embedded in
//! `CompletionItem.data` during the original completion fan-out.

use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::CompletionItem;
use url::Url;

use super::super::Kakehashi;
use crate::lsp::bridge::{
    CompletionResolveDocument, HostRevision, LifecycleBusy, REOPEN_WAIT, RegionOffset, RequestText,
    UpstreamId,
};
use crate::lsp::bridge::{KakehashiEnvelope, extract_envelope};
use crate::lsp::current_upstream_id;
use crate::lsp::lsp_impl::region_offset::{
    LiveRegion, resolve_regions_at, resolved_region_geometry,
};

impl Kakehashi {
    /// Handle a `completionItem/resolve` request.
    ///
    /// Delegates to the pool's `dispatch_completion_resolve`, which strips the
    /// envelope, routes to the origin server, and re-envelopes the result —
    /// transforming coordinates on the virt path only, since a host-layer item
    /// is already in host coordinates. Falls back gracefully at every failure
    /// point, except a client cancel, which surfaces as `RequestCancelled`.
    pub(crate) async fn completion_resolve_impl(
        &self,
        params: CompletionItem,
    ) -> Result<CompletionItem> {
        // A lazy resolve can arrive after edits changed a formerly contiguous
        // combined document into one with masked host gaps. Fail closed for
        // legacy/stale envelopes before the downstream can add new edits.
        //
        // A genuine HOST-layer item (#958) carries no region — it is forwarded
        // verbatim in host coordinates — so this gate, which resolves the
        // envelope's `region_id` and would find nothing for the empty host one,
        // is skipped. `is_host_layer` additionally requires that empty
        // `region_id`, so a conforming client can't skip the gate merely by
        // toggling `host_layer` on a virt envelope. It is not a security
        // boundary (the envelope round-trips through unprotected client `data`)
        // — it guards against accidental bypass, and the host path fails soft.
        let Some(envelope) = extract_envelope(&params) else {
            return Ok(params);
        };
        let Ok(host_uri) = Url::parse(&envelope.host_uri) else {
            return Ok(params);
        };
        // Refuse an old lifetime before connection acquisition or a parse
        // wait on the reopened document. Rechecked under the side effect lock.
        if !self.host_incarnation_is_current(&host_uri, envelope.incarnation) {
            return Ok(params);
        }
        let upstream_id = current_upstream_id();
        let (cancel_rx, _cancel_guard) = self.subscribe_cancel(upstream_id.as_ref());
        let _sweep = crate::lsp::lsp_impl::bridge_context::UpstreamRegistrySweepGuard::new(
            self.bridge.pool_arc(),
            upstream_id.clone(),
        );
        let resolve =
            self.resolve_completion_once_settled(params, &envelope, &host_uri, upstream_id);
        match cancel_rx {
            Some(rx) => tokio::select! {
                biased;
                _ = rx => Err(tower_lsp_server::jsonrpc::Error::request_cancelled()),
                item = resolve => Ok(item),
            },
            None => Ok(resolve.await),
        }
    }

    /// Resolve `params`, starting over when the document is just being opened,
    /// closed or reopened on a server. Everything the attempt read or checked
    /// may have changed by then (the text, the region, the connection), so
    /// nothing of it is carried over.
    ///
    /// The usual case is a replaced server whose documents are being opened
    /// again, and requests already wait up to `REOPEN_WAIT` for that. It
    /// bounds the waits of all attempts together: the lock can also be held
    /// for a whole server start, or be queued for behind a slow reply, and
    /// the item is usable without its details.
    async fn resolve_completion_once_settled(
        &self,
        params: CompletionItem,
        envelope: &KakehashiEnvelope,
        host_uri: &Url,
        upstream_id: Option<UpstreamId>,
    ) -> CompletionItem {
        let mut waited = std::time::Duration::ZERO;
        loop {
            match self
                .attempt_completion_resolve(params.clone(), envelope, host_uri, upstream_id.clone())
                .await
            {
                Ok(item) => return item,
                Err(LifecycleBusy) => {
                    let start = tokio::time::Instant::now();
                    let settled = tokio::time::timeout(
                        REOPEN_WAIT.saturating_sub(waited),
                        self.bridge.pool().wait_for_host_lifecycle(host_uri),
                    )
                    .await;
                    waited += start.elapsed();
                    if settled.is_err() {
                        log::debug!(
                            target: "kakehashi::bridge",
                            "completionItem/resolve: {host_uri} was still being opened or closed after {waited:?}; returning item unresolved"
                        );
                        return params;
                    }
                    // As before the first attempt: no connection for a
                    // document that was closed in the meantime.
                    if !self.host_incarnation_is_current(host_uri, envelope.incarnation) {
                        return params;
                    }
                }
            }
        }
    }

    /// Resolve `params` on its origin server against the document as it is
    /// now. The item comes back unresolved when the document changed before
    /// the reply arrived.
    async fn attempt_completion_resolve(
        &self,
        params: CompletionItem,
        envelope: &KakehashiEnvelope,
        host_uri: &Url,
        upstream_id: Option<UpstreamId>,
    ) -> std::result::Result<CompletionItem, LifecycleBusy> {
        // The resolve may have to start the origin and open the document on
        // it. Asked again once the connection is ready.
        if !self.settings_select_item_origin(envelope, host_uri) {
            return Ok(params);
        }
        let unresolved = params.clone();
        let settings = self.settings_manager.load_settings();
        let mut revision_then = None;
        // Polled only after the origin connection is ready. Do not hold an
        // side effect lock during a handshake, parse wait, or downstream reply.
        let document = async {
            let document = self.capture_resolve_document(envelope, host_uri).await?;
            revision_then = Some(document.revision.content_version);
            Some(document)
        };
        let resolved = self
            .bridge
            .pool()
            .dispatch_completion_resolve(params, &settings, upstream_id, document)
            .await?;
        // Edits after enqueue are allowed to proceed, but their older
        // reply must not surface coordinates for the superseded text.
        if !self.host_incarnation_is_current(host_uri, envelope.incarnation) {
            log::debug!(
                target: "kakehashi::bridge",
                "completionItem/resolve: {host_uri} was reopened while resolving; returning item unresolved"
            );
            return Ok(unresolved);
        }
        let revision_now = self
            .documents
            .get(host_uri)
            .map(|document| document.content_version());
        if revision_now != revision_then {
            log::debug!(
                target: "kakehashi::bridge",
                "completionItem/resolve: {host_uri} was edited while resolving; returning item unresolved"
            );
            return Ok(unresolved);
        }
        Ok(resolved)
    }

    fn settings_select_item_origin(&self, envelope: &KakehashiEnvelope, host_uri: &Url) -> bool {
        self.settings_select_server(
            host_uri,
            (!envelope.is_host_layer()).then_some(envelope.injection_language.as_str()),
            &envelope.origin,
        )
    }

    /// Capture the current text of the item's document, and for a virtual item
    /// the current geometry of its region, under the document's side effect lock,
    /// which the result keeps. `None` when the item no longer belongs to the
    /// document as it is now, or its origin to the settings as they are now.
    async fn capture_resolve_document(
        &self,
        envelope: &KakehashiEnvelope,
        host_uri: &Url,
    ) -> Option<CompletionResolveDocument> {
        if !self.host_incarnation_is_current(host_uri, envelope.incarnation) {
            return None;
        }
        if !envelope.is_host_layer() {
            self.wait_for_resolve_parse(host_uri).await;
        }
        let side_effect_lock = self.documents.side_effect_lock(host_uri);
        let side_effect_guard = std::sync::Arc::clone(&side_effect_lock).lock_owned().await;
        let prepared = (|| {
            if !self.host_incarnation_is_current(host_uri, envelope.incarnation)
                || !self.settings_select_item_origin(envelope, host_uri)
            {
                return None;
            }
            let (host_text, incarnation, content_version, superseded) = {
                let doc = self.documents.get(host_uri)?;
                (
                    doc.text_arc(),
                    doc.incarnation(),
                    doc.content_version(),
                    doc.version_cancel_token(),
                )
            };
            if Some(incarnation) != envelope.incarnation {
                return None;
            }
            let (language_id, text, geometry) = if envelope.is_host_layer() {
                (self.document_language(host_uri)?, host_text, None)
            } else {
                let region = self.completion_resolve_region(
                    host_uri,
                    envelope,
                    Some((incarnation, content_version)),
                )?;
                let text = std::sync::Arc::from(region.resolved.virtual_content.as_str());
                let (offset, end, contiguous, language) = resolved_region_geometry(region);
                if !completion_geometry_matches(envelope, &offset, contiguous, &language) {
                    return None;
                }
                (language, text, Some((offset, end)))
            };
            Some((
                language_id,
                RequestText::new(text, superseded),
                geometry,
                HostRevision {
                    incarnation,
                    content_version,
                },
            ))
        })();
        let Some((language_id, text, geometry, revision)) = prepared else {
            drop(side_effect_guard);
            self.documents
                .remove_side_effect_lock_if_unshared(host_uri, &side_effect_lock);
            return None;
        };
        Some(CompletionResolveDocument {
            host_uri: host_uri.clone(),
            language_id,
            text,
            geometry,
            revision,
            side_effect_guard,
        })
    }
}

impl Kakehashi {
    /// The region a completion item resolves through, rebuilt from the live
    /// parse; `None` unless its servers hold the kind of text the item was
    /// minted from. Only at `revision` when given (see [`resolve_regions_at`]).
    ///
    /// - An item minted as is: `None` once the region may be prepared. Its
    ///   text as is describes nothing a prepared region's servers hold (see
    ///   `resolve_region_offset`), and syncing it would replace their text.
    /// - An item minted from a prepared document: always. Nothing is synced
    ///   for it (the pool sends its resolve only to a server holding the
    ///   text prepared from the region's current one, see
    ///   `LanguageServerPool::queue_if_holding_text_prepared_from`), and
    ///   nothing its answer says of positions is read but the edits it
    ///   adds, through the map that server holds. What the lifecycle
    ///   pass knows of the region is not asked: a request may have opened
    ///   the document with its prepared text before the pass recorded it.
    fn completion_resolve_region(
        &self,
        host_url: &Url,
        envelope: &KakehashiEnvelope,
        revision: Option<(u64, u64)>,
    ) -> Option<LiveRegion> {
        let region = resolve_regions_at(
            &self.documents,
            &self.language,
            &self.bridge,
            host_url,
            &[&envelope.region_id],
            revision,
        )
        .pop()
        .flatten()?;
        let resolvable = envelope.offset.prepared
            || !self.bridge.region_coordinates_may_be_prepared(
                host_url,
                &region.resolved.injection_language,
                &envelope.region_id,
            );
        resolvable.then_some(region)
    }
}

fn completion_geometry_matches(
    envelope: &KakehashiEnvelope,
    live_offset: &RegionOffset,
    contiguous: bool,
    live_language: &str,
) -> bool {
    let produced_at = RegionOffset::from(&envelope.offset);
    !envelope.region_id.is_empty()
        && contiguous
        // The start identifies the region; the per-line columns below it
        // grow with the region and are read live for translation.
        && produced_at.line() == live_offset.line()
        && produced_at.columns().first() == live_offset.columns().first()
        // The region may have been re-routed (a shebang edit under an
        // `unknown` injection) without moving; the item belongs to the
        // language it was produced for.
        && envelope.injection_language == live_language
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    #[cfg(unix)]
    use {crate::lsp::bridge::ConnectionHandle, std::sync::Arc};

    fn envelope(region_id: &str) -> KakehashiEnvelope {
        serde_json::from_value(serde_json::json!({
            "origin": "lua-ls",
            "injection_language": "lua",
            "host_uri": "file:///test.md",
            "region_id": region_id,
            "inner": null,
            "offset": { "line": 3, "column": 2, "line_column_offsets": [2] },
            "region_end": [3, 8]
        }))
        .expect("valid envelope")
    }

    /// An item minted while its document went as is, resolved once the
    /// region is prepared: the region is not rebuilt for it, so its text as
    /// is never reaches the bridge to replace the prepared one.
    #[tokio::test]
    async fn an_item_minted_as_is_is_not_resolved_once_its_region_is_prepared() {
        use std::sync::Arc;
        let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = tower_lsp_server::LspService::new(|client| {
            crate::lsp::lsp_impl::Kakehashi::with_cancel_forwarder(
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
        let uri = url::Url::parse("file:///hinted.rs").unwrap();
        let text = r#"fn main() { let x = "a"; }"#;
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let region = server
            .injection_coordinator()
            .resolve_injection_data(&uri, "rust")
            .unwrap()
            .remove(0);
        let mut envelope = envelope(&region.region_id);
        envelope.host_uri = uri.to_string();
        envelope.injection_language = "rust".to_string();

        // As is: the region is rebuilt for the resolve.
        assert!(
            server
                .completion_resolve_region(&uri, &envelope, None)
                .is_some()
        );

        // Prepared since (the pair gained its peer): not rebuilt.
        let target = server.bridge.prepare_target("rust", "rust").unwrap();
        let answer =
            serde_json::from_value(serde_json::json!({"segments": [{"type": "content"}]})).unwrap();
        server.bridge.answer_prepare_for_test(
            &target,
            crate::lsp::bridge::PrepareInput {
                host_uri: &uri,
                host_language: "rust",
                injection_language: "rust",
                region_id: &region.region_id,
                virtual_text: &region.content,
                gaps: &[],
            },
            crate::lsp::bridge::PrepareAnswer::Prepared(Arc::new(
                crate::lsp::bridge::apply_prepare_result(
                    &region.content,
                    &crate::lsp::bridge::VirtualLayout::single(&region.content),
                    Some(answer),
                )
                .unwrap(),
            )),
            true,
        );
        assert!(
            server
                .completion_resolve_region(&uri, &envelope, None)
                .is_none()
        );

        // One minted from the prepared document is: nothing is synced for
        // it, and the pool sends its resolve only to a server holding the
        // prepared text.
        envelope.offset.prepared = true;
        assert!(
            server
                .completion_resolve_region(&uri, &envelope, None)
                .is_some()
        );
    }

    #[test]
    fn completion_resolve_requires_current_contiguous_geometry() {
        let offset = RegionOffset::with_per_line_offsets(3, vec![2]);
        let region = envelope("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert!(completion_geometry_matches(&region, &offset, true, "lua"));
        assert!(!completion_geometry_matches(
            &envelope(""),
            &offset,
            true,
            "lua"
        ));
        assert!(!completion_geometry_matches(&region, &offset, false, "lua"));
        let mut prepared = envelope("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        prepared.offset.prepared = true;
        assert!(
            completion_geometry_matches(&prepared, &offset, true, "lua"),
            "an item minted from a prepared document is held to the same region"
        );
        assert!(!completion_geometry_matches(
            &prepared, &offset, false, "lua"
        ));
        let moved = RegionOffset::with_per_line_offsets(4, vec![2]);
        assert!(
            !completion_geometry_matches(&region, &moved, true, "lua"),
            "a region that moved is not the region the item was produced for"
        );
        assert!(
            !completion_geometry_matches(&region, &offset, true, "python"),
            "a region re-routed to another language is not the region the item was produced for"
        );
        let grown = RegionOffset::with_per_line_offsets(3, vec![2, 2, 2]);
        assert!(
            completion_geometry_matches(&region, &grown, true, "lua"),
            "a blockquoted region that grew is still the region the item was produced for"
        );
    }

    /// An open document with one HTML region, a server that has the document
    /// and the region open, and a completion item that server produced.
    #[cfg(unix)]
    pub(in crate::lsp::lsp_impl) struct Served {
        service: tower_lsp_server::LspService<Kakehashi>,
        uri: Url,
        incarnation: u64,
        pub(in crate::lsp::lsp_impl) item: CompletionItem,
        pub(in crate::lsp::lsp_impl) origin: Arc<ConnectionHandle>,
    }

    #[cfg(unix)]
    const TEXT: &str = r#"fn main() { let content = "<div>"; }"#;

    #[cfg(unix)]
    impl Served {
        pub(in crate::lsp::lsp_impl) async fn new(host_layer: bool) -> Self {
            use crate::lsp::bridge::{HostDocument, VirtualDocumentUri};
            use futures::StreamExt;

            let (service, socket) = tower_lsp_server::LspService::new(Kakehashi::new);
            tokio::spawn(socket.for_each(|_| std::future::ready(())));
            let server = service.inner();
            let grammar: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
            let query = tree_sitter::Query::new(
                &grammar,
                r#"((string_literal (string_content) @injection.content)
                    (#set! injection.language "html"))"#,
            )
            .expect("valid injection query");
            server
                .language
                .language_registry_for_parallel()
                .register("rust".into(), grammar);
            server
                .language
                .query_store()
                .insert_injection_query("rust".into(), Arc::new(query));
            let config: crate::config::settings::BridgeServerConfig =
                serde_json::from_value(serde_json::json!({
                    "cmd": ["sh", "-c", "cat >/dev/null"],
                    "languages": ["rust", "html"],
                    "workspaceMarkers": []
                }))
                .expect("valid server config");
            apply_settings(server, &config, true);

            let uri = Url::parse("file:///resolve-lifecycle.rs").expect("valid uri");
            let incarnation =
                server
                    .documents
                    .insert(uri.clone(), TEXT.into(), Some("rust".into()), None);
            publish_parse(server, &uri, TEXT);
            let pool = server.bridge.pool();
            pool.open_host_incarnation(&uri, incarnation).await;
            let origin = resolving_connection(std::path::Path::new("/dev/null")).await;
            pool.insert_connection(Arc::clone(&origin)).await;

            let (_, Some(regions)) = server
                .injection_coordinator()
                .bridge_injections(&uri)
                .expect("the document is parsed")
            else {
                panic!("the document has a region")
            };
            let region_id = regions[0].region_id.as_str();
            let uri_lsp = crate::lsp::lsp_impl::url_to_uri(&uri).expect("valid uri");
            // Only the record that the region is open matters here.
            let (mut wire, _sent) = tokio::sync::mpsc::channel(8);
            pool.ensure_document_opened(
                &mut wire,
                &uri,
                &VirtualDocumentUri::new(&uri_lsp, "html", region_id),
                "<div>",
                origin.key(),
            )
            .await
            .expect("the region opens");
            pool.eager_open_host_document(
                "test",
                &config,
                &HostDocument {
                    uri: &uri,
                    language_id: "rust",
                    text: TEXT,
                    revision: Some(HostRevision {
                        incarnation,
                        content_version: 0,
                    }),
                },
                None,
            )
            .await;
            assert!(pool.is_host_document_opened(&uri, "test").await);

            let (line, column) = (0, TEXT.find("<div>").expect("region text"));
            let envelope = serde_json::json!({
                "origin": "test",
                "injection_language": if host_layer { "" } else { "html" },
                "incarnation": incarnation,
                "host_uri": uri.as_str(),
                "region_id": if host_layer { "" } else { region_id },
                "inner": null,
                "offset": { "line": line, "column": column, "line_column_offsets": [column] },
                "region_end": [line, column + "<div>".len()],
                "host_layer": host_layer
            });
            Self {
                item: CompletionItem {
                    label: "item".into(),
                    data: Some(serde_json::json!({ "kakehashi": envelope })),
                    ..Default::default()
                },
                service,
                uri,
                incarnation,
                origin,
            }
        }

        pub(in crate::lsp::lsp_impl) fn server(&self) -> &Kakehashi {
            self.service.inner()
        }

        /// Publish settings that no longer select the server for the document
        /// or its region.
        pub(in crate::lsp::lsp_impl) fn deselect_server(&self) {
            let settings = self.server().settings_manager.load_settings();
            apply_settings(self.server(), &settings.language_servers["test"], false);
        }

        fn lifecycle(&self) -> Arc<tokio::sync::RwLock<()>> {
            self.server().bridge.pool().host_lifecycle_lock(&self.uri)
        }

        /// Drive `resolve` until it waits for the lifecycle lock, which then
        /// has one more reference than the `held` ones.
        async fn until_waiting(
            &self,
            resolve: &mut (impl Future<Output = Result<CompletionItem>> + Unpin),
            held: usize,
        ) {
            loop {
                tokio::select! {
                    biased;
                    item = &mut *resolve => panic!("resolve must wait for the lock: {item:?}"),
                    () = tokio::task::yield_now() => {}
                }
                // This count includes the reference it is taken through.
                if Arc::strong_count(&self.lifecycle()) > held + 1 {
                    return;
                }
            }
        }
    }

    #[cfg(unix)]
    fn apply_settings(
        server: &Kakehashi,
        config: &crate::config::settings::BridgeServerConfig,
        selected: bool,
    ) {
        let bridge = serde_json::json!({
            "bridge": { "_self": { "enabled": selected }, "html": { "enabled": selected } }
        });
        server
            .settings_manager
            .apply_settings(crate::config::WorkspaceSettings {
                auto_install: false,
                languages: std::collections::HashMap::from([(
                    "rust".to_string(),
                    serde_json::from_value(bridge).expect("valid language settings"),
                )]),
                language_servers: std::collections::HashMap::from([(
                    "test".to_string(),
                    config.clone(),
                )]),
                ..Default::default()
            });
    }

    #[cfg(unix)]
    fn publish_parse(server: &Kakehashi, uri: &Url, text: &str) {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .expect("the grammar loads");
        let document = server.documents.get(uri).expect("the document is open");
        assert!(
            document.publish_snapshot(&Arc::new(crate::document::snapshot::ParseSnapshot {
                text: Arc::from(text),
                tree: parser.parse(text, None),
                language: Some("rust".into()),
                parsed_version: document.content_version(),
                incarnation: document.incarnation(),
                injection_regions: None,
                regions: None,
                layer_trees: Arc::new(std::sync::OnceLock::new()),
            }))
        );
    }

    /// A connection that can resolve completion items and code actions and
    /// writes everything it is sent to `received`.
    #[cfg(unix)]
    async fn resolving_connection(received: &std::path::Path) -> Arc<ConnectionHandle> {
        use tower_lsp_server::ls_types::{
            CodeActionOptions, CodeActionProviderCapability, CompletionOptions, ServerCapabilities,
        };
        let command = ["sh", "-c", "cat > \"$1\"", "sh"].map(String::from);
        let received = received.to_str().expect("a UTF-8 path").to_string();
        crate::lsp::bridge::test_helpers::create_handle_with_command(
            crate::lsp::bridge::ConnectionState::Ready,
            crate::lsp::bridge::ConnectionKey::for_server("test"),
            command.into_iter().chain([received]).collect(),
            Some(ServerCapabilities {
                code_action_provider: Some(CodeActionProviderCapability::Options(
                    CodeActionOptions {
                        resolve_provider: Some(true),
                        ..Default::default()
                    },
                )),
                completion_provider: Some(CompletionOptions {
                    resolve_provider: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .0
    }

    /// While a resolve waits for a lifecycle change, the document can be
    /// edited and its server replaced. The resolve then has to use the new
    /// text and the new connection: a reply for the old text is refused, and
    /// one from the old connection never comes.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case::host_item(true)]
    #[case::virtual_item(false)]
    #[tokio::test]
    async fn resolve_starts_over_after_a_lifecycle_change(#[case] host_layer: bool) {
        let served = Served::new(host_layer).await;
        let server = served.server();
        let lifecycle = served.lifecycle();
        let change = lifecycle.write().await;
        let mut resolve = Box::pin(server.completion_resolve_impl(served.item.clone()));
        served.until_waiting(&mut resolve, 2).await;

        assert!(
            server
                .documents
                .side_effect_lock(&served.uri)
                .try_lock()
                .is_ok(),
            "an edit must not wait for the resolve"
        );
        // The same length, so that the region keeps its identity.
        let edited = TEXT.replace("<div>", "<pre>");
        server
            .documents
            .update_document(served.uri.clone(), edited.clone(), None);
        publish_parse(server, &served.uri, &edited);
        let received = tempfile::NamedTempFile::new().expect("a temporary file");
        let replacement = resolving_connection(received.path()).await;
        server
            .bridge
            .pool()
            .insert_connection(Arc::clone(&replacement))
            .await;
        drop(change);

        let request = loop {
            tokio::select! {
                biased;
                item = &mut resolve => panic!("the request must be sent: {item:?}"),
                () = tokio::task::yield_now() => {}
            }
            if let [id] = replacement.router().pending_ids()[..] {
                break id;
            }
        };
        assert_eq!(served.origin.router().pending_count(), 0);
        assert!(
            lifecycle.try_write().is_ok(),
            "a close must not wait for the reply"
        );
        let sent = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let sent = std::fs::read_to_string(received.path()).expect("readable");
                if let Some((before, _)) = sent.split_once("completionItem/resolve") {
                    break before.to_string();
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the request reaches the new server");
        assert!(
            sent.contains("<pre>") && !sent.contains("<div>"),
            "the new text must go out before the request: {sent}"
        );
        let _ = replacement.router().route(serde_json::json!({
            "jsonrpc": "2.0",
            "id": request.as_i64(),
            "result": { "label": "item", "detail": "resolved" }
        }));
        let item = resolve.await.expect("resolve never fails by itself");
        assert_eq!(item.detail.as_deref(), Some("resolved"));
    }

    /// The close finds the lock still in use by the waiting resolve, so the
    /// resolve has to remove it.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case::host_item(true)]
    #[case::virtual_item(false)]
    #[tokio::test]
    async fn resolve_gives_up_when_the_document_closes_meanwhile(#[case] host_layer: bool) {
        let served = Served::new(host_layer).await;
        let server = served.server();
        let pool = server.bridge.pool();
        // Keeps the close waiting, and with it the resolve behind it.
        let request = served.lifecycle().read_owned().await;
        let mut close = Box::pin(pool.close_host_incarnation(&served.uri, served.incarnation));
        assert!(futures::poll!(&mut close).is_pending());
        let mut resolve = Box::pin(server.completion_resolve_impl(served.item.clone()));
        served.until_waiting(&mut resolve, 3).await;

        drop(request);
        close.await;
        let item = resolve.await.expect("resolve never fails by itself");

        assert_eq!(item, served.item);
        assert_eq!(served.origin.router().pending_count(), 0);
        assert!(pool.existing_host_lifecycle_lock(&served.uri).is_none());
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn resolve_returns_the_item_unresolved_when_the_change_takes_too_long() {
        let served = Served::new(true).await;
        let lifecycle = served.lifecycle();
        let _change = lifecycle.write().await;
        let start = tokio::time::Instant::now();

        let item = served
            .server()
            .completion_resolve_impl(served.item.clone())
            .await
            .expect("resolve never fails by itself");

        assert_eq!(item, served.item);
        assert!(start.elapsed() >= REOPEN_WAIT);
        assert!(start.elapsed() < REOPEN_WAIT * 2);
    }

    /// Only the wait for the parse is bounded here: the connection is ready.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn resolve_waits_only_once_for_a_pending_parse() {
        let served = Served::new(false).await;
        let server = served.server();
        server
            .documents
            .update_document(served.uri.clone(), format!("{TEXT} "), None);
        let start = tokio::time::Instant::now();
        server.wait_for_resolve_parse(&served.uri).await;
        let one_wait = start.elapsed();
        assert!(!one_wait.is_zero(), "the parse must be pending");

        let start = tokio::time::Instant::now();
        let item = server
            .completion_resolve_impl(served.item.clone())
            .await
            .expect("resolve never fails by itself");

        assert_eq!(item, served.item);
        assert_eq!(start.elapsed(), one_wait);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_can_be_cancelled_while_it_waits() {
        let served = Served::new(true).await;
        let server = served.server();
        let lifecycle = served.lifecycle();
        let _change = lifecycle.write().await;
        let mut resolve = Box::pin(crate::lsp::request_id::CURRENT_REQUEST_ID.scope(
            Some(tower_lsp_server::jsonrpc::Id::Number(77)),
            server.completion_resolve_impl(served.item.clone()),
        ));
        served.until_waiting(&mut resolve, 2).await;

        server
            .bridge
            .cancel_forwarder()
            .forward_cancel(UpstreamId::Number(77))
            .expect("the cancel is forwarded");

        let error = resolve.await.expect_err("a cancelled request fails");
        assert_eq!(
            error.code,
            tower_lsp_server::jsonrpc::Error::request_cancelled().code
        );
        assert_eq!(Arc::strong_count(&lifecycle), 2, "the wait must be over");
    }
}
