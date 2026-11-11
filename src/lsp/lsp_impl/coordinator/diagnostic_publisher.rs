//! The single proactive `textDocument/publishDiagnostics` publisher
//! (push-propagation-diagnostic-forwarding).
//!
//! Proactive diagnostic feeds write slots into the [`DiagnosticAggregator`]
//! and then ask this publisher to **republish** the host (a drained downstream
//! burst records all slots first and asks once per affected host): it snapshots the
//! cache, transforms region push slots to host coordinates against the region's
//! *current* offset (lazy re-anchor), merges with the host-event pull blob, and
//! emits at most one `publishDiagnostics` — the wire send is coalesced per host
//! (the quiet window), can be sealed off by config, and is deferred while the
//! region geometry is unknown (see [`DiagnosticPublisher::republish`]). Routing
//! every feed through one publisher is what keeps sibling regions intact
//! against the client's URI-level clobber.

use std::collections::HashMap;
use std::sync::Arc;

use url::Url;

use crate::config::WorkspaceSettings;
use crate::document::DocumentStore;
use crate::error::LockResultExt;
use crate::language::LanguageCoordinator;
use crate::lsp::bridge::{
    BridgeCoordinator, ProgressConnectionId, RegionOffset, VirtualDocumentUri,
};
use crate::lsp::diagnostic_cache::{
    DiagnosticAggregator, DiagnosticSource, HeldStamp, merge_cached_diagnostics,
};
use crate::lsp::lsp_impl::Kakehashi;
use crate::lsp::lsp_impl::coordinator::diagnostic::DiagnosticSnapshotPreparer;
use crate::lsp::lsp_impl::snapshot_read::resolve_regions_at_revision;
use crate::lsp::lsp_impl::text_document::publish_diagnostic::{
    DiagnosticSnapshotLineage, PullLayerOutcome, collect_push_diagnostics_with_error_sink,
};
use crate::lsp::settings_manager::SettingsManager;
use tower_lsp_server::Client;
use tower_lsp_server::ls_types::Diagnostic;

/// Logging target for proactive push diagnostics.
const LOG_TARGET: &str = "kakehashi::push_diag";

pub(crate) struct DiagnosticPush {
    pub(crate) uri: String,
    pub(crate) server: String,
    pub(crate) connection_id: ProgressConnectionId,
    /// What the originating connection held for a region push's document
    /// as the reader read it (see [`HeldStamp`]).
    pub(crate) held: Option<HeldStamp>,
    pub(crate) diagnostics: Vec<Diagnostic>,
}

/// Outcome of one [`DiagnosticPublisher::republish`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepublishOutcome {
    /// The merged set changed and was recorded as the new last-published set
    /// (and sent to the wire, unless the quiet window withheld it or the
    /// config seal skipped it).
    Changed,
    /// The merge produced nothing new — identical to the recorded set (or the
    /// host URI was unusable).
    Unchanged,
    /// Region geometry is unknown (tree pending): nothing was merged, recorded
    /// or sent; the reparse loop's post-parse republish is the retry. The
    /// CACHE did just change for a push-origin caller — that's why it asked to
    /// republish — so push-origin callers treat this like `Changed` for the
    /// coverage bump + `workspace/diagnostic/refresh` nudge: the retry nudges
    /// only as degraded-pull recovery (per-host debt — see the reparse loop),
    /// and a pull-mode client whose own re-pull
    /// raced ahead of the push would otherwise rot on a stale set until the
    /// next edit (the #496 symptom). The nudged re-pull is safe mid-window —
    /// the pull path waits for the tree and folds cached pushes with fresh
    /// geometry.
    Deferred,
}

impl RepublishOutcome {
    /// Whether a push-origin caller should bump coverage and nudge
    /// `workspace/diagnostic/refresh` for this outcome (see [`Self::Deferred`]).
    fn nudges_pull_clients(self) -> bool {
        matches!(self, Self::Changed | Self::Deferred)
    }
}

/// One push slot, `(source, server)`.
type PushSlot = (DiagnosticSource, String);

/// A host with the push slots whose diagnostics a batch changed (or an
/// eviction removed).
type RecordedHost = (Url, Vec<PushSlot>);

/// The `priorities` method key of each diagnostic surface (#916).
const PUBLISH_METHOD: &str = "textDocument/publishDiagnostics";
const PULL_METHOD: &str = "textDocument/diagnostic";

/// The push slots a push-origin republish was asked for, and whether one of
/// them changed only what the client-pull fold returns: the publish filters
/// hid it while the pull allowlist admits it, so the published set cannot
/// show the change and the pull client needs the refresh nudge instead.
/// Noted as the filters drop slots, so the common push resolves nothing
/// extra. Errs toward nudging: a hidden host slot of a pull-driven server
/// (which the fold drops) still counts, and so does an emptied region slot
/// when no geometry is resolved — each at most one spurious, coverage-gated
/// nudge.
struct PushedChanges<'a> {
    slots: &'a [PushSlot],
    pull_only_change: bool,
}

impl<'a> PushedChanges<'a> {
    fn new(slots: &'a [PushSlot]) -> Self {
        Self {
            slots,
            pull_only_change: false,
        }
    }

    /// Whether `server`'s host slot changed and no pull-only change is noted
    /// yet (one is enough to nudge, so later slots skip the pull resolution).
    fn is_unnoted_host_change(&self, server: &str) -> bool {
        !self.pull_only_change
            && self
                .slots
                .iter()
                .any(|(source, name)| matches!(source, DiagnosticSource::Host) && name == server)
    }

    /// [`Self::is_unnoted_host_change`] for a region slot.
    fn is_unnoted_region_change(&self, region_id: &str, server: &str) -> bool {
        !self.pull_only_change
            && self.slots.iter().any(|(source, name)| {
                matches!(source, DiagnosticSource::Region(id) if id == region_id) && name == server
            })
    }
}

/// A recorded push: its host, and its slot when the diagnostics changed.
struct RecordedPush {
    host: Url,
    changed: Option<PushSlot>,
}

/// What a forwarded-refresh prefetch learned, folded across every open
/// document: whether it moved any host's published set, and whether some
/// document escaped its coverage — so the editor nudge can be dropped exactly
/// when the prefetch indicates the editor's re-pull would answer `unchanged`
/// (for a downstream that signals changes via refresh: a state move after the
/// prefetch re-arrives as a new refresh generation and re-runs the cycle).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ForwardedPrefetchSummary {
    /// Some host's merged set changed (`Changed`/`Deferred` republish): the
    /// editor's pulled view is stale, nudge it.
    set_changed: bool,
    /// Some document's downstream state could not be determined — a
    /// `pullFallback`-gated layer the editor would still pull, a failed pull
    /// that kept the previous layer, or a commit discarded by an edit race.
    /// Ambiguity resolves toward nudging: a spurious refresh costs one
    /// round-trip, a suppressed one hides diagnostics until the next edit.
    coverage_incomplete: bool,
}

impl ForwardedPrefetchSummary {
    fn absorb(&mut self, other: Self) {
        self.set_changed |= other.set_changed;
        self.coverage_incomplete |= other.coverage_incomplete;
    }

    /// The forwarded refresh still needs its editor send: something changed,
    /// or this prefetch cannot vouch that nothing did.
    fn needs_editor_nudge(&self) -> bool {
        self.set_changed || self.coverage_incomplete
    }
}

/// Programmed quiet-window default used by paused-time tests. Runtime scheduling
/// reads the top-level feature policy on each set-changing admission.
#[cfg(test)]
const WIRE_PUBLISH_QUIET_WINDOW: std::time::Duration = std::time::Duration::from_millis(100);
#[cfg(test)]
const FORWARDED_REFRESH_SETTLE_WINDOW: std::time::Duration = std::time::Duration::from_millis(100);
#[cfg(test)]
const FORWARDED_REFRESH_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

async fn wait_for_forwarded_refresh_settle(
    aggregator: &DiagnosticAggregator,
    mut snapshot: crate::lsp::diagnostic_cache::ForwardedRefreshWaitSnapshot,
    deadline: tokio::time::Instant,
    settle_window: std::time::Duration,
) -> crate::lsp::diagnostic_cache::ForwardedRefreshWait {
    loop {
        tokio::time::sleep_until((snapshot.last_activity_at + settle_window).min(deadline)).await;
        let force = tokio::time::Instant::now() >= deadline;
        match aggregator.finish_forwarded_refresh_wait(snapshot.generation, force) {
            crate::lsp::diagnostic_cache::ForwardedRefreshWait::Restart(latest) => {
                snapshot = latest;
            }
            decision => return decision,
        }
    }
}

/// Bundles the state needed to merge the cache and publish for a host, so the
/// notification feeds (reader push, host-event pull) can trigger a republish
/// without each holding `Kakehashi`. `Clone` is cheap (a `Client` handle plus
/// `Arc`s) — the trailing wire-publish task clones it to re-run `republish`
/// after the quiet window.
#[derive(Clone)]
pub(crate) struct DiagnosticPublisher {
    client: Client,
    language: Arc<LanguageCoordinator>,
    documents: Arc<DocumentStore>,
    bridge: Arc<BridgeCoordinator>,
    settings_manager: Arc<SettingsManager>,
    cache: Arc<crate::lsp::cache::CacheCoordinator>,
    parser_pool: Arc<std::sync::Mutex<crate::language::DocumentParserPool>>,
    settle_retry_waiters: crate::lsp::lsp_impl::settle_retry::SettleRetryWaiters,
    snapshot_preparer: DiagnosticSnapshotPreparer,
    aggregator: Arc<DiagnosticAggregator>,
    shutdown: tokio_util::sync::CancellationToken,
}

impl DiagnosticPublisher {
    pub(crate) fn new(server: &Kakehashi) -> Self {
        Self {
            client: server.client.clone(),
            language: Arc::clone(&server.language),
            documents: Arc::clone(&server.documents),
            bridge: Arc::clone(&server.bridge),
            settings_manager: Arc::clone(&server.settings_manager),
            cache: Arc::clone(&server.cache),
            parser_pool: Arc::clone(&server.parser_pool),
            settle_retry_waiters: server.settle_retry_waiters.clone(),
            snapshot_preparer: DiagnosticSnapshotPreparer::new(server),
            aggregator: Arc::clone(&server.diagnostics),
            shutdown: server.shutdown_token.clone(),
        }
    }

    fn forwarded_refresh_timing(&self) -> (std::time::Duration, std::time::Duration) {
        let timing = self
            .settings_manager
            .load_settings()
            .features
            .workspace_diagnostic_refresh;
        (
            std::time::Duration::from_millis(timing.debounce_ms),
            std::time::Duration::from_millis(timing.max_wait_ms),
        )
    }

    fn admit_forwarded_refresh(
        &self,
    ) -> Option<(
        crate::lsp::diagnostic_cache::ForwardedRefreshWaitSnapshot,
        std::time::Duration,
        std::time::Duration,
    )> {
        let snapshot = self.aggregator.begin_forwarded_refresh_debounce()?;
        Some(self.snapshot_forwarded_refresh_cycle(snapshot))
    }

    fn snapshot_forwarded_refresh_cycle(
        &self,
        snapshot: crate::lsp::diagnostic_cache::ForwardedRefreshWaitSnapshot,
    ) -> (
        crate::lsp::diagnostic_cache::ForwardedRefreshWaitSnapshot,
        std::time::Duration,
        std::time::Duration,
    ) {
        // This ArcSwap load is the cycle-admission linearization point. The
        // initial scheduler claim is internal bookkeeping, and continued-stream
        // callers arrive only after the previous cycle completes. No timing for
        // this cycle is consumed before the snapshot, so an earlier settings
        // store affects this cycle and a later one affects the next cycle.
        let (settle_window, max_wait) = self.forwarded_refresh_timing();
        (snapshot, settle_window, max_wait)
    }

