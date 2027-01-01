//! Changing the stored text in the order the client's messages arrive.
//!
//! The ingress gate calls this synchronously for every document notification,
//! before the message's handler and any later message, so a request finds the text
//! with every edit that was sent before it. Only what is behind a `didOpen` that
//! cannot store its text yet has to wait for that. Handlers keep the work that has
//! to wait for something.
//! A handler that runs without the gate (one-shot CLI, unit tests) finds that
//! nothing was done on arrival and does the same step itself.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Deserialize;
use tower_lsp_server::jsonrpc::Request;
use tower_lsp_server::ls_types::{
    DidChangeTextDocumentParams, DidOpenTextDocumentParams, TextDocumentContentChangeEvent, Uri,
};
use ulid::Ulid;
use url::Url;

use super::reparse_loop::ReparseLoop;
use super::{Kakehashi, uri_to_url};
use crate::document::DocumentStore;
use crate::error::LockResultExt;
use crate::language::node_tracker::{EditInfo, NodeTracker};
use crate::lsp::bridge::BridgeCoordinator;
use crate::lsp::debounced_diagnostics::DebouncedDiagnosticsManager;
use crate::lsp::synthetic_diagnostics::SyntheticDiagnosticsManager;
use crate::lsp::text_sync::apply_content_changes_with_edits;

/// What an applied edit leaves to the `didChange` handler.
pub(crate) struct AppliedEdit {
    /// Nodes the edit removed. Their virtual documents are to be closed.
    pub(crate) invalidated: Vec<Ulid>,
}

/// The document as it was when its `didSave` arrived.
#[derive(Clone)]
pub(crate) struct SavedText {
    pub(crate) text: Arc<str>,
    pub(crate) incarnation: u64,
    pub(crate) content_version: u64,
}

/// Filled once the message took effect; stays empty when the document was not
/// open, or when the open before it ended without storing its text. The handler
/// starts after that point, so it never has to wait for it.
type Slot<T> = Arc<OnceLock<T>>;

/// What the gate hands from a message's arrival to its handler.
pub(crate) enum Arrival {
    Open { _guard: PendingOpenGuard },
    Change(Slot<AppliedEdit>),
    Save(Slot<SavedText>),
}

tokio::task_local! {
    static ARRIVAL: Arrival;
}

impl Arrival {
    /// Run a handler with access to what happened when its message arrived.
    pub(crate) async fn scope<F: Future>(self, handler: F) -> F::Output {
        ARRIVAL.scope(self, handler).await
    }
}

/// The edit behind the running `didChange`; `None` outside the gate.
pub(crate) fn change_on_arrival() -> Option<Slot<AppliedEdit>> {
    ARRIVAL
        .try_with(|arrival| match arrival {
            Arrival::Change(slot) => Some(Arc::clone(slot)),
            _ => None,
        })
        .ok()
        .flatten()
}

/// The text behind the running `didSave`; `None` outside the gate.
pub(crate) fn save_on_arrival() -> Option<Slot<SavedText>> {
    ARRIVAL
        .try_with(|arrival| match arrival {
            Arrival::Save(slot) => Some(Arc::clone(slot)),
            _ => None,
        })
        .ok()
        .flatten()
}

/// A message that arrived behind a `didOpen` whose text is not stored yet.
enum Queued {
    Change {
        changes: Vec<TextDocumentContentChangeEvent>,
        version: i32,
        ticket: u64,
        slot: Slot<AppliedEdit>,
    },
    Save(Slot<SavedText>),
}

struct PendingOpen {
    ticket: u64,
    queued: Vec<Queued>,
}

/// The `didOpen`s that arrived but have not stored their text.
///
/// An open cannot store it on arrival: the previous lifetime of the document
/// may still be closing, and that teardown awaits. Until then the open's text
/// is not there to edit, so what follows it queues up here.
#[derive(Default)]
pub(crate) struct PendingOpens(Mutex<HashMap<Url, VecDeque<PendingOpen>>>);

/// Removes a pending open whose handler ended without storing the text.
pub(crate) struct PendingOpenGuard {
    pending: Arc<PendingOpens>,
    uri: Url,
    ticket: u64,
}

