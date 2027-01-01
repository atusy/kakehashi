//! E2E tests for `kakehashi/virtualDocument/prepare`: the `prepare-peer` mock
//! (`tests/bin/mock_formatter.rs`) prepares the shell scripts of a Nix file,
//! and the `echo-document` mocks report what reached them.
//!
//! The peer dedents the text, deletes the blank lines at its edges, and
//! replaces every gap with a placeholder. The echo mocks answer with the text
//! they hold, at a range in it, so each test sees both what a server got and
//! where its positions come back.

use crate::helpers::lsp_client::LspClient;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const URI: &str = "file:///prepare/default.nix";

const PREPARE: &str = "kakehashi/virtualDocument/prepare";

/// `buildPhase` is a shell script with a gap: `${pkgs.hello}` belongs to Nix.
const NIX: &str = "{\n  buildPhase = ''\n    x=${pkgs.hello}/bin; a\n    b\n  '';\n}\n";

/// What the servers get of [`NIX`].
const PREPARED: &str = "x=_____/bin; a\nb\n  ";

/// How a test starts kakehashi: a peer, and an echo mock behind it.
struct Setup {
    /// The echo mock's mode.
    echo: &'static str,
    /// Who prepares; `null` names nobody.
    prepare_priorities: Value,
    /// `KAKEHASHI_EXPERIMENTAL`
    experimental: bool,
    capabilities: Value,
    /// What the peer puts in place of a gap.
    placeholder: &'static str,
    /// Where the mocks write the methods and documents they get.
    wire_log: Option<std::path::PathBuf>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            echo: "echo-document",
            prepare_priorities: json!(["peer"]),
            experimental: true,
            capabilities: json!({}),
            placeholder: "_____",
            wire_log: None,
        }
    }
}

impl Setup {
    fn start(self) -> LspClient {
        let mock = env!("CARGO_BIN_EXE_mock-lsp-formatter");
        let mut aggregation = json!({ "_": { "priorities": ["echo"] } });
        if !self.prepare_priorities.is_null() {
            aggregation[PREPARE] = json!({ "priorities": self.prepare_priorities });
        }
        let mut builder = LspClient::builder()
            .env(
                "KAKEHASHI_EXPERIMENTAL",
                if self.experimental { "true" } else { "false" },
            )
            .env("MOCK_PREPARE_PLACEHOLDER", self.placeholder);
        if let Some(path) = &self.wire_log {
            builder = builder.env("MOCK_LSP_WIRE_LOG", path.to_string_lossy());
        }
        let mut client = builder.build();
        client.send_request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": null,
                "capabilities": self.capabilities,
                "workspaceFolders": null,
                "initializationOptions": {
                    "languageServers": {
                        "peer": { "cmd": [mock, "prepare-peer"], "languages": ["bash"] },
                        "echo": { "cmd": [mock, self.echo], "languages": ["bash"] }
                    },
                    "languages": {
                        "nix": { "bridge": { "bash": { "aggregation": aggregation } } }
                    }
                }
            }),
        );
        client.send_notification("initialized", json!({}));
        client
    }
}

fn open(client: &mut LspClient, text: &str) {
    client.send_notification(
        "textDocument/didOpen",
        json!({
            "textDocument": { "uri": URI, "languageId": "nix", "version": 1, "text": text }
        }),
    );
}

fn change(client: &mut LspClient, version: i32, text: &str) {
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": version },
            "contentChanges": [{ "text": text }]
        }),
    );
}

fn at(client: &mut LspClient, method: &str, line: u32, character: u32) -> Value {
    client.send_request(
        method,
        json!({
            "textDocument": { "uri": URI },
            "position": { "line": line, "character": character }
        }),
    )
}

/// An empty answer, and not an error.
fn assert_nothing(response: &Value, of: &str) {
    assert!(response.get("error").is_none(), "{of}: {response}");
    let result = &response["result"];
    assert!(result.is_null() || *result == json!([]), "{of}: {response}");
}

