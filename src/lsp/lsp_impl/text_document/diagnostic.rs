//! `textDocument/diagnostic` (pull): Phase 1 of pull-first-diagnostic-forwarding,
//! with multi-region aggregation via parallel fan-out. Push side lives in
//! `publish_diagnostic.rs`.
//!
//! `tokio::select!` races `CancelForwarder::subscribe()` against result
//! aggregation: a `$/cancelRequest` returns `RequestCancelled`, dropping the
//! `JoinSet` aborts all downstream tasks, and cancels are also forwarded
//! downstream fire-and-forget via middleware.

use crate::text::terminal::escape_terminal_controls;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;
use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::{
    Diagnostic, DocumentDiagnosticParams, DocumentDiagnosticReport, DocumentDiagnosticReportResult,
    FullDocumentDiagnosticReport, RelatedFullDocumentDiagnosticReport,
    RelatedUnchangedDocumentDiagnosticReport, UnchangedDocumentDiagnosticReport,
};
use url::Url;

use super::super::{Kakehashi, uri_to_url};
use crate::config::settings::{AggregationStrategy, LayerSource, ResolvedLayerConfig};
use crate::lsp::aggregation::server::{
    FanInResult, FanOutTask, HostFanOutTask, dispatch_concatenated, dispatch_host_concatenated,
    dispatch_host_preferred, dispatch_preferred, priorities_admit,
};
use crate::lsp::bridge::{LanguageServerPool, RegionOffset};
use crate::lsp::diagnostic_cache::{
    DiagnosticCoverageStamp, DiagnosticSource, cached_push_diagnostics, push_slot_servers,
    retain_region_push_slots,
};
use crate::lsp::lsp_impl::bridge_context::{
    DocumentRequestContext, HostRequestContext, resolve_aggregation_config_from_settings,
};
use crate::lsp::lsp_impl::text_document::{
    RequestErrorSink, count_no_winner_errors, count_request_errors,
};

// ============================================================================
// Shared diagnostic utilities (used by both pull and push diagnostics)
// ============================================================================

/// Per-request timeout for diagnostic fan-out (pull-first-diagnostic-forwarding).
///
/// Used by both pull diagnostics (textDocument/diagnostic) and
/// synthetic push diagnostics (didSave/didOpen/didChange triggered).
const DIAGNOSTIC_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Collect diagnostics for a single injection region using strategy-aware dispatch.
///
/// Dispatches to either `dispatch_concatenated` or `dispatch_preferred` based on
/// `ctx.strategy`. Used by push diagnostic collection paths driven by
/// `DiagnosticScheduler` and `execute_debounced_diagnostic` in
/// `debounced_diagnostics.rs`.
///
/// Pull diagnostics (`diagnostic_impl`) use `dispatch_concatenated_diagnostics`
/// and `dispatch_preferred_diagnostics` directly to support per-region
/// strategy selection.
pub(crate) async fn collect_region_diagnostics(
    ctx: &DocumentRequestContext,
    pool: Arc<LanguageServerPool>,
    request_error_sink: &RequestErrorSink,
) -> Vec<Diagnostic> {
    match ctx.strategy {
        AggregationStrategy::Concatenated => {
            dispatch_concatenated_diagnostics(ctx, pool, request_error_sink).await
        }
        AggregationStrategy::Preferred => {
            dispatch_preferred_diagnostics(ctx, pool, request_error_sink).await
        }
    }
}

// ============================================================================
// Pull diagnostics implementation (textDocument/diagnostic)
// ============================================================================

/// Whether a region its prepare answer left undiagnosed fails the pull. For
/// the CLI (`counting`) always: the region goes undiagnosed, which it must
/// not report as success. For an editor only while the answer may still
/// come (a retry, a resync): one the peer answered unusably stays so until
/// the text or the epoch changes, and counting it would keep every pull of
/// the host from ever being clean.
fn prepare_miss_fails_pull(miss: crate::lsp::bridge::PrepareMiss, counting: bool) -> bool {
    counting || miss != crate::lsp::bridge::PrepareMiss::Failed
}

/// `(region_id, injection_language, current offset, virtual text)` of a
/// region, for the pushFallback fold. The virtual text only when the pool
/// prepares (see `fold_push_fallback_diagnostics`).
type RegionPushMeta = (String, String, RegionOffset);

impl Kakehashi {
    pub(crate) async fn diagnostic_impl(
        &self,
        params: DocumentDiagnosticParams,
    ) -> Result<DocumentDiagnosticReportResult> {
        // Count every answered LSP pull and its handler latency (#533). Measured
        // here (the LSP entry) rather than the shared inner so the one-shot CLI
        // `diagnose` path, which calls `_with_error_sink` directly, is excluded.
        let start = std::time::Instant::now();
        let result = self.diagnostic_impl_with_error_sink(params, None).await;
        self.diagnostics
            .record_pull(start.elapsed().as_micros() as u64);
        result
    }

    /// Like [`Self::diagnostic_impl`], but records request-time downstream
    /// failures — timeouts, crashes, or error responses that occur AFTER a
    /// server is ready — into `request_error_sink`. LSP mode passes `None`
    /// (failures are log-only; the editor retries); CLI `diagnose` passes
    /// `Some` so a one-shot run can map them onto exit 2 instead of a false
    /// "clean". Startup failures are detected separately by the CLI ready-wait.
    pub(crate) async fn diagnostic_impl_with_error_sink(
        &self,
        params: DocumentDiagnosticParams,
        request_error_sink: RequestErrorSink,
    ) -> Result<DocumentDiagnosticReportResult> {
        let lsp_uri = params.text_document.uri;

        // Convert ls_types::Uri to url::Url for internal use
        let Ok(uri) = uri_to_url(&lsp_uri) else {
            log::warn!("Invalid URI in diagnostic: {}", lsp_uri.as_str());
            return Ok(empty_diagnostic_report());
        };

        log::trace!("textDocument/diagnostic called for {}", uri);

        // A missing document means a `didClose` removed it — nothing to report.
        if self.documents.get(&uri).is_none() {
            log::debug!("textDocument/diagnostic: No document found for {}", uri);
            return Ok(empty_diagnostic_report());
        }

        // Capture the coverage version BEFORE doing any work (the fold below reads
        // the push cache), so the `served` we record once we hand the editor a report
        // is a lower bound — never ahead of the set it actually receives (#497). A
        // concurrent push bumping `current` after this read just makes the *next*
        // refresh redundant, never skips a needed one. Recorded only on the paths
        // that return a report for this open doc (not the cancel path).
        //
        // The stamp includes the coverage-entry lifetime: if this document closes
        // and reopens while the pull is in flight, the eventual `mark_served` is a
        // no-op against the new lifetime rather than poisoning it with a stale-high
        // version (#745).
        let coverage_stamp = self.diagnostics.coverage_stamp(&uri);
        // Captured alongside: the pull-view lag serial this pull may clear.
        // A lag recorded after this point (mid-pull commit, or a reopened
        // lifetime after a close raced this pull) must survive our clear.
        let pull_view_lag_stamp = self.diagnostics.pull_view_lag_stamp(&uri);

        // Get the language for this document
        let Some(language_name) = self.document_language(&uri) else {
            log::debug!(target: "kakehashi::diagnostic", "No language detected");
            self.mark_pull_covered(&uri, coverage_stamp, pull_view_lag_stamp, true);
            return Ok(empty_diagnostic_report());
        };

        // Cross-layer gating (cross-layer-aggregation): virt and host
        // participate independently per `layers.aggregation` priorities;
        // host additionally requires the `bridge._self.enabled` opt-in
        // (resolve_host_bridge_context returns None otherwise).
        let layer_cfg = self.resolve_layer_config(&language_name, "textDocument/diagnostic");
        let virt_enabled = layer_cfg.allows(LayerSource::Virt);
        // Snapshot for the VIRT layer ONLY, and ONLY ensure a fresh tree when virt
        // actually participates: `didChange` clears the tree and reparses
        // off-ingress, so the virt injection regions would otherwise be empty for
        // the reparse window after each edit. The HOST layer needs no tree, so a
        // host-only document must not pay the freshness wait. A still-missing tree
        // (parse pending/failed) yields `None` — host still pulls, virt skips.
        let snapshot = if virt_enabled {
            match self
                .wait_for_current_snapshot(&uri, Duration::from_millis(200))
                .await
            {
                crate::lsp::lsp_impl::snapshot_read::SnapshotWait::Current(snapshot)
                    if snapshot.tree.is_some() =>
                {
                    Some(snapshot)
                }
                _ => None,
            }
        } else {
            None
        };

        // A parse may re-detect the host while we wait. Its regions and all
        // routing decisions must use the same language, including persistent
        // fallback snapshots whose stored document label intentionally differs.
        let language_name = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.language.as_deref())
            .unwrap_or(&language_name);
        let layer_cfg = self.resolve_layer_config(language_name, "textDocument/diagnostic");
        let virt_enabled = layer_cfg.allows(LayerSource::Virt);
        let host_ctx = if layer_cfg.allows(LayerSource::Host) {
            self.resolve_host_bridge_context_for_language(
                &lsp_uri,
                "textDocument/diagnostic",
                language_name,
            )
        } else {
            None
        };
        if !virt_enabled && host_ctx.is_none() {
            log::debug!(
                target: "kakehashi::diagnostic",
                "no diagnostic layer enabled for {} (layers.aggregation priorities / bridge._self)",
                escape_terminal_controls(language_name)
            );
            self.mark_pull_covered(&uri, coverage_stamp, pull_view_lag_stamp, true);
            return Ok(empty_diagnostic_report());
        }