impl Drop for PendingOpenGuard {
    fn drop(&mut self) {
        let mut pending = self
            .pending
            .0
            .lock()
            .recover_poison("PendingOpenGuard::drop");
        take_pending(&mut pending, &self.uri, self.ticket);
    }
}

fn take_pending(
    pending: &mut HashMap<Url, VecDeque<PendingOpen>>,
    uri: &Url,
    ticket: u64,
) -> Option<PendingOpen> {
    let opens = pending.get_mut(uri)?;
    let index = opens.iter().position(|open| open.ticket == ticket)?;
    let open = opens.remove(index);
    if opens.is_empty() {
        pending.remove(uri);
    }
    open
}

/// The synchronous half of the document notifications: everything that must
/// change together with the text.
pub struct TextIngress {
    documents: Arc<DocumentStore>,
    bridge: Arc<BridgeCoordinator>,
    debounced_diagnostics: Arc<DebouncedDiagnosticsManager>,
    synthetic_diagnostics: Arc<SyntheticDiagnosticsManager>,
    reparse: Arc<ReparseLoop>,
    pending: Arc<PendingOpens>,
}

impl TextIngress {
    pub(crate) fn new(server: &Kakehashi) -> Self {
        Self {
            documents: Arc::clone(&server.documents),
            bridge: Arc::clone(&server.bridge),
            debounced_diagnostics: Arc::clone(&server.debounced_diagnostics),
            synthetic_diagnostics: Arc::clone(&server.synthetic_diagnostics),
            reparse: Arc::new(server.reparse_loop()),
            pending: Arc::clone(&server.pending_opens),
        }
    }

    /// Let a document notification take effect. `ticket` is its place among
    /// the notifications of the document. `None` for a message that does not
    /// concern the text, or one that is malformed and never gets to a handler.
    ///
    /// A message behind a `shutdown` gets to no handler either, but still changes
    /// the text. Nobody can read that any more: every later request is refused,
    /// and the reparse loop stops.
    pub(crate) fn arrive(&self, request: &Request, ticket: u64) -> Option<Arrival> {
        if request.id().is_some() {
            // Sent as a request, which these methods are not.
            return None;
        }
        match request.method() {
            "textDocument/didOpen" => {
                // The server rejects an open that it cannot decode. If the
                // document is open already, the edits behind it still count, so
                // they must not queue up for a text that never comes.
                let params = DidOpenTextDocumentParams::deserialize(request.params()?).ok()?;
                let uri = uri_to_url(&params.text_document.uri).ok()?;
                Some(Arrival::Open {
                    _guard: self.expect_open(uri, ticket),
                })
            }
            "textDocument/didChange" => {
                // From the borrowed value: cloning it would copy a full text once
                // more.
                let params = DidChangeTextDocumentParams::deserialize(request.params()?).ok()?;
                let uri = uri_to_url(&params.text_document.uri).ok()?;
                let slot = Slot::default();
                let queued = Queued::Change {
                    changes: params.content_changes,
                    version: params.text_document.version,
                    ticket,
                    slot: Arc::clone(&slot),
                };
                self.queue_or_run(&uri, queued);
                Some(Arrival::Change(slot))
            }
            "textDocument/didSave" => {
                let uri = document_uri(request)?;
                let slot = Slot::default();
                self.queue_or_run(&uri, Queued::Save(Arc::clone(&slot)));
                Some(Arrival::Save(slot))
            }
            _ => None,
        }
    }

    fn expect_open(&self, uri: Url, ticket: u64) -> PendingOpenGuard {
        self.pending
            .0
            .lock()
            .recover_poison("TextIngress::expect_open")
            .entry(uri.clone())
            .or_default()
            .push_back(PendingOpen {
                ticket,
                queued: Vec::new(),
            });
        PendingOpenGuard {
            pending: Arc::clone(&self.pending),
            uri,
            ticket,
        }
    }