    /// Run the first downstream `workspace/diagnostic/refresh`'s cycle
    /// immediately (prefetch, then a conditional editor forward — see
    /// [`Self::complete_forwarded_refresh_cycle`]), then coalesce later burst
    /// activity into at most one trailing cycle after quiet or the max-wait
    /// deadline (#789).
    pub(crate) fn request_forwarded_diagnostic_refresh(&self) {
        if self.shutdown.is_cancelled() {
            return;
        }
        // Preserve the metrics contract for editor-facing asks. Prefetch still
        // runs without refreshSupport because pullFallback is a kakehashi cache
        // policy, not a promise that the editor will pull.
        if self.diagnostic_refresh_supported() {
            self.aggregator.record_refresh_requested();
        }
        let Some((snapshot, settle_window, max_wait)) = self.admit_forwarded_refresh() else {
            return;
        };
        // Timing was snapshotted at admission; later live updates cannot move
        // this cycle's already-established quiet/max-wait boundaries.
        let publisher = self.clone();
        tokio::spawn(async move {
            let mut snapshot = snapshot;
            let mut settle_window = settle_window;
            let mut max_wait = max_wait;
            let mut deadline = snapshot.last_activity_at + max_wait;
            if !publisher
                .complete_forwarded_refresh_cycle(snapshot.generation)
                .await
            {
                publisher.aggregator.cancel_forwarded_refresh_debounce();
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    _ = publisher.shutdown.cancelled() => {
                        publisher.aggregator.cancel_forwarded_refresh_debounce();
                        break;
                    }
                    decision = wait_for_forwarded_refresh_settle(
                        &publisher.aggregator,
                        snapshot,
                        deadline,
                        settle_window,
                    ) => {
                        // Cancellation can race immediately after `select!` chose the
                        // timer branch, so re-check at the refresh admission boundary.
                        if publisher.shutdown.is_cancelled() {
                            publisher.aggregator.cancel_forwarded_refresh_debounce();
                            break;
                        }
                        match decision {
                            crate::lsp::diagnostic_cache::ForwardedRefreshWait::SendTrailing(
                                admitted,
                            ) => {
                                if publisher
                                    .complete_forwarded_refresh_cycle(admitted.generation)
                                    .await
                                {
                                    if let Some(latest) = publisher
                                        .aggregator
                                        .finish_forwarded_refresh_admission(admitted.generation)
                                    {
                                        (snapshot, settle_window, max_wait) = publisher
                                            .snapshot_forwarded_refresh_cycle(latest);
                                        deadline = tokio::time::Instant::now() + max_wait;
                                        continue;
                                    }
                                } else {
                                    publisher.aggregator.cancel_forwarded_refresh_debounce();
                                }
                                break;
                            }
                            crate::lsp::diagnostic_cache::ForwardedRefreshWait::Settled => break,
                            crate::lsp::diagnostic_cache::ForwardedRefreshWait::MaxWait {
                                snapshot: latest,
                                send_trailing,
                            } => {
                                if send_trailing
                                    && !publisher
                                        .complete_forwarded_refresh_cycle(latest.generation)
                                        .await
                                {
                                    publisher.aggregator.cancel_forwarded_refresh_debounce();
                                    break;
                                }
                                (snapshot, settle_window, max_wait) = publisher
                                    .snapshot_forwarded_refresh_cycle(latest);
                                deadline = tokio::time::Instant::now() + max_wait;
                            }
                            crate::lsp::diagnostic_cache::ForwardedRefreshWait::Restart(_) => {
                                unreachable!("the settle waiter consumes restart decisions")
                            }
                        }
                    }
                }
            }
        });
    }

    /// Complete one scheduled downstream-refresh cycle: refresh every proactive
    /// pullFallback cache entry first, then notify the editor — but only when
    /// the prefetch either changed something or could not stand in for the
    /// editor's re-pull ([`ForwardedPrefetchSummary::needs_editor_nudge`]).
    ///
    /// The unconditional forced send this replaces closed a feedback loop on
    /// quiescent multi-region documents: the nudged editor re-pull fans out to
    /// every region, the downstream servers analyze and send their own
    /// `workspace/diagnostic/refresh`, which arrived here and was forwarded
    /// forced again — ~1 Hz forever with zero edits. An unchanged covering
    /// prefetch indicates the editor's re-pull would answer `unchanged` (any
    /// later downstream state move re-arrives as a new refresh generation), so
    /// the nudge is dropped and the EDITOR leg of the loop starves. The
    /// generation is still marked covered: the downstream activity was fully
    /// handled (prefetched and found current), and any NEW downstream refresh
    /// mints a new generation.
    ///
    /// Scope of the starvation: the prefetch leg persists — every generation
    /// still runs the full fan-out — and a configuration whose prefetch can
    /// never vouch (`coverage_incomplete` every cycle: a pullFallback-gated or
    /// per-method-diverging layer, a persistently failing downstream pull, a
    /// tree-less document that never parses) keeps the pre-absorption forward
    /// on every downstream refresh. A consecutive-absorbed backoff is
    /// follow-up material.
    async fn complete_forwarded_refresh_cycle(&self, generation: u64) -> bool {
        // Cycle-level surface fence: the per-commit lineage check can pass
        // just before a `didChangeConfiguration` or an install widens the
        // surface, so re-check across the WHOLE prefetch: if either landed
        // during it, this cycle cannot vouch for the editor's re-pull. One
        // that lands after this fence postdates the refresh being handled; a
        // configuration change signals itself.
        let surface = self.snapshot_preparer.surface_generation();
        let Some(summary) = self.prefetch_open_pull_fallback_diagnostics().await else {
            return false;
        };
        if self.shutdown.is_cancelled() {
            return false;
        }
        let mut summary = summary;
        summary.coverage_incomplete |= self.snapshot_preparer.surface_generation() != surface;
        // Read the pull-view lag at DECISION time, after the prefetch
        // joined. This read is race-free against the nudge-less writers
        // because their marks are revision-stamped with the mutation and
        // settled by whichever republish validates a covering revision (see
        // `settle_pending_pull_view_lag`): the per-host republish lock
        // serializes that settle against this cycle's own prefetch commit, so
        // any change the prefetch's Unchanged-compare could have observed had
        // its lag confirmed here first; a mutation landing after that compare
        // is settled by a later republish — its change postdates the cycle
        // and its lag is this same sweep's input next generation.
        summary.set_changed |= self
            .documents
            .open_uris()
            .iter()
            .any(|uri| self.aggregator.has_pull_view_lag(uri));
        self.aggregator
            .mark_forwarded_refresh_prefetched(generation);

        if !self.diagnostic_refresh_supported() {
            self.aggregator.mark_forwarded_refresh_covered(generation);
        } else if self
            .aggregator
            .forwarded_refresh_needs_editor_send(generation)
        {
            if summary.needs_editor_nudge()
                && !self.request_pull_diagnostic_refresh_inner(true, false)
            {
                return false;
            }
            self.aggregator.mark_forwarded_refresh_covered(generation);
        } else if summary.needs_editor_nudge()
            && self.aggregator.forwarded_refresh_epoch_covered(generation)
        {
            // The epoch cover only proves ANOTHER refresh was sent after this
            // activity — its induced re-pull can have answered before this
            // cycle's prefetch committed, leaving the editor on the
            // pre-commit set with no later signal owed. With a changed or
            // lagged summary, coalesce a compensating forced nudge into the
            // refresh single-flight (at worst one redundant re-pull answered
            // `unchanged`); an absorbed summary keeps trusting the cover.
            let _ = self.request_pull_diagnostic_refresh_inner(true, false);
            self.aggregator.mark_forwarded_refresh_covered(generation);
        }
        true
    }

    /// Prefetch every open document's pullFallback cache entry. `None` means
    /// the shutdown token aborted the prefetch; `Some` carries whether any
    /// host's published set changed and whether some document escaped coverage
    /// (see [`ForwardedPrefetchSummary`]).
    async fn prefetch_open_pull_fallback_diagnostics(&self) -> Option<ForwardedPrefetchSummary> {
        let mut tasks = tokio::task::JoinSet::new();
        let mut summary = ForwardedPrefetchSummary::default();
        let revision_of = |uri: &Url| {
            let document = self.documents.get(uri)?;
            Some((document.incarnation(), document.content_version()))
        };
        for uri in self.documents.open_uris() {
            let revision = revision_of(&uri);
            // Read before the snapshot: a move of the prepare epoch after it
            // re-sends what the prepared regions hold (see
            // `commit_refresh_prefetch`).
            let prepare_epoch = self.bridge.pool().prepare_epoch();
            let Some(snapshot) = self.snapshot_preparer.prepare_diagnostic_snapshot(&uri) else {
                // No snapshot conflates two very different states. A document
                // that is gone or has no detectable language is covered: the
                // editor's re-pull finds the same nothing. But an OPEN
                // document whose parse snapshot is transiently absent
                // (didChange cleared the tree, parse pending or given up,
                // settings-reload invalidate) IS answerable by the editor's
                // re-pull (bounded tree wait + tree-less host layer), so this
                // prefetch cannot vouch for it — safe direction: nudge. The same
                // goes for a document that was edited meanwhile, whose parse can
                // be complete again by now.
                if self
                    .documents
                    .get(&uri)
                    .is_some_and(|doc| !doc.has_current_tree())
                    || revision_of(&uri).is_some_and(|now| Some(now) != revision)
                {
                    summary.coverage_incomplete = true;
                }
                continue;
            };
            if snapshot.prepare_pending {
                // A region waits for its prepare answer. The collection that
                // runs when it arrives covers the region; this pull leaves
                // it out and, committed after that collection, would drop
                // its diagnostics. Skip the document and let the editor
                // re-pull.
                summary.coverage_incomplete = true;
                continue;
            }
            let lineage = snapshot.lineage;
            let narrower_than_editor_pull = snapshot.narrower_than_editor_pull;
            let pool = self.bridge.pool_arc();
            let publisher = self.clone();
            // The outstanding pull-view lag is deliberately NOT read here:
            // the caller sweeps it at decision time, after the join, so a
            // lag recorded while this prefetch is in flight is still seen.
            tasks.spawn(async move {
                let mut summary = ForwardedPrefetchSummary {
                    // A pullFallback-gated layer is pulled by the editor but
                    // not by this prefetch — coverage is incomplete either way.
                    coverage_incomplete: narrower_than_editor_pull,
                    ..Default::default()
                };
                let errors = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let error_sink = Some(std::sync::Arc::clone(&errors));
                let outcome = collect_push_diagnostics_with_error_sink(
                    Some(snapshot),
                    &pool,
                    &uri,
                    LOG_TARGET,
                    &error_sink,
                )
                .await;
                if errors.load(std::sync::atomic::Ordering::Relaxed) != 0 {
                    log::warn!(target: LOG_TARGET, "Keeping the previous pull layer after refresh prefetch failed for {uri}");
                    // The kept layer may lag the downstream's state.
                    summary.coverage_incomplete = true;
                    return summary;
                }
                summary.absorb(
                    publisher
                        .commit_refresh_prefetch(&uri, lineage, prepare_epoch, outcome)
                        .await,
                );
                summary
            });
        }

        while !tasks.is_empty() {
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => {
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                    return None;
                }
                result = tasks.join_next() => {
                    match result {
                        Some(Ok(task_summary)) => summary.absorb(task_summary),
                        Some(Err(error)) => {
                            log::warn!(target: LOG_TARGET, "Diagnostic refresh prefetch task failed: {error}");
                            // The doc's coverage state is unknown — safe direction.
                            summary.coverage_incomplete = true;
                        }
                        // Unreachable: `join_next` returns `None` only on an
                        // empty set, and the loop guard checks `!is_empty()`.
                        None => {}
                    }
                }
            }
        }
        Some(summary)
    }

    /// Commit a refresh prefetch only while its document inputs are current,
    /// reporting what the commit means for the forwarded-refresh editor nudge.
    ///
    /// The lineage check and synchronous cache mutation share the document's
    /// side effect lock with didClose/didOpen. This closes the check→commit race without
    /// holding the lock across the editor-facing republish await. An edit can
    /// still land right behind the check, which is no different from one right
    /// behind the commit: its own pull replaces the result.
    async fn commit_refresh_prefetch(
        &self,
        uri: &Url,
        lineage: DiagnosticSnapshotLineage,
        prepare_epoch: u64,
        outcome: PullLayerOutcome,
    ) -> ForwardedPrefetchSummary {
        let side_effect_lock = self.documents.side_effect_lock(uri);
        let side_effect_guard = side_effect_lock.lock().await;
        let Some(document) = self.documents.get(uri) else {
            drop(side_effect_guard);
            self.documents
                .remove_side_effect_lock_if_unshared(uri, &side_effect_lock);
            log::debug!(target: LOG_TARGET, "Discarding refresh prefetch for closed {uri}");
            // Closed: nothing for the editor to re-pull.
            return ForwardedPrefetchSummary::default();
        };
        let current = {
            document.incarnation() == lineage.incarnation
                && document.content_version() == lineage.content_version
        };
        drop(document);
        // A `didChangeConfiguration` or an install landing mid-prefetch can
        // widen the editor's pull surface (new server/layer/priorities, or
        // regions of a repaired query) without touching the document fields —
        // an old-surface result must not vouch for the editor's re-pull, and
        // (unlike the lineage discard below) nothing else is guaranteed to
        // re-pull after it, so committing the possibly-narrower result is
        // skipped too. The coverage reported below makes the editor pull again;
        // one without refresh support does so at its next trigger.
        if lineage.surface != self.snapshot_preparer.surface_generation() {
            log::debug!(
                target: LOG_TARGET,
                "Discarding refresh prefetch resolved under stale settings or languages for {uri}"
            );
            drop(side_effect_guard);
            return ForwardedPrefetchSummary {
                coverage_incomplete: true,
                ..Default::default()
            };
        }
        // The prepare epoch moving mid-prefetch re-sends what the prepared
        // regions hold, and the collection that follows it may already have
        // committed: this result was pulled against the text before.
        if prepare_epoch != self.bridge.pool().prepare_epoch() {
            log::debug!(
                target: LOG_TARGET,
                "Discarding refresh prefetch resolved under a replaced prepare epoch for {uri}"
            );
            drop(side_effect_guard);
            return ForwardedPrefetchSummary {
                coverage_incomplete: true,
                ..Default::default()
            };
        }
        if !current {
            log::debug!(target: LOG_TARGET, "Discarding stale refresh prefetch for {uri}");
            // An edit raced the prefetch: this result says nothing about the
            // downstream's state for the CURRENT content — safe direction.
            return ForwardedPrefetchSummary {
                coverage_incomplete: true,
                ..Default::default()
            };
        }

        match outcome {
            // Unreachable from the only caller (the prefetch always passes a
            // `Some` snapshot, and `Skip` means "no snapshot"). Kept exhaustive
            // deliberately: Skip ⇔ nothing to pull ⇔ the editor sees the same
            // nothing — if a future caller reaches it, "covered" is its
            // meaning, NOT a shortcut for "don't bother nudging".
            PullLayerOutcome::Skip => return ForwardedPrefetchSummary::default(),
            PullLayerOutcome::Clear => {
                self.aggregator.evict_pull_layer_nudgeless(uri);
            }
            PullLayerOutcome::Publish(diagnostics) => {
                self.aggregator.set_pull_layer_nudgeless(uri, diagnostics);
            }
        }
        // The revision-stamped mutations above make this commit's change
        // convert into a lag at whichever republish validates it: the
        // in-cycle nudge below is only a request — if the editor does not
        // actually re-pull, the NEXT cycle's unchanged prefetch must still
        // forward instead of absorbing forever (the lag is cleared by the
        // covering pull).
        drop(side_effect_guard);
        // `Deferred` counts as changed: the cache moved, only the geometry
        // re-anchor is pending — the editor's view is stale either way.
        let set_changed = self.republish(uri).await.nudges_pull_clients();
        ForwardedPrefetchSummary {
            set_changed,
            ..Default::default()
        }
    }

    fn diagnostic_refresh_supported(&self) -> bool {
        self.settings_manager
            .client_capabilities_lock()
            .get()
            .is_some_and(crate::lsp::client::check_diagnostic_refresh_support)
    }

    /// Route a downstream `publishDiagnostics` push into the cache, classifying by
    /// its URI: a virtual injection URI becomes a region push; anything else is
    /// treated as a candidate `_self` host-layer push for the real host document.
    pub(crate) async fn publish_push(
        &self,
        uri: String,
        server: String,
        connection_id: ProgressConnectionId,
        held: Option<HeldStamp>,
        diagnostics: Vec<Diagnostic>,
    ) {
        self.publish_push_batch(vec![DiagnosticPush {
            uri,
            server,
            connection_id,
            held,
            diagnostics,
        }])
        .await;
    }

    /// Record a drained run of downstream pushes, then publish each affected
    /// host's final aggregate once. Distinct virtual URIs can all map to the
    /// same host, so batching at this resolved-host boundary avoids serializing
    /// and enqueueing a multi-megabyte intermediate aggregate per region.
    pub(crate) async fn publish_push_batch(&self, pushes: Vec<DiagnosticPush>) -> usize {
        let mut index_of: HashMap<Url, usize> = HashMap::new();
        let mut hosts: Vec<RecordedHost> = Vec::new();
        for push in pushes {
            let recorded = if VirtualDocumentUri::is_virtual_uri(&push.uri) {
                self.record_region_push(
                    &push.uri,
                    push.server,
                    push.connection_id,
                    push.held,
                    push.diagnostics,
                )
                .await
            } else {
                self.record_host_push(&push.uri, push.server, push.connection_id, push.diagnostics)
            };
            let Some(RecordedPush { host, changed }) = recorded else {
                continue;
            };
            let index = match index_of.get(&host) {
                Some(&index) => index,
                None => {
                    index_of.insert(host.clone(), hosts.len());
                    hosts.push((host, Vec::new()));
                    hosts.len() - 1
                }
            };
            hosts[index].1.extend(changed);
        }
        self.publish_recorded_hosts(hosts).await
    }

    async fn publish_recorded_hosts(&self, hosts: Vec<RecordedHost>) -> usize {
        // Counts hosts whose republish warrants the pull-client nudge (Changed
        // or Deferred, or a change only the pull surface admits) — not wire
        // sends, which the quiet window/seal may withhold.
        let mut nudged = 0;
        for (host, changed) in hosts {
            if self.republish_pushed(&host, &changed).await {
                self.bump_current_if_open(&host);
                nudged += 1;
            }
        }
        if nudged > 0 {
            self.request_pull_diagnostic_refresh(false);
        }
        nudged
    }

    /// Record a `_self` host-layer push and republish the host (host-document-bridge).
    ///
    /// A host server pushes for the **real** host URI in host coordinates. Accept
    /// it only when that URI names an **open** document AND the pushing `server` is
    /// a configured `_self` host server for that document's language. This drops
    /// both the common stray case (a push for a workspace file the editor doesn't
    /// have open) and a real-URI push from a server that isn't a host server for
    /// this language. Host diagnostics need no coordinate transform.
    #[cfg(test)]
    pub(crate) async fn publish_host_push(
        &self,
        host_uri: &str,
        server: String,
        connection_id: ProgressConnectionId,
        diagnostics: Vec<Diagnostic>,
    ) {
        if let Some(RecordedPush { host, changed }) =
            self.record_host_push(host_uri, server, connection_id, diagnostics)
        {
            self.publish_recorded_hosts(vec![(host, changed.into_iter().collect())])
                .await;
        }
    }

    fn record_host_push(
        &self,
        host_uri: &str,
        server: String,
        connection_id: ProgressConnectionId,
        diagnostics: Vec<Diagnostic>,
    ) -> Option<RecordedPush> {
        let Ok(host) = Url::parse(host_uri) else {
            return None;
        };
        let Some(language_name) = self.open_document_language(&host) else {
            return None; // not an open document
        };
        let settings = self.settings_manager.load_settings();
        let is_host_server = self
            .bridge
            .get_host_configs_for_language(&settings, &language_name)
            .iter()
            .any(|config| config.server_name == server);
        if !is_host_server {
            // `_self` host bridging is off for this language, or `server` is not a
            // configured host server for it — not a host-layer contribution. This
            // also covers a server disabled (`enabled: false`) after it already
            // spawned and pushed: its live connection can still emit pushes here,
            // but they must not be recorded. Its previously-published diagnostics
            // are dropped by `filter_stale_host_slots` at the next republish; the
            // settings reload reparses open documents, and the post-parse
            // debounced diagnostic republishes any host that can still contribute
            // — a host that no longer can (e.g. `_self` just disabled and no
            // injection query) keeps them until some other trigger republishes
            // it. Republishing on every rejected push instead cost a full
            // lock+snapshot+merge republish per push for the life of the document.
            return None;
        }
        Some(self.record_push(
            host,
            DiagnosticSource::Host,
            server,
            connection_id,
            diagnostics,
        ))
    }

    /// Record one push slot, remembering it when its diagnostics changed — the
    /// input [`Self::pull_admits_any_unpublished`] needs after the republish.
    /// The slot key is cloned per push: short strings next to the pushed
    /// diagnostics the push already carries.
    fn record_push(
        &self,
        host: Url,
        source: DiagnosticSource,
        server: String,
        connection_id: ProgressConnectionId,
        diagnostics: Vec<Diagnostic>,
    ) -> RecordedPush {
        let slot = (source.clone(), server.clone());
        let changed =
            self.aggregator
                .record(&host, source, server, Some(connection_id), diagnostics);
        RecordedPush {
            host,
            changed: changed.then_some(slot),
        }
    }

    /// Bump a host's coverage version, but only if it is still an open document
    /// (#497). The open-check at the top of a push path and this bump straddle the
    /// push's `record` + `republish().await`, so a `didClose` in that macro-window
    /// could otherwise strand a coverage entry on a now-closed host that no pull will
    /// ever clear — defeating the workspace-wide suppression for the rest of the
    /// session. Re-reading `documents` here collapses that to the same narrow
    /// resolve-vs-`didClose` micro-window the codebase already accepts (see
    /// `text_document/did_close.rs`); fully closing it needs the deferred per-host
    /// tombstone/epoch gate.
    fn bump_current_if_open(&self, host: &Url) {
        if self.documents.get(host).is_some() {
            self.aggregator.bump_current(host);
        }
    }

    /// Detect the language of an *open* document, or `None` if it isn't open.
    ///
    /// Borrows the document text directly (no `snapshot()` clone) — detection
    /// never touches the tree, so this also avoids spuriously dropping a push for
    /// an open-but-not-yet-parsed document.
    ///
    /// Uses the trace-level detection variant: this runs per downstream push
    /// (`record_host_push`) and up to twice more per changed republish
    /// (`filter_stale_host_slots`, `publish_sealed`), so the debug-level
    /// variant would re-grow the per-event `language_detection` log volume
    /// that PR #677 moved off the hot paths. Detection itself is cheap here —
    /// the `languageId` short-circuits at the first stage for open documents.
    fn open_document_language(&self, uri: &Url) -> Option<String> {
        let doc = self.documents.get(uri)?;
        self.language
            .detect_language_trace(uri.path(), doc.text(), None, doc.language_id())
    }

    /// Remove `Host` push slots from `snapshot` whose server is no longer a
    /// configured `_self` host server for `host`'s current language, or is one
    /// its `textDocument/publishDiagnostics` `priorities` allowlist omits (#916),
    /// so stale host diagnostics are filtered out of the publish after a config
    /// change. Operates on the snapshot clone only; the cache is untouched.
    fn filter_stale_host_slots(
        &self,
        host: &Url,
        settings: &Arc<WorkspaceSettings>,
        snapshot: &mut crate::lsp::diagnostic_cache::SourceSlots,
        pushed: &mut PushedChanges<'_>,
    ) {
        use crate::lsp::lsp_impl::bridge_context::PushAllowlist;
        // Single map lookup via the entry API (no separate contains_key/get_mut/remove).
        let mut entry = match snapshot.entry(DiagnosticSource::Host) {
            std::collections::hash_map::Entry::Occupied(entry) => entry,
            std::collections::hash_map::Entry::Vacant(_) => return, // no host push slots
        };
        // If the doc is gone or its language no longer opts into `_self`, no server
        // is valid — drop the whole Host source. (A closed document has no pull
        // view to nudge.)
        let Some(language_name) = self.open_document_language(host) else {
            entry.remove();
            return;
        };
        let admitted =
            PushAllowlist::for_host(&self.bridge, settings, &language_name, PUBLISH_METHOD);
        // A changed slot this filter hides may still be folded into the pull
        // (the keys can diverge): note it for the push-origin nudge. The pull
        // allowlist is resolved only for such a slot.
        let mut pull: Option<Option<PushAllowlist>> = None;
        let mut note_hidden = |server: &str| {
            if !pushed.is_unnoted_host_change(server) {
                return;
            }
            let pull = pull.get_or_insert_with(|| {
                settings
                    .resolve_host_language_settings(&language_name)
                    .is_some_and(|lang| lang.resolve_host_aggregation(PULL_METHOD).push_fallback)
                    .then(|| {
                        PushAllowlist::for_host(&self.bridge, settings, &language_name, PULL_METHOD)
                    })
            });
            if pull.as_ref().is_some_and(|pull| pull.admits(server)) {
                pushed.pull_only_change = true;
            }
        };
        if admitted.is_empty() {
            // No admitted host server for this language (`_self` disabled, none
            // configured, or `priorities` admits none) — every host slot is
            // stale. Drop the whole source without filtering slot by slot.
            entry.get().keys().for_each(|server| note_hidden(server));
            entry.remove();
            return;
        }
        let slots = entry.get_mut();
        slots.retain(|server, _| {
            let keep = admitted.admits(server);
            if !keep {
                note_hidden(server);
            }
            keep
        });
        if slots.is_empty() {
            entry.remove();
        }
    }

    /// Remove cached **push** slots (`Region`/`Host`) whose server is
    /// **pull-driven** when a `PullLayer` blob is present, so a pull-driven
    /// server that both answers the host-event pull (landing in `PullLayer`)
    /// AND spontaneously pushes `publishDiagnostics` is not counted twice —
    /// each server has exactly one native source
    /// (push-propagation-diagnostic-forwarding "Per-server source and
    /// fallback", #425).
    ///
    /// Classification is live (static initialize caps + dynamic registrations,
    /// `LanguageServerPool::pull_driven_servers`) and non-creating. The push
    /// slots stay cached — this filters only the publish snapshot clone, like
    /// [`Self::filter_stale_host_slots`] — so the pull contribution wins while a
    /// later crash/edit eviction still clears the push slot.
    ///
    /// Interim limitation: `PullLayer` is one host-wide blob with no per-server
    /// identity, so the trigger is "any PullLayer present", not "this exact
    /// server was pulled". With a *mixed* per-region `pullFallback` (one
    /// region's pull-driven server pulled, a sibling's not), a pull-driven
    /// server whose region set `pullFallback = false` can still have its push
    /// suppressed while the blob carries the sibling region. The deferred
    /// per-source fan-in (per-`(source, server)` pull slots) removes this.
    async fn filter_pull_driven_push_slots(
        &self,
        snapshot: &mut crate::lsp::diagnostic_cache::SourceSlots,
    ) {
        if !snapshot.contains_key(&DiagnosticSource::PullLayer) {
            // No pull blob to double-count against.
            return;
        }
        // Distinct push-server names across the Region/Host sources, borrowed
        // from the snapshot (no key clones on this republish hot path) — the same
        // set Path B's fold derives, so share the helper.
        let push_servers = crate::lsp::diagnostic_cache::push_slot_servers(snapshot);
        if push_servers.is_empty() {
            return; // PullLayer-only snapshot (the common pull-driven case).
        }
        let pull_driven = self.bridge.pool().pull_driven_servers(&push_servers).await;
        // Drop the borrow of `snapshot` before the mutable retain below.
        drop(push_servers);
        retain_non_pull_driven_push_slots(snapshot, &pull_driven);
    }

    /// Record a downstream region push and republish the host (Path A).
    ///
    /// `virtual_uri` is the URI the downstream published for; it is resolved to
    /// its host document + region id. A push for a URI that resolves to no live
    /// region (a closed/edited-away region, or a non-bridged document) is dropped.
    /// Diagnostics are stored in virtual coordinates and transformed at publish.
    #[cfg(test)]
    pub(crate) async fn publish_region_push(
        &self,
        virtual_uri: &str,
        server: String,
        connection_id: ProgressConnectionId,
        diagnostics: Vec<Diagnostic>,
    ) {
        if let Some(RecordedPush { host, changed }) = self
            .record_region_push(virtual_uri, server, connection_id, None, diagnostics)
            .await
        {
            self.publish_recorded_hosts(vec![(host, changed.into_iter().collect())])
                .await;
        }
    }

    async fn record_region_push(
        &self,
        virtual_uri: &str,
        server: String,
        connection_id: ProgressConnectionId,
        held: Option<HeldStamp>,
        diagnostics: Vec<Diagnostic>,
    ) -> Option<RecordedPush> {
        let Some((host, region_id)) = self.bridge.resolve_virtual_uri(virtual_uri).await else {
            log::debug!(
                target: LOG_TARGET,
                "push for unresolved virtual uri {virtual_uri}, dropping"
            );
            return None;
        };
        // A server no longer spawnable (disabled via `enabled: false`, or no
        // longer configured at all) after it already spawned can still emit
        // region pushes on its still-live connection; drop them rather than
        // recording fresh diagnostics for a server the user no longer wants
        // running (mirrors publish_host_push's is_host_server gate).
        // Spawnability is a per-server-name property, so this only needs the
        // pushing server's own resolved config, not the region's injection
        // language — checked via the allocation-free is_server_spawnable
        // rather than a full resolve_with_wildcard merge, since this runs on
        // every push.
        let settings = self.settings_manager.load_settings();
        if !crate::config::is_server_spawnable(&settings.language_servers, &server) {
            log::debug!(
                target: LOG_TARGET,
                "push from unspawnable server {server}, dropping"
            );
            return None;
        }
        // Known stale already — computed for a prepared text the connection
        // no longer has on record (another version named, or a text neither
        // held nor kept as the newest a push was read under), or sent by a
        // process its replacement took over from: it would place nowhere,
        // and recorded it would replace the slot of the push that does
        // place, dropping those diagnostics.
        if let Some(stamp) = &held
            && (stamp.names_stale_version()
                || self
                    .bridge
                    .pool()
                    .sent_by_retired(&stamp.connection, stamp.observed)
                || matches!(
                    stamp.observed,
                    crate::lsp::bridge::Observed::Read {
                        generation,
                        prepared: true,
                        ..
                    } if {
                        let held = self.bridge.pool().held_text(virtual_uri, &stamp.connection);
                        held.as_ref().map(|held| held.generation) != generation
                            && !held
                                .and_then(|held| held.pushed_text)
                                .is_some_and(|text| Some(text.generation) == generation)
                    }
                ))
        {
            log::debug!(
                target: LOG_TARGET,
                "push for a prepared text {virtual_uri} no longer has on record, dropping"
            );
            return None;
        }
        // The stamp places the push through the text its connection held
        // when it was read, while the rule allows (see
        // `BridgeCoordinator::place_held`).
        let slot = (DiagnosticSource::Region(region_id.clone()), server.clone());
        // The document it is about, filled in only for a slot recorded (the
        // reader stamps no URI, saving a copy per push frame).
        let held = held.map(|held| HeldStamp {
            origin: Some(virtual_uri.to_owned()),
            ..held
        });
        let changed = self.aggregator.record_held(
            &host,
            DiagnosticSource::Region(region_id),
            server,
            Some(connection_id),
            held,
            diagnostics,
        );
        Some(RecordedPush {
            host,
            changed: changed.then_some(slot),
        })
    }

    /// Feed a proactive pull's combined result into the cache and republish.
    ///
    /// The pull blob is already host-local; it replaces the
    /// [`DiagnosticSource::PullLayer`] slot, then the merge folds in region push
    /// slots.
    ///
    /// Staged limitation: `SyntheticDiagnosticsManager` aborts a superseded pull
    /// task, but the abort cannot preempt the synchronous `set_pull_layer` write
    /// below — so a superseded task can leave a slightly stale `PullLayer` that a
    /// later republish includes until the next pull completes. This is the same
    /// staleness class the deferred `content_epoch` version gate
    /// (push-propagation-diagnostic-forwarding) handles generally; until then it
    /// self-heals on the next completed pull.
    pub(crate) async fn publish_pull_layer(&self, host: &Url, diagnostics: Vec<Diagnostic>) {
        // The nudge-less mutation stamps its pending pull-view-lag mark
        // atomically with the cache revision it produced; whichever republish
        // validates a covering revision settles it — Changed converts it into
        // the lag, Unchanged drops it (see `set_pull_layer_nudgeless`). A
        // racing didClose's forget removes the mark on either side.
        self.aggregator.set_pull_layer_nudgeless(host, diagnostics);
        self.republish(host).await;
    }

    /// Evict the host's `PullLayer` blob and republish — the host-event pull had
    /// no contributors this event (every layer `pullFallback`-gated, or none).
    ///
    /// Eviction (vs publishing an empty blob) is deliberate: an **absent**
    /// `PullLayer` both clears any stale pull result and stops
    /// [`Self::filter_pull_driven_push_slots`] from treating "no pull ran" as
    /// "pull present", which would otherwise suppress a pull-driven server's
    /// spontaneous push under `pullFallback = false` (#425). A pull that ran and
    /// returned clean keeps its empty `PullLayer` (via [`Self::publish_pull_layer`]),
    /// so that path still suppresses a stale push — the two empties differ.
    ///
    /// Deliberately does **not** emit `workspace/diagnostic/refresh` (#499). Host
    /// events (didOpen/didChange/didSave) are editor-originated, while a downstream
    /// refresh prefetch is enclosed by a workspace refresh cycle that forwards its
    /// one capability-gated editor request only after every host finishes. Emitting
    /// here would therefore duplicate that cycle's nudge; an incapable editor still
    /// receives the clearing `publishDiagnostics` notification from `republish`.
    pub(crate) async fn clear_pull_layer(&self, host: &Url) {
        // Same revision-stamped mutation as `publish_pull_layer`: a cleared
        // set the editor still displays is the worse variant of the lag.
        self.aggregator.evict_pull_layer_nudgeless(host);
        self.republish(host).await;
    }

    /// Evict every diagnostic slot a now-exited downstream connection produced and
    /// republish the affected hosts (#469). Called when a connection's reader exits
    /// (crash/respawn); a restart's slots carry a fresh connection id and survive,
    /// so this clears only the dead server's contribution.
    ///
    /// A downstream reader exit emits **no LSP event the editor sees**, so a
    /// pull-mode client (which displays the diagnostics it *pulled*, not our
    /// `publishDiagnostics`) has no trigger to re-pull — the crashed server's now
    /// removed diagnostics would rot until the next edit-triggered pull. So when an
    /// eviction actually changed a host's merged set, nudge pull-mode clients to
    /// re-pull, exactly like the spontaneous-push paths (#499, push/pull-divergence
    /// #422). `workspace/diagnostic/refresh` is workspace-wide, so emit it once for
    /// the whole eviction, not per host. Loop-safe: a refresh-induced pull is
    /// answered inline by `diagnostic_impl` without republishing.
    ///
    /// Scope: `evict_connection` clears only **push** slots (the `PullLayer` blob is
    /// recorded with no connection id, so it survives eviction), so a *purely
    /// pull-driven* server's crash evicts nothing here and isn't refreshed by this
    /// path — that case is out of scope and self-heals on the next host-event pull,
    /// matching the intentional push-only asymmetry of `evict_connection` (#469).
    pub(crate) async fn evict_connection_diagnostics(&self, connection_id: ProgressConnectionId) {
        // Which servers' diagnostics vanish, read before the eviction: a
        // server the publish allowlist hides leaves the published set as it
        // was, yet its disappearance still changes what the pull fold returns.
        let mut evicted: HashMap<Url, Vec<PushSlot>> = HashMap::new();
        for (host, source, server) in self.aggregator.connection_push_slots(connection_id) {
            evicted.entry(host).or_default().push((source, server));
        }
        let affected = self.aggregator.evict_connection(connection_id);
        let mut any_changed = false;
        for host in affected {
            let removed = evicted.remove(&host).unwrap_or_default();
            if self.republish(&host).await.nudges_pull_clients()
                || self.pull_admits_any_unpublished(&host, &removed)
            {
                // A crash eviction is a push-origin change the editor doesn't know
                // about → bump coverage so the gated refresh below fires (#497).
                self.bump_current_if_open(&host);
                any_changed = true;
            }
        }
        if any_changed {
            self.request_pull_diagnostic_refresh(false);
        }
    }

    /// Tell the editor that a settings change retracted servers from a host's
    /// regions (#917) — an event it cannot observe on its own.
    ///
    /// `evicted` says whether the retraction removed pushed diagnostics from
    /// the cache; only then is there anything to republish. Pull-mode clients
    /// are nudged either way: a pull-only server leaves no pushed slot behind,
    /// yet the editor still displays what it pulled from it. Nor can the nudge
    /// wait on this republish's outcome, since the same settings change's
    /// reparse republishes too — its geometry re-merge and its debounced pull
    /// — and may land first, leaving this one `Unchanged`, while neither of
    /// those ever nudges. Follows [`Self::evict_connection_diagnostics`]
    /// otherwise: bump coverage so the gated refresh fires (#497), then
    /// request it.
    pub(crate) async fn publish_retraction(&self, host: &Url, evicted: bool) {
        if evicted {
            self.republish(host).await;
        }
        self.bump_current_if_open(host);
        self.request_pull_diagnostic_refresh(false);
    }

    /// Drop the host's cache entry and publish the now-empty set (host `didClose`).
    ///
    /// Deliberately does **not** emit `workspace/diagnostic/refresh` (#499): the
    /// editor itself originated the `didClose`, so it is not displaying (and won't
    /// re-pull) a closed document — a refresh would be redundant. This is the
    /// editor-originated sibling of [`Self::clear_pull_layer`], opposite the
    /// crash-driven [`Self::evict_connection_diagnostics`] (which the editor has no
    /// event to learn about, so it does refresh).
    pub(crate) async fn clear_host(&self, host: &Url) {
        self.aggregator.evict_host(host);
        // The clearing republish needs no gate preparation: `republish` bypasses
        // the quiet window for a closed host (the document is already removed by
        // `did_close` when this runs). Deliberately do NOT forget the wire-gate
        // state before it — the `dirty` marker of a still-withheld send is what
        // forces the clearing publish past the unchanged-skip when the withheld
        // set was itself the empty set (all contributors cleared just before the
        // close; the eviction then merges `[]` against a recorded `[]`, and
        // without `dirty` the clearing publish would be skipped while the
        // trailing task dies on its closed-document guard — pinning the closed
        // buffer's stale diagnostics in the editor forever).
        self.republish(host).await;
        // The host is closed: forget its last-published set so the entry does not
        // linger and a later re-open publishes afresh (#422). Done after the
        // clear-republish above so that publish still sees the prior set.
        self.aggregator.forget_published(host);
        // Likewise forget its coverage versions (#497) — a closed doc can't be
        // pulled, so it must not keep the workspace dirty; a re-open starts fresh at
        // 0. (`clear_host` is editor-originated, so its republish doesn't bump
        // `current`; this just drops any prior push-origin coverage state.)
        self.aggregator.forget_coverage(host);
        // And any degraded-pull debt — a closed doc owes no recovery refresh.
        self.aggregator.forget_degraded_pull(host);
        // And any wire-gate state left by earlier open-host publishes. The
        // clearing republish above bypasses the gate because the host is closed.
        self.aggregator.forget_wire_gate(host);
        // didClose is off the hot path: reclaim republish-lock entries whose lock
        // now has no live holder — this host's, once the clear-republish above
        // released it, plus any earlier-closed hosts that have since drained (#466).
        self.aggregator.reclaim_republish_locks();
    }

    /// Merge the host's cached slots and publish the cumulative result. Region
    /// slots are transformed against the host document's *current* injection
    /// offsets; an empty merge clears the editor's diagnostics for the host.
    /// For a pull-capable client that has been observed pulling this host, the
    /// wire send may lag: the quiet window can withhold it into the trailing
    /// flush, and the config seal can skip it entirely — see the gates below.
    ///
    /// Returns [`RepublishOutcome::Changed`] when the merged set changed and
    /// was recorded (the wire send may still be withheld or sealed),
    /// [`RepublishOutcome::Unchanged`] when the merge produced nothing new,
    /// and [`RepublishOutcome::Deferred`] when region geometry was unknown
    /// mid-reparse (nothing merged or recorded; the reparse loop retries).
    /// Push-origin callers (`publish_recorded_hosts`,
    /// [`Self::evict_connection_diagnostics`]) nudge pull-mode clients with
    /// [`Self::request_pull_diagnostic_refresh`] on `Changed` OR `Deferred` —
    /// see [`RepublishOutcome::Deferred`] for why the deferral still nudges.
    pub(crate) async fn republish(&self, host: &Url) -> RepublishOutcome {
        self.republish_with_wire_activity(host, true).await
    }

    /// [`Self::republish`] for a push-origin caller: whether pull-mode clients
    /// need the refresh nudge — the published set changed (or is deferred), or
    /// one of the `changed` push slots is hidden from the publish yet admitted
    /// by the client-pull fold (the surfaces' `priorities` keys can diverge,
    /// #916), which changes only what the editor's next pull returns.
    async fn republish_pushed(&self, host: &Url, changed: &[PushSlot]) -> bool {
        let mut pushed = PushedChanges::new(changed);
        let outcome = self.republish_core(host, true, &mut pushed).await;
        outcome.nudges_pull_clients() || pushed.pull_only_change
    }

    async fn republish_with_wire_activity(
        &self,
        host: &Url,
        wire_activity: bool,
    ) -> RepublishOutcome {
        self.republish_core(host, wire_activity, &mut PushedChanges::new(&[]))
            .await
    }

    async fn republish_core(
        &self,
        host: &Url,
        wire_activity: bool,
        pushed: &mut PushedChanges<'_>,
    ) -> RepublishOutcome {
        // Serialize the whole snapshot→merge→publish so concurrent republishes
        // (region push vs host-event pull) emit in order and a stale snapshot can
        // never publish after a fresh one (push-propagation-diagnostic-forwarding).
        //
        // The lock is held across the editor `publish_diagnostics` await below
        // because the ordering guarantee requires it (releasing before the send
        // would let two publishes reorder on the wire). The lock is **per host**
        // (#426), so a slow editor publish for one host stalls only that host's
        // republishes, not every host's; different hosts proceed concurrently.
        // publish_diagnostics is a fire-and-forget notification, so the stall window
        // is the client's outbound-channel send, not a round-trip.
        let _guard = self.aggregator.lock_republish(host).await;

        let (mut snapshot, cache_revision) = self.aggregator.snapshot_with_revision(host);
        // One settings snapshot gates every push slot of this publish, so a
        // configuration swap mid-republish cannot gate the host slots on the
        // old allowlists and the region slots on the new ones.
        let settings = self.settings_manager.load_settings();
        // Drop Host push slots whose server is no longer a configured `_self` host
        // server for the document's current language — so a host server's pushed
        // diagnostics don't linger in the editor after the user disables `_self`
        // (or unconfigures the server) via `workspace/didChangeConfiguration`. The
        // slots stay cached (cleared on `didClose`); they're just filtered out of
        // this publish. Region slots get the same treatment once their injection
        // languages are known (`filter_excluded_region_slots`, below).
        self.filter_stale_host_slots(host, &settings, &mut snapshot, pushed);
        // Drop a pull-driven server's push slots when the host-event pull blob
        // (`PullLayer`) is present: that server already contributes via the
        // pull, so keeping its spontaneous push too would double-count it
        // (#425). The cache keeps the slot; only this publish snapshot is
        // filtered.
        self.filter_pull_driven_push_slots(&mut snapshot).await;
        // Recompute injection offsets only when there are region push slots to
        // transform. A PullLayer-only snapshot (the common pull-driven case) needs
        // none, so skip the whole-document injection resolution — and shorten the
        // time this host's republish lock is held. The predicate IS
        // `DiagnosticAggregator::has_region_slots`'s (the shared
        // `has_live_region_slots`): the geometry-unknown deferral below relies
        // on the reparse loop's post-parse republish, which is gated on
        // exactly that check.
        let needs_geometry = crate::lsp::diagnostic_cache::has_live_region_slots(&snapshot);
        let region_offsets = if needs_geometry {
            match self.current_region_geometry(host) {
                Some(geometry) => {
                    // Only now is each region's injection language known: gate
                    // the region pushes on the allowlist before the merge.
                    self.filter_excluded_region_slots(&settings, &mut snapshot, &geometry, pushed);
                    (geometry.offsets, geometry.regions)
                }
                // The document is open but has no parse snapshot: `did_change`
                // cleared the tree and the off-ingress reparse hasn't landed yet,
                // so the regions' current offsets are UNKNOWN — not gone. Merging
                // now would silently drop every region push slot and publish a
                // set missing whole servers, which the post-parse republish then
                // reverts: on a diagnostics-heavy host that flapped the editor
                // between the full and the region-less set on every edit cycle
                // (~2 × ~1 MB publishes per keystroke settle, plus visible
                // flicker for push-mode clients). Defer instead: publish nothing,
                // record nothing. The reparse loop re-runs `republish` after the
                // parse lands whenever non-empty region slots remain
                // (`has_region_slots` — the same predicate as `needs_geometry`),
                // and the pass's debounced pull re-feeds and republishes too.
                // Caveats, accepted: a parse give-up (timeout / parser gone)
                // leaves the tree absent, so both retries stay deferred until
                // the next edit (main published a region-LESS set there — worse);
                // and an edit that evicts the very slots that forced this defer
                // hands coverage to the debounced pull alone. Push-origin
                // delivery does not depend on the retry: `Deferred` nudges
                // pull-mode clients at defer time (see `RepublishOutcome`).
                None => {
                    log::debug!(
                        target: LOG_TARGET,
                        "defer republish for {host}: tree pending, region geometry unknown"
                    );
                    // A deferral with a parse snapshot present is the
                    // language still publishing or a reload in progress, not
                    // a pending tree — and no reparse follows the install of
                    // an injected language. Retry once it settles;
                    // a document whose language stays unsettled (a load that
                    // failed for good) ends the retry at its deadline.
                    let lifetime = self.documents.get(host).and_then(|doc| {
                        doc.snapshot()?;
                        Some(doc.incarnation())
                    });
                    if let Some(lifetime) = lifetime {
                        self.retry_republish_when_settled(host, lifetime);
                    }
                    return RepublishOutcome::Deferred;
                }
            }
        } else {
            // No live region slot, so no geometry to learn a changed region
            // slot's language from — only an emptied one can be left here (a
            // server clearing its push). Whether the publish hides it is
            // unknown, so nudge: a clear follows a non-empty push, so this is
            // at most one nudge per clear.
            if pushed.slots.iter().any(|(source, server)| {
                matches!(source, DiagnosticSource::Region(_))
                    && snapshot
                        .get(source)
                        .is_some_and(|servers| servers.contains_key(server))
            }) {
                pushed.pull_only_change = true;
            }
            (HashMap::new(), None)
        };
        let (region_offsets, regions) = region_offsets;
        // A slot's coordinates follow the text its connection held when it
        // pushed (see `BridgeCoordinator::place_held`) — through the region's
        // offset alone while nothing was ever prepared.
        let diagnostics = merge_cached_diagnostics(
            host,
            snapshot,
            &region_offsets,
            self.bridge
                .push_placement(host, regions.as_deref().map_or(&[], Vec::as_slice)),
        );

        let lsp_uri = match crate::lsp::lsp_impl::url_to_uri(host) {
            Ok(uri) => uri,
            Err(e) => {
                log::warn!(target: LOG_TARGET, "skip publish, bad host URI {host}: {e}");
                return RepublishOutcome::Unchanged;
            }
        };

        // Suppress a republish that would re-send the exact set the editor already
        // has — a redundant publishDiagnostics is needless flicker/noise (#422).
        // Done under the per-host republish lock (held above), so the compare-and-set
        // is serialized with other republishes for this host. A withheld wire
        // send (`wire_gate_is_dirty`) still proceeds: the recorded set is ahead
        // of what actually reached the editor, so the trailing republish must
        // send even though its own merge compares unchanged.
        let changed = match self.aggregator.published_set_changed_current_revision(
            host,
            &diagnostics,
            cache_revision,
        ) {
            // A newer cache writer owns the wire handoff, but it may be an
            // editor-originated pull-layer update whose caller deliberately
            // does not nudge pull clients. Preserve this caller's
            // push-origin refresh responsibility conservatively.
            None => {
                self.schedule_stale_wire_retry(host);
                return RepublishOutcome::Deferred;
            }
            Some(true) => {
                // A validated record settles any pending nudge-less mutation
                // the compared revision covers — whichever republish consumes
                // the revision (the writer's own, the stale-wire retry, a
                // concurrent push republish) performs the settle, so no
                // writer preemption window can lose it. Changed converts the
                // mark into the confirmed pull-view lag…
                self.aggregator
                    .settle_pending_pull_view_lag(host, cache_revision, true);
                RepublishOutcome::Changed
            }
            Some(false) => {
                // …and Unchanged drops it: the covered mutation demonstrably
                // left the merged set alone, so no nudge is owed for it.
                self.aggregator
                    .settle_pending_pull_view_lag(host, cache_revision, false);
                RepublishOutcome::Unchanged
            }
        };
        if changed == RepublishOutcome::Unchanged && !self.aggregator.wire_gate_is_dirty(host) {
            log::debug!(
                target: LOG_TARGET,
                "skip republish for {host}: merged set unchanged ({} diagnostics)",
                diagnostics.len()
            );
            return RepublishOutcome::Unchanged;
        }

        // The cross-layer gate for `textDocument/publishDiagnostics` doubles as a
        // WIRE SEAL when it resolves to no layers at all: a pull-first editor
        // setup can stop the proactive publishes entirely via existing config.
        // On a diagnostics-heavy host they dominated the editor pipe (measured:
        // 51 publishes × ~1 MB in a 44 s typing burst, 68% of all server→client
        // bytes — head-of-line blocking every other response) while a pulling
        // editor ignores them or renders them as a duplicate namespace. The
        // merge above still ran and recorded the set: change detection keeps
        // driving the push-origin coverage bump and
        // `workspace/diagnostic/refresh`, which IS the sealed setup's delivery
        // signal (refresh → client re-pull). The wire-gate state is dropped —
        // there is no wire under the seal, so nothing can be owed to it (a
        // stale `dirty` from before a mid-session seal would otherwise linger).
        if self.publish_sealed(host) {
            self.aggregator.forget_wire_gate(host);
            log::debug!(
                target: LOG_TARGET,
                "seal: skipping publish of {} merged diagnostics for {} \
                 (layers.aggregation publishDiagnostics resolves to no layers)",
                diagnostics.len(),
                host
            );
            return changed;
        }

        // A republish for a CLOSED host bypasses the quiet window and never
        // touches gate state. This is (or races) `didClose`'s clearing publish,
        // and both halves matter: a *deferred* clearing publish would be
        // dropped by the trailing task's closed-document guard, pinning the
        // closed buffer's last diagnostics in the editor forever; and a racing
        // in-flight republish that *stamped* fresh gate state here (after
        // `clear_host`'s forget, which does not hold the republish lock) would
        // be exactly what defers that clearing publish. Both republishes are
        // serialized on the per-host lock, so the clearing (empty) publish
        // always lands last. (This ungated send shares the pre-existing
        // record-before-send hazard: an abort landing exactly at the send
        // below loses it — same class as main, bounded to closed-host races.)
        if self.documents.get(host).is_none() {
            log::debug!(
                target: LOG_TARGET,
                "publishing {} merged diagnostics for closed host {} (quiet window bypassed)",
                diagnostics.len(),
                host
            );
            self.client
                .publish_diagnostics(lsp_uri, diagnostics, None)
                .await;
            return changed;
        }

        // The logical recorded set may change inside a burst and then revert
        // to the set already on the wire (A -> pending B -> A). In that case
        // there is no wire work left: settle the dirty debt so the parked
        // trailing task does not emit duplicate A.
        match self.aggregator.settle_wire_reversion_current_revision(
            host,
            &diagnostics,
            cache_revision,
        ) {
            None => {
                self.schedule_stale_wire_retry(host);
                return changed;
            }
            Some(true) => return changed,
            Some(false) => {}
        }

        // Coalesce the wire sends per host (debounce plus max-wait): a burst of
        // set-changing feeds — spontaneous pushes, the pull-layer completion,
        // the post-parse geometry re-merge, each ~1 MB on a diagnostics-heavy
        // host — collapses until the next deadline, re-merged from
        // the LATEST cache by the trailing republish. An isolated change sends
        // immediately. Deferral withholds only the wire: the set was already
        // recorded above, so the return value (and with it the push-origin
        // coverage bump + refresh nudge) is unaffected.
        let timing = self
            .settings_manager
            .load_settings()
            .features
            .text_document_publish_diagnostics;
        match self.aggregator.wire_debounce_admit_current_revision(
            host,
            std::time::Duration::from_millis(timing.debounce_ms),
            std::time::Duration::from_millis(timing.max_wait_ms),
            wire_activity && changed == RepublishOutcome::Changed,
            cache_revision,
        ) {
            crate::lsp::diagnostic_cache::WireAdmit::RetryLatest => {
                self.schedule_stale_wire_retry(host);
                return changed;
            }
            crate::lsp::diagnostic_cache::WireAdmit::SendNow => {
                log::debug!(
                    target: LOG_TARGET,
                    "publishing {} merged diagnostics for {}",
                    diagnostics.len(),
                    host
                );
                self.client
                    .publish_diagnostics(lsp_uri, diagnostics, None)
                    .await;
                // Stamp the send only AFTER it completed: this republish can run
                // inside an abortable task (the synthetic pull is aborted on
                // supersession), and an abort landing at the send await must not
                // leave gate state claiming a send that never happened — that
                // would both defer the next change and consume a withheld
                // `dirty` debt. Same lock hold as the admit, so the pair is
                // atomic per host.
                if !self
                    .aggregator
                    .wire_gate_commit_send_current_revision(host, cache_revision)
                {
                    self.schedule_stale_wire_retry(host);
                }
            }
            crate::lsp::diagnostic_cache::WireAdmit::Defer {
                schedule_trailing,
                remaining,
                cancellation,
            } => {
                log::debug!(
                    target: LOG_TARGET,
                    "withholding publish of {} merged diagnostics for {} ({}ms until debounce/max-wait deadline)",
                    diagnostics.len(),
                    host,
                    remaining.as_millis()
                );
                if schedule_trailing {
                    self.spawn_trailing_wire_publish(host.clone(), remaining, cancellation);
                }
            }
        }
        changed
    }

    fn schedule_stale_wire_retry(&self, host: &Url) {
        let timing = self
            .settings_manager
            .load_settings()
            .features
            .text_document_publish_diagnostics;
        if let Some((remaining, cancellation)) = self.aggregator.wire_gate_schedule_latest(
            host,
            std::time::Duration::from_millis(timing.debounce_ms),
            std::time::Duration::from_millis(timing.max_wait_ms),
        ) {
            self.spawn_trailing_wire_publish(host.clone(), remaining, cancellation);
        }
    }

    /// Re-run [`Self::republish`] for `host` at the next debounce/max-wait deadline,
    /// sending the (re-merged, latest) withheld set to the wire. At most one
    /// task is parked per host at a time ([`WireAdmit::Defer`]'s
    /// `schedule_trailing`). Clears the gate's `pending` marker *before*
    /// re-running, so a defer racing the re-run schedules a fresh task rather
    /// than being absorbed by one that already woke — and BAILS when the gate
    /// entry is gone (`didClose` or the seal forgot it while this task was
    /// parked): the debt was cancelled. (A stale task waking against a
    /// reopened incarnation's fresh entry is instead kept safe by the
    /// defer-reschedule design — see `wire_gate_take_pending`.)
    ///
    /// Shutdown races the timer against the shared cancellation token, forgets
    /// this host's gate state, and exits without a wire send.
    ///
    /// [`WireAdmit::Defer`]: crate::lsp::diagnostic_cache::WireAdmit::Defer
    fn spawn_trailing_wire_publish(
        &self,
        host: Url,
        remaining: std::time::Duration,
        cancellation: tokio_util::sync::CancellationToken,
    ) {
        let publisher = self.clone();
        // Anchor before spawning: under load the task's first poll may lag,
        // which must not stretch the admitted deadline.
        let mut deadline = tokio::time::Instant::now() + remaining;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = publisher.shutdown.cancelled() => {
                        publisher.aggregator.forget_wire_gate(&host);
                        return;
                    }
                    _ = cancellation.cancelled() => return,
                    _ = tokio::time::sleep_until(deadline) => {}
                }
                match publisher.aggregator.wire_gate_trailing_wake(&host) {
                    crate::lsp::diagnostic_cache::WireTrailingWake::Gone => return,
                    crate::lsp::diagnostic_cache::WireTrailingWake::Wait(next) => {
                        // Later activity moved the quiet deadline. Resleep
                        // without rebuilding the diagnostic set.
                        deadline = tokio::time::Instant::now() + next;
                    }
                    crate::lsp::diagnostic_cache::WireTrailingWake::Ready => break,
                }
            }
            // Belt to the bail above: a host closed while this task was parked
            // (but not yet forgotten) is `clear_host`'s to finish — its
            // clearing republish bypasses the gate and lands last on the
            // per-host lock.
            if publisher.documents.get(&host).is_none() {
                return;
            }
            publisher.republish_with_wire_activity(&host, false).await;
        });
    }

    /// Whether the editor-facing `publishDiagnostics` wire sends are sealed for
    /// `host` by config: the cross-layer gate for
    /// `textDocument/publishDiagnostics` resolves to an **empty** priorities
    /// list (`layers.aggregation."textDocument/publishDiagnostics".priorities =
    /// []` on the host's language or the `_` wildcard).
    ///
    /// The seal is deliberately **binary** (all layers gated off), not
    /// per-layer: a partially gated list still publishes the full merge, and
    /// per-layer selection keeps applying to the debounced pull feed
    /// (`coordinator/diagnostic.rs`) as before — filtering the wire set by
    /// layer would diverge it from the change-detection set that drives the
    /// refresh nudging. Fails open (not sealed) when the document is gone or
    /// its language is undetectable, so a `didClose` clearing publish still
    /// goes out.
    fn publish_sealed(&self, host: &Url) -> bool {
        self.open_document_language(host)
            .is_some_and(|language_name| {
                crate::lsp::lsp_impl::bridge_context::resolve_layer_config_from_settings(
                    &self.settings_manager.load_settings(),
                    &language_name,
                    "textDocument/publishDiagnostics",
                )
                .priorities
                .is_empty()
            })
    }

    /// Ask pull-mode clients to re-pull diagnostics (`workspace/diagnostic/refresh`)
    /// after a change the editor has no event to learn about — a **spontaneous
    /// downstream push**, a **crash-driven eviction**, or a **downstream server's
    /// own refresh request** forwarded upstream — moved (or invalidated) the set.
    ///
    /// kakehashi advertises `diagnosticProvider`, so a pull-mode editor (e.g.
    /// Neovim) displays the diagnostics it *pulled* and ignores our
    /// `publishDiagnostics`. A push-only `_self` host server (e.g. panache)
    /// analyzes the latest text **asynchronously**, lands its push after the
    /// editor's last pull, and updates our cache — but the editor never re-pulls,
    /// so its displayed (pull-namespace) diagnostics rot until the next
    /// edit-triggered pull (the "stays stale until you edit another line"
    /// symptom). This refresh closes that gap: it tells the client to re-pull,
    /// which returns the now-current merged set.
    ///
    /// Emitted **off** the per-host republish lock and **only** from the origins
    /// the editor can't learn about on its own — the push-origin paths
    /// ([`Self::publish_host_push`], [`Self::publish_region_push`]), the
    /// crash-driven eviction ([`Self::evict_connection_diagnostics`]), the
    /// upstream forwarding loop relaying a downstream server's own
    /// `workspace/diagnostic/refresh` (`deliver_upstream_notification`), and the
    /// reparse loop's post-parse backstop (and the pull-side TOCTOU guard) as
    /// **degraded-pull recovery** — a pull that raced the parse was answered
    /// without the region fold; the per-host debt keys the call, and it is
    /// FORCED past the coverage gate because the debt proves the client holds
    /// a non-covering answer the version-based gate cannot see (an edit-race
    /// degradation leaves `served == current`) — never from the pull-origin republish
    /// ([`Self::publish_pull_layer`]) nor the editor-originated eviction paths
    /// ([`Self::clear_pull_layer`], [`Self::clear_host`]): those carry no *new*
    /// result the editor is unaware of — a pull-origin set is already the
    /// answer to a pull the editor made, and an ordinary edit-origin re-merge
    /// is covered by the editor's own `didChange` re-pull — so a refresh there
    /// would be redundant. (No tight loop forms: a
    /// refresh-induced pull is answered inline by `diagnostic_impl`, which
    /// never republishes; the one pull-side refresh — the degraded-pull TOCTOU
    /// guard — consumes its debt on firing and the induced re-pull sees ready
    /// geometry and answers covering, so it begets at most one round; the indirect
    /// push→refresh→re-pull→downstream-re-push→here path is bounded by
    /// `published_set_changed`, converging once the re-pushed set stabilizes;
    /// and the forwarded-refresh path — where the induced re-pull's downstream
    /// fan-out makes servers like tsgo emit ANOTHER refresh, un-bounded by any
    /// set comparison — has its editor leg starved by
    /// `complete_forwarded_refresh_cycle` dropping the nudge when its covering
    /// prefetch changed nothing after a covering editor pull; the prefetch leg
    /// persists at debounce cadence, and a config whose prefetch can never
    /// vouch keeps the forward — see that method's scope note.)
    ///
    /// **Spawned, not awaited:** `workspace/diagnostic/refresh` is a request whose
    /// future resolves only when the editor answers, so awaiting it inline would
    /// block the push path on the client round-trip (and never resolve in a test
    /// that doesn't answer). Detaching it keeps the push path non-blocking and
    /// avoids the upstream-notification loop's inline-await head-of-line block.
    ///
    /// **Single-flight (#497):** `workspace/diagnostic/refresh` is param-less and
    /// workspace-wide, so concurrent refreshes are redundant. A burst of
    /// set-changing pushes would otherwise spawn one detached refresh request each —
    /// every one an un-acked tower-lsp pending-request entry. The aggregator's
    /// guard ([`DiagnosticAggregator::try_begin_refresh`]) collapses the burst: at
    /// most one refresh is in flight (awaiting the editor's ack); requests during
    /// that window set `pending`, and the spawned task loops to fire exactly one
    /// more on completion ([`DiagnosticAggregator::finish_refresh`]). The trailing
    /// refresh still guarantees the editor re-pulls after the last change.
    ///
    /// Gated on the client advertising `workspace.diagnostics.refreshSupport`: a
    /// client that supports pull but not refresh would silently ignore the request,
    /// leaking a tower-lsp pending-request entry plus a parked task — the same gate
    /// the `semantic_tokens_refresh` path uses.
    pub(crate) fn request_pull_diagnostic_refresh(&self, forced: bool) {
        self.request_pull_diagnostic_refresh_inner(forced, true);
    }

    fn request_pull_diagnostic_refresh_inner(&self, forced: bool, record_request: bool) -> bool {
        if self.shutdown.is_cancelled() || !self.diagnostic_refresh_supported() {
            return false;
        }
        // Count the ask before the gates so `requested - sent` measures total
        // debounce/single-flight/coverage savings (#533, #789).
        if record_request {
            self.aggregator.record_refresh_requested();
        }
        // Coalesce against any in-flight refresh and apply the coverage gate (#497):
        // `false` here means either one is already outstanding (recorded as `pending`,
        // so the outstanding task's loop fires the trailing) or — for a non-`forced`
        // request — nothing is dirty (the editor already has the current set). A
        // `forced` request bypasses the coverage gate: the downstream-forwarded
        // refresh (#521) and the degraded-pull recovery (whose per-host debt
        // proves a non-covering answer no coverage version represents).
        if !self.aggregator.try_begin_refresh(forced) {
            return forced;
        }
        let client = self.client.clone();
        let aggregator = Arc::clone(&self.aggregator);
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            loop {
                // `workspace_diagnostic_refresh()` resolves when the editor answers
                // the request. A conformant client always answers (the transport is
                // reliable), so this resolves and `finish_refresh` runs. The lone
                // wedge is a live client that advertises `refreshSupport`, receives
                // the request, and never answers (a protocol violation, or a client
                // bug): the await never resolves, `in_flight` stays set, and further
                // refreshes coalesce into a `pending` that never fires. That is
                // accepted degradation — such a client ignores refreshes anyway, so
                // suppressing further (useless) ones is harmless. We deliberately do
                // **not** wrap this in `tokio::time::timeout`: dropping the request
                // future strands tower-lsp's pending-request entry (it is reaped only
                // on a matching response or socket close, never on receiver-drop), so
                // re-firing on timeout would accumulate one stranded entry per change
                // — the very leak this single-flight exists to bound.
                //
                // Panic-safety: the one panic this task can hit is tower-lsp's
                // shutdown-time `expect("sender already dropped")` in the response
                // await — reachable only when the whole pending-request map drops
                // with the `ClientSocket` at teardown (a real response always *sends*
                // on the waiter, never drops it). At shutdown the stuck `in_flight`
                // is moot (the aggregator is being dropped) and tokio isolates the
                // panicking task, so no `catch_unwind` is warranted. TRIPWIRE: if a
                // future change adds a *pre-shutdown* panic source to this task,
                // revisit — it would wedge the guard (and a drop-guard "fix" would
                // reopen the `finish_refresh` lost-wakeup, so clear it atomically).
                // Admission can race shutdown before this detached task first runs.
                // Do not start a request once cancellation is observable, and clear
                // the single-flight claim that admission already took.
                if shutdown.is_cancelled() {
                    aggregator.cancel_refresh_flight();
                    break;
                }
                // Count each wire send, including trailing fires (#533).
                aggregator.record_refresh_sent();
                if let Err(e) = client.workspace_diagnostic_refresh().await {
                    log::debug!(
                        target: LOG_TARGET,
                        "workspace/diagnostic/refresh failed: {e}"
                    );
                }
                // Fire exactly one more iff a refresh was requested while this one
                // was in flight; otherwise the guard is now clear and we stop.
                if shutdown.is_cancelled() {
                    aggregator.cancel_refresh_flight();
                    break;
                }
                if !aggregator.finish_refresh() {
                    break;
                }
            }
        });
        true
    }

    /// Recover a pull that read unsettled queries even when the reload does
    /// not reparse this host (notably another language's auto-install).
    /// One waiter per lifetime, cancelled on close or shutdown.
    pub(crate) fn retry_degraded_pull_after_reload(&self, host: &Url, lifetime: u64) {
        let Some(claim) = self
            .settle_retry_waiters
            .claim("degraded-pull", host, Some(lifetime))
        else {
            return;
        };
        let Some(mut snapshots) = self.documents.subscribe_snapshots(host) else {
            return;
        };
        let this = self.clone();
        let host = host.clone();
        tokio::spawn(async move {
            let lifetime_ended = async {
                loop {
                    if snapshots.borrow_and_update().current_incarnation != lifetime {
                        return;
                    }
                    if snapshots.changed().await.is_err() {
                        return;
                    }
                }
            };
            let recovery = async {
                let _reload = crate::lsp::lsp_impl::lock_settings_reload().await;
                // Release the waiter before the reload lock: a new reload must
                // be able to claim its own recovery after this one completes.
                let _claim = claim;
                if this.documents.get(&host).map(|doc| doc.incarnation()) != Some(lifetime) {
                    return;
                }
                let Some(language) = this.settled_snapshot_language(&host) else {
                    return; // A pending parse owns recovery instead.
                };
                // A settings reload invalidates dynamically discovered parser
                // registrations. Keep the reload lock through publication and
                // geometry validation, as the install path does, so another
                // reload cannot unpublish the parser between loading it and
                // consuming recovery debt.
                if !this.language.has_parser_available(&language) {
                    let _ = this.language.ensure_language_loaded_async(&language).await;
                }
                if this.documents.get(&host).map(|doc| doc.incarnation()) == Some(lifetime)
                    && this.current_region_geometry(&host).is_some()
                    && this.aggregator.take_degraded_pull(&host)
                {
                    this.request_pull_diagnostic_refresh(true);
                }
            };
            tokio::select! {
                _ = this.shutdown.cancelled() => {}
                _ = lifetime_ended => {}
                // A timeout would strand debt after a slow non-reparsing reload.
                _ = recovery => {}
            }
        });
    }

    /// Re-run `republish` for `host` once no reload is in progress, bounded:
    /// the deferral otherwise relies on the reparse loop, which the install
    /// of an injected language never triggers for the host.
    ///
    /// Bound to the document lifetime that deferred: a close and reopen at
    /// the same URI gets its own waiter, and this one exits when its
    /// lifetime is gone. The language is re-read on every poll, so a
    /// re-detection under the same lifetime is followed too.
    fn retry_republish_when_settled(&self, host: &Url, lifetime: u64) {
        const REPUBLISH_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
        const REPUBLISH_RETRY_POLL: std::time::Duration = std::time::Duration::from_millis(50);
        // One waiter per host: every deferral of the same window would
        // otherwise spawn its own poller, and all of them would then
        // serialize through the host's republish lock once settled.
        let Some(claim) = self
            .settle_retry_waiters
            .claim("republish", host, Some(lifetime))
        else {
            return;
        };
        let this = self.clone();
        let host = host.clone();
        tokio::spawn(async move {
            let claim = claim;
            let deadline = tokio::time::Instant::now() + REPUBLISH_RETRY_BUDGET;
            loop {
                tokio::select! {
                    _ = this.shutdown.cancelled() => return,
                    _ = tokio::time::sleep(REPUBLISH_RETRY_POLL) => {}
                }
                // The lifetime that deferred must still be current, and the
                // language is whatever the settled parse names NOW.
                let current = this.documents.get(&host).map(|doc| doc.incarnation());
                if current != Some(lifetime) {
                    return;
                }
                let Some(host_language) = this.settled_host_language(&host) else {
                    return;
                };
                let reloading = this
                    .parser_pool
                    .lock()
                    .recover_poison("DiagnosticPublisher::retry_republish_when_settled")
                    .reload_in_progress();
                // A host parser discovered from `searchPaths` loses its
                // registration to a settings reload and is only re-published
                // on request; ask for it, or the wait would only expire.
                if !reloading && !this.language.has_parser_available(&host_language) {
                    let _ = this
                        .language
                        .ensure_language_loaded_async(&host_language)
                        .await;
                }
                if !reloading && this.language.has_parser_available(&host_language) {
                    log::debug!(
                        target: LOG_TARGET,
                        "retry republish for {host}: reload settled"
                    );
                    // Release the slot BEFORE republishing: a reload
                    // starting right now makes it defer again, and that
                    // deferral must be able to claim the slot this waiter held.
                    drop(claim);
                    let _ = this.republish(&host).await;
                    return;
                }
                if tokio::time::Instant::now() >= deadline {
                    return;
                }
            }
        });
    }

    /// The host's language as the settled parse names it (a current snapshot
    /// with a tree; a reload that re-detects the document publishes the new
    /// language there only), else the id the document was opened under.
    /// Shared by the geometry computation and the deferral retry, so the
    /// retry waits for — and re-publishes — the language the geometry will
    /// use, not a removed one.
    fn settled_host_language(&self, host: &Url) -> Option<String> {
        self.settled_snapshot_language(host).or_else(|| {
            self.documents
                .get(host)
                .and_then(|doc| doc.language_id().map(str::to_string))
        })
    }

    /// The language of the current snapshot when it carries a tree. One
    /// store lookup, released on return.
    fn settled_snapshot_language(&self, host: &Url) -> Option<String> {
        self.documents.latest_snapshot(host).and_then(|view| {
            view.slot.snapshot.as_ref().and_then(|current| {
                (current.parsed_version == view.content_version && current.tree.is_some())
                    .then(|| current.language.clone())
                    .flatten()
            })
        })
    }

    /// Map each currently-resolvable injection region of the host document to its
    /// offset, recomputed from the live document so region push slots re-anchor
    /// after edits above them.
    ///
    /// `None` means the geometry is **unknown**: the document is open but has no
    /// parse snapshot (`did_change` cleared the tree; the off-ingress reparse
    /// hasn't landed) — the caller must defer publishing rather than treat the
    /// regions as gone. `Some(empty)` means there legitimately are no regions to
    /// anchor: the document is closed, or its language resolves to no injection
    /// query — stale region slots drop from the merge.
    fn current_region_geometry(&self, host: &Url) -> Option<RegionGeometry> {
        let mut geometry = RegionGeometry::default();

        // The settled parse names the language authoritatively (a reload
        // that re-detects the document publishes the new language on the
        // snapshot only); read BEFORE the document guard below, and the
        // guard is dropped before any further store lookup: a second lookup
        // under a held guard could queue behind a writer on the same shard
        // that is itself waiting for this guard.
        // Language, tree, text and lifetime from ONE current snapshot: the
        // reload reparse publishes the re-detected language on the snapshot
        // only (`Document::language_id` is recorded by the open parse alone),
        // so pairing the store's language with the snapshot's tree would run
        // the old query over the new tree and anchor region diagnostics
        // wrongly. The view is
        // an owned clone; no store guard is held across the lookups below.
        let Some(view) = self.documents.latest_snapshot(host) else {
            return Some(geometry); // closed host: nothing to anchor against
        };
        let Some(current) = view
            .slot
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.parsed_version == view.content_version)
        else {
            return None; // open but tree pending: geometry unknown, defer
        };
        let Some(tree) = current.tree.as_ref() else {
            return None; // parse without a tree: defer
        };
        let settled_language = current.language.clone();
        let stored_language = self
            .documents
            .get(host)
            .and_then(|doc| doc.language_id().map(str::to_string));
        // Trace-level detection: this runs on the republish path whenever
        // region slots are present (every keystroke settle during a typing
        // burst) — the debug variant would re-grow the per-event
        // `language_detection` log volume PR #677 moved off hot paths.
        // Then the stored id; parser-aware detection last — it answers
        // "none" (or another loaded language) while the declared language
        // is still publishing, and that is not "no regions".
        let Some(language_name) = settled_language.or(stored_language).or_else(|| {
            self.language
                .detect_language_trace(host.path(), &current.text, None, None)
        }) else {
            return Some(geometry);
        };
        // A language still publishing (queries land before the parser) has
        // unknown geometry: defer, like a pending tree. So does a settings
        // reload in progress, during which an already-visible parser keeps
        // its registration while its queries are cleared and republished. A
        // visible parser with no injection query is otherwise definitive.
        // Re-asked before every definitive answer, with the generation read
        // around the parser and query reads: a reload starting in between
        // would otherwise turn a query removed mid-swap into "no regions".
        let generation_before = self.cache.semantic_token_generation();
        let settled = || {
            let reload_in_progress = self
                .parser_pool
                .lock()
                .recover_poison("DiagnosticPublisher::current_region_geometry")
                .reload_in_progress();
            !reload_in_progress && self.cache.semantic_token_generation() == generation_before
        };
        if !settled() || !self.language.has_parser_available(&language_name) {
            return None;
        }
        let injection_query = self.language.injection_query(&language_name);
        if !settled() {
            return None;
        }
        let Some(injection_query) = injection_query else {
            // Definitive only while still settled: a reload beginning right
            // here removes queries, and "no query" would read as no regions.
            return settled().then_some(geometry);
        };

        let resolved_regions = match self
            .documents
            .current_resolved_regions(host, self.cache.semantic_token_generation())
        {
            Some(regions) => regions,
            // Overtaken by an edit: its parse republishes with its own geometry.
            None => std::sync::Arc::new(resolve_regions_at_revision(
                &self.documents,
                &self.language,
                self.bridge.node_tracker(),
                host,
                tree,
                &current.text,
                injection_query.as_ref(),
                current.incarnation,
                current.parsed_version,
            )?),
        };
        for resolved in resolved_regions.iter() {
            geometry.offsets.insert(
                resolved.region.region_id.clone(),
                RegionOffset::with_per_line_offsets(
                    resolved.region.line_range.start,
                    resolved.line_column_offsets.clone(),
                ),
            );
        }
        geometry.host_language = Some(language_name);
        // The regions are shared (`Arc`), so the per-region injection
        // languages the push gate needs cost no clones here.
        geometry.regions = Some(resolved_regions);
        // The offsets describe the captured snapshot; an edit (or reopen)
        // landing since makes them stale positions for the text the editor
        // now holds, and edits do not move the generation `settled` watches.
        // Defer instead; the pending parse's republish carries the new
        // geometry.
        let document_unchanged = self.documents.latest_snapshot(host).is_some_and(|now| {
            now.content_version == view.content_version
                && now.slot.current_incarnation == view.slot.current_incarnation
        });
        (settled() && document_unchanged).then_some(geometry)
    }

    /// Drop cached `Region` push slots from `snapshot` whose server the
    /// region's `textDocument/publishDiagnostics` `priorities` allowlist
    /// omits (#916), resolved against the CURRENT settings — so a config
    /// change that excludes a server retracts what it already pushed at the
    /// next republish (the settings reload reparses every open document, and
    /// the reparse republishes while region slots remain cached).
    ///
    /// A region the geometry no longer resolves is left alone: the merge drops
    /// it for want of an offset anyway.
    fn filter_excluded_region_slots(
        &self,
        settings: &Arc<WorkspaceSettings>,
        snapshot: &mut crate::lsp::diagnostic_cache::SourceSlots,
        geometry: &RegionGeometry,
        pushed: &mut PushedChanges<'_>,
    ) {
        use crate::lsp::lsp_impl::bridge_context::{
            RegionPushAllowlist, resolve_aggregation_config_from_settings,
        };
        let (Some(host_language), Some(regions)) = (
            geometry.host_language.as_deref(),
            geometry.regions.as_deref(),
        ) else {
            return; // no regions resolve: the merge drops every region slot
        };
        let injection_languages: HashMap<&str, &str> = regions
            .iter()
            .map(|resolved| {
                (
                    resolved.region.region_id.as_str(),
                    resolved.injection_language.as_str(),
                )
            })
            .collect();
        let mut allowlist =
            RegionPushAllowlist::new(&self.bridge, settings, host_language, PUBLISH_METHOD);
        // A changed slot this filter hides may still be folded into the pull
        // (the keys can diverge): note it for the push-origin nudge, resolving
        // the pull side only for such a slot.
        let mut pull = RegionPushAllowlist::new(&self.bridge, settings, host_language, PULL_METHOD);
        let mut push_fallback: HashMap<&str, bool> = HashMap::new();
        crate::lsp::diagnostic_cache::retain_region_push_slots(snapshot, |region_id, server| {
            let Some(&language) = injection_languages.get(region_id) else {
                return true; // stale region: the merge drops it for want of an offset
            };
            if allowlist.admits(language, server) {
                return true;
            }
            if pushed.is_unnoted_region_change(region_id, server)
                && pull.admits(language, server)
                && *push_fallback.entry(language).or_insert_with(|| {
                    resolve_aggregation_config_from_settings(
                        settings,
                        host_language,
                        language,
                        PULL_METHOD,
                    )
                    .push_fallback
                })
            {
                pushed.pull_only_change = true;
            }
            false
        });
    }

    /// Whether any of `slots` — push slots a crash eviction just removed — was
    /// hidden from the publish yet admitted by the client-pull fold.
    ///
    /// The eviction sibling of [`PushedChanges`]: the two surfaces keep
    /// separate `priorities` keys (#916), so removing such a slot leaves the
    /// published set as it was while emptying what the editor's next pull
    /// returns. The republish filters cannot notice it — the slot is already
    /// gone from the cache — so this re-resolves geometry and both allowlists
    /// for the removed slots. Consulted only after an unchanged republish on
    /// a connection exit, never on the push path.
    ///
    /// Errs toward nudging: unknown region geometry answers `true`, and
    /// neither pull-driven classification (the fold drops those servers) nor
    /// whether the host layer takes part in the pull is consulted (the nudge
    /// is coverage-gated and single-flighted; a spurious one costs one
    /// `unchanged` re-pull).
    fn pull_admits_any_unpublished(&self, host: &Url, slots: &[PushSlot]) -> bool {
        const PUBLISH: &str = PUBLISH_METHOD;
        const PULL: &str = PULL_METHOD;
        if slots.is_empty() {
            return false;
        }
        let settings = self.settings_manager.load_settings();

        if slots
            .iter()
            .any(|(source, _)| matches!(source, DiagnosticSource::Host))
            && let Some(language) = self.open_document_language(host)
            && settings
                .resolve_host_language_settings(&language)
                .is_some_and(|lang| lang.resolve_host_aggregation(PULL).push_fallback)
        {
            use crate::lsp::lsp_impl::bridge_context::PushAllowlist;
            let publish = PushAllowlist::for_host(&self.bridge, &settings, &language, PUBLISH);
            let pull = PushAllowlist::for_host(&self.bridge, &settings, &language, PULL);
            if slots.iter().any(|(source, server)| {
                matches!(source, DiagnosticSource::Host)
                    && !publish.admits(server)
                    && pull.admits(server)
            }) {
                return true;
            }
        }

        if !slots
            .iter()
            .any(|(source, _)| matches!(source, DiagnosticSource::Region(_)))
        {
            return false;
        }
        let Some(geometry) = self.current_region_geometry(host) else {
            return true; // geometry unknown: cannot tell, so nudge
        };
        let (Some(host_language), Some(regions)) = (
            geometry.host_language.as_deref(),
            geometry.regions.as_deref(),
        ) else {
            return false; // no region resolves: the fold drops every region slot
        };
        let injection_languages: HashMap<&str, &str> = regions
            .iter()
            .map(|resolved| {
                (
                    resolved.region.region_id.as_str(),
                    resolved.injection_language.as_str(),
                )
            })
            .collect();
        let mut publish = crate::lsp::lsp_impl::bridge_context::RegionPushAllowlist::new(
            &self.bridge,
            &settings,
            host_language,
            PUBLISH,
        );
        let mut pull = crate::lsp::lsp_impl::bridge_context::RegionPushAllowlist::new(
            &self.bridge,
            &settings,
            host_language,
            PULL,
        );
        let mut push_fallback: HashMap<&str, bool> = HashMap::new();
        slots.iter().any(|(source, server)| {
            let DiagnosticSource::Region(region_id) = source else {
                return false;
            };
            let Some(&language) = injection_languages.get(region_id.as_str()) else {
                return false; // a stale region: neither surface shows it
            };
            !publish.admits(language, server)
                && pull.admits(language, server)
                && *push_fallback.entry(language).or_insert_with(|| {
                    crate::lsp::lsp_impl::bridge_context::resolve_aggregation_config_from_settings(
                        &settings,
                        host_language,
                        language,
                        PULL,
                    )
                    .push_fallback
                })
        })
    }
}