/// Hover until the servers are up.
fn first_hover(client: &mut LspClient, line: u32, character: u32) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let response = at(client, "textDocument/hover", line, character);
        if !response["result"].is_null() {
            return response["result"].clone();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("no hover");
}

/// The diagnostics of the echo mock in the first publish `accept` takes.
fn published(client: &mut LspClient, accept: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let params = client
            .wait_for_notification("textDocument/publishDiagnostics", remaining)
            .expect("no such diagnostics");
        let items = params["diagnostics"].as_array().expect("an array");
        if params["uri"] == URI && accept(items) {
            return items.clone();
        }
    }
}

fn range(start: (u32, u32), end: (u32, u32)) -> Value {
    json!({
        "start": { "line": start.0, "character": start.1 },
        "end": { "line": end.0, "character": end.1 }
    })
}

/// Where the first line of [`PREPARED`] is in [`NIX`].
fn first_line() -> Value {
    range((2, 4), (2, 26))
}

#[test]
fn a_hover_is_asked_on_the_prepared_text_and_comes_back_in_the_host() {
    let mut client = Setup::default().start();
    open(&mut client, NIX);
    // On `/bin`, behind the gap.
    let hover = first_hover(&mut client, 2, 21);
    assert_eq!(hover["contents"], PREPARED);
    assert_eq!(hover["range"], first_line());
}

#[test]
fn a_position_in_a_gap_or_a_removed_indent_asks_nobody() {
    let mut client = Setup::default().start();
    open(&mut client, NIX);
    first_hover(&mut client, 3, 4);
    for (line, character) in [(2, 10), (3, 1)] {
        let hover = at(&mut client, "textDocument/hover", line, character);
        assert_nothing(&hover, &format!("{line}:{character}"));
    }
}

#[test]
fn pulled_diagnostics_come_back_in_the_host() {
    let mut client = Setup::default().start();
    open(&mut client, NIX);
    first_hover(&mut client, 3, 4);
    let report = client.send_request(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": URI } }),
    );
    let items = report["result"]["items"].as_array().expect("a report");
    assert_eq!(items.len(), 1, "{report}");
    assert_eq!(items[0]["message"], PREPARED);
    assert_eq!(items[0]["range"], first_line());
}

#[test]
fn pushed_diagnostics_come_back_in_the_host_and_follow_an_edit() {
    let mut client = Setup {
        echo: "echo-document-push",
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    let items = published(&mut client, |items| !items.is_empty());
    assert_eq!(items[0]["message"], PREPARED);
    assert_eq!(items[0]["range"], first_line());

    // Two more columns of indentation, and one more character in the line.
    let edited = NIX
        .replace("    x=", "      xy=")
        .replace("    b", "      b");
    change(&mut client, 2, &edited);
    let items = published(&mut client, |items| {
        items
            .iter()
            .any(|item| item["message"] == "xy=_____/bin; a\nb\n  ")
    });
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["range"], range((2, 6), (2, 29)));
}

#[test]
fn without_a_named_peer_or_the_experiment_the_block_goes_out_as_it_is() {
    for setup in [
        Setup {
            prepare_priorities: Value::Null,
            ..Setup::default()
        },
        Setup {
            experimental: false,
            ..Setup::default()
        },
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        let log = dir.path().join("wire.log");
        let mut client = Setup {
            wire_log: Some(log.clone()),
            ..setup
        }
        .start();
        open(&mut client, NIX);
        let hover = first_hover(&mut client, 2, 21);
        let text = hover["contents"].as_str().expect("the text");
        assert!(text.contains("    b\n"), "{text:?}");
        assert!(!text.contains("_____"), "{text:?}");
        assert_eq!(on_the_wire(&log, PREPARE), [""; 0]);
    }
}

/// The documents each line of the wire log with `method` names.
fn on_the_wire(log: &std::path::Path, method: &str) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(sent, _)| *sent == method)
        .map(|(_, uri)| uri.to_string())
        .collect()
}

