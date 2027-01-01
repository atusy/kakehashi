use crate::config::settings::ResolvedAggregationConfig;
use crate::document::DocumentStore;
use crate::language::LanguageCoordinator;
use crate::lsp::aggregation::server::{expand_priorities, truncate_entries};
use crate::lsp::bridge::{BridgeCoordinator, ResolvedServerConfig};
use crate::lsp::debounced_diagnostics::DebouncedDiagnosticsManager;
use crate::lsp::lsp_impl::bridge_context::resolve_aggregation_config_from_settings;
use crate::lsp::lsp_impl::bridge_context::{DocumentRequestContext, HostRequestContext};
use crate::text::terminal::escape_terminal_controls;
use url::Url;

use crate::lsp::lsp_impl::Kakehashi;
use crate::lsp::lsp_impl::snapshot_read::resolve_regions_at_revision;
use crate::lsp::lsp_impl::text_document::publish_diagnostic::{
    DiagnosticSnapshot, DiagnosticSnapshotLineage, PullLayerOutcome, collect_push_diagnostics,
};
use crate::lsp::settings_manager::SettingsManager;
use crate::lsp::synthetic_diagnostics::{
    SurfaceGeneration, SyntheticDiagnosticTrigger, SyntheticDiagnosticsManager,
};

fn document_matches_lineage(
    document: &crate::document::Document,
    expected_incarnation: u64,
    expected_content_version: u64,
) -> bool {
    document.incarnation() == expected_incarnation
        && document.content_version() == expected_content_version
}

fn snapshot_document_for_lineage(
    documents: &DocumentStore,
    uri: &Url,
    expected_lineage: Option<(u64, u64)>,
) -> Option<(
    crate::document::model::DocumentSnapshot,
    Option<String>,
    u64,
)> {
    let document = documents.get(uri)?;
    if expected_lineage.is_some_and(|(incarnation, content_version)| {
        !document_matches_lineage(&document, incarnation, content_version)
    }) {
        return None;
    }
    let snapshot = document.snapshot()?;
    let language_id = document.language_id().map(str::to_owned);
    let content_version = document.content_version();
    Some((snapshot, language_id, content_version))
}

/// Whether the proactive pull's **config-level** server selection for a method
/// is non-empty — the visible walk resolved exactly as dispatch does (expand
/// `priorities`, then truncate by `maxFanOut`). The walk already drops
/// unconfigured names and empty `Rest` groups, so a non-empty walk is exactly a
/// non-empty selection; checking `is_empty()` avoids `select_servers`' config
/// map + `ResolvedServerConfig` clones. An empty selection (`priorities = []`,
/// `maxFanOut = 0`, or names only unconfigured servers) means the pull would fan
/// out to nobody, so the caller skips the context entirely.
///
/// This is a *selection* check, not a contribution prediction: a non-empty
/// selection still builds a context and runs the pull even if every selected
/// server is capability-gated at runtime (`send_diagnostic_request` /
/// `send_host_raw_request` return empty when a server lacks
/// `textDocument/diagnostic`), leaving a present-but-**empty** `PullLayer`. That
/// is harmless for the pull/push dedup (#425): a capability-gated server is, by
/// definition, *push*-driven, so `filter_pull_driven_push_slots` never
/// suppresses its spontaneous push against that empty blob. The skip here only
/// stops a *config*-empty selection from minting an empty `PullLayer` that would
/// falsely suppress a genuinely pull-driven server's push.
fn dispatches_to_any_server(
    priorities: &[String],
    configs: &[ResolvedServerConfig],
    max_fan_out: Option<usize>,
) -> bool {
    !truncate_entries(expand_priorities(priorities, configs), max_fan_out).is_empty()
}

#[derive(Clone)]
pub(crate) struct DiagnosticSnapshotPreparer {
    language: std::sync::Arc<LanguageCoordinator>,
    documents: std::sync::Arc<DocumentStore>,
    bridge: std::sync::Arc<BridgeCoordinator>,
    settings_manager: std::sync::Arc<SettingsManager>,
    cache: std::sync::Arc<crate::lsp::cache::CacheCoordinator>,
}

impl DiagnosticSnapshotPreparer {
    pub(crate) fn new(server: &Kakehashi) -> Self {
        Self {
            language: std::sync::Arc::clone(&server.language),
            documents: std::sync::Arc::clone(&server.documents),
            bridge: std::sync::Arc::clone(&server.bridge),
            settings_manager: std::sync::Arc::clone(&server.settings_manager),
            cache: std::sync::Arc::clone(&server.cache),
        }
    }
}