/// A host's current injection geometry: each resolvable region's offset, the
/// resolved regions themselves (for their injection languages), and the host
/// language they were resolved under. Empty when there legitimately are no
/// regions (closed host, no injection query).
#[derive(Default)]
struct RegionGeometry {
    host_language: Option<String>,
    offsets: HashMap<String, RegionOffset>,
    regions: Option<Arc<Vec<crate::language::injection::ResolvedInjection>>>,
}

/// Remove `Region`/`Host` push slots whose server is in `pull_driven` when a
/// `PullLayer` blob is present in `snapshot`, dropping any source left empty.
/// The pure core of [`DiagnosticPublisher::filter_pull_driven_push_slots`],
/// split out so the dedup rule is testable without a live pool. A no-op when
/// `pull_driven` is empty or there is no `PullLayer` to double-count against.
fn retain_non_pull_driven_push_slots(
    snapshot: &mut crate::lsp::diagnostic_cache::SourceSlots,
    pull_driven: &std::collections::HashSet<String>,
) {
    if pull_driven.is_empty() || !snapshot.contains_key(&DiagnosticSource::PullLayer) {
        return;
    }
    snapshot.retain(|source, servers| {
        if matches!(source, DiagnosticSource::PullLayer) {
            return true;
        }
        servers.retain(|server, _| !pull_driven.contains(server));
        !servers.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::settings::{
        BridgeLanguageConfig, BridgeServerConfig, HOST_BRIDGE_KEY, LanguageSettings,
        LayerAggregationConfig, LayersConfig, WorkspaceSettings,
    };
    use std::collections::HashMap;
    use tower_lsp_server::LspService;
    use tower_lsp_server::ls_types::{
        ClientCapabilities, DiagnosticWorkspaceClientCapabilities, Position, Range,
        WorkspaceClientCapabilities,
    };

    fn diag(message: &str) -> Diagnostic {
        Diagnostic {
            range: Range::new(Position::new(0, 0), Position::new(0, 1)),
            message: message.to_string(),
            ..Default::default()
        }
    }

    /// Loop-breaker: a downstream `workspace/diagnostic/refresh` whose prefetch
    /// covered every open document and changed nothing must NOT nudge the
    /// editor. The editor's re-pull would answer `unchanged`, and the nudge is
    /// what closes the refresh↔pull feedback loop: pull → downstream analysis →
    /// downstream refresh → forced nudge → pull → … at ~1 Hz on a quiescent
    /// file. With no open documents the prefetch vacuously covers everything,
    /// so no send may happen.
    // Paused time: with zero open documents the whole cycle is timer-free
    // local work, so auto-advance fires only once every task (including the
    // absorbed cycle) has run to completion — the `== 0` assert below is
    // therefore ordering-deterministic, not a wall-clock race.
    #[tokio::test(start_paused = true)]
    async fn forwarded_refresh_with_covering_unchanged_prefetch_sends_nothing() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let publisher = DiagnosticPublisher::new(server);

        publisher.request_forwarded_diagnostic_refresh();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let metrics = server.diagnostics.metrics_snapshot();
        assert_eq!(metrics.refreshes_requested, 1);
        assert_eq!(
            metrics.refreshes_sent, 0,
            "an unchanged covering prefetch must not nudge the editor (refresh↔pull loop)"
        );
    }

    /// The #789 leading-edge timing pin, relocated from the deleted
    /// unconditional-send test: when the leading cycle DOES send (here via the
    /// pullFallback coverage gap), it must fire without waiting for the
    /// debounce/settle timer. The whole chain (prefetch with a gated host →
    /// Clear → republish → forced send) is timer-free local work, so under
    /// paused time it completes within bounded yields at an unmoved clock.
    #[tokio::test(start_paused = true)]
    async fn forwarded_refresh_leading_cycle_sends_before_the_settle_window() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        register_rust(server);
        let mut settings = rust_settings(true);
        let lang = settings
            .languages
            .get_mut("rust")
            .expect("rust_settings defines the rust language");
        let bridge = lang
            .bridge
            .as_mut()
            .expect("rust_settings configures the _self bridge");
        bridge
            .get_mut(HOST_BRIDGE_KEY)
            .expect("rust_settings configures the _self bridge")
            .aggregation = Some(HashMap::from([(
            "textDocument/publishDiagnostics".to_string(),
            crate::config::settings::AggregationConfig {
                pull_fallback: Some(false),
                ..Default::default()
            },
        )]));
        server.settings_manager.apply_settings(settings);

        let uri = Url::parse("file:///test/leading_edge_host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        server
            .parse_coordinator()
            .parse_document(uri.clone(), Some("rust"), None, None)
            .await;

        let publisher = DiagnosticPublisher::new(server);
        publisher.publish_pull_layer(&uri, Vec::new()).await;
        // Clear the seed's own pull-view lag so the timing below measures the
        // narrower_than_editor_pull send path, like the other divergence pins.
        server.diagnostics.clear_pull_view_lag(&uri);
        let before = tokio::time::Instant::now();
        publisher.request_forwarded_diagnostic_refresh();

        let mut yields = 0;
        while server.diagnostics.metrics_snapshot().refreshes_sent == 0 {
            yields += 1;
            assert!(
                yields < 10_000,
                "the leading send must complete without any timer advance"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(
            tokio::time::Instant::now(),
            before,
            "the leading forced send must not wait for the settle window"
        );
    }

    /// A nudge-less writer that has mutated the cache (pending mark stamped)
    /// but not yet reached its republish is a real, unconfirmed change the
    /// sweep must treat conservatively as lag: absorbing past it and letting
    /// the later republish confirm the lag nudge-lessly leaves a pull-first
    /// editor stale until another refresh. codex fresh-session #4 finding —
    /// the parked writer is simulated by mutating WITHOUT republishing.
    #[tokio::test]
    async fn pending_lag_mark_blocks_absorption_at_the_sweep() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(false));

        // An open doc keeps the sweep's URI set non-empty; with host bridging
        // off and no injection query the prefetch skips it without flags.
        let uri = Url::parse("file:///test/pending_mark_sweep.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        server
            .parse_coordinator()
            .parse_document(uri.clone(), Some("rust"), None, None)
            .await;

        // The parked writer: mutation + pending mark stamped, republish not
        // yet run (no settle, no confirmed lag).
        server
            .diagnostics
            .set_pull_layer_nudgeless(&uri, vec![diag("in-flight")]);

        let publisher = DiagnosticPublisher::new(server);
        publisher.request_forwarded_diagnostic_refresh();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while server.diagnostics.metrics_snapshot().refreshes_sent == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            server.diagnostics.metrics_snapshot().refreshes_sent,
            1,
            "an unsettled pending mark is an unconfirmed change the sweep must \
             not absorb past"
        );
    }

    /// Behavior-level pin for the mid-flight reload guards (the per-commit
    /// lineage check and the cycle-level fence): a settings reload landing
    /// while the prefetch is in flight must force the send, whichever guard
    /// catches it — deleting BOTH turns this red. The doc's side effect lock is the
    /// deterministic seam: the commit blocks on it, the reload lands, then
    /// the commit resumes and must classify itself stale.
    #[tokio::test]
    async fn settings_reload_during_the_prefetch_forces_the_send() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        let uri = Url::parse("file:///test/reload_mid_prefetch.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        server
            .parse_coordinator()
            .parse_document(uri.clone(), Some("rust"), None, None)
            .await;
        let publisher = DiagnosticPublisher::new(server);
        // Establish a recorded set and clear the seed's lag so nothing but
        // the reload guards can force the send below.
        publisher.publish_pull_layer(&uri, Vec::new()).await;
        server.diagnostics.clear_pull_view_lag(&uri);

        // Park the commit on the side effect lock, land the reload, release.
        let side_effect_lock = server.documents.side_effect_lock(&uri);
        let guard = side_effect_lock.lock().await;
        let snapshot = server
            .diagnostics
            .begin_forwarded_refresh_debounce()
            .expect("idle scheduler admits the cycle");
        let cycle = {
            let publisher = publisher.clone();
            let generation = snapshot.generation;
            tokio::spawn(
                async move { publisher.complete_forwarded_refresh_cycle(generation).await },
            )
        };
        // Let the cycle run up to the parked commit, then reload.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        server.settings_manager.apply_settings(rust_settings(true));
        drop(guard);

        assert!(cycle.await.expect("cycle task"), "the cycle must complete");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while server.diagnostics.metrics_snapshot().refreshes_sent == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            server.diagnostics.metrics_snapshot().refreshes_sent,
            1,
            "a reload landing mid-prefetch means the cycle cannot vouch for the \
             editor's (new-config) re-pull — the send must survive"
        );
        server.diagnostics.cancel_forwarded_refresh_debounce();
    }

    /// A prefetch whose surface was resolved under settings that changed
    /// mid-flight cannot vouch for the editor's re-pull (the new config can
    /// have widened the surface), and nothing re-pulls after a pure config
    /// change — the commit must be discarded as incomplete coverage. codex
    /// fresh-session finding.
    #[tokio::test]
    async fn stale_settings_prefetch_counts_as_incomplete_coverage() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        let uri = Url::parse("file:///test/stale_settings_prefetch.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let (incarnation, content_version) = {
            let doc = server.documents.get(&uri).expect("doc just inserted");
            (doc.incarnation(), doc.content_version())
        };
        let publisher = DiagnosticPublisher::new(server);
        let lineage =
            crate::lsp::lsp_impl::text_document::publish_diagnostic::DiagnosticSnapshotLineage {
                incarnation,
                content_version,
                surface: publisher.snapshot_preparer.surface_generation(),
            };
        // The mid-flight config change: any apply bumps the generation.
        server.settings_manager.apply_settings(rust_settings(true));

        let summary = publisher
            .commit_refresh_prefetch(
                &uri,
                lineage,
                server.bridge.pool().prepare_epoch(),
                PullLayerOutcome::Publish(vec![diag("old-surface")]),
            )
            .await;

        assert!(
            summary.coverage_incomplete,
            "a prefetch resolved under stale settings cannot vouch for the editor's re-pull"
        );
        assert!(
            !summary.set_changed,
            "the old-surface result must not be committed as a change"
        );
        assert!(
            server.diagnostics.snapshot(&uri).is_empty(),
            "the old-surface result must not reach the cache"
        );
    }

    /// An install may have repaired the queries a pull found its regions
    /// with. It touches neither the document nor, usually, the settings, so
    /// only the languages tell the pull from before it from the one after.
    #[tokio::test]
    async fn a_pull_from_before_an_install_gives_way_to_one_from_after_it() {
        use crate::lsp::synthetic_diagnostics::SyntheticDiagnosticTrigger;
        use futures::StreamExt;
        let (service, mut socket) = LspService::new(Kakehashi::new);
        // Unread messages could block the install.
        tokio::spawn(async move { while socket.next().await.is_some() {} });
        let server = service.inner();
        register_rust(server);
        let mut settings = rust_settings(true);
        settings.search_paths.push("/installed".to_string());
        server.settings_manager.apply_settings(settings);
        let uri = Url::parse("file:///test/pull_across_install.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        server
            .parse_coordinator()
            .parse_document(uri.clone(), Some("rust"), None, None)
            .await;
        let publisher = DiagnosticPublisher::new(server);
        let prepare = || {
            publisher
                .snapshot_preparer
                .prepare_diagnostic_snapshot(&uri)
                .expect("a parsed self-host document yields a snapshot")
                .lineage
        };
        let spawn = |lineage: DiagnosticSnapshotLineage, trigger| {
            server.synthetic_diagnostics.spawn_task_for_lineage(
                uri.clone(),
                lineage.incarnation,
                lineage.content_version,
                lineage.surface,
                trigger,
                std::future::ready(()),
            )
        };

        let before = prepare();
        assert!(spawn(before, SyntheticDiagnosticTrigger::Save));
        server
            .install_coordinator()
            .reload_language_after_install(
                "missing",
                std::path::Path::new("/installed"),
                uri.clone(),
                true,
                None,
                None,
            )
            .await;
        let after = prepare();

        assert_eq!(after.surface.settings, before.surface.settings);
        assert!(
            spawn(after, SyntheticDiagnosticTrigger::Open),
            "the pull with the installed queries must run"
        );
        assert!(
            !spawn(before, SyntheticDiagnosticTrigger::Change),
            "a late pull with the old queries must not replace it"
        );
        let summary = publisher
            .commit_refresh_prefetch(
                &uri,
                before,
                server.bridge.pool().prepare_epoch(),
                PullLayerOutcome::Publish(vec![diag("old-queries")]),
            )
            .await;
        assert!(summary.coverage_incomplete);
        assert!(server.diagnostics.snapshot(&uri).is_empty());
    }

    /// A save outranks an open at the same surface, so a save that did not
    /// know of the install would lose to the pull the install started.
    #[tokio::test]
    async fn a_save_after_an_install_replaces_the_pull_the_install_started() {
        use crate::lsp::synthetic_diagnostics::SyntheticDiagnosticTrigger;
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///test/save_after_install.rs").unwrap();
        server.cache.bump_semantic_token_generation();
        let surface = DiagnosticSnapshotPreparer::new(server).surface_generation();
        let spawn_open = || {
            server.synthetic_diagnostics.spawn_task_for_lineage(
                uri.clone(),
                1,
                1,
                surface,
                SyntheticDiagnosticTrigger::Open,
                std::future::ready(()),
            )
        };
        assert!(spawn_open());

        server
            .diagnostic_scheduler()
            .spawn_synthetic_diagnostic_task_when_current(uri.clone(), 1, 1);

        assert!(!spawn_open(), "the save must own the slot");
    }

    /// A pull answered without documents still waiting for their prepare
    /// answers owes the editor one refresh, asked once a pass synced the host
    /// with its answer in (or with none pending any more).
    #[tokio::test(start_paused = true)]
    async fn a_pull_owed_after_prepare_asks_one_refresh() {
        let pool = std::sync::Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = LspService::new(|client| {
            Kakehashi::with_cancel_forwarder(
                client,
                std::sync::Arc::clone(&pool),
                crate::lsp::CancelForwarder::new(std::sync::Arc::clone(&pool)),
            )
        });
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let scheduler = server.diagnostic_scheduler();
        let host = Url::parse("file:///test/owed_pull.md").unwrap();
        let requested = || server.diagnostics.metrics_snapshot().refreshes_requested;

        // Nothing owed: nothing asked.
        scheduler.settle_pull_debt_after_prepare(&host, true);
        assert_eq!(requested(), 0);

        // Owed while a document of the host still waits for its answer: a
        // pass without that answer asks nothing and keeps the debt.
        let target = crate::lsp::bridge::PrepareTarget {
            candidates: vec![crate::lsp::bridge::ResolvedServerConfig {
                server_name: "peer".to_string(),
                config: std::sync::Arc::new(crate::config::settings::BridgeServerConfig {
                    cmd: Some(vec!["/nonexistent/kakehashi-prepare-peer".to_string()]),
                    ..Default::default()
                }),
            }]
            .into(),
            epoch: pool.prepare_epoch(),
        };
        let pending = server.bridge.prepared_document_now(
            &target,
            crate::lsp::bridge::PrepareInput {
                host_uri: &host,
                host_language: "markdown",
                injection_language: "lua",
                region_id: "01J0000000000000000000000A",
                virtual_text: "a",
                gaps: &[],
            },
        );
        assert!(matches!(
            pending,
            crate::lsp::bridge::PrepareLookup::Pending
        ));
        server.bridge.owe_pull_after_prepare(&host, 0);
        scheduler.settle_pull_debt_after_prepare(&host, false);
        assert_eq!(requested(), 0);
        scheduler.settle_pull_debt_after_prepare(&host, true);
        assert_eq!(requested(), 1);
        // The rest on a host nothing is pending for.
        let host = Url::parse("file:///test/owed_pull_other.md").unwrap();
        let requested = || server.diagnostics.metrics_snapshot().refreshes_requested - 1;

        server.bridge.owe_pull_after_prepare(&host, 0);
        scheduler.settle_pull_debt_after_prepare(&host, true);
        assert_eq!(requested(), 1);
        // Settled: a later pass asks nothing more.
        scheduler.settle_pull_debt_after_prepare(&host, true);
        assert_eq!(requested(), 1);

        // A pass with no answer in, while none is pending any more.
        server.bridge.owe_pull_after_prepare(&host, 0);
        scheduler.settle_pull_debt_after_prepare(&host, false);
        assert_eq!(requested(), 2);
    }

    /// A prefetch pulled under a prepare epoch that moved since was pulled
    /// against the texts before: the resync after the move re-sends what the
    /// prepared regions hold, and its collection may already have committed.
    #[tokio::test]
    async fn a_prefetch_under_a_moved_prepare_epoch_counts_as_incomplete_coverage() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        let uri = Url::parse("file:///test/moved_epoch_prefetch.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let (incarnation, content_version) = {
            let doc = server.documents.get(&uri).expect("doc just inserted");
            (doc.incarnation(), doc.content_version())
        };
        let publisher = DiagnosticPublisher::new(server);
        let lineage =
            crate::lsp::lsp_impl::text_document::publish_diagnostic::DiagnosticSnapshotLineage {
                incarnation,
                content_version,
                surface: publisher.snapshot_preparer.surface_generation(),
            };

        let summary = publisher
            .commit_refresh_prefetch(
                &uri,
                lineage,
                server.bridge.pool().prepare_epoch() + 1,
                PullLayerOutcome::Publish(vec![diag("before-the-move")]),
            )
            .await;

        assert!(summary.coverage_incomplete);
        assert!(!summary.set_changed);
        assert!(server.diagnostics.snapshot(&uri).is_empty());
    }

    /// A tree-less editor pull cannot see the virt layer at all — its answer
    /// is missing everything a cached non-empty PullLayer holds — so it must
    /// be treated as DEGRADED (like the cached-Region case) rather than as a
    /// clean covering pull that clears the pull-view lag. codex fresh-session
    /// finding: with a pull-only injected server (PullLayer, no Region push
    /// slots), a pull landing in the parse gap answered empty, read as clean,
    /// cleared the lag, and the next downstream refresh was absorbed while
    /// the editor displayed the empty answer.
    #[tokio::test]
    async fn tree_less_pull_over_a_nonempty_pull_layer_does_not_clear_the_lag() {
        use std::str::FromStr;
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        // Host bridging OFF: with a `_self` server configured, its failing
        // fan-out would already count as a request error and keep the lag for
        // the wrong reason — the hole under test is the VIRT layer being
        // invisible to a tree-less pull while the cached PullLayer holds it.
        server.settings_manager.apply_settings(rust_settings(false));

        // Open WITHOUT parsing: the tree stays absent, like the didChange /
        // invalidate_parse window.
        let uri = Url::parse("file:///test/treeless_pull_layer.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );

        // A committed non-empty pull layer records the lag (first commit is
        // Changed; nothing has nudged the editor).
        let publisher = DiagnosticPublisher::new(server);
        publisher.publish_pull_layer(&uri, vec![diag("virt")]).await;
        assert!(
            server.diagnostics.has_pull_view_lag(&uri),
            "precondition: the un-nudged commit recorded the lag"
        );

        // The editor pull answers without the virt layer (no tree): it must
        // be degraded, not a covering clean pull.
        let lsp_uri = tower_lsp_server::ls_types::Uri::from_str(uri.as_str()).unwrap();
        let _ = server
            .diagnostic_impl(tower_lsp_server::ls_types::DocumentDiagnosticParams {
                text_document: tower_lsp_server::ls_types::TextDocumentIdentifier { uri: lsp_uri },
                identifier: None,
                previous_result_id: None,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await;

        assert!(
            server.diagnostics.has_pull_view_lag(&uri),
            "a tree-less answer misses the cached PullLayer content — it must \
             not clear the pull-view lag"
        );
    }

    /// The epoch-cover compensation: an intervening refresh (sent after this
    /// cycle's activity, epoch bumped) suppresses the normal send path, but
    /// its induced re-pull can have answered before this cycle's prefetch
    /// committed — a changed/lagged summary must coalesce a compensating
    /// forced nudge instead of trusting the cover. Removing the compensation
    /// branch turns the send below into silence (this test's RED).
    #[tokio::test]
    async fn forwarded_refresh_epoch_cover_is_compensated_when_the_prefetch_cannot_vouch() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        register_rust(server);
        let mut settings = rust_settings(true);
        let lang = settings
            .languages
            .get_mut("rust")
            .expect("rust_settings defines the rust language");
        let bridge = lang
            .bridge
            .as_mut()
            .expect("rust_settings configures the _self bridge");
        bridge
            .get_mut(HOST_BRIDGE_KEY)
            .expect("rust_settings configures the _self bridge")
            .aggregation = Some(HashMap::from([(
            "textDocument/publishDiagnostics".to_string(),
            crate::config::settings::AggregationConfig {
                pull_fallback: Some(false),
                ..Default::default()
            },
        )]));
        server.settings_manager.apply_settings(settings);

        let uri = Url::parse("file:///test/epoch_covered_host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        server
            .parse_coordinator()
            .parse_document(uri.clone(), Some("rust"), None, None)
            .await;
        let publisher = DiagnosticPublisher::new(server);
        publisher.publish_pull_layer(&uri, Vec::new()).await;
        server.diagnostics.clear_pull_view_lag(&uri);

        // Register the downstream activity, then simulate the intervening
        // refresh: a wire send AFTER the activity bumps the epoch, which is
        // exactly the state the epoch cover suppresses.
        let snapshot = server
            .diagnostics
            .begin_forwarded_refresh_debounce()
            .expect("idle scheduler admits the cycle");
        server.diagnostics.record_refresh_sent();
        assert_eq!(server.diagnostics.metrics_snapshot().refreshes_sent, 1);

        assert!(
            publisher
                .complete_forwarded_refresh_cycle(snapshot.generation)
                .await,
            "the cycle itself must complete"
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while server.diagnostics.metrics_snapshot().refreshes_sent < 2
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            server.diagnostics.metrics_snapshot().refreshes_sent,
            2,
            "a changed/lagged summary under the epoch cover must coalesce the \
             compensating forced nudge"
        );
        server.diagnostics.cancel_forwarded_refresh_debounce();
    }

    /// The absorption arm of the epoch cover: an unchanged covering prefetch
    /// keeps trusting the intervening refresh — no compensating send.
    #[tokio::test]
    async fn forwarded_refresh_epoch_cover_is_trusted_when_the_prefetch_vouches() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let publisher = DiagnosticPublisher::new(server);

        // No open documents: the prefetch vacuously covers and changes nothing.
        let snapshot = server
            .diagnostics
            .begin_forwarded_refresh_debounce()
            .expect("idle scheduler admits the cycle");
        server.diagnostics.record_refresh_sent();

        assert!(
            publisher
                .complete_forwarded_refresh_cycle(snapshot.generation)
                .await
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            server.diagnostics.metrics_snapshot().refreshes_sent,
            1,
            "an absorbed summary must keep trusting the epoch cover"
        );
        server.diagnostics.cancel_forwarded_refresh_debounce();
    }

    /// An OPEN document whose parse snapshot is transiently absent (didChange
    /// cleared the tree; parse pending or given up) must count as a coverage
    /// gap: the editor's re-pull answers it (bounded tree wait + tree-less
    /// host layer), so the prefetch cannot vouch for it. Review finding
    /// (contract regression, HIGH): the skip previously counted such a
    /// document as vacuously covered, absorbing the refresh — with
    /// `pullFallback = false` or a settings-reload `invalidate_parse` window
    /// there is no later signal, and the editor rots until the next edit.
    #[tokio::test]
    async fn forwarded_refresh_still_sends_when_an_open_document_has_no_snapshot() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        // Insert WITHOUT parsing: the document is open but has no tree, so
        // `prepare_diagnostic_snapshot` returns `None` transiently.
        let uri = Url::parse("file:///test/tree_pending_host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );

        let publisher = DiagnosticPublisher::new(server);
        publisher.request_forwarded_diagnostic_refresh();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while server.diagnostics.metrics_snapshot().refreshes_sent == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            server.diagnostics.metrics_snapshot().refreshes_sent,
            1,
            "an open document without a parse snapshot is NOT covered by the \
             prefetch — the forced send must survive"
        );
    }

    /// The publish wire SEAL (`layers.aggregation."textDocument/publishDiagnostics"
    /// .priorities = []`, #685) is a documented pull-first setup whose delivery
    /// signal IS the forwarded refresh. The seal narrows only the
    /// publishDiagnostics-keyed prefetch surface — the editor's re-pull
    /// resolves under `textDocument/diagnostic` and is unsealed — so the
    /// prefetch cannot vouch and the forced send must survive. Review finding
    /// (adversarial sweep, HIGH): absorbing here made the sealed config
    /// permanently stale.
    #[tokio::test]
    async fn forwarded_refresh_still_sends_under_the_publish_seal() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        register_rust(server);
        server
            .settings_manager
            .apply_settings(rust_settings_with_publish_seal());

        let uri = Url::parse("file:///test/sealed_host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        server
            .parse_coordinator()
            .parse_document(uri.clone(), Some("rust"), None, None)
            .await;

        let publisher = DiagnosticPublisher::new(server);
        // Seed a recorded (empty) published set first: without it the cycle's
        // very first republish compares against nothing and reports Changed,
        // which would make this test pass without exercising the divergence
        // flag at all (a first commit always nudges). The seed itself records
        // a pull-view lag (it IS an un-nudged first commit) — clear it, as a
        // covering editor pull would, so the send below can only come from
        // the narrower_than_editor_pull flag.
        publisher.publish_pull_layer(&uri, Vec::new()).await;
        server.diagnostics.clear_pull_view_lag(&uri);
        publisher.request_forwarded_diagnostic_refresh();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while server.diagnostics.metrics_snapshot().refreshes_sent == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            server.diagnostics.metrics_snapshot().refreshes_sent,
            1,
            "the seal narrows only the prefetch surface, not the editor's re-pull — \
             the forwarded refresh is the sealed setup's delivery signal and must survive"
        );
    }

    /// Per-method aggregation divergence: an empty server selection keyed ONLY
    /// under `textDocument/publishDiagnostics` empties the prefetch's fan-out
    /// while the editor's `textDocument/diagnostic` fan-out keeps its default —
    /// the prefetch surface is narrower, so the forced send must survive.
    #[tokio::test]
    async fn forwarded_refresh_still_sends_when_publish_selection_diverges() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        register_rust(server);
        let mut settings = rust_settings(true);
        let lang = settings
            .languages
            .get_mut("rust")
            .expect("rust_settings defines the rust language");
        let bridge = lang
            .bridge
            .as_mut()
            .expect("rust_settings configures the _self bridge");
        bridge
            .get_mut(HOST_BRIDGE_KEY)
            .expect("rust_settings configures the _self bridge")
            .aggregation = Some(HashMap::from([(
            "textDocument/publishDiagnostics".to_string(),
            crate::config::settings::AggregationConfig {
                priorities: Some(Vec::new()),
                ..Default::default()
            },
        )]));
        server.settings_manager.apply_settings(settings);

        let uri = Url::parse("file:///test/diverged_host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        server
            .parse_coordinator()
            .parse_document(uri.clone(), Some("rust"), None, None)
            .await;

        let publisher = DiagnosticPublisher::new(server);
        // Seed a recorded set so the cycle's republish can genuinely report
        // Unchanged, and clear the seed's own pull-view lag (see the seal
        // test above for why both steps are load-bearing).
        publisher.publish_pull_layer(&uri, Vec::new()).await;
        server.diagnostics.clear_pull_view_lag(&uri);
        publisher.request_forwarded_diagnostic_refresh();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while server.diagnostics.metrics_snapshot().refreshes_sent == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            server.diagnostics.metrics_snapshot().refreshes_sent,
            1,
            "a publishDiagnostics-only empty selection narrows the prefetch below \
             the editor's diagnostic-keyed fan-out — the forced send must survive"
        );
    }

    /// Safe direction: when `pullFallback = false` gates a pull-eligible layer
    /// out of the prefetch, the prefetch canNOT stand in for the editor's
    /// re-pull (the editor's live fan-out still pulls that layer), so the
    /// forwarded refresh must keep its forced editor send.
    #[tokio::test]
    async fn forwarded_refresh_still_sends_when_pull_fallback_gates_a_layer() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        register_rust(server);
        let mut settings = rust_settings(true);
        let lang = settings
            .languages
            .get_mut("rust")
            .expect("rust_settings defines the rust language");
        let bridge = lang
            .bridge
            .as_mut()
            .expect("rust_settings configures the _self bridge");
        bridge
            .get_mut(HOST_BRIDGE_KEY)
            .expect("rust_settings configures the _self bridge")
            .aggregation = Some(HashMap::from([(
            "textDocument/publishDiagnostics".to_string(),
            crate::config::settings::AggregationConfig {
                pull_fallback: Some(false),
                ..Default::default()
            },
        )]));
        server.settings_manager.apply_settings(settings);

        let uri = Url::parse("file:///test/narrower_than_editor_pull_host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        server
            .parse_coordinator()
            .parse_document(uri.clone(), Some("rust"), None, None)
            .await;

        let publisher = DiagnosticPublisher::new(server);
        // Seed a recorded set so the send below can only come from the
        // narrower_than_editor_pull flag — not from a first-commit Changed,
        // and (after clearing the seed's own lag) not from pull-view lag.
        publisher.publish_pull_layer(&uri, Vec::new()).await;
        server.diagnostics.clear_pull_view_lag(&uri);
        publisher.request_forwarded_diagnostic_refresh();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while server.diagnostics.metrics_snapshot().refreshes_sent == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            server.diagnostics.metrics_snapshot().refreshes_sent,
            1,
            "a pullFallback-gated layer means the prefetch did not cover the editor's \
             re-pull surface — the forced send must survive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn forwarded_refresh_metrics_count_inputs_before_debounce() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let publisher = DiagnosticPublisher::new(server);

        publisher.request_forwarded_diagnostic_refresh();
        publisher.request_forwarded_diagnostic_refresh();
        publisher.request_forwarded_diagnostic_refresh();

        assert_eq!(server.diagnostics.metrics_snapshot().refreshes_requested, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn forwarded_refresh_timing_reads_live_settings_for_next_cycle() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let mut settings = (*server.settings_manager.load_settings()).clone();
        settings.features.workspace_diagnostic_refresh.debounce_ms = 250;
        settings.features.workspace_diagnostic_refresh.max_wait_ms = 800;
        server.settings_manager.apply_settings(settings);
        let publisher = DiagnosticPublisher::new(server);

        let (snapshot, admitted_settle, admitted_max_wait) = publisher
            .admit_forwarded_refresh()
            .expect("idle scheduler admits the old timing snapshot");

        let mut settings = (*server.settings_manager.load_settings()).clone();
        settings.features.workspace_diagnostic_refresh.debounce_ms = 20;
        settings.features.workspace_diagnostic_refresh.max_wait_ms = 40;
        server.settings_manager.apply_settings(settings);
        assert_eq!(
            (admitted_settle, admitted_max_wait),
            (
                std::time::Duration::from_millis(250),
                std::time::Duration::from_millis(800)
            ),
            "an update after admission must not change the active cycle"
        );
        let (_, next_settle, next_max_wait) = publisher.snapshot_forwarded_refresh_cycle(snapshot);
        assert_eq!(
            (next_settle, next_max_wait),
            (
                std::time::Duration::from_millis(20),
                std::time::Duration::from_millis(40)
            ),
            "the next continuous-stream cycle must use the live update"
        );
        server.diagnostics.cancel_forwarded_refresh_debounce();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_pending_forwarded_refresh() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let publisher = DiagnosticPublisher::new(server);
        publisher.request_forwarded_diagnostic_refresh();
        server.shutdown_token.cancel();

        tokio::time::advance(FORWARDED_REFRESH_MAX_WAIT).await;
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;

        let metrics = server.diagnostics.metrics_snapshot();
        assert_eq!(metrics.refreshes_requested, 1);
        assert_eq!(metrics.refreshes_sent, 0, "shutdown must suppress the send");
        assert!(
            server
                .diagnostics
                .begin_forwarded_refresh_debounce()
                .is_some(),
            "shutdown must release the debounce task claim"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_rejects_new_forwarded_refresh_inputs() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        server.shutdown_token.cancel();
        let publisher = DiagnosticPublisher::new(server);

        publisher.request_forwarded_diagnostic_refresh();

        assert_eq!(
            server.diagnostics.metrics_snapshot(),
            crate::lsp::diagnostic_cache::DiagnosticMetricsSnapshot::default()
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn shutdown_cancels_an_admitted_refresh_before_send() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_capabilities(ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    diagnostics: Some(DiagnosticWorkspaceClientCapabilities {
                        refresh_support: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let publisher = DiagnosticPublisher::new(server);

        publisher.request_pull_diagnostic_refresh(true);
        server.shutdown_token.cancel();
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;

        let metrics = server.diagnostics.metrics_snapshot();
        assert_eq!(metrics.refreshes_requested, 1);
        assert_eq!(metrics.refreshes_sent, 0, "admitted task must not send");
    }

    fn rust_server_config() -> (String, BridgeServerConfig) {
        (
            "rust_ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["true".to_string()]),
                languages: Some(vec!["rust".to_string()]),
                initialization_options: None,
                workspace_markers: None,
                on_type_formatting_triggers: None,
                prefer_shared_instance: None,
                force_start: None,
                enabled: None,
                settings: None,
            },
        )
    }

    /// Settings with a configured rust host server; `_self` host bridging is set
    /// to `enabled` for the rust language.
    fn rust_settings(self_enabled: bool) -> WorkspaceSettings {
        let (name, cfg) = rust_server_config();
        let mut language_servers = HashMap::new();
        language_servers.insert(name, cfg);
        let mut languages = HashMap::new();
        languages.insert(
            "rust".to_string(),
            LanguageSettings {
                bridge: Some(HashMap::from([(
                    HOST_BRIDGE_KEY.to_string(),
                    BridgeLanguageConfig {
                        enabled: Some(self_enabled),
                        aggregation: None,
                    },
                )])),
                ..Default::default()
            },
        );
        WorkspaceSettings {
            auto_install: false,
            language_servers,
            languages,
            ..Default::default()
        }
    }

    /// [`rust_settings`]`(true)` plus the publish wire seal on the rust entry:
    /// `layers.aggregation."textDocument/publishDiagnostics".priorities = []`.
    /// (On the exact language entry because `apply_settings` takes the raw
    /// `WorkspaceSettings`, bypassing Phase 2 base resolution
    /// (`resolve_base_configs`) — in production that phase field-merges the
    /// `_` wildcard's `layers` into every configured language, so a
    /// `languages._` seal DOES reach a language with its own entry there.)
    fn rust_settings_with_publish_seal() -> WorkspaceSettings {
        let mut settings = rust_settings(true);
        let lang = settings
            .languages
            .get_mut("rust")
            .expect("rust_settings defines the rust language");
        lang.layers = Some(LayersConfig {
            aggregation: Some(HashMap::from([(
                "textDocument/publishDiagnostics".to_string(),
                LayerAggregationConfig {
                    priorities: Some(Vec::new()),
                    strategy: None,
                },
            )])),
        });
        settings
    }

    /// `service.inner()` borrows from `service`, so the harness is set up inline
    /// per test; this registers the rust grammar so `detect_language` resolves a
    /// `.rs` document to `"rust"`.
    fn register_rust(server: &Kakehashi) {
        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
    }

    #[tokio::test]
    async fn region_push_dropped_when_origin_server_disabled() {
        // Unlike publish_host_push, publish_region_push previously had no
        // config-validity check at all: a disabled server's still-live
        // connection could keep pushing region diagnostics indefinitely.
        // `enabled` is a per-server-name property (not per-language), so the
        // gate only needs the pushing server's own resolved config.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();

        let host_uri = Url::parse("file:///test/region_disabled.rs").unwrap();
        server.documents.insert(
            host_uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );

        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host_uri).unwrap(),
            "sql",
            "region-1",
        );
        server
            .bridge
            .register_opened_document_for_test(
                &host_uri,
                &virtual_uri,
                &crate::lsp::bridge::ConnectionKey::for_server("sql_ls"),
            )
            .await;

        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "sql_ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["sql-ls".to_string()]),
                enabled: Some(false),
                ..Default::default()
            },
        );
        server.settings_manager.apply_settings(settings);

        DiagnosticPublisher::new(server)
            .publish_region_push(
                &virtual_uri.to_uri_string(),
                "sql_ls".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("boom")],
            )
            .await;

        assert!(
            server.diagnostics.snapshot(&host_uri).is_empty(),
            "a disabled server's region push must not be recorded"
        );
    }

    #[tokio::test]
    async fn host_push_accepted_for_open_self_bridged_doc() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        let uri = Url::parse("file:///test/host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );

        DiagnosticPublisher::new(server)
            .publish_host_push(
                uri.as_str(),
                "rust_ls".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("boom")],
            )
            .await;

        let snap = server.diagnostics.snapshot(&uri);
        let host_slots = snap
            .get(&DiagnosticSource::Host)
            .expect("a Host slot should be recorded for an open _self-bridged doc");
        assert_eq!(host_slots["rust_ls"].diagnostics.len(), 1);
        assert_eq!(host_slots["rust_ls"].diagnostics[0].message, "boom");
    }

    #[tokio::test]
    async fn push_batch_publishes_only_the_latest_host_state_once() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        let uri = Url::parse("file:///test/host-batch.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);

        let published_hosts = publisher
            .publish_push_batch(vec![
                DiagnosticPush {
                    uri: uri.to_string(),
                    server: "rust_ls".to_string(),
                    connection_id: ProgressConnectionId::for_test(1),
                    held: None,
                    diagnostics: vec![diag("superseded")],
                },
                DiagnosticPush {
                    uri: uri.to_string(),
                    server: "rust_ls".to_string(),
                    connection_id: ProgressConnectionId::for_test(1),
                    held: None,
                    diagnostics: vec![diag("latest")],
                },
            ])
            .await;

        assert_eq!(published_hosts, 1, "one host should be published once");
        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Unchanged,
            "the batch must already have published its final aggregate"
        );
        let snapshot = server.diagnostics.snapshot(&uri);
        assert_eq!(
            snapshot[&DiagnosticSource::Host]["rust_ls"].diagnostics[0].message,
            "latest"
        );
    }

    #[tokio::test]
    async fn coverage_bumps_on_push_origin_not_on_pull_layer() {
        // #497: only push/eviction-origin republishes bump the coverage version. An
        // editor-originated `publish_pull_layer` changes the set but must NOT bump —
        // bumping there would strand the host dirty between the editor's own pulls and
        // defeat the gate during active editing (the debounce-vs-pull race).
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));
        let uri = Url::parse("file:///test/host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);

        assert!(!server.diagnostics.is_dirty(), "fresh host is clean");

        // A push-origin change bumps coverage → dirty.
        publisher
            .publish_host_push(
                uri.as_str(),
                "rust_ls".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("boom")],
            )
            .await;
        assert!(
            server.diagnostics.is_dirty(),
            "a push-origin change makes the host dirty"
        );

        // The editor pulls and is answered against the current version → clean.
        let stamp = server.diagnostics.coverage_stamp(&uri);
        server.diagnostics.mark_served(&uri, stamp);
        assert!(
            !server.diagnostics.is_dirty(),
            "a covering pull clears dirty"
        );

        // An editor-originated pull-layer republish changes the merged set (it is
        // published) but must NOT re-dirty the host.
        publisher
            .publish_pull_layer(&uri, vec![diag("from-pull-layer")])
            .await;
        assert!(
            !server.diagnostics.is_dirty(),
            "pull-layer (editor-origin) republish must not bump the coverage version"
        );
    }

    #[tokio::test]
    async fn republish_reports_whether_the_recorded_set_changed() {
        // `republish` reports whether the merged-and-RECORDED set changed (the
        // wire send may be withheld by the quiet window or sealed) — the gate the
        // push-origin paths use to decide whether to also emit
        // `workspace/diagnostic/refresh` (so a pull-mode editor re-pulls and sees an
        // async host push; push/pull-divergence, #422). A non-empty first publish is
        // a change; re-publishing the identical cache is not (so a no-op push won't
        // spam refreshes). Driven directly (no socket/init) so it stays fast.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        let uri = Url::parse("file:///test/host_changed.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );

        let publisher = DiagnosticPublisher::new(server);
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("boom")],
        );
        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Changed,
            "first publish of a non-empty host set must report a change (drives the refresh)"
        );
        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Unchanged,
            "re-publishing the identical set must report unchanged (no redundant refresh)"
        );
    }

    #[tokio::test]
    async fn publish_sealed_reflects_the_layer_gate() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        let uri = Url::parse("file:///test/host_seal.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);

        server.settings_manager.apply_settings(rust_settings(true));
        assert!(
            !publisher.publish_sealed(&uri),
            "default layer priorities publish as before"
        );

        server
            .settings_manager
            .apply_settings(rust_settings_with_publish_seal());
        assert!(
            publisher.publish_sealed(&uri),
            "publishDiagnostics priorities = [] seals the wire sends"
        );

        let closed = Url::parse("file:///test/never_opened.rs").unwrap();
        assert!(
            !publisher.publish_sealed(&closed),
            "an unresolvable document fails open (didClose's clearing publish goes out)"
        );
    }

    #[tokio::test]
    async fn republish_under_seal_keeps_the_change_contract() {
        // With the wire sealed, the merge and the last-published recording must
        // behave exactly as in publish mode: a changed set reports Changed
        // (drives the coverage bump + refresh — the sealed setup's delivery
        // signal), an identical re-merge reports Unchanged. If the seal skipped
        // the recording,
        // every push would re-report "changed" and spam refreshes forever.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server
            .settings_manager
            .apply_settings(rust_settings_with_publish_seal());
        let uri = Url::parse("file:///test/host_sealed_contract.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("boom")],
        );

        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Changed,
            "a changed set reports Changed under the seal (drives the refresh)"
        );
        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Unchanged,
            "the sealed set was recorded as last-published, so a re-merge is unchanged"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn forwarded_refresh_stream_is_bounded_by_max_wait() {
        let aggregator = Arc::new(DiagnosticAggregator::new());
        let snapshot = aggregator
            .begin_forwarded_refresh_debounce()
            .expect("first refresh claims the debounce task");
        let deadline = snapshot.last_activity_at + FORWARDED_REFRESH_MAX_WAIT;
        let waiter_aggregator = Arc::clone(&aggregator);
        let waiter = tokio::spawn(async move {
            super::wait_for_forwarded_refresh_settle(
                &waiter_aggregator,
                snapshot,
                deadline,
                FORWARDED_REFRESH_SETTLE_WINDOW,
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;

        for _ in 0..11 {
            tokio::time::advance(std::time::Duration::from_millis(90)).await;
            assert!(
                aggregator.begin_forwarded_refresh_debounce().is_none(),
                "continuous activity reuses the debounce task"
            );
        }
        // The last activity was at 990 ms, so an unbounded quiet-window-only
        // implementation would remain parked until 1090 ms. The anchored
        // one-second deadline must release it after just 10 ms.
        tokio::time::advance(std::time::Duration::from_millis(10)).await;
        assert!(matches!(
            waiter.await.expect("debounce task completes at max wait"),
            crate::lsp::diagnostic_cache::ForwardedRefreshWait::MaxWait {
                send_trailing: true,
                ..
            }
        ));
        assert!(
            aggregator.begin_forwarded_refresh_debounce().is_none(),
            "a max-wait fire must keep the cycle active until activity becomes quiet"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn forwarded_refresh_waiter_uses_custom_quiet_window() {
        let aggregator = Arc::new(DiagnosticAggregator::new());
        let snapshot = aggregator
            .begin_forwarded_refresh_debounce()
            .expect("first refresh claims the debounce task");
        aggregator.mark_forwarded_refresh_covered(snapshot.generation);
        assert!(aggregator.begin_forwarded_refresh_debounce().is_none());
        let deadline = snapshot.last_activity_at + std::time::Duration::from_millis(800);
        let waiter_aggregator = Arc::clone(&aggregator);
        let waiter = tokio::spawn(async move {
            super::wait_for_forwarded_refresh_settle(
                &waiter_aggregator,
                snapshot,
                deadline,
                std::time::Duration::from_millis(250),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        tokio::time::advance(std::time::Duration::from_millis(248)).await;
        assert!(!waiter.is_finished());
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        assert!(matches!(
            waiter.await.unwrap(),
            crate::lsp::diagnostic_cache::ForwardedRefreshWait::SendTrailing(_)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn trailing_republish_flushes_the_withheld_wire_send() {
        // Inside the quiet window a changed merge is withheld from the wire
        // (dirty) and one trailing task is parked; once the window elapses the
        // task re-runs republish, which sends despite its own merge comparing
        // unchanged, and clears the dirty marker — after which an identical
        // re-merge is a plain skip again.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));
        let uri = Url::parse("file:///test/host_trailing.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);

        // Leading edge: first changed set passes through immediately.
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("first")],
        );
        assert_eq!(publisher.republish(&uri).await, RepublishOutcome::Changed);
        assert!(!server.diagnostics.wire_gate_is_dirty(&uri));

        // A second change inside the window: reported as changed, but the wire
        // send is withheld (dirty) with a trailing task parked.
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("second")],
        );
        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Changed,
            "a withheld change still reports changed (drives the refresh nudge)"
        );
        assert!(
            server.diagnostics.wire_gate_is_dirty(&uri),
            "the change was withheld from the wire"
        );

        // An identical feed while the changed set is already dirty must not
        // count as new burst activity and move the quiet deadline.
        tokio::time::advance(super::WIRE_PUBLISH_QUIET_WINDOW / 2).await;
        assert_eq!(publisher.republish(&uri).await, RepublishOutcome::Unchanged);
        assert!(server.diagnostics.wire_gate_is_dirty(&uri));

        // The window elapses; the parked trailing task re-runs republish.
        tokio::time::advance(super::WIRE_PUBLISH_QUIET_WINDOW / 2).await;
        // Advance virtual time once more so Tokio drains the woken trailing
        // task through its nested awaits without relying on a poll count.
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        assert!(
            !server.diagnostics.wire_gate_is_dirty(&uri),
            "the trailing republish flushed the withheld set"
        );
        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Unchanged,
            "after the flush an identical re-merge is a plain unchanged skip"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_pending_trailing_publish() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));
        let uri = Url::parse("file:///test/host_trailing_shutdown.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("first")],
        );
        publisher.republish(&uri).await;
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("withheld")],
        );
        publisher.republish(&uri).await;
        assert!(server.diagnostics.wire_gate_is_dirty(&uri));

        server.shutdown_token.cancel();
        tokio::time::advance(WIRE_PUBLISH_QUIET_WINDOW).await;
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        assert!(!server.diagnostics.wire_gate_is_dirty(&uri));
        assert!(!server.diagnostics.wire_gate_take_pending(&uri));
    }

    #[tokio::test(start_paused = true)]
    async fn pending_publish_reversion_does_not_duplicate_the_wire_set() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));
        let uri = Url::parse("file:///test/host_reversion.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);

        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("A")],
        );
        assert_eq!(publisher.republish(&uri).await, RepublishOutcome::Changed);

        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("B")],
        );
        assert_eq!(publisher.republish(&uri).await, RepublishOutcome::Changed);
        assert!(server.diagnostics.wire_gate_is_dirty(&uri));

        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("A")],
        );
        assert_eq!(publisher.republish(&uri).await, RepublishOutcome::Changed);
        assert!(
            !server.diagnostics.wire_gate_is_dirty(&uri),
            "reverting to the wire set cancels the withheld debt"
        );

        tokio::time::advance(super::WIRE_PUBLISH_QUIET_WINDOW).await;
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        assert!(!server.diagnostics.wire_gate_is_dirty(&uri));
        assert_eq!(publisher.republish(&uri).await, RepublishOutcome::Unchanged);
    }

    #[tokio::test(start_paused = true)]
    async fn forgetting_wire_gate_wakes_the_trailing_task() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));
        let uri = Url::parse("file:///test/host_forget_wire_gate.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);

        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("A")],
        );
        publisher.republish(&uri).await;
        let baseline = Arc::strong_count(&server.diagnostics);

        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "rust_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("B")],
        );
        publisher.republish(&uri).await;
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        assert!(
            Arc::strong_count(&server.diagnostics) > baseline,
            "the parked task holds a publisher clone"
        );

        server.diagnostics.forget_wire_gate(&uri);
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        assert_eq!(
            Arc::strong_count(&server.diagnostics),
            baseline,
            "forgetting the gate must wake and release its parked task"
        );
    }

    #[tokio::test]
    async fn republish_defers_while_region_geometry_is_unknown() {
        // `did_change` clears the visible tree; until the off-ingress reparse
        // lands, `doc.snapshot()` is `None` and the regions' current offsets are
        // unknown. A republish in that window must DEFER (publish nothing,
        // record nothing) instead of merging with empty offsets — which silently
        // dropped every region push slot and flapped the editor between the full
        // and the region-less set on each edit cycle. The document here is
        // inserted with no tree, modelling exactly that window.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///test/host_geometry_unknown.md").unwrap();
        server.documents.insert(
            uri.clone(),
            "```lua\nlocal x = 1\n```\n".to_string(),
            Some("markdown".to_string()),
            None, // no tree: snapshot() is None
        );
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Region("region-1".to_string()),
            "lua_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("unused variable")],
        );
        let publisher = DiagnosticPublisher::new(server);

        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Deferred,
            "a republish with live region slots but no parse snapshot must defer"
        );
        // Nothing was recorded as last-published: once the parse lands, the same
        // merged set must still count as a change (the deferred publish happens).
        assert!(
            server.diagnostics.published_set_changed(&uri, &[]),
            "deferral must not record a last-published set"
        );
    }

    #[tokio::test]
    async fn republish_proceeds_without_a_tree_when_region_slots_are_empty() {
        // The deferral is keyed on NON-EMPTY region slots (mirroring
        // `has_region_slots`, the reparse loop's backstop gate). A host whose
        // only region slot is an empty clearing push needs no geometry — its
        // merge drops nothing real — so it publishes even while the tree is
        // pending. If this deferred instead, the post-parse backstop would skip
        // it (`has_region_slots` is false) and the publish would be lost.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///test/host_empty_region_slot.md").unwrap();
        server.documents.insert(
            uri.clone(),
            "```lua\nlocal x = 1\n```\n".to_string(),
            Some("markdown".to_string()),
            None,
        );
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Region("region-1".to_string()),
            "lua_ls".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            Vec::new(), // a clearing push: nothing to anchor
        );
        let publisher = DiagnosticPublisher::new(server);

        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Changed,
            "an all-empty region snapshot needs no geometry; the (empty) merge publishes"
        );
    }

    #[tokio::test]
    async fn current_region_geometry_distinguishes_unknown_from_absent_geometry() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let publisher = DiagnosticPublisher::new(server);

        // Open document without a tree: geometry UNKNOWN → None (defer).
        let pending = Url::parse("file:///test/pending.md").unwrap();
        server.documents.insert(
            pending.clone(),
            "# doc".to_string(),
            Some("markdown".to_string()),
            None,
        );
        assert!(
            publisher.current_region_geometry(&pending).is_none(),
            "an open document with no parse snapshot has unknown geometry"
        );

        // Parsed, but its language's parser is not published (still loading
        // or scoped out by a reload): geometry UNKNOWN → None, not "no
        // regions" — a republish would otherwise drop every injected
        // diagnostic until another parse.
        let publishing = Url::parse("file:///test/publishing.md").unwrap();
        let text = "```lua\nprint(1)\n```\n";
        let language: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(text, None).unwrap();
        let incarnation = server.documents.insert(
            publishing.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        let content_version = server.documents.get(&publishing).unwrap().content_version();
        let landed = server
            .documents
            .get(&publishing)
            .map(|doc| {
                doc.publish_snapshot(&std::sync::Arc::new(
                    crate::document::snapshot::ParseSnapshot {
                        text: std::sync::Arc::from(text),
                        tree: Some(tree),
                        language: Some("markdown".to_string()),
                        parsed_version: content_version,
                        incarnation,
                        injection_regions: None,
                        regions: None,
                        layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
                    },
                ))
            })
            .unwrap_or(false);
        assert!(landed, "test publish must land");
        assert!(
            publisher.current_region_geometry(&publishing).is_none(),
            "a language whose parser is not published has unknown geometry"
        );
        // Parser published, but a reload is swapping its queries: unknown too.
        server
            .language
            .language_registry_for_parallel()
            .register("markdown".to_string(), language);
        server
            .parser_pool
            .lock()
            .expect("parser pool lock")
            .begin_reload();
        assert!(
            publisher.current_region_geometry(&publishing).is_none(),
            "a reload in progress has unknown geometry"
        );
        server
            .parser_pool
            .lock()
            .expect("parser pool lock")
            .finish_reload();

        // Closed (never-opened) document: geometry ABSENT → Some(empty) (stale
        // region slots legitimately drop; didClose's clearing publish proceeds).
        let closed = Url::parse("file:///test/closed.md").unwrap();
        assert!(
            publisher
                .current_region_geometry(&closed)
                .is_some_and(|geometry| geometry.offsets.is_empty()),
            "a closed document has no regions to anchor, not unknown geometry"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn closed_host_republish_bypasses_the_quiet_window() {
        // A republish for a closed host is (or races) didClose's clearing
        // publish: it must never be deferred — a deferred clear dies on the
        // trailing task's guards, pinning stale diagnostics on a closed buffer
        // — and must never stamp gate state that would defer the clearing
        // publish serialized behind it.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        // Slots recorded for a URI that was never inserted as a document. The
        // pull-layer slot is host-local and unfiltered, so it survives the
        // closed-document merge (Host slots would be stale-filtered away).
        let uri = Url::parse("file:///test/closed_host_bypass.rs").unwrap();
        let publisher = DiagnosticPublisher::new(server);
        server.diagnostics.set_pull_layer(&uri, vec![diag("stale")]);

        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Changed,
            "the first closed-host publish goes straight to the wire"
        );
        server.diagnostics.set_pull_layer(&uri, Vec::new());
        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Changed,
            "an immediate second closed-host publish must not be quiet-window deferred"
        );
        assert!(
            !server.diagnostics.wire_gate_is_dirty(&uri),
            "closed-host publishes leave no wire-gate state behind"
        );
        assert!(
            !server.diagnostics.wire_gate_take_pending(&uri),
            "no gate entry was minted for the closed host"
        );
    }

    #[tokio::test]
    async fn deferred_region_push_still_nudges_pull_clients() {
        // A spontaneous region push landing in the tree-pending window defers
        // the publish — but the CACHE changed, so the push-origin path must
        // still bump coverage (making the workspace dirty) so the gated
        // workspace/diagnostic/refresh nudges pull-mode clients. Losing the
        // nudge here would revive the #496 rot: a client whose own re-pull
        // raced ahead of the push keeps a stale set until the next edit.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let host_uri = Url::parse("file:///test/deferred_nudge.md").unwrap();
        server.documents.insert(
            host_uri.clone(),
            "```lua\nlocal x = 1\n```\n".to_string(),
            Some("markdown".to_string()),
            None, // tree pending: geometry unknown
        );
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host_uri).unwrap(),
            "lua",
            "region-1",
        );
        server
            .bridge
            .register_opened_document_for_test(
                &host_uri,
                &virtual_uri,
                &crate::lsp::bridge::ConnectionKey::for_server("lua_ls"),
            )
            .await;
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "lua_ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["lua-language-server".to_string()]),
                ..Default::default()
            },
        );
        server.settings_manager.apply_settings(settings);

        assert!(!server.diagnostics.is_dirty(), "fresh host is clean");
        DiagnosticPublisher::new(server)
            .publish_region_push(
                &virtual_uri.to_uri_string(),
                "lua_ls".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("unused variable")],
            )
            .await;
        assert!(
            server.diagnostics.is_dirty(),
            "a geometry-deferred push must still bump coverage (drives the refresh nudge)"
        );
    }

    /// A recorded region push's stamp names the document it is about, so it
    /// is placed only through that one (see `BridgeCoordinator::place_held`).
    #[tokio::test]
    async fn a_recorded_region_push_is_stamped_with_its_document() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let host_uri = Url::parse("file:///test/stamped_origin.md").unwrap();
        server.documents.insert(
            host_uri.clone(),
            "```lua\nlocal x = 1\n```\n".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host_uri).unwrap(),
            "lua",
            "region-1",
        );
        let key = crate::lsp::bridge::ConnectionKey::for_server("lua_ls");
        server
            .bridge
            .register_opened_document_for_test(&host_uri, &virtual_uri, &key)
            .await;
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "lua_ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["lua-language-server".to_string()]),
                ..Default::default()
            },
        );
        server.settings_manager.apply_settings(settings);
        let stamp = HeldStamp {
            connection: key,
            observed: crate::lsp::bridge::Observed::Now,
            origin: None,
        };
        DiagnosticPublisher::new(server)
            .record_region_push(
                &virtual_uri.to_uri_string(),
                "lua_ls".to_string(),
                ProgressConnectionId::for_test(1),
                Some(stamp),
                vec![diag("unused variable")],
            )
            .await
            .expect("recorded");
        let slots = server.diagnostics.snapshot(&host_uri);
        let slot = &slots[&DiagnosticSource::Region("region-1".to_string())]["lua_ls"];
        assert_eq!(
            slot.held.as_ref().and_then(|held| held.origin.as_deref()),
            Some(virtual_uri.to_uri_string().as_str())
        );
    }

    /// A push known stale (computed for a prepared text its connection no
    /// longer holds) is dropped before it reaches the cache: recorded, it
    /// would replace the current push's slot and place nowhere.
    #[tokio::test]
    async fn a_stale_push_for_a_prepared_text_keeps_the_current_diagnostics() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let host_uri = Url::parse("file:///test/stale_push.md").unwrap();
        server.documents.insert(
            host_uri.clone(),
            "```lua\nlocal x = 1\n```\n".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host_uri).unwrap(),
            "lua",
            "region-1",
        );
        let key = crate::lsp::bridge::ConnectionKey::for_server("lua_ls");
        server
            .bridge
            .register_opened_document_for_test(&host_uri, &virtual_uri, &key)
            .await;
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "lua_ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["lua-language-server".to_string()]),
                ..Default::default()
            },
        );
        server.settings_manager.apply_settings(settings);
        let stamp = |stale_version| HeldStamp {
            connection: key.clone(),
            observed: crate::lsp::bridge::Observed::Read {
                generation: None,
                prepared: true,
                stale_version,
                incarnation: 0,
            },
            origin: None,
        };
        let publisher = DiagnosticPublisher::new(server);
        let uri = virtual_uri.to_uri_string();
        let push = |stale_version, message| {
            publisher.record_region_push(
                &uri,
                "lua_ls".to_string(),
                ProgressConnectionId::for_test(1),
                Some(stamp(stale_version)),
                vec![diag(message)],
            )
        };
        assert!(push(false, "current").await.is_some());
        assert!(push(true, "stale").await.is_none(), "dropped");
        // Read with nothing on record, recorded once a text is: not for it.
        server
            .bridge
            .record_sent_as_is_for_test(&virtual_uri, &key, "local x = 2\n");
        assert!(push(false, "older").await.is_none(), "dropped");
        let slots = server.diagnostics.snapshot(&host_uri);
        let slot = &slots[&DiagnosticSource::Region("region-1".to_string())]["lua_ls"];
        assert_eq!(slot.diagnostics[0].message, "current");
    }

    /// A push read under a prepared text another replaced before it was
    /// recorded is the newest its server sent: it is recorded all the same,
    /// and places through the text it was read under (a server that
    /// publishes only what changed may send no other).
    #[tokio::test]
    async fn a_push_read_under_a_prepared_text_replaced_since_is_recorded() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let host_uri = Url::parse("file:///test/replaced_push.md").unwrap();
        server.documents.insert(
            host_uri.clone(),
            "```lua\nlocal x = 1\n```\n".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host_uri).unwrap(),
            "lua",
            "region-1",
        );
        let key = crate::lsp::bridge::ConnectionKey::for_server("lua_ls");
        server
            .bridge
            .register_opened_document_for_test(&host_uri, &virtual_uri, &key)
            .await;
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "lua_ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["lua-language-server".to_string()]),
                ..Default::default()
            },
        );
        server.settings_manager.apply_settings(settings);
        let send = |text: &str| {
            let map = crate::lsp::bridge::apply_prepare_result(
                text,
                &crate::lsp::bridge::VirtualLayout::single(text),
                None,
            )
            .unwrap()
            .map;
            server
                .bridge
                .record_sent_prepared_for_test(&virtual_uri, &key, text, &map);
        };
        send("local x = 1\n");
        let stamp = HeldStamp {
            connection: key.clone(),
            observed: server.bridge.observe_push_for_test(&virtual_uri, &key),
            origin: None,
        };
        send("local x = 1\nlocal y = 2\n");
        let publisher = DiagnosticPublisher::new(server);
        let uri = virtual_uri.to_uri_string();
        let push = |stamp: &HeldStamp, message| {
            publisher.record_region_push(
                &uri,
                "lua_ls".to_string(),
                ProgressConnectionId::for_test(1),
                Some(stamp.clone()),
                vec![diag(message)],
            )
        };
        assert!(push(&stamp, "read before").await.is_some(), "recorded");
        // One read under a text the record no longer keeps is dropped: the
        // push read under the second text took the first one's place.
        let newer = HeldStamp {
            observed: server.bridge.observe_push_for_test(&virtual_uri, &key),
            ..stamp.clone()
        };
        send("local x = 1\nlocal y = 3\n");
        assert!(push(&newer, "read after").await.is_some(), "recorded");
        assert!(push(&stamp, "read before").await.is_none(), "dropped");
        let slots = server.diagnostics.snapshot(&host_uri);
        let slot = &slots[&DiagnosticSource::Region("region-1".to_string())]["lua_ls"];
        assert_eq!(slot.diagnostics[0].message, "read after");
    }

    /// A push its connection's retired process sent, read after the
    /// replacement recorded the document again, is dropped before it
    /// reaches the cache: it would pass for the replacement's and replace
    /// the slot of the replacement's push.
    #[tokio::test]
    async fn a_push_from_a_retired_process_keeps_its_replacements_diagnostics() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let host_uri = Url::parse("file:///test/retired_push.md").unwrap();
        server.documents.insert(
            host_uri.clone(),
            "```lua\nlocal x = 1\n```\n".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host_uri).unwrap(),
            "lua",
            "region-1",
        );
        let key = crate::lsp::bridge::ConnectionKey::for_server("lua_ls");
        // The retired process's records are gone; the replacement opened
        // the document again.
        server.bridge.pool().replace_process_for_test(&key).await;
        server
            .bridge
            .register_opened_document_for_test(&host_uri, &virtual_uri, &key)
            .await;
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "lua_ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["lua-language-server".to_string()]),
                ..Default::default()
            },
        );
        server.settings_manager.apply_settings(settings);
        let uri = virtual_uri.to_uri_string();
        server
            .bridge
            .record_sent_as_is_for_test(&virtual_uri, &key, "local x = 1\n");
        let generation = server
            .bridge
            .pool()
            .held_text(&uri, &key)
            .map(|held| held.generation);
        let publisher = DiagnosticPublisher::new(server);
        let push = |incarnation, connection_id, message| {
            publisher.record_region_push(
                &uri,
                "lua_ls".to_string(),
                ProgressConnectionId::for_test(connection_id),
                Some(HeldStamp {
                    connection: key.clone(),
                    observed: crate::lsp::bridge::Observed::Read {
                        generation,
                        prepared: true,
                        stale_version: false,
                        incarnation,
                    },
                    origin: None,
                }),
                vec![diag(message)],
            )
        };
        assert!(push(1, 2, "replacement").await.is_some());
        assert!(push(0, 1, "retired").await.is_none(), "dropped");
        let slots = server.diagnostics.snapshot(&host_uri);
        let slot = &slots[&DiagnosticSource::Region("region-1".to_string())]["lua_ls"];
        assert_eq!(slot.diagnostics[0].message, "replacement");
    }

    #[tokio::test]
    async fn host_push_dropped_when_document_not_open() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        // URI is never inserted into the document store.
        let uri = Url::parse("file:///test/not_open.rs").unwrap();
        DiagnosticPublisher::new(server)
            .publish_host_push(
                uri.as_str(),
                "rust_ls".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("x")],
            )
            .await;

        assert!(
            server.diagnostics.snapshot(&uri).is_empty(),
            "a push for a non-open document must be dropped"
        );
    }

    #[tokio::test]
    async fn host_push_dropped_when_self_bridging_disabled() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        // Same rust server, but `_self` host bridging is explicitly disabled.
        server.settings_manager.apply_settings(rust_settings(false));

        let uri = Url::parse("file:///test/host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );

        DiagnosticPublisher::new(server)
            .publish_host_push(
                uri.as_str(),
                "rust_ls".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("y")],
            )
            .await;

        assert!(
            server.diagnostics.snapshot(&uri).is_empty(),
            "a push for a language without _self host bridging must be dropped"
        );
    }

    #[tokio::test]
    async fn host_push_dropped_for_non_host_server() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        // rust_ls is the configured host server; _self is enabled for rust.
        server.settings_manager.apply_settings(rust_settings(true));

        let uri = Url::parse("file:///test/host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );

        // The push comes from a server that is NOT a configured host server for rust.
        DiagnosticPublisher::new(server)
            .publish_host_push(
                uri.as_str(),
                "some_other_server".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("z")],
            )
            .await;

        assert!(
            server.diagnostics.snapshot(&uri).is_empty(),
            "a push from a server that is not a host server for the language must be dropped"
        );
    }

    #[tokio::test]
    async fn host_slots_filtered_from_publish_after_self_disabled() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        let uri = Url::parse("file:///test/host.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);
        publisher
            .publish_host_push(
                uri.as_str(),
                "rust_ls".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("e")],
            )
            .await;
        assert!(
            server
                .diagnostics
                .snapshot(&uri)
                .contains_key(&DiagnosticSource::Host),
            "host slot is recorded while _self is enabled"
        );

        // Disable _self for rust; the publish-time filter should now exclude the
        // stale host slot, while the cache itself keeps it (cleared on didClose).
        server.settings_manager.apply_settings(rust_settings(false));
        let mut snapshot = server.diagnostics.snapshot(&uri);
        publisher.filter_stale_host_slots(
            &uri,
            &server.settings_manager.load_settings(),
            &mut snapshot,
            &mut PushedChanges::new(&[]),
        );
        assert!(
            !snapshot.contains_key(&DiagnosticSource::Host),
            "stale host slots are filtered out of the publish after _self is disabled"
        );
        assert!(
            server
                .diagnostics
                .snapshot(&uri)
                .contains_key(&DiagnosticSource::Host),
            "the cache still holds the slot; only the publish snapshot is filtered"
        );
    }

    #[tokio::test]
    async fn host_slots_filtered_from_publish_when_priorities_omit_the_server() {
        // #916, host layer: `bridge._self.aggregation."textDocument/publishDiagnostics"
        // .priorities` is an allowlist over the host servers, so a `_self`
        // server it omits must not publish through its pushes either.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        let uri = Url::parse("file:///test/host_priorities.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);
        publisher
            .publish_host_push(
                uri.as_str(),
                "rust_ls".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("e")],
            )
            .await;

        let mut excluding = rust_settings(true);
        excluding
            .languages
            .get_mut("rust")
            .and_then(|lang| lang.bridge.as_mut())
            .and_then(|bridge| bridge.get_mut(HOST_BRIDGE_KEY))
            .expect("rust_settings defines the _self entry")
            .aggregation = Some(HashMap::from([(
            "textDocument/publishDiagnostics".to_string(),
            crate::config::settings::AggregationConfig {
                priorities: Some(vec!["other_ls".to_string()]),
                ..Default::default()
            },
        )]));
        server.settings_manager.apply_settings(excluding);

        let mut snapshot = server.diagnostics.snapshot(&uri);
        publisher.filter_stale_host_slots(
            &uri,
            &server.settings_manager.load_settings(),
            &mut snapshot,
            &mut PushedChanges::new(&[]),
        );
        assert!(
            !snapshot.contains_key(&DiagnosticSource::Host),
            "a host server outside the publish priorities must not publish its push"
        );
    }

    #[tokio::test]
    async fn host_push_dropped_after_server_disabled_but_stale_slot_lingers() {
        // A server disabled via `languageServers.*.enabled: false` after it
        // already spawned and pushed: its still-live connection's next push
        // must be dropped (not recorded as new data), matching every other
        // "not a host server" case. Whether the *previously* published
        // diagnostics get cleared depends on a later republish (see
        // `record_host_push`) — not asserted here.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        register_rust(server);
        server.settings_manager.apply_settings(rust_settings(true));

        let uri = Url::parse("file:///test/host_disabled.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let publisher = DiagnosticPublisher::new(server);

        // Enabled: the push is recorded.
        publisher
            .publish_host_push(
                uri.as_str(),
                "rust_ls".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("boom")],
            )
            .await;

        // Disable the server (not `_self` — the server itself).
        let (name, mut cfg) = rust_server_config();
        cfg.enabled = Some(false);
        let mut disabled_settings = rust_settings(true);
        disabled_settings.language_servers.insert(name, cfg);
        server.settings_manager.apply_settings(disabled_settings);

        // The still-live connection (not yet torn down) sends another push
        // with different diagnostics — must not be recorded.
        publisher
            .publish_host_push(
                uri.as_str(),
                "rust_ls".to_string(),
                ProgressConnectionId::for_test(1),
                vec![diag("still-live-push")],
            )
            .await;

        let snap = server.diagnostics.snapshot(&uri);
        let host_slots = snap
            .get(&DiagnosticSource::Host)
            .expect("the cache still holds the pre-disable slot");
        assert_eq!(
            host_slots["rust_ls"].diagnostics[0].message, "boom",
            "the post-disable push must not overwrite the cached slot"
        );
    }

    #[tokio::test]
    async fn evict_connection_diagnostics_drops_only_the_dead_connection() {
        // The seam the forwarding loop's EvictConnectionDiagnostics arm invokes:
        // the publisher evicts the dead connection's slots (and republishes the
        // affected host) while the live connection's slots survive (#469).
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///test/host.rs").unwrap();
        let dead = ProgressConnectionId::for_test(1);
        let live = ProgressConnectionId::for_test(2);
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "dead_ls".to_string(),
            Some(dead),
            vec![diag("from dead")],
        );
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "live_ls".to_string(),
            Some(live),
            vec![diag("from live")],
        );

        DiagnosticPublisher::new(server)
            .evict_connection_diagnostics(dead)
            .await;

        let snap = server.diagnostics.snapshot(&uri);
        let host = snap
            .get(&DiagnosticSource::Host)
            .expect("the surviving host slot keeps the source alive");
        assert!(
            !host.contains_key("dead_ls"),
            "the dead connection's slot is evicted"
        );
        assert!(
            host.contains_key("live_ls"),
            "the live connection's slot survives the eviction"
        );
    }

    #[tokio::test]
    async fn evict_connection_diagnostics_republishes_the_changed_set() {
        // The eviction path drives `workspace/diagnostic/refresh` off the same
        // changed-set gate the spontaneous-push paths use (#499): a crashed server's
        // slot is evicted and the now-empty merged set is republished as a *change*
        // the editor (pull-mode) has no event to learn about. We assert that gate
        // (republish's bool) rather than the capability-gated, fire-and-forget
        // refresh emission, matching `republish_reports_whether_the_published_set_changed`.
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///test/host.rs").unwrap();
        let dead = ProgressConnectionId::for_test(1);
        server.diagnostics.record(
            &uri,
            DiagnosticSource::Host,
            "dead_ls".to_string(),
            Some(dead),
            vec![diag("from dead")],
        );
        let publisher = DiagnosticPublisher::new(server);
        // Establish the editor's baseline: the non-empty set is published.
        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Changed,
            "the initial non-empty set is a change"
        );

        publisher.evict_connection_diagnostics(dead).await;

        // The eviction already republished the now-empty (changed) set, so a
        // follow-up republish is a no-op — confirming the eviction itself carried
        // the change that gates the refresh. The capability-gated, fire-and-forget
        // refresh spawn isn't asserted directly: that needs driving full server
        // `initialize` (server→client messages are suppressed until then), the
        // mock-client harness this file's tests deliberately avoid — true
        // end-to-end refresh coverage belongs in the e2e suite.
        assert_eq!(
            publisher.republish(&uri).await,
            RepublishOutcome::Unchanged,
            "eviction published the empty changed set; re-publishing is unchanged"
        );
    }

    use crate::lsp::diagnostic_cache::SourceSlots;
    use std::collections::HashSet;

    /// Build a snapshot for `host` with a `PullLayer` blob plus two `Host` push
    /// slots: `ra` (a pull-driven server that also pushed) and `linter` (a
    /// push-driven server).
    fn snapshot_with_pull_layer_and_two_host_pushes(host: &Url) -> SourceSlots {
        let agg = DiagnosticAggregator::new();
        agg.set_pull_layer(host, vec![diag("pulled")]);
        agg.record(
            host,
            DiagnosticSource::Host,
            "ra".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("ra-push")],
        );
        agg.record(
            host,
            DiagnosticSource::Host,
            "linter".to_string(),
            Some(ProgressConnectionId::for_test(2)),
            vec![diag("linter-push")],
        );
        agg.snapshot(host)
    }

    #[test]
    fn retain_drops_pull_driven_push_slot_but_keeps_push_driven_and_pull_blob() {
        let host = Url::parse("file:///test/host.rs").unwrap();
        let mut snap = snapshot_with_pull_layer_and_two_host_pushes(&host);

        retain_non_pull_driven_push_slots(&mut snap, &HashSet::from(["ra".to_string()]));

        let host_slots = snap
            .get(&DiagnosticSource::Host)
            .expect("the Host source survives because the push-driven slot remains");
        assert!(
            !host_slots.contains_key("ra"),
            "a pull-driven server's push slot is dropped (the pull covers it)"
        );
        assert!(
            host_slots.contains_key("linter"),
            "a push-driven server's slot is kept (the pull never covered it)"
        );
        assert!(
            snap.contains_key(&DiagnosticSource::PullLayer),
            "the pull blob itself is never filtered"
        );
    }

    #[test]
    fn retain_is_a_noop_without_a_pull_layer() {
        // pullFallback-off / no-pull-yet path: with no PullLayer there is nothing
        // to double-count against, so even a pull-driven server's spontaneous
        // push is published (keeps #380 closed).
        let host = Url::parse("file:///test/host.rs").unwrap();
        let agg = DiagnosticAggregator::new();
        agg.record(
            &host,
            DiagnosticSource::Host,
            "ra".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("ra-push")],
        );
        let mut snap = agg.snapshot(&host);

        retain_non_pull_driven_push_slots(&mut snap, &HashSet::from(["ra".to_string()]));

        assert!(
            snap[&DiagnosticSource::Host].contains_key("ra"),
            "no PullLayer present → no suppression"
        );
    }

    #[test]
    fn retain_drops_a_source_left_empty_after_filtering() {
        let host = Url::parse("file:///test/host.rs").unwrap();
        let agg = DiagnosticAggregator::new();
        agg.set_pull_layer(&host, vec![diag("pulled")]);
        agg.record(
            &host,
            DiagnosticSource::Host,
            "ra".to_string(),
            Some(ProgressConnectionId::for_test(1)),
            vec![diag("ra-push")],
        );
        let mut snap = agg.snapshot(&host);

        retain_non_pull_driven_push_slots(&mut snap, &HashSet::from(["ra".to_string()]));

        assert!(
            !snap.contains_key(&DiagnosticSource::Host),
            "a source whose every server was pull-driven is removed entirely"
        );
        assert!(snap.contains_key(&DiagnosticSource::PullLayer));
    }

    #[test]
    fn retain_with_empty_pull_driven_set_keeps_everything() {
        let host = Url::parse("file:///test/host.rs").unwrap();
        let mut snap = snapshot_with_pull_layer_and_two_host_pushes(&host);

        retain_non_pull_driven_push_slots(&mut snap, &HashSet::new());

        let host_slots = &snap[&DiagnosticSource::Host];
        assert!(host_slots.contains_key("ra") && host_slots.contains_key("linter"));
    }
}
