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