    /// Only an open can be waited for. Behind a close that still waits, without an
    /// open in between, the protocol allows no edit. One that comes anyway fits
    /// the text there is, and the close drops both.
    fn queue_or_run(&self, uri: &Url, message: Queued) {
        {
            let mut pending = self
                .pending
                .0
                .lock()
                .recover_poison("TextIngress::queue_or_run");
            if let Some(open) = pending.get_mut(uri).and_then(VecDeque::back_mut) {
                open.queued.push(message);
                return;
            }
        }
        self.run(uri, message);
    }

    fn run(&self, uri: &Url, message: Queued) {
        match message {
            Queued::Change {
                changes,
                version,
                ticket,
                slot,
            } => {
                if let Some(applied) = self.apply_change(uri, changes, version, Some(ticket)) {
                    let _ = slot.set(applied);
                }
            }
            Queued::Save(slot) => {
                if let Some(saved) = self.current_text(uri) {
                    let _ = slot.set(saved);
                }
            }
        }
    }

    /// Store the text of a `didOpen` and let what arrived behind it take
    /// effect. Returns the document's new incarnation. The caller holds the
    /// document's side effect lock, so the previous lifetime is torn down.
    pub(crate) fn open(
        &self,
        uri: &Url,
        text: String,
        version: i32,
        language_id: Option<String>,
        ticket: Option<u64>,
    ) -> u64 {
        // Held to the end: a message arriving meanwhile must not get ahead of
        // the queued ones.
        let mut pending = self.pending.0.lock().recover_poison("TextIngress::open");
        let incarnation = self
            .documents
            .open(uri.clone(), text, version, language_id, None);
        self.bridge.open_tracker_incarnation(uri, incarnation);
        if let Some(open) = ticket.and_then(|ticket| take_pending(&mut pending, uri, ticket)) {
            for message in open.queued {
                self.run(uri, message);
            }
        }
        incarnation
    }

    /// Tell the bridge which version `uri` was edited to. A prepared answer
    /// arriving from now on is judged against a host text its regions' latest
    /// texts may not describe yet.
    ///
    /// The bridge keeps this only for a lifetime it knows. An edit that took
    /// effect before the bridge opened the lifetime has to be noted again
    /// afterwards. Gated first: a pool preparing nothing keeps nothing, and
    /// typing there pays no document lookup for it.
    pub(crate) fn note_edit_for_prepared_answers(&self, uri: &Url) {
        if self.bridge.pool().prepares()
            && let Some(document) = self.documents.get(uri)
        {
            self.bridge.pool().note_host_edited(
                uri,
                document.incarnation(),
                document.content_version(),
            );
        }
    }

    pub(crate) fn current_text(&self, uri: &Url) -> Option<SavedText> {
        self.documents.get(uri).map(|document| SavedText {
            text: document.text_arc(),
            incarnation: document.incarnation(),
            content_version: document.content_version(),
        })
    }

    /// The revision that the text of a save has by now. `None` when the document
    /// is gone, as when the save arrived while the close before it still waited.
    pub(crate) fn saved_revision(&self, uri: &Url, saved: &SavedText) -> Option<SavedText> {
        let current = self.current_text(uri)?;
        // A settings reload gives the same text a new version. An edit always
        // stores a new text, even if it reads the same.
        let is_unedited = Arc::ptr_eq(&current.text, &saved.text);
        Some(if is_unedited { current } else { saved.clone() })
    }

