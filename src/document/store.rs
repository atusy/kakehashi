use crate::document::Document;
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use dashmap::mapref::one::Ref;
use std::ops::Deref;
use std::sync::Arc;
use tokio::sync::{Mutex, watch};
use tree_sitter::{InputEdit, Tree};
use url::Url;

// The central store for all document-related information.
pub struct DocumentStore {
    documents: DashMap<Url, Document>,
    /// Per-document lock for the work around the text: opening and closing a
    /// lifetime, sending to language servers, and publishing diagnostics.
    /// Different documents run concurrently.
    ///
    /// It does **not** protect the text. The ingress gate changes that as the
    /// messages arrive, without this lock, so its holders can see the version
    /// move on at any time. Only starting and ending a lifetime needs the lock.
    /// Nor is it needed to store a result for a text: see
    /// [`if_current`](Self::if_current).
    side_effect_locks: DashMap<Url, Arc<Mutex<()>>>,
    /// Source of the process-wide-unique **open incarnation** stamped onto every
    /// [`Document`] this store constructs (see [`Document::incarnation`] and
    /// [`next_incarnation`](Self::next_incarnation)). Starts at 1, so a document
    /// built outside the store (incarnation `0`) is always distinguishable from
    /// one this store owns. The incarnation lives *on the document* rather than
    /// in a side map, so `install_parse` or a watermark advance can check it
    /// atomically with the document state under the same shard lock; a consumer
    /// that captured a snapshot detects a close-then-reopen by comparing the
    /// snapshot's incarnation against the URI's current one. See
    /// `Kakehashi::store_lineage` (captures-protocol §"Delta semantics").
    open_counter: std::sync::atomic::AtomicU64,
    /// Per-document **parse watermark**: the highest ingress writer ticket whose
    /// parse has reached a terminal outcome (a tree, or parsed-to-nothing). It is
    /// monotonic per document and published by the parse path on resolution.
    ///
    /// This is deliberately a signal **distinct** from the `IngressOrderGate`
    /// completion channel. Today the parse resolves *inline*, before its writer
    /// ticket completes, so the watermark and ticket-completion move in lockstep;
    /// a reader gated behind the ticket already observes a fresh tree. The
    /// per-document parse scheduler (see `per-document-parse-scheduler` ADR) will run the
    /// parse *off* the ingress ticket, at which point ticket-completion no longer
    /// implies a fresh tree and this watermark — not the completion channel — is
    /// what tells a virt/native reader the store reflects its tail edit. Keyed on
    /// the ticket (the intra-lifetime wire order). The channel value carries the
    /// lifetime's [`incarnation`](Watermark) too, so the off-ingress advance
    /// ([`advance_watermark_for_incarnation`](Self::advance_watermark_for_incarnation))
    /// gates on it atomically with the ticket write — a prior lifetime's parse
    /// cannot advance a reopened document's re-seeded watermark.
    watermarks: DashMap<Url, watch::Sender<Watermark>>,
}

/// The value carried by a document's parse-watermark channel: the open
/// `incarnation` the channel belongs to, and the highest `ticket` whose parse
/// has resolved for that lifetime. Storing the incarnation **in the channel**
/// lets the off-ingress advance compare it against the parse's captured
/// incarnation *atomically* with the ticket write (inside `send_if_modified`,
/// under the watch's own lock), so a straggler parse from a prior lifetime can
/// never advance a reopened document's freshly re-seeded watermark — without a
/// second-map lookup or any documents↔watermarks lock ordering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Watermark {
    incarnation: u64,
    ticket: u64,
}

pub struct DocumentHandle<'a> {
    inner: Ref<'a, Url, Document>,
}

impl<'a> DocumentHandle<'a> {
    fn new(inner: Ref<'a, Url, Document>) -> Self {
        Self { inner }
    }
}

impl<'a> Deref for DocumentHandle<'a> {
    type Target = Document;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Default for DocumentStore {
    fn default() -> Self {
        Self {
            documents: DashMap::new(),
            side_effect_locks: DashMap::new(),
            open_counter: std::sync::atomic::AtomicU64::new(1),
            watermarks: DashMap::new(),
        }
    }
}

impl DocumentStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot the URIs of all currently open documents without retaining any
    /// DashMap shard guards across async work.
    pub(crate) fn open_uris(&self) -> Vec<Url> {
        let mut uris = Vec::with_capacity(self.documents.len());
        for entry in self.documents.iter() {
            uris.push(entry.key().clone());
        }
        uris
    }

    pub(crate) fn invalidate_all_parses(&self) -> Vec<Url> {
        let mut uris = Vec::with_capacity(self.documents.len());
        for mut entry in self.documents.iter_mut() {
            uris.push(entry.key().clone());
            entry.value_mut().invalidate_parse();
        }
        uris
    }

    /// [`open`](Self::open) without a client that counts versions.
    #[cfg(test)]
    pub(crate) fn insert(
        &self,
        uri: Url,
        text: String,
        language_id: Option<String>,
        tree: Option<Tree>,
    ) -> u64 {
        self.open(uri, text, 0, language_id, tree)
    }

    /// Register a new document lifetime, with the client's version of `text`.
    /// Production callers must hold this URI's
    /// side effect lock across registration, serializing both watermark seeding and
    /// document insertion with `remove_preserving_side_effect_lock` and close cleanup.
    pub(crate) fn open(
        &self,
        uri: Url,
        text: String,
        client_version: i32,
        language_id: Option<String>,
        tree: Option<Tree>,
    ) -> u64 {
        // didOpen registers a fresh lifetime → a fresh incarnation, so an
        // in-flight parse from a prior open of this URI can't publish against it.
        let incarnation = self.next_incarnation();
        let mut document = match (language_id, tree) {
            (Some(lang), Some(t)) => Document::with_tree(text, lang, t, incarnation),
            (Some(lang), None) => Document::with_language(text, lang, incarnation),
            _ => Document::new(text, incarnation),
        };
        document.set_client_version(client_version);

        // Seed this lifetime's watermark before documents.insert consumes the
        // URI, avoiding a clone. Non-inserting advance paths rely on this entry;
        // a reopen replaces any leftover prior-lifetime channel.
        self.ensure_watermark_entry(&uri, incarnation);
        self.documents.insert(uri, document);
        incarnation
    }

