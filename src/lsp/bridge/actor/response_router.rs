//! Response routing for pending LSP requests.
//!
//! Tracks pending requests and routes incoming responses to their waiters via
//! oneshot channels (ls-bridge-message-ordering). A requester registers before sending, then awaits
//! the receiver without holding any Mutex; the Reader Task calls `route()` on arrival.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::oneshot;

use crate::error::LockResultExt;

use super::super::pool::UpstreamId;
use super::super::protocol::RequestId;

/// Result of attempting to route a response to a pending request.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteResult {
    /// Response was successfully delivered to the waiting receiver.
    Delivered,
    /// Request ID was found but the receiver was dropped (requester gave up).
    ReceiverDropped,
    /// No pending request found for this ID, or message was not a response
    /// (e.g., notification without an ID field).
    NotFound,
}

/// Thread-safe router that delivers each downstream response to a registered
/// oneshot waiter. Single Reader Task calls `route()` per incoming message.
///
/// Also keeps bidirectional `upstream ↔ downstream` ID maps so cancel
/// forwarding (translate, send, cleanup) is O(1) at register, route, and remove.
pub(crate) struct ResponseRouter {
    /// The pool's counter of recorded text sends (`DocumentTracker::sync_sequence`).
    text_sequence: Arc<AtomicU64>,
    /// All router state protected by a single mutex to avoid lock contention
    /// and simplify reasoning about thread safety.
    state: std::sync::Mutex<ResponseRouterState>,
    /// Wakes connection-state waiters when reader/writer failure closes request
    /// admission without going through `ConnectionHandle::set_state`.
    terminal: tokio::sync::Notify,
}

/// Internal state for ResponseRouter, protected by a single mutex.
struct ResponseRouterState {
    /// False once the connection's reader/writer is terminal.
    accepting: bool,
    /// Advances whenever downstream-progressing requests transition 0 -> 1.
    liveness_epoch: u64,
    /// Pending requests waiting for responses.
    pending: HashMap<RequestId, PendingRequest>,
    /// Out-of-band provenance for responses synthesized by bridge failures,
    /// recorded only for entries registered with `track_failure`.
    failures: HashMap<RequestId, BridgeFailure>,
    /// Maps upstream request ID (from client) to downstream request IDs (to LS).
    ///
    /// Used for $/cancelRequest forwarding: when the client cancels request 42,
    /// we look up the downstream IDs 42 spawned and forward a cancel for each.
    ///
    /// One upstream id can map to SEVERAL in-flight downstream requests on the
    /// same connection — e.g. concurrent injection regions of one formatting
    /// request, each issuing its own downstream request. A single-value map
    /// would let the latest registration overwrite earlier ones, so a cancel
    /// could target the wrong request and completing one request would orphan
    /// its siblings' mappings (PR #347 review). `Vec` keeps registration order
    /// for deterministic behavior; entries are tiny (a handful per upstream).
    ///
    /// Supports both numeric and string IDs per LSP spec.
    upstream_to_downstream: HashMap<UpstreamId, Vec<RequestId>>,
    /// Reverse mapping: downstream request ID -> upstream request ID.
    ///
    /// Enables O(1) cleanup when a response is routed or a request is removed.
    downstream_to_upstream: HashMap<RequestId, UpstreamId>,
    /// The `workspace/executeCommand` requests the server has not answered,
    /// each with the text sequence it was sent at. Not part of `pending`: an
    /// entry there goes when the waiter gives up (timeout, cancel), and the
    /// server can still be running the command.
    commands: HashMap<RequestId, u64>,
}

struct PendingRequest {
    response_tx: oneshot::Sender<serde_json::Value>,
    /// Present when a cleanup task watches this entry's settlement (peer
    /// requests): it waits for the sender to drop when the entry leaves the
    /// map, without retaining the response receiver itself. Absent, nothing
    /// will ever retire a cancelled entry after its write completes, so
    /// `mark_sent` retires it directly.
    settled_tx: Option<oneshot::Sender<()>>,
    delivery: RequestDelivery,
    /// When the FIFO writer claimed this request's bytes. A cancelled peer
    /// write is judged wedged by its age since this instant, not by the
    /// request's own deadline, because a frame can sit queued behind earlier
    /// traffic for most of that deadline. Only whole-frame completion is
    /// observable.
    write_claimed_at: Option<tokio::time::Instant>,
    /// The waiter distinguishes bridge transport failure from a genuine
    /// downstream JSON-RPC error via [`ResponseRouter::take_failure`].
    track_failure: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RequestDelivery {
    Queued,
    Writing,
    Sent,
    CancelledQueued,
    CancelledWriting,
    CancelledSent,
}

pub(crate) enum LivenessExpiry {
    Stale { current_epoch: u64 },
    Idle,
    Failed { pending_count: usize },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BridgeFailure {
    ConnectionLost,
    RequestTimeout,
}

/// A peer request's response receiver, the liveness epoch it started (if
/// any), and the receiver that fires when its router entry settles.
pub(in crate::lsp::bridge) type PeerRegistration = (
    oneshot::Receiver<serde_json::Value>,
    Option<u64>,
    oneshot::Receiver<()>,
);

/// Why a registration was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::lsp::bridge) enum RegisterError {
    /// The connection's reader or writer is terminal; nothing registers again.
    Closed,
    /// A request with this id is still pending.
    DuplicateId,
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Closed => "bridge: connection no longer accepts requests",
            Self::DuplicateId => "bridge: duplicate request ID",
        })
    }
}

/// Outcome of [`ResponseRouter::expire_peer_cancel`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PeerCancelExpiry {
    /// The entry is gone: it settled earlier, or its write had completed and
    /// the entry was retired now without touching the connection.
    Settled,
    /// The write is in progress but younger than the budget; check again once
    /// it would have consumed a full budget since the writer claimed it.
    WriteInProgress { until: tokio::time::Instant },
    /// The write consumed a full budget without completing. Admission is
    /// closed and every waiter has been failed; the caller must abort the
    /// writer, which will otherwise stay parked on the child's stdin.
    Wedged,
}

