//! End-to-end tests for what an open document answers around a settings change.
//!
//! The parsers here come from the search paths and are loaded when a document
//! needs them, which is how installed languages work without any
//! `languages.<name>.parser` setting.
//!
//! Run with: `cargo test --features e2e --test e2e e2e_settings_reload::`

use crate::helpers::lsp_client::LspClient;
use crate::helpers::lsp_polling::poll_until;
use serde_json::{Value, json};
use std::time::Duration;

const URI: &str = "file:///settings_reload.lua";
const CONTENT_MODIFIED: i64 = -32801;

fn open_lua_document(client: &mut LspClient, text: &str) {
    client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": {}
        }),
    );
    client.send_notification("initialized", json!({}));
    client.send_notification(
        "textDocument/didOpen",
        json!({
            "textDocument": { "uri": URI, "languageId": "lua", "version": 1, "text": text }
        }),
    );
    wait_for_selection_range(client).expect("the document should be parsed after didOpen");
}

fn selection_range_params() -> Value {
    json!({
        "textDocument": { "uri": URI },
        "positions": [{ "line": 0, "character": 6 }]
    })
}

fn wait_for_selection_range(client: &mut LspClient) -> Option<()> {
    poll_until(100, 50, || {
        client.send_request("textDocument/selectionRange", selection_range_params())["result"]
            .is_array()
            .then_some(())
    })
}

/// Push a setting that no parse depends on. Any effective change reloads the
/// languages, so `round` keeps each push different from the one before.
fn push_setting(client: &mut LspClient, round: u64) {
    client.send_notification(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "kakehashi": {
            "features": { "textDocument/publishDiagnostics": { "debounceMs": 400 + round } }
        }}}),
    );
}

#[test]
fn a_settings_change_keeps_an_unedited_document_parsed() {
    let mut client = LspClient::new();
    open_lua_document(&mut client, "local x = 1\n");

    push_setting(&mut client, 1);
    assert!(
        client.wait_for_log_message("Configuration updated!", Duration::from_secs(10)),
        "the settings change should be applied"
    );

    assert!(
        wait_for_selection_range(&mut client).is_some(),
        "selectionRange should work again without an edit"
    );
    let tokens = client.send_request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": URI } }),
    );
    assert!(
        tokens["result"]["data"]
            .as_array()
            .is_some_and(|data| !data.is_empty()),
        "highlighting should come back without an edit: {tokens}"
    );
}

#[test]
fn a_settings_change_never_answers_as_if_the_document_had_no_tree() {
    let mut client = LspClient::new();
    open_lua_document(&mut client, &"local x = 1\n".repeat(500));

    // A request that waits for the reparse uses up the reload, so each kind of
    // request gets reloads of its own.
    for round in 1..=5 {
        push_setting(&mut client, 2 * round);
        for _ in 0..20 {
            let tokens = client.send_request(
                "textDocument/semanticTokens/full",
                json!({ "textDocument": { "uri": URI } }),
            );
            // `null` tells the client that the reload overtook the request.
            assert!(
                tokens["error"]["code"] == CONTENT_MODIFIED
                    || (tokens["error"].is_null() && tokens["result"].is_null())
                    || tokens["result"]["data"]
                        .as_array()
                        .is_some_and(|data| !data.is_empty()),
                "highlighting should not go away, round {round}: {tokens}"
            );
        }

        push_setting(&mut client, 2 * round + 1);
        for _ in 0..20 {
            let selection =
                client.send_request("textDocument/selectionRange", selection_range_params());
            assert!(
                selection["result"].is_array() || selection["error"]["code"] == CONTENT_MODIFIED,
                "selectionRange should wait for the reparse, round {round}: {selection}"
            );
        }
    }
}
