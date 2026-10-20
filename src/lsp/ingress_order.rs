//! Tower middleware keeping the messages of a document in the order they
//! arrived (#342).
//!
//! tower-lsp-server dispatches handler futures through `buffer_unordered`,
//! which polls them concurrently: a request can be first-polled *before* the
//! handler of a `didChange` that was received earlier, or while that handler
//! waits for something.
//!
//! `Server::serve` calls `service.call(req)` synchronously in wire order
//! *before* buffering the returned futures, so what happens inside `call`
//! happens in wire order, and before every later message:
//!
//! - **The text changes there** ([`TextIngress`]), so a request finds every edit
//!   that was sent before it, gated or not. The text of a `didOpen` is the
//!   exception, because the previous lifetime may still be closing. Edits and
//!   saves behind it are queued until it is stored.
//! - **Tickets are assigned there**, for the work that has to wait. Messages take
//!   part in one of three ways:
//!
//! - **Writers** (`didOpen` / `didChange` / `didSave` / `didClose`) take the next ticket
//!   and run only after the previous writer for the same document finished,
//!   so the handlers of opens, edits, saves, and closes run in strict wire
//!   order. (What has to change together with the text of an edit changes on
//!   arrival: node positions, the diagnostics and eager opens that it cancels, and
//!   the reparse that it schedules.) Gating `didOpen` (#374) keeps a reopen from
//!   inserting ahead of a gated `didClose` that then evicts it. The historical deadlock
//!   rationale for leaving `didOpen` ungated — its handler awaiting
//!   downstream spawn that itself waits on the client — no longer applies:
//!   downstream spawn is fire-and-forget and the open path never *awaits* a
//!   server→client request (its editor-facing awaits are one-way log/show
//!   notifications, and the one awaited bridge call, `process_injections`,
//!   only forwards a didChange on the edit path, not on open), so the handler
//!   can never block on a client response. A slow auto-install still runs
//!   inside the handler and so holds the writer ticket — its network/git
//!   stages are timeout-bounded, but parser *compilation* is not, so a
//!   pathologically hung compiler can hold the ticket indefinitely and wedge
//!   later same-URI readers/writers. Moving auto-install to a spawned task
//!   (#480) is therefore a liveness fix, not just a latency one; until then
//!   the exposure is one-time, first open of an uninstalled parser.
//! - **Readers** (the `semanticTokens` family, the `kakehashi/captures`
//!   triple, the edit-producing formatting/rename/color-presentation requests
//!   (on-type formatting among them only with experimental features on), code
//!   lens and document link, and pull diagnostics) snapshot the current
//!   tail ticket at `call` time and run only once that ticket is done, so a
//!   request also observes the side effects of every edit that preceded it on
//!   the wire, such as the closed documents of removed regions — without
//!   serializing its computation against later edits or other documents.
//! - **Every other request that names a document** (hover, completion,
//!   on-type formatting, ...) needs no side effects of earlier messages, so it
//!   normally does not wait here. Its handler may still wait for a parse. The
//!   exception is a request with a `didOpen` and, after that, a `didChange` in front
//!   of it: it waits until the handler of that open is done, for at most
//!   [`EDIT_WAIT_LIMIT`]. Until the open has stored its text, the edit is queued, and
//!   until it has loaded the language, there would be no answer.
//!
//! Everything else passes through.
//!
//! **An edit first starts what arrived before it.** The transport can read
//! many messages before it polls their futures, so a request can still be
//! untouched when the `didChange` behind it arrives. The gate then runs every such
//! message, in order, up to its first wait, and only afterwards changes the text.
//! In that first step a request takes the text it answers for and its parse
//! snapshot, so an edit sent right behind it does not change what it is about.
//! Without an edit, nothing starts early. The first step is expensive in a large
//! document, and a request whose `$/cancelRequest` is already there skips it. This
//! has two limits:
//!
//! - A request that has to wait before it can take a snapshot, because the text
//!   is not parsed yet or an earlier writer still runs, looks again afterwards.
//!   It can then find an edit that was sent after it.
//! - A message is started early only if the transport is sure to go on with it,
//!   that is, if fewer messages than the transport handles at a time are
//!   unfinished ahead of it; see [`IngressOrderGate::start_waiting`]. A
//!   request beyond that number can find a later edit, too.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use dashmap::DashMap;
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tower::Service;
use tower_lsp_server::jsonrpc::{Request, Response};

use crate::error::LockResultExt;
use crate::lsp::bridge::envelope::ENVELOPE_KEY;
use crate::lsp::lsp_impl::text_ingress::TextIngress;

/// How long after its arrival a request waits for a `didOpen` that an edit
/// follows. Past that, it runs on the text there is, as it would without the wait.
/// The open can take long: it waits for the close of the previous lifetime, and
/// loads the parser.
const EDIT_WAIT_LIMIT: Duration = Duration::from_millis(200);

tokio::task_local! {
    /// The current writer's ingress ticket, scoped around the gated handler
    /// future so the `didOpen` handler can stamp the parse it schedules with the
    /// wire-order ticket. (The gate itself hands on the ticket of a `didChange`,
    /// when it applies the edit.) Read via [`current_writer_ticket`].
    ///
    /// Deliberately bridges gate→handler only: the handler reads it and threads
    /// the ticket down to `parse_document` as an explicit value, so the parse can
    /// publish the watermark from inside the per-document actor task later, where
    /// this task-local is no longer in scope.
    static WRITER_TICKET: u64;

    /// The tail writer ticket a reader must observe — the highest ticket issued
    /// for the document at the reader's `call` time. Scoped around the gated
    /// reader handler so it can wait for the parse watermark to reach this ticket.
    /// Read via [`current_reader_tail`].
    static READER_TAIL: u64;

    /// Set by a reclaimable writer handler after it determines that the URI
    /// has no live document. The outer gate then removes idle sequencing state
    /// without resetting tickets for a live document.
    static RECLAIM_WRITER_SEQUENCE: Arc<AtomicBool>;
}

/// The ingress writer ticket of the currently-running gated writer handler, or
/// `None` when called outside a gated writer (e.g. a unit test invoking a
/// handler directly without the middleware).
pub(crate) fn current_writer_ticket() -> Option<u64> {
    WRITER_TICKET.try_with(|ticket| *ticket).ok()
}

/// The tail writer ticket the currently-running gated reader handler must
/// observe, or `None` outside a gated reader or when no writer has been issued
/// for the document (nothing to wait for). Test-only since the snapshot
/// conversion removed the reader-side watermark wait; the READER_TAIL scoping
/// itself is retained (the middleware still stamps it) until Stage 3 prunes
/// the watermark system.
#[cfg(test)]
pub(crate) fn current_reader_tail() -> Option<u64> {
    READER_TAIL.try_with(|ticket| *ticket).ok()
}

/// Ask the ingress gate to remove this writer's per-URI sequencing entry once
/// the handler completes, provided no later writer was already ticketed.
pub(crate) fn reclaim_current_writer_sequence() {
    let _ = RECLAIM_WRITER_SEQUENCE.try_with(|flag| flag.store(true, Ordering::Release));
}

/// Per-document sequencing state.
struct DocSeq {
    /// Last issued writer ticket (tickets start at 1; 0 = none issued).
    tail: u64,
    /// The ticket of the last `didOpen` (0 = none issued).
    last_open: u64,
    /// The ticket of the last `didOpen` that a `didChange` follows (0 = none).
    edited_open: u64,
    /// Completion channel + out-of-order ledger shared with issued guards.
    completion: Arc<DocCompletion>,
}

/// Completion tracking shared between a document's entry and its in-flight
/// writer guards.
struct DocCompletion {
    /// Highest **contiguously** completed writer ticket. Waiters subscribe to
    /// this channel; dropping the sender (entry removal after a close) wakes
    /// them with an error, which they treat as "nothing left to wait for".
    done: watch::Sender<u64>,
    /// Tickets completed ahead of a still-running predecessor. `done` only
    /// advances through consecutive tickets, so a hypothetical selectively
    /// cancelled middle writer can never unblock its successor while an
    /// earlier writer is still running — the guarantee holds locally instead
    /// of leaning on the transport never dropping individual notification
    /// futures.
    early: std::sync::Mutex<std::collections::BTreeSet<u64>>,
}

impl DocCompletion {
    /// Record `ticket` as complete, advancing `done` only through
    /// consecutive completions and cascading any tickets that finished early.
    /// `send_if_modified` keeps an out-of-order completion (ledger insert,
    /// `done` unchanged) from spuriously waking every waiter; the ledger lock
    /// lives inside the closure, so it is released before subscribers are
    /// notified.
    fn complete(&self, ticket: u64) {
        self.done.send_if_modified(|done| {
            let mut early = self.early.lock().recover_poison("DocCompletion::complete");
            if ticket == *done + 1 {
                *done = ticket;
                while early.remove(&(*done + 1)) {
                    *done += 1;
                }
                true
            } else {
                if ticket > *done {
                    early.insert(ticket);
                }
                false
            }
        });
    }
}

/// Issues per-document writer tickets and reader barriers in wire order.
///
/// `issue_writer_ticket` / `reader_barrier_and_tail` are synchronous so they run
/// inside `Service::call`, which tower-lsp-server invokes in wire order; the
/// returned values are awaited later, inside the buffered handler future.
#[derive(Default)]
pub(crate) struct DocumentSequencer {
    docs: DashMap<String, DocSeq>,
}

