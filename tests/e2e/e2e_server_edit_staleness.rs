//! A server-initiated edit is only placed with the geometry of the text it was
//! computed for (#1200).
//!
//! After a host edit, kakehashi knows the new text before the downstream
//! server does: the parse is published first and the `didChange` follows. A
//! `workspace/applyEdit` the server sends in between carries positions, and a
//! version, of the old text.

use crate::helpers::lsp_client::LspClient;
use crate::helpers::lsp_polling::poll_until;
use crate::helpers::lua_bridge::shutdown_client;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const MARKDOWN_URI: &str = "file:///test_server_edit_staleness.md";

/// Blocks before the edited one. The `didChange`s of a host edit go out block
/// by block after all of them are resolved, so the last block's lags the parse
/// by a time that grows with this number; that is what the test needs, and
/// injecting a delay would only imitate it.
const LEADING_BLOCKS: usize = 300;

const EDIT_TIMEOUT: Duration = Duration::from_secs(20);

fn markdown(leading_blocks: usize) -> (String, u64) {
    let mut text = String::new();
    for block in 0..leading_blocks {
        text.push_str(&format!("```lua\nlocal v{block} = {block}\n```\n\n"));
    }
    let edited_line = text.lines().count() as u64 + 1;
    text.push_str("```lua\nlocal target = victim\n```\n");
    (text, edited_line)
}

/// The config directory it returns also has the server's `wire.log`.
fn init_client(text: &str) -> (LspClient, tempfile::TempDir) {
    init_client_declaring(text, true)
}

fn init_client_declaring(text: &str, document_changes: bool) -> (LspClient, tempfile::TempDir) {
    let config_dir = tempfile::TempDir::new().expect("temp dir");
    let config_path = config_dir.path().join("server_edit.toml");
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
            "capabilities": { "workspace": {
                "applyEdit": true,
                "workspaceEdit": { "documentChanges": document_changes }
            } },
            "workspaceFolders": null,
            "initializationOptions": { "languageServers": {
                "mock-edit": {
                    "cmd": [env!("CARGO_BIN_EXE_mock-lsp-formatter"), "edit-until-synced"],
                    "languages": ["lua"]
                }
            }}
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
    (client, config_dir)
}

fn wire_log(config_dir: &tempfile::TempDir) -> std::path::PathBuf {
    config_dir.path().join("wire.log")
}

fn execute(command: &str) -> Value {
    json!({ "command": command, "arguments": [] })
}

/// The next edit that reached the editor before `deadline`, answered as
/// applied: `(new text, start line, start character)`.
fn next_forwarded_edit(client: &mut LspClient, deadline: Instant) -> (String, u64, u64) {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let (id, params) = client
        .wait_for_server_request("workspace/applyEdit", remaining)
        .expect("the server's edits reach the editor");
    client.send_response(id, json!({ "applied": true }));
    let change = &params["edit"]["documentChanges"][0];
    assert_eq!(change["textDocument"]["uri"], MARKDOWN_URI, "{params}");
    let edit = &change["edits"][0];
    let start = &edit["range"]["start"];
    (
        edit["newText"].as_str().expect("newText").to_string(),
        start["line"].as_u64().expect("line"),
        start["character"].as_u64().expect("character"),
    )
}

