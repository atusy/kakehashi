//! A request sees the edit in front of it. An edit behind a `didOpen` whose text
//! cannot be stored yet is waited for, unless that takes longer than the limit of
//! the wait. The request may see later edits as well.
//!
//! The messages go through [`IngressOrderGate`]. Notifications reach the real
//! handlers. A request is answered at once with the text it finds, so that the
//! tests depend neither on a parser nor on a language server.

use super::*;
use crate::lsp::IngressOrderGate;
use futures::future::{Either, select};
use futures::{FutureExt, StreamExt};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::result::Result;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tower::Service;
use tower_lsp_server::jsonrpc::{ErrorCode, Request, Response, Result as LspResult};
use tower_lsp_server::{LanguageServer, LspService};

const URI: &str = "file:///request-order/edited.txt";
const OTHER_URI: &str = "file:///request-order/other.txt";

type Reply = Pin<Box<dyn Future<Output = Result<Option<Response>, Infallible>> + Send>>;

struct Handlers(Arc<LspService<Kakehashi>>);

impl Service<Request> for Handlers {
    type Response = Option<Response>;
    type Error = Infallible;
    type Future = Reply;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request) -> Reply {
        let service = Arc::clone(&self.0);
        Box::pin(async move {
            let server = service.inner();
            let (method, id, params) = request.into_parts();
            let params = params.unwrap_or_default();
            if let Some(id) = id {
                let uri = params.pointer("/textDocument/uri").and_then(Value::as_str);
                let text = uri.and_then(|uri| text_of(server, uri));
                return Ok(Some(Response::from_ok(id, json!(text))));
            }
            // Like the real router, run no handler when the params are malformed.
            macro_rules! notify {
                ($handler:ident) => {
                    if let Ok(params) = serde_json::from_value(params) {
                        server.$handler(params).await;
                    }
                };
            }
            match method.as_ref() {
                "textDocument/didOpen" => notify!(did_open),
                "textDocument/didChange" => notify!(did_change),
                "textDocument/didSave" => notify!(did_save),
                "textDocument/didClose" => notify!(did_close),
                other => panic!("no handler for {other}"),
            }
            Ok(None)
        })
    }
}

fn text_of(server: &Kakehashi, uri: &str) -> Option<String> {
    let document = server.documents.get(&Url::parse(uri).unwrap())?;
    Some(document.text().to_string())
}

/// An editor's side of the connection. A message is on the wire once the method
/// returns; polling the returned future runs its handler.
struct Editor {
    gate: IngressOrderGate<Handlers>,
    service: Arc<LspService<Kakehashi>>,
    stop_reading: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Editor {
    /// Open each document with the text `old`.
    async fn with_open_documents(uris: &[&str]) -> Self {
        let (service, mut socket) = LspService::new(Kakehashi::new);
        // Unread messages to the editor block the handlers that log.
        let (stop_reading, mut stopped) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            while let Either::Left((Some(_), _)) = select(socket.next(), &mut stopped).await {}
            std::future::pending::<()>().await;
        });
        // Opening a document must not go and install a parser.
        let settings = &service.inner().settings_manager;
        settings.apply_settings(WorkspaceSettings {
            auto_install: false,
            ..Default::default()
        });
        let service = Arc::new(service);
        let text = service.inner().text_ingress();
        let mut editor = Self {
            gate: IngressOrderGate::new(Handlers(Arc::clone(&service)), text, 64),
            service,
            stop_reading: Some(stop_reading),
        };
        for uri in uris {
            editor.open(uri, "old").await.unwrap();
        }
        // The limit of a wait must not run out because the machine is slow.
        tokio::time::pause();
        editor
    }

    fn notify(&mut self, method: &'static str, params: Value) -> Reply {
        self.gate
            .call(Request::build(method).params(params).finish())
    }

    fn open(&mut self, uri: &str, text: &str) -> Reply {
        self.notify(
            "textDocument/didOpen",
            json!({ "textDocument": {
                "uri": uri, "languageId": "text", "version": 1, "text": text
            }}),
        )
    }

    fn edit(&mut self, uri: &str, text: &str) -> Reply {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{ "text": text }]
            }),
        )
    }

    fn save(&mut self, uri: &str) -> Reply {
        self.notify(
            "textDocument/didSave",
            json!({ "textDocument": { "uri": uri } }),
        )
    }

    fn close(&mut self, uri: &str) -> Reply {
        self.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri } }),
        )
    }

    fn request(&mut self, method: &'static str, params: Value) -> Reply {
        self.gate
            .call(Request::build(method).params(params).id(1).finish())
    }

    fn hover(&mut self, uri: &str) -> Reply {
        self.request(
            "textDocument/hover",
            json!({ "textDocument": { "uri": uri } }),
        )
    }

    /// Close `uri`, open it again with the text `reopened`, and edit that to `new`.
    /// While the writes are held, the close cannot end, so the edit has to wait for
    /// the text of the open.
    fn reopen_and_edit(&mut self, uri: &str, new: &str) -> [Reply; 3] {
        [
            self.close(uri),
            self.open(uri, "reopened"),
            self.edit(uri, new),
        ]
    }

    /// Keep the handlers of the writes to `uri` waiting while the guard lives, as
    /// the forwarding of the previous edit or a diagnostic publish does.
    async fn hold_writes(&self, uri: &str) -> impl Drop + use<> {
        let lock = self
            .service
            .inner()
            .documents
            .edit_lock(&Url::parse(uri).unwrap());
        lock.lock_owned().await
    }
}