impl DocumentSequencer {
    /// Take the next writer ticket for `uri`.
    pub(crate) fn issue_writer_ticket(&self, uri: &str) -> WriterGate {
        // Fast path: rapid didChange streams hit an existing entry, where
        // `get_mut` borrows the key without allocating; only a miss pays for
        // the owned key.
        if let Some(mut entry) = self.docs.get_mut(uri) {
            return Self::next_ticket(&mut entry);
        }
        let mut entry = self.docs.entry(uri.to_string()).or_insert_with(|| DocSeq {
            tail: 0,
            last_open: 0,
            edited_open: 0,
            completion: Arc::new(DocCompletion {
                done: watch::Sender::new(0),
                early: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            }),
        });
        Self::next_ticket(&mut entry)
    }

    /// Bump `seq`'s tail and build the gate for the new ticket. Only copies
    /// fields out, so callers' shard guards span just the bump.
    fn next_ticket(seq: &mut DocSeq) -> WriterGate {
        seq.tail += 1;
        let ticket = seq.tail;
        let rx = seq.completion.done.subscribe();
        let completion = Arc::clone(&seq.completion);
        WriterGate {
            ticket,
            rx,
            completion,
        }
    }

    /// Snapshot, in a **single** `docs` lookup (the reader hot path), both of the
    /// things a reader of `uri` needs at call time:
    ///
    /// - the **barrier** it must wait behind — the writer tail ticket — or `None`
    ///   when no writer is pending (no entry, or every issued ticket completed);
    /// - the **tail** writer ticket it must observe via the parse watermark, or
    ///   `None` when no writer was ever ticketed. Unlike the barrier, this is
    ///   reported even when every writer has already completed, because the reader
    ///   waits on the watermark (which a completed ticket has already advanced),
    ///   not on ticket completion.
    pub(crate) fn reader_barrier_and_tail(
        &self,
        uri: &str,
    ) -> (Option<ReaderBarrier>, Option<u64>) {
        let Some(entry) = self.docs.get(uri) else {
            return (None, None);
        };
        let done = *entry.completion.done.borrow();
        let tail = entry.tail;
        let barrier = if done < tail {
            Some(ReaderBarrier {
                target: tail,
                rx: entry.completion.done.subscribe(),
            })
        } else {
            None
        };
        // Release the `docs` read-lock shard before the cheap tail check: this is
        // the reader hot path, and holding it would needlessly contend with
        // writers taking the shard's write lock (issue_writer_ticket / finish_close).
        drop(entry);
        (barrier, (tail > 0).then_some(tail))
    }

    /// Record that `ticket`, just issued for `uri`, belongs to a `didOpen`.
    fn note_open(&self, uri: &str, ticket: u64) {
        if let Some(mut entry) = self.docs.get_mut(uri) {
            entry.last_open = ticket;
        }
    }

    /// Record that a `didChange` for `uri` arrived.
    fn note_edit(&self, uri: &str) {
        if let Some(mut entry) = self.docs.get_mut(uri) {
            entry.edited_open = entry.last_open;
        }
    }

    /// What a request for `uri` that is no reader must wait behind: the last
    /// `didOpen` that an edit follows, or `None` when it is done.
    fn edited_open_barrier(&self, uri: &str) -> Option<ReaderBarrier> {
        let entry = self.docs.get(uri)?;
        let done = &entry.completion.done;
        (*done.borrow() < entry.edited_open).then(|| ReaderBarrier {
            target: entry.edited_open,
            rx: done.subscribe(),
        })
    }

    /// Drop `uri`'s sequencing state after a close completed, unless later
    /// writers were already ticketed behind it. Dropping the entry also drops
    /// the senders, waking any stragglers still subscribed.
    pub(crate) fn finish_close(&self, uri: &str, ticket: u64) {
        self.docs.remove_if(uri, |_, seq| seq.tail == ticket);
    }
}

/// A writer's place in its document's queue: await [`WriterGate::wait_turn`]
/// before running the handler, then drop the gate (or the whole future) to mark the
/// ticket done — completion-on-drop keeps successors from wedging even if
/// the handler future is cancelled at shutdown.
pub(crate) struct WriterGate {
    ticket: u64,
    rx: watch::Receiver<u64>,
    completion: Arc<DocCompletion>,
}

impl WriterGate {
    pub(crate) fn ticket(&self) -> u64 {
        self.ticket
    }

    /// Wait until the previous writer ticket for this document completed.
    pub(crate) async fn wait_turn(&mut self) {
        let target = self.ticket - 1;
        // Err means the sender was dropped (entry removed after a close):
        // nothing is pending anymore, so proceed.
        let _ = self.rx.wait_for(|done| *done >= target).await;
    }
}

/// Marks the writer's ticket complete on drop.
impl Drop for WriterGate {
    fn drop(&mut self) {
        self.completion.complete(self.ticket);
    }
}

/// A wait target snapshotted at `call` time: the ticket that `rx` must reach. For
/// a reader, that is the writer tail; for another request, a `didOpen`.
pub(crate) struct ReaderBarrier {
    target: u64,
    rx: watch::Receiver<u64>,
}

impl ReaderBarrier {
    /// Wait until every writer up to the target completed.
    pub(crate) async fn wait(mut self) {
        // Err means the sender was dropped (entry removed after a close):
        // every prior writer finished, so proceed.
        let _ = self.rx.wait_for(|done| *done >= self.target).await;
    }
}

/// How a request participates in per-document ordering.
enum Role {
    /// Mutates document state; applies in strict wire order per URI.
    Writer {
        uri: String,
        open: bool,
        edit: bool,
        close: bool,
        reclaim_if_missing: bool,
    },
    /// Reads the document tree; waits for writers that preceded it.
    Reader { uri: String },
    /// Any other request that names a document; waits, for a limited time, for a
    /// `didOpen` if an edit follows that and precedes the request.
    BehindEdit { uri: String },
}

/// Classify a request and extract its `textDocument.uri`, both synchronously.
///
/// Readers are the document-snapshotting request families: `semanticTokens`
/// (including `range`),
/// the `kakehashi/captures` triple, which mirrors it, the edit-producing
/// requests (formatting, rename — their edits are applied by the client to
/// its current text, so edits computed against a stale snapshot corrupt the
/// document), and pull diagnostics.
/// `textDocument/codeAction` is in the same class: its
/// `context.diagnostics` and returned edits are computed against the
/// document snapshot (#568), and so is `textDocument/inlayHint`, whose
/// accept-time edits and resolve stamp are computed against it, and
/// `textDocument/codeLens` and `textDocument/documentLink`, whose items are
/// stamped with their block's text. They always read the text with the edits
/// before them; the barrier adds what the handlers of those edits do.
/// `codeLens/resolve`, `codeAction/resolve`, `documentLink/resolve`,
/// `inlayHint/resolve`, `completionItem/resolve`, `callHierarchy/incomingCalls`,
/// `callHierarchy/outgoingCalls`, `typeHierarchy/supertypes` and
/// `typeHierarchy/subtypes` are readers too (#355, #568): their freshness gates read
/// tracker/document
/// state, so they must observe every `didChange` that preceded them on the
/// wire — but their params carry no `textDocument`, so the URI comes from the
/// routing envelope (`params.data` for resolve methods and `params.item.data`
/// for hierarchy expansion). Unenveloped items pass through ungated; resolve
/// handlers return their inputs unchanged, while hierarchy expansion returns
/// `null` because it has no producer to expand. The
/// full `kakehashi/node` family is gated too (#698). Its tracker and
/// incarnation checks catch staleness only after a lifecycle writer has run;
/// without this barrier a following node request can overtake a wire-order
/// `didClose` and observe the document before it.
///
/// Every other *request* with a `textDocument.uri` is [`Role::BehindEdit`].
/// There is no list of these methods, because each of them is about the text the
/// editor had when it sent the request.
fn classify(req: &Request) -> Option<Role> {
    let method = req.method();
    match method {
        "textDocument/didSave" => {
            // Cleanup for a missing save is signalled by the typed handler.
            // Decode the complete params before issuing a ticket so malformed
            // payloads rejected before handler entry cannot retain sequencing
            // state indefinitely.
            serde_json::from_value::<tower_lsp_server::ls_types::DidSaveTextDocumentParams>(
                req.params()?.clone(),
            )
            .ok()?;
            let uri = text_document_uri(req)?;
            Some(Role::Writer {
                uri,
                open: false,
                edit: false,
                close: false,
                reclaim_if_missing: true,
            })
        }
        "textDocument/didOpen" | "textDocument/didChange" | "textDocument/didClose" => {
            let uri = text_document_uri(req)?;
            Some(Role::Writer {
                uri,
                open: method == "textDocument/didOpen",
                edit: method == "textDocument/didChange",
                close: method == "textDocument/didClose",
                reclaim_if_missing: false,
            })
        }
        "textDocument/semanticTokens/full"
        | "textDocument/semanticTokens/full/delta"
        | "textDocument/semanticTokens/range"
        | "textDocument/formatting"
        | "textDocument/rangeFormatting"
        | "textDocument/rename"
        | "textDocument/prepareRename"
        | "textDocument/codeAction"
        | "textDocument/inlayHint"
        | "textDocument/codeLens"
        | "textDocument/documentLink"
        | "textDocument/documentColor"
        | "textDocument/colorPresentation"
        | "textDocument/prepareCallHierarchy"
        | "textDocument/prepareTypeHierarchy"
        | "textDocument/diagnostic"
        | "kakehashi/captures/full"
        | "kakehashi/captures/full/delta"
        | "kakehashi/captures/range" => {
            let uri = text_document_uri(req)?;
            Some(Role::Reader { uri })
        }
        "codeLens/resolve"
        | "codeAction/resolve"
        | "documentLink/resolve"
        | "inlayHint/resolve"
        | "completionItem/resolve" => {
            let raw = req.params()?["data"][ENVELOPE_KEY]["host_uri"].as_str()?;
            Some(Role::Reader {
                uri: normalize_uri(raw),
            })
        }
        "callHierarchy/incomingCalls" | "callHierarchy/outgoingCalls" => {
            let raw = req.params()?["item"]["data"]["kakehashi"]["host_uri"].as_str()?;
            Some(Role::Reader {
                uri: normalize_uri(raw),
            })
        }
        "typeHierarchy/supertypes" | "typeHierarchy/subtypes" => {
            let raw = req.params()?["item"]["data"]["kakehashi"]["host_uri"].as_str()?;
            Some(Role::Reader {
                uri: normalize_uri(raw),
            })
        }
        _ if method == "kakehashi/node" || method.starts_with("kakehashi/node/") => {
            let uri = text_document_uri(req)?;
            Some(Role::Reader { uri })
        }
        _ if req.id().is_some() => {
            let uri = text_document_uri(req)?;
            Some(Role::BehindEdit { uri })
        }
        _ => None,
    }
}