/// The server keeps sending the edit it computed for version 1 while the
/// editor changes the document. Placed in the text it was computed for, the
/// edit starts at the old line; at the new line it would replace the wrong
/// characters, so it must never get there. Once the server has the new text,
/// its edit goes through again.
#[test]
fn e2e_apply_edit_computed_before_a_host_edit_is_not_placed_in_the_new_text() {
    let (text, edited_line) = markdown(LEADING_BLOCKS);
    let (mut client, _config_dir) = init_client(&text);
    poll_until(300, 100, || {
        let held = client.send_request("workspace/executeCommand", execute("mock.holds"));
        (held["result"] == json!(true)).then_some(())
    })
    .expect("the last block is open downstream");

    let editing = client.send_request_async("workspace/executeCommand", execute("mock.edit"));
    assert_eq!(
        next_forwarded_edit(&mut client, Instant::now() + EDIT_TIMEOUT),
        ("stale".to_string(), edited_line, 15),
        "before the host edit, the server's edit is current and is forwarded"
    );

    // Move the word by one column (not touching the block's first byte, which
    // would end the region) and by one line.
    let insert = |line: u64, character: u64, text: &str| {
        let position = json!({ "line": line, "character": character });
        json!({ "range": { "start": position, "end": position }, "text": text })
    };
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 2 },
            "contentChanges": [insert(edited_line, 5, " "), insert(0, 0, "\n")]
        }),
    );

    // One deadline for the whole wait: were the `didChange` never sent, the
    // edit for the old text would stay current and be forwarded forever.
    let deadline = Instant::now() + EDIT_TIMEOUT;
    loop {
        let (new_text, line, character) = next_forwarded_edit(&mut client, deadline);
        if new_text == "fresh" {
            assert_eq!(
                (line, character),
                (edited_line + 1, 16),
                "an edit for the new text lands on the word's new place"
            );
            break;
        }
        // Forwarded before kakehashi processed the host edit: still current.
        assert_eq!(
            (line, character),
            (edited_line, 15),
            "an edit computed for the old text was placed in the new one"
        );
    }
    let edited = client.receive_response_for_id_public(editing);
    // Which refusals occurred depends on timing; shown to tell whether a run
    // hit the time between the parse and the `didChange`.
    eprintln!("refusals: {}", edited["result"]["refusals"]);

    shutdown_client(&mut client);
}

/// Turning the bridge off for a language closes the documents of its blocks,
/// and turning it on again opens them under the same names. An edit the server
/// computed for the first opening must not pass as one for the second.
#[test]
fn e2e_apply_edit_computed_before_a_reopening_is_not_placed_in_the_reopened_text() {
    let (mut client, config_dir) = init_client("```lua\nlocal target = victim\n```\n");
    let documents = |method: &str| -> Vec<String> {
        std::fs::read_to_string(wire_log(&config_dir))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix(method)?.strip_prefix('\t'))
            .map(str::to_string)
            .collect()
    };
    let bridge_lua = |client: &mut LspClient, enabled: bool| {
        client.send_notification(
            "workspace/didChangeConfiguration",
            json!({ "settings": { "languages": { "markdown": {
                "bridge": { "lua": { "enabled": enabled } }
            } } } }),
        );
    };
    poll_until(300, 100, || {
        let held = client.send_request("workspace/executeCommand", execute("mock.holds"));
        (held["result"] == json!(true)).then_some(())
    })
    .expect("the block is open downstream");
    client.send_request("workspace/executeCommand", execute("mock.compute"));

    bridge_lua(&mut client, false);
    poll_until(300, 100, || {
        (documents("textDocument/didClose").len() == 1).then_some(())
    })
    .expect("the block's document is closed");
    // The word moves by one column.
    let position = json!({ "line": 1, "character": 5 });
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 2 },
            "contentChanges": [{
                "range": { "start": position, "end": position },
                "text": " "
            }]
        }),
    );
    bridge_lua(&mut client, true);
    let opened = poll_until(300, 100, || {
        let opened = documents("textDocument/didOpen");
        (opened.len() == 2).then_some(opened)
    })
    .expect("the block's document is opened again");
    assert_eq!(opened[0], opened[1], "the document keeps its name");

    // The server can have the `didOpen` a moment before kakehashi notes its
    // version. Until then the edit is refused because no text is on record.
    let deadline = Instant::now() + EDIT_TIMEOUT;
    let mut refused_for_its_version = false;
    while !refused_for_its_version {
        let sending =
            client.send_request_async("workspace/executeCommand", execute("mock.send-computed"));
        let answer = loop {
            let message = client
                .receive_any_message(deadline.saturating_duration_since(Instant::now()))
                .expect("the server's edit is refused for its version");
            assert_ne!(
                message["method"], "workspace/applyEdit",
                "an edit computed for the first opening was placed in the second: {message}"
            );
            if message["id"] == json!(sending) && message.get("method").is_none() {
                break message;
            }
        };
        assert_eq!(answer["result"]["applied"], json!(false), "{answer}");
        refused_for_its_version = answer["result"]["failureReason"]
            .as_str()
            .is_some_and(|reason| reason.contains("computed against version 1 "));
    }

    // One computed for the second opening goes through.
    client.send_request("workspace/executeCommand", execute("mock.compute"));
    let sending =
        client.send_request_async("workspace/executeCommand", execute("mock.send-computed"));
    assert_eq!(
        next_forwarded_edit(&mut client, Instant::now() + EDIT_TIMEOUT),
        ("computed earlier".to_string(), 1, 16)
    );
    let answer = client.receive_response_for_id_public(sending);
    assert_eq!(answer["result"]["applied"], json!(true), "{answer}");

    shutdown_client(&mut client);
}

