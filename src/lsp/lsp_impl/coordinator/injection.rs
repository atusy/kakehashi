use crate::text::terminal::escape_terminal_controls;
use std::collections::HashSet;

use url::Url;

use crate::document::DocumentStore;
use crate::error::LockResultExt;
use crate::language::injection::{InjectionResolver, collect_all_injections};
use crate::language::{DocumentParserPool, LanguageCoordinator, LanguageEvent};
use crate::lsp::auto_install::AutoInstallManager;
use crate::lsp::bridge::BridgeCoordinator;
use crate::lsp::bridge::coordinator::{BridgeInjection, EagerOpenPass};
use crate::lsp::cache::CacheCoordinator;
use crate::lsp::client::ClientNotifier;
use crate::lsp::diagnostic_cache::{DiagnosticAggregator, DiagnosticSource};
use crate::lsp::lsp_impl::Kakehashi;
use crate::lsp::settings_manager::SettingsManager;
use tower_lsp_server::Client;

use crate::lsp::lsp_impl::snapshot_read::mint_at_revision;
use crate::lsp::lsp_impl::{build_notifier, detect_document_language};

use super::InstallCoordinator;
use super::install::InstallCoordinatorDeps;

/// Keeps closed-document lock cleanup tied to the future's lifetime, including
/// cancellation while routing or waiting for a connection. This owns a lock
/// reference; the bridge acquires the mutex only around revision admission.
struct ReopenSideEffectLock<'a> {
    documents: &'a DocumentStore,
    uri: &'a Url,
    lock: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl<'a> ReopenSideEffectLock<'a> {
    fn new(documents: &'a DocumentStore, uri: &'a Url) -> Self {
        Self {
            documents,
            uri,
            lock: documents.side_effect_lock(uri),
        }
    }
}

impl Drop for ReopenSideEffectLock<'_> {
    fn drop(&mut self) {
        if self.documents.get(self.uri).is_none() {
            self.documents
                .remove_side_effect_lock_if_unshared(self.uri, &self.lock);
        }
    }
}

#[derive(Clone, Copy)]
enum InjectionTarget {
    Incarnation(u64),
    Parsed(super::parse::ParseLineage),
}

impl InjectionTarget {
    fn matches(self, document: &crate::document::Document) -> bool {
        match self {
            Self::Incarnation(incarnation) => document.incarnation() == incarnation,
            Self::Parsed(lineage) => lineage.matches(document) && document.has_current_tree(),
        }
    }
}

/// `Clone` is a cheap refcount bump of the shared coordinators (every field is a
/// `Client` / `Arc<_>` / `AutoInstallManager`, all `Clone`); it lets
/// `process_injections` hand an owned handle to a spawned off-ingress install task.
#[derive(Clone)]
pub(crate) struct InjectionCoordinator {
    client: Client,
    language: std::sync::Arc<LanguageCoordinator>,
    parser_pool: std::sync::Arc<std::sync::Mutex<DocumentParserPool>>,
    compute_pool: std::sync::Arc<crate::compute_pool::ComputePool>,
    documents: std::sync::Arc<DocumentStore>,
    cache: std::sync::Arc<CacheCoordinator>,
    settings_manager: std::sync::Arc<SettingsManager>,
    auto_install: AutoInstallManager,
    bridge: std::sync::Arc<BridgeCoordinator>,
    diagnostics: std::sync::Arc<DiagnosticAggregator>,
    publisher: super::DiagnosticPublisher,
    settle_retry_waiters: crate::lsp::lsp_impl::settle_retry::SettleRetryWaiters,
    shutdown: tokio_util::sync::CancellationToken,
}

/// Who looks a document's prepare answer up while resolving injections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrepareHolder {
    /// The lifecycle pass, or a save at the saved version, under the
    /// document's side effect lock: the document is held on this input until its
    /// answer lands, which syncs the host.
    LifecyclePass,
    /// Anything else (a re-open sweep, a recovery probe): it reads the
    /// answer, or starts the attempt, without moving what the document is
    /// held on.
    Probe,
}

/// What one injection pass over a host did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InjectionPass {
    /// Every send it made could be queued (`false` also when the pass did
    /// nothing: the document is gone, has no detected language, or is not
    /// the lifetime it was asked for).
    pub(crate) synchronized: bool,
    /// Its regions could be looked at (not, during a reload): a pass that
    /// could not look deferred its work to a retry that only syncs
    /// documents.
    pub(crate) looked: bool,
    /// The revision of the host it synced, which what it sent describes.
    pub(crate) revision: Option<crate::lsp::bridge::HostRevision>,
}

/// The injections to send downstream: all but the held ones (see
/// `BridgeInjection::held`). A pool that prepares nothing holds none, so
/// its injections are passed through without a scan.
pub(crate) fn sendable_injections(
    prepares: bool,
    injections: Vec<BridgeInjection>,
) -> Vec<BridgeInjection> {
    if !prepares {
        return injections;
    }
    injections
        .into_iter()
        .filter(|injection| !injection.held)
        .collect()
}

/// `injection` as the lifecycle pass presents it under its prepare
/// `lookup`: as is, the prepared text with its map, or held.
fn presented_injection(
    mut injection: BridgeInjection,
    lookup: crate::lsp::bridge::PrepareLookup,
) -> BridgeInjection {
    match lookup {
        crate::lsp::bridge::PrepareLookup::Answered(crate::lsp::bridge::PrepareAnswer::AsIs) => {}
        crate::lsp::bridge::PrepareLookup::Answered(
            crate::lsp::bridge::PrepareAnswer::Prepared(prepared),
        ) => {
            injection.content = prepared.text.clone();
            injection.prepared = Some(std::sync::Arc::clone(&prepared.map));
        }
        crate::lsp::bridge::PrepareLookup::Answered(
            crate::lsp::bridge::PrepareAnswer::Unusable,
        )
        | crate::lsp::bridge::PrepareLookup::Pending => {
            injection.content = String::new();
            injection.held = true;
        }
    }
    injection
}

/// What a bounded wait for a current tree actually found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ParseWait {
    /// The tree matches the document's content.
    Current,
    /// The document was closed; there is nothing to wait for.
    Gone,
    /// The budget expired with the tree still trailing or absent.
    Unsettled,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReopenSnapshotState {
    Gone,
    Current,
    Changed,
}

/// Inputs whose identity must survive from injection discovery to repair.
/// Query reloads can change regions without editing the document, and a
/// prepare epoch move can change what its regions are sent as.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReopenRevision {
    document: crate::lsp::bridge::HostRevision,
    query_generation: u64,
    /// The prepare epoch the regions' answers were looked up under: after
    /// it moves, the resync pass sends what the new one gives, and an open
    /// with an answer from before would overwrite it.
    prepare_epoch: u64,
}

impl InjectionCoordinator {
    pub(crate) fn new(server: &Kakehashi) -> Self {
        Self {
            client: server.client.clone(),
            language: std::sync::Arc::clone(&server.language),
            parser_pool: std::sync::Arc::clone(&server.parser_pool),
            compute_pool: std::sync::Arc::clone(&server.compute_pool),
            documents: std::sync::Arc::clone(&server.documents),
            cache: std::sync::Arc::clone(&server.cache),
            settings_manager: std::sync::Arc::clone(&server.settings_manager),
            auto_install: server.auto_install.clone(),
            bridge: std::sync::Arc::clone(&server.bridge),
            diagnostics: std::sync::Arc::clone(&server.diagnostics),
            publisher: super::DiagnosticPublisher::new(server),
            settle_retry_waiters: server.settle_retry_waiters.clone(),
            shutdown: server.shutdown_token.clone(),
        }
    }

    /// Send didClose for invalidated virtual documents.
    ///
    /// Region IDs invalidated by edits touching their START orphan their virtual
    /// documents downstream; this delegates their didClose to the
    /// BridgeCoordinator and evicts their diagnostic slots (the injection-token
    /// cache is content-addressed and needs no per-ULID eviction — see below).
    /// Never-opened documents are skipped automatically (no didOpen was sent).
    pub(crate) async fn close_invalidated_virtual_docs(
        &self,
        host_uri: &Url,
        invalidated_ulids: &[ulid::Ulid],
    ) {
        if invalidated_ulids.is_empty() {
            return;
        }

        // No token-cache eviction here: the injection-token cache is
        // content-addressed (no ULID keys), self-validating on read, and
        // swept by populate's live-hash retain.
        self.bridge
            .close_invalidated_docs(host_uri, invalidated_ulids)
            .await;

        // Evict each invalidated region's diagnostic slots from the cache (#424) —
        // AFTER `close_invalidated_docs` removed the virtual-doc tracking, so a
        // racing queued push can no longer resolve the orphaned region's URI and
        // recreate the slot we just evicted. The merge already *skips* a region with
        // no current offset, so the editor never sees stale diagnostics; this
        // reclaims the lingering slot on the edit that orphaned it.
        // Their prepare lookups go too, with the prepare layer only: without
        // it the ids are not collected for nothing.
        if self.bridge.pool().prepares() {
            let region_ids: Vec<String> =
                invalidated_ulids.iter().map(ToString::to_string).collect();
            self.bridge.forget_prepared_regions(host_uri, &region_ids);
            for region_id in region_ids {
                self.diagnostics
                    .evict_source(host_uri, &DiagnosticSource::Region(region_id));
            }
        } else {
            for ulid in invalidated_ulids {
                self.diagnostics
                    .evict_source(host_uri, &DiagnosticSource::Region(ulid.to_string()));
            }
        }
    }

