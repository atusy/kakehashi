//! Pool of downstream language-server connections (ls-bridge-server-pool-coordination), keyed by
//! [`ConnectionKey`] = `(server_name, resolved workspace root)` rather than
//! `languageId`. Multiple languages can share one process (e.g. `typescript`
//! and `typescriptreact` → `tsgo`), while the same server under different
//! marker roots gets its own process for multi-root monorepos (issue #382).
//! Routing: `languageId` → `server_name` (config) plus the document's resolved
//! root → connection.
//!
//! [`LanguageServerPool`] manages the connections; [`ConnectionHandle`]
//! (ls-bridge-async-connection) and [`ConnectionState`] track each connection's lifecycle.

mod command_origin_registry;
mod connection_action;
mod connection_handle;
mod connection_key;
mod connection_state;
mod crash_recovery;
mod document_tracker;
mod dynamic_capability_registry;
mod execute;
pub(crate) use execute::BridgeResponseContext;
mod handshake;
mod liveness_timeout;
mod message_sender;
mod pending_reopen;
mod presentation;
mod shutdown;
mod shutdown_timeout;
#[cfg(test)]
pub(crate) mod test_helpers;

pub(crate) use command_origin_registry::CommandOriginRegistry;
pub(crate) use connection_action::BridgeError;
use connection_action::{ConnectionAction, decide_connection_action};
use handshake::perform_lsp_handshake;

use super::protocol::DID_CHANGE_WORKSPACE_FOLDERS_METHOD;
pub(in crate::lsp::bridge) use connection_handle::REQUEST_TIMEOUT;
pub(crate) use connection_handle::{ConnectionHandle, NotificationSendResult};
pub(crate) use connection_key::ConnectionKey;
pub(crate) use connection_state::ConnectionState;
use crash_recovery::CrashRecoveryRegistry;

/// A connection whose reader exited while the pool still held it as failed
/// (see [`LanguageServerPool::crashed_connection`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CrashedConnection {
    pub(crate) key: ConnectionKey,
    /// How long the connection had existed when it crashed.
    pub(crate) uptime: Duration,
}
pub(crate) use crash_recovery::{RecoveryDecision, Reservation};
pub(in crate::lsp::bridge) use document_tracker::{DocumentTracker, content_fingerprint};
pub(crate) use document_tracker::{
    HeldText, OpenedVirtualDoc, SentContent, SentText, VirtualUriObserver,
};
pub(crate) use dynamic_capability_registry::DynamicCapabilityRegistry;
pub(crate) use execute::{NavigationAnswer, SendReceipt};
pub(crate) use message_sender::{ConnectionHandleSender, MessageSender};
use pending_reopen::PendingReopenRegistry;
/// Re-exported so the server-side re-open handler bounds its work by the same
/// budget requests wait on — the two must not drift apart.
pub(crate) use pending_reopen::REOPEN_WAIT;
pub(crate) use presentation::{Observed, Presentation, RegionPrepare};
pub(crate) use shutdown_timeout::GlobalShutdownTimeout;

#[derive(Clone)]
pub(crate) struct DiagnosticPullBaseline {
    pub(crate) result_id: String,
    pub(crate) diagnostics: Arc<Vec<tower_lsp_server::ls_types::Diagnostic>>,
    pub(crate) request_sequence: u64,
}

pub(crate) struct DiagnosticPullSnapshot {
    pub(crate) baseline: Option<DiagnosticPullBaseline>,
    pub(crate) settings_generation: u64,
    pub(crate) document_generation: u64,
    pub(crate) connection_generation: u64,
    pub(crate) request_sequence: u64,
    pub(crate) host_uri: String,
    pub(crate) host_generation: u64,
}

fn same_launch_config(
    old: &crate::config::settings::BridgeServerConfig,
    new: &crate::config::settings::BridgeServerConfig,
) -> bool {
    use crate::config::settings::BridgeServerConfig;
    let BridgeServerConfig {
        cmd: old_cmd,
        languages: old_languages,
        initialization_options: old_initialization_options,
        settings: _,
        workspace_markers: old_workspace_markers,
        on_type_formatting_triggers: old_on_type_formatting_triggers,
        prefer_shared_instance: _,
        // Not a launch input: `force_start` decides whether a connection is
        // spawned before any document asks for one, never how the process is
        // launched. Tearing a live connection down over a flip would restart a
        // server for no observable difference — and the flag is one-way within
        // a session anyway (bridge-routing-protocol).
        force_start: _,
        enabled: _,
    } = old;
    let BridgeServerConfig {
        cmd: new_cmd,
        languages: new_languages,
        initialization_options: new_initialization_options,
        settings: _,
        workspace_markers: new_workspace_markers,
        on_type_formatting_triggers: new_on_type_formatting_triggers,
        prefer_shared_instance: _,
        force_start: _,
        enabled: _,
    } = new;
    old_cmd == new_cmd
        && old_languages == new_languages
        && old_initialization_options == new_initialization_options
        && old_workspace_markers == new_workspace_markers
        && old_on_type_formatting_triggers == new_on_type_formatting_triggers
        && old.prefers_shared_instance() == new.prefers_shared_instance()
        && old.is_enabled() == new.is_enabled()
}

/// The marker workspace a key is rooted at, rebuilt from the key alone —
/// `Some(None)` for a key with no marker root (the client-root fallback, whose
/// rooting is exactly "no marker"), and `None` when the recorded root is not a
/// usable workspace URI.
fn marker_for_key(
    key: &ConnectionKey,
) -> Option<Option<(Url, tower_lsp_server::ls_types::WorkspaceFolder)>> {
    match key.marker_root() {
        Some(root) => Url::parse(root)
            .ok()
            .and_then(super::root_markers::workspace_at_root)
            .map(Some),
        None => Some(None),
    }
}

fn shutdown_invalidated_connection(key: ConnectionKey, handle: Arc<ConnectionHandle>) {
    tokio::spawn(async move {
        const RELOAD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
        let shutdown_handle = Arc::clone(&handle);
        let preserve_failed = shutdown_handle.state() == ConnectionState::Failed;
        let shutdown_task = tokio::spawn(async move {
            if preserve_failed {
                shutdown_handle.graceful_shutdown_preserving_failed().await
            } else {
                shutdown_handle.graceful_shutdown().await
            }
        });
        let abort = shutdown_task.abort_handle();
        match tokio::time::timeout(RELOAD_SHUTDOWN_TIMEOUT, shutdown_task).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                log::error!(
                    target: "kakehashi::bridge",
                    "Shutdown task for invalidated {} connection failed: {}",
                    key,
                    error
                );
                handle.complete_shutdown();
            }
            Err(_) => {
                abort.abort();
                log::warn!(
                    target: "kakehashi::bridge",
                    "Timed out shutting down invalidated {} connection",
                    key
                );
                handle.complete_shutdown();
            }
        }
    });
}

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use dashmap::DashMap;
use tokio::sync::Mutex;
use url::Url;

use tower_lsp_server::ls_types::{
    CancelParams, DidChangeTextDocumentParams, NumberOrString, TextDocumentContentChangeEvent,
    VersionedTextDocumentIdentifier,
};

use crate::error::LockResultExt;

use super::protocol::{
    JsonRpcNotification, RequestId, VirtualDocumentUri,
    build_did_change_configuration_notification, build_did_change_workspace_folders_notification,
    build_didopen_notification,
};

/// Timeout for the LSP initialize handshake and for wait-for-ready on an
/// initializing server (ls-bridge-timeout-hierarchy Tier 0: 30-60s recommended). A downstream
/// server that doesn't respond within this window fails with a timeout error.
pub(crate) const INIT_TIMEOUT_SECS: u64 = 30;

use super::actor::{
    OUTBOUND_QUEUE_CAPACITY, OutboundMessage, ResponseRouter, ServerRequestDeps,
    UpstreamNotification, UpstreamRequest, spawn_reader_task_for_server,
};
use super::connection::AsyncBridgeConnection;
use super::request_text::RequestText;

/// Upstream request ID carrying both numeric and string variants, since LSP
/// defines `id: integer | string` (LSP 3.17 `CancelParams`). Both must be
/// supported so cancel forwarding works regardless of which ID type the client uses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum UpstreamId {
    /// Numeric request ID (most common)
    Number(i64),
    /// String request ID (less common but valid per LSP spec)
    String(String),
}

impl std::fmt::Display for UpstreamId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpstreamId::Number(n) => write!(f, "{}", n),
            UpstreamId::String(s) => write!(f, "\"{}\"", s),
        }
    }
}

impl From<i64> for UpstreamId {
    fn from(n: i64) -> Self {
        UpstreamId::Number(n)
    }
}

impl From<String> for UpstreamId {
    fn from(s: String) -> Self {
        UpstreamId::String(s)
    }
}

impl From<&str> for UpstreamId {
    fn from(s: &str) -> Self {
        UpstreamId::String(s.to_string())
    }
}

type UpstreamCancelHandles =
    HashMap<UpstreamId, HashMap<ConnectionKey, Vec<Weak<ConnectionHandle>>>>;

/// Metrics for cancel request forwarding.
///
/// Provides observability into the cancel forwarding mechanism for production
/// debugging and monitoring. All counters use relaxed ordering since exact
/// counts are not critical for correctness.
#[derive(Default)]
pub(crate) struct CancelForwardingMetrics {
    /// Number of cancel notifications successfully forwarded to downstream servers.
    successful: AtomicU64,
    /// Number of cancel notifications that failed due to no connection for the language.
    failed_no_connection: AtomicU64,
    /// Number of cancel notifications that failed due to connection not ready.
    failed_not_ready: AtomicU64,
    /// Number of cancel notifications that failed due to unknown upstream request ID.
    failed_unknown_id: AtomicU64,
    /// Number of cancel notifications that failed due to upstream ID not in registry.
    failed_not_in_registry: AtomicU64,
}

impl CancelForwardingMetrics {
    /// Record a successful cancel forward.
    fn record_success(&self) {
        self.successful.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a failure due to no connection for the language.
    fn record_no_connection(&self) {
        self.failed_no_connection.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a failure due to connection not ready.
    fn record_not_ready(&self) {
        self.failed_not_ready.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a failure due to unknown upstream request ID.
    fn record_unknown_id(&self) {
        self.failed_unknown_id.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a failure due to upstream ID not in registry.
    fn record_not_in_registry(&self) {
        self.failed_not_in_registry.fetch_add(1, Ordering::Relaxed);
    }

    /// Get the current metrics snapshot.
    #[cfg(test)]
    fn snapshot(&self) -> (u64, u64, u64, u64, u64) {
        (
            self.successful.load(Ordering::Relaxed),
            self.failed_no_connection.load(Ordering::Relaxed),
            self.failed_not_ready.load(Ordering::Relaxed),
            self.failed_unknown_id.load(Ordering::Relaxed),
            self.failed_not_in_registry.load(Ordering::Relaxed),
        )
    }
}

/// Pool of connections to downstream language servers (ls-bridge-server-pool-coordination), one per
/// `server_name`, with connections lazily initialized via the LSP handshake and
/// per-connection state embedded in each `ConnectionHandle` (ls-bridge-message-ordering).
///
/// `pub` so a shared pool can be wired into the cancel forwarding middleware;
/// normal usage should go through `BridgeCoordinator`.
/// Sync state of one host document on one downstream server
/// (host-document-bridge): the version sent in the last `didOpen`/`didChange`
/// and a fingerprint of the synced text for cheap change detection.
pub(super) struct HostDocSyncState {
    pub(super) version: i32,
    pub(super) fingerprint: u64,
    /// The newest host text revision a stamped request synchronized under
    /// this lifetime, so an older stamped text is refused rather than
    /// synced; `None` until a stamped request has synced.
    pub(super) content_version: Option<u64>,
}

pub(in crate::lsp::bridge) type HostDocuments =
    Mutex<HashMap<String, HashMap<ConnectionKey, HostDocSyncState>>>;

/// The text a virtual document is opened with, and whether a document that is
/// already open is brought to it.
enum VirtualOpenContent<'a> {
    /// Open with the newest text a forward pass has seen, or with this one if
    /// there is none. Leave an open document alone.
    LatestKnown(SentText<'a>),
    /// See [`LanguageServerPool::ensure_document_holds_request_text`].
    Request {
        text: &'a RequestText,
        map: Option<&'a Arc<super::protocol::PreparedMap>>,
    },
    /// The caller keeps this text current: open with it, or bring an open
    /// document to it.
    Snapshot(SentText<'a>),
}

impl<'a> VirtualOpenContent<'a> {
    /// The text the caller brought.
    fn provided(&self) -> SentText<'a> {
        match *self {
            Self::LatestKnown(provided) | Self::Snapshot(provided) => provided,
            Self::Request { text, map } => SentText { text, map },
        }
    }
}

/// The request's text is no longer current. The server is not known to hold it,
/// or has not opened the document and newer text has been forwarded.
fn superseded_request_text(
    virtual_uri: &VirtualDocumentUri,
    connection_key: &ConnectionKey,
) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        format!(
            "bridge: {} moved past the text this request to {connection_key} was made for",
            virtual_uri.to_uri_string()
        ),
    )
}

/// Cancellation-safe rollback for the pre-send virtual-document claim.
/// Eager-open tasks are deliberately aborted when a newer parse supersedes
/// them; dropping the handler between claim and FIFO enqueue must not leave a
/// phantom "opened" document that suppresses every later didOpen.
struct OpenClaimGuard {
    tracker: Arc<DocumentTracker>,
    claim: Arc<tokio::sync::Notify>,
    transition: Arc<tokio::sync::Mutex<()>>,
    transition_locks: Arc<OpenTransitionLocks>,
    host_uri: Url,
    virtual_uri: VirtualDocumentUri,
    connection_key: ConnectionKey,
    armed: bool,
}

type OpenTransitionLocks = DashMap<(ConnectionKey, String), Arc<tokio::sync::Mutex<()>>>;
/// Per-host-document lifecycle lock, as a reader/writer lock: in-flight
/// requests take it **shared**, lifecycle transitions (open / close / eager
/// open / routing resolution) take it **exclusive**. Shared is what makes the
/// host and virt layers of one document run concurrently — with a plain mutex
/// each layer waited out the other's full downstream round trip, so
/// `race_layers_concatenated`'s `try_join!` was serialized by a lock and a
/// client cancel could not reach a layer that had not started yet.
type HostLifecycleLocks = DashMap<Url, Arc<tokio::sync::RwLock<()>>>;
pub(crate) struct HostVirtualContents {
    // The open lifetime that owns this container. Reopen replaces the whole
    // container, so a stale publisher holding the old DashMap guard can only
    // mutate detached state that current didOpen readers cannot observe.
    pub(crate) incarnation: u64,
    /// Only accepted parse-label promotions establish this admission fence.
    /// Explicit aliases keep their existing canonical request behavior.
    promoted_language: Option<HostLanguageAdmission>,
    contents: DashMap<String, DashMap<String, LatestText>>,
    /// The host's content version as of its last edit (see
    /// [`LanguageServerPool::note_host_edited`]), and the one the lifecycle
    /// pass last finished publishing holds and texts for (see
    /// [`LanguageServerPool::note_host_settled`]): while the second is
    /// behind, this container may describe an older host text. Kept only
    /// by a pool that prepares.
    edited: AtomicU64,
    settled: AtomicU64,
}

/// What a text meets for one region of one host, read at once from the
/// prepare registry's table (see [`LanguageServerPool::region_admission`]).
/// Everything is admitted without the prepare layer.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RegionAdmission {
    /// The failure the lifecycle pass holds the region on stands at the
    /// current epoch: no text as is goes through it.
    failed: bool,
    /// The lifecycle pass withholds the region for a prepare peer known to
    /// prepare it, under the host's current incarnation (see
    /// [`LanguageServerPool::hold_latest_virtual_content`]): no request
    /// opens it with text as is.
    held: bool,
}

impl RegionAdmission {
    /// Whether a text from `map` (`None`: a text as is) is refused for its
    /// failure: a map its peer revoked since (see `PreparedMap::revoked`),
    /// or a text as is while the region's failure stands.
    fn refuses_answer(&self, map: Option<&super::protocol::PreparedMap>) -> bool {
        map.map_or(self.failed, super::protocol::PreparedMap::revoked)
    }

    /// [`Self::refuses_answer`], or a text as is of a withheld region.
    fn refuses(&self, map: Option<&super::protocol::PreparedMap>) -> bool {
        self.refuses_answer(map) || map.is_none() && self.held
    }
}

/// What a connection held for a virtual document as a resolve was queued
/// (see [`LanguageServerPool::note_held`]): its URI, the connection, the
/// generation of the text on record, and whether that text is held as is.
/// Empty without the prepare layer, and before anything is noted: an
/// empty note is unchanged (see [`LanguageServerPool::held_unchanged`]).
#[derive(Default)]
pub(crate) struct HeldNote(Option<(String, ConnectionKey, Option<u64>, bool)>);

/// The latest text forwarded for a virtual document, which a deferred
/// didOpen substitutes: what downstream servers are sent, with the prepared
/// map when a peer prepared it.
#[derive(Debug, Clone)]
pub(crate) enum LatestText {
    /// Without experimental features: the text alone, one allocation as
    /// before preparing existed, since nothing reads a map or a stamp.
    Text(Arc<str>),
    /// With them: when it was recorded, and the map a peer prepared it with.
    Stamped(Arc<StampedText>),
}

#[derive(Debug)]
pub(crate) struct StampedText {
    text: String,
    map: Option<Arc<super::protocol::PreparedMap>>,
    /// When it was last recorded (see [`super::protocol::next_presentation`]),
    /// the same text recorded again included: the pass recording it decided
    /// on it then.
    recorded: std::sync::atomic::AtomicU64,
}

impl LatestText {
    fn as_sent(&self) -> SentText<'_> {
        match self {
            Self::Text(text) => SentText { text, map: None },
            Self::Stamped(stamped) => SentText {
                text: &stamped.text,
                map: stamped.map.as_ref(),
            },
        }
    }

    fn map(&self) -> Option<&Arc<super::protocol::PreparedMap>> {
        match self {
            Self::Text(_) => None,
            Self::Stamped(stamped) => stamped.map.as_ref(),
        }
    }

    /// When it was last recorded; never, without experimental features.
    fn recorded(&self) -> u64 {
        match self {
            Self::Text(_) => 0,
            Self::Stamped(stamped) => stamped.recorded.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Whether recording `content` keeps this text: the same text from the
    /// same answer (recorded again, so only when it was recorded changes),
    /// or any text from an answer taken before for the same input (which
    /// changes nothing, not even that: see [`Self::is_older`]). One from a
    /// newer answer replaces it, however alike in coordinates (the same text
    /// prepared again under a new epoch): the cache must hand out the answer
    /// that stands, not one revoked since.
    fn is(&self, content: SentText<'_>) -> bool {
        let held = self.as_sent();
        super::protocol::PreparedMap::taken_before(content.map, held.map)
            || (held.text == content.text
                && super::protocol::PreparedMap::same_answer(held.map, content.map))
    }

    /// Whether `content` comes from an answer taken before this one's for
    /// the same input (an answer never moves backwards: see
    /// `PreparedMap::taken_before`). Recording it is not recording this
    /// text again: a lazy open weighs when the cache was recorded against
    /// when a request's input was taken, and a late older answer would make
    /// this text look newer than a later input's.
    fn is_older(&self, content: SentText<'_>) -> bool {
        super::protocol::PreparedMap::taken_before(content.map, self.as_sent().map)
    }
}

/// The error an open refused by its region's admission fails with (see
/// [`RegionAdmission`]).
fn held_for_prepare_peer() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "bridge: the region is held for its prepare peer",
    )
}

/// The error a send of a text from a revoked answer fails with: nothing was
/// recorded or sent (see `DocumentTracker::record_and_queue`).
fn revoked_text(virtual_uri: &VirtualDocumentUri) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        format!(
            "bridge: the prepared text of {} was revoked by its peer",
            virtual_uri.to_uri_string()
        ),
    )
}

pub(crate) struct HostLanguageAdmission {
    pub(crate) language: String,
    pub(crate) settings_generation: u64,
    pub(crate) current_settings_generation: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl HostLanguageAdmission {
    fn is_current(&self) -> bool {
        (self.current_settings_generation)() == self.settings_generation
    }
}

type LatestVirtualContents = DashMap<Url, HostVirtualContents>;

impl OpenClaimGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OpenClaimGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let tracker = Arc::clone(&self.tracker);
        let claim = Arc::clone(&self.claim);
        let transition = Arc::clone(&self.transition);
        let transition_locks = Arc::clone(&self.transition_locks);
        let host_uri = self.host_uri.clone();
        let virtual_uri = self.virtual_uri.clone();
        let connection_key = self.connection_key.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let transition_guard = transition.lock().await;
                tracker
                    .rollback_open_claim_if(&host_uri, &virtual_uri, &connection_key, &claim)
                    .await;
                drop(transition_guard);
                let key = (connection_key, virtual_uri.to_uri_string());
                transition_locks.remove_if(&key, |_, current| {
                    Arc::ptr_eq(current, &transition) && Arc::strong_count(current) == 2
                });
            });
        }
    }
}

pub struct LanguageServerPool {
    /// Map of connection key `(server_name, root)` -> connection handle.
    ///
    /// Keyed by [`ConnectionKey`] rather than `server_name` alone so a
    /// multi-root monorepo spawns a separate downstream process per resolved
    /// workspace root (issue #382); documents sharing a root (or the
    /// client-root fallback) still share one process.
    connections: Mutex<HashMap<ConnectionKey, Arc<ConnectionHandle>>>,
    /// Test-only hook run once at the next shared-root announcement, to place
    /// an event between an acquisition's routing and its announce.
    #[cfg(test)]
    before_announce: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Test-only hook run once when the next acquisition has resolved its
    /// route, to place an event between that route's capability probe and
    /// the acquire that acts on it.
    #[cfg(test)]
    after_resolve: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Weak directory exposed to downstream `kakehashi/bridge/peer*` requests.
    peer_directory: Arc<super::peer::PeerDirectory>,
    /// Gate that rejects **new** connection spawns once shutdown has begun.
    ///
    /// `shutdown_all` snapshots the live connections and tears them down, but a
    /// late eager spawn (an in-flight `process_injections` / eager-open task whose
    /// body started before `abort_all_eager_open` could cancel it) could otherwise
    /// create and insert a connection *after* that snapshot — escaping teardown and
    /// leaking a child process past shutdown. Set true at the very start of
    /// `shutdown_all_with_timeout`, and checked inside the `connections` lock in
    /// `get_or_create_connection_resolved`: holding that same lock makes the
    /// set-then-snapshot and the check-then-insert mutually exclusive, so a spawn
    /// either lands before the snapshot (and is torn down) or is rejected. The
    /// "lands before the snapshot ⟹ torn down" half relies on a freshly inserted
    /// handle being `Initializing`, which `shutdown_all_with_timeout`'s snapshot
    /// filter includes (alongside `Ready`); narrowing that filter would reopen the
    /// window. Additive to `abort_all_eager_open` + the per-task `CancellationToken`s,
    /// which already stop most eager spawns before they reach this point.
    shutting_down: AtomicBool,
    /// Document tracking for virtual documents (versions, host mappings, opened state)
    document_tracker: Arc<DocumentTracker>,
    /// Serializes didOpen enqueue/promotion, rollback, and didClose per exact
    /// downstream document so wire order matches tracker state transitions.
    open_transition_locks: Arc<OpenTransitionLocks>,
    /// Serializes host-lifetime replacement with incarnation-bound eager opens.
    host_lifecycle_locks: HostLifecycleLocks,
    /// Latest extracted content observed from host didChange for each injection.
    /// Interactive requests may carry an older snapshot while awaiting server
    /// startup; the didOpen path reads this after claiming the transition.
    latest_virtual_contents: LatestVirtualContents,
    /// Host-document sync state per `(uri, connection key)`
    /// (host-document-bridge): the real-URI documents opened on downstream
    /// servers via `bridge._self`, with their version and content
    /// fingerprint for lazy full-text re-sync.
    host_documents: Arc<HostDocuments>,
    /// Host documents explicitly suppressed by a downstream routing answer.
    host_routing_suppressed: DashMap<(String, ConnectionKey), ()>,
    /// Host/server pairs for which routing has already been decided, including
    /// the fail-open case where no provider answered.
    host_routing_decided: DashMap<(String, ConnectionKey), ()>,
    /// Host/server-name routing decisions, retained even before a concrete
    /// connection can be acquired.
    host_routing_by_server: DashMap<(String, String), bool>,
    /// Routing-selected workspace folders per host/server. An outer `Some`
    /// means the routing provider supplied the field; an inner `None` is the
    /// explicit JSON `null` value.
    host_routing_workspace_folders: DashMap<(String, String), Option<Vec<String>>>,
    host_routing_rootless: DashMap<(String, String), ()>,
    /// Host URIs whose routing decision is currently being resolved.
    host_routing_pending: DashMap<Url, Arc<tokio::sync::watch::Sender<bool>>>,
    /// Pending per-host virtual-document routing. Interactive requests wait
    /// here while the detached eager-routing pass is asking the provider, so
    /// they cannot acquire a pre-routing marker connection.
    virtual_routing_pending: DashMap<(Url, Url), Arc<tokio::sync::watch::Sender<bool>>>,
    /// Connections whose replacement still owes a virtual-document re-open, and
    /// the barrier requests wait on (respawn-reopen-derives-its-targets).
    /// `Arc` because the claim runs inside the spawned handshake task.
    pending_reopen: Arc<PendingReopenRegistry>,
    /// Backoff state for proactively recovering crashed connections (#977).
    crash_recovery: CrashRecoveryRegistry,
    /// Last full downstream pull report per exact connection/document. Region
    /// diagnostics stay virtual-local and are re-anchored with the request's
    /// current offset when a server answers `unchanged`.
    pub(crate) diagnostic_pull_baselines: DashMap<(ConnectionKey, String), DiagnosticPullBaseline>,
    /// Per downstream document incarnation fence. Unlike connection generation,
    /// this advances on close so an old response cannot attach to a reopen of
    /// the same URI on the same process.
    pub(crate) diagnostic_document_generations: DashMap<(ConnectionKey, String), u64>,
    /// Per-connection settings/respawn fence for in-flight baseline reads.
    pub(crate) diagnostic_pull_generations: DashMap<ConnectionKey, u64>,
    /// Serializes baseline snapshots/mutations with every invalidation fence.
    pub(crate) diagnostic_pull_lock: std::sync::Mutex<()>,
    pub(crate) diagnostic_pull_request_sequence: AtomicU64,
    pub(crate) diagnostic_pull_applied_sequences: DashMap<(ConnectionKey, String), u64>,
    /// Assigns a process-unique incarnation to hosts when their first pull
    /// begins. Closed hosts can then be removed from the generation map
    /// without a later reopen reusing an old generation.
    pub(crate) diagnostic_host_epoch: AtomicU64,
    pub(crate) diagnostic_host_generations: DashMap<String, u64>,
    /// Upstream request ID → set of downstream connections, for fan-out cancel
    /// forwarding (ls-bridge-message-ordering). Multiple connections can share an ID when a single
    /// upstream request (e.g. diagnostic) targets several injected languages.
    ///
    /// Cleaned per-connection via `unregister_upstream_request` on response or
    /// pre-send failure; the entry is removed when the last connection unregisters.
    /// Connection failure via `ResponseRouter::fail_all()` deliberately leaves
    /// entries dangling to avoid a router→pool back-reference — stale lookups
    /// fail gracefully and IDs get reused.
    upstream_request_registry: std::sync::Mutex<HashMap<UpstreamId, HashMap<ConnectionKey, usize>>>,
    /// Exact producer handles for synchronous cancel capture at middleware
    /// ingress, keyed alongside `upstream_request_registry` and written by the
    /// same registration call so the two maps cannot drift.
    upstream_cancel_handles: std::sync::Mutex<UpstreamCancelHandles>,
    /// Metrics for cancel forwarding observability.
    cancel_metrics: CancelForwardingMetrics,
    /// Consecutive handshake-task panics per connection (reset to 0 on success).
    /// At `MAX_CONSECUTIVE_PANICS` we stop retrying, preventing an infinite
    /// retry loop when a connection's handshake consistently panics.
    consecutive_panic_counts: std::sync::Mutex<HashMap<ConnectionKey, u32>>,
    /// The upstream client's workspace folders and the root URI that goes
    /// with them. Seeded during initialize, then updated by
    /// `workspace/didChangeWorkspaceFolders` and snapshotted for each later
    /// downstream handshake, so servers can provide workspace-aware features
    /// (diagnostics, go-to-definition, etc.).
    client_workspace: super::ClientWorkspace,
    /// Client capabilities forwarded from upstream client.
    ///
    /// Set once via `set_client_capabilities()` after receiving the upstream initialize request.
    /// Merged into bridge defaults during downstream LSP handshake so servers
    /// can provide richer responses (e.g., markdown docs, resolve support).
    client_capabilities: OnceLock<tower_lsp_server::ls_types::ClientCapabilities>,
    /// Workspace-wide downstream log threshold. Existing connection registries
    /// receive live updates; newly spawned readers copy the current value.
    log_message_level: AtomicU8,
    /// Sender for forwarding downstream server notifications to the upstream editor.
    ///
    /// Cloned into each reader task so they can signal events like
    /// `workspace/diagnostic/refresh` without coupling to tower-lsp's Client type.
    upstream_tx: tokio::sync::mpsc::UnboundedSender<UpstreamNotification>,
    /// Receiver for upstream notifications, taken once by the forwarding task.
    ///
    /// Wrapped in `Mutex<Option<...>>` because `take_upstream_rx()` moves it out.
    upstream_rx:
        std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<UpstreamNotification>>>,
    /// Sender for best-effort `window/*` notifications (#378).
    ///
    /// Bounded with drop-on-full so a log-flooding downstream server cannot
    /// grow memory or starve `DiagnosticRefresh` (loss-tolerance split
    /// documented on `UpstreamNotification`).
    window_tx: tokio::sync::mpsc::Sender<UpstreamNotification>,
    /// Receiver for window notifications, taken once by the forwarding task.
    window_rx: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<UpstreamNotification>>>,
    /// Sender for downstream-initiated requests forwarded to the editor with a
    /// response relayed back (`window/showMessageRequest`, `window/showDocument`,
    /// `workspace/applyEdit` — answered locally when the editor lacks the
    /// capability).
    ///
    /// Cloned into each reader task. Unbounded: a dropped request would hang the
    /// downstream waiting for a response (loss-intolerant, like `upstream_tx`).
    upstream_request_tx: tokio::sync::mpsc::UnboundedSender<UpstreamRequest>,
    /// Receiver for upstream requests, taken once by the forwarding task.
    upstream_request_rx:
        std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<UpstreamRequest>>>,
    /// Remaps downstream-declared work-done progress tokens to globally unique
    /// upstream tokens (window-work-done-progress bridging). Shared with every
    /// reader task (to register/translate) and the cancel path (to route a
    /// client `window/workDoneProgress/cancel` to the owning downstream).
    progress_registry: Arc<super::ProgressRegistry>,
    /// Routes bridge-minted per-server client-progress tokens to their
    /// aggregator (ls-bridge-client-progress). Shared with every reader task (to
    /// route an incoming `$/progress`) and the dispatch path (register on
    /// fan-out / deregister on completion).
    client_progress_registry: Arc<super::ClientProgressRegistry>,
    /// Tracks downstream-initiated requests forwarded to the editor or another
    /// peer so `$/cancelRequest` (or connection death) can stop the matching
    /// operation. Shared with every reader task (to register/fire) and the
    /// editor/peer forwarding tasks (to await/drop). Distinct from
    /// `upstream_request_registry`, which is the *outbound* (editor → downstream)
    /// cancel direction.
    inbound_request_registry: super::InboundRequestRegistry,
    /// Palette command name → origin server (#628 palette-fired executeCommand).
    command_origins: Arc<CommandOriginRegistry>,
    /// What each connection advertised of `kakehashi/virtualDocument/prepare`
    /// in its last handshake, so a (host, injection) pair none of whose
    /// candidates prepares is not held back on each revision to find that
    /// out again; and the prepare epoch.
    /// `None` with experimental features off (decided once, at
    /// construction): no connection's advertisement is then recorded.
    prepare_advertisements: Option<Arc<PrepareAdvertisements>>,
    /// The failures the prepare registry holds regions on, read in place
    /// (see [`Self::prepare_failed`]). Installed with the prepare layer.
    prepare_failures: std::sync::OnceLock<super::prepare_registry::PrepareFailures>,
}

impl Default for LanguageServerPool {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageServerPool {
    /// Create a new language server pool.
    ///
    /// `pub` for cancel forwarding middleware setup: a shared
    /// `Arc<LanguageServerPool>` is passed to both `Kakehashi::with_pool()` and
    /// `CancelForwarder::new()`.
    pub fn new() -> Self {
        let (upstream_tx, upstream_rx) = tokio::sync::mpsc::unbounded_channel();
        let (window_tx, window_rx) =
            tokio::sync::mpsc::channel(super::actor::WINDOW_NOTIFICATION_QUEUE_CAPACITY);
        let (upstream_request_tx, upstream_request_rx) = tokio::sync::mpsc::unbounded_channel();
        let document_tracker = Arc::new(DocumentTracker::new());
        let host_documents = Arc::new(Mutex::new(HashMap::new()));
        Self {
            connections: Mutex::new(HashMap::new()),
            #[cfg(test)]
            before_announce: std::sync::Mutex::new(None),
            #[cfg(test)]
            after_resolve: std::sync::Mutex::new(None),
            peer_directory: Arc::new(super::peer::PeerDirectory::new(
                Arc::clone(&document_tracker),
                Arc::clone(&host_documents),
            )),
            shutting_down: AtomicBool::new(false),
            document_tracker,
            open_transition_locks: Arc::new(DashMap::new()),
            host_lifecycle_locks: DashMap::new(),
            latest_virtual_contents: DashMap::new(),
            host_documents,
            host_routing_suppressed: DashMap::new(),
            host_routing_decided: DashMap::new(),
            host_routing_by_server: DashMap::new(),
            host_routing_workspace_folders: DashMap::new(),
            host_routing_rootless: DashMap::new(),
            host_routing_pending: DashMap::new(),
            virtual_routing_pending: DashMap::new(),
            pending_reopen: Arc::new(PendingReopenRegistry::default()),
            crash_recovery: CrashRecoveryRegistry::default(),
            diagnostic_pull_baselines: DashMap::new(),
            diagnostic_document_generations: DashMap::new(),
            diagnostic_pull_generations: DashMap::new(),
            diagnostic_pull_lock: std::sync::Mutex::new(()),
            diagnostic_pull_request_sequence: AtomicU64::new(1),
            diagnostic_pull_applied_sequences: DashMap::new(),
            diagnostic_host_epoch: AtomicU64::new(1),
            diagnostic_host_generations: DashMap::new(),
            upstream_request_registry: std::sync::Mutex::new(HashMap::new()),
            upstream_cancel_handles: std::sync::Mutex::new(HashMap::new()),
            cancel_metrics: CancelForwardingMetrics::default(),
            consecutive_panic_counts: std::sync::Mutex::new(HashMap::new()),
            client_workspace: super::ClientWorkspace::default(),
            client_capabilities: OnceLock::new(),
            log_message_level: AtomicU8::new(
                crate::config::settings::LogMessageLevel::Info.as_u8(),
            ),
            upstream_tx,
            upstream_rx: std::sync::Mutex::new(Some(upstream_rx)),
            window_tx,
            window_rx: std::sync::Mutex::new(Some(window_rx)),
            upstream_request_tx,
            upstream_request_rx: std::sync::Mutex::new(Some(upstream_request_rx)),
            progress_registry: Arc::new(super::ProgressRegistry::new()),
            client_progress_registry: Arc::new(super::ClientProgressRegistry::new()),
            inbound_request_registry: super::InboundRequestRegistry::default(),
            command_origins: Arc::new(CommandOriginRegistry::default()),
            prepare_advertisements: crate::experimental::enabled().then(Arc::default),
            prepare_failures: std::sync::OnceLock::new(),
        }
    }

    /// What is known about the raw palette command names downstream servers have
    /// advertised (#628 palette-fired executeCommand).
    ///
    /// Two questions, not one: whether a name is one the editor was told about
    /// (the decode gate), and which of its origins could be RECONNECTED if none
    /// is live. It does not say which connection should run a live command —
    /// that is decided by scanning the connections map, the only view that
    /// cannot lag a handshake.
    pub(crate) fn command_origins(&self) -> &CommandOriginRegistry {
        &self.command_origins
    }

    /// Whether the editor will accept a dynamic `workspace/executeCommand`
    /// registration — it does only if it advertised `dynamicRegistration` (LSP
    /// spec). Both registering and RETIRING a palette command must ask, or a
    /// retirement names ids the editor was never given.
    fn client_supports_dynamic_command_registration(&self) -> bool {
        self.client_capabilities()
            .and_then(|caps| caps.workspace)
            .and_then(|ws| ws.execute_command)
            .and_then(|ec| ec.dynamic_registration)
            .unwrap_or(false)
    }

    /// Tell the USER, not just the log, that a request they invoked could not be
    /// served — as a `window/logMessage` at WARNING.
    ///
    /// `log::warn!` is invisible at the default log level (the binary installs
    /// `env_logger` with no default directive, so an unset `RUST_LOG` filters at
    /// ERROR), which makes "fail soft with a warning" indistinguishable from
    /// "fail silently" for anyone not already debugging. The editor-bound
    /// `window/logMessage` gate defaults to `Info`, which admits WARNING, so this
    /// reaches the editor's log with no configuration.
    ///
    /// Best-effort like every other user of this channel: a full queue drops the
    /// message rather than stalling the caller.
    pub(crate) fn warn_to_editor(&self, message: String) {
        if self
            .window_tx
            .try_send(UpstreamNotification::LogMessage {
                typ: tower_lsp_server::ls_types::MessageType::WARNING,
                message: format!("[kakehashi] {message}"),
            })
            .is_err()
        {
            // The `warn!` at the call site already recorded the condition; this
            // only means the editor will not hear about it.
            log::debug!(
                target: "kakehashi::bridge",
                "Dropping editor warning (window queue full or forwarding loop gone)"
            );
        }
    }

    /// The existing `Ready` connection for `key`, if one is live — and, when
    /// `config` is given, only if its SPAWN config still matches.
    ///
    /// Every acquisition through `get_or_create_connection_resolved` compares the
    /// live handle's launch config and treats a mismatch as `Failed` (respawn).
    /// A by-key fast path that skipped that check would hand back a process
    /// spawned from a superseded `cmd`: the settings snapshot is published before
    /// `propagate_settings` finishes invalidating connections, so there is a real
    /// window in which a request reads new settings and finds the old process.
    /// Passing `None` keeps the plain state-only filter for callers that have no
    /// config to compare (execute-command-routing-token).
    pub(crate) async fn ready_connection_by_key_for_config(
        &self,
        key: &ConnectionKey,
        config: Option<&crate::config::settings::BridgeServerConfig>,
    ) -> Option<Arc<ConnectionHandle>> {
        let connections = self.connections.lock().await;
        connections
            .get(key)
            .filter(|handle| handle.state() == ConnectionState::Ready)
            .filter(|handle| config.is_none_or(|config| handle.matches_launch_config(config)))
            .filter(|_| {
                !self
                    .document_tracker
                    .virtual_uri_provenance_limit_reached(key)
            })
            .map(Arc::clone)
    }

    /// The live `Ready` connection under `key` **at** `expected_generation`,
    /// for the resolve envelopes that name their producer by key and
    /// generation. The generation is compared under the same `connections`
    /// lock as the handle read: it only advances under that lock as the old
    /// handle is retired, so a caller that compared it outside the lock could
    /// acquire the replacement in the gap. `config` is compared as in
    /// [`ready_connection_by_key_for_config`](Self::ready_connection_by_key_for_config).
    pub(crate) async fn ready_producer_by_key(
        &self,
        key: &ConnectionKey,
        config: Option<&crate::config::settings::BridgeServerConfig>,
        expected_generation: u64,
    ) -> Option<Arc<ConnectionHandle>> {
        let connections = self.connections.lock().await;
        if self.document_connection_generation(key) != expected_generation {
            return None;
        }
        connections
            .get(key)
            .filter(|handle| handle.state() == ConnectionState::Ready)
            .filter(|handle| config.is_none_or(|config| handle.matches_launch_config(config)))
            .map(Arc::clone)
    }

    /// Shared registry of in-flight forwarded requests, handed to the forwarding
    /// loop so it can await each request's cancel token and drop settled entries
    /// (#404).
    pub(crate) fn inbound_request_registry(&self) -> super::InboundRequestRegistry {
        self.inbound_request_registry.clone()
    }

    pub(crate) async fn set_log_message_level(
        &self,
        level: crate::config::settings::LogMessageLevel,
    ) {
        self.log_message_level
            .store(level.as_u8(), Ordering::Release);
        let connections = self.connections.lock().await;
        for handle in connections.values() {
            handle.dynamic_capabilities().store_log_message_level(level);
        }
    }

    /// Shared work-done progress token registry (for seam tests that need to
    /// register a token and observe cancel routing).
    #[cfg(test)]
    pub(crate) fn progress_registry(&self) -> &Arc<super::ProgressRegistry> {
        &self.progress_registry
    }

    /// Routes bridge-minted client-progress tokens to their aggregator
    /// (ls-bridge-client-progress); shared with reader tasks (route incoming
    /// `$/progress`) and the dispatch path (register/deregister).
    pub(crate) fn client_progress_registry(&self) -> &Arc<super::ClientProgressRegistry> {
        &self.client_progress_registry
    }

    /// A clone of the upstream-notification sender, for emitting aggregated
    /// client progress (and its synthetic teardown `End`) to the editor.
    pub(crate) fn upstream_tx(
        &self,
    ) -> tokio::sync::mpsc::UnboundedSender<super::UpstreamNotification> {
        self.upstream_tx.clone()
    }

    /// Seed the client workspace from upstream initialize: the client's root
    /// URI and the folders forwarded to downstream servers.
    pub(crate) fn seed_client_workspace(
        &self,
        root_uri: Option<String>,
        folders: Option<Vec<tower_lsp_server::ls_types::WorkspaceFolder>>,
    ) {
        self.client_workspace.seed(root_uri, folders);
    }

    /// The client workspace folders and their root, read
    /// together: callers needing both must take them from one snapshot.
    pub(crate) fn client_workspace(&self) -> super::ClientWorkspaceSnapshot {
        self.client_workspace.snapshot()
    }

    /// Update the upstream client workspace snapshot used by future
    /// client-fallback downstream connections.
    ///
    /// Returns whether the event described a change at all, so the caller
    /// (`did_change_workspace_folders_impl`) can skip the settings reload it
    /// owns for an event this function already found to be a no-op, instead
    /// of duplicating the emptiness check.
    pub(crate) async fn apply_workspace_folder_change(
        &self,
        added: Vec<tower_lsp_server::ls_types::WorkspaceFolder>,
        removed: &[tower_lsp_server::ls_types::WorkspaceFolder],
    ) -> bool {
        // An event naming neither an addition nor a removal describes no
        // change: `ClientWorkspace::apply_change` is a no-op for it, so the
        // client workspace snapshot cannot move. Returning here rather than
        // letting the body run unconditionally matters beyond that snapshot,
        // though — the recycle loop below does not look at the event either,
        // so without this guard a folder-change-incapable fallback would be
        // invalidated, recycled, and armed for re-open over a notification
        // that named nothing.
        if added.is_empty() && removed.is_empty() {
            return false;
        }

        // The root is derived from the folder list on read, under the same
        // lock, so no interleaving of changes and readers can pair a root
        // with folders it does not belong to (#955) — whether or not the
        // caller serializes changes.
        self.client_workspace.apply_change(added.clone(), removed);

        let mut connections = self.connections.lock().await;
        let mut invalidated = Vec::new();
        for (key, handle) in connections.iter() {
            let follows_client_workspace = key.is_client_fallback();
            if !follows_client_workspace {
                // Marker-owned connections derive their folders from the
                // marker-root walk, not this client snapshot. A shared
                // connection's folder set is acquisition-driven after spawn
                // (roots join via `announce_shared_root`) — and when a
                // marker-less acquisition spawned it, its INITIAL seed is the
                // client snapshot of that moment. This loop
                // deliberately does not keep that seed current: the set has
                // one writer after spawn (acquisitions), and forwarding client
                // changes would need per-folder provenance to avoid removing a
                // folder a marker acquisition also claims. The accepted cost
                // is that a client-seeded shared connection answers
                // workspace-folder pulls from its initialize-time snapshot
                // until marker roots join.
                continue;
            }
            if handle.state() == ConnectionState::Initializing {
                // Its initialize request captured the old snapshot and an LSP
                // notification cannot be sent until after `initialized`.
                // Recycle it so the next acquisition handshakes with the
                // committed snapshot instead of retaining stale folders.
                invalidated.push(key.clone());
                continue;
            }
            if handle.state() != ConnectionState::Ready {
                continue;
            }
            if !handle.supports_workspace_folder_changes() {
                invalidated.push(key.clone());
                continue;
            }
            // Queue and commit under the handle's folder-set lock, so a server
            // pulling `workspace/workspaceFolders` on the notification's heels
            // cannot read the pre-change set; and under the registration's
            // lease, so an unregistration since the check above is recycled
            // like any incapable connection rather than sent to (#968).
            let queued =
                handle
                    .workspace_folders()
                    .change_and_announce(added.clone(), removed, || {
                        handle.send_folder_change(build_did_change_workspace_folders_notification(
                            added.clone(),
                            removed.to_vec(),
                        )) == Some(NotificationSendResult::Queued)
                    });
            if !queued {
                invalidated.push(key.clone());
            }
        }
        let stale_handles = self
            .retire_invalidated_connections(&mut connections, invalidated)
            .await;
        drop(connections);
        for (key, handle) in stale_handles {
            shutdown_invalidated_connection(key, handle);
        }
        true
    }

    /// Remove each of `invalidated` from the held `connections` map and purge
    /// everything keyed on it — host routing, tracked documents, open-transition
    /// locks — arming each key for a re-open by its eventual replacement (a
    /// consolidated divert expects none: its debt stays armed, unclaimed,
    /// until some later spawn under that key).
    ///
    /// Returns the removed handles, already marked shutting down, for the
    /// caller to [`shutdown_invalidated_connection`] once it has released
    /// `connections`.
    async fn retire_invalidated_connections(
        &self,
        connections: &mut HashMap<ConnectionKey, Arc<ConnectionHandle>>,
        invalidated: Vec<ConnectionKey>,
    ) -> Vec<(ConnectionKey, Arc<ConnectionHandle>)> {
        let mut stale_handles = Vec::new();
        for key in invalidated {
            if let Some(handle) = connections.get(&key) {
                handle.begin_shutdown();
                if let Some(advertisements) = &self.prepare_advertisements {
                    advertisements.retire(handle);
                }
            }
            self.host_documents.lock().await.retain(|_, connections| {
                connections.remove(&key);
                !connections.is_empty()
            });
            self.clear_host_routing_for_connection(&key);
            self.document_tracker.purge_connection(&key).await;
            // Arm before the replacement can claim: what this connection held
            // is irrelevant, only that it owes a re-open. A connection dropped
            // mid-handshake held nothing at all, which is exactly the case a
            // host-list-shaped record would have skipped.
            self.pending_reopen.arm(&key);
            self.purge_open_transition_locks(&key).await;
            if let Some(handle) = connections.remove(&key) {
                stale_handles.push((key, handle));
            }
        }
        stale_handles
    }

    /// Retire `server_name`'s diverted per-root connections once its shared
    /// instance has become folder-change capable (#968).
    ///
    /// A shared instance whose server registers `didChangeWorkspaceFolders`
    /// dynamically looks incapable between Ready and that registration, so
    /// roots acquired in that window (a session-restore burst, typically) are
    /// diverted to per-root processes. Once it registers, routing already
    /// resolves those roots to the shared key; retiring their processes is
    /// what stops them serving what they already hold. Nothing is migrated:
    /// injected-region documents are re-opened on the shared instance by the
    /// respawn repair requested below, and host-bridged ones by an upstream
    /// re-sync (their text lives there); both acquire the shared instance
    /// through paths that announce the root ahead of the `didOpen`.
    ///
    /// Only marker-rooted keys launched under the preference are diverts — the
    /// shared routing never mints a client-root key for this server. The
    /// capability is re-checked on the live shared connection under
    /// `connections`, so a request that outlived an unregistration (or a
    /// replacement that never registered) retires nothing. A divert racing
    /// this sweep can still land after it; its handshake completion queues
    /// another consolidation, as does a subsequent root acquisition through
    /// `resolve_acquire`. A divert the sweep retires mid-handshake falls back
    /// to the shared instance (both
    /// `get_or_create_connection_wait_ready` and the fast-fail
    /// `get_or_create_connection_with_timeout`).
    pub(crate) async fn consolidate_shared_instance(&self, server_name: &str) {
        let shared_key = ConnectionKey::shared(server_name);
        let mut connections = self.connections.lock().await;
        // Live, not necessarily Ready: `initialized` goes out before the
        // handshake flips the state, so a server registering in its
        // `initialized` handler can be heard while still Initializing — and
        // acquisitions already route to an Initializing shared instance.
        let Some(shared) = connections.get(&shared_key).map(Arc::clone) else {
            return;
        };
        // A shared key is not proof of the opt-in: a routing answer of
        // `workspaceFolders: []` puts an ordinary per-root server's rootless
        // documents there too, and that server's marker-rooted connections
        // are its configuration, not diverts. (Production handles record
        // their launch config before they are inserted.)
        if !(matches!(
            shared.state(),
            ConnectionState::Initializing | ConnectionState::Ready
        ) && shared.supports_workspace_folder_changes()
            && shared
                .launch_config()
                .is_none_or(|config| config.prefers_shared_instance()))
        {
            return;
        }
        // A marker-rooted connection launched WITHOUT the preference is a
        // per-root instance by configuration, not a divert — possible only
        // across a reload flipping the preference, where a caller still
        // holding the old config can spawn under it while the reload's purge
        // runs. A handle with no recorded launch config (still handshaking,
        // or test-built) is taken as launched under the current preference.
        let diverted: Vec<ConnectionKey> = connections
            .iter()
            .filter(|(key, handle)| {
                key.server() == server_name
                    && !key.is_shared()
                    && !key.is_client_fallback()
                    && handle
                        .launch_config()
                        .is_none_or(|config| config.prefers_shared_instance())
            })
            .map(|(key, _)| key.clone())
            .collect();
        if diverted.is_empty() {
            return;
        }
        // A retired key's pull lineage must not outlive it: were the root
        // diverted again (after an unregistration), its new process would be
        // sent a `previousResultId` minted by the old one.
        self.invalidate_diagnostic_connections(&diverted);
        log::info!(
            target: "kakehashi::bridge",
            "[{server_name}] shared instance now accepts workspace-folder changes; \
             retiring {} per-root instance(s)",
            diverted.len()
        );
        let stale_handles = self
            .retire_invalidated_connections(&mut connections, diverted)
            .await;
        // Their documents now route to the shared key, but nothing would open
        // them there until something touches each one — an idle tab's pushed
        // diagnostics died with the retired process and would stay gone. Run
        // the respawn repair against the LIVE shared connection: it derives
        // what routes to that key from the documents open now, and opening one
        // that is already open there is a no-op. The retired keys stay armed
        // too, but nothing routes to them any more, so no replacement claims
        // that debt.
        //
        // The barrier is installed BEFORE `connections` is released: from that
        // moment a command whose token names a retired divert is redirected to
        // the shared connection (`reconnect_by_key`), and it must find the
        // re-open pending rather than overtake the didOpens it depends on.
        //
        // A shared instance still handshaking cannot take a sweep yet — it
        // would find no Ready connection and spend the debt (the respawn's own
        // included) on nothing. Its handshake claims just before flipping
        // Ready and re-opens after, so arm now and let it; if it claimed
        // before our arm (finding nothing), wait for Ready below and claim
        // the debt ourselves — a claim the handshake beat returns `None`.
        // This runs on the upstream loop's own task, so the wait holds up no
        // request.
        self.pending_reopen.arm(&shared_key);
        let handshaking = shared.state() == ConnectionState::Initializing;
        let reopen = (shared.state() == ConnectionState::Ready)
            .then(|| self.pending_reopen.claim(&shared_key))
            .flatten();
        drop(connections);
        for (key, handle) in stale_handles {
            shutdown_invalidated_connection(key, handle);
        }
        let reopen = match reopen {
            None if handshaking => shared
                .wait_for_ready(Duration::from_secs(INIT_TIMEOUT_SECS))
                .await
                .ok()
                .and_then(|()| self.pending_reopen.claim(&shared_key)),
            reopen => reopen,
        };
        // Every re-open includes hosts and injections. If the handshake
        // claimed this debt, it owns both layers and their completion barrier.
        let Some(done) = reopen else {
            return;
        };
        if let Err(e) = self
            .upstream_request_tx
            .send(UpstreamRequest::ReopenDocuments {
                key: shared_key.clone(),
                done,
            })
        {
            log::warn!(
                target: "kakehashi::bridge",
                "Failed to queue re-open of consolidated documents on {shared_key} \
                 (forwarding loop gone): {e}"
            );
            if let UpstreamRequest::ReopenDocuments { done, .. } = e.0 {
                self.pending_reopen.rearm(&shared_key, &done);
            }
        }
    }

    /// Set the upstream client capabilities.
    ///
    /// Called once during upstream initialize to forward capabilities to downstream servers.
    /// Subsequent calls are ignored (OnceLock semantics).
    pub(crate) fn set_client_capabilities(
        &self,
        caps: tower_lsp_server::ls_types::ClientCapabilities,
    ) {
        let _ = self.client_capabilities.set(caps);
    }

    /// Get the upstream client capabilities.
    fn client_capabilities(&self) -> Option<tower_lsp_server::ls_types::ClientCapabilities> {
        self.client_capabilities.get().cloned()
    }

    /// [`Self::client_capabilities`], borrowed: for a read on a hot path.
    pub(in crate::lsp::bridge) fn client_capabilities_ref(
        &self,
    ) -> Option<&tower_lsp_server::ls_types::ClientCapabilities> {
        self.client_capabilities.get()
    }

    /// Take the upstream notification receiver for forwarding to the editor.
    ///
    /// Returns `Some(receiver)` on first call, `None` on subsequent calls.
    /// The receiver should be consumed by a single forwarding task in `initialized()`.
    pub(crate) fn take_upstream_rx(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<UpstreamNotification>> {
        let mut guard = self
            .upstream_rx
            .lock()
            .recover_poison("LanguageServerPool::take_upstream_rx");
        guard.take()
    }

    /// Take the window notification receiver for forwarding to the editor.
    ///
    /// Returns `Some(receiver)` on first call, `None` on subsequent calls.
    /// The receiver should be consumed by the same forwarding task as
    /// `take_upstream_rx`'s.
    pub(crate) fn take_window_rx(
        &self,
    ) -> Option<tokio::sync::mpsc::Receiver<UpstreamNotification>> {
        let mut guard = self
            .window_rx
            .lock()
            .recover_poison("LanguageServerPool::take_window_rx");
        guard.take()
    }

    /// Take the upstream request receiver for forwarding to the editor.
    ///
    /// Returns `Some(receiver)` on first call, `None` on subsequent calls.
    /// The receiver should be consumed by the same forwarding task as
    /// `take_upstream_rx`'s.
    pub(crate) fn take_upstream_request_rx(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<UpstreamRequest>> {
        let mut guard = self
            .upstream_request_rx
            .lock()
            .recover_poison("LanguageServerPool::take_upstream_request_rx");
        guard.take()
    }

    /// Get access to cancel forwarding metrics (for testing).
    #[cfg(test)]
    pub(crate) fn cancel_metrics(&self) -> &CancelForwardingMetrics {
        &self.cancel_metrics
    }

    /// Run `hook` once at the next shared-root announcement.
    #[cfg(test)]
    pub(crate) fn set_before_announce(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_announce
            .lock()
            .recover_poison("LanguageServerPool::set_before_announce") = Some(Box::new(hook));
    }

    /// Run `hook` once when the next acquisition has resolved its route.
    #[cfg(test)]
    pub(crate) fn set_after_resolve(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .after_resolve
            .lock()
            .recover_poison("LanguageServerPool::set_after_resolve") = Some(Box::new(hook));
    }

    /// How many connections the pool holds, for tests outside this module
    /// that need to observe a spawn without reaching into the map.
    #[cfg(test)]
    pub(crate) async fn connection_count(&self) -> usize {
        self.connections.lock().await.len()
    }

    /// Get access to the connections map.
    ///
    /// Used by text_document submodules that need to access connections.
    pub(super) async fn connections(
        &self,
    ) -> tokio::sync::MutexGuard<'_, HashMap<ConnectionKey, Arc<ConnectionHandle>>> {
        self.connections.lock().await
    }

    /// [`Self::connections`] without waiting; `None` while someone else has them.
    pub(super) fn try_connections(
        &self,
    ) -> Option<tokio::sync::MutexGuard<'_, HashMap<ConnectionKey, Arc<ConnectionHandle>>>> {
        self.connections.try_lock().ok()
    }

    #[cfg(test)]
    pub(crate) async fn lock_connections_for_test(
        &self,
    ) -> tokio::sync::MutexGuard<'_, HashMap<ConnectionKey, Arc<ConnectionHandle>>> {
        self.connections.lock().await
    }

    /// Apply a resolved server-config reload to every live connection.
    ///
    /// `resolve` maps a server name to its newly merged config. A server that
    /// vanished, or whose spawn-time config changed, is removed and shut down;
    /// its next use therefore spawns from the new config. `settings` is the one
    /// runtime-mutable field: it is diffed against the connection's current
    /// settings cell and, on a change, the cell is re-stored — so a later
    /// `workspace/configuration` re-pull reflects it — and a best-effort
    /// `workspace/didChangeConfiguration` is pushed (carrying the new value, or
    /// `null` when settings were cleared). Unchanged servers get nothing, so a
    /// global reload does not storm every connection. The cell is updated before
    /// the push so a pull-model server's re-pull never races onto the old value.
    ///
    /// Returns the number of connections that changed (and were pushed), so the
    /// anti-storm behavior is observable to callers and tests.
    pub(crate) async fn propagate_settings(
        &self,
        resolve: impl Fn(&str) -> Option<crate::config::settings::BridgeServerConfig>,
    ) -> usize {
        // A downstream may change diagnostic semantics without changing its
        // document contents, so no previousResultId lineage survives a settings
        // replacement safely.
        let mut connections = self.connections.lock().await;
        let mut invalidated = Vec::new();
        let mut resolved = HashMap::new();
        for (key, handle) in connections.iter() {
            let config = resolve(key.server());
            let launch_changed = match (handle.launch_config(), config.as_ref()) {
                (Some(old), Some(new)) => !same_launch_config(old, new),
                (Some(_), None) => true,
                // Test-only handles created without a spawn snapshot retain the
                // legacy settings-propagation behavior.
                (None, _) => false,
            };
            if launch_changed {
                invalidated.push(key.clone());
            } else {
                resolved.insert(key.clone(), config.and_then(|config| config.settings));
            }
        }

        let mut affected_connections = invalidated.clone();
        affected_connections.extend(connections.iter().filter_map(|(key, handle)| {
            let settings = resolved.get(key).and_then(|settings| settings.as_ref());
            (settings != handle.current_settings().as_deref()).then(|| key.clone())
        }));
        self.invalidate_diagnostic_connections(&affected_connections);

        let stale_handles = self
            .retire_invalidated_connections(&mut connections, invalidated)
            .await;

        let mut pushed = 0;
        for (key, handle) in connections.iter() {
            let resolved = resolved.remove(key).flatten();
            // Diff by value (Arc identity is irrelevant); skip unchanged servers
            // so an unchanged config reload pushes nothing.
            if resolved.as_ref() == handle.current_settings().as_deref() {
                continue;
            }
            // Always advance the cell so a later pull / the post-`initialized`
            // push (path a) reflects the change, even for a connection we don't
            // notify yet. Wrap once in `Arc` and store a cheap `Arc` clone; the
            // inner `Value` is cloned only for an actual push below.
            let resolved = resolved.map(Arc::new);
            handle.store_settings(resolved.clone());
            // Only notify a Ready connection: sending
            // `workspace/didChangeConfiguration` to a still-initializing server
            // would precede its `initialized` and violate LSP ordering. An
            // Initializing connection instead gets its (now-updated) cell pushed
            // by path (a) once the handshake completes. Count only a successful
            // enqueue, so the returned count never reports a dropped push.
            //
            // No `Arc::ptr_eq`-against-the-map liveness recheck is needed here:
            // this loop holds the `connections` lock and iterates the map's live
            // values directly (never retrieve-then-release), so a respawn — which
            // takes the same lock — cannot replace a handle mid-iteration.
            if handle.state() == ConnectionState::Ready {
                let payload = resolved
                    .as_deref()
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let result =
                    handle.send_notification(build_did_change_configuration_notification(payload));
                if result == NotificationSendResult::Queued {
                    pushed += 1;
                }
            }
        }
        drop(connections);
        for (key, handle) in stale_handles {
            shutdown_invalidated_connection(key, handle);
        }
        // A settings change is the ONLY event that can retire a palette command
        // name. Connection removal cannot: every removal site above arms a
        // re-open for the same key, so the connection is expected back, and
        // retiring there would churn the editor's palette on each respawn.
        //
        // "Gone" is SPAWNABILITY, not mere presence in the config. A server left
        // in `languageServers` with `enabled = false` or an empty `cmd` will
        // never advertise anything again, so its commands are exactly as dead as
        // a deleted server's — and asking only whether the entry resolves would
        // leave them registered and inert for the rest of the session.
        //
        // Deliberately a different question from the invalidation loop above,
        // which asks whether a LIVE process still matches its config. This one
        // asks whether a process could ever exist.
        let retired = self.command_origins.retire_unadvertisable(|server| {
            resolve(server).is_some_and(|config| config.is_spawnable_with_wildcard(None))
        });
        // Gated exactly like registration: a client that cannot accept a dynamic
        // registration was never sent one, so unregistering would name ids it
        // never held.
        if !retired.is_empty()
            && self.client_supports_dynamic_command_registration()
            && let Err(e) = self
                .upstream_request_tx
                .send(UpstreamRequest::UnregisterCommands { commands: retired })
        {
            log::warn!(
                target: "kakehashi::bridge",
                "Failed to queue palette-command retirement (forwarding loop gone): {e}"
            );
        }
        pushed
    }

    /// Among `candidates`, the server names that have a **live connection
    /// advertising pull diagnostics** — `textDocument/diagnostic`, via static
    /// initialize caps or a dynamic registration — checked WITHOUT creating a
    /// connection (push-propagation-diagnostic-forwarding "Per-server source and
    /// fallback", #425). Classification is therefore *live*: a server that
    /// registers/unregisters pull support mid-session is reclassified by the
    /// next call.
    ///
    /// The proactive publisher uses this to classify which cached push slots
    /// come from a pull-driven server, so the host-event pull (`PullLayer`) and
    /// that server's spontaneous push don't double-count it.
    ///
    /// Classification is **by server name, not by the producing connection**: a
    /// server with several `(server, root)` connections counts as pull-driven if
    /// *any* of them advertises the capability. Static initialize caps are
    /// identical across instances of one binary, so this only diverges if two
    /// instances hold *different dynamic* diagnostic registrations — an exotic
    /// case that could misclassify the non-registering instance's push. A precise
    /// per-`connection_id` classification belongs to the deferred per-source
    /// fan-in (push-propagation-diagnostic-forwarding); accepted and documented.
    pub(crate) async fn pull_driven_servers(
        &self,
        candidates: &std::collections::HashSet<&str>,
    ) -> std::collections::HashSet<String> {
        if candidates.is_empty() {
            return std::collections::HashSet::new();
        }
        let connections = self.connections.lock().await;
        let mut pull_driven = std::collections::HashSet::new();
        for handle in connections.values() {
            let server = handle.key().server();
            if candidates.contains(server)
                && !pull_driven.contains(server)
                && handle.has_capability("textDocument/diagnostic")
            {
                pull_driven.insert(server.to_string());
                // `pull_driven` only ever holds names from `candidates`, so once
                // every candidate has matched there is nothing left to find —
                // stop scanning the remaining connections.
                if pull_driven.len() == candidates.len() {
                    break;
                }
            }
        }
        pull_driven
    }

    /// Among `candidates`, the server names **known** not to support `method`:
    /// the server has at least one live connection past initialization (`Ready`)
    /// and NONE of its live connections advertises `method` (via static
    /// initialize caps or a dynamic registration) — checked WITHOUT creating a
    /// connection (capability-prefilter-fanout).
    ///
    /// The inverse of `has_capability`: fan-out builders use this to drop a
    /// server from a region's candidate set *before* spawning a task, so a
    /// request never spins up a task + connection lookup only to hit the
    /// per-handler capability gate and return an empty result.
    ///
    /// Deliberately conservative — a candidate is returned ONLY when it has at
    /// least one `Ready` connection AND none of its connections advertises
    /// `method`. Concretely:
    /// - **No live connection at all** → NOT returned. The capability is unknown
    ///   until the server is spawned + handshaked, so the caller keeps it and
    ///   lets the request spawn it, exactly as before this filter existed.
    /// - **Only non-`Ready` connections** (`Initializing`, `Failed`, `Closing`,
    ///   `Closed`) and no `Ready` one → NOT returned. `server_capabilities` may
    ///   not be in yet (`has_capability` is a premature `false`), and
    ///   `get_or_create_connection_wait_ready` waits for `Ready` (or respawns a
    ///   `Failed` one) before checking, so dropping here would skip a server that
    ///   will answer.
    ///
    /// # Soundness boundary and the across-roots limitation
    ///
    /// Classification is **by server name across roots**: a server is capable if
    /// ANY of its `(server, root)` connections advertises `method`, incapable if
    /// it has a `Ready` connection and NONE does. This is exactly sound **iff the
    /// capability is root-invariant** — the near-universal reality, since every
    /// instance of one binary reports identical *static* `initialize`
    /// capabilities (this is what makes a statically pull-incapable server like
    /// basedpyright safe to drop on every root). It is NOT precise about the
    /// serving root: if a `Ready` connection for `(server, rootA)` lacks `method`
    /// while `(server, rootB)` would advertise it, a request in rootB is dropped
    /// even though rootB has no connection yet or only an `Initializing` one — so
    /// the "non-`Ready` is never dropped" rule above holds only when that is the
    /// server's SOLE connection.
    ///
    /// That over-drop can fire only under genuine per-root capability
    /// **divergence** (per-root `initializationOptions` that change advertised
    /// static caps, or a per-instance *dynamic* registration) AND the serving
    /// root having no `Ready`-capable connection. It is impossible in a
    /// single-root workspace, and not permanent: any request via an exempt method
    /// (see `capability_prefilter_applies`) or any other path spawns the
    /// divergent root's instance and self-corrects the classification. Scoping to
    /// the request's `(server, root)` would need a per-server marker resolution
    /// (`resolve_marker_and_key`, filesystem I/O) on this hot path, which would
    /// erode the win this filter exists for; the per-handler capability gate
    /// remains authoritative for every server this does keep.
    pub(crate) async fn servers_known_incapable(
        &self,
        candidates: &std::collections::HashSet<&str>,
        method: &str,
    ) -> std::collections::HashSet<String> {
        if candidates.is_empty() {
            return std::collections::HashSet::new();
        }
        let connections = self.connections.lock().await;
        // Accumulate into `candidates`-lifetime references (via `candidates.get`),
        // NOT borrows of the `connections` map: that lets us drop the lock before
        // the final owned materialization, so the `connections` mutex — contended
        // by every bridge request — is held only for the scan, not the
        // `candidates.iter()/collect()` pass below.
        let mut capable: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut has_ready: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for handle in connections.values() {
            let Some(&candidate) = candidates.get(handle.key().server()) else {
                continue;
            };
            if handle.has_capability(method) {
                capable.insert(candidate);
            }
            if handle.state() == ConnectionState::Ready {
                has_ready.insert(candidate);
            }
        }
        drop(connections);
        candidates
            .iter()
            .filter(|&&name| has_ready.contains(name) && !capable.contains(name))
            .map(|&name| name.to_string())
            .collect()
    }

    /// Host-document sync state (host-document-bridge). Used by the host
    /// request path in `text_document/host.rs`.
    pub(super) async fn host_documents(
        &self,
    ) -> tokio::sync::MutexGuard<'_, HashMap<String, HashMap<ConnectionKey, HostDocSyncState>>>
    {
        self.host_documents.lock().await
    }

    /// Insert a pre-created connection handle for testing.
    ///
    /// This allows tests to set up a pool with a known connection state
    /// without going through the full server spawn + handshake flow. The handle
    /// is keyed by its own `handle.key()` so lookups via the key (didChange,
    /// cancel) agree with the map. `pub(crate)` (not bridge-private) so the
    /// capability-prefilter regression test in `lsp_impl` can seed a Ready
    /// downstream (capability-prefilter-fanout).
    #[cfg(test)]
    pub(crate) async fn insert_connection(&self, handle: Arc<ConnectionHandle>) {
        let mut connections = self.connections.lock().await;
        connections.insert(handle.key().clone(), handle);
    }

    // ========================================
    // DocumentTracker delegation methods
    // ========================================

    /// Snapshot (without removing) every virtual document currently open for a
    /// host URI. Used by the save-notification fan-out (#357).
    pub(crate) async fn host_virtual_docs(&self, host_uri: &Url) -> Vec<OpenedVirtualDoc> {
        self.document_tracker.host_virtual_docs(host_uri).await
    }

    pub(super) fn observe_virtual_uris_for_connection(
        &self,
        connection_key: &ConnectionKey,
        generation: u64,
    ) -> VirtualUriObserver {
        self.document_tracker
            .observe_virtual_uris_for_connection(connection_key, generation)
    }

    /// Remove and return all virtual documents for a host URI.
    ///
    /// Used by did_close module for cleanup.
    pub(super) async fn remove_host_virtual_docs(&self, host_uri: &Url) -> Vec<OpenedVirtualDoc> {
        self.document_tracker
            .remove_host_virtual_docs(host_uri)
            .await
    }

    /// Take virtual documents matching the given ULIDs, removing them from tracking.
    ///
    /// Atomic: lookup and removal happen in a single lock acquisition, preventing
    /// races with concurrent didOpen requests. Documents that were never opened
    /// (not in `host_to_virtual`) are not returned.
    pub(crate) async fn remove_matching_virtual_docs(
        &self,
        host_uri: &Url,
        invalidated_ulids: &[ulid::Ulid],
    ) -> Vec<OpenedVirtualDoc> {
        self.document_tracker
            .remove_matching_virtual_docs(host_uri, invalidated_ulids)
            .await
    }

    pub(crate) async fn remove_replaced_virtual_docs(
        &self,
        host_uri: &Url,
        expected_languages: &std::collections::HashMap<&str, &str>,
    ) -> Vec<OpenedVirtualDoc> {
        self.document_tracker
            .remove_replaced_virtual_docs(host_uri, expected_languages)
            .await
    }

    /// Take the host's opened documents that `should_take` selects; see
    /// `DocumentTracker::take_host_virtual_docs_where`.
    pub(super) async fn take_host_virtual_docs_where(
        &self,
        host_uri: &Url,
        should_take: impl FnMut(&OpenedVirtualDoc) -> bool,
    ) -> Vec<OpenedVirtualDoc> {
        self.document_tracker
            .take_host_virtual_docs_where(host_uri, should_take)
            .await
    }

    /// Remove a document from all tracking state (version tracking and opened state).
    pub(crate) async fn untrack_document(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) {
        self.document_tracker
            .untrack_document(virtual_uri, connection_key)
            .await
    }

    /// Remove a virtual document's `host_to_virtual` registration.
    ///
    /// `untrack_document` clears `document_versions`, `opened_documents`, and
    /// the reverse index but deliberately leaves `host_to_virtual` for the
    /// host-close flow. Scratch documents (concatenated formatting pipeline) are
    /// addressed directly and never go through that flow, so they must remove
    /// their own `host_to_virtual` entry here to avoid lingering / double-close.
    pub(crate) async fn unregister_virtual_doc(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
    ) {
        self.document_tracker
            .unregister_virtual_doc(host_uri, virtual_uri)
            .await
    }

    /// Whether didOpen has been enqueued on at least one downstream connection.
    ///
    /// Fast synchronous check used to gate operations on documents not yet known
    /// downstream. Pre-send claims deliberately remain invisible.
    pub(crate) fn is_document_opened(&self, virtual_uri: &VirtualDocumentUri) -> bool {
        self.document_tracker.is_document_opened(virtual_uri)
    }

    pub(crate) fn is_document_opened_on_connection(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> bool {
        self.document_tracker
            .is_document_opened_on_connection(virtual_uri, connection_key)
    }

    pub(super) fn document_connection_generation(&self, connection_key: &ConnectionKey) -> u64 {
        self.document_tracker.connection_generation(connection_key)
    }

    /// Whether the host document at `host_uri` has been synced (didOpen sent) to a
    /// `_self` host server named `server_name` — i.e. a `host_documents` sync-state
    /// entry exists for that `(uri, server)`. Used to verify host-layer eager open.
    #[cfg(test)]
    pub(crate) async fn is_host_document_opened(&self, host_uri: &Url, server_name: &str) -> bool {
        // Key exactly as `sync_host_document` does (`doc.uri.to_string()`) so the
        // lookup can never diverge from the map's key construction.
        let key = host_uri.to_string();
        self.host_documents()
            .await
            .get(&key)
            .is_some_and(|connections| connections.keys().any(|key| key.server() == server_name))
    }

    /// Whether the host document has been synced on this exact pooled
    /// connection, including its resolved workspace root.
    pub(crate) async fn is_host_document_opened_on_connection(
        &self,
        host_uri: &Url,
        connection_key: &ConnectionKey,
    ) -> bool {
        self.host_documents()
            .await
            .get(host_uri.as_str())
            .is_some_and(|connections| connections.contains_key(connection_key))
    }

    pub(crate) fn set_host_routing_suppressed(
        &self,
        host_uri: &Url,
        connection_key: &ConnectionKey,
    ) {
        self.host_routing_suppressed
            .insert((host_uri.to_string(), connection_key.clone()), ());
        self.host_routing_decided
            .insert((host_uri.to_string(), connection_key.clone()), ());
    }

    pub(crate) fn set_host_routing_decided(&self, host_uri: &Url, connection_key: &ConnectionKey) {
        let key = (host_uri.to_string(), connection_key.clone());
        self.host_routing_suppressed.remove(&key);
        self.host_routing_decided.insert(key, ());
    }

    pub(crate) fn set_host_routing_by_server(
        &self,
        host_uri: &Url,
        server_name: &str,
        enabled: bool,
    ) {
        self.host_routing_by_server
            .insert((host_uri.to_string(), server_name.to_string()), enabled);
    }

    pub(crate) fn host_routing_by_server(&self, host_uri: &Url, server_name: &str) -> Option<bool> {
        self.host_routing_by_server
            .get(&(host_uri.to_string(), server_name.to_string()))
            .map(|entry| *entry)
    }

    pub(crate) fn set_host_routing_workspace_folders(
        &self,
        host_uri: &Url,
        server_name: &str,
        folders: Option<Option<Vec<String>>>,
    ) {
        let key = (host_uri.to_string(), server_name.to_string());
        match folders {
            Some(folders) => {
                self.host_routing_workspace_folders.insert(key, folders);
            }
            None => {
                self.host_routing_workspace_folders.remove(&key);
            }
        }
    }

    pub(crate) fn set_host_routing_rootless(
        &self,
        host_uri: &Url,
        server_name: &str,
        rootless: bool,
    ) {
        let key = (host_uri.to_string(), server_name.to_string());
        if rootless {
            self.host_routing_rootless.insert(key, ());
        } else {
            self.host_routing_rootless.remove(&key);
        }
    }

    pub(crate) fn host_routing_rootless(&self, host_uri: &Url, server_name: &str) -> bool {
        self.host_routing_rootless
            .contains_key(&(host_uri.to_string(), server_name.to_string()))
    }

    pub(crate) fn host_routing_workspace_folders(
        &self,
        host_uri: &Url,
        server_name: &str,
    ) -> Option<Option<Vec<String>>> {
        self.host_routing_workspace_folders
            .get(&(host_uri.to_string(), server_name.to_string()))
            .map(|entry| entry.clone())
    }

    /// Apply routing-selected folders to a shared connection before its
    /// document is opened. The existing shared-root announcement machinery
    /// keeps each notification and folder-set update ordered before the
    /// following `didOpen`.
    pub(crate) async fn apply_host_routing_workspace_folders(
        &self,
        host_uri: &Url,
        server_name: &str,
        handle: &Arc<ConnectionHandle>,
    ) -> io::Result<()> {
        let Some(folders) = self.host_routing_workspace_folders(host_uri, server_name) else {
            return Ok(());
        };
        let Some(folders) = folders else {
            // `null` means that routing has no opinion. Let the ordinary
            // kakehashi marker/client workspace resolution decide instead of
            // replaying the client folders as routing announcements.
            return Ok(());
        };
        if folders.is_empty() {
            return Ok(());
        }
        for folder in folders {
            let folder_uri = match Url::parse(&folder) {
                Ok(uri) => uri,
                Err(error) => {
                    log::debug!(
                        target: "kakehashi::bridge::routing",
                        "Ignoring invalid routing workspace folder {} for {}: {}",
                        folder,
                        server_name,
                        error
                    );
                    continue;
                }
            };
            let Some(marker) = super::root_markers::workspace_at_root(folder_uri) else {
                continue;
            };
            match self.announce_shared_root(handle, &Some(marker)).await {
                // Routing named this handle, so re-resolving cannot divert the
                // document elsewhere: refusing would refuse it on every
                // attempt. A withdrawn server gets the best-effort treatment
                // of any incapable one (#968).
                Err(error) if BridgeError::is_folder_support_withdrawn(&error) => {}
                result => result?,
            }
        }
        Ok(())
    }

    pub(crate) fn begin_host_routing(
        &self,
        host_uri: &Url,
    ) -> Arc<tokio::sync::watch::Sender<bool>> {
        let sender = Arc::new(tokio::sync::watch::channel(false).0);
        self.host_routing_pending
            .insert(host_uri.clone(), Arc::clone(&sender));
        sender
    }

    pub(crate) fn begin_virtual_routing(
        &self,
        host_uri: &Url,
        virtual_uri: &Url,
    ) -> Arc<tokio::sync::watch::Sender<bool>> {
        let sender = Arc::new(tokio::sync::watch::channel(false).0);
        let key = (host_uri.clone(), virtual_uri.clone());
        if let Some(previous) = self
            .virtual_routing_pending
            .insert(key, Arc::clone(&sender))
        {
            let _ = previous.send(true);
        }
        sender
    }

    pub(crate) fn is_virtual_routing_current(
        &self,
        host_uri: &Url,
        virtual_uri: &Url,
        sender: &Arc<tokio::sync::watch::Sender<bool>>,
    ) -> bool {
        self.virtual_routing_pending
            .get(&(host_uri.clone(), virtual_uri.clone()))
            .is_some_and(|current| Arc::ptr_eq(current.value(), sender))
    }

    pub(crate) async fn wait_for_virtual_routing(&self, host_uri: &Url, virtual_uri: &Url) {
        let key = (host_uri.clone(), virtual_uri.clone());
        loop {
            let Some(sender) = self
                .virtual_routing_pending
                .get(&key)
                .map(|entry| Arc::clone(entry.value()))
            else {
                return;
            };
            let mut receiver = sender.subscribe();
            while !*receiver.borrow() {
                if receiver.changed().await.is_err() {
                    break;
                }
            }
            // A notification can mean either completion (the entry was
            // removed) or handoff (the entry was replaced by a newer pass).
            // Re-read the map so an old pass cannot release a waiter into a
            // connection acquired before the newest routing answer.
        }
    }

    pub(crate) fn finish_virtual_routing(
        &self,
        host_uri: &Url,
        virtual_uri: &Url,
        sender: &Arc<tokio::sync::watch::Sender<bool>>,
    ) {
        let key = (host_uri.clone(), virtual_uri.clone());
        if self
            .virtual_routing_pending
            .remove_if(&key, |_, current| Arc::ptr_eq(current, sender))
            .is_some()
        {
            let _ = sender.send(true);
        }
    }

    pub(crate) fn finish_all_virtual_routing(&self, host_uri: &Url) {
        let pending: Vec<_> = self
            .virtual_routing_pending
            .iter()
            .filter(|entry| entry.key().0 == *host_uri)
            .map(|entry| (entry.key().clone(), Arc::clone(entry.value())))
            .collect();
        for (key, sender) in pending {
            if self
                .virtual_routing_pending
                .remove_if(&key, |_, current| Arc::ptr_eq(current, &sender))
                .is_some()
            {
                let _ = sender.send(true);
            }
        }
    }

    pub(crate) async fn wait_for_host_routing(&self, host_uri: &Url) {
        let Some(sender) = self
            .host_routing_pending
            .get(host_uri)
            .map(|entry| Arc::clone(entry.value()))
        else {
            return;
        };
        let mut receiver = sender.subscribe();
        while !*receiver.borrow() {
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }

    pub(crate) fn finish_host_routing(
        &self,
        host_uri: &Url,
        sender: &Arc<tokio::sync::watch::Sender<bool>>,
    ) {
        if self
            .host_routing_pending
            .remove_if(host_uri, |_, current| Arc::ptr_eq(current, sender))
            .is_some()
        {
            let _ = sender.send(true);
        }
    }

    pub(crate) fn finish_all_host_routing(&self, host_uri: &Url) {
        if let Some((_, sender)) = self.host_routing_pending.remove(host_uri) {
            let _ = sender.send(true);
        }
    }

    pub(crate) fn is_host_routing_decided(
        &self,
        host_uri: &Url,
        connection_key: &ConnectionKey,
    ) -> bool {
        self.host_routing_decided
            .contains_key(&(host_uri.to_string(), connection_key.clone()))
    }

    pub(crate) fn is_host_routing_suppressed(
        &self,
        host_uri: &Url,
        connection_key: &ConnectionKey,
    ) -> bool {
        self.host_routing_suppressed
            .contains_key(&(host_uri.to_string(), connection_key.clone()))
    }

    pub(crate) fn clear_host_routing_suppression(&self, host_uri: &Url) {
        self.clear_host_document_routing(host_uri);
        self.finish_all_virtual_routing(host_uri);
    }

    /// A host-language promotion invalidates real-document routing, while a
    /// newer edit's virtual routing pass continues to own its current regions.
    pub(super) fn clear_host_document_routing(&self, host_uri: &Url) {
        let uri = host_uri.to_string();
        self.host_routing_suppressed
            .retain(|(doc_uri, _), _| doc_uri != &uri);
        self.host_routing_decided
            .retain(|(doc_uri, _), _| doc_uri != &uri);
        self.host_routing_by_server
            .retain(|(doc_uri, _), _| doc_uri != &uri);
        self.host_routing_workspace_folders
            .retain(|(doc_uri, _), _| doc_uri != &uri);
        self.host_routing_rootless
            .retain(|(doc_uri, _), _| doc_uri != &uri);
        self.finish_all_host_routing(host_uri);
    }

    /// Forget the routing decided for one connection's copy of a virtual
    /// document, keeping every other server's decision for the same URI.
    /// Exact-key removals, unlike the whole-URI scans of
    /// [`Self::clear_host_document_routing`].
    pub(super) fn clear_virtual_routing_for_connection(
        &self,
        virtual_uri: &Url,
        connection_key: &ConnectionKey,
    ) {
        let by_connection = (virtual_uri.to_string(), connection_key.clone());
        self.host_routing_suppressed.remove(&by_connection);
        self.host_routing_decided.remove(&by_connection);
        let by_server = (by_connection.0, connection_key.server().to_string());
        self.host_routing_by_server.remove(&by_server);
        self.host_routing_workspace_folders.remove(&by_server);
        self.host_routing_rootless.remove(&by_server);
    }

    pub(crate) fn clear_host_routing_for_connection(&self, connection_key: &ConnectionKey) {
        self.host_routing_suppressed
            .retain(|(_, key), _| key != connection_key);
        self.host_routing_decided
            .retain(|(_, key), _| key != connection_key);
    }

    /// The current sync version of the host document at `host_uri` on `server_name`,
    /// or `None` if not synced. `sync_host_document` sets v1 on the didOpen and
    /// bumps it on each content-changing didChange — so a value > 1 proves a re-sync
    /// happened. Used to verify on-edit host re-sync (#431).
    #[cfg(test)]
    pub(crate) async fn host_document_version(
        &self,
        host_uri: &Url,
        server_name: &str,
    ) -> Option<i32> {
        let key = host_uri.to_string();
        self.host_documents()
            .await
            .get(&key)?
            .iter()
            .find(|(connection_key, _)| connection_key.server() == server_name)
            .map(|(_, state)| state.version)
    }

    /// Resolve a virtual-document URI string to its `(host_url, region_id)`
    /// (used by `window/showDocument` translation and cross-region
    /// navigation). See
    /// [`DocumentTracker::resolve_virtual_uri`].
    pub(super) async fn resolve_virtual_uri(&self, virtual_uri: &str) -> Option<(Url, String)> {
        self.document_tracker.resolve_virtual_uri(virtual_uri).await
    }

    /// Batch form of [`Self::resolve_virtual_uri`]; see
    /// [`DocumentTracker::resolve_virtual_uris`].
    pub(super) async fn resolve_virtual_uris<'a>(
        &self,
        virtual_uris: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<&'a str, (Url, String)> {
        self.document_tracker
            .resolve_virtual_uris(virtual_uris)
            .await
    }

    /// What a connection was last sent for a virtual document it has open. See
    /// [`DocumentTracker::last_sent`].
    pub(super) fn last_sent(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
        connection_generation: u64,
    ) -> Option<SentContent> {
        self.document_tracker
            .last_sent(virtual_uri, connection_key, connection_generation)
    }

    /// The version of a virtual document's last send or of the one about to
    /// go out, unless that is not known without waiting. See
    /// [`DocumentTracker::try_document_version`].
    pub(super) fn try_document_version(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
    ) -> Option<i32> {
        self.document_tracker
            .try_document_version(virtual_uri, connection_key)
    }

    /// Find ALL connections (`(server, root)` keys) that have opened a given
    /// virtual document URI.
    ///
    /// Used by did_change to forward notifications to every connection that has
    /// the document open, not just the first one found.
    pub(in crate::lsp::bridge) fn get_all_connections_for_virtual_uri(
        &self,
        virtual_uri: &VirtualDocumentUri,
    ) -> Vec<ConnectionKey> {
        self.document_tracker
            .get_all_connections_for_virtual_uri(virtual_uri)
    }

    pub(super) async fn connections_opening_or_opened(
        &self,
        virtual_uri: &VirtualDocumentUri,
    ) -> Vec<ConnectionKey> {
        self.document_tracker
            .connections_opening_or_opened(virtual_uri)
            .await
    }

    pub(super) fn open_transition_lock(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            &self
                .open_transition_locks
                .entry((connection_key.clone(), virtual_uri.to_uri_string()))
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    pub(super) fn remove_open_transition_lock_if_unshared(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        transition: &Arc<tokio::sync::Mutex<()>>,
    ) {
        let key = (connection_key.clone(), virtual_uri.to_uri_string());
        self.open_transition_locks.remove_if(&key, |_, current| {
            Arc::ptr_eq(current, transition) && Arc::strong_count(current) == 2
        });
    }

    async fn purge_open_transition_locks(&self, connection_key: &ConnectionKey) {
        let transitions: Vec<_> = self
            .open_transition_locks
            .iter()
            .filter(|entry| &entry.key().0 == connection_key)
            .map(|entry| (entry.key().clone(), Arc::clone(entry.value())))
            .collect();
        for (key, transition) in transitions {
            let guard = transition.lock().await;
            drop(guard);
            self.open_transition_locks.remove_if(&key, |_, current| {
                Arc::ptr_eq(current, &transition) && Arc::strong_count(current) == 2
            });
        }
    }

    /// Retire the exact connection whose didClose could not be enqueued.
    ///
    /// A dropped close makes that process's document namespace unknowable: the
    /// downstream may still have the URI open while local callers need it gone.
    /// Purging the generation and arming a reopen restores one coherent state on
    /// the next acquisition. The identity check must happen under `connections`
    /// so a delayed cleanup cannot evict a replacement process.
    pub(super) async fn invalidate_connection_after_didclose_failure(
        &self,
        connection_key: &ConnectionKey,
        failed_handle: &Arc<ConnectionHandle>,
    ) -> bool {
        let mut connections = self.connections.lock().await;
        let Some(current) = connections.get(connection_key) else {
            return false;
        };
        if !Arc::ptr_eq(current, failed_handle) {
            return false;
        }
        // Mark Failed before the first cleanup await. If this invalidation
        // future is cancelled, the next acquisition takes the existing
        // Failed/SpawnNew path and repeats the idempotent purge instead of
        // leaving a Closing entry that fails fast forever.
        failed_handle.set_state(ConnectionState::Failed);
        // What it advertised stands for the replacement that is most
        // likely coming (see `PrepareAdvertisements::adopt`).
        // Own teardown independently of this cleanup future. The purge below
        // can await several locks and be cancelled; the detached, bounded
        // shutdown must still retire the live process before a replacement is
        // allowed to coexist with it.
        shutdown_invalidated_connection(connection_key.clone(), Arc::clone(failed_handle));
        self.host_documents.lock().await.retain(|_, connections| {
            connections.remove(connection_key);
            !connections.is_empty()
        });
        self.clear_host_routing_for_connection(connection_key);
        self.document_tracker.purge_connection(connection_key).await;
        self.pending_reopen.arm(connection_key);
        self.invalidate_diagnostic_connections(std::slice::from_ref(connection_key));
        self.purge_open_transition_locks(connection_key).await;
        connections.remove(connection_key);
        drop(connections);
        true
    }

    /// Wait for an in-flight virtual-document re-open on `key` before sending on
    /// that connection (execute-command-routing-token). Bounded; a no-op when
    /// none is in flight.
    /// Returns `false` when the re-open did not finish in time; the caller must
    /// then fail soft rather than send without the ordering guarantee.
    pub(super) async fn wait_for_pending_reopen(&self, key: &ConnectionKey) -> bool {
        self.pending_reopen.wait_for_reopen(key).await
    }

    /// Arm re-open debt for the RESOLVED key of a key-CHANGING palette
    /// reconnect (`preferSharedInstance` flipped since registration): the
    /// spawn about to happen claims debt under ITS OWN key, and that key never
    /// had a predecessor to arm it — arming it here, BEFORE the acquisition,
    /// lets the handshake claim the debt and run the
    /// derive-from-current-open-documents repair ahead of the command, the
    /// same heal a same-key respawn gets. A no-op when the keys match (the
    /// ordinary case: same-key respawns arm at invalidation). Idempotent, and
    /// recovery also calls `handoff_ready_reopen` after acquisition: an ordinary
    /// acquisition may have finished the destination's handshake before this
    /// new debt was armed.
    pub(crate) fn arm_reopen_if_key_changed(
        &self,
        registry_key: &ConnectionKey,
        resolved_key: &ConnectionKey,
    ) {
        if resolved_key != registry_key {
            self.pending_reopen.arm(resolved_key);
        }
    }

    /// Hand off debt armed after this destination's handshake already claimed
    /// its initial work. Calling after acquisition also closes the interval
    /// between the handshake's claim and its Ready publication.
    pub(crate) async fn handoff_ready_reopen(&self, handle: &Arc<ConnectionHandle>) {
        let connections = self.connections.lock().await;
        let key = handle.key();
        if handle.state() != ConnectionState::Ready
            || !connections
                .get(key)
                .is_some_and(|live| Arc::ptr_eq(live, handle))
        {
            return;
        }
        let Some(done) = self.pending_reopen.claim(key) else {
            return;
        };
        if let Err(error) = self
            .upstream_request_tx
            .send(UpstreamRequest::ReopenDocuments {
                key: key.clone(),
                done,
            })
        {
            log::warn!(target: "kakehashi::bridge", "Failed to queue recovered documents on {key}: {error}");
            if let UpstreamRequest::ReopenDocuments { done, .. } = error.0 {
                self.pending_reopen.rearm(key, &done);
            }
        }
    }

    /// Reconnect to the exact `(server, root)` a routing token names, with no
    /// document to re-resolve the root from (execute-command-routing-token).
    ///
    /// Acquiring with `document_uri: None` would NOT do: for a non-opted-in
    /// server `resolve_acquire` answers a marker-less acquisition with the
    /// client-root fallback key — replacing a marker-rooted connection with a
    /// client-rooted process — and for a `preferSharedInstance` server it
    /// answers the shared key, which loses the marker root the token names
    /// either way. Passing the decoded key straight to the resolved
    /// acquisition avoids that re-resolution entirely.
    ///
    /// Returns `None` (fail soft, warn-logged) for a SHARED key: the marker
    /// roots a dead shared instance was serving died with its folder set, and
    /// this path has no document to re-derive any root from. Routing to a
    /// *live* shared connection works; only reviving a dead one is refused.
    ///
    /// A dead MARKER key of a `preferSharedInstance` server whose shared
    /// instance is now folder-change capable is a divert that consolidation
    /// retired (#968): its root now routes to the shared instance, which is
    /// where its documents were re-opened, so the command goes there instead
    /// of reviving a per-root process that holds nothing. The command then
    /// waits on the shared key's re-open barrier, which covers host-bridged
    /// documents only as far as consolidation's re-sync does (#1116).
    pub(super) async fn reconnect_by_key(
        &self,
        key: &ConnectionKey,
        config: &crate::config::settings::BridgeServerConfig,
    ) -> Option<Arc<ConnectionHandle>> {
        let server = key.server();
        if config.prefers_shared_instance() && !key.is_shared() && !key.is_client_fallback() {
            let shared = {
                let connections = self.connections.lock().await;
                connections
                    .get(&ConnectionKey::shared(server))
                    .map(Arc::clone)
            };
            if let Some(shared) = shared
                && shared.supports_workspace_folder_changes()
                && shared.matches_launch_config(config)
            {
                match shared.state() {
                    ConnectionState::Ready => return Some(shared),
                    // Registered while still handshaking (it can consolidate
                    // then): wait it out rather than revive the retired key,
                    // whose documents already route to the shared instance.
                    // Re-check the launch config after the wait: a reload can
                    // land while it runs, and the handshake can finish before
                    // `propagate_settings` evicts this handle.
                    ConnectionState::Initializing => {
                        return shared
                            .wait_for_ready(Duration::from_secs(INIT_TIMEOUT_SECS))
                            .await
                            .ok()
                            .filter(|()| shared.matches_launch_config(config))
                            .map(|()| shared);
                    }
                    _ => {}
                }
            }
        }
        // A connection can exist under this key and simply not be Ready yet —
        // `ready_connection_by_key_for_config` filters on Ready, so a respawn mid-handshake
        // lands here. Wait it out rather than spawn a second process: this is the
        // wait-through-initialization the previous
        // `get_or_create_connection_wait_ready` call provided, and for a SHARED
        // key it is the only way to reach the instance at all (the revive path
        // below cannot re-root one). Cloned out from under the lock so the guard
        // is not held across the await.
        let existing = {
            let connections = self.connections.lock().await;
            connections.get(key).map(Arc::clone)
        };
        if let Some(handle) = existing
            && handle.state() == ConnectionState::Initializing
        {
            return match handle
                .wait_for_ready(Duration::from_secs(INIT_TIMEOUT_SECS))
                .await
            {
                // Re-check the launch config AFTER the handshake, not before it:
                // the config is only recorded during the handshake, and a
                // settings reload can land while we wait. Without this the
                // Initializing branch would reintroduce exactly the staleness the
                // Ready fast path is gated against — the handshake can finish
                // before `propagate_settings` evicts the handle, handing the
                // command to the superseded executable.
                Ok(()) => {
                    if handle
                        .launch_config()
                        .is_some_and(|live| !same_launch_config(live, config))
                    {
                        log::warn!(
                            target: "kakehashi::bridge",
                            "executeCommand: connection {key} finished initializing under a \
                             superseded config; ignoring"
                        );
                        return None;
                    }
                    Some(handle)
                }
                Err(e) => {
                    log::warn!(
                        target: "kakehashi::bridge",
                        "executeCommand: connection {key} never reached ready: {e}"
                    );
                    None
                }
            };
        }
        if key.is_shared() {
            // Reviving a DEAD shared instance here would re-spawn it rooted at
            // the client root with no way to recover which marker roots it was
            // serving — that knowledge died with the connection, and this path
            // has no document to re-derive any of it from. Refuse conservatively:
            // a live instance is reachable above and via
            // `ready_connection_by_key_for_config`, and the next document
            // acquisition revives the instance with its root intact.
            log::warn!(
                target: "kakehashi::bridge",
                "executeCommand: shared-instance connection for {server:?} is gone and \
                 cannot be re-rooted without a document; ignoring"
            );
            return None;
        }
        let Some(marker) = marker_for_key(key) else {
            log::warn!(
                target: "kakehashi::bridge",
                "executeCommand: routed root {:?} for {server:?} is not a \
                 usable workspace URI; ignoring",
                key.marker_root()
            );
            return None;
        };
        match self
            .acquire_resolved_wait_ready(
                server,
                config,
                key.clone(),
                marker,
                Duration::from_secs(INIT_TIMEOUT_SECS),
                false,
                None,
            )
            .await
        {
            Ok(handle) => Some(handle),
            Err(e) => {
                log::warn!(
                    target: "kakehashi::bridge",
                    "executeCommand: failed to reconnect to {key}: {e}"
                );
                None
            }
        }
    }

    /// [`resolved_connection_key`](Self::resolved_connection_key) plus the
    /// marker workspace an acquisition on the shared key must announce — `None`
    /// for a rootless routing, which announces nothing.
    pub(super) async fn resolved_connection_key_and_marker(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: &Url,
    ) -> (
        ConnectionKey,
        Option<Option<(Url, tower_lsp_server::ls_types::WorkspaceFolder)>>,
    ) {
        if self.host_routing_rootless(document_uri, server_name) {
            return (ConnectionKey::shared(server_name), None);
        }
        let (marker, key, _, _) = self
            .resolve_connection_route(server_name, server_config, Some(document_uri))
            .await;
        (key, Some(marker))
    }

    /// The connection whose reader exited under `connection_id`, when the pool
    /// did not initiate that exit and still holds the connection (#977).
    ///
    /// That covers a crash, a framing error, a liveness timeout on a hung
    /// server, a process that died during its handshake, and a writer wedge
    /// the pool aborted (`fail_and_abort_writer`, which kills the process but
    /// leaves the handle mapped) — every exit after which the connection is
    /// down but still owed. A reader also exits on a deliberate shutdown, a
    /// settings eviction or a replacement; none of those leaves the exited
    /// handle both mapped and `Failed` — shutdown moves it to
    /// `Closing`/`Closed`, and eviction or replacement unmaps it — so that one
    /// check tells them apart.
    pub(crate) async fn crashed_connection(
        &self,
        connection_id: super::ProgressConnectionId,
    ) -> Option<CrashedConnection> {
        if self.shutting_down.load(Ordering::Relaxed) {
            return None;
        }
        let connections = self.connections.lock().await;
        connections
            .values()
            .find(|handle| handle.connection_id() == Some(connection_id))
            .filter(|handle| handle.state() == ConnectionState::Failed)
            .map(|handle| CrashedConnection {
                key: handle.key().clone(),
                uptime: handle.uptime(),
            })
    }

    /// Decide when to recover a crashed connection (see
    /// [`CrashRecoveryRegistry::schedule`]).
    pub(crate) fn schedule_crash_recovery(&self, crashed: &CrashedConnection) -> RecoveryDecision {
        self.crash_recovery.schedule(&crashed.key, crashed.uptime)
    }

    /// Decide when to try `key` again after a respawn failed without starting
    /// a process that could report its own crash — counted like a crash that
    /// ended a start.
    pub(crate) fn schedule_crash_retry(&self, key: &ConnectionKey) -> RecoveryDecision {
        self.crash_recovery.schedule(key, Duration::ZERO)
    }

    /// Record that `key`'s scheduled recovery stood down without respawning
    /// (see [`CrashRecoveryRegistry::stand_down`]).
    pub(crate) fn stand_down_crash_recovery(
        &self,
        key: &ConnectionKey,
        reservation: Reservation,
    ) -> Option<RecoveryDecision> {
        self.crash_recovery.stand_down(key, reservation)
    }

    /// Commit `key`'s scheduled recovery to respawning (see
    /// [`CrashRecoveryRegistry::begin_attempt`]).
    pub(crate) fn commit_crash_recovery_attempt(
        &self,
        key: &ConnectionKey,
        reservation: Reservation,
    ) {
        self.crash_recovery.begin_attempt(key, reservation);
    }

    /// Start a scheduled recovery of `key`: whether the connection the pool
    /// holds for it is still a failed one. Shutdown, a settings eviction, or an
    /// edit or request that already brought up a live replacement leave nothing
    /// for recovery to do.
    ///
    /// Asked of the KEY, not of the handle that crashed: when a replacement
    /// spawned during the delay has crashed too, its own crash report found this
    /// recovery already scheduled and stood down, so this recovery must now
    /// serve it. Nor is the crashed handle held across the delay — holding it
    /// would keep a hung (liveness-failed but running) process alive until the
    /// attempt ends, next to its replacement.
    ///
    /// `after_own_failure` is for a retry of a respawn that itself failed
    /// before inserting a replacement: that failure already removed the
    /// crashed connection, so an empty key is expected and still owed.
    pub(crate) async fn begin_crash_recovery_attempt(
        &self,
        key: &ConnectionKey,
        after_own_failure: bool,
    ) -> bool {
        if self.shutting_down.load(Ordering::Relaxed) {
            return false;
        }
        let connections = self.connections.lock().await;
        match connections.get(key) {
            Some(mapped) => mapped.state() == ConnectionState::Failed,
            None => after_own_failure,
        }
    }

    /// Recovery must not transfer demand after pool shutdown has started.
    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Relaxed)
    }

    /// Whether the pool holds any connection under `key`, in any state.
    pub(crate) async fn holds_connection(&self, key: &ConnectionKey) -> bool {
        self.connections.lock().await.contains_key(key)
    }

    /// Whether the connection the pool holds under `key` has lost its reader,
    /// so that reader's exit reports (or already reported) a crash. `false`
    /// when nothing is mapped, or when the mapped connection failed with its
    /// reader still running — a handshake refused or timed out on a live
    /// process — which reports nothing.
    pub(crate) async fn reports_crash_for(&self, key: &ConnectionKey) -> bool {
        self.connections
            .lock()
            .await
            .get(key)
            .is_some_and(|handle| !handle.router().is_accepting())
    }

    /// Respawn the crashed connection under `key`. The replacement's
    /// handshake claims the re-open its purge armed, so the documents it should
    /// hold are derived and opened the ordinary way
    /// (respawn-reopen-derives-its-targets).
    ///
    /// A shared key needs a current routing document to reconstruct its spawn
    /// workspace (including an explicitly rootless route). The ordinary
    /// document-aware acquire also handles capability fallback and root
    /// announcement; every possible spawn retains the settings admission gate.
    pub(crate) async fn revive_crashed_connection(
        &self,
        key: &ConnectionKey,
        config: &crate::config::settings::BridgeServerConfig,
        document_uri: &Url,
        admit: &(dyn Fn() -> bool + Sync),
    ) -> io::Result<Arc<ConnectionHandle>> {
        if key.is_shared() {
            return self
                .get_or_create_connection_wait_ready_admitted(
                    key.server(),
                    config,
                    Some(document_uri),
                    Duration::from_secs(INIT_TIMEOUT_SECS),
                    Some(admit),
                    Some(key),
                )
                .await;
        }
        let marker = marker_for_key(key).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bridge: root of {key} is not a usable workspace URI"),
            )
        })?;
        self.acquire_resolved_wait_ready(
            key.server(),
            config,
            key.clone(),
            marker,
            Duration::from_secs(INIT_TIMEOUT_SECS),
            false,
            Some(admit),
        )
        .await
    }

    /// Resolve the exact `(server, root)` connection a document currently
    /// routes to, including shared-instance capability fallback.
    pub(crate) async fn resolved_connection_key(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: &Url,
    ) -> ConnectionKey {
        self.resolved_connection_key_and_marker(server_name, server_config, document_uri)
            .await
            .0
    }

    /// Recovery must not treat an initializing shared route as final: it may
    /// divert this document again as soon as capabilities are established.
    pub(crate) async fn recovery_connection_key(
        &self,
        server_name: &str,
        config: &crate::config::settings::BridgeServerConfig,
        document: &Url,
    ) -> Result<ConnectionKey, Arc<ConnectionHandle>> {
        if self.host_routing_rootless(document, server_name) {
            return Ok(ConnectionKey::shared(server_name));
        }
        let (_, key, _, pending) = self
            .resolve_connection_route(server_name, config, Some(document))
            .await;
        match pending {
            Some(handle) => Err(handle),
            None => Ok(key),
        }
    }

    /// Membership check for the save fan-out liveness recheck (avoids the
    /// reverse-index `Vec<ConnectionKey>` clone): is the virtual document at
    /// `virtual_uri` (its URI string) open on `connection_key`?
    pub(super) fn is_virtual_doc_open_on_connection(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
    ) -> bool {
        self.document_tracker
            .is_virtual_doc_open_on_connection(virtual_uri, connection_key)
    }

    /// Register a document as successfully opened (test helper).
    ///
    /// Delegates to `DocumentTracker::register_opened_document()`.
    /// This sets version, host-to-virtual mapping, and opened state atomically.
    #[cfg(test)]
    pub(super) async fn register_opened_document(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) {
        self.document_tracker
            .register_opened_document(host_uri, virtual_uri, connection_key)
            .await
    }

    /// See [`DocumentTracker::hold_opened_index_for_test`].
    #[cfg(test)]
    pub(crate) fn hold_opened_index_for_test(
        &self,
        virtual_uri: &VirtualDocumentUri,
    ) -> impl Sized + '_ {
        self.document_tracker
            .hold_opened_index_for_test(virtual_uri)
    }

    /// See [`Self::latest_virtual_content`].
    #[cfg(test)]
    pub(crate) fn latest_virtual_content_for_test(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
    ) -> Option<Arc<str>> {
        self.latest_virtual_content(host_uri, virtual_uri)
            .map(|latest| Arc::from(latest.as_sent().text))
    }

    /// Whether a `didOpen` of the document is claimed but not yet confirmed.
    #[cfg(test)]
    pub(crate) fn is_opening_for_test(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> bool {
        self.document_tracker
            .open_claim_waiter(virtual_uri, connection_key)
            .is_some()
    }

    /// Record a virtual document as opened on `connection_key` with `content`,
    /// as a confirmed `didOpen` does.
    #[cfg(test)]
    pub(crate) async fn open_document_with_content_for_test(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        content: &str,
    ) {
        self.register_opened_document(host_uri, virtual_uri, connection_key)
            .await;
        let version = self
            .document_tracker
            .document_version(virtual_uri, connection_key)
            .await
            .expect("just registered");
        self.document_tracker.record_sent_for_test(
            virtual_uri,
            connection_key,
            content.into(),
            version,
        );
    }

    /// Forget the documents of `connection_key`, as replacing its process does.
    #[cfg(test)]
    pub(crate) async fn replace_process_for_test(&self, connection_key: &ConnectionKey) {
        self.document_tracker.purge_connection(connection_key).await;
    }

    /// Record `content` as sent to `connection_key`, as a confirmed
    /// `didChange` does; returns the version it was sent with.
    #[cfg(test)]
    pub(crate) async fn forward_content_for_test(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        content: &str,
    ) -> Option<i32> {
        let change = self
            .increment_version_if_content_changed(virtual_uri, connection_key, content)
            .await?;
        self.document_tracker.record_and_queue(
            virtual_uri,
            connection_key,
            content.into(),
            change,
            || (),
            |_| true,
        );
        self.document_tracker
            .held_text(&virtual_uri.to_uri_string(), connection_key)
            .map(|held| held.version)
    }

    /// Open or synchronize a virtual document from a revision-validated snapshot.
    /// The caller keeps that revision stable until enqueue completes.
    pub(crate) async fn ensure_document_opened_from_snapshot<
        'a,
        S: message_sender::MessageSender,
    >(
        &self,
        sender: &mut S,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        virtual_content: impl Into<SentText<'a>>,
        connection_key: &ConnectionKey,
    ) -> io::Result<()> {
        self.ensure_document_opened_with_content(
            sender,
            host_uri,
            virtual_uri,
            VirtualOpenContent::Snapshot(virtual_content.into()),
            connection_key,
        )
        .await
    }

    /// Send `didOpen` for the virtual document if not already opened, registering
    /// all tracking state on success. A document that is already open is left
    /// alone, whatever text it holds; a request needs
    /// [`Self::ensure_document_holds_request_text`].
    ///
    /// Uses `try_claim_for_open()` as a compare-and-swap. Concurrent callers wait
    /// for the owner to enqueue didOpen or finish rollback, then either reuse the
    /// sent open or claim and retry. `host_to_virtual` is registered pre-send for
    /// close cleanup, while routing visibility is promoted only after enqueue.
    ///
    /// Generic over `MessageSender` (channel or `ConnectionHandleSender`) for
    /// the single-writer-loop architecture (ls-bridge-message-ordering).
    pub(crate) async fn ensure_document_opened<'a, S: message_sender::MessageSender>(
        &self,
        sender: &mut S,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        virtual_content: impl Into<SentText<'a>>,
        connection_key: &ConnectionKey,
    ) -> io::Result<()> {
        self.ensure_document_opened_with_content(
            sender,
            host_uri,
            virtual_uri,
            VirtualOpenContent::LatestKnown(virtual_content.into()),
            connection_key,
        )
        .await
    }

    /// Make the server hold the text a request was made for, ahead of that
    /// request, or fail if it cannot:
    ///
    /// - The server holds that text: nothing to do. This is asked first, so a
    ///   request made before an edit still goes out if the server already had
    ///   its text and the edit was in another block, or was undone.
    /// - It holds other text, because a newer one was not forwarded yet or its
    ///   send was dropped: send the request's text while that is the document's
    ///   current text. Later, it could take the server back to old text, so
    ///   fail.
    /// - The document is not open: open it with the request's text. Fail if
    ///   the document has moved on and the text last forwarded for the block is
    ///   another one.
    ///
    /// A `text` a peer prepared comes with its `map`. The token of the
    /// request's revision does not order two answers a peer gave for that
    /// revision, so such a request never sends its text to an open document:
    /// the lifecycle pass alone does, and the request goes out only once it
    /// has. Nor does a request made for text as is replace a prepared text.
    ///
    /// The caller holds `connections` until the request is enqueued. Every
    /// sender of a `didOpen` or `didChange` acquires the document's transition
    /// under that map, so none can put other text between this and the
    /// request. A `didClose` can: it takes the transition alone, and the
    /// server then answers about a document it no longer has.
    ///
    /// If an edit lands after the text was found current, its `didChange` comes
    /// behind the request, because the pass that sends it needs `connections`
    /// as well.
    pub(super) async fn ensure_document_holds_request_text<S: message_sender::MessageSender>(
        &self,
        sender: &mut S,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        text: &RequestText,
        map: Option<&Arc<super::protocol::PreparedMap>>,
        connection_key: &ConnectionKey,
    ) -> io::Result<()> {
        self.ensure_document_opened_with_content(
            sender,
            host_uri,
            virtual_uri,
            VirtualOpenContent::Request { text, map },
            connection_key,
        )
        .await
    }

    /// The part of [`Self::ensure_document_holds_request_text`] for a document
    /// that is open, and a `text` that no peer prepared. Called with the
    /// transition lock held.
    async fn bring_open_document_to_request_text<S: message_sender::MessageSender>(
        &self,
        sender: &mut S,
        virtual_uri: &VirtualDocumentUri,
        text: &RequestText,
        connection_key: &ConnectionKey,
        connection_generation: u64,
    ) -> io::Result<()> {
        let sent = self.last_sent(
            &virtual_uri.to_uri_string(),
            connection_key,
            connection_generation,
        );
        if sent.as_ref().is_some_and(SentContent::is_prepared) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!(
                    "bridge: {connection_key} holds a prepared text of {}",
                    virtual_uri.to_uri_string()
                ),
            ));
        }
        if sent.is_some_and(|sent| sent.is_request_text(text)) {
            return Ok(());
        }
        if text.is_superseded() {
            return Err(superseded_request_text(virtual_uri, connection_key));
        }
        if !self
            .sync_open_document_from_snapshot(
                sender,
                virtual_uri,
                SentText::from(&**text),
                connection_key,
            )
            .await?
        {
            // A close takes a document off the index before it waits for the
            // transition. The recorded text then no longer counts as held,
            // yet there is nothing new to send.
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!(
                    "bridge: {} is being closed on {connection_key}",
                    virtual_uri.to_uri_string()
                ),
            ));
        }
        Ok(())
    }

    /// Called with the document transition lock held so the repair cannot race
    /// another open or content update. Only queued sends advance the content
    /// fingerprint, allowing a failed enqueue to be retried. Returns whether a
    /// `didChange` was sent; it is not when `content` is already recorded as
    /// sent, or when the document is not tracked for this connection.
    async fn sync_open_document_from_snapshot<S: message_sender::MessageSender>(
        &self,
        sender: &mut S,
        virtual_uri: &VirtualDocumentUri,
        content: SentText<'_>,
        connection_key: &ConnectionKey,
    ) -> io::Result<bool> {
        let uri = virtual_uri
            .to_uri_string()
            .parse()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let Some(change) = self
            .increment_version_if_content_changed(virtual_uri, connection_key, content)
            .await
        else {
            return Ok(false);
        };
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier::new(uri, change.version()),
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: content.text.to_owned(),
            }],
        };
        // Serialized before the record's lock is taken: only the enqueue
        // happens under it.
        let payload = message_sender::serialize_notification(JsonRpcNotification::new(
            "textDocument/didChange",
            params,
        ))?;
        self.document_tracker
            .record_and_queue(
                virtual_uri,
                connection_key,
                content,
                change,
                || sender.send_serialized(payload),
                io::Result::is_ok,
            )
            .unwrap_or_else(|| Err(revoked_text(virtual_uri)))
            .map(|()| true)
    }

    /// The text of a block that a forward pass last resolved, whether or not
    /// it was sent anywhere.
    fn latest_virtual_content(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
    ) -> Option<LatestText> {
        let host = self.latest_virtual_contents.get(host_uri)?;
        let regions = host.contents.get(virtual_uri.language())?;
        let content = regions.get(virtual_uri.region_id())?;
        Some(content.value().clone())
    }

    /// Whether a text sent as is, from outside the lifecycle pass, must not
    /// reach `virtual_uri` on this connection: the connection holds a
    /// prepared text of it, or the lifecycle pass holds the region for its
    /// prepare peer. Taken under the document's transition lock, which the
    /// lifecycle pass sends and holds under too.
    #[cfg(test)]
    pub(in crate::lsp::bridge) fn refuses_text_as_is(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> bool {
        // Nothing is ever prepared or held without the prepare layer.
        self.prepares()
            && (self
                .document_tracker
                .held_text(&virtual_uri.to_uri_string(), connection_key)
                .is_some_and(|held| held.map.is_some())
                || self
                    .region_admission(host_uri, virtual_uri.language(), virtual_uri.region_id())
                    .held)
    }

    /// Queue a request to `connection_key` only while it holds the text a
    /// peer prepared from `virtual_text`, the current text of
    /// `virtual_uri`'s region (see `Presentation`): what a resolve of an
    /// item minted from a prepared document is answered from, with nothing
    /// sent to the document first. The text held is checked again as the
    /// request is queued, under the lock every send records under (see
    /// `DocumentTracker::queue_if_holding`). `None`, with nothing queued,
    /// when the connection holds another text (the one prepared before an
    /// edit, one as is, none), or the region's peer failed its input.
    pub(in crate::lsp::bridge) fn queue_if_holding_text_prepared_from<R>(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        virtual_text: &str,
        queue: impl FnOnce() -> R,
    ) -> Option<R> {
        let uri = virtual_uri.to_uri_string();
        let failed = self
            .region_admission(host_uri, virtual_uri.language(), virtual_uri.region_id())
            .failed;
        let Presentation::Prepared(map) = self.document_tracker.presentation(
            &uri,
            connection_key,
            Observed::Now,
            RegionPrepare {
                prepared: true,
                failed,
            },
            virtual_text,
        ) else {
            return None;
        };
        self.document_tracker
            .queue_if_holding(&uri, connection_key, Some(&map), failed, queue)
    }

    async fn ensure_document_opened_with_content<S: message_sender::MessageSender>(
        &self,
        sender: &mut S,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        content: VirtualOpenContent<'_>,
        connection_key: &ConnectionKey,
    ) -> io::Result<()> {
        let connection_generation = self.document_tracker.connection_generation(connection_key);
        let transition = self.open_transition_lock(virtual_uri, connection_key);
        let transition_guard = Arc::clone(&transition).lock_owned().await;
        // Under the transition the lifecycle pass closes held documents
        // under too: a region it holds for its prepare peer is not opened
        // with text as is (a request resolved before its pair gained the
        // peer), whether its own or the last forwarded.
        // Nothing is ever held without the prepare layer.
        // A region its peer failed opens with no text from an answer taken
        // before it failed (the peer no longer gives that answer), as the
        // registry says the moment it is recorded.
        let admission =
            || self.region_admission(host_uri, virtual_uri.language(), virtual_uri.region_id());
        // Whatever the text comes from: a snapshot checked against the
        // host's revision too, as the hold can come after it was taken
        // without moving that revision (an epoch move gaining the pair its
        // peer).
        let provided = content.provided();
        let provided_map = provided.map.map(|map| &**map);
        if admission().refuses(provided_map) {
            drop(transition_guard);
            self.remove_open_transition_lock_if_unshared(virtual_uri, connection_key, &transition);
            return Err(held_for_prepare_peer());
        }
        if !self
            .document_tracker
            .is_document_opened_on_connection(virtual_uri, connection_key)
            && self
                .document_tracker
                .virtual_uri_provenance_limit_reached(connection_key)
        {
            drop(transition_guard);
            self.remove_open_transition_lock_if_unshared(virtual_uri, connection_key, &transition);
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("bridge: virtual URI provenance for {connection_key} requires recycling"),
            ));
        }
        let claim = if self
            .document_tracker
            .try_claim_for_open(virtual_uri, connection_key)
            .await
        {
            self.document_tracker
                .open_claim_waiter(virtual_uri, connection_key)
                .expect("successful claim must have an identity")
        } else {
            if self
                .document_tracker
                .is_document_opened_on_connection(virtual_uri, connection_key)
            {
                let result = match content {
                    VirtualOpenContent::LatestKnown(_) => Ok(()),
                    // Only the lifecycle pass sends an open document a
                    // prepared text. Whether the server holds this one is
                    // checked as the request is queued.
                    VirtualOpenContent::Request { map: Some(_), .. } => Ok(()),
                    VirtualOpenContent::Request { text, map: None } => {
                        self.bring_open_document_to_request_text(
                            sender,
                            virtual_uri,
                            text,
                            connection_key,
                            connection_generation,
                        )
                        .await
                    }
                    VirtualOpenContent::Snapshot(text) => self
                        .sync_open_document_from_snapshot(sender, virtual_uri, text, connection_key)
                        .await
                        .map(|_sent| ()),
                };
                drop(transition_guard);
                self.remove_open_transition_lock_if_unshared(
                    virtual_uri,
                    connection_key,
                    &transition,
                );
                return result;
            }
            // We own the transition lock, so a remaining pre-send claim has no
            // live owner (its task dropped before rollback ran). Finish that
            // rollback synchronously, then take a fresh claim.
            self.document_tracker
                .rollback_open_claim(host_uri, virtual_uri, connection_key)
                .await;
            if !self
                .document_tracker
                .try_claim_for_open(virtual_uri, connection_key)
                .await
            {
                drop(transition_guard);
                self.remove_open_transition_lock_if_unshared(
                    virtual_uri,
                    connection_key,
                    &transition,
                );
                return Err(io::Error::other(
                    "bridge: virtual document claim did not settle",
                ));
            }
            self.document_tracker
                .open_claim_waiter(virtual_uri, connection_key)
                .expect("successful reclaim must have an identity")
        };
        let mut claim_guard = OpenClaimGuard {
            tracker: Arc::clone(&self.document_tracker),
            claim: Arc::clone(&claim),
            transition: Arc::clone(&transition),
            transition_locks: Arc::clone(&self.open_transition_locks),
            host_uri: host_uri.clone(),
            virtual_uri: virtual_uri.clone(),
            connection_key: connection_key.clone(),
            armed: true,
        };
        let Some(version) = self
            .document_tracker
            .document_version(virtual_uri, connection_key)
            .await
        else {
            return Err(io::Error::other(
                "bridge: didOpen claim invalidated before enqueue",
            ));
        };
        // The request's token and the forwarded-content cache are read from here
        // on, after the claim, and not before it. A forward pass records its
        // text and then looks for connections that have the document open or
        // claimed. Reading first would leave a gap in which the pass finds no
        // claim to follow up on and this opens the document with the old text.
        //
        // Compared by the virtual text either was made from, never one side's
        // with the other's prepared text: a pair that gained or lost its peer
        // says nothing about the block.
        let refused = match content {
            VirtualOpenContent::Request { text, .. } if text.is_superseded() => self
                .latest_virtual_content(host_uri, virtual_uri)
                .is_some_and(|latest| latest.as_sent().virtual_text() != provided.virtual_text()),
            _ => false,
        };
        if refused {
            // Before the registration below: a refused document is never
            // opened, so nothing may close it.
            self.abandon_claimed_open(
                host_uri,
                virtual_uri,
                connection_key,
                claim_guard,
                transition_guard,
                &transition,
            )
            .await;
            return Err(superseded_request_text(virtual_uri, connection_key));
        }
        // Register host_to_virtual BEFORE send so that close_host_document
        // can find this document even if the task is aborted after send.
        // The single-writer loop (ls-bridge-message-ordering) guarantees FIFO ordering, so
        // any subsequent didClose queued by close_host_document will arrive
        // after didOpen on the wire.
        self.document_tracker
            .register_pending_document(host_uri, virtual_uri, connection_key)
            .await;
        // Asked again now that the document is registered: the lifecycle
        // pass publishes a hold before its close sweep, which finds only
        // registered documents (an ordering kept on purpose: publishing at
        // the lookup instead would refuse opens the sweep closes today). A
        // hold published while this open awaited its claim, and swept past
        // it, is seen here; one published after this read is followed by a
        // sweep that finds the document and closes it.
        let registered = admission();
        if registered.refuses(provided_map) {
            self.abandon_claimed_open(
                host_uri,
                virtual_uri,
                connection_key,
                claim_guard,
                transition_guard,
                &transition,
            )
            .await;
            return Err(held_for_prepare_peer());
        }
        // A deferred open refreshes from that cache as close to enqueue as
        // possible. A revision-guarded repair already owns newer authoritative
        // text: the cache can still trail the completed parse. So does a
        // request, unless the cache presents the request's own virtual text.
        let current_content = match content {
            VirtualOpenContent::LatestKnown(_) => {
                self.latest_virtual_content(host_uri, virtual_uri)
            }
            VirtualOpenContent::Request { .. } => self
                .latest_virtual_content(host_uri, virtual_uri)
                .filter(|cached| cached.as_sent().virtual_text() == provided.virtual_text()),
            VirtualOpenContent::Snapshot(_) => None,
        };
        // A prepared text opens with the newer of itself and the cached one,
        // by when its answer's input was taken and when the cache was
        // recorded: a cache from before (sent as is before the pair gained its
        // peer, or prepared from an earlier text) would hold back a request
        // whose answer is already in, and a newer one (the lifecycle pass's,
        // as is since the pair lost its peer, say) must not be replaced by the
        // stale request. A text as is opens with the cache — most likely the
        // lifecycle pass's newer text, or the one prepared from a request's
        // text, which the server should hold even though that request then
        // fails its own check.
        // Never a cached text as is for a held region, however new.
        let virtual_content = current_content
            .as_ref()
            .filter(|cached| {
                provided
                    .map
                    .is_none_or(|request| cached.recorded() > request.built())
                    && (cached.map().is_some() || !registered.held)
            })
            .map_or(provided, LatestText::as_sent);
        // Checked again on the text it sends when that is the cached one:
        // an answer its peer failed since is not opened, whichever it is.
        // (Its failure alone: a hold was read on it above.)
        if !matches!(content, VirtualOpenContent::Snapshot(_))
            && admission().refuses_answer(virtual_content.map.map(|map| &**map))
        {
            self.abandon_claimed_open(
                host_uri,
                virtual_uri,
                connection_key,
                claim_guard,
                transition_guard,
                &transition,
            )
            .await;
            return Err(held_for_prepare_peer());
        }
        // What the connection holds is recorded as the didOpen is queued,
        // taken back unless it is (see `DocumentTracker::record_and_queue`):
        // a server pushing diagnostics the moment it opens the document finds
        // its text on record. (The fingerprint also keeps the first
        // position-only host edit, which leaves this region's content
        // unchanged, from re-sending a didChange — and flickering a server
        // that clears on didChange, #422.) Serialized first: only the
        // enqueue happens under the record's lock.
        let queued = message_sender::serialize_notification(build_didopen_notification(
            virtual_uri,
            virtual_content.text,
            version,
        ))
        .and_then(|payload| {
            self.document_tracker
                .record_and_queue(
                    virtual_uri,
                    connection_key,
                    virtual_content,
                    document_tracker::ContentChange::opening(virtual_content.text, version),
                    || sender.send_serialized(payload),
                    io::Result::is_ok,
                )
                .unwrap_or_else(|| Err(revoked_text(virtual_uri)))
        });
        if let Err(e) = queued {
            self.abandon_claimed_open(
                host_uri,
                virtual_uri,
                connection_key,
                claim_guard,
                transition_guard,
                &transition,
            )
            .await;
            return Err(e);
        }
        // Once didOpen has entered the FIFO, promotion must outlive cancellation
        // of this request. Otherwise dropping the caller while the version map is
        // contended rolls the local claim back without a matching didClose and a
        // retry can enqueue a duplicate didOpen to the same producer.
        let tracker = Arc::clone(&self.document_tracker);
        let queued =
            tracker.mark_open_queued(virtual_uri, connection_key, connection_generation, &claim);
        let promotion_host_uri = host_uri.clone();
        let promotion_virtual_uri = virtual_uri.clone();
        let promotion_connection_key = connection_key.clone();
        let promotion_claim = Arc::clone(&claim);
        let transition_locks = Arc::clone(&self.open_transition_locks);
        let promotion = tokio::spawn(async move {
            let promoted = queued
                && tracker
                    .mark_open_sent(
                        &promotion_virtual_uri,
                        &promotion_connection_key,
                        connection_generation,
                        &promotion_claim,
                    )
                    .await;
            if !promoted {
                tracker
                    .rollback_open_claim_if(
                        &promotion_host_uri,
                        &promotion_virtual_uri,
                        &promotion_connection_key,
                        &promotion_claim,
                    )
                    .await;
            }
            claim_guard.disarm();
            drop(claim_guard);
            drop(transition_guard);
            let transition_key = (
                promotion_connection_key,
                promotion_virtual_uri.to_uri_string(),
            );
            transition_locks.remove_if(&transition_key, |_, current| {
                Arc::ptr_eq(current, &transition) && Arc::strong_count(current) == 2
            });
            promoted
        });
        if !promotion.await.unwrap_or(false) {
            return Err(io::Error::other(
                "bridge: didOpen claim invalidated during enqueue",
            ));
        }
        Ok(())
    }

    /// Give up an open whose didOpen was not queued: its claim rolled back,
    /// then its transition released.
    async fn abandon_claimed_open(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        mut claim_guard: OpenClaimGuard,
        transition_guard: tokio::sync::OwnedMutexGuard<()>,
        transition: &Arc<tokio::sync::Mutex<()>>,
    ) {
        self.document_tracker
            .rollback_open_claim_if(host_uri, virtual_uri, connection_key, &claim_guard.claim)
            .await;
        claim_guard.disarm();
        drop(claim_guard);
        drop(transition_guard);
        self.remove_open_transition_lock_if_unshared(virtual_uri, connection_key, transition);
    }

    pub(crate) fn record_latest_virtual_content<'a>(
        &self,
        host_uri: &Url,
        incarnation: u64,
        language: &str,
        region_id: &str,
        content: impl Into<SentText<'a>>,
    ) {
        let content = content.into();
        let Some(host) = self.latest_virtual_contents.get(host_uri) else {
            return;
        };
        if host.incarnation != incarnation {
            return;
        }
        // When it was recorded is read only against a prepared text's
        // answer: nothing to order without experimental features.
        let stamped = self.prepare_advertisements.is_some();
        let stamp = || {
            if stamped {
                super::protocol::next_presentation()
            } else {
                0
            }
        };
        let latest = || {
            if stamped {
                LatestText::Stamped(Arc::new(StampedText {
                    text: content.text.to_string(),
                    map: content.map.cloned(),
                    recorded: std::sync::atomic::AtomicU64::new(stamp()),
                }))
            } else {
                LatestText::Text(Arc::from(content.text))
            }
        };
        match host.contents.get(language) {
            Some(regions) => match regions.get(region_id).filter(|cached| cached.is(content)) {
                Some(cached) => match cached.value() {
                    LatestText::Text(_) => return,
                    held @ LatestText::Stamped(_) if held.is_older(content) => {}
                    LatestText::Stamped(cached) => cached
                        .recorded
                        .store(stamp(), std::sync::atomic::Ordering::Relaxed),
                },
                None => {
                    regions.insert(region_id.to_string(), latest());
                }
            },
            None => {
                host.contents
                    .entry(language.to_string())
                    .or_default()
                    .insert(region_id.to_string(), latest());
            }
        }
        // Only once the text to open with is in: a request checking the hold
        // in between would open the text it replaces. Under the host's
        // guard, as the hold is set: a close waits for both.
        if stamped && let Some(failures) = self.prepare_failures.get() {
            failures.release(host_uri, language, region_id, incarnation);
        }
    }

    /// Note that the lifecycle pass holds `region_id` (under `language`)
    /// for a prepare peer known to prepare it: what was last forwarded for
    /// it was sent as is, and a request opening it lazily must not send
    /// that (or its own text as is) while it waits — or after its peer
    /// failed. Cleared once text is recorded for it again.
    pub(crate) fn hold_latest_virtual_content(
        &self,
        host_uri: &Url,
        incarnation: u64,
        language: &str,
        region_id: &str,
    ) {
        // Nothing is held without the prepare layer. Kept in the prepare
        // registry's table by the incarnation it is for: read under another
        // (a reopen's), it holds nothing.
        // The table is the prepare layer's, installed with it before any
        // pass runs.
        if self.prepares()
            && let Some(failures) = self.prepare_failures.get()
            && let Some(host) = self.latest_virtual_contents.get(host_uri)
            && host.incarnation == incarnation
        {
            failures.withhold(host_uri, language, region_id, incarnation);
            drop(host);
        }
    }

    /// What `connection_key` holds for `virtual_uri`, noted as a resolve is
    /// queued: a resolve has no text check of its own (its item was minted
    /// from the region's text as is — one minted from a prepared text
    /// resolves, if at all, through [`Self::note_held_under`]), so whether
    /// its reply was computed on a text held as is,
    /// and that one, is told afterwards by [`Self::held_unchanged`]. Nothing
    /// is noted without the prepare layer, where every text is held as is.
    pub(crate) fn note_held(&self, virtual_uri: &str, connection_key: &ConnectionKey) -> HeldNote {
        self.note_held_under(virtual_uri, connection_key, None)
    }

    /// [`Self::note_held`] for a resolve whose item was minted through
    /// `expected` (`None`: as is), within the same request: its reply must
    /// be computed on the text that map describes, held at the note and
    /// still at the reply ([`Self::held_unchanged`]).
    pub(crate) fn note_held_under(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
        expected: Option<&super::protocol::PreparedMap>,
    ) -> HeldNote {
        HeldNote(self.prepares().then(|| {
            let (generation, as_is) =
                self.document_tracker
                    .held_under(virtual_uri, connection_key, expected);
            (
                virtual_uri.to_owned(),
                connection_key.clone(),
                generation,
                as_is,
            )
        }))
    }

    /// [`Self::note_held`] for the virtual document of `region_id` (under
    /// `injection_language`) of `host_uri`, as a resolve names it by its
    /// envelope. Empty without the prepare layer, where nothing is noted
    /// (and no URI is built), or for a host URI no virtual document is named
    /// under.
    pub(crate) fn note_region_held(
        &self,
        host_uri: &Url,
        injection_language: &str,
        region_id: &str,
        connection_key: &ConnectionKey,
    ) -> HeldNote {
        if !self.prepares() {
            return HeldNote::default();
        }
        let Ok(host) = crate::lsp::lsp_impl::url_to_uri(host_uri) else {
            return HeldNote::default();
        };
        let virtual_uri = VirtualDocumentUri::new(&host, injection_language, region_id);
        self.note_held(&virtual_uri.to_uri_string(), connection_key)
    }

    /// Whether the reply to a resolve noted as `note` was computed on the
    /// text its item was minted from (held as is, or through the map
    /// [`Self::note_held_under`] names): the connection held it as the
    /// resolve was queued (not a prepared text sent before it, after a peer
    /// was gained), and no text was recorded for the document since (one
    /// sent ahead of it after the note), so the reply is in the coordinates
    /// of the item's text.
    pub(crate) fn held_unchanged(&self, note: &HeldNote) -> bool {
        note.0
            .as_ref()
            .is_none_or(|(virtual_uri, connection_key, generation, as_is)| {
                *as_is
                    && self
                        .held_text(virtual_uri, connection_key)
                        .map(|held| held.generation)
                        == *generation
            })
    }

    /// Whether a text from `answer`'s map (`None`: a text as is) is refused
    /// for `region_id` (under `language`) of `host_uri`: a map its peer
    /// revoked since (see `PreparedMap::revoked`), or a text as is while the
    /// failure the lifecycle pass holds the region on stands (see
    /// `PrepareFailures::admission`). Such a request reads no
    /// coordinates through it, as no push is placed through it. Read as the
    /// failure is recorded; never without the prepare layer.
    pub(crate) fn prepare_failed(
        &self,
        host_uri: &Url,
        language: &str,
        region_id: &str,
        answer: Option<&super::protocol::PreparedMap>,
    ) -> bool {
        match answer {
            Some(map) => map.revoked(),
            None => self.region_admission(host_uri, language, region_id).failed,
        }
    }

    /// What a text meets for `region_id` (under `language`) of `host_uri`
    /// (see [`RegionAdmission`]): the one read of the prepare registry's
    /// table every open and request goes through, at the current epoch and
    /// host incarnation. Nothing is read without the prepare layer.
    pub(crate) fn region_admission(
        &self,
        host_uri: &Url,
        language: &str,
        region_id: &str,
    ) -> RegionAdmission {
        let Some(failures) = self.prepare_failures.get() else {
            return RegionAdmission::default();
        };
        let standing = failures.admission(host_uri, language, region_id, self.prepare_epoch());
        RegionAdmission {
            failed: standing.failed,
            held: self.prepares()
                && standing.withheld.is_some_and(|incarnation| {
                    self.current_host_incarnation(host_uri) == Some(incarnation)
                }),
        }
    }

    /// Read the failures the prepare registry holds regions on (see
    /// [`Self::prepare_failed`]): installed once, with the prepare layer.
    pub(crate) fn install_prepare_failures(
        &self,
        failures: super::prepare_registry::PrepareFailures,
    ) {
        // Once, before anything reads it: a table read before would be
        // another than the registry's, where no failure is ever recorded.
        let installed = self.prepare_failures.set(failures).is_ok();
        debug_assert!(installed, "the prepare failures were read before installed");
    }

    /// Record `prepared` as the region's latest text, as a forwarding pass
    /// does (see [`Self::record_latest_virtual_content`]).
    #[cfg(test)]
    pub(crate) fn record_latest_prepared_for_test(
        &self,
        host_uri: &Url,
        incarnation: u64,
        language: &str,
        region_id: &str,
        prepared: &super::protocol::PreparedDocument,
    ) {
        self.record_latest_virtual_content(
            host_uri,
            incarnation,
            language,
            region_id,
            SentText {
                text: &prepared.text,
                map: Some(&prepared.map),
            },
        );
    }

    /// The failures [`Self::prepare_failed`] reads, installed on first use
    /// for a pool no prepare layer was built over.
    #[cfg(test)]
    pub(crate) fn prepare_failures_for_test(&self) -> &super::prepare_registry::PrepareFailures {
        self.prepare_failures.get_or_init(Default::default)
    }

    /// Whether [`RegionAdmission`] holds `region_id` (under `language`) of
    /// `host_uri`, read under a reference to `host` (its entry in
    /// `latest_virtual_contents`) already held: a withheld mark is for the
    /// incarnation it was set under, read off `host` itself, where
    /// [`Self::region_admission`] would look the host up again under that
    /// reference.
    fn host_withholds(
        &self,
        host_uri: &Url,
        host: &HostVirtualContents,
        language: &str,
        region_id: &str,
    ) -> bool {
        self.prepare_failures.get().is_some_and(|failures| {
            failures
                .admission(host_uri, language, region_id, self.prepare_epoch())
                .withheld
                == Some(host.incarnation)
        })
    }

    /// Whether the host text a prepared request's map describes is still
    /// the region's current host text, read from the region's latest
    /// recorded content in one step: whether it is settled, its hold, then
    /// its map — once the map itself is not revoked.
    ///
    /// - Revoked (its peer failed its input since: see
    ///   `PreparedMap::revoked`): an answer it no longer gives — no. The
    ///   executor refuses such a reply whole once it arrives (see
    ///   [`Self::prepare_failed`]); read here too, a revocation landing
    ///   after that check still places no edit through the map.
    /// - Not settled (the host edited, the lifecycle pass for the edit not
    ///   finished, so the recorded content may predate it; see
    ///   [`Self::note_host_edited`]): the host moved, to a map not known
    ///   yet — no.
    /// - Held (a newer input's answer pending, or failed): the host moved,
    ///   to a map not known yet — no.
    /// - The latest text is the request's very text in the very same
    ///   coordinates (see `PreparedMap::same_coordinates`) — yes.
    /// - Any other text, typed on, re-indented, or sent as is — no. How an
    ///   edit maps depends on the whole text (which lines are blank, what
    ///   an inserted line joins), so no text but the request's is known to
    ///   place it alike. An answer overtaken by a later edit is dropped; the
    ///   client asks again for the latest text, whose answer is kept.
    /// - The region recorded under another language: rerouted — no.
    /// - Nothing recorded for it: an open no pass recorded yet — yes. (A
    ///   region forgotten since is no longer live, which the final check
    ///   reads off the region tracker: see `Sourced::still_current`.)
    ///
    /// The hold is read first: [`Self::record_latest_virtual_content`]
    /// stores a text before it clears the hold, so with the hold read clear
    /// the content read next is at least that text; one seen with the hold
    /// still set is refused either way.
    pub(crate) fn host_text_still_current(
        &self,
        host_uri: &Url,
        language: &str,
        region_id: &str,
        request_map: &super::protocol::PreparedMap,
    ) -> bool {
        if request_map.revoked() {
            return false;
        }
        let Some(host) = self.latest_virtual_contents.get(host_uri) else {
            return true;
        };
        // The edit first: a pass settling at least that version published
        // its holds and texts before it settled, so with it read settled the
        // hold and content read next are at least that pass's.
        let edited = host.edited.load(Ordering::Acquire);
        if host.settled.load(Ordering::Acquire) < edited {
            return false;
        }
        if self.host_withholds(host_uri, &host, language, region_id) {
            return false;
        }
        let latest = host.contents.get(language).and_then(|regions| {
            regions
                .get(region_id)
                .map(|latest| latest.value().map().cloned())
        });
        match latest {
            Some(latest) => {
                super::protocol::PreparedMap::same_coordinates(latest.as_deref(), Some(request_map))
            }
            // Recorded under another language, the region was rerouted (a
            // shebang edit, say): its text is no longer the request's.
            // Recorded under none, it is open but no pass recorded it yet.
            None => !host.contents.iter().any(|regions| {
                regions.key().as_str() != language && regions.value().contains_key(region_id)
            }),
        }
    }

    /// Whether something may still change whether an answer made on
    /// `region_id` of `host_uri` is current while the host's content
    /// version stays put: the host's last edit not settled yet (its pass
    /// may still record the region's text anew), or the region held for its
    /// prepare answer. Read only; with neither, what
    /// [`Self::host_text_still_current`] says holds until the host is
    /// edited again. A host this pool keeps nothing for is settled.
    pub(crate) fn host_settling(&self, host_uri: &Url, language: &str, region_id: &str) -> bool {
        let Some(host) = self.latest_virtual_contents.get(host_uri) else {
            return false;
        };
        host.settled.load(Ordering::Acquire) < host.edited.load(Ordering::Acquire)
            || self.host_withholds(host_uri, &host, language, region_id)
    }

    /// Note that `host_uri`'s text was edited to `content_version`: from
    /// now until the lifecycle pass settles that version, its regions'
    /// latest texts may describe the text before the edit (see
    /// [`Self::host_text_still_current`]). Called as the edit is applied,
    /// before any await. Nothing is kept by a pool that prepares nothing.
    pub(crate) fn note_host_edited(&self, host_uri: &Url, incarnation: u64, content_version: u64) {
        if !self.prepares() {
            return;
        }
        if let Some(host) = self.latest_virtual_contents.get(host_uri)
            && host.incarnation == incarnation
        {
            host.edited.fetch_max(content_version, Ordering::AcqRel);
        }
    }

    /// Note that a lifecycle pass that looked finished publishing
    /// `host_uri`'s holds for `content_version`, and, forwarding, its
    /// regions' texts (see [`Self::note_host_edited`]).
    pub(crate) fn note_host_settled(&self, host_uri: &Url, incarnation: u64, content_version: u64) {
        if !self.prepares() {
            return;
        }
        if let Some(host) = self.latest_virtual_contents.get(host_uri)
            && host.incarnation == incarnation
        {
            host.settled.fetch_max(content_version, Ordering::AcqRel);
        }
    }

    /// The document's lifecycle lock, created on first use. Transitions lock it
    /// exclusively (`write`); requests take [`Self::request_host_lifecycle`],
    /// which locks it shared.
    pub(crate) fn host_lifecycle_lock(&self, host_uri: &Url) -> Arc<tokio::sync::RwLock<()>> {
        Arc::clone(
            self.host_lifecycle_locks
                .entry(host_uri.clone())
                .or_insert_with(|| Arc::new(tokio::sync::RwLock::new(())))
                .value(),
        )
    }

    pub(super) fn set_promoted_host_language(
        &self,
        uri: &Url,
        incarnation: u64,
        admission: HostLanguageAdmission,
    ) -> bool {
        let Some(mut host) = self.latest_virtual_contents.get_mut(uri) else {
            return false;
        };
        if host.incarnation != incarnation {
            return false;
        }
        if admission.is_current() {
            host.promoted_language = Some(admission);
        }
        true
    }

    /// Call under the host lifecycle lock, before routing or syncing. A settings
    /// change expires the fence so a preserved label can acquire a new canonical
    /// base without an old promotion rejecting its valid request contexts.
    pub(crate) fn accepts_host_language(&self, host_uri: &Url, language: &str) -> bool {
        self.latest_virtual_contents
            .get(host_uri)
            .is_none_or(|host| {
                host.promoted_language.as_ref().is_none_or(|admission| {
                    !admission.is_current() || admission.language == language
                })
            })
    }

    pub(crate) fn current_host_incarnation(&self, host_uri: &Url) -> Option<u64> {
        self.latest_virtual_contents
            .get(host_uri)
            .map(|host| host.incarnation)
    }

    pub(crate) fn existing_host_lifecycle_lock(
        &self,
        host_uri: &Url,
    ) -> Option<Arc<tokio::sync::RwLock<()>>> {
        self.host_lifecycle_locks
            .get(host_uri)
            .map(|entry| Arc::clone(entry.value()))
    }

    pub(crate) fn remove_host_lifecycle_lock_if_unshared(
        &self,
        host_uri: &Url,
        lifecycle: &Arc<tokio::sync::RwLock<()>>,
    ) {
        self.host_lifecycle_locks.remove_if(host_uri, |_, current| {
            Arc::ptr_eq(current, lifecycle)
                && Arc::strong_count(current) == 2
                && !self.latest_virtual_contents.contains_key(host_uri)
        });
    }

    pub(crate) async fn open_host_incarnation(&self, host_uri: &Url, incarnation: u64) {
        let lifecycle = self.host_lifecycle_lock(host_uri);
        let _guard = lifecycle.write().await;
        self.latest_virtual_contents.insert(
            host_uri.clone(),
            HostVirtualContents {
                incarnation,
                promoted_language: None,
                contents: DashMap::new(),
                edited: AtomicU64::new(0),
                settled: AtomicU64::new(0),
            },
        );
    }

    pub(crate) async fn close_host_incarnation(&self, host_uri: &Url, incarnation: u64) {
        let lifecycle = self.host_lifecycle_lock(host_uri);
        let guard = lifecycle.write().await;
        // A delayed close from an older lifetime must not clear a fast reopen's
        // cache container.
        self.latest_virtual_contents
            .remove_if(host_uri, |_, host| host.incarnation == incarnation);
        let host_closed = !self.latest_virtual_contents.contains_key(host_uri);
        drop(guard);
        if host_closed {
            self.remove_host_lifecycle_lock_if_unshared(host_uri, &lifecycle);
        }
    }

    pub(crate) fn clear_invalidated_virtual_contents(
        &self,
        host_uri: &Url,
        invalidated_ulids: &[ulid::Ulid],
    ) {
        let invalidated: std::collections::HashSet<String> =
            invalidated_ulids.iter().map(ToString::to_string).collect();
        if let Some(host) = self.latest_virtual_contents.get(host_uri) {
            host.contents.retain(|_, regions| {
                regions.retain(|region_id, _| !invalidated.contains(region_id));
                !regions.is_empty()
            });
        }
    }

    /// Forget the forwarded content of every region not among `live_regions`,
    /// so a region minted anew does not leave its old text cached until the
    /// host closes.
    pub(crate) fn retain_live_virtual_contents(
        &self,
        host_uri: &Url,
        live_regions: &std::collections::HashSet<&str>,
    ) {
        if let Some(host) = self.latest_virtual_contents.get(host_uri) {
            host.contents.retain(|_, regions| {
                regions.retain(|region_id, _| live_regions.contains(region_id.as_str()));
                !regions.is_empty()
            });
        }
    }

    pub(crate) fn clear_replaced_virtual_contents(
        &self,
        host_uri: &Url,
        replaced: &[OpenedVirtualDoc],
    ) {
        if let Some(host) = self.latest_virtual_contents.get(host_uri) {
            for doc in replaced {
                let language = doc.virtual_uri.language();
                let region_id = doc.virtual_uri.region_id();
                let empty = if let Some(regions) = host.contents.get(language) {
                    regions.remove(region_id);
                    regions.is_empty()
                } else {
                    false
                };
                if empty {
                    host.contents.remove(language);
                }
            }
        }
    }

    /// Increment the version of a virtual document and return the new version,
    /// or `None` if the document has not been opened.
    ///
    /// Test-only: production sends always go through
    /// [`Self::increment_version_if_content_changed`] (the content-guarded path,
    /// #422); this bare delegation is retained for the version-tracking unit tests.
    #[cfg(test)]
    pub(super) async fn increment_document_version(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
    ) -> Option<i32> {
        self.document_tracker
            .increment_document_version(virtual_uri, connection_key)
            .await
    }

    /// Increment the version only when `content` differs from the last `didChange`
    /// sent to this connection for this virtual document; `None` skips the re-send
    /// (content unchanged, or the doc isn't registered for this connection). The
    /// content guard keeps a position-only host edit from re-analyzing every region
    /// (#422). Delegates to [`DocumentTracker::increment_version_if_content_changed`].
    pub(super) async fn increment_version_if_content_changed<'a>(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        content: impl Into<SentText<'a>>,
    ) -> Option<document_tracker::ContentChange> {
        self.document_tracker
            .increment_version_if_content_changed(virtual_uri, connection_key, content)
            .await
    }

    /// The stamp of the latest recorded virtual-document content send. See
    /// [`DocumentTracker::sync_sequence`].
    pub(super) fn sync_sequence(&self) -> u64 {
        self.document_tracker.sync_sequence()
    }

    /// Whether the connection named by `receipt` answered its request against
    /// exactly `content` for `virtual_uri`. See
    /// [`DocumentTracker::downstream_holds`].
    pub(crate) fn downstream_holds(
        &self,
        virtual_uri: &str,
        content: &str,
        receipt: &SendReceipt,
    ) -> bool {
        self.document_tracker.downstream_holds(
            virtual_uri,
            content,
            &receipt.connection,
            receipt.sent_by,
        )
    }

    /// Send a didChange of `content` and record it as what the connection
    /// holds (see `DocumentTracker::record_and_queue`): recorded first, so a
    /// push the server answers it with already finds it, and taken back
    /// unless the send was queued. `None`, nothing sent, for a map revoked
    /// since the text was admitted.
    pub(in crate::lsp::bridge) fn send_didchange_recorded(
        &self,
        handle: &Arc<ConnectionHandle>,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        content: SentText<'_>,
        change: document_tracker::ContentChange,
    ) -> Option<NotificationSendResult> {
        // Serialized before the record's lock is taken: only the enqueue
        // happens under it.
        let Some(payload) =
            Self::didchange_payload(&virtual_uri.to_uri_string(), content.text, change.version())
        else {
            return Some(NotificationSendResult::SerializationFailed);
        };
        self.document_tracker.record_and_queue(
            virtual_uri,
            connection_key,
            content,
            change,
            || handle.send_serialized_notification(payload),
            |result| matches!(result, NotificationSendResult::Queued),
        )
    }

    /// Forget which of `host_uri`'s documents a connection was ever sent a
    /// prepared text of (see `DocumentTracker::forget_prepared_history`).
    pub(super) fn forget_prepared_history(&self, host_uri: &Url) {
        // Nothing to forget before any prepared text was sent.
        if !self.document_tracker.ever_held_prepared() {
            return;
        }
        if let Ok(host_uri) = crate::lsp::lsp_impl::url_to_uri(host_uri) {
            self.document_tracker.forget_prepared_history(&host_uri);
        }
    }

    /// How coordinates `connection_key` computed for `virtual_uri` translate
    /// (see `DocumentTracker::presentation`).
    pub(crate) fn presentation(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
        observed: Observed,
        region: RegionPrepare,
        virtual_text: &str,
    ) -> Presentation {
        self.document_tracker.presentation(
            virtual_uri,
            connection_key,
            observed,
            region,
            virtual_text,
        )
    }

    /// Whether coordinates `connection_key` sent, read as `observed`, came
    /// from a process retired since (see `DocumentTracker::sent_by_retired`).
    pub(crate) fn sent_by_retired(
        &self,
        connection_key: &ConnectionKey,
        observed: Observed,
    ) -> bool {
        self.document_tracker
            .sent_by_retired(connection_key, observed)
    }

    /// How coordinates of a connection whose text is not on record — read
    /// while the pool stamped nothing — translate, by the one rule (see
    /// `DocumentTracker::presentation`): as is, unless `region` is bridged
    /// only through a prepared text.
    pub(crate) fn unrecorded_presentation(&self, region: RegionPrepare) -> Presentation {
        presentation::presentation(None, false, Observed::AsIsThen, region, "")
    }

    /// Whether what connections hold can make [`Self::presentation`] other
    /// than as is for a region the lifecycle pass knows `region` of (see
    /// `DocumentTracker::held_texts_matter`).
    pub(crate) fn held_texts_matter(&self, region: RegionPrepare) -> bool {
        self.document_tracker.held_texts_matter(region)
    }

    /// What `connection_key` was last sent for `virtual_uri` (see
    /// [`HeldText`]).
    pub(crate) fn held_text(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
    ) -> Option<HeldText> {
        self.document_tracker.held_text(virtual_uri, connection_key)
    }

    /// Record `content` as sent to this connection, as a queued send would.
    #[cfg(test)]
    pub(super) fn record_sent_for_test(
        &self,
        virtual_uri: &VirtualDocumentUri,
        connection_key: &ConnectionKey,
        content: SentText<'_>,
    ) {
        self.document_tracker
            .record_sent_for_test(virtual_uri, connection_key, content, 1);
    }

    /// What this connection holds for `virtual_uri`, as its reader observes
    /// it when a push about the document arrives.
    #[cfg(test)]
    pub(super) fn observe_push_for_test(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
    ) -> Observed {
        self.document_tracker
            .observe(virtual_uri, connection_key, 0, Some(1))
    }

    /// Get or create a connection for the specified server, spawning the server
    /// and running the LSP handshake with the default timeout on a miss.
    ///
    /// `document_uri` selects the connection: it resolves to a
    /// `(server_name, root)` key (root_markers module), so documents under
    /// different marker roots get their own downstream process while documents
    /// sharing a root (or the client-root fallback) share one (issue #382). On a
    /// spawn it also seeds that connection's `workspaceMarkers` workspace root for the
    /// LSP handshake.
    pub(super) async fn get_or_create_connection(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
    ) -> io::Result<Arc<ConnectionHandle>> {
        self.get_or_create_connection_with_timeout(
            server_name,
            server_config,
            document_uri,
            Duration::from_secs(INIT_TIMEOUT_SECS),
            None,
        )
        .await
    }

    /// Acquire the connection for an injected document using the URI under
    /// which routing decisions are cached. The request handlers receive the
    /// host URI for coordinate translation, but routing is decided per virtual
    /// document and must use that virtual URI for connection selection.
    pub(super) async fn get_or_create_virtual_connection(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        host_uri: &Url,
        injection_language: &str,
        region_id: &str,
    ) -> io::Result<Arc<ConnectionHandle>> {
        // Legacy or client-modified resolve envelopes may not carry a valid
        // virtual identity. Do not feed an empty component or a dotted
        // region_id to `VirtualDocumentUri::new` (debug builds assert, and
        // release builds would select a route no minted document uses);
        // preserve the pre-routing host-URI fallback instead.
        if injection_language.is_empty() || region_id.is_empty() || region_id.contains('.') {
            return self
                .get_or_create_connection(server_name, server_config, Some(host_uri))
                .await;
        }
        let host_uri_lsp = crate::lsp::lsp_impl::url_to_uri(host_uri)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        let virtual_uri =
            super::protocol::VirtualDocumentUri::new(&host_uri_lsp, injection_language, region_id);
        let routing_uri = Url::parse(&virtual_uri.to_uri_string())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        self.wait_for_virtual_routing(host_uri, &routing_uri).await;
        self.get_or_create_connection(server_name, server_config, Some(&routing_uri))
            .await
    }

    /// [`Self::get_or_create_connection`], with a caller-supplied `admit`
    /// predicate evaluated **inside the acquire's critical section**.
    ///
    /// For a caller whose right to act can expire while it waits: checking
    /// before the call is not enough, because the pool lock is taken after the
    /// check and whoever holds it may be the very thing that expires the
    /// caller. Returning `false` refuses the acquire with `Interrupted`,
    /// exactly as the shutdown gate does — and, critically, refuses it before
    /// the launch-config comparison that would otherwise let a stale caller
    /// replace a live connection with the configuration it was carrying.
    pub(super) async fn get_or_create_connection_admitted(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
        admit: &(dyn Fn() -> bool + Sync),
    ) -> io::Result<Arc<ConnectionHandle>> {
        self.get_or_create_connection_with_timeout(
            server_name,
            server_config,
            document_uri,
            Duration::from_secs(INIT_TIMEOUT_SECS),
            Some(admit),
        )
        .await
    }

    /// Test helper: eagerly spawn a server and wait for connection.
    ///
    /// Wraps `get_or_create_connection_with_timeout` with fire-and-forget
    /// semantics. Production code uses `get_or_create_connection_wait_ready`
    /// directly via `eager_open_virtual_documents` instead.
    #[cfg(test)]
    pub(crate) async fn ensure_server_ready(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
    ) {
        // Fire-and-forget: spawn the server if needed, ignore result
        // Errors (spawn failure, connection exists) are logged internally
        let _ = self
            .get_or_create_connection_with_timeout(
                server_name,
                server_config,
                None,
                Duration::from_secs(INIT_TIMEOUT_SECS),
                None,
            )
            .await;
    }

    /// Get or create a connection, waiting (up to `timeout`) for it to reach Ready
    /// instead of failing fast like `get_or_create_connection()`. Used by diagnostic
    /// requests, where waiting through initialization beats returning empty results.
    pub(crate) async fn get_or_create_connection_wait_ready(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
        timeout: Duration,
    ) -> io::Result<Arc<ConnectionHandle>> {
        self.get_or_create_connection_wait_ready_admitted(
            server_name,
            server_config,
            document_uri,
            timeout,
            None,
            None,
        )
        .await
    }

    pub(super) async fn get_or_create_connection_wait_ready_admitted(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
        timeout: Duration,
        admit: Option<&(dyn Fn() -> bool + Sync)>,
        reopen_from: Option<&ConnectionKey>,
    ) -> io::Result<Arc<ConnectionHandle>> {
        let start = std::time::Instant::now();
        let result = match self
            .get_or_create_connection_wait_ready_once(
                server_name,
                server_config,
                document_uri,
                timeout,
                admit,
                reopen_from,
            )
            .await
        {
            // Routing chose the shared instance, and by the time it was
            // acquired or announced the instance lacked folder-change support
            // for this root: it came up without it after routing probed it
            // (#992), or withdrew it before the root was announced (#968).
            // Re-resolving now diverts the root; do it here rather than fail
            // an acquisition a one-shot caller (eager didOpen) would not
            // repeat. Once: the retry normally routes to the per-root key,
            // which is never refused; one that routes back to the shared key
            // and is refused again needs a registration (then a withdrawal)
            // or a respawn in between.
            Err(error) if BridgeError::reroutes(&error) => {
                self.get_or_create_connection_wait_ready_once(
                    server_name,
                    server_config,
                    document_uri,
                    timeout.saturating_sub(start.elapsed()),
                    admit,
                    reopen_from,
                )
                .await
            }
            result => result,
        };
        if let Ok(handle) = &result
            && reopen_from.is_some_and(|origin| origin != handle.key())
        {
            self.handoff_ready_reopen(handle).await;
        }
        result
    }

    async fn get_or_create_connection_wait_ready_once(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
        timeout: Duration,
        admit: Option<&(dyn Fn() -> bool + Sync)>,
        reopen_from: Option<&ConnectionKey>,
    ) -> io::Result<Arc<ConnectionHandle>> {
        // `timeout` is the caller's overall budget; the incapable-shared divert
        // below acquires a second connection, so track elapsed time and hand it
        // only the remaining budget rather than a fresh full `timeout`.
        let start = std::time::Instant::now();
        // Resolve the marker workspace + key ONCE (one filesystem walk, plus the
        // shared-instance capability probe).
        let (mut marker, mut connection_key) = self
            .resolve_acquire(server_name, server_config, document_uri)
            .await;
        let rootless = document_uri.is_some_and(|uri| self.host_routing_rootless(uri, server_name));
        if rootless {
            marker = None;
            connection_key = ConnectionKey::shared(server_name);
        }

        // Acquire and wait through initialization for the resolved key.
        let diverted_up_front = server_config.prefers_shared_instance()
            && !connection_key.is_shared()
            && !connection_key.is_client_fallback();
        if let Some(origin) = reopen_from {
            self.arm_reopen_if_key_changed(origin, &connection_key);
        }
        let handle = match self
            .acquire_resolved_wait_ready(
                server_name,
                server_config,
                connection_key,
                marker.clone(),
                timeout,
                rootless,
                admit,
            )
            .await
        {
            Ok(handle) => handle,
            // `resolve_acquire` already diverted (the shared instance was
            // Ready and not yet registered), and consolidation retired that
            // divert mid-handshake: same race, same fallback as the late
            // divert below.
            Err(_)
                if diverted_up_front && self.shared_accepts_folder_changes(server_name).await =>
            {
                let remaining = timeout.saturating_sub(start.elapsed());
                let shared = self
                    .acquire_resolved_wait_ready(
                        server_name,
                        server_config,
                        ConnectionKey::shared(server_name),
                        marker.clone(),
                        remaining,
                        false,
                        admit,
                    )
                    .await?;
                self.announce_shared_root(&shared, &marker).await?;
                return Ok(shared);
            }
            Err(e) => return Err(e),
        };

        // A shared connection that was Initializing at acquire time has its
        // capability known only now that it is Ready (one already Ready was
        // vetted by the acquire itself, #992). If it came up incapable and does
        // not already serve this root, the shared-instance opt-in must degrade
        // to a per-root instance (#391): opening this document on a server
        // that ignores didChangeWorkspaceFolders would wedge the 2nd+ root.
        // Acquire the per-root connection instead, within the caller's
        // remaining budget.
        //
        // Divert only a root the connection is not already serving (see
        // `incapable_shared_refuses`). A marker-less acquisition brings no
        // marker root of its own, so it rides the shared connection regardless
        // of the capability — the same exemption `resolve_acquire`'s pre-Ready
        // probe applies. On an INCAPABLE connection its client-workspace
        // announcement is also suppressed, so its didOpen may fall outside the
        // server's folders: accepted — out-of-workspace documents are
        // LSP-legal (single-file mode), and diverting to the fallback instead
        // would re-split the session-wide state this routing exists to unify.
        if incapable_shared_refuses(&handle, &marker) {
            handle.log_incapable_fallback_once(server_name);
            let remaining = timeout.saturating_sub(start.elapsed());
            // Reuse the already-resolved `marker` to build the per-root key
            // directly — re-running `resolve_acquire` here would redo the
            // filesystem marker walk and re-lock `connections` for the same
            // result (the shared connection is now Ready+incapable).
            let per_root_key = ConnectionKey::new(
                server_name,
                marker
                    .as_ref()
                    .map(|(root, _folder)| root.as_str().to_owned()),
            );
            if let Some(origin) = reopen_from {
                self.arm_reopen_if_key_changed(origin, &per_root_key);
            }
            let diverted = self
                .acquire_resolved_wait_ready(
                    server_name,
                    server_config,
                    per_root_key,
                    marker.clone(),
                    remaining,
                    false,
                    admit,
                )
                .await;
            // A dynamically registering server makes this divert race its
            // own registration: the per-root spawn above is usually still
            // handshaking when the shared instance registers, and the
            // consolidation that follows retires it mid-wait. Its failure
            // then means "no longer needed", not "unavailable" — take the
            // shared instance that just became able to serve this root.
            if diverted.is_err() && handle.supports_workspace_folder_changes() {
                self.announce_shared_root(&handle, &marker).await?;
                return Ok(handle);
            }
            return diverted;
        }

        // Announce the (possibly newly-joined) root before the caller opens any
        // document. Idempotent if `acquire_resolved_wait_ready`'s ReturnExisting
        // path already announced; on the initializing-retry path it is the only
        // announce. Propagates a queue-full failure so the caller retries rather
        // than open a document for an unannounced root.
        if !rootless {
            self.announce_shared_root(&handle, &marker).await?;
        }
        Ok(handle)
    }

    /// Acquire the connection for an already-resolved `(connection_key, marker)`
    /// and wait (up to `timeout`) for it to reach Ready, transparently waiting
    /// through a concurrent spawn that returns `Initializing`. Does NOT apply
    /// shared-instance routing or announce — callers layer that on top.
    /// `admit` is evaluated inside the acquire's critical section, as for
    /// [`Self::get_or_create_connection_admitted`].
    #[allow(clippy::too_many_arguments)]
    async fn acquire_resolved_wait_ready(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        connection_key: ConnectionKey,
        marker: Option<(Url, tower_lsp_server::ls_types::WorkspaceFolder)>,
        timeout: Duration,
        rootless: bool,
        admit: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> io::Result<Arc<ConnectionHandle>> {
        match self
            .get_or_create_connection_resolved(
                server_name,
                server_config,
                connection_key.clone(),
                marker,
                // Bound the spawn handshake by the caller's budget, not a fresh
                // full INIT_TIMEOUT_SECS — so a cold spawn (including the
                // incapable-shared divert, which passes its REMAINING budget)
                // stays within `timeout` overall.
                timeout,
                rootless,
                admit,
            )
            .await
        {
            Ok(handle) => {
                handle.wait_for_ready(timeout).await?;
                Ok(handle)
            }
            Err(e) => {
                let is_initializing = e
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<BridgeError>())
                    .is_some_and(BridgeError::is_initializing);
                if !is_initializing {
                    return Err(e);
                }
                // A concurrent caller is spawning this exact key; wait on the
                // connection it routes to — no second filesystem walk here.
                let handle = {
                    let connections = self.connections.lock().await;
                    connections
                        .get(&connection_key)
                        .map(Arc::clone)
                        .ok_or_else(|| {
                            io::Error::other("bridge: connection disappeared during wait")
                        })?
                };
                handle.wait_for_ready(timeout).await?;
                Ok(handle)
            }
        }
    }
}

impl LanguageServerPool {
    pub(crate) fn begin_diagnostic_pull(&self, host_uri: &Url) -> (u64, u64) {
        let _guard = self
            .diagnostic_pull_lock
            .lock()
            .recover_poison("LanguageServerPool::diagnostic_pull_lock");
        let host_generation = *self
            .diagnostic_host_generations
            .entry(host_uri.as_str().to_string())
            .or_insert_with(|| self.diagnostic_host_epoch.fetch_add(1, Ordering::Relaxed));
        let request_sequence = self
            .diagnostic_pull_request_sequence
            .fetch_add(1, Ordering::Relaxed);
        (host_generation, request_sequence)
    }

    pub(crate) fn diagnostic_pull_snapshot(
        &self,
        key: &(ConnectionKey, String),
        host_uri: &str,
        host_generation: u64,
        request_sequence: u64,
    ) -> DiagnosticPullSnapshot {
        let _guard = self
            .diagnostic_pull_lock
            .lock()
            .recover_poison("LanguageServerPool::diagnostic_pull_lock");
        let baseline = self
            .diagnostic_pull_baselines
            .get(key)
            .map(|entry| entry.value().clone());
        let document_generation = self
            .diagnostic_document_generations
            .get(key)
            .map(|entry| *entry)
            .unwrap_or(0);
        DiagnosticPullSnapshot {
            baseline,
            settings_generation: self
                .diagnostic_pull_generations
                .get(&key.0)
                .map(|entry| *entry)
                .unwrap_or(0),
            document_generation,
            connection_generation: self.document_connection_generation(&key.0),
            request_sequence,
            host_uri: host_uri.to_string(),
            host_generation,
        }
    }

    pub(crate) fn invalidate_diagnostic_document(&self, key: &(ConnectionKey, String)) {
        let _guard = self
            .diagnostic_pull_lock
            .lock()
            .recover_poison("LanguageServerPool::diagnostic_pull_lock");
        self.diagnostic_pull_baselines.remove(key);
        self.diagnostic_pull_applied_sequences.remove(key);
        self.diagnostic_document_generations
            .entry(key.clone())
            .and_modify(|generation| *generation = generation.wrapping_add(1))
            .or_insert(1);
    }

    pub(crate) fn invalidate_diagnostic_host(&self, host_uri: &Url) {
        let _guard = self
            .diagnostic_pull_lock
            .lock()
            .recover_poison("LanguageServerPool::diagnostic_pull_lock");
        self.diagnostic_host_generations.remove(host_uri.as_str());
    }

    pub(super) fn invalidate_diagnostic_connections(&self, keys: &[ConnectionKey]) {
        if keys.is_empty() {
            return;
        }
        let _guard = self
            .diagnostic_pull_lock
            .lock()
            .recover_poison("LanguageServerPool::diagnostic_pull_lock");
        for key in keys {
            self.diagnostic_pull_generations
                .entry(key.clone())
                .and_modify(|generation| *generation = generation.wrapping_add(1))
                .or_insert(1);
        }
        let affected = |key: &ConnectionKey| keys.iter().any(|candidate| candidate == key);
        self.diagnostic_pull_baselines
            .retain(|(key, _), _| !affected(key));
        self.diagnostic_document_generations
            .retain(|(key, _), _| !affected(key));
        self.diagnostic_pull_applied_sequences
            .retain(|(key, _), _| !affected(key));
    }

    /// Resolve the marker workspace AND the pool key `(server_name, root)` for a
    /// request on `document_uri` in a SINGLE filesystem walk — the one point of
    /// root resolution. The spawn handshake (`marker`) and every map lookup
    /// (`key`) derive from the same value, so a document always routes to the
    /// connection it is spawned at, even if the marker filesystem changes between
    /// calls (#382). Returning both lets a caller resolve once and reuse the key
    /// (e.g. `wait_ready`'s initializing-retry lookup) instead of walking twice.
    ///
    /// The root is the marker-derived workspace root when one is found —
    /// documents under different marker roots get separate downstream processes
    /// (issue #382) — or `None`, the client-root fallback shared by every
    /// document without a marker root.
    fn resolve_marker_and_key(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
    ) -> (
        Option<(Url, tower_lsp_server::ls_types::WorkspaceFolder)>,
        ConnectionKey,
    ) {
        let marker = super::root_markers::resolve_marker_workspace(
            server_config.workspace_markers.as_deref(),
            document_uri,
        );
        let key = ConnectionKey::new(
            server_name,
            // `as_str().to_owned()` is one allocation; `String::from(root.clone())`
            // would clone the parsed `Url` first. The string is identical.
            marker
                .as_ref()
                .map(|(root, _folder)| root.as_str().to_owned()),
        );
        (marker, key)
    }

    /// The per-root pool key alone (sync, pool-independent), for callers that
    /// don't spawn. Does NOT apply shared-instance routing (#391) — use
    /// [`resolve_acquire`](Self::resolve_acquire) for that. Test-only: the
    /// production key always flows through `resolve_acquire`.
    #[cfg(test)]
    fn connection_key(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
    ) -> ConnectionKey {
        self.resolve_marker_and_key(server_name, server_config, document_uri)
            .1
    }

    /// Resolve the `(marker, key)` a request on `document_uri` routes to,
    /// applying shared-instance routing (#391) on top of the per-root key.
    ///
    /// For a server without `preferSharedInstance`, this is exactly
    /// [`resolve_marker_and_key`](Self::resolve_marker_and_key) (per-root/#382).
    /// For an opt-in server it returns the shared-instance key — UNLESS a shared
    /// connection already initialized (even if it later failed), and is not
    /// folder-change capable — neither declared statically nor registered
    /// dynamically. In that case kakehashi logs once and degrades
    /// to per-root instances, so a misconfigured opt-in never wedges the 2nd+
    /// root on a server that ignores `didChangeWorkspaceFolders`. The fallback
    /// keeps every root the connection is already serving on the shared key —
    /// its spawn root always, plus initialize-listed folders when the server
    /// declared `workspaceFolders.supported` (see `incapable_shared_serves`) —
    /// and diverts only *other* roots to per-root keys, yielding true per-root
    /// isolation rather than splitting one root across two processes.
    ///
    /// A still-initializing shared connection is treated optimistically as
    /// shared, because its capability is not known yet. The acquire resolves
    /// the race once it is `Ready`: an acquire that finds the shared
    /// connection Ready+incapable refuses a root it does not serve and the
    /// entry point re-resolves, diverting it (both paths, even when the
    /// handshake completes between this probe and the acquire, #992); one
    /// that finds it still `Initializing` either fails fast (the caller
    /// retries) or, on the wait path
    /// ([`get_or_create_connection_wait_ready`](Self::get_or_create_connection_wait_ready)),
    /// re-checks after waiting and diverts — so no document is ever opened on
    /// an incapable shared connection for a root it does not already serve.
    ///
    /// A server that registers the capability dynamically is incapable between
    /// Ready and its registration, so roots acquired in that window divert;
    /// the registration then routes them back here and
    /// [`consolidate_shared_instance`](Self::consolidate_shared_instance)
    /// retires the diverted processes (#968).
    ///
    /// Briefly locks `connections` for the capability probe; the marker is still
    /// resolved with a single filesystem walk.
    pub(super) async fn resolve_acquire(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
    ) -> (
        Option<(Url, tower_lsp_server::ls_types::WorkspaceFolder)>,
        ConnectionKey,
    ) {
        let (marker, key, heal_straggler, _) = self
            .resolve_connection_route(server_name, server_config, document_uri)
            .await;
        #[cfg(test)]
        if let Some(hook) = self
            .after_resolve
            .lock()
            .recover_poison("LanguageServerPool::resolve_acquire")
            .take()
        {
            hook();
        }
        // Handed to the upstream loop rather than awaited here: this runs in
        // request futures a `$/cancelRequest` can drop, and retirement marks
        // connections Closing before its cleanup awaits — a cancelled inline
        // consolidation could strand a half-retired process. The loop runs it
        // on a task of its own, moments after this acquisition.
        if heal_straggler
            && let Err(e) =
                self.upstream_request_tx
                    .send(UpstreamRequest::ConsolidateSharedInstance {
                        server: server_name.to_owned(),
                    })
        {
            log::warn!(
                target: "kakehashi::bridge",
                "Failed to queue consolidation of {server_name}'s straggling divert \
                 (forwarding loop gone): {e}"
            );
        }

        (marker, key)
    }

    /// Resolve routing without scheduling pool changes. The third result tells
    /// an acquiring caller to consolidate a straggler; inspection callers (crash
    /// demand and named re-open) must leave that work to an actual acquisition.
    async fn resolve_connection_route(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
    ) -> (
        Option<(Url, tower_lsp_server::ls_types::WorkspaceFolder)>,
        ConnectionKey,
        bool,
        Option<Arc<ConnectionHandle>>,
    ) {
        let (marker, per_root_key) =
            self.resolve_marker_and_key(server_name, server_config, document_uri);
        if !server_config.prefers_shared_instance() {
            return (marker, per_root_key, false, None);
        }
        // A marker-less document (no marker root, non-file URI, no document
        // hint, or the `[]` kill switch) joins the shared instance too: it has
        // no MARKER root to announce, and admission needs none — on capable
        // connections `announce_shared_root` announces the complete client
        // workspace on its behalf (folder snapshot, or the bare rootUri when
        // the client sent no folders), and the document opens on the shared
        // connection either way. Keeping such documents on the client-root
        // fallback (as this once did) forked a second server process whose
        // session-wide state (e.g. a completion corpus of every open
        // document) never met the shared instance's.

        let shared_key = ConnectionKey::shared(server_name);
        // Clone the shared handle out under the lock, then probe its capability
        // and folder set without nesting the folder-set lock under `connections`.
        // Also note whether this root still has a per-root connection of its
        // own — one diverted after consolidation already swept, a divert that
        // raced the registration. Match consolidation's launch-config filter:
        // a configured per-root instance is retained there and must not trigger
        // cleanup on every acquisition. Probed under the same guard.
        let (shared_handle, diverted_root_live) = {
            let connections = self.connections.lock().await;
            (
                connections.get(&shared_key).map(Arc::clone),
                marker.is_some()
                    && connections.get(&per_root_key).is_some_and(|handle| {
                        handle
                            .launch_config()
                            .is_none_or(|config| config.prefers_shared_instance())
                    }),
            )
        };
        // Such a straggler on a capable shared instance is a split nothing else
        // would ever retire — consolidation runs once, on registration — and
        // this root's documents are about to open on the shared key beside it.
        let heal_straggler = diverted_root_live
            && shared_handle
                .as_ref()
                .is_some_and(|handle| handle.supports_workspace_folder_changes());

        let pending = shared_handle
            .as_ref()
            .filter(|handle| handle.state() == ConnectionState::Initializing)
            .map(Arc::clone);
        let key = match shared_handle {
            // An initialized shared connection without the folder-CHANGE
            // capability (static or, so far, dynamic) can't take on new roots via
            // didChangeWorkspaceFolders (it may still serve its
            // initialize-listed folders; the divert proof below accounts
            // for both).
            // Keep a failed probe's known root partition until it is replaced:
            // forgetting it would move a crashed fallback's demand to the
            // shared key and make both recovery and its re-open skip the root.
            // A failed handshake with no capabilities established no partition.
            Some(handle)
                if (handle.state() == ConnectionState::Ready
                    || (handle.state() == ConnectionState::Failed
                        && handle.server_capabilities().is_some()
                        && handle.matches_launch_config(server_config)))
                    && !handle.supports_workspace_folder_changes() =>
            {
                // Divert only a root the connection is not already serving,
                // per the tiered proof in `incapable_shared_serves`; a
                // marker-less acquisition stays too — it brings no marker
                // root, so the missing capability never blocks it, and
                // diverting it would fork the very fallback process the
                // opt-in exists to avoid (see the wait_ready site's comment
                // for the accepted out-of-workspace residual on incapable
                // connections).
                let needs_divert = marker
                    .as_ref()
                    .is_some_and(|(root, _folder)| !incapable_shared_serves(&handle, root));
                if needs_divert {
                    // Log only when a fallback actually happens (matching the
                    // wait_ready site): a served-root or marker-less
                    // acquisition stays on the shared connection, and
                    // announcing "falling back to per-root instances" for it
                    // would describe a divert this session may never perform.
                    handle.log_incapable_fallback_once(server_name);
                    per_root_key
                } else {
                    shared_key
                }
            }
            // No shared connection yet, still initializing, or Ready+capable:
            // route to the shared instance.
            _ => shared_key,
        };
        (marker, key, heal_straggler, pending)
    }

    /// For a shared-instance connection (#391), record this acquisition's marker
    /// root in the connection's folder set and, when it is newly added and the
    /// downstream server is folder-change capable (declared or dynamically
    /// registered, [`ConnectionHandle::supports_workspace_folder_changes`]), announce
    /// it with `workspace/didChangeWorkspaceFolders`. The notification is queued
    /// through the single-writer loop, so a `didOpen` the caller sends next on
    /// the same connection follows it on the wire (FIFO), satisfying "announce
    /// the root, then open the document".
    ///
    /// Returns `Ok(())` when the root is announced (or no announce is needed).
    /// Returns an error only when the root is newly required but its
    /// `didChangeWorkspaceFolders` could not be queued (outbound queue full or
    /// closed): the caller must NOT then open documents on this connection,
    /// because they would reach the server without the preceding announcement.
    /// Surfacing it as an error makes the acquire fail and retry, re-attempting
    /// the announce once the queue drains.
    ///
    /// A marker-less acquisition announces the CLIENT WORKSPACE in place of
    /// a marker root — the complete folder snapshot, or the bare `rootUri`
    /// when the client sent no folders: such documents previously lived on a
    /// fallback process whose initialize carried exactly that, and without
    /// this a shared connection spawned under some marker root would receive
    /// didOpens for documents outside every folder it was ever told about.
    /// (An INCAPABLE connection receives no announcement — that residual is
    /// accepted and documented at the divert exemption.)
    ///
    /// `Ok(())` no-op for per-root keys, rootless sessions (no client root to
    /// name), capability-less servers, or a root already in the set —
    /// including a connection's own initialize-time root, so the first root
    /// never re-announces.
    pub(super) async fn announce_shared_root(
        &self,
        handle: &Arc<ConnectionHandle>,
        marker: &Option<(Url, tower_lsp_server::ls_types::WorkspaceFolder)>,
    ) -> io::Result<()> {
        if !handle.key().is_shared() {
            return Ok(());
        }
        #[cfg(test)]
        if let Some(hook) = self
            .before_announce
            .lock()
            .recover_poison("LanguageServerPool::announce_shared_root")
            .take()
        {
            hook();
        }
        // A marker-less acquisition still has a workspace to name: the
        // CLIENT workspace. A real file with no marker up its tree (or the
        // `workspaceMarkers = []` kill switch) previously landed on a
        // fallback process whose initialize carried the COMPLETE client
        // folder snapshot, and an editor scratch document belongs to the same
        // session — so announce that whole snapshot on its behalf (not just
        // the primary root: in a multi-root client [A, B], a no-marker file
        // under B is outside A). A shared connection spawned under some
        // marker root then knows every folder such documents can live in. The
        // set's path-normalized dedup makes this a no-op on a client-seeded
        // connection (its initialize already listed them) and on every
        // acquisition after the first.
        let folders: Vec<tower_lsp_server::ls_types::WorkspaceFolder> = match marker {
            Some((_root, folder)) => vec![folder.clone()],
            None => {
                // One snapshot for both rungs: the root must be the one
                // that goes with the folders just found empty.
                let client = self.client_workspace();
                let snapshot = client.folders.unwrap_or_default();
                if !snapshot.is_empty() {
                    snapshot
                } else if let Some((_root, folder)) = client
                    .root
                    .and_then(|root| Url::parse(&root).ok())
                    .and_then(super::root_markers::workspace_at_root)
                {
                    // rootUri without workspaceFolders: the one root the
                    // session has — the same root a fallback spawn would have
                    // initialized with.
                    vec![folder]
                } else {
                    // A truly rootless session: nothing to name, and none is
                    // needed to open a document.
                    return Ok(());
                }
            }
        };
        if !handle.supports_workspace_folder_changes() {
            // Routing chose this connection while it was capable and an
            // unregistration landed since (the rare reverse transition: of a
            // dynamic registration, #968, or of a static
            // `changeNotifications` id, #1117).
            // A marker root it does not serve must not be opened here
            // unannounced: refuse, so the acquisition re-resolves and diverts.
            // Only that transition: a server that never registered was never
            // told of any root, and announcing to it stays a no-op.
            // Acquisitions refuse such a root earlier, in
            // `get_or_create_connection_resolved` (`incapable_shared_refuses`,
            // #992), for either kind of server; this catches an unregistration
            // landing after that check, and callers that do not pre-check.
            if let Some((root, _folder)) = marker
                && handle
                    .dynamic_capabilities()
                    .ever_registered(DID_CHANGE_WORKSPACE_FOLDERS_METHOD)
                && !incapable_shared_serves(handle, root)
            {
                return Err(BridgeError::folder_support_withdrawn());
            }
            return Ok(());
        }
        // The closure runs under the folder-set lock and reports its send
        // outcome out here so the error kind can distinguish retryable
        // backpressure (queue full) from a dead/serialization-failed connection.
        let mut send_outcome = NotificationSendResult::Queued;
        // Hold the `connections` lock across the liveness check AND the
        // add+announce so a concurrent respawn (get_or_create's SpawnNew branch,
        // which purges this key's state) cannot interleave between verifying the
        // handle is still the live pool connection and queuing the
        // `didChangeWorkspaceFolders` — the same Arc::ptr_eq live-handle guard
        // the request (execute.rs) and eager-open (did_open.rs) send paths use.
        // `add_and_announce` is fully synchronous (the send is a non-blocking
        // try_send), so no `.await` is held under either lock; lock order is
        // connections → folder set, never the reverse.
        let connections = self.connections.lock().await;
        if !connections
            .get(handle.key())
            .is_some_and(|live| Arc::ptr_eq(live, handle))
        {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "bridge: connection was replaced before didChangeWorkspaceFolders",
            ));
        }
        // Add + announce atomically under the folder-set lock, one folder at
        // a time: each folder is committed only if its
        // `didChangeWorkspaceFolders` actually queued, and a concurrent
        // caller cannot observe it as announced (and skip its own announce)
        // until that notification is on the FIFO ahead of any later
        // `didOpen`. If the queue is full/closed, the remaining folders do
        // not commit and the error below makes this acquisition retry — the
        // already-committed prefix simply dedups on the retry, so partial
        // progress is kept, never repeated.
        let mut announced = true;
        let mut withdrawn = false;
        let mut failed_folder = None;
        for folder in &folders {
            announced = handle
                .workspace_folders()
                .add_and_announce(folder.clone(), || {
                    // Sent under the registration's lease: the capability
                    // check above ran before this task waited for
                    // `connections`, and an unregistration may have landed
                    // since (#968).
                    let Some(result) =
                        handle.send_folder_change(build_did_change_workspace_folders_notification(
                            vec![folder.clone()],
                            Vec::new(),
                        ))
                    else {
                        withdrawn = true;
                        return false;
                    };
                    send_outcome = result;
                    if result == NotificationSendResult::Queued {
                        log::debug!(
                            target: "kakehashi::bridge",
                            "[{}] announced workspace folder {}",
                            handle.key(),
                            folder.uri.as_str()
                        );
                        true
                    } else {
                        log::warn!(
                            target: "kakehashi::bridge",
                            "[{}] didChangeWorkspaceFolders for {} not queued ({:?})",
                            handle.key(),
                            folder.uri.as_str(),
                            result
                        );
                        false
                    }
                });
            if !announced {
                failed_folder = Some(folder.uri.as_str().to_owned());
                break;
            }
        }
        drop(connections);

        if announced {
            return Ok(());
        }
        if withdrawn {
            return Err(BridgeError::folder_support_withdrawn());
        }
        // Map the send failure to a faithful error kind so callers recover
        // correctly: queue-full is retryable backpressure, but a closed channel
        // / serialization failure is terminal (the next acquire respawns rather
        // than retrying against a dead connection). Mirrors the bridge's other
        // notification error mapping (text_document/did_close).
        let kind = match send_outcome {
            NotificationSendResult::QueueFull => io::ErrorKind::WouldBlock,
            NotificationSendResult::ChannelClosed => io::ErrorKind::BrokenPipe,
            NotificationSendResult::SerializationFailed => io::ErrorKind::InvalidData,
            // Not reachable: `announced` is false only when the send did not queue.
            NotificationSendResult::Queued => io::ErrorKind::Other,
        };
        Err(io::Error::new(
            kind,
            format!(
                "bridge: could not queue didChangeWorkspaceFolders for {} ({:?})",
                failed_folder.as_deref().unwrap_or("<unknown folder>"),
                send_outcome
            ),
        ))
    }

    /// Fast-fail get-or-spawn (ls-bridge-message-ordering): resolves the
    /// connection's `(marker, key)` from `document_uri`, then delegates to
    /// [`get_or_create_connection_resolved`](Self::get_or_create_connection_resolved).
    async fn get_or_create_connection_with_timeout(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
        timeout: Duration,
        admit: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> io::Result<Arc<ConnectionHandle>> {
        let start = std::time::Instant::now();
        match self
            .get_or_create_connection_with_timeout_once(
                server_name,
                server_config,
                document_uri,
                timeout,
                admit,
            )
            .await
        {
            // Same re-resolve as `get_or_create_connection_wait_ready` (#968,
            // #992).
            Err(error) if BridgeError::reroutes(&error) => {
                self.get_or_create_connection_with_timeout_once(
                    server_name,
                    server_config,
                    document_uri,
                    timeout.saturating_sub(start.elapsed()),
                    admit,
                )
                .await
            }
            result => result,
        }
    }

    async fn get_or_create_connection_with_timeout_once(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        document_uri: Option<&Url>,
        timeout: Duration,
        admit: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> io::Result<Arc<ConnectionHandle>> {
        let (marker, mut connection_key) = self
            .resolve_acquire(server_name, server_config, document_uri)
            .await;
        let rootless = document_uri.is_some_and(|uri| self.host_routing_rootless(uri, server_name));
        let marker = if rootless { None } else { marker };
        if rootless {
            connection_key = ConnectionKey::shared(server_name);
        }
        let diverted = server_config.prefers_shared_instance()
            && !connection_key.is_shared()
            && !connection_key.is_client_fallback();
        let start = std::time::Instant::now();
        let acquired = self
            .get_or_create_connection_resolved(
                server_name,
                server_config,
                connection_key,
                marker.clone(),
                timeout,
                rootless,
                admit,
            )
            .await;
        // The spawner awaits the divert's handshake, which a dynamically
        // registering shared instance's consolidation can retire midway (the
        // same race `get_or_create_connection_wait_ready` absorbs): the
        // failure then means the divert is no longer needed. Take the shared
        // instance, whose reuse path announces this root first.
        if acquired.is_err() && diverted && self.shared_accepts_folder_changes(server_name).await {
            return self
                .get_or_create_connection_resolved(
                    server_name,
                    server_config,
                    ConnectionKey::shared(server_name),
                    marker,
                    // One budget for the acquisition, not one per attempt.
                    timeout.saturating_sub(start.elapsed()),
                    false,
                    admit,
                )
                .await;
        }
        acquired
    }

    /// Whether `server_name`'s shared instance is live and folder-change
    /// capable — the condition under which a divert of it is no longer needed.
    async fn shared_accepts_folder_changes(&self, server_name: &str) -> bool {
        let shared = {
            let connections = self.connections.lock().await;
            connections
                .get(&ConnectionKey::shared(server_name))
                .map(Arc::clone)
        };
        shared.is_some_and(|shared| {
            matches!(
                shared.state(),
                ConnectionState::Initializing | ConnectionState::Ready
            ) && shared.supports_workspace_folder_changes()
        })
    }

    /// Get-or-spawn against an ALREADY-resolved `(connection_key, marker)` pair
    /// (resolve via [`resolve_marker_and_key`](Self::resolve_marker_and_key)), so
    /// a caller can resolve the marker workspace once and reuse the key. On miss:
    /// start the process, split reader+writer, store the handle as
    /// `Initializing`, and run the LSP initialize handshake in a background task
    /// that transitions Ready or Failed. Requests against Initializing fail with
    /// REQUEST_FAILED; Failed causes removal and respawn on the next call.
    // The rootless bit is intentionally separate from `ConnectionKey::shared`:
    // both ordinary shared acquisitions and routed `[]` acquisitions use the
    // same key, but only the latter may seed a fresh process without the client
    // workspace. Keep this explicit at the spawn boundary.
    #[allow(clippy::too_many_arguments)]
    async fn get_or_create_connection_resolved(
        &self,
        server_name: &str,
        server_config: &crate::config::settings::BridgeServerConfig,
        connection_key: ConnectionKey,
        marker: Option<(Url, tower_lsp_server::ls_types::WorkspaceFolder)>,
        timeout: Duration,
        rootless: bool,
        admit: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> io::Result<Arc<ConnectionHandle>> {
        let mut connections = self.connections.lock().await;

        // A caller whose right to act can expire says so here, under the same
        // lock that guards every decision below — including the launch-config
        // comparison, which would otherwise let a caller carrying superseded
        // configuration tear down a live connection and respawn it stale.
        // Checked beside the shutdown gate because it is the same kind of
        // gate: the acquire is refused, not failed.
        if admit.is_some_and(|admit| !admit()) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("bridge: acquire for {connection_key} was superseded before admission"),
            ));
        }

        // Reject new spawns once shutdown has begun. Checked here, INSIDE the
        // `connections` lock that `shutdown_all` also takes to snapshot: if shutdown
        // set the flag first, this rejects (no escaping connection); if this inserts
        // first, shutdown's later snapshot sees the connection and tears it down.
        // Relaxed is sufficient — the lock provides the happens-before. Callers
        // (eager open / lazy request) already degrade gracefully on a connection
        // error, so an `Interrupted` here is a no-op at shutdown time.
        if self.shutting_down.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "bridge pool is shutting down; rejecting new connection spawn",
            ));
        }

        // Get consecutive panic count for this connection
        let panic_count = {
            let counts = self
                .consecutive_panic_counts
                .lock()
                .recover_poison("LanguageServerPool::get_or_create_connection_with_timeout");
            counts.get(&connection_key).copied().unwrap_or(0)
        };

        // Check if we already have a connection for this key in ONE lookup,
        // reused by the ReturnExisting arm below.
        // Use pure decision function for testability (ls-bridge-message-ordering Operation Gating)
        let existing = connections.get(&connection_key);
        let launch_config_changed = existing.is_some_and(|handle| {
            handle
                .launch_config()
                .is_some_and(|old| !same_launch_config(old, server_config))
        });
        let provenance_limit_reached = existing.is_some()
            && self
                .document_tracker
                .virtual_uri_provenance_limit_reached(&connection_key);
        let existing_state = if launch_config_changed || provenance_limit_reached {
            // Reuse the stale/closed cleanup path below. `Failed` maps to
            // SpawnNew, while the explicit flag also schedules process shutdown.
            Some(ConnectionState::Failed)
        } else {
            existing.map(|h| h.state())
        };
        match decide_connection_action(existing_state, panic_count) {
            ConnectionAction::ReturnExisting => {
                // `decide_connection_action` only returns ReturnExisting when a
                // connection exists for this key, so the lookup is an invariant;
                // surface it as an error rather than panicking in production
                // (no-panic convention) if that ever fails to hold.
                let handle = existing.cloned().ok_or_else(|| {
                    io::Error::other("bridge: connection disappeared before ReturnExisting")
                })?;
                // Release the pool lock before announcing: `announce_shared_root`
                // re-locks `connections` itself for its Arc::ptr_eq liveness
                // check, so it must not be held here (the tokio mutex is not
                // reentrant).
                drop(connections);
                if !rootless {
                    // Routing probes the shared instance's capability before
                    // this lock, so it may have routed here optimistically
                    // while the instance was still Initializing — and it is
                    // Ready now. Hold the invariant for every acquisition
                    // path, not only the one that waits (#992): an incapable
                    // shared connection takes no marker root it does not
                    // already serve. Refused, the entry point re-resolves,
                    // and routing now sees it Ready+incapable and diverts
                    // (logging the fallback there).
                    if incapable_shared_refuses(&handle, &marker) {
                        return Err(BridgeError::shared_root_unserved());
                    }
                    self.announce_shared_root(&handle, &marker).await?;
                }
                return Ok(handle);
            }
            ConnectionAction::FailFast(err) => {
                // Log once when server is disabled due to repeated panics
                if matches!(err, BridgeError::Disabled) {
                    log::error!(
                        target: "kakehashi::bridge::connection",
                        "[{}] Server disabled after {} consecutive handshake panics (max: {})",
                        connection_key,
                        panic_count,
                        connection_action::MAX_CONSECUTIVE_PANICS
                    );
                }
                return Err(err.into());
            }
            ConnectionAction::SpawnNew => {
                // Remove stale connection if present (Failed or Closed state)
                if existing_state.is_some() {
                    let invalidated_handle = (launch_config_changed || provenance_limit_reached)
                        .then(|| existing.cloned())
                        .flatten();
                    if let Some(handle) = &invalidated_handle {
                        if provenance_limit_reached {
                            handle.set_state(ConnectionState::Failed);
                            shutdown_invalidated_connection(
                                connection_key.clone(),
                                Arc::clone(handle),
                            );
                        } else {
                            handle.begin_shutdown();
                        }
                    }
                    // Drop the dead connection's document state with it: the
                    // replacement process has nothing open, so every host sync
                    // (the re-open armed below, an eager re-sync, or a
                    // request's lazy sync) must re-send didOpen, and the virt
                    // tracker must let the re-open (or the next request)
                    // re-claim and re-open instead of trusting stale entries
                    // (host-document-bridge). Both purges are scoped to this
                    // exact `(server, root)` key so sibling roots sharing the
                    // server name keep their state. Lock order: connections →
                    // host_documents / document tracker, consistent with
                    // close_host_bridge_document's prefetch.
                    self.host_documents.lock().await.retain(|_, connections| {
                        connections.remove(&connection_key);
                        !connections.is_empty()
                    });
                    self.clear_host_routing_for_connection(&connection_key);
                    self.document_tracker
                        .purge_connection(&connection_key)
                        .await;
                    self.pending_reopen.arm(&connection_key);
                    self.invalidate_diagnostic_connections(std::slice::from_ref(&connection_key));
                    self.purge_open_transition_locks(&connection_key).await;
                    // Remove only after every async purge completes. If this
                    // acquire future is aborted at a cleanup await, the stale
                    // entry remains and the next acquire retries the idempotent
                    // purge instead of spawning over partial document state.
                    connections.remove(&connection_key);
                    if let Some(handle) = invalidated_handle.filter(|_| !provenance_limit_reached) {
                        shutdown_invalidated_connection(connection_key.clone(), handle);
                    }
                }
            }
        }

        // Spawn new connection (while holding lock to prevent concurrent spawns)
        let mut conn = AsyncBridgeConnection::spawn(server_config.cmd().to_vec()).await?;

        // Crash-triage channel: forward the child's stderr into the log,
        // bounded (see `drain_downstream_stderr`). Detached — it exits on the
        // child's EOF, which the writer's Drop kill guarantees eventually.
        if let Some(stderr) = conn.take_stderr() {
            tokio::spawn(super::connection::drain_downstream_stderr(
                stderr,
                server_name.to_string(),
            ));
        }

        // Split connection immediately
        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::with_text_sequence(
            self.document_tracker.text_sequence(),
        ));

        // Pre-register initialize request ID (=1) BEFORE spawning reader task.
        // This prevents a race condition where fast language servers (e.g., pyright)
        // respond before register_request() is called, causing the response to be
        // dropped as "unknown request ID".
        let init_request_id = super::protocol::RequestId::new(1);
        let init_response_rx = router
            .register(init_request_id)
            .expect("fresh router cannot have duplicate IDs");

        // Create outbound message channel (extracted here so tx can be shared with reader task)
        let (tx, rx) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);

        // Create dynamic capability registry (shared between reader and connection handle)
        let dynamic_capabilities = Arc::new(DynamicCapabilityRegistry::new());
        dynamic_capabilities.store_log_message_level(
            crate::config::settings::LogMessageLevel::from_u8(
                self.log_message_level.load(Ordering::Acquire),
            ),
        );

        // workspaceMarkers workspace-root detection (root_markers module): the same
        // marker workspace resolved for the pool key above (entry-priority
        // order) also seeds the handshake — a marker hit overrides the
        // client-supplied root and folders; otherwise both fall back. Reusing
        // `marker` (rather than re-resolving) guarantees the spawned root
        // matches `connection_key`.
        // Resolved before the reader task spawns because the reader answers
        // downstream `workspace/workspaceFolders` queries with these folders.
        let (root_uri, init_folders) = if rootless {
            (None, Some(Vec::new()))
        } else {
            super::root_markers::workspace_from_marker(marker, || {
                // Root and folders from one snapshot, so the handshake never
                // pairs a root with a folder list it was not derived from.
                let client = self.client_workspace();
                (client.root, client.folders)
            })
        };
        log::debug!(
            target: "kakehashi::bridge::init",
            "[{}] workspace root for spawn: {:?}",
            server_name,
            root_uri
        );
        // Per-connection mutable folder set (workspace-folders module): seeded
        // with the spawn-time folders and shared with the reader so it can
        // answer downstream `workspace/workspaceFolders` pulls. Shared-instance
        // servers (#391) grow it as new roots join; the immutable spawn-time
        // `init_folders` still seeds the `initialize` handshake.
        let workspace_folders = super::WorkspaceFolderSet::new(init_folders.clone());

        // Now spawn reader task with liveness timeout - it can route the initialize response immediately
        // Liveness timeout is configured via LivenessTimeout::default() (60s per ls-bridge-timeout-hierarchy Tier 2)
        // Server name is passed for structured logging and notification prefixes
        // Per-connection settings cell, shared between the reader (answers
        // workspace/configuration pulls, path b) and the handle (re-stored on a
        // merge change, path c). Seeded from the resolved config
        // (downstream-settings-propagation).
        let settings_cell = Arc::new(arc_swap::ArcSwapOption::from(
            server_config.settings.clone().map(Arc::new),
        ));

        let liveness_timeout = liveness_timeout::LivenessTimeout::default();
        let progress_connection_id = self.progress_registry.new_connection_id();
        let reader_handle = spawn_reader_task_for_server(
            reader,
            Arc::clone(&router),
            Some(liveness_timeout.as_duration()),
            ServerRequestDeps {
                experimental_enabled: crate::experimental::enabled(),
                server_name: Some(server_name.to_string()),
                connection_key: connection_key.clone(),
                // Every purge that bumps it retires the process and runs under
                // the `connections` lock held here, so it stays this process's
                // own for as long as the process is current.
                connection_generation: self.document_connection_generation(&connection_key),
                peer_directory: Arc::clone(&self.peer_directory),
                response_tx: tx.clone(),
                dynamic_capabilities: Arc::clone(&dynamic_capabilities),
                upstream_tx: self.upstream_tx.clone(),
                window_tx: self.window_tx.clone(),
                upstream_request_tx: self.upstream_request_tx.clone(),
                inbound_request_registry: self.inbound_request_registry.clone(),
                // #391: share the per-connection mutable folder set with the
                // reader (it answers workspace/workspaceFolders pulls).
                workspace_folders: workspace_folders.clone(),
                progress_registry: Arc::clone(&self.progress_registry),
                client_progress_registry: Arc::clone(&self.client_progress_registry),
                progress_connection_id,
                settings: Arc::clone(&settings_cell),
                document_tracker: self.prepares().then(|| Arc::clone(&self.document_tracker)),
            },
        );

        // Create handle in Initializing state (fast-fail for concurrent requests).
        // The handle shares the reader's `workspace_folders` set so the
        // shared-instance path (#391) can grow it and announce new roots.
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Initializing,
            tx,
            rx,
            dynamic_capabilities,
            connection_key.clone(),
            workspace_folders,
            settings_cell,
        ));
        handle.record_launch_config(server_config);
        handle.record_connection_id(progress_connection_id);
        // The incapable-shared divert's baseline proof: the spawn root always
        // counts as served, whatever the server declared about workspace
        // folders. Initialize-listed folders widen the proof only for servers
        // that declared workspaceFolders.supported (incapable_shared_serves);
        // for anyone else the folder set is just the protocol snapshot, and a
        // client-seeded shared spawn's snapshot lists folders beyond the
        // rootUri that such a server never promised to serve.
        handle.record_spawn_root(root_uri.clone());

        // Insert into pool immediately so concurrent requests see Initializing state
        connections.insert(connection_key.clone(), Arc::clone(&handle));
        if let Some(advertisements) = &self.prepare_advertisements {
            advertisements.adopt(&handle);
        }
        self.peer_directory.register(&handle);

        // Release lock before spawning handshake task
        drop(connections);

        // Spawn handshake as a SEPARATE TASK that survives caller cancellation.
        // This is critical: if the handshake is awaited inline, cancelling the caller
        // (e.g., via $/cancelRequest) drops the entire future chain including
        // init_response_rx, causing the initialize response to be lost.
        //
        // By spawning and then awaiting the JoinHandle:
        // - The handshake runs in a separate task
        // - If this function's caller is cancelled, only the JoinHandle await is dropped
        // - The spawned handshake task continues to completion
        let init_options = server_config.initialization_options.clone();
        let client_capabilities = self.client_capabilities();
        // Only advertise `workspace.configuration` when this server actually has
        // settings to serve. Advertising it otherwise would flip an
        // `initializationOptions`-configured server to pull and get every
        // section answered `null` (downstream-settings-propagation).
        let advertise_configuration = server_config.settings.is_some();
        let handle_for_handshake = Arc::clone(&handle);
        let server_name_for_log = server_name.to_string();
        let command_origins = Arc::clone(&self.command_origins);
        let command_registration_key = connection_key.clone();
        let upstream_request_tx = self.upstream_request_tx.clone();
        let pending_reopen = Arc::clone(&self.pending_reopen);
        let prepare_advertisements = self.prepare_advertisements.clone();
        // The editor accepts a dynamic `workspace/executeCommand` registration
        // only if it advertised `dynamicRegistration` (LSP spec). Compute once.
        let supports_dynamic_command_registration =
            self.client_supports_dynamic_command_registration();
        let handshake_task = tokio::spawn(async move {
            let init_result = tokio::time::timeout(
                timeout,
                perform_lsp_handshake(
                    &handle_for_handshake,
                    init_request_id,
                    init_response_rx,
                    init_options,
                    root_uri,
                    init_folders,
                    client_capabilities,
                    advertise_configuration,
                ),
            )
            .await;

            // Handle initialization result - transition state
            match init_result {
                Ok(Ok((capabilities, extensions, type_hierarchy_provider))) => {
                    // Init succeeded - store capabilities and transition to Ready
                    log::info!(
                        target: "kakehashi::bridge::init",
                        "[{}] LSP handshake completed successfully",
                        server_name_for_log
                    );
                    // Extract this server's advertised palette command names
                    // before `capabilities` is moved; they're registered AFTER
                    // the Ready flip below.
                    let palette_commands = capabilities
                        .execute_command_provider
                        .as_ref()
                        .map(|options| options.commands.clone());
                    handle_for_handshake.set_server_capabilities(capabilities);
                    handle_for_handshake.set_bridge_routing(extensions.bridge_routing);
                    handle_for_handshake
                        .set_virtual_document_prepare(extensions.virtual_document_prepare);
                    handle_for_handshake.set_type_hierarchy_provider(type_hierarchy_provider);
                    // Path a: push this server's settings now that `initialized`
                    // has been sent, so push-model servers are configured even
                    // before they pull (downstream-settings-propagation). Queue it
                    // *before* flipping to Ready: a waiter unblocked by the Ready
                    // transition may enqueue `didOpen`, and the single-writer FIFO
                    // must carry the settings ahead of it so the server never
                    // processes a document under default config. Read the *live*
                    // cell, not the spawn-time value, so a path-c re-propagation
                    // that landed during the handshake is reflected and the push
                    // agrees with what (b) would answer. Best-effort: a dropped
                    // notification self-heals on the next pull.
                    //
                    // Push when we advertised `configuration` (so a clear to
                    // `None` during the handshake still reaches the server as
                    // `null` instead of leaving it on stale settings) OR when the
                    // cell now holds settings (added during the handshake). When
                    // neither holds there is nothing to communicate.
                    let current = handle_for_handshake.current_settings();
                    if advertise_configuration || current.is_some() {
                        let payload = current
                            .map(|s| (*s).clone())
                            .unwrap_or(serde_json::Value::Null);
                        handle_for_handshake.send_notification(
                            build_did_change_configuration_notification(payload),
                        );
                    }
                    // Claim the previous connection's document set BEFORE
                    // publishing Ready (execute-command-routing-token). The
                    // re-open itself is serviced asynchronously upstream, so a
                    // request unblocked by the Ready transition must be able to
                    // SEE that one is in flight and wait for it — registering
                    // after Ready would leave exactly the window in which a
                    // command overtakes its own didOpen.
                    let mut pending_reopen_handoff =
                        pending_reopen.claim(&command_registration_key);
                    if !handle_for_handshake.transition_initializing_to_ready() {
                        // Re-arm: `claim` disarmed the key, and this replacement
                        // is not going to serve anyone, so the NEXT one must
                        // still learn that it owes a re-open.
                        if let Some(done) = pending_reopen_handoff.take() {
                            pending_reopen.rearm(&command_registration_key, &done);
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "bridge: connection was invalidated during initialization",
                        ));
                    }
                    // Only a connection that became Ready records its
                    // advertisement of `kakehashi/virtualDocument/prepare`: one
                    // retired during its handshake (a settings reload replacing
                    // it) must not overwrite what its replacement recorded.
                    if let Some(advertisements) = &prepare_advertisements {
                        advertisements.record_from(
                            &handle_for_handshake,
                            extensions.virtual_document_prepare,
                        );
                    }
                    // Record advertised palette command names AFTER Ready, so a
                    // command fired without an action context (raw name) routes
                    // back to a Ready connection (#628). Dedup is by name across
                    // the whole session, so a respawn / second root re-registers
                    // nothing new.
                    //
                    // ALWAYS with the list this handshake actually advertised —
                    // including the empty list when the server has no
                    // `executeCommandProvider` at all. That is the shape a
                    // server takes after an upgrade that dropped the feature,
                    // and skipping it would leave the previous incarnation's
                    // entries standing as candidates nothing can serve.
                    let outcome = command_origins.register(
                        &command_registration_key,
                        palette_commands.unwrap_or_default(),
                    );
                    // Advertise the new names upstream so the editor's palette
                    // lists them — the raw one and this connection's routed one
                    // in ONE request. Not two: the forwarding loop spawns a task
                    // per request, so two would race and the editor could see
                    // them in either order.
                    //
                    // Skipped when the client can't accept a dynamic
                    // registration, in which case the registry is told, so it
                    // never believes the editor holds something never sent.
                    // Deduplicated: a downstream advertising both `foo` and the
                    // literal text of `foo`'s routed name would otherwise put
                    // two Registrations with the SAME derived id in one request,
                    // which a client may reject wholesale — taking the unrelated
                    // names in the batch down with it.
                    let mut announce: Vec<String> = Vec::new();
                    for name in outcome
                        .newly_advertised
                        .iter()
                        .cloned()
                        .chain(outcome.newly_encoded.iter().cloned())
                    {
                        if !announce.contains(&name) {
                            announce.push(name);
                        }
                    }
                    if !announce.is_empty() {
                        if supports_dynamic_command_registration {
                            if let Err(e) = upstream_request_tx
                                .send(UpstreamRequest::RegisterCommands { commands: announce })
                            {
                                log::warn!(
                                    target: "kakehashi::bridge",
                                    "Failed to queue palette-command registration \
                                     (forwarding loop gone): {e}"
                                );
                                command_origins.forget_registration(&outcome);
                            }
                        } else {
                            command_origins.forget_registration(&outcome);
                        }
                    }
                    // A name whose every advertiser has stopped offering it is
                    // dead even though its server is still configured — the
                    // in-place-upgrade shape, which the config-driven sweep
                    // cannot see. Encoded entries retire per connection, so one
                    // server dropping a command takes only its own rows.
                    //
                    // Gated like every other send on this path. It is currently
                    // redundant — with no capability nothing was announced, so
                    // nothing can be orphaned — but that is an invariant two
                    // steps away, and a retirement that stops asking would name
                    // ids the editor never held.
                    let dead: Vec<String> = outcome
                        .orphaned
                        .into_iter()
                        .chain(outcome.retired_encoded)
                        .collect();
                    if !dead.is_empty()
                        && supports_dynamic_command_registration
                        && let Err(e) = upstream_request_tx
                            .send(UpstreamRequest::UnregisterCommands { commands: dead })
                    {
                        log::warn!(
                            target: "kakehashi::bridge",
                            "Failed to queue palette-command retirement \
                             (forwarding loop gone): {e}"
                        );
                    }
                    // Ask upstream to bring this connection up to date. Sent
                    // after Ready so the didOpen queues behind the settings
                    // push. `done` travels with it and releases waiters when the
                    // re-open finishes — or when it is dropped, so a lost
                    // message cannot strand a request for the full bound.
                    //
                    // The request carries no document list: upstream derives
                    // what this connection should hold from the documents open
                    // at the time it runs, which is the only set that is still
                    // true by then.
                    // Recovery may arm new debt between the pre-Ready claim
                    // and the Ready transition. A recovering caller that saw
                    // Initializing leaves that handoff to this task.
                    if let Some(done) = pending_reopen_handoff
                        .or_else(|| pending_reopen.claim(&command_registration_key))
                        && let Err(e) = upstream_request_tx.send(UpstreamRequest::ReopenDocuments {
                            key: command_registration_key.clone(),
                            done,
                        })
                    {
                        log::warn!(
                            target: "kakehashi::bridge",
                            "Failed to queue virtual-document re-open after respawn \
                             (forwarding loop gone): {e}"
                        );
                        // Same reasoning as the Ready-flip failure above: this
                        // connection still owes a re-open nobody is going to make.
                        // The undelivered message carries the sender back, so the
                        // retire stays identity-guarded.
                        if let UpstreamRequest::ReopenDocuments { done, .. } = e.0 {
                            pending_reopen.rearm(&command_registration_key, &done);
                        }
                    }
                    // A static shared upgrade has no registration event;
                    // a fallback can also finish after registration already
                    // swept it. Recheck consolidation after either handshake.
                    // Finish startup bookkeeping first so self-retirement
                    // cannot be followed by stale command registration.
                    if (!command_registration_key.is_shared()
                        || handle_for_handshake.supports_workspace_folder_changes())
                        && handle_for_handshake
                            .launch_config()
                            .is_some_and(|config| config.prefers_shared_instance())
                        && let Err(error) =
                            upstream_request_tx.send(UpstreamRequest::ConsolidateSharedInstance {
                                server: server_name_for_log.clone(),
                            })
                    {
                        log::warn!(target: "kakehashi::bridge",
                            "Failed to queue consolidation after initializing {command_registration_key}: {error}");
                    }
                    Ok(())
                }
                Ok(Err(e)) => {
                    if matches!(
                        handle_for_handshake.state(),
                        ConnectionState::Closing | ConnectionState::Closed
                    ) {
                        log::debug!(
                            target: "kakehashi::bridge::init",
                            "[{}] LSP handshake interrupted by connection invalidation: {}",
                            server_name_for_log,
                            e
                        );
                        return Err(e);
                    }
                    // Init failed with io::Error - transition to Failed
                    // Preserve the original ErrorKind for proper error categorization
                    log::error!(
                        target: "kakehashi::bridge::init",
                        "[{}] LSP handshake failed: {}",
                        server_name_for_log,
                        e
                    );
                    handle_for_handshake.set_state(ConnectionState::Failed);
                    // What the connection it replaced advertised describes
                    // no running server any more.
                    if let Some(advertisements) = &prepare_advertisements {
                        advertisements.retire(&handle_for_handshake);
                    }
                    Err(io::Error::new(
                        e.kind(),
                        format!("bridge: handshake failed: {}", e),
                    ))
                }
                Err(_elapsed) => {
                    // Timeout occurred - transition to Failed
                    log::error!(
                        target: "kakehashi::bridge::init",
                        "[{}] LSP handshake timed out",
                        server_name_for_log
                    );
                    handle_for_handshake.set_state(ConnectionState::Failed);
                    if let Some(advertisements) = &prepare_advertisements {
                        advertisements.retire(&handle_for_handshake);
                    }
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "bridge: initialize timeout",
                    ))
                }
            }
        });

        // Wait for handshake to complete. If this await is cancelled (e.g., due to
        // $/cancelRequest), the spawned task continues running to completion.
        match handshake_task.await {
            Ok(Ok(())) => {
                // Success - reset panic count for this connection
                let mut counts = self
                    .consecutive_panic_counts
                    .lock()
                    .recover_poison("LanguageServerPool::get_or_create_connection_with_timeout");
                counts.remove(&connection_key);
                Ok(handle)
            }
            Ok(Err(e)) => Err(e),
            Err(join_err) => {
                handle.set_state(ConnectionState::Failed);

                // Distinguish panic from cancellation - only panics should trip circuit breaker
                if join_err.is_panic() {
                    // Task panicked - track consecutive panic count to avoid infinite retry
                    let new_count = {
                        let mut counts = self.consecutive_panic_counts.lock().recover_poison(
                            "LanguageServerPool::get_or_create_connection_with_timeout",
                        );
                        let count = counts.entry(connection_key.clone()).or_insert(0);
                        *count += 1;
                        *count
                    };
                    log::error!(
                        target: "kakehashi::bridge::init",
                        "[{}] Handshake task panicked (consecutive count: {}): {}",
                        connection_key,
                        new_count,
                        join_err
                    );
                    Err(io::Error::other(format!(
                        "bridge: handshake task panicked: {}",
                        join_err
                    )))
                } else {
                    // Task was cancelled (e.g., runtime shutdown) - don't increment panic count
                    log::warn!(
                        target: "kakehashi::bridge::init",
                        "[{}] Handshake task cancelled: {}",
                        server_name,
                        join_err
                    );
                    Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "bridge: handshake task cancelled",
                    ))
                }
            }
        }
    }

    /// Send `$/cancelRequest` for a **specific** downstream request id on
    /// `server_name`'s connection — no upstream-id lookup involved.
    ///
    /// Used by the concatenated formatting pipeline's per-step timeout, which
    /// must cancel exactly the request it issued: routing through the
    /// upstream id would (a) find nothing — dropping the timed-out step
    /// future has already removed its cancel mapping via the router cleanup
    /// guard by the time any cancel task runs — and (b) fan out to sibling
    /// regions' in-flight requests sharing the same upstream id, spuriously
    /// cancelling unrelated work (PR #347 review).
    ///
    /// Best-effort like
    /// [`forward_cancel_by_upstream_id_with_notify`](Self::forward_cancel_by_upstream_id_with_notify):
    /// an absent or non-Ready connection silently drops the cancel; only real
    /// send failures bubble up as `Err`.
    pub(crate) async fn forward_cancel_downstream(
        &self,
        connection_key: &ConnectionKey,
        downstream_id: RequestId,
    ) -> io::Result<()> {
        let Some(handle) = self
            .ready_connection_for_cancel(
                connection_key,
                &format!("downstream_id: {}", downstream_id.as_i64()),
            )
            .await
        else {
            return Ok(());
        };
        self.send_cancel_notification(&handle, connection_key, downstream_id)
    }

    /// Fetch a connection for cancel forwarding, returning `None` (after
    /// best-effort metrics/logging) when there is no connection or it is not
    /// Ready. `request_desc` identifies the request in logs.
    async fn ready_connection_for_cancel(
        &self,
        connection_key: &ConnectionKey,
        request_desc: &str,
    ) -> Option<Arc<ConnectionHandle>> {
        let connections = self.connections().await;
        self.ready_handle_for_cancel_in(&connections, connection_key, request_desc)
    }

    /// Lock-free core of [`ready_connection_for_cancel`](Self::ready_connection_for_cancel):
    /// look up `connection_key` in an already-acquired connections map so callers
    /// fanning out over several connections can pay the lock acquisition once.
    fn ready_handle_for_cancel_in(
        &self,
        connections: &HashMap<ConnectionKey, Arc<ConnectionHandle>>,
        connection_key: &ConnectionKey,
        request_desc: &str,
    ) -> Option<Arc<ConnectionHandle>> {
        let Some(handle) = connections.get(connection_key) else {
            // No connection - request may have completed or server never started.
            // Silently drop per best-effort semantics.
            self.cancel_metrics.record_no_connection();
            log::debug!(
                target: "kakehashi::bridge::cancel",
                "Cancel dropped: no connection for '{}' ({}, expected if request completed)",
                connection_key,
                request_desc
            );
            return None;
        };

        // Only forward if connection is Ready
        if handle.state() != ConnectionState::Ready {
            // Connection still initializing or failed - can't forward cancels.
            // Silently drop per best-effort semantics.
            self.cancel_metrics.record_not_ready();
            log::debug!(
                target: "kakehashi::bridge::cancel",
                "Cancel dropped: connection not ready for '{}' ({}, state: {:?})",
                connection_key,
                request_desc,
                handle.state()
            );
            return None;
        }

        Some(Arc::clone(handle))
    }

    /// Build and send one `$/cancelRequest` notification for `downstream_id`
    /// via the single-writer loop (ls-bridge-message-ordering). The pending
    /// entry stays in place: the server may still respond with a result or
    /// `REQUEST_CANCELLED` (-32800).
    fn send_cancel_notification(
        &self,
        handle: &ConnectionHandle,
        connection_key: &ConnectionKey,
        downstream_id: RequestId,
    ) -> io::Result<()> {
        // Per LSP spec: $/cancelRequest is a notification with { id: request_id }
        let notification = JsonRpcNotification::new(
            "$/cancelRequest",
            CancelParams {
                // Safe: IDs are generated from an atomic counter starting at 0,
                // well within i32 range. ls-types constrains Number to i32.
                id: NumberOrString::Number(downstream_id.as_i64() as i32),
            },
        );

        match handle.send_notification(notification) {
            NotificationSendResult::Queued => {
                self.cancel_metrics.record_success();
                log::debug!(
                    target: "kakehashi::bridge::cancel",
                    "Cancel forwarded: downstream {} for '{}'",
                    downstream_id.as_i64(),
                    connection_key
                );
                Ok(())
            }
            NotificationSendResult::QueueFull => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "bridge: cancel notification queue full",
            )),
            NotificationSendResult::ChannelClosed => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "bridge: cancel notification channel closed",
            )),
            NotificationSendResult::SerializationFailed => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bridge: failed to serialize cancel notification",
            )),
        }
    }

    /// Test-only convenience wrapper that fans out `$/cancelRequest` to every
    /// server registered for `upstream_id`, invoking `notify` after every
    /// `(connection, downstream ids)` target has been captured and before any
    /// cancel is sent. It delegates to the production
    /// [`Self::forward_cancel_by_upstream_id_if_current_sync`] path with a
    /// generation check that always passes, so these tests exercise the same
    /// code the middleware runs.
    ///
    /// LSP cancel is best-effort, so we silently return `Ok(())` (rather than
    /// erroring) when: the ID is unknown, the connection is still initializing,
    /// the downstream ID was already cleaned up, or an individual server send
    /// fails. This avoids racing cancel against handshake completion.
    ///
    /// Prepare-before-notify ordering is load-bearing: `notify` wakes the
    /// upstream handler (via `CancelForwarder::notify_cancel`), whose
    /// cancellation path immediately destroys the very state this lookup reads —
    /// `unregister_all_for_upstream_id` empties the registry, and dropping the
    /// in-flight request futures removes their router cancel mappings. Preparing
    /// first atomically marks queued work for writer-side skipping and captures
    /// only already-writing/sent IDs that still need a FIFO cancel notification;
    /// the later cleanup is then harmless.
    #[cfg(test)]
    pub(crate) fn forward_cancel_by_upstream_id_with_notify(
        &self,
        upstream_id: UpstreamId,
        notify: impl FnOnce(),
    ) -> io::Result<()> {
        self.forward_cancel_by_upstream_id_if_current_sync(upstream_id, || true, notify)
    }

    /// Generation-aware cancellation used by the upstream middleware, called
    /// synchronously from `RequestIdCapture::call` before tower-lsp can process
    /// the raw-ID cancellation. Request registration retains a weak reference to
    /// each exact producer handle, so target capture does not need the async
    /// connections mutex.
    ///
    /// The validity check runs while the upstream registry is locked, so
    /// request-ID reuse cannot replace the old request's downstream mappings
    /// between the check and target capture.
    ///
    /// LSP cancel is best-effort, so we silently return `Ok(())` (rather than
    /// erroring) when: the ID is unknown, the connection is still initializing,
    /// the downstream ID was already cleaned up, or an individual server send
    /// fails. This avoids racing cancel against handshake completion. Every such
    /// drop still records a `CancelForwardingMetrics` counter and a debug log.
    ///
    /// Prepare-before-notify ordering is load-bearing: `notify` wakes the
    /// upstream handler (via `CancelForwarder::notify_cancel`), whose
    /// cancellation path immediately destroys the very state this lookup reads —
    /// `unregister_all_for_upstream_id` empties the registry, and dropping the
    /// in-flight request futures removes their router cancel mappings. Preparing
    /// first atomically marks queued work for writer-side skipping and captures
    /// only already-writing/sent IDs that still need a FIFO cancel notification;
    /// the later cleanup is then harmless.
    pub(crate) fn forward_cancel_by_upstream_id_if_current_sync(
        &self,
        upstream_id: UpstreamId,
        is_current: impl FnOnce() -> bool,
        notify: impl FnOnce(),
    ) -> io::Result<()> {
        let registry = self
            .upstream_request_registry
            .lock()
            .recover_poison("LanguageServerPool::forward_cancel_by_upstream_id_if_current_sync");
        if !is_current() {
            return Ok(());
        }
        let handles = self
            .upstream_cancel_handles
            .lock()
            .recover_poison("LanguageServerPool::forward_cancel_by_upstream_id_if_current_sync");
        let mut targets = Vec::new();
        if let Some(connection_counts) = registry.get(&upstream_id) {
            for connection_key in connection_counts.keys() {
                // Every drop below is best-effort per LSP, but it must still be
                // countable: this is the only path production takes, so an
                // invisible drop here is a cancel that vanishes with no trace.
                let producers: Vec<Arc<ConnectionHandle>> = handles
                    .get(&upstream_id)
                    .and_then(|by_key| by_key.get(connection_key))
                    .map(|producers| producers.iter().filter_map(Weak::upgrade).collect())
                    .unwrap_or_default();
                if producers.is_empty() {
                    // The producing process is gone (replaced connection, or a
                    // handle dropped between registration and cancel).
                    self.cancel_metrics.record_no_connection();
                    log::debug!(
                        target: "kakehashi::bridge::cancel",
                        "Cancel dropped: no live producer for '{}' (upstream_id: {}, expected if the connection was replaced)",
                        connection_key,
                        upstream_id
                    );
                    continue;
                }
                let ready: Vec<Arc<ConnectionHandle>> = producers
                    .into_iter()
                    .filter(|handle| handle.state() == ConnectionState::Ready)
                    .collect();
                if ready.is_empty() {
                    // Still handshaking or already failed - cancels cannot be
                    // written to a connection that is not Ready.
                    self.cancel_metrics.record_not_ready();
                    log::debug!(
                        target: "kakehashi::bridge::cancel",
                        "Cancel dropped: no ready producer for '{}' (upstream_id: {})",
                        connection_key,
                        upstream_id
                    );
                    continue;
                }
                for handle in ready {
                    let (known, downstream_ids) =
                        handle.router().prepare_cancel_by_upstream(&upstream_id);
                    if !known {
                        // Request already completed, or the id never reached
                        // this router.
                        self.cancel_metrics.record_unknown_id();
                        log::debug!(
                            target: "kakehashi::bridge::cancel",
                            "Cancel dropped: upstream ID {} not found for '{}' (request may have completed)",
                            upstream_id,
                            connection_key
                        );
                        continue;
                    }
                    targets.push((connection_key.clone(), handle, downstream_ids));
                }
            }
        } else {
            self.cancel_metrics.record_not_in_registry();
            log::debug!(
                target: "kakehashi::bridge::cancel",
                "Cancel dropped: upstream ID {} not in registry (expected during init or after completion)",
                upstream_id
            );
        }
        drop(handles);
        drop(registry);

        notify();
        for (connection_key, handle, downstream_ids) in targets {
            for downstream_id in downstream_ids {
                if let Err(error) =
                    self.send_cancel_notification(&handle, &connection_key, downstream_id)
                {
                    log::warn!(
                        target: "kakehashi::bridge::cancel",
                        "Error forwarding cancel for upstream_id {}: {}",
                        upstream_id,
                        error
                    );
                }
            }
        }
        Ok(())
    }

    /// Forward a client `window/workDoneProgress/cancel` to the downstream that
    /// owns the (bridge-minted) `upstream_token`, rewriting it back to that
    /// downstream's original token. Best-effort, mirroring `$/cancelRequest`:
    /// an unknown token (already finished, or never ours) is silently dropped.
    pub(crate) async fn forward_work_done_cancel(&self, upstream_token: NumberOrString) {
        let Some((writer, downstream_token)) =
            self.progress_registry.resolve_cancel(&upstream_token)
        else {
            log::debug!(
                target: "kakehashi::bridge::progress",
                "workDoneProgress/cancel dropped: unknown upstream token {:?}",
                upstream_token
            );
            return;
        };

        // Build via the typed notification helper (like `$/cancelRequest` above)
        // for a consistent JSON-RPC shape, then serialize for the writer channel.
        let notification = JsonRpcNotification::new(
            "window/workDoneProgress/cancel",
            tower_lsp_server::ls_types::WorkDoneProgressCancelParams {
                token: downstream_token,
            },
        );
        let notification = serde_json::to_value(notification)
            .expect("WorkDoneProgressCancel notification serialization is infallible");

        // send_timeout (not try_send) to ride out transient backpressure, like
        // the reader's server-request responses. The downstream's writer drops
        // its receiver on teardown, so a dead connection just errors here.
        if let Err(e) = writer
            .send_timeout(
                OutboundMessage::Untracked(notification),
                std::time::Duration::from_secs(5),
            )
            .await
        {
            log::debug!(
                target: "kakehashi::bridge::progress",
                "Failed to forward workDoneProgress/cancel downstream: {}",
                e
            );
        }
    }

    /// Record `upstream_id → connection_key` so `$/cancelRequest` from the
    /// client can be forwarded to every downstream connection handling that ID.
    ///
    /// For fan-out (e.g. diagnostics dispatched to multiple injected languages),
    /// callers register the same `upstream_id` once per request. The
    /// per-connection count handles whole-document fan-out, where the SAME
    /// connection receives one request per injection region under one upstream
    /// id: the connection must stay registered until its last in-flight request
    /// completes.
    ///
    /// Callers MUST call `unregister_upstream_request` per request on completion
    /// (success, error, or timeout) — typically after `wait_for_response()` or
    /// in the cleanup after a failed send — to avoid leaking entries.
    ///
    /// The exact producing handle is retained (weakly) alongside the count so
    /// cancellation targets can be captured synchronously, before tower-lsp's
    /// raw-ID cancel handler runs.
    pub(crate) fn register_upstream_request_for_handle(
        &self,
        upstream_id: UpstreamId,
        handle: &Arc<ConnectionHandle>,
    ) {
        let connection_key = handle.key();
        let mut registry = self
            .upstream_request_registry
            .lock()
            .recover_poison("LanguageServerPool::register_upstream_request_for_handle");
        let mut handles = self
            .upstream_cancel_handles
            .lock()
            .recover_poison("LanguageServerPool::register_upstream_request_for_handle");
        *registry
            .entry(upstream_id.clone())
            .or_default()
            .entry(connection_key.clone())
            .or_insert(0) += 1;
        let producers = handles
            .entry(upstream_id)
            .or_default()
            .entry(connection_key.clone())
            .or_default();
        producers.retain(|producer| producer.strong_count() > 0);
        if !producers
            .iter()
            .filter_map(Weak::upgrade)
            .any(|producer| Arc::ptr_eq(&producer, handle))
        {
            producers.push(Arc::downgrade(handle));
        }
    }

    /// Unregister one in-flight request for `(upstream_id, connection_key)`.
    /// The connection is removed once its count reaches zero; the upstream entry
    /// is fully removed once all connections have been unregistered.
    pub(crate) fn unregister_upstream_request(
        &self,
        upstream_id: &UpstreamId,
        connection_key: &ConnectionKey,
    ) {
        let mut registry = self
            .upstream_request_registry
            .lock()
            .recover_poison("LanguageServerPool::unregister_upstream_request");
        if let Some(connections) = registry.get_mut(upstream_id) {
            let mut remove_handle = false;
            if let Some(count) = connections.get_mut(connection_key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    connections.remove(connection_key);
                    remove_handle = true;
                }
            }
            if connections.is_empty() {
                registry.remove(upstream_id);
            }
            if remove_handle {
                let mut handles = self
                    .upstream_cancel_handles
                    .lock()
                    .recover_poison("LanguageServerPool::unregister_upstream_request");
                if let Some(by_key) = handles.get_mut(upstream_id) {
                    by_key.remove(connection_key);
                    if by_key.is_empty() {
                        handles.remove(upstream_id);
                    }
                }
            }
        }
    }

    /// Remove all server entries for the given upstream request ID.
    ///
    /// Used after first-win dispatch to clean up stale entries from aborted tasks.
    /// Idempotent — safe to call even if entries were already removed.
    pub(crate) fn unregister_all_for_upstream_id(&self, upstream_id: Option<&UpstreamId>) {
        let Some(upstream_id) = upstream_id else {
            return;
        };
        let mut registry = self
            .upstream_request_registry
            .lock()
            .recover_poison("LanguageServerPool::unregister_all_for_upstream_id");
        registry.remove(upstream_id);
        self.upstream_cancel_handles
            .lock()
            .recover_poison("LanguageServerPool::unregister_all_for_upstream_id")
            .remove(upstream_id);
    }
}

/// Whether an acquisition carrying `marker` must not take `handle`: a shared
/// connection without folder-change support that does not already serve the
/// marker root (per [`incapable_shared_serves`]). A marker-less acquisition
/// brings no root, so it is never refused.
fn incapable_shared_refuses(
    handle: &ConnectionHandle,
    marker: &Option<(Url, tower_lsp_server::ls_types::WorkspaceFolder)>,
) -> bool {
    handle.key().is_shared()
        && !handle.supports_workspace_folder_changes()
        && marker
            .as_ref()
            .is_some_and(|(root, _folder)| !incapable_shared_serves(handle, root))
}

/// Served-root proof for the incapable-shared divert: whether `handle` — a
/// Ready shared connection that will not act on `didChangeWorkspaceFolders` —
/// is already serving the marker root `root`.
///
/// The SPAWN root always proves service: the server initialized rooted there,
/// whatever else it declared (this covers the rootUri-without-folders client
/// shape even when the server claims folder support). Initialize-listed
/// folders prove it ADDITIONALLY when the server declared
/// `workspaceFolders.supported` — the set cannot overstate that list, because
/// post-spawn additions are gated on the change capability this server lacks.
/// Told-at-initialize folders prove nothing for a server that declared no
/// folder support at all. All comparisons go through
/// [`same_root_uri`](super::root_markers::same_root_uri).
fn incapable_shared_serves(handle: &ConnectionHandle, root: &Url) -> bool {
    if handle
        .spawn_root()
        .is_some_and(|spawn_root| super::root_markers::same_root_uri(spawn_root, root.as_str()))
    {
        return true;
    }
    // A server that once registered folder changes was told of every folder
    // it holds (announced, or listed at initialize to a server that asked for
    // changes), so an unregistration does not unserve them (#968).
    (handle.supports_initial_workspace_folders()
        || handle
            .dynamic_capabilities()
            .ever_registered(DID_CHANGE_WORKSPACE_FOLDERS_METHOD))
        && handle
            .workspace_folders()
            .snapshot()
            .unwrap_or_default()
            .iter()
            .any(|folder| super::root_markers::same_root_uri(folder.uri.as_str(), root.as_str()))
}

/// Whether each connection advertised
/// `experimental.kakehashi.virtualDocumentPrepare` in its last handshake
/// (`false` too once it answered `MethodNotFound`), kept per server: a
/// server advertises it while any of its connections (one per workspace
/// root) does, so one root's withdrawal does not pass over another's.
///
/// Also the prepare epoch (see [`LanguageServerPool::prepare_epoch`]): every
/// change here that can change which candidate answers a prepare request,
/// or how, moves it.
pub(crate) struct PrepareAdvertisements {
    by_server: DashMap<String, HashMap<ConnectionKey, bool>>,
    /// The connection now serving each key: one it replaced (retired while
    /// its handshake or a request still ran) records no advertisement.
    current: DashMap<ConnectionKey, std::sync::Weak<ConnectionHandle>>,
    /// (server, host document) pairs the server could not be started for
    /// to prepare: passed over for that host's documents — another workspace
    /// root's healthy connection keeps preparing — until the server's next
    /// handshake that advertises the request, a settings change, or the
    /// host closing.
    start_failures: std::sync::Mutex<StartFailures>,
    epoch: tokio::sync::watch::Sender<u64>,
}

impl Default for PrepareAdvertisements {
    fn default() -> Self {
        Self {
            by_server: DashMap::new(),
            current: DashMap::new(),
            start_failures: std::sync::Mutex::default(),
            epoch: tokio::sync::watch::channel(0).0,
        }
    }
}

/// How many buckets the clearings of one server's, or one host's, start
/// failures are counted in (see [`StartFailures`]).
const CLEARING_BUCKETS: usize = 32;

/// See `PrepareAdvertisements::start_failures`.
#[derive(Default)]
struct StartFailures {
    failed: std::collections::HashSet<(String, Url)>,
    /// Clearings, counted by what they could clear: a failure seen by an
    /// attempt that began acquiring before one that could have cleared it
    /// is not recorded after it. Every pair's (settings), and one
    /// server's (its handshake advertising) or one host's (its close) by
    /// the bucket its name or URI hashes to. A clearing of another server
    /// or host blocks no record, but for one sharing its bucket, which only
    /// costs that attempt a retry: the count stays bounded.
    cleared_all: u64,
    cleared_servers: [u64; CLEARING_BUCKETS],
    cleared_hosts: [u64; CLEARING_BUCKETS],
}

/// What a start-failure clearing clears.
#[derive(Clone, Copy)]
enum StartFailureScope<'a> {
    /// Every pair: the settings that failed to start them changed.
    All,
    /// One server's pairs: a handshake of it advertised the request.
    Server(&'a str),
    /// One host's pairs: it closed.
    Host(&'a Url),
}

/// The clearings an attempt saw that could clear one (server, host) pair's
/// start failure (see [`LanguageServerPool::prepare_start_failures_cleared`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StartFailureClearings {
    all: u64,
    server: u64,
    host: u64,
}

fn clearing_bucket(key: impl std::hash::Hash) -> usize {
    use std::hash::{BuildHasher, BuildHasherDefault};
    let hash =
        BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default().hash_one(key);
    (hash % CLEARING_BUCKETS as u64) as usize
}

impl StartFailures {
    fn clearings(&self, server_name: &str, host_uri: &Url) -> StartFailureClearings {
        StartFailureClearings {
            all: self.cleared_all,
            server: self.cleared_servers[clearing_bucket(server_name)],
            host: self.cleared_hosts[clearing_bucket(host_uri.as_str())],
        }
    }
}

impl PrepareAdvertisements {
    fn start_failures(&self) -> std::sync::MutexGuard<'_, StartFailures> {
        self.start_failures
            .lock()
            .recover_poison("PrepareAdvertisements::start_failures")
    }

    /// Take `handle` as the connection serving its key from now on. What the
    /// connection it replaces advertised stands until `handle`'s handshake
    /// records its own (or fails, which [`Self::retire`]s it): a server
    /// restarted under the same key most likely advertises what it did, and
    /// forgetting it would hold its pairs' documents back again meanwhile.
    fn adopt(&self, handle: &Arc<ConnectionHandle>) {
        *self.current.entry(handle.key().clone()).or_default() = Arc::downgrade(handle);
    }

    /// Drop `connection`'s record; `true` when there was one.
    fn forget(&self, connection: &ConnectionKey) -> bool {
        // An emptied entry aggregates as none recorded, like a missing one.
        self.by_server
            .get_mut(connection.server())
            .is_some_and(|mut connections| connections.remove(connection).is_some())
    }

    /// Forget `handle`'s advertisement as it leaves the pool with no
    /// replacement: a connection that is gone prepares nothing, and its
    /// handshake, should it still finish, records nothing.
    fn retire(&self, handle: &ConnectionHandle) {
        // Held across the removal, as in `record_from`.
        let mut current = self.current.entry(handle.key().clone()).or_default();
        if current.strong_count() != 0
            && !std::ptr::eq(current.as_ptr(), std::ptr::from_ref(handle))
        {
            return;
        }
        *current = std::sync::Weak::new();
        let removed = self.forget(handle.key());
        drop(current);
        // As in `record`: an attempt asks a candidate through the host's own
        // connection, so one root's record going changes its hosts' answers
        // even while the server still advertises it through another — and
        // the next first record for that root compares against nothing.
        if removed {
            self.advance();
        }
    }

    /// [`Self::record`] for `handle`'s advertisement, unless another
    /// connection has taken its key since.
    fn record_from(&self, handle: &ConnectionHandle, advertised: bool) -> bool {
        // Held across the record: a replacement adopting the key meanwhile
        // waits, and records after.
        let current = self.current.get(handle.key());
        if current
            .as_ref()
            .is_some_and(|current| !std::ptr::eq(current.as_ptr(), std::ptr::from_ref(handle)))
        {
            return false;
        }
        self.record(handle.key(), advertised)
    }

    /// Whether a server's connections advertise the request: while any
    /// does; `None` with none recorded.
    fn aggregate(connections: &HashMap<ConnectionKey, bool>) -> Option<bool> {
        (!connections.is_empty()).then(|| connections.values().any(|advertised| *advertised))
    }

    /// Record `connection`'s advertisement; `true` when it changed what its
    /// server was recorded to advertise, or what that connection was: an
    /// attempt asks a candidate through the host's own connection, so one
    /// root's change can alter its answers while the server still
    /// advertises it through another. (A first record changes no candidate's
    /// selection: an unrecorded candidate is asked.)
    fn record(&self, connection: &ConnectionKey, advertised: bool) -> bool {
        let server_name = connection.server();
        // A handshake advertising the request: the server started somewhere,
        // and is tried again where it could not be — the answers given
        // without it (as is, or a later candidate's) are asked again.
        let retried =
            advertised && self.forget_start_failures(StartFailureScope::Server(server_name));
        let (server_changed, connection_changed) = {
            let mut connections = self.by_server.entry(server_name.to_string()).or_default();
            let previous = Self::aggregate(&connections);
            let was = connections.insert(connection.clone(), advertised);
            (
                previous.is_some_and(|previous| Self::aggregate(&connections) != Some(previous)),
                was.is_some_and(|was| was != advertised),
            )
        };
        let changed = server_changed || connection_changed;
        if changed || retried {
            self.advance();
        }
        changed
    }

    /// Forget the start failures of `scope`; `true` when any went. A
    /// clearing of `scope` either way: a failure of it an attempt saw
    /// before is not recorded (see [`StartFailures::cleared_all`]).
    fn forget_start_failures(&self, scope: StartFailureScope<'_>) -> bool {
        let mut failures = self.start_failures();
        match scope {
            StartFailureScope::All => failures.cleared_all += 1,
            StartFailureScope::Server(server_name) => {
                failures.cleared_servers[clearing_bucket(server_name)] += 1;
            }
            StartFailureScope::Host(host_uri) => {
                failures.cleared_hosts[clearing_bucket(host_uri.as_str())] += 1;
            }
        }
        let mut removed = false;
        failures.failed.retain(|(server, host)| {
            let goes = match scope {
                StartFailureScope::All => true,
                StartFailureScope::Server(server_name) => server == server_name,
                StartFailureScope::Host(host_uri) => host == host_uri,
            };
            removed |= goes;
            !goes
        });
        removed
    }

    /// Move the prepare epoch.
    fn advance(&self) {
        self.epoch.send_modify(|epoch| *epoch += 1);
    }

    fn get(&self, server_name: &str) -> Option<bool> {
        self.by_server
            .get(server_name)
            .and_then(|connections| Self::aggregate(&connections))
    }
}

impl LanguageServerPool {
    /// Whether this pool records prepare advertisements (experimental
    /// features on): the bridge's prepare layer exists exactly then.
    pub(crate) fn prepares(&self) -> bool {
        self.prepare_advertisements.is_some()
    }

    /// A pool recording prepare advertisements, as with experimental
    /// features on.
    #[cfg(test)]
    pub(crate) fn preparing() -> Self {
        Self {
            prepare_advertisements: Some(Arc::default()),
            ..Self::new()
        }
    }

    /// Record whether `handle`'s connection advertises
    /// `kakehashi/virtualDocument/prepare` (its handshake, or a
    /// `MethodNotFound` answer since), unless another connection has
    /// replaced it since: `true` when this changed what is recorded, which
    /// moves the prepare epoch.
    pub(crate) fn record_prepare_advertisement_from(
        &self,
        handle: &ConnectionHandle,
        advertised: bool,
    ) -> bool {
        self.prepare_advertisements
            .as_ref()
            .is_some_and(|advertisements| advertisements.record_from(handle, advertised))
    }

    /// [`Self::record_prepare_advertisement_from`] by the connection's key,
    /// whichever handle serves it: tests stand for a connection by its key.
    #[cfg(test)]
    pub(crate) fn record_prepare_advertisement(
        &self,
        connection: &ConnectionKey,
        advertised: bool,
    ) -> bool {
        self.prepare_advertisements
            .as_ref()
            .is_some_and(|advertisements| advertisements.record(connection, advertised))
    }

    /// Whether `server_name` advertises `kakehashi/virtualDocument/prepare`,
    /// as last recorded; `None` before anything was.
    pub(crate) fn prepare_advertisement(&self, server_name: &str) -> Option<bool> {
        self.prepare_advertisements
            .as_ref()
            .and_then(|advertisements| advertisements.get(server_name))
    }

    /// The prepare epoch: an answer to `kakehashi/virtualDocument/prepare`
    /// stands only under the epoch it was asked in. It moves whenever which
    /// candidate answers, or how, may have changed: a server's recorded
    /// advertisement, start failures cleared (but a host's closing, which
    /// takes its answers with it), and [`Self::advance_prepare_epoch`].
    pub(crate) fn prepare_epoch(&self) -> u64 {
        self.prepare_advertisements
            .as_ref()
            .map_or(0, |advertisements| *advertisements.epoch.borrow())
    }

    /// Watch the prepare epoch move: hosts whose documents were prepared, or
    /// sent as is, under the epoch before are synced again.
    pub(crate) fn subscribe_prepare_epoch(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.prepare_advertisements
            .as_ref()
            .map(|advertisements| advertisements.epoch.subscribe())
    }

    /// Move the prepare epoch for a change outside the pool: settings, or
    /// runtime settings pushed to servers, under which a peer may prepare
    /// differently.
    pub(crate) fn advance_prepare_epoch(&self) {
        if let Some(advertisements) = &self.prepare_advertisements {
            advertisements.advance();
        }
    }

    /// The clearings that could clear `server_name`'s start failure for
    /// `host_uri`, read by an attempt before it acquires that candidate
    /// (see [`Self::record_prepare_start_failure`]).
    pub(crate) fn prepare_start_failures_cleared(
        &self,
        server_name: &str,
        host_uri: &Url,
    ) -> StartFailureClearings {
        self.prepare_advertisements.as_ref().map_or_else(
            StartFailureClearings::default,
            |advertisements| {
                advertisements
                    .start_failures()
                    .clearings(server_name, host_uri)
            },
        )
    }

    /// Note that `server_name` could not be started for `host_uri`'s
    /// documents to prepare them — unless a clearing that could clear it
    /// came since `cleared` was read: the settings that failed to start it
    /// changed, it started since, or the host closed. `false` then: the
    /// failure says nothing current. A clearing of another server's or
    /// host's failures says nothing about this one.
    pub(crate) fn record_prepare_start_failure(
        &self,
        server_name: &str,
        host_uri: &Url,
        cleared: StartFailureClearings,
    ) -> bool {
        let Some(advertisements) = &self.prepare_advertisements else {
            return false;
        };
        let mut failures = advertisements.start_failures();
        if failures.clearings(server_name, host_uri) != cleared {
            return false;
        }
        failures
            .failed
            .insert((server_name.to_string(), host_uri.clone()));
        true
    }

    /// Whether `server_name` could not be started for `host_uri`'s
    /// documents (see [`Self::record_prepare_start_failure`]).
    pub(crate) fn prepare_start_failed(&self, server_name: &str, host_uri: &Url) -> bool {
        let Some(advertisements) = &self.prepare_advertisements else {
            return false;
        };
        let failures = advertisements.start_failures();
        !failures.failed.is_empty()
            && failures
                .failed
                .contains(&(server_name.to_string(), host_uri.clone()))
    }

    /// Forget the start failures recorded for `host_uri` (closed: its
    /// answers go with it), or for every host when `None` — the settings
    /// that failed to start them changed, and the answers given without
    /// them stand no more.
    pub(crate) fn forget_prepare_start_failures(&self, host_uri: Option<&Url>) {
        let Some(advertisements) = &self.prepare_advertisements else {
            return;
        };
        match host_uri {
            Some(host_uri) => {
                advertisements.forget_start_failures(StartFailureScope::Host(host_uri));
            }
            None => {
                if advertisements.forget_start_failures(StartFailureScope::All) {
                    advertisements.advance();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancel::CancelToken;
    use crate::lsp::bridge::actor::{OutboundMessage, RouteResult, spawn_reader_task};
    use crate::lsp::bridge::protocol::RegionOffset;
    use std::time::Duration;
    use test_helpers::*;

    // ============================================================
    // Pool Integration Tests
    // ============================================================
    // Unit tests for ConnectionHandle, ConnectionState, GlobalShutdownTimeout,
    // and OpenedVirtualDoc live in their respective submodules.
    // This file contains integration tests that exercise cross-module behavior.

    #[test]
    fn a_prepare_start_failure_holds_for_its_host_until_a_handshake_settings_or_close() {
        let pool = LanguageServerPool::preparing();
        let a = Url::parse("file:///a/doc.md").unwrap();
        let b = Url::parse("file:///b/doc.md").unwrap();
        pool.record_prepare_advertisement(&ConnectionKey::for_server("peer"), true);
        let epoch = pool.prepare_epoch();
        assert!(pool.record_prepare_start_failure(
            "peer",
            &b,
            pool.prepare_start_failures_cleared("peer", &b)
        ));
        assert!(pool.prepare_start_failed("peer", &b));
        assert!(!pool.prepare_start_failed("peer", &a));
        // Another root's healthy connection keeps its advertisement.
        assert_eq!(pool.prepare_advertisement("peer"), Some(true));
        assert_eq!(pool.prepare_epoch(), epoch);
        // A handshake advertising the request tries it again: the answers
        // given without it stand no more.
        pool.record_prepare_advertisement(&ConnectionKey::for_server("peer"), true);
        assert!(!pool.prepare_start_failed("peer", &b));
        assert_eq!(pool.prepare_epoch(), epoch + 1);
        assert!(pool.record_prepare_start_failure(
            "peer",
            &b,
            pool.prepare_start_failures_cleared("peer", &b)
        ));
        pool.forget_prepare_start_failures(Some(&a));
        assert!(pool.prepare_start_failed("peer", &b));
        pool.forget_prepare_start_failures(Some(&b));
        assert!(!pool.prepare_start_failed("peer", &b));
        // A closed host's answers go with it: nothing else moves.
        assert_eq!(pool.prepare_epoch(), epoch + 1);
        // A failure an attempt saw before failures were cleared is not
        // recorded after: the peer may have started since.
        let seen = pool.prepare_start_failures_cleared("peer", &b);
        pool.forget_prepare_start_failures(Some(&b));
        assert!(!pool.record_prepare_start_failure("peer", &b, seen));
        assert!(!pool.prepare_start_failed("peer", &b));
        // Nor one seen before its server started elsewhere.
        let seen = pool.prepare_start_failures_cleared("peer", &b);
        pool.record_prepare_advertisement(&ConnectionKey::for_server("peer"), true);
        assert!(!pool.record_prepare_start_failure("peer", &b, seen));
        let epoch = pool.prepare_epoch();
        // Another host closing, or another server starting, clears nothing
        // of it: still recorded, and the attempt passes the candidate over.
        // (Counted apart: their buckets differ.)
        assert_ne!(clearing_bucket("peer"), clearing_bucket("other"));
        assert_ne!(clearing_bucket(a.as_str()), clearing_bucket(b.as_str()));
        let seen = pool.prepare_start_failures_cleared("peer", &b);
        pool.forget_prepare_start_failures(Some(&a));
        pool.record_prepare_advertisement(&ConnectionKey::for_server("other"), true);
        assert!(pool.record_prepare_start_failure("peer", &b, seen));
        assert!(pool.prepare_start_failed("peer", &b));
        pool.forget_prepare_start_failures(Some(&b));
        assert_eq!(pool.prepare_epoch(), epoch);
        // A settings change does move the epoch.
        assert!(pool.record_prepare_start_failure(
            "peer",
            &b,
            pool.prepare_start_failures_cleared("peer", &b)
        ));
        let seen = pool.prepare_start_failures_cleared("peer", &a);
        pool.forget_prepare_start_failures(None);
        assert!(!pool.prepare_start_failed("peer", &b));
        assert_eq!(pool.prepare_epoch(), epoch + 1);
        // A settings change clears every pair's.
        assert!(!pool.record_prepare_start_failure("peer", &a, seen));
    }

    #[tokio::test]
    async fn a_replaced_connection_records_no_prepare_advertisement() {
        let pool = LanguageServerPool::preparing();
        let key = ConnectionKey::for_server("peer");
        let retired =
            test_helpers::create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.prepare_advertisements
            .as_ref()
            .unwrap()
            .adopt(&retired);
        let replacement =
            test_helpers::create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.prepare_advertisements
            .as_ref()
            .unwrap()
            .adopt(&replacement);
        assert!(!pool.record_prepare_advertisement_from(&replacement, true));
        assert_eq!(pool.prepare_advertisement("peer"), Some(true));
        // The retired connection's handshake, finishing late, changes nothing.
        assert!(!pool.record_prepare_advertisement_from(&retired, false));
        assert_eq!(pool.prepare_advertisement("peer"), Some(true));
    }

    #[tokio::test]
    async fn a_replacement_keeps_what_its_key_advertised_until_it_says_otherwise() {
        let pool = LanguageServerPool::preparing();
        let key = ConnectionKey::for_server("peer");
        let failed =
            test_helpers::create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.prepare_advertisements.as_ref().unwrap().adopt(&failed);
        pool.record_prepare_advertisement_from(&failed, true);
        assert_eq!(pool.prepare_advertisement("peer"), Some(true));
        let epoch = pool.prepare_epoch();

        // Replaced (say after a crash): what it advertised stands for the
        // replacement until its handshake says otherwise.
        let replacement =
            test_helpers::create_handle_with_key(ConnectionState::Initializing, key.clone()).await;
        pool.prepare_advertisements
            .as_ref()
            .unwrap()
            .adopt(&replacement);
        assert_eq!(pool.prepare_advertisement("peer"), Some(true));
        assert_eq!(pool.prepare_epoch(), epoch);
        // The same answer moves nothing.
        assert!(!pool.record_prepare_advertisement_from(&replacement, true));
        assert_eq!(pool.prepare_epoch(), epoch);
        // Its handshake failing: what it would advertise is unknown again.
        pool.prepare_advertisements
            .as_ref()
            .unwrap()
            .retire(&replacement);
        assert_eq!(pool.prepare_advertisement("peer"), None);
        assert!(pool.prepare_epoch() > epoch);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_replacement_whose_handshake_fails_forgets_what_its_key_advertised() {
        let pool = LanguageServerPool::preparing();
        pool.record_prepare_advertisement(&ConnectionKey::for_server("peer"), true);
        let epoch = pool.prepare_epoch();
        let config = BridgeServerConfig {
            cmd: Some(vec!["sh".into(), "-c".into(), "exit 1".into()]),
            ..Default::default()
        };
        assert!(
            pool.get_or_create_connection_wait_ready("peer", &config, None, Duration::from_secs(5))
                .await
                .is_err()
        );
        assert_eq!(pool.prepare_advertisement("peer"), None);
        assert!(pool.prepare_epoch() > epoch);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_replacement_whose_handshake_times_out_forgets_what_its_key_advertised() {
        let pool = LanguageServerPool::preparing();
        pool.record_prepare_advertisement(&ConnectionKey::for_server("peer"), true);
        let epoch = pool.prepare_epoch();
        // Reads the initialize request and never answers it.
        let config = BridgeServerConfig {
            cmd: Some(vec!["sh".into(), "-c".into(), "cat > /dev/null".into()]),
            ..Default::default()
        };
        let error = pool
            .get_or_create_connection_wait_ready("peer", &config, None, Duration::from_millis(300))
            .await
            .err()
            .expect("the handshake never completes");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
        assert_eq!(pool.prepare_advertisement("peer"), None);
        assert!(pool.prepare_epoch() > epoch);
    }

    #[tokio::test]
    async fn retiring_one_root_changes_its_hosts_answers() {
        let pool = LanguageServerPool::preparing();
        let advertisements = pool.prepare_advertisements.as_ref().unwrap();
        let a = test_helpers::create_handle_with_key(
            ConnectionState::Ready,
            ConnectionKey::new("peer", Some("file:///a".to_string())),
        )
        .await;
        let b = test_helpers::create_handle_with_key(
            ConnectionState::Ready,
            ConnectionKey::new("peer", Some("file:///b".to_string())),
        )
        .await;
        for handle in [&a, &b] {
            advertisements.adopt(handle);
            pool.record_prepare_advertisement_from(handle, true);
        }
        let epoch = pool.prepare_epoch();
        advertisements.retire(&a);
        // The server still advertises it through the other root, but the
        // retired root's hosts asked through its own connection.
        assert_eq!(pool.prepare_advertisement("peer"), Some(true));
        assert!(pool.prepare_epoch() > epoch);
    }

    #[tokio::test]
    async fn a_restarted_non_peer_moves_no_epoch() {
        let pool = LanguageServerPool::preparing();
        let key = ConnectionKey::for_server("lua_ls");
        let advertisements = pool.prepare_advertisements.as_ref().unwrap();
        let crashed =
            test_helpers::create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        advertisements.adopt(&crashed);
        pool.record_prepare_advertisement_from(&crashed, false);
        let epoch = pool.prepare_epoch();
        let replacement =
            test_helpers::create_handle_with_key(ConnectionState::Initializing, key.clone()).await;
        advertisements.adopt(&replacement);
        // Still known not to prepare while the replacement starts: its pairs
        // are not held back to find that out again.
        assert_eq!(pool.prepare_advertisement("lua_ls"), Some(false));
        assert!(!pool.record_prepare_advertisement_from(&replacement, false));
        assert_eq!(pool.prepare_epoch(), epoch);
    }

    #[tokio::test]
    async fn a_retired_connection_stops_advertising_prepare() {
        let pool = LanguageServerPool::preparing();
        let a = ConnectionKey::new("peer", Some("file:///a".to_string()));
        let b = ConnectionKey::new("peer", Some("file:///b".to_string()));
        let handle_a =
            test_helpers::create_handle_with_key(ConnectionState::Ready, a.clone()).await;
        let handle_b =
            test_helpers::create_handle_with_key(ConnectionState::Ready, b.clone()).await;
        pool.prepare_advertisements
            .as_ref()
            .unwrap()
            .adopt(&handle_a);
        pool.prepare_advertisements
            .as_ref()
            .unwrap()
            .adopt(&handle_b);
        pool.insert_connection(Arc::clone(&handle_a)).await;
        pool.insert_connection(Arc::clone(&handle_b)).await;
        pool.record_prepare_advertisement_from(&handle_a, true);
        pool.record_prepare_advertisement_from(&handle_b, false);
        assert_eq!(pool.prepare_advertisement("peer"), Some(true));
        let epoch = pool.prepare_epoch();

        // Root `a` leaves the workspace: its connection goes, unreplaced.
        let retired = {
            let mut connections = pool.connections.lock().await;
            pool.retire_invalidated_connections(&mut connections, vec![a.clone()])
                .await
        };
        assert_eq!(retired.len(), 1);
        assert_eq!(
            pool.prepare_advertisement("peer"),
            Some(false),
            "only the remaining connection's advertisement counts"
        );
        assert!(pool.prepare_epoch() > epoch);
        // Its handshake, finishing late, records nothing.
        assert!(!pool.record_prepare_advertisement_from(&handle_a, true));
        assert_eq!(pool.prepare_advertisement("peer"), Some(false));
    }

    #[test]
    fn a_server_advertises_prepare_while_any_of_its_connections_does() {
        let pool = LanguageServerPool::preparing();
        let a = ConnectionKey::new("peer", Some("file:///a".to_string()));
        let b = ConnectionKey::new("peer", Some("file:///b".to_string()));
        pool.record_prepare_advertisement(&a, true);
        let epoch = pool.prepare_epoch();
        // One root's connection withdrawing it (a `MethodNotFound`) leaves
        // the other's preparing.
        pool.record_prepare_advertisement(&b, false);
        assert_eq!(pool.prepare_advertisement("peer"), Some(true));
        assert_eq!(
            pool.prepare_epoch(),
            epoch,
            "a connection's first record changes nothing"
        );
        // That connection regaining it changes its own answers, though the
        // server advertised it all along.
        assert!(pool.record_prepare_advertisement(&b, true));
        assert_eq!(pool.prepare_epoch(), epoch + 1);
        pool.record_prepare_advertisement(&b, false);
        // Withdrawn by every connection: the server is passed over.
        assert!(pool.record_prepare_advertisement(&a, false));
        assert_eq!(pool.prepare_advertisement("peer"), Some(false));
    }

    #[tokio::test]
    async fn a_prepare_epoch_move_is_seen_by_its_watchers() {
        let pool = LanguageServerPool::preparing();
        let mut epochs = pool.subscribe_prepare_epoch().unwrap();
        // A first handshake that advertises: nothing was sent as is for it.
        pool.record_prepare_advertisement(&ConnectionKey::for_server("tsudoi"), true);
        assert!(!epochs.has_changed().unwrap());
        // Runtime settings pushed to servers.
        pool.advance_prepare_epoch();
        assert!(epochs.has_changed().unwrap());
        assert_eq!(*epochs.borrow_and_update(), pool.prepare_epoch());
    }

    /// A client `window/workDoneProgress/cancel` for a bridge-minted token is
    /// routed to the owning downstream with its ORIGINAL token restored.
    #[tokio::test]
    async fn forward_work_done_cancel_routes_to_owning_downstream() {
        use tower_lsp_server::ls_types::NumberOrString;

        let pool = LanguageServerPool::new();
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<OutboundMessage>(8);

        let conn = pool.progress_registry.new_connection_id();
        let downstream_token = NumberOrString::Number(1);
        let (upstream_token, _) =
            pool.progress_registry
                .register(conn, downstream_token.clone(), writer_tx);

        pool.forward_work_done_cancel(upstream_token).await;

        let sent = writer_rx
            .try_recv()
            .expect("cancel should be sent downstream");
        let OutboundMessage::Untracked(val) = sent else {
            panic!("Expected Untracked");
        };
        assert_eq!(val["method"], "window/workDoneProgress/cancel");
        // Original downstream token is restored (not the upstream one).
        assert_eq!(val["params"]["token"], serde_json::json!(1));
    }

    /// Cancelling an unknown token is a best-effort no-op (no panic, no send).
    #[tokio::test]
    async fn forward_work_done_cancel_unknown_token_is_noop() {
        use tower_lsp_server::ls_types::NumberOrString;

        let pool = LanguageServerPool::new();
        pool.forward_work_done_cancel(NumberOrString::String("nope".to_string()))
            .await;
        // Reaching here without panic is the assertion.
    }

    /// Test that LanguageServerPool starts with no connections.
    /// Connections (and their states) are created lazily on first request.
    #[tokio::test]
    async fn pool_starts_with_no_connections() {
        let pool = LanguageServerPool::new();

        // Verify initial state: no connections exist
        let connections = pool.connections.lock().await;
        assert!(
            connections.is_empty(),
            "Connections map should exist and be empty initially"
        );
        assert!(
            !connections.contains_key(&ConnectionKey::for_server("test")),
            "Connection should not exist before connection attempt"
        );
    }

    /// Per-root pooling (#382): documents under different marker roots resolve
    /// to distinct connection keys (→ separate downstream processes), while a
    /// document with no marker root resolves to the shared client-root fallback.
    #[test]
    fn connection_key_distinguishes_marker_roots() {
        let tmp = tempfile::tempdir().unwrap();
        // Two sibling projects, each its own `.git` marker root.
        let proj_a = tmp.path().join("a");
        let proj_b = tmp.path().join("b");
        std::fs::create_dir_all(proj_a.join("src")).unwrap();
        std::fs::create_dir_all(proj_b.join("src")).unwrap();
        std::fs::create_dir(proj_a.join(".git")).unwrap();
        std::fs::create_dir(proj_b.join(".git")).unwrap();
        let doc_a = Url::from_file_path(proj_a.join("src/main.py")).unwrap();
        let doc_b = Url::from_file_path(proj_b.join("src/main.py")).unwrap();

        let pool = LanguageServerPool::new();
        let config = devnull_config(); // workspace_markers: None → default [".git"]

        let key_a = pool.connection_key("pyright", &config, Some(&doc_a));
        let key_b = pool.connection_key("pyright", &config, Some(&doc_b));

        assert_ne!(
            key_a, key_b,
            "documents under different .git roots must get distinct connection keys"
        );
        // Same server name, same root → same key (e.g. a sibling file in proj A).
        let doc_a2 = Url::from_file_path(proj_a.join("src/other.py")).unwrap();
        assert_eq!(
            key_a,
            pool.connection_key("pyright", &config, Some(&doc_a2)),
            "documents sharing a marker root must share one connection key"
        );
        // Different server name under the same root → distinct connection.
        assert_ne!(
            key_a,
            pool.connection_key("ruff", &config, Some(&doc_a)),
            "different servers never share a connection"
        );
    }

    /// A document with no marker root (and the no-document case) resolves to the
    /// client-root fallback key, shared across all such documents — preserving
    /// the pre-#382 single-process behavior for non-monorepo layouts. (Distinct
    /// from the #391 `ConnectionKey::shared` instance key.)
    #[test]
    fn connection_key_falls_back_to_client_root_without_marker() {
        let tmp = tempfile::tempdir().unwrap();
        // No `.git` anywhere up the tree from these orphan files.
        let orphan_1 = Url::from_file_path(tmp.path().join("one.py")).unwrap();
        let orphan_2 = Url::from_file_path(tmp.path().join("nested/two.py")).unwrap();

        let pool = LanguageServerPool::new();
        let config = devnull_config();

        let fallback = pool.connection_key("pyright", &config, Some(&orphan_1));
        assert_eq!(
            fallback,
            pool.connection_key("pyright", &config, Some(&orphan_2)),
            "marker-less documents must share the fallback connection"
        );
        assert_eq!(
            fallback,
            pool.connection_key("pyright", &config, None),
            "the no-document case must resolve to the same fallback key"
        );
    }

    /// Build `ServerCapabilities` that advertise the workspaceFolders +
    /// changeNotifications support the shared-instance opt-in (#391) requires.
    fn capable_workspace_folders_caps() -> tower_lsp_server::ls_types::ServerCapabilities {
        use tower_lsp_server::ls_types::{
            OneOf, ServerCapabilities, WorkspaceFoldersServerCapabilities,
            WorkspaceServerCapabilities,
        };
        ServerCapabilities {
            workspace: Some(WorkspaceServerCapabilities {
                workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                    supported: Some(true),
                    change_notifications: Some(OneOf::Left(true)),
                }),
                file_operations: None,
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn workspace_folder_change_updates_primary_root_for_future_spawns() {
        let pool = LanguageServerPool::new();
        let folder = |uri: &str| tower_lsp_server::ls_types::WorkspaceFolder {
            uri: uri.parse().unwrap(),
            name: uri.to_string(),
        };
        let original = folder("file:///original");
        let replacement = folder("file:///replacement");
        pool.seed_client_workspace(Some(original.uri.to_string()), Some(vec![original.clone()]));

        pool.apply_workspace_folder_change(vec![replacement.clone()], &[original])
            .await;

        let client = pool.client_workspace();
        assert_eq!(client.root.as_deref(), Some("file:///replacement"));
        assert_eq!(client.folders, Some(vec![replacement]));
    }

    /// Concurrent folder changes must leave the forwarded root naming the
    /// first folder of the set they converged on (#955), even without the
    /// settings-reload lock the production handler serializes them under.
    /// Each change replaces the whole set with its own single folder, so
    /// whichever lands last owns both the set and the root; a root published
    /// apart from the set can be overwritten by an earlier change's stale read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_workspace_folder_changes_keep_root_on_the_converged_set() {
        const WRITERS: usize = 8;
        const ROUNDS: usize = 500;
        let folders: Vec<_> = (0..WRITERS)
            .map(|i| tower_lsp_server::ls_types::WorkspaceFolder {
                uri: format!("file:///folder-{i}").parse().unwrap(),
                name: format!("folder-{i}"),
            })
            .collect();
        let pool = Arc::new(LanguageServerPool::new());
        pool.seed_client_workspace(
            Some(folders[0].uri.to_string()),
            Some(vec![folders[0].clone()]),
        );

        for round in 0..ROUNDS {
            let barrier = Arc::new(tokio::sync::Barrier::new(WRITERS));
            let tasks: Vec<_> = (0..WRITERS)
                .map(|i| {
                    let pool = Arc::clone(&pool);
                    let barrier = Arc::clone(&barrier);
                    let added = folders[i].clone();
                    let removed: Vec<_> = folders
                        .iter()
                        .filter(|folder| folder.uri != added.uri)
                        .cloned()
                        .collect();
                    tokio::spawn(async move {
                        barrier.wait().await;
                        pool.apply_workspace_folder_change(vec![added], &removed)
                            .await;
                    })
                })
                .collect();
            for task in tasks {
                task.await.unwrap();
            }

            let client = pool.client_workspace();
            let first = client
                .folders
                .and_then(|set| set.first().map(|folder| folder.uri.to_string()));
            assert_eq!(
                client.root, first,
                "round {round}: the root must name the first folder of the converged set"
            );
        }
    }

    #[tokio::test]
    async fn workspace_folder_change_forwards_to_capable_and_recycles_incapable_fallback() {
        let pool = LanguageServerPool::new();
        let capable =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("capable"))
                .await;
        capable.set_server_capabilities(capable_workspace_folders_caps());
        let incapable = create_handle_with_key(
            ConnectionState::Ready,
            ConnectionKey::for_server("incapable"),
        )
        .await;
        incapable.set_server_capabilities(Default::default());
        pool.insert_connection(Arc::clone(&capable)).await;
        pool.insert_connection(Arc::clone(&incapable)).await;
        let added = tower_lsp_server::ls_types::WorkspaceFolder {
            uri: "file:///added".parse().unwrap(),
            name: "added".to_string(),
        };

        pool.apply_workspace_folder_change(vec![added.clone()], &[])
            .await;

        assert_eq!(capable.workspace_folders().snapshot(), Some(vec![added]));
        assert!(
            !pool.connections.lock().await.contains_key(incapable.key()),
            "an incapable fallback must respawn with the current workspace snapshot"
        );
    }

    /// A fallback whose server registered `didChangeWorkspaceFolders`
    /// dynamically (Pyright-style) takes the notification like a statically
    /// capable one: recycling it would restart the server, re-index, and drop
    /// its open documents on every upstream folder change (#968).
    #[tokio::test]
    async fn workspace_folder_change_forwards_to_dynamically_registered_fallback() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("dynamic");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        handle.set_server_capabilities(Default::default());
        register_folder_changes(&handle);
        pool.insert_connection(Arc::clone(&handle)).await;
        let added = tower_lsp_server::ls_types::WorkspaceFolder {
            uri: "file:///added".parse().unwrap(),
            name: "added".to_string(),
        };

        pool.apply_workspace_folder_change(vec![added.clone()], &[])
            .await;

        assert!(
            pool.connections.lock().await.contains_key(&key),
            "a dynamically registered server must be told, not restarted"
        );
        assert_eq!(handle.workspace_folders().snapshot(), Some(vec![added]));
        assert!(pool.pending_reopen.claim(&key).is_none());
    }

    /// The dynamic capability is read live, not latched: a server that
    /// unregisters the notification is no longer sent it. Nothing reacts to
    /// the unregistration itself — the next upstream folder change finds the
    /// connection incapable and recycles it like any other, so the respawn
    /// handshakes with the current folders (#968).
    #[tokio::test]
    async fn workspace_folder_change_recycles_a_fallback_that_unregistered() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("dynamic");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        handle.set_server_capabilities(Default::default());
        register_folder_changes(&handle);
        handle.dynamic_capabilities().unregister(vec![
            tower_lsp_server::ls_types::Unregistration {
                id: "folders".to_string(),
                method: "workspace/didChangeWorkspaceFolders".to_string(),
            },
        ]);
        pool.insert_connection(handle).await;

        pool.apply_workspace_folder_change(
            vec![tower_lsp_server::ls_types::WorkspaceFolder {
                uri: "file:///added".parse().unwrap(),
                name: "added".to_string(),
            }],
            &[],
        )
        .await;

        assert!(!pool.connections.lock().await.contains_key(&key));
        assert!(pool.pending_reopen.claim(&key).is_some());
    }

    #[tokio::test]
    async fn workspace_folder_change_recycles_initializing_connection() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("initializing");
        let handle = create_handle_with_key(ConnectionState::Initializing, key.clone()).await;
        pool.insert_connection(handle).await;
        let added = tower_lsp_server::ls_types::WorkspaceFolder {
            uri: "file:///added".parse().unwrap(),
            name: "added".to_string(),
        };

        pool.apply_workspace_folder_change(vec![added], &[]).await;

        assert!(
            !pool.connections.lock().await.contains_key(&key),
            "a handshake seeded from the old snapshot must not remain reusable"
        );
    }

    #[tokio::test]
    async fn workspace_folder_change_arms_every_recycled_connection_for_reopen() {
        // Dropping the connection is only half the repair: its replacement
        // starts with nothing open, and only an armed key gets a re-open
        // dispatched when that replacement goes Ready. Arming unconditionally
        // is what the settings-reload purge does, and for the same reason — a
        // connection recycled mid-handshake holds no documents to report, yet
        // its replacement still has to be brought up to date.
        let pool = LanguageServerPool::new();
        let capable_key = ConnectionKey::for_server("capable");
        let incapable_key = ConnectionKey::for_server("incapable");
        let initializing_key = ConnectionKey::for_server("initializing");
        let capable = create_handle_with_key(ConnectionState::Ready, capable_key.clone()).await;
        capable.set_server_capabilities(capable_workspace_folders_caps());
        let incapable = create_handle_with_key(ConnectionState::Ready, incapable_key.clone()).await;
        incapable.set_server_capabilities(Default::default());
        let initializing =
            create_handle_with_key(ConnectionState::Initializing, initializing_key.clone()).await;
        pool.insert_connection(capable).await;
        pool.insert_connection(incapable).await;
        pool.insert_connection(initializing).await;
        let added = tower_lsp_server::ls_types::WorkspaceFolder {
            uri: "file:///added".parse().unwrap(),
            name: "added".to_string(),
        };

        pool.apply_workspace_folder_change(vec![added], &[]).await;

        assert!(
            pool.pending_reopen.claim(&incapable_key).is_some(),
            "a fallback recycled for lacking the capability owes a re-open"
        );
        assert!(
            pool.pending_reopen.claim(&initializing_key).is_some(),
            "a connection recycled mid-handshake owes one even though it held nothing"
        );
        assert!(
            pool.pending_reopen.claim(&capable_key).is_none(),
            "a connection that took the notification keeps its documents open"
        );
    }

    /// An event naming neither an addition nor a removal describes no change:
    /// nothing about the client's workspace moved. Recycling a
    /// folder-change-incapable fallback anyway — which the capability check
    /// below does unconditionally, without looking at the event it is
    /// reacting to — costs a respawn and a re-open storm for a notification
    /// that said nothing.
    #[tokio::test]
    async fn workspace_folder_change_skips_recycling_for_an_empty_event() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("fallback");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        // No capabilities set: an incapable fallback, the shape the recycle
        // branch claims for a real (non-empty) event.
        handle.set_server_capabilities(Default::default());
        pool.insert_connection(Arc::clone(&handle)).await;
        let original = tower_lsp_server::ls_types::WorkspaceFolder {
            uri: "file:///original".parse().unwrap(),
            name: "original".to_string(),
        };
        pool.seed_client_workspace(Some(original.uri.to_string()), Some(vec![original.clone()]));

        pool.apply_workspace_folder_change(Vec::new(), &[]).await;

        assert!(
            pool.connections.lock().await.contains_key(&key),
            "an event that names no folder must not recycle an incapable fallback"
        );
        assert!(
            pool.pending_reopen.claim(&key).is_none(),
            "and must not arm it for a re-open it never earned"
        );
        assert_eq!(
            pool.client_workspace(),
            super::super::ClientWorkspaceSnapshot {
                root: Some("file:///original".to_string()),
                folders: Some(vec![original]),
            },
            "and must not touch the client workspace snapshot"
        );
    }

    #[tokio::test]
    async fn workspace_folder_change_does_not_touch_marker_owned_connection() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::new("marker", Some("file:///marker".to_string()));
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        handle.set_server_capabilities(capable_workspace_folders_caps());
        pool.insert_connection(Arc::clone(&handle)).await;

        pool.apply_workspace_folder_change(
            vec![tower_lsp_server::ls_types::WorkspaceFolder {
                uri: "file:///client".parse().unwrap(),
                name: "client".to_string(),
            }],
            &[],
        )
        .await;

        assert!(pool.connections.lock().await.contains_key(&key));
        assert_eq!(handle.workspace_folders().snapshot(), None);
    }

    fn register_folder_changes(handle: &ConnectionHandle) {
        handle
            .dynamic_capabilities()
            .register(vec![tower_lsp_server::ls_types::Registration {
                id: "folders".to_string(),
                method: "workspace/didChangeWorkspaceFolders".to_string(),
                register_options: None,
            }]);
    }

    /// Roots diverted to per-root processes while the shared instance looked
    /// incapable — deterministic in the window between `initialized` and a
    /// dynamic registration — are consolidated once it registers (#968):
    /// their connections are retired through the ordinary invalidate path
    /// instead of a redundant process serving them for the rest of the
    /// session.
    #[tokio::test]
    async fn consolidating_a_capable_shared_instance_retires_its_diverted_roots() {
        let pool = LanguageServerPool::new();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("srv")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        let diverted_key = ConnectionKey::new("srv", Some("file:///repo/b".to_string()));
        let diverted = create_handle_with_key(ConnectionState::Ready, diverted_key.clone()).await;
        let fallback_key = ConnectionKey::for_server("srv");
        let fallback = create_handle_with_key(ConnectionState::Ready, fallback_key.clone()).await;
        let other_key = ConnectionKey::new("other", Some("file:///repo/b".to_string()));
        let other = create_handle_with_key(ConnectionState::Ready, other_key.clone()).await;
        for handle in [&shared, &diverted, &fallback, &other] {
            pool.insert_connection(Arc::clone(handle)).await;
        }

        pool.consolidate_shared_instance("srv").await;

        let connections = pool.connections.lock().await;
        assert!(
            !connections.contains_key(&diverted_key),
            "a diverted root must be retired once the shared instance can take it"
        );
        assert!(connections.contains_key(shared.key()));
        assert!(
            connections.contains_key(&fallback_key),
            "only marker roots are diverts; a client-root connection is not one"
        );
        assert!(
            connections.contains_key(&other_key),
            "another server's per-root connection is not this shared instance's"
        );
        drop(connections);
        assert!(
            pool.pending_reopen.claim(&diverted_key).is_some(),
            "the retirement goes through the shared invalidate path"
        );
    }

    /// The documents a retired divert held route to the shared key now, but
    /// nothing would open them there until each is touched again — so the
    /// consolidation asks for the same derive-from-open-documents repair a
    /// respawn gets, against the live shared connection.
    #[tokio::test]
    async fn consolidating_reopens_the_moved_documents_on_the_shared_instance() {
        let pool = LanguageServerPool::new();
        let mut upstream_requests = pool.take_upstream_request_rx().expect("receiver");
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("srv")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        let diverted_key = ConnectionKey::new("srv", Some("file:///repo/b".to_string()));
        pool.insert_connection(Arc::clone(&shared)).await;
        pool.insert_connection(create_handle_with_key(ConnectionState::Ready, diverted_key).await)
            .await;

        pool.consolidate_shared_instance("srv").await;

        match upstream_requests.try_recv() {
            Ok(UpstreamRequest::ReopenDocuments { key, .. }) => {
                assert_eq!(&key, shared.key(), "re-opened on the shared instance");
            }
            _ => panic!("expected a re-open of the shared instance"),
        }
        assert!(
            upstream_requests.try_recv().is_err(),
            "one request covers both"
        );
    }

    /// A shared instance still handshaking cannot take a sweep yet. When its
    /// handshake claims the debt consolidation armed (the usual order), the
    /// handshake's own re-open settles both host and injected documents.
    #[tokio::test]
    async fn consolidating_leaves_an_initializing_shared_instances_reopen_to_its_handshake() {
        let pool = Arc::new(LanguageServerPool::new());
        let mut upstream_requests = pool.take_upstream_request_rx().expect("receiver");
        let shared =
            create_handle_with_key(ConnectionState::Initializing, ConnectionKey::shared("srv"))
                .await;
        register_folder_changes(&shared);
        let diverted_key = ConnectionKey::new("srv", Some("file:///repo/b".to_string()));
        pool.insert_connection(Arc::clone(&shared)).await;
        pool.insert_connection(create_handle_with_key(ConnectionState::Ready, diverted_key).await)
            .await;
        let (handshake_pool, handshake) = (Arc::clone(&pool), Arc::clone(&shared));
        let handshake = tokio::spawn(async move {
            // The handshake claims just before flipping Ready.
            loop {
                if handshake_pool
                    .pending_reopen
                    .claim(handshake.key())
                    .is_some()
                {
                    handshake.set_state(ConnectionState::Ready);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        tokio::time::timeout(
            Duration::from_secs(5),
            pool.consolidate_shared_instance("srv"),
        )
        .await
        .expect("consolidation finishes once the handshake turns Ready");
        handshake.await.unwrap();

        assert!(upstream_requests.try_recv().is_err());
    }

    /// The other order: the handshake claimed (finding nothing) before
    /// consolidation armed, then turned Ready. Nobody would claim the debt,
    /// so consolidation waits for Ready and runs the re-open itself.
    #[tokio::test]
    async fn consolidating_claims_the_reopen_when_the_handshake_claimed_first() {
        let pool = LanguageServerPool::new();
        let mut upstream_requests = pool.take_upstream_request_rx().expect("receiver");
        let shared =
            create_handle_with_key(ConnectionState::Initializing, ConnectionKey::shared("srv"))
                .await;
        register_folder_changes(&shared);
        let diverted_key = ConnectionKey::new("srv", Some("file:///repo/b".to_string()));
        pool.insert_connection(Arc::clone(&shared)).await;
        pool.insert_connection(create_handle_with_key(ConnectionState::Ready, diverted_key).await)
            .await;
        assert!(pool.pending_reopen.claim(shared.key()).is_none());
        let flip = Arc::clone(&shared);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            flip.set_state(ConnectionState::Ready);
        });

        tokio::time::timeout(
            Duration::from_secs(5),
            pool.consolidate_shared_instance("srv"),
        )
        .await
        .expect("consolidation finishes once the shared instance is Ready");

        match upstream_requests.try_recv() {
            Ok(UpstreamRequest::ReopenDocuments { key, .. }) => {
                assert_eq!(&key, shared.key());
            }
            _ => panic!("the stranded debt must be claimed and re-opened"),
        }
    }

    /// Nothing was retired, so nothing moved: no repair is asked for.
    #[tokio::test]
    async fn consolidating_without_diverts_reopens_nothing() {
        let pool = LanguageServerPool::new();
        let mut upstream_requests = pool.take_upstream_request_rx().expect("receiver");
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("srv")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        pool.insert_connection(shared).await;

        pool.consolidate_shared_instance("srv").await;

        assert!(upstream_requests.try_recv().is_err());
    }

    /// Only diverts are consolidated: a per-root connection launched without
    /// the preference is per-root by configuration (a reload flip can leave
    /// one beside a shared key launched under the old config), and a shared
    /// handle that has failed cannot take anyone's roots.
    #[tokio::test]
    async fn consolidating_keeps_per_root_instances_that_are_not_diverts() {
        let pool = LanguageServerPool::new();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("srv")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        let configured_key = ConnectionKey::new("srv", Some("file:///repo/b".to_string()));
        let configured =
            create_handle_with_key(ConnectionState::Ready, configured_key.clone()).await;
        configured.record_launch_config(&devnull_config());
        pool.insert_connection(Arc::clone(&shared)).await;
        pool.insert_connection(configured).await;

        pool.consolidate_shared_instance("srv").await;
        assert!(pool.connections.lock().await.contains_key(&configured_key));

        let diverted_key = ConnectionKey::new("srv", Some("file:///repo/c".to_string()));
        let diverted = create_handle_with_key(ConnectionState::Ready, diverted_key.clone()).await;
        diverted.record_launch_config(&shared_config());
        pool.insert_connection(diverted).await;
        shared.set_state(ConnectionState::Failed);

        pool.consolidate_shared_instance("srv").await;
        assert!(
            pool.connections.lock().await.contains_key(&diverted_key),
            "a failed shared handle retires nothing"
        );
    }

    /// `initialized` is sent before the handshake flips the state to Ready, so
    /// a server that registers from its `initialized` handler is heard while
    /// the shared handle is still Initializing — consolidation must act then.
    #[tokio::test]
    async fn consolidating_acts_on_a_shared_instance_still_finishing_its_handshake() {
        let pool = LanguageServerPool::new();
        let shared =
            create_handle_with_key(ConnectionState::Initializing, ConnectionKey::shared("srv"))
                .await;
        register_folder_changes(&shared);
        let diverted_key = ConnectionKey::new("srv", Some("file:///repo/b".to_string()));
        pool.insert_connection(shared).await;
        pool.insert_connection(
            create_handle_with_key(ConnectionState::Ready, diverted_key.clone()).await,
        )
        .await;

        // Retirement happens before consolidation waits out the handshake.
        let consolidation = pool.consolidate_shared_instance("srv");
        let _ = tokio::time::timeout(Duration::from_millis(200), consolidation).await;

        assert!(!pool.connections.lock().await.contains_key(&diverted_key));
    }

    /// A rootless routing answer (`workspaceFolders: []`) puts a server that
    /// did not opt in on the shared key too; its registration must not retire
    /// that server's per-root connections, which are its configuration.
    #[tokio::test]
    async fn consolidating_ignores_a_rootless_shared_key_of_a_server_that_did_not_opt_in() {
        let pool = LanguageServerPool::new();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("srv")).await;
        shared.record_launch_config(&devnull_config());
        register_folder_changes(&shared);
        let per_root_key = ConnectionKey::new("srv", Some("file:///repo/b".to_string()));
        pool.insert_connection(shared).await;
        pool.insert_connection(
            create_handle_with_key(ConnectionState::Ready, per_root_key.clone()).await,
        )
        .await;

        pool.consolidate_shared_instance("srv").await;

        assert!(pool.connections.lock().await.contains_key(&per_root_key));
    }

    #[tokio::test]
    async fn consolidating_drops_the_diverted_roots_pull_lineage() {
        let pool = LanguageServerPool::new();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("srv")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        let diverted_key = ConnectionKey::new("srv", Some("file:///repo/b".to_string()));
        let diverted = create_handle_with_key(ConnectionState::Ready, diverted_key.clone()).await;
        pool.insert_connection(shared).await;
        pool.insert_connection(diverted).await;
        pool.diagnostic_pull_baselines.insert(
            (diverted_key.clone(), "file:///repo/b/doc.md".to_string()),
            DiagnosticPullBaseline {
                result_id: "r1".to_string(),
                diagnostics: Arc::new(Vec::new()),
                request_sequence: 1,
            },
        );

        pool.consolidate_shared_instance("srv").await;

        assert!(
            !pool
                .diagnostic_pull_baselines
                .contains_key(&(diverted_key, "file:///repo/b/doc.md".to_string())),
            "a retired divert's resultId must not seed a later process under its key"
        );
    }

    /// A consolidation request that finds the shared instance incapable — its
    /// registration withdrawn again, or the connection replaced by one that
    /// never registered — retires nothing: those roots still need their own
    /// processes.
    #[tokio::test]
    async fn consolidating_an_incapable_shared_instance_keeps_diverted_roots() {
        let pool = LanguageServerPool::new();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("srv")).await;
        shared.set_server_capabilities(Default::default());
        let diverted_key = ConnectionKey::new("srv", Some("file:///repo/b".to_string()));
        let diverted = create_handle_with_key(ConnectionState::Ready, diverted_key.clone()).await;
        pool.insert_connection(Arc::clone(&shared)).await;
        pool.insert_connection(diverted).await;

        pool.consolidate_shared_instance("srv").await;

        assert!(pool.connections.lock().await.contains_key(&diverted_key));
    }

    #[tokio::test]
    async fn workspace_folder_change_does_not_touch_shared_marker_folders() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::shared("shared");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        handle.set_server_capabilities(capable_workspace_folders_caps());
        let marker = tower_lsp_server::ls_types::WorkspaceFolder {
            uri: "file:///repo/pkg".parse().unwrap(),
            name: "pkg".to_string(),
        };
        handle
            .workspace_folders()
            .replace(Some(vec![marker.clone()]));
        pool.insert_connection(Arc::clone(&handle)).await;

        pool.apply_workspace_folder_change(
            vec![tower_lsp_server::ls_types::WorkspaceFolder {
                uri: "file:///other".parse().unwrap(),
                name: "other".to_string(),
            }],
            &[tower_lsp_server::ls_types::WorkspaceFolder {
                uri: "file:///repo".parse().unwrap(),
                name: "repo".to_string(),
            }],
        )
        .await;

        assert!(pool.connections.lock().await.contains_key(&key));
        assert_eq!(handle.workspace_folders().snapshot(), Some(vec![marker]));
    }

    /// Capabilities of a server that accepts initialize-supplied workspace
    /// folders but ignores later change notifications — the middle tier of
    /// the incapable-shared served-root proof.
    fn supported_folders_without_change_notifications()
    -> tower_lsp_server::ls_types::ServerCapabilities {
        tower_lsp_server::ls_types::ServerCapabilities {
            workspace: Some(tower_lsp_server::ls_types::WorkspaceServerCapabilities {
                workspace_folders: Some(
                    tower_lsp_server::ls_types::WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: None,
                    },
                ),
                file_operations: None,
            }),
            ..Default::default()
        }
    }

    fn shared_config() -> crate::config::settings::BridgeServerConfig {
        crate::config::settings::BridgeServerConfig {
            prefer_shared_instance: Some(true),
            force_start: None,
            settings: None,
            ..devnull_config()
        }
    }

    /// A doc under a `.git` marker root, so the per-root key is a concrete
    /// Marker (not the client-root fallback).
    fn marker_rooted_doc() -> (tempfile::TempDir, Url) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        let doc = Url::from_file_path(tmp.path().join("src/main.lua")).unwrap();
        (tmp, doc)
    }

    /// `preferSharedInstance` routes every document to the one shared-instance
    /// key while no shared connection exists yet (#391) — the optimistic path
    /// before any capability is known.
    #[tokio::test]
    async fn resolve_acquire_routes_opt_in_server_to_shared_key() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&doc)).await;
        assert_eq!(key, ConnectionKey::shared("lua"));
        assert!(key.is_shared());

        // A non-opt-in server keeps its per-root key under the same conditions.
        let (_marker, per_root) = pool
            .resolve_acquire("lua", &devnull_config(), Some(&doc))
            .await;
        assert!(!per_root.is_shared());
    }

    /// A marker-less document (no `.git`, a non-file URI like an editor's
    /// `untitled:` scratch document, or no document hint at all) joins the
    /// shared instance rather than forking a client-root fallback process.
    ///
    /// It brings no MARKER root — admission needs none (the client workspace
    /// is announced on its behalf on capable connections). The fallback
    /// process this used to fork split session-wide downstream state (a
    /// server whose completion reads every open document never saw the
    /// documents living on the other connection) and paid a whole extra
    /// server process for the privilege.
    #[tokio::test]
    async fn resolve_acquire_routes_marker_less_docs_to_shared_key() {
        let tmp = tempfile::tempdir().unwrap();
        // No `.git` up the tree from this orphan file.
        let orphan = Url::from_file_path(tmp.path().join("scratch.lua")).unwrap();
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let (marker, key) = pool.resolve_acquire("lua", &config, Some(&orphan)).await;
        assert!(marker.is_none());
        assert_eq!(
            key,
            ConnectionKey::shared("lua"),
            "a marker-less document must join the shared instance, not fork a fallback"
        );

        // A non-file URI — the reported scenario: a cmdline-completion plugin's
        // `untitled://cmdline` scratch document — cannot even start the marker
        // walk, and must join all the same.
        let cmdline = Url::parse("untitled://cmdline").unwrap();
        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&cmdline)).await;
        assert_eq!(key, ConnectionKey::shared("lua"));

        // The no-document case joins the same way.
        let (_marker, no_doc_key) = pool.resolve_acquire("lua", &config, None).await;
        assert_eq!(no_doc_key, ConnectionKey::shared("lua"));

        // Without the opt-in there is no shared instance to join: marker-less
        // documents keep the client-root fallback.
        let (_marker, fallback) = pool
            .resolve_acquire("lua", &devnull_config(), Some(&orphan))
            .await;
        assert!(fallback.is_client_fallback());
    }

    /// An incapable shared connection diverts marker-rooted documents whose
    /// root it does not serve (previous tests) — but a marker-less document
    /// brings no marker root, so the capability the server lacks
    /// (`didChangeWorkspaceFolders`) never blocks it: it stays on the shared
    /// connection instead of forking the fallback process, accepting that its
    /// client-workspace announcement is capability-gated away here (the
    /// possibly out-of-workspace didOpen is the documented residual).
    #[tokio::test]
    async fn resolve_acquire_keeps_marker_less_docs_on_incapable_shared() {
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        // Capabilities set, but WITHOUT workspaceFolders support.
        handle.set_server_capabilities(tower_lsp_server::ls_types::ServerCapabilities::default());
        pool.insert_connection(handle).await;

        let cmdline = Url::parse("untitled://cmdline").unwrap();
        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&cmdline)).await;
        assert_eq!(
            key,
            ConnectionKey::shared("lua"),
            "a rootless document cannot wedge an incapable shared connection and must ride it"
        );
    }

    /// The post-Ready divert in `get_or_create_connection_wait_ready` exempts
    /// marker-less documents the same way: the divert exists so an incapable
    /// shared connection is never asked to absorb a marker root it cannot
    /// announce, and a marker-less document asks for no such thing (its
    /// client-workspace announcement is capability-gated away here — the
    /// documented residual) — wait_ready must hand back the shared connection
    /// itself, not fork the fallback.
    #[tokio::test]
    async fn wait_ready_keeps_marker_less_docs_on_incapable_shared() {
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(tower_lsp_server::ls_types::ServerCapabilities::default());
        pool.insert_connection(Arc::clone(&handle)).await;

        let cmdline = Url::parse("untitled://cmdline").unwrap();
        let result = pool
            .get_or_create_connection_wait_ready(
                "lua",
                &config,
                Some(&cmdline),
                Duration::from_secs(1),
            )
            .await
            .expect("the shared connection is Ready; nothing needs spawning");
        assert!(
            Arc::ptr_eq(&result, &handle),
            "wait_ready must return the incapable shared connection for a rootless document"
        );
    }

    /// The divert-TAKEN direction of the same post-Ready check, pinned at the
    /// wait_ready level because only wait_ready waits through the handshake: a
    /// marker-rooted document optimistically routed to a still-Initializing
    /// shared connection (resolve_acquire's catch-all arm) must be re-keyed to
    /// its per-root connection once the shared handle comes up Ready WITHOUT
    /// the workspaceFolders capability — the #391 protection. Without this
    /// test, inverting the divert to "never divert" would open documents on an
    /// incapable shared connection for roots it cannot announce, and no other
    /// test would notice.
    #[tokio::test]
    async fn wait_ready_diverts_rooted_doc_when_shared_comes_up_incapable() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();

        // The doc's per-root connection already exists and is Ready, so the
        // divert lands on ReturnExisting rather than needing a spawn.
        let per_root_key = pool.connection_key("lua", &config, Some(&doc));
        let per_root = create_handle_with_key(ConnectionState::Ready, per_root_key).await;
        pool.insert_connection(Arc::clone(&per_root)).await;

        // The shared connection is mid-handshake at acquire time, so
        // resolve_acquire routes to it optimistically...
        let shared =
            create_handle_with_key(ConnectionState::Initializing, ConnectionKey::shared("lua"))
                .await;
        pool.insert_connection(Arc::clone(&shared)).await;
        // ...and it comes up Ready but incapable while wait_ready waits. The
        // flip is spawned once routing has probed, so on this current-thread
        // runtime it runs at the acquisition's first yield — the wait, after
        // the acquire has already seen the connection Initializing. A flip
        // landing before the acquire would be refused there instead, and
        // this test would stop pinning the post-wait divert.
        pool.set_after_resolve({
            let shared = Arc::clone(&shared);
            move || {
                tokio::spawn(async move {
                    shared.set_server_capabilities(
                        tower_lsp_server::ls_types::ServerCapabilities::default(),
                    );
                    shared.set_state(ConnectionState::Ready);
                });
            }
        });

        let result = pool
            .get_or_create_connection_wait_ready("lua", &config, Some(&doc), Duration::from_secs(2))
            .await
            .expect("the per-root connection is Ready; the divert needs no spawn");
        assert!(
            Arc::ptr_eq(&result, &per_root),
            "a root the incapable shared connection does not serve must divert to its per-root connection"
        );
    }

    /// A dynamically registering server makes the post-Ready divert race its
    /// own registration: the per-root spawn is still handshaking when the
    /// shared instance registers, and consolidation retires it mid-wait. That
    /// failure means the divert is no longer needed, so the acquisition takes
    /// the now-capable shared instance instead of failing (#968).
    #[tokio::test]
    async fn wait_ready_takes_the_shared_instance_when_consolidation_retires_its_divert() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();

        let per_root_key = pool.connection_key("lua", &config, Some(&doc));
        let per_root = create_handle_with_key(ConnectionState::Initializing, per_root_key).await;
        pool.insert_connection(Arc::clone(&per_root)).await;
        let shared =
            create_handle_with_key(ConnectionState::Initializing, ConnectionKey::shared("lua"))
                .await;
        pool.insert_connection(Arc::clone(&shared)).await;
        let (shared_clone, pool_clone) = (Arc::clone(&shared), Arc::clone(&pool));
        tokio::spawn(async move {
            // Ready but not yet registered: the waiter diverts...
            tokio::time::sleep(Duration::from_millis(100)).await;
            shared_clone
                .set_server_capabilities(tower_lsp_server::ls_types::ServerCapabilities::default());
            shared_clone.set_state(ConnectionState::Ready);
            // ...then the registration arrives while the divert still waits.
            tokio::time::sleep(Duration::from_millis(100)).await;
            register_folder_changes(&shared_clone);
            pool_clone.consolidate_shared_instance("lua").await;
        });

        let result = pool
            .get_or_create_connection_wait_ready("lua", &config, Some(&doc), Duration::from_secs(2))
            .await
            .expect("a divert retired by consolidation must fall back to the shared instance");
        assert!(Arc::ptr_eq(&result, &shared));
        assert!(!Arc::ptr_eq(&result, &per_root));
    }

    /// The divert `resolve_acquire` picks up front (shared instance Ready but
    /// not yet registered) races consolidation exactly like the late one, and
    /// falls back to the now-capable shared instance the same way (#968).
    #[tokio::test]
    async fn wait_ready_takes_the_shared_instance_when_its_up_front_divert_is_retired() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.set_server_capabilities(Default::default());
        pool.insert_connection(Arc::clone(&shared)).await;
        let per_root_key = pool.connection_key("lua", &config, Some(&doc));
        pool.insert_connection(
            create_handle_with_key(ConnectionState::Initializing, per_root_key).await,
        )
        .await;
        let (shared_clone, pool_clone) = (Arc::clone(&shared), Arc::clone(&pool));
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            register_folder_changes(&shared_clone);
            pool_clone.consolidate_shared_instance("lua").await;
        });

        let handle = pool
            .get_or_create_connection_wait_ready("lua", &config, Some(&doc), Duration::from_secs(2))
            .await
            .expect("falls back to the shared instance");
        assert!(Arc::ptr_eq(&handle, &shared));
    }

    /// The fast-fail spawner awaits its divert's handshake too, so the same
    /// consolidation race must not fail it: a divert retired mid-handshake
    /// falls back to the now-capable shared instance (#968).
    #[tokio::test]
    async fn fast_fail_acquire_takes_the_shared_instance_when_its_divert_is_retired() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.set_server_capabilities(Default::default());
        pool.insert_connection(Arc::clone(&shared)).await;
        let (shared_clone, pool_clone) = (Arc::clone(&shared), Arc::clone(&pool));
        tokio::spawn(async move {
            // The divert has spawned (its `cat` never answers `initialize`)
            // when the shared instance registers and consolidates.
            tokio::time::sleep(Duration::from_millis(200)).await;
            register_folder_changes(&shared_clone);
            pool_clone.consolidate_shared_instance("lua").await;
        });

        let handle = tokio::time::timeout(
            Duration::from_secs(10),
            pool.get_or_create_connection_with_timeout(
                "lua",
                &config,
                Some(&doc),
                Duration::from_secs(8),
                None,
            ),
        )
        .await
        .expect("the retired divert's handshake must end promptly")
        .expect("falls back to the shared instance");
        assert!(Arc::ptr_eq(&handle, &shared));
    }

    /// Routing probes the shared connection's capability before the acquire
    /// takes the pool lock, so the shared connection can come up Ready and
    /// incapable in between: the probe saw it Initializing and routed
    /// optimistically to the shared key. Both acquisition paths must still
    /// hold the invariant that no document is opened on an incapable shared
    /// connection for a root it does not already serve (#992) — the
    /// fast-fail path has no post-wait re-check of its own to catch it. The
    /// exemptions hold through the same window: the spawn root's own
    /// document and a marker-less document stay aboard. Only the fast-fail
    /// cases discriminate the acquire-time refusal; the wait_ready cases are
    /// parity pins (its post-wait re-check diverted here before), though
    /// they alone exercise that path's retry of the refusal.
    #[rstest::rstest]
    #[case::fast_fail_unserved_root_diverts(false, Some(false), false)]
    #[case::wait_ready_unserved_root_diverts(true, Some(false), false)]
    #[case::fast_fail_spawn_root_stays(false, Some(true), true)]
    #[case::wait_ready_spawn_root_stays(true, Some(true), true)]
    #[case::fast_fail_marker_less_stays(false, None, true)]
    #[case::wait_ready_marker_less_stays(true, None, true)]
    #[tokio::test]
    async fn shared_coming_up_incapable_between_routing_and_acquire(
        #[case] wait_ready: bool,
        #[case] spawn_root_is_doc_root: Option<bool>,
        #[case] stays_on_shared: bool,
    ) {
        let (_tmp, rooted_doc) = marker_rooted_doc();
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();
        let doc = match spawn_root_is_doc_root {
            Some(_) => rooted_doc,
            None => Url::parse("untitled://cmdline").unwrap(),
        };

        // Where a divert lands, Ready already, so no spawn is needed.
        let per_root_key = pool.connection_key("lua", &config, Some(&doc));
        let per_root = create_handle_with_key(ConnectionState::Ready, per_root_key).await;
        pool.insert_connection(Arc::clone(&per_root)).await;

        let shared =
            create_handle_with_key(ConnectionState::Initializing, ConnectionKey::shared("lua"))
                .await;
        if spawn_root_is_doc_root == Some(true) {
            let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));
            shared.record_spawn_root(Some(String::from(marker.expect("marker-rooted").0)));
        }
        pool.insert_connection(Arc::clone(&shared)).await;
        // Routing has probed (Initializing → shared key); the handshake then
        // completes without folder-change support before the acquire.
        pool.set_after_resolve({
            let shared = Arc::clone(&shared);
            move || {
                shared.set_server_capabilities(
                    tower_lsp_server::ls_types::ServerCapabilities::default(),
                );
                shared.set_state(ConnectionState::Ready);
            }
        });

        let budget = Duration::from_secs(2);
        let result = if wait_ready {
            pool.get_or_create_connection_wait_ready("lua", &config, Some(&doc), budget)
                .await
        } else {
            pool.get_or_create_connection_with_timeout("lua", &config, Some(&doc), budget, None)
                .await
        }
        .expect("both candidate connections are Ready; nothing needs spawning");

        if stays_on_shared {
            assert!(
                Arc::ptr_eq(&result, &shared),
                "a document the incapable shared connection serves (or a marker-less one) \
                 must stay aboard"
            );
        } else {
            assert!(
                Arc::ptr_eq(&result, &per_root),
                "a root the incapable shared connection does not serve must divert to its \
                 per-root connection, got {}",
                result.key()
            );
        }
    }

    /// The incapable-shared divert proves served-ness against the SPAWN root,
    /// not the folder set. The set is the protocol snapshot — a client-seeded
    /// shared spawn's initialize lists every client folder — but "told at
    /// initialize" only guarantees the rootUri for a server that advertises no
    /// workspaceFolders support: a folder-set proof would keep a marker-rooted
    /// document under a SECONDARY client folder aboard a server that never
    /// promised to serve it, while a spawn-root proof keeps exactly the
    /// guaranteed root aboard — even when the client sent no folders at all
    /// (rootUri without workspaceFolders), where a folder-set proof would
    /// wrongly divert the spawn root itself.
    #[tokio::test]
    async fn incapable_divert_trusts_the_spawn_root_not_the_folder_seed() {
        let (_tmp_a, doc_a) = marker_rooted_doc();
        let (_tmp_b, doc_b) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let (marker_a, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc_a));
        let (root_a, folder_a) = marker_a.expect("doc A sits under a marker root");
        let (marker_b, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc_b));
        let (_root_b, folder_b) = marker_b.expect("doc B sits under a marker root");

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(tower_lsp_server::ls_types::ServerCapabilities::default());
        // Simulate a client-seeded spawn rooted at A whose initialize also
        // listed B (the full client snapshot): B is in the folder SET but was
        // never promised by the incapable server.
        handle.record_spawn_root(Some(String::from(root_a)));
        handle
            .workspace_folders()
            .add_and_announce(folder_a, || true);
        handle
            .workspace_folders()
            .add_and_announce(folder_b, || true);
        pool.insert_connection(handle).await;

        let (_marker, key_a) = pool.resolve_acquire("lua", &config, Some(&doc_a)).await;
        assert_eq!(
            key_a,
            ConnectionKey::shared("lua"),
            "the spawn root itself stays aboard"
        );
        let (_marker, key_b) = pool.resolve_acquire("lua", &config, Some(&doc_b)).await;
        assert!(
            !key_b.is_shared(),
            "a folder the initialize merely LISTED is not proof: doc B must divert"
        );
    }

    /// Tier-1 proof: a server that declared `workspaceFolders.supported` but
    /// not change notifications DOES serve every initialize-listed folder, so
    /// folder-set membership keeps such documents aboard — only servers with
    /// no folder support at all fall back to the spawn-root-only proof the
    /// previous test pins.
    #[tokio::test]
    async fn incapable_divert_trusts_initial_folders_when_server_supports_them() {
        let (_tmp_b, doc_b) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let (marker_b, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc_b));
        let (_root_b, folder_b) = marker_b.expect("doc B sits under a marker root");

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(supported_folders_without_change_notifications());
        handle
            .workspace_folders()
            .add_and_announce(folder_b, || true);
        pool.insert_connection(handle).await;

        let (_marker, key_b) = pool.resolve_acquire("lua", &config, Some(&doc_b)).await;
        assert_eq!(
            key_b,
            ConnectionKey::shared("lua"),
            "an initialize-listed folder is served by a supported=true server: doc B stays"
        );
    }

    /// The supported-folder tier goes through the same path-normalized root
    /// comparison as the spawn root: an initialize-listed folder spelled with
    /// a trailing slash still proves the marker walk's slash-less root.
    #[tokio::test]
    async fn supported_tier_matches_initial_folders_by_path_not_uri_text() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));
        let (root, folder) = marker.expect("doc sits under a marker root");

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(supported_folders_without_change_notifications());
        let slashed = tower_lsp_server::ls_types::WorkspaceFolder {
            uri: format!("{}/", root.as_str().trim_end_matches('/'))
                .parse()
                .expect("trailing-slash spelling still parses"),
            name: folder.name,
        };
        handle
            .workspace_folders()
            .add_and_announce(slashed, || true);
        pool.insert_connection(handle).await;

        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&doc)).await;
        assert_eq!(
            key,
            ConnectionKey::shared("lua"),
            "the same directory spelled with a trailing slash is the same served folder"
        );
    }

    /// The spawn root proves service in EVERY tier: a supported=true server
    /// whose initialize listed no folders at all (the rootUri-only client
    /// shape) still keeps its spawn root's documents aboard — folder support
    /// widens the proof, it must not replace it.
    #[tokio::test]
    async fn supported_tier_still_honors_the_spawn_root() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));
        let own_root = marker.expect("doc has a marker root").0;

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(supported_folders_without_change_notifications());
        handle.record_spawn_root(Some(String::from(own_root)));
        pool.insert_connection(handle).await;

        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&doc)).await;
        assert_eq!(
            key,
            ConnectionKey::shared("lua"),
            "an empty initialize folder list must not erase the spawn-root proof"
        );
    }

    /// Root identity is filesystem-path identity, not URI-text identity: a
    /// client-supplied root string and a marker walk's regenerated URL can
    /// differ by a trailing slash (or percent-encoding) for the same
    /// directory, and a textual mismatch would fork the very per-root process
    /// the opt-in exists to avoid.
    #[tokio::test]
    async fn incapable_divert_matches_spawn_root_by_path_not_uri_text() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));
        let own_root = marker.expect("doc has a marker root").0;

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(tower_lsp_server::ls_types::ServerCapabilities::default());
        // Record the same directory with a TRAILING SLASH, as a client-sent
        // rootUri string may spell it.
        handle.record_spawn_root(Some(format!(
            "{}/",
            own_root.as_str().trim_end_matches('/')
        )));
        pool.insert_connection(handle).await;

        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&doc)).await;
        assert_eq!(
            key,
            ConnectionKey::shared("lua"),
            "the same directory spelled with a trailing slash is the same spawn root"
        );
    }

    /// The wait_ready post-Ready check uses the same served-root proof: a
    /// marker-rooted document whose root IS the spawn root must come back
    /// aboard the incapable shared connection (empty folder set — the
    /// rootUri-without-workspaceFolders client shape), not divert.
    #[tokio::test]
    async fn wait_ready_keeps_spawn_root_doc_on_incapable_shared() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();

        let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));
        let own_root = marker.expect("doc has a marker root").0;

        let shared =
            create_handle_with_key(ConnectionState::Initializing, ConnectionKey::shared("lua"))
                .await;
        shared.record_spawn_root(Some(String::from(own_root)));
        pool.insert_connection(Arc::clone(&shared)).await;
        let shared_clone = Arc::clone(&shared);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            shared_clone
                .set_server_capabilities(tower_lsp_server::ls_types::ServerCapabilities::default());
            shared_clone.set_state(ConnectionState::Ready);
        });

        let result = pool
            .get_or_create_connection_wait_ready("lua", &config, Some(&doc), Duration::from_secs(2))
            .await
            .expect("the shared connection comes up Ready");
        assert!(
            Arc::ptr_eq(&result, &shared),
            "the spawn root's own document must stay aboard through the post-Ready check"
        );
    }

    #[tokio::test]
    async fn recovery_reopens_a_diverted_destination_already_ready() {
        let (_root, document) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();
        let origin = ConnectionKey::shared("lua");
        let shared = create_handle_with_key(ConnectionState::Ready, origin.clone()).await;
        shared.set_server_capabilities(Default::default());
        shared.record_launch_config(&config);
        pool.insert_connection(shared).await;
        let destination = pool.connection_key("lua", &config, Some(&document));
        let ready = create_handle_with_key(ConnectionState::Ready, destination.clone()).await;
        ready.record_launch_config(&config);
        pool.insert_connection(Arc::clone(&ready)).await;
        let mut upstream = pool.take_upstream_request_rx().unwrap();
        let recovered = pool
            .revive_crashed_connection(&origin, &config, &document, &|| true)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&recovered, &ready));
        let request = upstream
            .try_recv()
            .expect("Ready destination must reopen quiet documents");
        let UpstreamRequest::ReopenDocuments { key, done, .. } = request else {
            panic!("expected the derived reopen");
        };
        assert_eq!(key, destination);
        assert!(!*done.borrow(), "the command barrier remains pending");
        assert!(
            pool.pending_reopen.claim(&destination).is_none(),
            "debt was handed off"
        );
        done.send(true).unwrap();
        assert!(pool.wait_for_pending_reopen(&destination).await);
    }

    /// The palette flip branch arms re-open debt under the RESOLVED key, not
    /// the registry key: a fresh spawn's handshake claims by ITS OWN key, so
    /// debt armed anywhere else would sit invisible while the spawn comes up
    /// with no repair. Pins the key-targeting of the arm the reconnect branch
    /// performs before acquiring.
    #[tokio::test]
    async fn key_flip_reconnect_debt_is_claimable_under_the_resolved_key() {
        let pool = LanguageServerPool::new();
        let config = shared_config();
        let registry_key = ConnectionKey::for_server("lua");

        let (_marker, resolved) = pool.resolve_acquire("lua", &config, None).await;
        assert_eq!(resolved, ConnectionKey::shared("lua"));
        assert_ne!(resolved, registry_key);

        pool.arm_reopen_if_key_changed(&registry_key, &resolved);
        assert!(
            pool.pending_reopen.claim(&registry_key).is_none(),
            "debt must not be claimable under the stale registry key"
        );
        assert!(
            pool.pending_reopen.claim(&resolved).is_some(),
            "a fresh spawn's handshake (claiming by its own key) must find the debt"
        );

        // Unchanged key: nothing to arm — same-key respawns arm at
        // invalidation, and arming here would double-book the debt.
        pool.arm_reopen_if_key_changed(&registry_key, &registry_key);
        assert!(pool.pending_reopen.claim(&registry_key).is_none());
    }

    /// A marker-less acquisition announces the COMPLETE client workspace
    /// snapshot on a capable shared connection: such documents previously
    /// lived on a fallback process whose initialize carried every client
    /// folder, and without this a shared connection spawned under some marker
    /// root would receive didOpens for documents outside every folder it was
    /// ever told about. Dedup keeps repeats to one announce per folder.
    #[tokio::test]
    async fn marker_less_acquisition_announces_the_client_workspace() {
        let (_tmp_a, doc_a) = marker_rooted_doc();
        let (_tmp_b, doc_b) = marker_rooted_doc();
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();

        // A multi-root client workspace [A, B]: announcing only the primary
        // root would leave a no-marker file under B outside everything a
        // shared connection spawned elsewhere was told about.
        let folder_a = pool
            .resolve_marker_and_key("lua", &config, Some(&doc_a))
            .0
            .expect("A has a marker root")
            .1;
        let folder_b = pool
            .resolve_marker_and_key("lua", &config, Some(&doc_b))
            .0
            .expect("B has a marker root")
            .1;
        pool.seed_client_workspace(None, Some(vec![folder_a.clone(), folder_b.clone()]));

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(capable_workspace_folders_caps());
        pool.insert_connection(Arc::clone(&handle)).await;

        let cmdline = Url::parse("untitled://cmdline").unwrap();
        let result = pool
            .get_or_create_connection_wait_ready(
                "lua",
                &config,
                Some(&cmdline),
                Duration::from_secs(1),
            )
            .await
            .expect("the capable shared connection is Ready");
        assert!(Arc::ptr_eq(&result, &handle));
        let folders = handle.workspace_folders().snapshot().unwrap_or_default();
        assert!(
            folders.iter().any(|folder| folder.uri == folder_a.uri)
                && folders.iter().any(|folder| folder.uri == folder_b.uri),
            "BOTH client folders must be announced, not just the primary"
        );

        // A second acquisition dedups: still exactly the two folders.
        pool.get_or_create_connection_wait_ready(
            "lua",
            &config,
            Some(&cmdline),
            Duration::from_secs(1),
        )
        .await
        .expect("still Ready");
        assert_eq!(handle.workspace_folders().snapshot().unwrap().len(), 2);
    }

    /// A client that sent `rootUri` but no `workspaceFolders` (a legal LSP
    /// shape) still has one root to name: the marker-less acquisition
    /// announces it, exactly as the fallback spawn would have initialized
    /// with. An empty folder LIST behaves the same as an absent one.
    #[tokio::test]
    async fn marker_less_acquisition_announces_the_root_uri_when_folders_absent() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();

        let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));
        let (client_root, client_folder) = marker.expect("tmp dir has a marker root");
        pool.seed_client_workspace(Some(String::from(client_root)), Some(Vec::new())); // rootUri only, empty folder list

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(capable_workspace_folders_caps());
        pool.insert_connection(Arc::clone(&handle)).await;

        let cmdline = Url::parse("untitled://cmdline").unwrap();
        pool.get_or_create_connection_wait_ready(
            "lua",
            &config,
            Some(&cmdline),
            Duration::from_secs(1),
        )
        .await
        .expect("the capable shared connection is Ready");
        let folders = handle.workspace_folders().snapshot().unwrap_or_default();
        assert!(
            folders.iter().any(|folder| folder.uri == client_folder.uri),
            "the bare rootUri must be announced when the client sent no folders"
        );
    }

    /// A rootless session (the editor supplied no root) has nothing to name:
    /// the marker-less acquisition still succeeds, announcing nothing.
    #[tokio::test]
    async fn marker_less_acquisition_without_client_root_announces_nothing() {
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(capable_workspace_folders_caps());
        pool.insert_connection(Arc::clone(&handle)).await;

        let cmdline = Url::parse("untitled://cmdline").unwrap();
        pool.get_or_create_connection_wait_ready(
            "lua",
            &config,
            Some(&cmdline),
            Duration::from_secs(1),
        )
        .await
        .expect("a rootless session must still open the document");
        assert!(
            handle
                .workspace_folders()
                .snapshot()
                .unwrap_or_default()
                .is_empty(),
            "nothing to announce without a client root"
        );
    }

    /// Pins the user-visible limitation of shared-key routing: a routing token
    /// naming a DEAD shared connection is refused rather than revived (which
    /// marker roots it was serving died with its folder set). The next document
    /// acquisition revives the instance; commands fail soft until then.
    /// A routing token minted by a divert that consolidation has since
    /// retired names a dead per-root key; its root now routes to the capable
    /// shared instance, so the command goes there rather than reviving an
    /// empty per-root process nothing would ever retire again (#968).
    #[tokio::test]
    async fn reconnect_by_key_routes_a_consolidated_divert_to_the_shared_instance() {
        let pool = LanguageServerPool::new();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        pool.insert_connection(Arc::clone(&shared)).await;
        let retired = ConnectionKey::new("lua", Some("file:///repo/b".to_string()));

        let handle = pool
            .reconnect_by_key(&retired, &shared_config())
            .await
            .expect("the shared instance serves the consolidated root");

        assert!(Arc::ptr_eq(&handle, &shared));
        assert!(!pool.connections.lock().await.contains_key(&retired));
    }

    /// The same redirect waits out a shared instance that registered (and so
    /// consolidated) while still handshaking, instead of reviving the retired
    /// per-root key whose documents already route to the shared instance.
    #[tokio::test]
    async fn reconnect_by_key_waits_for_a_handshaking_shared_instance_that_registered() {
        let pool = LanguageServerPool::new();
        let shared =
            create_handle_with_key(ConnectionState::Initializing, ConnectionKey::shared("lua"))
                .await;
        register_folder_changes(&shared);
        pool.insert_connection(Arc::clone(&shared)).await;
        let shared_clone = Arc::clone(&shared);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            shared_clone.set_state(ConnectionState::Ready);
        });
        let retired = ConnectionKey::new("lua", Some("file:///repo/b".to_string()));

        let handle = pool
            .reconnect_by_key(&retired, &shared_config())
            .await
            .expect("the shared instance serves the consolidated root once Ready");

        assert!(Arc::ptr_eq(&handle, &shared));
        assert!(!pool.connections.lock().await.contains_key(&retired));
    }

    #[tokio::test]
    async fn reconnect_by_key_refuses_a_dead_shared_key() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::shared("lua");
        assert!(
            pool.reconnect_by_key(&key, &shared_config())
                .await
                .is_none(),
            "a dead shared connection must not be revived without a document"
        );
    }

    /// A capable, Ready shared connection keeps subsequent roots on the shared
    /// key (they join via didChangeWorkspaceFolders).
    #[tokio::test]
    async fn resolve_acquire_joins_capable_shared_connection() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(capable_workspace_folders_caps());
        pool.insert_connection(handle).await;

        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&doc)).await;
        assert_eq!(key, ConnectionKey::shared("lua"));
    }

    #[tokio::test]
    async fn recovery_defers_a_failed_fallbacks_verdict_during_shared_initialization() {
        let (_tmp, document) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();
        let shared =
            create_handle_with_key(ConnectionState::Initializing, ConnectionKey::shared("lua"))
                .await;
        let fallback = pool.connection_key("lua", &devnull_config(), Some(&document));
        pool.insert_connection(Arc::clone(&shared)).await;
        pool.insert_connection(
            create_handle_with_key(ConnectionState::Failed, fallback.clone()).await,
        )
        .await;
        let pending = pool
            .recovery_connection_key("lua", &config, &document)
            .await;
        assert!(
            pending.is_err(),
            "optimistic shared routing cannot discard the fallback's retry"
        );
        assert!(Arc::ptr_eq(&pending.err().unwrap(), &shared));
        shared.set_server_capabilities(Default::default());
        shared.set_state(ConnectionState::Ready);
        assert!(
            matches!(pool.recovery_connection_key("lua", &config, &document).await,
            Ok(key) if key == fallback)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_ordinary_shared_restart_consolidates_statically_upgraded_roots() {
        let (_seed_root, seed_document) = marker_rooted_doc();
        let (_other_root, other_document) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let response = serde_json::json!({"jsonrpc":"2.0", "id":1,
            "result":{"capabilities":capable_workspace_folders_caps()}})
        .to_string();
        let config = crate::config::settings::BridgeServerConfig {
            cmd: Some(vec![
                "sh".into(),
                "-c".into(),
                format!(
                    "printf 'Content-Length: {}\\r\\n\\r\\n%s' '{}'; cat >/dev/null",
                    response.len(),
                    response
                ),
            ]),
            ..shared_config()
        };
        let shared_key = ConnectionKey::shared("lua");
        let shared = create_handle_with_key(ConnectionState::Failed, shared_key.clone()).await;
        shared.set_server_capabilities(Default::default());
        let (seed_marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&seed_document));
        shared.record_spawn_root(Some(seed_marker.unwrap().0.to_string()));
        pool.insert_connection(shared).await;
        let fallback = pool.connection_key("lua", &devnull_config(), Some(&other_document));
        pool.insert_connection(
            create_handle_with_key(ConnectionState::Ready, fallback.clone()).await,
        )
        .await;
        let mut upstream = pool.take_upstream_request_rx().unwrap();
        // An ordinary acquisition wins the restart during recovery backoff:
        // it never calls revive_crashed_connection.
        let replacement = pool
            .get_or_create_connection_wait_ready(
                "lua",
                &config,
                Some(&seed_document),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert!(
            replacement.key().is_shared(),
            "fixture must restart the shared key"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(upstream.recv().await,
                    Some(UpstreamRequest::ConsolidateSharedInstance { server }) if server == "lua")
                {
                    break;
                }
            }
        })
        .await
        .expect("the handshake must queue consolidation");
        pool.consolidate_shared_instance("lua").await;
        assert!(!pool.holds_connection(&fallback).await);
    }

    /// A request must name the process it came from: the generation its
    /// documents are opened under, which the purge of the previous process set.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_respawned_server_sends_requests_under_its_own_generation() {
        let pool = LanguageServerPool::new();
        let frame = |message: serde_json::Value| {
            let body = message.to_string();
            format!("Content-Length: {}\r\n\r\n{body}", body.len())
        };
        let output = frame(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "result": { "capabilities": {} }
        })) + &frame(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "window/showDocument",
            "params": { "uri": "file:///x.lua" }
        }));
        let config = crate::config::settings::BridgeServerConfig {
            cmd: Some(vec![
                "sh".into(),
                "-c".into(),
                "printf %s \"$1\"; cat >/dev/null".into(),
                "sh".into(),
                output,
            ]),
            ..devnull_config()
        };
        let key = pool.connection_key("lua", &config, None);
        pool.insert_connection(create_handle_with_key(ConnectionState::Failed, key.clone()).await)
            .await;
        let mut upstream = pool.take_upstream_request_rx().unwrap();

        pool.get_or_create_connection_wait_ready("lua", &config, None, Duration::from_secs(10))
            .await
            .unwrap();
        let generation = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let UpstreamRequest::ShowDocument {
                    connection,
                    connection_generation,
                    ..
                } = upstream.recv().await.expect("channel open")
                {
                    assert_eq!(connection, key);
                    break connection_generation;
                }
            }
        })
        .await
        .expect("the request must be forwarded");
        assert_eq!(generation, 1, "the previous process was generation 0");
        assert_eq!(generation, pool.document_connection_generation(&key));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fallback_spawned_after_consolidation_is_retired_when_ready() {
        let (_root, document) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let response = serde_json::json!({"jsonrpc":"2.0", "id":1,
            "result":{"capabilities":{}}})
        .to_string();
        let config = crate::config::settings::BridgeServerConfig {
            cmd: Some(vec![
                "sh".into(),
                "-c".into(),
                format!(
                    "printf 'Content-Length: {}\\r\\n\\r\\n%s' '{}'; cat >/dev/null",
                    response.len(),
                    response
                ),
            ]),
            ..shared_config()
        };
        let shared_key = ConnectionKey::shared("lua");
        let shared = create_handle_with_key(ConnectionState::Ready, shared_key.clone()).await;
        shared.set_server_capabilities(Default::default());
        pool.insert_connection(Arc::clone(&shared)).await;
        let fallback_key = pool.connection_key("lua", &devnull_config(), Some(&document));
        pool.insert_connection(
            create_handle_with_key(ConnectionState::Failed, fallback_key.clone()).await,
        )
        .await;
        assert!(
            matches!(pool.recovery_connection_key("lua", &config, &document).await,
            Ok(key) if key == fallback_key)
        );
        let mut upstream = pool.take_upstream_request_rx().unwrap();
        // The recovery verdict is already made when capability registration
        // consolidates the old fallback; its stale acquisition lands later.
        register_folder_changes(&shared);
        pool.consolidate_shared_instance("lua").await;
        assert!(!pool.holds_connection(&fallback_key).await);
        while upstream.try_recv().is_ok() {}
        let late = pool
            .revive_crashed_connection(&fallback_key, &config, &document, &|| true)
            .await
            .unwrap();
        assert_eq!(late.key(), &fallback_key);
        assert_eq!(late.state(), ConnectionState::Ready);
        // Named reopen finds no documents for this key. Pure inspection must
        // not be the event that makes the redundant process disappear.
        assert_eq!(
            pool.resolved_connection_key("lua", &config, &document)
                .await,
            shared_key
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(upstream.recv().await,
                    Some(UpstreamRequest::ConsolidateSharedInstance { server }) if server == "lua")
                {
                    break;
                }
            }
        })
        .await
        .expect("the handshake must queue consolidation");
        pool.consolidate_shared_instance("lua").await;
        assert!(
            !pool.holds_connection(&fallback_key).await,
            "encoded commands must not keep selecting an empty fallback"
        );
    }

    /// A per-root connection that outlived consolidation — a divert that
    /// raced the registration — is handed to a consolidation by the next
    /// acquisition of its root, which itself already routes to the shared
    /// instance (#968).
    #[tokio::test]
    async fn resolve_acquire_retires_a_straggling_divert_of_a_capable_shared() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        pool.insert_connection(shared).await;
        let straggler_key = pool.connection_key("lua", &devnull_config(), Some(&doc));
        assert!(!straggler_key.is_shared() && !straggler_key.is_client_fallback());
        pool.insert_connection(
            create_handle_with_key(ConnectionState::Ready, straggler_key.clone()).await,
        )
        .await;

        let mut upstream_requests = pool.take_upstream_request_rx().expect("receiver");
        assert_eq!(
            pool.resolved_connection_key("lua", &config, &doc).await,
            ConnectionKey::shared("lua")
        );
        assert!(
            upstream_requests.try_recv().is_err(),
            "a read-only recovery eligibility check must not schedule consolidation"
        );
        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&doc)).await;

        assert_eq!(key, ConnectionKey::shared("lua"));
        match upstream_requests.try_recv() {
            Ok(UpstreamRequest::ConsolidateSharedInstance { server }) => {
                assert_eq!(server, "lua");
            }
            _ => panic!("the straggler must be handed to a consolidation"),
        }
        pool.consolidate_shared_instance("lua").await;
        assert!(
            !pool.connections.lock().await.contains_key(&straggler_key),
            "the root's own per-root process must not keep serving beside the shared one"
        );
    }

    #[tokio::test]
    async fn resolve_acquire_does_not_consolidate_a_configured_per_root_instance() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.record_launch_config(&config);
        register_folder_changes(&shared);
        pool.insert_connection(shared).await;

        // A spawn holding the old non-shared config can finish after a reload's purge.
        let old_config = devnull_config();
        let per_root_key = pool.connection_key("lua", &old_config, Some(&doc));
        let per_root = create_handle_with_key(ConnectionState::Ready, per_root_key).await;
        per_root.record_launch_config(&old_config);
        pool.insert_connection(per_root).await;

        let mut upstream_requests = pool.take_upstream_request_rx().expect("receiver");
        for _ in 0..2 {
            let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&doc)).await;
            assert_eq!(key, ConnectionKey::shared("lua"));
            assert!(
                matches!(
                    upstream_requests.try_recv(),
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                ),
                "a connection excluded from consolidation must not trigger cleanup"
            );
        }
    }

    fn unregister_folder_changes(handle: &ConnectionHandle) {
        handle.dynamic_capabilities().unregister(vec![
            tower_lsp_server::ls_types::Unregistration {
                id: "folders".to_string(),
                method: "workspace/didChangeWorkspaceFolders".to_string(),
            },
        ]);
    }

    /// A root announced to a dynamically registering server stays on the
    /// shared instance after the server unregisters: it was told of the root
    /// and holds its documents, so diverting it would split the root across
    /// two processes (#968).
    #[tokio::test]
    async fn an_announced_root_stays_shared_after_the_server_unregisters() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));
        let (_root, folder) = marker.expect("marker-rooted");
        shared.workspace_folders().replace(Some(vec![folder]));
        unregister_folder_changes(&shared);
        pool.insert_connection(shared).await;

        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&doc)).await;

        assert_eq!(key, ConnectionKey::shared("lua"));
    }

    /// Routing picked the shared instance while it was capable; an
    /// unregistration before the announce must not let the root's document
    /// open there unannounced — the acquisition fails and the next one
    /// re-resolves (#968).
    #[tokio::test]
    async fn announce_refuses_an_unserved_root_after_the_server_unregisters() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        unregister_folder_changes(&shared);
        pool.insert_connection(Arc::clone(&shared)).await;
        let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));

        let error = pool
            .announce_shared_root(&shared, &marker)
            .await
            .expect_err("an unserved root must not be opened unannounced");

        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    /// The refusal above is for the reverse transition only. A server that
    /// never registered folder changes was never told of any root, so
    /// announcing to it stays the documented capability-less no-op.
    #[tokio::test]
    async fn announce_is_a_noop_on_a_shared_root_that_never_registered() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.set_server_capabilities(Default::default());
        pool.insert_connection(Arc::clone(&shared)).await;
        let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));

        pool.announce_shared_root(&shared, &marker)
            .await
            .expect("a server never told of any root is not refused one");
    }

    /// Routing resolved to the capable shared instance, and it withdrew
    /// folder-change support before the root was announced. Re-resolving now
    /// diverts the root, so the same acquisition must take the per-root
    /// connection instead of failing and leaving a one-shot open (eager
    /// didOpen) unsent until something else acquires again (#968).
    #[rstest::rstest]
    #[case::wait_ready(true)]
    #[case::fast_fail(false)]
    #[tokio::test]
    async fn an_acquisition_diverts_when_support_is_withdrawn_before_its_announce(
        #[case] wait_ready: bool,
    ) {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        pool.insert_connection(Arc::clone(&shared)).await;
        let (marker, key) = pool.resolve_marker_and_key("lua", &config, Some(&doc));
        let (root, _folder) = marker.expect("marker-rooted");
        assert_eq!(
            pool.resolve_acquire("lua", &config, Some(&doc)).await.1,
            ConnectionKey::shared("lua"),
            "routing starts on the capable shared instance"
        );
        pool.set_before_announce({
            let shared = Arc::clone(&shared);
            move || unregister_folder_changes(&shared)
        });

        // The per-root divert spawns a sink that never handshakes; a short
        // budget is enough to see where the acquisition went.
        let budget = Duration::from_millis(200);
        let result = if wait_ready {
            pool.get_or_create_connection_wait_ready("lua", &config, Some(&doc), budget)
                .await
        } else {
            pool.get_or_create_connection_with_timeout("lua", &config, Some(&doc), budget, None)
                .await
        };

        if let Err(error) = &result {
            assert!(
                !BridgeError::is_folder_support_withdrawn(error),
                "the withdrawal must be absorbed by re-resolving: {error}"
            );
        }
        let per_root = ConnectionKey::new("lua", Some(root.as_str().to_owned()));
        assert_eq!(key, per_root, "the per-root key the divert should use");
        assert!(
            pool.connections.lock().await.contains_key(&per_root),
            "the acquisition should have diverted to the per-root connection"
        );
    }

    /// The capability check and the send are separated by the `connections`
    /// lock. An unregistration landing in that gap must not see the folder
    /// announced after its acknowledgement and recorded as served: the send
    /// runs under the registration's lease, and a lost lease refuses the
    /// root instead (#968).
    #[tokio::test]
    async fn announce_refuses_when_the_server_unregisters_while_it_waits_for_the_pool() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = Arc::new(LanguageServerPool::new());
        let config = shared_config();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.set_server_capabilities(Default::default());
        register_folder_changes(&shared);
        pool.insert_connection(Arc::clone(&shared)).await;
        let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));

        let held = pool.connections.lock().await;
        let announce = tokio::spawn({
            let pool = Arc::clone(&pool);
            let shared = Arc::clone(&shared);
            async move { pool.announce_shared_root(&shared, &marker).await }
        });
        // Current-thread runtime: the task runs until it parks on the lock,
        // past its capability check.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !announce.is_finished(),
            "the announce must be parked on the pool"
        );
        unregister_folder_changes(&shared);
        drop(held);

        let error = announce
            .await
            .unwrap()
            .expect_err("a root announced after unregistration was never accepted");
        assert!(BridgeError::is_folder_support_withdrawn(&error), "{error}");
        assert!(
            shared
                .workspace_folders()
                .snapshot()
                .unwrap_or_default()
                .is_empty(),
            "the root must not be recorded as served"
        );
    }

    /// Host routing names its connection explicitly, so re-resolving cannot
    /// divert it: refusing its folders would refuse the same handle on every
    /// attempt and the document would never open. Its announcements stay
    /// best-effort on an incapable connection, whether or not the server
    /// ever registered folder changes (#968).
    #[rstest::rstest]
    #[case::never_registered(false)]
    #[case::registered_then_withdrawn(true)]
    #[tokio::test]
    async fn host_routing_folders_are_best_effort_on_an_incapable_shared_instance(
        #[case] withdrawn: bool,
    ) {
        let (tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let shared =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        shared.set_server_capabilities(Default::default());
        if withdrawn {
            register_folder_changes(&shared);
            unregister_folder_changes(&shared);
        }
        pool.insert_connection(Arc::clone(&shared)).await;
        let folder = Url::from_file_path(tmp.path()).unwrap();
        pool.set_host_routing_workspace_folders(&doc, "lua", Some(Some(vec![folder.to_string()])));

        pool.apply_host_routing_workspace_folders(&doc, "lua", &shared)
            .await
            .expect("routing chose this handle; its folders must not block the open");
    }

    /// A Ready shared connection whose server never advertised the
    /// workspaceFolders capability makes the opt-in degrade to per-root
    /// instances (#391): a root the incapable shared connection does NOT already
    /// serve routes to a per-root key, not the shared one.
    #[tokio::test]
    async fn resolve_acquire_falls_back_to_per_root_when_shared_is_incapable() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        // Capabilities set, but WITHOUT workspaceFolders support. Its folder set
        // is empty, so it serves no root yet.
        handle.set_server_capabilities(tower_lsp_server::ls_types::ServerCapabilities::default());
        pool.insert_connection(Arc::clone(&handle)).await;

        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&doc)).await;
        assert!(
            !key.is_shared(),
            "an incapable shared connection must fall back to a per-root key"
        );
        // And it is the same per-root key the non-opt-in path would pick.
        let per_root = pool.connection_key("lua", &devnull_config(), Some(&doc));
        assert_eq!(key, per_root);

        handle.set_state(ConnectionState::Failed);
        assert_eq!(
            pool.resolved_connection_key("lua", &config, &doc).await,
            per_root,
            "a crashed initialized probe must not erase the fallback's document demand"
        );
    }

    /// The incapable-fallback must not split a single root across two processes:
    /// the shared connection's OWN spawn root stays on the shared key (it is
    /// already correctly rooted and serving it), while only *other* roots divert
    /// to per-root keys (#391).
    #[tokio::test]
    async fn resolve_acquire_keeps_incapable_shared_own_root_on_shared() {
        let (_tmp, doc) = marker_rooted_doc();
        let pool = LanguageServerPool::new();
        let config = shared_config();

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::shared("lua")).await;
        handle.set_server_capabilities(tower_lsp_server::ls_types::ServerCapabilities::default());
        // Record this doc's marker root as the spawn root, as if the shared
        // connection had spawned rooted there. (The folder set is deliberately
        // left empty: the divert's proof is the spawn root, and this also pins
        // the rootUri-without-workspaceFolders client shape, where a folder-set
        // proof would wrongly divert the spawn root itself.)
        let (marker, _) = pool.resolve_marker_and_key("lua", &config, Some(&doc));
        let own_root = marker.expect("doc has a marker root").0;
        handle.record_spawn_root(Some(String::from(own_root)));
        pool.insert_connection(handle).await;

        // A document under the shared connection's own root stays on shared.
        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&doc)).await;
        assert_eq!(
            key,
            ConnectionKey::shared("lua"),
            "the incapable shared connection's own root must stay on the shared key"
        );

        // A document under a DIFFERENT root still diverts to per-root.
        let (_tmp2, other_doc) = marker_rooted_doc();
        let (_marker, other_key) = pool.resolve_acquire("lua", &config, Some(&other_doc)).await;
        assert!(
            !other_key.is_shared(),
            "a root the incapable shared connection does not serve must go per-root"
        );
    }

    /// Two documents under different marker roots spawn two separate downstream
    /// connections in the pool rather than reusing one (#382). Uses a sink
    /// command and a short timeout: the handshake fails, but each acquisition
    /// still inserts its own keyed connection, which is what we assert.
    #[tokio::test]
    async fn different_marker_roots_create_separate_connections() {
        let tmp = tempfile::tempdir().unwrap();
        let proj_a = tmp.path().join("a");
        let proj_b = tmp.path().join("b");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();
        std::fs::create_dir(proj_a.join(".git")).unwrap();
        std::fs::create_dir(proj_b.join(".git")).unwrap();
        let doc_a = Url::from_file_path(proj_a.join("main.py")).unwrap();
        let doc_b = Url::from_file_path(proj_b.join("main.py")).unwrap();

        let pool = LanguageServerPool::new();
        let config = devnull_config_for_language("python");

        // Sink server never completes the handshake; a short timeout fails fast.
        // Either way the keyed connection is inserted before the handshake runs.
        let _ = pool
            .get_or_create_connection_with_timeout(
                "pyright",
                &config,
                Some(&doc_a),
                Duration::from_millis(150),
                None,
            )
            .await;
        let _ = pool
            .get_or_create_connection_with_timeout(
                "pyright",
                &config,
                Some(&doc_b),
                Duration::from_millis(150),
                None,
            )
            .await;

        let connections = pool.connections.lock().await;
        assert_eq!(
            connections.len(),
            2,
            "each marker root must get its own pooled connection, not share one"
        );
        let key_a = pool.connection_key("pyright", &config, Some(&doc_a));
        let key_b = pool.connection_key("pyright", &config, Some(&doc_b));
        assert!(
            connections.contains_key(&key_a),
            "root A connection present"
        );
        assert!(
            connections.contains_key(&key_b),
            "root B connection present"
        );
    }

    /// Test that requests during Initializing state return error immediately.
    #[tokio::test]
    async fn request_during_init_returns_error_immediately() {
        use std::sync::Arc;
        use tower_lsp_server::ls_types::Position;

        let pool = Arc::new(LanguageServerPool::new());
        let config = devnull_config();

        // Insert a ConnectionHandle with Initializing state
        {
            let handle = create_handle_with_key(
                ConnectionState::Initializing,
                ConnectionKey::for_server("lua"),
            )
            .await;
            pool.connections
                .lock()
                .await
                .insert(ConnectionKey::for_server("lua"), handle);
        }

        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        let host_position = Position {
            line: 3,
            character: 5,
        };

        // Test hover request - should fail immediately
        let start = std::time::Instant::now();
        let result = pool
            .send_hover_request(
                "lua", // server_name
                &config,
                &host_uri,
                host_position,
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                "region-0",
                RegionOffset::new(3, 0),
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(1)), // upstream_request_id
            )
            .await;
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "Should not block"
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "bridge: downstream server initializing"
        );

        // Test completion request - same behavior
        let result = pool
            .send_completion_request(
                "lua", // server_name
                &config,
                &host_uri,
                host_position,
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                "region-0",
                RegionOffset::new(3, 0),
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(1)), // upstream_request_id
            )
            .await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "bridge: downstream server initializing"
        );
    }

    /// Test that requests during Failed state trigger retry with a new server.
    #[tokio::test]
    async fn request_during_failed_triggers_retry_with_new_server() {
        use std::sync::Arc;
        use tower_lsp_server::ls_types::Position;

        if !is_lua_ls_available() {
            return;
        }

        let pool = Arc::new(LanguageServerPool::new());
        let config = lua_ls_config();

        // Insert a ConnectionHandle with Failed state
        {
            let handle =
                create_handle_with_key(ConnectionState::Failed, ConnectionKey::for_server("lua"))
                    .await;
            pool.connections
                .lock()
                .await
                .insert(ConnectionKey::for_server("lua"), handle);
        }

        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        let host_position = Position {
            line: 3,
            character: 5,
        };

        // Test hover request - should trigger retry and succeed with new server
        let result = pool
            .send_hover_request(
                "lua", // server_name
                &config,
                &host_uri,
                host_position,
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                "region-0",
                RegionOffset::new(3, 0),
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(1)), // upstream_request_id
            )
            .await;
        assert!(
            result.is_ok(),
            "Request should succeed after retry spawns new server: {:?}",
            result.err()
        );

        // Verify the connection is now Ready
        {
            let connections = pool.connections.lock().await;
            let handle = connections
                .get(&ConnectionKey::for_server("lua"))
                .expect("Should have connection");
            assert_eq!(
                handle.state(),
                ConnectionState::Ready,
                "Connection should be Ready after retry"
            );
        }

        // Test completion request - should also succeed (connection is now Ready)
        let result = pool
            .send_completion_request(
                "lua", // server_name
                &config,
                &host_uri,
                host_position,
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                "region-0",
                RegionOffset::new(3, 0),
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(2)), // upstream_request_id
            )
            .await;
        assert!(
            result.is_ok(),
            "Completion request should succeed: {:?}",
            result.err()
        );
    }

    /// Test that requests succeed when ConnectionState is Ready.
    #[tokio::test]
    async fn request_succeeds_when_state_is_ready() {
        use std::sync::Arc;
        use tower_lsp_server::ls_types::Position;

        if !is_lua_ls_available() {
            return;
        }

        let pool = Arc::new(LanguageServerPool::new());
        let config = lua_ls_config();

        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        let host_position = Position {
            line: 3,
            character: 5,
        };

        // First request triggers initialization
        // After init completes, state should be Ready and request should succeed
        let result = pool
            .send_hover_request(
                "lua", // server_name
                &config,
                &host_uri,
                host_position,
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                "region-0",
                RegionOffset::new(3, 0),
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(1)), // upstream_request_id
            )
            .await;

        // Verify request succeeded (not blocked by init check)
        assert!(
            result.is_ok(),
            "Request should succeed after init completes: {:?}",
            result.err()
        );

        // Verify state is Ready after successful init (via ConnectionHandle)
        {
            let connections = pool.connections.lock().await;
            let handle = connections
                .get(&ConnectionKey::for_server("lua"))
                .expect("Connection should exist");
            assert_eq!(
                handle.state(),
                ConnectionState::Ready,
                "State should be Ready after successful init"
            );
        }

        // Second request should also succeed (state remains Ready)
        let result = pool
            .send_hover_request(
                "lua", // server_name
                &config,
                &host_uri,
                host_position,
                super::super::protocol::region_host_end("print('world')", &RegionOffset::new(3, 0)),
                "lua",
                "region-0",
                RegionOffset::new(3, 0),
                &RequestText::detached("print('world')"),
                Some(UpstreamId::Number(2)), // upstream_request_id
            )
            .await;

        assert!(
            result.is_ok(),
            "Subsequent request should also succeed: {:?}",
            result.err()
        );
    }

    /// Test that timeout transitions connection to Failed state.
    #[tokio::test]
    async fn connection_transitions_to_failed_state_on_timeout() {
        let pool = LanguageServerPool::new();
        let config = devnull_config_for_language("test");

        // Attempt connection with short timeout (will fail)
        let result = pool
            .get_or_create_connection_with_timeout(
                "test",
                &config,
                None,
                Duration::from_millis(100),
                None,
            )
            .await;

        // Should return timeout error with correct kind and descriptive message
        match result {
            Ok(_) => panic!("Should fail with timeout"),
            Err(err) => {
                assert_eq!(
                    err.kind(),
                    io::ErrorKind::TimedOut,
                    "Error should be TimedOut"
                );
                let msg = err.to_string();
                assert!(
                    msg.contains("timeout"),
                    "Error message should mention timeout: {}",
                    msg
                );
            }
        }

        // With async fast-fail architecture, failed connections are in Failed state
        // (will be removed on next request attempt via Failed state handling)
        let connections = pool.connections.lock().await;
        if let Some(handle) = connections.get(&ConnectionKey::for_server("test")) {
            assert_eq!(
                handle.state(),
                ConnectionState::Failed,
                "Connection should be in Failed state after timeout"
            );
        }
        // Note: Connection may or may not be present depending on timing
    }

    /// Test that initialization times out when downstream server doesn't respond.
    #[tokio::test]
    async fn init_times_out_when_server_unresponsive() {
        let pool = LanguageServerPool::new();
        // devnull_config simulates an unresponsive server that never sends a response
        let config = devnull_config_for_language("test");

        let start = std::time::Instant::now();

        // Use get_or_create_connection_with_timeout for testing with short timeout
        let result = pool
            .get_or_create_connection_with_timeout(
                "test",
                &config,
                None,
                Duration::from_millis(100),
                None,
            )
            .await;

        let elapsed = start.elapsed();

        // Should timeout quickly (within our 100ms timeout + buffer)
        assert!(
            elapsed < Duration::from_millis(500),
            "Should timeout quickly. Elapsed: {:?}",
            elapsed
        );

        // Should return an error
        assert!(result.is_err(), "Connection should fail with timeout error");
    }

    /// Test that failed connection is removed from cache and new server is spawned on retry.
    ///
    /// When a connection is in Failed state, the next request should:
    /// 1. Remove the failed connection from the cache
    /// 2. Spawn a fresh server process
    /// 3. Return success if the new server initializes correctly
    #[tokio::test]
    async fn failed_connection_retry_removes_cache_and_spawns_new_server() {
        if !is_lua_ls_available() {
            return;
        }

        let pool = LanguageServerPool::new();

        // Setup: Insert a Failed connection handle
        {
            let handle =
                create_handle_with_key(ConnectionState::Failed, ConnectionKey::for_server("lua"))
                    .await;
            pool.connections
                .lock()
                .await
                .insert(ConnectionKey::for_server("lua"), handle);
        }

        // Verify Failed state is in cache
        {
            let connections = pool.connections.lock().await;
            let handle = connections
                .get(&ConnectionKey::for_server("lua"))
                .expect("Should have cached handle");
            assert_eq!(handle.state(), ConnectionState::Failed, "Should be Failed");
        }

        // Test: Request connection - should remove failed entry and spawn new server
        let config = lua_ls_config();

        let result = pool
            .get_or_create_connection_with_timeout(
                "lua",
                &config,
                None,
                Duration::from_secs(30),
                None,
            )
            .await;

        // Should succeed with a new Ready connection
        assert!(
            result.is_ok(),
            "Should spawn new server after failed entry removed: {:?}",
            result.err()
        );

        // Verify new connection is Ready (not Failed)
        let handle = result.unwrap();
        assert_eq!(
            handle.state(),
            ConnectionState::Ready,
            "New connection should be Ready"
        );

        // Verify the old Failed handle was replaced in cache
        {
            let connections = pool.connections.lock().await;
            let cached_handle = connections
                .get(&ConnectionKey::for_server("lua"))
                .expect("Should have cached handle");
            assert_eq!(
                cached_handle.state(),
                ConnectionState::Ready,
                "Cached handle should be the new Ready one"
            );
        }
    }

    /// Test recovery after initialization timeout.
    ///
    /// This integration test verifies the full recovery flow:
    /// 1. First attempt uses unresponsive server -> times out, enters Failed state
    /// 2. Second attempt with working server -> retry removes failed entry, spawns new server
    /// 3. New server initializes successfully -> connection becomes Ready
    ///
    /// This simulates real-world scenario where a language server crashes or hangs,
    /// and user's subsequent request triggers recovery with a working server.
    #[tokio::test]
    async fn recovery_works_after_initialization_timeout() {
        if !is_lua_ls_available() {
            return;
        }

        let pool = LanguageServerPool::new();

        // First attempt with unresponsive server - should timeout
        let unresponsive_config = BridgeServerConfig {
            cmd: Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                "cat > /dev/null".to_string(),
            ]),
            languages: Some(vec!["lua".to_string()]),
            initialization_options: None,
            workspace_markers: None,
            on_type_formatting_triggers: None,
            prefer_shared_instance: None,
            force_start: None,
            enabled: None,
            settings: None,
        };

        let result = pool
            .get_or_create_connection_with_timeout(
                "lua",
                &unresponsive_config,
                None,
                Duration::from_millis(100),
                None,
            )
            .await;
        assert!(result.is_err(), "First attempt should timeout");
        let err = result.err().expect("Should have error");
        assert_eq!(
            err.kind(),
            io::ErrorKind::TimedOut,
            "Error should be TimedOut"
        );

        // With async fast-fail architecture, connection is stored and transitions to Failed
        {
            let connections = pool.connections.lock().await;
            if let Some(handle) = connections.get(&ConnectionKey::for_server("lua")) {
                assert_eq!(
                    handle.state(),
                    ConnectionState::Failed,
                    "Connection should be in Failed state after timeout"
                );
            }
        }

        // Second attempt with working server - should succeed immediately
        let working_config = lua_ls_config();

        let result = pool
            .get_or_create_connection_with_timeout(
                "lua",
                &working_config,
                None,
                Duration::from_secs(30),
                None,
            )
            .await;

        // Should succeed - retry removed failed entry and spawned new server
        assert!(
            result.is_ok(),
            "Second attempt should succeed after recovery: {:?}",
            result.err()
        );

        // Verify new connection is Ready
        let handle = result.unwrap();
        assert_eq!(
            handle.state(),
            ConnectionState::Ready,
            "Recovered connection should be Ready"
        );

        // Verify cache contains the Ready connection
        {
            let connections = pool.connections.lock().await;
            let cached_handle = connections
                .get(&ConnectionKey::for_server("lua"))
                .expect("Should have cached handle");
            assert_eq!(
                cached_handle.state(),
                ConnectionState::Ready,
                "Cached handle should be Ready after recovery"
            );
        }
    }

    /// Test that send_didclose_notification sends notification without closing connection.
    ///
    /// After sending didClose, the connection should still be in Ready state and
    /// can be used for other requests.
    #[tokio::test]
    async fn send_didclose_notification_keeps_connection_open() {
        if !is_lua_ls_available() {
            return;
        }

        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let config = lua_ls_config();

        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        let host_position = tower_lsp_server::ls_types::Position {
            line: 3,
            character: 5,
        };

        // First, send a hover request to establish connection and open a virtual doc
        let result = pool
            .send_hover_request(
                "lua", // server_name
                &config,
                &host_uri,
                host_position,
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                TEST_ULID_LUA_0,
                RegionOffset::new(3, 0),
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(1)),
            )
            .await;
        assert!(result.is_ok(), "Hover request should succeed");

        // Get the virtual URI that was opened
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Send didClose notification (server_name matches the one used in send_hover_request)
        let result = pool
            .send_didclose_notification(&virtual_uri, &ConnectionKey::for_server("lua"))
            .await;
        assert!(
            result.is_ok(),
            "send_didclose_notification should succeed: {:?}",
            result.err()
        );

        // Verify connection is still Ready
        {
            let connections = pool.connections.lock().await;
            let handle = connections
                .get(&ConnectionKey::for_server("lua"))
                .expect("Connection should exist");
            assert_eq!(
                handle.state(),
                ConnectionState::Ready,
                "Connection should remain Ready after didClose"
            );
        }
    }

    /// Test that close_host_document sends didClose for all virtual documents.
    ///
    /// When a host document is closed, all its virtual documents should receive
    /// didClose notifications and be cleaned up from tracking structures.
    #[tokio::test]
    async fn close_host_document_sends_didclose_for_all_virtual_docs() {
        if !is_lua_ls_available() {
            return;
        }

        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let config = lua_ls_config();

        let host_uri = Url::parse("file:///project/doc.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;

        // First, send hover requests to establish connection and open virtual docs.
        // Positions must fall inside the virtual content's bounds (the dispatch
        // rejects positions past the region's content end) — the content is a
        // single line, so the position sits on each region's start line.
        let result = pool
            .send_hover_request(
                "lua", // server_name
                &config,
                &host_uri,
                tower_lsp_server::ls_types::Position {
                    line: 3,
                    character: 5,
                },
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                TEST_ULID_LUA_0,
                RegionOffset::new(3, 0), // single-line region at line 3, virtual line = 0
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(1)),
            )
            .await;
        assert!(result.is_ok(), "First hover request should succeed");

        let result = pool
            .send_hover_request(
                "lua", // server_name
                &config,
                &host_uri,
                tower_lsp_server::ls_types::Position {
                    line: 7,
                    character: 5,
                },
                super::super::protocol::region_host_end("print('world')", &RegionOffset::new(7, 0)),
                "lua",
                TEST_ULID_LUA_1,
                RegionOffset::new(7, 0), // single-line region at line 7, virtual line = 0
                &RequestText::detached("print('world')"),
                Some(UpstreamId::Number(2)),
            )
            .await;
        assert!(result.is_ok(), "Second hover request should succeed");

        // Close the host document
        let closed_docs = pool.close_host_document(&host_uri).await;

        // Verify we got back the closed docs
        assert_eq!(closed_docs.len(), 2, "Should return 2 closed docs");

        // Verify documents are no longer tracked as opened
        for doc in &closed_docs {
            assert!(
                !pool.is_document_opened(&doc.virtual_uri),
                "Document should no longer be tracked as opened: {}",
                doc.virtual_uri.to_uri_string()
            );
        }

        // Verify connection is still Ready (not closed)
        {
            let connections = pool.connections.lock().await;
            let handle = connections
                .get(&ConnectionKey::for_server("lua"))
                .expect("Connection should exist");
            assert_eq!(
                handle.state(),
                ConnectionState::Ready,
                "Connection should remain Ready after close_host_document"
            );
        }
    }

    /// A position past the region's content end must abort at the dispatch
    /// boundary: synthetic null result, and no virtual document opened on the
    /// downstream server. Pins the trailing bound at the pool level — the
    /// single-line content ends at host (3, 14), so (3, 20) has no virtual
    /// coordinate. Without the bound, the request would forward a
    /// beyond-EOF position and open the virtual document as a side effect.
    #[tokio::test]
    async fn position_past_region_end_aborts_without_opening_virtual_doc() {
        if !is_lua_ls_available() {
            return;
        }

        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let config = lua_ls_config();

        let host_uri = Url::parse("file:///project/past_end.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;

        let result = pool
            .send_hover_request(
                "lua",
                &config,
                &host_uri,
                tower_lsp_server::ls_types::Position {
                    line: 3,
                    character: 20,
                },
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                TEST_ULID_LUA_0,
                RegionOffset::new(3, 0),
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(1)),
            )
            .await;
        let hover = result.expect("past-end hover must not error");
        assert!(
            hover.is_none(),
            "past-end hover must produce the synthetic null result"
        );

        let closed_docs = pool.close_host_document(&host_uri).await;
        assert!(
            closed_docs.is_empty(),
            "no virtual document may be opened for a past-end request, got {}",
            closed_docs.len()
        );
    }

    /// prepareRename's rename-only capability fallback must not report a
    /// past-end position as renameable: the trailing bound runs before the
    /// fallback, so a caret past the region's content end yields None — a
    /// phantom `DefaultBehavior` would win preferred aggregation and mask
    /// real results from lower-priority layers.
    #[tokio::test]
    async fn prepare_rename_capability_fallback_respects_region_bounds() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let config = lua_ls_config();
        let host_uri = Url::parse("file:///project/prepare_rename.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;

        // Ready fake connection advertising rename WITHOUT prepareRename —
        // the shape that takes the DefaultBehavior shortcut.
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;
        handle.set_server_capabilities(tower_lsp_server::ls_types::ServerCapabilities {
            rename_provider: Some(tower_lsp_server::ls_types::OneOf::Left(true)),
            ..Default::default()
        });
        pool.insert_connection(handle).await;

        // Single-line content ends at host (3, 14); (3, 20) is past it.
        let result = pool
            .send_prepare_rename_request(
                "lua",
                &config,
                &host_uri,
                tower_lsp_server::ls_types::Position {
                    line: 3,
                    character: 20,
                },
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                TEST_ULID_LUA_0,
                RegionOffset::new(3, 0),
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(1)),
            )
            .await;
        assert!(
            matches!(result, Ok(None)),
            "a past-end caret must not be reported renameable, got {result:?}"
        );
    }

    /// Test that forward_didchange_to_opened_docs completes quickly with channel-based sending.
    ///
    /// ls-bridge-message-ordering: Channel-based sends via try_send() are non-blocking.
    /// This verifies forward_didchange_to_opened_docs returns promptly.
    #[tokio::test]
    async fn forward_didchange_is_non_blocking() {
        use super::super::protocol::VirtualDocumentUri;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();

        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        // Simulate successful didOpen by registering the document
        pool.register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("lua"), Arc::clone(&handle));

        // ls-bridge-message-ordering: No need to hold a writer lock - sends are channel-based and non-blocking
        use crate::lsp::bridge::coordinator::BridgeInjection;
        let injections = vec![BridgeInjection {
            language: "lua".to_string(),
            region_id: TEST_ULID_LUA_0.to_string(),
            content: "local x = 42".to_string(),
            held: false,
            prepared: None,
        }];

        let start = Instant::now();
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.forward_didchange_to_opened_docs(&host_uri, 1, &injections)
            .await;
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "forward_didchange_to_opened_docs should complete quickly (channel-based sends are non-blocking)"
        );
    }

    // ========================================
    // ensure_document_opened tests
    // ========================================
    // Atomic claim logic tests (try_claim_for_open) live in document_tracker.rs.
    // These integration tests verify ensure_document_opened I/O behavior:
    // - Writing didOpen notification to downstream
    // - Post-condition: document marked as opened
    // - Rollback on send failure

    /// Test that ensure_document_opened sends didOpen when document is not yet opened.
    ///
    /// Happy path: Document not opened → try_claim_for_open succeeds
    /// → sends didOpen → marks document as opened.
    #[tokio::test]
    async fn ensure_document_opened_sends_didopen_for_new_document() {
        use super::super::protocol::VirtualDocumentUri;
        use tokio::sync::mpsc;

        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let virtual_content = "print('hello')";

        // Create a channel-based sender (same as production code path)
        let (mut sender, mut rx) = mpsc::channel::<OutboundMessage>(16);

        // Before ensure_document_opened, document should not be marked as opened
        assert!(
            !pool.is_document_opened(&virtual_uri),
            "Document should not be opened initially"
        );

        // Call ensure_document_opened
        let result = pool
            .ensure_document_opened(
                &mut sender,
                &host_uri,
                &virtual_uri,
                virtual_content,
                &ConnectionKey::for_server("lua"),
            )
            .await;

        // Should succeed
        assert!(result.is_ok(), "ensure_document_opened should succeed");

        // After ensure_document_opened, document should be marked as opened
        assert!(
            pool.is_document_opened(&virtual_uri),
            "Document should be marked as opened after ensure_document_opened"
        );

        // Verify that a didOpen notification was queued
        let msg = rx.try_recv().expect("should have queued didOpen");
        match msg {
            OutboundMessage::Untracked(payload) => {
                assert_eq!(
                    payload["method"], "textDocument/didOpen",
                    "Should be didOpen notification"
                );
            }
            _ => panic!("Expected Notification, got Request"),
        }
    }

    #[tokio::test]
    async fn ensure_document_opened_uses_edit_that_arrived_while_server_was_starting() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/stale-open.md").unwrap();
        let host_uri_lsp = url_to_uri(&host_uri);
        let virtual_uri = VirtualDocumentUri::new(&host_uri_lsp, "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua");

        pool.open_host_incarnation(&host_uri, 1).await;
        pool.forward_didchange_to_opened_docs(
            &host_uri,
            1,
            &[super::super::coordinator::BridgeInjection {
                language: "lua".to_string(),
                region_id: TEST_ULID_LUA_0.to_string(),
                content: "print('current')".to_string(),
                held: false,
                prepared: None,
            }],
        )
        .await;

        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            "print('stale')",
            &connection_key,
        )
        .await
        .unwrap();

        let OutboundMessage::Untracked(message) = rx.try_recv().unwrap() else {
            panic!("didOpen must be an untracked notification");
        };
        assert_eq!(
            message["params"]["textDocument"]["text"],
            "print('current')"
        );
    }

    #[tokio::test]
    async fn snapshot_open_ignores_a_lagging_forwarded_content_cache() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/snapshot-open.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.forward_didchange_to_opened_docs(
            &host_uri,
            1,
            &[super::super::coordinator::BridgeInjection {
                language: "lua".into(),
                region_id: TEST_ULID_LUA_0.into(),
                content: "print('previous')".into(),
                held: false,
                prepared: None,
            }],
        )
        .await;
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        pool.ensure_document_opened_from_snapshot(
            &mut sender,
            &host_uri,
            &virtual_uri,
            "print('resolved')",
            &key,
        )
        .await
        .unwrap();
        let OutboundMessage::Untracked(message) = rx.try_recv().unwrap() else {
            panic!("didOpen must be an untracked notification");
        };
        assert_eq!(message["method"], "textDocument/didOpen");
        assert_eq!(
            message["params"]["textDocument"]["text"], "print('resolved')",
            "a validated repair snapshot is newer than the not-yet-forwarded cache"
        );
    }

    #[tokio::test]
    async fn snapshot_repair_updates_a_document_another_request_already_opened() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/already-open-repair.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        pool.ensure_document_opened(&mut sender, &host_uri, &virtual_uri, "old", &key)
            .await
            .unwrap();
        let OutboundMessage::Untracked(open) = rx.try_recv().unwrap() else {
            panic!("expected didOpen");
        };
        assert_eq!(open["params"]["textDocument"]["text"], "old");
        pool.ensure_document_opened_from_snapshot(
            &mut sender,
            &host_uri,
            &virtual_uri,
            "current",
            &key,
        )
        .await
        .unwrap();
        let OutboundMessage::Untracked(change) =
            rx.try_recv().expect("repair must enqueue the current text")
        else {
            panic!("expected didChange");
        };
        assert_eq!(change["method"], "textDocument/didChange");
        assert_eq!(change["params"]["textDocument"]["version"], 2);
        assert_eq!(change["params"]["contentChanges"][0]["text"], "current");
        pool.ensure_document_opened_from_snapshot(
            &mut sender,
            &host_uri,
            &virtual_uri,
            "current",
            &key,
        )
        .await
        .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "a repaired snapshot must not be resent unchanged"
        );
    }

    #[tokio::test]
    async fn snapshot_repair_retries_content_after_a_full_queue() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/retry-repair.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        pool.ensure_document_opened(&mut sender, &host_uri, &virtual_uri, "old", &key)
            .await
            .unwrap();
        let error = pool
            .ensure_document_opened_from_snapshot(
                &mut sender,
                &host_uri,
                &virtual_uri,
                "current",
                &key,
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        let OutboundMessage::Untracked(open) = rx.try_recv().unwrap() else {
            panic!("expected didOpen");
        };
        assert_eq!(open["method"], "textDocument/didOpen");
        pool.ensure_document_opened_from_snapshot(
            &mut sender,
            &host_uri,
            &virtual_uri,
            "current",
            &key,
        )
        .await
        .unwrap();
        let OutboundMessage::Untracked(change) = rx.try_recv().unwrap() else {
            panic!("expected didChange on retry");
        };
        assert_eq!(change["method"], "textDocument/didChange");
        assert_eq!(change["params"]["contentChanges"][0]["text"], "current");
    }

    /// One server and one block, for the rule that decides what goes out ahead
    /// of a request.
    struct RequestTextRule {
        pool: LanguageServerPool,
        host_uri: Url,
        virtual_uri: VirtualDocumentUri,
        key: ConnectionKey,
        sender: tokio::sync::mpsc::Sender<OutboundMessage>,
        queue: tokio::sync::mpsc::Receiver<OutboundMessage>,
    }

    /// Whether the document has moved past a request's revision.
    #[derive(Clone, Copy)]
    enum Revision {
        Current,
        Superseded,
    }
    use Revision::{Current, Superseded};

    impl RequestTextRule {
        async fn new(queue_capacity: usize) -> Self {
            let pool = LanguageServerPool::new();
            let host_uri = Url::parse("file:///test/request-text.md").unwrap();
            pool.open_host_incarnation(&host_uri, 1).await;
            let virtual_uri =
                VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
            let (sender, queue) = tokio::sync::mpsc::channel(queue_capacity);
            Self {
                pool,
                host_uri,
                virtual_uri,
                key: ConnectionKey::for_server("lua"),
                sender,
                queue,
            }
        }

        /// Prepare the server for a request made for `text`: whether the
        /// request may go out, and what was queued ahead of it.
        async fn request(
            &mut self,
            text: &str,
            revision: Revision,
        ) -> (Result<(), io::ErrorKind>, Vec<String>) {
            let superseded = match revision {
                Current => CancelToken::default(),
                Superseded => CancelToken::already_cancelled(),
            };
            let outcome = self
                .pool
                .ensure_document_holds_request_text(
                    &mut self.sender,
                    &self.host_uri,
                    &self.virtual_uri,
                    &RequestText::new(text.to_owned(), superseded),
                    None,
                    &self.key,
                )
                .await
                .map_err(|error| error.kind());
            (outcome, self.drain())
        }

        async fn make_server_hold(&mut self, text: &str) {
            assert_eq!(self.request(text, Current).await.0, Ok(()));
        }

        fn drain(&mut self) -> Vec<String> {
            let mut queued = Vec::new();
            while let Ok(OutboundMessage::Untracked(message)) = self.queue.try_recv() {
                let params = &message["params"];
                let text = params["contentChanges"][0]["text"]
                    .as_str()
                    .or(params["textDocument"]["text"].as_str())
                    .expect("a message that carries text");
                queued.push(format!("{} {text}", message["method"].as_str().unwrap()));
            }
            queued
        }
    }

    fn sent(messages: &[&str]) -> (Result<(), io::ErrorKind>, Vec<String>) {
        (Ok(()), messages.iter().map(|m| m.to_string()).collect())
    }

    fn refused() -> (Result<(), io::ErrorKind>, Vec<String>) {
        (Err(io::ErrorKind::NotConnected), Vec::new())
    }

    const OPEN_A: &str = "textDocument/didOpen A";
    const CHANGE_A: &str = "textDocument/didChange A";
    const CHANGE_B: &str = "textDocument/didChange B";

    #[tokio::test]
    async fn a_request_brings_the_server_to_its_text_once() {
        let mut rule = RequestTextRule::new(4).await;
        assert_eq!(rule.request("A", Current).await, sent(&[OPEN_A]));
        assert_eq!(rule.request("A", Current).await, sent(&[]));
        assert_eq!(rule.request("B", Current).await, sent(&[CHANGE_B]));
        assert_eq!(rule.request("B", Current).await, sent(&[]));
    }

    #[tokio::test]
    async fn a_late_request_neither_takes_the_server_back_nor_goes_out() {
        let mut rule = RequestTextRule::new(4).await;
        rule.make_server_hold("A").await;
        rule.make_server_hold("B").await;
        assert_eq!(rule.request("A", Superseded).await, refused());
        assert_eq!(
            rule.request("B", Current).await,
            sent(&[]),
            "the refused request left the server's text alone"
        );
    }

    /// The text decides before the age does: a late request goes out when the
    /// server holds just what it was made for.
    #[tokio::test]
    async fn an_undone_edit_is_judged_by_its_text() {
        let mut rule = RequestTextRule::new(4).await;
        rule.make_server_hold("A").await;
        // A -> B -> A before anything was forwarded.
        assert_eq!(rule.request("B", Superseded).await, refused());
        assert_eq!(rule.request("A", Superseded).await, sent(&[]));
        // B reaches the server, then the undo that is not forwarded yet.
        assert_eq!(rule.request("B", Current).await, sent(&[CHANGE_B]));
        assert_eq!(rule.request("A", Current).await, sent(&[CHANGE_A]));
        assert_eq!(rule.request("B", Superseded).await, refused());
    }

    /// A dropped `didChange` leaves the server with the text it had. The next
    /// request for the current text sends it again, without waiting for an
    /// edit; a late one still goes out for the text the server kept.
    #[tokio::test]
    async fn a_dropped_did_change_is_repaired_by_the_next_current_request() {
        let mut rule = RequestTextRule::new(1).await;
        rule.make_server_hold("A").await;
        let filler = serde_json::json!({
            "method": "filler", "params": { "textDocument": { "text": "" } }
        });
        rule.sender
            .try_send(OutboundMessage::Untracked(filler))
            .unwrap();
        assert_eq!(
            rule.request("B", Current).await,
            (Err(io::ErrorKind::WouldBlock), vec!["filler ".to_owned()]),
            "a request does not go out behind a didChange that was dropped"
        );
        assert_eq!(rule.request("A", Superseded).await, sent(&[]));
        assert_eq!(rule.request("B", Current).await, sent(&[CHANGE_B]));
    }

    #[tokio::test]
    async fn a_document_is_opened_with_the_text_of_a_current_request() {
        let mut rule = RequestTextRule::new(4).await;
        // The forward pass for the current text A has not run yet.
        rule.pool
            .record_latest_virtual_content(&rule.host_uri, 1, "lua", TEST_ULID_LUA_0, "older");
        assert_eq!(rule.request("A", Current).await, sent(&[OPEN_A]));
    }

    #[tokio::test]
    async fn a_document_is_not_opened_for_text_known_to_be_old() {
        let mut rule = RequestTextRule::new(4).await;
        rule.pool
            .record_latest_virtual_content(&rule.host_uri, 1, "lua", TEST_ULID_LUA_0, "A");
        assert_eq!(rule.request("older", Superseded).await, refused());
        assert!(
            rule.pool
                .document_tracker
                .open_claim_waiter(&rule.virtual_uri, &rule.key)
                .is_none(),
            "the refused request gave its claim back"
        );
        assert_eq!(rule.request("A", Current).await, sent(&[OPEN_A]));
    }

    /// Nothing says that the block itself changed. If it did and is still there,
    /// the edit will be forwarded to the document opened here.
    #[tokio::test]
    async fn a_document_is_opened_for_a_late_request_when_no_newer_text_is_known() {
        let mut rule = RequestTextRule::new(4).await;
        assert_eq!(rule.request("A", Superseded).await, sent(&[OPEN_A]));

        let mut rule = RequestTextRule::new(4).await;
        rule.pool
            .record_latest_virtual_content(&rule.host_uri, 1, "lua", TEST_ULID_LUA_0, "A");
        assert_eq!(rule.request("A", Superseded).await, sent(&[OPEN_A]));
    }

    impl RequestTextRule {
        async fn preparing() -> Self {
            let mut rule = Self::new(4).await;
            rule.pool = LanguageServerPool::preparing();
            rule.pool.open_host_incarnation(&rule.host_uri, 1).await;
            rule
        }

        /// [`Self::request`] for the text a peer prepared from `virtual_text`,
        /// which it indents by two columns less.
        async fn request_prepared(
            &mut self,
            virtual_text: &str,
            map: &Arc<crate::lsp::bridge::protocol::PreparedMap>,
            revision: Revision,
        ) -> (Result<(), io::ErrorKind>, Vec<String>) {
            let superseded = match revision {
                Current => CancelToken::default(),
                Superseded => CancelToken::already_cancelled(),
            };
            let outcome = self
                .pool
                .ensure_document_holds_request_text(
                    &mut self.sender,
                    &self.host_uri,
                    &self.virtual_uri,
                    &RequestText::new(&virtual_text[2..], superseded),
                    Some(map),
                    &self.key,
                )
                .await
                .map_err(|error| error.kind());
            (outcome, self.drain())
        }

        /// What the lifecycle pass last resolved for the block.
        fn forwarded<'a>(&self, text: impl Into<SentText<'a>>) {
            self.pool.record_latest_virtual_content(
                &self.host_uri,
                1,
                "lua",
                TEST_ULID_LUA_0,
                text,
            );
        }
    }

    /// The prepared text of a request never equals the virtual text that was
    /// forwarded, though nothing was edited: what is compared is the virtual
    /// text both come from.
    #[tokio::test]
    async fn a_document_is_opened_for_a_late_prepared_request_made_from_the_forwarded_text() {
        let mut rule = RequestTextRule::preparing().await;
        rule.forwarded("  A");
        let map = dedent_map("  A");
        assert_eq!(
            rule.request_prepared("  A", &map, Superseded).await,
            sent(&[OPEN_A])
        );

        let mut rule = RequestTextRule::preparing().await;
        let again = dedent_map("  A");
        rule.forwarded(SentText {
            text: "A",
            map: Some(&again),
        });
        assert_eq!(
            rule.request_prepared("  A", &map, Superseded).await,
            sent(&[OPEN_A])
        );
    }

    #[tokio::test]
    async fn a_document_is_not_opened_for_a_prepared_text_known_to_be_old() {
        let old = dedent_map("  old");
        let new = dedent_map("   A");
        let mut rule = RequestTextRule::preparing().await;
        rule.forwarded(SentText {
            text: " A",
            map: Some(&new),
        });
        assert_eq!(
            rule.request_prepared("  old", &old, Superseded).await,
            refused()
        );
        assert!(
            rule.pool
                .document_tracker
                .open_claim_waiter(&rule.virtual_uri, &rule.key)
                .is_none(),
            "the refused request gave its claim back"
        );

        // Prepared into the same text, but from another virtual text.
        let same_text = dedent_map("\t A");
        let mut rule = RequestTextRule::preparing().await;
        rule.forwarded(SentText {
            text: "A",
            map: Some(&same_text),
        });
        let map = dedent_map("  A");
        assert_eq!(
            rule.request_prepared("  A", &map, Superseded).await,
            refused()
        );
    }

    /// The pass that forwards the current text has not run yet, however late
    /// the older text was recorded.
    #[tokio::test]
    async fn a_document_is_opened_with_the_prepared_text_of_a_current_request() {
        let map = dedent_map("  A");
        let mut rule = RequestTextRule::preparing().await;
        rule.forwarded("  older");
        assert_eq!(
            rule.request_prepared("  A", &map, Current).await,
            sent(&[OPEN_A])
        );
    }

    /// Of two answers a peer gave for one virtual text, the request's token
    /// does not tell the newer: only the lifecycle pass sends an open document
    /// a prepared text, and the request is queued only if the server holds it.
    #[tokio::test]
    async fn a_prepared_request_sends_no_text_to_an_open_document() {
        let old = dedent_map("  old");
        let map = dedent_map("  A");
        let mut rule = RequestTextRule::preparing().await;
        assert_eq!(
            rule.request_prepared("  old", &old, Current).await,
            sent(&["textDocument/didOpen old"])
        );
        for revision in [Current, Superseded] {
            assert_eq!(
                rule.request_prepared("  A", &map, revision).await,
                sent(&[])
            );
        }
        let held = rule
            .pool
            .held_text(&rule.virtual_uri.to_uri_string(), &rule.key)
            .unwrap();
        assert_eq!(held.fingerprint, content_fingerprint("old"));
    }

    /// Text as is does not replace a prepared text, not even an equal one:
    /// the lifecycle pass says when the pair has lost its peer.
    #[tokio::test]
    async fn a_request_as_is_does_not_replace_a_prepared_text() {
        let map = dedent_map("  A");
        let mut rule = RequestTextRule::preparing().await;
        assert_eq!(
            rule.request_prepared("  A", &map, Current).await,
            sent(&[OPEN_A])
        );
        for text in ["  A", "A", "B"] {
            assert_eq!(rule.request(text, Current).await, refused(), "{text:?}");
        }
    }

    /// To a forward pass, nothing to send means that the server is up to date.
    /// Here it must not: the document's `didClose` is about to be queued.
    #[tokio::test]
    async fn a_request_fails_when_its_document_is_being_closed() {
        let mut rule = RequestTextRule::new(4).await;
        rule.make_server_hold("A").await;
        rule.pool.remove_host_virtual_docs(&rule.host_uri).await;
        let generation = rule.pool.document_connection_generation(&rule.key);
        let outcome = rule
            .pool
            .bring_open_document_to_request_text(
                &mut rule.sender,
                &rule.virtual_uri,
                &RequestText::new("A".to_owned(), CancelToken::default()),
                &rule.key,
                generation,
            )
            .await
            .map_err(|error| error.kind());
        assert_eq!((outcome, rule.drain()), refused());
    }

    /// The text a didOpen sent, from what `rx` received.
    fn opened_text(rx: &mut tokio::sync::mpsc::Receiver<OutboundMessage>) -> String {
        let Some(OutboundMessage::Untracked(payload)) = rx.try_recv().ok() else {
            panic!("a didOpen was queued");
        };
        payload["params"]["textDocument"]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// A map dedenting `virtual_text`'s first line by two columns.
    fn dedent_map(virtual_text: &str) -> Arc<crate::lsp::bridge::protocol::PreparedMap> {
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let answer = serde_json::from_value(serde_json::json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap()
        .map
    }

    /// [`dedent_map`] for `input` of the lua region of `host_uri`, as the
    /// registry gives it out: what revokes it is shared with every answer
    /// for that input.
    fn answered_map(
        pool: &LanguageServerPool,
        host_uri: &Url,
        input: u64,
    ) -> Arc<crate::lsp::bridge::protocol::PreparedMap> {
        let mut map = dedent_map("  x = 1");
        let fresh = Arc::get_mut(&mut map).unwrap();
        fresh.set_input(input);
        pool.prepare_failures_for_test()
            .share_for_test(host_uri, "lua", TEST_ULID_LUA_0, fresh);
        map
    }

    #[tokio::test]
    async fn a_lazy_open_sends_a_newer_prepared_text_and_otherwise_the_forwarded_one() {
        let pool = LanguageServerPool::preparing();
        let host_uri = Url::parse("file:///test/lazy-open-order.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;

        // Forwarded as is before the request's answer was taken: the
        // prepared request opens with its own text, under its map.
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "  x = 1");
        let map = dedent_map("  x = 1");
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            SentText {
                text: "x = 1",
                map: Some(&map),
            },
            &key,
        )
        .await
        .unwrap();
        assert_eq!(opened_text(&mut rx), "x = 1");
        let held = pool.held_text(&virtual_uri.to_uri_string(), &key).unwrap();
        assert!(Arc::ptr_eq(held.map.as_ref().unwrap(), &map));

        // A request built as is opens with the forwarded text, as on any
        // unprepared path.
        let other = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_1);
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_1, "print('new')");
        pool.ensure_document_opened(&mut sender, &host_uri, &other, "print('old')", &key)
            .await
            .unwrap();
        assert_eq!(opened_text(&mut rx), "print('new')");
    }

    #[tokio::test]
    async fn a_prepared_open_takes_a_text_forwarded_after_its_answer_was_taken() {
        let pool = LanguageServerPool::preparing();
        let host_uri = Url::parse("file:///test/lazy-open-newer.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        // The request's answer was taken, then the lifecycle pass forwarded
        // the text as is (its pair lost its peer since, say).
        let map = dedent_map("  x = 1");
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "  x = 2");
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            SentText {
                text: "x = 1",
                map: Some(&map),
            },
            &key,
        )
        .await
        .unwrap();
        assert_eq!(opened_text(&mut rx), "  x = 2");
        assert!(
            pool.held_text(&virtual_uri.to_uri_string(), &key)
                .unwrap()
                .map
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_held_region_opens_with_a_prepared_request_text_over_a_newer_one_as_is() {
        let pool = LanguageServerPool::preparing();
        // The prepare layer's table, which holds are kept in.
        pool.prepare_failures_for_test();
        let host_uri = Url::parse("file:///test/lazy-open-held-newer.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        // A request's answer taken; the pair then lost its peer (the text
        // forwarded as is) and regained one (the region held again).
        let map = dedent_map("  x = 1");
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "  x = 1");
        pool.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            SentText {
                text: "x = 1",
                map: Some(&map),
            },
            &key,
        )
        .await
        .unwrap();
        assert_eq!(opened_text(&mut rx), "x = 1");
    }

    /// A region the lifecycle pass holds while a lazy open awaits its claim
    /// is not opened as is: the pass's close sweep finds only registered
    /// documents, and this one registers after the sweep ran.
    #[tokio::test]
    async fn a_region_held_while_its_open_awaits_its_claim_is_not_opened_as_is() {
        let pool = Arc::new(LanguageServerPool::preparing());
        // The prepare layer's table, which holds are kept in.
        pool.prepare_failures_for_test();
        let host_uri = Url::parse("file:///test/lazy-open-held-late.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "  x = 1");
        let (sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        let versions = pool
            .document_tracker
            .lock_document_versions_for_test()
            .await;
        let open = {
            let pool = Arc::clone(&pool);
            let host_uri = host_uri.clone();
            let virtual_uri = virtual_uri.clone();
            let key = key.clone();
            tokio::spawn(async move {
                let mut sender = sender;
                pool.ensure_document_opened(&mut sender, &host_uri, &virtual_uri, "  x = 1", &key)
                    .await
            })
        };
        // Past its first look, awaiting its claim.
        tokio::time::timeout(Duration::from_secs(1), async {
            while !pool
                .open_transition_locks
                .contains_key(&(key.clone(), virtual_uri.to_uri_string()))
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the open takes its transition");
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        // The pass holds the region; its sweep finds nothing registered.
        pool.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
        drop(versions);
        assert!(open.await.unwrap().is_err());
        assert!(rx.try_recv().is_err(), "nothing was sent as is");
        assert!(!pool.is_document_opened_on_connection(&virtual_uri, &key));
    }

    /// A region its peer failed is not opened lazily even with a request's
    /// prepared text: that text is from an answer the peer no longer gives.
    /// One merely pending is, as before.
    #[tokio::test]
    async fn a_region_its_peer_failed_is_not_opened_even_prepared() {
        let pool = LanguageServerPool::preparing();
        let host_uri = Url::parse("file:///test/lazy-open-failed.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "  x = 1");
        // The request's answer, taken before its peer failed the region.
        let map = answered_map(&pool, &host_uri, 1);
        pool.prepare_failures_for_test().hold_for_test(
            &host_uri,
            "lua",
            TEST_ULID_LUA_0,
            pool.prepare_epoch(),
            Some(crate::lsp::bridge::protocol::AnswerOrigin {
                taken: crate::lsp::bridge::protocol::next_presentation(),
                input: 1,
            }),
        );
        let prepared = SentText {
            text: "x = 1",
            map: Some(&map),
        };
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        assert!(
            pool.ensure_document_opened(&mut sender, &host_uri, &virtual_uri, prepared, &key)
                .await
                .is_err()
        );
        assert!(rx.try_recv().is_err(), "nothing was sent");
        // Pending again (a new epoch's attempt): an answer taken after the
        // failure opens it.
        pool.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
        pool.prepare_failures_for_test().hold_for_test(
            &host_uri,
            "lua",
            TEST_ULID_LUA_0,
            pool.prepare_epoch(),
            None,
        );
        let newer = answered_map(&pool, &host_uri, 1);
        let prepared = SentText {
            text: "x = 1",
            map: Some(&newer),
        };
        pool.ensure_document_opened(&mut sender, &host_uri, &virtual_uri, prepared, &key)
            .await
            .unwrap();
        assert_eq!(opened_text(&mut rx), "x = 1");
    }

    /// A lazy open substituting the newer cached text for a request's
    /// checks the text it sends: a cached answer its peer failed since is
    /// not opened, though the request's own answer stands.
    #[tokio::test]
    async fn a_lazy_open_does_not_send_a_cached_answer_its_peer_failed() {
        let pool = LanguageServerPool::preparing();
        let host_uri = Url::parse("file:///test/lazy-open-cached-failed.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        // The request's answer, for one input.
        let request = answered_map(&pool, &host_uri, 1);
        // A newer answer, for another input, cached by the lifecycle pass.
        let cached = answered_map(&pool, &host_uri, 2);
        pool.record_latest_virtual_content(
            &host_uri,
            1,
            "lua",
            TEST_ULID_LUA_0,
            SentText {
                text: "x = 1",
                map: Some(&cached),
            },
        );
        // Its peer failed that newer input since.
        pool.prepare_failures_for_test().hold_for_test(
            &host_uri,
            "lua",
            TEST_ULID_LUA_0,
            pool.prepare_epoch(),
            Some(crate::lsp::bridge::protocol::AnswerOrigin {
                taken: crate::lsp::bridge::protocol::next_presentation(),
                input: 2,
            }),
        );
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        let opened = pool
            .ensure_document_opened(
                &mut sender,
                &host_uri,
                &virtual_uri,
                SentText {
                    text: "x = 1",
                    map: Some(&request),
                },
                &key,
            )
            .await;
        assert!(opened.is_err());
        assert!(rx.try_recv().is_err(), "nothing was sent");
    }

    /// The same text prepared again under a new answer, alike in
    /// coordinates to one revoked since, replaces it in the lazy-open cache:
    /// a request on the new answer opens with it.
    #[tokio::test]
    async fn the_cache_takes_a_new_answer_alike_to_a_revoked_one() {
        let pool = LanguageServerPool::preparing();
        let host_uri = Url::parse("file:///test/lazy-open-recovered.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        let first = answered_map(&pool, &host_uri, 1);
        let record = |map| {
            pool.record_latest_virtual_content(
                &host_uri,
                1,
                "lua",
                TEST_ULID_LUA_0,
                SentText {
                    text: "x = 1",
                    map: Some(map),
                },
            )
        };
        record(&first);
        pool.prepare_failures_for_test().hold_for_test(
            &host_uri,
            "lua",
            TEST_ULID_LUA_0,
            pool.prepare_epoch(),
            Some(crate::lsp::bridge::protocol::AnswerOrigin {
                taken: crate::lsp::bridge::protocol::next_presentation(),
                input: 1,
            }),
        );
        assert!(first.revoked());
        let second = answered_map(&pool, &host_uri, 1);
        assert!(!second.revoked());
        record(&second);
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            SentText {
                text: "x = 1",
                map: Some(&second),
            },
            &key,
        )
        .await
        .unwrap();
        assert_eq!(opened_text(&mut rx), "x = 1");
    }

    /// The lazy-open cache takes an older answer for another input (an
    /// undo back to a text answered before the edit): the rule against
    /// moving backwards is per input.
    #[tokio::test]
    async fn the_cache_takes_an_older_answer_for_another_input() {
        let pool = LanguageServerPool::preparing();
        let host_uri = Url::parse("file:///test/lazy-open-undo.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        let undone = answered_map(&pool, &host_uri, 1);
        let edited = answered_map(&pool, &host_uri, 2);
        let record = |map| {
            pool.record_latest_virtual_content(
                &host_uri,
                1,
                "lua",
                TEST_ULID_LUA_0,
                SentText {
                    text: "x = 1",
                    map: Some(map),
                },
            )
        };
        record(&edited);
        record(&undone);
        // The edited input failing revokes nothing the undo holds.
        pool.prepare_failures_for_test().hold_for_test(
            &host_uri,
            "lua",
            TEST_ULID_LUA_0,
            pool.prepare_epoch(),
            Some(crate::lsp::bridge::protocol::AnswerOrigin {
                taken: crate::lsp::bridge::protocol::next_presentation(),
                input: 2,
            }),
        );
        assert!(edited.revoked());
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            SentText {
                text: "x = 1",
                map: Some(&undone),
            },
            &key,
        )
        .await
        .unwrap();
        assert_eq!(opened_text(&mut rx), "x = 1");
    }

    /// The lazy-open cache never moves back to an older answer alike in
    /// coordinates (one a stale pass records): revoked alone later, it
    /// would refuse a request on the newer answer that stands.
    #[tokio::test]
    async fn the_cache_keeps_a_newer_answer_over_an_older_alike_one() {
        let pool = LanguageServerPool::preparing();
        let host_uri = Url::parse("file:///test/lazy-open-older.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        let older = answered_map(&pool, &host_uri, 1);
        let newer = answered_map(&pool, &host_uri, 1);
        let record = |map| {
            pool.record_latest_virtual_content(
                &host_uri,
                1,
                "lua",
                TEST_ULID_LUA_0,
                SentText {
                    text: "x = 1",
                    map: Some(map),
                },
            )
        };
        record(&newer);
        record(&older);
        // A failure taken between the two answers revokes the older only.
        pool.prepare_failures_for_test().hold_for_test(
            &host_uri,
            "lua",
            TEST_ULID_LUA_0,
            pool.prepare_epoch(),
            Some(crate::lsp::bridge::protocol::AnswerOrigin {
                taken: older.built() + 1,
                input: 1,
            }),
        );
        assert!(older.revoked());
        assert!(!newer.revoked());
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            SentText {
                text: "x = 1",
                map: Some(&newer),
            },
            &key,
        )
        .await
        .unwrap();
        assert_eq!(opened_text(&mut rx), "x = 1");
    }

    /// Nor to an older answer for the same input with another text (a
    /// save looked up before the epoch moved, recording after a request
    /// opened with the newer one): a request on the newer answer opens
    /// with its text, not the older one.
    #[tokio::test]
    async fn the_cache_keeps_a_newer_answer_over_an_older_one_of_another_text() {
        let pool = LanguageServerPool::preparing();
        let host_uri = Url::parse("file:///test/lazy-open-older-text.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        let older = answered_map(&pool, &host_uri, 1);
        let newer = answered_map(&pool, &host_uri, 1);
        let record = |text, map| {
            pool.record_latest_virtual_content(
                &host_uri,
                1,
                "lua",
                TEST_ULID_LUA_0,
                SentText {
                    text,
                    map: Some(map),
                },
            )
        };
        record("x = 2", &newer);
        record("x = 1", &older);
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            SentText {
                text: "x = 2",
                map: Some(&newer),
            },
            &key,
        )
        .await
        .unwrap();
        assert_eq!(opened_text(&mut rx), "x = 2");
    }

    /// Nor does the older answer make the newer one's text look recorded
    /// since: a request on an answer for a later input, taken after the
    /// newer text was recorded, opens with its own text, not the cache.
    #[tokio::test]
    async fn an_older_answer_leaves_when_the_cache_was_recorded() {
        let pool = LanguageServerPool::preparing();
        let host_uri = Url::parse("file:///test/lazy-open-older-stamp.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        let older = answered_map(&pool, &host_uri, 1);
        let newer = answered_map(&pool, &host_uri, 1);
        let record = |text, map| {
            pool.record_latest_virtual_content(
                &host_uri,
                1,
                "lua",
                TEST_ULID_LUA_0,
                SentText {
                    text,
                    map: Some(map),
                },
            )
        };
        record("x = 2", &newer);
        let later = answered_map(&pool, &host_uri, 2);
        record("x = 1", &older);
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            SentText {
                text: "x = 3",
                map: Some(&later),
            },
            &key,
        )
        .await
        .unwrap();
        assert_eq!(opened_text(&mut rx), "x = 3");
    }

    /// A resolve's note of the text its connection held: unchanged until
    /// another text is recorded; never taken without the prepare layer.
    #[tokio::test]
    async fn a_held_note_tells_a_text_recorded_since() {
        let host_uri = Url::parse("file:///test/held-note.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let key = ConnectionKey::for_server("lua");
        let pool = LanguageServerPool::preparing();
        pool.record_sent_for_test(&virtual_uri, &key, SentText::from("  a"));
        let note = pool.note_held(&uri, &key);
        assert!(pool.held_unchanged(&note));
        let map = dedent_map("  a");
        pool.record_sent_for_test(
            &virtual_uri,
            &key,
            SentText {
                text: "a",
                map: Some(&map),
            },
        );
        assert!(!pool.held_unchanged(&note));
        // Noted while a prepared text is held: the item's text as is is not.
        let note = pool.note_held(&uri, &key);
        assert!(!pool.held_unchanged(&note));
        let plain = LanguageServerPool::new();
        plain.record_sent_for_test(&virtual_uri, &key, SentText::from("  a"));
        let note = plain.note_held(&uri, &key);
        plain.record_sent_for_test(&virtual_uri, &key, SentText::from("  b"));
        assert!(plain.held_unchanged(&note), "nothing noted flag off");
    }

    #[tokio::test]
    async fn a_text_as_is_is_refused_over_a_prepared_or_held_region() {
        let pool = LanguageServerPool::preparing();
        // The prepare layer's table, which holds are kept in.
        pool.prepare_failures_for_test();
        let host_uri = Url::parse("file:///test/refuse-as-is.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.register_opened_document(&host_uri, &virtual_uri, &key)
            .await;
        assert!(!pool.refuses_text_as_is(&host_uri, &virtual_uri, &key));
        pool.record_sent_for_test(&virtual_uri, &key, SentText::from("  x = 1"));
        assert!(
            !pool.refuses_text_as_is(&host_uri, &virtual_uri, &key),
            "held as is"
        );
        // Held for its peer.
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "  x = 1");
        pool.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
        assert!(pool.refuses_text_as_is(&host_uri, &virtual_uri, &key));
        // Holding a prepared text of it.
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "  x = 1");
        assert!(
            !pool.refuses_text_as_is(&host_uri, &virtual_uri, &key),
            "released"
        );
        let map = dedent_map("  x = 1");
        pool.record_sent_for_test(
            &virtual_uri,
            &key,
            SentText {
                text: "x = 1",
                map: Some(&map),
            },
        );
        assert!(pool.refuses_text_as_is(&host_uri, &virtual_uri, &key));
        // Without the prepare layer, nothing is.
        let plain = LanguageServerPool::new();
        assert!(!plain.refuses_text_as_is(&host_uri, &virtual_uri, &key));
    }

    /// A snapshot open (an eager open checked against the host's revision)
    /// is refused like any other once the lifecycle pass holds its region:
    /// the hold can come after the snapshot was taken without moving the
    /// host's revision (an epoch move gaining the pair its peer).
    #[tokio::test]
    async fn a_snapshot_open_of_a_held_region_is_refused_as_is() {
        let pool = LanguageServerPool::preparing();
        // The prepare layer's table, which holds are kept in.
        pool.prepare_failures_for_test();
        let host_uri = Url::parse("file:///test/snapshot-open-held.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        assert!(
            pool.ensure_document_opened_from_snapshot(
                &mut sender,
                &host_uri,
                &virtual_uri,
                "  x = 1",
                &key
            )
            .await
            .is_err()
        );
        assert!(rx.try_recv().is_err(), "nothing was sent as is");
        // A prepared snapshot opens it.
        let map = dedent_map("  x = 1");
        pool.ensure_document_opened_from_snapshot(
            &mut sender,
            &host_uri,
            &virtual_uri,
            SentText {
                text: "x = 1",
                map: Some(&map),
            },
            &key,
        )
        .await
        .unwrap();
        assert_eq!(opened_text(&mut rx), "x = 1");
    }

    /// A hold outlives every forget of its region's answers in the
    /// registry it shares a table with (a replaced, invalidated or re-routed
    /// region): a request resolved before still opens nothing as is.
    #[tokio::test]
    async fn a_held_region_is_not_opened_as_is_after_its_answers_are_forgotten() {
        let host_uri = Url::parse("file:///test/held-forgotten.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        let forgets: [fn(&super::super::prepare_registry::PrepareRegistry, &Url); 3] = [
            |registry, host| registry.forget_region(host, Some("lua"), TEST_ULID_LUA_0),
            |registry, host| registry.forget_regions(host, &[TEST_ULID_LUA_0.to_string()]),
            |registry, host| registry.forget_region_except(host, TEST_ULID_LUA_0, Some("python")),
        ];
        for forget in forgets {
            let pool = LanguageServerPool::preparing();
            let registry = super::super::prepare_registry::PrepareRegistry::default();
            pool.install_prepare_failures(registry.failures());
            pool.open_host_incarnation(&host_uri, 1).await;
            pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "  x = 1");
            pool.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
            // An answer to forget, so no forget is skipped as nothing was
            // ever looked up.
            let target = super::super::prepare_registry::PrepareTarget {
                candidates: Arc::from([]),
                epoch: pool.prepare_epoch(),
            };
            registry.answer_for_test(
                &target,
                super::super::prepare_registry::PrepareInput {
                    host_uri: &host_uri,
                    host_language: "markdown",
                    injection_language: "lua",
                    region_id: TEST_ULID_LUA_0,
                    virtual_text: "  x = 1",
                    gaps: &[],
                },
                super::super::prepare_registry::Answer::AsIs,
                true,
            );
            assert!(!registry.unused());
            forget(&registry, &host_uri);
            let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
            assert!(
                pool.ensure_document_opened(&mut sender, &host_uri, &virtual_uri, "  x = 1", &key)
                    .await
                    .is_err()
            );
            assert!(rx.try_recv().is_err(), "nothing was sent as is");
        }
    }

    #[tokio::test]
    async fn a_region_held_for_its_peer_is_not_opened_as_is() {
        let pool = LanguageServerPool::preparing();
        // The prepare layer's table, which holds are kept in.
        pool.prepare_failures_for_test();
        let host_uri = Url::parse("file:///test/lazy-open-held.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let key = ConnectionKey::for_server("lua");
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "  x = 1");
        pool.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        assert!(
            pool.ensure_document_opened(&mut sender, &host_uri, &virtual_uri, "  x = 1", &key)
                .await
                .is_err()
        );
        assert!(rx.try_recv().is_err(), "nothing was sent as is");
        // A prepared text opens it.
        let map = dedent_map("  x = 1");
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            SentText {
                text: "x = 1",
                map: Some(&map),
            },
            &key,
        )
        .await
        .unwrap();
        assert_eq!(opened_text(&mut rx), "x = 1");
        // Recording the prepared text releases the hold.
        pool.record_latest_virtual_content(
            &host_uri,
            1,
            "lua",
            TEST_ULID_LUA_0,
            SentText {
                text: "x = 1",
                map: Some(&map),
            },
        );
        assert!(
            !pool
                .region_admission(&host_uri, "lua", TEST_ULID_LUA_0)
                .held
        );
        // Nothing is left of the region in the registry's table.
        assert_eq!(
            pool.prepare_failures_for_test().admission(
                &host_uri,
                "lua",
                TEST_ULID_LUA_0,
                pool.prepare_epoch()
            ),
            Default::default()
        );
    }

    /// A pool that prepares nothing holds nothing, and builds no table to
    /// hold regions in.
    #[tokio::test]
    async fn a_pool_that_prepares_nothing_holds_nothing() {
        let host_uri = Url::parse("file:///test/no-held-set.md").unwrap();
        let plain = LanguageServerPool::new();
        plain.open_host_incarnation(&host_uri, 1).await;
        plain.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
        assert!(plain.prepare_failures.get().is_none());
        assert!(
            !plain
                .region_admission(&host_uri, "lua", TEST_ULID_LUA_0)
                .held
        );
        let preparing = LanguageServerPool::preparing();
        // The prepare layer's table, which holds are kept in.
        preparing.prepare_failures_for_test();
        preparing.open_host_incarnation(&host_uri, 1).await;
        preparing.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
        assert!(
            preparing
                .region_admission(&host_uri, "lua", TEST_ULID_LUA_0)
                .held
        );
    }

    /// A hold is the host incarnation's it was published under: a reopen
    /// holds nothing, and a stale pass neither holds nor releases the
    /// reopen's regions.
    #[tokio::test]
    async fn a_hold_stands_only_under_its_incarnation() {
        let host_uri = Url::parse("file:///test/hold-incarnation.md").unwrap();
        let pool = LanguageServerPool::preparing();
        // The prepare layer's table, which holds are kept in.
        pool.prepare_failures_for_test();
        let held = || {
            pool.region_admission(&host_uri, "lua", TEST_ULID_LUA_0)
                .held
        };
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
        assert!(held());
        pool.close_host_incarnation(&host_uri, 1).await;
        assert!(!held(), "a closed host holds nothing");
        pool.open_host_incarnation(&host_uri, 2).await;
        assert!(!held(), "the reopen holds nothing of the closed lifetime");
        pool.hold_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0);
        assert!(!held(), "a stale pass holds nothing");
        pool.hold_latest_virtual_content(&host_uri, 2, "lua", TEST_ULID_LUA_0);
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "x");
        assert!(held(), "a stale pass releases nothing");
        pool.record_latest_virtual_content(&host_uri, 2, "lua", TEST_ULID_LUA_0, "x");
        assert!(!held());
    }

    #[tokio::test]
    async fn stale_incarnation_cannot_repopulate_latest_virtual_content_after_fast_reopen() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/cache-fast-reopen.md").unwrap();
        let host_uri_lsp = url_to_uri(&host_uri);
        let virtual_uri = VirtualDocumentUri::new(&host_uri_lsp, "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua");

        pool.open_host_incarnation(&host_uri, 1).await;
        pool.close_host_incarnation(&host_uri, 1).await;
        pool.open_host_incarnation(&host_uri, 2).await;

        // An old process_injections task resumes after close + reopen.
        pool.record_latest_virtual_content(
            &host_uri,
            1,
            "lua",
            TEST_ULID_LUA_0,
            "print('old lifetime')",
        );

        let handle = create_handle_with_key(ConnectionState::Ready, connection_key.clone()).await;
        pool.insert_connection(handle).await;
        use crate::lsp::bridge::text_document::{OpenExpectation, OpenOutcome};
        let outcome = pool
            .eager_open_virtual_documents(
                "lua",
                &devnull_config(),
                &host_uri,
                &host_uri_lsp,
                OpenExpectation {
                    incarnation: 1,
                    connection: None,
                    expected_connection: None,
                    revision: None,
                },
                vec![super::super::coordinator::BridgeInjection {
                    language: "lua".to_string(),
                    region_id: TEST_ULID_LUA_0.to_string(),
                    content: "print('old lifetime')".to_string(),
                    held: false,
                    prepared: None,
                }],
            )
            .await;
        assert_eq!(
            outcome,
            OpenOutcome::NotOpened,
            "the host moved to incarnation 2, so a stale batch opens nothing"
        );
        assert!(!pool.is_document_opened(&virtual_uri));
        assert!(pool.host_lifecycle_locks.contains_key(&host_uri));

        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            "print('new lifetime')",
            &connection_key,
        )
        .await
        .unwrap();

        let OutboundMessage::Untracked(message) = rx.try_recv().unwrap() else {
            panic!("didOpen must be an untracked notification");
        };
        assert_eq!(
            message["params"]["textDocument"]["text"],
            "print('new lifetime')"
        );

        pool.close_host_incarnation(&host_uri, 2).await;
        let outcome = pool
            .eager_open_virtual_documents(
                "lua",
                &devnull_config(),
                &host_uri,
                &host_uri_lsp,
                OpenExpectation {
                    incarnation: 1,
                    connection: None,
                    expected_connection: None,
                    revision: None,
                },
                vec![super::super::coordinator::BridgeInjection {
                    language: "lua".to_string(),
                    region_id: TEST_ULID_LUA_0.to_string(),
                    content: "print('old lifetime')".to_string(),
                    held: false,
                    prepared: None,
                }],
            )
            .await;
        assert_eq!(
            outcome,
            OpenOutcome::NotOpened,
            "the host is closed, so there is no lifetime to open under"
        );
        assert!(pool.host_lifecycle_locks.is_empty());
    }

    #[tokio::test]
    async fn host_close_reclaims_unopened_latest_virtual_content() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/cache-close.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.forward_didchange_to_opened_docs(
            &host_uri,
            1,
            &[super::super::coordinator::BridgeInjection {
                language: "lua".to_string(),
                region_id: TEST_ULID_LUA_0.to_string(),
                content: "print('cached')".to_string(),
                held: false,
                prepared: None,
            }],
        )
        .await;
        assert_eq!(pool.latest_virtual_contents.len(), 1);

        pool.close_host_incarnation(&host_uri, 1).await;
        assert!(pool.close_host_document(&host_uri).await.is_empty());

        assert!(pool.latest_virtual_contents.is_empty());
        assert!(pool.host_lifecycle_locks.is_empty());
    }

    #[tokio::test]
    async fn unchanged_latest_virtual_content_reuses_allocation() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/cache-dedup.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "print('same')");
        let before = {
            let host = pool.latest_virtual_contents.get(&host_uri).unwrap();
            let regions = host.contents.get("lua").unwrap();
            regions.get(TEST_ULID_LUA_0).unwrap().value().clone()
        };

        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "print('same')");

        let after = {
            let host = pool.latest_virtual_contents.get(&host_uri).unwrap();
            let regions = host.contents.get("lua").unwrap();
            regions.get(TEST_ULID_LUA_0).unwrap().value().clone()
        };
        // Without experimental features, the text alone: one allocation.
        let (LatestText::Text(before), LatestText::Text(after)) = (before, after) else {
            panic!("no stamp nor map without experimental features");
        };
        assert!(Arc::ptr_eq(&before, &after));
    }

    #[tokio::test]
    async fn invalidation_reclaims_only_matching_latest_virtual_content() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/cache-invalidation.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "first");
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_1, "second");

        pool.close_invalidated_docs(&host_uri, &[TEST_ULID_LUA_0.parse::<ulid::Ulid>().unwrap()])
            .await;

        let contents = pool.latest_virtual_contents.get(&host_uri).unwrap();
        assert!(
            !contents
                .contents
                .get("lua")
                .is_some_and(|regions| regions.contains_key(TEST_ULID_LUA_0))
        );
        assert!(
            contents
                .contents
                .get("lua")
                .is_some_and(|regions| regions.contains_key(TEST_ULID_LUA_1))
        );
        drop(contents);

        pool.close_invalidated_docs(&host_uri, &[TEST_ULID_LUA_1.parse::<ulid::Ulid>().unwrap()])
            .await;
        let host = pool.latest_virtual_contents.get(&host_uri).unwrap();
        assert!(host.contents.is_empty());
        assert_eq!(host.incarnation, 1);
        drop(host);

        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "replacement");
        assert!(
            pool.latest_virtual_contents
                .get(&host_uri)
                .unwrap()
                .contents
                .get("lua")
                .is_some_and(|regions| regions.contains_key(TEST_ULID_LUA_0))
        );
    }

    /// A region minted anew is named by no edit, so its forwarded text is
    /// reclaimed with its document — also when no document was ever opened.
    #[tokio::test]
    async fn orphan_close_reclaims_latest_virtual_content_of_regions_no_longer_live() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/cache-orphans.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "live");
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_1, "orphaned");
        pool.record_latest_virtual_content(&host_uri, 1, "python", TEST_ULID_LUA_1, "orphaned");

        pool.close_orphaned_docs(
            &host_uri,
            &std::collections::HashSet::from([TEST_ULID_LUA_0]),
        )
        .await;

        let host = pool.latest_virtual_contents.get(&host_uri).unwrap();
        let cached: Vec<(String, Vec<String>)> = host
            .contents
            .iter()
            .map(|regions| {
                (
                    regions.key().clone(),
                    regions.iter().map(|region| region.key().clone()).collect(),
                )
            })
            .collect();
        assert_eq!(
            cached,
            vec![("lua".to_string(), vec![TEST_ULID_LUA_0.to_string()])]
        );
    }

    #[tokio::test]
    async fn replacement_reclaims_only_old_language_virtual_content() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/cache-replacement.md").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.record_latest_virtual_content(&host_uri, 1, "lua", TEST_ULID_LUA_0, "old");
        pool.record_latest_virtual_content(&host_uri, 1, "python", TEST_ULID_LUA_0, "new");
        let replaced = OpenedVirtualDoc {
            virtual_uri: VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0),
            connection_key: ConnectionKey::for_server("lua"),
            connection_generation: 0,
        };

        pool.clear_replaced_virtual_contents(&host_uri, &[replaced]);

        let host = pool.latest_virtual_contents.get(&host_uri).unwrap();
        assert!(!host.contents.contains_key("lua"));
        assert!(
            host.contents
                .get("python")
                .is_some_and(|regions| regions.contains_key(TEST_ULID_LUA_0))
        );
    }

    /// Test that ensure_document_opened skips didOpen when document is already opened.
    ///
    /// Already opened path: Document already claimed
    /// → try_claim_for_open returns false → no didOpen sent.
    #[tokio::test]
    async fn ensure_document_opened_skips_didopen_for_already_opened_document() {
        use super::super::protocol::VirtualDocumentUri;
        use tokio::sync::mpsc;

        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let virtual_content = "print('hello')";

        // Pre-register the document (simulate previous successful didOpen)
        pool.register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("lua"))
            .await;

        // Verify document is already marked as opened
        assert!(
            pool.is_document_opened(&virtual_uri),
            "Document should be marked as opened"
        );

        // Create a channel-based sender (same as production code path)
        let (mut sender, mut rx) = mpsc::channel::<OutboundMessage>(16);

        // Call ensure_document_opened - should skip didOpen
        let result = pool
            .ensure_document_opened(
                &mut sender,
                &host_uri,
                &virtual_uri,
                virtual_content,
                &ConnectionKey::for_server("lua"),
            )
            .await;

        // Should succeed (just skips didOpen)
        assert!(
            result.is_ok(),
            "ensure_document_opened should succeed for already opened document"
        );

        // Document should still be marked as opened
        assert!(
            pool.is_document_opened(&virtual_uri),
            "Document should still be marked as opened"
        );

        // Verify that NO didOpen was queued
        assert!(
            rx.try_recv().is_err(),
            "Should NOT have queued any message for already opened document"
        );
    }

    /// Test that ensure_document_opened rolls back the claim on send failure.
    ///
    /// When the channel is closed (BrokenPipe), the claim made by try_claim_for_open
    /// should be rolled back via unclaim_document, allowing a future retry.
    #[tokio::test]
    async fn ensure_document_opened_unclaims_on_send_failure() {
        use super::super::protocol::VirtualDocumentUri;
        use tokio::sync::mpsc;

        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let virtual_content = "print('hello')";

        // Create a channel and drop the receiver to simulate BrokenPipe
        let (mut sender, rx) = mpsc::channel::<OutboundMessage>(16);
        drop(rx);

        // Call ensure_document_opened — should fail with BrokenPipe
        let result = pool
            .ensure_document_opened(
                &mut sender,
                &host_uri,
                &virtual_uri,
                virtual_content,
                &ConnectionKey::for_server("lua"),
            )
            .await;

        assert!(result.is_err(), "Should fail with BrokenPipe");
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);

        // The claim should have been rolled back — document is NOT opened
        assert!(
            !pool.is_document_opened(&virtual_uri),
            "Claim should be rolled back on send failure"
        );
        assert!(
            !pool.open_transition_locks.contains_key(&(
                ConnectionKey::for_server("lua"),
                virtual_uri.to_uri_string()
            )),
            "failed open must reclaim its transition lock entry"
        );
    }

    #[tokio::test]
    async fn respawn_purge_reclaims_retained_open_transition_locks() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/purged.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua");
        // Seed the kind of idle map entry a cancelled/older implementation may
        // leave behind. Successful opens now reclaim this entry eagerly, so the
        // purge contract must be tested without relying on a leak first.
        drop(pool.open_transition_lock(&virtual_uri, &connection_key));
        assert!(
            pool.open_transition_locks
                .contains_key(&(connection_key.clone(), virtual_uri.to_uri_string()))
        );

        // Discarded deliberately: this test asserts transition-lock reclamation,
        // not the re-open hand-off.
        let _ = pool
            .document_tracker
            .purge_connection(&connection_key)
            .await;
        pool.purge_open_transition_locks(&connection_key).await;

        assert!(
            !pool
                .open_transition_locks
                .iter()
                .any(|entry| entry.key().0 == connection_key),
            "respawn cleanup must reclaim document transition locks"
        );
    }

    /// The purge→re-open→request seam: a purge must leave the pool able to tell
    /// a request that a re-open is outstanding, and `wait_for_pending_reopen`
    /// must actually block on it. Without this the ordering the routing token
    /// depends on is only asserted inside `PendingReopenRegistry`, and the pool
    /// wiring (which got the `take`-vs-Ready order wrong once) is untested.
    #[tokio::test]
    async fn a_request_waits_for_the_reopen_a_purge_scheduled() {
        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/respawned.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua");
        let (mut sender, _rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        pool.ensure_document_opened(
            &mut sender,
            &host_uri,
            &virtual_uri,
            "print('opened')",
            &connection_key,
        )
        .await
        .unwrap();

        // Purge arms the key; the handshake claims it before going Ready.
        pool.document_tracker
            .purge_connection(&connection_key)
            .await;
        pool.pending_reopen.arm(&connection_key);
        let done = pool
            .pending_reopen
            .claim(&connection_key)
            .expect("the handshake claims the pending re-open");

        let waiter = {
            let pool = Arc::clone(&pool);
            let key = connection_key.clone();
            tokio::spawn(async move { pool.wait_for_pending_reopen(&key).await })
        };
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "a request must not send while the re-open is outstanding"
        );

        done.send(true).expect("the waiter holds the receiver");
        waiter.await.expect("the request proceeds once re-opened");
    }

    /// Resolve envelopes round-trip through the client, so their `region_id`
    /// is untrusted. A dotted one names no virtual document kakehashi minted;
    /// it takes the host-URI route like a missing identity.
    #[tokio::test]
    async fn a_dotted_envelope_region_id_takes_the_host_route() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/dotted-region.md").unwrap();
        let config = devnull_config();
        let (_marker, key) = pool.resolve_acquire("lua", &config, Some(&host_uri)).await;
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        handle.record_launch_config(&config);
        pool.connections
            .lock()
            .await
            .insert(key, Arc::clone(&handle));

        let acquired = pool
            .get_or_create_virtual_connection("lua", &config, &host_uri, "lua", "region.part")
            .await
            .expect("a dotted region_id must fall back to the host route");
        assert!(Arc::ptr_eq(&acquired, &handle));
    }

    /// Interactive virtual requests must not acquire a marker connection while
    /// the detached eager pass is still waiting for the routing provider.
    #[tokio::test]
    async fn a_virtual_request_waits_for_pending_routing() {
        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/pending-routing.md").unwrap();
        let virtual_uri =
            Url::parse("deno:///test/pending-routing.md?language=lua&region=r0").unwrap();
        let sender = pool.begin_virtual_routing(&host_uri, &virtual_uri);
        let waiter = {
            let pool = Arc::clone(&pool);
            let host_uri = host_uri.clone();
            let virtual_uri = virtual_uri.clone();
            tokio::spawn(
                async move { pool.wait_for_virtual_routing(&host_uri, &virtual_uri).await },
            )
        };
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "a virtual request must wait for the routing answer"
        );

        let replacement = pool.begin_virtual_routing(&host_uri, &virtual_uri);
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "handoff from an old routing pass must keep waiting"
        );
        let _ = sender.send(true);
        pool.finish_virtual_routing(&host_uri, &virtual_uri, &replacement);
        waiter.await.expect("the request proceeds after routing");
    }

    /// A by-key fast path must not hand back a process spawned from a
    /// superseded `cmd`. The settings snapshot is published before connection
    /// invalidation finishes, so a request can read new settings and still find
    /// the old process; every other acquisition path treats that as a respawn.
    #[tokio::test]
    async fn a_ready_connection_with_a_stale_launch_config_is_rejected() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("lua");
        let config = test_helpers::devnull_config_for_language("lua");
        let handle =
            test_helpers::create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        handle.record_launch_config(&config);
        pool.connections
            .lock()
            .await
            .insert(key.clone(), Arc::clone(&handle));

        // Same config: the fast path reuses the live connection.
        assert!(
            pool.ready_connection_by_key_for_config(&key, Some(&config))
                .await
                .is_some(),
            "an unchanged config must reuse the live connection"
        );

        // Changed `cmd`: the live process was spawned from a superseded config,
        // so the fast path must miss and let the caller respawn.
        let mut changed = config.clone();
        changed.cmd = Some(vec!["sh".to_string(), "-c".to_string(), "true".to_string()]);
        assert!(
            pool.ready_connection_by_key_for_config(&key, Some(&changed))
                .await
                .is_none(),
            "a superseded launch config must not be served from the fast path"
        );

        // `None` keeps the plain state-only filter for callers with no config to
        // compare (the palette path).
        assert!(
            pool.ready_connection_by_key_for_config(&key, None)
                .await
                .is_some(),
            "the config-less variant still filters on state alone"
        );
    }

    /// A resolve envelope names its producer by key AND generation. The
    /// generation advances under the `connections` lock as the old handle is
    /// retired, so a caller that compared it outside the lock could still
    /// acquire the replacement in the gap and consult it. The producer lookup
    /// therefore compares the generation under that same lock: a live handle
    /// at the expected generation is served, a moved generation misses.
    #[tokio::test]
    async fn a_producer_lookup_misses_when_the_generation_moved() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("lua");
        let config = test_helpers::devnull_config_for_language("lua");
        let handle =
            test_helpers::create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        handle.record_launch_config(&config);
        pool.connections
            .lock()
            .await
            .insert(key.clone(), Arc::clone(&handle));
        let minted_at = pool.document_connection_generation(&key);

        assert!(
            pool.ready_producer_by_key(&key, Some(&config), minted_at)
                .await
                .is_some_and(|live| Arc::ptr_eq(&live, &handle)),
            "the live handle at the minted generation is the producer"
        );
        assert!(
            pool.ready_producer_by_key(&key, Some(&config), minted_at + 1)
                .await
                .is_none(),
            "a generation the key never reached names no producer"
        );

        pool.document_tracker.purge_connection(&key).await;
        assert!(
            pool.ready_producer_by_key(&key, Some(&config), minted_at)
                .await
                .is_none(),
            "after a purge the still-inserted handle is not the minted generation's process"
        );
    }

    #[tokio::test]
    async fn saturated_provenance_rejects_fast_paths_and_recycles_the_generation() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::shared("lua");
        let config = test_helpers::devnull_config_for_language("lua");
        let old = test_helpers::create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        old.record_launch_config(&config);
        pool.connections
            .lock()
            .await
            .insert(key.clone(), Arc::clone(&old));
        pool.document_tracker.saturate_virtual_uri_provenance(&key);

        assert!(
            pool.ready_connection_by_key_for_config(&key, Some(&config))
                .await
                .is_none(),
            "exact-producer fast paths must not admit a saturated generation"
        );

        let _ = pool
            .get_or_create_connection_resolved(
                "lua",
                &config,
                key.clone(),
                None,
                Duration::from_millis(100),
                true,
                None,
            )
            .await;

        let replacement = pool
            .connections
            .lock()
            .await
            .get(&key)
            .cloned()
            .expect("recycle must install a replacement handle");
        assert!(!Arc::ptr_eq(&old, &replacement));
        assert_eq!(pool.document_tracker.connection_generation(&key), 1);
        assert!(
            !pool
                .document_tracker
                .virtual_uri_provenance_limit_reached(&key),
            "replacement generation starts with empty provenance"
        );
    }

    #[tokio::test]
    async fn saturated_provenance_rejects_a_new_didopen_before_enqueue() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("lua");
        pool.document_tracker.saturate_virtual_uri_provenance(&key);
        let host_uri = Url::parse("file:///test/saturated.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let (mut sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);

        let error = pool
            .ensure_document_opened(
                &mut sender,
                &host_uri,
                &virtual_uri,
                "print('bounded')",
                &key,
            )
            .await
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
        assert!(rx.try_recv().is_err(), "didOpen must not be enqueued");
        assert!(!pool.is_document_opened(&virtual_uri));
    }

    /// A connection mid-handshake is LIVE, and for a shared-instance key it is
    /// the only way to reach the instance at all — the revive path cannot
    /// re-root one without a document. Dropping it would fail soft on a
    /// connection that is seconds from Ready.
    #[tokio::test]
    async fn reconnect_waits_for_an_initializing_connection_instead_of_dropping_it() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::shared("tsgo");
        let config = test_helpers::devnull_config_for_language("typescript");
        let handle =
            test_helpers::create_handle_with_key(ConnectionState::Initializing, key.clone()).await;
        pool.connections
            .lock()
            .await
            .insert(key.clone(), Arc::clone(&handle));

        // The Ready-only fast path misses, so a request falls through to the
        // reconnect — which must WAIT rather than take the shared-key bail.
        assert!(
            pool.ready_connection_by_key_for_config(&key, None)
                .await
                .is_none(),
            "an Initializing connection is not served by the Ready fast path"
        );
        let waiter = {
            let key = key.clone();
            let config = config.clone();
            let pool = Arc::new(pool);
            let pool_for_flip = Arc::clone(&pool);
            let task = tokio::spawn(async move { pool.reconnect_by_key(&key, &config).await });
            tokio::task::yield_now().await;
            assert!(
                !task.is_finished(),
                "must wait for the handshake, not bail on the shared key"
            );
            // Publish Ready; the waiter should hand back THIS handle.
            assert!(handle.transition_initializing_to_ready());
            let _ = pool_for_flip;
            task
        };
        let resolved = waiter.await.expect("waiter completes");
        assert!(
            resolved.is_some(),
            "a shared connection that reached Ready must be routable"
        );
    }

    /// The overwhelmingly common case — no respawn — must not pay a wait.
    #[tokio::test]
    async fn a_request_on_a_connection_with_no_pending_reopen_does_not_wait() {
        let pool = LanguageServerPool::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            pool.wait_for_pending_reopen(&ConnectionKey::for_server("lua")),
        )
        .await
        .expect("no re-open outstanding, so no wait");
    }

    #[tokio::test]
    async fn ensure_document_opened_unclaims_when_task_is_aborted_before_enqueue() {
        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/abort.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua");
        // Stalled after its claim, before its didOpen is queued.
        let registrations = pool.document_tracker.lock_host_to_virtual_for_test().await;
        let (sender, mut first_rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        let task = {
            let pool = Arc::clone(&pool);
            let host_uri = host_uri.clone();
            let virtual_uri = virtual_uri.clone();
            let connection_key = connection_key.clone();
            tokio::spawn(async move {
                let mut sender = sender;
                pool.ensure_document_opened(
                    &mut sender,
                    &host_uri,
                    &virtual_uri,
                    "print('old')",
                    &connection_key,
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            while pool
                .document_tracker
                .open_claim_waiter(&virtual_uri, &connection_key)
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the open claims the document");
        assert!(!pool.is_document_opened(&virtual_uri));
        let (sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        let retry = {
            let pool = Arc::clone(&pool);
            let host_uri = host_uri.clone();
            let virtual_uri = virtual_uri.clone();
            let connection_key = connection_key.clone();
            tokio::spawn(async move {
                let mut sender = sender;
                pool.ensure_document_opened(
                    &mut sender,
                    &host_uri,
                    &virtual_uri,
                    "print('new')",
                    &connection_key,
                )
                .await
            })
        };
        tokio::task::yield_now().await;
        assert!(
            rx.try_recv().is_err(),
            "retry must wait for the first claim"
        );
        task.abort();
        let _ = task.await;
        drop(registrations);
        tokio::time::timeout(Duration::from_secs(1), retry)
            .await
            .expect("waiting retry should resume after abort rollback")
            .expect("retry task should not panic")
            .expect("retry should enqueue didOpen");
        assert!(rx.try_recv().is_ok(), "a later didOpen must be retryable");
        assert!(
            first_rx.try_recv().is_err(),
            "the aborted open queued nothing"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            pool.document_tracker
                .is_document_opened_on_connection(&virtual_uri, &connection_key),
            "the aborted owner's delayed rollback must not erase the successor claim"
        );
    }

    #[tokio::test]
    async fn a_didopen_finds_its_text_on_record_as_it_goes_out_and_takes_it_back_if_not() {
        /// Queues under the record's lock, or refuses to.
        struct ObservedSender {
            tracker: Arc<DocumentTracker>,
            queue: bool,
            locked: Arc<std::sync::atomic::AtomicBool>,
        }

        impl message_sender::MessageSender for ObservedSender {
            fn send_serialized(&mut self, _payload: serde_json::Value) -> io::Result<()> {
                self.locked.store(
                    self.tracker.held_texts_locked_for_test(),
                    std::sync::atomic::Ordering::Relaxed,
                );
                if self.queue {
                    Ok(())
                } else {
                    Err(io::Error::new(io::ErrorKind::WouldBlock, "full"))
                }
            }
        }

        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/record-open.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let uri = virtual_uri.to_uri_string();
        let connection_key = ConnectionKey::for_server("lua");
        let locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut refusing = ObservedSender {
            tracker: Arc::clone(&pool.document_tracker),
            queue: false,
            locked: Arc::clone(&locked),
        };
        assert!(
            pool.ensure_document_opened(
                &mut refusing,
                &host_uri,
                &virtual_uri,
                "print('old')",
                &connection_key,
            )
            .await
            .is_err()
        );
        assert!(locked.load(std::sync::atomic::Ordering::Relaxed));
        assert!(
            pool.document_tracker
                .held_text(&uri, &connection_key)
                .is_none(),
            "a didOpen that never went out leaves nothing on record"
        );

        let mut queueing = ObservedSender {
            tracker: Arc::clone(&pool.document_tracker),
            queue: true,
            locked: Arc::clone(&locked),
        };
        pool.ensure_document_opened(
            &mut queueing,
            &host_uri,
            &virtual_uri,
            "print('old')",
            &connection_key,
        )
        .await
        .expect("the retry opens the document");
        let held = pool
            .document_tracker
            .held_text(&uri, &connection_key)
            .expect("a queued didOpen is on record");
        assert_eq!(held.version, crate::lsp::bridge::protocol::DID_OPEN_VERSION);
    }

    #[tokio::test]
    async fn ensure_document_opened_finishes_promotion_after_enqueue_when_caller_is_aborted() {
        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/abort-after-enqueue.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua");
        // Stalled after its claim, so the version map can be taken before
        // its promotion needs it.
        let registrations = pool.document_tracker.lock_host_to_virtual_for_test().await;
        let (sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        let task = {
            let pool = Arc::clone(&pool);
            let host_uri = host_uri.clone();
            let virtual_uri = virtual_uri.clone();
            let connection_key = connection_key.clone();
            tokio::spawn(async move {
                let mut sender = sender;
                pool.ensure_document_opened(
                    &mut sender,
                    &host_uri,
                    &virtual_uri,
                    "print('sent')",
                    &connection_key,
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            while pool
                .document_tracker
                .open_claim_waiter(&virtual_uri, &connection_key)
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the open claims the document");
        let versions = pool
            .document_tracker
            .lock_document_versions_for_test()
            .await;
        drop(registrations);
        tokio::time::timeout(Duration::from_secs(1), async {
            while rx.try_recv().is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the didOpen is queued");
        tokio::task::yield_now().await;
        let provenance = pool.observe_virtual_uris_for_connection(
            &connection_key,
            pool.document_connection_generation(&connection_key),
        );
        assert!(
            provenance.contains(&virtual_uri.to_uri_string()),
            "a queued didOpen must be visible before detached promotion acquires the version map"
        );
        assert!(
            !task.is_finished(),
            "promotion should be waiting for the contended version map"
        );
        task.abort();
        let _ = task.await;
        drop(versions);

        tokio::time::timeout(Duration::from_secs(1), async {
            while !pool
                .document_tracker
                .is_document_opened_on_connection(&virtual_uri, &connection_key)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached promotion should finish after caller cancellation");
        tokio::time::timeout(Duration::from_secs(1), async {
            while pool
                .open_transition_locks
                .contains_key(&(connection_key.clone(), virtual_uri.to_uri_string()))
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached promotion must reclaim its transition lock entry");

        let (mut retry_sender, mut retry_rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        pool.ensure_document_opened(
            &mut retry_sender,
            &host_uri,
            &virtual_uri,
            "print('sent')",
            &connection_key,
        )
        .await
        .expect("the confirmed local open should be reusable");
        assert!(
            retry_rx.try_recv().is_err(),
            "retry must not enqueue a duplicate didOpen"
        );
        assert!(
            !pool
                .open_transition_locks
                .contains_key(&(connection_key.clone(), virtual_uri.to_uri_string())),
            "successful reuse must reclaim its transition lock entry"
        );
    }

    #[tokio::test]
    async fn did_close_waits_for_open_enqueue_then_removes_sent_state() {
        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/open-close.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua");
        // Stalled after its claim, before its didOpen is queued.
        let registrations = pool.document_tracker.lock_host_to_virtual_for_test().await;
        let (sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        let opening = {
            let pool = Arc::clone(&pool);
            let host_uri = host_uri.clone();
            let virtual_uri = virtual_uri.clone();
            let connection_key = connection_key.clone();
            tokio::spawn(async move {
                let mut sender = sender;
                pool.ensure_document_opened(
                    &mut sender,
                    &host_uri,
                    &virtual_uri,
                    "print('hello')",
                    &connection_key,
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            while pool
                .document_tracker
                .open_claim_waiter(&virtual_uri, &connection_key)
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the open claims the document");
        let closing = {
            let pool = Arc::clone(&pool);
            let host_uri = host_uri.clone();
            tokio::spawn(async move { pool.close_host_document(&host_uri).await })
        };
        tokio::task::yield_now().await;
        assert!(
            !closing.is_finished(),
            "close must serialize behind didOpen"
        );

        drop(registrations);
        opening.await.unwrap().unwrap();
        assert!(rx.try_recv().is_ok(), "the didOpen went out");
        let closed = closing.await.unwrap();
        assert_eq!(closed.len(), 1);
        assert!(!pool.is_document_opened(&virtual_uri));
        assert!(
            pool.get_all_connections_for_virtual_uri(&virtual_uri)
                .is_empty()
        );
        assert!(
            pool.document_tracker
                .open_claim_waiter(&virtual_uri, &connection_key)
                .is_none()
        );
    }

    #[tokio::test]
    async fn stale_connection_generation_close_does_not_untrack_reopened_document() {
        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///test/reopened.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua");
        pool.register_opened_document(&host_uri, &virtual_uri, &connection_key)
            .await;
        let stale = pool.document_tracker.host_virtual_docs(&host_uri).await[0].clone();

        // Discarded deliberately: this test asserts transition-lock reclamation,
        // not the re-open hand-off.
        let _ = pool
            .document_tracker
            .purge_connection(&connection_key)
            .await;
        pool.register_opened_document(&host_uri, &virtual_uri, &connection_key)
            .await;
        assert_ne!(
            stale.connection_generation,
            pool.document_connection_generation(&connection_key)
        );

        pool.close_single_virtual_doc(&stale).await;
        assert!(
            pool.document_tracker
                .is_document_opened_on_connection(&virtual_uri, &connection_key),
            "a stale close must not erase the replacement generation's open state"
        );
    }

    // ========================================
    // Connection State Machine Integration Tests
    // ========================================
    // Unit tests for ConnectionState enum live in connection_state.rs.
    // These integration tests verify pool behavior with different connection states.

    /// Test that requests during Closing state receive error immediately.
    ///
    /// ls-bridge-message-ordering Operation Gating: When connection is Closing, new requests
    /// are rejected with "bridge: connection closing" error. This prevents
    /// new requests from queuing during shutdown.
    #[tokio::test]
    async fn request_during_closing_state_returns_error_immediately() {
        use std::sync::Arc;
        use tower_lsp_server::ls_types::Position;

        let pool = Arc::new(LanguageServerPool::new());
        let config = devnull_config();

        // Insert a ConnectionHandle with Closing state
        {
            let handle =
                create_handle_with_key(ConnectionState::Closing, ConnectionKey::for_server("lua"))
                    .await;
            pool.connections
                .lock()
                .await
                .insert(ConnectionKey::for_server("lua"), handle);
        }

        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let host_position = Position {
            line: 3,
            character: 5,
        };

        // Test hover request - should fail immediately with connection closing error
        let start = std::time::Instant::now();
        let result = pool
            .send_hover_request(
                "lua", // server_name
                &config,
                &host_uri,
                host_position,
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                "region-0",
                RegionOffset::new(3, 0),
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(1)), // upstream_request_id
            )
            .await;
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "Should not block"
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "bridge: connection closing"
        );

        // Test completion request - same behavior
        let result = pool
            .send_completion_request(
                "lua", // server_name
                &config,
                &host_uri,
                host_position,
                super::super::protocol::region_host_end("print('hello')", &RegionOffset::new(3, 0)),
                "lua",
                "region-0",
                RegionOffset::new(3, 0),
                &RequestText::detached("print('hello')"),
                Some(UpstreamId::Number(1)), // upstream_request_id
            )
            .await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "bridge: connection closing"
        );
    }

    // ========================================
    // LSP Shutdown Handshake Tests
    // ========================================

    /// Test that shutdown sends LSP shutdown request and receives response.
    ///
    /// ls-bridge-graceful-shutdown: Graceful shutdown requires sending LSP "shutdown" request and
    /// waiting for the server's response before sending "exit" notification.
    /// This test verifies the shutdown request is properly formatted and sent.
    #[tokio::test]
    async fn shutdown_sends_lsp_shutdown_request_and_waits_for_response() {
        if !is_lua_ls_available() {
            return;
        }

        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let config = lua_ls_config();

        // First, establish a Ready connection
        let handle = pool
            .get_or_create_connection("lua", &config, None)
            .await
            .expect("should establish connection");

        assert_eq!(
            handle.state(),
            ConnectionState::Ready,
            "Connection should be Ready"
        );

        // Perform graceful shutdown
        let result = handle.graceful_shutdown().await;

        // Should succeed
        assert!(
            result.is_ok(),
            "graceful_shutdown should succeed: {:?}",
            result.err()
        );

        // Connection should be in Closed state after shutdown
        assert_eq!(
            handle.state(),
            ConnectionState::Closed,
            "Connection should be Closed after graceful_shutdown"
        );
    }

    /// Test that graceful shutdown acquires exclusive writer access.
    #[tokio::test]
    async fn graceful_shutdown_acquires_exclusive_writer_access() {
        // Create a connection to a mock server (sink — doesn't respond to shutdown)
        let handle = create_handle_with_state(ConnectionState::Ready).await;

        // Verify initial state
        assert_eq!(handle.state(), ConnectionState::Ready);

        // Perform shutdown with timeout (ls-bridge-timeout-hierarchy: graceful_shutdown has no internal timeout,
        // caller must provide one). Sink servers don't respond, so this always times out.
        let result = tokio::time::timeout(Duration::from_secs(2), handle.graceful_shutdown()).await;

        if result.is_err() {
            // Timeout: manually complete shutdown (simulates force_kill_all behavior)
            handle.complete_shutdown();
        }

        // After shutdown completes, state should be Closed
        assert_eq!(
            handle.state(),
            ConnectionState::Closed,
            "State should be Closed after graceful_shutdown"
        );
    }

    /// Test that shutdown transitions through Closing state.
    ///
    /// ls-bridge-graceful-shutdown: Shutdown transitions to Closing state first, which rejects new
    /// operations. This test verifies the state transition happens immediately
    /// when begin_shutdown() is called.
    #[tokio::test]
    async fn shutdown_transitions_through_closing_state() {
        let handle = create_handle_with_state(ConnectionState::Ready).await;

        // Verify initial state
        assert_eq!(handle.state(), ConnectionState::Ready);

        // Manually call begin_shutdown to verify transition
        handle.begin_shutdown();

        // State should be Closing now
        assert_eq!(
            handle.state(),
            ConnectionState::Closing,
            "State should be Closing after begin_shutdown"
        );

        // Complete shutdown
        handle.complete_shutdown();

        // State should be Closed now
        assert_eq!(
            handle.state(),
            ConnectionState::Closed,
            "State should be Closed after complete_shutdown"
        );
    }

    /// Test that shutdown_all handles multiple connections in parallel.
    ///
    /// ls-bridge-graceful-shutdown: All connections shut down in parallel with a global timeout.
    /// This test verifies that multiple connections can be shut down concurrently.
    #[tokio::test]
    async fn shutdown_all_handles_multiple_connections_in_parallel() {
        let pool = LanguageServerPool::new();

        // Create multiple connections with different states
        {
            let ready_handle =
                create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua"))
                    .await;
            let failed_handle = create_handle_with_key(
                ConnectionState::Failed,
                ConnectionKey::for_server("python"),
            )
            .await;
            let closing_handle =
                create_handle_with_key(ConnectionState::Closing, ConnectionKey::for_server("rust"))
                    .await;

            let mut connections = pool.connections.lock().await;
            connections.insert(ConnectionKey::for_server("lua"), ready_handle);
            connections.insert(ConnectionKey::for_server("python"), failed_handle);
            connections.insert(ConnectionKey::for_server("rust"), closing_handle);
        }

        // Call shutdown_all
        pool.shutdown_all().await;

        // Verify final states
        let connections = pool.connections.lock().await;

        // Ready -> should be Closed (went through graceful shutdown)
        let lua_handle = connections
            .get(&ConnectionKey::for_server("lua"))
            .expect("lua should exist");
        assert_eq!(
            lua_handle.state(),
            ConnectionState::Closed,
            "Ready connection should be Closed after shutdown_all"
        );

        // Failed -> should be Closed (directly, no LSP handshake)
        let python_handle = connections
            .get(&ConnectionKey::for_server("python"))
            .expect("python should exist");
        assert_eq!(
            python_handle.state(),
            ConnectionState::Closed,
            "Failed connection should be Closed after shutdown_all"
        );

        // Closing -> should be Closed after global timeout triggers force_kill_all.
        // The sink-based test server doesn't respond to shutdown requests, so the
        // Ready handle's graceful_shutdown hangs until the global timeout. When
        // force_kill_all runs, it transitions ALL non-Closed connections to Closed,
        // including this one that was already Closing.
        let rust_handle = connections
            .get(&ConnectionKey::for_server("rust"))
            .expect("rust should exist");
        assert_eq!(
            rust_handle.state(),
            ConnectionState::Closed,
            "Closing connection should be Closed after global timeout triggers force_kill_all"
        );
    }

    // ========================================
    // Forced Shutdown Tests
    // ========================================

    /// A spawn that reaches the pool after shutdown has begun must be rejected,
    /// not create a connection that escapes `shutdown_all`'s snapshot+teardown and
    /// leaks a child process. Guards the narrow terminal-time eager-spawn window
    /// (`LanguageServerPool::shutting_down`).
    #[tokio::test]
    async fn rejects_new_connection_spawn_after_shutdown() {
        let pool = LanguageServerPool::new();
        let config = devnull_config();

        // Shutdown with no live connections still arms the new-spawn gate.
        pool.shutdown_all().await;

        let err = pool
            .get_or_create_connection_with_timeout(
                "test",
                &config,
                None,
                Duration::from_secs(5),
                None,
            )
            .await
            .map(|_| ()) // ConnectionHandle isn't Debug; discard it for expect_err
            .expect_err("a spawn after shutdown must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);

        // Nothing was inserted — no connection escaped teardown.
        let connections = pool.connections.lock().await;
        assert!(
            connections.is_empty(),
            "a rejected spawn must not insert a connection"
        );
    }

    /// Test that pool.shutdown_all_with_timeout force-kills unresponsive processes.
    ///
    /// ls-bridge-graceful-shutdown/ls-bridge-timeout-hierarchy: When graceful shutdown times out, force_kill_all is called
    /// which escalates to SIGKILL for processes that don't respond to SIGTERM.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_all_force_kills_unresponsive_process() {
        use std::sync::Arc;
        use std::time::Instant;

        // Create a pool with an unresponsive process
        let pool = Arc::new(LanguageServerPool::new());

        // Spawn a process that ignores SIGTERM and doesn't respond to LSP
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            // Trap SIGTERM and ignore it, sleep indefinitely
            "trap '' TERM; while true; do sleep 1; done".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));

        let (tx, rx) = tokio::sync::mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Ready,
            tx,
            rx,
            Arc::new(DynamicCapabilityRegistry::new()),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        ));

        // Add connection to pool
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("test"), handle);

        // Start timer
        let start = Instant::now();

        // Call shutdown_all with minimum valid timeout (5 seconds per ls-bridge-timeout-hierarchy)
        // This should:
        // 1. Try graceful shutdown (will hang waiting for LSP response)
        // 2. After 5s timeout, call force_kill_all
        // 3. Force kill sends SIGTERM, waits, then SIGKILL
        let timeout =
            GlobalShutdownTimeout::new(Duration::from_secs(5)).expect("5s is valid timeout");
        pool.shutdown_all_with_timeout(timeout).await;

        // Should complete within global timeout + SIGTERM grace period + buffer
        // (5s timeout + 2s SIGTERM grace + 1s buffer = 8s)
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "Shutdown should complete within 8 seconds, took {:?}",
            start.elapsed()
        );

        // Connection should be Closed
        let connections = pool.connections.lock().await;
        let handle = connections
            .get(&ConnectionKey::for_server("test"))
            .expect("connection should exist");
        assert_eq!(
            handle.state(),
            ConnectionState::Closed,
            "Connection should be Closed after force-kill"
        );
    }

    /// Test that shutdown with pending requests fails those requests and then completes.
    #[tokio::test]
    async fn shutdown_with_pending_requests_fails_requests_then_completes() {
        use std::sync::Arc;

        if !is_lua_ls_available() {
            return;
        }

        let pool = Arc::new(LanguageServerPool::new());
        let config = lua_ls_config();

        // Step 1: Establish a Ready connection
        let handle = pool
            .get_or_create_connection("lua", &config, None)
            .await
            .expect("should establish connection");

        assert_eq!(
            handle.state(),
            ConnectionState::Ready,
            "Connection should be Ready"
        );

        // Step 2: Register a pending request (simulates in-flight request)
        let (request_id, response_rx) = handle.register_request().expect("should register request");

        // Step 3: Initiate shutdown - should transition to Closing
        handle.begin_shutdown();
        assert_eq!(
            handle.state(),
            ConnectionState::Closing,
            "Connection should be Closing after begin_shutdown"
        );

        // Step 4: Complete graceful shutdown in background
        let shutdown_handle = Arc::clone(&handle);
        let shutdown_task = tokio::spawn(async move { shutdown_handle.graceful_shutdown().await });

        // Step 5: The pending request should fail when shutdown completes
        // The router is dropped during shutdown, closing all channels
        let response = tokio::time::timeout(Duration::from_secs(10), response_rx).await;

        // The response should be an error (channel closed) or timeout
        // because the shutdown closes the router
        match response {
            Ok(Ok(_)) => {
                // If we got a response, it should be because the server
                // responded before shutdown completed - this is acceptable
                log::debug!("Pending request received response before shutdown");
            }
            Ok(Err(_)) => {
                // Channel closed - this is the expected behavior
                // Pending request failed due to shutdown
                log::debug!("Pending request failed as expected (channel closed)");
            }
            Err(_) => {
                // Timeout - clean up
                handle.router().remove(request_id);
                log::debug!("Pending request timed out");
            }
        }

        // Wait for shutdown to complete
        let _ = shutdown_task.await;

        // Step 6: Connection should be in Closed state
        assert_eq!(
            handle.state(),
            ConnectionState::Closed,
            "Connection should be Closed after graceful_shutdown"
        );
    }

    // ============================================================
    // Global Shutdown Timeout Integration Tests
    // ============================================================
    // Unit tests for GlobalShutdownTimeout newtype live in shutdown_timeout.rs.

    /// Test that shutdown_all completes within configured timeout even with hung servers.
    #[tokio::test]
    async fn shutdown_all_completes_within_global_timeout_with_hung_servers() {
        let pool = LanguageServerPool::new();

        // Insert a connection that will hang (cat > /dev/null never responds)
        {
            let handle = create_handle_with_key(
                ConnectionState::Ready,
                ConnectionKey::for_server("hung_server"),
            )
            .await;
            pool.connections
                .lock()
                .await
                .insert(ConnectionKey::for_server("hung_server"), handle);
        }

        let timeout = GlobalShutdownTimeout::new(Duration::from_secs(5)).expect("5s is valid");

        let start = std::time::Instant::now();
        pool.shutdown_all_with_timeout(timeout).await;
        let elapsed = start.elapsed();

        // Should complete within timeout + 2s buffer for overhead.
        // Buffer accounts for: SIGTERM->SIGKILL escalation (2s) + test/CI variability.
        // Total: 5s timeout + 2s buffer = 7s max expected.
        assert!(
            elapsed < Duration::from_secs(7),
            "Shutdown should complete within global timeout. Elapsed: {:?}",
            elapsed
        );

        // All connections should be in Closed state
        let connections = pool.connections.lock().await;
        if let Some(handle) = connections.get(&ConnectionKey::for_server("hung_server")) {
            assert_eq!(
                handle.state(),
                ConnectionState::Closed,
                "Connection should be Closed after shutdown timeout"
            );
        }
    }

    /// Test that multiple servers shut down concurrently (O(1) not O(N) time).
    #[tokio::test]
    async fn multiple_servers_shutdown_concurrently_bounded_by_global_timeout() {
        let pool = LanguageServerPool::new();

        // Insert 3 hung servers - if sequential would be 3 * 5s = 15s
        for i in 0..3 {
            let handle = create_handle_with_key(
                ConnectionState::Ready,
                ConnectionKey::for_server(format!("hung_server_{}", i)),
            )
            .await;
            pool.connections.lock().await.insert(
                ConnectionKey::for_server(format!("hung_server_{}", i)),
                handle,
            );
        }

        // Use 5s timeout - should complete in ~5s even with 3 servers
        let timeout = GlobalShutdownTimeout::new(Duration::from_secs(5)).expect("5s is valid");

        let start = std::time::Instant::now();
        pool.shutdown_all_with_timeout(timeout).await;
        let elapsed = start.elapsed();

        // Key assertion: total time should be O(1), not O(N).
        // 3 servers would take 15s sequential, but should complete in ~5-7s parallel.
        // Buffer (3s) accounts for: SIGTERM->SIGKILL escalation (2s) + process spawn overhead
        // + CI variability. Total: 5s timeout + 3s buffer = 8s max expected.
        assert!(
            elapsed < Duration::from_secs(8),
            "3 servers should shut down in O(1) time, not O(N). Elapsed: {:?}",
            elapsed
        );

        // All connections should be in Closed state
        let connections = pool.connections.lock().await;
        for i in 0..3 {
            let key = ConnectionKey::for_server(format!("hung_server_{}", i));
            if let Some(handle) = connections.get(&key) {
                assert_eq!(
                    handle.state(),
                    ConnectionState::Closed,
                    "Connection {} should be Closed after parallel shutdown",
                    key
                );
            }
        }
    }

    // ============================================================
    // Force-kill Fallback Tests
    // ============================================================

    /// Test that shutdown_all_with_timeout ensures all connections reach Closed state.
    #[tokio::test]
    #[cfg(unix)]
    async fn shutdown_with_timeout_ensures_all_connections_closed() {
        let pool = LanguageServerPool::new();

        // Insert connections
        for i in 0..2 {
            let handle = create_handle_with_key(
                ConnectionState::Ready,
                ConnectionKey::for_server(format!("server_{}", i)),
            )
            .await;
            pool.connections
                .lock()
                .await
                .insert(ConnectionKey::for_server(format!("server_{}", i)), handle);
        }

        // Use minimum valid timeout (5s)
        let timeout = GlobalShutdownTimeout::new(Duration::from_secs(5)).expect("5s is valid");

        pool.shutdown_all_with_timeout(timeout).await;

        // All connections should be in Closed state (via graceful shutdown or force-kill)
        let connections = pool.connections.lock().await;
        for i in 0..2 {
            let key = ConnectionKey::for_server(format!("server_{}", i));
            if let Some(handle) = connections.get(&key) {
                assert_eq!(
                    handle.state(),
                    ConnectionState::Closed,
                    "Connection {} should be Closed after shutdown_all_with_timeout",
                    key
                );
            }
        }
    }

    // ============================================================
    // Writer Task Coordination Tests
    // ============================================================

    /// Test that graceful_shutdown waits for writer task to drain and return.
    ///
    /// ls-bridge-message-ordering: The 3-phase shutdown protocol ensures:
    /// 1. Stop signal sent to writer task
    /// 2. Writer task drains queue and confirms idle
    /// 3. Writer is reclaimed for LSP shutdown sequence
    #[tokio::test]
    async fn graceful_shutdown_coordinates_with_writer_task() {
        let handle = create_handle_with_state(ConnectionState::Ready).await;

        // Send a notification before shutdown (will be queued)
        let notification =
            super::super::protocol::JsonRpcNotification::new("test", serde_json::json!({}));
        let result = handle.send_notification(notification);
        assert_eq!(
            result,
            NotificationSendResult::Queued,
            "Should be able to send notification before shutdown"
        );

        // Perform graceful shutdown with timeout (ls-bridge-timeout-hierarchy: caller provides timeout).
        // Sink server doesn't respond, so handshake always times out. We verify the
        // writer task coordination (stop_and_reclaim) works by checking that the
        // notification was sent and shutdown progresses to Closing state.
        let start = std::time::Instant::now();
        let timeout_result =
            tokio::time::timeout(Duration::from_secs(3), handle.graceful_shutdown()).await;

        if timeout_result.is_err() {
            // Timeout: manually complete shutdown (simulates force_kill_all behavior)
            handle.complete_shutdown();
        }

        // Shutdown should reach Closed state within timeout + cleanup
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "Graceful shutdown should complete within 5 seconds (including timeout)"
        );

        // Verify shutdown completed (state is Closed)
        assert_eq!(
            handle.state(),
            ConnectionState::Closed,
            "State should be Closed after graceful shutdown completed"
        );
    }

    // ============================================================
    // Cancel Forwarding Tests
    // ============================================================

    /// Test that forward_cancel looks up downstream ID and sends cancel notification.
    ///
    /// This tests the full cancel forwarding flow:
    /// 1. Register a request with upstream ID mapping
    /// 2. Call forward_cancel with the upstream ID
    /// 3. Verify the cancel notification was sent with the correct downstream ID
    #[tokio::test]
    async fn forward_cancel_sends_notification_with_downstream_id() {
        use std::sync::Arc;

        // Create a pool and connection manually
        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        // Register a request with upstream ID
        let upstream_id = UpstreamId::Number(42);
        let (downstream_id, _response_rx) = handle
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register request");
        assert!(handle.router().claim_for_write(downstream_id));
        handle.router().mark_sent(downstream_id);

        // Insert the handle into the pool
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("lua"), Arc::clone(&handle));
        pool.register_upstream_request_for_handle(upstream_id.clone(), &handle);

        // Forward cancel request
        let result = pool.forward_cancel_by_upstream_id_with_notify(upstream_id.clone(), || {});

        // Should succeed (the notification was sent)
        assert!(
            result.is_ok(),
            "forward_cancel should succeed: {:?}",
            result.err()
        );

        // Verify the pending entry is still there (cancel does NOT remove it)
        assert_eq!(
            handle.router().pending_count(),
            1,
            "Pending entry should still exist after cancel"
        );

        // Verify the cancel_map entry is still there (cancel does NOT remove it)
        // The mapping is only removed when the actual response arrives
        assert_eq!(
            handle.router().lookup_downstream_ids(&upstream_id),
            vec![downstream_id],
            "Cancel map entry should still exist after cancel forwarding"
        );
    }

    /// `forward_cancel_downstream` sends the cancel for the EXACT downstream
    /// id it is given, with no upstream-id lookup — the formatting pipeline's
    /// per-step timeout uses it because the timed-out step's upstream-id
    /// mapping is already gone (router cleanup on future drop) and the
    /// upstream id can fan out to sibling regions' requests.
    #[tokio::test]
    async fn forward_cancel_downstream_sends_notification_for_specific_id() {
        use std::sync::Arc;

        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        // Two in-flight requests sharing one upstream id (sibling regions).
        let upstream_id = UpstreamId::Number(42);
        let (first_id, _rx1) = handle
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register first request");
        let (_second_id, _rx2) = handle
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register second request");

        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("lua"), Arc::clone(&handle));

        // Cancel exactly the first request by its downstream id.
        let result = pool
            .forward_cancel_downstream(&ConnectionKey::for_server("lua"), first_id)
            .await;
        assert!(
            result.is_ok(),
            "forward_cancel_downstream should succeed: {:?}",
            result.err()
        );

        // Pending entries and cancel mappings stay (cancel never removes them;
        // responses do).
        assert_eq!(handle.router().pending_count(), 2);
    }

    /// `forward_cancel_downstream` silently drops when there is no connection
    /// (best-effort semantics, same as forward_cancel).
    #[tokio::test]
    async fn forward_cancel_downstream_silently_drops_when_no_connection() {
        let pool = LanguageServerPool::new();

        let result = pool
            .forward_cancel_downstream(&ConnectionKey::for_server("nonexistent"), RequestId::new(7))
            .await;

        assert!(
            result.is_ok(),
            "best-effort cancel must not error on a missing connection: {:?}",
            result.err()
        );
    }

    /// Test that cancel forwarding silently drops when no connection exists (best-effort semantics).
    #[tokio::test]
    async fn forward_cancel_silently_drops_when_no_connection() {
        let pool = LanguageServerPool::new();
        let upstream_id = UpstreamId::Number(42);
        {
            let gone =
                create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("gone"))
                    .await;
            pool.register_upstream_request_for_handle(upstream_id.clone(), &gone);
        }

        let result = pool.forward_cancel_by_upstream_id_with_notify(upstream_id, || {});

        // Per best-effort semantics, this should succeed (silent drop)
        assert!(
            result.is_ok(),
            "forward_cancel should silently drop for nonexistent connection"
        );
    }

    /// Test that cancel forwarding silently drops when the upstream ID has no
    /// in-flight downstream request on the server (best-effort semantics).
    #[tokio::test]
    async fn forward_cancel_silently_drops_when_upstream_id_not_found() {
        use std::sync::Arc;

        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        // Insert connection but don't register any request with the router
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("lua"), Arc::clone(&handle));
        let upstream_id = UpstreamId::Number(999);
        pool.register_upstream_request_for_handle(upstream_id.clone(), &handle);

        let result = pool.forward_cancel_by_upstream_id_with_notify(upstream_id, || {});

        // Per best-effort semantics, this should succeed (silent drop)
        assert!(
            result.is_ok(),
            "forward_cancel should silently drop for unknown upstream ID"
        );
    }

    // ============================================================
    // Upstream Request Registry Tests
    // ============================================================

    /// Test that registering an upstream request stores the mapping.
    #[tokio::test]
    async fn register_upstream_request_stores_mapping() {
        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        pool.register_upstream_request_for_handle(UpstreamId::Number(42), &handle);

        let registry = pool.upstream_request_registry.lock().unwrap();
        let servers = registry
            .get(&UpstreamId::Number(42))
            .expect("should have entry");
        assert!(servers.contains_key(&ConnectionKey::for_server("lua")));
        assert_eq!(servers.len(), 1);
    }

    /// Test that unregister_upstream_request removes the mapping.
    #[tokio::test]
    async fn unregister_upstream_request_removes_mapping() {
        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        pool.register_upstream_request_for_handle(UpstreamId::Number(42), &handle);
        pool.unregister_upstream_request(
            &UpstreamId::Number(42),
            &ConnectionKey::for_server("lua"),
        );

        let registry = pool.upstream_request_registry.lock().unwrap();
        assert_eq!(registry.get(&UpstreamId::Number(42)), None);
    }

    /// `notify` wakes the upstream handler, whose cancellation path immediately
    /// tears down the registry entry (`unregister_all_for_upstream_id`). If the
    /// forwarder read the registry only after notifying, that cleanup could win
    /// the race and the downstream `$/cancelRequest` would silently vanish.
    /// The capture-before-notify contract makes the cleanup harmless.
    #[tokio::test]
    async fn forward_cancel_with_notify_survives_handler_cleanup_in_notify() {
        use std::sync::Arc;

        let pool = Arc::new(LanguageServerPool::new());
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        let upstream_id = UpstreamId::Number(42);
        let (downstream_id, _response_rx) = handle
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register request");
        assert!(handle.router().claim_for_write(downstream_id));
        handle.router().mark_sent(downstream_id);

        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("lua"), Arc::clone(&handle));
        pool.register_upstream_request_for_handle(upstream_id.clone(), &handle);

        // Simulate the handler waking on the cancel notification and running
        // its cleanup before the forwarding pass sends anything.
        let cleanup_pool = Arc::clone(&pool);
        let cleanup_id = upstream_id.clone();
        let result =
            pool.forward_cancel_by_upstream_id_with_notify(upstream_id.clone(), move || {
                cleanup_pool.unregister_all_for_upstream_id(Some(&cleanup_id));
            });

        assert!(
            result.is_ok(),
            "forwarding should succeed despite cleanup in notify: {:?}",
            result.err()
        );
        // The cancel must still have been sent: the pending entry stays (cancel
        // never removes it) and the router mapping still names the downstream id.
        assert_eq!(
            handle.router().lookup_downstream_ids(&upstream_id),
            vec![downstream_id],
            "downstream request should have been captured before notify ran"
        );
        assert_eq!(
            pool.cancel_metrics.snapshot().0,
            1,
            "exactly one $/cancelRequest should have been sent downstream"
        );
    }

    /// Whole-document fan-out issues multiple concurrent requests to the SAME
    /// server under one upstream id (one per injection region). Completing one
    /// region must not unregister the server while a sibling request is still
    /// in flight, or `forward_cancel_by_upstream_id` would skip that server
    /// and the sibling's cancel would never reach it.
    #[tokio::test]
    async fn unregister_upstream_request_keeps_server_while_sibling_requests_in_flight() {
        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        pool.register_upstream_request_for_handle(UpstreamId::Number(42), &handle);
        pool.register_upstream_request_for_handle(UpstreamId::Number(42), &handle);

        pool.unregister_upstream_request(
            &UpstreamId::Number(42),
            &ConnectionKey::for_server("lua"),
        );
        {
            let registry = pool.upstream_request_registry.lock().unwrap();
            assert!(
                registry.contains_key(&UpstreamId::Number(42)),
                "server must stay registered while its second request is in flight"
            );
        }

        pool.unregister_upstream_request(
            &UpstreamId::Number(42),
            &ConnectionKey::for_server("lua"),
        );
        let registry = pool.upstream_request_registry.lock().unwrap();
        assert_eq!(registry.get(&UpstreamId::Number(42)), None);
    }

    /// Test that forward_cancel_by_upstream_id uses the registry to find the language.
    #[tokio::test]
    async fn forward_cancel_by_upstream_id_uses_registry() {
        use std::sync::Arc;

        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        // Register a request with upstream ID mapping in ResponseRouter
        let upstream_id = UpstreamId::Number(42);
        let (downstream_id, _response_rx) = handle
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register request");
        assert!(handle.router().claim_for_write(downstream_id));
        handle.router().mark_sent(downstream_id);

        // Insert the handle into the pool
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("lua"), Arc::clone(&handle));

        // Register the upstream request in the registry
        pool.register_upstream_request_for_handle(upstream_id.clone(), &handle);

        // Forward cancel by upstream ID only (no language parameter)
        let result = pool.forward_cancel_by_upstream_id_with_notify(upstream_id.clone(), || {});

        // Should succeed because the registry has the mapping
        assert!(
            result.is_ok(),
            "forward_cancel_by_upstream_id should succeed: {:?}",
            result.err()
        );
    }

    /// Test that forward_cancel_by_upstream_id silently drops when not in registry (best-effort semantics).
    #[tokio::test]
    async fn forward_cancel_by_upstream_id_silently_drops_when_not_in_registry() {
        let pool = LanguageServerPool::new();

        // Don't register anything in the registry
        let result = pool.forward_cancel_by_upstream_id_with_notify(UpstreamId::Number(999), || {});

        // Per best-effort semantics, this should succeed (silent drop)
        assert!(
            result.is_ok(),
            "forward_cancel_by_upstream_id should silently drop for unknown ID"
        );
    }

    /// Per LSP spec, a cancelled request still receives a response (either the normal
    /// result or an error with code -32800). The cancel forwarding mechanism must
    /// preserve the pending entry so the eventual downstream response can be delivered.
    #[tokio::test]
    async fn response_forwarding_works_after_cancel() {
        use std::sync::Arc;

        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        // Register a request with upstream ID
        let upstream_id = UpstreamId::Number(42);
        let (downstream_id, response_rx) = handle
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register request");
        assert!(handle.router().claim_for_write(downstream_id));
        handle.router().mark_sent(downstream_id);

        // Insert the handle into the pool
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("lua"), Arc::clone(&handle));
        pool.register_upstream_request_for_handle(upstream_id.clone(), &handle);

        // Forward cancel request (simulating client cancelling the request)
        let cancel_result =
            pool.forward_cancel_by_upstream_id_with_notify(upstream_id.clone(), || {});
        assert!(cancel_result.is_ok(), "cancel should succeed");

        // Now simulate the downstream server responding (with a normal result)
        // This could also be a -32800 RequestCancelled error, but a normal result
        // is also valid if the server finished before processing the cancel
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": downstream_id.as_i64(),
            "result": {
                "contents": "Hover content even though request was cancelled"
            }
        });

        // Route the response through the router
        let result = handle.router().route(response.clone());
        assert_eq!(
            result,
            RouteResult::Delivered,
            "response should be delivered even after cancel"
        );

        // The original requester should receive the response
        let received = response_rx
            .await
            .expect("should receive response after cancel");
        assert_eq!(received["id"], downstream_id.as_i64());
        assert_eq!(
            received["result"]["contents"],
            "Hover content even though request was cancelled"
        );

        // After routing, the pending entry should be cleaned up
        assert_eq!(
            handle.router().pending_count(),
            0,
            "pending entry should be removed after response"
        );
        assert!(
            handle
                .router()
                .lookup_downstream_ids(&upstream_id)
                .is_empty(),
            "cancel map entry should be removed after response"
        );
    }

    /// Test that error response (-32800 RequestCancelled) works after cancel.
    ///
    /// Per LSP spec, when a server receives a cancel notification and chooses
    /// to honour it, it should respond with error code -32800 (RequestCancelled).
    /// This test verifies that such error responses are properly forwarded.
    #[tokio::test]
    async fn cancelled_error_response_forwarding_works() {
        use std::sync::Arc;

        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        // Register a request with upstream ID
        let upstream_id = UpstreamId::Number(42);
        let (downstream_id, response_rx) = handle
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register request");

        // Insert the handle into the pool
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("lua"), Arc::clone(&handle));
        pool.register_upstream_request_for_handle(upstream_id.clone(), &handle);

        // Forward cancel request
        let cancel_result =
            pool.forward_cancel_by_upstream_id_with_notify(upstream_id.clone(), || {});
        assert!(cancel_result.is_ok(), "cancel should succeed");

        // Simulate the downstream server responding with RequestCancelled error
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": downstream_id.as_i64(),
            "error": {
                "code": -32800,
                "message": "Request cancelled"
            }
        });

        // Route the response through the router
        let result = handle.router().route(response.clone());
        assert_eq!(
            result,
            RouteResult::Delivered,
            "error response should be delivered after cancel"
        );

        // The original requester should receive the error response
        let received = response_rx.await.expect("should receive error response");
        assert_eq!(received["id"], downstream_id.as_i64());
        assert_eq!(received["error"]["code"], -32800);
        assert_eq!(received["error"]["message"], "Request cancelled");
    }

    // ============================================================
    // Cancel Forwarding Metrics Tests
    // ============================================================

    /// Test that metrics are recorded for successful cancel forwarding.
    #[tokio::test]
    async fn cancel_metrics_records_success() {
        use std::sync::Arc;

        let pool = LanguageServerPool::new();
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;

        // Register a request with upstream ID
        let upstream_id = UpstreamId::Number(42);
        let (downstream_id, _response_rx) = handle
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register request");
        assert!(handle.router().claim_for_write(downstream_id));
        handle.router().mark_sent(downstream_id);

        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("lua"), Arc::clone(&handle));
        pool.register_upstream_request_for_handle(upstream_id.clone(), &handle);

        // Forward cancel
        let _ = pool.forward_cancel_by_upstream_id_with_notify(upstream_id.clone(), || {});

        // Check metrics
        let (successful, no_conn, not_ready, unknown_id, not_in_reg) =
            pool.cancel_metrics().snapshot();
        assert_eq!(successful, 1, "Should record 1 successful cancel");
        assert_eq!(no_conn, 0);
        assert_eq!(not_ready, 0);
        assert_eq!(unknown_id, 0);
        assert_eq!(not_in_reg, 0);
    }

    /// The synchronous middleware path is the only one production takes, so
    /// every way it drops a cancel must stay as observable as the async
    /// path's: a producer whose process is gone, a producer that is not yet
    /// ready, an id the producer never routed, and an id absent from the
    /// registry each have their own counter.
    #[tokio::test]
    async fn sync_cancel_records_metrics_for_every_dropped_producer() {
        let pool = LanguageServerPool::new();

        // No live producer: the registration outlives the handle it named.
        // The scope is load-bearing — the registry keeps only a `Weak`, so
        // dropping the last `Arc` here is what makes the upgrade fail. If a
        // future helper retains the handle, this case silently becomes
        // `not_ready` or `unknown_id` instead.
        {
            let gone = create_handle_with_key(
                ConnectionState::Ready,
                ConnectionKey::for_server("gone_lang"),
            )
            .await;
            pool.register_upstream_request_for_handle(UpstreamId::Number(1), &gone);
        }
        let _ = pool.forward_cancel_by_upstream_id_if_current_sync(
            UpstreamId::Number(1),
            || true,
            || {},
        );

        // Not in registry.
        let _ = pool.forward_cancel_by_upstream_id_if_current_sync(
            UpstreamId::Number(999),
            || true,
            || {},
        );

        // Producer still initializing.
        let handle_init = create_handle_with_key(
            ConnectionState::Initializing,
            ConnectionKey::for_server("init_lang"),
        )
        .await;
        pool.register_upstream_request_for_handle(UpstreamId::Number(2), &handle_init);
        let _ = pool.forward_cancel_by_upstream_id_if_current_sync(
            UpstreamId::Number(2),
            || true,
            || {},
        );

        // Ready producer that never routed this upstream id.
        let handle_ready = create_handle_with_key(
            ConnectionState::Ready,
            ConnectionKey::for_server("ready_lang"),
        )
        .await;
        pool.register_upstream_request_for_handle(UpstreamId::Number(3), &handle_ready);
        let _ = pool.forward_cancel_by_upstream_id_if_current_sync(
            UpstreamId::Number(3),
            || true,
            || {},
        );

        let (successful, no_conn, not_ready, unknown_id, not_in_reg) =
            pool.cancel_metrics().snapshot();
        assert_eq!(successful, 0, "no cancel reached a downstream");
        assert_eq!(no_conn, 1, "the dropped producer must be counted");
        assert_eq!(not_ready, 1, "the initializing producer must be counted");
        assert_eq!(unknown_id, 1, "the unrouted upstream id must be counted");
        assert_eq!(
            not_in_reg, 1,
            "the unregistered upstream id must be counted"
        );
    }

    // ========================================
    // Process-sharing didClose tests
    // ========================================

    /// Test that send_didclose_notification uses server_name, not language, for connection lookup.
    ///
    /// In process-sharing scenarios, the language (e.g., "typescript") differs from the
    /// server_name (e.g., "tsgo"). didClose must use server_name to find the correct connection.
    ///
    /// This test verifies the fix for the bug where send_didclose_notification used
    /// virtual_uri.language() instead of the server_name parameter.
    #[tokio::test]
    async fn send_didclose_uses_server_name_not_language_for_connection_lookup() {
        use super::super::protocol::VirtualDocumentUri;
        use std::sync::Arc;

        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();

        // Create a virtual document with language="typescript" (for URI/extension)
        // but we'll use server_name="tsgo" for connection lookup
        let virtual_uri =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "typescript", TEST_ULID_LUA_0);

        // Insert a connection keyed by "tsgo" (server_name), NOT "typescript" (language)
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("tsgo")).await;
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("tsgo"), Arc::clone(&handle));

        // Verify there is NO connection for "typescript" (the language)
        {
            let connections = pool.connections.lock().await;
            assert!(
                connections
                    .get(&ConnectionKey::for_server("typescript"))
                    .is_none(),
                "Should NOT have a 'typescript' connection"
            );
            assert!(
                connections
                    .get(&ConnectionKey::for_server("tsgo"))
                    .is_some(),
                "Should have a 'tsgo' connection"
            );
        }

        // Send didClose with server_name="tsgo"
        // This should succeed because we look up by server_name, not language
        let result = pool
            .send_didclose_notification(&virtual_uri, &ConnectionKey::for_server("tsgo"))
            .await;
        assert!(
            result.is_ok(),
            "send_didclose_notification should succeed when using server_name 'tsgo': {:?}",
            result.err()
        );

        // Verify connection is still Ready (not closed)
        {
            let connections = pool.connections.lock().await;
            let handle = connections
                .get(&ConnectionKey::for_server("tsgo"))
                .expect("Connection should exist");
            assert_eq!(
                handle.state(),
                ConnectionState::Ready,
                "Connection should remain Ready after didClose"
            );
        }
    }

    /// Test that close_single_virtual_doc routes didClose using server_name from OpenedVirtualDoc.
    ///
    /// When a document is tracked with server_name="tsgo" but language="typescript",
    /// close_single_virtual_doc should use the stored server_name for didClose routing.
    #[tokio::test]
    async fn close_single_virtual_doc_uses_server_name_for_process_sharing() {
        use super::super::protocol::VirtualDocumentUri;
        use std::sync::Arc;

        let pool = LanguageServerPool::new();
        let host_uri = Url::parse("file:///project/doc.md").unwrap();

        // Create a virtual document with language="typescript"
        let virtual_uri =
            VirtualDocumentUri::new(&url_to_uri(&host_uri), "typescript", TEST_ULID_LUA_0);

        // Register the document with server_name="tsgo" (process-sharing scenario)
        // This simulates what happens when a typescript block uses the tsgo server
        pool.register_opened_document(&host_uri, &virtual_uri, &ConnectionKey::for_server("tsgo"))
            .await;

        // Insert a connection keyed by "tsgo" (NOT "typescript")
        let handle =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("tsgo")).await;
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("tsgo"), Arc::clone(&handle));

        // Close the host document - this triggers close_single_virtual_doc internally
        let closed_docs = pool.close_host_document(&host_uri).await;

        // Verify the document was closed
        assert_eq!(closed_docs.len(), 1, "Should have closed 1 document");
        assert_eq!(
            closed_docs[0].virtual_uri.language(),
            "typescript",
            "Closed doc should have language 'typescript'"
        );
        assert_eq!(
            closed_docs[0].connection_key,
            ConnectionKey::for_server("tsgo"),
            "Closed doc should have server_name 'tsgo'"
        );

        // Verify the document is no longer tracked
        assert!(
            !pool.is_document_opened(&virtual_uri),
            "Document should no longer be marked as opened"
        );

        // Verify connection is still Ready (not closed)
        {
            let connections = pool.connections.lock().await;
            let handle = connections
                .get(&ConnectionKey::for_server("tsgo"))
                .expect("Connection should exist");
            assert_eq!(
                handle.state(),
                ConnectionState::Ready,
                "Connection should remain Ready after close_host_document"
            );
        }
    }

    // ============================================================
    // Eager Spawn Tests
    // ============================================================

    /// Test that ensure_server_ready spawns a server and stores it in the pool.
    ///
    /// This test verifies the eager spawn behavior:
    /// 1. Connection entry is created and stored in pool
    /// 2. State may be Initializing or Failed (devnull doesn't respond, so it times out)
    /// 3. No didOpen is sent (that happens lazily on first request)
    ///
    /// Note: With devnull_config, the handshake will fail because the mock server
    /// doesn't respond. This test verifies that spawning happens, not handshake success.
    /// The real-server test below verifies the full Ready transition.
    ///
    /// Uses a short timeout to avoid test slowness with devnull
    /// (ensure_server_ready uses 30s which causes slow test runtime).
    #[tokio::test]
    async fn ensure_server_ready_spawns_connection_entry() {
        let pool = LanguageServerPool::new();
        let config = devnull_config();
        let short_timeout = Duration::from_millis(100);

        // Before: no connection exists
        {
            let connections = pool.connections.lock().await;
            assert!(!connections.contains_key(&ConnectionKey::for_server("test-server")));
        }

        // Spawn server (ignoring errors like ensure_server_ready does)
        let _ = pool
            .get_or_create_connection_with_timeout(
                "test-server",
                &config,
                None,
                short_timeout,
                None,
            )
            .await;

        // After: connection entry exists (state may be Initializing or Failed)
        // With devnull, the handshake times out quickly, so it transitions to Failed
        {
            let connections = pool.connections.lock().await;
            assert!(
                connections.contains_key(&ConnectionKey::for_server("test-server")),
                "Connection entry should be created by ensure_server_ready"
            );
            // We don't assert specific state because devnull's behavior varies:
            // - May be Initializing if timeout hasn't elapsed yet
            // - May be Failed if handshake timed out
        }
    }

    /// Test that ensure_server_ready is idempotent - calling twice doesn't spawn a second server.
    ///
    /// Uses a short timeout (100ms) instead of `ensure_server_ready` (which uses 30s default)
    /// to avoid test slowness with devnull config where handshake always times out.
    #[tokio::test]
    async fn ensure_server_ready_is_idempotent() {
        let pool = LanguageServerPool::new();
        let config = devnull_config();

        // Use short timeout to avoid test slowness with devnull
        // (ensure_server_ready uses 30s which causes ~60s test runtime)
        let short_timeout = Duration::from_millis(100);

        // Call twice (ignoring errors like ensure_server_ready does)
        let _ = pool
            .get_or_create_connection_with_timeout(
                "test-server",
                &config,
                None,
                short_timeout,
                None,
            )
            .await;
        let _ = pool
            .get_or_create_connection_with_timeout(
                "test-server",
                &config,
                None,
                short_timeout,
                None,
            )
            .await;

        // Should still have exactly one connection
        {
            let connections = pool.connections.lock().await;
            assert_eq!(connections.len(), 1, "Should have exactly one connection");
        }
    }

    /// Test that ensure_server_ready with a real server eventually transitions to Ready.
    #[tokio::test]
    async fn ensure_server_ready_with_real_server_transitions_to_ready() {
        if !is_lua_ls_available() {
            return;
        }

        let pool = LanguageServerPool::new();
        let config = lua_ls_config();

        // Spawn server eagerly
        pool.ensure_server_ready("lua-ls", &config).await;

        // Wait for handshake to complete (up to 10 seconds)
        let handle = {
            let connections = pool.connections.lock().await;
            connections
                .get(&ConnectionKey::for_server("lua-ls"))
                .cloned()
                .expect("Connection handle should exist after ensure_server_ready")
        };
        let ready = handle.wait_for_ready(Duration::from_secs(10)).await.is_ok();

        assert!(
            ready,
            "Server should transition to Ready state after handshake"
        );
    }

    // ============================================================
    // Wait-for-Ready Tests
    // ============================================================

    /// Test that get_or_create_connection_wait_ready waits for initializing server.
    ///
    /// This tests the wait-for-ready behavior:
    /// 1. Connection is in Initializing state
    /// 2. get_or_create_connection would fail fast
    /// 3. get_or_create_connection_wait_ready waits and returns once Ready
    #[tokio::test]
    async fn get_or_create_connection_wait_ready_waits_for_initializing_server() {
        use std::sync::Arc;

        let pool = Arc::new(LanguageServerPool::new());
        let config = devnull_config();

        // Insert a connection in Initializing state
        let handle = create_handle_with_key(
            ConnectionState::Initializing,
            ConnectionKey::for_server("test-server"),
        )
        .await;
        let handle_clone = Arc::clone(&handle);
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("test-server"), handle);

        // Spawn a task that will transition to Ready after a delay
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            handle_clone.set_state(ConnectionState::Ready);
        });

        // Call get_or_create_connection_wait_ready - should wait and succeed
        let result = pool
            .get_or_create_connection_wait_ready(
                "test-server",
                &config,
                None,
                Duration::from_secs(1),
            )
            .await;

        // Should succeed after waiting for Ready state
        assert!(
            result.is_ok(),
            "Should succeed after waiting for Ready: {:?}",
            result.err()
        );

        let handle = result.unwrap();
        assert_eq!(
            handle.state(),
            ConnectionState::Ready,
            "Returned handle should be in Ready state"
        );
    }

    /// Test that get_or_create_connection_wait_ready fails when server fails during wait.
    #[tokio::test]
    async fn get_or_create_connection_wait_ready_fails_when_server_fails() {
        use std::sync::Arc;

        let pool = Arc::new(LanguageServerPool::new());
        let config = devnull_config();

        // Insert a connection in Initializing state
        let handle = create_handle_with_key(
            ConnectionState::Initializing,
            ConnectionKey::for_server("test-server"),
        )
        .await;
        let handle_clone = Arc::clone(&handle);
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("test-server"), handle);

        // Spawn a task that will transition to Failed after a delay
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            handle_clone.set_state(ConnectionState::Failed);
        });

        // Call get_or_create_connection_wait_ready - should fail
        let result = pool
            .get_or_create_connection_wait_ready(
                "test-server",
                &config,
                None,
                Duration::from_secs(1),
            )
            .await;

        // Should fail due to Failed state transition
        assert!(
            result.is_err(),
            "Should fail when server transitions to Failed"
        );
        let err = result.err().expect("Should have error");
        assert!(
            err.to_string().contains("failed during initialization"),
            "Error should mention initialization failure: {}",
            err
        );
    }

    /// Test that get_or_create_connection_wait_ready times out properly.
    #[tokio::test]
    async fn get_or_create_connection_wait_ready_times_out() {
        let pool = LanguageServerPool::new();
        let config = devnull_config();

        // Insert a connection in Initializing state that won't transition
        let handle = create_handle_with_key(
            ConnectionState::Initializing,
            ConnectionKey::for_server("test-server"),
        )
        .await;
        pool.connections
            .lock()
            .await
            .insert(ConnectionKey::for_server("test-server"), handle);

        // Call with short timeout - should timeout
        let result = pool
            .get_or_create_connection_wait_ready(
                "test-server",
                &config,
                None,
                Duration::from_millis(50),
            )
            .await;

        // Should fail with timeout
        assert!(result.is_err(), "Should timeout");
        let err = result.err().expect("Should have error");
        assert_eq!(
            err.kind(),
            io::ErrorKind::TimedOut,
            "Error should be TimedOut"
        );
    }

    /// Test that get_or_create_connection_wait_ready returns immediately when Ready.
    #[tokio::test]
    async fn get_or_create_connection_wait_ready_returns_immediately_when_ready() {
        if !is_lua_ls_available() {
            return;
        }

        let pool = LanguageServerPool::new();
        let config = lua_ls_config();

        // First call establishes Ready connection
        let handle1 = pool
            .get_or_create_connection("lua", &config, None)
            .await
            .expect("should establish connection");
        assert_eq!(handle1.state(), ConnectionState::Ready);

        // Second call via wait_ready should return immediately
        let start = std::time::Instant::now();
        let handle2 = pool
            .get_or_create_connection_wait_ready("lua", &config, None, Duration::from_secs(1))
            .await
            .expect("should return Ready connection");
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "Should return immediately for Ready connection"
        );
        assert_eq!(handle2.state(), ConnectionState::Ready);
    }

    // ============================================================
    // Multi-Server Cancel Forwarding Tests
    // ============================================================

    /// Two Ready producers on distinct pool keys, for the fan-out registry
    /// tests that register one upstream id against both.
    async fn two_ready_handles() -> (Arc<ConnectionHandle>, Arc<ConnectionHandle>) {
        (
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua-ls"))
                .await,
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("pyright"))
                .await,
        )
    }

    /// Test that registering multiple servers for the same upstream ID creates a set.
    #[tokio::test]
    async fn register_upstream_request_multiple_servers_creates_set() {
        let pool = LanguageServerPool::new();
        let upstream_id = UpstreamId::Number(42);
        let (lua, pyright) = two_ready_handles().await;

        pool.register_upstream_request_for_handle(upstream_id.clone(), &lua);
        pool.register_upstream_request_for_handle(upstream_id.clone(), &pyright);

        let registry = pool.upstream_request_registry.lock().unwrap();
        let servers = registry.get(&upstream_id).expect("should have entry");

        assert!(servers.contains_key(&ConnectionKey::for_server("lua-ls")));
        assert!(servers.contains_key(&ConnectionKey::for_server("pyright")));
        assert_eq!(servers.len(), 2);
    }

    /// Test that unregistering removes only the specified server from the set.
    #[tokio::test]
    async fn unregister_upstream_request_removes_single_server() {
        let pool = LanguageServerPool::new();
        let upstream_id = UpstreamId::Number(42);
        let (lua, pyright) = two_ready_handles().await;

        pool.register_upstream_request_for_handle(upstream_id.clone(), &lua);
        pool.register_upstream_request_for_handle(upstream_id.clone(), &pyright);
        pool.unregister_upstream_request(&upstream_id, &ConnectionKey::for_server("lua-ls"));

        let registry = pool.upstream_request_registry.lock().unwrap();
        let servers = registry.get(&upstream_id).expect("should still have entry");

        assert!(!servers.contains_key(&ConnectionKey::for_server("lua-ls")));
        assert!(servers.contains_key(&ConnectionKey::for_server("pyright")));
        assert_eq!(servers.len(), 1);
    }

    /// Test that unregistering the last server cleans up the entire entry.
    #[tokio::test]
    async fn unregister_upstream_request_cleans_up_empty_set() {
        let pool = LanguageServerPool::new();
        let upstream_id = UpstreamId::Number(42);
        let lua =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua-ls"))
                .await;

        pool.register_upstream_request_for_handle(upstream_id.clone(), &lua);
        pool.unregister_upstream_request(&upstream_id, &ConnectionKey::for_server("lua-ls"));

        let registry = pool.upstream_request_registry.lock().unwrap();
        assert!(
            registry.get(&upstream_id).is_none(),
            "entry should be removed when set is empty"
        );
    }

    /// Test that forward_cancel_by_upstream_id iterates over all servers.
    #[tokio::test]
    async fn forward_cancel_by_upstream_id_iterates_all_servers() {
        use std::sync::Arc;

        let pool = LanguageServerPool::new();
        let upstream_id = UpstreamId::Number(42);

        // Create two Ready connections with registered requests
        let handle_lua =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua-ls"))
                .await;
        let (downstream_id_lua, _rx_lua) = handle_lua
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register lua request");
        assert!(handle_lua.router().claim_for_write(downstream_id_lua));
        handle_lua.router().mark_sent(downstream_id_lua);

        let handle_py =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("pyright"))
                .await;
        let (downstream_id_py, _rx_py) = handle_py
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register py request");
        assert!(handle_py.router().claim_for_write(downstream_id_py));
        handle_py.router().mark_sent(downstream_id_py);

        // Insert handles
        {
            let mut connections = pool.connections.lock().await;
            connections.insert(ConnectionKey::for_server("lua-ls"), Arc::clone(&handle_lua));
            connections.insert(ConnectionKey::for_server("pyright"), Arc::clone(&handle_py));
        }

        // Register both servers for the same upstream ID
        pool.register_upstream_request_for_handle(upstream_id.clone(), &handle_lua);
        pool.register_upstream_request_for_handle(upstream_id.clone(), &handle_py);

        // Forward cancel - should succeed for both servers
        let result = pool.forward_cancel_by_upstream_id_with_notify(upstream_id.clone(), || {});
        assert!(result.is_ok());

        // Verify metrics show 2 successful cancels
        let (successful, _, _, _, _) = pool.cancel_metrics().snapshot();
        assert_eq!(
            successful, 2,
            "should have forwarded cancel to both servers"
        );
    }

    /// Test that unregister_all_for_upstream_id removes the entire entry at once.
    #[tokio::test]
    async fn unregister_all_for_upstream_id_removes_entire_entry() {
        let pool = LanguageServerPool::new();
        let upstream_id = UpstreamId::Number(42);
        let (lua, pyright) = two_ready_handles().await;

        pool.register_upstream_request_for_handle(upstream_id.clone(), &lua);
        pool.register_upstream_request_for_handle(upstream_id.clone(), &pyright);
        pool.unregister_all_for_upstream_id(Some(&upstream_id));

        let registry = pool.upstream_request_registry.lock().unwrap();
        assert!(
            registry.get(&upstream_id).is_none(),
            "entire entry should be removed"
        );
    }

    /// Test that unregister_all_for_upstream_id is idempotent (no-op on missing entry).
    #[test]
    fn unregister_all_for_upstream_id_is_idempotent() {
        let pool = LanguageServerPool::new();
        let upstream_id = UpstreamId::Number(99);

        // Should not panic when called on non-existent entry
        pool.unregister_all_for_upstream_id(Some(&upstream_id));

        let registry = pool.upstream_request_registry.lock().unwrap();
        assert!(registry.get(&upstream_id).is_none());
    }

    // ============================================================
    // forward_didchange multi-server tests
    // ============================================================

    #[tokio::test]
    async fn forward_didchange_waits_for_pending_didopen_then_sends() {
        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/pending-open.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua_ls");
        let handle = create_handle_with_key(ConnectionState::Ready, connection_key.clone()).await;
        pool.connections
            .lock()
            .await
            .insert(connection_key.clone(), handle);

        let transition = pool.open_transition_lock(&virtual_uri, &connection_key);
        let transition_guard = transition.lock().await;
        assert!(
            pool.document_tracker
                .try_claim_for_open(&virtual_uri, &connection_key)
                .await
        );
        let claim = pool
            .document_tracker
            .open_claim_waiter(&virtual_uri, &connection_key)
            .unwrap();
        pool.document_tracker
            .register_pending_document(&host_uri, &virtual_uri, &connection_key)
            .await;

        let forwarding = {
            let pool = Arc::clone(&pool);
            let host_uri = host_uri.clone();
            tokio::spawn(async move {
                pool.forward_didchange_to_opened_docs(
                    &host_uri,
                    1,
                    &[crate::lsp::bridge::coordinator::BridgeInjection {
                        language: "lua".to_string(),
                        region_id: TEST_ULID_LUA_0.to_string(),
                        content: "print('new')".to_string(),
                        held: false,
                        prepared: None,
                    }],
                )
                .await;
            })
        };
        tokio::task::yield_now().await;
        assert!(
            !forwarding.is_finished(),
            "didChange must serialize behind the pending didOpen"
        );

        assert!(
            pool.document_tracker
                .mark_open_sent(
                    &virtual_uri,
                    &connection_key,
                    pool.document_tracker.connection_generation(&connection_key),
                    &claim,
                )
                .await
        );
        drop(transition_guard);
        forwarding.await.unwrap();
        assert_eq!(
            pool.increment_document_version(&virtual_uri, &connection_key)
                .await,
            Some(3),
            "didChange should advance version after didOpen promotion"
        );
    }

    /// The didOpen's promotion outlives a cancelled caller, so the content
    /// it opened with must be recorded as sent by the promotion itself:
    /// otherwise the server holds a document the tracker has no content for,
    /// and recording only after the transition is released also lets a
    /// didChange serialized behind it be overwritten by the older content.
    #[tokio::test]
    async fn didopen_records_its_content_even_when_the_caller_is_cancelled() {
        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/cancelled-open.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua");
        // Stalled after its claim, so the version map can be taken before
        // its promotion needs it.
        let registrations = pool.document_tracker.lock_host_to_virtual_for_test().await;
        let (sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        let task = {
            let pool = Arc::clone(&pool);
            let host_uri = host_uri.clone();
            let virtual_uri = virtual_uri.clone();
            let connection_key = connection_key.clone();
            let mut sender = sender;
            tokio::spawn(async move {
                pool.ensure_document_opened(
                    &mut sender,
                    &host_uri,
                    &virtual_uri,
                    "print('sent')",
                    &connection_key,
                )
                .await
            })
        };

        // Park the detached promotion on the version map, then cancel the
        // caller that awaits it.
        tokio::time::timeout(Duration::from_secs(1), async {
            while pool
                .document_tracker
                .open_claim_waiter(&virtual_uri, &connection_key)
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the open claims the document");
        let versions = pool
            .document_tracker
            .lock_document_versions_for_test()
            .await;
        drop(registrations);
        tokio::time::timeout(Duration::from_secs(1), async {
            while rx.try_recv().is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the didOpen is queued");
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "the caller awaits the promotion");
        task.abort();
        let _ = task.await;
        drop(versions);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !pool
                .document_tracker
                .is_document_opened_on_connection(&virtual_uri, &connection_key)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached promotion finishes after caller cancellation");

        assert!(
            pool.document_tracker.downstream_holds(
                &virtual_uri.to_uri_string(),
                "print('sent')",
                &connection_key,
                pool.sync_sequence(),
            ),
            "the opened content is recorded as what the server holds"
        );
    }

    /// A didChange serialized behind the didOpen takes the open transition
    /// next; by then the opened content must already be recorded as sent, or
    /// the opener's late record overwrites the didChange's newer content.
    #[tokio::test]
    async fn didopen_records_its_content_before_releasing_the_transition() {
        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/open-then-change.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);
        let connection_key = ConnectionKey::for_server("lua");
        // Stalled after its claim, so the version map can be taken before
        // its promotion needs it.
        let registrations = pool.document_tracker.lock_host_to_virtual_for_test().await;
        let (sender, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        let opening = {
            let pool = Arc::clone(&pool);
            let host_uri = host_uri.clone();
            let virtual_uri = virtual_uri.clone();
            let connection_key = connection_key.clone();
            let mut sender = sender;
            tokio::spawn(async move {
                pool.ensure_document_opened(
                    &mut sender,
                    &host_uri,
                    &virtual_uri,
                    "print('sent')",
                    &connection_key,
                )
                .await
            })
        };

        // Park the promotion on the version map while it holds the
        // transition, and queue a waiter on that transition behind it.
        tokio::time::timeout(Duration::from_secs(1), async {
            while pool
                .document_tracker
                .open_claim_waiter(&virtual_uri, &connection_key)
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the open claims the document");
        let versions = pool
            .document_tracker
            .lock_document_versions_for_test()
            .await;
        drop(registrations);
        tokio::time::timeout(Duration::from_secs(1), async {
            while rx.try_recv().is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the didOpen is queued");
        let next_transition_holder = {
            let pool = Arc::clone(&pool);
            let virtual_uri = virtual_uri.clone();
            let connection_key = connection_key.clone();
            tokio::spawn(async move {
                let transition = pool.open_transition_lock(&virtual_uri, &connection_key);
                let _guard = transition.lock().await;
                pool.document_tracker.downstream_holds(
                    &virtual_uri.to_uri_string(),
                    "print('sent')",
                    &connection_key,
                    pool.sync_sequence(),
                )
            })
        };
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(
            !next_transition_holder.is_finished(),
            "the waiter queues behind the promotion's transition"
        );
        drop(versions);

        assert!(
            next_transition_holder.await.unwrap(),
            "the opened content is recorded before the transition is released"
        );
        opening.await.unwrap().expect("didOpen enqueues");
    }

    /// When the same virtual doc is opened on two servers (e.g., emmylua and lua_ls),
    /// didChange must be forwarded to both.
    #[tokio::test]
    async fn forward_didchange_sends_to_all_servers() {
        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Register the same virtual doc for two servers
        pool.register_opened_document(
            &host_uri,
            &virtual_uri,
            &ConnectionKey::for_server("emmylua"),
        )
        .await;
        pool.register_opened_document(
            &host_uri,
            &virtual_uri,
            &ConnectionKey::for_server("lua_ls"),
        )
        .await;

        // Insert Ready connections for both servers
        {
            let handle_emmylua = create_handle_with_key(
                ConnectionState::Ready,
                ConnectionKey::for_server("emmylua"),
            )
            .await;
            let handle_lua_ls =
                create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua_ls"))
                    .await;
            let mut connections = pool.connections.lock().await;
            connections.insert(ConnectionKey::for_server("emmylua"), handle_emmylua);
            connections.insert(ConnectionKey::for_server("lua_ls"), handle_lua_ls);
        }

        // Forward didChange
        let injections = vec![crate::lsp::bridge::coordinator::BridgeInjection {
            language: "lua".to_string(),
            region_id: TEST_ULID_LUA_0.to_string(),
            content: "print('hello')".to_string(),
            held: false,
            prepared: None,
        }];
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.forward_didchange_to_opened_docs(&host_uri, 1, &injections)
            .await;

        // Verify both servers got their versions incremented (1 -> 2)
        let version_emmylua = pool
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("emmylua"))
            .await;
        let version_lua_ls = pool
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("lua_ls"))
            .await;

        // After forward_didchange incremented once (1->2), our manual increment makes it 2->3
        assert_eq!(
            version_emmylua,
            Some(3),
            "emmylua should have version 3 (opened=1, didChange=2, test-increment=3)"
        );
        assert_eq!(
            version_lua_ls,
            Some(3),
            "lua_ls should have version 3 (opened=1, didChange=2, test-increment=3)"
        );
    }

    /// Test that forward_didchange skips servers in Initializing state.
    ///
    /// Only Ready servers should receive didChange notifications.
    /// Initializing servers haven't completed handshake yet.
    #[tokio::test]
    async fn forward_didchange_skips_initializing_server() {
        let pool = Arc::new(LanguageServerPool::new());
        let host_uri = Url::parse("file:///test/doc.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(&url_to_uri(&host_uri), "lua", TEST_ULID_LUA_0);

        // Register the same virtual doc for two servers
        pool.register_opened_document(
            &host_uri,
            &virtual_uri,
            &ConnectionKey::for_server("ready_server"),
        )
        .await;
        pool.register_opened_document(
            &host_uri,
            &virtual_uri,
            &ConnectionKey::for_server("init_server"),
        )
        .await;

        // One Ready, one Initializing
        {
            let handle_ready = create_handle_with_key(
                ConnectionState::Ready,
                ConnectionKey::for_server("ready_server"),
            )
            .await;
            let handle_init = create_handle_with_key(
                ConnectionState::Initializing,
                ConnectionKey::for_server("init_server"),
            )
            .await;
            let mut connections = pool.connections.lock().await;
            connections.insert(ConnectionKey::for_server("ready_server"), handle_ready);
            connections.insert(ConnectionKey::for_server("init_server"), handle_init);
        }

        // Forward didChange
        let injections = vec![crate::lsp::bridge::coordinator::BridgeInjection {
            language: "lua".to_string(),
            region_id: TEST_ULID_LUA_0.to_string(),
            content: "print('hello')".to_string(),
            held: false,
            prepared: None,
        }];
        pool.open_host_incarnation(&host_uri, 1).await;
        pool.forward_didchange_to_opened_docs(&host_uri, 1, &injections)
            .await;

        // ready_server should have been incremented (1->2)
        let version_ready = pool
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("ready_server"))
            .await;
        assert_eq!(
            version_ready,
            Some(3),
            "ready_server: opened=1, didChange=2, test-increment=3"
        );

        // init_server should NOT have been incremented (still at 1)
        let version_init = pool
            .increment_document_version(&virtual_uri, &ConnectionKey::for_server("init_server"))
            .await;
        assert_eq!(
            version_init,
            Some(2),
            "init_server: opened=1, no didChange, test-increment=2"
        );
    }

    /// `pull_driven_servers` classifies among `candidates` exactly the servers
    /// with a live connection advertising `textDocument/diagnostic` (#425):
    /// a pull-capable server is returned, a push-only one is not, and a name
    /// with no live connection is dropped — all without creating a connection.
    #[tokio::test]
    async fn pull_driven_servers_classifies_by_live_capability() {
        use std::collections::HashSet;
        use tower_lsp_server::ls_types::{
            DiagnosticOptions, DiagnosticServerCapabilities, ServerCapabilities,
        };

        let pool = LanguageServerPool::new();

        // "ra" advertises pull diagnostics (static capability) → pull-driven.
        let ra =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("ra")).await;
        ra.set_server_capabilities(ServerCapabilities {
            diagnostic_provider: Some(DiagnosticServerCapabilities::Options(
                DiagnosticOptions::default(),
            )),
            ..Default::default()
        });
        pool.insert_connection(ra).await;

        // "linter" has no diagnostic capability → push-driven.
        let linter =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("linter"))
                .await;
        linter.set_server_capabilities(ServerCapabilities::default());
        pool.insert_connection(linter).await;

        let candidates = HashSet::from([
            "ra", "linter", "ghost", // no live connection
        ]);
        let pull_driven = pool.pull_driven_servers(&candidates).await;

        assert_eq!(
            pull_driven,
            HashSet::from(["ra".to_string()]),
            "only the pull-capable server with a live connection is pull-driven"
        );
    }

    /// An empty candidate set short-circuits to empty without touching the pool.
    #[tokio::test]
    async fn pull_driven_servers_empty_candidates_returns_empty() {
        use std::collections::HashSet;
        let pool = LanguageServerPool::new();
        assert!(
            pool.pull_driven_servers(&HashSet::<&str>::new())
                .await
                .is_empty()
        );
    }

    /// `servers_known_incapable` returns exactly the candidates whose capability
    /// is *definitively* known-absent: a `Ready` connection lacking `method`.
    /// A capable server, a still-`Initializing` one, and a name with no live
    /// connection are all kept out of the result (capability-prefilter-fanout).
    #[tokio::test]
    async fn servers_known_incapable_returns_only_ready_and_lacking() {
        use std::collections::HashSet;
        use tower_lsp_server::ls_types::{HoverProviderCapability, ServerCapabilities};

        let pool = LanguageServerPool::new();

        // "capable" is Ready and advertises hover → NOT incapable.
        let capable =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("capable"))
                .await;
        capable.set_server_capabilities(ServerCapabilities {
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            ..Default::default()
        });
        pool.insert_connection(capable).await;

        // "lacking" is Ready with no hover capability → incapable (the one hit).
        let lacking =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lacking"))
                .await;
        lacking.set_server_capabilities(ServerCapabilities::default());
        pool.insert_connection(lacking).await;

        // "warming" is still Initializing → capability unknown, must be kept.
        let warming = create_handle_with_key(
            ConnectionState::Initializing,
            ConnectionKey::for_server("warming"),
        )
        .await;
        pool.insert_connection(warming).await;

        let candidates = HashSet::from([
            "capable", "lacking", "warming", "ghost", // no live connection
        ]);
        let incapable = pool
            .servers_known_incapable(&candidates, "textDocument/hover")
            .await;

        assert_eq!(
            incapable,
            HashSet::from(["lacking".to_string()]),
            "only a Ready connection that lacks the capability is known-incapable"
        );
    }

    /// A server counts as capable if ANY of its `(server, root)` connections
    /// advertises `method`, so a Ready-but-lacking instance alongside a capable
    /// one does not make the server incapable (across-roots caveat).
    #[tokio::test]
    async fn servers_known_incapable_capable_on_any_instance_wins() {
        use std::collections::HashSet;
        use tower_lsp_server::ls_types::{HoverProviderCapability, ServerCapabilities};

        let pool = LanguageServerPool::new();

        let root_a = create_handle_with_key(
            ConnectionState::Ready,
            ConnectionKey::new("srv", Some("/a".to_string())),
        )
        .await;
        root_a.set_server_capabilities(ServerCapabilities::default());
        pool.insert_connection(root_a).await;

        let root_b = create_handle_with_key(
            ConnectionState::Ready,
            ConnectionKey::new("srv", Some("/b".to_string())),
        )
        .await;
        root_b.set_server_capabilities(ServerCapabilities {
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            ..Default::default()
        });
        pool.insert_connection(root_b).await;

        let candidates = HashSet::from(["srv"]);
        let incapable = pool
            .servers_known_incapable(&candidates, "textDocument/hover")
            .await;

        assert!(
            incapable.is_empty(),
            "a capable instance makes the whole server capable across roots"
        );
    }

    /// A candidate whose only live connection is `Failed` or `Closing` — not
    /// past a successful init — is NOT returned: its capability is not
    /// known-absent (a `Failed` connection is evicted and respawned on the next
    /// request, which may then advertise the method). Pins the strict
    /// `state() == Ready` gate against a future widening (e.g. `!= Closed`) that
    /// would silently over-drop such a server (capability-prefilter-fanout).
    #[tokio::test]
    async fn servers_known_incapable_keeps_failed_and_closing_only() {
        use std::collections::HashSet;
        use tower_lsp_server::ls_types::ServerCapabilities;

        let pool = LanguageServerPool::new();

        let failed =
            create_handle_with_key(ConnectionState::Failed, ConnectionKey::for_server("failed"))
                .await;
        failed.set_server_capabilities(ServerCapabilities::default());
        pool.insert_connection(failed).await;

        let closing = create_handle_with_key(
            ConnectionState::Closing,
            ConnectionKey::for_server("closing"),
        )
        .await;
        closing.set_server_capabilities(ServerCapabilities::default());
        pool.insert_connection(closing).await;

        let candidates = HashSet::from(["failed", "closing"]);
        let incapable = pool
            .servers_known_incapable(&candidates, "textDocument/hover")
            .await;

        assert!(
            incapable.is_empty(),
            "only a Ready connection is known-incapable; Failed/Closing are kept"
        );
    }

    /// An empty candidate set short-circuits to empty without touching the pool.
    #[tokio::test]
    async fn servers_known_incapable_empty_candidates_returns_empty() {
        use std::collections::HashSet;
        let pool = LanguageServerPool::new();
        assert!(
            pool.servers_known_incapable(&HashSet::<&str>::new(), "textDocument/hover")
                .await
                .is_empty()
        );
    }

    /// Path c: `propagate_settings` re-stores each live connection's cell from the
    /// resolver, so a later `workspace/configuration` re-pull reflects the change.
    /// A connection whose resolved value is unchanged keeps its cell as-is.
    #[tokio::test]
    async fn propagate_settings_updates_changed_connections() {
        use serde_json::json;

        let pool = LanguageServerPool::new();

        // Two live connections: "rust-analyzer" gets new settings; "lua" already
        // holds its value and the resolver returns the same thing (unchanged).
        let ra = create_handle_with_key(
            ConnectionState::Ready,
            ConnectionKey::for_server("rust-analyzer"),
        )
        .await;
        let lua_value = Arc::new(json!({ "Lua": { "telemetry": { "enable": false } } }));
        let lua =
            create_handle_with_key(ConnectionState::Ready, ConnectionKey::for_server("lua")).await;
        ra.record_launch_config(&crate::config::settings::BridgeServerConfig {
            settings: Some(json!({ "not-retained": true })),
            ..Default::default()
        });
        lua.record_launch_config(&crate::config::settings::BridgeServerConfig::default());
        assert!(ra.launch_config().unwrap().settings.is_none());
        lua.store_settings(Some(Arc::clone(&lua_value)));
        {
            let mut conns = pool.connections().await;
            conns.insert(ConnectionKey::for_server("rust-analyzer"), Arc::clone(&ra));
            conns.insert(ConnectionKey::for_server("lua"), Arc::clone(&lua));
        }

        let ra_value = json!({ "rust-analyzer": { "cargo": { "features": "all" } } });
        let ra_value_for_resolve = ra_value.clone();
        let lua_value_for_resolve = (*lua_value).clone();
        let pushed = pool
            .propagate_settings(move |name| match name {
                "rust-analyzer" => Some(crate::config::settings::BridgeServerConfig {
                    settings: Some(ra_value_for_resolve.clone()),
                    ..Default::default()
                }),
                "lua" => Some(crate::config::settings::BridgeServerConfig {
                    settings: Some(lua_value_for_resolve.clone()),
                    ..Default::default()
                }),
                _ => None,
            })
            .await;

        assert_eq!(
            pushed, 1,
            "only the changed connection is pushed — the unchanged one does not storm"
        );
        assert_eq!(
            ra.current_settings().as_deref(),
            Some(&ra_value),
            "changed connection's cell is updated to the resolved value"
        );
        assert_eq!(
            lua.current_settings().as_deref(),
            Some(lua_value.as_ref()),
            "unchanged connection keeps its settings"
        );

        // Re-running with the same resolver now pushes nothing: both cells match.
        let lua_again = (*lua_value).clone();
        let ra_again = ra_value.clone();
        let pushed_again = pool
            .propagate_settings(move |name| match name {
                "rust-analyzer" => Some(crate::config::settings::BridgeServerConfig {
                    settings: Some(ra_again.clone()),
                    ..Default::default()
                }),
                "lua" => Some(crate::config::settings::BridgeServerConfig {
                    settings: Some(lua_again.clone()),
                    ..Default::default()
                }),
                _ => None,
            })
            .await;
        assert_eq!(pushed_again, 0, "an unchanged reload pushes nothing");
    }

    /// Path c does NOT notify a still-initializing connection (that would
    /// precede its `initialized` and break LSP ordering), but it DOES advance the
    /// cell so the post-`initialized` push (path a) carries the latest value.
    #[tokio::test]
    async fn propagate_settings_updates_but_does_not_notify_initializing_connection() {
        use serde_json::json;

        let pool = LanguageServerPool::new();
        let initializing = create_handle_with_key(
            ConnectionState::Initializing,
            ConnectionKey::for_server("rust-analyzer"),
        )
        .await;
        pool.connections().await.insert(
            ConnectionKey::for_server("rust-analyzer"),
            Arc::clone(&initializing),
        );

        let value = json!({ "rust-analyzer": { "cargo": { "features": "all" } } });
        let value_for_resolve = value.clone();
        let pushed = pool
            .propagate_settings(move |_| {
                Some(crate::config::settings::BridgeServerConfig {
                    settings: Some(value_for_resolve.clone()),
                    ..Default::default()
                })
            })
            .await;

        assert_eq!(pushed, 0, "an initializing connection is not notified");
        assert_eq!(
            initializing.current_settings().as_deref(),
            Some(&value),
            "but its cell is advanced so path (a) pushes the latest value",
        );
    }

    /// Path c with no live connections (e.g. initialize-time apply) is a clean
    /// no-op, not a panic.
    #[tokio::test]
    async fn propagate_settings_no_connections_is_noop() {
        let pool = LanguageServerPool::new();
        let pushed = pool
            .propagate_settings(|_| {
                Some(crate::config::settings::BridgeServerConfig {
                    settings: Some(serde_json::json!({ "x": 1 })),
                    ..Default::default()
                })
            })
            .await;
        assert_eq!(pushed, 0, "no live connections → nothing pushed");
    }

    #[tokio::test]
    async fn no_op_settings_reload_preserves_diagnostic_pull_baselines() {
        let pool = LanguageServerPool::new();
        pool.diagnostic_pull_baselines.insert(
            (
                ConnectionKey::for_server("rust-analyzer"),
                "file:///test.rs".to_string(),
            ),
            DiagnosticPullBaseline {
                result_id: "r1".to_string(),
                diagnostics: Arc::new(Vec::new()),
                request_sequence: 1,
            },
        );

        pool.propagate_settings(|_| None).await;

        assert_eq!(pool.diagnostic_pull_baselines.len(), 1);
    }

    #[test]
    fn diagnostic_invalidation_is_scoped_to_connection_key() {
        let pool = LanguageServerPool::new();
        let affected = ConnectionKey::for_server("rust-analyzer-a");
        let unrelated = ConnectionKey::for_server("rust-analyzer-b");
        for key in [&affected, &unrelated] {
            pool.diagnostic_pull_baselines.insert(
                (key.clone(), "file:///test.rs".to_string()),
                DiagnosticPullBaseline {
                    result_id: "r1".to_string(),
                    diagnostics: Arc::new(Vec::new()),
                    request_sequence: 1,
                },
            );
        }

        pool.invalidate_diagnostic_connections(std::slice::from_ref(&affected));

        assert!(
            !pool
                .diagnostic_pull_baselines
                .contains_key(&(affected, "file:///test.rs".to_string()))
        );
        assert!(
            pool.diagnostic_pull_baselines
                .contains_key(&(unrelated, "file:///test.rs".to_string()))
        );
    }

    #[test]
    fn launch_config_compares_boolean_defaults_by_effective_value() {
        let inherited = crate::config::settings::BridgeServerConfig::default();
        let explicit = crate::config::settings::BridgeServerConfig {
            prefer_shared_instance: Some(false),
            enabled: Some(true),
            ..Default::default()
        };
        assert!(same_launch_config(&inherited, &explicit));
    }

    /// `forceStart` is deliberately not a launch input: it decides whether a
    /// connection is created before a document asks for one, never how the
    /// process is launched. Comparing it would restart a running server on a
    /// flip, for no observable difference — and the flag is one-way within a
    /// session anyway.
    #[test]
    fn launch_config_ignores_force_start() {
        let warm = crate::config::settings::BridgeServerConfig {
            force_start: Some(true),
            ..Default::default()
        };
        let lazy = crate::config::settings::BridgeServerConfig {
            force_start: Some(false),
            ..Default::default()
        };
        assert!(same_launch_config(&warm, &lazy));
        assert!(same_launch_config(
            &warm,
            &crate::config::settings::BridgeServerConfig::default()
        ));

        // Guard the guard: a field that IS a launch input still invalidates.
        let renamed = crate::config::settings::BridgeServerConfig {
            cmd: Some(vec!["other".to_string()]),
            ..warm.clone()
        };
        assert!(!same_launch_config(&warm, &renamed));
    }

    #[tokio::test]
    async fn removing_the_last_advertiser_retires_its_palette_commands() {
        let pool = pool_with_dynamic_command_registration();
        let mut rx = pool.take_upstream_request_rx().expect("receiver");
        pool.command_origins().register(
            &ConnectionKey::for_server("ruff"),
            vec!["ruff.fix".to_string()],
        );

        // A reload in which `ruff` no longer resolves: it is gone from config,
        // so nothing can ever advertise `ruff.fix` again.
        pool.propagate_settings(|_| None).await;

        match rx.try_recv() {
            Ok(super::UpstreamRequest::UnregisterCommands { mut commands }) => {
                commands.sort();
                assert_eq!(
                    commands,
                    vec![
                        "kakehashi|c|ruff||ruff.fix".to_string(),
                        "ruff.fix".to_string()
                    ],
                    "the raw entry AND the routed one that named the gone connection"
                );
            }
            Ok(_) => panic!("expected an UnregisterCommands request"),
            Err(e) => panic!("expected an UnregisterCommands request, got {e:?}"),
        }
    }

    /// A pool whose editor accepts dynamic `workspace/executeCommand`
    /// registrations. Without this the palette paths are correctly inert, so a
    /// test that forgets it observes nothing and passes for the wrong reason.
    fn pool_with_dynamic_command_registration() -> LanguageServerPool {
        let pool = LanguageServerPool::new();
        pool.set_client_capabilities(tower_lsp_server::ls_types::ClientCapabilities {
            workspace: Some(tower_lsp_server::ls_types::WorkspaceClientCapabilities {
                execute_command: Some(
                    tower_lsp_server::ls_types::DynamicRegistrationClientCapabilities {
                        dynamic_registration: Some(true),
                    },
                ),
                ..Default::default()
            }),
            ..Default::default()
        });
        pool
    }

    #[tokio::test]
    async fn disabling_the_last_advertiser_retires_its_commands() {
        // A server left in `languageServers` with `enabled = false` will never
        // advertise anything again, so its commands are as dead as a deleted
        // server's — asking only whether the entry resolves leaves them
        // registered and inert for the rest of the session.
        let pool = pool_with_dynamic_command_registration();
        let mut rx = pool.take_upstream_request_rx().expect("receiver");
        pool.command_origins().register(
            &ConnectionKey::for_server("ruff"),
            vec!["ruff.fix".to_string()],
        );

        pool.propagate_settings(|_| {
            Some(crate::config::settings::BridgeServerConfig {
                cmd: Some(vec!["ruff".to_string()]),
                languages: Some(vec!["*".to_string()]),
                enabled: Some(false),
                ..Default::default()
            })
        })
        .await;

        match rx.try_recv() {
            Ok(super::UpstreamRequest::UnregisterCommands { mut commands }) => {
                commands.sort();
                assert_eq!(
                    commands,
                    vec![
                        "kakehashi|c|ruff||ruff.fix".to_string(),
                        "ruff.fix".to_string()
                    ],
                    "the raw entry AND the routed one that named the disabled server"
                );
            }
            Ok(_) => panic!("expected an UnregisterCommands request"),
            Err(e) => panic!("expected an UnregisterCommands request, got {e:?}"),
        }
    }

    #[tokio::test]
    async fn a_reload_that_keeps_the_server_retires_nothing() {
        let pool = pool_with_dynamic_command_registration();
        let mut rx = pool.take_upstream_request_rx().expect("receiver");
        pool.command_origins().register(
            &ConnectionKey::for_server("ruff"),
            vec!["ruff.fix".to_string()],
        );

        // A SPAWNABLE config: `BridgeServerConfig::default()` has an empty `cmd`,
        // which is a server that can never advertise again — so it would
        // correctly retire, and the test would pass for the wrong reason.
        pool.propagate_settings(|_| {
            Some(crate::config::settings::BridgeServerConfig {
                cmd: Some(vec!["ruff".to_string()]),
                languages: Some(vec!["*".to_string()]),
                ..Default::default()
            })
        })
        .await;

        assert!(
            rx.try_recv().is_err(),
            "an ordinary reload must not churn the editor's palette"
        );
    }

    #[tokio::test]
    async fn propagate_settings_invalidates_changed_and_removed_launch_configs() {
        use crate::config::settings::BridgeServerConfig;

        let pool = LanguageServerPool::new();
        let changed_key = ConnectionKey::for_server("changed");
        let removed_key = ConnectionKey::for_server("removed");
        let unchanged_key = ConnectionKey::for_server("unchanged");
        let changed =
            create_handle_with_key(ConnectionState::Initializing, changed_key.clone()).await;
        let removed = create_handle_with_key(ConnectionState::Ready, removed_key.clone()).await;
        let unchanged = create_handle_with_key(ConnectionState::Ready, unchanged_key.clone()).await;

        let old_changed = BridgeServerConfig {
            cmd: Some(vec!["old-server".into()]),
            ..Default::default()
        };
        let old_removed = BridgeServerConfig {
            cmd: Some(vec!["removed-server".into()]),
            ..Default::default()
        };
        let stable = BridgeServerConfig {
            cmd: Some(vec!["stable-server".into()]),
            ..Default::default()
        };
        changed.record_launch_config(&old_changed);
        removed.record_launch_config(&old_removed);
        unchanged.record_launch_config(&stable);
        {
            let mut connections = pool.connections().await;
            connections.insert(changed_key.clone(), Arc::clone(&changed));
            connections.insert(removed_key.clone(), Arc::clone(&removed));
            connections.insert(unchanged_key.clone(), Arc::clone(&unchanged));
        }

        let stable_for_resolve = stable.clone();
        pool.propagate_settings(move |name| match name {
            "changed" => Some(BridgeServerConfig {
                cmd: Some(vec!["new-server".into()]),
                ..Default::default()
            }),
            "removed" => None,
            "unchanged" => Some(stable_for_resolve.clone()),
            _ => unreachable!(),
        })
        .await;

        // Every purged connection owes a re-open, and NONE of these handles ever
        // opened a document. That is the whole point: the predecessor design
        // armed from the host list the purge returned, so a connection holding
        // nothing armed nothing and its replacement was never repaired by
        // anyone. Asserting it here rather than on the registry is deliberate —
        // the registry cannot express "held nothing", because `arm` takes no
        // host list at all. Only the production purge site can.
        assert!(
            pool.pending_reopen.claim(&changed_key).is_some(),
            "an invalidated connection owes a re-open even though it held nothing"
        );
        assert!(
            pool.pending_reopen.claim(&removed_key).is_some(),
            "a connection whose server was removed owes one too"
        );
        assert!(
            pool.pending_reopen.claim(&unchanged_key).is_none(),
            "a surviving connection must not be armed"
        );

        let connections = pool.connections().await;
        assert!(!connections.contains_key(&changed_key));
        assert!(!connections.contains_key(&removed_key));
        assert!(connections.contains_key(&unchanged_key));
        assert!(matches!(
            changed.state(),
            ConnectionState::Closing | ConnectionState::Closed
        ));
        assert!(
            !changed.transition_initializing_to_ready(),
            "a completing handshake must not resurrect an invalidated connection"
        );
        assert!(matches!(
            removed.state(),
            ConnectionState::Closing | ConnectionState::Closed
        ));
        assert_eq!(unchanged.state(), ConnectionState::Ready);
    }

    /// Seed `key`'s connection as a spawned one: its reader reports exits
    /// under the returned id.
    async fn insert_spawned_connection(
        pool: &LanguageServerPool,
        key: &ConnectionKey,
        state: ConnectionState,
    ) -> (
        Arc<ConnectionHandle>,
        crate::lsp::bridge::ProgressConnectionId,
    ) {
        let handle = create_handle_with_key(state, key.clone()).await;
        let id = pool.progress_registry.new_connection_id();
        handle.record_connection_id(id);
        pool.insert_connection(Arc::clone(&handle)).await;
        (handle, id)
    }

    #[tokio::test]
    async fn crashed_connection_is_the_mapped_failed_handle_its_reader_reported() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("crashy");
        let (handle, id) = insert_spawned_connection(&pool, &key, ConnectionState::Ready).await;
        assert!(
            pool.crashed_connection(id).await.is_none(),
            "a live connection has not crashed"
        );

        handle.set_state(ConnectionState::Failed);
        assert_eq!(
            pool.crashed_connection(id).await.map(|crashed| crashed.key),
            Some(key.clone())
        );
        let other = pool.progress_registry.new_connection_id();
        assert!(
            pool.crashed_connection(other).await.is_none(),
            "an exit reported under another id is not this connection's"
        );
    }

    #[tokio::test]
    async fn a_connection_shut_down_on_purpose_is_not_a_crash() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("crashy");
        let (handle, id) = insert_spawned_connection(&pool, &key, ConnectionState::Ready).await;
        handle.begin_shutdown();
        assert!(pool.crashed_connection(id).await.is_none());
    }

    #[tokio::test]
    async fn crash_recovery_stands_down_once_a_live_replacement_exists() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("crashy");
        insert_spawned_connection(&pool, &key, ConnectionState::Failed).await;
        assert!(pool.begin_crash_recovery_attempt(&key, false).await);

        // An edit respawned it before the recovery got there.
        insert_spawned_connection(&pool, &key, ConnectionState::Ready).await;
        assert!(!pool.begin_crash_recovery_attempt(&key, false).await);
    }

    #[tokio::test]
    async fn crash_recovery_serves_a_replacement_that_crashed_during_the_delay() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("crashy");
        insert_spawned_connection(&pool, &key, ConnectionState::Failed).await;
        // A lazy respawn replaced it, and the replacement died too; its own
        // crash report found this recovery already scheduled.
        insert_spawned_connection(&pool, &key, ConnectionState::Failed).await;
        assert!(pool.begin_crash_recovery_attempt(&key, false).await);
    }

    #[tokio::test]
    async fn crash_recovery_stands_down_during_shutdown() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("crashy");
        let (_, id) = insert_spawned_connection(&pool, &key, ConnectionState::Failed).await;
        pool.shutting_down.store(true, Ordering::Relaxed);
        assert!(pool.crashed_connection(id).await.is_none());
        assert!(!pool.begin_crash_recovery_attempt(&key, false).await);
    }

    #[tokio::test]
    async fn a_shared_recovery_cannot_spawn_after_admission_expires() {
        let pool = LanguageServerPool::new();
        let result = pool
            .revive_crashed_connection(
                &ConnectionKey::shared("crashy"),
                &devnull_config(),
                &Url::parse("file:///doc.lua").unwrap(),
                &|| false,
            )
            .await;
        assert_eq!(
            result.map(|_| ()).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert!(pool.connections().await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shared_crash_recovery_preserves_explicit_rootless_routing() {
        let pool = LanguageServerPool::new();
        let (workspace, document) = marker_rooted_doc();
        let root = Url::from_file_path(workspace.path()).unwrap();
        let folder = super::super::root_markers::workspace_at_root(root.clone())
            .unwrap()
            .1;
        pool.seed_client_workspace(Some(root.to_string()), Some(vec![folder]));
        // Rootless routing uses a shared key even WITHOUT preferSharedInstance.
        let config = devnull_config();
        pool.set_host_routing_workspace_folders(&document, "lua", Some(Some(vec![])));
        pool.set_host_routing_rootless(&document, "lua", true);
        let key = ConnectionKey::shared("lua");
        let (failed, _) = insert_spawned_connection(&pool, &key, ConnectionState::Failed).await;
        failed.record_spawn_root(Some(root.to_string()));

        // The sink never answers initialize. Inspect the spawned replacement
        // while its handshake waits, rather than needing a second LSP mock.
        assert!(
            tokio::time::timeout(
                Duration::from_secs(2),
                pool.revive_crashed_connection(&key, &config, &document, &|| true),
            )
            .await
            .is_err()
        );
        let connections = pool.connections().await;
        let replacement = connections
            .get(&key)
            .expect("shared replacement was spawned");
        assert!(!Arc::ptr_eq(replacement, &failed));
        assert!(replacement.spawn_root().is_none());
        assert!(
            replacement
                .workspace_folders()
                .snapshot()
                .unwrap_or_default()
                .is_empty()
        );
        assert_eq!(
            connections.len(),
            1,
            "no marker-root fallback may be spawned"
        );
    }

    #[tokio::test]
    async fn only_a_lost_reader_reports_a_crash() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("crashy");
        assert!(!pool.reports_crash_for(&key).await, "nothing is mapped");

        // A refused handshake fails the connection while its reader runs on.
        let (handle, _) = insert_spawned_connection(&pool, &key, ConnectionState::Failed).await;
        assert!(!pool.reports_crash_for(&key).await);

        handle.router().fail_all("bridge: reader error: EOF");
        assert!(pool.reports_crash_for(&key).await);
    }

    #[tokio::test]
    async fn a_retry_after_a_failed_respawn_accepts_the_emptied_key() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("crashy");
        assert!(
            !pool.begin_crash_recovery_attempt(&key, false).await,
            "a first attempt finds its crashed connection gone: settings evicted it"
        );
        assert!(pool.begin_crash_recovery_attempt(&key, true).await);
        insert_spawned_connection(&pool, &key, ConnectionState::Ready).await;
        assert!(
            !pool.begin_crash_recovery_attempt(&key, true).await,
            "a live replacement still ends the retry"
        );
    }
}