#[test]
fn requests_that_lead_to_edits_do_not_reach_a_server() {
    let dir = tempfile::TempDir::new().unwrap();
    // Without a gap they do, so the server and the settings are not the reason.
    let texts = [NIX.replace("${pkgs.hello}", "y"), NIX.to_string()];
    let [mut open_block, mut prepared_block] = [0, 1].map(|index: usize| {
        let log = dir.path().join(format!("{index}.log"));
        let mut client = Setup {
            echo: "all-methods",
            wire_log: Some(log.clone()),
            ..Setup::default()
        }
        .start();
        open(&mut client, &texts[index]);
        let deadline = Instant::now() + Duration::from_secs(30);
        while on_the_wire(&log, "textDocument/hover").is_empty() {
            assert!(Instant::now() < deadline, "the server never came up");
            at(&mut client, "textDocument/hover", 3, 4);
        }
        (client, log)
    });

    let document = json!({ "uri": URI });
    let here = json!({ "line": 3, "character": 5 });
    let line = range((3, 4), (3, 5));
    let options = json!({ "tabSize": 2, "insertSpaces": true });
    for (method, params) in [
        ("textDocument/completion", json!({ "position": here })),
        ("textDocument/inlayHint", json!({ "range": line })),
        (
            "textDocument/colorPresentation",
            json!({
                "range": line,
                "color": { "red": 0.0, "green": 0.0, "blue": 0.0, "alpha": 1.0 }
            }),
        ),
        (
            "textDocument/linkedEditingRange",
            json!({ "position": here }),
        ),
        ("textDocument/prepareRename", json!({ "position": here })),
        (
            "textDocument/rename",
            json!({ "position": here, "newName": "c" }),
        ),
        (
            "textDocument/codeAction",
            json!({ "range": line, "context": { "diagnostics": [] } }),
        ),
        ("textDocument/formatting", json!({ "options": options })),
        (
            "textDocument/rangeFormatting",
            json!({ "range": line, "options": options }),
        ),
        (
            "textDocument/onTypeFormatting",
            json!({ "position": here, "ch": ";", "options": options }),
        ),
    ] {
        let mut params = params;
        params["textDocument"] = document.clone();
        let (client, log) = &mut open_block;
        client.send_request(method, params.clone());
        assert!(!on_the_wire(log, method).is_empty(), "{method}");
        let (client, log) = &mut prepared_block;
        let response = client.send_request(method, params);
        assert_nothing(&response, method);
        assert_eq!(on_the_wire(log, method), [""; 0], "{method}");
    }
}

#[test]
fn a_lens_and_a_link_of_a_prepared_block_stay_unresolved() {
    for (mode, list, resolve, lazy) in [
        (
            "code-lens",
            "textDocument/codeLens",
            "codeLens/resolve",
            "command",
        ),
        (
            "document-link-resolve",
            "textDocument/documentLink",
            "documentLink/resolve",
            "tooltip",
        ),
    ] {
        let mut client = Setup {
            echo: mode,
            placeholder: "     ",
            ..Setup::default()
        }
        .start();
        open(
            &mut client,
            "{\n  buildPhase = ''x=${pkgs.hello}/bin'';\n}\n",
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        let first_item = |client: &mut LspClient| loop {
            let response = client.send_request(list, json!({ "textDocument": { "uri": URI } }));
            if let Some(item) = response["result"].get(0) {
                break item.clone();
            }
            assert!(Instant::now() < deadline, "{mode}: {response}");
        };
        let item = first_item(&mut client);
        // The item itself is placed.
        assert_eq!(
            item["range"]["start"],
            json!({ "line": 1, "character": 17 })
        );
        let resolved = client.send_request(resolve, item.clone());
        assert!(resolved["result"].is_object(), "{mode}: {resolved}");
        assert!(resolved["result"][lazy].is_null(), "{mode}: {resolved}");

        // Now the block is by itself what the peer had made of it, with five blanks
        // for the gap.
        client.send_notification(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": URI, "version": 2 },
                "contentChanges": [{ "range": range((1, 21), (1, 31)), "text": "ab" }]
            }),
        );
        loop {
            let new = first_item(&mut client);
            let resolved = client.send_request(resolve, new);
            if !resolved["result"][lazy].is_null() {
                break;
            }
            assert!(Instant::now() < deadline, "{mode}: {resolved}");
        }
        let resolved = client.send_request(resolve, item);
        assert!(resolved["result"][lazy].is_null(), "{mode}: {resolved}");
    }
}

