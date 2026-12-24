//! A bridged request is answered for the text it was made for, not for the
//! text the downstream server held before the edit in front of it.
//!
//! After a host edit, kakehashi publishes the new parse first and then sends
//! the `didChange`s block by block. A request that arrives in between is
//! positioned on the new text, so the server must have that text before it
//! sees the request.
//!
//! Run with: `cargo test --features e2e --test e2e e2e_request_text::`

use crate::helpers::lsp_client::LspClient;
use crate::helpers::lsp_polling::poll_until;
use crate::helpers::lua_bridge::shutdown_client;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MARKDOWN_URI: &str = "file:///test_request_text.md";

/// Blocks before the edited one. The last block's `didChange` lags the parse
/// by a time that grows with this number, so nearly every request hits the
/// time in between without an injected delay.
const LEADING_BLOCKS: usize = 300;

const KEYS: usize = 5;

/// Pause after a key's `didChange`s went out, for one too many to arrive.
const KEY_PAUSE: Duration = Duration::from_millis(200);

/// How long kakehashi waits for a server's answer to a pull
/// (`DIAGNOSTIC_REQUEST_TIMEOUT`).
const PULL_TIMEOUT: Duration = Duration::from_secs(5);

/// An editor typing digits at the end of the last two blocks, `target` and
/// `last`. Requests go to `target`. Nothing asks about `last` in the hover and
/// formatting tests, so its `didChange` tells when the pass that forwards an
/// edit has come to the end of the document.
struct Typing {
    client: LspClient,
    config_dir: tempfile::TempDir,
    target_line: u64,
    digits: String,
}

impl Typing {
    /// Open a document whose leading blocks are in `leading_language`, and
    /// wait until every block is open downstream.
    fn open(leading_language: &str, servers: Value) -> Self {
        let mut text = String::new();
        for block in 0..LEADING_BLOCKS {
            text.push_str(&format!(
                "```{leading_language}\nv{block} = {block}\n```\n\n"
            ));
        }
        let target_line = text.lines().count() as u64 + 1;
        text.push_str("```lua\nlocal target = 0\n```\n\n```lua\nlocal last = 0\n```\n");

        let config_dir = tempfile::TempDir::new().expect("temp dir");
        let config_path = config_dir.path().join("request_text.toml");
        std::fs::write(&config_path, "").expect("write config");
        let mut client = LspClient::builder()
            .arg("--config-file")
            .arg(config_path.to_str().expect("utf-8 path"))
            .env(
                "MOCK_LSP_WIRE_LOG",
                wire_log(&config_dir).to_str().expect("utf-8 path"),
            )
            .build();
        client.send_request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": null,
                "capabilities": { "textDocument": { "diagnostic": {} } },
                "workspaceFolders": null,
                "initializationOptions": { "languageServers": servers }
            }),
        );
        client.send_notification("initialized", json!({}));
        client.send_notification(
            "textDocument/didOpen",
            json!({ "textDocument": {
                "uri": MARKDOWN_URI,
                "languageId": "markdown",
                "version": 1,
                "text": text
            }}),
        );
        let typing = Self {
            client,
            config_dir,
            target_line,
            digits: "0".to_string(),
        };
        wait_until_received(
            &typing.config_dir,
            "textDocument/didOpen",
            LEADING_BLOCKS + 2,
        );
        std::thread::sleep(KEY_PAUSE);
        typing
    }

    /// Edit both blocks, send the request as soon as the edit is applied, and
    /// return its response. The `didChange`s are still on their way then.
    ///
    /// The edits stay clear of the blocks' first bytes: an edit there gives
    /// the region a new identity, and its new document is opened with the new
    /// text on any version of kakehashi.
    fn press_key_and_request(&mut self, method: &str, params: Value) -> Value {
        let append = |line: u64, statement: &str| {
            let end = json!({ "line": line, "character": statement.len() });
            json!({ "range": { "start": end, "end": end }, "text": "1" })
        };
        let changes = [
            append(self.target_line, &self.target()),
            append(self.target_line + 4, &self.last()),
        ];
        self.digits.push('1');
        self.client.send_notification(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": MARKDOWN_URI, "version": self.digits.len() },
                "contentChanges": changes
            }),
        );
        wait_until_edit_is_applied(&mut self.client);
        self.client.send_request(method, params)
    }

    fn target(&self) -> String {
        format!("local target = {}", self.digits)
    }

    fn last(&self) -> String {
        format!("local last = {}", self.digits)
    }

    /// Press [`KEYS`] keys, each with a request right behind it. `answered_for`
    /// reads from a response the target block's text that the server held.
    fn expect_answers_for_the_edited_text(
        mut self,
        method: &str,
        params: Value,
        answered_for: impl Fn(&Value) -> Option<String>,
        displayed: impl Fn(String) -> String,
    ) {
        let mut wrong = Vec::new();
        for key in 1..=KEYS {
            let response = self.press_key_and_request(method, params.clone());
            let expected = displayed(format!("{}\n", self.target()));
            let answered = answered_for(&response);
            if answered.as_ref() != Some(&expected) {
                wrong.push((expected, answered, response.get("error").cloned()));
            }
            wait_until_received(&self.config_dir, "textDocument/didChange", key * 2);
            std::thread::sleep(KEY_PAUSE);
        }
        assert!(
            wrong.is_empty(),
            "{} of {KEYS} answers were not for the edited text (expected, answered, error): \
             {wrong:#?}",
            wrong.len(),
        );
        assert_eq!(
            received(&self.config_dir, "textDocument/didChange"),
            KEYS * 2,
            "a request that brings the server up to date replaces the forwarded didChange"
        );
        shutdown_client(&mut self.client);
    }
}