    // Lock safety: Returns DocumentHandle wrapping Ref - caller holds read lock until drop
    // Callers must not call write methods while holding the returned handle
    pub fn get(&self, uri: &Url) -> Option<DocumentHandle<'_>> {
        self.documents.get(uri).map(DocumentHandle::new)
    }

    /// The token that is cancelled once `uri` moves past the revision
    /// `(incarnation, content_version)`; already cancelled if that is not its
    /// revision now. For readers of a `ParseSnapshot`, which names its revision
    /// but carries no token.
    pub(crate) fn superseded_token(
        &self,
        uri: &Url,
        incarnation: u64,
        content_version: u64,
    ) -> crate::cancel::CancelToken {
        self.documents
            .get(uri)
            .filter(|doc| {
                doc.incarnation() == incarnation && doc.content_version() == content_version
            })
            .map_or_else(crate::cancel::CancelToken::already_cancelled, |doc| {
                doc.version_cancel_token()
            })
    }

    // Lock safety: Uses entry() API for atomic check-and-update/insert operations,
    // eliminating race conditions between get_mut and insert.
    /// Test-only since the snapshot conversion removed the last production
    /// caller (the semantic-tokens on-demand parse fallback); handler tests
    /// still use it as an edit fixture.
    #[cfg(test)]
    pub fn update_document(&self, uri: Url, text: String, new_tree: Option<Tree>) {
        // Use entry API for atomic operations to prevent race conditions
        // between checking if document exists and inserting/updating.
        // Hot path (the document already exists): `get_mut` borrows the key, so no
        // `Url` clone. Only a miss falls back to `entry` (owned key), which re-checks
        // for a document a concurrent insert added between the `get_mut` and here.
        let incarnation = if let Some(mut doc) = self.documents.get_mut(&uri) {
            // Update in place, preserving the incarnation (an edit is the same lifetime).
            if let Some(tree) = new_tree {
                doc.update_tree_and_text(tree, text);
            } else {
                // No new tree provided - clear existing tree and update text only.
                // This path is used when text changes without re-parsing (rare edge case).
                doc.update_text(text);
            }
            doc.incarnation()
        } else {
            match self.documents.entry(uri.clone()) {
                Entry::Occupied(mut entry) => {
                    let doc = entry.get_mut();
                    if let Some(tree) = new_tree {
                        doc.update_tree_and_text(tree, text);
                    } else {
                        doc.update_text(text);
                    }
                    doc.incarnation()
                }
                Entry::Vacant(entry) => {
                    // Document doesn't exist - create new one (a fresh lifetime →
                    // fresh incarnation). `next_incarnation` touches only the atomic
                    // counter, not `documents`, so drawing it while holding this
                    // entry's shard write lock cannot deadlock.
                    let incarnation = self.next_incarnation();
                    if let Some(tree) = new_tree {
                        entry.insert(Document::with_tree(
                            text,
                            "unknown".to_string(),
                            tree,
                            incarnation,
                        ));
                    } else {
                        entry.insert(Document::new(text, incarnation));
                    }
                    incarnation
                }
            }
        };
        // Keep the "live document ⟺ watermark entry" invariant: `update_document`
        // can insert on its `Vacant` branch, and a present document with no
        // watermark entry would break the live-document ⟺ watermark invariant.
        // Idempotent on the (common) update-in-place path (same incarnation).
        self.ensure_watermark_entry(&uri, incarnation);
    }

    /// Give the current text another version, as if the client had sent it so.
    #[cfg(test)]
    pub(crate) fn set_client_version(&self, uri: &Url, version: i32) {
        self.documents
            .get_mut(uri)
            .expect("the document is open")
            .set_client_version(version);
    }

    /// [`change`](Self::change) that leaves the client's version as it is.
    #[cfg(test)]
    pub(crate) fn apply_edit<R>(
        &self,
        uri: &Url,
        text: String,
        edits: &[InputEdit],
        shift_nodes: impl FnOnce() -> R,
    ) -> Option<R> {
        let client_version = self.get(uri)?.client_version();
        self.change(uri, text, client_version, edits, shift_nodes)
    }

    /// Apply a `didChange`'s new text, with the client's version of it, and log
    /// its edits for the **incremental
    /// parse seed** — the per-document-parse-scheduler flip's edit path.
    /// `None`, without calling `shift_nodes`, when the document is not open.
    ///
    /// The version bump marks the published tree stale, and the `edits` are
    /// logged for the off-ingress `reparse_latest`'s incremental seed. With no
    /// `edits` (full-text sync) seeding is forbidden until a fresh tree is
    /// published (#348). Coalesced edits accumulate in the log (see
    /// [`Document::apply_edit`]).
    ///
    /// `shift_nodes` moves the tracked nodes. It runs under the document's
    /// guard, so a reader that holds [`get`](Self::get) sees either both the
    /// old version and the old positions, or both the new ones. The guard is
    /// taken before the tracker's locks, never the other way round.
    pub(crate) fn change<R>(
        &self,
        uri: &Url,
        text: String,
        client_version: i32,
        edits: &[InputEdit],
        shift_nodes: impl FnOnce() -> R,
    ) -> Option<R> {
        let mut doc = self.documents.get_mut(uri)?;
        let shifted = shift_nodes();
        doc.apply_edit(text, edits);
        doc.set_client_version(client_version);
        Some(shifted)
    }

    /// Run `act` if the document is open as `incarnation` and at `content_version`.
    ///
    /// `act` runs under the document's guard, so no edit, close or reopen can come
    /// between the check and what it does. A result it puts into a cache is
    /// therefore cleared by a close, as long as the close clears that cache after
    /// it removed the document.
    ///
    /// `act` must be short and must not use the store: it would wait for itself.
    pub(crate) fn if_current<R>(
        &self,
        uri: &Url,
        incarnation: u64,
        content_version: u64,
        act: impl FnOnce() -> R,
    ) -> Option<R> {
        let doc = self.documents.get(uri)?;
        (doc.incarnation() == incarnation && doc.content_version() == content_version).then(act)
    }

    /// The document's lock, created on first use. See the `side_effect_locks` field for
    /// what it covers and what it does not.
    pub(crate) fn side_effect_lock(&self, uri: &Url) -> Arc<Mutex<()>> {
        self.side_effect_locks
            .entry(uri.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Drop the side effect lock entry without touching the document itself.
    ///
    /// `side_effect_lock` get-or-inserts, so a handler that takes the lock and then
    /// finds the document missing (a `didChange`/semantic request for a never-
    /// opened or already-closed URI, e.g. a reordered notification) would leave a
    /// lock entry behind forever. Such handlers call this on their miss path to
    /// keep the map bounded. Safe to call while holding the lock's `Arc` guard —
    /// the guard keeps the mutex alive; only the map entry is removed.
    #[cfg(test)]
    pub(crate) fn remove_side_effect_lock(&self, uri: &Url) {
        self.side_effect_locks.remove(uri);
    }

    #[cfg(test)]
    pub(crate) fn has_side_effect_lock(&self, uri: &Url) -> bool {
        self.side_effect_locks.contains_key(uri)
    }

    /// Remove the side effect lock entry, but only while the map
    /// still holds the exact `Arc` the caller acquired AND nobody else
    /// holds a clone — for miss paths that probe liveness some time after
    /// their `side_effect_lock()` call. A close+reopen in that gap can hand the
    /// SAME entry to the new lifetime's first handler (`side_effect_lock`
    /// get-or-inserts), and removing it from under that queued handler would
    /// let the lifetime's next handler mint a fresh mutex and run
    /// concurrently. The strong count identifies the safe case: exactly 2
    /// means the caller's clone plus the map's copy and no queued waiter
    /// (every waiter cloned via `side_effect_lock`, whose or-insert serializes
    /// with this predicate on the entry's shard lock, so a pre-predicate
    /// clone is always visible in the count). On a waiter, the entry stays
    /// — it is in live use, not a leak.
    pub(crate) fn remove_side_effect_lock_if_unshared(&self, uri: &Url, held: &Arc<Mutex<()>>) {
        self.side_effect_locks.remove_if(uri, |_, current| {
            Arc::ptr_eq(current, held) && Arc::strong_count(current) == 2
        });
    }

    /// Ensure a watermark channel exists for `uri` carrying the current lifetime's
    /// `incarnation`, created at ticket 0. Called when a document is registered
    /// so the watermark's lifetime tracks the document's — it exists exactly
    /// while the document is open and is dropped when the document closes.
    ///
    /// Idempotent **within a lifetime**: an existing channel whose incarnation
    /// already matches is left untouched, so registering the document again never resets the ticket. But a
    /// channel left over from a *prior* lifetime (a different incarnation) is
    /// **replaced** with a fresh one — this is what guarantees the channel's
    /// incarnation always equals the document's, so a reopen starts at ticket 0 for
    /// its own incarnation even if the prior channel somehow outlived its `remove`.
    /// Replacing drops the old sender, waking any reader still parked on the prior
    /// lifetime's channel (it falls back, exactly as on a close).
    fn ensure_watermark_entry(&self, uri: &Url, incarnation: u64) {
        // Fast path: a borrowed `get` (no `Url` clone) covers a channel that is
        // already at this incarnation and needs nothing. The
        // `Ref` is dropped at the end of this `if` before any write on the map.
        if self
            .watermarks
            .get(uri)
            .is_some_and(|sender| sender.borrow().incarnation == incarnation)
        {
            return;
        }
        // Slow path: take the entry (shard write lock) and re-check under it, so two
        // concurrent registrations for the same live incarnation can't both insert
        // and reset a live ticket to 0 (the probe-then-insert race). A matching
        // channel another racer just seeded is left untouched; only a missing or
        // prior-lifetime channel is (re)seeded at ticket 0.
        match self.watermarks.entry(uri.clone()) {
            Entry::Occupied(mut entry) => {
                let same_incarnation = entry.get().borrow().incarnation == incarnation;
                if !same_incarnation {
                    entry.insert(
                        watch::channel(Watermark {
                            incarnation,
                            ticket: 0,
                        })
                        .0,
                    );
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(
                    watch::channel(Watermark {
                        incarnation,
                        ticket: 0,
                    })
                    .0,
                );
            }
        }
    }

    /// Publish that the parse covering ingress writer `ticket` for `uri` has
    /// reached a terminal outcome. The watermark only ever advances — a later
    /// resolution for an earlier ticket (a parse superseded then completed out of
    /// order) cannot regress it — so a reader's `>= target` wait is stable.
    ///
    /// **Non-inserting**: it advances an existing entry but never creates one. The
    /// entry is seeded by [`open`](Self::open) when the document is registered
    /// and dropped on close, so a straggler parse that resolves *after* a
    /// `didClose` (its epoch now stale) finds no entry and no-ops, rather than
    /// resurrecting a ghost watermark for a closed URI. Every live mutation that
    /// schedules a parse has registered the document first, so the entry is always
    /// present when a legitimate publish runs.
    pub(crate) fn advance_watermark(&self, uri: &Url, ticket: u64) {
        // Clone the sender out of the `Ref` (so the DashMap guard is dropped
        // before `send_if_modified`); a missing entry means a closed document.
        let Some(sender) = self.watermarks.get(uri).map(|sender| sender.clone()) else {
            return;
        };
        // Bumps only the ticket; the channel's incarnation is fixed for the
        // lifetime. For the on-ingress open parse, whose writer ticket gates any
        // reopen, so it always runs against its own lifetime's channel.
        sender.send_if_modified(|watermark| {
            if ticket > watermark.ticket {
                watermark.ticket = ticket;
                true
            } else {
                false
            }
        });
    }

    /// Advance the watermark to `ticket`, but only if the channel still belongs to
    /// `expected_incarnation` — the lifetime that issued the ticket.
    ///
    /// For the off-ingress parse: its ticket is the *intra-lifetime* wire order,
    /// and the watermark is removed on close and re-seeded at 0 on reopen
    /// (per-lifetime, not globally monotonic). So a parse from a prior lifetime
    /// completing after a close + reopen must **not** advance the reopened
    /// document's fresh watermark — its (smaller) ticket could exceed a
    /// new-lifetime reader's target and release that reader before the reopen's
    /// own parse has run (a stale/empty read).
    ///
    /// The incarnation lives **in the channel value**, so the compare and the
    /// ticket write happen together inside `send_if_modified`, under the watch's
    /// own lock, against one consistent value — there is no check-then-write seam
    /// for a concurrent reopen to slip through (the off-ingress advance holds no
    /// `side_effect_lock`, so a `didClose`+`didOpen` *does* run concurrently with it).
    /// Whichever channel this resolves against, the compare is against *that*
    /// channel's incarnation: the reopen's fresh channel (incarnation mismatch →
    /// skip) or the prior lifetime's now-detached channel (a harmless bump of a
    /// channel whose readers the close already woke). A closed (absent) document
    /// is a no-op.
    pub(crate) fn advance_watermark_for_incarnation(
        &self,
        uri: &Url,
        ticket: u64,
        expected_incarnation: u64,
    ) {
        let Some(sender) = self.watermarks.get(uri).map(|sender| sender.clone()) else {
            return;
        };
        sender.send_if_modified(|watermark| {
            if watermark.incarnation == expected_incarnation && ticket > watermark.ticket {
                watermark.ticket = ticket;
                true
            } else {
                false
            }
        });
    }

    // Lock safety: Single remove() call - no read lock held before or during write
    #[cfg(test)]
    pub(crate) fn remove(&self, uri: &Url) -> Option<Document> {
        self.side_effect_locks.remove(uri);
        self.remove_preserving_side_effect_lock(uri)
    }

    /// Remove a document while retaining its side effect lock entry.
    ///
    /// Production callers must hold this URI's side effect lock, shared with document
    /// registration, across removal and the remaining lifecycle cleanup.
    /// The test-only `remove` helper bypasses this lifecycle protocol: it drops
    /// the side effect lock entry and calls here without holding the lock.
    /// Lifecycle teardown holds that lock across cleanup after the document is
    /// gone. Keeping the map entry makes a fast reopen wait on the same mutex
    /// instead of creating a fresh lock and racing the old lifetime's cleanup.
    pub(crate) fn remove_preserving_side_effect_lock(&self, uri: &Url) -> Option<Document> {
        // Dropping the watermark sender wakes any reader still blocked on
        // the watermark for this document, so a reader racing the close
        // proceeds into the empty fallback instead of stalling to the timeout.
        self.watermarks.remove(uri);
        let removed = self.documents.remove(uri).map(|(_, doc)| doc);
        // Publish the terminal slot AFTER the entry is gone (parse-snapshot ADR
        // §2): wakes first-parse waiters parked on the removed document's
        // channel — stale parse-task `Sender` clones can keep it alive past
        // this drop — and its reserved incarnation rejects any later stale
        // publish that would otherwise pass the bootstrap branch and resurrect
        // the closed document for those waiters.
        if let Some(doc) = &removed {
            doc.publish_closed();
        }
        removed
    }

    /// Draw the next process-wide-unique **open incarnation** (see
    /// [`Document::incarnation`]). Monotonic and never reused, so two documents
    /// — including a close-then-reopen of the same URI — always get distinct
    /// values, which is what lets a consumer detect a reopen by comparing a
    /// captured incarnation against the document's current one. Starts at 1, so
    /// `0` is reserved for a document built outside any store, and
    /// [`CLOSED_INCARNATION`](super::snapshot::CLOSED_INCARNATION) (`u64::MAX`,
    /// the closed-slot sentinel) is reserved and never drawn — the redraw loop
    /// guards the (practically unreachable) wrap-around.
    pub(crate) fn next_incarnation(&self) -> u64 {
        loop {
            let drawn = self
                .open_counter
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if drawn != 0 && drawn != super::snapshot::CLOSED_INCARNATION {
                return drawn;
            }
        }
    }

    /// Resolve the current per-URI cell and read its latest snapshot slot,
    /// wait-free, in a **single** `DashMap` lookup (parse-snapshot ADR §2's
    /// isolation rule: per-request re-resolution + incarnation validation, not
    /// cell identity). A snapshot from a prior lifetime — a wait-free borrow
    /// racing close+reopen — is discarded here, so a cross-lifetime snapshot
    /// degrades to the empty/`null` path rather than being served. `None` for
    /// an unregistered/closed URI.
    pub(crate) fn latest_snapshot(&self, uri: &Url) -> Option<SnapshotView> {
        let doc = self.documents.get(uri)?;
        let live_incarnation = doc.incarnation();
        let mut slot = doc.latest_snapshot_slot();
        if slot
            .snapshot
            .as_ref()
            .is_some_and(|s| s.incarnation != live_incarnation)
        {
            slot.snapshot = None;
        }
        Some(SnapshotView {
            slot,
            content_version: doc.content_version(),
        })
    }

    /// Release parked first-parse waiters when a parse pass gives up without
    /// producing anything to publish: auto-install failed or is still running,
    /// or the reparse after an install found no language, parser or tree. The
    /// reparse after an edit or a reload uses [`Self::publish_treeless_parse`]
    /// instead. Publishes a resolved-but-tree-less snapshot at the EXPECTED
    /// lifetime's current (text, version), which advances it out of bootstrap
    /// so the generous first-parse backstop is bounded by the give-up instead of
    /// burning in full on every request. Gated on the lifetime still being
    /// at bootstrap: once any snapshot exists no first-parse waiter is
    /// parked, and a tree-less publish would only downgrade serve-stale
    /// answers. A later successful parse of the SAME version is re-admitted
    /// by the cell's tree-upgrade clause (see [`SnapshotSlot::admits`]).
    pub(crate) fn publish_giveup_snapshot(&self, uri: &Url, expected_incarnation: u64) {
        let Some(doc) = self.documents.get(uri) else {
            return;
        };
        if doc.incarnation() != expected_incarnation {
            return;
        }
        if doc.latest_snapshot_slot().snapshot.is_some() {
            return;
        }
        doc.publish_snapshot(&doc.bare_snapshot(None));
    }

    /// Publish that the parse of `parsed_version` ended without a tree, so
    /// that readers waiting for it stop waiting. Only while that version is
    /// live: the edit or reload that overtook the parse schedules another,
    /// and readers wait for that one. A published tree stays (see
    /// [`SnapshotSlot::admits`]).
    ///
    /// A reload counts as overtaking only once it has invalidated the document.
    /// A reparse that fails because the next reload is still registering its
    /// languages therefore publishes, and that reload's own reparse repairs it.
    pub(crate) fn publish_treeless_parse(
        &self,
        uri: &Url,
        expected_incarnation: u64,
        parsed_version: u64,
    ) {
        if let Some(doc) = self.documents.get(uri)
            && doc.incarnation() == expected_incarnation
            && doc.content_version() == parsed_version
            // Every successful reparse comes here too: do not build a snapshot
            // that the slot refuses.
            && !doc.has_current_tree()
        {
            doc.publish_snapshot(&doc.bare_snapshot(None));
        }
    }

    /// The CURRENT snapshot's fully resolved injection regions, or `None` when
    /// there is no current snapshot, its populate pass didn't derive them, or
    /// they were derived under a different token generation (a reload can
    /// change injection resolution without publishing a new snapshot) — the
    /// caller then resolves inline against the live tree, exactly as before
    /// (parse-snapshot ADR §3, never discover twice).
    ///
    /// These can be newer than a snapshot the caller took before. Do not
    /// resolve that snapshot again to make them match: region identities are
    /// looked up by position in the node tracker, which follows the live text,
    /// so an outdated snapshot can get the identity of another block.
    pub(crate) fn current_resolved_regions(
        &self,
        uri: &Url,
        current_generation: u64,
    ) -> Option<std::sync::Arc<Vec<crate::language::injection::ResolvedInjection>>> {
        self.current_region_views(uri, current_generation, None)
            .map(|(_, regions)| regions.whole_document)
    }

    /// The same currency/generation gate for bridge lifecycle readers, also
    /// bound to the host language the caller screened before resolution. With
    /// the snapshot they belong to.
    pub(crate) fn current_bridge_regions(
        &self,
        uri: &Url,
        host_language: &str,
        current_generation: u64,
    ) -> Option<(
        Arc<super::snapshot::ParseSnapshot>,
        Arc<Vec<super::DiscoveredBridgeRegion>>,
    )> {
        self.current_region_views(uri, current_generation, Some(host_language))
            .map(|(snapshot, regions)| (snapshot, regions.bridge))
    }

    fn current_region_views(
        &self,
        uri: &Url,
        current_generation: u64,
        host_language: Option<&str>,
    ) -> Option<(
        Arc<super::snapshot::ParseSnapshot>,
        super::snapshot::ResolvedRegions,
    )> {
        let view = self.latest_snapshot(uri)?;
        let snapshot = view.slot.snapshot?;
        if snapshot.incarnation != view.slot.current_incarnation
            || snapshot.parsed_version != view.content_version
            || host_language.is_some_and(|language| snapshot.language.as_deref() != Some(language))
        {
            return None;
        }
        let regions = snapshot
            .regions_for_generation(current_generation)
            .cloned()?;
        Some((snapshot, regions))
    }

    /// Subscribe to `uri`'s snapshot-slot changes for a **bounded** wait (the
    /// first-parse and explicit-action waits, the only two the parse-snapshot
    /// model permits). `None` for an unregistered/closed URI. The `Ref` is
    /// dropped before the caller awaits.
    pub(crate) fn subscribe_snapshots(
        &self,
        uri: &Url,
    ) -> Option<tokio::sync::watch::Receiver<super::snapshot::SnapshotSlot>> {
        Some(self.documents.get(uri)?.subscribe_snapshots())
    }
}

/// One consistent read of a document's inputs + latest snapshot, resolved by
/// [`DocumentStore::latest_snapshot`]: the live input version is captured under
/// the same shard read lock as the slot borrow, so a reader can classify
/// staleness (`snapshot.parsed_version < content_version`) without further
/// lookups; the slot's snapshot is already validated against the live
/// incarnation.
pub(crate) struct SnapshotView {
    pub(crate) slot: super::snapshot::SnapshotSlot,
    pub(crate) content_version: u64,
}

/// How `install_parse` treats the document's stored language.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LanguageCheck<'a> {
    /// The open parse: the snapshot's detected language becomes the stored
    /// one when the parse is current.
    Record,
    /// An off-ingress reparse: the stored language must still be the one
    /// the parse was run for (`None`: still unlabelled) or the whole install
    /// is rejected — a tree from the old grammar must not reach a relabelled
    /// reopen — and the stored language is left as it is.
    Expect(Option<&'a str>),
    /// Refine a provisional label only when it still matches the captured input
    /// and the snapshot is current. Configured labels use `Expect` instead.
    RecordIfUnchanged(Option<&'a str>),
}

/// The outcome of [`DocumentStore::install_parse`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParseInstall {
    /// The snapshot is the document's current parse: it was admitted and its
    /// `parsed_version` is the document's content version (implies
    /// `published`). Gates the tree-dependent downstream (`has_tree`, the
    /// open parse's follow-ups); a stale-but-consistent parse publishes
    /// without it.
    pub(crate) current: bool,
    /// The snapshot landed in the document's cell: the language matched and
    /// the slot admitted it.
    pub(crate) published: bool,
    /// The publish was the equal-version tree upgrade: a tree landing over a
    /// tree-less result of the same version. Read under the same entry guard as
    /// the publish, so a reparse's refresh gate needs no probe of its own that
    /// a racing give-up could invalidate.
    pub(crate) tree_upgrade: bool,
    /// This current publish replaced an existing label with a detected grammar.
    /// An already opened host must be reconciled even if an edit overtakes
    /// completion. Unlabelled inputs have no provisional eager host open.
    pub(crate) host_language_changed: bool,
}

impl DocumentStore {
    /// Finish the work for the exact first-published snapshot. If regions
    /// arrived, enrich it through the restricted channel operation; otherwise
    /// keep it unchanged. Return whether it is still current AT COMPLETION,
    /// not whether it was current when initially published. An edit may leave
    /// the snapshot eligible for stale-but-consistent enrichment, but the
    /// caller must not run current-version downstream work for it.
    pub(crate) fn complete_parse(
        &self,
        uri: &Url,
        language: LanguageCheck<'_>,
        expected: &Arc<super::snapshot::ParseSnapshot>,
        regions: Option<super::snapshot::ResolvedRegions>,
    ) -> bool {
        let current_at_completion = self.documents.get_mut(uri).is_some_and(|doc| {
            if let LanguageCheck::Expect(language) | LanguageCheck::RecordIfUnchanged(language) =
                language
                && doc.language_id() != language
            {
                return false;
            }
            let slot = doc.latest_snapshot_slot();
            if slot.current_incarnation != expected.incarnation
                || !slot
                    .snapshot
                    .as_ref()
                    .is_some_and(|held| Arc::ptr_eq(held, expected))
            {
                return false;
            }
            if let Some(regions) = &regions
                && !doc.enrich_regions(expected, regions)
            {
                return false;
            }
            expected.parsed_version == doc.content_version()
        });
        // Rejected region vectors can be large; destroy them outside the
        // entry guard, as with install_parse's rejected/evicted snapshots.
        drop(regions);
        current_at_completion
    }

    /// Install a parse result: publish `snapshot` iff the stored language
    /// passes `language` and the cell admits it, under the document's entry
    /// lock — the one way a parse reaches readers (`Document::tree` is the
    /// published snapshot's tree). Whether the parse is *current* is the
    /// snapshot's own stamps against the document: the cell already requires
    /// its lifetime, and its `parsed_version` must be the content version.
    /// A stale-but-consistent parse (an edit landed since) still publishes,
    /// which serve-stale readers consume (parse-snapshot ADR); the cell
    /// rejects an out-of-order version on its own; a failed language check
    /// rejects the install outright.
    pub(crate) fn install_parse(
        &self,
        uri: &Url,
        language: LanguageCheck<'_>,
        snapshot: Arc<super::snapshot::ParseSnapshot>,
    ) -> ParseInstall {
        let has_tree = snapshot.tree.is_some();
        let (version, incarnation) = (snapshot.parsed_version, snapshot.incarnation);
        // The snapshot this install evicts — and `snapshot` itself when the
        // cell rejects it — is dropped only after the guard is released:
        // dropping a tree (and its layer trees, its region vectors) is not
        // free, and the shard's readers would wait on it otherwise.
        let mut evicted = None;
        let outcome =
            self.documents
                .get_mut(uri)
                .map_or_else(ParseInstall::default, |mut doc| {
                    evicted = doc.latest_snapshot_slot().snapshot;
                    if let LanguageCheck::Expect(expected)
                    | LanguageCheck::RecordIfUnchanged(expected) = language
                        && doc.language_id() != expected
                    {
                        return ParseInstall::default();
                    }
                    let parsed_current_version = snapshot.parsed_version == doc.content_version();
                    let detected = snapshot.language.clone();
                    // Read before the publish, under the same guard: the held
                    // snapshot is what this publish upgrades, if anything.
                    let fills_treeless = has_tree
                        && evicted.as_ref().is_some_and(|held| {
                            held.parsed_version == version
                                && held.incarnation == incarnation
                                && held.tree.is_none()
                        });
                    let published = doc.publish_snapshot(&snapshot);
                    let current = published && parsed_current_version;
                    // A provisional label is refined atomically with the current
                    // tree. A stale publish must not establish language for an edit
                    // whose own detection may have selected a different grammar.
                    let host_language_changed = current
                        && doc.language_id().is_some()
                        && detected.is_some()
                        && doc.language_id() != detected.as_deref()
                        && matches!(
                            language,
                            LanguageCheck::Record | LanguageCheck::RecordIfUnchanged(_)
                        );
                    if current
                        && matches!(
                            language,
                            LanguageCheck::Record | LanguageCheck::RecordIfUnchanged(_)
                        )
                    {
                        doc.record_language(detected);
                    }
                    ParseInstall {
                        current,
                        published,
                        tree_upgrade: published && fills_treeless,
                        host_language_changed,
                    }
                });
        // Likewise a rejected `snapshot` (still owned here: the publish
        // borrows) — destroyed only after the guard is released.
        drop(evicted);
        drop(snapshot);
        if !outcome.published {
            log::debug!(
                target: "kakehashi::snapshot",
                "publish rejected for {uri}: v{version} inc{incarnation}"
            );
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markdown_tree(text: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_md::LANGUAGE.into())
            .unwrap();
        parser.parse(text, None).unwrap()
    }

    fn parse_snapshot(
        text: &Arc<str>,
        tree: Option<tree_sitter::Tree>,
        parsed_version: u64,
        incarnation: u64,
    ) -> Arc<super::super::snapshot::ParseSnapshot> {
        Arc::new(super::super::snapshot::ParseSnapshot {
            text: Arc::clone(text),
            tree,
            language: Some("markdown".to_string()),
            parsed_version,
            incarnation,
            injection_regions: None,
            regions: None,
            layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
        })
    }

    /// The token of a snapshot and the one looked up for its revision are
    /// cancelled together, by whatever moves the document past that revision.
    #[test]
    fn the_superseded_token_is_cancelled_by_an_edit_a_reload_and_a_close() {
        type Supersede = fn(&DocumentStore, &Url);
        let causes: [(&str, Supersede); 4] = [
            ("edit", |store, uri| {
                store
                    .apply_edit(uri, "# new\n".to_string(), &[], || ())
                    .unwrap()
            }),
            ("edit back to the same text", |store, uri| {
                store
                    .apply_edit(uri, "# doc\n".to_string(), &[], || ())
                    .unwrap()
            }),
            ("reload", |store, _| {
                store.invalidate_all_parses();
            }),
            ("close", |store, uri| {
                store.remove(uri);
            }),
        ];
        for (cause, supersede) in causes {
            let store = DocumentStore::new();
            let uri = Url::parse("file:///superseded.md").unwrap();
            let text = "# doc\n";
            store.insert(
                uri.clone(),
                text.to_string(),
                Some("markdown".to_string()),
                Some(markdown_tree(text)),
            );
            let snapshot = store.get(&uri).unwrap().snapshot().unwrap();
            let revision = (snapshot.incarnation(), snapshot.content_version());
            let looked_up = store.superseded_token(&uri, revision.0, revision.1);
            assert!(!snapshot.superseded().is_cancelled(), "before the {cause}");
            assert!(!looked_up.is_cancelled(), "before the {cause}");

            supersede(&store, &uri);

            assert!(snapshot.superseded().is_cancelled(), "after the {cause}");
            assert!(looked_up.is_cancelled(), "after the {cause}");
            assert!(
                store
                    .superseded_token(&uri, revision.0, revision.1)
                    .is_cancelled(),
                "a revision looked up after the {cause} is already superseded"
            );
        }
    }

    #[test]
    fn the_superseded_token_of_another_lifetime_is_cancelled() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///superseded.md").unwrap();
        let text = "# doc\n".to_string();
        let first = store.insert(uri.clone(), text.clone(), None, None);
        store.remove(&uri);
        let second = store.insert(uri.clone(), text, None, None);
        let version = store.get(&uri).unwrap().content_version();

        assert!(store.superseded_token(&uri, first, version).is_cancelled());
        assert!(!store.superseded_token(&uri, second, version).is_cancelled());
    }

    /// A parse of text an edit has moved on from — before that edit's own
    /// reparse published — lands its snapshot as stale but consistent (the
    /// cell admits a newer version than it holds) but not current: readers,
    /// who serve only the current tree, see none.
    #[test]
    fn install_parse_publishes_a_stale_but_consistent_snapshot_as_not_current() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///stale.md").unwrap();
        let text = "# doc\n";
        let incarnation = store.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        let (expected_text, content_version) = {
            let doc = store.get(&uri).unwrap();
            (doc.text_arc(), doc.content_version())
        };
        // The edit lands first; its reparse has not published yet.
        store.update_document(uri.clone(), "# doc edited\n".to_string(), None);
        let outcome = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("markdown")),
            parse_snapshot(
                &expected_text,
                Some(markdown_tree(text)),
                content_version,
                incarnation,
            ),
        );
        assert_eq!(
            outcome,
            ParseInstall {
                current: false,
                published: true,
                tree_upgrade: false,
                host_language_changed: false,
            }
        );
        assert!(store.get(&uri).unwrap().tree().is_none());
        assert!(
            store.latest_snapshot(&uri).is_some_and(|view| view
                .slot
                .snapshot
                .as_ref()
                .is_some_and(|s| s.parsed_version == content_version
                    && s.parsed_version != view.content_version)),
            "the stale snapshot is in the cell, trailing the edited revision"
        );
    }

    /// A recording parse changes the stored language only when it is current:
    /// one that lost the race to a `didChange` publishes as stale but must
    /// not relabel the document under the edit's reparse, which was captured
    /// against the stored label.
    #[rstest::rstest]
    #[case(LanguageCheck::Record)]
    #[case(LanguageCheck::RecordIfUnchanged(Some("markdown")))]
    fn install_parse_records_the_language_only_when_current(#[case] language: LanguageCheck<'_>) {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///relabel.md").unwrap();
        let text = "# doc\n";
        let incarnation = store.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        let (expected_text, content_version) = {
            let doc = store.get(&uri).unwrap();
            (doc.text_arc(), doc.content_version())
        };
        store.update_document(uri.clone(), "# doc edited\n".to_string(), None);
        let mut snapshot = parse_snapshot(
            &expected_text,
            Some(markdown_tree(text)),
            content_version,
            incarnation,
        );
        Arc::get_mut(&mut snapshot).unwrap().language = Some("relabelled".to_string());
        let outcome = store.install_parse(&uri, language, snapshot);
        assert_eq!(
            outcome,
            ParseInstall {
                current: false,
                published: true,
                tree_upgrade: false,
                host_language_changed: false,
            }
        );
        assert_eq!(
            store.get(&uri).unwrap().language_id(),
            Some("markdown"),
            "a stale recording parse must not relabel the document"
        );
    }

    /// A preserving reparse checks the stored language and publishes its tree
    /// without relabelling the document: detection may resolve a stored `sh` to its
    /// `bash` base, and the stored id stays `sh` (the snapshot carries the
    /// detected name). The open parse, which checks nothing, records what it
    /// detected — the label a client-supplied `text` becomes `markdown`.
    #[test]
    fn install_parse_preserves_checked_labels_and_records_open_detection() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///label.md").unwrap();
        let text = "# doc\n";
        let incarnation = store.insert(uri.clone(), text.to_string(), Some("sh".into()), None);
        let (expected_text, content_version) = {
            let doc = store.get(&uri).unwrap();
            (doc.text_arc(), doc.content_version())
        };
        let reparse = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("sh")),
            Arc::new(super::super::snapshot::ParseSnapshot {
                text: Arc::clone(&expected_text),
                tree: Some(markdown_tree(text)),
                language: Some("bash".to_string()),
                parsed_version: content_version,
                incarnation,
                injection_regions: None,
                regions: None,
                layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
            }),
        );
        assert!(reparse.current && reparse.published);
        assert_eq!(
            store.get(&uri).unwrap().language_id(),
            Some("sh"),
            "a checked reparse keeps the stored language"
        );

        let uri2 = Url::parse("file:///label2.md").unwrap();
        let incarnation2 = store.insert(uri2.clone(), text.to_string(), Some("text".into()), None);
        let (expected_text2, content_version2) = {
            let doc = store.get(&uri2).unwrap();
            (doc.text_arc(), doc.content_version())
        };
        let open = store.install_parse(
            &uri2,
            LanguageCheck::Record,
            parse_snapshot(
                &expected_text2,
                Some(markdown_tree(text)),
                content_version2,
                incarnation2,
            ),
        );
        assert!(open.current && open.published);
        assert_eq!(
            store.get(&uri2).unwrap().language_id(),
            Some("markdown"),
            "the open parse records the detected language"
        );
        assert!(store.get(&uri2).unwrap().tree().is_some());
    }

    #[test]
    fn provisional_publish_cannot_overwrite_a_concurrent_label_refinement() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///refined.md").unwrap();
        let text: Arc<str> = Arc::from("# document");
        let incarnation = store.insert(uri.clone(), text.to_string(), None, None);
        let version = store.get(&uri).unwrap().content_version();
        store
            .documents
            .get_mut(&uri)
            .unwrap()
            .record_language(Some("configured".into()));
        let result = store.install_parse(
            &uri,
            LanguageCheck::RecordIfUnchanged(None),
            parse_snapshot(&text, Some(markdown_tree(&text)), version, incarnation),
        );
        assert_eq!(result, ParseInstall::default());
        assert_eq!(store.get(&uri).unwrap().language_id(), Some("configured"));
        assert!(store.get(&uri).unwrap().tree().is_none());
    }

    /// A same-language, identical-text reopen draws a new lifetime with the
    /// revision counter back at zero: the incarnation is the only input that
    /// tells the prior lifetime's parse apart, in all language check modes.
    #[test]
    fn install_parse_rejects_the_prior_lifetime_after_an_identical_reopen() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///reopen.md").unwrap();
        let text = "# doc\n";
        let incarnation = store.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        let (expected_text, content_version) = {
            let doc = store.get(&uri).unwrap();
            (doc.text_arc(), doc.content_version())
        };
        store.remove(&uri);
        let reopened = store.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        assert_ne!(reopened, incarnation);
        assert_eq!(
            store.get(&uri).unwrap().content_version(),
            content_version,
            "the reopened lifetime restarts its revision counter"
        );
        // The reopened document's allocation differs, but a prior-lifetime
        // parse holding the reopened text (a re-read that raced the close)
        // must still be told apart by the lifetime alone.
        let reopened_text = store.get(&uri).unwrap().text_arc();
        for language in [
            LanguageCheck::Expect(Some("markdown")),
            LanguageCheck::Record,
            LanguageCheck::RecordIfUnchanged(Some("markdown")),
        ] {
            let stale = store.install_parse(
                &uri,
                language,
                parse_snapshot(
                    &reopened_text,
                    Some(markdown_tree(text)),
                    content_version,
                    incarnation,
                ),
            );
            assert_eq!(
                stale,
                ParseInstall::default(),
                "the prior lifetime's parse must land nothing (mode {language:?})"
            );
            assert!(store.get(&uri).unwrap().tree().is_none());
        }
        drop(expected_text);
    }

    /// An off-ingress reparse names the language it parsed under; a reopen
    /// that relabelled the URI (same text, new lifetime and language) must
    /// not receive the tree, and neither must a same-language reopen with
    /// identical text — the tree belongs to the prior lifetime.
    #[test]
    fn install_parse_rejects_a_relabelled_or_reopened_document() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///relabel.md").unwrap();
        let text = "# doc\n";
        let incarnation = store.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        let (expected_text, content_version) = {
            let doc = store.get(&uri).unwrap();
            (doc.text_arc(), doc.content_version())
        };
        // Relabelled reopen: same text, different language and lifetime.
        store.remove(&uri);
        let reopened = store.insert(
            uri.clone(),
            text.to_string(),
            Some("text".to_string()),
            None,
        );
        assert_ne!(reopened, incarnation);
        let stale = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("markdown")),
            parse_snapshot(
                &expected_text,
                Some(markdown_tree(text)),
                content_version,
                incarnation,
            ),
        );
        assert_eq!(stale, ParseInstall::default());
        assert!(store.get(&uri).unwrap().tree().is_none());
        assert_eq!(store.get(&uri).unwrap().language_id(), Some("text"));
        // A language mismatch alone (the document was relabelled in place)
        // also rejects the tree — and leaves the cell exactly as it was.
        let (reopened_text, reopened_version) = {
            let doc = store.get(&uri).unwrap();
            (doc.text_arc(), doc.content_version())
        };
        let cell_before = store.latest_snapshot(&uri).and_then(|v| v.slot.snapshot);
        let mismatched = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("markdown")),
            parse_snapshot(
                &reopened_text,
                Some(markdown_tree(text)),
                reopened_version,
                reopened,
            ),
        );
        assert_eq!(
            mismatched,
            ParseInstall::default(),
            "a language the document no longer has must not publish"
        );
        assert!(store.get(&uri).unwrap().tree().is_none());
        let cell_after = store.latest_snapshot(&uri).and_then(|v| v.slot.snapshot);
        assert!(
            match (&cell_before, &cell_after) {
                (None, None) => true,
                (Some(then), Some(now)) => Arc::ptr_eq(then, now),
                _ => false,
            },
            "a rejected language must not touch the published snapshot"
        );
    }

    /// Currency is judged by the snapshot's own stamps — its version and
    /// lifetime against the document's — not by which allocation the parse
    /// read: within a lifetime one content version has one text, so a parse
    /// of equal bytes from another allocation is the current parse.
    #[test]
    fn install_parse_judges_currency_by_version_not_text_identity() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///identity.md").unwrap();
        let text = "# doc\n";
        let incarnation =
            store.insert(uri.clone(), text.to_string(), Some("markdown".into()), None);
        let content_version = store.get(&uri).unwrap().content_version();
        let other_allocation: Arc<str> = Arc::from(text);
        assert_ne!(
            Arc::as_ptr(&other_allocation),
            Arc::as_ptr(&store.get(&uri).unwrap().text_arc())
        );
        let outcome = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("markdown")),
            parse_snapshot(
                &other_allocation,
                Some(markdown_tree(text)),
                content_version,
                incarnation,
            ),
        );
        assert_eq!(
            outcome,
            ParseInstall {
                current: true,
                published: true,
                tree_upgrade: false,
                host_language_changed: false,
            },
            "same version, same lifetime: the current parse, whichever allocation it read"
        );
        assert!(store.get(&uri).unwrap().tree().is_some());
    }

    /// A parse that found a language but produced no tree still records the
    /// language (host bridging needs only text + language) and publishes a
    /// tree-less snapshot; a closed document keeps no parse state.
    #[test]
    fn install_parse_records_a_language_without_a_tree_and_nothing_after_close() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///no-tree.md").unwrap();
        let text = "# doc\n";
        let incarnation = store.insert(uri.clone(), text.to_string(), None, None);
        let (expected_text, content_version) = {
            let doc = store.get(&uri).unwrap();
            (doc.text_arc(), doc.content_version())
        };
        let installed = store.install_parse(
            &uri,
            LanguageCheck::Record,
            parse_snapshot(&expected_text, None, content_version, incarnation),
        );
        assert_eq!(
            installed,
            ParseInstall {
                current: true,
                published: true,
                tree_upgrade: false,
                host_language_changed: false,
            }
        );
        let doc = store.get(&uri).unwrap();
        assert_eq!(doc.language_id(), Some("markdown"));
        assert!(doc.tree().is_none());
        drop(doc);

        store.remove(&uri);
        store.install_parse(
            &uri,
            LanguageCheck::Record,
            parse_snapshot(
                &expected_text,
                Some(markdown_tree(text)),
                content_version,
                incarnation,
            ),
        );
        assert!(
            store.get(&uri).is_none(),
            "an install into a closed document must not resurrect it"
        );
    }

    #[test]
    fn both_region_readers_distinguish_unavailable_empty_and_stale() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///region-readers.md").unwrap();
        let text: Arc<str> = Arc::from("# doc\n");
        let incarnation =
            store.insert(uri.clone(), text.to_string(), Some("markdown".into()), None);
        let version = store.get(&uri).unwrap().content_version();
        let first = parse_snapshot(&text, Some(markdown_tree(&text)), version, incarnation);
        assert!(
            store
                .install_parse(&uri, LanguageCheck::Record, Arc::clone(&first))
                .current
        );
        assert!(store.current_bridge_regions(&uri, "markdown", 1).is_none());
        assert!(store.current_resolved_regions(&uri, 1).is_none());
        assert!(store.complete_parse(
            &uri,
            LanguageCheck::Record,
            &first,
            Some(super::super::snapshot::ResolvedRegions::empty(1))
        ));
        assert!(
            store
                .current_bridge_regions(&uri, "markdown", 1)
                .unwrap()
                .1
                .is_empty()
        );
        assert!(store.current_resolved_regions(&uri, 1).unwrap().is_empty());
        assert!(store.current_bridge_regions(&uri, "markdown", 2).is_none());
        assert!(store.current_resolved_regions(&uri, 2).is_none());
        let bound = store.latest_snapshot(&uri).unwrap().slot.snapshot.unwrap();
        store.update_document(uri.clone(), "# edited\n".into(), None);
        assert!(store.current_bridge_regions(&uri, "markdown", 1).is_none());
        assert!(store.current_resolved_regions(&uri, 1).is_none());
        assert!(
            bound.regions_for_generation(1).is_some(),
            "snapshot-bound reads keep their own regions"
        );
        assert!(
            bound.regions_for_generation(2).is_none(),
            "even a bound read rejects reload-stale regions"
        );
    }

    #[test]
    fn completion_cannot_overwrite_a_newer_published_tree() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///newer-tree.md").unwrap();
        let text: Arc<str> = Arc::from("# doc\n");
        let incarnation =
            store.insert(uri.clone(), text.to_string(), Some("markdown".into()), None);
        let version = store.get(&uri).unwrap().content_version();
        let first = parse_snapshot(&text, Some(markdown_tree(&text)), version, incarnation);
        assert!(
            store
                .install_parse(&uri, LanguageCheck::Record, Arc::clone(&first))
                .current
        );
        let edited: Arc<str> = Arc::from("# edited\n");
        store.update_document(uri.clone(), edited.to_string(), None);
        let version = store.get(&uri).unwrap().content_version();
        let newer = parse_snapshot(&edited, Some(markdown_tree(&edited)), version, incarnation);
        assert!(
            store
                .install_parse(&uri, LanguageCheck::Record, Arc::clone(&newer))
                .current
        );
        for regions in [
            None,
            Some(super::super::snapshot::ResolvedRegions::empty(1)),
        ] {
            assert!(!store.complete_parse(&uri, LanguageCheck::Record, &first, regions));
            assert!(Arc::ptr_eq(
                &newer,
                &store.latest_snapshot(&uri).unwrap().slot.snapshot.unwrap()
            ));
        }
    }

    #[test]
    fn complete_parse_enriches_once_and_notifies_waiters() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///upgrade.md").unwrap();
        let text: Arc<str> = Arc::from("# doc\n");
        let incarnation =
            store.insert(uri.clone(), text.to_string(), Some("markdown".into()), None);
        let version = store.get(&uri).unwrap().content_version();
        let first = parse_snapshot(&text, Some(markdown_tree(&text)), version, incarnation);
        assert!(
            store
                .install_parse(
                    &uri,
                    LanguageCheck::Expect(Some("markdown")),
                    Arc::clone(&first)
                )
                .current
        );
        let mut watcher = store.subscribe_snapshots(&uri).unwrap();
        watcher.borrow_and_update();
        let complete = || {
            store.complete_parse(
                &uri,
                LanguageCheck::Expect(Some("markdown")),
                &first,
                Some(super::super::snapshot::ResolvedRegions::empty(1)),
            )
        };
        assert!(complete());
        assert!(watcher.has_changed().unwrap());
        let enriched = store.latest_snapshot(&uri).unwrap().slot.snapshot.unwrap();
        assert!(enriched.regions.is_some());
        watcher.borrow_and_update();
        assert!(!complete());
        assert!(!watcher.has_changed().unwrap());
        assert!(Arc::ptr_eq(
            &enriched,
            &store.latest_snapshot(&uri).unwrap().slot.snapshot.unwrap()
        ));
    }

    #[rstest::rstest]
    #[case(true)]
    #[case(false)]
    fn complete_parse_rechecks_currency_after_an_edit(#[case] with_regions: bool) {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///edited-completion.md").unwrap();
        let text: Arc<str> = Arc::from("# doc\n");
        let incarnation =
            store.insert(uri.clone(), text.to_string(), Some("markdown".into()), None);
        let version = store.get(&uri).unwrap().content_version();
        let first = parse_snapshot(&text, Some(markdown_tree(&text)), version, incarnation);
        assert!(
            store
                .install_parse(&uri, LanguageCheck::Record, Arc::clone(&first))
                .current
        );
        store.update_document(uri.clone(), "# edited\n".into(), None);
        assert!(!store.complete_parse(
            &uri,
            LanguageCheck::Record,
            &first,
            with_regions.then(|| super::super::snapshot::ResolvedRegions::empty(1))
        ));
        let stale = store.latest_snapshot(&uri).unwrap().slot.snapshot.unwrap();
        assert_eq!(stale.parsed_version, version);
        assert_eq!(
            stale.regions.is_some(),
            with_regions,
            "stale enrichment stays internally consistent"
        );
    }

    #[rstest::rstest]
    #[case(true)]
    #[case(false)]
    fn complete_parse_rejects_a_reopened_or_reloaded_document(#[case] reopen: bool) {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///reopened-completion.md").unwrap();
        let text: Arc<str> = Arc::from("# doc\n");
        let incarnation =
            store.insert(uri.clone(), text.to_string(), Some("markdown".into()), None);
        let version = store.get(&uri).unwrap().content_version();
        let first = parse_snapshot(&text, Some(markdown_tree(&text)), version, incarnation);
        assert!(
            store
                .install_parse(&uri, LanguageCheck::Record, Arc::clone(&first))
                .current
        );
        if reopen {
            store.remove(&uri);
            assert!(!store.complete_parse(&uri, LanguageCheck::Record, &first, None));
            store.insert(uri.clone(), text.to_string(), Some("markdown".into()), None);
        } else {
            store.invalidate_all_parses();
        }
        assert!(!store.complete_parse(
            &uri,
            LanguageCheck::Record,
            &first,
            Some(super::super::snapshot::ResolvedRegions::empty(1))
        ));
        assert!(store.current_resolved_regions(&uri, 1).is_none());
    }

    /// A reparse's refresh gate needs to know whether its publish upgraded
    /// a tree-less result of the same version (the client may have been
    /// served empty against it). The install reports that from under the
    /// entry guard: true for the tree landing over that result, false for a
    /// fresh version and for the regions upgrade of a version that already had
    /// its tree.
    #[test]
    fn install_parse_reports_the_tree_upgrade_it_made() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///tree-upgrade.md").unwrap();
        let text = "# doc\n";
        let incarnation = store.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        let (expected_text, content_version) = {
            let doc = store.get(&uri).unwrap();
            (doc.text_arc(), doc.content_version())
        };
        let tree = markdown_tree(text);

        let tree_less = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("markdown")),
            parse_snapshot(&expected_text, None, content_version, incarnation),
        );
        assert!(tree_less.published && !tree_less.tree_upgrade);
        let filled = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("markdown")),
            parse_snapshot(
                &expected_text,
                Some(tree.clone()),
                content_version,
                incarnation,
            ),
        );
        assert!(
            filled.published && filled.tree_upgrade,
            "the tree landing over the tree-less result is the upgrade the refresh gate asks about"
        );
        let first = store.latest_snapshot(&uri).unwrap().slot.snapshot.unwrap();
        assert!(store.complete_parse(
            &uri,
            LanguageCheck::Expect(Some("markdown")),
            &first,
            Some(super::super::snapshot::ResolvedRegions::empty(1))
        ));
    }

    /// One publish per version and lifetime, and currency reported from the
    /// snapshot's stamps: the first install at a version lands and is current;
    /// an equal-version duplicate lands nothing and is not current; a parse of
    /// text an edit moved on from is not current and, being older than the
    /// cell, not admitted; a closed document takes nothing.
    #[test]
    fn install_parse_publishes_once_per_version_and_reports_currency() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///install.md").unwrap();
        let text = "# doc\n";
        let incarnation = store.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            None,
        );
        let (expected_text, content_version) = {
            let doc = store.get(&uri).unwrap();
            (doc.text_arc(), doc.content_version())
        };

        let outcome = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("markdown")),
            parse_snapshot(
                &expected_text,
                Some(markdown_tree(text)),
                content_version,
                incarnation,
            ),
        );
        assert_eq!(
            outcome,
            ParseInstall {
                current: true,
                published: true,
                tree_upgrade: false,
                host_language_changed: false,
            }
        );
        assert!(store.get(&uri).unwrap().tree().is_some(), "tree visible");
        assert!(
            store.latest_snapshot(&uri).is_some_and(|view| view
                .slot
                .snapshot
                .as_ref()
                .is_some_and(|s| s.parsed_version == view.content_version && s.tree.is_some())),
            "snapshot published and current"
        );

        // The same parse installed again (a sibling reparse of the same
        // revision): the cell refuses an equal-version tree swap, so nothing
        // lands and nothing is current. Identity, not just the reported
        // outcome: the visible tree and the cell's snapshot must be the very
        // ones the first install landed.
        // `Tree` clones share subtrees but not the root handle: a child node's
        // id is the identity that survives the clone.
        let first_child = |t: &tree_sitter::Tree| t.root_node().named_child(0).map(|n| n.id());
        let landed_tree = store
            .get(&uri)
            .unwrap()
            .tree()
            .as_ref()
            .and_then(first_child);
        let landed_snapshot = store.latest_snapshot(&uri).and_then(|v| v.slot.snapshot);
        let again = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("markdown")),
            parse_snapshot(
                &expected_text,
                Some(markdown_tree(text)),
                content_version,
                incarnation,
            ),
        );
        assert_eq!(
            again,
            ParseInstall::default(),
            "an equal-version duplicate lands neither tree nor snapshot"
        );
        assert_eq!(
            store
                .get(&uri)
                .unwrap()
                .tree()
                .as_ref()
                .and_then(first_child),
            landed_tree,
            "the duplicate must not swap the visible tree"
        );
        assert!(
            store
                .latest_snapshot(&uri)
                .and_then(|v| v.slot.snapshot)
                .zip(landed_snapshot)
                .is_some_and(|(now, then)| Arc::ptr_eq(&now, &then)),
            "the duplicate must not swap the published snapshot"
        );

        // An edit moved the document on: the parse of the old text is not
        // current, and its snapshot (an older version) is not admitted.
        store.update_document(uri.clone(), "# doc edited\n".to_string(), None);
        let stale = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("markdown")),
            parse_snapshot(
                &expected_text,
                Some(markdown_tree(text)),
                content_version,
                incarnation,
            ),
        );
        assert_eq!(stale, ParseInstall::default());
        assert!(
            store.get(&uri).unwrap().tree().is_none(),
            "a stale parse must not become the edited document's tree"
        );

        // A closed document: nothing to install into.
        store.remove(&uri);
        let gone = store.install_parse(
            &uri,
            LanguageCheck::Record,
            parse_snapshot(
                &expected_text,
                Some(markdown_tree(text)),
                content_version,
                incarnation,
            ),
        );
        assert_eq!(gone, ParseInstall::default());
    }

    #[test]
    fn reload_invalidation_clears_open_document_trees() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///reload.rs").unwrap();
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse("fn main() {}", None).unwrap();
        store.insert(
            uri.clone(),
            "fn main() {}".to_string(),
            Some("rust".to_string()),
            Some(tree),
        );
        let document = store.get(&uri).unwrap();
        assert!(document.tree().is_some());
        let pre_reload_text = document.text_arc();
        let incarnation = document.incarnation();
        drop(document);

        assert_eq!(store.invalidate_all_parses(), vec![uri.clone()]);

        let stale_tree = parser.parse("fn main() {}", None).unwrap();
        let stale = store.install_parse(
            &uri,
            LanguageCheck::Expect(Some("rust")),
            Arc::new(super::super::snapshot::ParseSnapshot {
                text: Arc::clone(&pre_reload_text),
                tree: Some(stale_tree),
                language: Some("rust".to_string()),
                parsed_version: 0,
                incarnation,
                injection_regions: None,
                regions: None,
                layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
            }),
        );
        assert!(
            !stale.current && !stale.published,
            "a pre-reload parse must not land its snapshot"
        );

        let view = store.latest_snapshot(&uri).unwrap();
        assert!(store.get(&uri).unwrap().tree().is_none());
        let placeholder = view.slot.snapshot.unwrap();
        assert!(placeholder.tree.is_none());
        assert!(
            placeholder.parsed_version < view.content_version,
            "a reader must see that a parse is still to come"
        );
    }

    mod snapshot_cell {
        use super::super::*;
        use crate::document::snapshot::{CLOSED_INCARNATION, ParseSnapshot};
        use std::sync::Arc;

        fn snap_for(store: &DocumentStore, uri: &Url, parsed_version: u64) -> ParseSnapshot {
            let doc = store.get(uri).expect("registered");
            ParseSnapshot {
                text: doc.text_arc(),
                tree: None,
                language: Some("rust".to_string()),
                parsed_version,
                incarnation: doc.incarnation(),
                injection_regions: None,
                regions: None,
                layer_trees: std::sync::Arc::new(std::sync::OnceLock::new()),
            }
        }

        fn publish(store: &DocumentStore, uri: &Url, snapshot: ParseSnapshot) -> bool {
            store
                .get(uri)
                .map(|doc| doc.publish_snapshot(&Arc::new(snapshot)))
                .unwrap_or(false)
        }

        /// A give-up publish releases parked first-parse waiters at
        /// bootstrap (tree-less, current version) but is a strict no-op once
        /// any snapshot exists — it must never downgrade one.
        #[test]
        fn giveup_publish_fills_bootstrap_only() {
            let store = DocumentStore::new();
            let uri = Url::parse("file:///giveup.rs").unwrap();
            let incarnation = store.insert(uri.clone(), "a".into(), Some("rust".into()), None);

            store.publish_giveup_snapshot(&uri, incarnation);
            let view = store.latest_snapshot(&uri).unwrap();
            let snapshot = view.slot.snapshot.expect("give-up publishes at bootstrap");
            assert!(snapshot.tree.is_none());
            assert_eq!(snapshot.parsed_version, view.content_version);

            // A newer input version does NOT re-open the give-up: a snapshot
            // exists, so no first-parse waiter is parked.
            store.update_document(uri.clone(), "ab".into(), None);
            store.publish_giveup_snapshot(&uri, incarnation);
            let view = store.latest_snapshot(&uri).unwrap();
            assert_eq!(
                view.slot.snapshot.unwrap().parsed_version,
                0,
                "give-up is a no-op once any snapshot exists"
            );
        }

        fn held_after_treeless_parse(
            store: &DocumentStore,
            uri: &Url,
            incarnation: u64,
            parsed_version: u64,
        ) -> (Arc<ParseSnapshot>, u64) {
            store.publish_treeless_parse(uri, incarnation, parsed_version);
            let view = store.latest_snapshot(uri).unwrap();
            (view.slot.snapshot.unwrap(), view.content_version)
        }

        #[test]
        fn a_reparse_without_a_tree_replaces_the_reload_placeholder() {
            let store = DocumentStore::new();
            let uri = Url::parse("file:///reload-no-tree.rs").unwrap();
            let incarnation = store.insert(uri.clone(), "a".into(), Some("rust".into()), None);
            store.invalidate_all_parses();
            let live = store.get(&uri).unwrap().content_version();

            let (held, content_version) =
                held_after_treeless_parse(&store, &uri, incarnation, live);

            assert!(held.tree.is_none());
            assert_eq!(held.parsed_version, content_version);
        }

        /// The edit or the second reload schedules a parse of its own, so
        /// readers must keep waiting for that one.
        #[test]
        fn an_overtaken_parse_without_a_tree_keeps_readers_waiting() {
            for second_reload in [false, true] {
                let store = DocumentStore::new();
                let uri = Url::parse("file:///reload-overtaken.rs").unwrap();
                let incarnation = store.insert(uri.clone(), "a".into(), Some("rust".into()), None);
                store.invalidate_all_parses();
                let overtaken = store.get(&uri).unwrap().content_version();
                if second_reload {
                    store.invalidate_all_parses();
                } else {
                    store.update_document(uri.clone(), "ab".into(), None);
                }
                let before = store.latest_snapshot(&uri).unwrap().slot.snapshot.unwrap();

                let (held, content_version) =
                    held_after_treeless_parse(&store, &uri, incarnation, overtaken);

                assert!(
                    Arc::ptr_eq(&held, &before) && held.parsed_version < content_version,
                    "second_reload={second_reload}"
                );
            }
        }

        #[test]
        fn a_parse_without_a_tree_keeps_an_older_tree() {
            let store = DocumentStore::new();
            let uri = Url::parse("file:///timed-out.rs").unwrap();
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&tree_sitter_rust::LANGUAGE.into())
                .unwrap();
            let incarnation = store.insert(
                uri.clone(),
                "fn a() {}".into(),
                Some("rust".into()),
                parser.parse("fn a() {}", None),
            );
            store.update_document(uri.clone(), "fn ab() {}".into(), None);
            let live = store.get(&uri).unwrap().content_version();

            let (held, _) = held_after_treeless_parse(&store, &uri, incarnation, live);

            assert!(held.tree.is_some());
        }

        #[test]
        fn stale_giveup_does_not_publish_into_reopened_lifetime() {
            let store = DocumentStore::new();
            let uri = Url::parse("file:///stale-giveup.rs").unwrap();
            let old_incarnation =
                store.insert(uri.clone(), "old".into(), Some("rust".into()), None);
            store.remove(&uri);
            let new_incarnation =
                store.insert(uri.clone(), "new".into(), Some("rust".into()), None);
            assert_ne!(new_incarnation, old_incarnation);

            store.publish_giveup_snapshot(&uri, old_incarnation);
            store.publish_treeless_parse(&uri, old_incarnation, 0);

            let view = store.latest_snapshot(&uri).unwrap();
            assert_eq!(view.slot.current_incarnation, new_incarnation);
            assert_eq!(view.content_version, 0);
            assert!(
                view.slot.snapshot.is_none(),
                "an old task must not release the reopened lifetime's bootstrap waiters"
            );
        }

        /// A reopen constructs a fresh cell at `snapshot: None`, which clears
        /// the prior lifetime's version floor: the first post-reopen publish
        /// (version 0) must land even though the prior lifetime reached 5.
        #[test]
        fn reopen_resets_the_version_floor() {
            let store = DocumentStore::new();
            let uri = Url::parse("file:///floor.rs").unwrap();
            store.insert(uri.clone(), "a".into(), Some("rust".into()), None);
            assert!(publish(&store, &uri, snap_for(&store, &uri, 5)));

            let stale = snap_for(&store, &uri, 6); // prior-lifetime straggler
            store.remove(&uri);
            store.insert(uri.clone(), "b".into(), Some("rust".into()), None);

            assert!(
                !publish(&store, &uri, stale),
                "a prior-lifetime publish must fail the incarnation clause"
            );
            assert!(
                publish(&store, &uri, snap_for(&store, &uri, 0)),
                "the new lifetime's bootstrap publish must land at version 0"
            );
        }

        /// `remove` installs the closed sentinel on the detached cell: a
        /// parked first-parse waiter wakes and unambiguously observes the
        /// closed state instead of stalling or being resurrected.
        #[tokio::test]
        async fn remove_wakes_waiters_with_the_closed_sentinel() {
            let store = DocumentStore::new();
            let uri = Url::parse("file:///close.rs").unwrap();
            store.insert(uri.clone(), "a".into(), Some("rust".into()), None);

            let mut receiver = store.subscribe_snapshots(&uri).expect("live");
            store.remove(&uri);

            tokio::time::timeout(std::time::Duration::from_secs(1), receiver.changed())
                .await
                .expect("close must wake the waiter")
                .expect("sender alive via the removed document");
            let slot = receiver.borrow().clone();
            assert_eq!(slot.current_incarnation, CLOSED_INCARNATION);
            assert!(slot.snapshot.is_none());
        }

        /// The single-lookup read validates the snapshot against the live
        /// incarnation: after close+reopen, a reader must not be handed the
        /// prior lifetime's snapshot.
        #[test]
        fn latest_snapshot_discards_cross_lifetime_leftovers() {
            let store = DocumentStore::new();
            let uri = Url::parse("file:///xlife.rs").unwrap();
            store.insert(uri.clone(), "a".into(), Some("rust".into()), None);
            assert!(publish(&store, &uri, snap_for(&store, &uri, 0)));
            assert!(
                store
                    .latest_snapshot(&uri)
                    .expect("registered")
                    .slot
                    .snapshot
                    .is_some()
            );

            store.remove(&uri);
            assert!(store.latest_snapshot(&uri).is_none(), "closed → None");

            store.insert(uri.clone(), "b".into(), Some("rust".into()), None);
            let view = store.latest_snapshot(&uri).expect("reopened");
            assert!(
                view.slot.snapshot.is_none(),
                "the reopened lifetime has no snapshot yet"
            );
            assert_eq!(view.content_version, 0);
        }
    }
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn if_current_acts_only_on_the_expected_text() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///current.rs").unwrap();
        store.insert(uri.clone(), "x".to_string(), None, None);
        let (incarnation, version) = {
            let doc = store.get(&uri).unwrap();
            (doc.incarnation(), doc.content_version())
        };
        let act = || store.if_current(&uri, incarnation, version, || "acted");
        assert_eq!(act(), Some("acted"));

        store.apply_edit(&uri, "xy".to_string(), &[], || ());
        assert_eq!(act(), None, "edited");
        store.remove(&uri);
        assert_eq!(act(), None, "closed");
        store.insert(uri.clone(), "x".to_string(), None, None);
        assert_eq!(store.get(&uri).unwrap().content_version(), version);
        assert_eq!(act(), None, "another lifetime with the same version");
    }

    #[test]
    fn insert_stamps_a_fresh_nonzero_incarnation() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///gen.rs").unwrap();
        store.insert(uri.clone(), "x".to_string(), Some("rust".to_string()), None);
        let incarnation = store.get(&uri).unwrap().incarnation();
        assert_ne!(
            incarnation, 0,
            "a store-owned document must carry a nonzero incarnation (0 is the \
             outside-the-store sentinel)"
        );
    }

    #[test]
    fn reopen_draws_a_fresh_incarnation() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///gen.rs").unwrap();
        store.insert(uri.clone(), "x".to_string(), Some("rust".to_string()), None);
        let first = store.get(&uri).unwrap().incarnation();

        store.remove(&uri);
        store.insert(uri.clone(), "x".to_string(), Some("rust".to_string()), None);
        let second = store.get(&uri).unwrap().incarnation();

        assert_ne!(
            first, second,
            "a close-then-reopen must draw a fresh incarnation so a consumer can \
             detect the reopen"
        );
    }

    #[test]
    fn edit_preserves_the_incarnation() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///gen.rs").unwrap();
        store.insert(uri.clone(), "x".to_string(), Some("rust".to_string()), None);
        let before = store.get(&uri).unwrap().incarnation();

        // An edit is the same lifetime — the incarnation must not move.
        store.apply_edit(&uri, "xy".to_string(), &[], || ());
        let after = store.get(&uri).unwrap().incarnation();

        assert_eq!(
            before, after,
            "an edit stays within one lifetime and must preserve the incarnation"
        );
    }

    fn watermark_of(store: &DocumentStore, uri: &Url) -> Option<u64> {
        store.watermarks.get(uri).map(|s| s.borrow().ticket)
    }

    /// Register a document so its watermark entry is seeded (mirrors a didOpen).
    fn seed_document(store: &DocumentStore, uri: &Url) {
        store.insert(uri.clone(), "x".to_string(), Some("rust".to_string()), None);
    }

    #[test]
    fn insert_seeds_a_watermark_entry_at_zero() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///wm.rs").unwrap();
        assert_eq!(
            watermark_of(&store, &uri),
            None,
            "no entry before registration"
        );

        seed_document(&store, &uri);
        assert_eq!(
            watermark_of(&store, &uri),
            Some(0),
            "registering the document seeds a watermark at 0"
        );
    }

    #[test]
    fn update_document_seeds_a_watermark_entry_when_it_inserts() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///wm.rs").unwrap();
        // `update_document` (a reader on-demand fallback) inserts on its vacant
        // branch; the watermark invariant must hold for the resulting document.
        store.update_document(uri.clone(), "x".to_string(), None);
        assert_eq!(
            watermark_of(&store, &uri),
            Some(0),
            "a document created via update_document must still get a watermark entry"
        );
    }

    #[test]
    fn advance_watermark_publishes_the_ticket() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///wm.rs").unwrap();
        seed_document(&store, &uri);

        store.advance_watermark(&uri, 7);
        assert_eq!(
            watermark_of(&store, &uri),
            Some(7),
            "publish records the ticket"
        );
    }

    #[test]
    fn advance_watermark_is_monotonic() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///wm.rs").unwrap();
        seed_document(&store, &uri);
        store.advance_watermark(&uri, 5);
        // An out-of-order resolution for an earlier ticket must not regress it.
        store.advance_watermark(&uri, 3);
        assert_eq!(
            watermark_of(&store, &uri),
            Some(5),
            "a later-but-lower publish must not regress the watermark"
        );

        store.advance_watermark(&uri, 8);
        assert_eq!(
            watermark_of(&store, &uri),
            Some(8),
            "a higher ticket advances it"
        );
    }

    #[test]
    fn advance_watermark_does_not_resurrect_a_closed_document() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///wm.rs").unwrap();
        seed_document(&store, &uri);
        store.advance_watermark(&uri, 2);

        // didClose drops the entry; a straggler parse for a now-stale ticket then
        // resolves and tries to publish. Being non-inserting, it must NOT recreate
        // a ghost watermark for the closed URI.
        store.remove(&uri);
        store.advance_watermark(&uri, 3);
        assert_eq!(
            watermark_of(&store, &uri),
            None,
            "a publish after close must not resurrect a watermark entry"
        );
    }

    #[test]
    fn advance_watermark_for_incarnation_advances_within_the_same_lifetime() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///wm.rs").unwrap();
        seed_document(&store, &uri);
        let incarnation = store.get(&uri).unwrap().incarnation();

        store.advance_watermark_for_incarnation(&uri, 5, incarnation);
        assert_eq!(
            watermark_of(&store, &uri),
            Some(5),
            "a parse from the current lifetime advances the watermark"
        );
    }

    #[test]
    fn advance_watermark_for_incarnation_skips_a_prior_lifetime() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///wm.rs").unwrap();
        seed_document(&store, &uri);
        let stale_incarnation = store.get(&uri).unwrap().incarnation();

        // Close + reopen: the watermark is dropped and re-seeded at 0 for the new
        // lifetime. A straggler parse from the prior lifetime then resolves with
        // its old ticket; it must NOT advance the reopened document's watermark
        // (which would prematurely release a new-lifetime reader).
        store.remove(&uri);
        seed_document(&store, &uri);

        store.advance_watermark_for_incarnation(&uri, 9, stale_incarnation);
        assert_eq!(
            watermark_of(&store, &uri),
            Some(0),
            "a prior lifetime's parse must not advance the reopened watermark"
        );

        // The reopen's own parse (current incarnation) does advance it.
        let fresh_incarnation = store.get(&uri).unwrap().incarnation();
        store.advance_watermark_for_incarnation(&uri, 1, fresh_incarnation);
        assert_eq!(
            watermark_of(&store, &uri),
            Some(1),
            "the reopened lifetime's own parse advances its watermark"
        );
    }

    #[test]
    fn apply_edit_preserves_the_watermark_ticket() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///wm.rs").unwrap();
        seed_document(&store, &uri);
        let incarnation = store.get(&uri).unwrap().incarnation();
        store.advance_watermark_for_incarnation(&uri, 7, incarnation);
        assert_eq!(watermark_of(&store, &uri), Some(7));

        // An edit is the same lifetime and must leave the live ticket untouched
        // (a reset to 0 would forget that ticket 7 is parsed).
        store.apply_edit(&uri, "xy".to_string(), &[], || ());
        assert_eq!(
            watermark_of(&store, &uri),
            Some(7),
            "an edit (same incarnation) must not reset the live watermark ticket"
        );
    }

    #[test]
    fn remove_drops_the_watermark_entry() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///wm.rs").unwrap();
        seed_document(&store, &uri);
        store.advance_watermark(&uri, 4);
        assert_eq!(watermark_of(&store, &uri), Some(4));

        store.remove(&uri);
        assert_eq!(
            watermark_of(&store, &uri),
            None,
            "closing the document drops its watermark so a reopen starts fresh"
        );
    }

    #[test]
    fn test_concurrent_update_and_get_no_deadlock() {
        // This test verifies that concurrent update_document and get operations
        // do not cause deadlock. The test uses a timeout to detect deadlock.
        let store = Arc::new(DocumentStore::new());
        let uri = Url::parse("file:///test.rs").unwrap();

        // Insert initial document
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let initial_text = "fn main() {}".to_string();
        let tree = parser.parse(&initial_text, None).unwrap();
        store.insert(
            uri.clone(),
            initial_text,
            Some("rust".to_string()),
            Some(tree),
        );

        let num_threads = 10;
        let iterations_per_thread = 100;
        let mut handles = vec![];

        // Spawn writer threads
        for i in 0..num_threads {
            let store_clone = store.clone();
            let uri_clone = uri.clone();
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&tree_sitter_rust::LANGUAGE.into())
                .unwrap();

            let handle = thread::spawn(move || {
                for j in 0..iterations_per_thread {
                    let text =
                        format!("fn main() {{ let x = {}; }}", i * iterations_per_thread + j);
                    let tree = parser.parse(&text, None).unwrap();
                    store_clone.update_document(uri_clone.clone(), text, Some(tree));
                }
            });
            handles.push(handle);
        }

        // Spawn reader threads
        for _ in 0..num_threads {
            let store_clone = store.clone();
            let uri_clone = uri.clone();

            let handle = thread::spawn(move || {
                for _ in 0..iterations_per_thread {
                    // get() returns a Ref which holds a read lock
                    if let Some(doc) = store_clone.get(&uri_clone) {
                        // Access the document while holding the lock
                        let _ = doc.text();
                        let _ = doc.tree();
                    }
                }
            });
            handles.push(handle);
        }

        // Wait for all threads with timeout (5 seconds)
        // If deadlock occurs, this will hang and the test will fail
        let timeout = Duration::from_secs(5);
        let start = std::time::Instant::now();

        for handle in handles {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                panic!("Test timed out - possible deadlock detected");
            }

            // Use a channel to implement join with timeout
            let (tx, rx) = std::sync::mpsc::channel();
            let join_handle = thread::spawn(move || {
                let result = handle.join();
                let _ = tx.send(result);
            });

            match rx.recv_timeout(remaining) {
                Ok(Ok(())) => {}
                Ok(Err(_)) => panic!("Thread panicked"),
                Err(_) => panic!("Test timed out - possible deadlock detected"),
            }

            // Clean up the join wrapper thread
            let _ = join_handle.join();
        }

        // If we get here, no deadlock occurred
        // Verify final state is consistent
        let doc = store.get(&uri).expect("Document should exist");
        assert!(!doc.text().is_empty());
    }

    #[test]
    fn test_add_and_get_document() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///test.txt").unwrap();
        let text = "hello world".to_string();

        store.insert(uri.clone(), text.clone(), None, None);
        let doc = store.get(&uri).unwrap();
        assert_eq!(doc.text(), &text);
    }

    #[test]
    fn test_update_document_preserves_language() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///test.rs").unwrap();
        let text1 = "fn main() {}".to_string();
        let text2 = "fn main() { println!(\"hello\"); }".to_string();

        // Create a fake tree for testing
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(&text1, None).unwrap();

        store.insert(uri.clone(), text1, Some("rust".to_string()), Some(tree));

        // Update text
        store.update_document(uri.clone(), text2.clone(), None);

        // Language info should be preserved
        let doc = store.get(&uri).unwrap();
        assert_eq!(doc.text(), text2);
        assert_eq!(doc.language_id(), Some("rust"));
    }

    #[test]
    fn test_side_effect_lock_is_stable_per_uri_and_cleared_on_remove() {
        let store = DocumentStore::new();
        let uri_a = Url::parse("file:///a.rs").unwrap();
        let uri_b = Url::parse("file:///b.rs").unwrap();

        // Same URI yields the same lock instance, so concurrent didChange
        // handlers for one document serialize on a shared mutex.
        let a1 = store.side_effect_lock(&uri_a);
        let a2 = store.side_effect_lock(&uri_a);
        assert!(
            Arc::ptr_eq(&a1, &a2),
            "same URI must share one side effect lock"
        );

        // Different URIs get distinct locks so unrelated documents stay parallel.
        let b1 = store.side_effect_lock(&uri_b);
        assert!(
            !Arc::ptr_eq(&a1, &b1),
            "different URIs must not share a side effect lock"
        );

        // Removing the document drops its lock entry; a later side_effect_lock call
        // mints a fresh, distinct lock (open/close cycles don't reuse a stale
        // mutex). Compare pointer identity directly — `a1` is kept alive so the
        // check doesn't depend on incidental Arc clone counts.
        store.remove(&uri_a);
        let a3 = store.side_effect_lock(&uri_a);
        assert!(
            !Arc::ptr_eq(&a1, &a3),
            "lock after remove must be a fresh instance, not the cleared one"
        );

        // remove_side_effect_lock drops the entry on the document-missing path, so the
        // next lock for the same URI is again a fresh instance.
        store.remove_side_effect_lock(&uri_a);
        let a4 = store.side_effect_lock(&uri_a);
        assert!(
            !Arc::ptr_eq(&a3, &a4),
            "lock after remove_side_effect_lock must be a fresh instance"
        );
    }

    #[test]
    fn test_document_layer_preservation() {
        let store = DocumentStore::new();
        let uri = Url::parse("file:///test.rs").unwrap();
        let text = "let x = 1;".to_string();

        // Create document with tree
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(&text, None).unwrap();

        store.insert(
            uri.clone(),
            text.clone(),
            Some("rust".to_string()),
            Some(tree.clone()),
        );

        // Update with new tree
        let new_text = "let x = 2;".to_string();
        let new_tree = parser.parse(&new_text, Some(&tree)).unwrap();
        store.update_document(uri.clone(), new_text.clone(), Some(new_tree));

        let doc = store.get(&uri).unwrap();
        assert_eq!(doc.text(), new_text);
        assert!(doc.tree().is_some());
    }
}