pub(crate) struct DiagnosticScheduler {
    documents: std::sync::Arc<DocumentStore>,
    bridge: std::sync::Arc<BridgeCoordinator>,
    settings_manager: std::sync::Arc<SettingsManager>,
    debounced_diagnostics: std::sync::Arc<DebouncedDiagnosticsManager>,
    synthetic_diagnostics: std::sync::Arc<SyntheticDiagnosticsManager>,
    snapshot_preparer: DiagnosticSnapshotPreparer,
    /// The single proactive publisher: the host-event pull below feeds its
    /// result into the cache and republishes (push-propagation-diagnostic-forwarding),
    /// rather than calling `client.publish_diagnostics` directly, so it can never
    /// clobber a sibling region's push.
    publisher: std::sync::Arc<super::DiagnosticPublisher>,
}

async fn commit_synthetic_diagnostics_when_current(
    documents: &DocumentStore,
    publisher: &super::DiagnosticPublisher,
    uri: &Url,
    expected_incarnation: u64,
    expected_content_version: u64,
    outcome: PullLayerOutcome,
) {
    // Keep the saved-lineage check and cache/wire commit in the same side effect lock
    // critical section, so that a close clears what is committed here. An edit
    // does not wait for the lock: it can abort this task even while it sends.
    // The wire gate then still counts the send as owed, and the next publish
    // makes up for it.
    let side_effect_lock = documents.side_effect_lock(uri);
    let side_effect_guard = side_effect_lock.lock().await;
    let is_current = documents.get(uri).is_some_and(|document| {
        document_matches_lineage(&document, expected_incarnation, expected_content_version)
    });
    if !is_current {
        drop(side_effect_guard);
        documents.remove_side_effect_lock_if_unshared(uri, &side_effect_lock);
        return;
    }

    match outcome {
        PullLayerOutcome::Skip => {}
        PullLayerOutcome::Clear => publisher.clear_pull_layer(uri).await,
        PullLayerOutcome::Publish(diagnostics) => {
            log::debug!(
                target: LOG_TARGET,
                "Collected {} current pull-layer diagnostics for {}",
                diagnostics.len(),
                uri
            );
            publisher.publish_pull_layer(uri, diagnostics).await;
        }
    }
}

async fn wait_for_expected_diagnostic_tree(
    documents: &DocumentStore,
    uri: &Url,
    expected_incarnation: u64,
    expected_content_version: u64,
) -> bool {
    let wait = async {
        loop {
            // Subscribe before checking to avoid losing a parse publication
            // between the state read and `changed()`.
            let Some(mut receiver) = documents.subscribe_snapshots(uri) else {
                return false;
            };
            let Some(document) = documents.get(uri) else {
                return false;
            };
            if !document_matches_lineage(&document, expected_incarnation, expected_content_version)
            {
                return false;
            }
            drop(document);
            let snapshot_is_ready = documents.latest_snapshot(uri).is_some_and(|view| {
                view.content_version == expected_content_version
                    && view.slot.snapshot.is_some_and(|snapshot| {
                        snapshot.incarnation == expected_incarnation
                            && snapshot.parsed_version == expected_content_version
                            && snapshot.tree.is_some()
                    })
            });
            if snapshot_is_ready {
                return true;
            }
            if receiver.changed().await.is_err() {
                return false;
            }
        }
    };
    wait.await
}

impl DiagnosticScheduler {
    pub(crate) fn new(server: &Kakehashi) -> Self {
        Self {
            documents: std::sync::Arc::clone(&server.documents),
            bridge: std::sync::Arc::clone(&server.bridge),
            settings_manager: std::sync::Arc::clone(&server.settings_manager),
            debounced_diagnostics: std::sync::Arc::clone(&server.debounced_diagnostics),
            synthetic_diagnostics: std::sync::Arc::clone(&server.synthetic_diagnostics),
            snapshot_preparer: DiagnosticSnapshotPreparer::new(server),
            publisher: std::sync::Arc::new(super::DiagnosticPublisher::new(server)),
        }
    }

    /// Schedule a debounced diagnostic for a document (pull-first-diagnostic-forwarding Phase 3).
    ///
    /// A later change cancels and replaces the pending timer. The snapshot is
    /// captured now, at schedule time, so diagnostics stay consistent with the
    /// document state that triggered the change.
    pub(crate) fn schedule_debounced_diagnostic(&self, uri: Url) {
        let snapshot_data = self.prepare_diagnostic_snapshot(&uri);
        self.schedule_debounced_diagnostic_as(
            uri,
            snapshot_data,
            SyntheticDiagnosticTrigger::Change,
        );
    }

