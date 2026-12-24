//! The off-ingress reparse loop of one server.

use std::sync::Arc;

use url::Url;

use super::coordinator::{
    DiagnosticPublisher, DiagnosticScheduler, InjectionCoordinator, ParseCoordinator,
};
use super::{Kakehashi, parse_scheduler};

/// Everything a scheduled reparse and its tree-dependent downstream need, owned
/// so that a caller without the server can schedule one.
pub(crate) struct ReparseLoop {
    parse: ParseCoordinator,
    injection: InjectionCoordinator,
    publisher: DiagnosticPublisher,
    diagnostic_scheduler: DiagnosticScheduler,
    diagnostics: Arc<crate::lsp::diagnostic_cache::DiagnosticAggregator>,
    documents: Arc<crate::document::DocumentStore>,
    scheduler: Arc<parse_scheduler::ParseScheduler>,
    shutdown: tokio_util::sync::CancellationToken,
}

impl ReparseLoop {
    pub(crate) fn new(server: &Kakehashi) -> Self {
        Self {
            parse: server.parse_coordinator(),
            injection: server.injection_coordinator(),
            publisher: DiagnosticPublisher::new(server),
            diagnostic_scheduler: server.diagnostic_scheduler(),
            diagnostics: Arc::clone(&server.diagnostics),
            documents: Arc::clone(&server.documents),
            scheduler: Arc::clone(&server.parse_scheduler),
            shutdown: server.shutdown_token.clone(),
        }
    }

    /// Schedule the **off-ingress** (re)parse of `uri` after a `did_change` applied
    /// the edit and made the current tree stale (per-document-parse-scheduler ADR). The parse runs
    /// in a spawned loop off the writer ticket, so `did_change` returns without
    /// waiting on it; the [`ParseScheduler`](parse_scheduler::ParseScheduler)
    /// coalesces a burst of edits into a single follow-up reparse over the latest
    /// text. The loop reparses, then runs the tree-dependent downstream work
    /// (injected-language processing + bridge `didChange` forwarding, then the
    /// diagnostic geometry re-merge), then loops if another edit arrived.
    ///
    /// Resurrection-safe with no teardown: the parse's non-inserting `install_parse` no-ops
    /// once a `didClose` removed the document, so a `Close` needs no actor
    /// coordination.
    pub(crate) fn schedule(self: &Arc<Self>, uri: Url, ticket: Option<u64>) {
        if !self.scheduler.schedule(&uri, ticket) {
            // A parse loop is already running for this document; it has been
            // marked dirty and will reparse the latest text when it finishes.
            return;
        }

        let this = Arc::clone(self);
        tokio::spawn(async move {
            let Self {
                parse,
                injection,
                publisher,
                diagnostic_scheduler,
                diagnostics,
                documents,
                scheduler,
                shutdown,
            } = &*this;
            // If the loop panics in its glue (the parse work-unit is already
            // panic-isolated by the compute pool), this guard clears the stuck
            // `parsing` entry on unwind so the next edit re-spawns rather than the
            // document wedging tree-less forever.
            let mut guard =
                parse_scheduler::ParseLoopGuard::new(Arc::clone(scheduler), uri.clone());

            // Stop the loop and clear the scheduler entry so a later edit re-spawns
            // (leaving the entry at `parsing: true` would wedge the URI — the same
            // failure the panic guard prevents). Used by the shutdown and
            // closed-document early exits, which bypass the normal `finish()`.
            let stop = |scheduler: &parse_scheduler::ParseScheduler,
                        guard: &mut parse_scheduler::ParseLoopGuard| {
                scheduler.clear(&uri);
                guard.disarm();
            };

            loop {
                // Stop promptly on server shutdown rather than running another
                // parse + injection/bridge round into a tearing-down bridge.
                if shutdown.is_cancelled() {
                    stop(scheduler, &mut guard);
                    break;
                }

                // Start the pass: clear `dirty` and take the latest ticket, so an
                // edit folded into this text doesn't trigger a redundant reparse and
                // a later edit still loops. (`flatten`: outer = entry present, inner
                // = the ticket.)
                let ticket = scheduler.start_pass(&uri).flatten();
                parse.reparse_latest(&uri, ticket).await;

                // If the document was closed during the parse, skip ALL downstream
                // work: process_injections / republish on a gone URI could re-publish
                // diagnostics that `didClose` just cleared (resurrecting them in the
                // editor) and act on removed state.
                if documents.get(&uri).is_none() {
                    stop(scheduler, &mut guard);
                    break;
                }

                // Re-check shutdown after the (awaited) parse and BEFORE the
                // downstream work: shutdown could have been requested while parsing,
                // and process_injections can spawn fresh eager bridge connections
                // that would escape `shutdown_all`'s snapshot.
                if shutdown.is_cancelled() {
                    stop(scheduler, &mut guard);
                    break;
                }

                // Tree-dependent downstream, in the order did_change ran it inline:
                // injected-language processing + forwarding, then geometry re-merge
                // (which re-anchors region push slots against the now-current
                // injection geometry).
                injection.process_injections(&uri, true).await;
                // This gate is the geometry-deferral's retry backstop —
                // `republish`'s `needs_geometry` is the same shared predicate
                // (`has_live_region_slots`), so a deferred publish always has
                // this retry (diagnostic_publisher.rs).
                if diagnostics.has_region_slots(&uri) {
                    publisher.republish(&uri).await;
                }
                // Degraded-pull recovery: a pull answered while THIS parse was
                // pending couldn't fold the region slots and skipped
                // `mark_served` — and no later event re-nudges a pull-first
                // client until the next push. The per-host debt (recorded by
                // that pull, consumed here exactly once) keys the recovery, so
                // an ordinary edit cycle — or an unrelated host being dirty —
                // never turns a parse pass into a refresh trigger. FORCED past
                // the coverage gate (still single-flighted): the debt proves
                // the client holds a non-covering answer, which the
                // version-based gate cannot see — an edit-race degradation
                // leaves served == current, so a gated request would be
                // suppressed while the client displays the region-less set.
                if diagnostics.take_degraded_pull(&uri) {
                    publisher.request_pull_diagnostic_refresh(true);
                }

                // Schedule the debounced diagnostic HERE, after the reparse published
                // a current tree — NOT in the did_change handler, where the tree has
                // just gone stale. `prepare_diagnostic_snapshot` returns `None` without
                // a tree (`Document::snapshot()` requires one), and a `None` snapshot
                // makes the debounce a no-op — skipping the on-edit host re-sync
                // (#431) that keeps a push-only `_self` host server's diagnostics
                // following edits. Running it post-parse captures a snapshot with the
                // fresh tree; the debounce coalesces across loop iterations.
                diagnostic_scheduler.schedule_debounced_diagnostic(uri.clone());

                if !scheduler.finish(&uri) {
                    // Normal exit: finish() removed the entry.
                    guard.disarm();
                    break;
                }
            }
        });
    }
}
