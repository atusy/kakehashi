use crate::text::terminal::escape_terminal_controls;
use std::collections::HashSet;
use std::sync::Arc;

use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use url::Url;

use crate::document::DocumentStore;
use crate::error::LockResultExt;
use crate::language::injection::{InjectionResolver, collect_all_injections};
use crate::language::{DocumentParserPool, LanguageCoordinator, LanguageEvent};
use crate::lsp::auto_install::AutoInstallManager;
use crate::lsp::bridge::coordinator::{BridgeInjection, EagerOpenPass};
use crate::lsp::bridge::{Block, BridgeCoordinator, Forwarded, Question};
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
/// Query reloads can change regions without editing the document.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReopenRevision {
    document: crate::lsp::bridge::HostRevision,
    query_generation: u64,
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
    /// Region IDs invalidated by edits covering the whole region orphan their virtual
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
        for ulid in invalidated_ulids {
            self.diagnostics
                .evict_source(host_uri, &DiagnosticSource::Region(ulid.to_string()));
        }
    }

    /// Close the virtual documents of regions the current tree no longer has,
    /// and evict their diagnostic slots.
    ///
    /// [`Self::close_invalidated_virtual_docs`] acts on the edit, before the
    /// reparse, and closes the regions the edit replaced as a whole. Every
    /// other region keeps its id only if the populate batch finds it in the
    /// reparsed tree (lazy-node-identity-tracking); the id of one it does not
    /// find is named by no edit. `injections` is what the current tree has, so every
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
        let mut evicted = false;
        for region_id in self.bridge.close_orphaned_docs(uri, injections).await {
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
        let settings = self.settings_manager.load_settings_pair();
        // Ask the peer, where the blocks have one, how servers are to see them.
        // `None` if something newer was read of the host meanwhile.
        let ask = |block: Block<'_>, incarnation, content_version| {
            let question = self.bridge.ask_to_prepare(
                &settings,
                &block,
                incarnation,
                content_version,
                generation_before,
            );
            let too_late = question.as_ref().is_some_and(|it| it.was_too_late());
            (!too_late).then_some(question)
        };
        // Fast path (parse-snapshot ADR §3, never discover twice): the parse
        // pass that scheduled this downstream already derived the bridge
        // regions from its single injection-query run and published them on
        // the snapshot. Consume them when the snapshot is CURRENT — this
        // downstream runs right after the publish, so it virtually always is;
        // a raced edit falls back to the inline resolution below (which reads
        // the live tree, exactly as before).
        if let Some((snapshot, regions)) = self.documents.current_bridge_regions(
            uri,
            host_language,
            self.cache.semantic_token_generation(),
        ) {
            if !settled() {
                return None;
            }
            let regions = regions
                .iter()
                .map(|region| {
                    Some(BridgeInjection {
                        question: ask(
                            Block {
                                host_uri: uri,
                                host_language,
                                host_text: &snapshot.text,
                                language: &region.language,
                                region_id: &region.region_id,
                                virtual_text: &region.content,
                                gaps: &region.gaps,
                            },
                            snapshot.incarnation,
                            snapshot.parsed_version,
                        )?,
                        language: region.language.clone(),
                        region_id: region.region_id.clone(),
                        content: region.content.clone(),
                    })
                })
                .collect();
            return regions;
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
        if !settled() {
            return None;
        }
        resolved
            .into_iter()
            .map(|region| {
                Some(BridgeInjection {
                    question: ask(
                        Block::of_region(uri, host_language, &text, &region),
                        incarnation,
                        snapshot.parsed_version,
                    )?,
                    language: region.injection_language,
                    region_id: region.region.region_id,
                    content: region.virtual_content,
                })
            })
            .collect()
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
            return false;
        };
        if required.is_some_and(|target| !target.matches(&document)) {
            return false;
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
            return false;
        };
        // `None`: the document could not be looked at (its language is still
        // publishing, or it has no tree yet). Leave whatever is open alone —
        // there is no evidence anything changed — and let the parse that
        // lands once the language is in place run this pass for real.
        let Some(injections) = self.resolve_injection_data(uri, &host_language) else {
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
            return true;
        };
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
            return true;
        }
        let replaced_regions = self.bridge.close_replaced_docs(uri, &injections).await;
        for region_id in replaced_regions {
            self.diagnostics
                .evict_source(uri, &DiagnosticSource::Region(region_id));
        }

        let mut synchronized = !forward_did_change
            || self
                .bridge
                .forward_didchange_to_opened_docs(uri, incarnation, &injections)
                .await;
        // Also in a pass for an open: a question can be replaced while its peer
        // starts, and the eager opens below only give up on it.
        synchronized &= self
            .forward_prepared_blocks(uri, &host_language, content_version, &injections)
            .await;

        let languages: HashSet<String> =
            injections.iter().map(|inj| inj.language.clone()).collect();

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
        synchronized
    }

    /// Send servers the blocks a peer prepares. Those it has not answered for yet
    /// follow by themselves, so that neither this pass nor the next one waits for
    /// it. Returns whether all others were sent.
    async fn forward_prepared_blocks(
        &self,
        uri: &Url,
        host_language: &str,
        content_version: u64,
        injections: &[BridgeInjection],
    ) -> bool {
        if injections.iter().all(|it| it.question.is_none()) {
            return true;
        }
        let mut synchronized = true;
        let mut any_answered = false;
        let mut pending = FuturesUnordered::new();
        for injection in injections {
            let Some(question) = &injection.question else {
                continue;
            };
            let block = self.forward_prepared_block(
                uri.clone(),
                host_language.to_string(),
                content_version,
                injection.clone(),
                Arc::clone(question),
            );
            if question.is_pending() {
                let question = Arc::clone(question);
                let this = self.clone();
                let uri = uri.clone();
                let host_language = host_language.to_string();
                pending.push(async move {
                    let _ = question.prepared().await;
                    // The pass for an edit follows the question by itself.
                    let revision = this
                        .document_revision(&uri)
                        .filter(|revision| revision.content_version == content_version);
                    let Some(revision) = revision else {
                        return;
                    };
                    if !block.await {
                        // This pass has told its caller already that all is sent.
                        this.retry_injection_pass_when_settled(
                            &uri,
                            &host_language,
                            true,
                            revision.incarnation,
                            None,
                        );
                    }
                });
            } else {
                synchronized &= block.await;
                any_answered = true;
            }
        }
        if !pending.is_empty() {
            let mut underway = Some(self.bridge.pool_arc().prepared_block_underway());
            let this = self.clone();
            let uri = uri.clone();
            tokio::spawn(async move {
                while pending.next().await.is_some() {
                    // The peer often answers for many blocks at once.
                    while pending.next().now_or_never().flatten().is_some() {}
                    if pending.is_empty() {
                        underway.take();
                    }
                    // Not here: an editor that reads slowly would hold up the rest.
                    let (publisher, uri) = (this.publisher.clone(), uri.clone());
                    tokio::spawn(async move { publisher.publish_for_answers(&uri).await });
                }
            });
        }
        if any_answered {
            let publisher = self.publisher.clone();
            let uri = uri.clone();
            tokio::spawn(async move { publisher.publish_for_answers(&uri).await });
        }
        synchronized
    }

    fn forward_prepared_block(
        &self,
        uri: Url,
        host_language: String,
        content_version: u64,
        injection: BridgeInjection,
        question: Arc<Question>,
    ) -> impl Future<Output = bool> + Send + 'static {
        let this = self.clone();
        async move {
            let pool = this.bridge.pool_arc();
            match pool
                .forward_prepared_block(&uri, &injection, &question)
                .await
            {
                Forwarded::Done => true,
                Forwarded::NotQueued => false,
                Forwarded::Overtaken => {
                    // By an edit, whose own pass follows, or by a request that
                    // found other settings or languages. That sends the text
                    // only to the servers it asks.
                    // The servers may have been closed for a failure when an edit
                    // found them open, so its pass has not opened them.
                    let revision = this.document_revision(&uri).filter(|revision| {
                        revision.content_version == content_version || question.has_failed()
                    });
                    if let Some(revision) = revision {
                        this.retry_injection_pass_when_settled(
                            &uri,
                            &host_language,
                            true,
                            revision.incarnation,
                            None,
                        );
                    }
                    true
                }
                Forwarded::Closed => {
                    let region = DiagnosticSource::Region(injection.region_id.clone());
                    if pool.is_unprepared(&uri, &injection.region_id, &question)
                        && this.diagnostics.evict_source(&uri, &region)
                    {
                        let publisher = this.publisher.clone();
                        let shutdown = this.shutdown.clone();
                        tokio::spawn(async move {
                            if !shutdown.is_cancelled() {
                                publisher.publish_retraction(&uri, true).await;
                            }
                        });
                    }
                    true
                }
            }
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
        self.document_revision(uri).map(|document| ReopenRevision {
            document,
            query_generation,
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
        let (host_language, settled) = self.screen_language(uri)?;
        if !settled {
            // The language did not come from a settled parse: between a
            // reload and its replacement parse's publish, the stored id is
            // the pre-reload language while the live tree may already be
            // the replacement's — resolving would run one language's query
            // against the other's tree. Nothing was looked at.
            return Some((host_language, None));
        }
        let injections = self.resolve_injection_data(uri, &host_language);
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
        .expect("the region resolves")
        .resolved;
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
    /// tracker predicting a region where the reparsed tree has none (it is
    /// gone, or the pass cannot pair it). A region minted under a new id
    /// then leaves the document of the old id with nothing to close it but
    /// this pass.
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
                    question: None,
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

    /// A Rust host with one block of two strings, and so with a gap, that the
    /// server `peer` prepares. It never answers.
    async fn host_with_a_peer(server: &crate::lsp::lsp_impl::Kakehashi, text: &str) -> (Url, u64) {
        let rust = serde_json::from_value(serde_json::json!({
            "bridge": { "html": { "aggregation": {
                "kakehashi/virtualDocument/prepare": { "priorities": ["peer"] }
            } } }
        }))
        .expect("settings");
        let peer = crate::config::settings::BridgeServerConfig {
            cmd: Some(vec!["sh".into(), "-c".into(), "cat > /dev/null".into()]),
            languages: Some(vec!["html".into()]),
            ..Default::default()
        };
        let settings = crate::config::WorkspaceSettings {
            auto_install: false,
            languages: std::collections::HashMap::from([("rust".to_string(), rust)]),
            language_servers: std::collections::HashMap::from([("peer".to_string(), peer)]),
            ..Default::default()
        };
        server.settings_manager.apply_settings(settings);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &language,
            r#"((string_content) @injection.content
                (#set! injection.language "html") (#set! injection.combined))"#,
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
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("set language");
        let tree = parser.parse(text, None).expect("parse rust");
        let uri = Url::parse("file:///with_a_peer.rs").unwrap();
        let incarnation =
            server
                .documents
                .insert(uri.clone(), text.to_string(), Some("rust".into()), None);
        server
            .documents
            .update_document(uri.clone(), text.to_string(), None);
        publish_test_snapshot(server, &uri, text, tree, "rust");
        let pool = server.bridge.pool();
        pool.open_host_incarnation(&uri, incarnation).await;
        (uri, incarnation)
    }

    /// The regions are those of the newest text, which can be longer.
    #[tokio::test]
    async fn a_pull_of_an_edited_text_asks_no_peer_about_newer_regions() {
        use crate::lsp::lsp_impl::coordinator::diagnostic::{
            DiagnosticSnapshotPreparer, snapshot_document_for_lineage,
        };
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let text = r#"fn main() { let pair = ("<div>", "</div>"); }"#;
        let (uri, _) = host_with_a_peer(server, text).await;
        let before = snapshot_document_for_lineage(&server.documents, &uri, None).unwrap();

        let edited = format!("// {}\n{text}", "longer ".repeat(20));
        server
            .documents
            .apply_edit(&uri, edited.clone(), &[], || ());
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(&edited, None).unwrap();
        let document = server.documents.get(&uri).unwrap();
        let mut newer = crate::document::snapshot::ParseSnapshot {
            text: edited.into(),
            tree: Some(tree),
            language: Some("rust".to_string()),
            parsed_version: document.content_version(),
            incarnation: document.incarnation(),
            injection_regions: None,
            regions: None,
            layer_trees: Default::default(),
        };
        drop(document);
        let regions = server.whole_document_regions(&uri, &newer).unwrap();
        assert!(!regions[0].gaps.is_empty());
        let languages = server.cache.semantic_token_generation();
        newer.regions = Some(crate::document::snapshot::ResolvedRegions {
            whole_document: regions,
            ..crate::document::snapshot::ResolvedRegions::empty(languages)
        });
        let document = server.documents.get(&uri).unwrap();
        assert!(document.publish_snapshot(&std::sync::Arc::new(newer)));
        drop(document);

        let preparer = DiagnosticSnapshotPreparer::new(server);
        let pull = preparer.prepare_diagnostic_snapshot_of(&uri, before, languages);
        assert!(pull.is_none());
        assert_eq!(server.bridge.pool().pending_blocks(&uri), 0);
    }

    /// Settings or a query can change while the peer starts, and a request then
    /// asks anew. Only a pass opens the block on the servers that request leaves
    /// out.
    #[tokio::test]
    async fn an_open_whose_question_was_replaced_is_run_again() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let text = r#"fn main() { let pair = ("<div>", "</div>"); }"#;
        let (uri, incarnation) = host_with_a_peer(server, text).await;
        let pool = server.bridge.pool();
        let injection = server.injection_coordinator();
        injection.process_injections(&uri, false).await;
        assert_eq!(pool.pending_blocks(&uri), 1);

        // Drops the question, as another one would.
        pool.open_host_incarnation(&uri, incarnation).await;
        assert_eq!(pool.pending_blocks(&uri), 0);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while pool.pending_blocks(&uri) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the block is asked about again");
    }

    /// Without an edit nothing else asks again about a block whose question came
    /// too late, so the pass that asked it has to be run again.
    #[tokio::test]
    async fn a_pass_that_asks_a_peer_too_late_has_not_looked() {
        let (service, _socket) = LspService::new(crate::lsp::lsp_impl::Kakehashi::new);
        let server = service.inner();
        let text = r#"fn main() { let pair = ("<div>", "</div>"); }"#;
        let (uri, incarnation) = host_with_a_peer(server, text).await;
        let pool = server.bridge.pool();
        let content_version = server.documents.get(&uri).unwrap().content_version();
        let languages = server.cache.semantic_token_generation();
        let ask_about_another_block = |languages| {
            let block = crate::lsp::bridge::Block {
                host_uri: &uri,
                host_language: "rust",
                host_text: text,
                language: "html",
                region_id: "another",
                virtual_text: "",
                gaps: &[],
            };
            let settings = server.settings_manager.load_settings_pair();
            server
                .bridge
                .ask_to_prepare(&settings, &block, incarnation, content_version, languages)
        };
        let injection = server.injection_coordinator();

        ask_about_another_block(languages);
        let injections = injection
            .resolve_injection_data(&uri, "rust")
            .expect("nothing newer was asked about");
        assert!(injections[0].question.is_some(), "the block has a peer");

        pool.open_host_incarnation(&uri, incarnation).await;
        ask_about_another_block(languages + 1);
        assert!(injection.resolve_injection_data(&uri, "rust").is_none());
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