    /// Collect `uri`'s diagnostics again after a resync pass sent its
    /// servers the texts an edit's prepare answers gave, through the edit's
    /// debounce: a burst of keystrokes still collects once. Ranked as a
    /// collection after held regions are sent, since an earlier one of this
    /// version (a save's, say) left them out. For `revision`, the one the
    /// pass synced: a later edit's own pass and debounce collect that one.
    pub(crate) fn schedule_debounced_diagnostic_after_prepare(
        &self,
        uri: Url,
        revision: crate::lsp::bridge::HostRevision,
    ) {
        let current = self
            .documents
            .get(&uri)
            .map(|document| crate::lsp::bridge::HostRevision {
                incarnation: document.incarnation(),
                content_version: document.content_version(),
            });
        if current != Some(revision) {
            return;
        }
        let snapshot_data = self
            .snapshot_preparer
            .prepare_diagnostic_snapshot_when_current(
                &uri,
                revision.incarnation,
                revision.content_version,
            );
        self.schedule_debounced_diagnostic_as(
            uri,
            snapshot_data,
            SyntheticDiagnosticTrigger::Prepared,
        );
    }

    /// `uri`'s current revision, as a pass that synced it now has it.
    #[cfg(test)]
    pub(crate) fn current_revision(&self, uri: &Url) -> crate::lsp::bridge::HostRevision {
        let document = self.documents.get(uri).expect("open");
        crate::lsp::bridge::HostRevision {
            incarnation: document.incarnation(),
            content_version: document.content_version(),
        }
    }

    fn schedule_debounced_diagnostic_as(
        &self,
        uri: Url,
        snapshot_data: Option<DiagnosticSnapshot>,
        trigger: SyntheticDiagnosticTrigger,
    ) {
        // After prepare, the snapshot is taken again when the timer fires: a
        // region still held now may be sent and collected at once before
        // then, and a collection leaving it out would replace that one.
        let resnapshot = (trigger == SyntheticDiagnosticTrigger::Prepared).then(|| {
            let preparer = self.snapshot_preparer.clone();
            let uri = uri.clone();
            Box::new(move |incarnation, content_version| {
                preparer.prepare_diagnostic_snapshot_when_current(
                    &uri,
                    incarnation,
                    content_version,
                )
            }) as crate::lsp::debounced_diagnostics::Resnapshot
        });

        // Apply the current `diagnostics_debounce_ms` setting (#533). The snapshot
        // is a cheap arc-swap clone, so reading it per schedule keeps the debounce
        // in sync with config reloads without a dedicated apply hook.
        self.debounced_diagnostics.set_debounce_millis(
            self.settings_manager
                .load_settings()
                .diagnostics_debounce_ms,
        );

        self.debounced_diagnostics.schedule(
            uri,
            snapshot_data,
            self.bridge.pool_arc(),
            std::sync::Arc::clone(&self.bridge),
            std::sync::Arc::clone(&self.synthetic_diagnostics),
            std::sync::Arc::clone(&self.publisher),
            std::sync::Arc::clone(&self.documents),
            trigger,
            resnapshot,
        );
    }

    /// Spawn a background task to collect and publish diagnostics.
    ///
    /// pull-first-diagnostic-forwarding Phase 2: synthetic push on didSave/didOpen. The task registers
    /// with `SyntheticDiagnosticsManager` (superseding any previous task), then
    /// fans out to downstream servers and publishes via
    /// `textDocument/publishDiagnostics`.
    pub(crate) fn spawn_synthetic_diagnostic_task(&self, uri: Url) {
        let snapshot_data = self.prepare_diagnostic_snapshot(&uri);
        self.spawn_prepared_synthetic_diagnostic_task(
            uri,
            snapshot_data,
            SyntheticDiagnosticTrigger::Open,
        );
    }

    /// Pull `uri`'s diagnostics again after a resync pass sent its servers
    /// the texts their prepare answers gave: what they computed before was
    /// for other texts, and a push-only collection never asks again. For
    /// `revision`, the one the pass synced: a later edit's text may have
    /// regions its own pass has yet to send, and a collection of it ranked
    /// as one after they were sent would leave them out for good.
    pub(crate) fn spawn_diagnostic_task_after_prepare(
        &self,
        uri: Url,
        revision: crate::lsp::bridge::HostRevision,
    ) {
        let snapshot_data = self
            .snapshot_preparer
            .prepare_diagnostic_snapshot_when_current(
                &uri,
                revision.incarnation,
                revision.content_version,
            );
        self.spawn_prepared_synthetic_diagnostic_task(
            uri,
            snapshot_data,
            SyntheticDiagnosticTrigger::Prepared,
        );
    }

    /// Settle `uri`'s debt of an editor pull answered without documents then
    /// waiting for their prepare answers, once a pass synced the host with
    /// an answer in (`ready`), or with none pending any more: the editor is
    /// asked to pull again. A debt is settled once.
    pub(crate) fn settle_pull_debt_after_prepare(&self, uri: &Url, ready: bool) {
        if (ready || !self.bridge.prepare_host_has_pending(uri))
            && self.bridge.take_pull_debt_after_prepare(uri)
        {
            self.publisher.request_pull_diagnostic_refresh(true);
        }
    }

