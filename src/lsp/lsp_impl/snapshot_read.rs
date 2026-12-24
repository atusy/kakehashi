//! Shared snapshot-read helpers for the request handlers (parse-snapshot ADR
//! §3): resolve the latest [`ParseSnapshot`] under each reader class's
//! staleness policy. Readers never parse inline; the only permitted waits are
//! the bounded first-parse wait and the explicit-action wait.

use std::sync::Arc;

use url::Url;

use crate::analysis::SemanticSnapshotIdentity;
use crate::document::snapshot::ParseSnapshot;
use crate::language::injection::{InjectionResolver, ResolvedInjection, collect_all_injections};

use super::Kakehashi;

/// Outcome of a bounded wait for a **current** snapshot
/// (`parsed_version == content_version`).
pub(crate) enum SnapshotWait {
    /// A current snapshot landed within the wait.
    Current(Arc<ParseSnapshot>),
    /// Deadline passed with only a trailing snapshot — the reader's
    /// staleness-reject signal applies (`ContentModified` / `null`).
    Stale,
    /// Deadline passed with no snapshot for this lifetime (first parse still
    /// pending) — the reader's empty/`null` fallback applies.
    Unparsed,
    /// Unregistered or closed.
    Gone,
}

/// The first-parse backstop shared by every snapshot wait (the token
/// handlers' `snapshot_for_tokens` and the explicit-action
/// `wait_for_current_snapshot`): generous on purpose, because it only runs
/// while the lifetime has NO snapshot and every open-parse resolution path
/// publishes one (tree, tree-less give-up, or the didClose sentinel) — the
/// wait is normally RELEASED by that publish long before this wall-clock
/// deadline; the deadline exists for the pathological case (a parse pipeline
/// that never resolves), and an unusually slow first parse that outruns it
/// degrades to the reader's empty fallback. One constant so the two reader
/// classes cannot drift apart.
pub(crate) const FIRST_PARSE_BACKSTOP: std::time::Duration = std::time::Duration::from_secs(15);

/// Settle backstop for the serve-current token readers (`semanticTokens`
/// full/delta): how long a token request may park waiting for the snapshot to
/// catch up with the live text before rejecting with `ContentModified`.
///
/// Like the first-parse backstop this is a wall-clock deadline that is
/// normally never reached: every edit's parse resolution publishes and
/// releases the park, so it expires only when the parse pipeline is slow
/// enough (saturation, a pathologically slow parse) that the snapshot cannot
/// catch up within it. Generous on purpose:
/// while the request parks, the client keeps drawing its previous tokens
/// (shifted by the editor across edits), which is strictly better than
/// receiving tokens computed for text it no longer has. On expiry the parse
/// loop's settle refresh re-drives the client once the snapshot lands.
///
/// This constant governs the *stale* park only (a snapshot exists but
/// trails). A document with NO snapshot for its lifetime parks on
/// [`FIRST_PARSE_BACKSTOP`] instead, regardless of the caller's `wait` — a
/// token reader's worst-case park is therefore the first-parse bound (15s),
/// not this.
pub(crate) const TOKEN_SETTLE_BACKSTOP: std::time::Duration = std::time::Duration::from_secs(10);

impl Kakehashi {
    /// Run `act` if `snapshot` still is what the document holds.
    ///
    /// This is one step for edits, close and reopen, see
    /// [`DocumentStore::if_current`](crate::document::DocumentStore::if_current).
    pub(super) fn if_snapshot_is_current<R>(
        &self,
        uri: &Url,
        snapshot: SemanticSnapshotIdentity,
        act: impl FnOnce() -> R,
    ) -> Option<R> {
        self.documents
            .if_current(uri, snapshot.incarnation, snapshot.parsed_version, || {
                (self.cache.semantic_token_generation() == snapshot.generation).then(act)
            })
            .flatten()
    }

