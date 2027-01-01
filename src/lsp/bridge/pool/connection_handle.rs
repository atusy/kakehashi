//! Per-connection wrapper for downstream language servers — state management,
//! request routing, and shutdown logic (ls-bridge-message-ordering).
//!
//! Outbound messages flow Handler → `tx` channel → writer task → stdin through a
//! single-writer loop, giving strict FIFO ordering and non-blocking sends.

use std::io;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

pub(in crate::lsp::bridge) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

use tokio::sync::mpsc;
use tower_lsp_server::ls_types::{
    CodeActionOptions, CodeActionProviderCapability, ColorProviderCapability,
    DeclarationCapability, FoldingRangeProviderCapability, HoverProviderCapability,
    ImplementationProviderCapability, LinkedEditingRangeServerCapabilities, OneOf, Registration,
    RenameOptions, SaveOptions, ServerCapabilities, TextDocumentSyncCapability,
    TextDocumentSyncOptions, TextDocumentSyncSaveOptions, TypeDefinitionProviderCapability,
};

use super::connection_action::BridgeError;
use super::connection_key::ConnectionKey;
use super::dynamic_capability_registry::DynamicCapabilityRegistry;
use super::{ConnectionState, UpstreamId};
use crate::error::LockResultExt;
use crate::lsp::bridge::actor::{
    OUTBOUND_QUEUE_CAPACITY, OutboundMessage, ReaderTaskHandle, ResponseRouter, RouterCleanupGuard,
    WriterTaskHandle,
};
use crate::lsp::bridge::connection::SplitConnectionWriter;
use crate::lsp::bridge::protocol::{
    DID_CHANGE_WORKSPACE_FOLDERS_METHOD, JsonRpcNotification, JsonRpcRequest, PREPARE_METHOD,
    PREPARE_TIMEOUT, PrepareParams, PrepareResult, ROUTING_METHOD, ROUTING_TIMEOUT, RequestId,
    RoutingAnswer, RoutingParams, build_exit_notification, build_shutdown_request,
    jsonrpc_error_code, parse_prepare_response, parse_routing_response,
};
use crate::lsp::bridge::workspace::WorkspaceFolderSet;

/// Whether `caps` advertises `workspace.workspaceFolders.supported == true` —
/// the server accepts the folders supplied at `initialize`, whether or not it
/// also acts on later `didChangeWorkspaceFolders` (that stricter question is
/// [`supports_workspace_folder_changes`]). The incapable-shared divert uses
/// this to widen its served-root proof: the spawn root always proves service,
/// and initialize-listed folders prove it additionally for a server that
/// declared it supports them.
pub(crate) fn supports_initial_workspace_folders(caps: &ServerCapabilities) -> bool {
    caps.workspace
        .as_ref()
        .and_then(|ws| ws.workspace_folders.as_ref())
        .is_some_and(|folders| folders.supported == Some(true))
}

/// Whether `caps` STATICALLY advertises, for the connection's whole life,
/// everything the shared-instance opt-in (#391) needs to drive one connection
/// across roots via `workspace/didChangeWorkspaceFolders`:
/// `workspace.workspaceFolders` with `supported == true` AND
/// `changeNotifications == true`. A registration id string declares the same
/// support but can be unregistered (LSP 3.18), so the handshake records it in
/// the registry instead ([`static_folder_change_registration`]) and it is not
/// counted here. Anything missing or `Left(false)` means the
/// `InitializeResult` alone does not promise folder-change handling — the
/// server may still register the notification dynamically, which
/// [`ConnectionHandle::supports_workspace_folder_changes`] also consults.
/// Without either, the bridge diverts new, unserved marker roots to per-root
/// instances — roots the connection already serves (its spawn root, and
/// initialize-listed folders under `supported == true`) and marker-less
/// riders stay on the shared connection (`incapable_shared_serves`).
pub(crate) fn supports_workspace_folder_changes(caps: &ServerCapabilities) -> bool {
    let Some(folders) = caps
        .workspace
        .as_ref()
        .and_then(|ws| ws.workspace_folders.as_ref())
    else {
        return false;
    };
    folders.supported == Some(true) && folders.change_notifications == Some(OneOf::Left(true))
}

/// The registration a `changeNotifications` id string stands for, when `caps`
/// declares `workspace.workspaceFolders.supported == true` with one (#1117).
/// LSP 3.18 makes that id usable to unregister the notification, so the
/// handshake enters it into the connection's registry like a dynamic
/// registration; the live registry read then decides for both shapes, and a
/// `client/unregisterCapability` of the id withdraws the support.
pub(crate) fn static_folder_change_registration(caps: &ServerCapabilities) -> Option<Registration> {
    let folders = caps.workspace.as_ref()?.workspace_folders.as_ref()?;
    if folders.supported != Some(true) {
        return None;
    }
    let Some(OneOf::Right(id)) = &folders.change_notifications else {
        return None;
    };
    Some(Registration {
        id: id.clone(),
        method: DID_CHANGE_WORKSPACE_FOLDERS_METHOD.to_string(),
        register_options: None,
    })
}

/// Result of attempting to send a notification.
///
/// This enum preserves the distinction between temporary backpressure (queue full)
/// and terminal failure (channel closed), which is important for callers that
/// need to distinguish between these cases per the MessageSender trait contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotificationSendResult {
    /// Notification was successfully queued
    Queued,
    /// Queue is full (temporary backpressure - caller may retry)
    QueueFull,
    /// Channel is closed (terminal failure - writer task exited)
    ChannelClosed,
    /// Payload could not be serialized to JSON (indicates a bug in the caller)
    SerializationFailed,
}

/// Per-connection state + I/O actors (ls-bridge-message-ordering single-writer loop).
///
/// Lifecycle: `Initializing` → `Ready` (after initialize/initialized) or
/// `Failed` (timeout/error). Shutdown then drives `begin_shutdown`
/// (`Initializing`/`Ready` → `Closing`) and `complete_shutdown`
/// (`Closing`/`Failed` → `Closed`, terminal). FIFO writes flow `tx` → writer
/// task → stdin; the reader task pushes incoming responses through `router` to
/// oneshot waiters so callers can await without holding any Mutex.
pub(crate) struct ConnectionHandle {
    /// Connection state - uses std::sync::RwLock for fast, synchronous state checks
    state: std::sync::RwLock<ConnectionState>,
    /// Watch channel for async state change notifications.
    ///
    /// Subscribers can wait for state transitions (e.g., Initializing -> Ready)
    /// using `wait_for_ready()`. The Sender is stored here; receivers are created
    /// via `state_watch.subscribe()`.
    state_watch: tokio::sync::watch::Sender<ConnectionState>,
    /// Channel sender for outbound messages (ls-bridge-message-ordering single-writer pattern).
    ///
    /// All notifications and requests are queued here and written to stdin
    /// by the writer task in FIFO order.
    tx: mpsc::Sender<OutboundMessage>,
    /// Writer task handle (ls-bridge-message-ordering): owns the `SplitConnectionWriter` (and child
    /// process), drives the 3-phase graceful shutdown, and does RAII cleanup on drop.
    writer_handle: std::sync::Mutex<Option<WriterTaskHandle>>,
    /// Router for pending request tracking
    router: Arc<ResponseRouter>,
    /// Reader task handle: RAII cancels the task on drop and signals the liveness
    /// timer start on the pending 0->1 transition.
    reader_handle: ReaderTaskHandle,
    /// Atomic counter for unique downstream request IDs. Upstream requests from
    /// different contexts may share an ID, so we mint fresh downstream IDs to avoid
    /// "duplicate request ID" collisions in the ResponseRouter.
    next_request_id: AtomicI64,
    /// Server capabilities from the initialize response, used to skip unsupported
    /// requests. `OnceLock` for set-once/read-many.
    server_capabilities: OnceLock<ServerCapabilities>,
    /// Whether the downstream is currently eligible for Kakehashi's
    /// bridge-routing protocol. This starts false, is set from the initialize
    /// advertisement, and may be cleared after a downstream MethodNotFound.
    bridge_routing: AtomicBool,
    /// Whether the downstream advertised `virtualDocumentPrepare` in
    /// `initialize`; cleared by a `MethodNotFound` answer.
    virtual_document_prepare: AtomicBool,
    type_hierarchy_provider: AtomicBool,
    /// Dynamic capability registrations from server-initiated `client/registerCapability` requests.
    ///
    /// Updated by the reader task, queried by request handlers via `has_capability()`.
    dynamic_capabilities: Arc<DynamicCapabilityRegistry>,
    /// Pool identity of this connection: `(server_name, resolved_root)`.
    ///
    /// Set once at construction (the pool resolves the workspace root before
    /// spawning) and never changes. Downstream request, `didChange`, and cancel
    /// paths recover it via [`key()`](Self::key) instead of re-resolving the
    /// root, so per-(server, root) pool state (issue #382) stays consistent
    /// without threading the root through every call site.
    connection_key: ConnectionKey,
    /// The workspace folders this connection currently serves, shared with the
    /// reader task (which answers downstream `workspace/workspaceFolders`
    /// pulls). For a `preferSharedInstance` connection (#391) the pool grows it
    /// as new marker roots join, each addition paired with a
    /// `workspace/didChangeWorkspaceFolders`; for a per-root connection it is
    /// seeded once and never mutated.
    workspace_folders: WorkspaceFolderSet,
    /// Guards the one-time "opt-in server lacks `workspaceFolders` capability,
    /// falling back to per-root instances" log for this server (#391), so the
    /// per-acquisition capability check does not spam the log.
    incapable_fallback_logged: AtomicBool,
    /// This server's current workspace settings, shared with the reader task's
    /// `ServerRequestDeps` (downstream-settings-propagation). The same `Arc` cell
    /// the reader reads to answer `workspace/configuration` pulls; the pool
    /// re-stores it here on a merge change (path c) so a re-pull reflects the
    /// current config. `None` slot = no settings configured for this server.
    settings: Arc<arc_swap::ArcSwapOption<serde_json::Value>>,
    /// Resolved server configuration that created this process.
    ///
    /// Two fields are dropped rather than snapshotted, because neither is
    /// spawn-time state: `settings` can be propagated at runtime, and
    /// `force_start` only decides whether a connection is created before a
    /// document asks for one — never how the process is launched. Everything
    /// else here is what the process was started with, and a change to any of
    /// it invalidates the connection.
    launch_config: OnceLock<crate::config::settings::BridgeServerConfig>,
    /// The workspace root this connection's `initialize` was rooted at (the
    /// marker root, or the client root for a marker-less/fallback spawn).
    /// `None` until recorded — and deliberately DISTINCT from the folder set:
    /// the set is the protocol snapshot (initialize folders plus later joins,
    /// answering `workspace/workspaceFolders` pulls), while this is the one
    /// root an INCAPABLE server is guaranteed to serve, which is what the
    /// incapable-shared divert needs as proof (told-at-initialize folders
    /// beyond the rootUri promise nothing for a server that advertises no
    /// workspaceFolders support).
    spawn_root: OnceLock<Option<String>>,
    /// The id this connection's reader reports when it exits (it scopes the
    /// connection's progress tokens and diagnostic slots). Recorded once at
    /// spawn so an exit notice, which carries only the id, can be matched back
    /// to the exact handle — a replacement under the same key has a new id.
    connection_id: OnceLock<crate::lsp::bridge::ProgressConnectionId>,
    /// When this handle (and its process) was created, so crash recovery can
    /// tell a crash that ends a long healthy run from one that ends a start.
    created_at: tokio::time::Instant,
}

impl ConnectionHandle {
    /// Hold every queue slot without sending, for deterministic backpressure tests.
    #[cfg(test)]
    pub(crate) async fn reserve_outbound_capacity_for_test(
        &self,
    ) -> Vec<tokio::sync::mpsc::OwnedPermit<OutboundMessage>> {
        let mut permits = Vec::with_capacity(self.tx.max_capacity());
        for _ in 0..self.tx.max_capacity() {
            permits.push(self.tx.clone().reserve_owned().await.expect("live writer"));
        }
        permits
    }

    /// Stop the writer while preserving a Ready handle for send-failure tests.
    #[cfg(test)]
    pub(crate) async fn cancel_writer_for_test(&self) {
        if let Some(handle) = self
            .writer_handle
            .lock()
            .recover_poison("ConnectionHandle::cancel_writer_for_test")
            .as_ref()
        {
            handle.cancel();
        }
        tokio::time::timeout(std::time::Duration::from_secs(1), self.tx.closed())
            .await
            .expect("writer receiver should close after cancellation");
        self.set_state(ConnectionState::Ready);
    }