#[test]
fn hierarchies_of_a_prepared_block_have_a_root_but_no_calls_or_types() {
    for (mode, prepare, follow_ups) in [
        (
            "call-hierarchy-marker-incoming",
            "textDocument/prepareCallHierarchy",
            ["callHierarchy/incomingCalls", "callHierarchy/outgoingCalls"],
        ),
        (
            "type-hierarchy-prepare",
            "textDocument/prepareTypeHierarchy",
            ["typeHierarchy/supertypes", "typeHierarchy/subtypes"],
        ),
    ] {
        let mut client = Setup {
            echo: mode,
            ..Setup::default()
        }
        .start();
        open(&mut client, NIX);
        let deadline = Instant::now() + Duration::from_secs(30);
        let item = loop {
            let response = at(&mut client, prepare, 3, 4);
            if let Some(item) = response["result"].get(0) {
                break item.clone();
            }
            assert!(Instant::now() < deadline, "{mode}: {response}");
        };
        assert_eq!(item["uri"], URI);
        assert_eq!(item["range"]["start"], json!({ "line": 2, "character": 4 }));
        for follow_up in follow_ups {
            let response = client.send_request(follow_up, json!({ "item": item }));
            assert_nothing(&response, follow_up);
        }
    }
}

fn save(client: &mut LspClient) {
    client.send_notification(
        "textDocument/didSave",
        json!({ "textDocument": { "uri": URI } }),
    );
}

#[test]
fn a_save_reaches_a_server_with_the_prepared_text() {
    let mut client = Setup::default().start();
    open(&mut client, NIX);
    first_hover(&mut client, 3, 4);
    save(&mut client);
    assert!(client.wait_for_log_message(
        "echo-document saved: x=_____/bin; a",
        Duration::from_secs(10)
    ));
}

#[test]
fn a_save_while_the_peer_works_is_not_sent() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("wire.log");
    let mut client = Setup {
        wire_log: Some(log.clone()),
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    first_hover(&mut client, 3, 4);
    // The peer takes two seconds for this text.
    change(&mut client, 2, &NIX.replace("    b", "    SLOW"));
    save(&mut client);
    let hover = first_hover(&mut client, 3, 4);
    assert_eq!(hover["contents"], PREPARED.replace("b\n", "SLOW\n"));
    assert_eq!(on_the_wire(&log, "textDocument/didSave"), [""; 0]);
}

#[test]
fn what_a_server_shows_or_edits_in_a_prepared_block_is_not_placed() {
    let mut client = Setup {
        capabilities: json!({
            "workspace": { "applyEdit": true },
            "window": { "showDocument": { "support": true } }
        }),
        ..Setup::default()
    }
    .start();
    open(&mut client, &NIX.replace("    b", "    SHOW"));
    first_hover(&mut client, 3, 4);
    save(&mut client);
    let (_, shown) = client
        .wait_for_server_request("window/showDocument", Duration::from_secs(10))
        .expect("the file is still shown");
    assert_eq!(shown["uri"], URI);
    assert_eq!(shown["selection"], Value::Null);

    change(&mut client, 2, &NIX.replace("    b", "    EDIT"));
    first_hover(&mut client, 3, 4);
    save(&mut client);
    assert!(client.wait_for_log_message("echo-document applied: false", Duration::from_secs(10)));
}

#[test]
fn typing_keeps_the_virtual_document_and_sends_only_changes() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("wire.log");
    let mut client = Setup {
        wire_log: Some(log.clone()),
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    first_hover(&mut client, 3, 4);
    let opened = on_the_wire(&log, "textDocument/didOpen");
    for (version, typed) in ["be", "bed", "bed "].iter().enumerate() {
        change(
            &mut client,
            version as i32 + 2,
            &NIX.replace("    b", &format!("    {typed}")),
        );
        let hover = first_hover(&mut client, 3, 4);
        assert_eq!(
            hover["contents"],
            PREPARED.replace("b\n", &format!("{typed}\n"))
        );
    }
    assert_eq!(on_the_wire(&log, "textDocument/didClose"), [""; 0]);
    assert_eq!(on_the_wire(&log, "textDocument/didOpen"), opened);
    let changed = on_the_wire(&log, "textDocument/didChange");
    assert!(!changed.is_empty());
    assert!(
        opened.iter().chain(&changed).all(|uri| *uri == opened[0]),
        "{opened:?} {changed:?}"
    );
}