    /// Resolve one snapshot's whole-document regions. `None` means the
    /// parser/query pair could not be read consistently; `Some(empty)` means
    /// the settled language has no injection query or no matching regions.
    pub(super) fn whole_document_regions(
        &self,
        uri: &Url,
        snapshot: &ParseSnapshot,
    ) -> Option<Arc<Vec<crate::language::injection::ResolvedInjection>>> {
        use crate::error::LockResultExt;
        let reloading = || {
            self.parser_pool
                .lock()
                .recover_poison("Kakehashi::whole_document_regions")
                .reload_in_progress()
        };
        if reloading() {
            return None;
        }
        let generation = self.cache.semantic_token_generation();
        let language = snapshot.language.as_deref()?;
        // Request entry already requires a published parser through language
        // detection. Recheck after the snapshot wait: a reload can invalidate
        // that registration between entry and this read. Loading it here would
        // not repair requests rejected by the earlier detection gate.
        if !self.language.has_parser_available(language) {
            return None;
        }
        let tree = snapshot.tree.as_ref()?;
        let regions = if let Some(regions) = snapshot.regions_for_generation(generation) {
            Arc::clone(&regions.whole_document)
        } else if let Some(query) = self.language.injection_query(language) {
            Arc::new(crate::language::InjectionResolver::resolve_all(
                &self.language,
                self.bridge.node_tracker(),
                uri,
                tree,
                &snapshot.text,
                &query,
                snapshot.incarnation,
            ))
        } else {
            Arc::new(Vec::new())
        };
        // A reload may have started or completed during any of the reads,
        // including a snapshot-cache hit. Neither result is then evidence.
        (!reloading() && self.cache.semantic_token_generation() == generation).then_some(regions)
    }

    /// Wait (bounded) until `uri`'s latest snapshot is current, re-resolving
    /// the cell per wakeup (per-request re-resolution + incarnation validation
    /// happen inside `latest_snapshot`). This is the ADR's explicit-action
    /// wait (`formatting` / `rename` / `selectionRange`) and doubles as the
    /// first-parse wait.
    pub(crate) async fn wait_for_current_snapshot(
        &self,
        uri: &Url,
        wait: std::time::Duration,
    ) -> SnapshotWait {
        wait_for_current_snapshot_in(&self.documents, uri, wait).await
    }

    /// Resolve a **current** snapshot for the position/range readers
    /// (`kakehashi/node/*`, the bridge-context requests): a trailing snapshot
    /// rejects **immediately** — these are implicit/background requests, the
    /// client's next natural request heals — while a not-yet-parsed document
    /// gets only the bounded first-parse wait (`snapshot_for_tokens` waits
    /// only when no snapshot exists at all). `None` covers gone, unparsed,
    /// and stale alike: every caller's contract collapses those to its
    /// unresolvable signal.
    ///
    /// Currency is also what makes the callers' tracker mints safe: the
    /// shared `NodeTracker` is a live-position (`content_version`) index, so
    /// minting from a snapshot is only sound when the snapshot IS the live
    /// version (ADR §3 — a stale read never mints).
    pub(crate) async fn current_snapshot(&self, uri: &Url) -> Option<Arc<ParseSnapshot>> {
        let snapshot = self.snapshot_for_tokens(uri).await?;
        let view = self.documents.latest_snapshot(uri)?;
        // The incarnation clause guards the two-read window: per-lifetime
        // versions restart at 0, so a close+reopen landing between the reads
        // could pass the version equality with a dead lifetime's snapshot.
        (snapshot.incarnation == view.slot.current_incarnation
            && snapshot.parsed_version == view.content_version)
            .then_some(snapshot)
    }
}

/// The tracker's mint epoch, if `uri` is still at this revision.
///
/// The document's guard covers both reads, and an edit shifts the nodes and
/// bumps the version under that same guard. Coordinates of the revision can
/// therefore be minted under the returned epoch; a later edit changes it and
/// the mint is refused. Reading the two apart could pair the version from
/// before an edit with the epoch from after it.
pub(crate) fn mint_epoch_at_revision(
    documents: &crate::document::DocumentStore,
    tracker: &crate::language::NodeTracker,
    uri: &Url,
    incarnation: u64,
    content_version: u64,
) -> Option<(u64, u64)> {
    let document = documents.get(uri)?;
    (document.incarnation() == incarnation && document.content_version() == content_version)
        .then(|| tracker.mint_epoch(uri))
}

/// Run `mint` with the epoch of this revision. `None` once `uri` has moved on.
///
/// The epoch also changes when any other document closes. `mint` then refuses
/// although this text is still current, and no parse of it would follow that
/// could try again, so it is tried again here.
pub(crate) fn mint_at_revision<T>(
    documents: &crate::document::DocumentStore,
    tracker: &crate::language::NodeTracker,
    uri: &Url,
    incarnation: u64,
    content_version: u64,
    mut mint: impl FnMut((u64, u64)) -> Option<T>,
) -> Option<T> {
    let epoch_now =
        || mint_epoch_at_revision(documents, tracker, uri, incarnation, content_version);
    let mut epoch = epoch_now()?;
    loop {
        if let Some(minted) = mint(epoch) {
            return Some(minted);
        }
        let refused = std::mem::replace(&mut epoch, epoch_now()?);
        if refused == epoch {
            return None;
        }
    }
}