/// Return once the last `didChange` has been applied. `prepareRename` waits
/// for the edits before it, which a hover does not: one sent right behind an
/// edit can still be answered on the text before that edit. That is a
/// different race from the one tested here.
fn wait_until_edit_is_applied(client: &mut LspClient) {
    client.send_request(
        "textDocument/prepareRename",
        json!({
            "textDocument": { "uri": MARKDOWN_URI },
            "position": { "line": 0, "character": 0 }
        }),
    );
}

fn wire_log(config_dir: &tempfile::TempDir) -> PathBuf {
    config_dir.path().join("wire.log")
}

/// How many `method` messages all servers together have received.
fn received(config_dir: &tempfile::TempDir, method: &str) -> usize {
    std::fs::read_to_string(wire_log(config_dir))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.split('\t').next() == Some(method))
        .count()
}

fn wait_until_received(config_dir: &tempfile::TempDir, method: &str, count: usize) {
    poll_until(1500, 20, || {
        (received(config_dir, method) >= count).then_some(())
    })
    .unwrap_or_else(|| {
        panic!(
            "the servers received {} of {count} {method}",
            received(config_dir, method)
        )
    });
}

fn mock(mode: &str, languages: &[&str]) -> Value {
    json!({
        "cmd": [env!("CARGO_BIN_EXE_mock-lsp-formatter"), mode],
        "languages": languages
    })
}

#[test]
fn e2e_a_hover_right_behind_an_edit_is_answered_for_the_edited_text() {
    let typing = Typing::open(
        "lua",
        json!({ "mock-open": mock("open-documents", &["lua"]) }),
    );
    let params = json!({
        "textDocument": { "uri": MARKDOWN_URI },
        "position": { "line": typing.target_line, "character": 8 }
    });
    typing.expect_answers_for_the_edited_text(
        "textDocument/hover",
        params,
        |response| {
            let state = response.pointer("/result/contents")?.as_str()?;
            let state: Value = serde_json::from_str(state).ok()?;
            Some(state["text"].as_str()?.to_string())
        },
        |text| text,
    );
}

/// The edits a formatter computes for the old text are wrong in the new one
/// even when the range still fits.
#[test]
fn e2e_a_range_formatting_right_behind_an_edit_formats_the_edited_text() {
    let typing = Typing::open(
        "lua",
        json!({ "mock-upper": mock("range-upper", &["lua"]) }),
    );
    let params = json!({
        "textDocument": { "uri": MARKDOWN_URI },
        "range": {
            "start": { "line": typing.target_line, "character": 0 },
            "end": { "line": typing.target_line, "character": 5 }
        },
        "options": { "tabSize": 4, "insertSpaces": true }
    });
    typing.expect_answers_for_the_edited_text(
        "textDocument/rangeFormatting",
        params,
        |response| Some(response.pointer("/result/0/newText")?.as_str()?.to_string()),
        |text| text.to_uppercase(),
    );
}