#[test]
fn a_block_the_peer_cannot_prepare_is_closed_until_an_edit() {
    let mut client = Setup {
        echo: "echo-document-push",
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    published(&mut client, |items| !items.is_empty());

    change(&mut client, 2, &NIX.replace("    b", "    FAIL"));
    published(&mut client, |items| items.is_empty());
    assert_nothing(&at(&mut client, "textDocument/hover", 3, 4), "hover");

    change(&mut client, 3, NIX);
    let items = published(&mut client, |items| !items.is_empty());
    assert_eq!(items[0]["message"], PREPARED);
    assert_eq!(first_hover(&mut client, 3, 4)["contents"], PREPARED);
}

#[test]
fn a_warning_says_why_a_block_reaches_no_server() {
    for (peer, last_line, reason) in [
        ("peeer", "b", "not configured"),
        ("peer", "FAIL", "refusing to prepare"),
    ] {
        let mut client = Setup {
            prepare_priorities: json!([peer]),
            ..Setup::default()
        }
        .start();
        open(
            &mut client,
            &NIX.replace("    b", &format!("    {last_line}")),
        );
        assert!(
            client.wait_for_log_message(reason, Duration::from_secs(10)),
            "{peer}"
        );
        let hover = at(&mut client, "textDocument/hover", 3, 4);
        assert_nothing(&hover, peer);
    }
}

/// The block itself stays the same, so only the edit makes the peer be asked
/// again.
#[test]
fn an_edit_elsewhere_asks_a_peer_again_that_did_not_answer() {
    let mut client = Setup {
        echo: "echo-document-push",
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    published(&mut client, |items| !items.is_empty());
    let hanging = NIX.replace("    b", "    HANG");
    change(&mut client, 2, &hanging);
    // Closed, once the limit has passed.
    published(&mut client, |items| items.is_empty());

    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": 3 },
            "contentChanges": [{ "range": range((0, 0), (0, 0)), "text": "# above\n" }]
        }),
    );
    let items = published(&mut client, |items| !items.is_empty());
    assert_eq!(items[0]["message"], PREPARED.replace("b\n", "HANG\n"));
    assert_eq!(items[0]["range"]["start"]["line"], 3);
}