/// Have the server send the edit it computed, until one reaches the editor: a
/// host edit takes a moment to be parsed, and the edit is refused meanwhile.
/// Returns the ids of the command and of the edit, and the edit.
fn computed_edit_at_the_editor(client: &mut LspClient) -> (i64, Value, Value) {
    let deadline = Instant::now() + EDIT_TIMEOUT;
    loop {
        let sending =
            client.send_request_async("workspace/executeCommand", execute("mock.send-computed"));
        loop {
            let message = client
                .receive_any_message(deadline.saturating_duration_since(Instant::now()))
                .expect("the server's edit reaches the editor");
            if message["method"] == "workspace/applyEdit" {
                let edit = message["params"]["edit"].clone();
                return (sending, message["id"].clone(), edit);
            }
            if message["id"] == json!(sending) && message.get("method").is_none() {
                break;
            }
        }
    }
}

/// The user can type while the edit is on its way to the editor. Only the
/// editor can notice that, by the version it gave the text the edit is for, and
/// the server has to learn that its edit was not applied.
#[test]
fn e2e_apply_edit_names_the_editors_version_and_relays_its_refusal() {
    let (mut client, _config_dir) = init_client("```lua\nlocal target = victim\n```\n");
    poll_until(300, 100, || {
        let held = client.send_request("workspace/executeCommand", execute("mock.holds"));
        (held["result"] == json!(true)).then_some(())
    })
    .expect("the block is open downstream");
    client.send_request(
        "workspace/executeCommand",
        json!({ "command": "mock.compute", "arguments": ["unversioned"] }),
    );
    // Outside the block, so the server's version of it stays 1.
    let top = json!({ "line": 0, "character": 0 });
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 41 },
            "contentChanges": [{ "range": { "start": top, "end": top }, "text": "\n" }]
        }),
    );

    let (sending, id, edit) = computed_edit_at_the_editor(&mut client);
    assert_eq!(
        edit,
        json!({ "documentChanges": [{
            "textDocument": { "uri": MARKDOWN_URI, "version": 41 },
            "edits": [{
                "range": {
                    "start": { "line": 2, "character": 15 },
                    "end": { "line": 2, "character": 21 }
                },
                "newText": "computed earlier"
            }]
        }] })
    );

    // The editor is at version 42 by now.
    client.send_response(
        id,
        json!({ "applied": false, "failureReason": "document has changed", "failedChange": 0 }),
    );
    let answer = client.receive_response_for_id_public(sending);
    assert_eq!(
        answer["result"],
        // The server sent a map, in which the editor's index means nothing.
        json!({ "applied": false, "failureReason": "document has changed" }),
        "{answer}"
    );

    shutdown_client(&mut client);
}

#[test]
fn e2e_apply_edit_keeps_its_shape_for_an_editor_without_document_changes() {
    let (mut client, _config_dir) =
        init_client_declaring("```lua\nlocal target = victim\n```\n", false);
    poll_until(300, 100, || {
        let held = client.send_request("workspace/executeCommand", execute("mock.holds"));
        (held["result"] == json!(true)).then_some(())
    })
    .expect("the block is open downstream");
    client.send_request(
        "workspace/executeCommand",
        json!({ "command": "mock.compute", "arguments": ["unversioned"] }),
    );

    let (sending, id, edit) = computed_edit_at_the_editor(&mut client);
    assert_eq!(edit["documentChanges"], json!(null), "{edit}");
    assert_eq!(
        edit["changes"][MARKDOWN_URI][0]["range"]["start"],
        json!({ "line": 1, "character": 15 })
    );
    client.send_response(id, json!({ "applied": true }));
    client.receive_response_for_id_public(sending);

    shutdown_client(&mut client);
}

