//! Shared fan-out for whole-document bridged requests.
//!
//! documentLink, documentColor, foldingRange, and codeLens all follow the same shape: no
//! position parameter, so the request fans out to every resolved bridge
//! virtual document, uses the preferred strategy within each document, and
//! concatenates those results. This module hosts that shape once; the per-method
//! handlers supply only the LSP method name and the downstream send call.
//!
//! The fan-out is the virt layer of the resolved layer order
//! (cross-layer-aggregation); the host layer (host-document-bridge) bridges
//! the host document itself with the real URI and the response verbatim.
//! `preferred` returns the highest-priority non-empty layer, while
//! `concatenated` merges every selected layer's list in priority order.

use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};

use tokio::task::JoinSet;
use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::{NumberOrString, Uri};

use crate::lsp::aggregation::server::{
    FanInResult, FanOutTask, dispatch_host_preferred, dispatch_preferred,
    dispatch_preferred_with_tokens, mint_region_progress_source,
};
use crate::lsp::bridge::{ClientProgressAggregator, ClientProgressDeregisterGuard, HostDocument};

use super::bridge_context::{DocumentRequestContext, parse_host_verbatim};
use super::{Kakehashi, uri_to_url};

pub(super) struct HostWholeDocumentResponse<T> {
    pub(super) items: Vec<T>,
    pub(super) server_name: String,
    pub(super) host_uri: url::Url,
    pub(super) incarnation: Option<u64>,
    pub(super) connection_generation: u64,
    pub(super) handle: Arc<crate::lsp::bridge::ConnectionHandle>,
}