impl ResponseRouter {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_text_sequence(Arc::default())
    }

    /// Create an empty router that stamps commands and server edits with
    /// `text_sequence`.
    pub(crate) fn with_text_sequence(text_sequence: Arc<AtomicU64>) -> Self {
        Self {
            text_sequence,
            state: std::sync::Mutex::new(ResponseRouterState {
                accepting: true,
                liveness_epoch: 0,
                pending: HashMap::new(),
                failures: HashMap::new(),
                upstream_to_downstream: HashMap::new(),
                downstream_to_upstream: HashMap::new(),
                commands: HashMap::new(),
            }),
            terminal: tokio::sync::Notify::new(),
        }
    }

    /// Register a pending request and return a receiver for the response.
    ///
    /// Must be called before sending the request to ensure the response
    /// can be routed when it arrives.
    ///
    /// Returns `None` if a request with this ID is already pending (duplicate ID).
    pub(crate) fn register(&self, id: RequestId) -> Option<oneshot::Receiver<serde_json::Value>> {
        self.register_with_upstream(id, None)
    }

    /// Register a pending request with upstream ID mapping for cancel forwarding.
    ///
    /// Like `register()`, but also stores an upstream→downstream ID mapping so
    /// `$/cancelRequest` can be translated and forwarded. `upstream_id` is `None`
    /// for internal requests. Returns `None` if the downstream ID is already
    /// pending or the router is closed.
    pub(crate) fn register_with_upstream(
        &self,
        downstream_id: RequestId,
        upstream_id: Option<UpstreamId>,
    ) -> Option<oneshot::Receiver<serde_json::Value>> {
        self.register_with_upstream_liveness(downstream_id, upstream_id)
            .ok()
            .map(|(rx, _)| rx)
    }

    /// Register and atomically report whether this request transitions the
    /// set of downstream-progressing requests from empty to non-empty.
    pub(in crate::lsp::bridge) fn register_with_upstream_liveness(
        &self,
        downstream_id: RequestId,
        upstream_id: Option<UpstreamId>,
    ) -> Result<(oneshot::Receiver<serde_json::Value>, Option<u64>), RegisterError> {
        self.register_with_upstream_liveness_mode(downstream_id, upstream_id, false, None)
    }

    pub(in crate::lsp::bridge) fn register_peer(
        &self,
        downstream_id: RequestId,
    ) -> Result<PeerRegistration, RegisterError> {
        let (settled_tx, settled_rx) = oneshot::channel();
        self.register_with_upstream_liveness_mode(downstream_id, None, true, Some(settled_tx))
            .map(|(response_rx, epoch)| (response_rx, epoch, settled_rx))
    }

    fn register_with_upstream_liveness_mode(
        &self,
        downstream_id: RequestId,
        upstream_id: Option<UpstreamId>,
        track_failure: bool,
        settled_tx: Option<oneshot::Sender<()>>,
    ) -> Result<(oneshot::Receiver<serde_json::Value>, Option<u64>), RegisterError> {
        let (tx, rx) = oneshot::channel();
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::register_with_upstream_liveness_mode");

        if !state.accepting {
            return Err(RegisterError::Closed);
        }
        if state.pending.contains_key(&downstream_id) {
            return Err(RegisterError::DuplicateId);
        }
        let starts_liveness = state
            .pending
            .values()
            .all(|pending| pending.delivery == RequestDelivery::CancelledQueued);
        let liveness_epoch = starts_liveness.then(|| {
            state.liveness_epoch = state.liveness_epoch.wrapping_add(1);
            state.liveness_epoch
        });

        state.pending.insert(
            downstream_id,
            PendingRequest {
                response_tx: tx,
                settled_tx,
                delivery: RequestDelivery::Queued,
                write_claimed_at: None,
                track_failure,
            },
        );

        // Store bidirectional mapping if upstream_id is provided. Appending
        // (not inserting) keeps every concurrent downstream request for this
        // upstream id cancellable, not just the latest one.
        if let Some(upstream) = upstream_id {
            state
                .upstream_to_downstream
                .entry(upstream.clone())
                .or_default()
                .push(downstream_id);
            state.downstream_to_upstream.insert(downstream_id, upstream);
        }

        Ok((rx, liveness_epoch))
    }

    /// Note that the command `id` is about to be sent. Call it before the command
    /// is queued: every text on record was queued earlier then. One that is
    /// queued, but not on record yet, counts as sent behind the command, so an
    /// edit for it can be refused without need, but none is accepted wrongly.
    /// [`Self::remove`] takes the note back if the command is not sent after all.
    pub(in crate::lsp::bridge) fn record_command(&self, id: RequestId) {
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::record_command");
        let sequence = self.text_sequence.load(Ordering::SeqCst);
        state.commands.insert(id, sequence);
    }

    #[cfg(test)]
    pub(crate) fn unanswered_commands(&self) -> usize {
        self.state
            .lock()
            .recover_poison("ResponseRouter::unanswered_commands")
            .commands
            .len()
    }

    /// The latest text sequence that an edit arriving from the server now can be
    /// taken to know: a text sent behind a command that the server still runs may
    /// be unknown to that command.
    pub(in crate::lsp::bridge) fn edit_text_sequence(&self) -> u64 {
        let state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::edit_text_sequence");
        let now = self.text_sequence.load(Ordering::SeqCst);
        state.commands.values().copied().fold(now, u64::min)
    }

    pub(crate) fn liveness_epoch(&self) -> u64 {
        self.state
            .lock()
            .recover_poison("ResponseRouter::liveness_epoch")
            .liveness_epoch
    }

    pub(crate) fn is_accepting(&self) -> bool {
        self.state
            .lock()
            .recover_poison("ResponseRouter::is_accepting")
            .accepting
    }

    /// Completes once this router stops accepting requests. Register the
    /// notification before checking the flag so a concurrent `fail_all` cannot
    /// be lost between those operations.
    pub(crate) async fn wait_until_terminal(&self) {
        loop {
            let notified = self.terminal.notified();
            if !self.is_accepting() {
                return;
            }
            notified.await;
        }
    }

    /// Look up every in-flight downstream request ID for an upstream request
    /// ID, in registration order (empty when none).
    ///
    /// Used by `$/cancelRequest` forwarding to translate the client's request ID
    /// to the language server's. Does NOT remove the entries — a cancelled
    /// request must still receive its response.
    #[cfg(test)]
    pub(crate) fn lookup_downstream_ids(&self, upstream_id: &UpstreamId) -> Vec<RequestId> {
        let state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::lookup_downstream_ids");
        state
            .upstream_to_downstream
            .get(upstream_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Mark every queued request for `upstream_id` so the writer skips it, and
    /// return only IDs whose write already started or completed and therefore
    /// still require a downstream `$/cancelRequest` notification.
    pub(crate) fn prepare_cancel_by_upstream(
        &self,
        upstream_id: &UpstreamId,
    ) -> (bool, Vec<RequestId>) {
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::prepare_cancel_by_upstream");
        let Some(ids) = state.upstream_to_downstream.get(upstream_id).cloned() else {
            return (false, Vec::new());
        };
        let mut sent = Vec::new();
        for id in ids {
            let Some(pending) = state.pending.get_mut(&id) else {
                continue;
            };
            match pending.delivery {
                RequestDelivery::Queued => {
                    pending.delivery = RequestDelivery::CancelledQueued;
                }
                RequestDelivery::Writing | RequestDelivery::Sent => sent.push(id),
                RequestDelivery::CancelledQueued
                | RequestDelivery::CancelledWriting
                | RequestDelivery::CancelledSent => {}
            }
        }
        (true, sent)
    }

    /// Atomically claim a tracked request immediately before the writer starts
    /// its bytes. Returns `false` for a request cancelled or removed while it
    /// was queued, so no orphan request reaches the downstream server.
    pub(crate) fn claim_for_write(&self, id: RequestId) -> bool {
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::claim_for_write");
        let Some(pending) = state.pending.get_mut(&id) else {
            state.commands.remove(&id);
            return false;
        };
        match pending.delivery {
            RequestDelivery::Queued => {
                pending.delivery = RequestDelivery::Writing;
                pending.write_claimed_at = Some(tokio::time::Instant::now());
                return true;
            }
            RequestDelivery::Writing
            | RequestDelivery::Sent
            | RequestDelivery::CancelledWriting
            | RequestDelivery::CancelledSent => {
                return false;
            }
            RequestDelivery::CancelledQueued => {}
        }

        let pending = state.pending.remove(&id);
        state.commands.remove(&id);
        Self::remove_cancel_mapping_inner(&mut state, id);
        drop(state);
        if let Some(pending) = pending {
            let _ = pending.response_tx.send(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id.as_i64(),
                "error": {
                    "code": -32800,
                    "message": "bridge: request cancelled before downstream write"
                }
            }));
        }
        false
    }

    /// Record successful completion of the writer-side request write.
    ///
    /// A cancelled entry that nothing watches was kept only as evidence of a
    /// stalled writer; once its write completes that evidence is moot and
    /// its waiter is long gone, so it is retired here and the target's late
    /// answer is dropped as unknown. A watched entry (a peer request) moves
    /// to `CancelledSent` so its cleanup can absorb the answer or expire it.
    pub(crate) fn mark_sent(&self, id: RequestId) {
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::mark_sent");
        let Some(pending) = state.pending.get_mut(&id) else {
            return;
        };
        match pending.delivery {
            RequestDelivery::Writing => pending.delivery = RequestDelivery::Sent,
            RequestDelivery::CancelledWriting
                if pending
                    .settled_tx
                    .as_ref()
                    .is_some_and(|watcher| !watcher.is_closed()) =>
            {
                pending.delivery = RequestDelivery::CancelledSent;
            }
            RequestDelivery::CancelledWriting => {
                state.pending.remove(&id);
                state.failures.remove(&id);
                Self::remove_cancel_mapping_inner(&mut state, id);
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn is_sent(&self, id: RequestId) -> bool {
        self.state
            .lock()
            .recover_poison("ResponseRouter::is_sent")
            .pending
            .get(&id)
            .is_some_and(|pending| pending.delivery == RequestDelivery::Sent)
    }

    /// Route a response to its pending request, also cleaning up both cancel-map
    /// directions for this ID in O(1).
    pub(crate) fn route(&self, response: serde_json::Value) -> RouteResult {
        let id = match RequestId::from_json(&response) {
            Some(id) => id,
            None => return RouteResult::NotFound, // Not a response (notification), skip
        };

        let mut state = self.state.lock().recover_poison("ResponseRouter::route");
        let pending = state.pending.remove(&id);
        state.commands.remove(&id);

        // Clean up bidirectional cancel map entries in O(1)
        Self::remove_cancel_mapping_inner(&mut state, id);

        match pending {
            Some(pending) => {
                if pending.response_tx.send(response).is_ok() {
                    RouteResult::Delivered
                } else {
                    RouteResult::ReceiverDropped
                }
            }
            None => RouteResult::NotFound,
        }
    }

    /// Remove both cancel-map directions for a downstream request ID.
    ///
    /// Only this downstream id leaves the upstream's list — completing one
    /// request must not orphan the cancel mappings of its still-in-flight
    /// siblings sharing the same upstream id. Caller must hold the lock.
    fn remove_cancel_mapping_inner(state: &mut ResponseRouterState, downstream_id: RequestId) {
        if let Some(upstream_id) = state.downstream_to_upstream.remove(&downstream_id)
            && let Some(ids) = state.upstream_to_downstream.get_mut(&upstream_id)
        {
            ids.retain(|id| *id != downstream_id);
            if ids.is_empty() {
                state.upstream_to_downstream.remove(&upstream_id);
            }
        }
    }

    /// Get the number of pending requests.
    ///
    /// Used for liveness timeout management (ls-bridge-async-connection):
    /// - Timer starts when pending transitions 0 -> 1
    /// - Timer stops when pending transitions to 0
    #[cfg(test)]
    pub(crate) fn pending_count(&self) -> usize {
        let state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::pending_count");
        state.pending.len()
    }

    #[cfg(test)]
    pub(crate) fn pending_ids(&self) -> Vec<RequestId> {
        self.state
            .lock()
            .recover_poison("ResponseRouter::pending_ids")
            .pending
            .keys()
            .copied()
            .collect()
    }

    /// Requests that can still make downstream progress. Cancelled queued
    /// entries remain only until the FIFO writer discards them.
    pub(crate) fn awaiting_downstream_count(&self) -> usize {
        let state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::awaiting_downstream_count");
        state
            .pending
            .values()
            .filter(|pending| pending.delivery != RequestDelivery::CancelledQueued)
            .count()
    }

    /// Remove a pending request without sending a response.
    ///
    /// Used for cleanup when a request fails before being sent to the downstream server.
    /// Also cleans up the bidirectional cancel map entries in O(1).
    ///
    /// Returns `true` if the request was removed, `false` if it wasn't pending.
    pub(crate) fn remove(&self, id: RequestId) -> bool {
        let mut state = self.state.lock().recover_poison("ResponseRouter::remove");
        let removed = state.pending.remove(&id);
        state.failures.remove(&id);

        if let Some(pending) = &removed {
            Self::remove_cancel_mapping_inner(&mut state, id);
            // The writer skips a queued request that is not pending any more. One
            // that it has begun to write can be running although nobody waits.
            if matches!(
                pending.delivery,
                RequestDelivery::Queued | RequestDelivery::CancelledQueued
            ) {
                state.commands.remove(&id);
            }
        }

        removed.is_some()
    }

    /// Retire a request whose waiter gave up at its deadline; returns whether
    /// the entry was removed.
    ///
    /// An entry the writer is still writing is kept as cancelled instead:
    /// removing it would hide a stalled frame from the liveness timer, which
    /// counts only pending entries, and a target that stopped reading stdin
    /// would then look idle while every later frame queued behind it timed
    /// out alone. Kept, the frame's late completion still moves it to
    /// `CancelledSent`, so the target's eventual answer is absorbed.
    pub(crate) fn retire_on_timeout(&self, id: RequestId) -> bool {
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::retire_on_timeout");
        match state.pending.get_mut(&id) {
            None => false,
            Some(pending) if pending.delivery == RequestDelivery::Writing => {
                pending.delivery = RequestDelivery::CancelledWriting;
                false
            }
            Some(_) => {
                state.pending.remove(&id);
                state.failures.remove(&id);
                Self::remove_cancel_mapping_inner(&mut state, id);
                true
            }
        }
    }

    /// Mark a peer request cancelled and report whether its downstream write
    /// had started, which requires an exact `$/cancelRequest`.
    ///
    /// A request still queued is dropped here. One whose write started stays
    /// pending as cancelled until the target answers or the cleanup task
    /// expires it, so its response (or its wedged write) is still observed.
    /// `None` means the entry had already settled.
    pub(crate) fn cancel_peer(&self, id: RequestId) -> Option<bool> {
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::cancel_peer");
        let pending = state.pending.get_mut(&id)?;
        match pending.delivery {
            RequestDelivery::Queued => {
                state.pending.remove(&id);
                state.failures.remove(&id);
                Self::remove_cancel_mapping_inner(&mut state, id);
                Some(false)
            }
            RequestDelivery::Writing => {
                pending.delivery = RequestDelivery::CancelledWriting;
                Some(true)
            }
            RequestDelivery::Sent => {
                pending.delivery = RequestDelivery::CancelledSent;
                Some(true)
            }
            // Peer requests carry no upstream id, so the writer-discard state
            // is unreachable here; treating it like an already cancelled
            // entry keeps the match exhaustive without inventing a path.
            RequestDelivery::CancelledQueued
            | RequestDelivery::CancelledWriting
            | RequestDelivery::CancelledSent => Some(false),
        }
    }

    /// Expire one cancelled peer request whose cleanup timer fired.
    ///
    /// Only a write still incomplete a full `write_budget` after the writer
    /// claimed it counts as wedged: the request deadline this timer was armed
    /// with also covers time spent queued behind earlier frames, so a frame
    /// claimed late is given a fresh budget instead of faulting a healthy
    /// connection. On a wedged write, admission is closed and every pending
    /// entry is drained under one lock, so no waiter is lost and no new
    /// request slips in; the drained waiters are failed after the lock is
    /// released. A write that finishes in the same instant as the check is
    /// still treated as wedged: a frame that took a full budget has already
    /// earned that verdict, whether it stalled or merely crawled.
    pub(crate) fn expire_peer_cancel(
        &self,
        id: RequestId,
        write_budget: std::time::Duration,
    ) -> PeerCancelExpiry {
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::expire_peer_cancel");
        match state
            .pending
            .get(&id)
            .map(|pending| (pending.delivery, pending.write_claimed_at))
        {
            // A writing entry always carries its claim instant: only
            // `claim_for_write` produces `Writing`, and it records the instant.
            Some((RequestDelivery::CancelledWriting, Some(claimed_at))) => {
                let until = claimed_at + write_budget;
                if until > tokio::time::Instant::now() {
                    return PeerCancelExpiry::WriteInProgress { until };
                }
            }
            Some((RequestDelivery::CancelledSent, _)) => {
                state.pending.remove(&id);
                state.failures.remove(&id);
                Self::remove_cancel_mapping_inner(&mut state, id);
                return PeerCancelExpiry::Settled;
            }
            _ => return PeerCancelExpiry::Settled,
        }

        state.accepting = false;
        let entries = state.pending.drain().collect::<Vec<_>>();
        for (request_id, pending) in &entries {
            if pending.track_failure {
                let failure = if *request_id == id {
                    BridgeFailure::RequestTimeout
                } else {
                    BridgeFailure::ConnectionLost
                };
                state.failures.insert(*request_id, failure);
            }
        }
        state.upstream_to_downstream.clear();
        state.downstream_to_upstream.clear();
        drop(state);
        self.terminal.notify_waiters();
        for (request_id, pending) in entries {
            let (code, message) = if pending.delivery == RequestDelivery::CancelledQueued {
                (-32800, "bridge: request cancelled before downstream write")
            } else if request_id == id {
                (-32603, "bridge: cancelled peer write timed out")
            } else {
                (-32603, "bridge: connection failed after peer write timeout")
            };
            let response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request_id.as_i64(),
                "error": {
                    "code": code,
                    "message": message
                }
            });
            if pending.response_tx.send(response).is_err() {
                self.take_failure(request_id);
            }
        }
        PeerCancelExpiry::Wedged
    }

    pub(crate) fn take_failure(&self, id: RequestId) -> Option<BridgeFailure> {
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::take_failure");
        state.failures.remove(&id)
    }

    /// Fail a single pending request with an error response.
    ///
    /// Called when a write fails or the connection is closing (ls-bridge-message-ordering). Uses
    /// `REQUEST_FAILED` (-32803) for queue/write errors, distinct from the
    /// `INTERNAL_ERROR` (-32603) `fail_all()` uses for connection failures.
    ///
    /// Idempotent: subsequent calls for the same ID return `false`. This is critical
    /// for avoiding double-cleanup races between sender and writer task cleanup
    /// (ls-bridge-message-ordering Appendix A).
    ///
    /// The note of a command ([`Self::record_command`]) stays: a write that failed
    /// halfway may have reached the server. The connection is ending, and the next
    /// one has a router of its own.
    pub(crate) fn fail_request(&self, id: RequestId, reason: &str) -> bool {
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::fail_request");

        let pending = state.pending.remove(&id);
        if pending
            .as_ref()
            .is_some_and(|pending| pending.track_failure)
        {
            state.failures.insert(id, BridgeFailure::ConnectionLost);
        }

        // Clean up bidirectional cancel map entries in O(1)
        Self::remove_cancel_mapping_inner(&mut state, id);

        // Release lock before sending to avoid holding it during channel operations
        drop(state);

        match pending {
            Some(pending) => {
                let error_response = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id.as_i64(),
                    "error": {
                        "code": -32803, // REQUEST_FAILED per LSP spec
                        "message": format!("bridge: {}", reason)
                    }
                });
                if pending.response_tx.send(error_response).is_err() {
                    self.take_failure(id);
                }
                true
            }
            None => false,
        }
    }

    /// Fail every pending request with an internal-error response (called on
    /// reader panic, liveness timeout, …) so each waiter sees a response per
    /// LSP guarantee, and clear both cancel-map directions.
    ///
    /// `LanguageServerPool.upstream_request_registry` is intentionally not
    /// touched here — the router can't see the pool, and stale entries are
    /// harmless because `forward_cancel_by_upstream_id` gates on connection
    /// state and entries get overwritten when the next upstream ID reuses them.
    pub(crate) fn fail_all(&self, error_message: &str) {
        let mut state = self.state.lock().recover_poison("ResponseRouter::fail_all");
        state.accepting = false;
        let entries: Vec<_> = state.pending.drain().collect();
        for (id, pending) in &entries {
            if pending.track_failure {
                state.failures.insert(*id, BridgeFailure::ConnectionLost);
            }
        }

        // Clear both cancel map directions
        state.upstream_to_downstream.clear();
        state.downstream_to_upstream.clear();

        // Release lock before sending to avoid holding it during channel operations
        drop(state);
        self.terminal.notify_waiters();

        for (id, pending) in entries {
            let (code, message) = if pending.delivery == RequestDelivery::CancelledQueued {
                (-32800, "bridge: request cancelled before downstream write")
            } else {
                (-32603, error_message)
            };
            let error_response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id.as_i64(),
                "error": {
                    "code": code,
                    "message": message
                }
            });
            if pending.response_tx.send(error_response).is_err() {
                self.take_failure(id);
            }
        }
    }

    /// Atomically fail the connection only when at least one request still
    /// expects downstream progress. A queued request already marked cancelled
    /// is waiting only for the FIFO writer to discard it, so it must not make a
    /// healthy idle server fail its liveness check.
    pub(crate) fn fail_all_if_awaiting_downstream(
        &self,
        expected_epoch: u64,
        error_message: &str,
        publish_failure: impl FnOnce(),
    ) -> LivenessExpiry {
        let mut state = self
            .state
            .lock()
            .recover_poison("ResponseRouter::fail_all_if_awaiting_downstream");
        if state.liveness_epoch != expected_epoch {
            return LivenessExpiry::Stale {
                current_epoch: state.liveness_epoch,
            };
        }
        let awaiting = state
            .pending
            .values()
            .filter(|pending| pending.delivery != RequestDelivery::CancelledQueued)
            .count();
        if awaiting == 0 {
            return LivenessExpiry::Idle;
        }
        // Close admission under the same lock as the epoch check and drain.
        // Publish the connection failure before waking any drained waiter.
        state.accepting = false;
        let entries: Vec<_> = state.pending.drain().collect();
        for (id, pending) in &entries {
            if pending.track_failure {
                state.failures.insert(*id, BridgeFailure::ConnectionLost);
            }
        }
        state.upstream_to_downstream.clear();
        state.downstream_to_upstream.clear();
        drop(state);
        publish_failure();
        self.terminal.notify_waiters();

        for (id, pending) in entries {
            let (code, message) = if pending.delivery == RequestDelivery::CancelledQueued {
                (-32800, "bridge: request cancelled before downstream write")
            } else {
                (-32603, error_message)
            };
            let error_response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id.as_i64(),
                "error": {
                    "code": code,
                    "message": message
                }
            });
            if pending.response_tx.send(error_response).is_err() {
                self.take_failure(id);
            }
        }
        LivenessExpiry::Failed {
            pending_count: awaiting,
        }
    }
}