    /// Create a new ConnectionHandle in Ready state (test helper).
    ///
    /// Used in tests where we need a connection handle without going through
    /// the full initialization flow. Spawns the writer task immediately.
    #[cfg(test)]
    pub(super) fn new(
        writer: SplitConnectionWriter,
        router: Arc<ResponseRouter>,
        reader_handle: ReaderTaskHandle,
    ) -> Self {
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let dynamic_capabilities = Arc::new(DynamicCapabilityRegistry::new());
        Self::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Ready,
            tx,
            rx,
            dynamic_capabilities,
            ConnectionKey::for_server("test"),
            WorkspaceFolderSet::new(None),
            Arc::new(arc_swap::ArcSwapOption::empty()),
        )
    }

    /// Create a new ConnectionHandle with a specific initial state, spawning the
    /// writer task (ls-bridge-message-ordering). Even handshake messages flow through the channel so
    /// all writes keep FIFO ordering and avoid races against the writer task.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn with_state(
        writer: SplitConnectionWriter,
        router: Arc<ResponseRouter>,
        reader_handle: ReaderTaskHandle,
        initial_state: ConnectionState,
        tx: mpsc::Sender<OutboundMessage>,
        rx: mpsc::Receiver<OutboundMessage>,
        dynamic_capabilities: Arc<DynamicCapabilityRegistry>,
        connection_key: ConnectionKey,
        workspace_folders: WorkspaceFolderSet,
        settings: Arc<arc_swap::ArcSwapOption<serde_json::Value>>,
    ) -> Self {
        use crate::lsp::bridge::actor::spawn_writer_task;

        // Spawn the writer task - it owns the writer and writes from the channel
        let writer_handle = spawn_writer_task(writer, rx, Arc::clone(&router));

        let (state_watch, _receiver) = tokio::sync::watch::channel(initial_state);
        Self {
            state: std::sync::RwLock::new(initial_state),
            state_watch,
            tx,
            writer_handle: std::sync::Mutex::new(Some(writer_handle)),
            router,
            reader_handle,
            // Start at 2 because ID=1 is reserved for the initialize request
            // which is pre-registered before spawning the reader task.
            next_request_id: AtomicI64::new(2),
            server_capabilities: OnceLock::new(),
            bridge_routing: AtomicBool::new(false),
            virtual_document_prepare: AtomicBool::new(false),
            type_hierarchy_provider: AtomicBool::new(false),
            dynamic_capabilities,
            connection_key,
            workspace_folders,
            incapable_fallback_logged: AtomicBool::new(false),
            settings,
            launch_config: OnceLock::new(),
            spawn_root: OnceLock::new(),
            connection_id: OnceLock::new(),
            created_at: tokio::time::Instant::now(),
        }
    }

    pub(super) fn record_launch_config(
        &self,
        config: &crate::config::settings::BridgeServerConfig,
    ) {
        let snapshot = crate::config::settings::BridgeServerConfig {
            cmd: config.cmd.clone(),
            languages: config.languages.clone(),
            initialization_options: config.initialization_options.clone(),
            settings: None,
            workspace_markers: config.workspace_markers.clone(),
            on_type_formatting_triggers: config.on_type_formatting_triggers.clone(),
            prefer_shared_instance: config.prefer_shared_instance,
            // Dropped like `settings`, and for the same kind of reason — see
            // the field doc. Snapshotting it would make a `forceStart` flip
            // read as a launch-config change and tear the process down.
            force_start: None,
            enabled: config.enabled,
        };
        let _ = self.launch_config.set(snapshot);
    }

    /// Record the workspace root the spawn's `initialize` used. Set once at
    /// spawn, before the handle is published; see the field doc for why this
    /// exists separately from the folder set.
    pub(super) fn record_spawn_root(&self, root: Option<String>) {
        let _ = self.spawn_root.set(root);
    }

    /// The root this connection's `initialize` was rooted at, when recorded.
    pub(super) fn spawn_root(&self) -> Option<&str> {
        self.spawn_root.get().and_then(|root| root.as_deref())
    }

    /// Record the id this connection's reader reports on exit. Set once at
    /// spawn.
    pub(super) fn record_connection_id(&self, id: crate::lsp::bridge::ProgressConnectionId) {
        let _ = self.connection_id.set(id);
    }

    /// The id recorded by [`Self::record_connection_id`]; `None` for handles
    /// built without a spawn (tests).
    pub(super) fn connection_id(&self) -> Option<crate::lsp::bridge::ProgressConnectionId> {
        self.connection_id.get().copied()
    }

    /// How long this connection has existed.
    pub(super) fn uptime(&self) -> std::time::Duration {
        self.created_at.elapsed()
    }

    pub(super) fn launch_config(&self) -> Option<&crate::config::settings::BridgeServerConfig> {
        self.launch_config.get()
    }

    /// Whether this connection's process is one `config` would still produce.
    ///
    /// A handle with no recorded snapshot passes: test-built handles have none,
    /// and a connection mid-handshake has not recorded one yet — treating either
    /// as superseded would reject connections that are fine.
    ///
    /// Exposed beyond the pool so a caller ENUMERATING live connections can
    /// apply the same rule the by-key acquisition applies. Deciding anything
    /// from a candidate count before this runs counts processes the acquisition
    /// would then reject.
    pub(crate) fn matches_launch_config(
        &self,
        config: &crate::config::settings::BridgeServerConfig,
    ) -> bool {
        self.launch_config()
            .is_none_or(|live| super::same_launch_config(live, config))
    }

    /// This connection's current workspace settings, if any
    /// (downstream-settings-propagation). Read by the propagation diff to decide
    /// whether a merge change needs a `workspace/didChangeConfiguration` push.
    pub(super) fn current_settings(&self) -> Option<Arc<serde_json::Value>> {
        self.settings.load_full()
    }

    /// Re-store this connection's settings after a merge change (path c). The
    /// reader's `ServerRequestDeps` shares the same cell, so a subsequent
    /// `workspace/configuration` pull reflects the new value.
    pub(super) fn store_settings(&self, settings: Option<Arc<serde_json::Value>>) {
        self.settings.store(settings);
    }

    /// This connection's pool identity: `(server_name, resolved_root)`.
    ///
    /// Downstream request/`didChange`/cancel paths route per-connection pool
    /// state by this key instead of re-resolving the workspace root, keeping
    /// per-(server, root) pooling (issue #382) consistent across the lifecycle.
    pub(crate) fn key(&self) -> &ConnectionKey {
        &self.connection_key
    }

    /// Generate a unique downstream request ID (from 2; ID=1 is reserved for
    /// initialize). Uniqueness keeps the ResponseRouter unambiguous even when
    /// multiple upstream requests share the same ID.
    pub(crate) fn next_request_id(&self) -> i64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    // ========================================
    // Message Sending (ls-bridge-message-ordering Single-Writer Loop)
    // ========================================

    /// Queue a notification (fire-and-forget). Non-blocking: if the queue is
    /// full, the notification is dropped with WARN logging per ls-bridge-message-ordering
    /// backpressure semantics; see `NotificationSendResult` for the
    /// success/queue-full/channel-closed/serialization-failed outcomes.
    pub(crate) fn send_notification<P: serde::Serialize>(
        &self,
        notification: JsonRpcNotification<P>,
    ) -> NotificationSendResult {
        let payload = match serde_json::to_value(notification) {
            Ok(v) => v,
            Err(e) => {
                log::error!(
                    target: "kakehashi::bridge",
                    "Failed to serialize notification: {}", e
                );
                return NotificationSendResult::SerializationFailed;
            }
        };
        self.send_serialized_notification(payload)
    }

    /// [`Self::send_notification`] of a payload serialized beforehand: only
    /// the non-blocking enqueue, for a caller queueing under a lock.
    pub(crate) fn send_serialized_notification(
        &self,
        payload: serde_json::Value,
    ) -> NotificationSendResult {
        match self.tx.try_send(OutboundMessage::Untracked(payload)) {
            Ok(()) => NotificationSendResult::Queued,
            Err(mpsc::error::TrySendError::Full(_)) => {
                log::warn!(
                    target: "kakehashi::bridge",
                    "Notification dropped: queue full (capacity {})",
                    OUTBOUND_QUEUE_CAPACITY
                );
                NotificationSendResult::QueueFull
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                log::warn!(
                    target: "kakehashi::bridge",
                    "Notification dropped: channel closed"
                );
                NotificationSendResult::ChannelClosed
            }
        }
    }

    /// Queue a pre-registered request for the writer task. Non-blocking; returns
    /// `QueueFull` immediately rather than awaiting capacity. On any send error
    /// the router entry is removed (`router.remove()` is idempotent, so this is
    /// safe against concurrent cleanup by the writer task).
    pub(crate) fn send_request<P: serde::Serialize>(
        &self,
        request: JsonRpcRequest<P>,
        request_id: RequestId,
    ) -> Result<(), BridgeError> {
        let payload = match serde_json::to_value(request) {
            Ok(v) => v,
            Err(e) => {
                log::error!(
                    target: "kakehashi::bridge",
                    "Failed to serialize request: {}", e
                );
                self.router.remove(request_id);
                return Err(BridgeError::SerializationFailed);
            }
        };
        self.send_serialized_request(payload, request_id)
    }

    /// [`Self::send_request`] of a payload serialized beforehand: only the
    /// non-blocking enqueue, for a caller queueing under a lock.
    pub(crate) fn send_serialized_request(
        &self,
        payload: serde_json::Value,
        request_id: RequestId,
    ) -> Result<(), BridgeError> {
        self.queue_request(payload, request_id)
    }

    /// Hand a registered request to the writer task, or remove its router entry.
    /// Every request goes through here, so a command is on record however it is
    /// sent, whether for the editor or for a peer server.
    fn queue_request(
        &self,
        payload: serde_json::Value,
        request_id: RequestId,
    ) -> Result<(), BridgeError> {
        if payload["method"] == "workspace/executeCommand" {
            self.router.record_command(request_id);
        }
        self.tx
            .try_send(OutboundMessage::Tracked {
                payload,
                request_id,
            })
            .map_err(|error| {
                self.router.remove(request_id);
                match error {
                    mpsc::error::TrySendError::Full(_) => BridgeError::QueueFull,
                    mpsc::error::TrySendError::Closed(_) => BridgeError::ChannelClosed,
                }
            })
    }

    /// Ask an advertising downstream server for its routing refinement.
    ///
    /// The request is deliberately scoped to the connection: provider
    /// selection and decision caching belong to the pool/document layer, while
    /// this method owns only the negotiated wire contract and response
    /// lifetime. A `MethodNotFound` response permanently disables routing for
    /// this connection until its next initialize handshake.
    pub(crate) async fn request_routing(
        &self,
        params: RoutingParams,
    ) -> io::Result<Option<RoutingAnswer>> {
        if !self.supports_bridge_routing() {
            return Ok(None);
        }

        // Routing is control traffic, not user request traffic: keep it out of
        // the connection-wide liveness timer. Its own deadline below sends a
        // cancellation and retires the router entry.
        let request_id = RequestId::new(self.next_request_id());
        let response_rx = self
            .router()
            .register(request_id)
            .ok_or_else(|| io::Error::other("bridge: duplicate routing request ID"))?;
        let mut cleanup = RouterCleanupGuard::new(Arc::clone(self.router()), request_id);
        let request = JsonRpcRequest::new(request_id.as_i64(), ROUTING_METHOD, params);
        self.send_request(request, request_id)
            .map_err(io::Error::other)?;
        let mut response_rx = response_rx;
        let response = match tokio::time::timeout(ROUTING_TIMEOUT, &mut response_rx).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => return Err(io::Error::other("bridge: routing response channel closed")),
            Err(_) => {
                let cancel = JsonRpcNotification::new(
                    "$/cancelRequest",
                    serde_json::json!({"id": request_id.as_i64()}),
                );
                if self.send_notification(cancel) != NotificationSendResult::Queued {
                    log::warn!(
                        target: "kakehashi::bridge::routing",
                        "Routing request {} timed out and its cancellation was not queued",
                        request_id.as_i64()
                    );
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "bridge: routing request timeout",
                ));
            }
        };
        cleanup.disarm();
        if jsonrpc_error_code(&response) == Some(-32601) {
            self.set_bridge_routing(false);
        }
        parse_routing_response(&response)
    }

    /// Ask an advertising peer how to present a virtual document
    /// (`kakehashi/virtualDocument/prepare`).
    ///
    /// `Ok(None)` is the peer's `null` (present unchanged). Every failure —
    /// no advertisement, an error response, a malformed result, a timeout —
    /// is an `Err`: `Unsupported` without an advertisement (a `MethodNotFound`
    /// answer also clears it until the next handshake), `InvalidData` for an
    /// unusable answer, `Interrupted` for a cancellation LSP lets a client
    /// retry, and another kind when no answer came.
    pub(crate) async fn request_virtual_document_prepare(
        &self,
        params: &PrepareParams<'_>,
    ) -> io::Result<Option<PrepareResult>> {
        if !self.supports_virtual_document_prepare() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "bridge: server does not advertise virtualDocumentPrepare",
            ));
        }
        // Its own deadline, shorter than the liveness timer's, cancels it.
        // But it is on that timer as any request is: a peer that stopped
        // reading stdin mid-frame must fail its connection, or its answers
        // never come and its documents stay held, retry after retry queued
        // behind the stalled frame.
        let request_id = RequestId::new(self.next_request_id());
        let (response_rx, liveness_epoch) = self
            .router()
            .register_tracked_liveness(request_id)
            .map_err(|error| io::Error::other(error.to_string()))?;
        if let Some(epoch) = liveness_epoch
            && self.state() == ConnectionState::Ready
        {
            self.reader_handle.notify_liveness_start(epoch);
        }
        let mut cleanup = RouterCleanupGuard::new(Arc::clone(self.router()), request_id);
        let request = JsonRpcRequest::new(request_id.as_i64(), PREPARE_METHOD, params);
        self.send_request(request, request_id)
            .map_err(|error| io::Error::new(io::ErrorKind::NotConnected, error))?;
        let mut response_rx = response_rx;
        let response = match tokio::time::timeout(PREPARE_TIMEOUT, &mut response_rx).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "bridge: prepare response channel closed",
                ));
            }
            Err(_) => {
                // Retired as any request at its deadline: a frame still being
                // written stays, so the liveness timer sees the stalled
                // writer (see `ResponseRouter::retire_on_timeout`).
                self.router().retire_on_timeout(request_id);
                cleanup.disarm();
                let cancel = JsonRpcNotification::new(
                    "$/cancelRequest",
                    serde_json::json!({"id": request_id.as_i64()}),
                );
                if self.send_notification(cancel) != NotificationSendResult::Queued {
                    log::warn!(
                        target: "kakehashi::bridge::prepare",
                        "Prepare request {} timed out and its cancellation was not queued",
                        request_id.as_i64()
                    );
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "bridge: prepare request timeout",
                ));
            }
        };
        cleanup.disarm();
        // The router's own reply for a connection lost (or a write that
        // timed out) is no answer from the peer: retried, not taken as an
        // unusable one.
        if let Some(failure) = self.router.take_failure(request_id) {
            let kind = match failure {
                super::super::actor::BridgeFailure::ConnectionLost => {
                    io::ErrorKind::ConnectionAborted
                }
                super::super::actor::BridgeFailure::RequestTimeout => io::ErrorKind::TimedOut,
            };
            return Err(io::Error::new(
                kind,
                "bridge: the prepare peer gave no answer",
            ));
        }
        if jsonrpc_error_code(&response) == Some(-32601) {
            self.set_virtual_document_prepare(false);
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "bridge: server answered virtualDocumentPrepare with MethodNotFound",
            ));
        }
        parse_prepare_response(&response)
    }

    /// Queue an arbitrary JSON-RPC request for the downstream peer escape hatch.
    ///
    /// Unlike [`Self::send_request`], `method` is runtime data and `params` may
    /// be omitted. The request is still tracked by the same response router and
    /// single-writer queue as bridge-managed requests.
    pub(crate) fn send_request_value(
        &self,
        method: String,
        params: Option<serde_json::Value>,
        request_id: RequestId,
    ) -> Result<(), BridgeError> {
        self.queue_request(build_request_value(method, params, request_id), request_id)
    }

    /// Send a raw payload for echo-server tests.
    ///
    /// Echo-server tests need to send a message that, when echoed back, is
    /// classified as a `Response` (has `id`, no `method`). Since `send_request`
    /// only accepts typed `JsonRpcRequest<P>` (which always includes `method`),
    /// this test helper bypasses the type constraint to send response-shaped
    /// payloads through the channel.
    #[cfg(test)]
    pub(crate) fn send_raw_for_echo_test(
        &self,
        payload: serde_json::Value,
        request_id: RequestId,
    ) -> Result<(), BridgeError> {
        match self.tx.try_send(OutboundMessage::Tracked {
            payload,
            request_id,
        }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.router.remove(request_id);
                Err(BridgeError::QueueFull)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.router.remove(request_id);
                Err(BridgeError::ChannelClosed)
            }
        }
    }

    /// Get the current connection state. Uses a `std::sync::RwLock` for fast
    /// synchronous reads and recovers from poisoned locks per project convention.
    pub(crate) fn state(&self) -> ConnectionState {
        let stored = *self.state.read().recover_poison("ConnectionHandle::state");
        if matches!(
            stored,
            ConnectionState::Initializing | ConnectionState::Ready
        ) && !self.router.is_accepting()
        {
            ConnectionState::Failed
        } else {
            stored
        }
    }

    /// How many are subscribed to this connection's state, a wait for it to
    /// be ready included.
    #[cfg(test)]
    pub(crate) fn state_subscribers_for_test(&self) -> usize {
        self.state_watch.receiver_count()
    }

    /// Await `Ready` (up to `timeout`) instead of failing fast — used by
    /// diagnostic requests that prefer to wait through initialization.
    /// `TimedOut` on expiry; `Other` if the connection fails or shuts down.
    pub(crate) async fn wait_for_ready(&self, timeout: Duration) -> io::Result<()> {
        let mut receiver = self.state_watch.subscribe();

        let wait_future = async {
            loop {
                // Copy state immediately to avoid holding borrow across await
                let current_state = self.state();
                match current_state {
                    ConnectionState::Ready => return Ok(()),
                    ConnectionState::Failed => {
                        return Err(io::Error::other(
                            "bridge: server failed during initialization",
                        ));
                    }
                    ConnectionState::Closing | ConnectionState::Closed => {
                        return Err(io::Error::other("bridge: server shutdown during wait"));
                    }
                    ConnectionState::Initializing => {
                        tokio::select! {
                            biased;
                            _ = self.router.wait_until_terminal() => {
                                return Err(io::Error::other(
                                    "bridge: server failed during initialization",
                                ));
                            }
                            changed = receiver.changed() => {
                                if changed.is_err() {
                                    return Err(io::Error::other("bridge: state channel closed"));
                                }
                            }
                        }
                    }
                }
            }
        };

        tokio::time::timeout(timeout, wait_future)
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "bridge: wait for ready timeout")
            })?
    }

    /// Set the connection state, recovering from poisoned locks per project
    /// convention and notifying watchers via the watch channel.
    pub(in crate::lsp::bridge) fn set_state(&self, new_state: ConnectionState) {
        *self
            .state
            .write()
            .recover_poison("ConnectionHandle::set_state") = new_state;
        // Notify watchers of state change. send_replace() is non-blocking and
        // always succeeds (it replaces the current value regardless of receivers).
        self.state_watch.send_replace(new_state);
    }

    /// Fail a wedged connection and abort its writer immediately.
    ///
    /// Dropping the writer task handle cancels a write parked on a full stdin
    /// pipe; the writer then drops its owned process handle, which force-kills
    /// the downstream child. This is required when graceful shutdown cannot
    /// make progress because the writer itself is the failed resource. Once a
    /// graceful shutdown has reclaimed the writer handle there is nothing left
    /// to abort here, and the shutdown's own deadline bounds the child instead.
    pub(in crate::lsp::bridge) fn fail_and_abort_writer(&self) {
        let mut state = self
            .state
            .write()
            .recover_poison("ConnectionHandle::fail_and_abort_writer");
        if *state == ConnectionState::Ready {
            *state = ConnectionState::Failed;
            self.state_watch.send_replace(ConnectionState::Failed);
        }
        drop(state);
        drop(
            self.writer_handle
                .lock()
                .recover_poison("ConnectionHandle::fail_and_abort_writer")
                .take(),
        );
    }

    /// Complete initialization only while this handle still belongs to its
    /// original lifecycle. A reload or global shutdown may move an
    /// initializing handle to `Closing`; the handshake task must not resurrect
    /// it as `Ready` afterwards.
    pub(super) fn transition_initializing_to_ready(&self) -> bool {
        let mut state = self
            .state
            .write()
            .recover_poison("ConnectionHandle::transition_initializing_to_ready");
        if *state != ConnectionState::Initializing {
            return false;
        }
        *state = ConnectionState::Ready;
        self.state_watch.send_replace(ConnectionState::Ready);
        true
    }

    /// Store server capabilities from the initialize response.
    ///
    /// Called once after successful LSP handshake, before transitioning to Ready.
    /// Subsequent calls are ignored (OnceLock semantics).
    pub(super) fn set_server_capabilities(&self, capabilities: ServerCapabilities) {
        // OnceLock::set() returns Err if already set - ignore since handshake
        // happens exactly once per connection.
        let _ = self.server_capabilities.set(capabilities);
    }

    pub(super) fn set_type_hierarchy_provider(&self, supported: bool) {
        self.type_hierarchy_provider
            .store(supported, Ordering::Release);
    }

    pub(crate) fn has_static_type_hierarchy_provider(&self) -> bool {
        self.type_hierarchy_provider.load(Ordering::Acquire)
    }

    /// Access the server capabilities from the initialize response.
    ///
    /// Returns `None` if capabilities haven't been set yet (server still initializing).
    /// Callers use typed field access (e.g., `c.diagnostic_provider.as_ref()`) for
    /// compile-time-safe capability checks.
    pub(crate) fn server_capabilities(&self) -> Option<&ServerCapabilities> {
        self.server_capabilities.get()
    }

    /// Store whether the downstream advertised bridge routing in `initialize`.
    pub(super) fn set_bridge_routing(&self, advertised: bool) {
        self.bridge_routing.store(advertised, Ordering::Release);
        debug_assert_eq!(self.supports_bridge_routing(), advertised);
    }

    /// Store whether the downstream advertised `virtualDocumentPrepare`.
    pub(super) fn set_virtual_document_prepare(&self, advertised: bool) {
        self.virtual_document_prepare
            .store(advertised, Ordering::Release);
    }

    /// Whether the downstream answers `kakehashi/virtualDocument/prepare`.
    pub(crate) fn supports_virtual_document_prepare(&self) -> bool {
        self.virtual_document_prepare.load(Ordering::Acquire)
    }

    /// Whether the downstream advertised bridge routing during initialization.
    // Kept on the handle for the routing-request slice stacked on this PR.
    pub(crate) fn supports_bridge_routing(&self) -> bool {
        self.bridge_routing.load(Ordering::Acquire)
    }

    /// Access the dynamic capability registry for this connection.
    pub(crate) fn dynamic_capabilities(&self) -> &DynamicCapabilityRegistry {
        &self.dynamic_capabilities
    }

    /// The workspace folders this connection currently serves (#391), shared
    /// with the reader task. The pool grows it (and announces the new root)
    /// when a `preferSharedInstance` connection takes on another marker root.
    pub(crate) fn workspace_folders(&self) -> &WorkspaceFolderSet {
        &self.workspace_folders
    }

    /// Whether the downstream server wants `workspace/didChangeWorkspaceFolders`
    /// notifications — the capability the shared-instance opt-in (#391) and
    /// the upstream folder-change forwarding both require. Either declaration
    /// counts: the static `InitializeResult` shape
    /// ([`supports_workspace_folder_changes`]) or a live registration of the
    /// notification — dynamic (Pyright-style, #968) or a static
    /// `changeNotifications` id the handshake recorded (#1117). Returns
    /// `false` until the initialize handshake stores capabilities or a
    /// registration arrives, so a still-initializing connection is treated as
    /// not-yet-capable.
    ///
    /// The registry is read live rather than latched, even though the
    /// capability is treated as effectively monotone: an `unregisterCapability`
    /// of a registration — dynamic, or a static `changeNotifications` id —
    /// really withdraws it (#1117).
    /// Latching would keep forwarding notifications to a server that opted
    /// out; reading live instead lets the
    /// next upstream folder change find the connection incapable and recycle
    /// it through the ordinary invalidate path — bounded staleness, no
    /// ordering between registration and folder-change handling. A check that
    /// races an in-flight registration just sees the older answer, whose worst
    /// case is what the static-only check did unconditionally (a spurious
    /// recycle or divert). The registry's lock is a leaf: its writers — the
    /// reader task's register handlers and the handshake's `changeNotifications`
    /// id seed — never hold `connections`, so reading it under `connections`
    /// cannot invert an order.
    pub(crate) fn supports_workspace_folder_changes(&self) -> bool {
        self.server_capabilities()
            .is_some_and(supports_workspace_folder_changes)
            || self
                .dynamic_capabilities
                .has_registration(DID_CHANGE_WORKSPACE_FOLDERS_METHOD)
    }

    /// Queue a `workspace/didChangeWorkspaceFolders` notification only while
    /// the server accepts one, or `None` when it no longer does.
    ///
    /// A dynamically registered capability is held under the registration's
    /// read lease across the send: an unregistration cannot land between
    /// "still registered" and "queued", and its acknowledgement shares this
    /// writer FIFO, so the server always receives the notification before it
    /// learns the unregistration was accepted. A static
    /// `changeNotifications == true` cannot be withdrawn and needs no lease;
    /// a static id is a registration and takes the lease (#1117).
    pub(crate) fn send_folder_change<P: serde::Serialize>(
        &self,
        notification: JsonRpcNotification<P>,
    ) -> Option<NotificationSendResult> {
        if self
            .server_capabilities()
            .is_some_and(supports_workspace_folder_changes)
        {
            return Some(self.send_notification(notification));
        }
        self.dynamic_capabilities
            .with_registration(DID_CHANGE_WORKSPACE_FOLDERS_METHOD, || {
                self.send_notification(notification)
            })
    }

    /// Whether the server declared `workspace.workspaceFolders.supported`,
    /// accepting the folders supplied at `initialize` even if it ignores later
    /// change notifications. See [`supports_initial_workspace_folders`].
    pub(crate) fn supports_initial_workspace_folders(&self) -> bool {
        self.server_capabilities()
            .is_some_and(supports_initial_workspace_folders)
    }

    /// Log, at most once per connection, that a `preferSharedInstance` server
    /// lacks folder-change support (so far — a server may still register it
    /// dynamically, which consolidates the diverts), so marker-rooted documents its
    /// connection does not already serve divert to the per-root-instance model
    /// (#391). Marker-less documents stay aboard — they bring no marker root
    /// (their client-workspace announcement is capability-gated away on such
    /// a connection, an accepted residual) — so both divert sites call this
    /// only when a divert actually happens. Returns `true` on the first call.
    pub(crate) fn log_incapable_fallback_once(&self, server: &str) -> bool {
        let first = self
            .incapable_fallback_logged
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if first {
            log::info!(
                target: "kakehashi::bridge",
                "Server '{}' has preferSharedInstance set but has not (yet) declared \
                 or registered workspace/didChangeWorkspaceFolders support; diverting \
                 new roots to per-root instances until it does",
                server
            );
        }
        first
    }

    /// Whether the downstream server supports `method`, via dynamic registration
    /// (preferred — may arrive after initialize) or static initialize capabilities.
    ///
    /// When extending the match: use `is_some()` only for struct-only fields
    /// (e.g. `completion_provider`); fields that are a `bool`-or-struct enum
    /// (e.g. `HoverProviderCapability`, `OneOf<bool, …>`) must use `matches!`
    /// to reject the explicit `false` / `Simple(false)` variant.
    pub(crate) fn has_capability(&self, method: &str) -> bool {
        // Check dynamic registrations first (may arrive after initialize)
        if self.dynamic_capabilities().has_registration(method) {
            return true;
        }
        // Resolve sub-capabilities live inside their parent request's options
        // and have no registration method of their own, so a direct method-name
        // lookup can never see them.
        let dynamic_resolve_parent = match method {
            "completionItem/resolve" => Some("textDocument/completion"),
            "codeLens/resolve" => Some("textDocument/codeLens"),
            "documentLink/resolve" => Some("textDocument/documentLink"),
            "inlayHint/resolve" => Some("textDocument/inlayHint"),
            _ => None,
        };
        if let Some(parent) = dynamic_resolve_parent
            && self
                .dynamic_capabilities()
                .registration_options_flag(parent, "resolveProvider")
        {
            return true;
        }
        // Fall back to static capabilities from initialize response
        let Some(caps) = self.server_capabilities() else {
            return false;
        };
        match method {
            "textDocument/diagnostic" => caps.diagnostic_provider.is_some(),
            "textDocument/hover" => matches!(
                caps.hover_provider,
                Some(HoverProviderCapability::Simple(true) | HoverProviderCapability::Options(_))
            ),
            "textDocument/completion" => caps.completion_provider.is_some(),
            "completionItem/resolve" => caps
                .completion_provider
                .as_ref()
                .and_then(|opts| opts.resolve_provider)
                .unwrap_or(false),
            "textDocument/definition" => {
                matches!(
                    caps.definition_provider,
                    Some(OneOf::Left(true) | OneOf::Right(_))
                )
            }
            "textDocument/typeDefinition" => matches!(
                caps.type_definition_provider,
                Some(
                    TypeDefinitionProviderCapability::Simple(true)
                        | TypeDefinitionProviderCapability::Options(_)
                )
            ),
            "textDocument/declaration" => matches!(
                caps.declaration_provider,
                Some(
                    DeclarationCapability::Simple(true)
                        | DeclarationCapability::RegistrationOptions(_)
                        | DeclarationCapability::Options(_)
                )
            ),
            "textDocument/implementation" => matches!(
                caps.implementation_provider,
                Some(
                    ImplementationProviderCapability::Simple(true)
                        | ImplementationProviderCapability::Options(_)
                )
            ),
            "textDocument/references" => {
                matches!(
                    caps.references_provider,
                    Some(OneOf::Left(true) | OneOf::Right(_))
                )
            }
            "textDocument/documentHighlight" => {
                matches!(
                    caps.document_highlight_provider,
                    Some(OneOf::Left(true) | OneOf::Right(_))
                )
            }
            "textDocument/signatureHelp" => caps.signature_help_provider.is_some(),
            "textDocument/rename" => {
                matches!(
                    caps.rename_provider,
                    Some(OneOf::Left(true) | OneOf::Right(_))
                )
            }
            "textDocument/prepareRename" => matches!(
                caps.rename_provider,
                Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    ..
                }))
            ),
            "textDocument/moniker" => {
                matches!(
                    caps.moniker_provider,
                    Some(OneOf::Left(true) | OneOf::Right(_))
                )
            }
            "textDocument/inlayHint" => {
                matches!(
                    caps.inlay_hint_provider,
                    Some(OneOf::Left(true) | OneOf::Right(_))
                )
            }
            "textDocument/prepareCallHierarchy" => matches!(
                caps.call_hierarchy_provider,
                Some(
                    tower_lsp_server::ls_types::CallHierarchyServerCapability::Simple(true)
                        | tower_lsp_server::ls_types::CallHierarchyServerCapability::Options(_)
                )
            ),
            "textDocument/prepareTypeHierarchy" => self.has_static_type_hierarchy_provider(),
            "inlayHint/resolve" => match caps.inlay_hint_provider.as_ref() {
                Some(OneOf::Right(
                    tower_lsp_server::ls_types::InlayHintServerCapabilities::Options(options),
                )) => options.resolve_provider == Some(true),
                Some(OneOf::Right(
                    tower_lsp_server::ls_types::InlayHintServerCapabilities::RegistrationOptions(
                        options,
                    ),
                )) => options.inlay_hint_options.resolve_provider == Some(true),
                _ => false,
            },
            "textDocument/linkedEditingRange" => matches!(
                caps.linked_editing_range_provider,
                Some(
                    LinkedEditingRangeServerCapabilities::Simple(true)
                        | LinkedEditingRangeServerCapabilities::Options(_)
                        | LinkedEditingRangeServerCapabilities::RegistrationOptions(_)
                )
            ),
            "textDocument/codeAction" => matches!(
                caps.code_action_provider,
                Some(
                    CodeActionProviderCapability::Simple(true)
                        | CodeActionProviderCapability::Options(_)
                )
            ),
            // resolve_provider only exists on the Options form; Simple(_)
            // advertises no resolve support (mirror codeLens/resolve).
            "codeAction/resolve" => matches!(
                caps.code_action_provider,
                Some(CodeActionProviderCapability::Options(CodeActionOptions {
                    resolve_provider: Some(true),
                    ..
                }))
            ),
            "textDocument/codeLens" => caps.code_lens_provider.is_some(),
            "codeLens/resolve" => caps
                .code_lens_provider
                .as_ref()
                .and_then(|opts| opts.resolve_provider)
                .unwrap_or(false),
            "textDocument/documentLink" => caps.document_link_provider.is_some(),
            "documentLink/resolve" => caps
                .document_link_provider
                .as_ref()
                .and_then(|opts| opts.resolve_provider)
                .unwrap_or(false),
            "textDocument/foldingRange" => matches!(
                caps.folding_range_provider,
                Some(
                    FoldingRangeProviderCapability::Simple(true)
                        | FoldingRangeProviderCapability::FoldingProvider(_)
                        | FoldingRangeProviderCapability::Options(_)
                )
            ),
            "textDocument/formatting" => {
                matches!(
                    caps.document_formatting_provider,
                    Some(OneOf::Left(true) | OneOf::Right(_))
                )
            }
            "textDocument/rangeFormatting" => {
                matches!(
                    caps.document_range_formatting_provider,
                    Some(OneOf::Left(true) | OneOf::Right(_))
                )
            }
            "textDocument/onTypeFormatting" => caps.document_on_type_formatting_provider.is_some(),
            // A server handles executeCommand iff it advertises the provider.
            // The specific command must be one it registered, but the bridge
            // only forwards commands it surfaced FROM this server's actions, so
            // provider presence is the right gate (#568 PR 6).
            "workspace/executeCommand" => caps.execute_command_provider.is_some(),
            // willSave/willSaveWaitUntil live in `textDocumentSync`, and only its
            // `Options` form carries the flags — the bare `Kind` number form
            // advertises neither, so it correctly falls through to false. These
            // gate host-bridge save forwarding (#357).
            "textDocument/willSave" => matches!(
                caps.text_document_sync,
                Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        will_save: Some(true),
                        ..
                    }
                ))
            ),
            "textDocument/willSaveWaitUntil" => matches!(
                caps.text_document_sync,
                Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        will_save_wait_until: Some(true),
                        ..
                    }
                ))
            ),
            // NOTE: `textDocument/didSave` is intentionally NOT handled here.
            // didSave forwarding (virt save fan-out, #357) needs an
            // includeText-aware decision that the dynamic registry — which is
            // method-name-only and cannot carry `save.includeText` — would
            // bypass. It uses [`Self::did_save_include_text`] (static
            // capabilities only) instead, retaining the server's text
            // preference so the caller can shape the notification correctly.
            "textDocument/documentSymbol" => {
                matches!(
                    caps.document_symbol_provider,
                    Some(OneOf::Left(true) | OneOf::Right(_))
                )
            }
            "textDocument/documentColor" | "textDocument/colorPresentation" => matches!(
                caps.color_provider,
                Some(
                    ColorProviderCapability::Simple(true)
                        | ColorProviderCapability::ColorProvider(_)
                        | ColorProviderCapability::Options(_)
                )
            ),
            _ => false,
        }
    }

    /// Whether this connection's static execute-command capability advertises
    /// the exact raw palette command name. Unlike [`Self::has_capability`], this
    /// distinguishes collisions between command names across live connections.
    pub(crate) fn advertises_execute_command(&self, command: &str) -> bool {
        self.server_capabilities()
            .and_then(|caps| caps.execute_command_provider.as_ref())
            .is_some_and(|provider| provider.commands.iter().any(|name| name == command))
    }

    /// Return whether this server requests text in `textDocument/didSave`, or
    /// `None` when its STATIC (initialize) `textDocumentSync` does not support
    /// save notifications (#357).
    ///
    /// Deliberately reads only static capabilities, NOT the dynamic registry:
    /// The method-name-only dynamic registry cannot retain `includeText`, so a
    /// dynamic-only registration is deliberately not accepted. `Supported(false)`,
    /// the bare `Kind` form, and an absent `save` all yield `None`.
    pub(crate) fn did_save_include_text(&self) -> Option<bool> {
        let caps = self.server_capabilities()?;
        match caps.text_document_sync {
            Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
                save: Some(TextDocumentSyncSaveOptions::Supported(true)),
                ..
            })) => Some(false),
            Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
                save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions { include_text })),
                ..
            })) => Some(include_text.unwrap_or(false)),
            _ => None,
        }
    }

    /// Begin graceful shutdown: transition a live connection to Closing
    /// (rejecting new requests) and stop the liveness timer. A Failed connection
    /// stays Failed until shutdown completes so a still-mapped invalidated entry
    /// remains retryable while detached teardown runs.
    pub(crate) fn begin_shutdown(&self) {
        // Stop the liveness timer (but not the reader task) per ls-bridge-timeout-hierarchy
        // Global shutdown (Tier 3) overrides liveness timeout (Tier 2)
        // Reader continues running to receive shutdown response
        self.reader_handle.stop_liveness_timer();
        if self.state() != ConnectionState::Failed {
            self.set_state(ConnectionState::Closing);
        }
    }

    /// Complete the shutdown sequence.
    ///
    /// Transitions the connection to Closed state (terminal).
    /// Called after LSP shutdown/exit handshake completes or times out.
    ///
    /// Valid from Closing or Failed states per ls-bridge-message-ordering/ls-bridge-graceful-shutdown.
    pub(crate) fn complete_shutdown(&self) {
        self.set_state(ConnectionState::Closed);
    }

    /// LSP graceful shutdown: Closing → stop writer → shutdown/exit → force-kill → Closed (ls-bridge-graceful-shutdown).
    ///
    /// The writer task is reclaimed via a 3-phase stop (signal → idle confirm → receive)
    /// before sending `shutdown`/`exit` so nothing else writes to stdin concurrently (ls-bridge-message-ordering).
    /// Force-kill and the `Closed` transition always run even if the LSP handshake fails,
    /// so a stuck server cannot leave us in `Closing`.
    ///
    /// No internal timeout (ls-bridge-timeout-hierarchy): the caller (`shutdown_all_with_timeout`) enforces the
    /// global budget so a slow server can use leftover time without N×timeout multiplication.
    pub(crate) async fn graceful_shutdown(&self) -> io::Result<()> {
        self.graceful_shutdown_inner(true).await
    }

    /// Tear down an invalidated handle while keeping it retryable in the pool.
    ///
    /// Cleanup that can be cancelled leaves the handle mapped as `Failed`, so a
    /// following acquisition repeats the purge. Moving it to `Closing` here
    /// would instead make that acquisition fail fast until teardown completes.
    pub(super) async fn graceful_shutdown_preserving_failed(&self) -> io::Result<()> {
        self.graceful_shutdown_inner(false).await
    }

    async fn graceful_shutdown_inner(&self, transition_to_closing: bool) -> io::Result<()> {
        // 1. Transition healthy handles to Closing. Invalidated handles stay
        // Failed until terminal Closed so a still-mapped entry remains retryable.
        if transition_to_closing {
            self.begin_shutdown();
        } else {
            self.reader_handle.stop_liveness_timer();
        }

        // 2. Stop writer task and reclaim the writer via 3-phase protocol
        // This ensures no concurrent writes to stdin during shutdown
        let writer_handle = {
            let mut guard = self
                .writer_handle
                .lock()
                .recover_poison("ConnectionHandle::graceful_shutdown");
            guard.take()
        };

        let mut maybe_writer = if let Some(mut handle) = writer_handle {
            handle.stop_and_reclaim().await
        } else {
            None
        };

        // 3-4. Perform LSP handshake if we have the writer
        // Wrapped in async block to ensure cleanup (steps 5-6) always runs
        let handshake_result: io::Result<()> = async {
            let writer = match maybe_writer.as_mut() {
                Some(w) => w,
                None => {
                    log::warn!(
                        target: "kakehashi::bridge",
                        "Writer task lost during shutdown, skipping LSP handshake"
                    );
                    return Ok(());
                }
            };

            // 3. Send LSP shutdown request directly (writer task is stopped)
            let (request_id, response_rx) = self.register_request()?;
            let shutdown_request = build_shutdown_request(request_id);

            writer.write_message(&shutdown_request).await?;

            // Wait for shutdown response (no timeout - global timeout handles this)
            // Per ls-bridge-timeout-hierarchy: graceful_shutdown has no internal timeout
            match response_rx.await {
                Ok(_response) => {
                    log::debug!(
                        target: "kakehashi::bridge",
                        "Shutdown response received, sending exit notification"
                    );
                }
                Err(_) => {
                    log::warn!(
                        target: "kakehashi::bridge",
                        "Shutdown response channel closed"
                    );
                }
            }

            // 4. Send exit notification directly (no response expected)
            let exit_notification = build_exit_notification();
            // Best effort - if this fails, process will be killed anyway
            let _ = writer.write_message(&exit_notification).await;

            Ok(())
        }
        .await;

        // 5. Force kill the process with platform-appropriate escalation
        // This ensures the process is terminated even if it ignores exit notification
        // ALWAYS executed, even if handshake failed
        //
        // Unix: SIGTERM->SIGKILL escalation with 2s grace period
        // Windows: TerminateProcess directly (no grace period)
        if let Some(ref mut writer) = maybe_writer {
            writer.force_kill_with_escalation().await;
        }

        // 6. Transition to Closed state
        // ALWAYS executed, even if handshake failed
        self.complete_shutdown();

        // Log handshake errors but return Ok since shutdown completed (via force-kill if needed)
        if let Err(e) = &handshake_result {
            log::debug!(
                target: "kakehashi::bridge",
                "LSP handshake had error during shutdown (connection force-killed): {}",
                e
            );
        }

        // Always return Ok - the connection is now Closed regardless of handshake result
        Ok(())
    }

    /// Get the response router for registering pending requests.
    pub(crate) fn router(&self) -> &Arc<ResponseRouter> {
        &self.router
    }

    /// Register a new request and return (request_id, response_receiver). On the
    /// first pending request (0->1), notifies the reader to start the liveness
    /// timer (ls-bridge-async-connection). Errors only on a duplicate ID (should never happen).
    pub(crate) fn register_request(
        &self,
    ) -> io::Result<(RequestId, tokio::sync::oneshot::Receiver<serde_json::Value>)> {
        self.register_request_with_upstream(None)
    }

    pub(in crate::lsp::bridge) fn register_peer_request(
        &self,
    ) -> io::Result<(
        RequestId,
        tokio::sync::oneshot::Receiver<serde_json::Value>,
        tokio::sync::oneshot::Receiver<()>,
    )> {
        let request_id = RequestId::new(self.next_request_id());
        let (response_rx, liveness_epoch, settled_rx) = self
            .router()
            .register_peer(request_id)
            .map_err(|error| io::Error::other(error.to_string()))?;
        if let Some(epoch) = liveness_epoch
            && self.state() == ConnectionState::Ready
        {
            self.reader_handle.notify_liveness_start(epoch);
        }
        Ok((request_id, response_rx, settled_rx))
    }

    /// Like `register_request()`, but also records the upstream→downstream ID
    /// mapping in the router's cancel_map so `$/cancelRequest` can be translated
    /// and forwarded (`None` for internal requests).
    pub(crate) fn register_request_with_upstream(
        &self,
        upstream_id: Option<UpstreamId>,
    ) -> io::Result<(RequestId, tokio::sync::oneshot::Receiver<serde_json::Value>)> {
        let request_id = RequestId::new(self.next_request_id());
        let (response_rx, liveness_epoch) = self
            .router()
            .register_with_upstream_liveness(request_id, upstream_id)
            .map_err(|error| io::Error::other(error.to_string()))?;

        // If pending went 0->1 and we're in Ready state, start liveness timer
        if let Some(epoch) = liveness_epoch
            && self.state() == ConnectionState::Ready
        {
            self.reader_handle.notify_liveness_start(epoch);
        }

        Ok((request_id, response_rx))
    }

    /// Wait for a response with a 30-second timeout, removing the pending router
    /// entry on timeout. If the reader signaled a liveness timeout, transitions
    /// the connection to Failed (ls-bridge-async-connection Phase 3).
    pub(crate) async fn wait_for_response(
        &self,
        request_id: RequestId,
        response_rx: tokio::sync::oneshot::Receiver<serde_json::Value>,
    ) -> io::Result<serde_json::Value> {
        self.wait_for_response_until(
            request_id,
            response_rx,
            tokio::time::Instant::now() + REQUEST_TIMEOUT,
        )
        .await
    }

    /// Wait for a managed request's answer until `deadline`. On timeout the
    /// router entry is retired, except that a frame the writer is still
    /// writing stays tracked as cancelled so a stalled writer remains visible
    /// to the liveness timer.
    pub(in crate::lsp::bridge) async fn wait_for_response_until(
        &self,
        request_id: RequestId,
        response_rx: tokio::sync::oneshot::Receiver<serde_json::Value>,
        deadline: tokio::time::Instant,
    ) -> io::Result<serde_json::Value> {
        self.wait_for_response_inner(request_id, response_rx, deadline, true)
            .await
    }

    /// Like [`Self::wait_for_response_until`], but a timeout leaves the router
    /// entry untouched: the peer handler retires it itself so it can also
    /// send the inner `$/cancelRequest` and watch a stalled write.
    pub(in crate::lsp::bridge) async fn wait_for_peer_response_until(
        &self,
        request_id: RequestId,
        response_rx: tokio::sync::oneshot::Receiver<serde_json::Value>,
        deadline: tokio::time::Instant,
    ) -> io::Result<serde_json::Value> {
        self.wait_for_response_inner(request_id, response_rx, deadline, false)
            .await
    }

    async fn wait_for_response_inner(
        &self,
        request_id: RequestId,
        response_rx: tokio::sync::oneshot::Receiver<serde_json::Value>,
        deadline: tokio::time::Instant,
        retire_on_timeout: bool,
    ) -> io::Result<serde_json::Value> {
        use tokio::time::timeout_at;

        match timeout_at(deadline, response_rx).await {
            Ok(Ok(response)) => {
                if let Some(failure) = self.router.take_failure(request_id) {
                    let (kind, message) = match failure {
                        super::super::actor::BridgeFailure::ConnectionLost => (
                            io::ErrorKind::BrokenPipe,
                            "bridge: downstream connection lost",
                        ),
                        super::super::actor::BridgeFailure::RequestTimeout => (
                            io::ErrorKind::TimedOut,
                            "bridge: downstream request timed out",
                        ),
                    };
                    return Err(io::Error::new(kind, message));
                }
                // Check if this was an error response from liveness timeout
                // If so, transition to Failed state (ls-bridge-async-connection Phase 3)
                if self.reader_handle.check_liveness_failed() {
                    self.set_state(ConnectionState::Failed);
                }
                Ok(response)
            }
            Ok(Err(_)) => {
                // Channel closed - check if due to liveness timeout
                // If so, transition to Failed state (ls-bridge-async-connection Phase 3)
                if self.reader_handle.check_liveness_failed() {
                    self.set_state(ConnectionState::Failed);
                }
                Err(io::Error::other("bridge: response channel closed"))
            }
            Err(_) => {
                if retire_on_timeout {
                    self.router().retire_on_timeout(request_id);
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "bridge: request timeout",
                ))
            }
        }
    }
}