impl Kakehashi {
    /// Fan out a whole-document bridged request to all injection regions.
    ///
    /// Within the virt layer, each region uses the preferred server strategy
    /// and the region results are concatenated because regions are disjoint.
    /// The virt arm returns `None` when there are no injection regions, no
    /// configured virt servers, or every region returned empty. The final
    /// cross-layer result still follows the configured layer strategy, so the
    /// host layer can answer when the virt arm is empty and `concatenated`
    /// can merge non-empty virt and host lists.
    ///
    /// `client_progress_token` is the editor's `workDoneToken`, if any: when
    /// `Some`, one shared aggregator relays the first region to begin as a single
    /// `Begin → … → End` on that token (ls-bridge-client-progress); `None` (the
    /// fast methods that don't advertise `workDoneProgress`) keeps prior behavior.
    pub(super) async fn whole_document_fan_out<T, F, Fut, H>(
        &self,
        lsp_uri: &Uri,
        method_name: &'static str,
        raw_params: serde_json::Value,
        client_progress_token: Option<NumberOrString>,
        send: F,
        on_host_winner: H,
    ) -> Result<Option<Vec<T>>>
    where
        T: Send + 'static + serde::de::DeserializeOwned,
        F: Fn(FanOutTask) -> Fut + Clone + Send + 'static,
        Fut: Future<Output = io::Result<Option<Vec<T>>>> + Send + 'static,
        H: FnOnce(HostWholeDocumentResponse<T>) -> Option<Vec<T>> + Send,
    {
        let virt = async {
            // Convert ls_types::Uri to url::Url for internal use
            let Ok(uri) = uri_to_url(lsp_uri) else {
                log::warn!("Invalid URI in {}: {}", method_name, lsp_uri.as_str());
                return Ok(None);
            };

            log::debug!("{} called for {}", method_name, uri);

            // Resolve a CURRENT parse snapshot with a bounded wait (parse-snapshot
            // ADR §3). This family is nominally serve-stale, but the region
            // resolution below MINTS tracker ULIDs — a live-position index — so a
            // stale snapshot must not feed it (a stale read never mints); until the
            // snapshot-owned region ordinals land, staleness degrades to `Ok(None)`
            // (the native/empty fallback), self-correcting on the client's next
            // request. The former parse-on-demand fallback is gone: readers never
            // parse inline.
            let snapshot = match self
                .wait_for_current_snapshot(&uri, std::time::Duration::from_millis(200))
                .await
            {
                crate::lsp::lsp_impl::snapshot_read::SnapshotWait::Current(snapshot) => snapshot,
                _ => {
                    log::debug!("{}: no current parse snapshot for {}", method_name, uri);
                    return Ok(None);
                }
            };
            let Some(language_name) = snapshot.language.clone() else {
                log::debug!("{}: No language detected", method_name);
                return Ok(None);
            };
            if snapshot.tree.is_none() {
                log::debug!("{}: no tree (parser unavailable) for {}", method_name, uri);
                return Ok(None);
            }

            // Preferred may use another layer; concatenated deliberately
            // rejects the request rather than present a partial set as complete.
            let all_regions = self
                .whole_document_regions(&uri, &snapshot)
                .ok_or_else(tower_lsp_server::jsonrpc::Error::content_modified)?;

            if all_regions.is_empty() {
                return Ok(None);
            }
            let superseded = self.documents.superseded_token(
                &uri,
                snapshot.incarnation,
                snapshot.parsed_version,
            );

            // Get upstream request ID from task-local storage (set by RequestIdCapture middleware)
            let upstream_request_id = crate::lsp::current_upstream_id();

            // Subscribe to cancel notifications so we can abort early on $/cancelRequest.
            // _cancel_guard ensures automatic unsubscribe when this scope exits.
            let (cancel_rx, _cancel_guard) = self.subscribe_cancel(upstream_request_id.as_ref());

            let pool = self.bridge.pool_arc();

            // Outer JoinSet: one task per injection region, all in parallel
            let mut outer_join_set: JoinSet<(usize, Option<Vec<T>>)> = JoinSet::new();

            // Shared client progress across all regions: one aggregator + one
            // teardown guard for the whole request. The winner rule shows the first
            // region to begin as one coherent Begin → … → End on the editor's token
            // (ls-bridge-client-progress, #455). `None` (no advertised token) keeps
            // the prior behavior — used by the fast helper methods that don't
            // advertise `workDoneProgress`.
            let shared_cp = client_progress_token.map(|client_token| {
                (
                    Arc::new(Mutex::new(ClientProgressAggregator::new(client_token))),
                    Arc::clone(pool.client_progress_registry()),
                )
            });
            let mut cp_minted: Vec<NumberOrString> = Vec::new();

            // Drop servers already known (a live, `Ready` connection) NOT to
            // support this method before the per-region fan-out spawns their
            // tasks (capability-prefilter-fanout). One pool query for the whole
            // request; the resulting set is a cheap per-region lookup.
            let incapable_servers = self
                .incapable_virt_servers(
                    &language_name,
                    all_regions.iter().map(|r| r.injection_language.as_str()),
                    method_name,
                )
                .await;

            // Every region's prepare attempt started before any is waited
            // for: the waits in the loop below then share attempts already
            // running, the request waiting about the slowest, not one after
            // another.
            crate::lsp::lsp_impl::bridge_context::start_prepare_attempts(
                &self.bridge,
                &language_name,
                all_regions.iter().map(|resolved| (&uri, resolved)),
            );
            for (region_index, resolved) in all_regions.iter().enumerate() {
                // Get ALL bridge server configs for this injection language
                let mut configs = self.bridge_configs_for_injection_language(
                    &language_name,
                    &resolved.injection_language,
                );
                if !incapable_servers.is_empty() {
                    configs.retain(|c| !incapable_servers.contains(&c.server_name));
                }
                if configs.is_empty() {
                    continue;
                }

                let agg = self.resolve_aggregation_config(
                    &language_name,
                    &resolved.injection_language,
                    method_name,
                );
                let region_ctx = DocumentRequestContext {
                    prepared: None,
                    uri: uri.clone(),
                    resolved: resolved.clone(),
                    host_text: Arc::clone(&snapshot.text),
                    superseded: superseded.clone(),
                    region_end: None,
                    configs,
                    upstream_request_id: upstream_request_id.clone(),
                    priorities: agg.priorities,
                    strategy: agg.strategy,
                    max_fan_out: agg.max_fan_out,
                    client_progress_token: None,
                };
                // Its attempt already running (see above): waiting for each in
                // turn costs the slowest one. A region with no answer after
                // that wait is left out of the reply. Its peer
                // failed, gave no answer and is backing off, or the epoch moved
                // under it. Nothing refreshes the reply when the answer comes
                // later: LSP has no refresh for links or colors, so the next
                // edit (or scroll) that re-asks covers the region. Waiting for
                // the backoff would hold every other region's items behind it.
                let Ok(region_ctx) = crate::lsp::lsp_impl::bridge_context::prepare_request_context(
                    &self.bridge,
                    &language_name,
                    region_ctx,
                )
                .await
                else {
                    continue;
                };
                // Mint this region's tracked-source token into the shared
                // aggregator (no-op when there's no client token).
                let region_cp_tokens = shared_cp.as_ref().and_then(|(aggregator, registry)| {
                    mint_region_progress_source(&region_ctx, registry, aggregator)
                });
                if let Some(map) = &region_cp_tokens {
                    cp_minted.extend(map.values().cloned());
                }

                let pool = Arc::clone(&pool);
                let send = send.clone();

                outer_join_set.spawn(async move {
                    let is_nonempty =
                        |opt: &Option<Vec<T>>| matches!(opt, Some(v) if !v.is_empty());
                    let result = match region_cp_tokens {
                        Some(tokens) => {
                            dispatch_preferred_with_tokens(
                                &region_ctx,
                                pool.clone(),
                                send,
                                is_nonempty,
                                None,
                                tokens,
                            )
                            .await
                        }
                        None => {
                            dispatch_preferred(&region_ctx, pool.clone(), send, is_nonempty, None)
                                .await
                        }
                    };
                    let items = match result {
                        FanInResult::Done(items) => items,
                        FanInResult::NoResult { .. } | FanInResult::Cancelled => None,
                    };
                    (region_index, items)
                });
            }

            // One teardown guard for the whole request, held across the region
            // collection so the synthetic terminal End fires once, after every
            // region settles (or on cancel).
            let _cp_guard = shared_cp.map(|(aggregator, registry)| {
                ClientProgressDeregisterGuard::new(
                    registry,
                    cp_minted,
                    aggregator,
                    pool.upstream_tx(),
                )
            });

            // Collect results, aborting early if $/cancelRequest arrives.
            // Completion order, NOT source order — each entry carries its
            // region index and the flatten below sorts by it.
            let completion_order_items =
                crate::lsp::aggregation::region::collect_region_results_with_cancel(
                    outer_join_set,
                    cancel_rx,
                    |acc, region_items: (usize, Option<Vec<T>>)| {
                        acc.push(region_items);
                    },
                )
                .await;

            Ok(nonempty_whole_document_items(flatten_ordered_region_items(
                completion_order_items?,
            )))
        };

        let host = async {
            let Some(ctx) = self.resolve_host_bridge_context(lsp_uri, method_name) else {
                return Ok(None);
            };
            let (cancel_rx, _cancel_guard) =
                self.subscribe_cancel(ctx.upstream_request_id.as_ref());
            // The lifetime the text was read under travels with the items and
            // a reply synchronized under another one is refused: a close and
            // reopen racing the request would otherwise answer for the closed
            // text under the reopened document's incarnation.
            let expected_incarnation = ctx.incarnation;
            let revision = crate::lsp::bridge::HostRevision {
                incarnation: expected_incarnation,
                content_version: ctx.content_version,
            };
            #[cfg(feature = "e2e")]
            wait_for_host_admission_release().await;
            let pool = self.bridge.pool_arc();
            let fan_in = dispatch_host_preferred(
                &ctx,
                pool.clone(),
                move |t| {
                    let params = raw_params.clone();
                    async move {
                        let raw = t
                            .pool
                            .send_host_raw_request(
                                &t.server_name,
                                &t.server_config,
                                &HostDocument {
                                    uri: &t.uri,
                                    language_id: &t.language_id,
                                    text: &t.text,
                                    revision: Some(revision),
                                },
                                method_name,
                                params,
                                t.upstream_id,
                            )
                            .await?;
                        let Some(raw) = raw else {
                            return Ok(None);
                        };
                        if raw.incarnation != expected_incarnation {
                            log::debug!(
                                target: "kakehashi::bridge",
                                "{method_name} (host): {} was reopened while {} answered; discarding items computed on the closed text",
                                t.uri,
                                t.server_name
                            );
                            return Ok(None);
                        }
                        let Some(items) = parse_host_verbatim::<Vec<T>>(raw.value) else {
                            return Ok(None);
                        };
                        Ok(Some(HostWholeDocumentResponse {
                            items,
                            server_name: t.server_name,
                            host_uri: t.uri,
                            incarnation: Some(expected_incarnation),
                            connection_generation: raw.connection_generation,
                            handle: raw.handle,
                        }))
                    }
                },
                |opt| matches!(opt, Some(v) if !v.items.is_empty()),
                cancel_rx,
            )
            .await;
            self.host_layer_result(fan_in, &ctx, method_name, |won| {
                won.and_then(on_host_winner)
            })
            .await
        };

        let result = self
            .walk_layers_by_strategy(
                lsp_uri,
                method_name,
                method_name,
                virt,
                host,
                std::future::ready(Ok(None)),
                |items: &Vec<T>| !items.is_empty(),
                concat_whole_document_items,
            )
            .await?;

        Ok(result.and_then(nonempty_whole_document_items))
    }
}