        let snapshot = snapshot.as_ref().filter(|_| virt_enabled);

        // Tee the request-failure count through an internal sink: the caller's
        // sink (CLI diagnose) receives the total after the fan-out settles,
        // and this handler additionally learns whether ITS OWN fan-out was
        // clean — a failed/partial pull hands the editor an incomplete set,
        // which must not clear the pull-view lag (the absorption would then
        // trust a view the editor does not actually hold).
        let external_error_sink = request_error_sink;
        let internal_errors = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let request_error_sink: RequestErrorSink = Some(std::sync::Arc::clone(&internal_errors));

        // Get upstream request ID from task-local storage (set by RequestIdCapture middleware)
        let upstream_request_id = crate::lsp::current_upstream_id();

        // Subscribe to cancel notifications for this request.
        // The guard ensures unsubscribe is called on all return paths (including early returns).
        let (cancel_rx, _cancel_guard) = self.subscribe_cancel(upstream_request_id.as_ref());

        let pool = self.bridge.pool_arc();

        // Resolve injection regions once: the live virt pull below and the
        // pushFallback fold (#425) after the join share them.
        let resolved_regions = snapshot
            .as_ref()
            .and_then(|snapshot| self.whole_document_regions(&uri, snapshot));
        let regions_unavailable = resolved_regions.is_none();
        let virt_regions = resolved_regions.unwrap_or_default();
        // Without a snapshot there are no regions to ask about either.
        let superseded =
            snapshot.map_or_else(crate::cancel::CancelToken::already_cancelled, |snapshot| {
                self.documents
                    .superseded_token(&uri, snapshot.incarnation, snapshot.parsed_version)
            });
        let host_text =
            snapshot.map_or_else(|| Arc::from(""), |snapshot| Arc::clone(&snapshot.text));

        // Pre-filter servers already known (a live, `Ready` connection) NOT to
        // answer pull diagnostics, so the per-region fan-out below never spawns a
        // task + connection lookup only to hit the capability gate and return an
        // empty layer (capability-prefilter-fanout). A push-only server like
        // basedpyright, warmed by eager-open, is dropped here for EVERY region
        // instead of once per (region × pull). One pool query for the whole
        // request; the resulting set is a cheap lookup inside the region loop.
        let incapable_servers = self
            .incapable_virt_servers(
                language_name,
                virt_regions.iter().map(|r| r.injection_language.as_str()),
                "textDocument/diagnostic",
            )
            .await;