#[test]
fn a_peer_that_died_is_started_again_for_the_next_edit() {
    let mut client = Setup {
        echo: "echo-document-push",
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    published(&mut client, |items| !items.is_empty());
    change(&mut client, 2, &NIX.replace("    b", "    DIE"));
    published(&mut client, |items| items.is_empty());

    change(&mut client, 3, &NIX.replace("    b", "    c"));
    let items = published(&mut client, |items| !items.is_empty());
    assert_eq!(items[0]["message"], PREPARED.replace("b\n", "c\n"));
}

/// Nobody has answered for the block, so an edit elsewhere asks about it again.
#[test]
fn an_edit_elsewhere_starts_a_peer_again_that_died_over_the_block() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("wire.log");
    let mut client = Setup {
        echo: "echo-document-push",
        wire_log: Some(log.clone()),
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    published(&mut client, |items| !items.is_empty());
    let dying = NIX.replace("    b", "    DIE");
    change(&mut client, 2, &dying);
    published(&mut client, |items| items.is_empty());
    let asked = on_the_wire(&log, PREPARE).len();

    change(&mut client, 3, &format!("# above\n{dying}"));
    let deadline = Instant::now() + Duration::from_secs(30);
    while on_the_wire(&log, PREPARE).len() == asked {
        assert!(Instant::now() < deadline, "the peer is not asked again");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_pushed_diagnostic_stays_over_an_edit_its_server_has_nothing_to_say_about() {
    let mut client = Setup {
        echo: "echo-document-push-changes",
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    let before = published(&mut client, |items| !items.is_empty());
    assert_eq!(before[0]["range"], first_line());
    change(
        &mut client,
        2,
        &format!("# above\n{}", NIX.replace("    b", "    c")),
    );
    let after = published(&mut client, |items| {
        items.iter().all(|item| item["range"] != first_line())
    });
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["range"], range((3, 4), (3, 26)));
}

/// It pulls for the edit before the peer answers, which takes two seconds here.
#[test]
fn an_editor_that_pulls_is_told_when_an_answer_moves_a_pushed_diagnostic() {
    let mut client = Setup {
        echo: "echo-document-push-changes",
        capabilities: json!({ "workspace": { "diagnostics": { "refreshSupport": true } } }),
        ..Setup::default()
    }
    .start();
    open(&mut client, &NIX.replace("    b", "    SLOW"));
    // A pull at the moment of the first push has been seen to miss it.
    loop {
        let message = client
            .receive_any_message(Duration::from_secs(10))
            .expect("the first push");
        answer_refresh(&mut client, &message);
        if message["params"]["diagnostics"].get(0).is_some() {
            break;
        }
    }
    pulled_until(&mut client, &first_line());
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": 2 },
            "contentChanges": [{ "range": range((2, 8), (2, 8)), "text": "\n      " }]
        }),
    );
    let before = pulled_until(&mut client, &range((2, 4), (3, 24)));
    assert_eq!(before.first(), Some(&first_line()));
}

/// The peer's five blanks are what stands for `${ab}` anyway.
#[test]
fn a_pushed_diagnostic_moves_when_the_peer_begins_or_ceases_to_change_the_text() {
    let mut client = Setup {
        echo: "echo-document-push-changes",
        placeholder: "     ",
        ..Setup::default()
    }
    .start();
    open(
        &mut client,
        "{\n  buildPhase = ''x=${pkgs.hello}/bin'';\n}\n",
    );
    let published_up_to = |client: &mut LspClient, end| {
        let expected = range((1, 17), (1, end));
        published(client, |items| {
            items.iter().any(|item| item["range"] == expected)
        });
    };
    published_up_to(&mut client, 36);
    for (version, old_end, name, end) in [(2, 31, "ab", 28), (3, 23, "pkgs.hello", 36)] {
        client.send_notification(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": URI, "version": version },
                "contentChanges": [{ "range": range((1, 21), (1, old_end)), "text": name }]
            }),
        );
        published_up_to(&mut client, end);
    }
}

/// Whether `message` is a refresh. No other follows an unanswered one.
fn answer_refresh(client: &mut LspClient, message: &Value) -> bool {
    let is_refresh = message["method"] == "workspace/diagnostic/refresh";
    if is_refresh {
        client.send_response(message["id"].clone(), Value::Null);
    }
    is_refresh
}

/// Pull once, and then only when told to, until a diagnostic is at `expected`.
/// Returns where it was before.
fn pulled_until(client: &mut LspClient, expected: &Value) -> Vec<Value> {
    let document = json!({ "textDocument": { "uri": URI } });
    let mut before = Vec::new();
    client.send_request_async("textDocument/diagnostic", document.clone());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let message = client
            .receive_any_message(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|| panic!("nothing at {expected}, only at {before:?}"));
        if answer_refresh(client, &message) {
            client.send_request_async("textDocument/diagnostic", document.clone());
        } else if let Some(item) = message["result"]["items"].get(0) {
            if item["range"] == *expected {
                return before;
            }
            before.push(item["range"].clone());
        }
    }
}