/// All injection regions of `uri`'s text at this revision. `None` once `uri` has
/// moved on.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_regions_at_revision(
    documents: &crate::document::DocumentStore,
    language: &crate::language::LanguageCoordinator,
    tracker: &crate::language::NodeTracker,
    uri: &Url,
    tree: &tree_sitter::Tree,
    text: &str,
    injection_query: &tree_sitter::Query,
    incarnation: u64,
    content_version: u64,
) -> Option<Vec<ResolvedInjection>> {
    let Some(regions) = collect_all_injections(&tree.root_node(), text, Some(injection_query))
    else {
        return Some(Vec::new());
    };
    mint_at_revision(
        documents,
        tracker,
        uri,
        incarnation,
        content_version,
        |mint_epoch| {
            InjectionResolver::resolve_from_regions_at_epoch(
                language,
                tracker,
                uri,
                &regions,
                text,
                incarnation,
                mint_epoch,
            )
        },
    )
}

/// The body of [`Kakehashi::wait_for_current_snapshot`], over a bare
/// [`DocumentStore`].
///
/// Free-standing because the coordinators reached from the bridge's upward
/// request channel hold a `DocumentStore` but not a `Kakehashi`, and the
/// respawn re-open must wait for a current tree the same way the request paths
/// do (execute-command-routing-token) — resolving injections against a tree
/// `didChange` just cleared would find none and open nothing.
pub(crate) async fn wait_for_current_snapshot_in(
    documents: &crate::document::DocumentStore,
    uri: &Url,
    wait: std::time::Duration,
) -> SnapshotWait {
    // Two deadlines: the caller's `wait` bounds the SETTLE wait (a
    // snapshot exists but trails the input — degrading fast there is the
    // point), while the FIRST-parse wait is generous, because it is
    // bounded by parse completion rather than time: every open-parse
    // resolution path publishes (tree, tree-less, or the didClose
    // sentinel), so the receiver always wakes. A tight first-parse cap
    // made requests racing didOpen degrade to empty on loaded machines.
    let stale_deadline = tokio::time::Instant::now() + wait;
    let first_parse_deadline = tokio::time::Instant::now() + FIRST_PARSE_BACKSTOP;
    loop {
        // Subscribe BEFORE checking (lost-wakeup guard): `subscribe` marks
        // the current value as seen, so a publish landing between a check
        // and a later subscribe would never trigger `changed()`.
        let Some(mut receiver) = documents.subscribe_snapshots(uri) else {
            return SnapshotWait::Gone;
        };
        let Some(view) = documents.latest_snapshot(uri) else {
            return SnapshotWait::Gone;
        };
        let had_snapshot = match &view.slot.snapshot {
            Some(snapshot) if snapshot.parsed_version == view.content_version => {
                return SnapshotWait::Current(Arc::clone(snapshot));
            }
            trailing => trailing.is_some(),
        };
        let deadline = if had_snapshot {
            stale_deadline
        } else {
            first_parse_deadline
        };
        match tokio::time::timeout_at(deadline, receiver.changed()).await {
            Ok(Ok(())) => continue,
            Ok(Err(_closed)) => return SnapshotWait::Gone,
            Err(_deadline) => {
                return if had_snapshot {
                    SnapshotWait::Stale
                } else {
                    SnapshotWait::Unparsed
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::LspService;

    #[test]
    fn mint_epoch_is_not_paired_with_a_half_applied_edit() {
        let documents = Arc::new(crate::document::DocumentStore::new());
        let tracker = Arc::new(crate::language::NodeTracker::new());
        let uri = Url::parse("file:///mint-epoch.rs").unwrap();
        let incarnation = documents.insert(uri.clone(), "old".into(), None, None);
        let at_revision =
            |version| mint_epoch_at_revision(&documents, &tracker, &uri, incarnation, version);
        assert!(at_revision(0).is_some());

        // Read from another thread right after the nodes moved, when the
        // version is still the old one.
        let (shifted_tx, shifted_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn({
            let (documents, tracker, uri) = (documents.clone(), tracker.clone(), uri.clone());
            move || {
                shifted_rx.recv().unwrap();
                mint_epoch_at_revision(&documents, &tracker, &uri, incarnation, 0)
            }
        });
        documents
            .apply_edit(&uri, "xold".into(), &[], || {
                tracker.apply_input_edits(
                    &uri,
                    &[crate::language::node_tracker::EditInfo::new(0, 0, 1)],
                );
                shifted_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(50));
            })
            .expect("the document is open");

        assert_eq!(reader.join().unwrap(), None);
        assert!(at_revision(1).is_some());
        assert!(
            mint_epoch_at_revision(&documents, &tracker, &uri, incarnation + 1, 1).is_none(),
            "another lifetime of the document"
        );
    }

    #[test]
    fn closing_another_document_does_not_refuse_a_mint() {
        let documents = crate::document::DocumentStore::new();
        let tracker = crate::language::NodeTracker::new();
        let uri = Url::parse("file:///mint.rs").unwrap();
        let other = Url::parse("file:///other.rs").unwrap();
        let incarnation = documents.insert(uri.clone(), "text".into(), None, None);
        let mut attempts = 0;
        let minted = mint_at_revision(&documents, &tracker, &uri, incarnation, 0, |epoch| {
            attempts += 1;
            if attempts == 1 {
                tracker.cleanup(&other, 7);
            }
            (tracker.mint_epoch(&uri) == epoch).then_some(())
        });
        assert_eq!((minted, attempts), (Some(()), 2));

        let refused = mint_at_revision(&documents, &tracker, &uri, incarnation, 0, |_| {
            documents.apply_edit(&uri, "edited".into(), &[], || ());
            None::<()>
        });
        assert_eq!(refused, None, "the text is no longer current");
    }

    fn server_with_doc(uri: &Url, text: &str) -> (LspService<Kakehashi>, u64) {
        let (service, _socket) = LspService::new(Kakehashi::new);
        service.inner().documents.insert(
            uri.clone(),
            text.to_string(),
            Some("rust".to_string()),
            None,
        );
        let incarnation = service
            .inner()
            .documents
            .latest_snapshot(uri)
            .expect("document just inserted")
            .slot
            .current_incarnation;
        (service, incarnation)
    }

    fn publish(service: &LspService<Kakehashi>, uri: &Url, text: &str, version: u64, inc: u64) {
        let landed = service
            .inner()
            .documents
            .get(uri)
            .map(|doc| {
                doc.publish_snapshot(&Arc::new(ParseSnapshot {
                    text: Arc::from(text),
                    tree: None,
                    language: Some("rust".to_string()),
                    parsed_version: version,
                    incarnation: inc,
                    injection_regions: None,
                    regions: None,
                    layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
                }))
            })
            .unwrap_or(false);
        assert!(landed, "test publish must land");
    }

    #[tokio::test]
    async fn whole_document_regions_distinguishes_unavailable_empty_and_cached() {
        let uri = Url::parse("file:///regions.rs").unwrap();
        let text = r#"fn main() { let html = "<div>"; }"#;
        let (service, inc) = server_with_doc(&uri, text);
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let mut snapshot = ParseSnapshot {
            text: Arc::from(text),
            tree: Some(parser.parse(text, None).unwrap()),
            language: Some("rust".into()),
            parsed_version: 0,
            incarnation: inc,
            injection_regions: None,
            regions: None,
            layer_trees: Arc::new(std::sync::OnceLock::new()),
        };
        assert!(
            server.whole_document_regions(&uri, &snapshot).is_none(),
            "unpublished parser is not evidence"
        );
        server
            .language
            .language_registry_for_parallel()
            .register("rust".into(), language.clone());
        assert!(
            server
                .whole_document_regions(&uri, &snapshot)
                .unwrap()
                .is_empty(),
            "published parser without a query is definitive"
        );
        let query = tree_sitter::Query::new(&language, r#"((string_literal (string_content) @injection.content) (#set! injection.language "html"))"#).unwrap();
        server
            .language
            .query_store()
            .insert_injection_query("rust".into(), Arc::new(query));
        let regions = server.whole_document_regions(&uri, &snapshot).unwrap();
        assert_eq!(regions.len(), 1);
        snapshot.regions = Some(crate::document::snapshot::ResolvedRegions {
            generation: server.cache.semantic_token_generation(),
            bridge: Arc::new(Vec::new()),
            whole_document: Arc::clone(&regions),
        });
        assert!(
            Arc::ptr_eq(
                &regions,
                &server.whole_document_regions(&uri, &snapshot).unwrap()
            ),
            "settled cache is reused"
        );
        let reload = super::super::ParserReloadGuard::begin(&server.parser_pool);
        assert!(
            server.whole_document_regions(&uri, &snapshot).is_none(),
            "even matching-generation cache is unavailable during reload"
        );
        server.cache.bump_semantic_token_generation();
        drop(reload);
        let refreshed = server.whole_document_regions(&uri, &snapshot).unwrap();
        assert_eq!(refreshed.len(), 1);
        assert!(
            !Arc::ptr_eq(&regions, &refreshed),
            "generation mismatch resolves inline rather than using old regions"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_gone_for_unregistered_uri() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let uri = Url::parse("file:///nowhere.rs").unwrap();
        let outcome = service
            .inner()
            .wait_for_current_snapshot(&uri, std::time::Duration::from_millis(200))
            .await;
        assert!(matches!(outcome, SnapshotWait::Gone));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_current_immediately_when_snapshot_is_current() {
        let uri = Url::parse("file:///current.rs").unwrap();
        let (service, inc) = server_with_doc(&uri, "fn main() {}");
        publish(&service, &uri, "fn main() {}", 0, inc);
        let outcome = service
            .inner()
            .wait_for_current_snapshot(&uri, std::time::Duration::from_millis(200))
            .await;
        let SnapshotWait::Current(snapshot) = outcome else {
            panic!("expected Current for parsed_version == content_version");
        };
        assert_eq!(snapshot.parsed_version, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_stale_when_the_snapshot_keeps_trailing() {
        let uri = Url::parse("file:///stale.rs").unwrap();
        let (service, inc) = server_with_doc(&uri, "fn main() {}");
        publish(&service, &uri, "fn main() {}", 0, inc);
        // An edit bumps content_version past the published parse.
        service
            .inner()
            .documents
            .update_document(uri.clone(), "fn main() { }".to_string(), None);
        let outcome = service
            .inner()
            .wait_for_current_snapshot(&uri, std::time::Duration::from_millis(200))
            .await;
        assert!(
            matches!(outcome, SnapshotWait::Stale),
            "a trailing snapshot past the settle wait is Stale"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_unparsed_when_no_parse_ever_publishes() {
        let uri = Url::parse("file:///unparsed.rs").unwrap();
        let (service, _inc) = server_with_doc(&uri, "fn main() {}");
        let outcome = service
            .inner()
            .wait_for_current_snapshot(&uri, std::time::Duration::from_millis(200))
            .await;
        assert!(
            matches!(outcome, SnapshotWait::Unparsed),
            "no snapshot for the lifetime by the first-parse backstop is Unparsed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_wakes_on_a_publish_landing_during_the_wait() {
        let uri = Url::parse("file:///late_publish.rs").unwrap();
        let (service, inc) = server_with_doc(&uri, "fn main() {}");
        let service = std::sync::Arc::new(service);
        let publisher = {
            let service = std::sync::Arc::clone(&service);
            let uri = uri.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                publish(&service, &uri, "fn main() {}", 0, inc);
            })
        };
        let outcome = service
            .inner()
            .wait_for_current_snapshot(&uri, std::time::Duration::from_millis(200))
            .await;
        publisher.await.unwrap();
        assert!(
            matches!(outcome, SnapshotWait::Current(_)),
            "a publish during the first-parse wait must wake the waiter"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_wakes_gone_on_didclose_during_the_wait() {
        let uri = Url::parse("file:///closed_mid_wait.rs").unwrap();
        let (service, _inc) = server_with_doc(&uri, "fn main() {}");
        let service = std::sync::Arc::new(service);
        let closer = {
            let service = std::sync::Arc::clone(&service);
            let uri = uri.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                service.inner().documents.remove(&uri);
            })
        };
        let outcome = service
            .inner()
            .wait_for_current_snapshot(&uri, std::time::Duration::from_millis(200))
            .await;
        closer.await.unwrap();
        assert!(
            matches!(outcome, SnapshotWait::Gone),
            "the didClose sentinel must release a parked waiter as Gone"
        );
    }
}
