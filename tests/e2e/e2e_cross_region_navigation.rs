//! Cross-region navigation: a downstream server that indexes every opened
//! document (R's languageserver does) answers a definition or references
//! request from one injection region with locations in ANOTHER region's
//! virtual document. kakehashi maps those back onto the host document, so
//! the editor can jump between code chunks of one file.
//!
//! The `cross-region` mock mode stands in for such a server.

use crate::helpers::lsp_client::LspClient;
use crate::helpers::lsp_polling::poll_until;
use crate::helpers::lua_bridge::shutdown_client;
use serde_json::{Value, json};

fn mock_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mock-lsp-formatter")
}

const MARKDOWN_URI: &str = "file:///test_cross_region.md";

/// Line 3 defines `greet` (at column 9) in the first chunk; line 9 calls it
/// from the second chunk; line 10 calls `far`, which the mock answers with a
/// line past the end of the other chunk.
const MARKDOWN: &str =
    "# T\n\n```lua\nfunction greet() end\n```\n\ntext\n\n```lua\ngreet()\nfar()\n```\n";

fn init_client() -> (LspClient, tempfile::TempDir) {
    let config_dir = tempfile::TempDir::new().expect("temp dir");
    let config_path = config_dir.path().join("cross_region.toml");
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
            "capabilities": {},
            "workspaceFolders": null,
            "initializationOptions": {
                "languageServers": {
                    "mock-cross-region": {
                        "cmd": [mock_bin(), "cross-region"],
                        "languages": ["lua"]
                    }
                }
            }
        }),
    );
    client.send_notification("initialized", json!({}));
    client.send_notification(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": MARKDOWN_URI,
                "languageId": "markdown",
                "version": 1,
                "text": MARKDOWN
            }
        }),
    );
    (client, config_dir)
}

fn request_at(client: &mut LspClient, method: &str, line: u32, character: u32) -> Value {
    let mut params = json!({
        "textDocument": { "uri": MARKDOWN_URI },
        "position": { "line": line, "character": character }
    });
    if method == "textDocument/references" {
        params["context"] = json!({ "includeDeclaration": true });
    }
    let response = client.send_request(method, params);
    assert!(
        response.get("error").is_none(),
        "{method} must not fail: {response:?}"
    );
    response["result"].clone()
}

/// `(uri, start line, start character)` of every location, sorted.
fn starts(result: &Value) -> Vec<(String, u64, u64)> {
    let mut starts: Vec<_> = result
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|location| {
            let uri = location
                .get("uri")
                .or_else(|| location.get("targetUri"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let range = location
                .get("range")
                .or_else(|| location.get("targetSelectionRange"))
                .expect("location carries a range");
            (
                uri,
                range["start"]["line"].as_u64().unwrap(),
                range["start"]["character"].as_u64().unwrap(),
            )
        })
        .collect();
    starts.sort();
    starts
}

/// Poll until the first chunk is open downstream (the mock can only find
/// `greet` once the eager open of the first chunk has landed).
fn poll_definition_of_greet(client: &mut LspClient) -> Option<Value> {
    poll_until(50, 100, || {
        let result = request_at(client, "textDocument/definition", 9, 1);
        (!starts(&result).is_empty()).then_some(result)
    })
}

#[test]
fn e2e_definition_jumps_to_another_injection_region() {
    let (mut client, _config_dir) = init_client();

    let result = poll_definition_of_greet(&mut client)
        .expect("definition from the second chunk must reach the first chunk");
    assert_eq!(
        starts(&result),
        vec![(MARKDOWN_URI.to_string(), 3, 9)],
        "the other chunk's location is translated onto the host document"
    );

    shutdown_client(&mut client);
}

#[test]
fn e2e_references_include_other_injection_regions() {
    let (mut client, _config_dir) = init_client();
    poll_definition_of_greet(&mut client).expect("both chunks are open downstream");

    let result = request_at(&mut client, "textDocument/references", 9, 1);
    assert_eq!(
        starts(&result),
        vec![
            (MARKDOWN_URI.to_string(), 3, 9),
            (MARKDOWN_URI.to_string(), 9, 0),
        ],
        "references from every chunk are reported in host coordinates"
    );

    shutdown_client(&mut client);
}

#[test]
fn e2e_cross_region_target_outside_its_region_is_dropped() {
    let (mut client, _config_dir) = init_client();
    poll_definition_of_greet(&mut client).expect("both chunks are open downstream");

    // The mock answers `far` with line 99 of the first chunk's virtual
    // document, which has one line: mapping it would land on unrelated host
    // text, so it must be dropped instead.
    let result = request_at(&mut client, "textDocument/definition", 10, 1);
    assert!(
        starts(&result).is_empty(),
        "an out-of-region target must not be mapped onto the host: {result:?}"
    );

    shutdown_client(&mut client);
}