        // Virt layer: 2-level aggregation —
        //   Inner: dispatch per region (fans out to all servers for that region)
        //   Outer: collect across regions
        // A region left out because its peer's answer is not in (yet): the
        // answer is incomplete until that document is sent. (One the peer
        // answered unusably is not bridged at all, by design.)
        let prepare_skipped = std::sync::atomic::AtomicBool::new(false);
        // Before any region is looked up: an answer landing from here on may
        // re-sync the host before this pull owes it a refresh.
        let prepare_answers_then = self.bridge.prepare_host_answers(&uri);
        let virt_fut = async {
            let mut outer_join_set: JoinSet<Vec<Diagnostic>> = JoinSet::new();
            for resolved in virt_regions.iter() {
                let mut configs = self.bridge_configs_for_injection_language(
                    language_name,
                    &resolved.injection_language,
                );
                // Drop known-incapable servers before building the fan-out
                // context (capability-prefilter-fanout).
                if !incapable_servers.is_empty() {
                    configs.retain(|c| !incapable_servers.contains(&c.server_name));
                }
                if configs.is_empty() {
                    // Only push-driven servers: nothing to pull, but a region
                    // the peer could not prepare never reached them either,
                    // and its pushes are dropped — not a clean result. Only a
                    // caller counting failures (CLI diagnose) waits for the
                    // answer to find out; an editor's pull does not, but while
                    // the answer for the current text is pending, the
                    // region's pushes are left out of this result: it owes a
                    // refresh once it is sent.
                    if let Some(target) = self
                        .bridge
                        .prepare_target(language_name, &resolved.injection_language)
                    {
                        let input = crate::lsp::bridge::PrepareInput {
                            host_uri: &uri,
                            host_language: language_name,
                            injection_language: &resolved.injection_language,
                            region_id: &resolved.region.region_id,
                            virtual_text: &resolved.virtual_content,
                            gaps: &resolved.gaps,
                        };
                        if external_error_sink.is_none() {
                            if matches!(
                                self.bridge
                                    .prepared_document_now_for_request(&target, input),
                                crate::lsp::bridge::PrepareLookup::Pending
                            ) {
                                prepare_skipped.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        } else if self.bridge.prepared_document(&target, input).await.is_err() {
                            count_request_errors(&request_error_sink, 1);
                        }
                    }
                    continue;
                }

                // Resolve strategy per-region so different injection languages can use
                // different strategies (e.g., Python=Preferred, Lua=All in the same host).
                let agg = self.resolve_aggregation_config(
                    language_name,
                    &resolved.injection_language,
                    "textDocument/diagnostic",
                );
                let strategy = agg.strategy;
                let region_ctx = DocumentRequestContext {
                    prepared: None,
                    uri: uri.clone(),
                    resolved: resolved.clone(),
                    host_text: Arc::clone(&host_text),
                    superseded: superseded.clone(),
                    region_end: None,
                    configs,
                    upstream_request_id: upstream_request_id.clone(),
                    priorities: agg.priorities,
                    strategy,
                    max_fan_out: agg.max_fan_out,
                    client_progress_token: None,
                };
                // The lifecycle pass has started every region's attempt
                // already: waiting for each in turn costs the slowest one.
                let region_ctx =
                    match crate::lsp::lsp_impl::bridge_context::prepare_request_context(
                        &self.bridge,
                        language_name,
                        region_ctx,
                    )
                    .await
                    {
                        Ok(region_ctx) => region_ctx,
                        Err(miss) => {
                            if prepare_miss_fails_pull(miss, external_error_sink.is_some()) {
                                count_request_errors(&request_error_sink, 1);
                            }
                            if miss == crate::lsp::bridge::PrepareMiss::Unanswered {
                                prepare_skipped.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            continue;
                        }
                    };
                let pool = Arc::clone(&pool);
                let task_sink = request_error_sink.clone();

                outer_join_set.spawn(async move {
                    collect_region_diagnostics(&region_ctx, pool, &task_sink).await
                });
            }

            // Cancellation is handled by the outer select dropping this
            // future (which drops the JoinSet, aborting region tasks).
            // Drained inline (rather than via collect_region_results_with_cancel)
            // so a PANICKED region task counts as a request failure: it dropped
            // its whole region from the answer, and a partial answer must not
            // read as clean to the pull-view lag check below.
            let mut collected: Vec<Diagnostic> = Vec::new();
            let mut panicked_regions = 0usize;
            while let Some(result) = outer_join_set.join_next().await {
                match result {
                    Ok(items) => collected.extend(items),
                    Err(join_err) => {
                        log::warn!("region task panicked: {join_err}");
                        panicked_regions += 1;
                    }
                }
            }
            count_request_errors(&request_error_sink, panicked_regions);
            collected
        };

        // Host layer (host-document-bridge): the host language's own servers
        // answer for the real URI; within-layer combine follows
        // `bridge._self.aggregation` (concatenated by default).
        let host_fut = async {
            match &host_ctx {
                Some(ctx) => {
                    collect_host_diagnostics(ctx, Arc::clone(&pool), &request_error_sink).await
                }
                None => Vec::new(),
            }
        };

        // Both layers fan out concurrently; the layer strategy decides the
        // combine. Cancel drops both in-flight layer futures. The RAII sweep
        // cleans stale upstream-registry entries on every exit (completion,
        // cancel, or the request future being dropped) — it fires only after
        // both layer futures are dropped/settled, so no live sharer of the
        // id can be wiped. Sweeping while dropped futures unwind is safe:
        // cancel forwarding captures its targets before notifying, and the
        // pool tolerates entries unregistered out of order.
        let _sweep = crate::lsp::lsp_impl::bridge_context::UpstreamRegistrySweepGuard::new(
            pool.clone(),
            upstream_request_id.clone(),
        );
        let combined = async { tokio::join!(virt_fut, host_fut) };
        let (mut virt_items, mut host_items) = match cancel_rx {
            Some(mut cancel_rx) => {
                tokio::select! {
                    biased;
                    _ = &mut cancel_rx => {
                        return Err(tower_lsp_server::jsonrpc::Error::request_cancelled());
                    }
                    result = combined => result,
                }
            }
            None => combined.await,
        };

        // pushFallback (Path B, #425): the live pulls above cover only
        // pull-driven servers (capability-gated). Fold in push-driven servers'
        // cached pushes so they also answer the client pull.
        self.fold_push_fallback_diagnostics(
            &uri,
            language_name,
            &virt_regions,
            host_ctx.as_ref(),
            &mut virt_items,
            &mut host_items,
        )
        .await;

        // Settle the failure tee: hand the caller's sink (CLI diagnose) the
        // total, and derive whether this pull's own fan-out was clean.
        let request_failures = internal_errors.load(std::sync::atomic::Ordering::Relaxed);
        if request_failures > 0
            && let Some(external) = &external_error_sink
        {
            external.fetch_add(request_failures, std::sync::atomic::Ordering::Relaxed);
        }
        let pull_clean = request_failures == 0;

        // Degraded-answer guard (the pull-side sibling of `republish`'s
        // geometry-unknown deferral): the bounded parse wait above can lapse
        // under load, or a reload can make the query/regions unavailable while the
        // aggregator holds live region pushes — the fold above then silently
        // skipped every cached `Region` slot, so this answer is missing whole
        // servers' diagnostics. A pull must respond (there is no "defer" for a
        // request), so serve the degraded set — but do NOT mark it served, and
        // record the per-host debt: the reparse loop's post-parse pass (or the
        // TOCTOU guard below) consumes it and requests the recovery refresh
        // (single-flighted, forced past the coverage gate) that brings the
        // client back to a full view, instead of the gap being masked until
        // the next edit.
        // Missing-virt evidence: an unreadable query with a tree, cached Region push
        // slots (mirrors `republish`'s `needs_geometry`) OR a non-empty
        // cached PullLayer — a pull-only injected server's diagnostics live
        // only there, and this answer's virt layer silently skipped them
        // just the same.
        let degraded_virt = virt_enabled
            && regions_unavailable
            && (snapshot.is_some()
                || self.diagnostics.has_region_slots(&uri)
                || self.diagnostics.has_nonempty_pull_layer(&uri));

        // The editor is about to receive the current merged set: advance `served` to
        // the version captured at entry, so the refresh gate stops treating those
        // changes as dirty (#497). Pure bookkeeping — never republishes — so this
        // can't beget a refresh.
        if degraded_virt {
            // The debt drives the post-parse recovery refresh (see
            // `DiagnosticAggregator::degraded_pulls`).
            self.diagnostics.record_degraded_pull(&uri, coverage_stamp);
            self.recover_degraded_pull(&uri);
        } else if prepare_skipped.load(std::sync::atomic::Ordering::Relaxed) {
            // Owed a refresh once the region's prepared text is sent (the
            // prepare resync settles the debt), not right away: a re-pull now
            // would find the region still waiting on its peer.
            self.bridge
                .owe_pull_after_prepare(&uri, prepare_answers_then);
        } else {
            // A failed/partial fan-out (`!pull_clean`) still advances the
            // coverage version but clears neither the pull-view lag nor the
            // degraded-pull debt — see `mark_pull_covered`.
            self.mark_pull_covered(&uri, coverage_stamp, pull_view_lag_stamp, pull_clean);
        }

        let items = combine_layer_diagnostics(&layer_cfg, virt_items, host_items);
        // Content-addressed result id over the canonically sorted items
        // (stateless): the client echoes the id it last received as
        // `previousResultId`; when the recomputed id matches, an UNCHANGED
        // report replaces the full item list. On a diagnostics-heavy host a
        // full report is ~1 MB (measured: ~2,235 items), and every
        // `workspace/diagnostic/refresh`-induced re-pull of a settled set
        // previously re-shipped all of it.
        let (items, result_id) = finalize_pull_items(items);
        if params.previous_result_id.as_deref() == Some(result_id.as_str()) {
            return Ok(unchanged_diagnostic_report(result_id));
        }
        Ok(make_diagnostic_report(items, result_id))
    }

    /// Recover after a degraded answer has recorded its debt.
    fn recover_degraded_pull(&self, uri: &Url) {
        // The pull's snapshot was captured before the fan-out/fold awaits,
        // so the parse may have landed — and the post-parse
        // debt consumer already run — in between, leaving this
        // freshly-recorded debt with no consumer until the next edit. If
        // geometry and queries are settled NOW, consume the debt here and fire the
        // recovery refresh ourselves. FORCED past the coverage gate (still
        // single-flighted): the debt itself proves the client just
        // received a non-covering answer, which the version-based gate
        // cannot see — an edit-race degradation leaves served == current
        // (no push-origin change), so a gated request would be suppressed
        // while the client displays the region-less set. `take` in each
        // consumer prevents duplicate recovery of the same debt; if the snapshot is
        // still absent, the parse that produces it has not run its
        // post-parse pass yet, so that pass will consume. Loop-bounded:
        // the refresh-induced re-pull sees the ready geometry, answers
        // covering, and clears everything.
        let current = self.documents.latest_snapshot(uri);
        let geometry_ready = current
            .as_ref()
            .and_then(|view| {
                view.slot
                    .snapshot
                    .as_ref()
                    .filter(|s| s.parsed_version == view.content_version)
            })
            .and_then(|snapshot| self.whole_document_regions(uri, snapshot))
            .is_some();
        if geometry_ready && self.diagnostics.take_degraded_pull(uri) {
            crate::lsp::lsp_impl::DiagnosticPublisher::new(self)
                .request_pull_diagnostic_refresh(true);
        } else if !geometry_ready && let Some(current) = current {
            // The initial read may have been tree-less even though its parse
            // already finished. Bind recovery to the document that exists NOW.
            crate::lsp::lsp_impl::DiagnosticPublisher::new(self)
                .retry_degraded_pull_after_reload(uri, current.slot.current_incarnation);
        }
    }

    /// A pull answered with a covering (non-degraded) report: advance the
    /// coverage `served` marker and — when the fan-out was CLEAN — clear any
    /// earlier degraded-pull debt and the pull-view lag up to the observed
    /// serial. A failed/partial fan-out is itself a non-covering view
    /// (CodeRabbit, PR #972): clearing the debt there would remove the
    /// post-parse recovery trigger, and clearing the lag would let the next
    /// unchanged prefetch absorb the healing refresh. `mark_served` stays
    /// unconditional (pre-existing #497 semantics: the editor did receive AN
    /// answer for this coverage version).
    ///
    /// All halves are scoped to the lifetimes/serials this pull observed. A
    /// pull that started before a close+reopen may neither mark the reopened
    /// lifetime served nor clear a debt recorded within it (#745).
    fn mark_pull_covered(
        &self,
        uri: &Url,
        coverage_stamp: Option<DiagnosticCoverageStamp>,
        pull_view_lag_stamp: Option<u64>,
        pull_clean: bool,
    ) {
        self.diagnostics.mark_served(uri, coverage_stamp);
        if !pull_clean {
            return;
        }
        self.diagnostics
            .forget_degraded_pull_from(uri, coverage_stamp);
        // The editor now holds the merged state recorded up to this pull's
        // entry, so the un-nudged pull-layer moves it observed are delivered —
        // the forwarded-refresh absorption may trust the recorded set again.
        // Serial-scoped like the stamped halves above: a lag recorded after
        // this pull began (including by a reopened lifetime, #745's defect
        // class) survives (see `pull_view_lag`).
        self.diagnostics
            .clear_pull_view_lag_up_to(uri, pull_view_lag_stamp);
    }

    /// pushFallback fold (Path B, #425): append push-driven servers' cached
    /// pushes to the per-layer pull results. The live pull already covers
    /// pull-driven servers (their native source), so only servers that do **not**
    /// advertise `diagnosticProvider` are folded — their cached pushes are their
    /// native source. Region pushes are transformed to host coordinates against
    /// the region's current offset; host pushes are already host-local.
    ///
    /// `host_ctx` is the live host pull's context — `Some` iff the host layer is
    /// in the method's priorities AND `bridge._self` is opted in with configured
    /// servers (capability is *not* required: a push-only `_self` server yields a
    /// host context whose live pull returns empty, and this fold supplies it).
    /// Its candidates and `priorities` also gate the folded host pushes, so the
    /// fold admits exactly the servers the live host pull resolved.
    ///
    /// Under a per-region `strategy = preferred`, the folded push-driven slots are
    /// *appended* after the region's live election rather than competing in it —
    /// consistent with Path A's concatenate-everything merge and the deferred
    /// per-source strategy fan-in (push-propagation-diagnostic-forwarding), not an
    /// election bug. For the same reason the fold applies `priorities` as
    /// membership only (#916) — a push-driven server the list omits is not
    /// folded, the same rule Path A's proactive merge applies under its own
    /// key — and neither the walk's order nor `maxFanOut` (see
    /// `priorities_admit`), until the deferred fan-in resolves the walk
    /// for both paths together.
    async fn fold_push_fallback_diagnostics(
        &self,
        host: &Url,
        language_name: &str,
        regions: &[crate::language::injection::ResolvedInjection],
        host_ctx: Option<&HostRequestContext>,
        virt_items: &mut Vec<Diagnostic>,
        host_items: &mut Vec<Diagnostic>,
    ) {
        // One snapshot drives both the candidate classification and the fold, so
        // a push arriving across the classifying `await` below cannot land in the
        // folded set while skipping classification (no TOCTOU double-count).
        let mut snapshot = self.diagnostics.snapshot(host);
        let candidates = push_slot_servers(&snapshot);
        if candidates.is_empty() {
            return; // no cached pushes for this host
        }
        // Classify live (static caps + dynamic registrations); fold only the
        // push-driven ones so a pull-driven server is not double-counted.
        let pull_driven = self.bridge.pool().pull_driven_servers(&candidates).await;
        // Per-region metadata `(region_id, injection_language, current
        // offset)`. The regions are the pull's own, kept (shared, not copied)
        // through its awaits: a cached push follows the text its connection
        // held, checked against the region's virtual text here (see
        // `BridgeCoordinator::place_held`), whether or not anything was
        // prepared when the pull began.
        let region_meta: Vec<RegionPushMeta> = regions
            .iter()
            .map(|r| {
                (
                    r.region.region_id.clone(),
                    r.injection_language.clone(),
                    RegionOffset::with_per_line_offsets(
                        r.region.line_range.start,
                        r.line_column_offsets.clone(),
                    ),
                )
            })
            .collect();

        // Load settings once: resolving per-region pushFallback in the loop and
        // the host gate below otherwise re-reads it N+1 times and could resolve
        // different regions against different snapshots if config is swapped
        // mid-request.
        let settings = self.settings_manager.load_settings();

        // Current offsets for the transform, keyed by region — built ONLY for
        // regions whose `pushFallback` is on (resolved once per distinct
        // injection language, since a document can hold many regions of one
        // language). A region without an offset is skipped by
        // `cached_push_diagnostics`, so this map doubles as the per-region
        // pushFallback gate — no separate set, no `region_id` clone.
        // The pull's own `priorities` allowlist gates the folded pushes too
        // (#916): a push-driven server the list omits must not reach the
        // editor through the fold any more than the live pull dispatches to it.
        // Keyed by borrowed region metadata (no clones), and skipped outright
        // when no region push is cached. A region without `pushFallback` needs
        // no check here: it gets no offset below, so the fold skips it anyway.
        if crate::lsp::diagnostic_cache::has_region_sources(&snapshot) {
            let injection_languages: HashMap<&str, &str> = region_meta
                .iter()
                .map(|(region_id, language, _)| (region_id.as_str(), language.as_str()))
                .collect();
            let mut allowlist = crate::lsp::lsp_impl::bridge_context::RegionPushAllowlist::new(
                &self.bridge,
                &settings,
                language_name,
                "textDocument/diagnostic",
            );
            retain_region_push_slots(&mut snapshot, |region_id, server| {
                injection_languages
                    .get(region_id)
                    .is_some_and(|language| allowlist.admits(language, server))
            });
        }

        let mut region_offsets = HashMap::new();
        // The language and virtual text place a slot through the text its
        // connection held (see `BridgeCoordinator::place_held`), needed only
        // once anything was prepared.
        let places_as_is = self.bridge.places_pushes_as_is();
        let region_texts: HashMap<&str, (&str, &str)> = if places_as_is {
            HashMap::new()
        } else {
            regions
                .iter()
                .map(|region| {
                    (
                        region.region.region_id.as_str(),
                        (
                            region.injection_language.as_str(),
                            region.virtual_content.as_str(),
                        ),
                    )
                })
                .collect()
        };
        let mut push_fallback_by_lang: HashMap<String, bool> = HashMap::new();
        for (region_id, injection_language, offset) in region_meta {
            // `get` on the common (cache-hit) path is a single lookup; only the
            // resolving miss touches the map again, moving the owned language key
            // in (no clone).
            let push_fallback = match push_fallback_by_lang.get(&injection_language) {
                Some(&fallback) => fallback,
                None => {
                    let fallback = resolve_aggregation_config_from_settings(
                        &settings,
                        language_name,
                        &injection_language,
                        "textDocument/diagnostic",
                    )
                    .push_fallback;
                    push_fallback_by_lang.insert(injection_language.clone(), fallback);
                    fallback
                }
            };
            if push_fallback {
                region_offsets.insert(region_id, offset);
            }
        }

        // Host `pushFallback` gate: the host layer participates AND pushFallback
        // is on for the host's diagnostic method. Then the same `priorities`
        // allowlist as the region fold above, over the host servers (#916) —
        // read from the live pull's own context rather than re-resolved.
        let host_admitted = host_ctx.filter(|_| {
            settings
                .resolve_host_language_settings(language_name)
                .is_some_and(|s| {
                    s.resolve_host_aggregation("textDocument/diagnostic")
                        .push_fallback
                })
        });

        let include = |source: &DiagnosticSource, server: &str| {
            // Pull-driven servers are excluded unconditionally: their native
            // source is the live pull above, which already gates on the same
            // capability AND on this method's `priorities`/`maxFanOut`. A
            // pull-driven server that `priorities` drops from the live fan-out is
            // therefore also dropped here — config-consistent, not a leak. (The
            // only lossy corner is a pull-driven server whose live pull times out
            // this cycle while holding a stale cached push; transient, and it
            // never hides a current diagnostic.)
            if pull_driven.contains(server) {
                return false; // covered by the live pull
            }
            match source {
                // A `Region` slot only reaches `include` when `region_offsets`
                // has its offset, i.e. its `pushFallback` is on, and after the
                // `priorities` retain above — both gates already applied;
                // nothing more to check beyond `pull_driven`.
                DiagnosticSource::Region(_) => true,
                DiagnosticSource::Host => host_admitted.is_some_and(|ctx| {
                    ctx.configs.iter().any(|c| c.server_name == server)
                        && priorities_admit(&ctx.priorities, server)
                }),
                DiagnosticSource::PullLayer => false,
            }
        };
        let place = |region_id: &str, slot: &crate::lsp::diagnostic_cache::SlotEntry| {
            if places_as_is {
                return crate::lsp::bridge::Presentation::AsIs;
            }
            match region_texts.get(region_id) {
                Some((language, virtual_text)) => self.bridge.place_held(
                    host,
                    language,
                    region_id,
                    virtual_text,
                    slot.held.as_ref(),
                ),
                None => crate::lsp::bridge::Presentation::Unavailable,
            }
        };
        let (region_push, host_push) =
            cached_push_diagnostics(host, snapshot, &region_offsets, place, include);
        virt_items.extend(region_push);
        host_items.extend(host_push);
    }
}

/// Combine per-layer diagnostic results by the cross-layer strategy
/// (cross-layer-aggregation): `concatenated` merges every participating
/// layer's items in `priorities` order; `preferred` returns the first
/// layer with a non-empty result. Native has no diagnostics contributor.
pub(crate) fn combine_layer_diagnostics(
    layer_cfg: &ResolvedLayerConfig,
    virt: Vec<Diagnostic>,
    host: Vec<Diagnostic>,
) -> Vec<Diagnostic> {
    let mut virt = Some(virt);
    let mut host = Some(host);
    let mut merged = Vec::new();
    for layer in &layer_cfg.priorities {
        let items = match layer {
            LayerSource::Virt => virt.take(),
            LayerSource::Host => host.take(),
            LayerSource::Native => None,
        };
        let Some(items) = items else { continue };
        match layer_cfg.strategy {
            AggregationStrategy::Concatenated => merged.extend(items),
            AggregationStrategy::Preferred => {
                if !items.is_empty() {
                    return items;
                }
            }
        }
    }
    merged
}

/// Collect diagnostics from the host layer's servers: a
/// `textDocument/diagnostic` pull with the real URI, combined across host
/// servers per `bridge._self.aggregation` (`ctx.strategy`).
pub(crate) async fn collect_host_diagnostics(
    ctx: &HostRequestContext,
    pool: Arc<LanguageServerPool>,
    request_error_sink: &RequestErrorSink,
) -> Vec<Diagnostic> {
    // Cancellation is handled by the caller dropping this future.
    match ctx.strategy {
        AggregationStrategy::Concatenated => {
            // Concatenated merges every layer, so a crashed/timed-out server is
            // a missing contribution — count each failure in-task. A partial
            // failure still yields `Done` (which discards the fan-in's own
            // count), and the drain is exhaustive, so in-task counting is both
            // necessary and deterministic here.
            let send = |t: HostFanOutTask| {
                let sink = request_error_sink.clone();
                async move {
                    let result = send_host_diagnostic_fan_out_request(t).await;
                    if result.is_err() {
                        count_request_errors(&sink, 1);
                    }
                    result
                }
            };
            match dispatch_host_concatenated(
                ctx,
                pool,
                send,
                None,
                Some("kakehashi::diagnostic"),
                // Surface panic failures (the in-task `send` counts I/O errors
                // only, and `Done` drops the fan-in's own tally) (#506).
                request_error_sink.as_deref(),
            )
            .await
            {
                FanInResult::Done(vecs) => vecs.into_iter().flatten().collect(),
                FanInResult::NoResult { .. } | FanInResult::Cancelled => Vec::new(),
            }
        }
        AggregationStrategy::Preferred => {
            // Preferred: the winning server is authoritative, so a non-winning
            // server's failure is irrelevant and must NOT be counted (counting
            // it in-task is also racy — the fan-in aborts losers without joining
            // them). Count only when no server won, from the fan-in result
            // (#487).
            let result = dispatch_host_preferred(
                ctx,
                pool,
                send_host_diagnostic_fan_out_request,
                |v: &Vec<Diagnostic>| !v.is_empty(),
                None,
            )
            .await;
            count_no_winner_errors(&result, request_error_sink);
            match result {
                FanInResult::Done(diagnostics) => diagnostics,
                FanInResult::NoResult { .. } | FanInResult::Cancelled => Vec::new(),
            }
        }
    }
}

/// Send a diagnostic request for a single fan-out task with timeout.
///
/// Shared by both concatenated and preferred dispatch strategies.
async fn send_diagnostic_fan_out_request(t: FanOutTask) -> std::io::Result<Vec<Diagnostic>> {
    let rid = t.region_id.clone();
    tokio::time::timeout(
        DIAGNOSTIC_REQUEST_TIMEOUT,
        t.pool.send_diagnostic_request(
            &t.server_name,
            &t.server_config,
            &t.uri,
            &t.injection_language,
            &t.region_id,
            t.offset,
            &t.virtual_content,
            t.upstream_id,
        ),
    )
    .await
    .unwrap_or_else(|_| {
        Err(std::io::Error::other(format!(
            "diagnostic request timed out for region {rid}"
        )))
    })
}

/// Send a host diagnostic request for a single fan-out task with timeout, with
/// **no** error counting. The caller counts per strategy: concatenated counts
/// every failure in-task (a missing merge contribution); preferred counts only
/// the no-winner case via [`count_no_winner_errors`] (#487).
async fn send_host_diagnostic_fan_out_request(
    t: HostFanOutTask,
) -> std::io::Result<Vec<Diagnostic>> {
    tokio::time::timeout(
        DIAGNOSTIC_REQUEST_TIMEOUT,
        t.pool.send_host_diagnostic_request(
            &t.server_name,
            &t.server_config,
            &crate::lsp::bridge::HostDocument {
                uri: &t.uri,
                language_id: &t.language_id,
                text: &t.text,
                revision: Some(t.revision),
            },
            serde_json::json!({ "textDocument": { "uri": t.uri.as_str() } }),
            t.upstream_id,
        ),
    )
    .await
    .unwrap_or_else(|_| {
        Err(std::io::Error::other(format!(
            "host diagnostic request timed out for {}",
            t.server_name
        )))
    })
}

/// Send one fan-out diagnostic request, counting a request-time failure into
/// `sink`. The fan-in's own `NoResult { errors }` count is discarded once any
/// server succeeds (a partial failure still yields `Done`), so counting here —
/// once per observed failure — is what lets CLI mode surface a downstream
/// server that crashed or timed out after becoming ready (mirrors the
/// formatting path).
/// `sink` is taken by value (an owned `Option<Arc<…>>`) so the returned future
/// is `'static`, as the fan-out dispatch requires.
async fn send_diagnostic_request_counting_errors(
    t: FanOutTask,
    sink: RequestErrorSink,
) -> std::io::Result<Vec<Diagnostic>> {
    let result = send_diagnostic_fan_out_request(t).await;
    if result.is_err() {
        count_request_errors(&sink, 1);
    }
    result
}

/// Dispatch diagnostics using the concatenated strategy (merge results from every server).
async fn dispatch_concatenated_diagnostics(
    region_ctx: &DocumentRequestContext,
    pool: Arc<LanguageServerPool>,
    sink: &RequestErrorSink,
) -> Vec<Diagnostic> {
    let result = dispatch_concatenated(
        region_ctx,
        pool,
        |t| send_diagnostic_request_counting_errors(t, sink.clone()),
        None, // cancel handled at outer level
        None, // no custom log_target
        // Panics unwind before the in-task counting above runs, and a
        // partial-success `Done` discards the fan-in's own tally, so surface
        // panic failures through the sink to keep exit 2 honest (#506).
        sink.as_deref(),
    )
    .await;

    match result {
        FanInResult::Done(vecs) => vecs.into_iter().flatten().collect(),
        FanInResult::NoResult { .. } | FanInResult::Cancelled => Vec::new(),
    }
}

/// Dispatch diagnostics using the preferred strategy (first non-empty response wins).
///
/// Under preferred the winning server's result is authoritative, so a
/// non-winning server's request failure is **not** counted toward CLI exit 2:
/// failures are recorded only when no server won, via [`count_no_winner_errors`]
/// on the fan-in result. This is deterministic — `NoResult` (no winner emerged)
/// drains every task, so its `errors` is the exhaustive count of the actual
/// failures (zero if the non-winners merely returned empty), whereas the racy
/// in-task counting it replaces could miss or catch a loser depending on when
/// the fan-in `abort_all`ed it (#487). The default `concatenated` strategy
/// still counts every failure in-task (each is a missing merge contribution).
/// The same fix applies to the formatting preferred path (tracked separately).
async fn dispatch_preferred_diagnostics(
    region_ctx: &DocumentRequestContext,
    pool: Arc<LanguageServerPool>,
    sink: &RequestErrorSink,
) -> Vec<Diagnostic> {
    let result = dispatch_preferred(
        region_ctx,
        pool,
        send_diagnostic_fan_out_request,
        |v: &Vec<Diagnostic>| !v.is_empty(),
        None, // cancel handled at outer level
    )
    .await;
    count_no_winner_errors(&result, sink);

    match result {
        FanInResult::Done(diagnostics) => diagnostics,
        FanInResult::NoResult { .. } | FanInResult::Cancelled => Vec::new(),
    }
}

/// Canonicalize a pull result and mint its content-addressed id: sort the
/// items deterministically (the fan-outs complete in arbitrary order, and the
/// hash needs canonical serialization; it also gives the editor a stable list
/// order, matching the publish path #423), then hash. One function so the
/// handler cannot hash unsorted items — an order-unstable id would make
/// `unchanged` reports silently never fire on multi-server hosts.
fn finalize_pull_items(mut items: Vec<Diagnostic>) -> (Vec<Diagnostic>, String) {
    crate::lsp::diagnostic_order::sort_diagnostics_deterministically(&mut items);
    let id = diagnostic_result_id(&items);
    (items, id)
}

/// Content-address a **sorted** pull result: the deterministic sort
/// ([`sort_diagnostics_deterministically`], applied by [`finalize_pull_items`]) makes the
/// serialization canonical, so the same logical set always hashes to the same
/// id and any field change produces a different one. The length suffix is
/// cheap insurance against a 64-bit collision making a changed set read as
/// unchanged (the same accepted trade as the bridge's `document_tracker`
/// content fingerprint). Stateless: the client echoes the id back as
/// `previousResultId` and the handler just recomputes — nothing to invalidate.
///
/// [`sort_diagnostics_deterministically`]: crate::lsp::diagnostic_order::sort_diagnostics_deterministically
fn diagnostic_result_id(items: &[Diagnostic]) -> String {
    let mut writer = crate::text::Fnv1aWriter::new();
    std::io::Write::write_all(&mut writer, b"[").expect("FNV writer is infallible");
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            std::io::Write::write_all(&mut writer, b",").expect("FNV writer is infallible");
        }
        // Keep peak canonicalization memory bounded to one diagnostic and
        // stream its JSON directly into the hash. If serialization ever fails,
        // fail open: a fresh id is safer than falsely reporting `unchanged`.
        if crate::lsp::diagnostic_order::write_diagnostic_canonical_json(&mut writer, item).is_err()
        {
            static UNHASHABLE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let nonce = UNHASHABLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return format!("unhashable-{nonce}-{}", items.len());
        }
    }
    std::io::Write::write_all(&mut writer, b"]").expect("FNV writer is infallible");
    format!("{:016x}-{}", writer.finish(), items.len())
}