    /// Close the virtual documents of regions the current tree no longer has,
    /// forget their prepare answers, and evict their diagnostic slots.
    ///
    /// [`Self::close_invalidated_virtual_docs`] acts on the edit, before the
    /// reparse, and closes the regions whose START the edit touched. Every
    /// other region keeps its id only if the reparsed node lands where the
    /// tracker predicted; one that does not is minted anew, and its old id is
    /// named by no edit. `injections` is what the current tree has, so every
    /// open document outside it belongs to such a region. Like the replaced-
    /// language close it sits after `cancel_eager_open`, so an older pass's
    /// eager task cannot reopen what this closes.
    ///
    /// Eviction follows the tracker removal for the reason given there. The
    /// merge already skips a region with no current offset, but something has
    /// to publish that merge: the reparse loop republishes only while a region
    /// slot remains, so evicting the last one (a reload that drops the
    /// injection query leaves no region at all) would leave its diagnostics in
    /// the editor. A pass that evicted anything therefore publishes the
    /// retraction itself, detached as [`Self::retract_deselected_docs`] does
    /// and for the same reason; a pass that evicted nothing publishes nothing.
    async fn close_orphaned_virtual_docs(&self, uri: &Url, injections: &[BridgeInjection]) {
        let orphaned = self.bridge.close_orphaned_docs(uri, injections).await;
        // Their prepare lookups go too, as on every other region close, with
        // the prepare layer only. Before the eviction return: a region may
        // hold an answer but no diagnostic slot.
        if self.bridge.pool().prepares() && !orphaned.is_empty() {
            let region_ids: Vec<String> = orphaned.iter().cloned().collect();
            self.bridge.forget_prepared_regions(uri, &region_ids);
        }
        let mut evicted = false;
        for region_id in orphaned {
            evicted |= self
                .diagnostics
                .evict_source(uri, &DiagnosticSource::Region(region_id));
        }
        if !evicted {
            return;
        }
        let publisher = self.publisher.clone();
        let host = uri.clone();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            if !shutdown.is_cancelled() {
                publisher.publish_retraction(&host, true).await;
            }
        });
    }

    /// Close the virtual documents current settings no longer route to their
    /// server, and take their pushed diagnostics out of the editor (#917).
    ///
    /// Runs in every pass that could look at the document's injections, even
    /// one that finds none, so a settings publication reaches open documents
    /// through the reparse it schedules — no edit needed — and a re-enabled
    /// language is reopened by the same pass's eager open. It sits after `cancel_eager_open` for the same reason the
    /// replaced-language close does: an older pass's eager task must not
    /// reopen what this closes.
    ///
    /// The slots are evicted after the tracker removal, so a push that
    /// resolves its URI after the close can no longer re-record them. A push
    /// that resolved it just before still can, as can one for a URI a
    /// still-selected server holds; #916 gates pushes by selection. The
    /// publish is detached: this pass holds the document's lifecycle lock, and
    /// an editor publish must not stall the next pass.
    async fn retract_deselected_docs(&self, uri: &Url, host_language: &str) {
        let settings = self.settings_manager.load_settings();
        let deselected = self
            .bridge
            .close_deselected_docs(&settings, host_language, uri)
            .await;
        if deselected.is_empty() {
            return;
        }
        let evicted = self.diagnostics.evict_region_servers(uri, &deselected);
        let publisher = self.publisher.clone();
        let host = uri.clone();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            // Nothing to tell an editor the server is leaving.
            if !shutdown.is_cancelled() {
                publisher.publish_retraction(&host, evicted).await;
            }
        });
    }

    /// Resolve all injection regions for a document, with stable region IDs from
    /// `NodeTracker` (lazy-node-identity-tracking). Empty Vec when nothing matches.
    ///
    /// Lock safety: the document store lock is held only long enough to clone the
    /// tree and text, then released before the tree traversal — no DashMap deadlock risk.
    /// `None` when the host language's injection query is not in the store
    /// — a lazy load or a reload still swapping queries in — so the caller
    /// can tell "could not look" from "looked and found none": the re-open
    /// sweep must not report a document repaired on the former.
    pub(crate) fn resolve_injection_data(
        &self,
        uri: &Url,
        host_language: &str,
    ) -> Option<Vec<BridgeInjection>> {
        self.resolve_injection_data_as(uri, host_language, PrepareHolder::Probe)
    }

    /// [`Self::resolve_injection_data`] as `holder` looks the documents'
    /// prepare answers up: only the lifecycle pass, or a save at the saved
    /// version, under the document's side effect lock, holds each document on the
    /// input it resolves. A probe off that
    /// lock reading an older snapshot would otherwise move what a document
    /// is held on back to an older input, whose answer then resyncs nothing.
    fn resolve_injection_data_as(
        &self,
        uri: &Url,
        host_language: &str,
        holder: PrepareHolder,
    ) -> Option<Vec<BridgeInjection>> {
        // A reload in progress makes nothing below evidence — not even the
        // snapshot fast path: a parse that checked its parser out just before
        // the reload began can publish regions derived from the OLD query
        // under the transitional generation, which the stamp check accepts.
        let reload_in_progress = || {
            self.parser_pool
                .lock()
                .recover_poison("InjectionCoordinator::resolve_injection_data")
                .reload_in_progress()
        };
        if reload_in_progress() {
            return None;
        }
        // Nor is anything evidence before the language's parser is published
        // (queries land first): regions a prior lifetime's parser derived, or
        // an inline run of a query the published parser may not pair with,
        // would let the sweep report a document repaired from unsettled
        // state. The generation is read around the parser and query reads so
        // a reload starting in between shows.
        let generation_before = self.cache.semantic_token_generation();
        if !self.language.has_parser_available(host_language) {
            return None;
        }
        // Re-asked right before every successful answer: a reload that
        // begins after the checks above (a finished install does not even
        // invalidate documents) would otherwise turn regions read from
        // the old query into evidence.
        let settled =
            || !reload_in_progress() && self.cache.semantic_token_generation() == generation_before;
        // Fast path (parse-snapshot ADR §3, never discover twice): the parse
        // pass that scheduled this downstream already derived the bridge
        // regions from its single injection-query run and published them on
        // the snapshot. Consume them when the snapshot is CURRENT — this
        // downstream runs right after the publish, so it virtually always is;
        // a raced edit falls back to the inline resolution below (which reads
        // the live tree, exactly as before).
        if let Some(regions) = self.documents.current_bridge_regions(
            uri,
            host_language,
            self.cache.semantic_token_generation(),
        ) {
            let injection =
                |region: &crate::document::injections::DiscoveredBridgeRegion| BridgeInjection {
                    language: region.language.clone(),
                    region_id: region.region_id.clone(),
                    content: region.content.clone(),
                    held: false,
                    prepared: None,
                };
            if self.bridge.pool().prepares() {
                let regions: Vec<_> = regions
                    .iter()
                    .map(|region| (injection(region), std::sync::Arc::clone(&region.gaps)))
                    .collect();
                return settled()
                    .then(|| self.prepared_bridge_injections(uri, host_language, regions, holder));
            }
            let injections: Vec<_> = regions.iter().map(injection).collect();
            // Without the prepare layer every document goes as is.
            return settled().then_some(injections);
        }

        // `None` below means "could not be looked at", which the re-open sweep
        // must tell apart from "has nothing" — the latter releases commands.
        //
        // The parser check above and the query read are two reads of state a
        // settings reload swaps in place (registry, then query store, under
        // the reload guard). A pair straddling that swap could combine the old
        // parser with a not-yet-published query and read as definitive, so a
        // reload in progress — or one that started between the reads, which
        // the generation bump reveals — makes the whole answer undeterminable.
        let injection_query = self.language.injection_query(host_language);
        if !settled() {
            return None;
        }
        // Tree, text, language and lifetime from ONE current snapshot: the
        // legacy document's tree can already be a replacement parse's while
        // the current snapshot (and the language the caller screened) is
        // still the previous one, and running one language's query against
        // the other's tree would answer empty as if it had looked.
        let Some(view) = self.documents.latest_snapshot(uri) else {
            return Some(Vec::new());
        };
        let Some(snapshot) = view
            .slot
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.parsed_version == view.content_version)
        else {
            // Trailing or never parsed: could not look.
            return None;
        };
        if snapshot.language.as_deref() != Some(host_language) {
            // A re-detection between the caller's screen and this read also
            // invalidates a no-query answer for the old language.
            return None;
        }
        let Some(injection_query) = injection_query else {
            // Queries are published before the parser, so a visible parser
            // with no injection query is definitive for THIS host language.
            return settled().then(Vec::new);
        };
        let Some(tree) = snapshot.tree.clone() else {
            // No tree under a published parser: the parse of this text ended
            // without one, or an install released the waiting readers before
            // the parse. The document could not be looked at.
            return None;
        };
        let text = std::sync::Arc::clone(&snapshot.text);
        let incarnation = snapshot.incarnation;
        let Some(regions) =
            collect_all_injections(&tree.root_node(), &text, Some(injection_query.as_ref()))
        else {
            return settled().then(Vec::new);
        };

        if regions.is_empty() {
            return settled().then(Vec::new);
        }

        // An edit can have landed since the snapshot was read. The coordinates
        // are then those of a text the tracker has moved on from.
        let resolved = mint_at_revision(
            &self.documents,
            self.bridge.node_tracker(),
            uri,
            incarnation,
            snapshot.parsed_version,
            |mint_epoch| {
                InjectionResolver::resolve_from_regions_at_epoch(
                    &self.language,
                    self.bridge.node_tracker(),
                    uri,
                    &regions,
                    &text,
                    incarnation,
                    mint_epoch,
                )
            },
        )?;
        let injection = |region: crate::language::injection::ResolvedInjection| BridgeInjection {
            language: region.injection_language,
            region_id: region.region.region_id,
            content: region.virtual_content,
            held: false,
            prepared: None,
        };
        if !self.bridge.pool().prepares() {
            // Without the prepare layer every document goes as is.
            return settled().then(|| resolved.into_iter().map(injection).collect());
        }
        let resolved = resolved
            .into_iter()
            .map(|region| {
                let gaps = std::sync::Arc::clone(&region.gaps);
                (injection(region), gaps)
            })
            .collect();
        settled().then(|| self.prepared_bridge_injections(uri, host_language, resolved, holder))
    }

    /// [`Self::prepared_bridge_injection`] for each of a settled resolution's
    /// documents: only once it is known to stand, so a resolution discarded
    /// as unsettled neither moves what the lifecycle pass holds a document on
    /// nor starts an attempt for text no pass sends.
    fn prepared_bridge_injections(
        &self,
        uri: &Url,
        host_language: &str,
        regions: Vec<(
            BridgeInjection,
            std::sync::Arc<[crate::language::injection::VirtualGap]>,
        )>,
        holder: PrepareHolder,
    ) -> Vec<BridgeInjection> {
        regions
            .into_iter()
            .map(|(injection, gaps)| {
                self.prepared_bridge_injection(uri, host_language, injection, &gaps, holder)
            })
            .collect()
    }

    /// The bridge payload for one resolved virtual document: its text as
    /// downstream servers must see it. When the pair has prepare candidates
    /// that is the prepared text — or, while the peer has not answered (or
    /// failed), nothing: the injection is `held`, kept open where it is open
    /// but not sent. The answer's arrival syncs the host again.
    fn prepared_bridge_injection(
        &self,
        uri: &Url,
        host_language: &str,
        injection: BridgeInjection,
        gaps: &[crate::language::injection::VirtualGap],
        holder: PrepareHolder,
    ) -> BridgeInjection {
        let Some(target) = self
            .bridge
            .prepare_target(host_language, &injection.language)
        else {
            // Sent as is: whatever was prepared for it no longer describes it
            // (every candidate stopped advertising, say). Forgotten by the
            // holder alone: a probe off the side effect lock may have found no target
            // before a peer was enabled and the lifecycle pass looked the
            // region up under it, and would delete that newer lookup, leaving
            // the document held with nothing to answer it.
            if holder == PrepareHolder::LifecyclePass {
                self.bridge.forget_prepared_region(
                    uri,
                    Some(&injection.language),
                    &injection.region_id,
                );
            }
            return injection;
        };
        let input = crate::lsp::bridge::PrepareInput {
            host_uri: uri,
            host_language,
            injection_language: &injection.language,
            region_id: &injection.region_id,
            virtual_text: &injection.content,
            gaps,
        };
        let lookup = match holder {
            PrepareHolder::LifecyclePass => self.bridge.prepared_document_now(&target, input),
            PrepareHolder::Probe => self
                .bridge
                .prepared_document_now_for_request(&target, input),
        };
        presented_injection(injection, lookup)
    }

    /// Hold `uri`'s held injections whose pair a peer is known to prepare
    /// (see `LanguageServerPool::hold_latest_virtual_content`): no request
    /// opens one with text as is (whether its peer failed one is read from
    /// the registry, see `LanguageServerPool::prepare_failed`). By
    /// whoever holds the documents on their inputs (the lifecycle pass, a
    /// save at the saved version), under the side effect lock. Returns the held
    /// regions, for [`Self::close_unprepared_held`]. Nothing is held
    /// without the prepare layer: no scan.
    pub(crate) fn publish_holds<'a>(
        &self,
        uri: &Url,
        incarnation: u64,
        host_language: &str,
        injections: &'a [BridgeInjection],
    ) -> Vec<(&'a str, &'a str)> {
        if !self.bridge.pool().prepares() {
            return Vec::new();
        }
        let held: Vec<(&str, &str)> = injections
            .iter()
            .filter(|injection| {
                injection.held
                    && self
                        .bridge
                        .prepare_peer_known(host_language, &injection.language)
            })
            .map(|injection| (injection.language.as_str(), injection.region_id.as_str()))
            .collect();
        for (language, region_id) in &held {
            self.bridge
                .pool()
                .hold_latest_virtual_content(uri, incarnation, language, region_id);
        }
        held
    }

    /// Close the documents of `held` (see [`Self::publish_holds`]) whose
    /// servers still hold the text sent before their pair gained a peer:
    /// held documents keep the text sent last, which for them is
    /// unprepared, and a prepared pair never bridges unprepared text.
    ///
    /// The closed servers' diagnostics are taken out of the editor as
    /// [`Self::retract_deselected_docs`] takes them: the region stays live,
    /// so the merge keeps placing its slots and nothing else drops what the
    /// editor shows, and the pass may be a prepare resync, which no editor
    /// event and, for a retry, no collection follows. Detached for the same
    /// reason: the caller holds the document's side effect lock.
    pub(crate) async fn close_unprepared_held(&self, uri: &Url, held: &[(&str, &str)]) {
        if held.is_empty() {
            return;
        }
        // Only the closed servers' slots: another server may hold the same
        // region prepared, its diagnostics valid.
        let closed = self.bridge.close_unprepared_held_docs(uri, held).await;
        if closed.is_empty() {
            return;
        }
        let evicted = self.diagnostics.evict_region_servers(uri, &closed);
        let publisher = self.publisher.clone();
        let host = uri.clone();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            if !shutdown.is_cancelled() {
                publisher.publish_retraction(&host, evicted).await;
            }
        });
    }

    /// Process injected languages: resolve injection data, optionally forward didChange,
    /// auto-install missing parsers, and eagerly open virtual documents.
    ///
    /// Resolves injection data once and reuses it across all three steps. Must be
    /// called AFTER parse_document so the AST is available.
    pub(crate) async fn process_injections(&self, uri: &Url, forward_did_change: bool) {
        let _ = self
            .process_injections_after_lifecycle_lock(
                uri,
                forward_did_change,
                None,
                std::future::ready(()),
            )
            .await;
    }

    /// [`Self::process_injections`] forwarding didChange, for a resync after
    /// prepare answers: it also forwards a save the host's held regions
    /// missed to those it now sends (see [`InjectionPass`]).
    pub(crate) async fn process_injections_for_resync(&self, uri: &Url) -> InjectionPass {
        self.run_injection_pass(uri, true, None, std::future::ready(()), true)
            .await
    }

    pub(crate) async fn process_injections_for_incarnation(
        &self,
        uri: &Url,
        forward_did_change: bool,
        incarnation: u64,
    ) -> bool {
        self.process_injections_after_lifecycle_lock(
            uri,
            forward_did_change,
            Some(InjectionTarget::Incarnation(incarnation)),
            std::future::ready(()),
        )
        .await
    }

    pub(crate) async fn process_injections_for_parse(
        &self,
        uri: &Url,
        lineage: super::parse::ParseLineage,
    ) -> bool {
        self.process_injections_after_lifecycle_lock(
            uri,
            false,
            Some(InjectionTarget::Parsed(lineage)),
            std::future::ready(()),
        )
        .await
    }

    async fn process_injections_after_lifecycle_lock<F>(
        &self,
        uri: &Url,
        forward_did_change: bool,
        required: Option<InjectionTarget>,
        after_lifecycle_lock: F,
    ) -> bool
    where
        F: std::future::Future<Output = ()>,
    {
        self.run_injection_pass(
            uri,
            forward_did_change,
            required,
            after_lifecycle_lock,
            false,
        )
        .await
        .synchronized
    }

    /// [`Self::process_injections_after_lifecycle_lock`], reporting what the
    /// pass did. With `replay_held_save`, a save the host's held regions
    /// missed is forwarded, under the pass's lock and from its own
    /// resolution, to those the pass sends — while the host is still at the
    /// saved version; regions still held keep waiting.
    async fn run_injection_pass<F>(
        &self,
        uri: &Url,
        forward_did_change: bool,
        required: Option<InjectionTarget>,
        after_lifecycle_lock: F,
        replay_held_save: bool,
    ) -> InjectionPass
    where
        F: std::future::Future<Output = ()>,
    {
        let pass = self
            .run_injection_pass_unsettled(
                uri,
                forward_did_change,
                required,
                after_lifecycle_lock,
                replay_held_save,
            )
            .await;
        // Any pass that looked published its holds for the revision it read
        // before its first await (see `LanguageServerPool::note_host_settled`),
        // and a forwarding one records each sendable region's text before
        // sending any; one whose sends were not all queued settled as well
        // (what a connection holds is checked as each request is queued). A
        // pass that did not forward leaves texts recorded for an older
        // revision in place: a prepared answer is kept only on the very
        // text and coordinates it was built on, read with the host's content
        // version pinned, so such a text can only drop an answer, never place
        // one elsewhere. Settling there matters where no forwarding pass
        // follows: an edit made while the host had no tree to look at (its
        // parser installing) is settled by the pass that looks once the tree
        // lands. A pass that could not look leaves it to its retry, or to the
        // pass of the parse that gives the host a tree.
        if pass.looked
            && let Some(revision) = pass.revision
        {
            self.bridge.pool().note_host_settled(
                uri,
                revision.incarnation,
                revision.content_version,
            );
        }
        pass
    }

    /// [`Self::run_injection_pass`] before it notes what it settled.
    async fn run_injection_pass_unsettled<F>(
        &self,
        uri: &Url,
        forward_did_change: bool,
        required: Option<InjectionTarget>,
        after_lifecycle_lock: F,
        replay_held_save: bool,
    ) -> InjectionPass
    where
        F: std::future::Future<Output = ()>,
    {
        // Serialize the complete tree-derived downstream pass with didClose and
        // didOpen. The pass uses the document state observed after it acquires
        // this guard; holding the same lifecycle lock through
        // cancellation, close/update, and eager-open prevents an old task from
        // mutating a fast-reopened lifetime between check and side effect.
        let side_effect_lock = self.documents.side_effect_lock(uri);
        let _lifecycle_guard = side_effect_lock.lock().await;
        after_lifecycle_lock.await;
        let Some(document) = self.documents.get(uri) else {
            if required.is_none() {
                self.bridge.cancel_eager_open(uri);
            }
            self.documents
                .remove_side_effect_lock_if_unshared(uri, &side_effect_lock);
            return InjectionPass::default();
        };
        if required.is_some_and(|target| !target.matches(&document)) {
            return InjectionPass::default();
        }
        let incarnation = document.incarnation();
        let content_version = document.content_version();
        drop(document);

        // Stored language first (see `document_language`): parser-aware
        // detection answers `None` while the language is still publishing,
        // which would cancel the eager batch and exit as if the document had
        // no language, before the resolution below can answer "could not
        // look" and leave existing state alone.
        let Some(host_language) = self.document_language(uri) else {
            self.bridge.cancel_eager_open(uri);
            return InjectionPass::default();
        };
        // `None`: the document could not be looked at (its language is still
        // publishing, or it has no tree yet). Leave whatever is open alone —
        // there is no evidence anything changed — and let the parse that
        // lands once the language is in place run this pass for real.
        let Some(injections) =
            self.resolve_injection_data_as(uri, &host_language, PrepareHolder::LifecyclePass)
        else {
            // Nothing else re-runs this pass for a document whose sole parse
            // overlapped a publication or reload window (the install of an
            // injected language does not reparse hosts), so
            // arrange the retry here. Every cause but one is transient (a
            // language still publishing, a reload, a generation bump between
            // the reads, an edit that overtook the ids), and the cause is not re-sampled — it may already
            // have settled — so the retry is admitted whenever the document
            // could be looked at once things settle: it has a tree, or its
            // language is what is unsettled. The one non-transient cause, a
            // tree-less document under a settled language, gets a tree from
            // its own next parse or never; retrying it would re-schedule
            // itself on every attempt.
            if self.snapshot_has_tree(uri) || self.language_is_unsettled(&host_language) {
                self.retry_injection_pass_when_settled(
                    uri,
                    &host_language,
                    forward_did_change,
                    incarnation,
                    required,
                );
            }
            self.documents
                .remove_side_effect_lock_if_unshared(uri, &side_effect_lock);
            return InjectionPass {
                synchronized: true,
                looked: false,
                revision: Some(crate::lsp::bridge::HostRevision {
                    incarnation,
                    content_version,
                }),
            };
        };
        // An edit does not wait for the lock. If one landed after the version was
        // read, the regions can be those of its text already.
        let resolved_at_version = self.documents.get(uri).is_some_and(|document| {
            document.incarnation() == incarnation && document.content_version() == content_version
        });
        // Held injections are held from here, before the awaits below: a
        // request opening one of them lazily checks the hold, and must not
        // send its text as is while the pass is still on its way to the
        // sweep that would close it.
        let held = self.publish_holds(uri, incarnation, &host_language, &injections);
        let prepares = self.bridge.pool().prepares();
        // Stop the previous pass before closing a replaced language-bearing URI;
        // otherwise an old eager task can enqueue didOpen after the close and
        // resurrect the stale URI. The new batch is created below after cleanup.
        self.bridge.cancel_eager_open(uri);
        // Before the empty-regions return: the retraction asks only what
        // settings select, and a settings change can deselect a server and
        // leave the host without regions in the same stroke (a replaced
        // injections query), which no edit-driven close would catch.
        self.retract_deselected_docs(uri, &host_language).await;
        // Also before the empty-regions return: the last region can go the
        // same way.
        self.close_orphaned_virtual_docs(uri, &injections).await;
        if injections.is_empty() {
            if replay_held_save {
                // No region left to forward it to.
                let _ = self.bridge.take_held_save(uri);
            }
            return InjectionPass {
                synchronized: true,
                looked: true,
                revision: Some(crate::lsp::bridge::HostRevision {
                    incarnation,
                    content_version,
                }),
            };
        }
        let replaced_regions = self.bridge.close_replaced_docs(uri, &injections).await;
        for region_id in replaced_regions {
            // The region may live on under another language (a shebang edit
            // re-routing an `unknown` fence), whose document is preparing.
            // Looked up with the prepare layer only: without it there is no
            // lookup to forget, and no scan of the injections for each region.
            if prepares {
                let current_language = injections
                    .iter()
                    .find(|injection| injection.region_id == region_id)
                    .map(|injection| injection.language.as_str());
                self.bridge
                    .forget_replaced_prepared_region(uri, &region_id, current_language);
            }
            self.diagnostics
                .evict_source(uri, &DiagnosticSource::Region(region_id));
        }
        // Every injected language needs its parser, prepared or not:
        // kakehashi itself highlights and nests into held regions too.
        let languages: HashSet<String> =
            injections.iter().map(|inj| inj.language.clone()).collect();
        // Held injections (prepare pending or failed) count as present above,
        // so their open documents are not closed, but nothing is sent for
        // them: downstream servers never see a prepared pair's document
        // unprepared. A held region whose servers still hold the text sent
        // before its pair gained a peer is closed, though: held documents
        // keep the text sent last, which for them is unprepared. Only once a
        // peer is known to prepare the pair: one held only until its
        // candidates' handshakes tell whether any prepares it is most likely
        // sent as is again once they do, and closing its documents meanwhile
        // would only drop their diagnostics.
        // After the hold above, so a request lazily opening one of them as
        // is meanwhile either saw the hold or registered before this sweep,
        // which then finds and closes it (see
        // `LanguageServerPool::ensure_document_opened`).
        self.close_unprepared_held(uri, &held).await;
        let still_held: HashSet<String> = if replay_held_save && prepares {
            injections
                .iter()
                .filter(|injection| injection.held)
                .map(|injection| injection.region_id.clone())
                .collect()
        } else {
            HashSet::new()
        };
        let injections = sendable_injections(prepares, injections);

        let synchronized = if forward_did_change {
            self.bridge
                .forward_didchange_to_opened_docs(uri, incarnation, &injections)
                .await
        } else {
            true
        };
        if replay_held_save
            && let Some(mut held) = self.bridge.take_held_save(uri)
            // Edited since: the next save is the one to forward. This one must
            // not follow a later text.
            && resolved_at_version
            && (held.incarnation, held.content_version) == (incarnation, content_version)
        {
            let sent: Vec<BridgeInjection> = injections
                .iter()
                .filter(|injection| held.region_ids.contains(&injection.region_id))
                .cloned()
                .collect();
            // Owed still: the regions held again (and those sent now whose
            // save is refused: see `forward_did_save`).
            held.region_ids
                .retain(|region_id| still_held.contains(region_id));
            if !held.region_ids.is_empty() {
                self.bridge
                    .hold_save(uri, held.incarnation, held.content_version, held.region_ids);
            }
            if !sent.is_empty() {
                // After the didChange above, which sent their text. Fire and
                // forget like any didSave forward: the debt is the save the
                // held regions missed, not its delivery — but one refused for
                // an answer superseded or revoked since is owed again.
                self.bridge
                    .forward_did_save(uri, incarnation, content_version, &sent)
                    .await;
            }
        }

        // Re-home the injected-language parser install OFF this task (#480 liveness;
        // the parse-actor ADR's "PR-3"). When a region's injected language has no
        // parser yet, `check_injected_languages_auto_install` awaits a compile that
        // can take seconds; on the parse-loop path that would stall the per-URI
        // coalescing loop's next pass, and on the didOpen install-retry path it would
        // re-hold work the ingress already returned from. Spawn it instead:
        //
        // - The didChange forwarding above already completed (ordered-after-parse,
        //    before this spawn), so forwarding order is unaffected.
        // - The injected-language **parser** install only enables kakehashi to PARSE
        //   deeper-nested regions later; it is independent of the bridge-server
        //   warmup below, which spawns the **external** language servers for these
        //   regions (no tree-sitter parser needed), so that warmup still runs
        //   promptly without waiting on the compile.
        // - `maybe_auto_install_language`'s `InstallingLanguages` tracker dedupes
        //   concurrent attempts, and the injected install (`is_injection=true`) never
        //   reparses or resurrects the host document. The detached task retains this
        //   pass's incarnation so a close/reopen cannot apply its stale language set.
        let install_task = {
            let coordinator = self.clone();
            let uri = uri.clone();
            async move {
                coordinator
                    .check_injected_languages_auto_install_after_incarnation_check(
                        &uri,
                        &languages,
                        incarnation,
                        !forward_did_change,
                        std::future::ready(()),
                    )
                    .await;
            }
        };
        tokio::spawn(install_task);

        // Routing may need to wait for a downstream provider to become ready.
        // Keep that wait out of the lifecycle pass: the pass must release its
        // per-document lock promptly, while the detached task still observes
        // the same incarnation and is cancelled by the next close/rebuild.
        let coordinator = self.clone();
        let routing_uri = uri.clone();
        let routing_tokens = self
            .bridge
            .begin_virtual_routing_for_injections(uri, &injections);
        self.bridge.spawn_eager_open_routing(
            uri,
            incarnation,
            routing_tokens,
            move |pass| async move {
                coordinator
                    .eager_spawn_bridge_servers(&routing_uri, pass, &host_language, injections)
                    .await;
            },
        );
        self.drop_eager_opens_of_an_edited_document(uri, content_version);
        InjectionPass {
            synchronized,
            looked: true,
            revision: Some(crate::lsp::bridge::HostRevision {
                incarnation,
                content_version,
            }),
        }
    }

    /// An edit cancels the eager opens it finds. It does not wait for a running
    /// pass, so it can come and go before that pass registers its own. Those
    /// could open the document of a region the edit removed. The caller holds
    /// the side effect lock, so the opens found here are its own; the pass for the
    /// edited text registers new ones.
    fn drop_eager_opens_of_an_edited_document(&self, uri: &Url, content_version: u64) {
        if self
            .documents
            .get(uri)
            .is_none_or(|document| document.content_version() != content_version)
        {
            self.bridge.cancel_eager_open(uri);
        }
    }

    /// Check injected languages and handle missing parsers: auto-install when enabled,
    /// otherwise notify the user.
    ///
    /// The `InstallingLanguages` tracker in `maybe_auto_install_language` prevents
    /// duplicate install attempts.
    pub(crate) async fn check_injected_languages_auto_install(
        &self,
        uri: &Url,
        languages: &HashSet<String>,
        expected_incarnation: u64,
    ) {
        self.check_injected_languages_auto_install_after_incarnation_check(
            uri,
            languages,
            expected_incarnation,
            true,
            std::future::ready(()),
        )
        .await;
    }

    async fn check_injected_languages_auto_install_after_incarnation_check<F>(
        &self,
        uri: &Url,
        languages: &HashSet<String>,
        expected_incarnation: u64,
        check_query_dependencies: bool,
        after_incarnation_check: F,
    ) where
        F: std::future::Future<Output = ()>,
    {
        if !self.same_document_incarnation(uri, expected_incarnation) {
            return;
        }
        after_incarnation_check.await;
        let install = self.install_coordinator();

        // Events emitted while loading an injected-language parser that was on disk
        // but not yet loaded — a one-time `Log` plus (when the language has queries)
        // a `SemanticTokensRefresh`. These were previously dropped here, so a freshly
        // loaded injected language never nudged the editor to re-pull its tokens
        // (#532). Collected and forwarded once after the loop; #531's batch dedup
        // collapses multiple refresh events into a single workspace-wide request.
        //
        // Scope/value: this only matters in the narrow window where the editor
        // already pulled tokens before this background install-check loaded the
        // parser. The async auto-install case is already covered by
        // `reload_language_after_install`, and when a parser is on disk the
        // token-collection path loads it inline and returns the injected tokens in
        // the same `semanticTokens/full` response. So this is a defensive nudge, not
        // a hot path.
        //
        // Only the success path is collected: the failure path delegates to
        // `notify_parser_missing` / `maybe_auto_install_language`, which emit their
        // own user-facing messages (and the install path forwards its own load
        // events), so forwarding failure events here would double-message. The whole
        // success vector is forwarded (log + refresh) for consistency with the
        // host/derived load path; it fires at most once per language (a re-load of
        // an already-registered language returns no events).
        let mut load_events: Vec<LanguageEvent> = Vec::new();

        for lang in languages
            .iter()
            .filter(|lang| parser_enabled_injection_language(lang))
        {
            if !self.same_document_incarnation(uri, expected_incarnation) {
                return;
            }
            let resolved_lang = if self.language.has_parser_available(lang) {
                lang.clone()
            } else if let Some(normalized) = crate::language::heuristic::detect_from_token(lang) {
                normalized
            } else {
                lang.clone()
            };

            let load_result = self
                .language
                .ensure_language_loaded_async(&resolved_lang)
                .await;
            if !self.same_document_incarnation(uri, expected_incarnation) {
                return;
            }
            // Parse-time discovery may have consumed the fresh load events.
            // Check once per language/reload generation, and again on every
            // initial (non-didChange) pass unless a repair already failed this
            // generation; cached edits must not scan or lock the dependency
            // graph.
            let repair_queries = load_result.success
                && install
                    .query_repair_needed(&resolved_lang, check_query_dependencies)
                    .await;
            if load_result.success {
                load_events.extend(load_result.events);
                if !repair_queries {
                    continue;
                }
            }

            // Resolved per language, not hoisted: `autoInstall` is now
            // per-language (`[languages.<lang>]`, falling back to `"_"` then the
            // deprecated top-level key), so one injected language being opted
            // out must not decide for its siblings in the same document. Keyed
            // on `resolved_lang` — the language actually installed — so an
            // opt-out on the normalized name (`python`, not `py`) applies.
            if !self
                .settings_manager
                .is_auto_install_enabled(&resolved_lang)
            {
                let reason = install.auto_install_disabled_reason(&resolved_lang);
                install.notify_parser_missing(&resolved_lang, &reason).await;
                continue;
            }

            // Only attempt the (injected-language) install while the host document
            // is still open. The injected-language install does not reparse the
            // host document (is_injection=true), so no host text is needed here.
            let _ = install
                .maybe_auto_install_language(
                    &resolved_lang,
                    uri.clone(),
                    true,
                    Some(expected_incarnation),
                    super::InstallRequest::new(repair_queries),
                )
                .await;
        }

        // Forward the collected load events (deduped to ≤1 refresh by #531) so the
        // editor re-pulls tokens for any injected language loaded just now.
        if !load_events.is_empty() && self.same_document_incarnation(uri, expected_incarnation) {
            self.notifier().log_language_events(&load_events).await;
        }
    }

    fn same_document_incarnation(&self, uri: &Url, expected: u64) -> bool {
        self.documents
            .get(uri)
            .is_some_and(|document| document.incarnation() == expected)
    }

    fn notifier(&self) -> ClientNotifier<'_> {
        build_notifier(&self.client, &self.settings_manager)
    }

    /// Eagerly spawn bridge servers and open virtual documents for detected injections.
    ///
    /// This warms up language servers (spawn + handshake + didOpen) in the background
    /// for injection regions found in the document. Downstream servers receive
    /// document content immediately, enabling faster diagnostic responses.
    pub(crate) async fn eager_spawn_bridge_servers(
        &self,
        uri: &Url,
        pass: EagerOpenPass,
        host_language: &str,
        injections: Vec<BridgeInjection>,
    ) {
        let settings = self.settings_manager.load_settings();
        self.bridge
            .eager_spawn_and_open_documents(&settings, host_language, uri, pass, injections)
            .await;
    }

    fn get_language_for_document(&self, uri: &Url) -> Option<String> {
        detect_document_language(&self.language, &self.documents, uri)
    }
    fn reload_in_progress(&self) -> bool {
        self.parser_pool
            .lock()
            .recover_poison("InjectionCoordinator::reload_in_progress")
            .reload_in_progress()
    }

    /// Whether `language`'s parser is not published yet or a reload is in
    /// progress — the two transient reasons a resolution cannot look.
    fn language_is_unsettled(&self, language: &str) -> bool {
        self.reload_in_progress() || !self.language.has_parser_available(language)
    }

    /// Re-run the tree-derived downstream pass for `uri` once the language's
    /// publication or reload has settled, bounded (`INJECTION_RETRY_BUDGET`):
    /// a pass that answered "could not look" opened nothing, and without an
    /// edit no other parse would try again. The retried pass re-reads every
    /// input and re-checks the lifetime, so a close, reopen or edit in the
    /// meantime makes it a no-op or the newer text's own pass.
    fn retry_injection_pass_when_settled(
        &self,
        uri: &Url,
        host_language: &str,
        forward_did_change: bool,
        incarnation: u64,
        required: Option<InjectionTarget>,
    ) {
        const INJECTION_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
        const INJECTION_RETRY_POLL: std::time::Duration = std::time::Duration::from_millis(50);
        // Coalesce each retry kind per document lifetime. A forwarding pass
        // retries failed enqueues within the original budget; close/reopen
        // gets a separate waiter and the old pass fails its lifetime check.
        let retry_kind = if matches!(required, Some(InjectionTarget::Parsed(_))) {
            // Revision-bound and non-forwarding retries cannot absorb the
            // latest-revision synchronization required by edits and repairs.
            "open-injection"
        } else if !forward_did_change {
            "eager-injection"
        } else {
            "injection"
        };
        let Some(claim) = self
            .settle_retry_waiters
            .claim(retry_kind, uri, Some(incarnation))
        else {
            return;
        };
        let this = self.clone();
        let uri = uri.clone();
        let host_language = host_language.to_string();
        tokio::spawn(async move {
            let mut claim = Some(claim);
            let deadline = tokio::time::Instant::now() + INJECTION_RETRY_BUDGET;
            loop {
                tokio::select! {
                    _ = this.shutdown.cancelled() => return,
                    _ = tokio::time::sleep(INJECTION_RETRY_POLL) => {}
                }
                // A host parser discovered from `searchPaths` (not declared)
                // loses its registration to a settings reload, and nothing
                // re-publishes it without a request. Ask for it here, or the
                // wait below would only expire.
                if !this.reload_in_progress() && !this.language.has_parser_available(&host_language)
                {
                    let _ = this
                        .language
                        .ensure_language_loaded_async(&host_language)
                        .await;
                }
                if !this.language_is_unsettled(&host_language) {
                    log::debug!(
                        target: "kakehashi::bridge",
                        "Re-running the injection pass for {uri}: {} has settled",
                        escape_terminal_controls(&host_language),
                    );
                    // Release the slot BEFORE the rerun: a reload starting
                    // right now makes the rerun defer again, and its retry
                    // must be able to claim the slot this waiter held.
                    drop(claim.take());
                    let query_generation = this.cache.semantic_token_generation();
                    let synchronized = match required {
                        Some(InjectionTarget::Parsed(lineage)) => {
                            this.process_injections_for_parse(&uri, lineage).await
                        }
                        _ => {
                            this.process_injections_for_incarnation(
                                &uri,
                                forward_did_change,
                                incarnation,
                            )
                            .await
                        }
                    };
                    // A reload can start after resolution, during the awaited
                    // downstream sends. Preserve the sync intent until a pass
                    // uses one settled query generation throughout.
                    if forward_did_change
                        && this.document_incarnation(&uri) == Some(incarnation)
                        && (!synchronized
                            || this.reload_in_progress()
                            || this.cache.semantic_token_generation() != query_generation)
                        && tokio::time::Instant::now() < deadline
                    {
                        // A failed enqueue leaves the sent fingerprint old.
                        // Retry within this waiter's original budget; if another
                        // sync waiter claimed the slot meanwhile, it owns recovery.
                        claim =
                            this.settle_retry_waiters
                                .claim(retry_kind, &uri, Some(incarnation));
                        if claim.is_some() {
                            continue;
                        }
                    }
                    return;
                }
                if tokio::time::Instant::now() >= deadline {
                    log::debug!(
                        target: "kakehashi::bridge",
                        "Giving up the injection pass retry for {uri}: {} did not settle",
                        escape_terminal_controls(&host_language),
                    );
                    return;
                }
            }
        });
    }

    /// The bridge coordinator, so the respawn re-open can drive the awaited
    /// `ensure_server_documents_open` (execute-command-routing-token).
    pub(crate) fn bridge(&self) -> &std::sync::Arc<BridgeCoordinator> {
        &self.bridge
    }

    /// Every host document open right now — the candidate set the respawn
    /// re-open derives its targets from.
    ///
    /// Deliberately unfiltered: which of these belong to the connection being
    /// repaired depends on the injections each one currently resolves and on
    /// current settings, neither of which this accessor should decide. A
    /// snapshot, so a document closed while the re-open runs is caught by the
    /// per-host incarnation check rather than here.
    pub(crate) fn open_host_uris(&self) -> Vec<Url> {
        self.documents.open_uris()
    }

    /// Read this server's host language, content and revision together.
    /// Requests use detected grammar names; initial eager opens can retain a
    /// declared alias or parserless label. Recover either target, preferring
    /// ordinary request dispatch when this server supports both languages.
    pub(crate) fn host_reopen_snapshot(
        &self,
        uri: &Url,
        settings: &std::sync::Arc<crate::config::WorkspaceSettings>,
        server: &str,
    ) -> Option<crate::lsp::bridge::HostResolveSnapshot> {
        let document = self.documents.get(uri)?;
        let selected = |language: &str| {
            self.bridge
                .cached_host_configs_for_language(settings, language)
                .iter()
                .any(|config| config.server_name == server)
        };
        let language_id = self
            .language
            .detect_language(uri.path(), document.text(), None, document.language_id())
            .filter(|language| selected(language))
            .or_else(|| {
                document
                    .language_id()
                    .filter(|language| selected(language))
                    .map(str::to_owned)
            })?;
        Some(crate::lsp::bridge::HostResolveSnapshot {
            text: document.text_arc(),
            language_id,
            revision: crate::lsp::bridge::HostRevision {
                incarnation: document.incarnation(),
                content_version: document.content_version(),
            },
        })
    }

    /// Restore the host layer independently of edit-driven eager batches. A
    /// failed applicable open must keep the connection's barrier unsuccessful.
    pub(crate) async fn reopen_host_document(
        &self,
        uri: &Url,
        key: &crate::lsp::bridge::ConnectionKey,
    ) -> crate::lsp::bridge::OpenOutcome {
        use crate::lsp::bridge::OpenOutcome;
        let settings = self.settings_manager.load_settings_pair();
        let Some(host) = self.host_reopen_snapshot(uri, &settings.settings, key.server()) else {
            return OpenOutcome::NotApplicable;
        };
        self.bridge
            .reopen_host_document(
                &settings.settings,
                key,
                &crate::lsp::bridge::HostDocument {
                    uri,
                    language_id: &host.language_id,
                    text: &host.text,
                    revision: Some(host.revision),
                },
                &|uri| self.host_reopen_snapshot(uri, &settings.settings, key.server()),
                &|| {
                    self.settings_manager.settings_generation() == settings.generation
                        && self
                            .host_reopen_snapshot(uri, &settings.settings, key.server())
                            .is_some_and(|current| {
                                current.revision.incarnation == host.revision.incarnation
                                    && current.language_id == host.language_id
                            })
                },
            )
            .await
    }

    /// `uri`'s host language, without parsing or resolving anything.
    ///
    /// The cheap half of what [`Self::bridge_injections`] returns, so a caller
    /// screening many candidate documents can ask the configuration question
    /// before paying for a parse wait and an injection resolution.
    ///
    /// The language the document was opened or parsed under comes first:
    /// parser-aware detection answers `None` — or, worse, another loaded
    /// language the path or content also matches — until the declared
    /// language's parser is published, which a load in progress makes true
    /// for a moment (queries land first). Detection is the fallback for a
    /// document with no stored language, so the caller reads "could not
    /// look" from the resolution instead of "no language" or the wrong one
    /// from here.
    ///
    /// A settled parse names the language authoritatively: a reload that
    /// changes how the document is detected publishes the new language on
    /// the snapshot only (`reparse_latest`), while the stored id keeps the
    /// pre-reload value, so the snapshot's language wins once the parse is
    /// current and carries a tree.
    pub(crate) fn document_language(&self, uri: &Url) -> Option<String> {
        self.screen_language(uri).map(|(language, _)| language)
    }

    /// [`Self::document_language`] together with whether the language came
    /// from a settled parse (a current snapshot with a tree) — read from ONE
    /// snapshot view, so a reload invalidating the parse (or a replacement
    /// parse landing) between two reads cannot pair a settled tree with a
    /// language that is not that tree's. The sweep's screen trusts a
    /// rejection when the flag is set. Without a settled parse it additionally
    /// needs a parser-independent exclusion of every candidate.
    pub(crate) fn screen_language(&self, uri: &Url) -> Option<(String, bool)> {
        let settled = self.documents.latest_snapshot(uri).and_then(|view| {
            view.slot.snapshot.as_ref().and_then(|snapshot| {
                (snapshot.parsed_version == view.content_version && snapshot.tree.is_some())
                    .then(|| snapshot.language.clone())
                    .flatten()
            })
        });
        if let Some(language) = settled {
            return Some((language, true));
        }
        let stored = self
            .documents
            .get(uri)
            .and_then(|document| document.language_id().map(str::to_string));
        stored
            .or_else(|| self.get_language_for_document(uri))
            .map(|language| (language, false))
    }

    /// Prove injection non-applicability without trusting an unsettled label.
    /// Host routing keeps declared aliases; parsing can instead choose their
    /// base grammar or a path/first-line fallback, including parsers still
    /// loading. Every such candidate must be excluded before skipping its wait.
    pub(crate) fn unsettled_injections_are_excluded(
        &self,
        settings: &std::sync::Arc<crate::config::WorkspaceSettings>,
        uri: &Url,
        server: &str,
    ) -> bool {
        let Some(document) = self.documents.get(uri) else {
            return false;
        };
        self.language
            .document_language_candidates(uri.path(), document.text(), document.language_id())
            .iter()
            .all(|language| {
                !self
                    .bridge
                    .host_language_can_reach_server(settings, language, server)
            })
    }

    /// `uri`'s reopen generation, which scopes a downstream `didOpen` to the
    /// document's current lifetime. `None` once the document is closed.
    pub(crate) fn document_incarnation(&self, uri: &Url) -> Option<u64> {
        self.documents
            .get(uri)
            .map(|document| document.incarnation())
    }

    pub(crate) fn document_revision(&self, uri: &Url) -> Option<crate::lsp::bridge::HostRevision> {
        self.documents
            .get(uri)
            .map(|document| crate::lsp::bridge::HostRevision {
                incarnation: document.incarnation(),
                content_version: document.content_version(),
            })
    }

    pub(crate) fn reopen_revision(&self, uri: &Url) -> Option<ReopenRevision> {
        let query_generation = self.cache.semantic_token_generation();
        let prepare_epoch = self.bridge.pool().prepare_epoch();
        self.document_revision(uri).map(|document| ReopenRevision {
            document,
            query_generation,
            prepare_epoch,
        })
    }

    fn reopen_document_revision(
        &self,
        uri: &Url,
        expected: ReopenRevision,
    ) -> Option<crate::lsp::bridge::HostRevision> {
        let document = self.document_revision(uri)?;
        self.reopen_queries_are_current(expected)
            .then_some(document)
    }

    fn reopen_queries_are_current(&self, expected: ReopenRevision) -> bool {
        // Also reject the swapping interval before the final generation bump.
        let pool = self
            .parser_pool
            .lock()
            .recover_poison("InjectionCoordinator::reopen_queries_are_current");
        !pool.reload_in_progress()
            && self.cache.semantic_token_generation() == expected.query_generation
            && self.bridge.pool().prepare_epoch() == expected.prepare_epoch
    }

    pub(crate) fn reopen_snapshot_state(
        &self,
        uri: &Url,
        expected: ReopenRevision,
    ) -> ReopenSnapshotState {
        // One store read distinguishes a closed document from an unchanged
        // resolution and from a newer parse/lifetime. Independent liveness and
        // currency reads can accidentally confirm a different snapshot.
        let Some(view) = self.documents.latest_snapshot(uri) else {
            return ReopenSnapshotState::Gone;
        };
        if view.slot.current_incarnation == expected.document.incarnation
            && view.content_version == expected.document.content_version
            && view.slot.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.parsed_version == expected.document.content_version
            })
            && self.reopen_queries_are_current(expected)
        {
            ReopenSnapshotState::Current
        } else {
            ReopenSnapshotState::Changed
        }
    }

    /// Retry the actual Ready-only open, outside the side effect lock.
    /// A detached eager-open task cannot confirm that an untracked didOpen was
    /// enqueued. This waiter owns that outcome without changing the failed barrier.
    fn retry_reopen_when_settled(
        &self,
        uri: &Url,
        incarnation: u64,
        key: &crate::lsp::bridge::ConnectionKey,
    ) {
        let Some(claim) =
            self.settle_retry_waiters
                .claim_connection("reopen", uri, incarnation, key)
        else {
            return;
        };
        let this = self.clone();
        let uri = uri.clone();
        let key = key.clone();
        tokio::spawn(async move {
            let _claim = claim;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            let retry = async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    if this.document_incarnation(&uri) != Some(incarnation) {
                        return;
                    }
                    let Some(host_language) = this.document_language(&uri) else {
                        continue;
                    };
                    if this.language_is_unsettled(&host_language) {
                        continue;
                    }
                    let Some(revision) = this.reopen_revision(&uri) else {
                        return;
                    };
                    if revision.document.incarnation != incarnation {
                        return;
                    }
                    let Some(injections) = this.resolve_injection_data(&uri, &host_language) else {
                        continue;
                    };
                    let injections = sendable_injections(this.bridge.pool().prepares(), injections);
                    let settings = this.settings_manager.load_settings();
                    let side_effect_lock = ReopenSideEffectLock::new(&this.documents, &uri);
                    let read = || this.reopen_document_revision(&uri, revision);
                    let outcome = this
                        .bridge
                        .ensure_server_documents_open(
                            &settings,
                            &host_language,
                            &uri,
                            crate::lsp::bridge::OpenExpectation {
                                incarnation,
                                connection: Some(&key),
                                expected_connection: None,
                                revision: Some(crate::lsp::bridge::OpenRevision {
                                    content_version: revision.document.content_version,
                                    side_effect_lock: &side_effect_lock.lock,
                                    read: &read,
                                }),
                            },
                            injections,
                            key.server(),
                        )
                        .await;
                    if outcome != crate::lsp::bridge::OpenOutcome::NotOpened
                        && this.reopen_snapshot_state(&uri, revision)
                            == ReopenSnapshotState::Current
                    {
                        return;
                    }
                }
            };
            tokio::select! {
                _ = this.shutdown.cancelled() => {},
                _ = tokio::time::timeout_at(deadline, retry) => {},
            }
        });
    }

    pub(crate) async fn reopen_server_documents(
        &self,
        settings: &std::sync::Arc<crate::config::WorkspaceSettings>,
        host_language: &str,
        uri: &Url,
        revision: ReopenRevision,
        key: &crate::lsp::bridge::ConnectionKey,
        injections: Vec<BridgeInjection>,
    ) -> crate::lsp::bridge::OpenOutcome {
        let injections = sendable_injections(self.bridge.pool().prepares(), injections);
        let side_effect_lock = ReopenSideEffectLock::new(&self.documents, uri);
        let read = || self.reopen_document_revision(uri, revision);
        let outcome = self
            .bridge
            .ensure_server_documents_open(
                settings,
                host_language,
                uri,
                crate::lsp::bridge::OpenExpectation {
                    incarnation: revision.document.incarnation,
                    connection: Some(key),
                    expected_connection: None,
                    revision: Some(crate::lsp::bridge::OpenRevision {
                        content_version: revision.document.content_version,
                        side_effect_lock: &side_effect_lock.lock,
                        read: &read,
                    }),
                },
                injections,
                key.server(),
            )
            .await;
        // Failure can follow one or more successful enqueues. A query-only
        // reload can preserve their URIs while changing extracted content;
        // ordinary parse passes skip didChange and already-opened documents.
        // Re-resolve and forward every current region, including earlier batch
        // entries, and refresh the cache used by deferred opens. Recovery uses
        // the existing bounded settlement wait; it does not turn the failed
        // repair barrier into a success.
        let snapshot_state = self.reopen_snapshot_state(uri, revision);
        // Queue backpressure also leaves existing content stale even when
        // the snapshot is still current. Retry that failed synchronization
        // after the settlement delay, rather than requiring another edit.
        if (snapshot_state == ReopenSnapshotState::Changed
            || matches!(outcome, crate::lsp::bridge::OpenOutcome::NotOpened))
            && self.document_incarnation(uri) == Some(revision.document.incarnation)
        {
            self.retry_injection_pass_when_settled(
                uri,
                host_language,
                true,
                revision.document.incarnation,
                Some(InjectionTarget::Incarnation(revision.document.incarnation)),
            );
            self.retry_reopen_when_settled(uri, revision.document.incarnation, key);
        }
        // Routing can decide that none of the resolved regions belongs to
        // this connection without reaching the open's side effect lock. An edit
        // during that decision may introduce an applicable region, so confirm
        // the original revision before accepting a no-target result. Also
        // recheck successful opens: the side effect lock holds back neither edits nor
        // query reloads.
        if matches!(
            outcome,
            crate::lsp::bridge::OpenOutcome::NotApplicable
                | crate::lsp::bridge::OpenOutcome::Opened
        ) && snapshot_state == ReopenSnapshotState::Changed
        {
            crate::lsp::bridge::OpenOutcome::NotOpened
        } else {
            outcome
        }
    }

    /// The host language and resolved bridge injections for `uri`, or `None`
    /// when the document has no detectable language. Lets a caller re-derive the
    /// injected regions on demand (the respawn re-open), mirroring the
    /// didOpen/didChange discovery.
    /// The inner `None` means the document could not be looked at — its
    /// language is still publishing, or it has no tree although a parser is
    /// published — which is not the same as having no injections.
    pub(crate) fn bridge_injections(
        &self,
        uri: &Url,
    ) -> Option<(String, Option<Vec<BridgeInjection>>)> {
        self.bridge_injections_as(uri, PrepareHolder::Probe)
    }

    /// [`Self::bridge_injections`] for a caller holding `uri`'s side effect lock at
    /// its current version (a save): it holds each document on the input it
    /// resolves, as the lifecycle pass does, so the answer for that input
    /// syncs the host again — and replays the save its held documents miss.
    pub(crate) fn bridge_injections_holding(
        &self,
        uri: &Url,
    ) -> Option<(String, Option<Vec<BridgeInjection>>)> {
        self.bridge_injections_as(uri, PrepareHolder::LifecyclePass)
    }

    fn bridge_injections_as(
        &self,
        uri: &Url,
        holder: PrepareHolder,
    ) -> Option<(String, Option<Vec<BridgeInjection>>)> {
        let (host_language, settled) = self.screen_language(uri)?;
        if !settled {
            // The language did not come from a settled parse: between a
            // reload and its replacement parse's publish, the stored id is
            // the pre-reload language while the live tree may already be
            // the replacement's — resolving would run one language's query
            // against the other's tree. Nothing was looked at.
            return Some((host_language, None));
        }
        let injections = self.resolve_injection_data_as(uri, &host_language, holder);
        Some((host_language, injections))
    }

    /// Wait (bounded by `budget`) for `uri`'s tree to be current before its
    /// injections are resolved.
    ///
    /// `didChange` stales the tree and reparses off-ingress, so a re-open
    /// landing right after an edit would resolve ZERO injections and silently
    /// open nothing — the same reason every request path waits for a fresh tree
    /// (execute-command-routing-token). This NARROWS that window rather than
    /// closing it: the wait is bounded, and on expiry the caller reads
    /// `Unsettled`, skips the document and reports its sweep incomplete, leaving
    /// the document to its own pending parse's eager open. Degrading to that
    /// lazy heal is preferred over stalling the barrier.
    /// Returns which of the three outcomes a caller must distinguish. They are
    /// not interchangeable: `Gone` is nothing to do, `Unsettled` is something
    /// this pass could not determine, and collapsing them makes a closed buffer
    /// look like a failed repair (holding the barrier shut) or an unparsed one
    /// look like a document with no injections (releasing commands onto it).
    pub(crate) async fn ensure_document_parsed(
        &self,
        uri: &Url,
        budget: std::time::Duration,
    ) -> ParseWait {
        // `budget` is enforced HERE rather than passed through, because
        // `wait_for_current_snapshot_in` honours its `wait` argument only for a
        // snapshot that TRAILS. A document with no snapshot at all — open, first
        // parse still queued — parks on `FIRST_PARSE_BACKSTOP` (15s) instead,
        // which is right for a request that needs an answer and fatal for a
        // caller sweeping documents inside a 2s barrier budget. The captured-set
        // design never met that state (it only ever revisited documents the dead
        // connection had already opened, hence already parsed); deriving the set
        // means meeting every open document, including one mid-first-parse.
        //
        // The caller passes what is LEFT of the shared budget, so a sweep cannot
        // spend it several times over.
        //
        // A snapshot that is already current is answered without entering the
        // timeout: the sweep keeps walking past its deadline with a ZERO
        // budget, and a zero timeout can expire before the wait future gets
        // to observe the snapshot — misreporting a current document as
        // unsettled and leaving it un-reopened.
        if self.snapshot_is_current(uri) {
            return ParseWait::Current;
        }
        // Likewise a document closed since it was enumerated: with a zero
        // budget the timeout can fire before the wait future looks, which
        // would misreport a buffer the user closed as unsettled and hold the
        // barrier shut over it.
        if self.documents.get(uri).is_none() {
            return ParseWait::Gone;
        }
        use crate::lsp::lsp_impl::snapshot_read::SnapshotWait;
        match tokio::time::timeout(
            budget,
            crate::lsp::lsp_impl::snapshot_read::wait_for_current_snapshot_in(
                &self.documents,
                uri,
                budget,
            ),
        )
        .await
        {
            Ok(SnapshotWait::Current(_)) => ParseWait::Current,
            // Closed while this sweep was running. It WAS in the snapshot the
            // sweep started from, but there is nothing left to repair, and
            // reporting failure would hold the barrier shut over a buffer the
            // user simply closed.
            Ok(SnapshotWait::Gone) => ParseWait::Gone,
            // Trailing, never parsed, or out of budget: whatever the injection
            // resolution says next is not evidence about this document — unless
            // the parse landed between the check above and the timeout, which
            // a zero budget makes likely enough to look once more.
            Ok(SnapshotWait::Stale | SnapshotWait::Unparsed) | Err(_) => {
                if self.snapshot_is_current(uri) {
                    ParseWait::Current
                } else if self.documents.get(uri).is_none() {
                    ParseWait::Gone
                } else {
                    ParseWait::Unsettled
                }
            }
        }
    }

    /// Whether `uri`'s published snapshot is current and carries a tree. The
    /// stored language of a document without one may predate the reload that
    /// invalidated it: `invalidate_parse` keeps it until the replacement parse
    /// lands, and a reparse that ends without a tree keeps it too. So a
    /// screen must not trust a rejection based on it.
    pub(crate) fn snapshot_has_tree(&self, uri: &Url) -> bool {
        self.documents.latest_snapshot(uri).is_some_and(|view| {
            view.slot.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.parsed_version == view.content_version && snapshot.tree.is_some()
            })
        })
    }

    /// Whether `uri`'s published snapshot still matches its content — a cheap
    /// re-check for a caller that resolved something against it and needs to
    /// know the ground did not move underneath.
    pub(crate) fn snapshot_is_current(&self, uri: &Url) -> bool {
        self.documents.latest_snapshot(uri).is_some_and(|view| {
            view.slot
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.parsed_version == view.content_version)
        })
    }

    fn install_coordinator(&self) -> InstallCoordinator {
        InstallCoordinator::from_parts(InstallCoordinatorDeps {
            client: self.client.clone(),
            language: std::sync::Arc::clone(&self.language),
            parser_pool: std::sync::Arc::clone(&self.parser_pool),
            compute_pool: std::sync::Arc::clone(&self.compute_pool),
            documents: std::sync::Arc::clone(&self.documents),
            cache: std::sync::Arc::clone(&self.cache),
            settings_manager: std::sync::Arc::clone(&self.settings_manager),
            auto_install: self.auto_install.clone(),
            bridge: std::sync::Arc::clone(&self.bridge),
            shutdown: self.shutdown.clone(),
        })
    }
}