fn build_request_value(
    method: String,
    params: Option<serde_json::Value>,
    request_id: RequestId,
) -> serde_json::Value {
    let mut payload = serde_json::Map::with_capacity(4);
    payload.insert(
        "jsonrpc".to_string(),
        serde_json::Value::String("2.0".to_string()),
    );
    payload.insert("id".to_string(), serde_json::json!(request_id.as_i64()));
    payload.insert("method".to_string(), serde_json::Value::String(method));
    if let Some(params) = params {
        payload.insert("params".to_string(), params);
    }
    serde_json::Value::Object(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::bridge::actor::{ResponseRouter, spawn_reader_task};
    use crate::lsp::bridge::connection::AsyncBridgeConnection;

    /// Create a default DynamicCapabilityRegistry for tests that don't need it.
    fn default_dynamic_caps() -> Arc<DynamicCapabilityRegistry> {
        Arc::new(DynamicCapabilityRegistry::new())
    }

    /// A prepare request whose connection is lost gets the router's
    /// synthetic error, which is no answer from the peer: retryable, not an
    /// unusable answer that holds the input failed until its next edit. A
    /// peer's own internal error still is one.
    #[tokio::test]
    async fn a_lost_connection_is_no_prepare_answer() {
        use crate::lsp::bridge::protocol::{
            PrepareHostTextDocument, PrepareParams, PrepareTextDocument, VirtualLayout,
        };
        let layout = VirtualLayout::single("a");
        let params = PrepareParams::new(
            PrepareTextDocument {
                uri: "file:///virtual.lua",
                language_id: "lua",
                version: 1,
            },
            PrepareHostTextDocument {
                uri: "file:///host.md",
                language_id: "markdown",
            },
            &layout,
        );
        for lost in [true, false] {
            let handle = crate::lsp::bridge::pool::test_helpers::create_handle_with_state(
                ConnectionState::Ready,
            )
            .await;
            handle.set_virtual_document_prepare(true);
            let request = handle.request_virtual_document_prepare(&params);
            tokio::pin!(request);
            let id = loop {
                tokio::select! {
                    _ = &mut request => panic!("answered before anything was routed"),
                    _ = tokio::task::yield_now() => {}
                }
                if let Some(id) = handle.router().pending_ids().first().copied() {
                    break id;
                }
            };
            if lost {
                handle.router().fail_all("bridge: connection lost");
            } else {
                let _ = handle.router().route(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id.as_i64(),
                    "error": {"code": -32603, "message": "the peer failed"}
                }));
            }
            let error = request.await.unwrap_err();
            assert_eq!(
                error.kind() == io::ErrorKind::InvalidData,
                !lost,
                "{lost}: {error}"
            );
        }
    }

    fn prepare_layout(text: &str) -> crate::lsp::bridge::protocol::VirtualLayout {
        crate::lsp::bridge::protocol::VirtualLayout::single(text)
    }

    fn prepare_params<'a>(
        layout: &'a crate::lsp::bridge::protocol::VirtualLayout,
    ) -> crate::lsp::bridge::protocol::PrepareParams<'a> {
        use crate::lsp::bridge::protocol::{
            PrepareHostTextDocument, PrepareParams, PrepareTextDocument,
        };
        PrepareParams::new(
            PrepareTextDocument {
                uri: "file:///virtual.lua",
                language_id: "lua",
                version: 1,
            },
            PrepareHostTextDocument {
                uri: "file:///host.md",
                language_id: "markdown",
            },
            layout,
        )
    }

    /// A prepare request is on the liveness timer as any request is: a peer
    /// that reads its stdin but never answers fails its connection once the
    /// timer runs out, and the attempt learns it got no answer (retried),
    /// rather than each attempt only timing out on its own.
    #[tokio::test]
    async fn a_prepare_request_starts_the_liveness_timer() {
        use crate::lsp::bridge::actor::spawn_reader_task_with_liveness;
        use std::time::Duration;

        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");
        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task_with_liveness(
            reader,
            Arc::clone(&router),
            Some(Duration::from_millis(50)),
        );
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Ready,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        ));
        handle.set_virtual_document_prepare(true);
        let layout = prepare_layout("a");
        let error = handle
            .request_virtual_document_prepare(&prepare_params(&layout))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted, "{error}");
        assert_eq!(handle.state(), ConnectionState::Failed);
    }

    /// A prepare request timing out while its frame is still being written
    /// keeps that frame for the liveness timer, as any request does: the
    /// peer stopped reading stdin, and nothing else would show it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_prepare_timeout_keeps_a_frame_the_writer_is_still_writing() {
        use crate::lsp::bridge::pool::test_helpers::{
            FULL_PIPE_PAYLOAD_BYTES, create_handle_with_command,
        };

        let (handle, _pid) = create_handle_with_command(
            ConnectionState::Ready,
            ConnectionKey::for_server("wedged"),
            vec!["sleep".to_string(), "30".to_string()],
            None,
        )
        .await;
        handle.set_virtual_document_prepare(true);
        // Park the writer on a frame the child never reads, so the prepare
        // frame waits in the queue for the claim below.
        let huge = crate::lsp::bridge::protocol::JsonRpcNotification::new(
            "blocked",
            serde_json::json!({ "data": "x".repeat(FULL_PIPE_PAYLOAD_BYTES) }),
        );
        assert_eq!(
            handle.send_notification(huge),
            NotificationSendResult::Queued
        );
        let dequeued = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while handle.tx.capacity() < handle.tx.max_capacity() {
            assert!(
                std::time::Instant::now() < dequeued,
                "the writer never picked up the frame"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let layout = prepare_layout("a");
        let params = prepare_params(&layout);
        let request = handle.request_virtual_document_prepare(&params);
        tokio::pin!(request);
        let id = loop {
            tokio::select! {
                _ = &mut request => panic!("answered before it was queued"),
                _ = tokio::task::yield_now() => {}
            }
            if let Some(id) = handle.router().pending_ids().first().copied() {
                break id;
            }
        };
        // As the writer does once it reaches the frame.
        assert!(handle.router().claim_for_write(id));
        tokio::time::pause();
        let error = request.await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
        assert_eq!(handle.router().awaiting_downstream_count(), 1);
    }

    /// The generic timeout must not erase the one entry that proves the
    /// writer is stalled on a frame.
    #[tokio::test]
    async fn timeout_keeps_a_frame_the_writer_is_still_writing() {
        let handle = crate::lsp::bridge::pool::test_helpers::create_handle_with_state(
            ConnectionState::Ready,
        )
        .await;
        let (request_id, response_rx) = handle.register_request().unwrap();
        assert!(handle.router().claim_for_write(request_id));

        let error = handle
            .wait_for_response_until(request_id, response_rx, tokio::time::Instant::now())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(handle.router().awaiting_downstream_count(), 1);
    }

    /// The text a command may not know is judged by its record, so one that a
    /// peer server asked for needs it too, and one that was not sent must have none.
    #[tokio::test]
    async fn a_command_is_on_record_if_it_was_queued_whoever_sent_it() {
        const COMMAND: &str = "workspace/executeCommand";
        let handle = crate::lsp::bridge::pool::test_helpers::create_handle_with_state(
            ConnectionState::Ready,
        )
        .await;
        let router = handle.router();
        let (id, _command_rx) = handle.register_request().unwrap();
        handle
            .send_request(JsonRpcRequest::new(id.as_i64(), COMMAND, ()), id)
            .unwrap();
        assert_eq!(router.unanswered_commands(), 1);
        let (id, _peer_rx) = handle.register_request().unwrap();
        handle
            .send_request_value(COMMAND.to_string(), None, id)
            .unwrap();
        assert_eq!(router.unanswered_commands(), 2);

        // Nothing is awaited, so the writer cannot take any of them.
        let mut waiting = Vec::new();
        loop {
            let (id, rx) = handle.register_request().unwrap();
            waiting.push(rx);
            if handle
                .send_request_value("custom/other".to_string(), None, id)
                .is_err()
            {
                break;
            }
        }
        let (id, _refused_rx) = handle.register_request().unwrap();
        assert!(
            handle
                .send_request_value(COMMAND.to_string(), None, id)
                .is_err()
        );
        assert_eq!(router.unanswered_commands(), 2);
    }

    #[test]
    fn arbitrary_request_preserves_omitted_params() {
        let without = build_request_value("custom/noParams".to_string(), None, RequestId::new(7));
        assert_eq!(without["id"], 7);
        assert_eq!(without["method"], "custom/noParams");
        assert!(without.get("params").is_none());

        let with = build_request_value(
            "custom/withParams".to_string(),
            Some(serde_json::json!({ "value": 1 })),
            RequestId::new(8),
        );
        assert_eq!(with["params"], serde_json::json!({ "value": 1 }));
    }

    /// The settings cell stored on the handle is the *same* `Arc` the reader's
    /// `ServerRequestDeps` clones, so a path-c `store_settings` is observable by a
    /// path-b pull (downstream-settings-propagation).
    #[tokio::test]
    async fn settings_cell_roundtrips_and_is_shared_with_the_reader() {
        use serde_json::json;

        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("spawn sink");
        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);

        // The shared cell, as the pool builds it — one Arc cloned into both the
        // reader deps and the handle.
        let cell = Arc::new(arc_swap::ArcSwapOption::empty());
        let handle = ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Ready,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            Arc::clone(&cell),
        );

        assert!(handle.current_settings().is_none(), "starts empty");

        let value = Arc::new(json!({ "Lua": { "diagnostics": { "globals": ["vim"] } } }));
        handle.store_settings(Some(Arc::clone(&value)));

        assert_eq!(handle.current_settings().as_deref(), Some(value.as_ref()));
        // The reader's clone of the same Arc observes the write.
        assert_eq!(cell.load_full().as_deref(), Some(value.as_ref()));

        handle.store_settings(None);
        assert!(handle.current_settings().is_none(), "clears to None");
    }

    /// Test that ConnectionHandle provides unique request IDs via atomic counter.
    ///
    /// Each call to next_request_id() should return a unique, incrementing value.
    /// This is critical for avoiding "duplicate request ID" errors when multiple
    /// upstream requests have the same ID (they come from different contexts).
    #[tokio::test]
    async fn connection_handle_provides_unique_request_ids() {
        // Create a mock server process to get a real connection
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat".to_string(),
        ])
        .await
        .expect("should spawn cat process");

        // Split connection and spawn reader task
        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));

        // Wrap in ConnectionHandle
        let handle = ConnectionHandle::new(writer, router, reader_handle);

        // Get multiple request IDs - they should be unique and incrementing
        // Note: IDs start at 2 because ID=1 is reserved for the initialize request
        let id1 = handle.next_request_id();
        let id2 = handle.next_request_id();
        let id3 = handle.next_request_id();

        assert_eq!(
            id1, 2,
            "First user request ID should be 2 (1 is reserved for initialize)"
        );
        assert_eq!(id2, 3, "Second user request ID should be 3");
        assert_eq!(id3, 4, "Third user request ID should be 4");
    }

    /// Test that ConnectionHandle wraps connection with state (ls-bridge-message-ordering).
    /// State should start as Ready (since constructor is called after init handshake),
    /// and can transition via set_state().
    #[tokio::test]
    async fn connection_handle_wraps_connection_with_state() {
        // Create a mock server process to get a real connection
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat".to_string(),
        ])
        .await
        .expect("should spawn cat process");

        // Split connection and spawn reader task (new architecture)
        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));

        // Wrap in ConnectionHandle
        let handle = ConnectionHandle::new(writer, router, reader_handle);

        // Initial state should be Ready (ConnectionHandle is created after init handshake)
        assert_eq!(
            handle.state(),
            ConnectionState::Ready,
            "Initial state should be Ready"
        );

        handle.router().fail_all("reader exited");
        assert_eq!(
            handle.state(),
            ConnectionState::Failed,
            "terminal router state must fail the handle without a response waiter"
        );

        // Can transition to Failed
        handle.set_state(ConnectionState::Failed);
        assert_eq!(
            handle.state(),
            ConnectionState::Failed,
            "State should transition to Failed"
        );

        // Can send notification via channel (ls-bridge-message-ordering)
        let notification = JsonRpcNotification::new("test", serde_json::json!({}));
        let result = handle.send_notification(notification);
        assert_eq!(
            result,
            NotificationSendResult::Queued,
            "Should be able to send notification"
        );

        // Can access router
        let _router = handle.router();
        // Router is accessible (test passes if no panic)
    }

    /// A child that never reads stdin leaves the writer parked mid-frame on a
    /// full pipe; aborting must unpark that write and kill the child, not
    /// merely flip the state. Unix-only: spawns `sleep`, probes via `ps`.
    #[cfg(unix)]
    #[tokio::test]
    async fn aborting_a_wedged_writer_kills_its_downstream_process() {
        use crate::lsp::bridge::pool::test_helpers::{
            FULL_PIPE_PAYLOAD_BYTES, create_handle_with_command, process_stat,
        };

        let (handle, pid) = create_handle_with_command(
            ConnectionState::Ready,
            ConnectionKey::for_server("wedged"),
            vec!["sleep".to_string(), "30".to_string()],
            None,
        )
        .await;
        let huge = crate::lsp::bridge::protocol::JsonRpcNotification::new(
            "blocked",
            serde_json::json!({ "data": "x".repeat(FULL_PIPE_PAYLOAD_BYTES) }),
        );
        assert_eq!(
            handle.send_notification(huge),
            NotificationSendResult::Queued
        );
        // The child never reads, so once the writer has taken the frame off the
        // queue the only place it can be is parked mid-write.
        let dequeued = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while handle.tx.capacity() < handle.tx.max_capacity() {
            assert!(
                std::time::Instant::now() < dequeued,
                "the writer never picked up the frame"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        handle.fail_and_abort_writer();
        assert_eq!(handle.state(), ConnectionState::Failed);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match process_stat(pid) {
                Err(error) => {
                    eprintln!("Skipping child-liveness assertion: ps unavailable ({error})");
                    return;
                }
                Ok(None) => break,
                Ok(Some(stat)) if stat.starts_with('Z') => break,
                Ok(Some(stat)) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "child {pid} survived writer abort while parked on a full pipe (stat {stat})"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    }

    /// Test that liveness timeout triggers Ready->Failed state transition (ls-bridge-async-connection Phase 3).
    ///
    /// When the liveness timer fires:
    /// 1. router.fail_all() sends error responses to pending requests
    /// 2. ConnectionHandle transitions to Failed state
    /// 3. Failed state triggers SpawnNew action on next request
    #[tokio::test]
    async fn liveness_timeout_transitions_to_failed_state() {
        use crate::lsp::bridge::actor::spawn_reader_task_with_liveness;
        use std::time::Duration;

        // Create an unresponsive server (consumes input, never outputs)
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());

        // Spawn reader with short liveness timeout
        let reader_handle = spawn_reader_task_with_liveness(
            reader,
            Arc::clone(&router),
            Some(Duration::from_millis(50)),
        );

        // Create ConnectionHandle in Ready state
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Ready,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        ));

        // Verify initial state is Ready
        assert_eq!(handle.state(), ConnectionState::Ready);

        // Register a request - this will notify the reader to start the liveness timer
        let (request_id, response_rx) = handle.register_request().expect("should register request");

        // Wait for response - this will block until liveness timeout fires
        // The response will be an error from router.fail_all()
        let result = handle.wait_for_response(request_id, response_rx).await;

        // Response should be Ok (error response from fail_all is still delivered)
        let response = result.expect("should receive error response from fail_all");
        assert!(
            response.get("error").is_some(),
            "Response should be an error: {:?}",
            response
        );
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("liveness timeout"),
            "Error should mention liveness timeout"
        );

        // After liveness timeout, connection should be in Failed state (Phase 3)
        assert_eq!(
            handle.state(),
            ConnectionState::Failed,
            "Connection should transition to Failed state on liveness timeout"
        );
    }

    /// Test that begin_shutdown() cancels the active liveness timer (ls-bridge-timeout-hierarchy Phase 4).
    ///
    /// When global shutdown begins, the liveness timer should be disabled because
    /// global shutdown (Tier 3) overrides liveness timeout (Tier 2).
    #[tokio::test]
    async fn begin_shutdown_cancels_liveness_timer() {
        use crate::lsp::bridge::actor::spawn_reader_task_with_liveness;
        use std::time::Duration;

        // Create an unresponsive server
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());

        // Spawn reader with short liveness timeout
        let reader_handle = spawn_reader_task_with_liveness(
            reader,
            Arc::clone(&router),
            Some(Duration::from_millis(50)),
        );

        // Create ConnectionHandle in Ready state
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Ready,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        ));

        // Register a request to start the liveness timer
        let (_request_id, _response_rx) = handle.register_request().expect("should register");

        // Immediately begin shutdown - this should cancel the liveness timer
        handle.begin_shutdown();

        // Wait longer than the liveness timeout would have been
        tokio::time::sleep(Duration::from_millis(100)).await;

        // State should be Closing (from begin_shutdown), NOT Failed (from liveness timeout)
        // This proves the liveness timer was cancelled
        assert_eq!(
            handle.state(),
            ConnectionState::Closing,
            "State should be Closing, not Failed - liveness timer should have been cancelled"
        );
    }

    #[tokio::test]
    async fn invalidated_shutdown_keeps_failed_state_while_handshake_is_pending() {
        let handle = crate::lsp::bridge::pool::test_helpers::create_handle_with_state(
            ConnectionState::Failed,
        )
        .await;
        let shutdown = {
            let handle = Arc::clone(&handle);
            tokio::spawn(async move { handle.graceful_shutdown_preserving_failed().await })
        };

        tokio::task::yield_now().await;
        assert_eq!(
            handle.state(),
            ConnectionState::Failed,
            "a still-mapped invalidated handle must remain retryable"
        );

        shutdown.abort();
        let _ = shutdown.await;
        handle.complete_shutdown();
    }

    /// Test that liveness timer does not start in Closing state (ls-bridge-timeout-hierarchy Phase 4).
    ///
    /// Once shutdown begins, new requests should not start the liveness timer
    /// because global shutdown (Tier 3) overrides liveness timeout (Tier 2).
    ///
    /// Test strategy: Register a request in Closing state, wait beyond timeout
    /// duration, verify connection stays in Closing (not Failed).
    #[tokio::test(start_paused = true)]
    async fn liveness_timer_does_not_start_in_closing_state() {
        use crate::lsp::bridge::actor::spawn_reader_task_with_liveness;
        use std::time::Duration;

        // Create an echo server
        let mut conn = AsyncBridgeConnection::spawn(vec!["cat".to_string()])
            .await
            .expect("should spawn cat process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());

        // Short timeout so we can wait past it
        let timeout = Duration::from_millis(50);

        // Spawn reader with liveness timeout
        let reader_handle =
            spawn_reader_task_with_liveness(reader, Arc::clone(&router), Some(timeout));

        // Create ConnectionHandle in Closing state
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Closing,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        ));

        // Register a request - this should NOT start the liveness timer
        // because register_request checks `state == Ready` before notifying
        let result = handle.register_request();
        assert!(
            result.is_ok(),
            "register_request should succeed even in Closing state"
        );
        let (_request_id, _rx) = result.unwrap();

        // Advance time well beyond the timeout duration
        // If timer started, the connection would transition to Failed
        tokio::time::advance(timeout * 3).await;
        tokio::task::yield_now().await; // Allow pending tasks to execute

        // Connection should still be Closing, not Failed
        // This proves the liveness timer never started
        assert_eq!(
            handle.state(),
            ConnectionState::Closing,
            "Connection should remain Closing - liveness timer should NOT have started"
        );
    }

    /// Integration test: liveness timer resets on response activity.
    ///
    /// ls-bridge-async-connection: Timer resets on any stdout activity.
    /// This verifies the full stack: request -> response -> timer reset.
    ///
    /// Test strategy: Send requests that will be echoed back, verify that
    /// receiving responses keeps the connection alive past the original timeout.
    #[tokio::test]
    async fn liveness_timer_resets_on_response_integration() {
        use crate::lsp::bridge::actor::spawn_reader_task_with_liveness;
        use serde_json::json;
        use std::time::Duration;

        // Create an echo server (cat echoes everything back)
        let mut conn = AsyncBridgeConnection::spawn(vec!["cat".to_string()])
            .await
            .expect("should spawn cat process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());

        // Spawn reader with liveness timeout (200ms)
        // This is long enough to avoid races but short enough for fast tests
        let reader_handle = spawn_reader_task_with_liveness(
            reader,
            Arc::clone(&router),
            Some(Duration::from_millis(200)),
        );

        // Create ConnectionHandle in Ready state
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Ready,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        ));

        // Register first request - this starts the liveness timer
        let (request_id1, response_rx1) = handle.register_request().expect("should register");

        // Send a response-shaped message that will be echoed back.
        // We deliberately omit "method" so the echo is classified as a Response
        // (not a ServerRequest), matching the routing expected by this test.
        let payload1 = json!({"jsonrpc": "2.0", "id": request_id1.as_i64(), "result": null});
        handle
            .send_raw_for_echo_test(payload1, request_id1)
            .expect("should send request");

        // Wait 100ms (half the timeout), then check we received the response
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Response should arrive (echo server echoes the request as-is)
        // This response resets the liveness timer
        let response1 = tokio::time::timeout(Duration::from_millis(50), response_rx1)
            .await
            .expect("should not timeout waiting for response")
            .expect("should receive response");

        // Verify we got the echoed response
        assert!(response1.get("id").is_some(), "Response should have id");

        // Connection should still be Ready (timer was reset when response arrived)
        assert_eq!(
            handle.state(),
            ConnectionState::Ready,
            "Connection should be Ready after first response"
        );

        // Register second request to keep pending > 0 (timer stays active after reset)
        let (request_id2, response_rx2) = handle.register_request().expect("should register");

        // Send response-shaped message for echo (see first request comment)
        let payload2 = json!({"jsonrpc": "2.0", "id": request_id2.as_i64(), "result": null});
        handle
            .send_raw_for_echo_test(payload2, request_id2)
            .expect("should send request");

        // Wait another 150ms - this is past the original 200ms timeout from the start
        // but within 200ms of the timer reset from the first response
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Connection should STILL be Ready because timer was reset
        assert_eq!(
            handle.state(),
            ConnectionState::Ready,
            "Timer should have reset on first response - connection should still be Ready"
        );

        // Receive second response to clean up
        let _response2 = tokio::time::timeout(Duration::from_millis(50), response_rx2)
            .await
            .expect("should not timeout")
            .expect("should receive response");

        // Still Ready after all responses
        assert_eq!(handle.state(), ConnectionState::Ready);
    }

    /// Test that register_request_with_upstream passes upstream ID to ResponseRouter.
    ///
    /// ls-bridge-message-ordering Cancel Forwarding: When registering a request with an upstream ID,
    /// the router should store the mapping so we can later look up the downstream ID.
    #[tokio::test]
    async fn register_request_with_upstream_stores_mapping() {
        // Create a mock server process
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));

        // Create ConnectionHandle in Ready state
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Ready,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        );

        // Register a request with upstream ID
        let upstream_id = UpstreamId::Number(42);
        let (downstream_id, _response_rx) = handle
            .register_request_with_upstream(Some(upstream_id.clone()))
            .expect("should register request");

        // Verify the mapping was stored in the router
        let looked_up = handle.router().lookup_downstream_ids(&upstream_id);
        assert_eq!(
            looked_up,
            vec![downstream_id],
            "Router should have upstream->downstream mapping"
        );
    }

    /// Test that register_request_with_upstream with None works like register_request.
    #[tokio::test]
    async fn register_request_with_upstream_none_works() {
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));

        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Ready,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        );

        // Register without upstream ID
        let (downstream_id, _response_rx) = handle
            .register_request_with_upstream(None)
            .expect("should register request");

        // Should have registered normally
        assert!(
            downstream_id.as_i64() >= 2,
            "Should have valid downstream ID"
        );
        assert_eq!(handle.router().pending_count(), 1);
    }

    /// Test that wait_for_ready returns immediately when already Ready.
    #[tokio::test]
    async fn wait_for_ready_returns_immediately_when_ready() {
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));

        // Create handle already in Ready state
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Ready,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        );

        // Should return immediately
        let result = handle.wait_for_ready(Duration::from_millis(10)).await;
        assert!(result.is_ok(), "Should succeed immediately when Ready");
    }

    /// Test that wait_for_ready waits for Initializing -> Ready transition.
    #[tokio::test]
    async fn wait_for_ready_waits_for_initialization() {
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));

        // Create handle in Initializing state
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Initializing,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        ));

        // Spawn a task that will transition to Ready after a delay
        let handle_clone = Arc::clone(&handle);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            handle_clone.set_state(ConnectionState::Ready);
        });

        // Wait for ready - should complete after state transition
        let result = handle.wait_for_ready(Duration::from_secs(1)).await;
        assert!(
            result.is_ok(),
            "Should succeed after transitioning to Ready"
        );
        assert_eq!(handle.state(), ConnectionState::Ready);
    }

    #[tokio::test]
    async fn wait_for_ready_wakes_when_router_becomes_terminal() {
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            Arc::clone(&router),
            reader_handle,
            ConnectionState::Initializing,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        ));

        let waiter = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move { handle.wait_for_ready(Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !waiter.is_finished(),
            "waiter should be parked on initialization"
        );

        router.fail_all("reader exited");

        let result = tokio::time::timeout(Duration::from_millis(200), waiter)
            .await
            .expect("terminal router should wake the waiter promptly")
            .expect("wait task should not panic");
        assert!(result.is_err(), "terminal router must fail readiness");
        assert_ne!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    /// Test that wait_for_ready returns error on Failed state.
    #[tokio::test]
    async fn wait_for_ready_fails_on_failed_state() {
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));

        // Create handle in Initializing state
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Initializing,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        ));

        // Spawn a task that will transition to Failed
        let handle_clone = Arc::clone(&handle);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            handle_clone.set_state(ConnectionState::Failed);
        });

        // Wait for ready - should fail due to Failed state
        let result = handle.wait_for_ready(Duration::from_secs(1)).await;
        assert!(result.is_err(), "Should fail when transitioning to Failed");
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("failed during initialization"),
            "Error should mention initialization failure: {}",
            err
        );
    }

    /// Test that wait_for_ready times out correctly.
    #[tokio::test]
    async fn wait_for_ready_times_out() {
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));

        // Create handle in Initializing state that won't transition
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Initializing,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        );

        // Wait with short timeout - should timeout
        let result = handle.wait_for_ready(Duration::from_millis(50)).await;
        assert!(result.is_err(), "Should timeout");
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// Test that wait_for_ready returns error on Closing/Closed state.
    #[tokio::test]
    async fn wait_for_ready_fails_on_shutdown() {
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));

        // Create handle in Initializing state
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let handle = Arc::new(ConnectionHandle::with_state(
            writer,
            router,
            reader_handle,
            ConnectionState::Initializing,
            tx,
            rx,
            default_dynamic_caps(),
            ConnectionKey::for_server("test"),
            crate::lsp::bridge::WorkspaceFolderSet::new(None),
            std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        ));

        // Spawn a task that will transition to Closing
        let handle_clone = Arc::clone(&handle);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            handle_clone.set_state(ConnectionState::Closing);
        });

        // Wait for ready - should fail due to shutdown
        let result = handle.wait_for_ready(Duration::from_secs(1)).await;
        assert!(result.is_err(), "Should fail when transitioning to Closing");
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("shutdown during wait"),
            "Error should mention shutdown: {}",
            err
        );
    }

    // ========================================
    // Server Capabilities Tests
    // ========================================

    /// Create a ConnectionHandle in Ready state with a sink process.
    ///
    /// Spawns `cat > /dev/null` as a non-echoing server for tests that
    /// only need the handle's in-memory state (capabilities, request IDs, etc.)
    /// without reading responses back.
    async fn spawn_sink_handle() -> ConnectionHandle {
        let mut conn = AsyncBridgeConnection::spawn(vec![
            "sh".to_string(),
            "-c".to_string(),
            "cat > /dev/null".to_string(),
        ])
        .await
        .expect("should spawn process");

        let (writer, reader) = conn.split();
        let router = Arc::new(ResponseRouter::new());
        let reader_handle = spawn_reader_task(reader, Arc::clone(&router));
        ConnectionHandle::new(writer, router, reader_handle)
    }

    /// Test that server_capabilities returns None before set_server_capabilities is called.
    #[tokio::test]
    async fn server_capabilities_returns_none_before_init() {
        let handle = spawn_sink_handle().await;

        // Before setting capabilities, accessor should return None
        assert!(handle.server_capabilities().is_none());
    }

    #[tokio::test]
    async fn bridge_routing_support_is_retained_after_handshake() {
        let handle = spawn_sink_handle().await;

        assert!(!handle.supports_bridge_routing());
        handle.set_bridge_routing(true);
        assert!(handle.supports_bridge_routing());
        handle.set_bridge_routing(false);
        assert!(!handle.supports_bridge_routing());
    }

    /// Test that server_capabilities returns typed struct with set fields.
    #[tokio::test]
    async fn server_capabilities_returns_typed_struct() {
        use tower_lsp_server::ls_types::{
            CompletionOptions, DiagnosticOptions, DiagnosticServerCapabilities,
            HoverProviderCapability,
        };

        let handle = spawn_sink_handle().await;

        handle.set_server_capabilities(ServerCapabilities {
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            completion_provider: Some(CompletionOptions {
                trigger_characters: Some(vec![".".to_string()]),
                ..Default::default()
            }),
            diagnostic_provider: Some(DiagnosticServerCapabilities::Options(DiagnosticOptions {
                ..Default::default()
            })),
            ..Default::default()
        });

        let caps = handle.server_capabilities().expect("should be set");
        assert!(caps.hover_provider.is_some());
        assert!(caps.completion_provider.is_some());
        assert!(caps.diagnostic_provider.is_some());
    }

    /// Test that default capabilities have all fields as None.
    #[tokio::test]
    async fn server_capabilities_default_has_none_fields() {
        let handle = spawn_sink_handle().await;

        handle.set_server_capabilities(ServerCapabilities::default());

        let caps = handle.server_capabilities().expect("should be set");
        assert!(caps.hover_provider.is_none());
        assert!(caps.diagnostic_provider.is_none());
        assert!(caps.completion_provider.is_none());
    }

    // ========================================
    // workspaceFolders Capability Tests (#391)
    // ========================================

    fn caps_with_workspace_folders(
        folders: Option<tower_lsp_server::ls_types::WorkspaceFoldersServerCapabilities>,
    ) -> ServerCapabilities {
        use tower_lsp_server::ls_types::WorkspaceServerCapabilities;
        ServerCapabilities {
            workspace: Some(WorkspaceServerCapabilities {
                workspace_folders: folders,
                file_operations: None,
            }),
            ..Default::default()
        }
    }

    fn folders_cap(
        supported: Option<bool>,
        change_notifications: Option<OneOf<bool, String>>,
    ) -> tower_lsp_server::ls_types::WorkspaceFoldersServerCapabilities {
        tower_lsp_server::ls_types::WorkspaceFoldersServerCapabilities {
            supported,
            change_notifications,
        }
    }

    #[test]
    fn supports_workspace_folder_changes_requires_supported_and_change_notifications() {
        // The one lifelong shape: supported + Left(true).
        assert!(supports_workspace_folder_changes(
            &caps_with_workspace_folders(Some(folders_cap(Some(true), Some(OneOf::Left(true)))),)
        ));
        // A registration id can be withdrawn, so it counts through the
        // registry instead (#1117).
        assert!(!supports_workspace_folder_changes(
            &caps_with_workspace_folders(Some(folders_cap(
                Some(true),
                Some(OneOf::Right("id".to_string()))
            )),)
        ));

        // Missing or negative pieces -> not capable.
        assert!(!supports_workspace_folder_changes(
            &caps_with_workspace_folders(Some(folders_cap(Some(true), Some(OneOf::Left(false))))),
        ));
        assert!(!supports_workspace_folder_changes(
            &caps_with_workspace_folders(Some(folders_cap(Some(true), None))),
        ));
        assert!(!supports_workspace_folder_changes(
            &caps_with_workspace_folders(Some(folders_cap(None, Some(OneOf::Left(true))))),
        ));
        assert!(!supports_workspace_folder_changes(
            &caps_with_workspace_folders(Some(folders_cap(Some(false), Some(OneOf::Left(true))))),
        ));
        assert!(!supports_workspace_folder_changes(
            &caps_with_workspace_folders(None)
        ));
        assert!(!supports_workspace_folder_changes(
            &ServerCapabilities::default()
        ));
    }

    #[test]
    fn static_folder_change_registration_only_for_a_supported_id() {
        let registration = static_folder_change_registration(&caps_with_workspace_folders(Some(
            folders_cap(Some(true), Some(OneOf::Right("id".to_string()))),
        )))
        .expect("a supported id is a registration");
        assert_eq!(registration.id, "id");
        assert_eq!(registration.method, "workspace/didChangeWorkspaceFolders");

        // An id without `supported == true` declares no folder support, as
        // before; `true` needs no registration; nothing else is one.
        for folders in [
            folders_cap(None, Some(OneOf::Right("id".to_string()))),
            folders_cap(Some(false), Some(OneOf::Right("id".to_string()))),
            folders_cap(Some(true), Some(OneOf::Left(true))),
            folders_cap(Some(true), None),
        ] {
            assert!(
                static_folder_change_registration(&caps_with_workspace_folders(Some(
                    folders.clone()
                )))
                .is_none(),
                "{folders:?}"
            );
        }
        assert!(static_folder_change_registration(&ServerCapabilities::default()).is_none());
    }

    #[tokio::test]
    async fn handle_reports_workspace_folder_capability_after_init() {
        let handle = spawn_sink_handle().await;
        // Not-yet-initialized handle is treated as not-capable.
        assert!(!handle.supports_workspace_folder_changes());

        handle.set_server_capabilities(caps_with_workspace_folders(Some(folders_cap(
            Some(true),
            Some(OneOf::Left(true)),
        ))));
        assert!(handle.supports_workspace_folder_changes());
    }

    /// Pyright-style servers declare folder-change support by registering the
    /// notification dynamically after `initialized`, not in their
    /// `InitializeResult`. Such a registration must count, or every decision
    /// point keyed on this capability treats the server as incapable (#968).
    #[tokio::test]
    async fn handle_reports_workspace_folder_capability_from_dynamic_registration() {
        use tower_lsp_server::ls_types::{Registration, Unregistration};

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());
        assert!(!handle.supports_workspace_folder_changes());

        handle.dynamic_capabilities().register(vec![Registration {
            id: "folders".to_string(),
            method: "workspace/didChangeWorkspaceFolders".to_string(),
            register_options: None,
        }]);
        assert!(
            handle.supports_workspace_folder_changes(),
            "a live dynamic registration must make the connection capable"
        );

        handle
            .dynamic_capabilities()
            .unregister(vec![Unregistration {
                id: "folders".to_string(),
                method: "workspace/didChangeWorkspaceFolders".to_string(),
            }]);
        assert!(
            !handle.supports_workspace_folder_changes(),
            "an unregistration withdraws it again"
        );
    }

    #[tokio::test]
    async fn log_incapable_fallback_once_returns_true_only_first_time() {
        let handle = spawn_sink_handle().await;
        assert!(handle.log_incapable_fallback_once("tsgo"));
        assert!(!handle.log_incapable_fallback_once("tsgo"));
        assert!(!handle.log_incapable_fallback_once("tsgo"));
    }

    // ========================================
    // Unified Capability Check Tests
    // ========================================

    /// Test has_capability returns false when neither static nor dynamic.
    #[tokio::test]
    async fn has_capability_returns_false_when_no_capabilities() {
        let handle = spawn_sink_handle().await;
        // No capabilities set, no dynamic registrations
        assert!(!handle.has_capability("textDocument/diagnostic"));
    }

    #[tokio::test]
    async fn advertises_execute_command_matches_the_exact_name() {
        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            execute_command_provider: Some(tower_lsp_server::ls_types::ExecuteCommandOptions {
                commands: vec!["source.organizeImports".to_string()],
                work_done_progress_options: Default::default(),
            }),
            ..Default::default()
        });

        assert!(handle.advertises_execute_command("source.organizeImports"));
        assert!(
            !handle.advertises_execute_command("source.fixAll"),
            "a server that dropped a name across a respawn must not still receive it"
        );
        assert!(
            !handle.advertises_execute_command("source.organizeImports.eslint"),
            "the match is the whole name, not a prefix of one"
        );
    }

    #[tokio::test]
    async fn advertises_execute_command_is_false_without_capabilities() {
        // The two shapes that are NOT an advertisement, and the reason this is
        // not `has_capability`: a handle mid-handshake has no capabilities at
        // all, and a Ready server may have no `executeCommandProvider`. Reading
        // either as "advertises everything" would make every connection collide
        // with every command name.
        let handshaking = spawn_sink_handle().await;
        assert!(!handshaking.advertises_execute_command("source.fixAll"));

        let no_provider = spawn_sink_handle().await;
        no_provider.set_server_capabilities(ServerCapabilities::default());
        assert!(!no_provider.advertises_execute_command("source.fixAll"));
    }

    /// Test has_capability returns true with static capability only.
    #[tokio::test]
    async fn has_capability_returns_true_with_static_only() {
        use tower_lsp_server::ls_types::{DiagnosticOptions, DiagnosticServerCapabilities};
        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            diagnostic_provider: Some(DiagnosticServerCapabilities::Options(
                DiagnosticOptions::default(),
            )),
            ..Default::default()
        });
        assert!(handle.has_capability("textDocument/diagnostic"));
    }

    /// Test has_capability returns true with dynamic registration only.
    #[tokio::test]
    async fn has_capability_returns_true_with_dynamic_only() {
        use tower_lsp_server::ls_types::Registration;
        let handle = spawn_sink_handle().await;
        // No static capabilities set
        handle.dynamic_capabilities().register(vec![Registration {
            id: "diag-1".to_string(),
            method: "textDocument/diagnostic".to_string(),
            register_options: None,
        }]);
        assert!(handle.has_capability("textDocument/diagnostic"));
    }

    /// Test has_capability returns true when both static and dynamic.
    #[tokio::test]
    async fn has_capability_returns_true_with_both() {
        use tower_lsp_server::ls_types::{
            DiagnosticOptions, DiagnosticServerCapabilities, Registration,
        };
        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            diagnostic_provider: Some(DiagnosticServerCapabilities::Options(
                DiagnosticOptions::default(),
            )),
            ..Default::default()
        });
        handle.dynamic_capabilities().register(vec![Registration {
            id: "diag-1".to_string(),
            method: "textDocument/diagnostic".to_string(),
            register_options: None,
        }]);
        assert!(handle.has_capability("textDocument/diagnostic"));
    }

    /// Test has_capability returns false for unknown methods (not mapped to static caps).
    #[tokio::test]
    async fn has_capability_returns_false_for_unknown_method() {
        use tower_lsp_server::ls_types::{DiagnosticOptions, DiagnosticServerCapabilities};
        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            diagnostic_provider: Some(DiagnosticServerCapabilities::Options(
                DiagnosticOptions::default(),
            )),
            ..Default::default()
        });
        // This method has no static capability mapping
        assert!(!handle.has_capability("textDocument/someUnknownMethod"));
    }

    // ========================================
    // Position-based Capability Check Tests (table-driven)
    // ========================================

    /// Table-driven test: has_capability returns true for each supported method
    /// when the corresponding capability is enabled.
    ///
    /// Each entry sets exactly one capability field, then asserts has_capability
    /// returns true for the matching method.
    #[tokio::test]
    async fn has_capability_returns_true_for_enabled_providers() {
        use tower_lsp_server::ls_types::{
            CallHierarchyServerCapability, ColorProviderCapability, ColorProviderOptions,
            CompletionOptions, DeclarationCapability, DeclarationOptions,
            DeclarationRegistrationOptions, DocumentLinkOptions, HoverProviderCapability,
            ImplementationProviderCapability, OneOf, SignatureHelpOptions,
            StaticTextDocumentColorProviderOptions, TextDocumentRegistrationOptions,
            TextDocumentSyncCapability, TextDocumentSyncOptions, TypeDefinitionProviderCapability,
        };

        type CapCase = (&'static str, Box<dyn Fn(&mut ServerCapabilities)>);
        let cases: Vec<CapCase> = vec![
            (
                "textDocument/hover",
                Box::new(|c| {
                    c.hover_provider = Some(HoverProviderCapability::Simple(true));
                }),
            ),
            (
                "textDocument/codeAction",
                Box::new(|c| {
                    c.code_action_provider = Some(CodeActionProviderCapability::Simple(true));
                }),
            ),
            (
                "textDocument/completion",
                Box::new(|c| {
                    c.completion_provider = Some(CompletionOptions::default());
                }),
            ),
            (
                "textDocument/definition",
                Box::new(|c| {
                    c.definition_provider = Some(OneOf::Left(true));
                }),
            ),
            (
                "textDocument/typeDefinition",
                Box::new(|c| {
                    c.type_definition_provider =
                        Some(TypeDefinitionProviderCapability::Simple(true));
                }),
            ),
            (
                "textDocument/declaration",
                Box::new(|c| {
                    c.declaration_provider = Some(DeclarationCapability::Simple(true));
                }),
            ),
            (
                "textDocument/implementation",
                Box::new(|c| {
                    c.implementation_provider =
                        Some(ImplementationProviderCapability::Simple(true));
                }),
            ),
            (
                "textDocument/references",
                Box::new(|c| {
                    c.references_provider = Some(OneOf::Left(true));
                }),
            ),
            (
                "textDocument/documentHighlight",
                Box::new(|c| {
                    c.document_highlight_provider = Some(OneOf::Left(true));
                }),
            ),
            (
                "textDocument/signatureHelp",
                Box::new(|c| {
                    c.signature_help_provider = Some(SignatureHelpOptions::default());
                }),
            ),
            (
                "textDocument/documentLink",
                Box::new(|c| {
                    c.document_link_provider = Some(DocumentLinkOptions {
                        resolve_provider: None,
                        work_done_progress_options: Default::default(),
                    });
                }),
            ),
            (
                "textDocument/rename",
                Box::new(|c| {
                    c.rename_provider = Some(OneOf::Left(true));
                }),
            ),
            (
                "textDocument/prepareRename",
                Box::new(|c| {
                    c.rename_provider = Some(OneOf::Right(RenameOptions {
                        prepare_provider: Some(true),
                        work_done_progress_options: Default::default(),
                    }));
                }),
            ),
            (
                "textDocument/moniker",
                Box::new(|c| {
                    c.moniker_provider = Some(OneOf::Left(true));
                }),
            ),
            (
                "textDocument/inlayHint",
                Box::new(|c| {
                    c.inlay_hint_provider = Some(OneOf::Left(true));
                }),
            ),
            (
                "textDocument/prepareCallHierarchy",
                Box::new(|c| {
                    c.call_hierarchy_provider = Some(CallHierarchyServerCapability::Simple(true));
                }),
            ),
            (
                "textDocument/documentSymbol",
                Box::new(|c| {
                    c.document_symbol_provider = Some(OneOf::Left(true));
                }),
            ),
            (
                "textDocument/documentColor",
                Box::new(|c| {
                    c.color_provider = Some(ColorProviderCapability::Simple(true));
                }),
            ),
            (
                "textDocument/colorPresentation",
                Box::new(|c| {
                    c.color_provider = Some(ColorProviderCapability::Simple(true));
                }),
            ),
            (
                "textDocument/documentColor",
                Box::new(|c| {
                    c.color_provider = Some(ColorProviderCapability::ColorProvider(
                        ColorProviderOptions {},
                    ));
                }),
            ),
            // Declaration — RegistrationOptions variant
            (
                "textDocument/declaration",
                Box::new(|c| {
                    c.declaration_provider = Some(DeclarationCapability::RegistrationOptions(
                        DeclarationRegistrationOptions {
                            declaration_options: DeclarationOptions {
                                work_done_progress_options: Default::default(),
                            },
                            text_document_registration_options: TextDocumentRegistrationOptions {
                                document_selector: None,
                            },
                            static_registration_options: Default::default(),
                        },
                    ));
                }),
            ),
            // Declaration — Options variant
            (
                "textDocument/declaration",
                Box::new(|c| {
                    c.declaration_provider =
                        Some(DeclarationCapability::Options(DeclarationOptions {
                            work_done_progress_options: Default::default(),
                        }));
                }),
            ),
            // DocumentColor — Options variant (StaticTextDocumentColorProviderOptions)
            (
                "textDocument/documentColor",
                Box::new(|c| {
                    c.color_provider = Some(ColorProviderCapability::Options(
                        StaticTextDocumentColorProviderOptions {
                            document_selector: None,
                            id: None,
                        },
                    ));
                }),
            ),
            (
                "codeLens/resolve",
                Box::new(|c| {
                    c.code_lens_provider = Some(tower_lsp_server::ls_types::CodeLensOptions {
                        resolve_provider: Some(true),
                    });
                }),
            ),
            (
                "textDocument/onTypeFormatting",
                Box::new(|c| {
                    c.document_on_type_formatting_provider = Some(
                        tower_lsp_server::ls_types::DocumentOnTypeFormattingOptions {
                            first_trigger_character: "}".to_string(),
                            more_trigger_character: None,
                        },
                    );
                }),
            ),
            (
                "textDocument/willSave",
                Box::new(|c| {
                    c.text_document_sync = Some(TextDocumentSyncCapability::Options(
                        TextDocumentSyncOptions {
                            will_save: Some(true),
                            ..Default::default()
                        },
                    ));
                }),
            ),
            (
                "textDocument/willSaveWaitUntil",
                Box::new(|c| {
                    c.text_document_sync = Some(TextDocumentSyncCapability::Options(
                        TextDocumentSyncOptions {
                            will_save_wait_until: Some(true),
                            ..Default::default()
                        },
                    ));
                }),
            ),
        ];

        for (method, set_cap) in &cases {
            let handle = spawn_sink_handle().await;
            let mut caps = ServerCapabilities::default();
            set_cap(&mut caps);
            handle.set_server_capabilities(caps);

            assert!(
                handle.has_capability(method),
                "has_capability({method}) should return true when enabled",
            );
        }
    }

    #[tokio::test]
    async fn type_hierarchy_capability_uses_the_preserved_raw_provider_bit() {
        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());
        assert!(!handle.has_capability("textDocument/prepareTypeHierarchy"));

        handle.set_type_hierarchy_provider(true);
        assert!(handle.has_capability("textDocument/prepareTypeHierarchy"));
    }

    /// Table-driven test: has_capability returns false when capabilities are
    /// explicitly disabled via `Simple(false)` / `OneOf::Left(false)`.
    ///
    /// LSP spec allows servers to advertise `Some(false)` to explicitly disable
    /// a capability.
    #[tokio::test]
    async fn has_capability_returns_false_for_explicitly_disabled() {
        use tower_lsp_server::ls_types::{
            CallHierarchyServerCapability, ColorProviderCapability, DeclarationCapability,
            HoverProviderCapability, ImplementationProviderCapability, OneOf,
            TypeDefinitionProviderCapability,
        };

        type CapCase = (&'static str, Box<dyn Fn(&mut ServerCapabilities)>);
        let cases: Vec<CapCase> = vec![
            (
                "textDocument/hover",
                Box::new(|c| {
                    c.hover_provider = Some(HoverProviderCapability::Simple(false));
                }),
            ),
            (
                "textDocument/codeAction",
                Box::new(|c| {
                    c.code_action_provider = Some(CodeActionProviderCapability::Simple(false));
                }),
            ),
            (
                "textDocument/definition",
                Box::new(|c| {
                    c.definition_provider = Some(OneOf::Left(false));
                }),
            ),
            (
                "textDocument/typeDefinition",
                Box::new(|c| {
                    c.type_definition_provider =
                        Some(TypeDefinitionProviderCapability::Simple(false));
                }),
            ),
            (
                "textDocument/declaration",
                Box::new(|c| {
                    c.declaration_provider = Some(DeclarationCapability::Simple(false));
                }),
            ),
            (
                "textDocument/implementation",
                Box::new(|c| {
                    c.implementation_provider =
                        Some(ImplementationProviderCapability::Simple(false));
                }),
            ),
            (
                "textDocument/references",
                Box::new(|c| {
                    c.references_provider = Some(OneOf::Left(false));
                }),
            ),
            (
                "textDocument/documentHighlight",
                Box::new(|c| {
                    c.document_highlight_provider = Some(OneOf::Left(false));
                }),
            ),
            (
                "textDocument/rename",
                Box::new(|c| {
                    c.rename_provider = Some(OneOf::Left(false));
                }),
            ),
            (
                "textDocument/prepareRename",
                Box::new(|c| {
                    // rename supported but prepareRename not advertised
                    c.rename_provider = Some(OneOf::Left(true));
                }),
            ),
            (
                "textDocument/moniker",
                Box::new(|c| {
                    c.moniker_provider = Some(OneOf::Left(false));
                }),
            ),
            (
                "textDocument/inlayHint",
                Box::new(|c| {
                    c.inlay_hint_provider = Some(OneOf::Left(false));
                }),
            ),
            (
                "textDocument/prepareCallHierarchy",
                Box::new(|c| {
                    c.call_hierarchy_provider = Some(CallHierarchyServerCapability::Simple(false));
                }),
            ),
            (
                "textDocument/documentSymbol",
                Box::new(|c| {
                    c.document_symbol_provider = Some(OneOf::Left(false));
                }),
            ),
            (
                "textDocument/documentColor",
                Box::new(|c| {
                    c.color_provider = Some(ColorProviderCapability::Simple(false));
                }),
            ),
        ];

        for (method, set_cap) in &cases {
            let handle = spawn_sink_handle().await;
            let mut caps = ServerCapabilities::default();
            set_cap(&mut caps);
            handle.set_server_capabilities(caps);

            assert!(
                !handle.has_capability(method),
                "has_capability({method}) should return false when explicitly disabled",
            );
        }
    }

    /// Test has_capability returns false for each method when the provider is NOT set.
    #[tokio::test]
    async fn has_capability_returns_false_for_unset_providers() {
        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());

        let methods = [
            "textDocument/hover",
            "textDocument/completion",
            "textDocument/definition",
            "textDocument/typeDefinition",
            "textDocument/declaration",
            "textDocument/implementation",
            "textDocument/references",
            "textDocument/documentHighlight",
            "textDocument/signatureHelp",
            "textDocument/documentLink",
            "textDocument/rename",
            "textDocument/prepareRename",
            "textDocument/moniker",
            "textDocument/inlayHint",
            "textDocument/prepareCallHierarchy",
            "textDocument/documentColor",
            "textDocument/colorPresentation",
            "textDocument/codeAction",
            "textDocument/codeLens",
            "codeLens/resolve",
            "textDocument/onTypeFormatting",
            "textDocument/willSave",
            "textDocument/willSaveWaitUntil",
        ];
        for method in methods {
            assert!(
                !handle.has_capability(method),
                "has_capability({}) should return false with default capabilities",
                method
            );
        }
    }

    /// `did_save_include_text` returns the static server preference for every
    /// supported `save` form (#357).
    #[tokio::test]
    async fn did_save_include_text_preserves_the_static_server_preference() {
        use tower_lsp_server::ls_types::{
            SaveOptions, TextDocumentSyncCapability, TextDocumentSyncOptions,
            TextDocumentSyncSaveOptions,
        };

        for (save, expected) in [
            (TextDocumentSyncSaveOptions::Supported(true), false),
            (
                TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                    include_text: Some(false),
                }),
                false,
            ),
            (
                TextDocumentSyncSaveOptions::SaveOptions(SaveOptions { include_text: None }),
                false,
            ),
            (
                TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                    include_text: Some(true),
                }),
                true,
            ),
        ] {
            let handle = spawn_sink_handle().await;
            handle.set_server_capabilities(ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        save: Some(save),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            });
            assert_eq!(handle.did_save_include_text(), Some(expected));
        }
    }

    /// Unsupported and dynamic-only save capabilities remain ineligible (#357).
    #[tokio::test]
    async fn did_save_include_text_rejects_unsupported_or_dynamic_only_servers() {
        use tower_lsp_server::ls_types::{
            Registration, TextDocumentSyncCapability, TextDocumentSyncKind,
            TextDocumentSyncOptions, TextDocumentSyncSaveOptions,
        };

        // No capabilities at all.
        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());
        assert_eq!(handle.did_save_include_text(), None);

        let sync_cases = [
            TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL),
            TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
                save: Some(TextDocumentSyncSaveOptions::Supported(false)),
                ..Default::default()
            }),
        ];
        for sync in sync_cases {
            let handle = spawn_sink_handle().await;
            handle.set_server_capabilities(ServerCapabilities {
                text_document_sync: Some(sync),
                ..Default::default()
            });
            assert_eq!(handle.did_save_include_text(), None);
        }

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());
        handle.dynamic_capabilities().register(vec![Registration {
            id: "save-1".to_string(),
            method: "textDocument/didSave".to_string(),
            register_options: Some(serde_json::json!({ "includeText": false })),
        }]);
        assert!(
            handle.did_save_include_text().is_none(),
            "dynamic-only didSave must not bypass the static includeText-aware gate"
        );
    }

    /// The bare `Kind` form of `textDocumentSync` (a sync-kind number) carries
    /// no willSave/willSaveWaitUntil flags, so a server advertising only it must
    /// not be treated as save-capable (#357).
    #[tokio::test]
    async fn has_capability_will_save_false_for_kind_only_sync() {
        use tower_lsp_server::ls_types::{TextDocumentSyncCapability, TextDocumentSyncKind};

        let handle = spawn_sink_handle().await;
        let caps = ServerCapabilities {
            text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
            ..Default::default()
        };
        handle.set_server_capabilities(caps);

        assert!(!handle.has_capability("textDocument/willSave"));
        assert!(!handle.has_capability("textDocument/willSaveWaitUntil"));
    }

    /// The two save flags are independent: advertising `willSave` alone must not
    /// imply `willSaveWaitUntil` (the request half), and vice versa (#357).
    #[tokio::test]
    async fn has_capability_will_save_flags_are_independent() {
        use tower_lsp_server::ls_types::{TextDocumentSyncCapability, TextDocumentSyncOptions};

        let handle = spawn_sink_handle().await;
        let caps = ServerCapabilities {
            text_document_sync: Some(TextDocumentSyncCapability::Options(
                TextDocumentSyncOptions {
                    will_save: Some(true),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        handle.set_server_capabilities(caps);

        assert!(handle.has_capability("textDocument/willSave"));
        assert!(!handle.has_capability("textDocument/willSaveWaitUntil"));
    }

    // ========================================
    // completionItem/resolve capability tests
    // ========================================

    #[tokio::test]
    async fn completion_resolve_capability_true_when_resolve_provider_true() {
        use tower_lsp_server::ls_types::CompletionOptions;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            completion_provider: Some(CompletionOptions {
                resolve_provider: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        });

        assert!(handle.has_capability("completionItem/resolve"));
    }

    #[tokio::test]
    async fn completion_resolve_capability_false_when_resolve_provider_false() {
        use tower_lsp_server::ls_types::CompletionOptions;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            completion_provider: Some(CompletionOptions {
                resolve_provider: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        });

        assert!(!handle.has_capability("completionItem/resolve"));
    }

    #[tokio::test]
    async fn completion_resolve_capability_false_when_resolve_provider_absent() {
        use tower_lsp_server::ls_types::CompletionOptions;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            completion_provider: Some(CompletionOptions {
                resolve_provider: None,
                ..Default::default()
            }),
            ..Default::default()
        });

        assert!(!handle.has_capability("completionItem/resolve"));
    }

    #[tokio::test]
    async fn completion_resolve_capability_false_when_no_completion_provider() {
        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());

        assert!(!handle.has_capability("completionItem/resolve"));
    }

    /// `completionItem/resolve` is not a registrable method — it is
    /// `textDocument/completion`'s `resolveProvider` — so a server that
    /// registers completion DYNAMICALLY carries the flag in that
    /// registration's options, where a method-name match can never find it.
    #[tokio::test]
    async fn completion_resolve_capability_true_from_dynamic_completion_registration() {
        use tower_lsp_server::ls_types::Registration;

        let handle = spawn_sink_handle().await;
        // Statically silent, exactly like a server that defers everything to
        // client/registerCapability.
        handle.set_server_capabilities(ServerCapabilities::default());
        assert!(!handle.has_capability("completionItem/resolve"));

        handle.dynamic_capabilities().register(vec![Registration {
            id: "completion-1".to_string(),
            method: "textDocument/completion".to_string(),
            register_options: Some(serde_json::json!({ "resolveProvider": true })),
        }]);

        assert!(
            handle.has_capability("completionItem/resolve"),
            "a dynamic completion registration's resolveProvider must count"
        );
    }

    /// The flag must be READ, not merely assumed from the registration's
    /// presence: a server registering completion without resolve support still
    /// gets its items served bare.
    #[tokio::test]
    async fn completion_resolve_capability_false_when_dynamic_registration_omits_the_flag() {
        use tower_lsp_server::ls_types::Registration;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());
        handle.dynamic_capabilities().register(vec![Registration {
            id: "completion-1".to_string(),
            method: "textDocument/completion".to_string(),
            register_options: Some(serde_json::json!({ "triggerCharacters": ["."] })),
        }]);

        assert!(!handle.has_capability("completionItem/resolve"));
        assert!(
            handle.has_capability("textDocument/completion"),
            "the registration itself still provides completion"
        );
    }

    // ========================================
    // codeLens/resolve capability tests (#355)
    // ========================================

    #[tokio::test]
    async fn code_lens_resolve_capability_false_when_resolve_provider_false() {
        use tower_lsp_server::ls_types::CodeLensOptions;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            code_lens_provider: Some(CodeLensOptions {
                resolve_provider: Some(false),
            }),
            ..Default::default()
        });

        assert!(!handle.has_capability("codeLens/resolve"));
        assert!(
            handle.has_capability("textDocument/codeLens"),
            "codeLens itself stays available without resolve support"
        );
    }

    #[tokio::test]
    async fn code_lens_resolve_capability_false_when_resolve_provider_absent() {
        use tower_lsp_server::ls_types::CodeLensOptions;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            code_lens_provider: Some(CodeLensOptions {
                resolve_provider: None,
            }),
            ..Default::default()
        });

        assert!(!handle.has_capability("codeLens/resolve"));
    }

    #[tokio::test]
    async fn code_lens_resolve_capability_true_from_dynamic_registration() {
        use tower_lsp_server::ls_types::Registration;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());
        assert!(!handle.has_capability("codeLens/resolve"));

        handle.dynamic_capabilities().register(vec![Registration {
            id: "code-lens-1".to_string(),
            method: "textDocument/codeLens".to_string(),
            register_options: Some(serde_json::json!({ "resolveProvider": true })),
        }]);

        assert!(handle.has_capability("codeLens/resolve"));
    }

    #[tokio::test]
    async fn code_lens_resolve_capability_false_when_dynamic_registration_omits_the_flag() {
        use tower_lsp_server::ls_types::Registration;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());
        handle.dynamic_capabilities().register(vec![Registration {
            id: "code-lens-1".to_string(),
            method: "textDocument/codeLens".to_string(),
            register_options: Some(serde_json::json!({})),
        }]);

        assert!(!handle.has_capability("codeLens/resolve"));
        assert!(handle.has_capability("textDocument/codeLens"));
    }

    // ============================================
    // documentLink/resolve capability tests
    // ============================================

    #[tokio::test]
    async fn document_link_resolve_capability_follows_static_resolve_provider() {
        use tower_lsp_server::ls_types::DocumentLinkOptions;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            document_link_provider: Some(DocumentLinkOptions {
                resolve_provider: Some(true),
                work_done_progress_options: Default::default(),
            }),
            ..Default::default()
        });

        assert!(handle.has_capability("documentLink/resolve"));

        let no_resolve_handle = spawn_sink_handle().await;
        no_resolve_handle.set_server_capabilities(ServerCapabilities {
            document_link_provider: Some(DocumentLinkOptions {
                resolve_provider: Some(false),
                work_done_progress_options: Default::default(),
            }),
            ..Default::default()
        });
        assert!(!no_resolve_handle.has_capability("documentLink/resolve"));
        assert!(no_resolve_handle.has_capability("textDocument/documentLink"));
    }

    #[tokio::test]
    async fn document_link_resolve_capability_follows_dynamic_resolve_provider() {
        use tower_lsp_server::ls_types::Registration;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());
        handle.dynamic_capabilities().register(vec![Registration {
            id: "document-link-1".to_string(),
            method: "textDocument/documentLink".to_string(),
            register_options: Some(serde_json::json!({ "resolveProvider": true })),
        }]);

        assert!(handle.has_capability("documentLink/resolve"));
    }

    #[tokio::test]
    async fn inlay_hint_resolve_capability_follows_static_resolve_provider() {
        use tower_lsp_server::ls_types::{
            InlayHintOptions, InlayHintRegistrationOptions, InlayHintServerCapabilities,
        };

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities {
            inlay_hint_provider: Some(OneOf::Right(InlayHintServerCapabilities::Options(
                InlayHintOptions {
                    resolve_provider: Some(true),
                    ..Default::default()
                },
            ))),
            ..Default::default()
        });
        assert!(handle.has_capability("inlayHint/resolve"));

        let no_resolve_handle = spawn_sink_handle().await;
        no_resolve_handle.set_server_capabilities(ServerCapabilities {
            inlay_hint_provider: Some(OneOf::Right(InlayHintServerCapabilities::Options(
                InlayHintOptions {
                    resolve_provider: Some(false),
                    ..Default::default()
                },
            ))),
            ..Default::default()
        });
        assert!(!no_resolve_handle.has_capability("inlayHint/resolve"));
        assert!(no_resolve_handle.has_capability("textDocument/inlayHint"));

        let registration_handle = spawn_sink_handle().await;
        registration_handle.set_server_capabilities(ServerCapabilities {
            inlay_hint_provider: Some(OneOf::Right(
                InlayHintServerCapabilities::RegistrationOptions(InlayHintRegistrationOptions {
                    inlay_hint_options: InlayHintOptions {
                        resolve_provider: Some(true),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            )),
            ..Default::default()
        });
        assert!(registration_handle.has_capability("inlayHint/resolve"));
    }

    #[tokio::test]
    async fn inlay_hint_resolve_capability_follows_dynamic_resolve_provider() {
        use tower_lsp_server::ls_types::Registration;

        let handle = spawn_sink_handle().await;
        handle.set_server_capabilities(ServerCapabilities::default());
        handle.dynamic_capabilities().register(vec![Registration {
            id: "inlay-hint-1".to_string(),
            method: "textDocument/inlayHint".to_string(),
            register_options: Some(serde_json::json!({ "resolveProvider": true })),
        }]);

        assert!(handle.has_capability("inlayHint/resolve"));
    }
}