/// Create a full diagnostic report from aggregated diagnostics. `result_id`
/// lets the client echo `previousResultId` on its next pull so an unchanged
/// set can be answered with [`unchanged_diagnostic_report`].
fn make_diagnostic_report(
    diagnostics: Vec<Diagnostic>,
    result_id: String,
) -> DocumentDiagnosticReportResult {
    DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(
        RelatedFullDocumentDiagnosticReport {
            full_document_diagnostic_report: FullDocumentDiagnosticReport {
                result_id: Some(result_id),
                items: diagnostics,
            },
            related_documents: None,
        },
    ))
}

/// Create an UNCHANGED diagnostic report: the client's `previousResultId`
/// matches the current set, so no items are re-shipped (LSP 3.17 pull
/// diagnostics).
fn unchanged_diagnostic_report(result_id: String) -> DocumentDiagnosticReportResult {
    DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Unchanged(
        RelatedUnchangedDocumentDiagnosticReport {
            unchanged_document_diagnostic_report: UnchangedDocumentDiagnosticReport { result_id },
            related_documents: None,
        },
    ))
}

/// Create an empty diagnostic report (full report with no items).
///
/// Deliberately carries no `resultId`: these are the early-return paths
/// (missing document, undetectable language, no participating layer) that
/// answer before any merge exists. A tiny Full-empty response costs nothing to
/// re-ship, and a client `previousResultId` can never match an absent id, so
/// the unchanged-report machinery simply doesn't engage here.
fn empty_diagnostic_report() -> DocumentDiagnosticReportResult {
    DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(
        RelatedFullDocumentDiagnosticReport {
            full_document_diagnostic_report: FullDocumentDiagnosticReport {
                result_id: None,
                items: Vec::new(),
            },
            related_documents: None,
        },
    ))
}