fn parser_enabled_injection_language(language: &str) -> bool {
    // Explicit, unconfigured plaintext is deliberately featureless. An eligible
    // configured plaintext base is canonicalized before reaching this loop.
    language != "plaintext"
}

#[cfg(test)]
mod tests {
    use super::{InjectionTarget, parser_enabled_injection_language};

    /// The lifecycle pass sends a region as is, as its prepared text with
    /// the map, or — answer pending or unusable — not at all: a held
    /// injection is left out of every send.
    #[test]
    fn a_region_is_sent_as_its_answer_presents_it() {
        use super::BridgeInjection;
        use crate::lsp::bridge::{PrepareAnswer, PrepareLookup};
        use std::sync::Arc;
        let injection = || BridgeInjection {
            language: "lua".to_string(),
            region_id: "r".to_string(),
            content: "  a".to_string(),
            held: false,
            prepared: None,
        };
        let as_is =
            super::presented_injection(injection(), PrepareLookup::Answered(PrepareAnswer::AsIs));
        assert_eq!((as_is.content.as_str(), as_is.held), ("  a", false));
        assert!(as_is.prepared.is_none());

        let document = crate::lsp::bridge::apply_prepare_result(
            "  a",
            &crate::lsp::bridge::VirtualLayout::single("  a"),
            Some(
                serde_json::from_value(serde_json::json!({"segments": [{"type": "content", "changes": [
                    {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
                ]}]}))
                .unwrap(),
            ),
        )
        .unwrap();
        let prepared = super::presented_injection(
            injection(),
            PrepareLookup::Answered(PrepareAnswer::Prepared(Arc::new(document.clone()))),
        );
        assert_eq!((prepared.content.as_str(), prepared.held), ("a", false));
        assert!(Arc::ptr_eq(
            prepared.prepared.as_ref().unwrap(),
            &document.map
        ));

        let pending = super::presented_injection(injection(), PrepareLookup::Pending);
        let unusable = super::presented_injection(
            injection(),
            PrepareLookup::Answered(PrepareAnswer::Unusable),
        );
        for held in [&pending, &unusable] {
            assert!(held.held);
            assert!(held.content.is_empty());
        }
        let sent: Vec<_> =
            super::sendable_injections(true, vec![as_is, pending, prepared, unusable])
                .into_iter()
                .map(|injection| injection.content)
                .collect();
        assert_eq!(sent, ["  a", "a"]);
    }

    /// An edit noted while the host had no tree to look at (its parser
    /// still installing, say) is settled by the pass that looks once a
    /// tree lands, forwarding or not: that pass published the holds for
    /// the revision it read, so prepared answers are no longer refused as
    /// pending until some later edit.
    #[tokio::test]
    async fn a_pass_that_looks_settles_an_edit_made_while_the_host_had_no_tree() {
        let pool = std::sync::Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = LspService::new(|client| {
            crate::lsp::lsp_impl::Kakehashi::with_cancel_forwarder(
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
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = Url::parse("file:///tree-less-edit.rs").unwrap();
        let text = "fn main() {}";
        let incarnation = server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        pool.open_host_incarnation(&uri, incarnation).await;
        // The edit, noted as it was applied, leaving no current tree.
        server
            .documents
            .apply_edit(&uri, "fn main() { 1 }".into(), &[], || ());
        let content_version = server.documents.get(&uri).unwrap().content_version();
        pool.note_host_edited(&uri, incarnation, content_version);
        let map = crate::lsp::bridge::apply_prepare_result(
            "a",
            &crate::lsp::bridge::VirtualLayout::single("a"),
            None,
        )
        .unwrap()
        .map;
        let still_current = || pool.host_text_still_current(&uri, "lua", "region", &map);
        assert!(!still_current(), "pending");
        // Its forwarding pass, with no tree to look at, settles nothing.
        server
            .injection_coordinator()
            .process_injections(&uri, true)
            .await;
        assert!(!still_current(), "still pending");
        // A tree in place (the parser installed), a non-forwarding pass
        // (the install's) looks.
        server.parse_coordinator().reparse_latest(&uri, None).await;
        server
            .injection_coordinator()
            .process_injections(&uri, false)
            .await;
        assert!(still_current(), "settled by the pass that looked");
    }

    #[rstest::rstest]
    #[case::timeout(false)]
    #[case::shutdown(true)]
    #[tokio::test(start_paused = true)]
    async fn cancelled_reopen_retry_reclaims_closed_document_lock(#[case] shutdown: bool) {
        use crate::lsp::bridge::ConnectionKey;
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".into(), language.clone());
        server.language.query_store().insert_injection_query("rust".into(), Arc::new(
            tree_sitter::Query::new(&language, r#"((string_literal) @injection.content (#set! injection.language "rust") (#set! injection.include-children))"#).unwrap()));
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = Url::parse("file:///cancelled-reopen.rs").unwrap();
        let text = r#"fn main() { let x = "old"; }"#;
        let incarnation = server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        server
            .settings_manager
            .apply_settings(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: std::collections::HashMap::from([(
                    "test".into(),
                    crate::config::settings::BridgeServerConfig {
                        cmd: Some(vec!["unused".into()]),
                        languages: Some(vec!["rust".into()]),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            });
        let coordinator = server.injection_coordinator();
        let key = ConnectionKey::for_server("test");
        let pool = server.bridge.pool();
        let _connections = pool.lock_connections_for_test().await;
        coordinator.retry_reopen_when_settled(&uri, incarnation, &key);
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_millis(50)).await;
        for _ in 0..100 {
            if server.documents.has_side_effect_lock(&uri) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            server.documents.has_side_effect_lock(&uri),
            "retry must reach blocked open"
        );
        {
            let closing = server.documents.side_effect_lock(&uri);
            let _guard = closing.lock().await;
            server.documents.remove_preserving_side_effect_lock(&uri);
            server
                .documents
                .remove_side_effect_lock_if_unshared(&uri, &closing);
        }
        assert!(
            server.documents.has_side_effect_lock(&uri),
            "in-flight retry owns the lock"
        );
        if shutdown {
            coordinator.shutdown.cancel();
        } else {
            tokio::time::advance(std::time::Duration::from_secs(10)).await;
        }
        let mut finished = false;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            if coordinator
                .settle_retry_waiters
                .claim_connection("reopen", &uri, incarnation, &key)
                .is_some()
            {
                finished = true;
                break;
            }
        }
        assert!(finished, "retry must finish by cancellation");
        assert!(
            !server.documents.has_side_effect_lock(&uri),
            "cancelled retry must reclaim closed document lock"
        );
    }

    #[test]
    fn explicit_plaintext_does_not_request_a_parser() {
        assert!(!parser_enabled_injection_language("plaintext"));
        assert!(parser_enabled_injection_language("python"));
    }
    use std::{collections::HashSet, sync::Arc};
    use tokio::sync::Notify;
    use tower_lsp_server::LspService;
    use url::Url;

    /// The re-open sweep keeps walking after its parse-wait deadline with a
    /// zero budget; a document whose snapshot is already current must still
    /// read as current then, and one whose parse is pending as unsettled.
    #[tokio::test]
    async fn zero_budget_wait_answers_from_the_snapshot_state() {
        use tree_sitter::Parser;
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let injection = server.injection_coordinator();

        let pending = Url::parse("file:///zero-budget-pending.md").unwrap();
        server.documents.insert(
            pending.clone(),
            "# pending".to_string(),
            Some("markdown".to_string()),
            None,
        );
        assert!(matches!(
            injection
                .ensure_document_parsed(&pending, std::time::Duration::ZERO)
                .await,
            super::ParseWait::Unsettled
        ));

        // A document closed since the sweep enumerated it is nothing to
        // repair, whatever the budget.
        let closed = Url::parse("file:///zero-budget-closed.md").unwrap();
        server.documents.insert(
            closed.clone(),
            "# closed".to_string(),
            Some("markdown".to_string()),
            None,
        );
        server.documents.remove(&closed);
        assert!(matches!(
            injection
                .ensure_document_parsed(&closed, std::time::Duration::ZERO)
                .await,
            super::ParseWait::Gone
        ));

        let current = Url::parse("file:///zero-budget-current.md").unwrap();
        let text = "# current\n";
        let incarnation = server.documents.insert(
            current.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        let language: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
        let mut parser = Parser::new();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(text, None).unwrap();
        let content_version = server.documents.get(&current).unwrap().content_version();
        let landed = server
            .documents
            .get(&current)
            .map(|doc| {
                doc.publish_snapshot(&Arc::new(crate::document::snapshot::ParseSnapshot {
                    text: Arc::from(text),
                    tree: Some(tree),
                    language: Some("markdown".to_string()),
                    parsed_version: content_version,
                    incarnation,
                    injection_regions: None,
                    regions: None,
                    layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
                }))
            })
            .unwrap_or(false);
        assert!(landed, "test publish must land");
        assert!(matches!(
            injection
                .ensure_document_parsed(&current, std::time::Duration::ZERO)
                .await,
            super::ParseWait::Current
        ));
    }

    #[cfg(unix)]
    #[rstest::rstest]
    #[case(false)]
    #[case(true)]
    #[tokio::test]
    async fn host_reopen_resolves_missing_sibling_provider_decision(#[case] settings_change: bool) {
        use crate::config::settings::{BridgeLanguageConfig, BridgeServerConfig, LanguageSettings};
        use crate::lsp::bridge::test_helpers::{
            advertise_routing_for_test, create_ready_handle_with_capabilities,
        };
        use crate::lsp::bridge::{ConnectionKey, OpenOutcome};
        use std::collections::HashMap;

        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let settings = crate::config::WorkspaceSettings {
            auto_install: false,
            languages: HashMap::from([(
                "host-language".into(),
                LanguageSettings {
                    bridge: Some(HashMap::from([(
                        "_self".into(),
                        BridgeLanguageConfig {
                            enabled: Some(true),
                            ..Default::default()
                        },
                    )])),
                    ..Default::default()
                },
            )]),
            language_servers: ["provider", "target"]
                .into_iter()
                .map(|name| {
                    (
                        name.into(),
                        BridgeServerConfig {
                            cmd: Some(vec!["sh".into(), "-c".into(), "cat >/dev/null".into()]),
                            languages: Some(vec!["host-language".into()]),
                            workspace_markers: Some(Vec::new()),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            ..Default::default()
        };
        server.settings_manager.apply_settings(settings);
        let uri = Url::parse("file:///host-routing-missing.host-language").unwrap();
        let incarnation = server.documents.insert(
            uri.clone(),
            "contents".into(),
            Some("host-language".into()),
            None,
        );
        let pool = server.bridge.pool();
        pool.open_host_incarnation(&uri, incarnation).await;
        let target_key = ConnectionKey::for_server("target");
        let provider = create_ready_handle_with_capabilities(
            ConnectionKey::for_server("provider"),
            Default::default(),
        )
        .await;
        advertise_routing_for_test(&provider);
        pool.insert_connection(Arc::clone(&provider)).await;
        pool.insert_connection(
            create_ready_handle_with_capabilities(target_key.clone(), Default::default()).await,
        )
        .await;
        assert_eq!(pool.host_routing_by_server(&uri, "target"), None);
        // An eager batch cancelled before deciding leaves this state. Only
        // the sibling provider can suppress this otherwise eligible target.
        let settings_manager = Arc::clone(&server.settings_manager);
        let answer = tokio::spawn(async move {
            loop {
                if let Some(id) = provider.router().pending_ids().first().copied() {
                    if settings_change {
                        settings_manager
                            .apply_settings((*settings_manager.load_settings()).clone());
                    }
                    let _ = provider.router().route(serde_json::json!({
                        "jsonrpc": "2.0", "id": id.as_i64(),
                        "result": { "routing": { "target": { "enabled": false } } }
                    }));
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server
                .injection_coordinator()
                .reopen_host_document(&uri, &target_key),
        )
        .await
        .expect("host routing should finish");
        answer.abort();
        assert_eq!(
            outcome,
            if settings_change {
                OpenOutcome::NotOpened
            } else {
                OpenOutcome::NotApplicable
            }
        );
        assert_eq!(
            pool.host_routing_by_server(&uri, "target"),
            if settings_change { None } else { Some(false) }
        );
        assert!(
            !pool
                .is_host_document_opened_on_connection(&uri, &target_key)
                .await
        );
    }

    #[tokio::test]
    async fn process_injections_finishes_before_fast_reopen() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///injection-lifecycle.md").unwrap();
        let old_incarnation = server.documents.insert(
            uri.clone(),
            "# old".to_string(),
            Some("markdown".to_string()),
            None,
        );

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let injection = server.injection_coordinator();
        let process_uri = uri.clone();
        let process_entered = Arc::clone(&entered);
        let process_release = Arc::clone(&release);
        let process = tokio::spawn(async move {
            injection
                .process_injections_after_lifecycle_lock(&process_uri, false, None, async move {
                    process_entered.notify_one();
                    process_release.notified().await;
                })
                .await;
        });
        entered.notified().await;

        let side_effect_lock = server.documents.side_effect_lock(&uri);
        assert!(
            side_effect_lock.try_lock().is_err(),
            "the old injection pass must still own the lifecycle guard"
        );
        release.notify_one();
        process.await.unwrap();
        let _guard = side_effect_lock.lock().await;
        server.documents.remove_preserving_side_effect_lock(&uri);
        let new_incarnation =
            server
                .documents
                .insert(uri, "# new".to_string(), Some("markdown".to_string()), None);

        assert_ne!(new_incarnation, old_incarnation);
    }

    #[tokio::test]
    async fn stale_injection_install_task_stops_before_side_effects() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///stale-injection-install.md").unwrap();
        let old_incarnation = server.documents.insert(
            uri.clone(),
            "# old".to_string(),
            Some("markdown".to_string()),
            None,
        );
        server.documents.remove(&uri);
        let new_incarnation = server.documents.insert(
            uri.clone(),
            "# new".to_string(),
            Some("markdown".to_string()),
            None,
        );
        assert_ne!(new_incarnation, old_incarnation);

        let reached_side_effects = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = std::sync::Arc::clone(&reached_side_effects);
        server
            .injection_coordinator()
            .check_injected_languages_auto_install_after_incarnation_check(
                &uri,
                &HashSet::new(),
                old_incarnation,
                true,
                async move {
                    observed.store(true, std::sync::atomic::Ordering::SeqCst);
                },
            )
            .await;

        assert!(
            !reached_side_effects.load(std::sync::atomic::Ordering::SeqCst),
            "a stale detached task must stop before parser load or notification side effects"
        );
    }

    #[tokio::test]
    async fn stale_injection_pass_does_not_cancel_reopened_eager_batch() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///stale-injection-pass.unknown").unwrap();
        let old_incarnation = server.documents.insert(
            uri.clone(),
            "# old".to_string(),
            Some("markdown".to_string()),
            None,
        );
        let (token_tx, token_rx) = tokio::sync::oneshot::channel();

        let processed = server
            .injection_coordinator()
            .process_injections_after_lifecycle_lock(
                &uri,
                false,
                Some(InjectionTarget::Incarnation(old_incarnation)),
                async {
                    server.documents.remove_preserving_side_effect_lock(&uri);
                    let new_incarnation =
                        server
                            .documents
                            .insert(uri.clone(), "new".to_string(), None, None);
                    assert_ne!(new_incarnation, old_incarnation);
                    let token = server.bridge.begin_test_eager_open_batch(&uri);
                    let _ = token_tx.send(token);
                },
            )
            .await;
        let token = token_rx.await.unwrap();

        assert!(!processed);
        assert!(
            !token.is_cancelled(),
            "a stale pass must not cancel the reopened lifetime's eager batch"
        );
    }

    #[tokio::test]
    async fn eager_opens_registered_after_an_edit_are_dropped() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///edited-during-pass.rs").unwrap();
        server
            .documents
            .insert(uri.clone(), "old".into(), None, None);
        let injection = server.injection_coordinator();

        let token = server.bridge.begin_test_eager_open_batch(&uri);
        injection.drop_eager_opens_of_an_edited_document(&uri, 0);
        assert!(!token.is_cancelled(), "the pass's text is still current");

        server.documents.apply_edit(&uri, "new".into(), &[], || ());
        injection.drop_eager_opens_of_an_edited_document(&uri, 0);
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn delayed_open_pass_does_not_cancel_edited_eager_batch() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///delayed-open.rs").unwrap();
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let original = "fn original() {}";
        let incarnation = server.documents.insert(
            uri.clone(),
            original.into(),
            None,
            parser.parse(original, None),
        );
        let (token_tx, token_rx) = tokio::sync::oneshot::channel();
        let processed = server
            .injection_coordinator()
            .process_injections_after_lifecycle_lock(
                &uri,
                false,
                Some(InjectionTarget::Parsed(super::super::parse::ParseLineage {
                    incarnation,
                    content_version: 0,
                })),
                async {
                    let edited = "fn edited() {}";
                    server.documents.update_document(
                        uri.clone(),
                        edited.into(),
                        parser.parse(edited, None),
                    );
                    assert!(server.documents.get(&uri).unwrap().has_current_tree());
                    let _ = token_tx.send(server.bridge.begin_test_eager_open_batch(&uri));
                },
            )
            .await;
        let token = token_rx.await.unwrap();
        assert!(
            !token.is_cancelled(),
            "the old open must not cancel the edit's eager batch"
        );
        assert!(!processed);
    }

    #[rstest::rstest]
    #[case::parsed(true)]
    #[case::latest(false)]
    #[tokio::test]
    async fn deferred_open_does_not_consume_the_edits_retry_slot(#[case] parsed: bool) {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let uri = Url::parse("file:///deferred-open.rs").unwrap();
        let incarnation = server
            .documents
            .insert(uri.clone(), String::new(), None, None);
        let injection = server.injection_coordinator();
        injection.retry_injection_pass_when_settled(
            &uri,
            "rust",
            false,
            incarnation,
            parsed.then_some(InjectionTarget::Parsed(super::super::parse::ParseLineage {
                incarnation,
                content_version: 0,
            })),
        );
        let edit_retry = injection
            .settle_retry_waiters
            .claim("injection", &uri, Some(incarnation));
        assert!(
            edit_retry.is_some(),
            "a stale open retry must not absorb the newer edit's retry"
        );
    }

    #[tokio::test]
    async fn open_admission_accepts_same_revision_region_enrichment() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".into(), tree_sitter_rust::LANGUAGE.into());
        let uri = Url::parse("file:///enriched-open.rs").unwrap();
        let text = "fn main() {}";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let incarnation = server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let view = server.documents.latest_snapshot(&uri).unwrap();
        let first = view.slot.snapshot.unwrap();
        let lineage = super::super::parse::ParseLineage {
            incarnation,
            content_version: view.content_version,
        };
        assert!(server.documents.complete_parse(
            &uri,
            crate::document::LanguageCheck::Expect(Some("rust")),
            &first,
            Some(crate::document::snapshot::ResolvedRegions::empty(
                server.settings_manager.settings_generation()
            )),
        ));
        let enriched = server
            .documents
            .latest_snapshot(&uri)
            .unwrap()
            .slot
            .snapshot
            .unwrap();
        assert!(
            !Arc::ptr_eq(&first, &enriched),
            "enrichment replaces the immutable snapshot"
        );
        assert!(
            server
                .injection_coordinator()
                .process_injections_for_parse(&uri, lineage)
                .await,
            "same-revision enrichment must retain open downstream eligibility"
        );
    }

    /// Only the lifecycle pass holds a document on the input it resolves: a
    /// probe off the side effect lock (a re-open sweep, a recovery probe, a save)
    /// reading an older text must not move what the document waits for.
    #[tokio::test]
    async fn only_the_lifecycle_pass_holds_a_document_on_its_input() {
        let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = LspService::new(|client| {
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
        let uri = Url::parse("file:///held-by-the-pass.rs").unwrap();
        let text = r#"fn main() { let x = "a"; }"#;
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let injection = server.injection_coordinator();
        let held = |injections: &[super::BridgeInjection]| {
            injections.iter().all(|injection| {
                server
                    .bridge
                    .prepare_region(&uri, &injection.language, &injection.region_id)
                    .prepared
            })
        };

        let probed = injection.resolve_injection_data(&uri, "rust").unwrap();
        assert_eq!(probed.len(), 1);
        assert!(probed[0].held, "no answer yet: not sent");
        assert!(!held(&probed), "a probe holds nothing");
        // The lifecycle pass holds the document on its input.
        let passed = injection
            .resolve_injection_data_as(&uri, "rust", super::PrepareHolder::LifecyclePass)
            .unwrap();
        assert!(held(&passed), "the pass holds the document on its input");
        server.bridge.forget_prepared_host(&uri);
        server.bridge.prepare_host_opened(&uri);
        assert!(!held(&passed));
        // A save resolves under the side effect lock at the saved version, as the
        // pass does: it holds the document, so the answer for its input syncs
        // the host (and replays the save) even when it lands before the
        // parse's pass.
        let (_, Some(saved)) = injection.bridge_injections_holding(&uri).unwrap() else {
            panic!("the document could be looked at");
        };
        assert!(held(&saved), "a save holds the document on its input");
    }

    /// Publish `tree` as `uri`'s current parse snapshot under `language`,
    /// the way a settled parse would.
    fn publish_test_snapshot(
        server: &crate::lsp::lsp_impl::Kakehashi,
        uri: &Url,
        text: &str,
        tree: tree_sitter::Tree,
        language: &str,
    ) {
        let content_version = server.documents.get(uri).unwrap().content_version();
        let incarnation = server.documents.get(uri).unwrap().incarnation();
        let landed = server
            .documents
            .get(uri)
            .map(|doc| {
                doc.publish_snapshot(&std::sync::Arc::new(
                    crate::document::snapshot::ParseSnapshot {
                        text: std::sync::Arc::from(text),
                        tree: Some(tree),
                        language: Some(language.to_string()),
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
    }

    /// The snapshot fast path of `resolve_injection_data` must produce
    /// exactly what the inline (live-tree) resolution produces — the fast
    /// path's output is forwarded verbatim to downstream servers, so a
    /// divergence would silently mis-forward.
    #[tokio::test]
    async fn bridge_fast_path_matches_inline_resolution() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();

        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &language,
            r#"
                ((string_literal
                   (string_content) @injection.content)
                 (#set! injection.language "html")
                 (#set! injection.combined))
            "#,
        )
        .expect("valid query");
        server
            .language
            .query_store()
            .insert_injection_query("rust".to_string(), std::sync::Arc::new(query));
        // The resolution answers only for a published parser.
        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), language.clone());
        let text = r#"fn main() { let open = "<div>"; let close = "</div>"; }"#;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("load rust grammar");
        let tree = parser.parse(text, None).expect("parse rust");

        let uri = Url::parse("file:///bridge_fast_path.md").unwrap();
        server
            .documents
            .insert(uri.clone(), text.to_string(), Some("rust".into()), None);
        server
            .documents
            .update_document(uri.clone(), text.to_string(), None);

        let injection = server.injection_coordinator();

        // INLINE: a current snapshot with no bridge_regions falls through to
        // the live-tree resolution.
        let incarnation = server
            .documents
            .latest_snapshot(&uri)
            .unwrap()
            .slot
            .current_incarnation;
        let content_version = server.documents.get(&uri).unwrap().content_version();
        let publish = |regions, parsed_version| {
            let landed = server
                .documents
                .get(&uri)
                .map(|doc| {
                    doc.publish_snapshot(&std::sync::Arc::new(
                        crate::document::snapshot::ParseSnapshot {
                            text: std::sync::Arc::from(text),
                            tree: Some(tree.clone()),
                            language: Some("rust".to_string()),
                            parsed_version,
                            incarnation,
                            injection_regions: None,
                            regions,
                            layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
                        },
                    ))
                })
                .unwrap_or(false);
            assert!(landed, "test publish must land");
        };
        publish(None, content_version);
        let inline = injection
            .resolve_injection_data(&uri, "rust")
            .expect("query present");
        assert_eq!(inline.len(), 1, "combined captures form one eager document");

        // FAST PATH: populate derives the bridge regions from the same tree
        // (same tracker → same region ids); a newer current snapshot carries
        // them and the resolver consumes them verbatim.
        let populated = server.cache.populate_injections(
            &uri,
            text,
            &tree,
            "rust",
            &server.language,
            &server.bridge.node_tracker_arc(),
            server.bridge.node_tracker_arc().mint_epoch(&uri),
            incarnation,
            true,
        );
        let populated = populated.expect("current pass populates");
        let regions = populated.regions.expect("gate was true");
        server
            .documents
            .update_document(uri.clone(), text.to_string(), None);
        let content_version = server.documents.get(&uri).unwrap().content_version();
        publish(Some(regions), content_version);
        let fast = injection
            .resolve_injection_data(&uri, "rust")
            .expect("query present");

        assert_eq!(
            inline.len(),
            fast.len(),
            "fast path must resolve the same regions"
        );
        for (a, b) in inline.iter().zip(fast.iter()) {
            assert_eq!(a.language, b.language, "canonical language must match");
            assert_eq!(a.region_id, b.region_id, "region id must match");
            assert_eq!(a.content, b.content, "clean content must match");
        }
    }

    /// A server-initiated edit is placed only if the text last forwarded for a
    /// region equals the text its geometry is resolved with. They are extracted
    /// on different paths, so a difference for some kind of region would refuse
    /// every edit there.
    #[rstest::rstest]
    #[case::plain("```lua\nlocal x\n```\n", "", "local x\n")]
    #[case::blockquote("> ```lua\n> local x\n> print(x)\n> ```\n", "", "local x\nprint(x)\n")]
    #[case::offset(
        "```lua\nlocal x\n```\n",
        "(#offset! @injection.content 0 2 0 0)",
        "cal x\n"
    )]
    #[case::combined(
        "```lua\nlocal x\n```\n\ntext\n\n```lua\nprint(x)\n```\n",
        "(#set! injection.combined)",
        "local x\n\n\n\n\n\nprint(x)\n"
    )]
    #[tokio::test]
    async fn forwarded_content_equals_the_content_geometry_is_resolved_with(
        #[case] text: &str,
        #[case] directive: &str,
        #[case] expected: &str,
    ) {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let grammar: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &grammar,
            &format!(
                "((fenced_code_block (code_fence_content) @injection.content) \
                 (#set! injection.language \"lua\") {directive})"
            ),
        )
        .expect("valid query");
        server
            .language
            .query_store()
            .insert_injection_query("markdown".to_string(), std::sync::Arc::new(query));
        server
            .language
            .language_registry_for_parallel()
            .register("markdown".to_string(), grammar.clone());
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&grammar).expect("load grammar");
        let uri = Url::parse("file:///forwarded_content.md").unwrap();
        let tree = parser.parse(text, None).expect("parse markdown");
        let incarnation = server.documents.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".into()),
            Some(tree.clone()),
        );

        let forwarded = server
            .injection_coordinator()
            .resolve_injection_data(&uri, "markdown")
            .expect("parser and query present");
        assert_eq!(forwarded.len(), 1);
        assert_eq!(forwarded[0].content, expected);
        let resolved = crate::lsp::lsp_impl::region_offset::resolve_region(
            &server.documents,
            &server.language,
            &server.bridge,
            &uri,
            &forwarded[0].region_id,
        )
        .expect("the region resolves");
        assert_eq!(resolved.virtual_content, forwarded[0].content);

        // The above had no published regions and extracted the text on demand.
        // Normally the parse pass has done it and its text is forwarded.
        let tracker = server.bridge.node_tracker_arc();
        let published = server
            .cache
            .populate_injections(
                &uri,
                text,
                &tree,
                "markdown",
                &server.language,
                &tracker,
                tracker.mint_epoch(&uri),
                incarnation,
                true,
            )
            .expect("current pass populates")
            .regions
            .expect("bridge regions were requested");
        assert_eq!(published.bridge.len(), 1);
        assert_eq!(published.bridge[0].region_id, forwarded[0].region_id);
        assert_eq!(published.bridge[0].content, resolved.virtual_content);
    }

    #[rstest::rstest]
    #[case::query_reload(true, false)]
    #[case::queue_backpressure(false, false)]
    #[case::unopened_queue_backpressure(false, true)]
    #[tokio::test]
    async fn rejected_reopen_resynchronizes_all_regions(
        #[case] query_reload: bool,
        #[case] unopened: bool,
    ) {
        use crate::lsp::bridge::OutboundMessage;
        use crate::lsp::bridge::VirtualDocumentUri;
        use crate::lsp::bridge::{ConnectionKey, OpenOutcome};
        use crate::lsp::bridge::{ConnectionState, test_helpers};

        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".into(), language.clone());
        let install_query = |offset: usize| {
            let source = format!(
                r#"((string_literal (string_content) @injection.content)
                (#set! injection.language "rust") (#offset! @injection.content 0 {offset} 0 0))"#
            );
            server.language.query_store().insert_injection_query(
                "rust".into(),
                std::sync::Arc::new(tree_sitter::Query::new(&language, &source).unwrap()),
            );
        };
        install_query(0);
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = Url::parse("file:///reopen-query-sync.rs").unwrap();
        let text = r#"fn main() { let a = "old1"; let b = "old2"; }"#;
        let incarnation = server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let coordinator = server.injection_coordinator();
        let revision = coordinator.reopen_revision(&uri).unwrap();
        let mut old = coordinator.resolve_injection_data(&uri, "rust").unwrap();
        let resolved = old.clone();
        if !query_reload {
            for region in &mut old {
                region.content = format!("stale-{}", region.content);
            }
        }
        assert_eq!(old.len(), 2);
        let pool = server.bridge.pool();
        pool.open_host_incarnation(&uri, incarnation).await;
        let key = ConnectionKey::for_server("test");
        let handle = test_helpers::create_handle_with_state(ConnectionState::Ready).await;
        pool.insert_connection(std::sync::Arc::clone(&handle)).await;
        server
            .settings_manager
            .apply_settings(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: std::collections::HashMap::from([(
                    "test".into(),
                    crate::config::settings::BridgeServerConfig {
                        cmd: Some(vec!["sh".into(), "-c".into(), "cat > /dev/null".into()]),
                        languages: Some(vec!["rust".into()]),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            });
        let host_uri = crate::lsp::lsp_impl::url_to_uri(&uri).unwrap();
        let (mut sender, mut received) = tokio::sync::mpsc::channel(8);
        for region in old.iter().filter(|_| !unopened) {
            pool.record_latest_virtual_content(
                &uri,
                incarnation,
                &region.language,
                &region.region_id,
                &region.content,
            );
            pool.ensure_document_opened_from_snapshot(
                &mut sender,
                &uri,
                &VirtualDocumentUri::new(&host_uri, &region.language, &region.region_id),
                &region.content,
                &key,
            )
            .await
            .unwrap();
            received.recv().await.unwrap();
        }
        // Keep a weaker, already-scheduled pass in flight: it must not absorb
        // the authoritative forwarding needed after a partially enqueued repair.
        let _weaker = coordinator
            .settle_retry_waiters
            .claim("open-injection", &uri, Some(incarnation))
            .unwrap();
        let reserved = if query_reload {
            install_query(1);
            server.cache.bump_semantic_token_generation();
            None
        } else {
            Some(handle.reserve_outbound_capacity_for_test().await)
        };
        let current = coordinator.resolve_injection_data(&uri, "rust").unwrap();
        assert_eq!(
            old.iter().map(|r| &r.region_id).collect::<Vec<_>>(),
            current.iter().map(|r| &r.region_id).collect::<Vec<_>>()
        );
        assert!(
            old.iter()
                .zip(&current)
                .all(|(a, b)| a.content != b.content)
        );
        let outcome = coordinator
            .reopen_server_documents(
                &server.settings_manager.load_settings(),
                "rust",
                &uri,
                revision,
                &key,
                resolved,
            )
            .await;
        assert_eq!(outcome, OpenOutcome::NotOpened);
        if !query_reload {
            assert_eq!(
                coordinator.reopen_snapshot_state(&uri, revision),
                super::ReopenSnapshotState::Current,
                "backpressure must fail repair without changing its snapshot"
            );
        }
        // Probe normal opens on fresh connections: they consume the forwarded
        // cache, which must also stop overriding current content with old text.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut attempt = 0;
            loop {
                let probe_key = ConnectionKey::for_server(format!("probe-{attempt}"));
                attempt += 1;
                let mut all_current = true;
                for (before, after) in old.iter().zip(&current) {
                    pool.ensure_document_opened(
                        &mut sender,
                        &uri,
                        &VirtualDocumentUri::new(&host_uri, &before.language, &before.region_id),
                        &before.content,
                        &probe_key,
                    )
                    .await
                    .unwrap();
                    let OutboundMessage::Untracked(message) = received.recv().await.unwrap() else {
                        panic!("expected notification")
                    };
                    all_current &= message["params"]["textDocument"]["text"] == after.content;
                }
                if all_current {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("failed repair must refresh the forwarded cache without an edit");
        if !query_reload && !unopened {
            assert!(
                coordinator
                    .settle_retry_waiters
                    .claim("injection", &uri, Some(incarnation))
                    .is_none(),
                "a failed first retry must keep synchronization pending"
            );
        }
        if unopened {
            // Keep the queue full until the detached eager attempt has also
            // failed, rather than letting a late first attempt consume capacity.
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while !server.bridge.eager_open_tasks_finished(&uri) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        drop(reserved);
        if unopened {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while !current.iter().all(|region| {
                    pool.is_document_opened_on_connection(
                        &VirtualDocumentUri::new(&host_uri, &region.language, &region.region_id),
                        &key,
                    )
                }) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("a failed didOpen must recover after queue capacity returns");
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if coordinator
                    .settle_retry_waiters
                    .claim("injection", &uri, Some(incarnation))
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("recovery must finish after queue capacity returns");
        // Both regions opened before the rejection were synchronized, including
        // the earlier batch region. An authoritative repeat should send nothing.
        for region in &current {
            pool.ensure_document_opened_from_snapshot(
                &mut sender,
                &uri,
                &VirtualDocumentUri::new(&host_uri, &region.language, &region.region_id),
                &region.content,
                &key,
            )
            .await
            .unwrap();
        }
        assert!(
            received.try_recv().is_err(),
            "reconciliation must synchronize already-opened content too"
        );
    }

    /// The tree says which regions exist. An edit can leave the identity
    /// tracker predicting a region where the reparsed tree has none (the node
    /// grew at its end, or the text diff placed it elsewhere), so the region
    /// is minted under a new id and the document opened under the old id has
    /// nothing left to close it but this pass.
    #[tokio::test]
    async fn injection_pass_closes_documents_of_regions_the_tree_no_longer_has() {
        use crate::lsp::bridge::{
            ConnectionKey, ConnectionState, VirtualDocumentUri, test_helpers,
        };

        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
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
                    r#"((string_literal (string_content) @injection.content)
                    (#set! injection.language "rust"))"#,
                )
                .unwrap(),
            ),
        );
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = Url::parse("file:///orphaned-region.rs").unwrap();
        let text = r#"fn main() { let a = "live"; }"#;
        let incarnation = server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let coordinator = server.injection_coordinator();
        let live = coordinator.resolve_injection_data(&uri, "rust").unwrap();
        assert_eq!(live.len(), 1);

        let pool = server.bridge.pool();
        pool.open_host_incarnation(&uri, incarnation).await;
        let key = ConnectionKey::for_server("test");
        pool.insert_connection(
            test_helpers::create_handle_with_state(ConnectionState::Ready).await,
        )
        .await;
        server
            .settings_manager
            .apply_settings(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: std::collections::HashMap::from([(
                    "test".into(),
                    crate::config::settings::BridgeServerConfig {
                        cmd: Some(vec!["sh".into(), "-c".into(), "cat > /dev/null".into()]),
                        languages: Some(vec!["rust".into()]),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            });
        let host_uri = crate::lsp::lsp_impl::url_to_uri(&uri).unwrap();
        let virtual_uri = |region_id: &str| VirtualDocumentUri::new(&host_uri, "rust", region_id);
        let live_doc = virtual_uri(&live[0].region_id);
        let orphaned_doc = virtual_uri(&ulid::Ulid::generate().to_string());
        // A formatting step's throwaway document belongs to its pipeline.
        let scratch_doc = virtual_uri(&format!(
            "{}{}0-0",
            live[0].region_id,
            VirtualDocumentUri::SCRATCH_ID_MARKER
        ));
        let (mut sender, mut received) = tokio::sync::mpsc::channel(8);
        for doc in [&live_doc, &orphaned_doc, &scratch_doc] {
            pool.ensure_document_opened_from_snapshot(&mut sender, &uri, doc, "live", &key)
                .await
                .unwrap();
            received.recv().await.unwrap();
        }
        let orphaned_slot =
            crate::lsp::diagnostic_cache::DiagnosticSource::Region(orphaned_doc.region_id().into());
        server.diagnostics.record(
            &uri,
            orphaned_slot.clone(),
            "test".into(),
            None,
            vec![tower_lsp_server::ls_types::Diagnostic::default()],
        );

        coordinator
            .process_injections_after_lifecycle_lock(&uri, false, None, async {})
            .await;

        assert!(
            !pool.is_document_opened_on_connection(&orphaned_doc, &key),
            "a region the tree no longer has must not stay open downstream"
        );
        assert!(
            !server
                .diagnostics
                .snapshot(&uri)
                .contains_key(&orphaned_slot),
            "nor keep its pushed diagnostics"
        );
        assert!(pool.is_document_opened_on_connection(&live_doc, &key));
        assert!(pool.is_document_opened_on_connection(&scratch_doc, &key));
    }

    /// Once the last region slot is evicted, the reparse loop sees no region
    /// slot left and does not republish, so the pass that evicts it must take
    /// what the editor shows for it back out. A reload that drops the host's
    /// injection query while its server stays selected leaves no region and
    /// nothing else to publish.
    #[tokio::test]
    async fn injection_pass_retracts_the_last_orphaned_region_diagnostics() {
        use crate::lsp::bridge::{
            ConnectionKey, ConnectionState, VirtualDocumentUri, test_helpers,
        };

        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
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
                    r#"((string_literal (string_content) @injection.content)
                    (#set! injection.language "rust"))"#,
                )
                .unwrap(),
            ),
        );
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = Url::parse("file:///retracted-orphan.rs").unwrap();
        let text = r#"fn main() { let a = "live"; }"#;
        let incarnation = server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let coordinator = server.injection_coordinator();
        let regions = coordinator.resolve_injection_data(&uri, "rust").unwrap();
        assert_eq!(regions.len(), 1);

        let pool = server.bridge.pool();
        pool.open_host_incarnation(&uri, incarnation).await;
        let key = ConnectionKey::for_server("test");
        pool.insert_connection(
            test_helpers::create_handle_with_state(ConnectionState::Ready).await,
        )
        .await;
        server
            .settings_manager
            .apply_settings(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: std::collections::HashMap::from([(
                    "test".into(),
                    crate::config::settings::BridgeServerConfig {
                        cmd: Some(vec!["sh".into(), "-c".into(), "cat > /dev/null".into()]),
                        languages: Some(vec!["rust".into()]),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            });
        let host_uri = crate::lsp::lsp_impl::url_to_uri(&uri).unwrap();
        let region_doc = VirtualDocumentUri::new(&host_uri, "rust", &regions[0].region_id);
        let (mut sender, mut received) = tokio::sync::mpsc::channel(8);
        pool.ensure_document_opened_from_snapshot(&mut sender, &uri, &region_doc, "live", &key)
            .await
            .unwrap();
        received.recv().await.unwrap();
        server.diagnostics.record(
            &uri,
            crate::lsp::diagnostic_cache::DiagnosticSource::Region(regions[0].region_id.clone()),
            "test".into(),
            None,
            vec![tower_lsp_server::ls_types::Diagnostic {
                message: "from the region".into(),
                ..Default::default()
            }],
        );
        super::super::DiagnosticPublisher::new(server)
            .republish(&uri)
            .await;
        assert_eq!(
            server
                .diagnostics
                .last_published(&uri)
                .map(|published| published.len()),
            Some(1),
            "precondition: the editor shows the region's diagnostic"
        );

        server.language.query_store().remove_queries("rust");
        coordinator
            .process_injections_after_lifecycle_lock(&uri, false, None, async {})
            .await;

        assert!(!pool.is_document_opened_on_connection(&region_doc, &key));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while server
                .diagnostics
                .last_published(&uri)
                .is_some_and(|published| !published.is_empty())
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the pass that evicts the last region slot must retract its diagnostics");
    }

    /// The orphan sweep reads the regions the tree has, held ones included:
    /// a held region (its prepare pending or failed) is live, only not sent,
    /// so the document its server holds prepared stays open through the pass.
    #[tokio::test]
    async fn the_orphan_sweep_keeps_a_held_regions_documents() {
        use crate::lsp::bridge::{ConnectionKey, VirtualDocumentUri};
        let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = LspService::new(|client| {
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
        let settings = crate::config::WorkspaceSettings {
            auto_install: false,
            language_servers: [(
                "peer".to_string(),
                crate::lsp::bridge::test_helpers::devnull_config_for_language("rust"),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        // Selected, so the pass's retraction of deselected servers keeps it.
        server.settings_manager.apply_settings(settings.clone());
        server.bridge.prepare_settings_changed(&Arc::new(settings));
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = Url::parse("file:///held-survives-sweep.rs").unwrap();
        let text = r#"fn main() { let x = "a"; }"#;
        let incarnation = server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        pool.open_host_incarnation(&uri, incarnation).await;
        let key = ConnectionKey::for_server("peer");
        pool.record_prepare_advertisement(&key, true);
        let region = server
            .injection_coordinator()
            .resolve_injection_data(&uri, "rust")
            .unwrap()
            .remove(0);
        let virtual_text = {
            let tree = parser.parse(text, None).unwrap();
            let query = server.language.injection_query("rust").unwrap();
            crate::language::injection::InjectionResolver::resolve_all(
                &server.language,
                &crate::language::NodeTracker::new(),
                &uri,
                &tree,
                text,
                &query,
                incarnation,
            )
            .remove(0)
            .virtual_content
        };
        let target = server.bridge.prepare_target("rust", "rust").unwrap();
        server.bridge.answer_prepare_for_test(
            &target,
            crate::lsp::bridge::PrepareInput {
                host_uri: &uri,
                host_language: "rust",
                injection_language: "rust",
                region_id: &region.region_id,
                virtual_text: &virtual_text,
                gaps: &[],
            },
            crate::lsp::bridge::PrepareAnswer::Unusable,
            true,
        );
        // Its server holds the text prepared, sent before the peer failed:
        // the unprepared-held close keeps that.
        let held_doc = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
            "rust",
            &region.region_id,
        );
        let map = crate::lsp::bridge::apply_prepare_result(
            &virtual_text,
            &crate::lsp::bridge::VirtualLayout::single(&virtual_text),
            None,
        )
        .unwrap()
        .map;
        server.bridge.insert_ready_test_connection("peer").await;
        server
            .bridge
            .register_opened_document_for_test(&uri, &held_doc, &key)
            .await;
        server
            .bridge
            .record_sent_prepared_for_test(&held_doc, &key, &virtual_text, &map);
        let injection = server.injection_coordinator();
        assert!(
            injection
                .resolve_injection_data(&uri, "rust")
                .unwrap()
                .iter()
                .all(|injection| injection.held),
            "precondition: the region is held"
        );

        injection
            .process_injections_after_lifecycle_lock(&uri, false, None, async {})
            .await;

        assert!(
            pool.is_document_opened_on_connection(&held_doc, &key),
            "a held region is one the tree has: its document must stay open"
        );
    }

    /// The orphan sweep forgets the prepare answers of the regions it closes,
    /// as every other region close does: a reminted region's old id is named
    /// by nothing again, so its answer would otherwise linger until the host
    /// closes.
    #[tokio::test]
    async fn the_orphan_sweep_forgets_the_prepare_answers_of_regions_it_closes() {
        use crate::lsp::bridge::{ConnectionKey, VirtualDocumentUri};
        let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = LspService::new(|client| {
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
        // Selected, so the pass's retraction of deselected servers keeps the
        // orphaned document for the sweep.
        server
            .settings_manager
            .apply_settings(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: [(
                    "peer".to_string(),
                    crate::lsp::bridge::test_helpers::devnull_config_for_language("rust"),
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            });
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = Url::parse("file:///orphan-forgets-prepare.rs").unwrap();
        let text = r#"fn main() { let x = "a"; }"#;
        let incarnation = server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        pool.open_host_incarnation(&uri, incarnation).await;
        let orphaned = ulid::Ulid::generate().to_string();
        let orphaned_doc = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&uri).unwrap(),
            "rust",
            &orphaned,
        );
        let key = ConnectionKey::for_server("peer");
        server.bridge.insert_ready_test_connection("peer").await;
        server
            .bridge
            .register_opened_document_for_test(&uri, &orphaned_doc, &key)
            .await;
        // Answered while the region still existed.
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
        let content = "x";
        let answer =
            serde_json::from_value(serde_json::json!({"segments": [{"type": "content"}]})).unwrap();
        server.bridge.answer_prepare_for_test(
            &target,
            crate::lsp::bridge::PrepareInput {
                host_uri: &uri,
                host_language: "rust",
                injection_language: "rust",
                region_id: &orphaned,
                virtual_text: content,
                gaps: &[],
            },
            crate::lsp::bridge::PrepareAnswer::Prepared(Arc::new(
                crate::lsp::bridge::apply_prepare_result(
                    content,
                    &crate::lsp::bridge::VirtualLayout::single(content),
                    Some(answer),
                )
                .unwrap(),
            )),
            true,
        );
        let prepared = || {
            server
                .bridge
                .prepare_region(&uri, "rust", &orphaned)
                .prepared
        };
        assert!(prepared(), "precondition: the region's answer is held");

        server
            .injection_coordinator()
            .process_injections_after_lifecycle_lock(&uri, false, None, async {})
            .await;

        assert!(
            !pool.is_document_opened_on_connection(&orphaned_doc, &key),
            "precondition: the sweep closed the orphaned region's document"
        );
        assert!(
            !prepared(),
            "the sweep must forget the prepare answer of the region it closed"
        );
    }

    /// Closing a held region's document on the server that holds it as is
    /// evicts that server's diagnostics for the region only: another server
    /// holding the region prepared keeps its own.
    #[tokio::test]
    async fn closing_one_servers_unprepared_document_keeps_anothers_diagnostics() {
        use crate::lsp::bridge::ConnectionKey;
        use crate::lsp::bridge::VirtualDocumentUri;
        use crate::lsp::diagnostic_cache::DiagnosticSource;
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
        let host = url::Url::parse("file:///test/held-two-servers.md").unwrap();
        let region = "01JPMQ8ZYYQA1W3AVPW4JDRZFR";
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host).unwrap(),
            "lua",
            region,
        );
        let map = crate::lsp::bridge::apply_prepare_result(
            "x",
            &crate::lsp::bridge::VirtualLayout::single("x"),
            None,
        )
        .unwrap()
        .map;
        for name in ["as-is", "prepared"] {
            server.bridge.insert_ready_test_connection(name).await;
            let key = ConnectionKey::for_server(name);
            server
                .bridge
                .register_opened_document_for_test(&host, &virtual_uri, &key)
                .await;
            if name == "prepared" {
                server
                    .bridge
                    .record_sent_prepared_for_test(&virtual_uri, &key, "x", &map);
            } else {
                server
                    .bridge
                    .record_sent_as_is_for_test(&virtual_uri, &key, "x");
            }
            server.diagnostics.record(
                &host,
                DiagnosticSource::Region(region.to_string()),
                name.to_string(),
                None,
                vec![tower_lsp_server::ls_types::Diagnostic::default()],
            );
        }
        server
            .injection_coordinator()
            .close_unprepared_held(&host, &[("lua", region)])
            .await;
        let slots = server.diagnostics.snapshot(&host);
        let servers = &slots[&DiagnosticSource::Region(region.to_string())];
        assert!(!servers.contains_key("as-is"), "{servers:?}");
        assert!(servers.contains_key("prepared"), "{servers:?}");
    }

    /// Closing a held region's unprepared document tells the editor its
    /// server's diagnostics are gone: the pass may be a prepare resync, which
    /// no editor event or collection follows, and the region stays live, so
    /// its other slots still merge and nothing else drops what was shown.
    #[tokio::test]
    async fn closing_an_unprepared_held_document_asks_the_editor_to_pull_again() {
        use crate::lsp::bridge::ConnectionKey;
        use crate::lsp::bridge::VirtualDocumentUri;
        use crate::lsp::diagnostic_cache::DiagnosticSource;
        use std::sync::Arc;
        use tower_lsp_server::ls_types::{
            ClientCapabilities, DiagnosticWorkspaceClientCapabilities, WorkspaceClientCapabilities,
        };
        let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = tower_lsp_server::LspService::new(|client| {
            crate::lsp::lsp_impl::Kakehashi::with_cancel_forwarder(
                client,
                Arc::clone(&pool),
                crate::lsp::CancelForwarder::new(Arc::clone(&pool)),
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
        let host = url::Url::parse("file:///test/held-closed-tells-editor.md").unwrap();
        let region = "01JPMQ8ZYYQA1W3AVPW4JDRZFS";
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host).unwrap(),
            "lua",
            region,
        );
        server.bridge.insert_ready_test_connection("as-is").await;
        let key = ConnectionKey::for_server("as-is");
        server
            .bridge
            .register_opened_document_for_test(&host, &virtual_uri, &key)
            .await;
        server
            .bridge
            .record_sent_as_is_for_test(&virtual_uri, &key, "x");
        server.diagnostics.record(
            &host,
            DiagnosticSource::Region(region.to_string()),
            "as-is".to_string(),
            None,
            vec![tower_lsp_server::ls_types::Diagnostic::default()],
        );
        server
            .injection_coordinator()
            .close_unprepared_held(&host, &[("lua", region)])
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while server.diagnostics.metrics_snapshot().refreshes_requested == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the editor must be asked to pull the host again");
    }

    /// The lifecycle pass holds a region its peer answered unusably as
    /// failed — no request reads coordinates through it — and one still
    /// pending as merely held.
    #[tokio::test]
    async fn the_lifecycle_pass_holds_a_region_its_peer_failed_as_failed() {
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
        let incarnation = server.documents.get(&uri).unwrap().incarnation();
        pool.open_host_incarnation(&uri, incarnation).await;
        pool.record_prepare_advertisement(
            &crate::lsp::bridge::ConnectionKey::for_server("peer"),
            true,
        );
        let target = server.bridge.prepare_target("rust", "rust").unwrap();
        // The region's own text: the probe above, finding the peer
        // configured, presented it held, with none.
        let virtual_text = {
            let tree = parser.parse(text, None).unwrap();
            let query = server.language.injection_query("rust").unwrap();
            crate::language::injection::InjectionResolver::resolve_all(
                &server.language,
                &crate::language::NodeTracker::new(),
                &uri,
                &tree,
                text,
                &query,
                incarnation,
            )
            .remove(0)
            .virtual_content
        };
        let input = crate::lsp::bridge::PrepareInput {
            host_uri: &uri,
            host_language: "rust",
            injection_language: "rust",
            region_id: &region.region_id,
            virtual_text: &virtual_text,
            gaps: &[],
        };
        let injection = server.injection_coordinator();
        let failed = || pool.prepare_failed(&uri, "rust", &region.region_id, None);
        let revoked = |prepared: &crate::lsp::bridge::PreparedDocument| {
            pool.prepare_failed(&uri, "rust", &region.region_id, Some(&prepared.map))
        };
        // An answer for the input taken before it was asked again and failed.
        let before = pool.prepare_failures_for_test().answered_for_test(input, 0);
        server.bridge.answer_prepare_for_test(
            &target,
            input,
            crate::lsp::bridge::PrepareAnswer::Unusable,
            true,
        );
        // An answer for it taken after the failure, before the pass found it.
        let after = pool
            .prepare_failures_for_test()
            .answered_for_test(input, u64::MAX);
        injection.process_injections_for_resync(&uri).await;
        assert!(failed());
        // The failure is the input's, not the pass's: an answer for that
        // input taken after it is not refused by it, one taken before is.
        assert!(!revoked(&after));
        assert!(revoked(&before));
    }

    /// A probe that finds no prepare target leaves the region's lookups be:
    /// off the side effect lock, it may have found none before a peer was enabled
    /// and the lifecycle pass looked the region up under it. The lifecycle
    /// pass forgets them.
    #[tokio::test]
    async fn a_probe_without_a_target_forgets_nothing() {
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
        // Looked up by the lifecycle pass under a peer since enabled, say.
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
        let prepared = || {
            server
                .bridge
                .prepare_region(&uri, "rust", &region.region_id)
                .prepared
        };
        assert!(prepared());
        let injection = server.injection_coordinator();
        // The probe, with the target it found missing.
        injection.resolve_injection_data(&uri, "rust").unwrap();
        assert!(prepared(), "a probe forgets nothing");
        injection
            .resolve_injection_data_as(&uri, "rust", super::PrepareHolder::LifecyclePass)
            .unwrap();
        assert!(!prepared(), "the lifecycle pass forgets it");
    }

    /// A reopen looks its regions' answers up off the side effect lock and opens
    /// later: after the prepare epoch moved, the resync pass sends what the
    /// new epoch gives, and an open with an answer from before would
    /// overwrite it. It is refused, and the retry looks again.
    #[tokio::test]
    async fn reopen_rejects_answers_from_before_the_prepare_epoch_moved() {
        use std::sync::Arc;
        let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = LspService::new(|client| {
            crate::lsp::lsp_impl::Kakehashi::with_cancel_forwarder(
                client,
                Arc::clone(&pool),
                crate::lsp::CancelForwarder::new(Arc::clone(&pool)),
            )
        });
        let server = service.inner();
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let uri = Url::parse("file:///reopen-prepare-epoch.rs").unwrap();
        let text = "fn main() {}";
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let injection = server.injection_coordinator();
        let revision = injection.reopen_revision(&uri).unwrap();
        assert_eq!(
            injection.reopen_document_revision(&uri, revision),
            Some(revision.document)
        );
        pool.advance_prepare_epoch();
        assert_eq!(injection.reopen_document_revision(&uri, revision), None);
        assert_ne!(
            injection.reopen_snapshot_state(&uri, revision),
            super::ReopenSnapshotState::Current,
            "the retry looks again"
        );
    }

    #[rstest::rstest]
    #[case::completed_reload(false)]
    #[case::reload_in_progress(true)]
    #[tokio::test]
    async fn reopen_rejects_queries_changed_without_a_document_edit(#[case] in_progress: bool) {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let uri = Url::parse("file:///reopen-query-generation.rs").unwrap();
        let text = "fn main() {}";
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let injection = server.injection_coordinator();
        let revision = injection.reopen_revision(&uri).unwrap();
        assert_eq!(
            injection.reopen_snapshot_state(&uri, revision),
            super::ReopenSnapshotState::Current
        );
        assert_eq!(
            injection.reopen_document_revision(&uri, revision),
            Some(revision.document)
        );
        if in_progress {
            server.parser_pool.lock().unwrap().begin_reload();
        } else {
            server.cache.bump_semantic_token_generation();
        }
        assert_eq!(
            injection.document_revision(&uri),
            Some(revision.document),
            "reload preserves the document revision"
        );
        assert_eq!(
            injection.reopen_document_revision(&uri, revision),
            None,
            "enqueue must reject the retired query result"
        );
        assert_eq!(
            injection.reopen_snapshot_state(&uri, revision),
            super::ReopenSnapshotState::Changed,
            "empty and no-target results need the same query guard"
        );
        if in_progress {
            server.parser_pool.lock().unwrap().finish_reload();
        }
    }

    #[rstest::rstest]
    #[case::current(false, crate::lsp::bridge::OpenOutcome::NotApplicable)]
    #[case::edited(true, crate::lsp::bridge::OpenOutcome::NotOpened)]
    #[tokio::test]
    async fn reopen_not_applicable_requires_the_resolved_revision(
        #[case] edited: bool,
        #[case] expected: crate::lsp::bridge::OpenOutcome,
    ) {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let uri = Url::parse("file:///reopen-not-applicable.rs").unwrap();
        let text = "fn main() {}";
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let injection = server.injection_coordinator();
        let revision = injection.reopen_revision(&uri).unwrap();
        if edited {
            let newer = "fn newer() {}";
            server
                .documents
                .update_document(uri.clone(), newer.into(), None);
            publish_test_snapshot(
                server,
                &uri,
                newer,
                parser.parse(newer, None).unwrap(),
                "rust",
            );
        }
        // These nonempty resolved regions belong to the captured revision.
        // A no-target answer must not validate them against a newer parse.
        let outcome = injection
            .reopen_server_documents(
                &server.settings_manager.load_settings(),
                "rust",
                &uri,
                revision,
                &crate::lsp::bridge::ConnectionKey::for_server("not-selected"),
                vec![super::BridgeInjection {
                    language: "python".into(),
                    region_id: "00000000000000000000000000".into(),
                    content: "old()".into(),
                    held: false,
                    prepared: None,
                }],
            )
            .await;
        assert_eq!(outcome, expected);
    }

    #[rstest::rstest]
    #[case::edited(false)]
    #[case::reopened(true)]
    #[tokio::test]
    async fn reopen_empty_result_cannot_be_confirmed_by_a_newer_snapshot(#[case] reopen: bool) {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".into(), language.clone());
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = Url::parse("file:///reopen-revision.rs").unwrap();
        let text = "fn main() {}";
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let injection = server.injection_coordinator();
        let revision = injection.reopen_revision(&uri).unwrap();
        assert!(
            injection
                .bridge_injections(&uri)
                .unwrap()
                .1
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            injection.reopen_snapshot_state(&uri, revision),
            super::ReopenSnapshotState::Current
        );

        if reopen {
            server.documents.remove(&uri);
            server.documents.insert(
                uri.clone(),
                text.into(),
                Some("rust".into()),
                parser.parse(text, None),
            );
        } else {
            let edited = "fn newer() {}";
            server
                .documents
                .update_document(uri.clone(), edited.into(), None);
            publish_test_snapshot(
                server,
                &uri,
                edited,
                parser.parse(edited, None).unwrap(),
                "rust",
            );
        }
        assert!(
            injection.snapshot_is_current(&uri),
            "precondition: the replacement parse is already current"
        );
        assert_eq!(
            injection.reopen_snapshot_state(&uri, revision),
            super::ReopenSnapshotState::Changed,
            "the replacement snapshot cannot confirm the old empty resolution"
        );
    }

    #[rstest::rstest]
    #[case::with_query(true)]
    #[case::without_query(false)]
    #[tokio::test]
    async fn bridge_fast_path_rejects_a_language_from_before_redetection(#[case] has_query: bool) {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        // Both names have a published parser, so a stale language cannot
        // be rejected merely because its parser has not finished loading.
        for name in ["rust", "old-rust"] {
            server
                .language
                .language_registry_for_parallel()
                .register(name.into(), language.clone());
            if has_query {
                // The query matches the string below, so only a cache hit
                // can answer with the published empty result.
                server.language.query_store().insert_injection_query(
                    name.into(),
                    std::sync::Arc::new(
                        tree_sitter::Query::new(
                            &language,
                            r#"((string_literal (string_content) @injection.content)
                                (#set! injection.language "html"))"#,
                        )
                        .unwrap(),
                    ),
                );
            }
        }
        let uri = Url::parse("file:///redetected.rs").unwrap();
        let text = r#"fn main() { let _ = "<p></p>"; }"#;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let snapshot = server
            .documents
            .latest_snapshot(&uri)
            .unwrap()
            .slot
            .snapshot
            .unwrap();
        assert!(server.documents.complete_parse(
            &uri,
            crate::document::LanguageCheck::Expect(Some("rust")),
            &snapshot,
            Some(crate::document::snapshot::ResolvedRegions::empty(
                server.cache.semantic_token_generation(),
            )),
        ));
        let injection = server.injection_coordinator();
        assert!(
            injection
                .resolve_injection_data(&uri, "rust")
                .unwrap()
                .is_empty(),
            "the current language consumes the cached result instead of re-running its query"
        );
        assert!(
            injection.resolve_injection_data(&uri, "old-rust").is_none(),
            "a language screened before redetection must not validate the replacement snapshot's empty result"
        );
    }

    /// A reload takes the tree away until the replacement parse lands, that
    /// parse may end without a tree, and a language publishes its queries
    /// before its parser. A tree-less document could not be looked at in any
    /// of these states.
    #[tokio::test]
    async fn tree_less_document_is_undeterminable() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &language,
            r#"((string_literal (string_content) @injection.content)
                (#set! injection.language "html"))"#,
        )
        .expect("valid query");
        server
            .language
            .query_store()
            .insert_injection_query("rust".to_string(), std::sync::Arc::new(query));
        let uri = Url::parse("file:///tree_less.rs").unwrap();
        let incarnation = server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".into()),
            None,
        );
        server.documents.invalidate_all_parses();
        let injection = server.injection_coordinator();

        assert!(
            injection.resolve_injection_data(&uri, "rust").is_none(),
            "query published, parser not yet: the publication is in progress"
        );

        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), language);
        assert!(
            injection.resolve_injection_data(&uri, "rust").is_none(),
            "the replacement parse is still to come"
        );

        let live = server.documents.get(&uri).unwrap().content_version();
        server
            .documents
            .publish_treeless_parse(&uri, incarnation, live);
        assert!(injection.snapshot_is_current(&uri));
        assert!(
            injection.resolve_injection_data(&uri, "rust").is_none(),
            "a document whose parse ended without a tree could not be looked at"
        );
    }

    /// Queries are published before the parser, so a language whose parser is
    /// visible and whose injection query is absent genuinely has none; only a
    /// language still publishing is undeterminable.
    #[tokio::test]
    async fn missing_injection_query_is_definitive_once_the_parser_is_published() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let text = "fn main() {}";
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("set language");
        let tree = parser.parse(text, None).expect("parse rust");
        let uri = Url::parse("file:///no_query.rs").unwrap();
        server
            .documents
            .insert(uri.clone(), text.to_string(), Some("rust".into()), None);
        server
            .documents
            .update_document(uri.clone(), text.to_string(), Some(tree));
        let injection = server.injection_coordinator();

        assert!(
            injection.resolve_injection_data(&uri, "rust").is_none(),
            "no parser published: the load is still publishing"
        );

        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), language);
        assert!(
            injection
                .resolve_injection_data(&uri, "rust")
                .is_some_and(|regions| regions.is_empty()),
            "parser published and no injection query: genuinely no injections"
        );
    }

    /// A settings reload swaps parsers and queries in place while the reload
    /// guard is held; a parser and a query read in that window may come from
    /// different generations, so nothing read then is evidence. The inline
    /// resolution must answer "could not look" for its duration.
    #[tokio::test]
    async fn inline_resolution_is_undeterminable_while_a_reload_is_in_progress() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &language,
            r#"((string_literal (string_content) @injection.content)
                (#set! injection.language "html"))"#,
        )
        .expect("valid query");
        server
            .language
            .query_store()
            .insert_injection_query("rust".to_string(), std::sync::Arc::new(query));
        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), language.clone());
        let text = r#"fn main() { let open = "<div>"; }"#;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("set language");
        let tree = parser.parse(text, None).expect("parse rust");
        let uri = Url::parse("file:///reloading.rs").unwrap();
        server
            .documents
            .insert(uri.clone(), text.to_string(), Some("rust".into()), None);
        server
            .documents
            .update_document(uri.clone(), text.to_string(), None);
        publish_test_snapshot(server, &uri, text, tree, "rust");
        let injection = server.injection_coordinator();

        assert!(
            injection
                .resolve_injection_data(&uri, "rust")
                .is_some_and(|regions| regions.len() == 1),
            "settled: the region resolves"
        );

        server
            .parser_pool
            .lock()
            .expect("parser pool lock")
            .begin_reload();
        assert!(
            injection.resolve_injection_data(&uri, "rust").is_none(),
            "mid-reload, parser and query may disagree: could not look"
        );
        server
            .parser_pool
            .lock()
            .expect("parser pool lock")
            .finish_reload();
        assert!(
            injection
                .resolve_injection_data(&uri, "rust")
                .is_some_and(|regions| regions.len() == 1),
            "settled again: the region resolves"
        );

        // The snapshot fast path too: regions a parse published under the
        // current generation are not evidence while a reload is swapping
        // the query they were derived from.
        let populated = server
            .cache
            .populate_injections(
                &uri,
                text,
                &parser.parse(text, None).expect("parse rust"),
                "rust",
                &server.language,
                &server.bridge.node_tracker_arc(),
                server.bridge.node_tracker_arc().mint_epoch(&uri),
                server.documents.get(&uri).unwrap().incarnation(),
                true,
            )
            .expect("current pass populates");
        let regions = populated.regions.expect("gate was true");
        // A new revision, so the fast-path snapshot below is admitted (a
        // second publish at the same revision is refused).
        server
            .documents
            .update_document(uri.clone(), text.to_string(), None);
        let content_version = server.documents.get(&uri).unwrap().content_version();
        let incarnation = server.documents.get(&uri).unwrap().incarnation();
        let landed = server
            .documents
            .get(&uri)
            .map(|doc| {
                doc.publish_snapshot(&std::sync::Arc::new(
                    crate::document::snapshot::ParseSnapshot {
                        text: std::sync::Arc::from(text),
                        // With a tree: a tree-less snapshot would not be
                        // admitted over the tree-bearing one already current.
                        tree: Some(parser.parse(text, None).expect("parse rust")),
                        language: Some("rust".to_string()),
                        parsed_version: content_version,
                        incarnation,
                        injection_regions: None,
                        regions: Some(regions),
                        layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
                    },
                ))
            })
            .unwrap_or(false);
        assert!(landed, "test publish must land");
        assert!(
            injection
                .resolve_injection_data(&uri, "rust")
                .is_some_and(|regions| regions.len() == 1),
            "settled: the fast path serves the published regions"
        );
        server
            .parser_pool
            .lock()
            .expect("parser pool lock")
            .begin_reload();
        assert!(
            injection.resolve_injection_data(&uri, "rust").is_none(),
            "mid-reload, published regions are not evidence either"
        );
        server
            .parser_pool
            .lock()
            .expect("parser pool lock")
            .finish_reload();
    }

    /// The re-open sweep screens hosts by language before a parser is
    /// necessarily published (queries land first). A document whose stored
    /// language is known but whose parser is still on its way must read as
    /// "could not look" (inner `None`), not as having no language (outer
    /// `None`, which the sweep skips as not this connection's document).
    #[tokio::test]
    async fn bridge_injections_falls_back_to_the_stored_language_while_the_parser_is_pending() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &language,
            r#"((string_literal (string_content) @injection.content)
                (#set! injection.language "html"))"#,
        )
        .expect("valid query");
        server
            .language
            .query_store()
            .insert_injection_query("rust".to_string(), std::sync::Arc::new(query));
        let uri = Url::parse("file:///pending_parser.rs").unwrap();
        server.documents.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".into()),
            None,
        );
        let injection = server.injection_coordinator();

        assert_eq!(
            injection.document_language(&uri).as_deref(),
            Some("rust"),
            "the stored language names the host while its parser is pending"
        );
        let (host_language, injections) = injection
            .bridge_injections(&uri)
            .expect("the stored language must name the host");
        assert_eq!(host_language, "rust");
        assert!(
            injections.is_none(),
            "no parser yet: the document could not be looked at"
        );
    }

    /// A parser not yet published makes the document unlookable even when a
    /// tree exists (a prior lifetime's parser, or a registry entry a reload
    /// has scoped out): the query it would run may not be the one the
    /// published parser will pair with.
    #[tokio::test]
    async fn treeful_document_under_a_pending_parser_is_undeterminable() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &language,
            r#"((string_literal (string_content) @injection.content)
                (#set! injection.language "html"))"#,
        )
        .expect("valid query");
        server
            .language
            .query_store()
            .insert_injection_query("rust".to_string(), std::sync::Arc::new(query));
        let text = r#"fn main() { let open = "<div>"; }"#;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("set language");
        let tree = parser.parse(text, None).expect("parse rust");
        let uri = Url::parse("file:///treeful_pending.rs").unwrap();
        server
            .documents
            .insert(uri.clone(), text.to_string(), Some("rust".into()), None);
        server
            .documents
            .update_document(uri.clone(), text.to_string(), None);
        publish_test_snapshot(server, &uri, text, tree, "rust");
        let injection = server.injection_coordinator();

        assert!(
            injection.resolve_injection_data(&uri, "rust").is_none(),
            "query present, parser not published: could not look"
        );
        server
            .language
            .language_registry_for_parallel()
            .register("rust".to_string(), language);
        assert!(
            injection
                .resolve_injection_data(&uri, "rust")
                .is_some_and(|regions| regions.len() == 1),
            "parser published: the region resolves"
        );
    }

    /// A reload that changes how a document is detected publishes the new
    /// language on the snapshot only; the stored id keeps the pre-reload
    /// value. Once the replacement parse is current, the snapshot's language
    /// must win, or the sweep and the eager pass keep working under a
    /// language the document no longer has.
    #[tokio::test]
    async fn document_language_prefers_the_settled_snapshot_over_the_stored_id() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
        let text = "# doc\n";
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("set language");
        let tree = parser.parse(text, None).expect("parse markdown");
        let uri = Url::parse("file:///redetected.md").unwrap();
        let incarnation = server.documents.insert(
            uri.clone(),
            text.to_string(),
            Some("derived-markdown".into()),
            None,
        );
        let injection = server.injection_coordinator();
        assert_eq!(
            injection.document_language(&uri).as_deref(),
            Some("derived-markdown"),
            "before any parse settles, the stored id names the document"
        );

        let content_version = server.documents.get(&uri).unwrap().content_version();
        let landed = server
            .documents
            .get(&uri)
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
        assert_eq!(
            injection.document_language(&uri).as_deref(),
            Some("markdown"),
            "a settled parse names the language authoritatively"
        );
    }
}