    pub(crate) fn spawn_synthetic_diagnostic_task_for_parse(
        &self,
        uri: Url,
        parsed: super::parse::ParseLineage,
    ) {
        let snapshot_data = self
            .snapshot_preparer
            .prepare_diagnostic_snapshot_when_current(
                &uri,
                parsed.incarnation,
                parsed.content_version,
            );
        self.spawn_prepared_synthetic_diagnostic_task(
            uri,
            snapshot_data,
            SyntheticDiagnosticTrigger::Open,
        );
    }

    fn spawn_prepared_synthetic_diagnostic_task(
        &self,
        uri: Url,
        snapshot_data: Option<DiagnosticSnapshot>,
        trigger: SyntheticDiagnosticTrigger,
    ) {
        let Some(lineage) = snapshot_data.as_ref().map(|snapshot| snapshot.lineage) else {
            return;
        };
        let bridge_pool = self.bridge.pool_arc();
        let publisher = std::sync::Arc::clone(&self.publisher);
        let documents = std::sync::Arc::clone(&self.documents);
        let task_uri = uri.clone();

        let future = async move {
            let outcome =
                collect_push_diagnostics(snapshot_data, &bridge_pool, &task_uri, LOG_TARGET).await;
            commit_synthetic_diagnostics_when_current(
                &documents,
                &publisher,
                &task_uri,
                lineage.incarnation,
                lineage.content_version,
                outcome,
            )
            .await;
        };

        self.synthetic_diagnostics.spawn_task_for_lineage(
            uri,
            lineage.incarnation,
            lineage.content_version,
            lineage.surface,
            trigger,
            future,
        );
    }

    /// Spawn the didSave diagnostic pull immediately, but defer snapshotting
    /// until the exact saved document version has a tree. The wait runs off
    /// ingress and is registered with the synthetic-task manager, so a later
    /// save, close, or shutdown supersedes it without blocking the writer.
    pub(crate) fn spawn_synthetic_diagnostic_task_when_current(
        &self,
        uri: Url,
        expected_incarnation: u64,
        expected_content_version: u64,
    ) {
        let documents = std::sync::Arc::clone(&self.documents);
        let snapshot_preparer = self.snapshot_preparer.clone();
        let bridge_pool = self.bridge.pool_arc();
        let publisher = std::sync::Arc::clone(&self.publisher);
        let task_uri = uri.clone();

        let future = async move {
            if !wait_for_expected_diagnostic_tree(
                &documents,
                &task_uri,
                expected_incarnation,
                expected_content_version,
            )
            .await
            {
                return;
            }
            let snapshot_data = snapshot_preparer.prepare_diagnostic_snapshot_when_current(
                &task_uri,
                expected_incarnation,
                expected_content_version,
            );
            let outcome =
                collect_push_diagnostics(snapshot_data, &bridge_pool, &task_uri, LOG_TARGET).await;
            commit_synthetic_diagnostics_when_current(
                &documents,
                &publisher,
                &task_uri,
                expected_incarnation,
                expected_content_version,
                outcome,
            )
            .await;
        };

        let surface = self.snapshot_preparer.surface_generation();
        self.synthetic_diagnostics.spawn_task_for_lineage(
            uri,
            expected_incarnation,
            expected_content_version,
            surface,
            SyntheticDiagnosticTrigger::Save,
            future,
        );
    }

    /// Prepare the per-layer diagnostic snapshot for a background task
    /// (cross-layer-aggregation).
    ///
    /// Extracts all data synchronously before spawning to avoid lifetime issues
    /// with `self` references in async tasks. Return states: `None` (document
    /// missing, no snapshot, no language, or nothing that could ever
    /// contribute — skip), `Some(snapshot)` with no pull contributors (the
    /// collection returns `Clear`, evicting any stale `PullLayer`; a
    /// configured-but-pull-gated host still lands here so its re-sync runs), and
    /// `Some(snapshot)` with virt regions and/or a pullable host context.
    pub(crate) fn prepare_diagnostic_snapshot(&self, uri: &Url) -> Option<DiagnosticSnapshot> {
        self.snapshot_preparer.prepare_diagnostic_snapshot(uri)
    }
}

impl DiagnosticSnapshotPreparer {
    /// What a snapshot prepared now would be resolved with.
    pub(crate) fn surface_generation(&self) -> SurfaceGeneration {
        SurfaceGeneration {
            settings: self.settings_manager.settings_generation(),
            languages: self.cache.semantic_token_generation(),
        }
    }

    pub(crate) fn prepare_diagnostic_snapshot(&self, uri: &Url) -> Option<DiagnosticSnapshot> {
        self.prepare_diagnostic_snapshot_for_lineage(uri, None)
    }

    fn prepare_diagnostic_snapshot_when_current(
        &self,
        uri: &Url,
        expected_incarnation: u64,
        expected_content_version: u64,
    ) -> Option<DiagnosticSnapshot> {
        self.prepare_diagnostic_snapshot_for_lineage(
            uri,
            Some((expected_incarnation, expected_content_version)),
        )
    }

