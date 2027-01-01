//! Document tracking for downstream language servers.
//!
//! This module provides the DocumentTracker which manages virtual document state
//! for downstream language servers. It tracks:
//! - Document versions (for didChange notifications)
//! - Host-to-virtual mappings (for didClose propagation)
//! - Opened state (for LSP spec compliance - ls-bridge-message-ordering)

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use dashmap::{DashMap, DashSet};
use tokio::sync::Mutex;

use crate::error::LockResultExt;

use url::Url;

use super::ConnectionKey;
use crate::lsp::bridge::RequestText;
use crate::lsp::bridge::protocol::{DID_OPEN_VERSION, PreparedMap, VirtualDocumentUri};

#[derive(Default)]
struct VirtualUriProvenance {
    /// Each with the last version it had when it was closed.
    issued: DashMap<String, i32>,
    scratch: DashSet<String>,
    queued: DashSet<String>,
    reservations: DashSet<String>,
    admitted: AtomicUsize,
}

/// Retire a healthy producer before exact URI provenance can grow with an
/// editor session forever. Replacement purges both this history and the
/// downstream process index that could still return its closed documents.
pub(super) const MAX_VIRTUAL_URI_PROVENANCE_PER_GENERATION: usize = 65_536;

impl VirtualUriProvenance {
    fn contains(&self, uri: &str) -> bool {
        self.issued.contains_key(uri) || self.scratch.contains(uri) || self.queued.contains(uri)
    }

    fn insert_issued(&self, uri: String) {
        if VirtualDocumentUri::canonical_uri_for_scratch(&uri).is_some() {
            self.scratch.insert(uri);
        } else {
            self.issued.entry(uri).or_insert(DID_OPEN_VERSION);
        }
    }

    fn reserve(&self, uri: &str) -> bool {
        if self.issued.contains_key(uri) || self.scratch.contains(uri) {
            return true;
        }
        if self.reservations.insert(uri.to_string()) {
            let previous = self.admitted.fetch_add(1, Ordering::AcqRel);
            if previous >= MAX_VIRTUAL_URI_PROVENANCE_PER_GENERATION {
                self.admitted.fetch_sub(1, Ordering::AcqRel);
                self.reservations.remove(uri);
                return false;
            }
        }
        true
    }

    fn release_reservation(&self, uri: &str) {
        if self.reservations.remove(uri).is_some() {
            self.admitted.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn confirm(&self, uri: String) {
        self.insert_issued(uri.clone());
        self.reservations.remove(&uri);
    }

    #[cfg(test)]
    fn remove_issued(&self, uri: &str) {
        if self.issued.remove(uri).is_some() {
            self.admitted.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

pub(crate) struct VirtualUriObserver {
    provenance: Arc<VirtualUriProvenance>,
    explicit_uris: std::sync::Mutex<HashSet<String>>,
}

impl VirtualUriObserver {
    pub(crate) fn insert(&self, uri: String) {
        self.explicit_uris
            .lock()
            .recover_poison("VirtualUriObserver::explicit_uris")
            .insert(uri);
    }

    pub(crate) fn contains(&self, uri: &str) -> bool {
        if self
            .explicit_uris
            .lock()
            .recover_poison("VirtualUriObserver::explicit_uris")
            .contains(uri)
        {
            return true;
        }
        self.provenance.contains(uri)
    }
}

/// Text sent downstream for a virtual document: the virtual text itself, or
/// the text a peer prepared from it (`kakehashi/virtualDocument/prepare`)
/// with the map back to it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SentText<'a> {
    pub(crate) text: &'a str,
    pub(crate) map: Option<&'a Arc<PreparedMap>>,
}

impl<'a> SentText<'a> {
    /// The virtual text this is, or was prepared from.
    pub(super) fn virtual_text(&self) -> &'a str {
        self.map.map_or(self.text, |map| map.virtual_text())
    }
}

impl<'a> From<&'a str> for SentText<'a> {
    fn from(text: &'a str) -> Self {
        Self { text, map: None }
    }
}

impl<'a> From<&'a String> for SentText<'a> {
    fn from(text: &'a String) -> Self {
        text.as_str().into()
    }
}

/// A text a connection is about to be sent: the version it goes out under,
/// and its fingerprint (hashed once, by the guard that decided to send it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContentChange {
    version: i32,
    /// [`content_fingerprint`] of the text: built only here, from the text
    /// it is recorded with, so the #422 guard compares like with like.
    fingerprint: u64,
}

impl ContentChange {
    /// The version the text goes out under.
    pub(crate) fn version(self) -> i32 {
        self.version
    }

    /// The didOpen of `text`, sent under `version`.
    pub(crate) fn opening(text: &str, version: i32) -> Self {
        Self {
            version,
            fingerprint: content_fingerprint(text),
        }
    }
}

/// What a connection holds for a virtual document: the text it was last
/// sent, and how that text maps back to the virtual document.
#[derive(Debug, Clone)]
pub(crate) struct HeldText {
    /// [`content_fingerprint`] of the text.
    pub(crate) fingerprint: u64,
    /// The prepared map the text was sent with; `None` for a virtual text
    /// sent as is. Replaced, without a new generation, when the same text is
    /// later sent (or held) with another map: the server's coordinates are
    /// the same, and the new map is the one describing the current host.
    pub(crate) map: Option<Arc<PreparedMap>>,
    /// Changes whenever the text does: anything the server computed (a push,
    /// an inbound edit) is in the coordinates of the generation it held.
    pub(crate) generation: u64,
    /// The document version the text was sent under, which a server's push
    /// may name.
    pub(crate) version: i32,
    /// The watermark at which the same text, held prepared, was held as is
    /// again (a peer answering `null` gives a prepared text identical to
    /// the one as is, then the pair loses its peer); 0 if never. The
    /// coordinates are the same, so pushes still place, but an inbound edit
    /// read before is not placed as is, where the refusal of edits through
    /// a prepared document would not see it.
    pub(crate) as_is_since: u64,
    /// A push was read while the connection held this text (see
    /// `DocumentTracker::observe`): once another text replaces it, it is
    /// kept as that one's `pushed_text`.
    pub(crate) push_read: bool,
    /// The newest earlier text of the document a push was read under, kept
    /// past every text sent since. A server that publishes only what changed
    /// may never replace that push, which goes on placing through this.
    pub(crate) pushed_text: Option<PushedText>,
}

/// A text a connection held for a document before the one it holds now, as
/// a push read under it places: its [`HeldText::generation`], and the map it
/// was last held with (`None`: as is).
#[derive(Debug, Clone)]
pub(crate) struct PushedText {
    pub(crate) generation: u64,
    pub(crate) map: Option<Arc<PreparedMap>>,
}

/// Put `previous` back as what `connection_key` holds for `uri_string`
/// (`None`: nothing).
fn take_back_locked(
    fingerprints: &mut HashMap<ConnectionKey, HashMap<String, HeldText>>,
    uri_string: String,
    connection_key: &ConnectionKey,
    previous: Option<HeldText>,
) {
    let Some(docs) = fingerprints.get_mut(connection_key) else {
        return;
    };
    match previous {
        Some(previous) => docs.insert(uri_string, previous),
        None => docs.remove(&uri_string),
    };
}

/// Whether a connection whose coordinates present as `presentation` holds
/// exactly the text a request built on `request_map` describes: the prepared
/// text under that map, or — for a request built as is — a text held as is,
/// as on every unprepared path (an edit's didChange is ordered ahead of the
/// request), but not a prepared one, which stays until the lifecycle pass
/// replaces it.
pub(super) fn holds_request_text(
    presentation: super::Presentation,
    request_map: Option<&PreparedMap>,
) -> bool {
    match presentation {
        // Alike in coordinates is enough: a reply computed on the held
        // text reads the same through the request's map. (A revoked held
        // map presents as unavailable; a revoked request map is refused
        // before it gets here.)
        super::Presentation::Prepared(held) => {
            request_map.is_some_and(|map| PreparedMap::same_coordinates(Some(map), Some(&held)))
        }
        // Unreachable with a map today (a request with one asks the rule
        // with its region prepared, which never answers as is), kept so the
        // answer does not rest on how the caller builds the region.
        super::Presentation::AsIs => request_map.is_none(),
        super::Presentation::Unavailable => false,
    }
}

/// A request counted as waiting on `DocumentTracker::held_changed`.
pub(super) struct HeldWaiter<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for HeldWaiter<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Hash of a virtual document's extracted content, used to skip re-sending an
/// unchanged `didChange` (#422) and to tell whether a server was last sent a given
/// text. Mirrors the host path's fingerprint (`text_document/host.rs`).
///
/// A 64-bit hash collision (two *different* contents hashing equal — astronomically
/// unlikely for `DefaultHasher`) would make a genuinely changed region look unchanged
/// and skip its re-sync: the downstream then analyzes stale content until a *later*
/// edit happens to hash differently, and if no further edit occurs it stays stale.
/// It would also let a server's edit computed for the one content be placed in the
/// other ([`SentContent::is_text`]). This is the standard fingerprint-guard tradeoff,
/// accepted for the collision odds.
pub(in crate::lsp::bridge) fn content_fingerprint(content: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

/// What [`DocumentTracker::last_sent`] answers: the version and the text of one
/// send, taken from one [`HeldText`], so that a reader never pairs a version
/// with the text of another send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SentContent {
    fingerprint: u64,
    map: Option<Arc<PreparedMap>>,
    version: i32,
    generation: u64,
}

impl From<&HeldText> for SentContent {
    fn from(held: &HeldText) -> Self {
        Self {
            fingerprint: held.fingerprint,
            map: held.map.clone(),
            version: held.version,
            generation: held.generation,
        }
    }
}

impl SentContent {
    /// The version the content was sent with.
    pub(crate) fn version(&self) -> i32 {
        self.version
    }

    /// If so, it is the only text the process has had for the document, because a
    /// document that is opened again goes on counting. The reverse does not hold:
    /// a change that could not be queued has used up a version, too.
    pub(crate) fn is_the_first(&self) -> bool {
        self.version == DID_OPEN_VERSION
    }

    /// Whether the text was held when [`DocumentTracker::sync_sequence`]
    /// stood at `sequence`.
    pub(crate) fn recorded_by(&self, sequence: u64) -> bool {
        self.generation <= sequence
    }

    /// Whether the text sent stands for exactly the virtual text `content`: it
    /// was sent as is (up to a collision of [`content_fingerprint`]), or it was
    /// prepared from it. The fingerprint of a prepared text is that of what
    /// went out, which says nothing about the virtual text behind it.
    pub(crate) fn is_text(&self, content: &str) -> bool {
        match &self.map {
            None => self.fingerprint == content_fingerprint(content),
            Some(map) => map.virtual_text() == content,
        }
    }

    /// The text a didSave of the virtual text `content` following this send
    /// carries, if it asks for one: `content` sent as is, or the prepared
    /// text sent for it, since a didSave's text describes what was sent.
    /// `None` unless [`Self::is_text`], and for a prepared text of an answer
    /// its peer revoked since.
    pub(crate) fn saved_text<'a>(&'a self, content: &'a str) -> Option<&'a str> {
        if !self.is_text(content) {
            return None;
        }
        match &self.map {
            None => Some(content),
            Some(map) => (!map.revoked()).then(|| map.prepared_text()),
        }
    }

    /// Whether a peer prepared the text sent.
    pub(super) fn is_prepared(&self) -> bool {
        self.map.is_some()
    }

    /// [`Self::is_text`] for a virtual text whose fingerprint is known.
    pub(super) fn is_request_text(&self, text: &RequestText) -> bool {
        !self.is_prepared() && self.fingerprint == text.fingerprint()
    }
}

/// Represents an opened virtual document for tracking.
///
/// Used for didClose propagation when host document closes.
/// Each OpenedVirtualDoc represents a virtual document that was opened
/// via didOpen on a downstream language server.
#[derive(Debug, Clone)]
pub(crate) struct OpenedVirtualDoc {
    /// The virtual document URI (contains language and region_id)
    pub(crate) virtual_uri: VirtualDocumentUri,
    /// The connection `(server_name, root)` this document was opened on.
    ///
    /// Used for reverse lookup when routing didClose notifications. Multiple
    /// languages may map to the same server (e.g., ts and tsx -> tsgo), and the
    /// same server may back several connections (one per workspace root, #382).
    pub(crate) connection_key: ConnectionKey,
    /// Tracker generation for this connection key when didOpen was claimed.
    pub(crate) connection_generation: u64,
}

/// Per-connection virtual document state: versions (for `didChange`),
/// host→virtual mappings (for `didClose` propagation), and opened state
/// (for LSP spec compliance, ls-bridge-message-ordering).
///
/// Keyed by [`ConnectionKey`] (not language) so related languages can share one
/// process (e.g. ts/tsx → tsgo) while the same server under different workspace
/// roots stays separate (#382); the URI itself still uses `injection_language`
/// for the file extension. The two `Mutex`es are acquired independently —
/// never held simultaneously — and `opened_documents` is a `DashMap` whose
/// internal sharding lets reads contend per-shard instead of on one global lock.
pub(crate) struct DocumentTracker {
    /// Map of connection key -> (virtual document URI -> version).
    ///
    /// Keyed by connection (not language) to enable process sharing while
    /// keeping per-root connections distinct.
    document_versions: Mutex<HashMap<ConnectionKey, HashMap<String, i32>>>,
    /// Map of connection key → (virtual document URI → fingerprint of the content
    /// last sent to that connection, with the version it was sent with and stamped
    /// with the [`Self::sync_sequence`] value of that send so
    /// [`Self::downstream_holds`] can tell whether it preceded a request).
    /// [`Self::last_sent`] reads it to check server-initiated edits, and to tell
    /// whether the server holds the text a request was made for. It also
    /// lets the virt sync skip re-sending `didChange`
    /// when a host edit didn't change a region's extracted content (mirrors the
    /// host path's fingerprint guard in `text_document/host.rs`), so a position-only
    /// edit doesn't re-analyze every region and flicker (#422). An entry stands
    /// only for a content sync that was **enqueued** — seeded by the initial
    /// `didOpen` (`LanguageServerPool::ensure_document_opened`, taken back with
    /// its claim if it does not go out) and updated on each `didChange`
    /// (`record_and_queue`, taken back unless queued) — keeping "fingerprint set
    /// ⟺ content sent" so the gate is never bumped without a corresponding sync
    /// (a dropped send leaves the old fingerprint, and the next edit or request
    /// re-syncs).
    ///
    /// A `std::sync::Mutex` (not tokio's): only ever held for a brief synchronous map
    /// op, never across an `.await`, so the async mutex's overhead is unwanted (mirrors
    /// `DiagnosticAggregator::last_published`). Poisoning is recovered via
    /// `LockResultExt::recover_poison`.
    ///
    /// The entry is also the record of what the connection holds (see
    /// [`HeldText`]), written by the paths that send the text: before the
    /// send is queued, so whatever the server answers it with finds it, and
    /// taken back if the send is not queued. The one write without a send is
    /// the same text held under another map (only its gaps changed: see
    /// `increment_version_if_content_changed`), which sends nothing new.
    document_fingerprints: std::sync::Mutex<HashMap<ConnectionKey, HashMap<String, HeldText>>>,
    /// Source of [`HeldText::generation`]: the newest generation given out,
    /// published once its record is in (see [`Self::held_through`]).
    held_generations: Arc<AtomicU64>,
    /// Woken once a record is in, or a document closes on a connection: what
    /// a request waiting for its text checks changed (see
    /// [`Self::held_changed`]).
    held_changed: tokio::sync::Notify,
    /// Requests waiting on [`Self::held_changed`]: with none (always with
    /// experimental features off), a change wakes nobody.
    held_waiters: std::sync::atomic::AtomicUsize,
    /// Some connection was ever sent a prepared text: until then every held
    /// text is a virtual text as is, which lets paths skip looking up what a
    /// connection holds. Set as a prepared text is recorded, before its send
    /// is queued, and not undone by a take-back: it only ever makes the
    /// paths look.
    ever_held_prepared: AtomicBool,
    /// The documents each connection was ever sent a prepared text of, kept
    /// past their records (a document closed since): coordinates such a
    /// connection computed may be in a prepared text's, which no record says
    /// any more. Written under `document_fingerprints`'s lock, as a prepared
    /// text is recorded (a take-back keeps it: conservative), read under it
    /// too (that lock first). Kept past a purge of the connection's records
    /// (see `purge_connection`), and dropped only as its host closes (see
    /// [`Self::forget_prepared_history`]), regions closed before it
    /// included. Keyed by virtual URI, with the host URI each belongs to.
    prepared_history: std::sync::Mutex<HashMap<ConnectionKey, HashMap<String, String>>>,
    /// Tracks which virtual documents were opened for each host document.
    ///
    /// Each OpenedVirtualDoc stores its connection key for reverse lookup during didClose.
    host_to_virtual: Mutex<HashMap<Url, Vec<OpenedVirtualDoc>>>,
    /// Tracks documents whose didOpen was confirmed enqueued.
    /// Pre-send ownership lives only in `document_versions` + `open_claims`, so
    /// didChange/request routing cannot observe a document before didOpen.
    /// Reference-counted: multiple connections may open the same virtual URI.
    /// Uses DashMap for concurrent reads via internal sharded locking (ls-bridge-message-ordering).
    opened_documents: DashMap<String, usize>,
    /// Reverse index: virtual URI string → connections that have this doc open.
    ///
    /// Enables O(1) lookup in `get_all_connections_for_virtual_uri()`, replacing the
    /// previous O(N×M) scan over `host_to_virtual`.
    virtual_to_servers: DashMap<String, Vec<ConnectionKey>>,
    /// Every virtual URI whose didOpen reached a connection generation.
    /// Downstream indexes may return a URI after didClose, so provenance must
    /// survive until the producing process is purged.
    /// Exact canonical, scratch, and queued URI provenance for each producer
    /// generation. The Arc lets in-flight requests retain an immutable-generation
    /// lease after the registry entry is purged during producer replacement.
    virtual_uri_provenance: DashMap<(ConnectionKey, u64), Arc<VirtualUriProvenance>>,
    /// Pre-send claims keyed by exact connection. Waiters park until the owner
    /// promotes the claim after enqueue or finishes rollback.
    open_claims: DashMap<(ConnectionKey, String), Arc<tokio::sync::Notify>>,
    /// Advances whenever a dead connection is purged before respawn.
    connection_generations: DashMap<ConnectionKey, u64>,
}