/// RAII guard that removes a pending ResponseRouter entry on drop.
///
/// When an async task is aborted (e.g., via `JoinSet::abort_all()`), the
/// future is dropped at its next `.await` point. Without this guard, the
/// ResponseRouter entry for the in-flight request would remain until the
/// downstream server responds (oneshot send fails silently) or the
/// connection drops (`fail_all()`).
///
/// The guard is disarmed after `wait_for_response` completes, because at
/// that point the router has already consumed or cleaned up the entry.
pub(crate) struct RouterCleanupGuard {
    router: Arc<ResponseRouter>,
    /// When `Some`, Drop will remove the router entry for this ID.
    /// Cleared by `disarm()` after wait_for_response completes.
    request_id: Option<RequestId>,
}

impl RouterCleanupGuard {
    pub(crate) fn new(router: Arc<ResponseRouter>, request_id: RequestId) -> Self {
        Self {
            router,
            request_id: Some(request_id),
        }
    }

    /// Prevent the guard from cleaning up on drop.
    ///
    /// Call this after `wait_for_response` completes, because at that point
    /// the router has already consumed or cleaned up the entry.
    pub(crate) fn disarm(&mut self) {
        self.request_id.take();
    }
}

impl Drop for RouterCleanupGuard {
    fn drop(&mut self) {
        if let Some(id) = self.request_id {
            self.router.remove(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A command can work on with the text it started from until its answer is
    /// here, however long that takes. Its waiter gives up earlier.
    #[test]
    fn an_edit_is_no_newer_than_the_commands_that_still_run() {
        let texts = Arc::new(AtomicU64::new(3));
        let router = ResponseRouter::with_text_sequence(Arc::clone(&texts));
        let (first, second) = (RequestId::new(1), RequestId::new(2));
        let _first_rx = router.register(first);
        router.record_command(first);
        assert!(router.claim_for_write(first));
        router.mark_sent(first);
        texts.store(5, Ordering::SeqCst);
        let _second_rx = router.register(second);
        router.record_command(second);
        assert!(router.claim_for_write(second));
        texts.store(6, Ordering::SeqCst);
        assert_eq!(router.edit_text_sequence(), 3);

        assert!(router.retire_on_timeout(first));
        assert_eq!(router.edit_text_sequence(), 3, "it is still running");

        let answer = |id: i64| json!({ "jsonrpc": "2.0", "id": id, "result": null });
        assert_eq!(router.route(answer(1)), RouteResult::NotFound);
        assert_eq!(router.edit_text_sequence(), 5);
        assert_eq!(router.route(answer(2)), RouteResult::Delivered);
        assert_eq!(router.edit_text_sequence(), 6);
    }

    /// No answer will come for a command that the writer does not get or drops.
    #[test]
    fn a_command_that_never_reached_the_server_does_not_count() {
        let texts = Arc::new(AtomicU64::new(3));
        let router = ResponseRouter::with_text_sequence(Arc::clone(&texts));
        let (removed, cancelled) = (RequestId::new(1), RequestId::new(2));
        let _removed_rx = router.register(removed);
        router.record_command(removed);
        router.remove(removed);
        assert_eq!(router.unanswered_commands(), 0);
        let (timed_out, running) = (RequestId::new(3), RequestId::new(4));
        let _timed_out_rx = router.register(timed_out);
        router.record_command(timed_out);
        router.retire_on_timeout(timed_out);
        assert!(!router.claim_for_write(timed_out));
        assert_eq!(router.unanswered_commands(), 0);
        let _cancelled_rx = router.register_with_upstream(cancelled, Some(UpstreamId::Number(7)));
        router.record_command(cancelled);
        router.prepare_cancel_by_upstream(&UpstreamId::Number(7));
        texts.store(4, Ordering::SeqCst);

        assert_eq!(router.edit_text_sequence(), 3);
        assert!(!router.claim_for_write(cancelled));
        assert_eq!(router.edit_text_sequence(), 4);

        let _running_rx = router.register(running);
        router.record_command(running);
        assert!(router.claim_for_write(running));
        router.remove(running);
        assert_eq!(router.unanswered_commands(), 1, "it did reach the server");
    }

    #[test]
    fn new_router_has_no_pending_requests() {
        let router = ResponseRouter::new();
        assert_eq!(router.pending_count(), 0);
        assert_eq!(router.awaiting_downstream_count(), 0);
    }

    #[test]
    fn register_returns_receiver_and_increments_pending() {
        let router = ResponseRouter::new();
        let id = RequestId::new(1);

        let rx = router.register(id);
        assert!(rx.is_some(), "register should return Some(receiver)");
        assert_eq!(router.pending_count(), 1);
    }

    #[test]
    fn register_duplicate_id_returns_none() {
        let router = ResponseRouter::new();
        let id = RequestId::new(1);

        let rx1 = router.register(id);
        assert!(rx1.is_some());

        let rx2 = router.register(id);
        assert!(rx2.is_none(), "duplicate ID should return None");
        assert_eq!(router.pending_count(), 1, "count should not increase");
    }

    #[test]
    fn cancel_peer_notifies_only_after_downstream_write_starts() {
        let router = ResponseRouter::new();
        let queued = RequestId::new(1);
        let writing = RequestId::new(2);
        let _queued_rx = router.register(queued).unwrap();
        let _writing_rx = router.register(writing).unwrap();
        assert!(router.claim_for_write(writing));

        assert_eq!(router.cancel_peer(queued), Some(false));
        assert_eq!(router.cancel_peer(writing), Some(true));
        assert_eq!(router.pending_count(), 1);
        assert_eq!(router.awaiting_downstream_count(), 1);
    }

    #[tokio::test]
    async fn route_delivers_response_to_waiter() {
        let router = ResponseRouter::new();
        let id = RequestId::new(42);

        let rx = router.register(id).expect("register should succeed");

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": { "contents": "Hello" }
        });

        let result = router.route(response.clone());
        assert_eq!(
            result,
            RouteResult::Delivered,
            "route should return Delivered"
        );

        let received = rx.await.expect("receiver should get response");
        assert_eq!(received["id"], 42);
        assert_eq!(received["result"]["contents"], "Hello");
    }

    #[test]
    fn route_returns_not_found_for_unknown_id() {
        let router = ResponseRouter::new();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 999,
            "result": null
        });