/// Extract `params.textDocument.uri`, normalized through `Url` so spelling
/// variants of the same document (percent-encoding, default ports) sequence
/// together — internal document state is keyed on parsed `Url`s, and the
/// gate's keys must not be finer-grained than that. Invalid URIs are left
/// ungated: typed LSP parameter decoding rejects them before a handler can
/// request cleanup, so issuing a ticket would retain unreachable state.
fn text_document_uri(req: &Request) -> Option<String> {
    // Indexing a missing key or non-object yields Value::Null, whose as_str()
    // returns None — same outcome as get() chains, less noise.
    let raw = req.params()?["textDocument"]["uri"].as_str()?;
    let lsp_uri = raw.parse::<tower_lsp_server::ls_types::Uri>().ok()?;
    url::Url::parse(lsp_uri.as_str()).map(String::from).ok()
}

/// Normalize a URI spelling through `Url` so variants of the same document
/// (percent-encoding, default ports, scheme casing) sequence together.
pub(crate) fn normalize_uri(raw: &str) -> String {
    url::Url::parse(raw)
        .map(String::from)
        .unwrap_or_else(|_| raw.to_string())
}

/// Tower middleware applying [`DocumentSequencer`] ordering to the LSP
/// request stream. Wraps the outermost service handed to `Server::serve` so
/// ticket assignment happens in wire order.
pub struct IngressOrderGate<S: Service<Request>> {
    inner: S,
    sequencer: Arc<DocumentSequencer>,
    text: Option<Arc<TextIngress>>,
    /// How many messages the transport handles at a time.
    slots: usize,
    /// Cloned into the future of every message, and dropped when that ends.
    unfinished: Arc<()>,
    /// The messages that nobody has started, in the order they arrived.
    unstarted: Vec<Weak<Unstarted<S::Response, S::Error>>>,
    /// Whether `textDocument/onTypeFormatting` is a reader too: so with
    /// experimental features on (see [`Self::order_on_type_formatting`]).
    order_on_type: bool,
}

type Handling<R, E> = Pin<Box<dyn Future<Output = Result<R, E>> + Send>>;

/// The handling of a message until the transport polls it and takes it out. After
/// that, only the transport may poll it: another waker would replace its own.
///
/// The transport's future owns this, so dropping it unpolled drops the handling.
type Unstarted<R, E> = Mutex<Option<Handling<R, E>>>;

impl<S: Service<Request>> IngressOrderGate<S> {
    /// `slots` is the `concurrency_level` of the `Server` that runs the gate.
    pub fn new(inner: S, text: TextIngress, slots: usize) -> Self {
        Self::build(inner, Some(text), slots)
    }

    /// For an inner service without documents.
    #[cfg(test)]
    pub(crate) fn ordering_only(inner: S) -> Self {
        Self::build(inner, None, 64)
    }

    fn build(inner: S, text: Option<TextIngress>, slots: usize) -> Self {
        Self {
            inner,
            sequencer: Arc::new(DocumentSequencer::default()),
            text: text.map(Arc::new),
            slots,
            unfinished: Arc::new(()),
            unstarted: Vec::new(),
            order_on_type: crate::experimental::enabled(),
        }
    }

    /// Order `textDocument/onTypeFormatting` as a reader when `ordered`:
    /// with experimental features on, an answer on a prepared document is
    /// checked against the host's content version as it is chosen, and one
    /// read before the trigger keystroke's own didChange applied would be
    /// dropped as moved. That takes a `didOpen` in front of the edit that is
    /// slow to finish; off, on-type waits for one only briefly, as hover does.
    pub fn order_on_type_formatting(mut self, ordered: bool) -> Self {
        self.order_on_type = ordered;
        self
    }

    #[cfg(test)]
    pub(crate) fn text_for_test(&self) -> Arc<TextIngress> {
        Arc::clone(self.text.as_ref().expect("a gate with documents"))
    }
}

fn is_waiting<R, E>(message: &Unstarted<R, E>) -> bool {
    message.lock().recover_poison("IngressOrderGate").is_some()
}

/// Run the handling of a message up to its first wait.
///
/// The waker does nothing: the transport polls every future it takes up at once,
/// so whatever wakes the handling until then is found by that poll.
fn start<R: Send + 'static, E: Send + 'static>(mut handling: Handling<R, E>) -> Handling<R, E> {
    // The messages of a burst start within one poll of the reading task. Without
    // `unconstrained`, those at the end could find tokio's budget for that poll
    // used up, and would have to wait for no other reason.
    let first_step = tokio::task::unconstrained(handling.as_mut());
    let mut cx = Context::from_waker(std::task::Waker::noop());
    match std::pin::pin!(first_step).poll(&mut cx) {
        Poll::Ready(result) => Box::pin(std::future::ready(result)),
        Poll::Pending => handling,
    }
}

impl<S> Service<Request> for IngressOrderGate<S>
where
    S: Service<Request, Response = Option<Response>>,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Handling<Self::Response, Self::Error>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        if req.method() == "textDocument/didChange" {
            self.start_waiting();
        }
        let unstarted = Arc::new(Mutex::new(Some(self.in_order(req))));
        self.unstarted
            .retain(|earlier| earlier.upgrade().is_some_and(|m| is_waiting(&m)));
        self.unstarted.push(Arc::downgrade(&unstarted));
        let unfinished = Arc::clone(&self.unfinished);
        Box::pin(async move {
            let _unfinished = unfinished;
            let handling = unstarted.lock().recover_poison("IngressOrderGate").take();
            handling.expect("only this future takes it for good").await
        })
    }
}