impl DocumentTracker {
    /// Create a new DocumentTracker with empty state.
    ///
    /// All tracking maps start empty. Documents are registered via
    /// `register_opened_document()` after a successful didOpen send.
    pub(crate) fn new() -> Self {
        Self {
            document_versions: Mutex::new(HashMap::new()),
            document_fingerprints: std::sync::Mutex::new(HashMap::new()),
            held_generations: Arc::new(AtomicU64::new(0)),
            held_changed: tokio::sync::Notify::new(),
            held_waiters: std::sync::atomic::AtomicUsize::new(0),
            ever_held_prepared: AtomicBool::new(false),
            prepared_history: std::sync::Mutex::new(HashMap::new()),
            host_to_virtual: Mutex::new(HashMap::new()),
            opened_documents: DashMap::new(),
            virtual_to_servers: DashMap::new(),
            virtual_uri_provenance: DashMap::new(),
            open_claims: DashMap::new(),
            connection_generations: DashMap::new(),
        }
    }

    pub(super) fn connection_generation(&self, connection_key: &ConnectionKey) -> u64 {
        self.connection_generations
            .get(connection_key)
            .map_or(0, |generation| *generation)
    }

    fn provenance_for_generation(
        &self,
        connection_key: &ConnectionKey,
        generation: u64,
    ) -> Arc<VirtualUriProvenance> {
        self.virtual_uri_provenance
            .entry((connection_key.clone(), generation))
            .or_default()
            .clone()
    }

    pub(super) fn virtual_uri_provenance_limit_reached(
        &self,
        connection_key: &ConnectionKey,
    ) -> bool {
        let generation = self.connection_generation(connection_key);
        self.virtual_uri_provenance
            .get(&(connection_key.clone(), generation))
            .is_some_and(|state| {
                state.admitted.load(Ordering::Acquire) >= MAX_VIRTUAL_URI_PROVENANCE_PER_GENERATION
            })
    }

    #[cfg(test)]
    pub(super) fn saturate_virtual_uri_provenance(&self, connection_key: &ConnectionKey) {
        let generation = self.connection_generation(connection_key);
        let provenance = self.provenance_for_generation(connection_key, generation);
        for index in 0..MAX_VIRTUAL_URI_PROVENANCE_PER_GENERATION {
            provenance
                .issued
                .insert(format!("file:///virtual-{index}.lua"), DID_OPEN_VERSION);
        }
        provenance
            .admitted
            .store(MAX_VIRTUAL_URI_PROVENANCE_PER_GENERATION, Ordering::Release);
    }