/// Poll once, as the transport does when it has read the message. Whether the
/// message is dealt with then.
fn poll(reply: &mut Reply) -> bool {
    let Some(done) = reply.now_or_never() else {
        return false;
    };
    *reply = Box::pin(std::future::ready(done));
    true
}

/// The text that a request was answered for. It must not wait any more: the
/// stopped clock would jump to the limit, and the answer could look right then.
fn text(reply: Reply) -> String {
    let answer = reply.now_or_never().expect("the request still waits");
    let response = answer.unwrap().expect("a request is answered");
    let text = response.result().and_then(Value::as_str);
    text.expect("the document is open").to_string()
}

/// Whatever holds the document, and for however long.
#[tokio::test]
async fn a_request_behind_an_edit_sees_the_edited_text() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let held = editor.hold_writes(URI).await;
    let mut edit = editor.edit(URI, "new");
    let request = editor.hover(URI);
    assert!(!poll(&mut edit));

    assert_eq!(text(request), "new");
    drop(held);
    edit.await.unwrap();
    assert_eq!(text(editor.hover(URI)), "new");
}

#[tokio::test]
async fn every_request_that_names_a_document_waits_for_the_edit_before_it() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let _held = editor.hold_writes(URI).await;
    let methods = [
        "textDocument/hover",
        "textDocument/completion",
        "textDocument/onTypeFormatting",
        "textDocument/willSaveWaitUntil",
        "kakehashi/textDocument/someMethod",
    ];
    let document = json!({ "textDocument": { "uri": URI } });

    let _edit = editor.edit(URI, "edited");
    for method in methods {
        let request = editor.request(method, document.clone());
        assert_eq!(text(request), "edited", "{method}");
    }

    let mut queued = editor.reopen_and_edit(URI, "new");
    for message in &mut queued {
        poll(message);
    }

    for method in methods {
        let mut request = editor.request(method, document.clone());
        assert!(!poll(&mut request), "{method} overtook the edit");
    }

    let mut request = editor.request("workspace/symbol", json!({ "query": "" }));
    assert!(
        poll(&mut request),
        "workspace/symbol names no document but waits"
    );
}

#[tokio::test]
async fn a_request_runs_on_the_old_text_when_the_edit_stays_blocked() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let _held = editor.hold_writes(URI).await;
    let _queued = editor.reopen_and_edit(URI, "new");
    let mut request = editor.hover(URI);

    poll(&mut request);
    tokio::time::advance(Duration::from_millis(199)).await;
    assert!(!poll(&mut request), "gave up too early");
    tokio::time::advance(Duration::from_millis(2)).await;
    assert!(
        poll(&mut request),
        "a request must not wait longer than 200 ms for an edit"
    );

    assert_eq!(text(request), "old");
}

/// The server polls a limited number of messages at a time. A request that had to
/// queue for that must not wait for the full limit after its turn has come.
#[tokio::test]
async fn the_limit_counts_from_the_arrival_of_the_request() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let _held = editor.hold_writes(URI).await;
    let _queued = editor.reopen_and_edit(URI, "new");
    let mut request = editor.hover(URI);

    tokio::time::advance(Duration::from_millis(201)).await;

    assert!(poll(&mut request), "the limit starts with the first poll");
}

#[tokio::test]
async fn an_edit_that_ends_without_being_applied_releases_the_request() {
    let mut editor = Editor::with_open_documents(&[URI]).await;

    let _malformed = editor.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": URI } }),
    );
    let mut request = editor.hover(URI);
    assert!(poll(&mut request), "waits for a malformed didChange");

    let cancelled = editor.edit(URI, "new");
    let mut request = editor.hover(URI);
    drop(cancelled);
    assert!(poll(&mut request), "waits for a cancelled didChange");

    // The open ends before it stored a text that the edit could change.
    let held = editor.hold_writes(URI).await;
    let [close, open, edit] = editor.reopen_and_edit(URI, "new");
    let mut request = editor.hover(URI);
    drop(open);
    drop(held);
    close.await.unwrap();
    assert!(!poll(&mut request));
    edit.await.unwrap();
    assert!(poll(&mut request), "still waits for an edit that is lost");
}