impl<S> IngressOrderGate<S>
where
    S: Service<Request, Response = Option<Response>>,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    /// Run every message that the transport has not polled yet up to its first
    /// wait. Settings and other notifications are among them, because a request
    /// must not get ahead of those before it.
    ///
    /// Only messages that the transport takes up without waiting for another one
    /// to finish. One that is started without a slot would be left alone after its
    /// first step. By then it can stand in line for a lock, `side_effect_lock` for
    /// example, and a tokio lock is handed to the next in line, polled or not. If
    /// the messages in all slots wait for that lock, nothing ever moves again.
    /// The rest stays in the list for the next edit.
    fn start_waiting(&mut self) {
        self.unstarted
            .retain(|message| message.upgrade().is_some_and(|m| is_waiting(&m)));
        let unfinished = Arc::strong_count(&self.unfinished) - 1;
        let ahead = unfinished.saturating_sub(self.unstarted.len());
        let slots = self.slots.saturating_sub(ahead).min(self.unstarted.len());
        for message in self.unstarted.drain(..slots) {
            let Some(message) = message.upgrade() else {
                continue;
            };
            let mut message = message.lock().recover_poison("IngressOrderGate");
            *message = message.take().map(start);
        }
    }

    /// The handling of `req` behind the messages it has to wait for.
    fn in_order(&mut self, req: Request) -> Handling<S::Response, S::Error> {
        let arrived = Instant::now();
        // Decided before `classify`, whose class for on-type formatting does not
        // wait for earlier handlers.
        let role = if self.order_on_type && req.method() == "textDocument/onTypeFormatting" {
            text_document_uri(&req).map(|uri| Role::Reader { uri })
        } else {
            classify(&req)
        };
        // Everything up to the returned future runs in wire order, so this is
        // where the message takes effect on the stored text.
        let writer = match &role {
            Some(Role::Writer {
                uri, open, edit, ..
            }) => {
                let gate = self.sequencer.issue_writer_ticket(uri);
                if *open {
                    self.sequencer.note_open(uri, gate.ticket());
                } else if *edit {
                    self.sequencer.note_edit(uri);
                }
                let arrival = self
                    .text
                    .as_ref()
                    .and_then(|text| text.arrive(&req, gate.ticket()));
                Some((gate, arrival))
            }
            _ => None,
        };
        // The inner call must stay synchronous inside `call` so nested
        // middleware (e.g. RequestIdCapture) keeps seeing wire order too.
        let inner_fut = self.inner.call(req);
        match role {
            None => Box::pin(inner_fut),
            Some(Role::Writer {
                uri,
                close,
                reclaim_if_missing,
                ..
            }) => {
                let sequencer = Arc::clone(&self.sequencer);
                let (mut gate, arrival) = writer.expect("a writer has a ticket");
                let ticket = gate.ticket();
                Box::pin(async move {
                    gate.wait_turn().await;
                    let inner_fut = async move {
                        match arrival {
                            Some(arrival) => arrival.scope(inner_fut).await,
                            None => inner_fut.await,
                        }
                    };
                    // Scope the ticket around the handler so it can stamp its
                    // scheduled parse with this wire-order ticket.
                    let reclaim = reclaim_if_missing.then(|| Arc::new(AtomicBool::new(false)));
                    let result = if let Some(flag) = &reclaim {
                        RECLAIM_WRITER_SEQUENCE
                            .scope(Arc::clone(flag), WRITER_TICKET.scope(ticket, inner_fut))
                            .await
                    } else {
                        WRITER_TICKET.scope(ticket, inner_fut).await
                    };
                    // Mark done before any cleanup decision.
                    drop(gate);
                    if close || reclaim.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                        sequencer.finish_close(&uri, ticket);
                    }
                    result
                })
            }
            Some(Role::Reader { uri }) => {
                // Snapshot the barrier and the tail ticket at `call` time (wire
                // order) in one lookup, exposing the tail to the handler so a
                // virt/native reader can wait for the parse watermark to reach it.
                // The barrier only reports a pending writer; the tail is needed
                // even when all writers completed, because the watermark — not
                // ticket completion — gates the read.
                let (barrier, tail) = self.sequencer.reader_barrier_and_tail(&uri);
                Box::pin(async move {
                    if let Some(barrier) = barrier {
                        barrier.wait().await;
                    }
                    match tail {
                        Some(tail) => READER_TAIL.scope(tail, inner_fut).await,
                        None => inner_fut.await,
                    }
                })
            }
            Some(Role::BehindEdit { uri }) => {
                // Like a reader's, the barrier is snapshotted at `call` time, so
                // that an edit arriving later is not waited for.
                match self.sequencer.edited_open_barrier(&uri) {
                    None => Box::pin(inner_fut),
                    Some(barrier) => {
                        // Not counted from the first poll of the returned future,
                        // which comes when one of the server's request slots is
                        // free. Each batch of requests behind a stuck edit would
                        // then wait for the full limit after the batch before it.
                        let deadline = arrived + EDIT_WAIT_LIMIT;
                        Box::pin(async move {
                            if timeout_at(deadline, barrier.wait()).await.is_err() {
                                log::debug!(
                                    target: "kakehashi::ingress",
                                    "a request for {uri} runs before the edit in front of it, \
                                     which was not applied within {EDIT_WAIT_LIMIT:?}"
                                );
                            }
                            inner_fut.await
                        })
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "file:///test/doc.md";

    fn pending<F: Future>(fut: &mut Pin<&mut F>) -> bool {
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        fut.as_mut().poll(&mut cx).is_pending()
    }

    #[tokio::test]
    async fn writers_run_in_ticket_order() {
        let seq = DocumentSequencer::default();
        let mut first = seq.issue_writer_ticket(URI);
        let mut second = seq.issue_writer_ticket(URI);

        // First writer proceeds immediately.
        {
            let mut first_wait = std::pin::pin!(first.wait_turn());
            assert!(!pending(&mut first_wait), "ticket 1 must not wait");
        }

        // Second writer is blocked until the first completes.
        {
            let mut second_wait = std::pin::pin!(second.wait_turn());
            assert!(pending(&mut second_wait), "ticket 2 must wait for ticket 1");
        }

        drop(first); // completion-on-drop
        second.wait_turn().await; // must resolve now
    }

    #[tokio::test]
    async fn reader_waits_for_writers_before_it_only() {
        let seq = DocumentSequencer::default();
        let first = seq.issue_writer_ticket(URI);

        let barrier = seq.reader_barrier_and_tail(URI).0.expect("writer pending");

        // A writer arriving AFTER the reader must not extend its wait.
        let second = seq.issue_writer_ticket(URI);

        let mut wait = std::pin::pin!(barrier.wait());
        assert!(pending(&mut wait), "reader must wait for ticket 1");

        drop(first);
        wait.await; // resolves even though ticket 2 is still pending

        drop(second);
    }

    #[tokio::test]
    async fn reader_with_no_pending_writers_does_not_wait() {
        let seq = DocumentSequencer::default();
        assert!(
            seq.reader_barrier_and_tail(URI).0.is_none(),
            "no entry means no waiting"
        );

        let first = seq.issue_writer_ticket(URI);
        drop(first);
        assert!(
            seq.reader_barrier_and_tail(URI).0.is_none(),
            "all tickets done means no waiting"
        );
    }

    #[tokio::test]
    async fn reader_tail_reports_highest_ticket_even_after_completion() {
        let seq = DocumentSequencer::default();
        assert_eq!(
            seq.reader_barrier_and_tail(URI).1,
            None,
            "no writer issued → nothing to wait on"
        );

        let first = seq.issue_writer_ticket(URI);
        let second = seq.issue_writer_ticket(URI);
        assert_eq!(
            seq.reader_barrier_and_tail(URI).1,
            Some(2),
            "tail is the highest issued ticket"
        );

        // Unlike the barrier, the tail is still reported once every writer has
        // completed — the reader waits on the parse watermark, which a completed
        // ticket has already advanced.
        drop(first);
        drop(second);
        let (barrier, tail) = seq.reader_barrier_and_tail(URI);
        assert!(barrier.is_none(), "all writers done → no barrier");
        assert_eq!(
            tail,
            Some(2),
            "but the tail is still observable for the watermark wait"
        );
    }

    #[tokio::test]
    async fn documents_sequence_independently() {
        let seq = DocumentSequencer::default();
        let _other = seq.issue_writer_ticket("file:///test/other.md");

        let mut here = seq.issue_writer_ticket(URI);
        let mut wait = std::pin::pin!(here.wait_turn());
        assert!(
            !pending(&mut wait),
            "a pending writer on another document must not block this one"
        );
    }

    #[tokio::test]
    async fn cancelled_writer_still_unblocks_successor() {
        let seq = DocumentSequencer::default();
        let first = seq.issue_writer_ticket(URI);
        let mut second = seq.issue_writer_ticket(URI);

        // Simulate the first writer's future being dropped without running
        // (e.g. shutdown): the completion guard must still mark it done.
        drop(first);

        second.wait_turn().await;
    }

    #[tokio::test]
    async fn cancelled_middle_writer_does_not_unblock_successor_prematurely() {
        let seq = DocumentSequencer::default();
        let first = seq.issue_writer_ticket(URI);
        let second = seq.issue_writer_ticket(URI);
        let mut third = seq.issue_writer_ticket(URI);

        // The middle writer's future is dropped while the first is still
        // running: `done` must stay contiguous, so the third writer keeps
        // waiting for the first.
        drop(second);
        {
            let mut third_wait = std::pin::pin!(third.wait_turn());
            assert!(
                pending(&mut third_wait),
                "third writer must keep waiting for the first even after the second is cancelled"
            );
        }

        // First completing cascades through the early-completed second.
        drop(first);
        third.wait_turn().await;
    }

    #[tokio::test]
    async fn finish_close_removes_state_and_wakes_stragglers() {
        let seq = DocumentSequencer::default();
        let close = seq.issue_writer_ticket(URI);
        let barrier = seq.reader_barrier_and_tail(URI).0.expect("close pending");

        let ticket = close.ticket();
        drop(close);
        seq.finish_close(URI, ticket);
        assert!(!seq.docs.contains_key(URI), "entry removed after close");

        // A barrier subscribed before removal must still resolve.
        barrier.wait().await;
    }

    #[tokio::test]
    async fn finish_close_keeps_state_for_later_writers() {
        let seq = DocumentSequencer::default();
        let close = seq.issue_writer_ticket(URI);
        let ticket = close.ticket();
        let reopen = seq.issue_writer_ticket(URI); // reopen ticketed behind the close

        drop(close);
        seq.finish_close(URI, ticket);
        assert!(
            seq.docs.contains_key(URI),
            "entry must survive while later tickets are pending"
        );
        drop(reopen);
    }

    fn notification(method: &'static str, uri: &str) -> Request {
        Request::build(method)
            .params(serde_json::json!({ "textDocument": { "uri": uri } }))
            .finish()
    }

    struct MissingSaveInner;

    impl Service<Request> for MissingSaveInner {
        type Response = Option<Response>;
        type Error = std::convert::Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: Request) -> Self::Future {
            Box::pin(async move {
                if req.method() == "textDocument/didSave" {
                    reclaim_current_writer_sequence();
                }
                Ok(None)
            })
        }
    }

    #[tokio::test]
    async fn missing_save_reclaims_idle_sequence_state() {
        let mut gate = IngressOrderGate::ordering_only(MissingSaveInner);

        gate.call(notification("textDocument/didSave", URI))
            .await
            .unwrap();

        assert!(!gate.sequencer.docs.contains_key(URI));
    }

    #[tokio::test]
    async fn late_missing_save_reclaims_state_preserved_by_close() {
        let mut gate = IngressOrderGate::ordering_only(MissingSaveInner);

        let close = gate.call(notification("textDocument/didClose", URI));
        let late_save = gate.call(notification("textDocument/didSave", URI));
        close.await.unwrap();
        assert!(
            gate.sequencer.docs.contains_key(URI),
            "close must retain state while the late save ticket is pending"
        );
        late_save.await.unwrap();

        assert!(!gate.sequencer.docs.contains_key(URI));
    }

    #[tokio::test]
    async fn malformed_save_reclaims_sequence_state_through_the_real_handler() {
        let (service, _socket) = tower_lsp_server::LspService::new(crate::lsp::Kakehashi::new);
        let mut gate = IngressOrderGate::ordering_only(service);
        // WHATWG `url::Url` accepts and percent-encodes this space, while the
        // typed LSP URI parser rejects it before `did_save_impl` is entered.
        let malformed = "file:///test/a b";

        gate.call(notification("textDocument/didSave", malformed))
            .await
            .unwrap();

        assert!(gate.sequencer.docs.is_empty());
        assert!(classify(&notification("textDocument/didSave", malformed)).is_none());
    }

    #[tokio::test]
    async fn malformed_save_params_do_not_create_sequence_state() {
        let (service, _socket) = tower_lsp_server::LspService::new(crate::lsp::Kakehashi::new);
        let mut gate = IngressOrderGate::ordering_only(service);
        let malformed = Request::build("textDocument/didSave")
            .params(serde_json::json!({
                "textDocument": { "uri": URI },
                "text": 1,
            }))
            .finish();

        assert!(classify(&malformed).is_none());
        gate.call(malformed).await.unwrap();

        assert!(gate.sequencer.docs.is_empty());
    }

    #[test]
    fn classify_routes_methods() {
        let writer = classify(&notification("textDocument/didChange", URI));
        assert!(matches!(writer, Some(Role::Writer { close: false, .. })));

        let close = classify(&notification("textDocument/didClose", URI));
        assert!(matches!(close, Some(Role::Writer { close: true, .. })));

        // didOpen is a non-close writer (#374): it must serialize ahead of a
        // following didChange (so the change's side effects follow the open's)
        // and behind a preceding didClose (so a reopen lands after the close).
        let open = classify(&notification("textDocument/didOpen", URI));
        assert!(
            matches!(open, Some(Role::Writer { close: false, .. })),
            "didOpen must be a non-close writer"
        );

        let save = classify(&notification("textDocument/didSave", URI));
        assert!(
            matches!(save, Some(Role::Writer { close: false, .. })),
            "didSave must hold back the handlers of later writers"
        );

        for method in [
            "textDocument/semanticTokens/full",
            "textDocument/semanticTokens/full/delta",
            "textDocument/semanticTokens/range",
            "textDocument/formatting",
            "textDocument/rangeFormatting",
            "textDocument/rename",
            "textDocument/prepareRename",
            "textDocument/codeAction",
            "textDocument/inlayHint",
            "textDocument/codeLens",
            "textDocument/documentLink",
            "textDocument/documentColor",
            "textDocument/colorPresentation",
            "textDocument/diagnostic",
            "kakehashi/captures/full",
            "kakehashi/captures/full/delta",
            "kakehashi/captures/range",
            "kakehashi/node",
            "kakehashi/node/text",
            "kakehashi/node/children",
            "kakehashi/node/descendantForPointRange",
        ] {
            let reader = classify(&notification(method, URI));
            assert!(
                matches!(reader, Some(Role::Reader { .. })),
                "{method} must be a reader"
            );
        }

        assert!(
            classify(&notification("textDocument/willSave", URI)).is_none(),
            "a notification that writes nothing passes through"
        );
        assert!(
            classify(&Request::build("textDocument/didChange").finish()).is_none(),
            "missing params pass through rather than panic"
        );

        // codeLens/resolve carries no textDocument; the URI comes from the
        // routing envelope (#355). Enveloped lenses gate as readers,
        // unenveloped ones pass through.
        let enveloped = Request::build("codeLens/resolve")
            .params(serde_json::json!({
                "range": { "start": { "line": 0, "character": 0 },
                           "end": { "line": 0, "character": 5 } },
                "data": { "kakehashi": { "host_uri": URI } }
            }))
            .finish();
        let role = classify(&enveloped);
        assert!(
            matches!(role, Some(Role::Reader { ref uri }) if uri == URI),
            "enveloped codeLens/resolve must be a reader keyed by the envelope's host_uri"
        );

        let unenveloped = Request::build("codeLens/resolve")
            .params(serde_json::json!({
                "range": { "start": { "line": 0, "character": 0 },
                           "end": { "line": 0, "character": 5 } },
                "data": { "custom": true }
            }))
            .finish();
        assert!(
            classify(&unenveloped).is_none(),
            "unenveloped codeLens/resolve passes through ungated"
        );

        // completionItem/resolve reads the document too: its revision checks
        // must observe a wire-earlier didChange, or a resolved edit computed
        // against the old text could reach the client after it applied the
        // change.
        let enveloped_completion = Request::build("completionItem/resolve")
            .params(serde_json::json!({
                "label": "x",
                "data": { "kakehashi": { "host_uri": URI } }
            }))
            .finish();
        assert!(
            matches!(classify(&enveloped_completion), Some(Role::Reader { ref uri }) if uri == URI),
            "enveloped completionItem/resolve must be a reader keyed by the envelope's host_uri"
        );
        let unenveloped_completion = Request::build("completionItem/resolve")
            .params(serde_json::json!({ "label": "x", "data": { "custom": true } }))
            .finish();
        assert!(
            classify(&unenveloped_completion).is_none(),
            "unenveloped completionItem/resolve passes through ungated"
        );

        let enveloped_link = Request::build("documentLink/resolve")
            .params(serde_json::json!({
                "range": { "start": { "line": 0, "character": 0 },
                           "end": { "line": 0, "character": 5 } },
                "data": { "kakehashi": { "host_uri": URI } }
            }))
            .finish();
        assert!(
            matches!(classify(&enveloped_link), Some(Role::Reader { ref uri }) if uri == URI),
            "enveloped documentLink/resolve must be keyed by the envelope's host_uri"
        );

        let enveloped_hint = Request::build("inlayHint/resolve")
            .params(serde_json::json!({
                "position": { "line": 0, "character": 1 },
                "label": ": number",
                "data": { "kakehashi": { "host_uri": URI } }
            }))
            .finish();
        assert!(
            matches!(classify(&enveloped_hint), Some(Role::Reader { ref uri }) if uri == URI),
            "enveloped inlayHint/resolve must be keyed by the envelope's host_uri"
        );

        let enveloped_call = Request::build("callHierarchy/incomingCalls")
            .params(serde_json::json!({
                "item": {
                    "name": "f",
                    "kind": 12,
                    "uri": URI,
                    "range": { "start": { "line": 0, "character": 0 },
                               "end": { "line": 0, "character": 1 } },
                    "selectionRange": { "start": { "line": 0, "character": 0 },
                                        "end": { "line": 0, "character": 1 } },
                    "data": { "kakehashi": { "host_uri": URI } }
                }
            }))
            .finish();
        assert!(
            matches!(classify(&enveloped_call), Some(Role::Reader { ref uri }) if uri == URI),
            "enveloped callHierarchy/incomingCalls must be keyed by item.data host_uri"
        );

        let enveloped_outgoing_call = Request::build("callHierarchy/outgoingCalls")
            .params(serde_json::json!({
                "item": {
                    "data": { "kakehashi": { "host_uri": URI } }
                }
            }))
            .finish();
        assert!(
            matches!(classify(&enveloped_outgoing_call), Some(Role::Reader { ref uri }) if uri == URI),
            "enveloped callHierarchy/outgoingCalls must be keyed by item.data host_uri"
        );

        let unenveloped_call = Request::build("callHierarchy/incomingCalls")
            .params(serde_json::json!({ "item": { "data": { "custom": true } } }))
            .finish();
        assert!(
            classify(&unenveloped_call).is_none(),
            "unenveloped callHierarchy/incomingCalls passes through ungated"
        );

        let enveloped_supertype = Request::build("typeHierarchy/supertypes")
            .params(serde_json::json!({
                "item": { "data": { "kakehashi": { "host_uri": URI } } }
            }))
            .finish();
        assert!(
            matches!(classify(&enveloped_supertype), Some(Role::Reader { ref uri }) if uri == URI),
            "enveloped typeHierarchy/supertypes must be keyed by item.data host_uri"
        );
        let unenveloped_supertype = Request::build("typeHierarchy/supertypes")
            .params(serde_json::json!({ "item": { "data": { "custom": true } } }))
            .finish();
        assert!(
            classify(&unenveloped_supertype).is_none(),
            "unenveloped typeHierarchy/supertypes passes through ungated"
        );

        let enveloped_subtype = Request::build("typeHierarchy/subtypes")
            .params(serde_json::json!({
                "item": { "data": { "kakehashi": { "host_uri": URI } } }
            }))
            .finish();
        assert!(
            matches!(classify(&enveloped_subtype), Some(Role::Reader { ref uri }) if uri == URI),
            "enveloped typeHierarchy/subtypes must be keyed by item.data host_uri"
        );
        let unenveloped_subtype = Request::build("typeHierarchy/subtypes")
            .params(serde_json::json!({ "item": { "data": { "custom": true } } }))
            .finish();
        assert!(
            classify(&unenveloped_subtype).is_none(),
            "unenveloped typeHierarchy/subtypes passes through ungated"
        );

        // codeAction/resolve is classified the same way (#568): the URI comes
        // from the routing envelope, enveloped actions gate as readers.
        let enveloped_action = Request::build("codeAction/resolve")
            .params(serde_json::json!({
                "title": "Fix — ruff",
                "data": { "kakehashi": { "host_uri": URI } }
            }))
            .finish();
        assert!(
            matches!(classify(&enveloped_action), Some(Role::Reader { ref uri }) if uri == URI),
            "enveloped codeAction/resolve must be a reader keyed by the envelope's host_uri"
        );
        let unenveloped_action = Request::build("codeAction/resolve")
            .params(serde_json::json!({ "title": "Fix", "data": { "custom": true } }))
            .finish();
        assert!(
            classify(&unenveloped_action).is_none(),
            "unenveloped codeAction/resolve passes through ungated"
        );
    }

    #[test]
    fn classify_normalizes_uri_spellings() {
        // Url::parse normalizes scheme casing and dot segments — the same
        // normalization the internal document store applies when parsing, so
        // these spellings must share one sequence.
        let a = classify(&notification("textDocument/didChange", "FILE:///tmp/a.md"));
        let b = classify(&notification(
            "textDocument/didChange",
            "file:///tmp/./a.md",
        ));
        let (Some(Role::Writer { uri: uri_a, .. }), Some(Role::Writer { uri: uri_b, .. })) = (a, b)
        else {
            panic!("both must classify as writers");
        };
        assert_eq!(
            uri_a, uri_b,
            "spelling variants of one document must share a sequence"
        );
    }

    /// Inner mock: the call whose method equals `stall_method` parks on a
    /// oneshot; every other call resolves immediately. Each call logs a label
    /// derived from its method, so a test can assert completion order.
    struct MockInner {
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
        stall_method: &'static str,
        release: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    /// Map a method to a stable label for completion-order assertions.
    fn mock_label(method: &str) -> &'static str {
        match method {
            "textDocument/didOpen" => "open",
            "textDocument/didChange" => "change",
            "textDocument/didClose" => "close",
            _ => "reader",
        }
    }

    impl Service<Request> for MockInner {
        type Response = Option<Response>;
        type Error = std::convert::Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: Request) -> Self::Future {
            let log = Arc::clone(&self.log);
            let label = mock_label(req.method());
            if req.method() == self.stall_method {
                let release = self.release.take().expect("one stalled call expected");
                Box::pin(async move {
                    let _ = release.await;
                    log.lock().recover_poison("MockInner::call").push(label);
                    Ok(None)
                })
            } else {
                Box::pin(async move {
                    log.lock().recover_poison("MockInner::call").push(label);
                    Ok(None)
                })
            }
        }
    }

    #[tokio::test]
    async fn gate_runs_reader_only_after_preceding_writer() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut gate = IngressOrderGate::ordering_only(MockInner {
            log: Arc::clone(&log),
            stall_method: "textDocument/didChange",
            release: Some(release_rx),
        });

        // Wire order: didChange, then semanticTokens/full.
        let writer_fut = gate.call(notification("textDocument/didChange", URI));
        let reader_fut = gate.call(notification("textDocument/semanticTokens/full", URI));

        let mut writer = tokio_test::task::spawn(writer_fut);
        let mut reader = tokio_test::task::spawn(reader_fut);

        // The reader must not run while the earlier writer is in flight,
        // regardless of poll order (this is the buffer_unordered reorder).
        assert!(reader.poll().is_pending());
        assert!(writer.poll().is_pending(), "writer stalls on the oneshot");
        assert!(reader.poll().is_pending(), "reader still gated");

        release_tx.send(()).expect("writer is waiting");
        assert!(writer.poll().is_ready());
        assert!(reader.is_woken(), "writer completion must wake the reader");
        assert!(reader.poll().is_ready());

        assert_eq!(
            *log.lock().recover_poison("ingress_order::tests"),
            vec!["change", "reader"]
        );
    }

    #[test]
    fn on_type_formatting_is_ordered_exactly_when_experimental_features_are_on() {
        let gate = IngressOrderGate::ordering_only(MissingSaveInner);
        assert_eq!(gate.order_on_type, crate::experimental::enabled());
    }

    #[tokio::test]
    async fn on_type_formatting_waits_for_a_preceding_change_only_when_ordered() {
        for ordered in [true, false] {
            let log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let mut gate = IngressOrderGate::ordering_only(MockInner {
                log: Arc::clone(&log),
                stall_method: "textDocument/didChange",
                release: Some(release_rx),
            })
            .order_on_type_formatting(ordered);

            // Wire order: the trigger keystroke's didChange, then on-type.
            let writer_fut = gate.call(notification("textDocument/didChange", URI));
            let on_type_fut = gate.call(notification("textDocument/onTypeFormatting", URI));
            let mut writer = tokio_test::task::spawn(writer_fut);
            let mut on_type = tokio_test::task::spawn(on_type_fut);

            assert!(
                writer.poll().is_pending(),
                "didChange stalls on the oneshot"
            );
            assert_eq!(
                on_type.poll().is_pending(),
                ordered,
                "on-type waits behind the change only when ordered"
            );
            release_tx.send(()).expect("didChange is waiting");
            assert!(writer.poll().is_ready());
            if ordered {
                assert!(on_type.is_woken(), "the change's completion wakes on-type");
                assert!(on_type.poll().is_ready());
            }
            let expected = if ordered {
                vec!["change", "reader"]
            } else {
                vec!["reader", "change"]
            };
            assert_eq!(*log.lock().recover_poison("ingress_order::tests"), expected);
        }
    }

    #[tokio::test]
    async fn gate_runs_color_presentation_only_after_preceding_change() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut gate = IngressOrderGate::ordering_only(MockInner {
            log: Arc::clone(&log),
            stall_method: "textDocument/didChange",
            release: Some(release_rx),
        });

        let writer_fut = gate.call(notification("textDocument/didChange", URI));
        let presentation_fut = gate.call(notification("textDocument/colorPresentation", URI));
        let mut writer = tokio_test::task::spawn(writer_fut);
        let mut presentation = tokio_test::task::spawn(presentation_fut);

        assert!(presentation.poll().is_pending());
        assert!(
            writer.poll().is_pending(),
            "didChange stalls on the oneshot"
        );
        assert!(
            presentation.poll().is_pending(),
            "colorPresentation must remain behind the preceding didChange"
        );

        release_tx.send(()).expect("didChange is waiting");
        assert!(writer.poll().is_ready());
        assert!(presentation.is_woken());
        assert!(presentation.poll().is_ready());
        assert_eq!(
            *log.lock().recover_poison("ingress_order::tests"),
            vec!["change", "reader"]
        );
    }

    #[tokio::test]
    async fn gate_runs_document_color_only_after_preceding_change() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut gate = IngressOrderGate::ordering_only(MockInner {
            log: Arc::clone(&log),
            stall_method: "textDocument/didChange",
            release: Some(release_rx),
        });

        let writer_fut = gate.call(notification("textDocument/didChange", URI));
        let color_fut = gate.call(notification("textDocument/documentColor", URI));
        let mut writer = tokio_test::task::spawn(writer_fut);
        let mut color = tokio_test::task::spawn(color_fut);

        assert!(color.poll().is_pending());
        assert!(writer.poll().is_pending());
        assert!(color.poll().is_pending());

        release_tx.send(()).expect("didChange is waiting");
        assert!(writer.poll().is_ready());
        assert!(color.is_woken());
        assert!(color.poll().is_ready());
        assert_eq!(
            *log.lock().recover_poison("ingress_order::tests"),
            vec!["change", "reader"]
        );
    }

    #[tokio::test]
    async fn gate_runs_node_text_only_after_preceding_close() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut gate = IngressOrderGate::ordering_only(MockInner {
            log: Arc::clone(&log),
            stall_method: "textDocument/didClose",
            release: Some(release_rx),
        });

        let close_fut = gate.call(notification("textDocument/didClose", URI));
        let node_fut = gate.call(notification("kakehashi/node/text", URI));
        let mut close = tokio_test::task::spawn(close_fut);
        let mut node = tokio_test::task::spawn(node_fut);

        assert!(node.poll().is_pending(), "node/text must wait for didClose");
        assert!(close.poll().is_pending(), "didClose stalls on the oneshot");
        assert!(node.poll().is_pending(), "node/text remains gated");
        release_tx.send(()).expect("didClose is waiting");
        assert!(close.poll().is_ready());
        assert!(node.is_woken());
        assert!(node.poll().is_ready());
        assert_eq!(
            *log.lock().recover_poison("ingress_order::tests"),
            vec!["close", "reader"]
        );
    }

    #[tokio::test]
    async fn gate_runs_node_navigation_only_after_preceding_change() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut gate = IngressOrderGate::ordering_only(MockInner {
            log: Arc::clone(&log),
            stall_method: "textDocument/didChange",
            release: Some(release_rx),
        });

        let change_fut = gate.call(notification("textDocument/didChange", URI));
        let node_fut = gate.call(notification("kakehashi/node/children", URI));
        let mut change = tokio_test::task::spawn(change_fut);
        let mut node = tokio_test::task::spawn(node_fut);

        assert!(
            node.poll().is_pending(),
            "node navigation must wait for didChange"
        );
        assert!(
            change.poll().is_pending(),
            "didChange stalls on the oneshot"
        );
        assert!(node.poll().is_pending(), "node navigation remains gated");
        release_tx.send(()).expect("didChange is waiting");
        assert!(change.poll().is_ready());
        assert!(node.is_woken());
        assert!(node.poll().is_ready());
        assert_eq!(
            *log.lock().recover_poison("ingress_order::tests"),
            vec!["change", "reader"]
        );
    }

    #[tokio::test]
    async fn gate_runs_change_only_after_preceding_open() {
        // open→change race (#374): the handler of a didChange first-polled
        // before didOpen misses the document. With didOpen gated as a writer, it
        // waits for the open's ticket, so its side effects follow the open's.
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut gate = IngressOrderGate::ordering_only(MockInner {
            log: Arc::clone(&log),
            stall_method: "textDocument/didOpen",
            release: Some(release_rx),
        });

        // Wire order: didOpen, then didChange.
        let open_fut = gate.call(notification("textDocument/didOpen", URI));
        let change_fut = gate.call(notification("textDocument/didChange", URI));

        let mut open = tokio_test::task::spawn(open_fut);
        let mut change = tokio_test::task::spawn(change_fut);

        assert!(change.poll().is_pending(), "change gated behind open");
        assert!(open.poll().is_pending(), "open stalls on the oneshot");
        assert!(change.poll().is_pending(), "change still gated");

        release_tx.send(()).expect("open is waiting");
        assert!(open.poll().is_ready());
        assert!(change.is_woken(), "open completion must wake the change");
        assert!(change.poll().is_ready());

        assert_eq!(
            *log.lock().recover_poison("ingress_order::tests"),
            vec!["open", "change"]
        );
    }

    #[tokio::test]
    async fn gate_runs_reopen_only_after_preceding_close() {
        // close→reopen race (#374): a reopen's insert can land before a gated
        // didClose removes the document, after which the close evicts the
        // reopened doc. With didOpen gated as a writer behind didClose, the
        // reopen runs only after the close completes.
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut gate = IngressOrderGate::ordering_only(MockInner {
            log: Arc::clone(&log),
            stall_method: "textDocument/didClose",
            release: Some(release_rx),
        });

        // Wire order: didClose, then didOpen (reopen).
        let close_fut = gate.call(notification("textDocument/didClose", URI));
        let reopen_fut = gate.call(notification("textDocument/didOpen", URI));

        let mut close = tokio_test::task::spawn(close_fut);
        let mut reopen = tokio_test::task::spawn(reopen_fut);

        assert!(reopen.poll().is_pending(), "reopen gated behind close");
        assert!(close.poll().is_pending(), "close stalls on the oneshot");
        assert!(reopen.poll().is_pending(), "reopen still gated");

        release_tx.send(()).expect("close is waiting");
        assert!(close.poll().is_ready());
        assert!(reopen.is_woken(), "close completion must wake the reopen");
        assert!(reopen.poll().is_ready());

        assert_eq!(
            *log.lock().recover_poison("ingress_order::tests"),
            vec!["close", "open"]
        );
    }

    /// Inner mock that records the ingress task-locals **as observed inside the
    /// gated handler future** — the only place they are in scope. This is the
    /// discriminator the behavior-preservation tests cannot give: because the
    /// watermark wait is instantly satisfied in the sync world, an inert
    /// plumbing (task-local never propagating, so the handlers read `None` and
    /// silently skip publish/consume) produces identical observable behavior. A
    /// direct assertion that the handler sees `Some(expected)` is what proves the
    /// plumbing is effective rather than dead scaffolding.
    struct TaskLocalProbe {
        writer_ticket: Arc<std::sync::Mutex<Option<u64>>>,
        reader_tail: Arc<std::sync::Mutex<Option<u64>>>,
    }

    impl Service<Request> for TaskLocalProbe {
        type Response = Option<Response>;
        type Error = std::convert::Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: Request) -> Self::Future {
            let writer_ticket = Arc::clone(&self.writer_ticket);
            let reader_tail = Arc::clone(&self.reader_tail);
            // Read the task-locals *inside* the returned future: the gate scopes
            // them around this future when it is awaited, not around `call`.
            Box::pin(async move {
                *writer_ticket.lock().recover_poison("TaskLocalProbe") = current_writer_ticket();
                *reader_tail.lock().recover_poison("TaskLocalProbe") = current_reader_tail();
                Ok(None)
            })
        }
    }

    #[tokio::test]
    async fn gate_propagates_writer_ticket_into_the_handler() {
        let writer_ticket = Arc::new(std::sync::Mutex::new(None));
        let reader_tail = Arc::new(std::sync::Mutex::new(None));
        let mut gate = IngressOrderGate::ordering_only(TaskLocalProbe {
            writer_ticket: Arc::clone(&writer_ticket),
            reader_tail: Arc::clone(&reader_tail),
        });

        // The first writer for the document is ticket 1; the handler must see it.
        gate.call(notification("textDocument/didChange", URI))
            .await
            .unwrap();

        assert_eq!(
            *writer_ticket.lock().recover_poison("ingress_order::tests"),
            Some(1),
            "the writer handler must observe its ingress ticket, not None (inert plumbing)"
        );
        assert_eq!(
            *reader_tail.lock().recover_poison("ingress_order::tests"),
            None,
            "a writer handler is not a reader and sees no reader tail"
        );
    }

    #[tokio::test]
    async fn gate_propagates_reader_tail_into_the_handler() {
        let writer_ticket = Arc::new(std::sync::Mutex::new(None));
        let reader_tail = Arc::new(std::sync::Mutex::new(None));
        let mut gate = IngressOrderGate::ordering_only(TaskLocalProbe {
            writer_ticket: Arc::clone(&writer_ticket),
            reader_tail: Arc::clone(&reader_tail),
        });

        // A writer issues ticket 1, then a reader follows on the wire: the reader
        // handler must observe tail ticket 1 (so it can wait the watermark to it).
        gate.call(notification("textDocument/didChange", URI))
            .await
            .unwrap();
        gate.call(notification("textDocument/semanticTokens/full", URI))
            .await
            .unwrap();

        assert_eq!(
            *reader_tail.lock().recover_poison("ingress_order::tests"),
            Some(1),
            "the reader handler must observe the tail ticket, not None (inert plumbing)"
        );
        assert_eq!(
            *writer_ticket.lock().recover_poison("ingress_order::tests"),
            None,
            "a reader handler is not a writer and sees no writer ticket"
        );
    }

    fn request(method: &'static str, id: i64) -> Request {
        Request::build(method)
            .params(serde_json::json!({ "textDocument": { "uri": URI } }))
            .id(id)
            .finish()
    }

    /// Answers a request with what `handler` returns.
    struct Answering<H>(H);

    impl<H, F> Service<Request> for Answering<H>
    where
        H: FnMut() -> F,
        F: Future<Output = serde_json::Value> + Send + 'static,
    {
        type Response = Option<Response>;
        type Error = std::convert::Infallible;
        type Future = Handling<Self::Response, Self::Error>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: Request) -> Self::Future {
            let answer = (self.0)();
            Box::pin(async move {
                let result = answer.await;
                Ok(req.id().map(|id| Response::from_ok(id.clone(), result)))
            })
        }
    }

    async fn answer(
        handling: Handling<Option<Response>, std::convert::Infallible>,
    ) -> serde_json::Value {
        let response = handling.await.unwrap().expect("a request is answered");
        response.result().expect("not an error").clone()
    }

    #[tokio::test]
    async fn a_request_reads_the_text_before_the_edit_behind_it() {
        let text = Arc::new(std::sync::Mutex::new("old"));
        let mut gate = IngressOrderGate::ordering_only(Answering({
            let text = Arc::clone(&text);
            move || {
                let text = Arc::clone(&text);
                async move {
                    let read = *text.lock().unwrap();
                    tokio::task::yield_now().await;
                    serde_json::json!(read)
                }
            }
        }));

        let ungated = gate.call(request("textDocument/hover", 1));
        let reader = gate.call(request("textDocument/formatting", 2));
        let _edit = gate.call(notification("textDocument/didChange", URI));
        *text.lock().unwrap() = "new";

        assert_eq!(answer(ungated).await, "old");
        assert_eq!(answer(reader).await, "old");
    }

    /// The same with the gate changing the text itself.
    #[tokio::test]
    async fn requests_around_an_edit_read_the_text_of_their_place() {
        let (service, _socket) = tower_lsp_server::LspService::new(crate::lsp::Kakehashi::new);
        let ingress = service.inner().text_ingress();
        let uri = url::Url::parse(URI).unwrap();
        ingress.open(&uri, "old".to_string(), 1, None, None);
        let reader = Arc::new(service.inner().text_ingress());
        let mut gate = IngressOrderGate::build(
            Answering(move || {
                let (reader, uri) = (Arc::clone(&reader), uri.clone());
                async move { serde_json::json!(&*reader.current_text(&uri).unwrap().text) }
            }),
            Some(ingress),
            64,
        );

        let before = gate.call(request("textDocument/hover", 1));
        let _edit = gate.call(
            Request::build("textDocument/didChange")
                .params(serde_json::json!({
                    "textDocument": { "uri": URI, "version": 2 },
                    "contentChanges": [{ "text": "new" }]
                }))
                .finish(),
        );
        let after = gate.call(request("textDocument/hover", 2));

        assert_eq!(answer(before).await, "old");
        assert_eq!(answer(after).await, "new");
    }

    /// The first step runs outside the transport's poll, but inside everything
    /// that the middleware sets up for a handler.
    #[tokio::test]
    async fn the_first_step_sees_the_task_locals_of_the_message() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut gate =
            IngressOrderGate::ordering_only(crate::lsp::RequestIdCapture::new(Answering({
                let seen = Arc::clone(&seen);
                move || {
                    let seen = Arc::clone(&seen);
                    async move {
                        let locals = (
                            crate::lsp::current_upstream_id(),
                            current_reader_tail(),
                            current_writer_ticket(),
                        );
                        seen.lock().unwrap().push(locals);
                        serde_json::Value::Null
                    }
                }
            })));

        let _writer = gate.call(notification("textDocument/didSave", URI));
        let _reader = gate.call(request("textDocument/formatting", 7));
        let _ungated = gate.call(request("textDocument/hover", 8));
        assert!(seen.lock().unwrap().is_empty(), "nothing starts by itself");
        let _edit = gate.call(notification("textDocument/didChange", URI));

        let id = |id| Some(crate::lsp::bridge::UpstreamId::Number(id));
        assert_eq!(
            *seen.lock().unwrap(),
            [
                (None, None, Some(1)),
                (id(7), Some(1), None),
                (id(8), None, None)
            ],
            "in the order of the messages"
        );
    }

    /// Two requests wait for a lock that is handed on in the order they asked for
    /// it. If the second asked for it before it had a slot, it would be given the
    /// lock without being polled, and the first would wait for it forever.
    #[tokio::test]
    async fn an_edit_does_not_start_a_request_without_a_slot() {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut gate = IngressOrderGate::build(
            Answering({
                let (lock, started) = (Arc::clone(&lock), Arc::clone(&started));
                move || {
                    let (lock, started) = (Arc::clone(&lock), Arc::clone(&started));
                    async move {
                        started.fetch_add(1, Ordering::Relaxed);
                        drop(lock.lock().await);
                        drop(lock.lock().await);
                        serde_json::Value::Null
                    }
                }
            }),
            None,
            1,
        );
        let held = lock.lock().await;
        let first = gate.call(request("textDocument/hover", 1));
        let second = gate.call(request("textDocument/hover", 2));
        let edit = gate.call(notification("textDocument/didChange", URI));
        assert_eq!(started.load(Ordering::Relaxed), 1);
        drop(held);

        // As the transport with one slot does.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            answer(first).await;
            answer(second).await;
            edit.await.unwrap();
        })
        .await
        .expect("the requests block each other");

        let _third = gate.call(request("textDocument/hover", 3));
        let _edit = gate.call(notification("textDocument/didChange", URI));
        assert_eq!(started.load(Ordering::Relaxed), 4, "the slot is free again");
    }

    #[tokio::test]
    async fn a_message_that_the_transport_runs_keeps_its_slot() {
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut gate = IngressOrderGate::build(
            Answering({
                let started = Arc::clone(&started);
                move || {
                    let started = Arc::clone(&started);
                    async move {
                        started.fetch_add(1, Ordering::Relaxed);
                        std::future::pending().await
                    }
                }
            }),
            None,
            1,
        );
        let mut running = gate.call(request("textDocument/hover", 1));
        assert!(futures::poll!(running.as_mut()).is_pending());

        let _waiting = gate.call(request("textDocument/hover", 2));
        let _edit = gate.call(notification("textDocument/didChange", URI));

        assert_eq!(started.load(Ordering::Relaxed), 1);
    }

    /// A message that arrived without a slot can have one by the time of the edit.
    /// Starting only those behind it would swap two changes of the settings.
    #[tokio::test]
    async fn an_edit_does_not_pass_over_a_message_that_got_a_slot_later() {
        let started = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut next = 0;
        let mut gate = IngressOrderGate::build(
            Answering({
                let started = Arc::clone(&started);
                move || {
                    next += 1;
                    let (started, id) = (Arc::clone(&started), next);
                    async move {
                        started.lock().unwrap().push(id);
                        serde_json::Value::Null
                    }
                }
            }),
            None,
            2,
        );
        let first = gate.call(request("textDocument/hover", 1));
        let second = gate.call(request("textDocument/hover", 2));
        let _without_slot = gate.call(request("textDocument/hover", 3));
        first.await.unwrap();
        second.await.unwrap();
        let _behind = gate.call(request("textDocument/hover", 4));
        let _edit = gate.call(notification("textDocument/didChange", URI));

        assert_eq!(*started.lock().unwrap(), [1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn every_message_of_a_burst_starts() {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut gate = IngressOrderGate::build(
            Answering({
                let (lock, started) = (Arc::clone(&lock), Arc::clone(&started));
                move || {
                    let (lock, started) = (Arc::clone(&lock), Arc::clone(&started));
                    async move {
                        drop(lock.lock().await);
                        started.fetch_add(1, Ordering::Relaxed);
                        serde_json::Value::Null
                    }
                }
            }),
            None,
            1000,
        );

        let burst: Vec<_> = (0..1000)
            .map(|id| gate.call(request("textDocument/hover", id)))
            .collect();
        let _edit = gate.call(notification("textDocument/didChange", URI));

        assert_eq!(started.load(Ordering::Relaxed), burst.len());
    }

    struct Waiting {
        cancels: crate::lsp::CancelForwarder,
        worked: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl tower_lsp_server::LanguageServer for Waiting {
        async fn initialize(
            &self,
            _: tower_lsp_server::ls_types::InitializeParams,
        ) -> tower_lsp_server::jsonrpc::Result<tower_lsp_server::ls_types::InitializeResult>
        {
            Ok(Default::default())
        }

        async fn shutdown(&self) -> tower_lsp_server::jsonrpc::Result<()> {
            Ok(())
        }

        /// Subscribes to its cancellation before it does any work, as the real
        /// handlers do. Waits forever on a document of that name.
        async fn hover(
            &self,
            params: tower_lsp_server::ls_types::HoverParams,
        ) -> tower_lsp_server::jsonrpc::Result<Option<tower_lsp_server::ls_types::Hover>> {
            let id = crate::lsp::current_upstream_id().expect("the request's id");
            let mut cancelled = self.cancels.subscribe(id).expect("the only subscriber");
            if cancelled.try_recv().is_ok() {
                return Err(tower_lsp_server::jsonrpc::Error::request_cancelled());
            }
            self.worked.fetch_add(1, Ordering::Relaxed);
            let uri = params.text_document_position_params.text_document.uri;
            if uri.as_str().ends_with("forever") {
                std::future::pending::<()>().await;
            }
            Ok(None)
        }
    }

    type Client = crate::lsp::RequestIdCapture<tower_lsp_server::LspService<Waiting>>;

    /// An initialized server, and how many of its requests did any work.
    async fn waiting_server() -> (
        IngressOrderGate<Client>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let pool = Arc::new(crate::lsp::LanguageServerPool::new());
        let cancels = crate::lsp::CancelForwarder::new(pool);
        let (service, _socket) = tower_lsp_server::LspService::new(|_| Waiting {
            cancels: cancels.clone(),
            worked: Arc::default(),
        });
        let worked = Arc::clone(&service.inner().worked);
        let mut gate = IngressOrderGate::ordering_only(
            crate::lsp::RequestIdCapture::with_cancel_forwarder(service, cancels),
        );
        let initialize = Request::build("initialize")
            .params(serde_json::json!({ "capabilities": {} }))
            .id(0)
            .finish();
        gate.call(initialize).await.unwrap();
        (gate, worked)
    }

    fn hover(uri: &str, id: i64) -> Request {
        Request::build("textDocument/hover")
            .params(serde_json::json!({
                "textDocument": { "uri": uri },
                "position": { "line": 0, "character": 0 }
            }))
            .id(id)
            .finish()
    }

    fn cancel(id: i64) -> Request {
        Request::build("$/cancelRequest")
            .params(serde_json::json!({ "id": id }))
            .finish()
    }

    /// The first step can take long in a large document. A client that cancels
    /// each request when it sends the next one must not pay for all of them.
    #[tokio::test]
    async fn an_edit_does_not_make_a_cancelled_request_work() {
        let (mut gate, worked) = waiting_server().await;

        let cancelled = gate.call(hover("file:///forever", 1));
        let cancel = gate.call(cancel(1));
        let _wanted = gate.call(hover("file:///forever", 2));
        let _edit = gate.call(notification("textDocument/didChange", URI));

        assert_eq!(worked.load(Ordering::Relaxed), 1);
        cancel.await.unwrap();
        let response = cancelled.await.unwrap().expect("answered");
        assert_eq!(
            response.error().map(|error| error.code),
            Some(tower_lsp_server::jsonrpc::ErrorCode::RequestCancelled)
        );
    }

    /// Polling it again with a waker that does nothing would lose its wakeup.
    #[tokio::test]
    async fn an_edit_leaves_a_message_alone_that_the_transport_has_polled() {
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let mut released = Some(released);
        let mut gate = IngressOrderGate::ordering_only(Answering({
            let polls = Arc::clone(&polls);
            move || {
                let (polls, released) = (Arc::clone(&polls), released.take());
                async move {
                    if let Some(mut released) = released {
                        std::future::poll_fn(|cx| {
                            polls.fetch_add(1, Ordering::Relaxed);
                            Pin::new(&mut released).poll(cx).map(|_| ())
                        })
                        .await;
                    }
                    serde_json::Value::Null
                }
            }
        }));

        let mut request = tokio_test::task::spawn(gate.call(request("textDocument/hover", 1)));
        assert!(request.poll().is_pending());
        let _edit = gate.call(notification("textDocument/didChange", URI));

        assert_eq!(polls.load(Ordering::Relaxed), 1);
        release.send(()).unwrap();
        assert!(request.is_woken());
        assert!(request.poll().is_ready());
    }

    /// `$/cancelRequest` when the transport has not polled the request itself yet.
    #[tokio::test]
    async fn a_request_that_an_edit_started_can_be_cancelled() {
        let (mut gate, _) = waiting_server().await;

        let waiting = gate.call(hover("file:///forever", 1));
        let done = gate.call(hover("file:///at-once", 2));
        let _edit = gate.call(notification("textDocument/didChange", URI));
        gate.call(cancel(1)).await.unwrap();
        gate.call(cancel(2)).await.unwrap();

        let cancelled = waiting.await.unwrap().expect("answered");
        assert_eq!(
            cancelled.error().map(|error| error.code),
            Some(tower_lsp_server::jsonrpc::ErrorCode::RequestCancelled)
        );
        let done = done.await.unwrap().expect("answered");
        assert!(done.is_ok(), "it was finished before the cancel arrived");
        // Its id is free again.
        let again = gate.call(hover("file:///at-once", 2)).await.unwrap();
        assert!(again.expect("answered").is_ok());
    }
}