/// The interpolation grows by a line, and its placeholder stays the same.
#[test]
fn a_pushed_diagnostic_moves_with_an_edit_that_leaves_the_prepared_text_alone() {
    let mut client = Setup {
        echo: "echo-document-push-changes",
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    let before = published(&mut client, |items| !items.is_empty());
    assert_eq!(before[0]["range"], first_line());
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": 2 },
            "contentChanges": [{ "range": range((2, 8), (2, 8)), "text": "\n      " }]
        }),
    );
    let moved = range((2, 4), (3, 24));
    published(&mut client, |items| {
        items.iter().any(|item| item["range"] == moved)
    });

    // It does not go back when the text changes as well, for which the peer takes
    // two seconds.
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": 3 },
            "contentChanges": [{ "range": range((4, 4), (4, 5)), "text": "SLOW" }]
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    while let Some(params) = client.wait_for_notification(
        "textDocument/publishDiagnostics",
        deadline.saturating_duration_since(Instant::now()),
    ) {
        let items = params["diagnostics"].as_array().unwrap();
        assert!(!items.is_empty());
        for item in items {
            assert_eq!(item["range"], moved);
        }
    }
    // Quiet because nothing moved, not because nothing happened.
    let hover = first_hover(&mut client, 4, 5);
    assert!(hover["contents"].as_str().unwrap().contains("SLOW"));
}