#[cfg(feature = "e2e")]
async fn wait_for_host_admission_release() {
    let Ok(dir) = std::env::var("KAKEHASHI_E2E_WHOLE_DOCUMENT_HOST_BARRIER_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    if std::fs::create_dir_all(dir).is_err()
        || std::fs::write(dir.join("captured"), b"captured").is_err()
    {
        return;
    }
    let release = dir.join("release");
    for _ in 0..300 {
        if release.exists() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

fn concat_whole_document_items<T>(mut acc: Vec<T>, next: Vec<T>) -> Vec<T> {
    acc.extend(next);
    acc
}

fn nonempty_whole_document_items<T>(items: Vec<T>) -> Option<Vec<T>> {
    if items.is_empty() { None } else { Some(items) }
}

/// Flatten per-region result vectors back into ONE list in region source
/// order (the region index recorded at fan-out time), regardless of task
/// completion order.
pub(super) fn flatten_ordered_region_items<T>(
    mut region_items: Vec<(usize, Option<Vec<T>>)>,
) -> Vec<T> {
    region_items.sort_unstable_by_key(|(region_index, _)| *region_index);
    let total_len = region_items
        .iter()
        .filter_map(|(_, items)| items.as_ref())
        .map(Vec::len)
        .sum::<usize>();
    let mut ordered_items = region_items
        .into_iter()
        .filter_map(|(_, items)| items)
        .filter(|items| !items.is_empty());
    let Some(mut flattened) = ordered_items.next() else {
        return Vec::new();
    };
    flattened.reserve(total_len - flattened.len());
    for mut items in ordered_items {
        flattened.append(&mut items);
    }
    flattened
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WorkspaceSettings;
    use crate::config::settings::{
        AggregationStrategy, LanguageSettings, LayerAggregationConfig, LayerSource, LayersConfig,
    };
    use std::collections::HashMap;
    use std::future::ready;
    use tower_lsp_server::LspService;
    use url::Url;

    /// A rust document of `count` lua string regions, none looked up by a
    /// lifecycle pass, whose peer `peer` never answers. The peer is bridged
    /// for lua too, but sent no document link, symbol, diagnostic or inlay
    /// hint request: a region sent as is adds no wait of its own.
    pub(crate) fn kakehashi_with_unlooked_regions(
        count: usize,
    ) -> (LspService<Kakehashi>, tower_lsp_server::ls_types::Uri) {
        let pool = std::sync::Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = LspService::new(|client| {
            Kakehashi::with_cancel_forwarder(
                client,
                std::sync::Arc::clone(&pool),
                crate::lsp::CancelForwarder::new(std::sync::Arc::clone(&pool)),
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
            std::sync::Arc::new(
                tree_sitter::Query::new(
                    &language,
                    r#"((string_literal (string_content) @injection.content) (#set! injection.language "lua"))"#,
                )
                .unwrap(),
            ),
        );
        let no_links = crate::config::settings::BridgeLanguageConfig {
            enabled: None,
            aggregation: Some(
                [
                    "textDocument/documentLink",
                    "textDocument/documentSymbol",
                    "textDocument/diagnostic",
                    "textDocument/inlayHint",
                ]
                .into_iter()
                .map(|method| {
                    (
                        method.to_string(),
                        crate::config::settings::AggregationConfig {
                            priorities: Some(Vec::new()),
                            ..Default::default()
                        },
                    )
                })
                // The peer is the server named at the prepare key.
                .chain([(
                    crate::config::settings::VIRTUAL_DOCUMENT_PREPARE_METHOD.to_string(),
                    crate::config::settings::AggregationConfig {
                        priorities: Some(vec!["peer".to_string()]),
                        ..Default::default()
                    },
                )])
                .collect(),
            ),
        };
        let settings = WorkspaceSettings {
            auto_install: false,
            languages: HashMap::from([(
                "rust".to_string(),
                LanguageSettings {
                    bridge: Some(HashMap::from([("lua".to_string(), no_links)])),
                    ..Default::default()
                },
            )]),
            language_servers: [(
                "peer".to_string(),
                crate::lsp::bridge::test_helpers::devnull_config_for_language("lua"),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        server.settings_manager.apply_settings(settings.clone());
        server
            .bridge
            .prepare_settings_changed(&std::sync::Arc::new(settings));
        pool.record_prepare_advertisement(
            &crate::lsp::bridge::ConnectionKey::for_server("peer"),
            true,
        );
        let text: String = (0..count)
            .map(|index| format!("fn f{index}() {{ let s = \"  a{index}\"; }}\n"))
            .collect();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = Url::parse("file:///test/unlooked.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            text.clone(),
            Some("rust".into()),
            parser.parse(&text, None),
        );
        let lsp_uri = crate::lsp::lsp_impl::url_to_uri(&uri).unwrap();
        (service, lsp_uri)
    }

    /// A whole-document request over several regions whose peer never
    /// answers, none looked up yet: it waits about as long as for one
    /// region, its regions' attempts started together, not one after
    /// another. So do document symbols, a diagnostic pull and inlay hints for
    /// a range over all of them, which fan out over the regions as these
    /// methods do.
    #[rstest::rstest]
    #[case::document_link("textDocument/documentLink")]
    #[case::document_symbol("textDocument/documentSymbol")]
    #[case::diagnostic("textDocument/diagnostic")]
    #[case::inlay_hint("textDocument/inlayHint")]
    #[tokio::test(start_paused = true)]
    async fn a_whole_document_request_waits_for_its_regions_prepare_attempts_together(
        #[case] method: &str,
    ) {
        use tower_lsp_server::ls_types::TextDocumentIdentifier;
        let waited = |count: usize| async move {
            let (service, uri) = kakehashi_with_unlooked_regions(count);
            let server = service.inner();
            let text_document = TextDocumentIdentifier { uri };
            let start = tokio::time::Instant::now();
            match method {
                "textDocument/documentLink" => {
                    let _ = server
                        .document_link_impl(tower_lsp_server::ls_types::DocumentLinkParams {
                            text_document,
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await;
                }
                "textDocument/documentSymbol" => {
                    let _ = server
                        .document_symbol_impl(tower_lsp_server::ls_types::DocumentSymbolParams {
                            text_document,
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await;
                }
                "textDocument/inlayHint" => {
                    let _ = server
                        .inlay_hint_impl(tower_lsp_server::ls_types::InlayHintParams {
                            text_document,
                            range: tower_lsp_server::ls_types::Range::new(
                                tower_lsp_server::ls_types::Position::new(0, 0),
                                tower_lsp_server::ls_types::Position::new(count as u32, 0),
                            ),
                            work_done_progress_params: Default::default(),
                        })
                        .await;
                }
                _ => {
                    let _ = server
                        .diagnostic_impl(tower_lsp_server::ls_types::DocumentDiagnosticParams {
                            text_document,
                            identifier: None,
                            previous_result_id: None,
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await;
                }
            }
            start.elapsed()
        };
        let one = waited(1).await;
        assert!(
            one >= std::time::Duration::from_secs(1),
            "one region waits for its attempt: {one:?}"
        );
        let three = waited(3).await;
        assert!(
            three < one + std::time::Duration::from_secs(1),
            "one region {one:?}, three {three:?}"
        );
    }

    #[tokio::test]
    async fn document_color_rejects_unsettled_queries_during_reload() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".into(), language.clone());
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let text = "fn main() {}";
        let uri = Url::parse("file:///reload.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let params = tower_lsp_server::ls_types::DocumentColorParams {
            text_document: tower_lsp_server::ls_types::TextDocumentIdentifier {
                uri: uri.as_str().parse().unwrap(),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let reload = crate::lsp::lsp_impl::ParserReloadGuard::begin(&server.parser_pool);
        server.cache.bump_semantic_token_generation();
        let error = server
            .document_color_impl(params.clone())
            .await
            .expect_err("an unreadable query is not an empty result");
        assert_eq!(
            error.code,
            tower_lsp_server::jsonrpc::ErrorCode::ContentModified
        );
        drop(reload);
        assert!(
            server.document_color_impl(params).await.unwrap().is_empty(),
            "a settled parser without injection queries really has no colors"
        );
    }

    #[tokio::test]
    async fn concatenated_results_reject_unavailable_virtual_regions_even_with_host_items() {
        let (host_done, host_finished) = tokio::sync::oneshot::channel();
        let result = crate::lsp::lsp_impl::bridge_context::race_layers_concatenated(
            &[LayerSource::Host, LayerSource::Virt],
            async {
                host_finished.await.unwrap();
                Err(tower_lsp_server::jsonrpc::Error::content_modified())
            },
            async {
                host_done.send(()).unwrap();
                Ok(Some(vec![1]))
            },
            async { Ok(None) },
            concat_whole_document_items,
        )
        .await;
        assert_eq!(
            result.unwrap_err().code,
            tower_lsp_server::jsonrpc::ErrorCode::ContentModified
        );
    }

    #[test]
    fn concatenates_whole_document_layer_items() {
        assert_eq!(
            concat_whole_document_items(vec![1, 2], vec![3, 4]),
            vec![1, 2, 3, 4]
        );
    }

    #[test]
    fn empty_whole_document_layer_items_are_absent() {
        assert_eq!(nonempty_whole_document_items::<i32>(vec![]), None);
        assert_eq!(nonempty_whole_document_items(vec![1]), Some(vec![1]));
    }

    #[tokio::test]
    async fn whole_document_walk_honors_concatenated_layer_strategy() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());

        let mut aggregation = HashMap::new();
        aggregation.insert(
            "textDocument/documentLink".to_string(),
            LayerAggregationConfig {
                priorities: Some(vec![LayerSource::Virt, LayerSource::Host]),
                strategy: Some(AggregationStrategy::Concatenated),
            },
        );
        let mut languages = HashMap::new();
        languages.insert(
            "rust".to_string(),
            LanguageSettings {
                layers: Some(LayersConfig {
                    aggregation: Some(aggregation),
                }),
                ..Default::default()
            },
        );
        server.settings_manager.apply_settings(WorkspaceSettings {
            languages,
            auto_install: false,
            ..Default::default()
        });

        let uri = Url::parse("file:///test/whole_document.rs").expect("valid test URI");
        server.documents.insert(
            uri.clone(),
            "fn main() {}".into(),
            Some("rust".into()),
            None,
        );
        let lsp_uri = crate::lsp::lsp_impl::url_to_uri(&uri).expect("URI should convert");

        let result = server
            .walk_layers_by_strategy(
                &lsp_uri,
                "textDocument/documentLink",
                "textDocument/documentLink",
                ready(Ok(Some(vec!["virt"]))),
                ready(Ok(Some(vec!["host"]))),
                ready(Ok(None)),
                |items: &Vec<&str>| !items.is_empty(),
                concat_whole_document_items,
            )
            .await
            .expect("layer walk should succeed");

        assert_eq!(result, Some(vec!["virt", "host"]));
    }
}

#[cfg(test)]
mod ordered_region_tests {
    use super::*;

    #[test]
    fn flattens_region_results_by_source_order() {
        let flattened = flatten_ordered_region_items(vec![
            (2, Some(vec!["late"])),
            (0, Some(vec!["early"])),
            (1, None),
            (3, Some(vec!["last"])),
        ]);

        assert_eq!(flattened, vec!["early", "late", "last"]);
    }
}