    /// Apply one `didChange` to the stored text and to the tracked nodes, stop
    /// the work it makes obsolete and schedule the reparse. `None` when the
    /// document is not open.
    ///
    /// The edits of a document must come one after the other: the new text is
    /// computed outside the document's guard, from the text read before.
    pub(crate) fn apply_change(
        &self,
        uri: &Url,
        changes: Vec<TextDocumentContentChangeEvent>,
        version: i32,
        ticket: Option<u64>,
    ) -> Option<AppliedEdit> {
        // Stop both the timer body and any already-registered collection from
        // the previous edit before advancing the document version.
        self.debounced_diagnostics.cancel(uri);
        // A save-triggered pull owns the exact saved incarnation/version. Abort
        // it before changing the document. The task can still finish the step it
        // is running right now; the later post-parse debounce installs the
        // replacement.
        self.synthetic_diagnostics.remove_document(uri);

        // `text_arc()` is a refcount bump, not a full copy of the pre-edit
        // text — cheap on every keystroke (#498).
        let old_text = self.documents.get(uri)?.text_arc();
        let (text, edits) = apply_content_changes_with_edits(&old_text, changes);

        // lazy-node-identity-tracking: move or end the tracked ids. The
        // client's own edits are precise; a full document sync carries none,
        // so they are derived from a comparison of the texts.
        let node_edits = if edits.is_empty() {
            NodeTracker::edits_between(&old_text, &text)
        } else {
            edits.iter().map(EditInfo::from).collect()
        };

        // The content-version bump makes the published snapshot non-current:
        // current-only readers see no tree until the reparse lands (#342/#374),
        // while `latest_snapshot` readers keep serving the stale-but-consistent
        // snapshot. The pre-edit tree is NOT discarded: `edits` are logged so
        // the off-ingress reparse can replay them onto the published tree and
        // parse incrementally. A full-text sync (`edits` empty) forbids seeding
        // and parses from scratch (#348).
        let invalidated = self.documents.change(uri, text, version, &edits, || {
            // A task still waiting for downstream readiness has not registered
            // its virtual document yet, so closing the documents of removed
            // regions would miss it, and it could open one that no parse will
            // ever own. Under the guard, because a running pass that registers
            // such tasks reads the version afterwards: it either registered
            // them before this, or it sees the new version and drops them.
            self.bridge.cancel_eager_open(uri);
            self.bridge.apply_input_edits(uri, &node_edits)
        })?;
        self.note_edit_for_prepared_answers(uri);
        self.reparse.schedule(uri.clone(), ticket);
        Some(AppliedEdit { invalidated })
    }
}