#[test]
fn a_definition_in_its_own_prepared_block_is_placed_and_one_in_another_is_left_out() {
    // Two injections of the Nix query, hence two virtual documents.
    let text = "{\n  buildPhase = ''\n    x=${a}; function go\n    go\n  '';\n  \
                y = /* bash */ ''\n    x=${a}; function run\n    go; run\n  '';\n}\n";
    let mut client = Setup {
        echo: "cross-region",
        ..Setup::default()
    }
    .start();
    open(&mut client, text);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut definition = |line, character| loop {
        let response = at(&mut client, "textDocument/definition", line, character);
        if !response["result"].is_null() || Instant::now() > deadline {
            break response["result"].clone();
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let run = definition(7, 9);
    let run = run.get(0).unwrap_or(&run);
    assert_eq!(run["uri"], URI);
    assert_eq!(run["range"], range((6, 21), (6, 24)));
    let go = definition(3, 5);
    assert_eq!(go.get(0).unwrap_or(&go)["range"]["start"]["line"], 2);
    let foreign = at(&mut client, "textDocument/definition", 7, 5);
    assert_nothing(&foreign, "definition");
}

#[test]
fn a_save_that_an_edit_overtook_is_not_sent() {
    let dir = tempfile::TempDir::new().unwrap();
    let log = dir.path().join("wire.log");
    let mut client = Setup {
        wire_log: Some(log.clone()),
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    first_hover(&mut client, 3, 4);
    let asked = on_the_wire(&log, PREPARE).len();
    change(&mut client, 2, &NIX.replace("    b", "    SLOW"));
    save(&mut client);
    let deadline = Instant::now() + Duration::from_secs(10);
    while on_the_wire(&log, PREPARE).len() == asked {
        assert!(Instant::now() < deadline, "the peer is not asked");
        std::thread::sleep(Duration::from_millis(20));
    }
    change(&mut client, 3, &NIX.replace("    b", "    c"));
    let hover = first_hover(&mut client, 3, 4);
    assert_eq!(hover["contents"], PREPARED.replace("b\n", "c\n"));
    assert_eq!(on_the_wire(&log, "textDocument/didSave"), [""; 0]);
    // The peer need not go on with the text before.
    let deadline = Instant::now() + Duration::from_secs(10);
    while on_the_wire(&log, "$/cancelRequest").is_empty() {
        assert!(Instant::now() < deadline, "the peer is not told");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_request_behind_an_edit_waits_for_the_peer() {
    let mut client = Setup::default().start();
    open(&mut client, NIX);
    first_hover(&mut client, 3, 4);
    // The peer takes two seconds for this text.
    change(&mut client, 2, &NIX.replace("    b", "    SLOW"));
    let hover = at(&mut client, "textDocument/hover", 3, 4);
    assert_eq!(
        hover["result"]["contents"],
        PREPARED.replace("b\n", "SLOW\n"),
        "{hover}"
    );
}

/// Nobody asks the server anything, so only the pass for the new settings can
/// bring it the text.
#[test]
fn naming_the_peer_later_prepares_the_open_block_and_unnaming_it_restores_it() {
    let mut client = Setup {
        echo: "echo-document-push",
        prepare_priorities: json!([]),
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    let as_it_is = published(&mut client, |items| !items.is_empty())[0]["message"].clone();
    assert_ne!(as_it_is, PREPARED);
    for (priorities, expected) in [(json!(["peer"]), json!(PREPARED)), (json!([]), as_it_is)] {
        client.send_notification(
            "workspace/didChangeConfiguration",
            json!({ "settings": { "kakehashi": { "languages": { "nix": { "bridge": { "bash": {
                "aggregation": { (PREPARE): { "priorities": priorities } }
            } } } } } } }),
        );
        published(&mut client, |items| {
            items.iter().any(|item| item["message"] == expected)
        });
    }
}

/// The item came while the block had no gap, and could be resolved then.
#[test]
fn an_item_from_before_the_block_got_a_gap_stays_unresolved() {
    for (mode, list, params, resolve, lazy) in [
        (
            "completion-resolve",
            "textDocument/completion",
            json!({ "position": { "line": 3, "character": 5 } }),
            "completionItem/resolve",
            "detail",
        ),
        (
            "code-action-lazy",
            "textDocument/codeAction",
            json!({ "range": range((3, 4), (3, 5)), "context": { "diagnostics": [] } }),
            "codeAction/resolve",
            "edit",
        ),
        (
            "inlay-hint-resolve",
            "textDocument/inlayHint",
            json!({ "range": range((2, 0), (4, 0)) }),
            "inlayHint/resolve",
            "tooltip",
        ),
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        let log = dir.path().join("wire.log");
        let mut client = Setup {
            echo: mode,
            wire_log: Some(log.clone()),
            capabilities: json!({ "textDocument": { "codeAction": {
                "dataSupport": true,
                "resolveSupport": { "properties": ["edit"] },
                "codeActionLiteralSupport": { "codeActionKind": { "valueSet": [] } }
            } } }),
            ..Setup::default()
        }
        .start();
        open(&mut client, &NIX.replace("${pkgs.hello}", "y"));
        let mut params = params;
        params["textDocument"] = json!({ "uri": URI });
        let deadline = Instant::now() + Duration::from_secs(30);
        let item = loop {
            let result = client.send_request(list, params.clone())["result"].take();
            let items = result.get("items").unwrap_or(&result);
            if let Some(item) = items.get(0) {
                break item.clone();
            }
            assert!(Instant::now() < deadline, "{mode}: {result}");
        };
        let resolved = client.send_request(resolve, item.clone());
        assert!(!resolved["result"][lazy].is_null(), "{mode}: {resolved}");
        // Its edits are still open, so nobody may prepare it.
        assert_eq!(on_the_wire(&log, PREPARE), [""; 0], "{mode}");

        let typed = json!({ "range": range((2, 6), (2, 7)), "text": "${pkgs.hello}" });
        client.send_notification(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": URI, "version": 2 },
                "contentChanges": [typed]
            }),
        );
        while on_the_wire(&log, PREPARE).is_empty() {
            assert!(Instant::now() < deadline, "{mode}: the edit never came");
            std::thread::sleep(Duration::from_millis(20));
        }
        let resolved = client.send_request(resolve, item.clone());
        assert!(resolved["result"][lazy].is_null(), "{mode}: {resolved}");
    }
}

#[test]
fn a_command_right_behind_an_edit_waits_for_the_peer() {
    let mut client = Setup {
        echo: "edit-until-synced",
        ..Setup::default()
    }
    .start();
    open(&mut client, NIX);
    let holds = |client: &mut LspClient, text: &str| {
        let holds = json!({ "command": "mock.holds", "arguments": [text] });
        client.send_request("workspace/executeCommand", holds)["result"] == json!(true)
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while !holds(&mut client, PREPARED) {
        assert!(Instant::now() < deadline, "the block is never open");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The peer takes a moment for this text.
    change(&mut client, 2, &NIX.replace("    b", "    PAUSE"));
    assert!(holds(&mut client, "PAUSE"));
}
