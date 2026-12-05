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
use rstest::rstest;
use serde_json::{Value, json};
use std::time::Duration;

fn mock_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mock-lsp-formatter")
}

const MARKDOWN_URI: &str = "file:///test_cross_region.md";

/// Line 3 defines `greet` (at column 9) in the first chunk; line 9 calls it
/// from the second chunk; line 10 calls `far`, which the mock answers with a
/// line past the end of the other chunk; line 11 calls `mixed`, answered with
/// that line and the other chunk's start.
const MARKDOWN: &str =
    "# T\n\n```lua\nfunction greet() end\n```\n\ntext\n\n```lua\ngreet()\nfar()\nmixed()\n```\n";

fn init_client() -> (LspClient, tempfile::TempDir) {
    init_client_with("cross-region", MARKDOWN)
}

fn init_client_with(mode: &str, text: &str) -> (LspClient, tempfile::TempDir) {
    init_client_with_options(
        json!({
            "languageServers": {
                "mock-cross-region": {
                    "cmd": [mock_bin(), mode],
                    "languages": ["lua"]
                }
            }
        }),
        json!({}),
        text,
    )
}

fn init_client_with_options(
    initialization_options: Value,
    capabilities: Value,
    text: &str,
) -> (LspClient, tempfile::TempDir) {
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
            "capabilities": capabilities,
            "workspaceFolders": null,
            "initializationOptions": initialization_options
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
                "text": text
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

/// Every goto-family method maps a sibling-region hit, whether the client
/// receives `Location`s or `LocationLink`s (whose two ranges are each
/// translated). The mock always answers with a `Location`, so a downstream
/// `LocationLink` with distinct target ranges is not exercised here.
#[rstest]
fn e2e_goto_family_jumps_to_another_injection_region(
    #[values(
        ("textDocument/definition", "definition"),
        ("textDocument/typeDefinition", "typeDefinition"),
        ("textDocument/implementation", "implementation"),
        ("textDocument/declaration", "declaration")
    )]
    method: (&str, &str),
    #[values(false, true)] link_support: bool,
) {
    let (method, capability) = method;
    let (mut client, _config_dir) = init_client_with_options(
        json!({
            "languageServers": {
                "mock-cross-region": {
                    "cmd": [mock_bin(), "cross-region"],
                    "languages": ["lua"]
                }
            }
        }),
        json!({ "textDocument": { capability: { "linkSupport": link_support } } }),
        MARKDOWN,
    );

    let result = poll_until(50, 100, || {
        let result = request_at(&mut client, method, 9, 1);
        (!starts(&result).is_empty()).then_some(result)
    })
    .unwrap_or_else(|| panic!("{method} from the second chunk must reach the first chunk"));
    let greet = json!({
        "start": { "line": 3, "character": 9 },
        "end": { "line": 3, "character": 14 }
    });
    let expected = if link_support {
        json!([{
            "targetUri": MARKDOWN_URI,
            "targetRange": greet,
            "targetSelectionRange": greet
        }])
    } else {
        json!([{ "uri": MARKDOWN_URI, "range": greet }])
    };
    assert_eq!(result, expected, "{method} maps onto the first chunk");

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

    // Only the out-of-region target goes: the in-region one in the same
    // answer still maps onto the first chunk's start.
    let result = request_at(&mut client, "textDocument/definition", 11, 1);
    assert_eq!(
        starts(&result),
        vec![(MARKDOWN_URI.to_string(), 3, 0)],
        "the in-region target of a mixed answer survives: {result:?}"
    );

    shutdown_client(&mut client);
}

/// The first chunk opens with a header line, so an edit can change which
/// line `greet` sits on without touching the chunk's first byte (that would
/// reopen the virtual document instead of sending the `didChange` that
/// releases the mock's parked reply).
const MARKDOWN_WITH_HEADER: &str =
    "# T\n\n```lua\n-- header\nfunction greet() end\n```\n\ntext\n\n```lua\ngreet()\n```\n";

#[test]
fn e2e_cross_region_answer_for_an_edited_host_is_dropped() {
    let (mut client, _config_dir) = init_client_with("cross-region-delayed", MARKDOWN_WITH_HEADER);
    // References are answered at once in this mode: wait until both chunks
    // are open downstream.
    poll_until(50, 100, || {
        let result = request_at(&mut client, "textDocument/references", 10, 1);
        (starts(&result).len() == 2).then_some(())
    })
    .expect("both chunks are open downstream");

    let request_id = client.send_request_async(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": MARKDOWN_URI },
            "position": { "line": 10, "character": 1 }
        }),
    );
    assert!(
        client.wait_for_log_message("cross-region-definition-started", Duration::from_secs(10)),
        "definition must reach the downstream before the edit"
    );
    // The parked answer says `greet` is on the first chunk's virtual line 1.
    // After this edit that line holds the inserted comment, so mapping the
    // old answer through the new geometry would point at the wrong line.
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 2 },
            "contentChanges": [{
                "text": "# T\n\n```lua\n-- header\n-- inserted\nfunction greet() end\n```\n\ntext\n\n```lua\ngreet()\n```\n"
            }]
        }),
    );
    let response = client.receive_response_for_id_public(request_id);
    assert!(
        response.get("error").is_none(),
        "definition must succeed: {response}"
    );
    assert!(
        starts(&response["result"]).is_empty(),
        "an answer computed before the host edit must not be mapped through the new geometry: {response}"
    );

    shutdown_client(&mut client);
}