fn document_uri(request: &Request) -> Option<Url> {
    let raw = request.params()?["textDocument"]["uri"].as_str()?;
    uri_to_url(&raw.parse::<Uri>().ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WorkspaceSettings;
    use crate::lsp::IngressOrderGate;
    use futures::StreamExt;
    use serde_json::{Value, json};
    use tower::Service;
    use tower_lsp_server::LspService;

    /// The server behind the real gate, with one document's messages.
    struct Session {
        gate: IngressOrderGate<LspService<Kakehashi>>,
        ingress: Arc<TextIngress>,
        languages: Arc<crate::language::LanguageCoordinator>,
        uri: Url,
    }

    type Running = <IngressOrderGate<LspService<Kakehashi>> as Service<Request>>::Future;

    impl Session {
        async fn start() -> Self {
            Self::start_with(Kakehashi::new).await
        }

        async fn start_with(server: impl FnOnce(tower_lsp_server::Client) -> Kakehashi) -> Self {
            let (service, mut socket) = LspService::new(server);
            // The handlers log to the client, which has to take the messages.
            tokio::spawn(async move { while socket.next().await.is_some() {} });
            let settings = std::sync::Arc::clone(&service.inner().settings_manager);
            let languages = Arc::clone(&service.inner().language);
            let ingress = service.inner().text_ingress();
            let mut gate = IngressOrderGate::new(service, ingress, 64);
            let ingress = gate.text_for_test();
            gate.call(
                Request::build("initialize")
                    .params(json!({ "capabilities": {} }))
                    .id(1)
                    .finish(),
            )
            .await
            .unwrap();
            settings.apply_settings(WorkspaceSettings {
                auto_install: false,
                ..Default::default()
            });
            Self {
                gate,
                ingress,
                languages,
                uri: Url::parse("file:///test/text-ingress.txt").unwrap(),
            }
        }

        fn send(&mut self, method: &'static str, mut params: Value) -> Running {
            params["textDocument"]["uri"] = json!(self.uri.as_str());
            self.gate
                .call(Request::build(method).params(params).finish())
        }

        fn open(&mut self, text: &str) -> Running {
            self.send(
                "textDocument/didOpen",
                json!({ "textDocument": { "languageId": "plaintext", "version": 1, "text": text } }),
            )
        }

        /// Replace the first `old` characters.
        fn edit(&mut self, old: usize, new: &str) -> Running {
            self.send(
                "textDocument/didChange",
                json!({
                    "textDocument": { "version": 2 },
                    "contentChanges": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": old }
                        },
                        "text": new
                    }]
                }),
            )
        }

        fn hover(&mut self) -> Running {
            let params = json!({
                "textDocument": { "uri": self.uri.as_str() },
                "position": { "line": 0, "character": 0 }
            });
            self.gate.call(
                Request::build("textDocument/hover")
                    .params(params)
                    .id(2)
                    .finish(),
            )
        }

        fn client_version(&self) -> Option<i32> {
            let document = self.ingress.documents.get(&self.uri)?;
            Some(document.client_version())
        }

        fn text(&self) -> Option<String> {
            let current = self.ingress.current_text(&self.uri)?;
            Some(current.text.to_string())
        }
    }

    /// For a wait that would otherwise be endless if it is wrong.
    async fn within_seconds<F: Future>(waiting: F) -> F::Output {
        tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
            .await
            .expect("still waiting")
    }

    #[tokio::test]
    async fn a_change_is_stored_while_another_task_holds_the_document() {
        let mut session = Session::start().await;
        session.open("first").await.unwrap();
        assert_eq!(session.client_version(), Some(1));
        let lock = session.ingress.documents.side_effect_lock(&session.uri);
        let holder = lock.lock().await;

        let edited = session.edit(5, "second");
        assert_eq!(session.text().as_deref(), Some("second"));

        let synced = session.send(
            "textDocument/didChange",
            json!({ "textDocument": { "version": 3 }, "contentChanges": [{ "text": "third" }] }),
        );
        assert_eq!(session.text().as_deref(), Some("third"));

        drop(holder);
        let (edited, synced) = tokio::join!(edited, synced);
        edited.unwrap();
        synced.unwrap();
        assert_eq!(session.text().as_deref(), Some("third"), "applied once");
        assert_eq!(session.client_version(), Some(3));
    }

    /// Its handler does not run, so nothing would close the documents of regions
    /// that it removes.
    #[tokio::test]
    async fn a_change_sent_as_a_request_leaves_the_text_alone() {
        let mut session = Session::start().await;
        session.open("text").await.unwrap();

        let params = json!({
            "textDocument": { "uri": session.uri.as_str(), "version": 2 },
            "contentChanges": [{ "text": "changed" }]
        });
        let rejected = session.gate.call(
            Request::build("textDocument/didChange")
                .params(params)
                .id(2)
                .finish(),
        );

        assert_eq!(session.text().as_deref(), Some("text"));
        let response = rejected.await.unwrap().expect("a request is answered");
        assert!(response.is_error());
    }

    #[tokio::test]
    async fn a_change_behind_a_reopen_edits_the_reopened_text() {
        let mut session = Session::start().await;
        session.open("old lifetime").await.unwrap();
        let old = session.ingress.current_text(&session.uri).unwrap();
        // The close cannot finish yet, as when it waits for a language server.
        let lock = session.ingress.documents.side_effect_lock(&session.uri);
        let holder = lock.lock().await;

        let close = session.send("textDocument/didClose", json!({}));
        let reopen = session.open("first");
        let edit = session.edit(5, "second");
        let current = session.ingress.current_text(&session.uri).unwrap();
        assert_eq!(&*current.text, "old lifetime");
        assert_eq!(current.content_version, old.content_version);

        let mut request = std::pin::pin!(session.hover());
        assert!(
            futures::poll!(request.as_mut()).is_pending(),
            "the edited text is not there before the reopen"
        );

        drop(holder);
        close.await.unwrap();
        reopen.await.unwrap();
        let reopened = session.ingress.current_text(&session.uri).unwrap();
        assert_eq!(&*reopened.text, "second", "stored together with the open");
        assert_eq!(session.client_version(), Some(2), "of the queued edit");
        assert_ne!(reopened.incarnation, old.incarnation);
        within_seconds(request).await.unwrap();
        edit.await.unwrap();
        assert_eq!(session.text().as_deref(), Some("second"), "applied once");
    }

    /// The edit takes effect together with the open, before the bridge knows the
    /// new lifetime. An answer prepared for the opened text must not pass for
    /// one of the edited text all the same.
    #[tokio::test]
    async fn the_bridge_learns_of_an_edit_that_waited_for_its_open() {
        let pool = Arc::new(crate::lsp::LanguageServerPool::preparing());
        let mut session = Session::start_with(|client| {
            let cancel = crate::lsp::CancelForwarder::new(Arc::clone(&pool));
            Kakehashi::with_cancel_forwarder(client, Arc::clone(&pool), cancel)
        })
        .await;

        let lock = session.ingress.documents.side_effect_lock(&session.uri);
        let holder = lock.lock().await;
        let open = session.open("first");
        let edit = session.edit(5, "second");
        assert_eq!(session.text(), None, "the edit waits for the open");
        drop(holder);
        open.await.unwrap();
        edit.await.unwrap();

        let now = session.ingress.current_text(&session.uri).unwrap();
        assert_eq!(&*now.text, "second");
        let at = |content_version| crate::lsp::bridge::HostRevision {
            incarnation: now.incarnation,
            content_version,
        };
        assert!(pool.host_moved_past(&session.uri, at(now.content_version - 1)));
        assert!(!pool.host_moved_past(&session.uri, at(now.content_version)));
    }

    #[tokio::test]
    async fn an_edit_belongs_to_the_last_of_two_waiting_opens() {
        let mut session = Session::start().await;
        let lock = session.ingress.documents.side_effect_lock(&session.uri);
        let holder = lock.lock().await;

        let messages = [
            session.open("first"),
            session.edit(5, "1st"),
            session.send("textDocument/didClose", json!({})),
            session.open("second"),
            session.edit(6, "2nd"),
        ];
        drop(holder);

        for message in messages {
            message.await.unwrap();
        }
        assert_eq!(session.text().as_deref(), Some("2nd"));
    }

    #[tokio::test]
    async fn a_save_means_the_text_it_arrived_after() {
        let session = Session::start().await;
        let (ingress, uri) = (&session.ingress, &session.uri);
        let message = |method: &'static str, mut params: Value| {
            params["textDocument"]["uri"] = json!(uri.as_str());
            Request::build(method).params(params).finish()
        };
        let edit = |text: &str| {
            message(
                "textDocument/didChange",
                json!({
                    "textDocument": { "version": 2 },
                    "contentChanges": [{ "text": text }]
                }),
            )
        };
        let save = message("textDocument/didSave", json!({}));
        let saved_text = |arrival: &Option<Arrival>| match arrival {
            Some(Arrival::Save(slot)) => slot.get().map(|saved| saved.text.to_string()),
            _ => panic!("a save arrived"),
        };

        // Behind an open that has not stored its text.
        let open = json!({ "textDocument": {
            "languageId": "plaintext", "version": 1, "text": "opened"
        } });
        let _open = ingress.arrive(&message("textDocument/didOpen", open), 1);
        ingress.arrive(&edit("saved early"), 2);
        let early = ingress.arrive(&save, 3);
        ingress.arrive(&edit("edited"), 4);
        assert_eq!(saved_text(&early), None);
        ingress.open(uri, "opened".into(), 1, None, Some(1));
        assert_eq!(saved_text(&early).as_deref(), Some("saved early"));

        // On an open document.
        let late = ingress.arrive(&save, 5);
        ingress.arrive(&edit("edited again"), 6);
        assert_eq!(saved_text(&late).as_deref(), Some("edited"));
        assert_eq!(session.text().as_deref(), Some("edited again"));
    }

    #[tokio::test]
    async fn a_saved_text_outlives_a_reload_but_not_an_edit() {
        let mut session = Session::start().await;
        session.open("text").await.unwrap();
        let revision = |saved: &SavedText| {
            let revision = session.ingress.saved_revision(&session.uri, saved)?;
            Some((revision.incarnation, revision.content_version))
        };
        let current = || session.ingress.current_text(&session.uri).unwrap();

        let saved = current();
        session.ingress.documents.invalidate_all_parses();
        let reloaded = current();
        assert_ne!(reloaded.content_version, saved.content_version);
        assert_eq!(
            revision(&saved),
            Some((reloaded.incarnation, reloaded.content_version))
        );

        let same = saved.text.to_string();
        let edited = session
            .ingress
            .documents
            .apply_edit(&session.uri, same, &[], || ());
        assert!(edited.is_some());
        assert_eq!(
            revision(&saved),
            Some((saved.incarnation, saved.content_version))
        );

        session.ingress.documents.remove(&session.uri);
        assert_eq!(revision(&saved), None);
    }

    #[tokio::test]
    async fn messages_behind_an_open_that_ends_early_do_not_wait_for_it() {
        let mut session = Session::start().await;
        let lock = session.ingress.documents.side_effect_lock(&session.uri);
        let holder = lock.lock().await;
        let open = session.open("opened");
        let edit = session.edit(0, "text");
        let request = session.hover();

        drop(open);
        drop(holder);
        edit.await.unwrap();
        within_seconds(request).await.unwrap();
        assert_eq!(session.text(), None);
        assert!(session.ingress.pending.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_edit_behind_a_rejected_open_changes_the_open_document() {
        let mut session = Session::start().await;
        session.open("first").await.unwrap();

        // The handler of an earlier edit still runs, so the rejection waits.
        let lock = session.ingress.documents.side_effect_lock(&session.uri);
        let holder = lock.lock().await;
        let earlier = session.edit(5, "second");
        // No text.
        let rejected = session.send("textDocument/didOpen", json!({}));
        let edit = session.edit(6, "third");
        drop(holder);
        earlier.await.unwrap();
        let _ = rejected.await;
        edit.await.unwrap();

        assert_eq!(session.text().as_deref(), Some("third"));
    }

    #[tokio::test]
    async fn messages_behind_a_close_leave_no_side_effect_lock_behind() {
        let mut session = Session::start().await;
        session.open("text").await.unwrap();

        // The document is still there when they arrive.
        let lock = session.ingress.documents.side_effect_lock(&session.uri);
        let holder = lock.lock().await;
        let close = session.send("textDocument/didClose", json!({}));
        let save = session.send("textDocument/didSave", json!({}));
        let edit = session.edit(0, "more ");
        drop(holder);
        drop(lock);
        close.await.unwrap();
        save.await.unwrap();
        assert!(!session.ingress.documents.has_side_effect_lock(&session.uri));
        edit.await.unwrap();
        assert!(!session.ingress.documents.has_side_effect_lock(&session.uri));
    }

    /// An edit behind an open is stored with the open's text, before the open has
    /// loaded the language. Its reparse must not settle for the grammar that the
    /// path suggests: the tree of the right one could not replace that one.
    #[test]
    fn an_edit_behind_an_open_waits_for_the_language_of_the_open() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut session = Session::start().await;
            session.uri = Url::parse("file:///test/template.rs").unwrap();
            session
                .languages
                .language_registry_for_parallel()
                .register("rust".into(), tree_sitter_rust::LANGUAGE.into());
            // Languages are loaded on the blocking pool, which waits from here on.
            let (release, held) = std::sync::mpsc::channel::<()>();
            tokio::task::spawn_blocking(move || held.recv());

            let mut open = std::pin::pin!(session.send(
                "textDocument/didOpen",
                json!({ "textDocument": {
                    "languageId": "template", "version": 1, "text": "fn main() {}"
                } }),
            ));
            let _edit = session.edit(2, "pub fn");
            assert!(futures::poll!(open.as_mut()).is_pending());
            assert_eq!(session.text().as_deref(), Some("pub fn main() {}"));
            // No matter whether the edit arrived before the text was stored.
            let _later_edit = session.edit(0, " ");
            let mut request = std::pin::pin!(session.hover());
            assert!(
                futures::poll!(request.as_mut()).is_pending(),
                "there is no answer without the language"
            );

            let documents = Arc::clone(&session.ingress.documents);
            let mut snapshots = documents.subscribe_snapshots(&session.uri).unwrap();
            let published = std::time::Duration::from_millis(500);
            assert!(
                tokio::time::timeout(published, snapshots.changed())
                    .await
                    .is_err(),
                "parsed although the language is not known yet"
            );
            drop(release);
        });
    }
}