    #[cfg(test)]
    pub(super) async fn lock_host_to_virtual_for_test(
        &self,
    ) -> tokio::sync::MutexGuard<'_, HashMap<Url, Vec<OpenedVirtualDoc>>> {
        self.host_to_virtual.lock().await
    }

    /// Whether what connections hold is being changed right now.
    #[cfg(test)]
    pub(super) fn held_texts_locked_for_test(&self) -> bool {
        self.document_fingerprints.try_lock().is_err()
    }

    #[cfg(test)]
    pub(super) async fn lock_document_versions_for_test(
        &self,
    ) -> tokio::sync::MutexGuard<'_, HashMap<ConnectionKey, HashMap<String, i32>>> {
        self.document_versions.lock().await
    }

    /// Keep a `didOpen` that is being confirmed from entering the opened index
    /// for as long as the returned guard lives. Its thread blocks meanwhile.
    #[cfg(test)]
    pub(super) fn hold_opened_index_for_test(
        &self,
        virtual_uri: &VirtualDocumentUri,
    ) -> impl Sized + '_ {
        let uri = virtual_uri.to_uri_string();
        self.virtual_to_servers.entry(uri.clone()).or_default();
        self.virtual_to_servers.get(&uri).expect("just inserted")
    }

    /// Check if a virtual document is opened on a downstream server.
    ///
    /// Fast, synchronous check used by request handlers and didChange
    /// forwarding to gate operations on documents not yet known downstream.
    pub(crate) fn is_document_opened(&self, virtual_uri: &VirtualDocumentUri) -> bool {
        self.opened_documents
            .get(&virtual_uri.to_uri_string())
            .is_some_and(|count| *count > 0)
    }

    /// Atomically claim a virtual document URI for opening.
    ///
    /// Returns `true` if this caller won the claim (URI was newly inserted).
    /// Returns `false` if another caller already claimed it or the connection
    /// generation must be recycled before accepting another distinct URI.
    ///
    /// Initializes the document version and a waiter-visible claim, but does not
    /// expose the URI as opened until `mark_open_sent` runs after FIFO enqueue.
    ///
    /// On send failure, call `rollback_open_claim_if()` to roll back.
    pub(super) async fn try_claim_for_open(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> bool {
        let uri_string = virtual_uri.to_uri_string();
        // Step 1: Check-and-initialize version under Mutex (serializes concurrent claims)
        {
            let mut versions = self.document_versions.lock().await;
            // One lookup on the common path (connection already present); clone
            // the key only when inserting it for the first time.
            let docs = match versions.get_mut(connection_key) {
                Some(docs) => docs,
                None => {
                    versions.insert(connection_key.clone(), HashMap::new());
                    versions.get_mut(connection_key).expect("just inserted")
                }
            };
            let claim_key = (connection_key.clone(), uri_string.clone());
            if docs.contains_key(&uri_string) || self.open_claims.contains_key(&claim_key) {
                return false; // Already claimed by another caller
            }
            let generation = self.connection_generation(connection_key);
            let provenance = self.provenance_for_generation(connection_key, generation);
            if !provenance.reserve(&uri_string) {
                return false;
            }
            // An edit the server computed before the document was closed can
            // still arrive. A version used twice would make it look current.
            let version = provenance
                .issued
                .get(&uri_string)
                .map_or(DID_OPEN_VERSION, |closed_at| *closed_at + 1);
            docs.insert(uri_string.clone(), version);
            self.open_claims
                .insert(claim_key, Arc::new(tokio::sync::Notify::new()));
        }

        true
    }

    pub(super) fn open_claim_waiter(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> Option<Arc<tokio::sync::Notify>> {
        self.open_claims
            .get(&(connection_key.clone(), virtual_uri.to_uri_string()))
            .map(|entry| Arc::clone(&entry))
    }

    /// The version of the last `didOpen` or `didChange`, or of the one about to
    /// be sent.
    pub(super) async fn document_version(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> Option<i32> {
        let versions = self.document_versions.lock().await;
        let docs = versions.get(connection_key)?;
        docs.get(&virtual_uri.to_uri_string()).copied()
    }

    /// [`Self::document_version`] for a caller that may not wait: `None`
    /// while another holds the versions, too.
    pub(super) fn try_document_version(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
    ) -> Option<i32> {
        let versions = self.document_versions.try_lock().ok()?;
        versions.get(connection_key)?.get(virtual_uri).copied()
    }

    pub(super) fn is_document_opened_on_connection(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> bool {
        self.virtual_to_servers
            .get(&virtual_uri.to_uri_string())
            .is_some_and(|keys| keys.contains(connection_key))
    }

    /// The connections that have the document open or are opening it.
    pub(super) async fn connections_opening_or_opened(
        &self,
        virtual_uri: &VirtualDocumentUri,
    ) -> Vec<ConnectionKey> {
        let uri = virtual_uri.to_uri_string();
        // `mark_open_sent` moves a connection from the claims to the index under
        // this lock. Without it, one that moves meanwhile is found in neither.
        let _versions = self.document_versions.lock().await;
        let mut connections = self
            .virtual_to_servers
            .get(&uri)
            .map(|keys| keys.clone())
            .unwrap_or_default();
        for claim in self.open_claims.iter() {
            if claim.key().1 == uri && !connections.contains(&claim.key().0) {
                connections.push(claim.key().0.clone());
            }
        }
        connections
    }

    /// Publish exact provenance immediately after didOpen enters the FIFO.
    /// This is synchronous so caller cancellation cannot leave a downstream-open
    /// URI invisible while detached opened-state promotion waits on an async lock.
    pub(super) fn mark_open_queued(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        expected_generation: u64,
        expected_claim: &Arc<tokio::sync::Notify>,
    ) -> bool {
        if self.connection_generation(connection_key) != expected_generation {
            return false;
        }
        let uri = virtual_uri.to_uri_string();
        if !self
            .open_claims
            .get(&(connection_key.clone(), uri.clone()))
            .is_some_and(|claim| Arc::ptr_eq(&claim, expected_claim))
        {
            return false;
        }
        self.provenance_for_generation(connection_key, expected_generation)
            .queued
            .insert(uri);
        true
    }

    /// Promote a pre-send claim only after didOpen is confirmed enqueued.
    pub(super) async fn mark_open_sent(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        expected_generation: u64,
        expected_claim: &Arc<tokio::sync::Notify>,
    ) -> bool {
        let uri_string = virtual_uri.to_uri_string();
        if self.connection_generation(connection_key) != expected_generation {
            return false;
        }
        // Serialize reservation removal with provenance insertion using the
        // same mutex as `try_claim_for_open`, so capacity never has a gap.
        let versions = self.document_versions.lock().await;
        if self.connection_generation(connection_key) != expected_generation {
            return false;
        }
        let Some(claim) = self
            .open_claims
            .get(&(connection_key.clone(), uri_string.clone()))
        else {
            return false;
        };
        if !Arc::ptr_eq(&claim, expected_claim) {
            return false;
        }
        let provenance = self.provenance_for_generation(connection_key, expected_generation);
        // Insert confirmed history before releasing the claim reservation. The
        // versions lock serializes this transfer with claim admission, while
        // the ordering also keeps lock-free capacity readers from seeing a gap.
        provenance.confirm(uri_string.clone());
        drop(claim);
        let Some((_, notify)) = self
            .open_claims
            .remove_if(&(connection_key.clone(), uri_string.clone()), |_, claim| {
                Arc::ptr_eq(claim, expected_claim)
            })
        else {
            return false;
        };
        provenance.queued.remove(&uri_string);
        let mut servers = self
            .virtual_to_servers
            .entry(uri_string.clone())
            .or_default();
        let newly_opened = !servers.contains(connection_key);
        if newly_opened {
            servers.push(connection_key.clone());
        }
        drop(servers);
        if newly_opened {
            *self.opened_documents.entry(uri_string.clone()).or_insert(0) += 1;
        }
        drop(versions);
        notify.notify_waiters();
        true
    }

    /// Test helper: record the host→virtual mapping, opened ref-count, and version.
    ///
    /// The version and opened-state `or_insert(1)`s are safety nets:
    /// `try_claim_for_open` already initialises both. They exist so test
    /// helpers can call this directly without going through the claim path.
    #[cfg(test)]
    pub(super) async fn register_opened_document(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) {
        self.register_pending_document(host_uri, virtual_uri, connection_key)
            .await;
        let claim = self
            .open_claims
            .entry((connection_key.clone(), virtual_uri.to_uri_string()))
            .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
            .clone();
        let generation = self.connection_generation(connection_key);
        assert!(
            self.provenance_for_generation(connection_key, generation)
                .reserve(&virtual_uri.to_uri_string()),
            "test helper must remain within the provenance bound"
        );
        assert!(
            self.mark_open_sent(virtual_uri, connection_key, generation, &claim)
                .await
        );
    }

    /// Register close-cleanup ownership without exposing the document to
    /// didChange/request routing before didOpen reaches the FIFO.
    pub(super) async fn register_pending_document(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) {
        let uri_string = virtual_uri.to_uri_string();
        let connection_generation = self.connection_generation(connection_key);

        // Step 1: Update versions (release lock after block)
        {
            let mut versions = self.document_versions.lock().await;
            // One lookup on the common path; clone the key only on first insert.
            let docs = match versions.get_mut(connection_key) {
                Some(docs) => docs,
                None => {
                    versions.insert(connection_key.clone(), HashMap::new());
                    versions.get_mut(connection_key).expect("just inserted")
                }
            };
            docs.entry(uri_string.clone()).or_insert(DID_OPEN_VERSION);
        }

        // Step 2: Update host_to_virtual (separate lock scope)
        {
            let mut host_map = self.host_to_virtual.lock().await;
            let docs = host_map.entry(host_uri.clone()).or_default();
            if !docs.iter().any(|d| {
                d.virtual_uri.to_uri_string() == uri_string && &d.connection_key == connection_key
            }) {
                docs.push(OpenedVirtualDoc {
                    virtual_uri: virtual_uri.clone(),
                    connection_key: connection_key.clone(),
                    connection_generation,
                });
            }
        }
    }

    /// Increment the version of a virtual document and return the new version.
    ///
    /// Returns `None` if the document has not been opened.
    ///
    /// Test-only: production goes through `increment_version_if_content_changed`
    /// (which bumps the version inline, reusing its `uri_string`, #422); this bare
    /// version of the bump is retained for the version-tracking unit tests.
    #[cfg(test)]
    pub(super) async fn increment_document_version(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> Option<i32> {
        let uri_string = virtual_uri.to_uri_string();

        let mut versions = self.document_versions.lock().await;
        if let Some(docs) = versions.get_mut(connection_key)
            && let Some(version) = docs.get_mut(&uri_string)
        {
            *version += 1;
            return Some(*version);
        }
        None
    }

    /// What `connection_key` was last sent for a virtual document it has open:
    /// the version and the text of one send, read together so that no
    /// `didChange` can land between them. `None` when the document is not open
    /// on this connection. A `didChange` replaces the record in one step with its
    /// queueing (see [`Self::record_and_queue`]), so until then, and for good when
    /// it is dropped, this is the send before it, which the server still has.
    ///
    /// `connection_generation` is the [`Self::connection_generation`] the asking
    /// process was spawned under. `None` when it is no longer the current one:
    /// a replacement reuses the key, and its record says nothing about the text
    /// of the process it replaced, which can still send while it shuts down.
    ///
    /// It says what was *enqueued*, not what the server has read.
    ///
    /// The record, not `document_versions`, is what a server-initiated edit is
    /// checked against: that map is seeded before the `didOpen` and bumped
    /// before the `didChange` is sent, so it can name a version the server
    /// never received. (A `didOpen` is on record before it is queued too, but
    /// the document counts as open only once it was.)
    pub(super) fn last_sent(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
        connection_generation: u64,
    ) -> Option<SentContent> {
        let sent = self
            .document_fingerprints
            .lock()
            .recover_poison("DocumentTracker::document_fingerprints")
            .get(connection_key)?
            .get(virtual_uri)
            .map(SentContent::from)?;
        // Checked after the read: a purge bumps the generation before it clears
        // the records, so an unchanged one means that the record just read was
        // not left by a successor of the process asked about.
        if self.connection_generation(connection_key) != connection_generation {
            return None;
        }
        // Closing a document drops its record only after the didClose is
        // queued. An ordinary close takes it off this index before that.
        self.is_virtual_doc_open_on_connection(virtual_uri, connection_key)
            .then_some(sent)
    }

    /// Like [`Self::increment_document_version`], but a no-op (`None`) when
    /// `content` is unchanged since the last `didChange` sent to this connection
    /// for this virtual document — so a host edit that doesn't alter a region's
    /// extracted content doesn't re-sync and re-analyze it (#422). This method does
    /// **not** record the fingerprint; the caller's send records it through
    /// [`Self::record_and_queue`], which takes it back unless the `didChange` is
    /// queued, keeping "fingerprint set ⟺ content sent". `None` is also
    /// returned when the document isn't registered for this connection (as for
    /// `increment`).
    ///
    /// Unchanged content is held again under `content`'s map: only the gaps
    /// may have changed, which the prepared text hides, and the server's
    /// coordinates now map back through the new map.
    pub(super) async fn increment_version_if_content_changed<'a>(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        content: impl Into<SentText<'a>>,
    ) -> Option<ContentChange> {
        let content = content.into();
        let uri_string = virtual_uri.to_uri_string();
        let fp = content_fingerprint(content.text);

        // Unchanged content (vs the last fingerprint **recorded as sent**) → skip the
        // re-send and the version bump. The new fingerprint is NOT recorded here (see
        // the doc), so a dropped send never marks content the server lacks. Held
        // briefly and released before the version lock (the two maps are never
        // locked together).
        {
            let mut fingerprints = self
                .document_fingerprints
                .lock()
                .recover_poison("DocumentTracker::document_fingerprints");
            let held = fingerprints
                .get_mut(connection_key)
                .and_then(|docs| docs.get_mut(&uri_string));
            // An answer taken before the one held for the same input (a
            // stale pass, repair or save carrying it), whatever its text, is
            // neither held nor sent: the input's answer never moves
            // backwards. The record stays.
            if held
                .as_ref()
                .is_some_and(|held| PreparedMap::taken_before(content.map, held.map.as_ref()))
            {
                return None;
            }
            if let Some(held) = held.filter(|held| held.fingerprint == fp) {
                // A map revoked since its text was admitted (across an
                // await) is held through no path: the record stays.
                if content.map.is_some_and(|map| map.revoked()) {
                    return None;
                }
                // Another answer, however alike in coordinates (the same text
                // prepared again after the first answer was revoked), is what
                // a request built on it waits for.
                let changed = !PreparedMap::same_answer(held.map.as_ref(), content.map);
                if content.map.is_some() {
                    self.note_prepared(connection_key, virtual_uri, &uri_string);
                }
                self.rehold_locked(held, content.map.cloned());
                if changed {
                    self.notify_held_changed();
                }
                return None;
            }
        }

        // Content changed (or first didChange / unknown): bump the version inline,
        // reusing `uri_string` (rather than delegating to `increment_document_version`,
        // which would recompute it). `None` means the doc isn't registered here.
        let mut versions = self.document_versions.lock().await;
        let version = versions.get_mut(connection_key)?.get_mut(&uri_string)?;
        *version += 1;
        Some(ContentChange {
            version: *version,
            fingerprint: fp,
        })
    }

    /// Record `content` as what this connection holds, sent as `change`,
    /// then `queue` its send — taking the record back unless `queued` says
    /// the send was queued; `None`, nothing recorded or queued, for a map
    /// revoked since. All under the lock what connections hold is read
    /// under, so no reader sees a record whose send then failed: a dropped
    /// send leaves the old fingerprint, and the next edit or request re-sends
    /// (#422).
    /// Recording first means a push the server answers the text with
    /// already finds it on record.
    pub(super) fn record_and_queue<R>(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        content: SentText<'_>,
        change: ContentChange,
        queue: impl FnOnce() -> R,
        queued: impl FnOnce(&R) -> bool,
    ) -> Option<R> {
        let uri_string = virtual_uri.to_uri_string();
        let mut fingerprints = self
            .document_fingerprints
            .lock()
            .recover_poison("DocumentTracker::document_fingerprints");
        // A map its peer revoked since the text was admitted — across an
        // await of whichever path sends it (a lifecycle didChange, a save, a
        // repair, a lazy open) — is neither recorded nor sent: `None`.
        if content.map.is_some_and(|map| map.revoked()) {
            return None;
        }
        let previous = self.record_locked(
            &mut fingerprints,
            virtual_uri,
            &uri_string,
            connection_key,
            change,
            content.map,
        );
        let result = queue();
        if !queued(&result) {
            take_back_locked(&mut fingerprints, uri_string, connection_key, previous);
        }
        Some(result)
    }

    /// Hold the same text again, under `map`, under the records' lock. Its
    /// coordinates stay those of the text, so its generation stays. Going
    /// from prepared to as is (a peer answering `null` gives a prepared text
    /// identical to the one as is, then the pair loses its peer) is noted
    /// in `as_is_since`, past every watermark read before.
    fn rehold_locked(&self, held: &mut HeldText, map: Option<Arc<PreparedMap>>) {
        if held.map.is_some() && map.is_none() {
            // Given out under this lock, published once the record is in
            // (see `record_locked`).
            let watermark = self.held_generations.load(Ordering::Relaxed) + 1;
            held.as_is_since = watermark;
            self.held_generations.store(watermark, Ordering::Release);
        }
        held.map = map;
    }

    /// Note that `connection_key` holds a prepared text of `virtual_uri`
    /// (rendered as `uri_string`), under the records' lock.
    fn note_prepared(
        &self,
        connection_key: &ConnectionKey,
        virtual_uri: &VirtualDocumentUri,
        uri_string: &str,
    ) {
        self.ever_held_prepared.store(true, Ordering::Release);
        let mut history = self
            .prepared_history
            .lock()
            .recover_poison("DocumentTracker::prepared_history");
        if !history
            .get(connection_key)
            .is_some_and(|uris| uris.contains_key(uri_string))
        {
            history.entry(connection_key.clone()).or_default().insert(
                uri_string.to_owned(),
                virtual_uri.host_uri().as_str().to_owned(),
            );
        }
    }

    /// Forget which documents of `host_uri` any connection was ever sent a
    /// prepared text of — every one, its regions closed before it included:
    /// the host closed.
    pub(super) fn forget_prepared_history(&self, host_uri: &tower_lsp_server::ls_types::Uri) {
        if !self.ever_held_prepared() {
            return;
        }
        let host_uri = host_uri.as_str();
        for uris in self
            .prepared_history
            .lock()
            .recover_poison("DocumentTracker::prepared_history")
            .values_mut()
        {
            uris.retain(|_, host| host != host_uri);
        }
    }

    /// Whether what connections hold can make [`Self::presentation`] other
    /// than as is for a region the lifecycle pass knows `region` of. A
    /// shortcut of the rule, not another: with no prepared text ever sent,
    /// no record holds a map, none has a history, and no read saw either.
    pub(super) fn held_texts_matter(&self, region: super::RegionPrepare) -> bool {
        region != super::RegionPrepare::default() || self.ever_held_prepared()
    }

    /// What `connection_key` holds for `virtual_uri` now, and whether it was
    /// ever sent a prepared text of it, from one read.
    fn held_now(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
    ) -> (Option<HeldText>, bool) {
        let fingerprints = self
            .document_fingerprints
            .lock()
            .recover_poison("DocumentTracker::document_fingerprints");
        self.held_locked(&fingerprints, virtual_uri, connection_key)
    }

    /// What `connection_key` holds for `virtual_uri` for a resolve's note
    /// (see `LanguageServerPool::note_held`): the generation of its record,
    /// and whether what it computes now is of the document's text as is —
    /// a text held as is, or nothing on record for a document it was never
    /// sent a prepared text of. A document it held prepared and closed since
    /// is not: the server may still answer from that text.
    ///
    /// With `expected` a prepared map (a resolve of an item minted through
    /// it, within its request), whether what it computes now is of the text
    /// that map describes: a text held with alike coordinates.
    pub(super) fn held_under(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
        expected: Option<&PreparedMap>,
    ) -> (Option<u64>, bool) {
        let (held, history) = self.held_now(virtual_uri, connection_key);
        match held {
            Some(held) => (
                Some(held.generation),
                PreparedMap::same_coordinates(held.map.as_deref(), expected),
            ),
            None => (None, expected.is_none() && !history),
        }
    }

    /// [`Self::held_now`] under the records' lock, taken by the caller.
    fn held_locked(
        &self,
        fingerprints: &HashMap<ConnectionKey, HashMap<String, HeldText>>,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
    ) -> (Option<HeldText>, bool) {
        let held = fingerprints
            .get(connection_key)
            .and_then(|docs| docs.get(virtual_uri))
            .cloned();
        let history = self
            .prepared_history
            .lock()
            .recover_poison("DocumentTracker::prepared_history")
            .get(connection_key)
            .is_some_and(|uris| uris.contains_key(virtual_uri));
        (held, history)
    }

    /// What `connection_key` held for `virtual_uri` as coordinates it sent
    /// about the document arrive — a push naming document `version`, a
    /// showDocument selection — to decide their [`super::Presentation`] by,
    /// later. Read as they arrive; while no connection was ever sent a
    /// prepared text, without reading any record. A connection that holds
    /// no prepared text of the document, and never did, observes it as is
    /// whatever its record: the rule places such coordinates the same either
    /// way (a prepared text sent later shows in the record at placement), and
    /// identical pushes then stamp alike rather than each counting as a
    /// change. A text read so under the document version it was sent with
    /// is noted (`HeldText::push_read`), to be kept for what was read
    /// under it once another text replaces it.
    ///
    /// `incarnation`: the process reading them, as
    /// [`Self::connection_generation`] was when it was spawned.
    pub(in crate::lsp::bridge) fn observe(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
        incarnation: u64,
        version: Option<i32>,
    ) -> super::Observed {
        if !self.held_texts_matter(super::RegionPrepare::default()) {
            return super::Observed::AsIsThen;
        }
        let mut fingerprints = self
            .document_fingerprints
            .lock()
            .recover_poison("DocumentTracker::document_fingerprints");
        let (held, history) = self.held_locked(&fingerprints, virtual_uri, connection_key);
        if !history && held.as_ref().is_none_or(|held| held.map.is_none()) {
            return super::Observed::AsIsThen;
        }
        let stale_version =
            version.is_some_and(|version| held.as_ref().is_none_or(|held| held.version != version));
        // Noted with the read, under the records' lock: the text is kept
        // for this push once another replaces it (see `record_locked`).
        if !stale_version
            && let Some(record) = fingerprints
                .get_mut(connection_key)
                .and_then(|docs| docs.get_mut(virtual_uri))
        {
            record.push_read = true;
        }
        super::Observed::Read {
            generation: held.as_ref().map(|held| held.generation),
            prepared: history || held.as_ref().is_some_and(|held| held.map.is_some()),
            stale_version,
            incarnation,
        }
    }

    /// What any connection held as coordinates it sent about several
    /// documents arrive — an applyEdit's, a showDocument's — whose records
    /// are read later: the watermark of texts held so far. While no
    /// connection was ever sent a prepared text, without reading it.
    /// `incarnation` as in [`Self::observe`].
    pub(in crate::lsp::bridge) fn observe_through(&self, incarnation: u64) -> super::Observed {
        if !self.held_texts_matter(super::RegionPrepare::default()) {
            return super::Observed::AsIsThen;
        }
        super::Observed::Through {
            generation: self.held_through(),
            incarnation,
        }
    }

    /// Whether coordinates `connection_key` sent, read as `observed`, came
    /// from a process retired since: its connection was purged after that
    /// process was spawned, and what is on record under the key now is a
    /// replacement's, which the coordinates are not about.
    pub(super) fn sent_by_retired(
        &self,
        connection_key: &ConnectionKey,
        observed: super::Observed,
    ) -> bool {
        match observed {
            super::Observed::Read { incarnation, .. }
            | super::Observed::Through { incarnation, .. } => {
                incarnation != self.connection_generation(connection_key)
            }
            super::Observed::AsIsThen | super::Observed::Now => false,
        }
    }

    /// Record the text of `fingerprint`, sent with `map`, in `fingerprints`,
    /// returning the record it replaced.
    fn record_locked(
        &self,
        fingerprints: &mut HashMap<ConnectionKey, HashMap<String, HeldText>>,
        virtual_uri: &VirtualDocumentUri,
        uri_string: &str,
        connection_key: &ConnectionKey,
        change: ContentChange,
        map: Option<&Arc<PreparedMap>>,
    ) -> Option<HeldText> {
        let map = map.cloned();
        if map.is_some() {
            self.note_prepared(connection_key, virtual_uri, uri_string);
        }
        // Clone the connection key only when first inserting it (common path: the
        // connection is already present, so look up by borrow).
        let docs = match fingerprints.get_mut(connection_key) {
            Some(docs) => docs,
            None => fingerprints.entry(connection_key.clone()).or_default(),
        };
        if let Some(held) = docs.get_mut(uri_string)
            && held.fingerprint == change.fingerprint
        {
            // The same text: what the server computed stays in the same
            // coordinates, even when it maps back differently now.
            let previous = held.clone();
            // An answer never moves backwards (see `PreparedMap::taken_before`).
            if !PreparedMap::taken_before(map.as_ref(), held.map.as_ref()) {
                self.rehold_locked(held, map);
            }
            held.version = change.version;
            self.notify_held_changed();
            return Some(previous);
        }
        // Given out only under this lock, and published once the record is
        // in: a watermark read without the lock never covers a record made
        // after it.
        let generation = self.held_generations.load(Ordering::Relaxed) + 1;
        let record = HeldText {
            fingerprint: change.fingerprint,
            map,
            generation,
            version: change.version,
            as_is_since: 0,
            push_read: false,
            pushed_text: None,
        };
        // The key is copied only for a document not on record yet.
        let previous = match docs.get_mut(uri_string) {
            Some(held) => {
                let previous = std::mem::replace(held, record);
                // The text a push was last read under outlives the texts
                // sent since: the one replaced here if one was, else the
                // one it kept.
                held.pushed_text = if previous.push_read {
                    Some(PushedText {
                        generation: previous.generation,
                        map: previous.map.clone(),
                    })
                } else {
                    previous.pushed_text.clone()
                };
                Some(previous)
            }
            None => docs.insert(uri_string.to_owned(), record),
        };
        self.held_generations.store(generation, Ordering::Release);
        self.notify_held_changed();
        previous
    }

    /// Completes once a record is in, or a document closes on a connection,
    /// after this was enabled: check what changed after enabling it, then
    /// await it.
    pub(super) fn held_changed(&self) -> tokio::sync::futures::Notified<'_> {
        self.held_changed.notified()
    }

    /// Count a request as waiting on [`Self::held_changed`] while the
    /// guard lives: take it before the first check. A change made under the
    /// lock the check reads under either precedes that check or sees the
    /// count.
    pub(super) fn wait_for_held_changes(&self) -> HeldWaiter<'_> {
        self.held_waiters.fetch_add(1, Ordering::SeqCst);
        HeldWaiter(&self.held_waiters)
    }

    /// Wake the requests waiting on [`Self::held_changed`], if any.
    fn notify_held_changed(&self) {
        if self.held_waiters.load(Ordering::SeqCst) > 0 {
            self.held_changed.notify_waiters();
        }
    }

    /// Wake every request waiting on [`Self::held_changed`], whatever the
    /// count: for a change no record makes (a failure, which the waiters
    /// read outside the lock records go under), so the count read here
    /// could miss a waiter that just took it.
    pub(super) fn wake_held_waiters(&self) {
        self.held_changed.notify_waiters();
    }

    /// Whether any connection was ever sent a prepared text.
    pub(super) fn ever_held_prepared(&self) -> bool {
        self.ever_held_prepared.load(Ordering::Acquire)
    }

    /// The newest [`HeldText::generation`] published so far: a text held
    /// with a newer one was recorded after this was read. Lock-free, for a
    /// reader to take as each message arrives.
    pub(super) fn held_through(&self) -> u64 {
        self.held_generations.load(Ordering::Acquire)
    }

    /// How coordinates `connection_key` computed for `virtual_uri` translate
    /// to the host while its region's virtual text is `virtual_text` (see
    /// [`super::presentation::presentation`]). Until any connection was sent
    /// a prepared text, and while the lifecycle pass prepares nothing of the
    /// region, every connection holds its text as is: no record is read.
    pub(super) fn presentation(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
        observed: super::Observed,
        region: super::RegionPrepare,
        virtual_text: &str,
    ) -> super::Presentation {
        if !self.held_texts_matter(region) {
            return super::Presentation::AsIs;
        }
        let (held, history) = self.held_now(virtual_uri, connection_key);
        // A retired process holds nothing: the record under its key is a
        // replacement's.
        let held = held.filter(|_| !self.sent_by_retired(connection_key, observed));
        super::presentation::presentation(held.as_ref(), history, observed, region, virtual_text)
    }

    /// Queue a request about `virtual_uri` to `connection_key` only while the
    /// connection holds the text the request was built for — the prepared
    /// text under `request_map`, or a text held as is for a request without
    /// one (see [`holds_request_text`]). Checked and queued under the lock
    /// every send records and queues under (see [`Self::record_and_queue`]):
    /// no text can be recorded and queued between the check and the
    /// enqueue, so the request follows exactly the text it was checked
    /// against. `None`, with nothing queued, when the text is not held, or
    /// the region's peer `failed` it: no coordinates are read through it,
    /// as no push is placed through it.
    pub(super) fn queue_if_holding<R>(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
        request_map: Option<&PreparedMap>,
        failed: bool,
        queue: impl FnOnce() -> R,
    ) -> Option<R> {
        let fingerprints = self
            .document_fingerprints
            .lock()
            .recover_poison("DocumentTracker::document_fingerprints");
        let region = super::RegionPrepare {
            prepared: request_map.is_some(),
            failed,
        };
        if self.held_texts_matter(region) {
            let (held, history) = self.held_locked(&fingerprints, virtual_uri, connection_key);
            let presentation = super::presentation::presentation(
                held.as_ref(),
                history,
                super::Observed::Now,
                region,
                request_map.map_or("", |map| map.virtual_text()),
            );
            if !holds_request_text(presentation, request_map) {
                return None;
            }
        }
        Some(queue())
    }

    /// What this connection was last sent for the document, if anything.
    pub(super) fn held_text(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
    ) -> Option<HeldText> {
        self.document_fingerprints
            .lock()
            .recover_poison("DocumentTracker::document_fingerprints")
            .get(connection_key)
            .and_then(|docs| docs.get(virtual_uri))
            .cloned()
    }

    /// The newest [`HeldText::generation`] of a text whose send is queued: a
    /// request enqueued after this read is behind every text held with this
    /// generation or an older one. Read under the records' lock, which a
    /// didChange holds from its record to its queueing, so no text recorded
    /// but not yet queued is covered.
    pub(super) fn sync_sequence(&self) -> u64 {
        let _records = self
            .document_fingerprints
            .lock()
            .recover_poison("DocumentTracker::document_fingerprints");
        self.held_through()
    }

    /// The counter behind [`Self::sync_sequence`], for a connection's router.
    pub(super) fn text_sequence(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.held_generations)
    }

    /// Whether `connection` holds exactly `content` for `virtual_uri`, as the
    /// text it was sent no later than `sent_by` (a [`Self::sync_sequence`]
    /// read right before a request was enqueued on that connection), and
    /// still has the document open. Then it answered that request against
    /// `content`. A newer text, a prepared text (whose fingerprint is not of
    /// `content`), or a document the connection does not hold (closed, never
    /// opened, or a record left by a process a respawn retired: the purge
    /// drops the connection from the open set, and a replacement only gets
    /// the document through a didOpen, which records anew) means its answer
    /// may describe other text.
    pub(super) fn downstream_holds(
        &self,
        virtual_uri: &str,
        content: &str,
        connection: &ConnectionKey,
        sent_by: u64,
    ) -> bool {
        let fingerprint = content_fingerprint(content);
        let opened = self
            .virtual_to_servers
            .get(virtual_uri)
            .is_some_and(|keys| keys.contains(connection));
        opened
            && self
                .document_fingerprints
                .lock()
                .recover_poison("DocumentTracker::document_fingerprints")
                .get(connection)
                .and_then(|docs| docs.get(virtual_uri))
                .is_some_and(|held| held.fingerprint == fingerprint && held.generation <= sent_by)
    }

    /// Record `content` as sent under `version`, as a queued send would.
    #[cfg(test)]
    pub(in crate::lsp::bridge) fn record_sent_for_test(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        content: SentText<'_>,
        version: i32,
    ) {
        let change = ContentChange {
            version,
            fingerprint: content_fingerprint(content.text),
        };
        let _ = self.record_and_queue(
            virtual_uri,
            connection_key,
            content,
            change,
            || (),
            |_| true,
        );
    }

    /// Remove a document from `document_versions` and `opened_documents`.
    ///
    /// Does NOT remove from `host_to_virtual` — that cleanup is handled
    /// separately by `remove_host_virtual_docs()` or `remove_matching_virtual_docs()`,
    /// which run before this method in the close flow.
    pub(crate) async fn untrack_document(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) {
        let uri_string = virtual_uri.to_uri_string();

        let mut versions = self.document_versions.lock().await;
        let closed_at = versions
            .get_mut(connection_key)
            .and_then(|docs| docs.remove(&uri_string));
        let generation = self.connection_generation(connection_key);
        if let Some(closed_at) = closed_at
            && let Some(provenance) = self
                .virtual_uri_provenance
                .get(&(connection_key.clone(), generation))
            && let Some(mut last_version) = provenance.issued.get_mut(&uri_string)
        {
            *last_version = closed_at;
        }
        drop(versions);
        if let Some(docs) = self
            .document_fingerprints
            .lock()
            .recover_poison("DocumentTracker::document_fingerprints")
            .get_mut(connection_key)
        {
            docs.remove(&uri_string);
        }

        self.decrement_opened(&uri_string);
        self.remove_from_reverse_index(&uri_string, connection_key);
        if let Some((_, notify)) = self
            .open_claims
            .remove(&(connection_key.clone(), uri_string))
        {
            notify.notify_waiters();
        }
    }

    /// Drop ALL virtual-document tracking for one connection key.
    ///
    /// Called when a stale (Failed/Closed) connection is removed before a
    /// respawn: the replacement process has nothing open, so every virtual
    /// document the dead process held must be forgotten — otherwise
    /// `try_claim_for_open` still reports the URI as claimed under this key and
    /// `ensure_document_opened` skips the `didOpen`, leaving the fresh process
    /// receiving requests for documents it never opened. Scoped to exactly this
    /// `(server, root)` key, so sibling connections sharing the server name (or
    /// a different root) keep their state; `opened_documents` is decremented
    /// per URI (not cleared), so a URI also open on another connection survives.
    pub(super) async fn purge_connection(&self, connection_key: &ConnectionKey) {
        let mut generation = self
            .connection_generations
            .entry(connection_key.clone())
            .or_insert(0);
        *generation = generation.wrapping_add(1);
        drop(generation);
        self.virtual_uri_provenance
            .retain(|(key, _), _| key != connection_key);
        // Take this connection's version map; its keys are the virtual URIs it
        // had open. Done first so the per-URI refcount/reverse-index cleanup
        // below mirrors `untrack_document` exactly, once per opened document.
        let uris: Vec<String> = {
            let mut versions = self.document_versions.lock().await;
            versions
                .remove(connection_key)
                .map(|docs| docs.into_keys().collect())
                .unwrap_or_default()
        };
        // Drop this connection's fingerprints too, so a respawn under the same key
        // re-syncs from scratch rather than skipping on a stale fingerprint (#422).
        self.document_fingerprints
            .lock()
            .recover_poison("DocumentTracker::document_fingerprints")
            .remove(connection_key);
        // The prepared history stays, until its host closes: coordinates
        // the purged process sent about a document it held prepared — an
        // inbound edit read only now, its reader still running past the
        // purge — have no record to place through, and must place nowhere
        // rather than as is (see `presentation`'s `history`). A replacement
        // process under the same key inherits it, which only keeps its
        // documents with no record yet from placing as is.
        for uri in &uris {
            self.decrement_opened(uri);
            self.remove_from_reverse_index(uri, connection_key);
        }
        // Drop this connection's host→virtual registrations so a later
        // host-close does not try to didClose documents the dead process held.
        {
            let mut host_map = self.host_to_virtual.lock().await;
            for docs in host_map.values_mut() {
                docs.retain(|doc| &doc.connection_key != connection_key);
            }
            host_map.retain(|_, docs| !docs.is_empty());
        }
        self.open_claims.retain(|(key, _), notify| {
            if key == connection_key {
                notify.notify_waiters();
                false
            } else {
                true
            }
        });
    }

    /// Remove a single virtual document from host_to_virtual tracking.
    ///
    /// Used to roll back registration when didOpen send fails after
    /// register-before-send. Only removes from `host_to_virtual`; the
    /// caller must also call `rollback_open_claim_if()` to roll back the claim.
    pub(super) async fn unregister_virtual_doc(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
    ) {
        let uri_string = virtual_uri.to_uri_string();
        let mut host_map = self.host_to_virtual.lock().await;
        if let Some(docs) = host_map.get_mut(host_uri) {
            // Collect connection keys being removed for reverse index cleanup
            let removed_keys: Vec<ConnectionKey> = docs
                .iter()
                .filter(|d| d.virtual_uri.to_uri_string() == uri_string)
                .map(|d| d.connection_key.clone())
                .collect();
            docs.retain(|d| d.virtual_uri.to_uri_string() != uri_string);
            drop(host_map);
            for connection_key in &removed_keys {
                self.remove_from_reverse_index(&uri_string, connection_key);
            }
        }
    }

    /// Roll back one connection's pre-send open claim and host registration.
    /// Unlike `unregister_virtual_doc`, this preserves the same virtual URI on
    /// other workspace-root connections.
    pub(super) async fn rollback_open_claim(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> bool {
        let Some(claim) = self.open_claim_waiter(virtual_uri, connection_key) else {
            return false;
        };
        self.rollback_open_claim_if(host_uri, virtual_uri, connection_key, &claim)
            .await
    }

    pub(super) async fn rollback_open_claim_if(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        expected_claim: &Arc<tokio::sync::Notify>,
    ) -> bool {
        let uri_string = virtual_uri.to_uri_string();
        // Keep version deletion and claim removal atomic from an observer's
        // perspective. The versions → claims order matches claim creation, so
        // an observer can never see a never-enqueued version without its claim.
        let mut versions = self.document_versions.lock().await;
        let Some((_, notify)) = self
            .open_claims
            .remove_if(&(connection_key.clone(), uri_string.clone()), |_, claim| {
                Arc::ptr_eq(claim, expected_claim)
            })
        else {
            return false;
        };
        for provenance in self
            .virtual_uri_provenance
            .iter()
            .filter(|entry| &entry.key().0 == connection_key)
        {
            provenance.queued.remove(&uri_string);
            provenance.release_reservation(&uri_string);
        }
        if let Some(docs) = versions.get_mut(connection_key) {
            docs.remove(&uri_string);
        }
        drop(versions);
        if let Some(docs) = self
            .document_fingerprints
            .lock()
            .recover_poison("DocumentTracker::rollback_open_claim_if")
            .get_mut(connection_key)
        {
            docs.remove(&uri_string);
        }
        let mut host_map = self.host_to_virtual.lock().await;
        if let Some(docs) = host_map.get_mut(host_uri) {
            docs.retain(|doc| {
                doc.virtual_uri.to_uri_string() != uri_string
                    || &doc.connection_key != connection_key
            });
            if docs.is_empty() {
                host_map.remove(host_uri);
            }
        }
        drop(host_map);
        notify.notify_waiters();
        true
    }

    /// Snapshot (without removing) every virtual document currently open for a
    /// host URI. Used by the save-notification fan-out (#357), which forwards
    /// willSave/didSave to the host's open virtual docs but must keep them open.
    pub(super) async fn host_virtual_docs(&self, host_uri: &Url) -> Vec<OpenedVirtualDoc> {
        self.host_to_virtual
            .lock()
            .await
            .get(host_uri)
            .cloned()
            .unwrap_or_default()
    }

    /// View confirmed virtual URIs for one producer generation.
    ///
    /// The generation histories are shared instead of cloned per request. They
    /// retain URIs through didClose and are purged only with the producer, so an
    /// in-flight response can classify exact provenance without multiplying the
    /// bounded history by the number of concurrent requests.
    pub(super) fn observe_virtual_uris_for_connection(
        &self,
        connection_key: &ConnectionKey,
        generation: u64,
    ) -> VirtualUriObserver {
        VirtualUriObserver {
            provenance: if self.connection_generation(connection_key) == generation {
                self.provenance_for_generation(connection_key, generation)
            } else {
                Arc::new(VirtualUriProvenance::default())
            },
            explicit_uris: std::sync::Mutex::new(HashSet::new()),
        }
    }

    /// Remove and return all virtual documents for a host URI.
    ///
    /// Used by did_close module for cleanup.
    pub(super) async fn remove_host_virtual_docs(&self, host_uri: &Url) -> Vec<OpenedVirtualDoc> {
        let mut host_map = self.host_to_virtual.lock().await;
        let docs = host_map.remove(host_uri).unwrap_or_default();
        drop(host_map);
        for doc in &docs {
            self.remove_from_reverse_index(&doc.virtual_uri.to_uri_string(), &doc.connection_key);
        }
        docs
    }

    /// Take virtual documents matching the given ULIDs, removing them from tracking.
    ///
    /// Atomic: lookup and removal happen in a single lock acquisition, preventing
    /// races with concurrent didOpen requests. Returns the removed documents (for
    /// sending didClose); documents never opened are not returned.
    pub(crate) async fn remove_matching_virtual_docs(
        &self,
        host_uri: &Url,
        invalidated_ulids: &[ulid::Ulid],
    ) -> Vec<OpenedVirtualDoc> {
        if invalidated_ulids.is_empty() {
            return Vec::new();
        }

        // Convert ULIDs to strings for matching
        let ulid_strs: std::collections::HashSet<String> =
            invalidated_ulids.iter().map(|u| u.to_string()).collect();

        let mut host_map = self.host_to_virtual.lock().await;
        let Some(docs) = host_map.get_mut(host_uri) else {
            return Vec::new();
        };

        // Partition: matching docs to return, non-matching to keep
        let mut to_close = Vec::new();
        docs.retain(|doc| {
            // Match region_id directly from VirtualDocumentUri
            let should_close = ulid_strs.contains(doc.virtual_uri.region_id());
            if should_close {
                to_close.push(doc.clone());
                false // Remove from host_to_virtual
            } else {
                true // Keep in host_to_virtual
            }
        });
        drop(host_map);

        // Clean reverse index for each closed doc
        for doc in &to_close {
            self.remove_from_reverse_index(&doc.virtual_uri.to_uri_string(), &doc.connection_key);
        }

        to_close
    }

    /// Take opened documents whose URI no longer matches the expected URI for
    /// their still-live region. A content-based language change can preserve
    /// the region ULID while changing the language-derived URI extension.
    pub(crate) async fn remove_replaced_virtual_docs(
        &self,
        host_uri: &Url,
        expected_languages: &std::collections::HashMap<&str, &str>,
    ) -> Vec<OpenedVirtualDoc> {
        self.take_host_virtual_docs_where(host_uri, |doc| {
            expected_languages
                .get(doc.virtual_uri.region_id())
                .is_some_and(|expected| doc.virtual_uri.language() != *expected)
        })
        .await
    }

    /// Take the host's opened documents that `should_take` selects. The
    /// decision and the `host_to_virtual` removal share one lock acquisition,
    /// so a concurrent registration cannot slip between them; the reverse
    /// index is cleared right after the lock is released.
    pub(super) async fn take_host_virtual_docs_where(
        &self,
        host_uri: &Url,
        mut should_take: impl FnMut(&OpenedVirtualDoc) -> bool,
    ) -> Vec<OpenedVirtualDoc> {
        let mut host_map = self.host_to_virtual.lock().await;
        let Some(docs) = host_map.get_mut(host_uri) else {
            return Vec::new();
        };

        let mut taken = Vec::new();
        docs.retain(|doc| {
            let take = should_take(doc);
            if take {
                taken.push(doc.clone());
            }
            !take
        });
        drop(host_map);

        for doc in &taken {
            self.remove_from_reverse_index(&doc.virtual_uri.to_uri_string(), &doc.connection_key);
        }
        taken
    }

    /// Decrement the reference count for an opened document URI.
    ///
    /// Removes the entry entirely when the count reaches zero.
    fn decrement_opened(&self, uri_string: &str) {
        self.opened_documents.remove_if_mut(uri_string, |_, count| {
            debug_assert!(*count > 0, "double-decrement on opened_documents");
            *count = count.saturating_sub(1);
            *count == 0
        });
    }

    /// Remove a connection from the reverse index for a given virtual URI.
    ///
    /// Removes the entry entirely when no connections remain.
    fn remove_from_reverse_index(&self, uri_string: &str, connection_key: &ConnectionKey) {
        self.virtual_to_servers
            .remove_if_mut(uri_string, |_, keys| {
                keys.retain(|k| k != connection_key);
                keys.is_empty()
            });
        self.notify_held_changed();
    }

    /// Find ALL connections that have opened a given virtual document URI.
    ///
    /// When multiple servers handle the same language (e.g., emmylua and lua_ls
    /// both handling Lua), or one server backs several workspace roots (#382),
    /// each connection opens its own copy of the virtual document. This method
    /// collects ALL matching connection keys so that didChange can be forwarded
    /// to every connection, not just the first one found.
    ///
    /// O(1) lookup via the `virtual_to_servers` reverse index.
    pub(super) fn get_all_connections_for_virtual_uri(
        &self,
        virtual_uri: &VirtualDocumentUri,
    ) -> Vec<ConnectionKey> {
        self.virtual_to_servers
            .get(&virtual_uri.to_uri_string())
            .map(|entry| entry.value().clone())
            .unwrap_or_default()
    }

    /// Membership check: is the virtual document at `virtual_uri` (its URI
    /// string) open on `connection_key`? Reads the same `virtual_to_servers`
    /// reverse index as [`Self::get_all_connections_for_virtual_uri`] but only
    /// tests membership, avoiding that method's `Vec<ConnectionKey>` clone — and
    /// takes `&str` so the caller (which already has the URI string for the
    /// notification params) need not allocate it twice. Used by the per-doc save
    /// fan-out liveness recheck.
    pub(super) fn is_virtual_doc_open_on_connection(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
    ) -> bool {
        self.virtual_to_servers
            .get(virtual_uri)
            .is_some_and(|entry| entry.value().contains(connection_key))
    }

    /// Test seam for modules outside the pool that need an opened injection
    /// on record; production callers go through the pool.
    #[cfg(test)]
    pub(in crate::lsp::bridge) async fn register_opened_document_for_test(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) {
        self.register_opened_document(host_uri, virtual_uri, connection_key)
            .await;
    }

    /// Connections that currently serve `uri` either as that exact downstream
    /// document or as an injection belonging to that host document.
    pub(in crate::lsp::bridge) async fn connections_serving_uri(
        &self,
        uri: &str,
    ) -> Vec<ConnectionKey> {
        let mut connections = self
            .virtual_to_servers
            .get(uri)
            .map(|keys| keys.value().clone())
            .unwrap_or_default();
        if let Ok(host_uri) = Url::parse(uri) {
            let host_to_virtual = self.host_to_virtual.lock().await;
            if let Some(documents) = host_to_virtual.get(&host_uri) {
                for document in documents {
                    if self.is_virtual_doc_open_on_connection(
                        &document.virtual_uri.to_uri_string(),
                        &document.connection_key,
                    ) && !connections.contains(&document.connection_key)
                    {
                        connections.push(document.connection_key.clone());
                    }
                }
            }
        }
        connections
    }

    /// Resolve a virtual-document URI string back to its `(host_url, region_id)`.
    ///
    /// Used by inbound `window/showDocument` / `workspace/applyEdit`
    /// translation to recover which host document and
    /// injection region a downstream-supplied virtual URI refers to. Returns
    /// `None` when the URI is not a currently-open virtual document.
    ///
    /// O(N) over open virtual docs (the virtual URI string encodes only the host
    /// *directory* + region id, not the host filename, so the host can't be
    /// derived without a scan). Inbound `window/showDocument` and
    /// `workspace/applyEdit` are rare, so the scan is acceptable; navigation,
    /// which may name many regions per answer, uses
    /// [`Self::resolve_virtual_uris`] to scan once.
    pub(super) async fn resolve_virtual_uri(&self, virtual_uri: &str) -> Option<(Url, String)> {
        // A non-virtual URI can't match any open virtual document, so bail before
        // taking the lock. The parsed `region_id` is then a cheap `&str` pre-filter
        // skipping the per-entry `to_uri_string()` allocation for non-matching
        // docs; the full URI compare is what actually confirms the match, so this
        // stays correct even if two docs ever shared a `region_id`.
        let target_region_id = VirtualDocumentUri::region_id_of(virtual_uri)?;
        let host_map = self.host_to_virtual.lock().await;
        for (host, docs) in host_map.iter() {
            for doc in docs {
                if doc.virtual_uri.region_id() == target_region_id.as_str()
                    && doc.virtual_uri.to_uri_string() == virtual_uri
                {
                    // region_id == target_region_id here, so reuse the already-
                    // owned String instead of allocating it again.
                    return Some((host.clone(), target_region_id));
                }
            }
        }
        None
    }

    /// [`Self::resolve_virtual_uri`] for many URIs in one pass over the open
    /// virtual documents (O(open docs + URIs), one lock), so an answer naming
    /// many regions does not rescan per URI. URIs that name no open virtual
    /// document are absent from the result.
    pub(super) async fn resolve_virtual_uris<'a>(
        &self,
        virtual_uris: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<&'a str, (Url, String)> {
        let mut wanted: HashMap<String, Vec<&'a str>> = HashMap::new();
        for uri in virtual_uris {
            if let Some(region_id) = VirtualDocumentUri::region_id_of(uri) {
                wanted.entry(region_id).or_default().push(uri);
            }
        }
        let mut resolved = HashMap::new();
        if wanted.is_empty() {
            return resolved;
        }
        let host_map = self.host_to_virtual.lock().await;
        for (host, docs) in host_map.iter() {
            for doc in docs {
                // Region id first: only a candidate pays for the URI string.
                let Some(candidates) = wanted.get(doc.virtual_uri.region_id()) else {
                    continue;
                };
                let doc_uri = doc.virtual_uri.to_uri_string();
                for &uri in candidates {
                    if uri == doc_uri {
                        resolved
                            .insert(uri, (host.clone(), doc.virtual_uri.region_id().to_owned()));
                    }
                }
            }
        }
        resolved
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Observed, Presentation, RegionPrepare};
    use super::*;
    use crate::lsp::bridge::pool::test_helpers::*;

    // ========================================
    // OpenedVirtualDoc tests
    // ========================================

    /// Test that OpenedVirtualDoc struct has required fields.
    ///
    /// The struct should have:
    /// - virtual_uri: VirtualDocumentUri (typed URI with language and region_id)
    /// - server_name: String (for reverse lookup during didClose)
    #[tokio::test]
    async fn opened_virtual_doc_struct_has_required_fields() {
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "region-0");
        let doc = OpenedVirtualDoc {
            virtual_uri: virtual_uri.clone(),
            connection_key: ConnectionKey::for_server("lua"),
            connection_generation: 0,
        };

        assert_eq!(doc.virtual_uri.language(), "lua");
        assert_eq!(doc.virtual_uri.region_id(), "region-0");
        assert_eq!(doc.connection_key, ConnectionKey::for_server("lua"));
        assert_eq!(doc.connection_generation, 0);
    }

    // ========================================
    // register_opened_document tests
    // ========================================

    /// Test that register_opened_document records host to virtual mapping.
    #[tokio::test]
    async fn register_opened_document_records_host_to_virtual_mapping() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "lua-0");

        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Verify the host_to_virtual mapping was recorded
        let host_map = tracker.host_to_virtual.lock().await;
        let virtual_docs = host_map
            .get(&host_uri)
            .expect("host_uri should have entry in host_to_virtual");
        assert_eq!(virtual_docs.len(), 1);
        assert_eq!(virtual_docs[0].virtual_uri.language(), "lua");
        assert_eq!(virtual_docs[0].virtual_uri.region_id(), "lua-0");
        assert_eq!(
            virtual_docs[0].connection_key,
            ConnectionKey::for_server("lua")
        );
    }

    #[tokio::test]
    async fn connections_serving_uri_matches_virtual_uri_and_its_host() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "typescript", "ts-0");
        let connection = ConnectionKey::for_server("denols");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &connection)
            .await;

        assert_eq!(
            tracker.connections_serving_uri(host_uri.as_str()).await,
            vec![connection.clone()]
        );
        assert_eq!(
            tracker
                .connections_serving_uri(&virtual_uri.to_uri_string())
                .await,
            vec![connection]
        );
    }

    #[tokio::test]
    async fn connections_serving_uri_ignores_pending_document_open() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "typescript", "ts-0");
        let connection = ConnectionKey::for_server("denols");
        tracker
            .register_pending_document(&host_uri, &virtual_uri, &connection)
            .await;

        assert!(
            tracker
                .connections_serving_uri(host_uri.as_str())
                .await
                .is_empty()
        );
    }

    /// Test that register_opened_document records multiple virtual docs for same host.
    #[tokio::test]
    async fn register_opened_document_records_multiple_virtual_docs() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();

        let virtual_uri_0 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "lua-0");
        tracker
            .register_opened_document(&host_uri, &virtual_uri_0, &ConnectionKey::for_server("lua"))
            .await;

        let virtual_uri_1 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "lua-1");
        tracker
            .register_opened_document(&host_uri, &virtual_uri_1, &ConnectionKey::for_server("lua"))
            .await;

        let host_map = tracker.host_to_virtual.lock().await;
        let virtual_docs = host_map
            .get(&host_uri)
            .expect("host_uri should have entry in host_to_virtual");
        assert_eq!(virtual_docs.len(), 2);
        assert_eq!(virtual_docs[0].virtual_uri.region_id(), "lua-0");
        assert_eq!(virtual_docs[1].virtual_uri.region_id(), "lua-1");
    }

    /// Test that register_opened_document is idempotent.
    ///
    /// Calling it twice for the same document should not create duplicate
    /// entries in host_to_virtual or reset the version counter.
    #[tokio::test]
    async fn register_opened_document_is_idempotent() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "lua-0");

        // Register twice
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Verify only one entry exists (no duplicate)
        let host_map = tracker.host_to_virtual.lock().await;
        let virtual_docs = host_map
            .get(&host_uri)
            .expect("host_uri should have entry in host_to_virtual");
        assert_eq!(
            virtual_docs.len(),
            1,
            "Should only have one entry, not duplicates"
        );
    }

    /// Test that register_opened_document marks the document as opened.
    #[tokio::test]
    async fn register_opened_document_marks_as_opened() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        assert!(
            !tracker.is_document_opened(&virtual_uri),
            "Should not be opened before registration"
        );

        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        assert!(
            tracker.is_document_opened(&virtual_uri),
            "Should be opened after registration"
        );
    }

    // ========================================
    // is_document_opened tests
    // ========================================

    /// Test that is_document_opened returns false before registration.
    #[test]
    fn is_document_opened_returns_false_before_registered() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        assert!(
            !tracker.is_document_opened(&virtual_uri),
            "is_document_opened should return false before registration"
        );
    }

    // ========================================
    // try_claim_for_open / unclaim_document tests
    // ========================================

    /// Test that try_claim_for_open returns true for a new document.
    #[tokio::test]
    async fn try_claim_for_open_returns_true_for_new_document() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        assert!(
            tracker
                .try_claim_for_open(&virtual_uri, &ConnectionKey::for_server("lua"))
                .await,
            "First claim should succeed"
        );
    }

    /// Test that try_claim_for_open returns false for an already claimed document.
    #[tokio::test]
    async fn try_claim_for_open_returns_false_for_already_claimed() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // First claim succeeds
        assert!(
            tracker
                .try_claim_for_open(&virtual_uri, &ConnectionKey::for_server("lua"))
                .await
        );

        // Second claim for same URI fails
        assert!(
            !tracker
                .try_claim_for_open(&virtual_uri, &ConnectionKey::for_server("lua"))
                .await,
            "Second claim should fail — already claimed"
        );
    }

    /// Test that unclaim_document allows reclaim.
    #[tokio::test]
    async fn unclaim_document_allows_reclaim() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Claim, unclaim, then claim again
        assert!(
            tracker
                .try_claim_for_open(&virtual_uri, &ConnectionKey::for_server("lua"))
                .await
        );
        tracker
            .rollback_open_claim(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert!(
            tracker
                .try_claim_for_open(&virtual_uri, &ConnectionKey::for_server("lua"))
                .await,
            "Should be able to reclaim after unclaim"
        );
    }

    /// A pre-send claim stays invisible to routing until didOpen is enqueued.
    #[tokio::test]
    async fn reverse_index_exposes_only_sent_open() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Before claim: no servers
        assert!(
            tracker
                .get_all_connections_for_virtual_uri(&virtual_uri)
                .is_empty(),
            "Should return empty before claim"
        );

        // Claim alone must not expose the connection to didChange routing.
        tracker
            .try_claim_for_open(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert!(
            tracker
                .get_all_connections_for_virtual_uri(&virtual_uri)
                .is_empty()
        );
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert_eq!(
            tracker.get_all_connections_for_virtual_uri(&virtual_uri),
            vec![ConnectionKey::for_server("lua")]
        );
    }

    /// Test that version is available immediately after try_claim_for_open.
    ///
    /// This prevents the race condition where a concurrent didChange arrives
    /// between claim and register_opened_document — the version must be
    /// initialized at claim time so increment_document_version returns Some.
    #[tokio::test]
    async fn version_available_immediately_after_claim() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Claim the document (should initialize version to 1)
        tracker
            .try_claim_for_open(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Version should be available immediately — no need for register_opened_document
        let version = tracker
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert_eq!(
            version,
            Some(2),
            "Version should be available immediately after claim (1 → 2)"
        );
    }

    /// A claim seeds the version, and the text is put on record, before the
    /// didOpen is sent, so neither may show as something the server was sent;
    /// the confirmed open does.
    #[tokio::test]
    async fn last_sent_is_absent_until_the_open_is_confirmed() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let conn = ConnectionKey::for_server("lua");
        let uri_string = virtual_uri.to_uri_string();

        assert!(tracker.try_claim_for_open(&virtual_uri, &conn).await);
        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 1".into(), DID_OPEN_VERSION);
        assert_eq!(
            tracker.last_sent(&uri_string, &conn, tracker.connection_generation(&conn)),
            None
        );

        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        let sent = tracker
            .last_sent(&uri_string, &conn, tracker.connection_generation(&conn))
            .expect("recorded");
        assert_eq!(sent.version(), DID_OPEN_VERSION);
        assert!(sent.is_text("local x = 1"));
        assert!(!sent.is_text("local x = 2"));
        assert_eq!(
            tracker.last_sent(&uri_string, &ConnectionKey::for_server("other"), 0),
            None,
            "another connection was sent nothing"
        );
    }

    /// The version moves on before the didChange is sent. Between the two,
    /// and for good when the send is dropped, the server has what it was sent
    /// before: that text goes with its own version, never with the one that
    /// did not go out.
    #[tokio::test]
    async fn last_sent_pairs_the_version_with_its_own_text() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let conn = ConnectionKey::for_server("lua");
        let uri_string = virtual_uri.to_uri_string();
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 1".into(), DID_OPEN_VERSION);
        let still_opened = || {
            let sent = tracker
                .last_sent(&uri_string, &conn, tracker.connection_generation(&conn))
                .expect("recorded");
            assert_eq!(sent.version(), DID_OPEN_VERSION);
            assert!(sent.is_text("local x = 1"));
            assert!(!sent.is_text("local x = 2"));
        };

        let dropped = tracker
            .increment_version_if_content_changed(&virtual_uri, &conn, "local x = 2")
            .await
            .expect("content changed");
        assert_eq!(dropped.version, 2);
        still_opened();
        tracker.record_and_queue(
            &virtual_uri,
            &conn,
            "local x = 2".into(),
            dropped,
            || (),
            |_| false,
        );
        still_opened();

        let version = tracker
            .increment_version_if_content_changed(&virtual_uri, &conn, "local x = 3")
            .await
            .expect("content changed")
            .version;
        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 3".into(), version);
        let sent = tracker
            .last_sent(&uri_string, &conn, tracker.connection_generation(&conn))
            .expect("recorded");
        assert_eq!(sent.version(), 3);
        assert!(sent.is_text("local x = 3"));
    }

    /// A purge does not wait for a send of the process it retires, so that send
    /// may be recorded after it. The transition lock keeps the replacement from
    /// opening the document before that, so its didOpen replaces the record: at
    /// no point does the retired process's text pass for text the replacement
    /// was sent.
    #[tokio::test]
    async fn last_sent_does_not_vouch_for_a_send_from_before_a_respawn() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        let version = tracker
            .increment_version_if_content_changed(&virtual_uri, &conn, "local x = 2")
            .await
            .expect("content changed")
            .version;

        let retired = tracker.connection_generation(&conn);
        tracker.purge_connection(&conn).await;
        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 2".into(), version);

        let uri_string = virtual_uri.to_uri_string();
        let current = tracker.connection_generation(&conn);
        assert_eq!(tracker.last_sent(&uri_string, &conn, current), None);

        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 1".into(), DID_OPEN_VERSION);
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        let sent = tracker
            .last_sent(&uri_string, &conn, current)
            .expect("the replacement was sent its own didOpen");
        assert_eq!(sent.version(), DID_OPEN_VERSION);
        assert!(!sent.is_text("local x = 2"));
        assert_eq!(tracker.last_sent(&uri_string, &conn, retired), None);
    }

    /// A close takes the document off the connection before its record goes.
    #[tokio::test]
    async fn last_sent_is_absent_once_the_document_is_being_closed() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 1".into(), DID_OPEN_VERSION);

        tracker.remove_host_virtual_docs(&host_uri).await;
        assert_eq!(
            tracker.last_sent(
                &virtual_uri.to_uri_string(),
                &conn,
                tracker.connection_generation(&conn)
            ),
            None
        );
    }

    /// Test that unclaim_document removes the version entry.
    ///
    /// When a didOpen send fails and we unclaim, the version entry must also
    /// be cleaned up so that increment_document_version returns None.
    #[tokio::test]
    async fn unclaim_removes_version_entry() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Claim (initializes version) then unclaim (should remove version)
        tracker
            .try_claim_for_open(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        tracker
            .rollback_open_claim(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Version should no longer exist
        let version = tracker
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert!(version.is_none(), "Version should be removed after unclaim");
    }

    #[tokio::test]
    async fn rolling_back_pending_connection_preserves_other_open_connection() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/shared.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let opened = ConnectionKey::for_server("opened");
        let pending = ConnectionKey::for_server("pending");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &opened)
            .await;
        assert!(tracker.try_claim_for_open(&virtual_uri, &pending).await);

        tracker
            .rollback_open_claim(&host_uri, &virtual_uri, &pending)
            .await;

        assert!(tracker.is_document_opened(&virtual_uri));
        assert_eq!(
            tracker.get_all_connections_for_virtual_uri(&virtual_uri),
            vec![opened]
        );
    }

    // ========================================
    // increment_document_version tests
    // ========================================

    /// Test that increment_document_version returns None for unopened document.
    #[tokio::test]
    async fn increment_document_version_returns_none_for_unopened() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Document was never registered via register_opened_document
        let version = tracker
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert!(
            version.is_none(),
            "increment_document_version should return None for unopened document"
        );
    }

    /// Test that increment_document_version increments and returns new version.
    #[tokio::test]
    async fn increment_document_version_increments_after_open() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Open the document (sets version to 1)
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // First increment: 1 -> 2
        let version = tracker
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert_eq!(version, Some(2), "First increment should return 2");

        // Second increment: 2 -> 3
        let version = tracker
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert_eq!(version, Some(3), "Second increment should return 3");
    }

    #[tokio::test]
    async fn increment_version_if_content_changed_skips_unchanged_content() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;

        // First call bumps (1 -> 2). The caller records the fingerprint only after a
        // confirmed send.
        assert_eq!(
            tracker
                .increment_version_if_content_changed(&virtual_uri, &conn, "local x = 1")
                .await
                .map(ContentChange::version),
            Some(2),
            "first didChange sends and bumps the version"
        );
        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 1".into(), 2);
        // Same content now recorded-as-sent → skip (no bump, no re-send).
        assert_eq!(
            tracker
                .increment_version_if_content_changed(&virtual_uri, &conn, "local x = 1")
                .await
                .map(ContentChange::version),
            None,
            "unchanged content must skip the re-send once recorded as sent"
        );
        // Changed content → bump again (2 -> 3).
        assert_eq!(
            tracker
                .increment_version_if_content_changed(&virtual_uri, &conn, "local x = 2")
                .await
                .map(ContentChange::version),
            Some(3),
            "changed content sends and bumps"
        );
    }

    #[test]
    fn the_held_text_changes_generation_only_with_the_text() {
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        assert!(tracker.held_text(&uri, &conn).is_none());

        tracker.record_sent_for_test(&virtual_uri, &conn, "a".into(), 1);
        let first = tracker.held_text(&uri, &conn).unwrap();
        assert!(first.map.is_none());
        assert_eq!(first.version, 1);
        assert!(!tracker.ever_held_prepared());

        // The same text held with a map: same coordinates, another mapping.
        let mapped = apply_prepare_result("a", &VirtualLayout::single("a"), None)
            .unwrap()
            .map;
        let sent = SentText {
            text: "a",
            map: Some(&mapped),
        };
        tracker.record_sent_for_test(&virtual_uri, &conn, sent, 2);
        let remapped = tracker.held_text(&uri, &conn).unwrap();
        assert_eq!(remapped.generation, first.generation);
        assert_eq!(remapped.version, 2);
        assert!(Arc::ptr_eq(remapped.map.as_ref().unwrap(), &mapped));
        assert!(tracker.ever_held_prepared());
        // Under another map: likewise.
        let other = apply_prepare_result("a", &VirtualLayout::single("a"), None)
            .unwrap()
            .map;
        tracker.record_sent_for_test(
            &virtual_uri,
            &conn,
            SentText {
                text: "a",
                map: Some(&other),
            },
            2,
        );
        assert_eq!(
            tracker.held_text(&uri, &conn).unwrap().generation,
            remapped.generation
        );

        tracker.record_sent_for_test(&virtual_uri, &conn, "b".into(), 3);
        let changed = tracker.held_text(&uri, &conn).unwrap();
        assert!(changed.generation > first.generation);
        assert!(changed.generation <= tracker.held_through());
        assert!(changed.map.is_none());

        // What went out is the prepared text; what a server-initiated edit is
        // checked against is the virtual text it was prepared from.
        let sent = SentText {
            text: "prepared",
            map: Some(&mapped),
        };
        tracker.record_sent_for_test(&virtual_uri, &conn, sent, 4);
        let sent = SentContent::from(&tracker.held_text(&uri, &conn).unwrap());
        assert_eq!(sent.version(), 4);
        assert!(sent.is_text("a"));
        assert!(!sent.is_text("prepared"));
    }

    /// An inbound edit read while a peer's `null` answer held a prepared
    /// text identical to the one as is, placed after the pair lost its peer
    /// and the same text was held as is again: the watermark it was read
    /// under no longer covers what is held, so it places nowhere rather
    /// than as is (where the refusal of prepared edits would not see it).
    #[test]
    fn an_edit_read_under_a_prepared_text_places_nowhere_once_it_is_held_as_is() {
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        let mapped = apply_prepare_result("a", &VirtualLayout::single("a"), None)
            .unwrap()
            .map;
        tracker.record_sent_for_test(
            &virtual_uri,
            &conn,
            SentText {
                text: "a",
                map: Some(&mapped),
            },
            1,
        );
        let read = tracker.observe_through(0);
        let generation = tracker.held_text(&uri, &conn).unwrap().generation;
        tracker.record_sent_for_test(&virtual_uri, &conn, "a".into(), 1);
        assert!(matches!(
            tracker.presentation(&uri, &conn, read, RegionPrepare::default(), "a"),
            Presentation::Unavailable
        ));
        // A push read then is in the same coordinates, and still places.
        let pushed = super::super::Observed::Read {
            generation: Some(generation),
            prepared: true,
            stale_version: false,
            incarnation: 0,
        };
        assert!(matches!(
            tracker.presentation(&uri, &conn, pushed, RegionPrepare::default(), "a"),
            Presentation::AsIs
        ));
    }

    /// An inbound edit from a connection whose records were purged (it
    /// retired while another server keeps the document open), read before
    /// or after the purge: about a document it held prepared it places
    /// nowhere; about one it only held as is it places as before.
    #[tokio::test]
    async fn an_edit_from_a_purged_connection_places_by_what_it_held() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let prepared_doc = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let plain_doc = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_1);
        let key = ConnectionKey::for_server("a");
        let map = prepared_text("  a");
        tracker.record_sent_for_test(
            &prepared_doc,
            &key,
            SentText {
                text: "a",
                map: Some(&map),
            },
            1,
        );
        tracker.record_sent_for_test(&plain_doc, &key, "  b".into(), 1);
        let read_before = tracker.observe_through(0);
        tracker.purge_connection(&key).await;
        let read_after = tracker.observe_through(0);
        for read in [read_before, read_after] {
            let ask = |doc: &VirtualDocumentUri, text| {
                tracker.presentation(
                    &doc.to_uri_string(),
                    &key,
                    read,
                    RegionPrepare::default(),
                    text,
                )
            };
            assert!(matches!(
                ask(&prepared_doc, "  a"),
                Presentation::Unavailable
            ));
            assert!(matches!(ask(&plain_doc, "  b"), Presentation::AsIs));
        }
    }

    /// Coordinates a retired process sent, read after its replacement under
    /// the same connection recorded the document again — held as is, or
    /// prepared under another map — place nowhere: the record is the
    /// replacement's. The replacement's own place through it.
    #[tokio::test]
    async fn coordinates_from_a_retired_process_never_place_through_its_replacement() {
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let doc = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = doc.to_uri_string();
        let key = ConnectionKey::for_server("a");
        for replaced_prepared in [false, true] {
            let tracker = DocumentTracker::new();
            let retired = tracker.connection_generation(&key);
            let map = prepared_text("  a");
            tracker.record_sent_for_test(
                &doc,
                &key,
                SentText {
                    text: "a",
                    map: Some(&map),
                },
                1,
            );
            tracker.purge_connection(&key).await;
            let current = tracker.connection_generation(&key);
            let replacement_map = prepared_text("  a");
            if replaced_prepared {
                tracker.record_sent_for_test(
                    &doc,
                    &key,
                    SentText {
                        text: "a",
                        map: Some(&replacement_map),
                    },
                    1,
                );
            } else {
                tracker.record_sent_for_test(&doc, &key, "  a".into(), 1);
            }
            let ask = |observed| {
                tracker.presentation(&uri, &key, observed, RegionPrepare::default(), "  a")
            };
            for incarnation in [retired, current] {
                let reads = [
                    tracker.observe_through(incarnation),
                    tracker.observe(&uri, &key, incarnation, Some(1)),
                ];
                for read in reads {
                    let placed = ask(read);
                    if incarnation == retired {
                        assert!(
                            matches!(placed, Presentation::Unavailable),
                            "{read:?} placed {placed:?}"
                        );
                        assert!(tracker.sent_by_retired(&key, read));
                    } else {
                        assert!(
                            match &placed {
                                Presentation::AsIs => !replaced_prepared,
                                Presentation::Prepared(map) =>
                                    replaced_prepared && Arc::ptr_eq(map, &replacement_map),
                                Presentation::Unavailable => false,
                            },
                            "{read:?} placed {placed:?}"
                        );
                        assert!(!tracker.sent_by_retired(&key, read));
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn an_unchanged_text_is_held_again_under_its_new_map() {
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        tracker.record_sent_for_test(&virtual_uri, &conn, "a".into(), 1);
        let first = tracker.held_text(&uri, &conn).unwrap();
        let mapped = apply_prepare_result("a", &VirtualLayout::single("a"), None)
            .unwrap()
            .map;
        let sent = SentText {
            text: "a",
            map: Some(&mapped),
        };

        // The same text under a map: no send, the record takes the map and
        // keeps its generation and version.
        assert_eq!(
            tracker
                .increment_version_if_content_changed(&virtual_uri, &conn, sent)
                .await
                .map(ContentChange::version),
            None
        );
        let remapped = tracker.held_text(&uri, &conn).unwrap();
        assert!(Arc::ptr_eq(remapped.map.as_ref().unwrap(), &mapped));
        assert_eq!(remapped.generation, first.generation);
        assert_eq!(remapped.version, first.version);
        assert_eq!(remapped.as_is_since, 0);

        // And back as is: the same generation, held as is since then.
        assert_eq!(
            tracker
                .increment_version_if_content_changed(&virtual_uri, &conn, "a")
                .await
                .map(ContentChange::version),
            None
        );
        let as_is = tracker.held_text(&uri, &conn).unwrap();
        assert!(as_is.map.is_none());
        assert_eq!(as_is.generation, remapped.generation);
        assert!(as_is.as_is_since > remapped.generation);

        // Another text is a send, which alone records it.
        assert!(
            tracker
                .increment_version_if_content_changed(&virtual_uri, &conn, "b")
                .await
                .is_some()
        );
        assert_eq!(
            tracker.held_text(&uri, &conn).unwrap().fingerprint,
            first.fingerprint
        );
    }

    fn prepared_text(text: &str) -> Arc<PreparedMap> {
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        apply_prepare_result(text, &VirtualLayout::single(text), None)
            .unwrap()
            .map
    }

    /// [`prepared_text`] sharing `revocation`, as the registry gives maps
    /// answered for one input out.
    fn revocable_text(
        text: &str,
        revocation: &Arc<crate::lsp::bridge::protocol::Revocation>,
    ) -> Arc<PreparedMap> {
        let mut map = prepared_text(text);
        Arc::get_mut(&mut map)
            .unwrap()
            .set_revocation(Arc::clone(revocation));
        map
    }

    /// The same text held again under another answer alike in coordinates
    /// (prepared again after the first was revoked) wakes the requests
    /// waiting on what the connection holds: one built on the new answer
    /// waits for exactly that.
    #[tokio::test]
    async fn another_answer_alike_in_coordinates_wakes_waiting_requests() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        let revocation = Arc::default();
        let first = revocable_text("a", &revocation);
        tracker.record_sent_for_test(
            &virtual_uri,
            &conn,
            SentText {
                text: "a",
                map: Some(&first),
            },
            1,
        );
        revocation.revoke(u64::MAX - 1);
        let second = prepared_text("a");
        assert!(PreparedMap::same_coordinates(Some(&first), Some(&second)));
        let _waiting = tracker.wait_for_held_changes();
        let changed = tracker.held_changed();
        tokio::pin!(changed);
        changed.as_mut().enable();
        assert_eq!(
            tracker
                .increment_version_if_content_changed(
                    &virtual_uri,
                    &conn,
                    SentText {
                        text: "a",
                        map: Some(&second),
                    },
                )
                .await
                .map(ContentChange::version),
            None
        );
        tokio::time::timeout(std::time::Duration::from_secs(1), changed)
            .await
            .expect("woken");
        let held = tracker
            .held_text(&virtual_uri.to_uri_string(), &conn)
            .unwrap();
        assert!(Arc::ptr_eq(held.map.as_ref().unwrap(), &second));
    }

    /// An answer for another input — an undo back to a text answered before
    /// the edit, alike in the text it sends — is held again whenever it was
    /// taken: the rule against moving backwards is per input.
    #[tokio::test]
    async fn an_older_answer_for_another_input_is_held_again() {
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result_at};
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        let answer = |taken| {
            let mut map = apply_prepare_result_at("a", &VirtualLayout::single("a"), None, taken)
                .unwrap()
                .map;
            Arc::get_mut(&mut map)
                .unwrap()
                .set_revocation(Arc::default());
            map
        };
        let undone = answer(10);
        let edited = answer(30);
        tracker.record_sent_for_test(
            &virtual_uri,
            &conn,
            SentText {
                text: "a",
                map: Some(&edited),
            },
            1,
        );
        assert!(
            tracker
                .increment_version_if_content_changed(
                    &virtual_uri,
                    &conn,
                    SentText {
                        text: "a",
                        map: Some(&undone),
                    },
                )
                .await
                .is_none()
        );
        let held = tracker.held_text(&uri, &conn).unwrap();
        assert!(Arc::ptr_eq(held.map.as_ref().unwrap(), &undone));
    }

    /// An older answer alike in coordinates is never held again over a
    /// newer one (a stale pass or a snapshot repair carrying it): revoked
    /// alone later, it would leave the connection presenting nothing though
    /// the newer answer still stands.
    #[tokio::test]
    async fn an_older_alike_answer_is_never_held_over_a_newer_one() {
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result_at};
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        let revocation: Arc<crate::lsp::bridge::protocol::Revocation> = Arc::default();
        let at = |taken| {
            let mut map = apply_prepare_result_at("a", &VirtualLayout::single("a"), None, taken)
                .unwrap()
                .map;
            Arc::get_mut(&mut map)
                .unwrap()
                .set_revocation(Arc::clone(&revocation));
            map
        };
        let older = at(10); // epoch e1 answer, carried by a stale pass/snapshot
        let newer = at(30); // epoch e3 answer, the one that stands
        tracker.record_sent_for_test(
            &virtual_uri,
            &conn,
            SentText {
                text: "a",
                map: Some(&newer),
            },
            1,
        );
        // The stale sender (a lifecycle pass parked on an await, or a
        // request's snapshot repair) re-holds the same text under the older map.
        assert!(
            tracker
                .increment_version_if_content_changed(
                    &virtual_uri,
                    &conn,
                    SentText {
                        text: "a",
                        map: Some(&older)
                    },
                )
                .await
                .is_none()
        );
        // Nor when the same text is sent again under it.
        tracker.record_sent_for_test(
            &virtual_uri,
            &conn,
            SentText {
                text: "a",
                map: Some(&older),
            },
            2,
        );
        let held = tracker.held_text(&uri, &conn).unwrap();
        assert!(Arc::ptr_eq(held.map.as_ref().unwrap(), &newer));
        assert_eq!(held.version, 2);
        // An e2 attempt taken at 20 now publishes its failure.
        revocation.revoke(20);
        assert!(!newer.revoked());
        let shown = tracker.presentation(
            &uri,
            &conn,
            super::super::Observed::Now,
            RegionPrepare {
                prepared: true,
                failed: false,
            },
            "a",
        );
        assert!(
            matches!(shown, super::super::Presentation::Prepared(_)),
            "the connection holds text the standing answer describes, got {shown:?}"
        );
    }

    /// A text from an answer revoked since it was admitted (across an
    /// await) is neither recorded nor sent, however it is sent: what the
    /// connection holds stays.
    #[tokio::test]
    async fn a_revoked_answer_is_neither_recorded_nor_sent() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        tracker.record_sent_for_test(&virtual_uri, &conn, "a".into(), 1);
        let before = tracker.held_text(&uri, &conn).unwrap();
        let revocation = Arc::default();
        let revoked = revocable_text("b", &revocation);
        revocation.revoke(u64::MAX - 1);
        let sent = std::cell::Cell::new(false);
        assert_eq!(
            tracker.record_and_queue(
                &virtual_uri,
                &conn,
                SentText {
                    text: "b",
                    map: Some(&revoked),
                },
                ContentChange {
                    version: 2,
                    fingerprint: content_fingerprint("b"),
                },
                || sent.set(true),
                |_| true,
            ),
            None
        );
        assert!(!sent.get());
        let after = tracker.held_text(&uri, &conn).unwrap();
        assert_eq!(after.generation, before.generation);
        assert!(after.map.is_none());
        // Nor is the same text held again under it.
        let same = revocable_text("a", &revocation);
        assert_eq!(
            tracker
                .increment_version_if_content_changed(
                    &virtual_uri,
                    &conn,
                    SentText {
                        text: "a",
                        map: Some(&same),
                    },
                )
                .await
                .map(ContentChange::version),
            None
        );
        assert!(tracker.held_text(&uri, &conn).unwrap().map.is_none());
    }

    #[test]
    fn preparing_one_document_changes_nothing_for_another() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let plain = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = plain.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        tracker.record_sent_for_test(&plain, &conn, "a".into(), 1);
        // A push naming the version before, read as an edit's didChange went
        // out.
        let stale = tracker.observe(&uri, &conn, 0, Some(0));
        tracker.record_sent_for_test(&plain, &conn, "b".into(), 2);
        let ask =
            |observed| tracker.presentation(&uri, &conn, observed, RegionPrepare::default(), "b");
        let before = (
            ask(stale),
            ask(Observed::Through {
                generation: 0,
                incarnation: 0,
            }),
        );
        assert!(matches!(before, (Presentation::AsIs, Presentation::AsIs)));

        // Another document is prepared.
        let other = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_1);
        let map = prepared_text("c");
        tracker.record_sent_for_test(
            &other,
            &conn,
            SentText {
                text: "c",
                map: Some(&map),
            },
            1,
        );
        assert!(tracker.ever_held_prepared());
        let stale = tracker.observe(&uri, &conn, 0, Some(0));
        assert!(matches!(
            (
                ask(stale),
                ask(Observed::Through {
                    generation: 0,
                    incarnation: 0
                })
            ),
            (Presentation::AsIs, Presentation::AsIs)
        ));
    }

    /// A server that publishes only what changed sends nothing after an
    /// edit its diagnostics stay the same through: the push it sent before
    /// is all there will be. It keeps placing, through the map of the text
    /// it was read under, however many texts are sent since, until a push
    /// read under a newer text takes its place.
    #[test]
    fn a_push_outlives_the_prepared_text_it_was_read_under() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        let prepared = RegionPrepare {
            prepared: true,
            failed: false,
        };
        let send = |text: &str, version| {
            let map = prepared_text(text);
            tracker.record_sent_for_test(
                &virtual_uri,
                &conn,
                SentText {
                    text,
                    map: Some(&map),
                },
                version,
            );
            map
        };
        let placed_through = |observed, virtual_text: &str, map: &Arc<PreparedMap>| match tracker
            .presentation(&uri, &conn, observed, prepared, virtual_text)
        {
            Presentation::Prepared(placed) => Arc::ptr_eq(&placed, map),
            _ => false,
        };

        let first = send("a\nb", 1);
        let pushed = tracker.observe(&uri, &conn, 0, Some(1));
        assert!(placed_through(pushed, "a\nb", &first));
        // The region was edited, and its answer is still awaited.
        assert!(placed_through(pushed, "a\nc", &first));
        // The new text is sent, then another.
        send("a\nc", 2);
        assert!(placed_through(pushed, "a\nc", &first));
        let third = send("a\nd", 3);
        assert!(placed_through(pushed, "a\nd", &first));

        // A push read under the newest text places through that one, and
        // the texts after it keep it instead.
        let newer = tracker.observe(&uri, &conn, 0, Some(3));
        assert!(placed_through(newer, "a\nd", &third));
        send("a\ne", 4);
        assert!(placed_through(newer, "a\ne", &third));
        assert!(matches!(
            tracker.presentation(&uri, &conn, pushed, prepared, "a\ne"),
            Presentation::Unavailable
        ));
    }

    /// The same prepared text held again under another map (its block was
    /// re-indented, say) reaches no server, so none publishes again: the
    /// push read under it follows the newer map, and keeps to it once
    /// another text is sent. Translated once, as it arrived, it would stay
    /// where the first map put it.
    #[test]
    fn a_push_places_through_the_map_its_text_was_last_held_with() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        let send = |text: &str, map: &Arc<PreparedMap>| {
            tracker.record_sent_for_test(
                &virtual_uri,
                &conn,
                SentText {
                    text,
                    map: Some(map),
                },
                1,
            );
        };
        let placed_through = |observed, map: &Arc<PreparedMap>| match tracker.presentation(
            &uri,
            &conn,
            observed,
            RegionPrepare::default(),
            "a",
        ) {
            Presentation::Prepared(placed) => Arc::ptr_eq(&placed, map),
            _ => false,
        };
        let (first, second) = (prepared_text("a"), prepared_text("a"));
        send("a", &first);
        let pushed = tracker.observe(&uri, &conn, 0, Some(1));
        assert!(placed_through(pushed, &first));
        send("a", &second);
        assert!(placed_through(pushed, &second));
        send("b", &prepared_text("b"));
        assert!(placed_through(pushed, &second));
    }

    #[test]
    fn only_a_push_read_under_a_prepared_text_places_once_it_is_replaced() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        let map = prepared_text("  a");
        tracker.record_sent_for_test(
            &virtual_uri,
            &conn,
            SentText {
                text: "  a",
                map: Some(&map),
            },
            1,
        );
        let pushed = tracker.observe(&uri, &conn, 0, Some(1));
        let edit = tracker.observe_through(0);
        for read in [pushed, edit] {
            assert!(matches!(
                tracker.presentation(&uri, &conn, read, RegionPrepare::default(), "  a"),
                Presentation::Prepared(_)
            ));
        }
        // The pair lost its peer: the virtual text goes out as is. The
        // push stands until its server replaces it, through the map of the
        // text it was read under; the edit is the replaced text's.
        tracker.record_sent_for_test(&virtual_uri, &conn, "  a\n".into(), 2);
        match tracker.presentation(&uri, &conn, pushed, RegionPrepare::default(), "  a\n") {
            Presentation::Prepared(placed) => assert!(Arc::ptr_eq(&placed, &map)),
            other => panic!("expected the replaced text's map, got {other:?}"),
        }
        assert!(matches!(
            tracker.presentation(&uri, &conn, edit, RegionPrepare::default(), "  a\n"),
            Presentation::Unavailable
        ));
        // A push naming the prepared text's version, read after it was
        // replaced.
        let late = tracker.observe(&uri, &conn, 0, Some(1));
        assert!(matches!(
            tracker.presentation(&uri, &conn, late, RegionPrepare::default(), "  a\n"),
            Presentation::Unavailable
        ));
        // One for the text it holds places as is.
        let current = tracker.observe(&uri, &conn, 0, Some(2));
        assert!(matches!(
            tracker.presentation(&uri, &conn, current, RegionPrepare::default(), "  a\n"),
            Presentation::AsIs
        ));
    }

    #[tokio::test]
    async fn coordinates_from_a_prepared_text_place_nowhere_once_its_document_closed() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        let map = prepared_text("a");
        tracker.record_sent_for_test(
            &virtual_uri,
            &conn,
            SentText {
                text: "a",
                map: Some(&map),
            },
            1,
        );
        let pushed = tracker.observe(&uri, &conn, 0, None);
        tracker.untrack_document(&virtual_uri, &conn).await;
        assert!(tracker.held_text(&uri, &conn).is_none());
        assert!(matches!(
            tracker.presentation(&uri, &conn, pushed, RegionPrepare::default(), "a"),
            Presentation::Unavailable
        ));
        // Nor does one read once the record went: the connection held a
        // prepared text of it.
        let late = tracker.observe(&uri, &conn, 0, None);
        assert!(matches!(
            tracker.presentation(&uri, &conn, late, RegionPrepare::default(), "a"),
            Presentation::Unavailable
        ));
    }

    /// Once anything was prepared, a document no prepared text of which its
    /// connection ever held stamps its pushes alike across its sends: the
    /// same diagnostics pushed again are no change.
    #[test]
    fn an_uninvolved_document_observes_alike_across_sends() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let involved = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let other = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_1);
        let conn = ConnectionKey::for_server("lua");
        let map = prepared_text("a");
        tracker.record_sent_for_test(
            &involved,
            &conn,
            SentText {
                text: "a",
                map: Some(&map),
            },
            1,
        );
        let uri = other.to_uri_string();
        tracker.record_sent_for_test(&other, &conn, "x".into(), 1);
        let first = tracker.observe(&uri, &conn, 0, Some(1));
        tracker.record_sent_for_test(&other, &conn, "y".into(), 2);
        assert_eq!(tracker.observe(&uri, &conn, 0, Some(2)), first);
        assert_eq!(first, Observed::AsIsThen);
    }

    #[tokio::test]
    async fn a_closed_host_takes_its_documents_prepared_history_with_it() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        let map = prepared_text("a");
        tracker.record_sent_for_test(
            &virtual_uri,
            &conn,
            SentText {
                text: "a",
                map: Some(&map),
            },
            1,
        );
        // Its region closed before the host.
        tracker.untrack_document(&virtual_uri, &conn).await;
        tracker.forget_prepared_history(&url_to_uri(&host_uri));
        // Reopened as is under the same region id: nothing prepared involved.
        tracker.record_sent_for_test(&virtual_uri, &conn, "a".into(), 1);
        assert_eq!(tracker.observe(&uri, &conn, 0, Some(1)), Observed::AsIsThen);
    }

    #[test]
    fn a_send_finds_its_text_on_record_and_takes_it_back_unless_queued() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        tracker.record_sent_for_test(&virtual_uri, &conn, "a".into(), 1);
        let before = tracker.held_text(&uri, &conn).unwrap();

        // On record while it is queued, and taken back when it is not.
        let seen = tracker.record_and_queue(
            &virtual_uri,
            &conn,
            "b".into(),
            ContentChange {
                version: 2,
                fingerprint: content_fingerprint("b"),
            },
            || {
                assert!(
                    tracker.document_fingerprints.try_lock().is_err(),
                    "the send is queued under the lock readers take"
                );
                false
            },
            |queued| *queued,
        );
        assert_eq!(seen, Some(false));
        let after = tracker.held_text(&uri, &conn).unwrap();
        assert_eq!(after.fingerprint, before.fingerprint);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.version, 1);

        // A first send not queued leaves nothing on record.
        let other = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_1);
        let _ = tracker.record_and_queue(
            &other,
            &conn,
            "c".into(),
            ContentChange::opening("c", DID_OPEN_VERSION),
            || (),
            |_| false,
        );
        assert!(tracker.held_text(&other.to_uri_string(), &conn).is_none());
    }

    #[tokio::test]
    async fn downstream_holds_only_content_sent_before_the_read() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        assert!(
            !tracker.downstream_holds(&uri, "local x = 1", &conn, tracker.sync_sequence()),
            "a document the connection was never sent is not held"
        );

        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 1".into(), 2);
        let sent_by = tracker.sync_sequence();
        assert!(tracker.downstream_holds(&uri, "local x = 1", &conn, sent_by));
        assert!(
            !tracker.downstream_holds(&uri, "local x = 2", &conn, sent_by),
            "live content that was never sent is not held"
        );

        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 2".into(), 3);
        assert!(
            !tracker.downstream_holds(&uri, "local x = 2", &conn, sent_by),
            "a text recorded after the read may have reached the server after the request"
        );
    }

    #[tokio::test]
    async fn downstream_holds_judges_only_the_answering_connection() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let current = ConnectionKey::for_server("lua");
        let lagging = ConnectionKey::for_server("lua-other");
        for conn in [&current, &lagging] {
            tracker
                .register_opened_document(&host_uri, &virtual_uri, conn)
                .await;
        }
        tracker.record_sent_for_test(&virtual_uri, &lagging, "local x = 1".into(), 2);
        tracker.record_sent_for_test(&virtual_uri, &current, "local x = 2".into(), 2);
        let sent_by = tracker.sync_sequence();

        assert!(
            tracker.downstream_holds(&uri, "local x = 2", &current, sent_by),
            "another connection lagging behind does not taint this one's answer"
        );
        assert!(
            !tracker.downstream_holds(&uri, "local x = 2", &lagging, sent_by),
            "the lagging connection's own answer is still refused"
        );
    }

    #[tokio::test]
    async fn downstream_holds_fails_for_a_record_without_an_open_document() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;
        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 1".into(), 2);

        // A respawn purge, then a send of the retired process recorded after it.
        tracker.purge_connection(&conn).await;
        tracker.record_sent_for_test(&virtual_uri, &conn, "local x = 1".into(), 3);
        assert!(
            !tracker.downstream_holds(&uri, "local x = 1", &conn, tracker.sync_sequence()),
            "a replacement process under the same key never received this text"
        );
    }

    #[tokio::test]
    async fn a_dropped_didchange_self_heals_because_the_fingerprint_is_not_recorded() {
        // The fingerprint is recorded only on a confirmed send. If a send is dropped
        // (`record_and_queue` takes it back), the same content must still
        // re-send on the next edit — otherwise the server keeps stale content (#422).
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let conn = ConnectionKey::for_server("lua");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &conn)
            .await;

        // Send bumps (1 -> 2) but we do NOT record it (the send was dropped).
        assert_eq!(
            tracker
                .increment_version_if_content_changed(&virtual_uri, &conn, "local x = 1")
                .await
                .map(ContentChange::version),
            Some(2),
        );
        // Same content re-sends (bumps again) because no fingerprint was recorded.
        assert_eq!(
            tracker
                .increment_version_if_content_changed(&virtual_uri, &conn, "local x = 1")
                .await
                .map(ContentChange::version),
            Some(3),
            "a dropped send must self-heal: identical content re-sends, not skips"
        );
    }

    #[tokio::test]
    async fn increment_version_if_content_changed_returns_none_for_unregistered() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        // Never opened for this connection: no version registered, so no send — and
        // no fingerprint recorded (so a later open + same content still sends once).
        assert_eq!(
            tracker
                .increment_version_if_content_changed(
                    &virtual_uri,
                    &ConnectionKey::for_server("lua"),
                    "local x = 1",
                )
                .await
                .map(ContentChange::version),
            None,
        );
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert_eq!(
            tracker
                .increment_version_if_content_changed(
                    &virtual_uri,
                    &ConnectionKey::for_server("lua"),
                    "local x = 1",
                )
                .await
                .map(ContentChange::version),
            Some(2),
            "after registration the first send goes through even with the same content"
        );
    }

    // ========================================
    // untrack_document tests
    // ========================================

    /// Test that untrack_document removes from document_versions.
    #[tokio::test]
    async fn untrack_document_removes_from_versions() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Open the document
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Verify version exists
        let version = tracker
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert!(
            version.is_some(),
            "Document should have version before untrack"
        );

        // Untrack the document
        tracker
            .untrack_document(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Version should no longer exist
        let version = tracker
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert!(
            version.is_none(),
            "Document should not have version after untrack"
        );
    }

    /// Test that untrack_document removes from opened_documents.
    #[tokio::test]
    async fn untrack_document_removes_from_opened() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Register as opened (sets version + host mapping + opened state)
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert!(
            tracker.is_document_opened(&virtual_uri),
            "Document should be opened before untrack"
        );

        // Untrack the document
        tracker
            .untrack_document(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Should no longer be marked as opened
        assert!(
            !tracker.is_document_opened(&virtual_uri),
            "Document should not be opened after untrack"
        );
    }

    /// Test that untrack_document does NOT remove from host_to_virtual.
    ///
    /// The host_to_virtual cleanup is handled separately by remove_host_virtual_docs
    /// or remove_matching_virtual_docs, which are called before untrack_document.
    #[tokio::test]
    async fn untrack_document_does_not_remove_from_host_to_virtual() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Open the document (adds to host_to_virtual)
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Untrack the document
        tracker
            .untrack_document(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // host_to_virtual should still have the entry
        let host_map = tracker.host_to_virtual.lock().await;
        let docs = host_map.get(&host_uri);
        assert!(
            docs.is_some() && !docs.unwrap().is_empty(),
            "untrack_document should NOT remove from host_to_virtual"
        );
    }

    // ========================================
    // remove_matching_virtual_docs tests
    // ========================================

    #[tokio::test]
    async fn remove_replaced_virtual_docs_removes_old_language_uri_for_stable_region() {
        let tracker = DocumentTracker::new();
        let host_uri = test_host_uri("canonical_language_change");
        let old_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let sibling_uri =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_PYTHON_0);
        let connection = ConnectionKey::for_server("server");
        tracker
            .register_opened_document(&host_uri, &old_uri, &connection)
            .await;
        tracker
            .register_opened_document(&host_uri, &sibling_uri, &connection)
            .await;

        let expected = std::collections::HashMap::from([(TEST_ULID_LUA_0, "python")]);
        let removed = tracker
            .remove_replaced_virtual_docs(&host_uri, &expected)
            .await;

        assert_eq!(removed.len(), 1);
        assert_eq!(
            removed[0].virtual_uri.to_uri_string(),
            old_uri.to_uri_string()
        );
        let remaining = tracker.host_virtual_docs(&host_uri).await;
        assert_eq!(remaining.len(), 1);
        assert_eq!(
            remaining[0].virtual_uri.to_uri_string(),
            sibling_uri.to_uri_string()
        );
    }

    #[tokio::test]
    async fn remove_matching_virtual_docs_removes_matching_docs() {
        let tracker = DocumentTracker::new();
        let host_uri = test_host_uri("phase3_take");

        // Register some virtual docs
        let virtual_uri_1 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let virtual_uri_2 =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", TEST_ULID_PYTHON_0);

        tracker
            .register_opened_document(&host_uri, &virtual_uri_1, &ConnectionKey::for_server("lua"))
            .await;
        tracker
            .register_opened_document(
                &host_uri,
                &virtual_uri_2,
                &ConnectionKey::for_server("python"),
            )
            .await;

        // Parse the ULIDs for matching
        let ulid_lua: ulid::Ulid = TEST_ULID_LUA_0.parse().unwrap();

        // Take only the Lua ULID
        let taken = tracker
            .remove_matching_virtual_docs(&host_uri, &[ulid_lua])
            .await;

        // Should return the Lua doc
        assert_eq!(taken.len(), 1, "Should take exactly one doc");
        assert_eq!(
            taken[0].virtual_uri.language(),
            "lua",
            "Should be the Lua doc"
        );
        assert_eq!(
            taken[0].virtual_uri.region_id(),
            TEST_ULID_LUA_0,
            "Should have the Lua ULID"
        );

        // Verify remaining docs in host_to_virtual
        let host_map = tracker.host_to_virtual.lock().await;
        let remaining = host_map.get(&host_uri).unwrap();
        assert_eq!(remaining.len(), 1, "Should have one remaining doc");
        assert_eq!(
            remaining[0].virtual_uri.language(),
            "python",
            "Python doc should remain"
        );
    }

    #[tokio::test]
    async fn remove_matching_virtual_docs_returns_empty_for_no_match() {
        let tracker = DocumentTracker::new();
        let host_uri = test_host_uri("phase3_no_match");

        // Register a virtual doc
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Try to take a different ULID
        let other_ulid: ulid::Ulid = TEST_ULID_LUA_1.parse().unwrap();
        let taken = tracker
            .remove_matching_virtual_docs(&host_uri, &[other_ulid])
            .await;

        assert!(taken.is_empty(), "Should return empty when no ULIDs match");

        // Original doc should still be there
        let host_map = tracker.host_to_virtual.lock().await;
        let remaining = host_map.get(&host_uri).unwrap();
        assert_eq!(remaining.len(), 1, "Original doc should remain");
    }

    #[tokio::test]
    async fn remove_matching_virtual_docs_returns_empty_for_unknown_host() {
        let tracker = DocumentTracker::new();
        let host_uri = test_host_uri("phase3_unknown_host");

        let ulid: ulid::Ulid = TEST_ULID_LUA_0.parse().unwrap();
        let taken = tracker
            .remove_matching_virtual_docs(&host_uri, &[ulid])
            .await;

        assert!(taken.is_empty(), "Should return empty for unknown host URI");
    }

    #[tokio::test]
    async fn remove_matching_virtual_docs_returns_empty_for_empty_ulids() {
        let tracker = DocumentTracker::new();
        let host_uri = test_host_uri("phase3_empty_ulids");

        // Register a virtual doc
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Take with empty ULID list (fast path)
        let taken = tracker.remove_matching_virtual_docs(&host_uri, &[]).await;

        assert!(taken.is_empty(), "Should return empty for empty ULID list");

        // Original doc should still be there
        let host_map = tracker.host_to_virtual.lock().await;
        let remaining = host_map.get(&host_uri).unwrap();
        assert_eq!(remaining.len(), 1, "Original doc should remain");
    }

    #[tokio::test]
    async fn remove_matching_virtual_docs_takes_multiple_docs() {
        let tracker = DocumentTracker::new();
        let host_uri = test_host_uri("phase3_multiple");

        // Register multiple virtual docs using VirtualDocumentUri for proper type safety
        let virtual_uri_1 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let virtual_uri_2 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_1);
        let virtual_uri_3 =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", TEST_ULID_PYTHON_0);

        tracker
            .register_opened_document(&host_uri, &virtual_uri_1, &ConnectionKey::for_server("lua"))
            .await;
        tracker
            .register_opened_document(&host_uri, &virtual_uri_2, &ConnectionKey::for_server("lua"))
            .await;
        tracker
            .register_opened_document(
                &host_uri,
                &virtual_uri_3,
                &ConnectionKey::for_server("python"),
            )
            .await;

        // Take both Lua ULIDs
        let ulid_1: ulid::Ulid = TEST_ULID_LUA_0.parse().unwrap();
        let ulid_2: ulid::Ulid = TEST_ULID_LUA_1.parse().unwrap();

        let taken = tracker
            .remove_matching_virtual_docs(&host_uri, &[ulid_1, ulid_2])
            .await;

        assert_eq!(taken.len(), 2, "Should take both Lua docs");

        // Verify Python doc remains
        let host_map = tracker.host_to_virtual.lock().await;
        let remaining = host_map.get(&host_uri).unwrap();
        assert_eq!(remaining.len(), 1, "Python doc should remain");
        assert_eq!(
            remaining[0].virtual_uri.language(),
            "python",
            "Remaining doc should be Python"
        );
    }

    // ========================================
    // unregister_virtual_doc tests
    // ========================================

    /// Test that unregister_virtual_doc removes the entry from host_to_virtual.
    ///
    /// This is the rollback path when register-before-send is used and
    /// the didOpen send fails. The host_to_virtual entry must be cleaned up.
    #[tokio::test]
    async fn unregister_virtual_doc_removes_entry() {
        let tracker = DocumentTracker::new();
        let host_uri = test_host_uri("unregister");
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Register then unregister
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        tracker
            .unregister_virtual_doc(&host_uri, &virtual_uri)
            .await;

        // host_to_virtual should be empty for this host
        let host_map = tracker.host_to_virtual.lock().await;
        let docs = host_map.get(&host_uri);
        assert!(
            docs.is_none() || docs.unwrap().is_empty(),
            "unregister_virtual_doc should remove the entry from host_to_virtual"
        );
    }

    /// Test that unregister_virtual_doc only removes the targeted entry.
    ///
    /// Other virtual documents for the same host should remain.
    #[tokio::test]
    async fn unregister_virtual_doc_preserves_other_entries() {
        let tracker = DocumentTracker::new();
        let host_uri = test_host_uri("unregister_partial");
        let vuri_0 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let vuri_1 = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_1);

        // Register two documents
        tracker
            .register_opened_document(&host_uri, &vuri_0, &ConnectionKey::for_server("lua"))
            .await;
        tracker
            .register_opened_document(&host_uri, &vuri_1, &ConnectionKey::for_server("lua"))
            .await;

        // Unregister only the first
        tracker.unregister_virtual_doc(&host_uri, &vuri_0).await;

        // Second should remain
        let host_map = tracker.host_to_virtual.lock().await;
        let docs = host_map.get(&host_uri).unwrap();
        assert_eq!(docs.len(), 1, "Should have exactly one remaining entry");
        assert_eq!(
            docs[0].virtual_uri.region_id(),
            TEST_ULID_LUA_1,
            "The remaining entry should be the second document"
        );
    }

    /// Test that unregister_virtual_doc is a no-op for unknown host.
    #[tokio::test]
    async fn unregister_virtual_doc_noop_for_unknown_host() {
        let tracker = DocumentTracker::new();
        let host_uri = test_host_uri("unregister_unknown");
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Should not panic
        tracker
            .unregister_virtual_doc(&host_uri, &virtual_uri)
            .await;
    }

    // ========================================
    // get_all_connections_for_virtual_uri tests
    // ========================================

    /// Test that get_all_connections_for_virtual_uri returns multiple servers for the same URI.
    ///
    /// When two servers (e.g., emmylua and lua_ls) both open the same virtual doc,
    /// both server names should be returned.
    #[tokio::test]
    async fn get_all_servers_returns_multiple_servers_for_same_uri() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Open the same virtual doc on two different servers
        tracker
            .register_opened_document(
                &host_uri,
                &virtual_uri,
                &ConnectionKey::for_server("emmylua"),
            )
            .await;
        // Second server gets a different key in document_versions but same virtual_uri.
        // Two different servers opening the same URI is achieved by calling
        // register_opened_document with different server_names.
        tracker
            .register_opened_document(
                &host_uri,
                &virtual_uri,
                &ConnectionKey::for_server("lua_ls"),
            )
            .await;

        let servers = tracker.get_all_connections_for_virtual_uri(&virtual_uri);
        assert_eq!(servers.len(), 2, "Should return both servers");
        assert!(servers.contains(&ConnectionKey::for_server("emmylua")));
        assert!(servers.contains(&ConnectionKey::for_server("lua_ls")));
    }

    /// Test that get_all_connections_for_virtual_uri returns a single server when only one matches.
    #[tokio::test]
    async fn get_all_servers_returns_single_server() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        let servers = tracker.get_all_connections_for_virtual_uri(&virtual_uri);
        assert_eq!(servers, vec![ConnectionKey::for_server("lua")]);
    }

    /// Test that get_all_connections_for_virtual_uri returns empty vec for unknown URI.
    #[tokio::test]
    async fn get_all_servers_returns_empty_for_unknown() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        let servers = tracker.get_all_connections_for_virtual_uri(&virtual_uri);
        assert!(servers.is_empty(), "Should return empty for unknown URI");
    }

    /// Test that get_all_connections_for_virtual_uri does not cross-contaminate.
    ///
    /// Different virtual URIs should not leak servers from unrelated documents.
    #[tokio::test]
    async fn get_all_servers_does_not_cross_contaminate() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();

        let virtual_uri_lua =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let virtual_uri_python =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "python", TEST_ULID_PYTHON_0);

        tracker
            .register_opened_document(
                &host_uri,
                &virtual_uri_lua,
                &ConnectionKey::for_server("lua"),
            )
            .await;
        tracker
            .register_opened_document(
                &host_uri,
                &virtual_uri_python,
                &ConnectionKey::for_server("python"),
            )
            .await;

        let lua_servers = tracker.get_all_connections_for_virtual_uri(&virtual_uri_lua);
        let python_servers = tracker.get_all_connections_for_virtual_uri(&virtual_uri_python);

        assert_eq!(lua_servers, vec![ConnectionKey::for_server("lua")]);
        assert_eq!(python_servers, vec![ConnectionKey::for_server("python")]);
    }

    /// Test that untracking one server preserves opened state for another server.
    ///
    /// When two servers (e.g., emmylua and lua_ls) both claim the same virtual URI,
    /// untracking one should NOT remove the document from opened_documents because
    /// the other server still has it open. This is the core W1 reference-counting fix.
    #[tokio::test]
    async fn untrack_one_server_preserves_opened_for_other_server() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Two servers claim the same virtual URI
        assert!(
            tracker
                .try_claim_for_open(&virtual_uri, &ConnectionKey::for_server("emmylua"))
                .await
        );
        assert!(
            tracker
                .try_claim_for_open(&virtual_uri, &ConnectionKey::for_server("lua_ls"))
                .await
        );
        tracker
            .register_opened_document(
                &host_uri,
                &virtual_uri,
                &ConnectionKey::for_server("emmylua"),
            )
            .await;
        tracker
            .register_opened_document(
                &host_uri,
                &virtual_uri,
                &ConnectionKey::for_server("lua_ls"),
            )
            .await;
        assert!(
            tracker.is_document_opened(&virtual_uri),
            "Document should be opened after two claims"
        );

        // Untrack one server
        tracker
            .untrack_document(&virtual_uri, &ConnectionKey::for_server("emmylua"))
            .await;

        // Document should still be opened because lua_ls still has it
        assert!(
            tracker.is_document_opened(&virtual_uri),
            "Document should remain opened while another server still has it"
        );

        // Untrack the second server
        tracker
            .untrack_document(&virtual_uri, &ConnectionKey::for_server("lua_ls"))
            .await;

        // Now it should be gone
        assert!(
            !tracker.is_document_opened(&virtual_uri),
            "Document should not be opened after all servers untrack"
        );
    }

    /// purge_connection forgets all of one connection's documents so the next
    /// request re-claims and re-opens them (the respawn case, #382), while a
    /// sibling connection that shares the same virtual URI keeps it open.
    #[tokio::test]
    async fn purge_connection_allows_reopen_and_spares_siblings() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let vuri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let dead = ConnectionKey::for_server("pyright-a");
        let sibling = ConnectionKey::for_server("pyright-b");

        // Two connections open the same virtual URI.
        assert!(tracker.try_claim_for_open(&vuri, &dead).await);
        assert!(tracker.try_claim_for_open(&vuri, &sibling).await);
        tracker
            .register_opened_document(&host_uri, &vuri, &dead)
            .await;
        tracker
            .register_opened_document(&host_uri, &vuri, &sibling)
            .await;
        assert!(
            !tracker.try_claim_for_open(&vuri, &dead).await,
            "already claimed on the dead connection before purge"
        );

        // The dead connection respawns → purge its state.
        tracker.purge_connection(&dead).await;

        // The document is still open (sibling holds it) but re-claimable on the
        // purged connection, so its respawn will send a fresh didOpen.
        assert!(
            tracker.is_document_opened(&vuri),
            "sibling connection keeps the document open"
        );
        assert!(
            tracker.try_claim_for_open(&vuri, &dead).await,
            "purged connection must be able to re-claim (→ re-didOpen)"
        );
        tracker
            .register_opened_document(&host_uri, &vuri, &dead)
            .await;
        let servers = tracker.get_all_connections_for_virtual_uri(&vuri);
        assert!(
            servers.contains(&dead) && servers.contains(&sibling),
            "reverse index holds both connections after purge + re-claim: {servers:?}"
        );
        // The sibling's version tracking is untouched.
        assert_eq!(
            tracker.increment_document_version(&vuri, &sibling).await,
            Some(2),
            "sibling version survives the purge"
        );
    }

    /// A purge is scoped to its own connection: another connection's
    /// host→virtual registrations must survive it, or a later close of THAT
    /// host would fail to didClose the documents it still holds.
    #[tokio::test]
    async fn purge_forgets_only_the_dead_connections_registrations() {
        let tracker = DocumentTracker::new();
        let held = Url::parse("file:///test/held.md").unwrap();
        let foreign = Url::parse("file:///test/foreign.md").unwrap();
        let dead = ConnectionKey::for_server("pyright-a");
        let other = ConnectionKey::for_server("pyright-b");

        let held_vuri = VirtualDocumentUri::new(&url_to_uri(&held), "lua", TEST_ULID_LUA_0);
        let foreign_vuri = VirtualDocumentUri::new(&url_to_uri(&foreign), "lua", TEST_ULID_LUA_1);
        tracker
            .register_opened_document(&held, &held_vuri, &dead)
            .await;
        tracker
            .register_opened_document(&foreign, &foreign_vuri, &other)
            .await;

        tracker.purge_connection(&dead).await;

        assert!(
            !tracker
                .get_all_connections_for_virtual_uri(&held_vuri)
                .contains(&dead),
            "the dead connection's own registration must be gone"
        );
        assert!(
            tracker
                .get_all_connections_for_virtual_uri(&foreign_vuri)
                .contains(&other),
            "an untouched connection's registration must survive the purge"
        );
    }

    /// Purging a connection that never opened anything is a no-op, not a panic:
    /// every purge site now arms its key unconditionally, so this runs whenever
    /// a connection dies before opening its first document.
    #[tokio::test]
    async fn purging_a_connection_that_held_no_documents_is_a_noop() {
        let tracker = DocumentTracker::new();
        tracker
            .purge_connection(&ConnectionKey::for_server("never-bridged"))
            .await;
    }

    /// Test that get_all_connections_for_virtual_uri works with process sharing.
    ///
    /// When ts and tsx both use "tsgo" as server_name, the lookup
    /// should return "tsgo" for each language's virtual URI independently.
    #[tokio::test]
    async fn get_all_servers_with_process_sharing() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();

        // Open a ts document with server_name "tsgo"
        let virtual_uri_ts =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "typescript", TEST_ULID_LUA_0);
        tracker
            .register_opened_document(
                &host_uri,
                &virtual_uri_ts,
                &ConnectionKey::for_server("tsgo"),
            )
            .await;

        // Open a tsx document with server_name "tsgo"
        let virtual_uri_tsx =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "typescriptreact", TEST_ULID_LUA_1);
        tracker
            .register_opened_document(
                &host_uri,
                &virtual_uri_tsx,
                &ConnectionKey::for_server("tsgo"),
            )
            .await;

        // Both should return vec!["tsgo"] — same server, different virtual URIs
        assert_eq!(
            tracker.get_all_connections_for_virtual_uri(&virtual_uri_ts),
            vec![ConnectionKey::for_server("tsgo")]
        );
        assert_eq!(
            tracker.get_all_connections_for_virtual_uri(&virtual_uri_tsx),
            vec![ConnectionKey::for_server("tsgo")]
        );
    }

    /// `resolve_virtual_uri` recovers the host URL + region id for an open
    /// virtual document, and returns `None` for an unknown URI.
    #[tokio::test]
    async fn resolve_virtual_uri_recovers_host_and_region() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "lua-0");
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        assert_eq!(
            tracker
                .resolve_virtual_uri(&virtual_uri.to_uri_string())
                .await,
            Some((host_uri, "lua-0".to_string()))
        );

        // A URI that was never opened resolves to None (pass-through case).
        assert_eq!(
            tracker
                .resolve_virtual_uri("file:///project/other.lua")
                .await,
            None
        );
    }

    #[tokio::test]
    async fn resolve_virtual_uris_resolves_open_documents_across_hosts() {
        let tracker = DocumentTracker::new();
        let doc = Url::parse("file:///project/doc.md").unwrap();
        let other = Url::parse("file:///project/other.md").unwrap();
        let in_doc = VirtualDocumentUri::new(&url_to_uri(&doc), "lua", "lua-0");
        let in_other = VirtualDocumentUri::new(&url_to_uri(&other), "lua", "lua-1");
        // Same region id under another host directory, never opened.
        let unopened =
            VirtualDocumentUri::new(&"file:///elsewhere/doc.md".parse().unwrap(), "lua", "lua-0");
        let conn = ConnectionKey::for_server("lua");
        tracker.register_opened_document(&doc, &in_doc, &conn).await;
        tracker
            .register_opened_document(&other, &in_other, &conn)
            .await;

        let (in_doc, in_other, unopened) = (
            in_doc.to_uri_string(),
            in_other.to_uri_string(),
            unopened.to_uri_string(),
        );
        let resolved = tracker
            .resolve_virtual_uris([
                in_doc.as_str(),
                in_other.as_str(),
                unopened.as_str(),
                "file:///project/real.lua",
            ])
            .await;

        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[in_doc.as_str()], (doc, "lua-0".to_string()));
        assert_eq!(resolved[in_other.as_str()], (other, "lua-1".to_string()));
    }

    #[tokio::test]
    async fn resolve_virtual_uri_recovers_dotted_language() {
        for host in ["file:///project/doc.md", "untitled:Untitled-1"] {
            let tracker = DocumentTracker::new();
            let host_uri = Url::parse(host).unwrap();
            let virtual_uri =
                VirtualDocumentUri::new(&url_to_uri(&host_uri), "foo.bar", "region-0");
            tracker
                .register_opened_document(
                    &host_uri,
                    &virtual_uri,
                    &ConnectionKey::for_server("custom"),
                )
                .await;
            assert_eq!(
                tracker
                    .resolve_virtual_uri(&virtual_uri.to_uri_string())
                    .await,
                Some((host_uri, "region-0".to_string())),
                "dotted language for {host}"
            );
        }
    }

    #[tokio::test]
    async fn virtual_uri_observer_retains_uri_closed_during_request() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "lua-0");
        let key = ConnectionKey::for_server("lua");
        let generation = tracker.connection_generation(&key);
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &key)
            .await;
        let observer = tracker.observe_virtual_uris_for_connection(&key, generation);
        tracker.untrack_document(&virtual_uri, &key).await;

        assert!(observer.contains(&virtual_uri.to_uri_string()));
    }

    #[tokio::test]
    async fn virtual_uri_observer_seeds_uri_closed_before_request_until_generation_purge() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "lua-0");
        let key = ConnectionKey::for_server("lua");
        let generation = tracker.connection_generation(&key);
        tracker
            .register_opened_document(&host_uri, &virtual_uri, &key)
            .await;
        tracker.untrack_document(&virtual_uri, &key).await;

        let observer = tracker.observe_virtual_uris_for_connection(&key, generation);
        assert!(observer.contains(&virtual_uri.to_uri_string()));
        tracker.purge_connection(&key).await;
        assert!(
            observer.contains(&virtual_uri.to_uri_string()),
            "an in-flight generation lease survives registry purge"
        );
        let observer = tracker.observe_virtual_uris_for_connection(&key, generation);
        assert!(!observer.contains(&virtual_uri.to_uri_string()));
    }

    #[tokio::test]
    async fn scratch_uri_history_retains_exact_provenance() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let key = ConnectionKey::for_server("formatter");
        let generation = tracker.connection_generation(&key);
        let before = VirtualDocumentUri::new(
            &url_to_uri(&host_uri),
            "lua",
            &format!("region{}0-1", VirtualDocumentUri::SCRATCH_ID_MARKER),
        );
        tracker
            .register_opened_document(&host_uri, &before, &key)
            .await;
        tracker.untrack_document(&before, &key).await;

        let open = VirtualDocumentUri::new(
            &url_to_uri(&host_uri),
            "lua",
            &format!("region{}0-open", VirtualDocumentUri::SCRATCH_ID_MARKER),
        );
        tracker
            .register_opened_document(&host_uri, &open, &key)
            .await;

        let observer = tracker.observe_virtual_uris_for_connection(&key, generation);
        assert!(observer.contains(&before.to_uri_string()));
        assert!(!observer.contains(
            &VirtualDocumentUri::canonical_uri_for_scratch(&before.to_uri_string()).unwrap()
        ));
        assert!(observer.contains(&open.to_uri_string()));

        let during = VirtualDocumentUri::new(
            &url_to_uri(&host_uri),
            "lua",
            &format!("region{}0-2", VirtualDocumentUri::SCRATCH_ID_MARKER),
        );
        tracker
            .register_opened_document(&host_uri, &during, &key)
            .await;
        assert!(observer.contains(&during.to_uri_string()));
    }

    #[tokio::test]
    async fn scratch_uri_history_retains_old_exact_aliases_until_generation_purge() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let key = ConnectionKey::for_server("formatter");
        let host_lsp_uri = url_to_uri(&host_uri);
        let mut oldest = None;
        let mut newest = None;

        for step in 0..=1024 {
            let uri = VirtualDocumentUri::new(
                &host_lsp_uri,
                "lua",
                &format!("region{}0-{step}", VirtualDocumentUri::SCRATCH_ID_MARKER),
            );
            oldest.get_or_insert_with(|| uri.to_uri_string());
            newest = Some(uri.to_uri_string());
            tracker
                .register_opened_document(&host_uri, &uri, &key)
                .await;
            tracker.untrack_document(&uri, &key).await;
        }

        let observer =
            tracker.observe_virtual_uris_for_connection(&key, tracker.connection_generation(&key));
        assert!(observer.contains(oldest.as_ref().unwrap()));
        assert!(observer.contains(newest.as_ref().unwrap()));
        assert!(!observer.contains(
            &VirtualDocumentUri::canonical_uri_for_scratch(newest.as_ref().unwrap()).unwrap()
        ));

        drop(observer);
        tracker.purge_connection(&key).await;
        let observer =
            tracker.observe_virtual_uris_for_connection(&key, tracker.connection_generation(&key));
        assert!(!observer.contains(oldest.as_ref().unwrap()));
    }

    #[tokio::test]
    async fn virtual_uri_provenance_requests_generation_recycle_at_its_bound() {
        let tracker = DocumentTracker::new();
        let key = ConnectionKey::for_server("lua");
        tracker.saturate_virtual_uri_provenance(&key);

        assert!(tracker.virtual_uri_provenance_limit_reached(&key));
        tracker.purge_connection(&key).await;
        assert!(!tracker.virtual_uri_provenance_limit_reached(&key));
    }

    #[tokio::test]
    async fn virtual_uri_provenance_reserves_the_last_slot_atomically() {
        let tracker = Arc::new(DocumentTracker::new());
        let key = ConnectionKey::for_server("lua");
        let generation = tracker.connection_generation(&key);
        tracker.saturate_virtual_uri_provenance(&key);
        tracker
            .provenance_for_generation(&key, generation)
            .remove_issued("file:///virtual-0.lua");
        let host_uri = url_to_uri(&Url::parse("file:///host.md").unwrap());
        let first = VirtualDocumentUri::new(&host_uri, "lua", "first");
        let second = VirtualDocumentUri::new(&host_uri, "lua", "second");

        let (first_won, second_won) = tokio::join!(
            tracker.try_claim_for_open(&first, &key),
            tracker.try_claim_for_open(&second, &key),
        );

        assert_ne!(
            first_won, second_won,
            "exactly one claim reserves the last slot"
        );
        assert!(tracker.virtual_uri_provenance_limit_reached(&key));
    }

    #[tokio::test]
    async fn virtual_uri_provenance_promotion_keeps_the_last_slot_reserved() {
        let tracker = Arc::new(DocumentTracker::new());
        let key = ConnectionKey::for_server("lua");
        let generation = tracker.connection_generation(&key);
        tracker.saturate_virtual_uri_provenance(&key);
        tracker
            .provenance_for_generation(&key, generation)
            .remove_issued("file:///virtual-0.lua");
        let host_uri = url_to_uri(&Url::parse("file:///host.md").unwrap());
        let promoted = VirtualDocumentUri::new(&host_uri, "lua", "promoted");
        let rejected = VirtualDocumentUri::new(&host_uri, "lua", "rejected");
        assert!(tracker.try_claim_for_open(&promoted, &key).await);
        let claim = tracker
            .open_claim_waiter(&promoted, &key)
            .expect("last slot is reserved");

        let (promoted, rejected) = tokio::join!(
            tracker.mark_open_sent(&promoted, &key, generation, &claim),
            tracker.try_claim_for_open(&rejected, &key),
        );

        assert!(promoted);
        assert!(!rejected, "promotion must not expose a temporary free slot");
        assert!(tracker.virtual_uri_provenance_limit_reached(&key));
    }

    #[tokio::test]
    async fn queued_provenance_keeps_the_last_claim_slot_reserved() {
        let tracker = DocumentTracker::new();
        let key = ConnectionKey::for_server("lua");
        let generation = tracker.connection_generation(&key);
        tracker.saturate_virtual_uri_provenance(&key);
        tracker
            .provenance_for_generation(&key, generation)
            .remove_issued("file:///virtual-0.lua");
        let host_uri = url_to_uri(&Url::parse("file:///host.md").unwrap());
        let queued = VirtualDocumentUri::new(&host_uri, "lua", "queued");
        let rejected = VirtualDocumentUri::new(&host_uri, "lua", "rejected");
        assert!(tracker.try_claim_for_open(&queued, &key).await);
        let claim = tracker
            .open_claim_waiter(&queued, &key)
            .expect("last slot is reserved");

        assert!(tracker.mark_open_queued(&queued, &key, generation, &claim));
        assert!(tracker.virtual_uri_provenance_limit_reached(&key));
        assert!(
            !tracker.try_claim_for_open(&rejected, &key).await,
            "queued publication must not release its claim reservation"
        );
    }

    #[tokio::test]
    async fn old_generation_promotion_can_roll_back_a_new_generation_claim() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///host.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "old");
        let key = ConnectionKey::for_server("lua");
        let generation = tracker.connection_generation(&key);
        tracker.purge_connection(&key).await;
        assert!(tracker.try_claim_for_open(&virtual_uri, &key).await);
        tracker
            .register_pending_document(&host_uri, &virtual_uri, &key)
            .await;
        let claim = tracker
            .open_claim_waiter(&virtual_uri, &key)
            .expect("claim is pending");

        assert!(
            !tracker
                .mark_open_sent(&virtual_uri, &key, generation, &claim)
                .await
        );
        assert!(
            tracker
                .rollback_open_claim_if(&host_uri, &virtual_uri, &key, &claim)
                .await
        );
        assert!(!tracker.is_document_opened(&virtual_uri));
        assert!(tracker.host_virtual_docs(&host_uri).await.is_empty());
        assert!(tracker.try_claim_for_open(&virtual_uri, &key).await);
    }

    #[tokio::test]
    async fn virtual_uri_observer_does_not_seed_unenqueued_open_claims() {
        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "pending");
        let key = ConnectionKey::for_server("lua");
        assert!(tracker.try_claim_for_open(&virtual_uri, &key).await);

        let observer =
            tracker.observe_virtual_uris_for_connection(&key, tracker.connection_generation(&key));

        assert!(!observer.contains(&virtual_uri.to_uri_string()));
        let claim = tracker
            .open_claim_waiter(&virtual_uri, &key)
            .expect("claim should exist");
        assert!(
            tracker
                .rollback_open_claim_if(&host_uri, &virtual_uri, &key, &claim)
                .await
        );
    }

    #[tokio::test]
    async fn rollback_keeps_claim_visible_until_version_is_removed() {
        use futures::FutureExt;

        let tracker = DocumentTracker::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", "pending");
        let key = ConnectionKey::for_server("lua");
        assert!(tracker.try_claim_for_open(&virtual_uri, &key).await);
        let claim = tracker
            .open_claim_waiter(&virtual_uri, &key)
            .expect("claim should exist");
        let versions = tracker.document_versions.lock().await;
        let mut rollback =
            std::pin::pin!(tracker.rollback_open_claim_if(&host_uri, &virtual_uri, &key, &claim,));

        assert!(
            rollback.as_mut().now_or_never().is_none(),
            "rollback should wait for the version lock"
        );
        assert!(
            tracker.open_claim_waiter(&virtual_uri, &key).is_some(),
            "claim must exclude the pending version until both are removed"
        );

        drop(versions);
        assert!(rollback.await);
        assert!(tracker.open_claim_waiter(&virtual_uri, &key).is_none());
    }
}