/// A preferred server whose whole answer is dropped by the cross-region
/// checks must not win the fan-in: the next server's answer stands.
#[test]
fn e2e_dropped_cross_region_answer_does_not_mask_the_next_server() {
    let (mut client, _config_dir) = init_client_with_options(
        json!({
            "languageServers": {
                "mock-cross-region": {
                    "cmd": [mock_bin(), "cross-region"],
                    "languages": ["lua"]
                },
                "mock-definition": {
                    "cmd": [mock_bin(), "definition"],
                    "languages": ["lua"]
                }
            },
            "languages": {
                "markdown": {
                    "bridge": {
                        "lua": {
                            "aggregation": {
                                "textDocument/definition": {
                                    "priorities": ["mock-cross-region", "mock-definition"]
                                }
                            }
                        }
                    }
                }
            }
        }),
        json!({}),
        MARKDOWN,
    );
    // Only the cross-region server answers references: wait until it has
    // both chunks open, so its `far` answer really is a sibling-region link.
    poll_until(50, 100, || {
        let result = request_at(&mut client, "textDocument/references", 9, 1);
        (starts(&result).len() == 2).then_some(())
    })
    .expect("both chunks are open downstream");

    // The cross-region server answers `far` only with a link past the end of
    // the first chunk, which is dropped; the definition server answers the
    // requesting chunk's virtual line 1, i.e. host line 10.
    let result = request_at(&mut client, "textDocument/definition", 10, 1);
    assert_eq!(
        starts(&result),
        vec![(MARKDOWN_URI.to_string(), 10, 0)],
        "the lower-priority server's answer must stand: {result:?}"
    );

    shutdown_client(&mut client);
}

const OTHER_URI: &str = "file:///test_cross_region_other.md";

/// Another host whose chunk defines `greet` on its second line, so an edit
/// inside the chunk moves the definition without touching the chunk's
/// first byte (the region keeps its identity).
const OTHER_MARKDOWN: &str = "# B\n\n```lua\n-- header\nfunction greet() end\n```\n";

/// An answer computed before ANOTHER host was edited describes content the
/// editor no longer holds there; mapping it through that host's new
/// geometry would point at the wrong line, so it must be dropped.
#[test]
fn e2e_cross_region_answer_for_an_edited_other_host_is_dropped() {
    let (mut client, _config_dir) =
        init_client_with("cross-region-delayed", "# A\n\n```lua\ngreet()\n```\n");
    client.send_notification(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": OTHER_URI,
                "languageId": "markdown",
                "version": 1,
                "text": OTHER_MARKDOWN
            }
        }),
    );
    // References are answered at once in this mode: wait until the other
    // host's chunk is open downstream and maps onto that host.
    let references = poll_until(50, 100, || {
        let result = request_at(&mut client, "textDocument/references", 3, 1);
        (starts(&result).len() == 2).then_some(result)
    })
    .expect("both hosts' chunks are open downstream");
    assert_eq!(
        starts(&references),
        vec![
            (MARKDOWN_URI.to_string(), 3, 0),
            (OTHER_URI.to_string(), 4, 9),
        ],
        "an unedited other host's chunk maps onto that host"
    );

    let request_id = client.send_request_async(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": MARKDOWN_URI },
            "position": { "line": 3, "character": 1 }
        }),
    );
    assert!(
        client.wait_for_log_message("cross-region-definition-started", Duration::from_secs(10)),
        "definition must reach the downstream before the edit"
    );
    // The parked answer says `greet` is on the other chunk's virtual line 1,
    // which after this edit holds the inserted comment.
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": OTHER_URI, "version": 2 },
            "contentChanges": [{
                "text": "# B\n\n```lua\n-- header\n-- inserted\nfunction greet() end\n```\n"
            }]
        }),
    );
    let response = client.receive_response_for_id_public(request_id);
    assert!(
        response.get("error").is_none(),
        "definition must succeed: {response}"
    );
    assert!(
        starts(&response["result"]).is_empty(),
        "an answer computed before the other host's edit must not be mapped through its new geometry: {response}"
    );

    shutdown_client(&mut client);
}
