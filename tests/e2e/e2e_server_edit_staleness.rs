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

fn markdown() -> (String, u64) {
    let mut text = String::new();
    for block in 0..LEADING_BLOCKS {
        text.push_str(&format!("```lua\nlocal v{block} = {block}\n```\n\n"));
    }
    let edited_line = text.lines().count() as u64 + 1;
    text.push_str("```lua\nlocal target = victim\n```\n");
    (text, edited_line)
}

fn init_client(text: &str) -> (LspClient, tempfile::TempDir) {
    let config_dir = tempfile::TempDir::new().expect("temp dir");
    let config_path = config_dir.path().join("server_edit.toml");
    std::fs::write(&config_path, "").expect("write config");
    let mut client = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().expect("utf-8 path"))
        .build();
    client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": { "workspace": {
                "applyEdit": true,
                "workspaceEdit": { "documentChanges": true }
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
    let (text, edited_line) = markdown();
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