/// Accepting a completion edits the document and runs the item's command at
/// once. The command has to find the server with that edit.
#[test]
fn e2e_command_right_behind_an_edit_runs_on_the_edited_text() {
    // Enough for a command that does not wait to overtake the edit, and few
    // enough for a slow machine to forward it within the time a command waits.
    let (text, edited_line) = markdown(100);
    let (mut client, _config_dir) = init_client(&text);
    poll_until(300, 100, || {
        let held = client.send_request("workspace/executeCommand", execute("mock.holds"));
        (held["result"] == json!(true)).then_some(())
    })
    .expect("the last block is open downstream");

    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 2 },
            "contentChanges": [{
                "range": {
                    "start": { "line": edited_line, "character": 15 },
                    "end": { "line": edited_line, "character": 21 }
                },
                "text": "other"
            }]
        }),
    );
    let held = client.send_request(
        "workspace/executeCommand",
        json!({ "command": "mock.holds", "arguments": ["target = other"] }),
    );
    assert_eq!(
        held["result"],
        json!(true),
        "the server does not have the text of the edit yet"
    );

    shutdown_client(&mut client);
}

/// A command can go on working with the text it started from after the server
/// has received a newer one, and an edit without a version does not say so.
#[test]
fn e2e_unversioned_edit_is_refused_when_the_text_changed_during_its_command() {
    let (mut client, config_dir) = init_client("```lua\nlocal target = victim\n```\n");
    poll_until(300, 100, || {
        let held = client.send_request("workspace/executeCommand", execute("mock.holds"));
        (held["result"] == json!(true)).then_some(())
    })
    .expect("the block is open downstream");
    let command =
        |command: &str, argument: &str| json!({ "command": command, "arguments": [argument] });
    client.send_request(
        "workspace/executeCommand",
        command("mock.compute", "unversioned"),
    );
    let received = |method: &str| {
        std::fs::read_to_string(wire_log(&config_dir))
            .unwrap_or_default()
            .matches(method)
            .count()
    };
    let before = received("workspace/executeCommand");
    let sending = client.send_request_async(
        "workspace/executeCommand",
        command("mock.send-computed", "after-next-change"),
    );
    poll_until(300, 100, || {
        (received("workspace/executeCommand") > before).then_some(())
    })
    .expect("the server starts the command");
    let position = json!({ "line": 1, "character": 5 });
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 2 },
            "contentChanges": [{ "range": { "start": position, "end": position }, "text": " " }]
        }),
    );
    // The server holds its edit back until a command arrives behind the text. A
    // command waits for the text only for a limited time, so this one is sent when
    // the text is there. By the time it arrives, the text is on record as well.
    poll_until(300, 100, || {
        (received("textDocument/didChange") > 0).then_some(())
    })
    .expect("the server is sent the new text");
    client.send_request_async("workspace/executeCommand", execute("mock.holds"));
    let deadline = Instant::now() + EDIT_TIMEOUT;
    let answer = loop {
        let message = client
            .receive_any_message(deadline.saturating_duration_since(Instant::now()))
            .expect("the command is answered");
        assert_ne!(
            message["method"], "workspace/applyEdit",
            "an edit computed for the old text was placed in the new one: {message}"
        );
        if message["id"] == json!(sending) && message.get("method").is_none() {
            break message;
        }
    };
    assert_eq!(answer["result"]["applied"], json!(false), "{answer}");
    assert!(
        answer["result"]["failureReason"]
            .as_str()
            .is_some_and(|reason| reason.contains("while the server was working on the edit")),
        "{answer}"
    );

    // The next command knows the text, and its edit goes through at once.
    client.send_request(
        "workspace/executeCommand",
        command("mock.compute", "unversioned"),
    );
    let sending =
        client.send_request_async("workspace/executeCommand", execute("mock.send-computed"));
    assert_eq!(
        next_forwarded_edit(&mut client, Instant::now() + EDIT_TIMEOUT),
        ("computed earlier".to_string(), 1, 16)
    );
    let answer = client.receive_response_for_id_public(sending);
    assert_eq!(answer["result"]["applied"], json!(true), "{answer}");

    shutdown_client(&mut client);
}