#[cfg(test)]
mod tests {

    #[test]
    fn an_unusable_prepare_answer_fails_only_the_cli_pull() {
        use crate::lsp::bridge::PrepareMiss;
        assert!(super::prepare_miss_fails_pull(PrepareMiss::Failed, true));
        assert!(super::prepare_miss_fails_pull(
            PrepareMiss::Unanswered,
            true
        ));
        assert!(!super::prepare_miss_fails_pull(PrepareMiss::Failed, false));
        assert!(super::prepare_miss_fails_pull(
            PrepareMiss::Unanswered,
            false
        ));
    }
    use super::*;
    use tower_lsp_server::ls_types::{Position, Range};

    fn diag(message: &str) -> Diagnostic {
        Diagnostic {
            range: Range::new(Position::new(0, 0), Position::new(0, 1)),
            message: message.to_string(),
            ..Default::default()
        }
    }

    fn layer_cfg(
        priorities: Vec<LayerSource>,
        strategy: AggregationStrategy,
    ) -> ResolvedLayerConfig {
        ResolvedLayerConfig {
            priorities,
            strategy,
        }
    }

    /// Rust settings with a `_self` host server `rust_ls` whose `priorities`
    /// under `method` admit only another server.
    fn rust_host_settings_excluding_under(
        method: &str,
    ) -> crate::config::settings::WorkspaceSettings {
        use crate::config::settings::{
            AggregationConfig, BridgeLanguageConfig, BridgeServerConfig, HOST_BRIDGE_KEY,
            LanguageSettings, WorkspaceSettings,
        };
        let server = BridgeServerConfig {
            cmd: Some(vec!["true".to_string()]),
            languages: Some(vec!["rust".to_string()]),
            initialization_options: None,
            workspace_markers: None,
            on_type_formatting_triggers: None,
            prefer_shared_instance: None,
            force_start: None,
            enabled: None,
            settings: None,
        };
        let self_bridge = BridgeLanguageConfig {
            enabled: Some(true),
            aggregation: Some(HashMap::from([(
                method.to_string(),
                AggregationConfig {
                    priorities: Some(vec!["other_ls".to_string()]),
                    ..Default::default()
                },
            )])),
        };
        WorkspaceSettings {
            auto_install: false,
            language_servers: HashMap::from([("rust_ls".to_string(), server)]),
            languages: HashMap::from([(
                "rust".to_string(),
                LanguageSettings {
                    bridge: Some(HashMap::from([(HOST_BRIDGE_KEY.to_string(), self_bridge)])),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn host_fold_admits_only_servers_the_pull_priorities_name() {
        // #916, host layer of the client-pull fold: a push-driven `_self`
        // server the `textDocument/diagnostic` priorities omit is not folded,
        // while an exclusion under the publish key leaves the fold alone.
        for (excluded_under, folded) in [
            ("textDocument/diagnostic", false),
            ("textDocument/publishDiagnostics", true),
        ] {
            let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
            let server = service.inner();
            server
                .settings_manager
                .apply_settings(rust_host_settings_excluding_under(excluded_under));
            let uri = Url::parse("file:///test/fold.rs").unwrap();
            server.documents.insert(
                uri.clone(),
                "fn main() {}".to_string(),
                Some("rust".to_string()),
                None,
            );
            server.diagnostics.record(
                &uri,
                DiagnosticSource::Host,
                "rust_ls".to_string(),
                Some(crate::lsp::bridge::ProgressConnectionId::for_test(1)),
                vec![diag("host push")],
            );
            let lsp_uri = crate::lsp::lsp_impl::url_to_uri(&uri).unwrap();
            let ctx = server
                .resolve_host_bridge_context_for_language(
                    &lsp_uri,
                    "textDocument/diagnostic",
                    "rust",
                )
                .expect("the host layer participates");

            let (mut virt, mut host) = (Vec::new(), Vec::new());
            server
                .fold_push_fallback_diagnostics(&uri, "rust", &[], Some(&ctx), &mut virt, &mut host)
                .await;
            assert_eq!(
                !host.is_empty(),
                folded,
                "host push with rust_ls excluded under {excluded_under}: {host:?}"
            );
        }
    }

    /// A pull folding an unprepared host's cached region pushes places them
    /// through its regions' own text whenever any region anywhere is
    /// prepared, read from the regions the pull kept rather than a copy taken
    /// only if something was prepared when it began: another host starting
    /// to prepare during the pull's awaits must not discard them.
    #[tokio::test]
    async fn a_pull_folds_an_unprepared_hosts_pushes_while_another_host_prepares() {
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
        // A push-only server bridged for the region's language.
        server
            .settings_manager
            .apply_settings(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: [(
                    "pusher".to_string(),
                    crate::lsp::bridge::test_helpers::devnull_config_for_language("rust"),
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            });
        server.diagnostics.record(
            &uri,
            crate::lsp::diagnostic_cache::DiagnosticSource::Region(region.region_id.clone()),
            "pusher".to_string(),
            None,
            vec![Diagnostic {
                message: "pushed".to_string(),
                ..Default::default()
            }],
        );
        // Another host's region is prepared.
        let other = url::Url::parse("file:///other.rs").unwrap();
        let target = crate::lsp::bridge::PrepareTarget {
            candidates: vec![crate::lsp::bridge::ResolvedServerConfig {
                server_name: "peer".to_string(),
                config: Arc::new(crate::config::settings::BridgeServerConfig {
                    cmd: Some(vec!["/nonexistent/kakehashi-prepare-peer".to_string()]),
                    ..Default::default()
                }),
            }]
            .into(),
            epoch: pool.prepare_epoch(),
        };
        let answer =
            serde_json::from_value(serde_json::json!({"segments": [{"type": "content"}]})).unwrap();
        server.bridge.answer_prepare_for_test(
            &target,
            crate::lsp::bridge::PrepareInput {
                host_uri: &other,
                host_language: "rust",
                injection_language: "rust",
                region_id: "01J0000000000000000000000Z",
                virtual_text: "a",
                gaps: &[],
            },
            crate::lsp::bridge::PrepareAnswer::Prepared(Arc::new(
                crate::lsp::bridge::apply_prepare_result(
                    "a",
                    &crate::lsp::bridge::VirtualLayout::single("a"),
                    Some(answer),
                )
                .unwrap(),
            )),
            true,
        );
        assert!(!server.bridge.places_pushes_as_is());
        let crate::lsp::lsp_impl::snapshot_read::SnapshotWait::Current(snapshot) = server
            .wait_for_current_snapshot(&uri, Duration::from_millis(200))
            .await
        else {
            panic!("parsed");
        };
        let regions = server.whole_document_regions(&uri, &snapshot).unwrap();
        let (mut virt, mut host) = (Vec::new(), Vec::new());
        server
            .fold_push_fallback_diagnostics(&uri, "rust", &regions, None, &mut virt, &mut host)
            .await;
        assert_eq!(virt.len(), 1, "{virt:?}");
    }

    #[test]
    fn combine_concatenated_merges_in_priority_order() {
        let cfg = layer_cfg(
            vec![LayerSource::Host, LayerSource::Virt, LayerSource::Native],
            AggregationStrategy::Concatenated,
        );
        let merged = combine_layer_diagnostics(&cfg, vec![diag("virt")], vec![diag("host")]);
        assert_eq!(
            merged
                .iter()
                .map(|d| d.message.as_str())
                .collect::<Vec<_>>(),
            vec!["host", "virt"],
            "items follow the layer priorities order"
        );
    }

    #[test]
    fn combine_concatenated_skips_omitted_layers() {
        let cfg = layer_cfg(vec![LayerSource::Virt], AggregationStrategy::Concatenated);
        let merged = combine_layer_diagnostics(&cfg, vec![diag("virt")], vec![diag("host")]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].message, "virt", "host omitted from priorities");
    }

    #[test]
    fn combine_preferred_first_nonempty_layer_wins() {
        let cfg = layer_cfg(
            vec![LayerSource::Virt, LayerSource::Host],
            AggregationStrategy::Preferred,
        );
        // Virt empty -> host wins
        let merged = combine_layer_diagnostics(&cfg, vec![], vec![diag("host")]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].message, "host");
        // Virt non-empty -> virt wins, host dropped
        let merged = combine_layer_diagnostics(&cfg, vec![diag("virt")], vec![diag("host")]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].message, "virt");
    }

    #[test]
    fn combine_empty_priorities_yields_nothing() {
        let cfg = layer_cfg(vec![], AggregationStrategy::Concatenated);
        assert!(combine_layer_diagnostics(&cfg, vec![diag("virt")], vec![diag("host")]).is_empty());
    }

    #[test]
    fn result_id_is_stable_across_fan_in_order() {
        // The pull's fan-outs complete in arbitrary order; `finalize_pull_items`
        // (the one function the handler goes through) must canonicalize
        // permutations of the same logical set to the same result id —
        // otherwise a client's previousResultId would never match on a
        // multi-server host and unchanged reports would silently never fire.
        // Deliberately feeds UNSORTED permutations so removing the sort inside
        // `finalize_pull_items` fails this test.
        let a = vec![diag("x"), diag("y"), diag("z")];
        let b = vec![diag("z"), diag("x"), diag("y")];
        let (sorted_a, id_a) = finalize_pull_items(a);
        let (sorted_b, id_b) = finalize_pull_items(b);
        assert_eq!(sorted_a, sorted_b, "the sort canonicalizes permutations");
        assert_eq!(id_a, id_b);
    }

    #[test]
    fn result_id_is_stable_across_deep_tie_order() {
        let with_data = |value| {
            let mut diagnostic = diag("same");
            diagnostic.data = Some(serde_json::json!({"nested": {"value": value}}));
            diagnostic
        };
        let first = with_data(1);
        let second = with_data(2);

        // These diagnostics tie on every cheap sort field and differ only in
        // nested data, so reversing them exercises the canonical tiebreaker.
        let (sorted_a, id_a) = finalize_pull_items(vec![first.clone(), second.clone()]);
        let (sorted_b, id_b) = finalize_pull_items(vec![second, first]);

        assert_eq!(sorted_a, sorted_b);
        assert_eq!(id_a, id_b);
    }

    #[test]
    fn result_id_streaming_hash_matches_the_materialized_form() {
        // `diagnostic_result_id` hashes one canonical item at a time to avoid a
        // ~1 MB array transient; it must stay byte-identical to hashing the
        // equivalent materialized canonical array.
        let items = vec![diag("x"), diag("y")];
        let materialized = format!(
            "[{},{}]",
            crate::lsp::diagnostic_order::canonical_json_string(&items[0]),
            crate::lsp::diagnostic_order::canonical_json_string(&items[1])
        );
        let expected = format!(
            "{:016x}-{}",
            crate::text::fnv1a_hash(&materialized),
            items.len()
        );
        assert_eq!(diagnostic_result_id(&items), expected);
    }

    #[test]
    fn result_id_ignores_json_object_insertion_order() {
        let with_data = |keys: [&str; 2]| {
            let mut diagnostic = diag("same");
            let mut data = serde_json::Map::new();
            for key in keys {
                data.insert(key.to_string(), serde_json::json!(1));
            }
            diagnostic.data = Some(serde_json::Value::Object(data));
            diagnostic
        };

        let first = vec![with_data(["z", "a"])];
        let second = vec![with_data(["a", "z"])];
        assert_ne!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap()
        );
        assert_eq!(diagnostic_result_id(&first), diagnostic_result_id(&second));
    }

    #[test]
    fn result_id_changes_with_any_content_change() {
        let base = vec![diag("x"), diag("y")];
        let mut changed_message = base.clone();
        changed_message[1].message = "y'".to_string();
        let mut changed_severity = base.clone();
        changed_severity[0].severity = Some(tower_lsp_server::ls_types::DiagnosticSeverity::ERROR);
        let shrunk = vec![diag("x")];

        let id = diagnostic_result_id(&base);
        assert_ne!(id, diagnostic_result_id(&changed_message));
        assert_ne!(id, diagnostic_result_id(&changed_severity));
        assert_ne!(id, diagnostic_result_id(&shrunk));
    }

    #[tokio::test]
    async fn degraded_pull_does_not_mark_the_change_served() {
        // The pull-side sibling of republish's geometry deferral: when the
        // bounded parse wait lapses (no snapshot) while the aggregator holds
        // live region pushes, the answer is missing whole servers' diagnostics
        // (the fold skips region slots without offsets). The answer must still
        // be served — a pull cannot defer — but it must NOT advance `served`,
        // and it records the per-host debt the post-parse pass consumes to
        // fire the recovery refresh that brings the client back to a full
        // view.
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
        let uri = Url::parse("file:///test/degraded_pull.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None, // tree pending: snapshot() is None
        );
        server.diagnostics.record(
            &uri,
            crate::lsp::diagnostic_cache::DiagnosticSource::Region("region-1".to_string()),
            "lua_ls".to_string(),
            Some(crate::lsp::bridge::ProgressConnectionId::for_test(1)),
            vec![diag("boom")],
        );
        server.diagnostics.bump_current(&uri);
        assert!(
            server.diagnostics.is_dirty(),
            "the push made the host dirty"
        );

        let params = DocumentDiagnosticParams {
            text_document: tower_lsp_server::ls_types::TextDocumentIdentifier {
                uri: "file:///test/degraded_pull.rs".parse().expect("uri"),
            },
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let report = server
            .diagnostic_impl(params)
            .await
            .expect("a degraded pull still answers");
        let DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) = report
        else {
            panic!("degraded answer is a full report");
        };
        assert!(
            full.full_document_diagnostic_report.items.is_empty(),
            "the region push cannot be folded without geometry (that's the degradation)"
        );
        assert!(
            server.diagnostics.is_dirty(),
            "a degraded answer must not advance `served` — the gap would be masked"
        );
        assert!(
            server.diagnostics.take_degraded_pull(&uri),
            "the degraded answer records the per-host debt that keys the post-parse recovery refresh"
        );
    }

    #[tokio::test]
    async fn reload_pull_does_not_mark_the_change_served() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
        let uri = Url::parse("file:///test/degraded_pull.rs").unwrap();
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse("fn main() {}", None).unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            Some(tree),
        );
        let _reload = crate::lsp::lsp_impl::ParserReloadGuard::begin(&server.parser_pool);
        server.cache.bump_semantic_token_generation();
        assert!(server.documents.get(&uri).unwrap().snapshot().is_some());
        server.diagnostics.record(
            &uri,
            crate::lsp::diagnostic_cache::DiagnosticSource::Region("region-1".to_string()),
            "lua_ls".to_string(),
            Some(crate::lsp::bridge::ProgressConnectionId::for_test(1)),
            vec![diag("boom")],
        );
        server.diagnostics.bump_current(&uri);
        assert!(
            server.diagnostics.is_dirty(),
            "the push made the host dirty"
        );

        let params = DocumentDiagnosticParams {
            text_document: tower_lsp_server::ls_types::TextDocumentIdentifier {
                uri: "file:///test/degraded_pull.rs".parse().expect("uri"),
            },
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let report = server
            .diagnostic_impl(params)
            .await
            .expect("a degraded pull still answers");
        let DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) = report
        else {
            panic!("degraded answer is a full report");
        };
        assert!(
            full.full_document_diagnostic_report.items.is_empty(),
            "the region push cannot be folded without geometry (that's the degradation)"
        );
        assert!(
            server.diagnostics.is_dirty(),
            "a degraded answer must not advance `served` — the gap would be masked"
        );
        assert!(
            server.diagnostics.take_degraded_pull(&uri),
            "the degraded answer records the per-host debt that keys the post-parse recovery refresh"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn reload_pull_refreshes_without_a_reparse() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
        let uri = Url::parse("file:///test/degraded_pull.rs").unwrap();
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse("fn main() {}", None).unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            Some(tree),
        );
        server
            .settings_manager
            .set_capabilities(tower_lsp_server::ls_types::ClientCapabilities {
                workspace: Some(tower_lsp_server::ls_types::WorkspaceClientCapabilities {
                    diagnostics: Some(
                        tower_lsp_server::ls_types::DiagnosticWorkspaceClientCapabilities {
                            refresh_support: Some(true),
                        },
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let reload_lock = crate::lsp::lsp_impl::lock_settings_reload().await;
        let reload = crate::lsp::lsp_impl::ParserReloadGuard::begin(&server.parser_pool);
        server.cache.bump_semantic_token_generation();
        assert!(server.documents.get(&uri).unwrap().snapshot().is_some());
        let params = DocumentDiagnosticParams {
            text_document: tower_lsp_server::ls_types::TextDocumentIdentifier {
                uri: "file:///test/degraded_pull.rs".parse().expect("uri"),
            },
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let report = server
            .diagnostic_impl(params)
            .await
            .expect("a degraded pull still answers");
        let DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) = report
        else {
            panic!("degraded answer is a full report");
        };
        assert!(
            full.full_document_diagnostic_report.items.is_empty(),
            "unsettled queries yield a degraded empty answer"
        );
        tokio::task::yield_now().await;
        // Recovery must survive reloads longer than the former 10-second budget.
        tokio::time::advance(Duration::from_secs(11)).await;
        tokio::task::yield_now().await;
        assert_eq!(server.diagnostics.metrics_snapshot().refreshes_requested, 0);
        drop(reload);
        drop(reload_lock);
        tokio::time::timeout(Duration::from_secs(1), async {
            while server.diagnostics.metrics_snapshot().refreshes_requested == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("settling queries must refresh even without a parse or previous diagnostics");
        assert!(
            !server.diagnostics.take_degraded_pull(&uri),
            "recovery consumes the debt"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn initially_unparsed_pull_recovers_after_parse_and_reload() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
        let uri = Url::parse("file:///test/degraded_pull.rs").unwrap();
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse("fn main() {}", None).unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            None,
        );
        let initial_snapshot = server
            .documents
            .latest_snapshot(&uri)
            .unwrap()
            .slot
            .snapshot;
        assert!(initial_snapshot.is_none());
        // The parse finishes and consumes any old debt while the pull is
        // still awaiting its host fan-out. This pull has not recorded debt yet.
        server
            .documents
            .update_document(uri.clone(), "fn main() {}".into(), Some(tree));
        assert!(!server.diagnostics.take_degraded_pull(&uri));
        server
            .settings_manager
            .set_capabilities(tower_lsp_server::ls_types::ClientCapabilities {
                workspace: Some(tower_lsp_server::ls_types::WorkspaceClientCapabilities {
                    diagnostics: Some(
                        tower_lsp_server::ls_types::DiagnosticWorkspaceClientCapabilities {
                            refresh_support: Some(true),
                        },
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let reload_lock = crate::lsp::lsp_impl::lock_settings_reload().await;
        let reload = crate::lsp::lsp_impl::ParserReloadGuard::begin(&server.parser_pool);
        server.cache.bump_semantic_token_generation();
        assert!(server.documents.get(&uri).unwrap().snapshot().is_some());
        // Query reload starts after that parse. The earlier tree-less answer
        // now records debt, so only the post-answer recovery can refresh it.
        server.diagnostics.record_degraded_pull(&uri, None);
        server.recover_degraded_pull(&uri);
        tokio::task::yield_now().await;
        assert_eq!(server.diagnostics.metrics_snapshot().refreshes_requested, 0);
        drop(reload);
        drop(reload_lock);
        tokio::time::timeout(Duration::from_secs(1), async {
            while server.diagnostics.metrics_snapshot().refreshes_requested == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("a parse that finished before debt registration must not strand recovery");
        assert!(
            !server.diagnostics.take_degraded_pull(&uri),
            "recovery consumes the debt"
        );
    }

    #[tokio::test]
    async fn diagnostic_routes_with_language_changed_during_snapshot_wait() {
        assert_snapshot_language_routing(crate::document::LanguageCheck::Record).await;
    }

    #[tokio::test]
    async fn diagnostic_routes_with_persistent_fallback_snapshot_language() {
        assert_snapshot_language_routing(crate::document::LanguageCheck::Expect(Some("rust")))
            .await;
    }

    async fn assert_snapshot_language_routing(language_check: crate::document::LanguageCheck<'_>) {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let server = service.inner();
        let registry = server.language.language_registry_for_parallel();
        registry.register("rust".into(), tree_sitter_rust::LANGUAGE.into());
        let lua: tree_sitter::Language = tree_sitter_lua::LANGUAGE.into();
        registry.register("lua".into(), lua.clone());
        let mut settings = (*server.settings_manager.load_settings()).clone();
        settings.languages.insert("lua".into(), serde_json::from_value(serde_json::json!({
            "layers": { "aggregation": { "textDocument/diagnostic": { "priorities": ["native"] } } }
        })).unwrap());
        server.settings_manager.apply_settings(settings);
        let uri = Url::parse("file:///redetected").unwrap();
        let text = "return 1";
        server
            .documents
            .insert(uri.clone(), text.into(), Some("rust".into()), None);
        server.diagnostics.bump_current(&uri);
        let params = DocumentDiagnosticParams {
            text_document: tower_lsp_server::ls_types::TextDocumentIdentifier {
                uri: uri.as_str().parse().unwrap(),
            },
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let mut request = Box::pin(server.diagnostic_impl(params.clone()));
        // Stop at the snapshot wait, after routing selected the old language.
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(request.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&lua).unwrap();
        let (incarnation, parsed_version) = {
            let doc = server.documents.get(&uri).unwrap();
            (doc.incarnation(), doc.content_version())
        };
        let installed = server.documents.install_parse(
            &uri,
            language_check,
            Arc::new(crate::document::snapshot::ParseSnapshot {
                text: Arc::from(text),
                tree: Some(parser.parse(text, None).unwrap()),
                language: Some("lua".into()),
                parsed_version,
                incarnation,
                injection_regions: None,
                regions: None,
                layer_trees: Arc::new(std::sync::OnceLock::new()),
            }),
        );
        assert!(installed.current);
        // With Lua's virt layer disabled, reload must not create degraded debt.
        // Using the entry Rust settings would instead skip unavailable regions
        // and keep coverage dirty. Expect also leaves the stored label as Rust.
        let _reload = crate::lsp::lsp_impl::ParserReloadGuard::begin(&server.parser_pool);
        assert!(request.await.is_ok());
        assert!(
            !server.diagnostics.is_dirty(),
            "the snapshot language disables virt"
        );
        assert!(!server.diagnostics.take_degraded_pull(&uri));
        server.diagnostics.bump_current(&uri);
        assert!(server.diagnostic_impl(params).await.is_ok());
        assert!(
            !server.diagnostics.is_dirty(),
            "subsequent pulls remain answerable"
        );
    }

    #[test]
    fn unchanged_report_carries_the_id_and_no_items() {
        let report = unchanged_diagnostic_report("abc-1".to_string());
        let serialized = serde_json::to_value(&report).expect("serializes");
        assert_eq!(serialized["kind"], "unchanged");
        assert_eq!(serialized["resultId"], "abc-1");
        assert!(
            serialized.get("items").is_none(),
            "an unchanged report re-ships no items"
        );
    }

    #[test]
    fn full_report_carries_the_result_id() {
        let report = make_diagnostic_report(vec![diag("x")], "abc-1".to_string());
        let serialized = serde_json::to_value(&report).expect("serializes");
        assert_eq!(serialized["kind"], "full");
        assert_eq!(serialized["resultId"], "abc-1");
        assert_eq!(serialized["items"].as_array().map(Vec::len), Some(1));
    }
}
