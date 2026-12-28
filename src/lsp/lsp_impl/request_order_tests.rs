//! A request sees the edit in front of it. If a `didOpen` in front of that edit is
//! not done, the request waits for it, unless that takes longer than the limit of
//! the wait. The request may see later edits as well.
//!
//! The messages go through [`IngressOrderGate`]. Notifications reach the real
//! handlers. A request is answered at once with the text it finds, so that the
//! tests depend neither on a parser nor on a language server.

use super::*;
use crate::lsp::IngressOrderGate;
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
}

impl Editor {
    /// Open each document with the text `old`.
    async fn with_open_documents(uris: &[&str]) -> Self {
        let (service, mut socket) = LspService::new(Kakehashi::new);
        // Unread messages to the editor block the handlers that log.
        tokio::spawn(async move { while socket.next().await.is_some() {} });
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
            .side_effect_lock(&Url::parse(uri).unwrap());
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
async fn every_request_that_names_a_document_sees_the_edit_before_it() {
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
        assert!(!poll(&mut request), "{method} overtook the queued edit");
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
    assert!(poll(&mut request), "waits for an edit that is lost");
    edit.await.unwrap();
}

/// The end of the limit would do so too late.
#[tokio::test]
async fn the_end_of_the_open_wakes_the_request() {
    let mut editor = Editor::with_open_documents(&[URI]).await;
    let held = editor.hold_writes(URI).await;
    let [close, open, _edit] = editor.reopen_and_edit(URI, "new");
    let mut request = tokio_test::task::spawn(editor.hover(URI));
    assert!(request.poll().is_pending());
    drop(held);
    close.await.unwrap();
    let _ = request.poll();
    assert!(!request.is_woken());

    open.await.unwrap();
    assert!(request.is_woken());
    assert_eq!(text(request.into_inner()), "new");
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
    let _queued = editor.reopen_and_edit(OTHER_URI, "new");
    let mut request = editor.hover(URI);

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

/// Saves of code blocks, seen by a language server that records what it gets.
#[cfg(unix)]
mod block_saves {
    use super::*;

    const MARKDOWN_URI: &str = "file:///request-order/blocks.md";

    /// A Markdown document whose Lua blocks are open on a language server that
    /// records every message it gets.
    struct BlockEditor {
        editor: Editor,
        received: std::path::PathBuf,
        _dir: tempfile::TempDir,
    }

    /// Bounds a failure only.
    const LIMIT: Duration = Duration::from_secs(10);

    /// An edit of the first byte of a block closes its document and opens a new one.
    fn lua_blocks(blocks: &[&str]) -> String {
        let block = |code: &&str| format!("```lua\n{code}\n```\n\n");
        blocks.iter().map(block).collect()
    }

    async fn until(what: &str, mut condition: impl FnMut() -> bool) {
        let waiting = async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let waited = tokio::time::timeout(LIMIT, waiting).await;
        waited.unwrap_or_else(|_| panic!("never happened: {what}"));
    }

    async fn done(message: Reply) {
        let handled = tokio::time::timeout(LIMIT, message).await;
        handled.expect("the message is not handled").unwrap();
    }

    impl BlockEditor {
        async fn open(blocks: &[&str]) -> Self {
            use crate::lsp::bridge::{ConnectionKey, ConnectionState, test_helpers};

            let (service, mut socket) = LspService::new(|client| {
                let mut server = Kakehashi::new(client);
                // See `hold_parses`.
                server.compute_pool =
                    Arc::new(crate::compute_pool::ComputePool::with_test_threads(1));
                server
            });
            tokio::spawn(async move { while socket.next().await.is_some() {} });
            let server = service.inner();
            let grammar: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
            let query = tree_sitter::Query::new(
                &grammar,
                "(fenced_code_block (info_string (language) @injection.language) \
             (code_fence_content) @injection.content)",
            )
            .expect("valid injection query");
            let languages = &server.language;
            languages
                .language_registry_for_parallel()
                .register("markdown".to_string(), grammar);
            languages
                .query_store()
                .insert_injection_query("markdown".to_string(), Arc::new(query));
            server.settings_manager.apply_settings(WorkspaceSettings {
                auto_install: false,
                language_servers: std::collections::HashMap::from([(
                    "recorder".to_string(),
                    serde_json::from_value(
                        json!({ "cmd": ["never-started"], "languages": ["lua"] }),
                    )
                    .expect("valid server config"),
                )]),
                ..Default::default()
            });
            let dir = tempfile::tempdir().unwrap();
            let received = dir.path().join("received");
            let (recorder, _pid) = test_helpers::create_handle_with_command(
            ConnectionState::Ready,
            ConnectionKey::for_server("recorder"),
            vec![
                "sh".to_string(),
                "-c".to_string(),
                // The shell keeps its own output open: its end would end the
                // connection.
                "cat > \"$0\"; :".to_string(),
                received.to_str().expect("utf-8 path").to_string(),
            ],
            Some(
                serde_json::from_value(json!({
                    "textDocumentSync": { "openClose": true, "change": 1, "save": { "includeText": true } }
                }))
                .expect("valid capabilities"),
            ),
        )
        .await;
            server.bridge.pool().insert_connection(recorder).await;

            let service = Arc::new(service);
            let text = service.inner().text_ingress();
            let gate = IngressOrderGate::new(Handlers(Arc::clone(&service)), text, 64);
            let mut opened = Self {
                editor: Editor { gate, service },
                received,
                _dir: dir,
            };
            opened
            .editor
            .notify(
                "textDocument/didOpen",
                json!({ "textDocument": {
                    "uri": MARKDOWN_URI, "languageId": "markdown", "version": 1, "text": lua_blocks(blocks)
                }}),
            )
            .await
            .unwrap();
            for block in blocks {
                opened.until_received("didOpen", block).await;
            }
            opened
        }

        fn server(&self) -> &Kakehashi {
            self.editor.service.inner()
        }

        fn edit(&mut self, blocks: &[&str]) -> Reply {
            self.editor.edit(MARKDOWN_URI, &lua_blocks(blocks))
        }

        /// What the language server got so far, as `(message, text)`.
        fn received(&self) -> Vec<(String, String)> {
            let bytes = std::fs::read(&self.received).unwrap_or_default();
            let mut rest = std::str::from_utf8(&bytes).unwrap_or_default();
            let mut messages = Vec::new();
            while let Some((header, body)) = rest.split_once("\r\n\r\n") {
                let length = header.trim_start_matches("Content-Length: ");
                let Some((body, next)) = body.split_at_checked(length.parse().unwrap()) else {
                    break;
                };
                rest = next;
                let message: Value = serde_json::from_str(body).unwrap();
                let text = ["/textDocument/text", "/contentChanges/0/text", "/text"]
                    .iter()
                    .find_map(|path| message["params"].pointer(path)?.as_str())
                    .unwrap_or_default();
                let method = message["method"].as_str().unwrap_or_default();
                messages.push((
                    method.trim_start_matches("textDocument/").to_string(),
                    text.trim_end().to_string(),
                ));
            }
            messages
        }

        async fn until_received(&self, method: &str, text: &str) {
            let expected = (method.to_string(), text.to_string());
            until(&format!("{method} {text}"), || {
                self.received().contains(&expected)
            })
            .await;
        }

        /// Parses wait until the returned value is dropped: it occupies the only
        /// thread they have.
        async fn hold_parses(&self) -> impl Drop + use<> {
            let (started, start) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            let pool = Arc::clone(&self.server().compute_pool);
            tokio::spawn(async move {
                let occupy = move || {
                    let _ = started.send(());
                    let _ = released.blocking_recv();
                };
                pool.run(None, occupy).await
            });
            start.await.expect("the compute pool runs");
            release
        }

        /// Wait until the pass that forwards `blocks` holds the document while it
        /// waits for a connection. The caller has locked the connections.
        async fn until_forwarding(&self, blocks: &[&str]) {
            let uri = Url::parse(MARKDOWN_URI).unwrap();
            let server = self.server();
            let text = lua_blocks(blocks);
            let lock = server.documents.side_effect_lock(&uri);
            until("the regions are published", || {
                let generation = server.cache.semantic_token_generation();
                server
                    .documents
                    .latest_snapshot(&uri)
                    .and_then(|view| view.slot.snapshot)
                    .is_some_and(|snapshot| {
                        *snapshot.text == *text
                            && snapshot.regions_for_generation(generation).is_some()
                    })
            })
            .await;
            // Other work holds the document only for a moment.
            let mut held = 0;
            until("the pass holds the document", || {
                held = if lock.try_lock().is_err() {
                    held + 1
                } else {
                    0
                };
                held == 5
            })
            .await;
        }
    }

    /// The save waits behind the forwarding of the text it saves. An edit that
    /// arrives meanwhile is stored at once, but no server got it yet.
    #[rstest::rstest]
    #[case::changes_the_block("x = unsaved", ("didChange", "x = unsaved"))]
    // Nothing in common with the saved text: a full-text edit that keeps some of
    // the block need not close its document.
    #[case::replaces_the_block("f()", ("didClose", ""))]
    // On one thread, nothing else can use the connections while the save tries them.
    #[tokio::test]
    async fn a_save_behind_a_waiting_forwarding_is_not_lost_to_the_next_edit(
        #[case] unsaved: &str,
        #[case] forwarded: (&str, &str),
    ) {
        let mut blocks = BlockEditor::open(&["x = old", "x = other"]).await;
        let service = Arc::clone(&blocks.editor.service);
        // The pass would keep the handler of its edit waiting.
        let parses = blocks.hold_parses().await;
        done(blocks.edit(&["x = saved", "x = other"])).await;
        let connections = service
            .inner()
            .bridge
            .pool()
            .lock_connections_for_test()
            .await;
        drop(parses);
        blocks.until_forwarding(&["x = saved", "x = other"]).await;
        // A save is dropped once the next edit is parsed.
        let parses = blocks.hold_parses().await;

        let mut save = blocks.editor.save(MARKDOWN_URI);
        assert!(!poll(&mut save));
        let edit = blocks.edit(&[unsaved, "x = other"]);
        drop(connections);
        done(save).await;
        drop(parses);
        done(edit).await;
        blocks.until_received(forwarded.0, forwarded.1).await;

        let received = blocks.received();
        let messages: Vec<_> = received
            .iter()
            .map(|(method, text)| (method.as_str(), text.as_str()))
            .filter(|(method, _)| *method != "didOpen")
            .collect();
        assert_eq!(
            messages,
            [
                ("didChange", "x = saved"),
                ("didSave", "x = saved"),
                ("didSave", "x = other"),
                forwarded,
            ]
        );
    }

    /// The server has the unsaved text by the time the save gets its turn, so the
    /// save may not follow it, not even for the block that did not change.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_does_not_follow_the_text_of_the_next_edit() {
        let mut blocks = BlockEditor::open(&["x = old", "x = other"]).await;
        // Keeps the save behind the first edit. It then stays there until it is
        // polled, while the parses and their forwarding go on.
        let held = blocks.editor.hold_writes(MARKDOWN_URI).await;
        let first = blocks.edit(&["x = saved", "x = other"]);
        let mut save = blocks.editor.save(MARKDOWN_URI);
        assert!(!poll(&mut save));
        let second = blocks.edit(&["x = unsaved", "x = other"]);
        drop(held);
        done(first).await;
        blocks.until_received("didChange", "x = unsaved").await;

        done(save).await;
        done(second).await;
        done(blocks.edit(&["x = later", "x = other"])).await;
        blocks.until_received("didChange", "x = later").await;
        let received = blocks.received();
        assert!(
            received.iter().all(|(method, _)| method != "didSave"),
            "{received:?}"
        );
    }
}