/// The leading blocks belong to a server without diagnostics: they delay the
/// last blocks' `didChange`s, but the pull asks nothing about them.
#[test]
fn e2e_a_diagnostic_pull_right_behind_an_edit_reports_on_the_edited_text() {
    let typing = Typing::open(
        "yaml",
        json!({
            "mock-open": mock("open-documents", &["yaml"]),
            "mock-diagnostics": mock("diagnostics-held-text", &["lua"])
        }),
    );
    typing.expect_answers_for_the_edited_text(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": MARKDOWN_URI } }),
        |response| {
            response
                .pointer("/result/items")?
                .as_array()?
                .iter()
                .filter_map(|item| item["message"].as_str())
                .find(|message| message.contains("target"))
                .map(str::to_string)
        },
        |text| text,
    );
}

/// A diagnostic pull waits for a starting server, so an edit can overtake it.
/// The pull is outdated then and must not reach that server, neither for its
/// own text nor for the edited one.
#[test]
fn e2e_a_diagnostic_pull_overtaken_by_an_edit_is_refused() {
    let config_dir = tempfile::TempDir::new().expect("temp dir");
    let config_path = config_dir.path().join("request_text.toml");
    std::fs::write(&config_path, "").expect("write config");
    let gate = config_dir.path().join("initialize.gate");
    let mut starting = mock("diagnostics-held-text", &["lua"]);
    starting["cmd"]
        .as_array_mut()
        .expect("a command")
        .push(json!(gate.to_str().expect("utf-8 path")));
    let mut client = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().expect("utf-8 path"))
        .env(
            "MOCK_LSP_WIRE_LOG",
            wire_log(&config_dir).to_str().expect("utf-8 path"),
        )
        .build();
    client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": { "textDocument": { "diagnostic": {} } },
            "workspaceFolders": null,
            "initializationOptions": {
                "languageServers": {
                    "mock-ready": mock("diagnostics-held-text", &["yaml"]),
                    "mock-starting": starting
                },
                // Without background pulls, only the pull below asks.
                "languages": { "markdown": { "layers": { "aggregation": {
                    "textDocument/publishDiagnostics": { "priorities": [] }
                }}}}
            }
        }),
    );
    client.send_notification("initialized", json!({}));
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": MARKDOWN_URI,
            "languageId": "markdown",
            "version": 1,
            "text": "```yaml\nfirst: 0\n```\n\n```yaml\nlast: 0\n```\n"
        }}),
    );
    // No block is opened before all servers of the document have started, so
    // the block of the starting server comes only now.
    wait_until_received(&config_dir, "textDocument/didOpen", 2);
    let between = json!({ "line": 4, "character": 0 });
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 2 },
            "contentChanges": [{
                "range": { "start": between, "end": between },
                "text": "```lua\nlocal target = 0\n```\n\n"
            }]
        }),
    );
    let pulled_at = Instant::now();
    let pull = client.send_request_async(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": MARKDOWN_URI } }),
    );
    // A pull builds the requests for all blocks before it sends any, so once
    // `first` is asked, the one for the starting server has the old text.
    wait_until_received(&config_dir, "textDocument/diagnostic", 1);
    let append = |line: u64, character: u64| {
        let end = json!({ "line": line, "character": character });
        json!({ "range": { "start": end, "end": end }, "text": "1" })
    };
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 3 },
            "contentChanges": [append(5, 16), append(9, 7)]
        }),
    );
    // Blocks are forwarded in order, so by now the new text of the block above
    // `last` is recorded. Before that, a late request may open the document
    // with its own.
    wait_until_received(&config_dir, "textDocument/didChange", 1);
    std::fs::write(&gate, "").expect("open the gate");

    let response = client.receive_response_for_id_public(pull);
    assert!(
        pulled_at.elapsed() < PULL_TIMEOUT,
        "the pull may have timed out instead of being refused"
    );
    let items = response
        .pointer("/result/items")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("a full report: {response}"));
    let messages: Vec<_> = items
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert!(messages.contains(&"first: 0\n"), "{response}");
    assert!(
        !messages.iter().any(|message| message.contains("target")),
        "{response}"
    );
    // The next pull reaches the server, and it is the first one to do so.
    let next = client.send_request(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": MARKDOWN_URI } }),
    );
    assert!(
        next.to_string().contains("local target = 01"),
        "the server answers for the edited text: {next}"
    );
    let log = std::fs::read_to_string(wire_log(&config_dir)).expect("read the wire log");
    let of_starting: Vec<_> = log
        .lines()
        .filter(|line| line.ends_with(".lua"))
        .filter_map(|line| line.split('\t').next())
        .collect();
    assert_eq!(
        of_starting,
        ["textDocument/didOpen", "textDocument/diagnostic"],
        "{log}"
    );
    shutdown_client(&mut client);
}