        let result = router.route(response);
        assert_eq!(
            result,
            RouteResult::NotFound,
            "route should return NotFound for unknown ID"
        );
    }

    #[test]
    fn route_returns_not_found_for_notification() {
        let router = ResponseRouter::new();
        let id = RequestId::new(1);
        let _rx = router.register(id);

        // Notification has no "id" field
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "$/progress",
            "params": {}
        });

        let result = router.route(notification);
        assert_eq!(
            result,
            RouteResult::NotFound,
            "route should return NotFound for notifications"
        );
        assert_eq!(router.pending_count(), 1, "pending request should remain");
    }

    #[tokio::test]
    async fn fail_all_sends_error_to_all_waiters() {
        let router = ResponseRouter::new();

        let rx1 = router.register(RequestId::new(1)).unwrap();
        let rx2 = router.register(RequestId::new(2)).unwrap();
        let cancelled_upstream = UpstreamId::Number(3);
        let rx3 = router
            .register_with_upstream(RequestId::new(3), Some(cancelled_upstream.clone()))
            .unwrap();
        router.prepare_cancel_by_upstream(&cancelled_upstream);

        router.fail_all("connection lost");

        assert_eq!(router.pending_count(), 0, "all pending should be cleared");

        let response1 = rx1.await.expect("should receive error response");
        assert_eq!(response1["error"]["code"], -32603);
        assert_eq!(response1["error"]["message"], "connection lost");
        assert_eq!(response1["id"], 1);

        let response2 = rx2.await.expect("should receive error response");
        assert_eq!(response2["error"]["code"], -32603);
        assert_eq!(response2["id"], 2);

        let response3 = rx3.await.expect("cancelled waiter should receive response");
        assert_eq!(response3["error"]["code"], -32800);
    }

    #[tokio::test]
    async fn route_after_receiver_dropped_returns_receiver_dropped() {
        let router = ResponseRouter::new();
        let id = RequestId::new(1);

        let rx = router.register(id).unwrap();
        drop(rx); // Simulate requester giving up

        let response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": null
        });

        let result = router.route(response);
        assert_eq!(
            result,
            RouteResult::ReceiverDropped,
            "route should return ReceiverDropped when receiver dropped"
        );
        assert_eq!(router.pending_count(), 0, "pending should be cleared");
    }

    #[test]
    fn remove_clears_pending_request() {
        let router = ResponseRouter::new();
        let id = RequestId::new(1);

        let _rx = router.register(id).unwrap();
        assert_eq!(router.pending_count(), 1);

        let removed = router.remove(id);
        assert!(removed, "remove should return true for pending request");
        assert_eq!(router.pending_count(), 0, "pending should be cleared");
    }

    #[test]
    fn remove_returns_false_for_unknown_id() {
        let router = ResponseRouter::new();
        let id = RequestId::new(999);

        let removed = router.remove(id);
        assert!(!removed, "remove should return false for unknown ID");
    }

    // ========================================
    // CancelMap tests (ls-bridge-message-ordering Cancel Forwarding)
    // ========================================

    #[tokio::test]
    async fn cancelled_queued_request_is_not_claimed_for_write() {
        let router = ResponseRouter::new();
        let downstream_id = RequestId::new(42);
        let upstream_id = UpstreamId::Number(100);
        let response = router
            .register_with_upstream(downstream_id, Some(upstream_id.clone()))
            .expect("request registration should succeed");

        let (known, sent_ids) = router.prepare_cancel_by_upstream(&upstream_id);

        assert!(known);
        assert!(
            sent_ids.is_empty(),
            "a request still in the writer queue needs no downstream cancel"
        );
        assert!(
            !router.claim_for_write(downstream_id),
            "the writer must skip a request cancelled before dequeue"
        );
        let cancelled = response.await.expect("queued cancellation should answer");
        assert_eq!(cancelled["error"]["code"], -32800);
    }

    #[test]
    fn cancelled_queued_entry_does_not_hide_new_downstream_work() {
        let router = ResponseRouter::new();
        let cancelled_id = RequestId::new(1);
        let upstream_id = UpstreamId::Number(10);
        let _cancelled_rx = router
            .register_with_upstream(cancelled_id, Some(upstream_id.clone()))
            .unwrap();
        router.prepare_cancel_by_upstream(&upstream_id);

        assert_eq!(router.pending_count(), 1);
        assert_eq!(router.awaiting_downstream_count(), 0);
        let (_live_rx, liveness_epoch) = router
            .register_with_upstream_liveness(RequestId::new(2), None)
            .unwrap();
        assert_eq!(liveness_epoch, Some(2));
        assert_eq!(router.pending_count(), 2);
        assert_eq!(router.awaiting_downstream_count(), 1);
    }

    #[test]
    fn stale_liveness_epoch_cannot_fail_new_requests() {
        let router = ResponseRouter::new();
        let old_upstream = UpstreamId::Number(10);
        let (_old_rx, old_epoch) = router
            .register_with_upstream_liveness(RequestId::new(1), Some(old_upstream.clone()))
            .unwrap();
        router.prepare_cancel_by_upstream(&old_upstream);
        let (_new_rx, new_epoch) = router
            .register_with_upstream_liveness(RequestId::new(2), None)
            .unwrap();

        assert!(matches!(
            router.fail_all_if_awaiting_downstream(old_epoch.unwrap(), "expired", || {}),
            LivenessExpiry::Stale { current_epoch } if Some(current_epoch) == new_epoch
        ));
        assert_eq!(router.awaiting_downstream_count(), 1);
    }

    #[test]
    fn genuine_liveness_expiry_closes_admission_before_waking_waiters() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let router = ResponseRouter::new();
        let (mut rx, epoch) = router
            .register_with_upstream_liveness(RequestId::new(1), None)
            .unwrap();
        let cancelled_upstream = UpstreamId::Number(2);
        let mut cancelled_rx = router
            .register_with_upstream(RequestId::new(2), Some(cancelled_upstream.clone()))
            .unwrap();
        router.prepare_cancel_by_upstream(&cancelled_upstream);
        let published = AtomicBool::new(false);
        assert!(matches!(
            router.fail_all_if_awaiting_downstream(epoch.unwrap(), "expired", || {
                published.store(true, Ordering::Release);
            }),
            LivenessExpiry::Failed { pending_count: 1 }
        ));

        assert!(published.load(Ordering::Acquire));
        assert!(
            rx.try_recv().is_ok(),
            "waiter should be woken after publish"
        );
        let cancelled = cancelled_rx.try_recv().unwrap();
        assert_eq!(cancelled["error"]["code"], -32800);
        assert!(
            router.register(RequestId::new(2)).is_none(),
            "a terminal router must reject new requests"
        );
    }

    /// A frame the writer is still writing when its waiter times out must
    /// stay pending: it is the only evidence of a stalled writer the liveness
    /// timer can see. Once the write completes that evidence is moot, and an
    /// unwatched entry must not linger waiting for an answer nobody wants.
    #[tokio::test]
    async fn timed_out_write_in_progress_stays_visible_until_it_completes() {
        let router = ResponseRouter::new();
        let writing = RequestId::new(1);
        let queued = RequestId::new(2);
        let _writing_rx = router.register(writing).unwrap();
        let _queued_rx = router.register(queued).unwrap();
        assert!(router.claim_for_write(writing));

        assert!(
            !router.retire_on_timeout(writing),
            "a frame being written is kept"
        );
        assert!(
            router.retire_on_timeout(queued),
            "a frame never claimed is dropped"
        );
        assert_eq!(router.awaiting_downstream_count(), 1);

        router.mark_sent(writing);
        assert_eq!(
            router.pending_count(),
            0,
            "completion retires the unwatched entry"
        );
        assert_eq!(
            router.route(serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": null })),
            RouteResult::NotFound
        );
    }

    #[test]
    fn a_cancelled_write_whose_watcher_is_gone_is_retired_on_completion() {
        let router = ResponseRouter::new();
        let peer_id = RequestId::new(1);
        let (_rx, _epoch, watcher) = router.register_peer(peer_id).unwrap();
        drop(watcher);
        assert!(router.claim_for_write(peer_id));
        router.retire_on_timeout(peer_id);
        assert_eq!(router.pending_count(), 1, "evidence of a stalled write");
        router.mark_sent(peer_id);
        assert_eq!(router.pending_count(), 0);
    }

    /// A watched (peer) entry keeps the cancelled-sent state on completion so
    /// its cleanup task can absorb the answer or expire it.
    #[tokio::test]
    async fn watched_cancelled_write_stays_pending_after_completion() {
        let router = ResponseRouter::new();
        let peer_id = RequestId::new(1);
        let (rx, _epoch, mut settled_rx) = router.register_peer(peer_id).unwrap();
        assert!(router.claim_for_write(peer_id));
        assert_eq!(router.cancel_peer(peer_id), Some(true));
        drop(rx);

        router.mark_sent(peer_id);
        assert_eq!(router.pending_count(), 1);
        assert!(
            matches!(
                settled_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ),
            "not yet settled"
        );
        assert_eq!(
            router.route(serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": null })),
            RouteResult::ReceiverDropped
        );
        assert_eq!(router.pending_count(), 0);
    }

    #[test]
    fn registration_names_why_it_was_refused() {
        let router = ResponseRouter::new();
        let _rx = router.register_peer(RequestId::new(1)).unwrap();
        assert_eq!(
            router.register_peer(RequestId::new(1)).err(),
            Some(RegisterError::DuplicateId)
        );

        router.fail_all("gone");
        assert_eq!(
            router.register_peer(RequestId::new(2)).err(),
            Some(RegisterError::Closed)
        );
    }

    #[test]
    fn connection_liveness_expiry_is_not_a_peer_request_deadline() {
        let router = ResponseRouter::new();
        let (_older_rx, epoch) = router
            .register_with_upstream_liveness(RequestId::new(1), None)
            .unwrap();
        let (_peer_rx, peer_epoch, _settled_rx) = router.register_peer(RequestId::new(2)).unwrap();
        assert_eq!(
            peer_epoch, None,
            "the older request owns the liveness timer"
        );

        assert!(matches!(
            router.fail_all_if_awaiting_downstream(epoch.unwrap(), "expired", || {}),
            LivenessExpiry::Failed { pending_count: 2 }
        ));
        assert_eq!(
            router.take_failure(RequestId::new(2)),
            Some(BridgeFailure::ConnectionLost),
            "a later peer request is a victim of connection-wide liveness failure"
        );
    }

    /// The budget the peer cleanup passes in production, so these tests model
    /// the real cap rather than a number that drifts from it.
    const WRITE_BUDGET: std::time::Duration = crate::lsp::bridge::pool::REQUEST_TIMEOUT;

    #[tokio::test(start_paused = true)]
    async fn peer_write_expiry_distinguishes_connection_failure_victims() {
        let router = ResponseRouter::new();
        let peer_id = RequestId::new(1);
        let (peer_rx, _epoch, _settled_rx) = router.register_peer(peer_id).unwrap();
        assert!(router.claim_for_write(peer_id));
        assert_eq!(router.cancel_peer(peer_id), Some(true));
        let victim_id = RequestId::new(2);
        let victim_rx = router.register(victim_id).unwrap();

        tokio::time::advance(WRITE_BUDGET).await;
        assert_eq!(
            router.expire_peer_cancel(peer_id, WRITE_BUDGET),
            PeerCancelExpiry::Wedged
        );
        assert!(!router.is_accepting());
        let peer_error = peer_rx.await.unwrap();
        let victim_error = victim_rx.await.unwrap();
        assert_eq!(
            peer_error["error"]["message"],
            "bridge: cancelled peer write timed out"
        );
        assert_eq!(
            victim_error["error"]["message"],
            "bridge: connection failed after peer write timeout"
        );
    }

    /// A cancelled request whose write completed is merely awaiting an answer
    /// the caller no longer wants; expiring it retires the entry and must
    /// leave the connection and its other requests untouched.
    #[tokio::test(start_paused = true)]
    async fn expiring_a_sent_peer_cancel_keeps_the_connection() {
        let router = ResponseRouter::new();
        let peer_id = RequestId::new(1);
        let (_peer_rx, _epoch, settled_rx) = router.register_peer(peer_id).unwrap();
        let mut bystander_rx = router.register(RequestId::new(2)).unwrap();
        assert!(router.claim_for_write(peer_id));
        router.mark_sent(peer_id);
        assert_eq!(router.cancel_peer(peer_id), Some(true));
        tokio::time::advance(WRITE_BUDGET).await;

        assert_eq!(
            router.expire_peer_cancel(peer_id, WRITE_BUDGET),
            PeerCancelExpiry::Settled
        );
        assert!(router.is_accepting());
        assert_eq!(
            router.pending_count(),
            1,
            "only the cancelled entry is retired"
        );
        assert!(
            settled_rx.await.is_err(),
            "retiring the entry settles its cleanup"
        );
        assert!(bystander_rx.try_recv().is_err(), "no bystander was failed");
    }

    /// A frame can wait in the FIFO for most of its request deadline; the
    /// wedge verdict must count from the writer's claim, or a healthy
    /// connection that merely dequeued the frame late is killed.
    #[tokio::test(start_paused = true)]
    async fn cancelled_peer_write_gets_a_full_budget_from_its_claim() {
        let router = ResponseRouter::new();
        let peer_id = RequestId::new(1);
        let (_peer_rx, _epoch, _settled_rx) = router.register_peer(peer_id).unwrap();
        let _victim_rx = router.register(RequestId::new(2)).unwrap();
        tokio::time::advance(WRITE_BUDGET - std::time::Duration::from_millis(100)).await;
        assert!(router.claim_for_write(peer_id));
        let claimed_at = tokio::time::Instant::now();
        assert_eq!(router.cancel_peer(peer_id), Some(true));

        tokio::time::advance(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            router.expire_peer_cancel(peer_id, WRITE_BUDGET),
            PeerCancelExpiry::WriteInProgress {
                until: claimed_at + WRITE_BUDGET
            }
        );
        assert!(
            router.is_accepting(),
            "a young write is not a wedge verdict"
        );
        assert_eq!(router.pending_count(), 2);

        tokio::time::advance(WRITE_BUDGET).await;
        assert_eq!(
            router.expire_peer_cancel(peer_id, WRITE_BUDGET),
            PeerCancelExpiry::Wedged
        );
        assert_eq!(router.pending_count(), 0);
    }

    /// Test that register_with_upstream stores upstream->downstream mapping.
    ///
    /// When registering a request with an upstream ID, the router should store
    /// the mapping so we can later look up the downstream ID for cancel forwarding.
    #[test]
    fn register_with_upstream_stores_mapping() {
        let router = ResponseRouter::new();
        let downstream_id = RequestId::new(42);
        let upstream_id = UpstreamId::Number(100);

        let rx = router.register_with_upstream(downstream_id, Some(upstream_id.clone()));
        assert!(rx.is_some(), "register_with_upstream should succeed");
        assert_eq!(router.pending_count(), 1);

        // Should be able to look up downstream ID by upstream ID
        let looked_up = router.lookup_downstream_ids(&upstream_id);
        assert_eq!(
            looked_up,
            vec![downstream_id],
            "lookup should return downstream ID for upstream ID"
        );
    }

    /// One upstream id with several concurrent downstream requests (parallel
    /// injection regions of one client request on the same connection): the
    /// cancel map must track ALL of them, in registration order. The old
    /// single-value map let the latest registration overwrite earlier ones,
    /// so a timeout-driven cancel could target the wrong downstream request
    /// (PR #347 review).
    #[test]
    fn cancel_map_tracks_multiple_downstream_ids_per_upstream() {
        let router = ResponseRouter::new();
        let upstream_id = UpstreamId::Number(100);

        let _rx1 = router
            .register_with_upstream(RequestId::new(1), Some(upstream_id.clone()))
            .expect("first registration should succeed");
        let _rx2 = router
            .register_with_upstream(RequestId::new(2), Some(upstream_id.clone()))
            .expect("second registration should succeed");

        assert_eq!(
            router.lookup_downstream_ids(&upstream_id),
            vec![RequestId::new(1), RequestId::new(2)],
            "both in-flight downstream requests must stay cancellable"
        );
    }

    /// Completing one downstream request must not orphan the cancel mapping
    /// of a still-in-flight sibling sharing the same upstream id. The old
    /// single-value map removed the whole upstream entry when ANY of its
    /// requests completed, leaving the sibling uncancellable.
    #[tokio::test]
    async fn routing_one_response_keeps_sibling_cancel_mappings() {
        let router = ResponseRouter::new();
        let upstream_id = UpstreamId::Number(100);

        let rx1 = router
            .register_with_upstream(RequestId::new(1), Some(upstream_id.clone()))
            .expect("first registration should succeed");
        let _rx2 = router
            .register_with_upstream(RequestId::new(2), Some(upstream_id.clone()))
            .expect("second registration should succeed");

        let result = router.route(json!({"jsonrpc": "2.0", "id": 1, "result": null}));
        assert_eq!(result, RouteResult::Delivered);
        let _ = rx1.await;

        assert_eq!(
            router.lookup_downstream_ids(&upstream_id),
            vec![RequestId::new(2)],
            "sibling's cancel mapping must survive the other request's completion"
        );
    }

    /// Test that register_with_upstream with None upstream_id behaves like register.
    #[test]
    fn register_with_upstream_none_behaves_like_register() {
        let router = ResponseRouter::new();
        let downstream_id = RequestId::new(42);

        let rx = router.register_with_upstream(downstream_id, None);
        assert!(rx.is_some(), "register_with_upstream should succeed");
        assert_eq!(router.pending_count(), 1);
    }

    /// Test that lookup_downstream_id returns None for unknown upstream ID.
    #[test]
    fn lookup_downstream_id_returns_none_for_unknown() {
        let router = ResponseRouter::new();

        let result = router.lookup_downstream_ids(&UpstreamId::Number(999));
        assert!(
            result.is_empty(),
            "lookup should return no ids for unknown upstream ID"
        );
    }

    /// Test that route() removes the cancel map entry.
    ///
    /// After routing a response, the cancel map entry should be removed
    /// because the request is complete and no longer needs cancel forwarding.
    #[tokio::test]
    async fn route_removes_cancel_map_entry() {
        let router = ResponseRouter::new();
        let downstream_id = RequestId::new(42);
        let upstream_id = UpstreamId::Number(100);

        let rx = router
            .register_with_upstream(downstream_id, Some(upstream_id.clone()))
            .expect("should register");

        // Verify mapping exists before route
        assert_eq!(
            router.lookup_downstream_ids(&upstream_id),
            vec![downstream_id]
        );

        // Route the response
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": null
        });
        let result = router.route(response);
        assert_eq!(result, RouteResult::Delivered, "route should succeed");

        // Verify mapping is removed after route
        assert!(
            router.lookup_downstream_ids(&upstream_id).is_empty(),
            "cancel map entry should be removed after route"
        );

        // Clean up receiver
        let _ = rx.await;
    }

    /// Test that remove() also removes the cancel map entry.
    #[test]
    fn remove_also_removes_cancel_map_entry() {
        let router = ResponseRouter::new();
        let downstream_id = RequestId::new(42);
        let upstream_id = UpstreamId::Number(100);

        let _rx = router
            .register_with_upstream(downstream_id, Some(upstream_id.clone()))
            .expect("should register");

        // Verify mapping exists before remove
        assert_eq!(
            router.lookup_downstream_ids(&upstream_id),
            vec![downstream_id]
        );

        // Remove the pending request
        let removed = router.remove(downstream_id);
        assert!(removed, "remove should succeed");

        // Verify mapping is removed
        assert!(
            router.lookup_downstream_ids(&upstream_id).is_empty(),
            "cancel map entry should be removed after remove"
        );
    }

    /// Test that fail_all() clears the cancel map.
    #[tokio::test]
    async fn fail_all_clears_cancel_map() {
        let router = ResponseRouter::new();

        let _rx1 = router
            .register_with_upstream(RequestId::new(1), Some(UpstreamId::Number(100)))
            .unwrap();
        let _rx2 = router
            .register_with_upstream(RequestId::new(2), Some(UpstreamId::Number(200)))
            .unwrap();

        // Verify mappings exist
        assert!(
            !router
                .lookup_downstream_ids(&UpstreamId::Number(100))
                .is_empty()
        );
        assert!(
            !router
                .lookup_downstream_ids(&UpstreamId::Number(200))
                .is_empty()
        );

        router.fail_all("connection lost");

        // Verify mappings are cleared
        assert!(
            router
                .lookup_downstream_ids(&UpstreamId::Number(100))
                .is_empty(),
            "cancel map should be cleared by fail_all"
        );
        assert!(
            router
                .lookup_downstream_ids(&UpstreamId::Number(200))
                .is_empty()
        );
    }

    /// Test that lookup_downstream_id does NOT remove the pending entry.
    ///
    /// This is critical for cancel forwarding: when we look up the downstream ID
    /// to forward a cancel notification, we must NOT remove the pending entry
    /// because we still need to receive the response (which may come before,
    /// after, or instead of an error response from the downstream server).
    ///
    /// Per LSP spec, a cancelled request should still receive a response
    /// (either the normal result or an error with code -32800 RequestCancelled).
    #[tokio::test]
    async fn lookup_downstream_id_preserves_pending_entry() {
        let router = ResponseRouter::new();
        let downstream_id = RequestId::new(42);
        let upstream_id = UpstreamId::Number(100);

        let rx = router
            .register_with_upstream(downstream_id, Some(upstream_id.clone()))
            .expect("should register");

        // Verify initial state
        assert_eq!(router.pending_count(), 1);
        assert_eq!(
            router.lookup_downstream_ids(&upstream_id),
            vec![downstream_id]
        );

        // Look up the downstream ID (as we would when forwarding a cancel)
        let looked_up = router.lookup_downstream_ids(&upstream_id);
        assert_eq!(looked_up, vec![downstream_id]);

        // Key assertion: pending entry should still exist after lookup
        assert_eq!(
            router.pending_count(),
            1,
            "lookup_downstream_ids should NOT remove the pending entry"
        );

        // We should still be able to route a response
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": { "cancelled_but_still_responded": true }
        });
        let result = router.route(response);
        assert_eq!(
            result,
            RouteResult::Delivered,
            "should still be able to route response after cancel lookup"
        );

        // Verify we receive the response
        let received = rx.await.expect("receiver should still get response");
        assert_eq!(received["id"], 42);
        assert!(
            received["result"]["cancelled_but_still_responded"]
                .as_bool()
                .unwrap()
        );

        // Now the pending entry should be removed (by route, not by lookup)
        assert_eq!(router.pending_count(), 0);
    }

    /// Test that cancel map entry persists after lookup.
    ///
    /// The cancel map entry should only be removed when the request completes
    /// (via route() or remove()), not when it's looked up for cancel forwarding.
    /// This ensures we can still clean up properly when the response arrives.
    #[test]
    fn cancel_map_entry_persists_after_lookup() {
        let router = ResponseRouter::new();
        let downstream_id = RequestId::new(42);
        let upstream_id = UpstreamId::Number(100);

        let _rx = router
            .register_with_upstream(downstream_id, Some(upstream_id.clone()))
            .expect("should register");

        // Look up the downstream ID multiple times
        for _ in 0..3 {
            let result = router.lookup_downstream_ids(&upstream_id);
            assert_eq!(
                result,
                vec![downstream_id],
                "cancel map entry should persist after lookup"
            );
        }
    }

    // ========================================
    // fail_request tests (ls-bridge-message-ordering Single-Writer Loop)
    // ========================================

    /// Test that fail_request sends REQUEST_FAILED error to waiter.
    #[tokio::test]
    async fn fail_request_sends_request_failed_error() {
        let router = ResponseRouter::new();
        let id = RequestId::new(42);

        let rx = router.register(id).expect("should register");

        let removed = router.fail_request(id, "queue full");
        assert!(
            removed,
            "fail_request should return true for pending request"
        );

        let response = rx.await.expect("should receive error response");
        assert_eq!(response["error"]["code"], -32803); // REQUEST_FAILED
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("queue full")
        );
        assert_eq!(response["id"], 42);
    }

    /// Test that fail_request returns false for unknown ID.
    #[test]
    fn fail_request_returns_false_for_unknown_id() {
        let router = ResponseRouter::new();
        let id = RequestId::new(999);

        let removed = router.fail_request(id, "test");
        assert!(!removed, "fail_request should return false for unknown ID");
    }

    /// Test that fail_request is idempotent (critical for double-cleanup races).
    ///
    /// ls-bridge-message-ordering Appendix A: Cleanup operations MUST be idempotent to handle
    /// concurrent cleanup from sender and writer task.
    #[test]
    fn fail_request_is_idempotent() {
        let router = ResponseRouter::new();
        let id = RequestId::new(42);

        let _rx = router.register(id).expect("should register");

        // First call removes the entry
        let first = router.fail_request(id, "first");
        assert!(first);

        // Second call is a no-op
        let second = router.fail_request(id, "second");
        assert!(!second, "fail_request should be idempotent");
    }

    /// Test that fail_request cleans up cancel map.
    #[test]
    fn fail_request_cleans_up_cancel_map() {
        let router = ResponseRouter::new();
        let downstream_id = RequestId::new(42);
        let upstream_id = UpstreamId::Number(100);

        let _rx = router
            .register_with_upstream(downstream_id, Some(upstream_id.clone()))
            .expect("should register");

        // Verify mapping exists
        assert!(!router.lookup_downstream_ids(&upstream_id).is_empty());

        // Fail the request
        router.fail_request(downstream_id, "test");

        // Cancel mapping should be cleaned up
        assert!(router.lookup_downstream_ids(&upstream_id).is_empty());
    }

    /// Test double cleanup is safe (both remove and fail_request on same ID).
    ///
    /// ls-bridge-message-ordering Appendix A: When a request fails, cleanup can happen from two places:
    /// 1. Sender cleanup: send_request() failure calls router.remove()
    /// 2. Writer cleanup: writer task calls router.fail_request() on write error
    ///
    /// This test verifies that exactly one cleanup succeeds regardless of order.
    #[tokio::test]
    async fn double_cleanup_is_safe() {
        let router = std::sync::Arc::new(ResponseRouter::new());
        let id = RequestId::new(42);

        let _rx = router.register(id).expect("should register");

        // Simulate both sender and writer task trying to clean up
        let router1 = router.clone();
        let router2 = router.clone();

        let (result1, result2) = tokio::join!(async move { router1.remove(id) }, async move {
            router2.fail_request(id, "concurrent cleanup")
        });

        // Exactly one should succeed
        assert!(
            (result1 && !result2) || (!result1 && result2),
            "Exactly one cleanup should succeed: remove={}, fail_request={}",
            result1,
            result2
        );
    }
}
