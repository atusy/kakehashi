//! A request sees every change of the text that was sent before it, whatever
//! else the server is doing with the document. (The one exception, a reopening that
//! takes longer than the server lets a request wait, does not come up here.) A
//! request about a parsed text that waits for nothing sees no change that was sent
//! after it (#342).
//!
//! Each test sends a burst of messages without waiting in between, as an
//! editor does. The asked language server is attached to the host document, so
//! the text it answers with is the one the request was forwarded with.

use crate::helpers::lsp_client::LspClient;
use crate::helpers::lsp_polling::poll_until;
use crate::helpers::lua_bridge::shutdown_client;
use serde_json::{Value, json};

const URI: &str = "file:///test_text_order.md";

/// Makes the parse behind an edit last long enough that the next messages of
/// a burst arrive while it runs.
const BLOCKS: usize = 300;

/// Rounds of a burst. Which messages the server reads together is up to the
/// operating system, so a single round could pass by luck.
const ROUNDS: usize = 10;

fn markdown(marker: &str) -> String {
    let mut text = format!("{marker}\n\n");
    for block in 0..BLOCKS {
        text.push_str(&format!("```lua\nlocal v{block} = {block}\n```\n\n"));
    }
    text
}

fn client() -> (LspClient, tempfile::TempDir) {
    let config_dir = tempfile::TempDir::new().expect("temp dir");
    let config_path = config_dir.path().join("text_order.toml");
    std::fs::write(
        &config_path,
        "[languages.markdown.bridge._self]\nenabled = true\n",
    )
    .expect("write config");
    let mut client = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().expect("utf-8 path"))
        .build();
    client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": {},
            "workspaceFolders": null,
            "initializationOptions": { "languageServers": {
                "mock": {
                    "cmd": [env!("CARGO_BIN_EXE_mock-lsp-formatter"), "open-documents"],
                    "languages": ["markdown"]
                }
            }}
        }),
    );
    client.send_notification("initialized", json!({}));
    open(&mut client, "round-0");
    (client, config_dir)
}

fn open(client: &mut LspClient, marker: &str) {
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": URI, "languageId": "markdown", "version": 1, "text": markdown(marker)
        }}),
    );
}

fn first_line_replaced(version: usize, old: &str, new: &str) -> Value {
    json!({
        "textDocument": { "uri": URI, "version": version },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": old.len() }
            },
            "text": new
        }]
    })
}

fn replace_first_line(client: &mut LspClient, version: usize, old: &str, new: &str) {
    client.send_notification(
        "textDocument/didChange",
        first_line_replaced(version, old, new),
    );
}

fn save(client: &mut LspClient) {
    client.send_notification(
        "textDocument/didSave",
        json!({ "textDocument": { "uri": URI } }),
    );
}

fn hover_params() -> Value {
    json!({ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 0 } })
}

/// The first line of the text a hover was answered for.
fn answered_line(response: &Value) -> Option<String> {
    let observation: Value =
        serde_json::from_str(response["result"]["contents"].as_str()?).expect("json contents");
    Some(observation["text"].as_str()?.lines().next()?.to_string())
}

fn wait_until_answering(client: &mut LspClient, marker: &str) {
    poll_until(100, 100, || {
        let response = client.send_request("textDocument/hover", hover_params());
        (answered_line(&response).as_deref() == Some(marker)).then_some(())
    })
    .expect("the server answers for the opened text");
}

#[test]
fn e2e_request_behind_a_save_sees_the_edit_before_it() {
    let (mut client, _config) = client();
    wait_until_answering(&mut client, "round-0");

    let mut line = "round-0".to_string();
    for round in 1..=ROUNDS {
        let (saved, unsaved) = (format!("saved-{round}"), format!("round-{round}"));
        replace_first_line(&mut client, 2 * round, &line, &saved);
        save(&mut client);
        replace_first_line(&mut client, 2 * round + 1, &saved, &unsaved);
        let id = client.send_request_async("textDocument/hover", hover_params());

        let response = client.receive_response_for_id_public(id);
        assert_eq!(answered_line(&response).as_deref(), Some(unsaved.as_str()));
        line = unsaved;
    }
    shutdown_client(&mut client);
}

#[test]
fn e2e_request_does_not_see_the_edit_behind_it() {
    let (mut client, _config) = client();

    for round in 0..ROUNDS {
        let (line, next) = (format!("round-{round}"), format!("round-{}", round + 1));
        wait_until_answering(&mut client, &line);
        let id = client.send_request_then_notification(
            ("textDocument/hover", hover_params()),
            (
                "textDocument/didChange",
                first_line_replaced(round + 2, &line, &next),
            ),
        );

        let response = client.receive_response_for_id_public(id);
        assert_eq!(answered_line(&response).as_deref(), Some(line.as_str()));
    }
    shutdown_client(&mut client);
}

#[test]
fn e2e_request_behind_a_save_sees_the_full_text_sync_before_it() {
    let (mut client, _config) = client();
    wait_until_answering(&mut client, "round-0");

    for round in 1..=ROUNDS {
        let line = format!("round-{round}");
        for (version, marker) in [(2 * round, "saved"), (2 * round + 1, line.as_str())] {
            client.send_notification(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": URI, "version": version },
                    "contentChanges": [{ "text": markdown(marker) }]
                }),
            );
            save(&mut client);
        }
        let id = client.send_request_async("textDocument/hover", hover_params());

        let response = client.receive_response_for_id_public(id);
        assert_eq!(answered_line(&response).as_deref(), Some(line.as_str()));
    }
    shutdown_client(&mut client);
}

#[test]
fn e2e_request_behind_a_reopen_sees_the_edit_after_it() {
    let (mut client, _config) = client();
    wait_until_answering(&mut client, "round-0");

    for round in 1..=ROUNDS {
        let (opened, edited) = (format!("opened-{round}"), format!("round-{round}"));
        client.send_notification(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": URI } }),
        );
        open(&mut client, &opened);
        replace_first_line(&mut client, 2, &opened, &edited);
        let id = client.send_request_async("textDocument/hover", hover_params());

        // The language server may still be attaching to the reopened document,
        // so there may be no answer yet; there must be none for another text.
        let response = client.receive_response_for_id_public(id);
        assert!(response.get("error").is_none(), "{response}");
        let line = answered_line(&response);
        assert!(
            line.as_deref().is_none_or(|line| line == edited),
            "answered for {line:?} instead of {edited}"
        );
        wait_until_answering(&mut client, &edited);
    }
    shutdown_client(&mut client);
}