    fn prepare_diagnostic_snapshot_for_lineage(
        &self,
        uri: &Url,
        expected_lineage: Option<(u64, u64)>,
    ) -> Option<DiagnosticSnapshot> {
        // Before any parser or query is read: a snapshot that saw the languages
        // from before an install must not claim to have seen those after it.
        let languages = self.cache.semantic_token_generation();
        let (snapshot, language_id, content_version) =
            snapshot_document_for_lineage(&self.documents, uri, expected_lineage)?;
        let language_name = self.language.detect_language(
            uri.path(),
            snapshot.text(),
            None,
            language_id.as_deref(),
        )?;

        // Cross-layer gating, keyed by the same method name as the
        // aggregation configs below. A layer gated off still yields a
        // snapshot (with that layer absent) so that publishing an empty list
        // clears anything a previously-enabled configuration left behind.
        // One ArcSwap load supplies BOTH the settings and their generation,
        // so the lineage's generation always names exactly the snapshot this
        // surface was resolved from (see `SettingsSnapshot::generation`).
        let settings_pair = self.settings_manager.load_settings_pair();
        let surface = SurfaceGeneration {
            settings: settings_pair.generation,
            languages,
        };
        let settings = std::sync::Arc::clone(&settings_pair.settings);
        let layer_cfg = crate::lsp::lsp_impl::bridge_context::resolve_layer_config_from_settings(
            &settings,
            &language_name,
            "textDocument/publishDiagnostics",
        );

        // Whether this snapshot's pull surface is (possibly) narrower than the
        // editor's own re-pull surface (see
        // `DiagnosticSnapshot::narrower_than_editor_pull`). Everything here is
        // resolved under the `textDocument/publishDiagnostics` method key,
        // while the editor's pull resolves under `textDocument/diagnostic` —
        // two independent per-method config keys. The forwarded-refresh
        // absorption may only trust this snapshot's coverage when the two
        // resolutions agree, so ANY divergence sets the flag (a divergence
        // where the editor's surface is the narrower one over-nudges — the
        // safe direction). The `pullFallback` drop below is the one narrowing
        // that exists even with identical resolutions (the editor's pull never
        // honors it).
        let editor_layer_cfg =
            crate::lsp::lsp_impl::bridge_context::resolve_layer_config_from_settings(
                &settings,
                &language_name,
                "textDocument/diagnostic",
            );
        let mut prepare_pending = false;
        let mut narrower_than_editor_pull = layer_cfg.priorities != editor_layer_cfg.priorities
            || layer_cfg.strategy != editor_layer_cfg.strategy;

        // Virt layer: `None` = the document can never have virt diagnostics
        // (no injection query), distinct from `Some(vec![])` = gated off or
        // currently no regions (publish-empty-to-clear).
        let virt_layer: Option<Option<Vec<DocumentRequestContext>>> = if !layer_cfg
            .allows(crate::config::settings::LayerSource::Virt)
        {
            log::debug!(
                target: LOG_TARGET,
                "virt layer disabled for {} via layers.aggregation priorities",
                escape_terminal_controls(&language_name)
            );
            Some(Some(Vec::new()))
        } else {
            self.language
                .injection_query(&language_name)
                .map(|injection_query| {
                    // Prefer the populate pass's regions riding the current
                    // parse snapshot (never discover twice, ADR §3); fall
                    // back to the inline resolution when absent/stale.
                    let all_regions = match self
                        .documents
                        .current_resolved_regions(uri, self.cache.semantic_token_generation())
                    {
                        Some(regions) => regions,
                        // Overtaken by an edit: its parse schedules a new pull.
                        None => std::sync::Arc::new(resolve_regions_at_revision(
                            &self.documents,
                            &self.language,
                            self.bridge.node_tracker(),
                            uri,
                            snapshot.tree(),
                            snapshot.text(),
                            injection_query.as_ref(),
                            snapshot.incarnation(),
                            content_version,
                        )?),
                    };

                    let mut contexts = Vec::new();
                    // Configs + aggregation are keyed by injection language, so
                    // resolve them once per distinct language (a document can
                    // hold many regions of one language). `None` caches a skipped
                    // language: no configured server, OR the pull would dispatch
                    // to none. The key is cloned only on the resolving miss, not
                    // on every region.
                    type ResolvedLang =
                        Option<(Vec<ResolvedServerConfig>, ResolvedAggregationConfig)>;
                    let mut resolved_by_lang: std::collections::HashMap<String, ResolvedLang> =
                        std::collections::HashMap::new();
                    for resolved in all_regions.iter() {
                        // `get` on the common (cache-hit) path is a single lookup;
                        // only the resolving miss touches the map again, cloning
                        // the language key just for that insert.
                        let entry = match resolved_by_lang.get(&resolved.injection_language) {
                            Some(entry) => entry,
                            None => {
                                let lang = &resolved.injection_language;
                                let computed: ResolvedLang = {
                                    let configs = self.bridge.get_all_configs_for_language(
                                        &settings,
                                        &language_name,
                                        lang,
                                    );
                                    if configs.is_empty() {
                                        None
                                    } else {
                                        let agg = resolve_aggregation_config_from_settings(
                                            &settings,
                                            &language_name,
                                            lang,
                                            "textDocument/publishDiagnostics",
                                        );
                                        // Per-method divergence: the editor's fan-out
                                        // for this language resolves under the
                                        // `textDocument/diagnostic` key; if the two
                                        // selections differ in any fan-out field, this
                                        // snapshot cannot vouch for the editor's
                                        // surface (e.g. a publish-only `priorities =
                                        // []` empties only the prefetch).
                                        let editor_agg = resolve_aggregation_config_from_settings(
                                            &settings,
                                            &language_name,
                                            lang,
                                            "textDocument/diagnostic",
                                        );
                                        if agg.priorities != editor_agg.priorities
                                            || agg.strategy != editor_agg.strategy
                                            || agg.max_fan_out != editor_agg.max_fan_out
                                        {
                                            narrower_than_editor_pull = true;
                                        }
                                        // Only keep a language the pull will actually
                                        // dispatch (#425): drop it when `pullFallback =
                                        // false` OR its effective server selection is
                                        // empty (`priorities = []`, `maxFanOut = 0`, or
                                        // names only unconfigured servers). This keeps
                                        // the invariant "PullLayer present ⟺ a pull
                                        // dispatched to ≥1 server", so an absent/Clear
                                        // pull layer never falsely suppresses a
                                        // server's spontaneous push. `pullFallback =
                                        // false` stops only kakehashi's pulling; an
                                        // empty or excluding `priorities` also drops
                                        // the excluded servers' pushes, at republish
                                        // (#916).
                                        //
                                        // A `pullFallback` drop narrows this snapshot
                                        // below the editor's re-pull surface even with
                                        // identical per-method resolutions — record it.
                                        if !agg.pull_fallback {
                                            narrower_than_editor_pull = true;
                                            None
                                        } else if !dispatches_to_any_server(
                                            &agg.priorities,
                                            &configs,
                                            agg.max_fan_out,
                                        ) {
                                            None
                                        } else {
                                            Some((configs, agg))
                                        }
                                    }
                                };
                                resolved_by_lang
                                    .entry(resolved.injection_language.clone())
                                    .or_insert(computed)
                            }
                        };
                        let Some((configs, agg)) = entry else {
                            continue;
                        };

                        let ctx = DocumentRequestContext {
                            prepared: None,
                            host_revision: None,
                            uri: uri.clone(),
                            resolved: resolved.clone(),
                            host_text: snapshot.text_arc(),
                            superseded: snapshot.superseded(),
                            region_end: None,
                            configs: configs.clone(),
                            upstream_request_id: None,
                            priorities: agg.priorities.clone(),
                            strategy: agg.strategy,
                            max_fan_out: agg.max_fan_out,
                            client_progress_token: None,
                        };
                        // The snapshot is built without waiting: a document
                        // still waiting for its prepare peer skips this cycle
                        // (its host is collected again when the answer
                        // arrives), and one its peer could not prepare is not
                        // bridged.
                        match crate::lsp::lsp_impl::bridge_context::prepare_request_context_now(
                            &self.bridge,
                            &language_name,
                            ctx,
                        ) {
                            Ok(ctx) => contexts.push(ctx),
                            Err(crate::lsp::lsp_impl::bridge_context::PrepareSkip::Failed) => {}
                            Err(crate::lsp::lsp_impl::bridge_context::PrepareSkip::Pending) => {
                                prepare_pending = true;
                            }
                        }
                    }
                    Some(contexts)
                })
        };
        let virt_contexts = match virt_layer {
            Some(contexts) => Some(contexts?),
            None => None,
        };

        // Host layer (host-document-bridge): participates when listed in the
        // layer priorities AND opted in via bridge._self.enabled with a
        // host-capable server. No upstream request id — push tasks are not
        // tied to a client request.
        //
        // The host context is built whenever the layer is **configured** (in the
        // priorities AND `_self` opted in with servers), *independent of*
        // `pullFallback`: it carries the text the #431 debounced re-sync pushes
        // to push-only `_self` servers (the host analogue of the virtual-doc
        // didChange forward), which must keep flowing even when the pull is off.
        // `host_pull_enabled` separately gates the Path A pull — false when
        // `pullFallback = false` or the host's effective selection is empty —
        // mirroring the per-region gate above. Building the context (rather than
        // `None`-ing it) also keeps the snapshot non-`None` so an all-gated host's
        // stale `PullLayer` is cleared on this event.
        let host_lang_settings = if layer_cfg.allows(crate::config::settings::LayerSource::Host) {
            settings
                .resolve_host_language_settings(&language_name)
                .filter(|lang_settings| lang_settings.is_host_bridging_enabled())
        } else {
            None
        };
        let mut host_pull_enabled = false;
        let host = host_lang_settings.and_then(|lang_settings| {
            let configs = self
                .bridge
                .get_host_configs_for_language(&settings, &language_name);
            if configs.is_empty() {
                return None;
            }
            let agg = lang_settings.resolve_host_aggregation("textDocument/publishDiagnostics");
            host_pull_enabled = agg.pull_fallback
                && dispatches_to_any_server(&agg.priorities, &configs, agg.max_fan_out);
            // Same two rules as the virt gate above: a per-method resolution
            // divergence or a `pullFallback` drop narrows this snapshot below
            // the editor's re-pull surface.
            let editor_agg = lang_settings.resolve_host_aggregation("textDocument/diagnostic");
            if agg.priorities != editor_agg.priorities
                || agg.strategy != editor_agg.strategy
                || agg.max_fan_out != editor_agg.max_fan_out
                || !agg.pull_fallback
            {
                narrower_than_editor_pull = true;
            }
            Some(HostRequestContext {
                uri: uri.clone(),
                language_id: language_name.clone(),
                text: snapshot.text_arc(),
                incarnation: snapshot.incarnation(),
                content_version: snapshot.content_version(),
                configs,
                priorities: agg.priorities,
                strategy: agg.strategy,
                max_fan_out: agg.max_fan_out,
                upstream_request_id: None,
            })
        });

        // A document that can never contribute (no injection query AND no
        // configured host layer) keeps the old skip-publishing behavior. A
        // configured-but-pull-gated host still produces a snapshot so its stale
        // `PullLayer` is cleared on this event and its re-sync still runs.
        // Exception: when the narrower flag is set, the editor's re-pull may
        // still cover surface this snapshot cannot see (e.g. the publish-keyed
        // layer gate hid the host layer the diagnostic key keeps), so an
        // empty-but-flagged snapshot is returned to carry the flag to the
        // forwarded-refresh prefetch instead of vanishing into the skip.
        // Accepted cost under a diverging config: every open unbridgeable
        // document of this language now yields an empty snapshot per host
        // event / prefetch cycle — a no-op Clear plus an Unchanged republish
        // after the first, cleaned up on close.
        let virt_contexts = match (virt_contexts, host.is_some()) {
            (None, false) if !narrower_than_editor_pull => return None,
            (virt, _) => virt.unwrap_or_default(),
        };

        Some(DiagnosticSnapshot {
            lineage: DiagnosticSnapshotLineage {
                incarnation: snapshot.incarnation(),
                content_version,
                surface,
            },
            virt_contexts,
            host_pull_enabled,
            narrower_than_editor_pull,
            prepare_pending,
            host,
            layer_cfg,
        })
    }
}