/// `didOpen` logs to the editor after it stored the text and applied the edits
/// behind it, and is stuck there while the editor reads nothing. The text is up to
/// date by then, so that must wake the request; the end of the handler or of the
/// limit would do so too late.
#[tokio::test]
async fn applying_the_edit_wakes_the_request_while_the_handler_still_runs() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    editor.stop_reading.take();

    for n in 0..20 {
        let new = format!("new{n}");
        let held = editor.hold_writes(URI).await;
        let [mut close, mut open, _edit] = editor.reopen_and_edit(URI, &new);
        let mut request = tokio_test::task::spawn(editor.hover(URI));
        poll(&mut close);
        poll(&mut open);
        assert!(request.poll().is_pending());
        drop(held);
        let mut polls = 0;
        while !(poll(&mut close) && poll(&mut open)) {
            assert!(polls < 1000, "the edit is not applied");
            polls += 1;
            if text_of(editor.service.inner(), URI).as_ref() == Some(&new) {
                assert!(request.is_woken(), "waits for more than the edit");
                assert_eq!(text(request.into_inner()), new);
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    panic!("no didOpen got stuck");
}

#[tokio::test]
async fn a_request_does_not_wait_for_an_edit_that_arrives_after_it() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let _held = editor.hold_writes(URI).await;
    let mut request = editor.hover(URI);
    let mut edit = editor.edit(URI, "new");
    poll(&mut edit);

    assert!(poll(&mut request));
    assert_eq!(text(request), "old");
}

#[tokio::test]
async fn a_request_does_not_wait_for_an_edit_of_another_document() {
    let mut editor = Editor::with_open_documents(&[URI, OTHER_URI]).await;
    let _held = editor.hold_writes(OTHER_URI).await;
    let mut edit = editor.edit(OTHER_URI, "new");
    let mut request = editor.hover(URI);
    poll(&mut edit);

    assert!(poll(&mut request));
}

#[tokio::test]
async fn a_request_does_not_wait_for_a_save_after_the_last_edit() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    editor.edit(URI, "new").await.unwrap();
    let _held = editor.hold_writes(URI).await;
    let mut save = editor.save(URI);
    let mut request = editor.hover(URI);
    assert!(!poll(&mut save));

    assert!(poll(&mut request));
    assert_eq!(text(request), "new");
}

#[tokio::test]
async fn a_request_waits_for_its_edit_when_a_save_follows_the_edit() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let held = editor.hold_writes(URI).await;
    let edit = editor.edit(URI, "new");
    let save = editor.save(URI);
    let request = editor.hover(URI);
    assert_eq!(text(request), "new", "waits for more than the edit");

    let [close, open, _edit] = editor.reopen_and_edit(URI, "newer");
    let _save = editor.save(URI);
    let mut request = editor.hover(URI);
    assert!(!poll(&mut request), "the save hid the edit");
    drop(held);
    for message in [edit, save, close, open] {
        message.await.unwrap();
    }

    // The handlers of the last edit and save have not run: nothing polled them.
    assert!(poll(&mut request), "waits for the save");
    assert_eq!(text(request), "newer");
}

#[tokio::test]
async fn a_request_does_not_wait_for_an_open_or_a_close() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let _held = editor.hold_writes(URI).await;
    let mut close = editor.close(URI);
    let mut request = editor.hover(URI);
    assert!(!poll(&mut close));
    assert!(poll(&mut request), "waits for a close");

    let _other_held = editor.hold_writes(OTHER_URI).await;
    let mut open = editor.open(OTHER_URI, "old");
    let mut request = editor.hover(OTHER_URI);
    assert!(!poll(&mut open));
    assert!(poll(&mut request), "waits for an open");
}

#[tokio::test]
async fn a_cancelled_edit_does_not_release_a_request_from_the_edit_before_it() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let _held = editor.hold_writes(URI).await;
    let _queued = editor.reopen_and_edit(URI, "new");
    let cancelled = editor.edit(URI, "newer");
    let mut request = editor.hover(URI);
    drop(cancelled);

    assert!(!poll(&mut request), "the first edit is not applied yet");
}

#[tokio::test]
async fn a_request_waits_for_its_edit_however_the_uri_is_spelled() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let _held = editor.hold_writes(URI).await;
    let _edit = editor.edit(URI, "new");
    let spelled_differently = "FILE:///request-order/./edited.txt";
    assert_eq!(text(editor.hover(spelled_differently)), "new");

    let _queued = editor.reopen_and_edit(URI, "newer");
    let mut request = editor.hover(spelled_differently);
    assert!(!poll(&mut request));
}