/// Logging target for synthetic push diagnostics.
const LOG_TARGET: &str = "kakehashi::synthetic_diag";

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::LspService;

    #[tokio::test(start_paused = true)]
    async fn saved_diagnostic_wait_survives_the_virtual_settle_budget() {
        let documents = DocumentStore::new();
        let uri = Url::parse("file:///test/delayed-save.md").unwrap();
        let text = "# delayed\n";
        let incarnation = documents.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        let document = documents.get(&uri).unwrap();
        let expected_text = document.text_arc();
        let content_version = document.content_version();
        drop(document);

        let mut wait = Box::pin(wait_for_expected_diagnostic_tree(
            &documents,
            &uri,
            incarnation,
            content_version,
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(16), &mut wait)
                .await
                .is_err(),
            "diagnostic readiness must survive both the 200ms virtual-save budget and the old 15s reader backstop"
        );

        let language: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(text, None).unwrap();
        let installed = documents.install_parse(
            &uri,
            crate::document::LanguageCheck::Expect(Some("markdown")),
            std::sync::Arc::new(crate::document::snapshot::ParseSnapshot {
                text: std::sync::Arc::clone(&expected_text),
                tree: Some(tree),
                language: Some("markdown".to_string()),
                parsed_version: content_version,
                incarnation,
                injection_regions: None,
                regions: None,
                layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
            }),
        );
        assert!(installed.current && installed.published);

        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), &mut wait)
                .await
                .expect("tree publication must release the diagnostic waiter")
        );
    }

    /// An edit's prepare answer is collected through the debounce, yet ranks
    /// as a collection after held regions are sent: a save of the same
    /// version collected without those regions, and a change-ranked one
    /// would yield to it.
    #[tokio::test]
    async fn a_debounced_collection_after_prepare_supersedes_the_versions_save() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///test/prepared-after-save.md").unwrap();
        let incarnation = server.documents.insert(
            uri.clone(),
            "# saved\n".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let content_version = server.documents.get(&uri).unwrap().content_version();
        let scheduler = DiagnosticScheduler::new(server);
        let surface = scheduler
            .prepare_diagnostic_snapshot(&uri)
            .map(|snapshot| snapshot.lineage.surface)
            .unwrap_or_default();
        let save = tokio::spawn(std::future::pending::<()>());
        assert!(server.synthetic_diagnostics.register_task_for_lineage(
            uri.clone(),
            incarnation,
            content_version,
            surface,
            SyntheticDiagnosticTrigger::Save,
            save.abort_handle(),
        ));
        scheduler.schedule_debounced_diagnostic_after_prepare(
            uri.clone(),
            scheduler.current_revision(&uri),
        );
        let superseded = tokio::time::timeout(std::time::Duration::from_secs(5), save)
            .await
            .expect("the save's collection is superseded");
        assert!(superseded.unwrap_err().is_cancelled());
    }

    /// An edit's debounce whose snapshot was captured before held regions
    /// were sent does not replace the timer scheduled after they were, for
    /// the same version: nothing else would collect those regions.
    #[tokio::test]
    async fn an_edits_debounce_keeps_the_timer_scheduled_after_prepare() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///test/prepared-then-edit-timer.md").unwrap();
        server.documents.insert(
            uri.clone(),
            "# typed\n".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let scheduler = DiagnosticScheduler::new(server);
        let timers = &server.debounced_diagnostics;
        scheduler.schedule_debounced_diagnostic_after_prepare(
            uri.clone(),
            scheduler.current_revision(&uri),
        );
        let prepared = timers.timer_abort_handle(&uri).unwrap();
        scheduler.schedule_debounced_diagnostic(uri.clone());
        assert_eq!(timers.timer_abort_handle(&uri).unwrap().id(), prepared.id());
        assert!(!prepared.is_finished());
        // A newer version's edit replaces it.
        server.documents.insert(
            uri.clone(),
            "# typed more\n".to_string(),
            Some("markdown".to_string()),
            None,
        );
        scheduler.schedule_debounced_diagnostic(uri.clone());
        assert_ne!(timers.timer_abort_handle(&uri).unwrap().id(), prepared.id());
        // And one scheduled after prepare replaces an edit's.
        let edited = timers.timer_abort_handle(&uri).unwrap();
        scheduler.schedule_debounced_diagnostic_after_prepare(
            uri.clone(),
            scheduler.current_revision(&uri),
        );
        assert_ne!(timers.timer_abort_handle(&uri).unwrap().id(), edited.id());
        // As does a later one after prepare, for the same version: it
        // snapshots when it fires, so nothing the first had is lost.
        let first = timers.timer_abort_handle(&uri).unwrap();
        scheduler.schedule_debounced_diagnostic_after_prepare(
            uri.clone(),
            scheduler.current_revision(&uri),
        );
        assert_ne!(timers.timer_abort_handle(&uri).unwrap().id(), first.id());
        timers.cancel_all();
    }

    #[tokio::test]
    async fn saved_diagnostic_snapshot_input_rejects_a_later_edit() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///test/saved-lineage.md").unwrap();
        let text = "# saved\n";
        let incarnation = server.documents.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        let document = server.documents.get(&uri).unwrap();
        let expected_text = document.text_arc();
        let content_version = document.content_version();
        drop(document);

        let language: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(text, None).unwrap();
        assert!(
            server
                .documents
                .install_parse(
                    &uri,
                    crate::document::LanguageCheck::Expect(Some("markdown")),
                    std::sync::Arc::new(crate::document::snapshot::ParseSnapshot {
                        text: std::sync::Arc::clone(&expected_text),
                        tree: Some(tree),
                        language: Some("markdown".to_string()),
                        parsed_version: content_version,
                        incarnation,
                        injection_regions: None,
                        regions: None,
                        layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
                    }),
                )
                .current
        );

        assert!(document_matches_lineage(
            &server.documents.get(&uri).unwrap(),
            incarnation,
            content_version,
        ));
        assert!(
            snapshot_document_for_lineage(
                &server.documents,
                &uri,
                Some((incarnation, content_version)),
            )
            .is_some(),
            "the exact saved lineage should produce its parsed snapshot"
        );
        server
            .documents
            .apply_edit(&uri, "# edited\n".to_string(), &[], || ());
        assert!(!document_matches_lineage(
            &server.documents.get(&uri).unwrap(),
            incarnation,
            content_version,
        ));
        assert!(
            snapshot_document_for_lineage(
                &server.documents,
                &uri,
                Some((incarnation, content_version)),
            )
            .is_none(),
            "a save-triggered pull must not snapshot the later unsaved version"
        );
    }
}