/// The handler of the edit takes its turn behind the save, but not its text.
#[tokio::test]
async fn a_request_sees_its_edit_behind_a_save_that_still_runs() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let _held = editor.hold_writes(URI).await;
    let mut save = editor.save(URI);
    let _edit = editor.edit(URI, "new");
    let request = editor.hover(URI);
    assert!(!poll(&mut save));

    assert_eq!(text(request), "new");
}

/// Closing resets the document's order. An edit from before the close must not
/// pass for one that follows the reopening.
#[tokio::test]
async fn a_request_waits_for_the_edit_that_follows_a_reopening() {
    // Reopened while the close is still queued.
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let held = editor.hold_writes(URI).await;
    let edit = editor.edit(URI, "new");
    let [close, open, last_edit] = editor.reopen_and_edit(URI, "newer");
    let mut request = editor.hover(URI);
    drop(held);
    edit.await.unwrap();
    assert!(
        !poll(&mut request),
        "released by the closed document's edit"
    );
    close.await.unwrap();
    assert!(!poll(&mut request), "released by the closing");
    open.await.unwrap();
    assert_eq!(text(request), "newer");
    last_edit.await.unwrap();

    // Reopened after the close is done.
    editor.close(URI).await.unwrap();
    editor.open(URI, "reopened").await.unwrap();
    let mut request = editor.hover(URI);
    assert!(poll(&mut request), "there is no edit to wait for");
    assert_eq!(text(request), "reopened");

    let _held = editor.hold_writes(URI).await;
    let _edit = editor.edit(URI, "new");
    let request = editor.hover(URI);
    assert_eq!(text(request), "new", "the closed document's edits count");
}

/// The editor gets the answer for a cancelled request once the wait is over.
/// tower-lsp knows the request by then only if the gate passed it on before
/// the wait, so this goes through its service instead of [`Handlers`].
#[tokio::test]
async fn a_request_cancelled_while_it_waits_is_never_run() {
    struct Server {
        store: Arc<tokio::sync::Notify>,
        hovered: Arc<AtomicBool>,
    }
    impl LanguageServer for Server {
        async fn initialize(&self, _: InitializeParams) -> LspResult<InitializeResult> {
            Ok(InitializeResult::default())
        }
        async fn shutdown(&self) -> LspResult<()> {
            Ok(())
        }
        async fn did_open(&self, _: DidOpenTextDocumentParams) {
            self.store.notified().await;
        }
        async fn hover(&self, _: HoverParams) -> LspResult<Option<Hover>> {
            self.hovered.store(true, Ordering::Relaxed);
            Ok(None)
        }
    }
    let (store, hovered) = (Arc::default(), Arc::default());
    let (service, _socket) = LspService::new(|_| Server {
        store: Arc::clone(&store),
        hovered: Arc::clone(&hovered),
    });
    let (documents, _socket) = LspService::new(Kakehashi::new);
    let text = documents.inner().text_ingress();
    tokio::time::pause();
    let mut gate = IngressOrderGate::new(service, text, 64);
    let mut send = |method: &'static str, id: Option<i64>, params: Value| {
        let message = Request::build(method).params(params);
        gate.call(match id {
            Some(id) => message.id(id).finish(),
            None => message.finish(),
        })
    };
    send("initialize", Some(1), json!({ "capabilities": {} }))
        .await
        .unwrap();
    let mut open = send(
        "textDocument/didOpen",
        None,
        json!({ "textDocument": {
            "uri": URI, "languageId": "text", "version": 1, "text": "old"
        }}),
    );
    let edit = send(
        "textDocument/didChange",
        None,
        json!({
            "textDocument": { "uri": URI, "version": 2 },
            "contentChanges": [{ "text": "new" }]
        }),
    );
    let mut hover = send(
        "textDocument/hover",
        Some(2),
        json!({
            "textDocument": { "uri": URI },
            "position": { "line": 0, "character": 0 }
        }),
    );
    assert!((&mut open).now_or_never().is_none());
    assert!((&mut hover).now_or_never().is_none());

    send("$/cancelRequest", None, json!({ "id": 2 }))
        .await
        .unwrap();
    store.notify_one();
    open.await.unwrap();
    edit.await.unwrap();
    let response = hover.await.unwrap().expect("a request is answered");

    let error = response.error().expect("the request was cancelled");
    assert_eq!(error.code, ErrorCode::RequestCancelled);
    assert!(!hovered.load(Ordering::Relaxed));
}
