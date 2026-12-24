//! End-to-end test for Lua document link in Markdown code blocks via kakehashi binary.
//!
//! This test verifies the full bridge infrastructure wiring for document link:
//! - kakehashi binary spawned via LspClient (not direct BridgeConnection)
//! - Markdown document with Lua code block opened via didOpen
//! - Document link request sent
//! - kakehashi detects injection, spawns lua-ls, and transforms coordinates
//!
//! Run with: `cargo test --features e2e --test e2e e2e_lsp_lua_document_link::`
//!
//! **Requirements**: lua-language-server must be installed and in PATH.
//! **Note**: lua-ls may not support documentLink (returns method not found), so
//! this test mainly verifies the kakehashi infrastructure is wired correctly.

use crate::helpers::lsp_client::LspClient;
use crate::helpers::lua_bridge::{create_lua_configured_client, shutdown_client};
use serde_json::{Value, json};

fn mock_formatter_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mock-lsp-formatter")
}

fn document_links_with_retry(client: &mut LspClient, uri: &str) -> Vec<Value> {
    document_links_until(client, uri, 1)
}

/// Each block is asked about on its own, so while the server starts a list can
/// lack some of them.
fn document_links_until(client: &mut LspClient, uri: &str, count: usize) -> Vec<Value> {
    for _ in 0..300 {
        let response = client.send_request(
            "textDocument/documentLink",
            json!({ "textDocument": { "uri": uri } }),
        );
        assert!(
            response.get("error").is_none(),
            "unexpected response: {response}"
        );
        if let Some(links) = response["result"].as_array()
            && links.len() >= count
        {
            return links.clone();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("timed out waiting for {count} document link(s)");
}

fn init_mock_document_link_client(
    mode: &str,
    language: &str,
    host: bool,
    cancel_dir: Option<&std::path::Path>,
) -> (LspClient, tempfile::TempDir) {
    let config_dir = tempfile::TempDir::new().expect("config temp dir");
    let config_path = config_dir.path().join("document_link_resolve.toml");
    std::fs::write(&config_path, "").expect("write config");
    let builder = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().expect("UTF-8 config path"));
    let builder = match cancel_dir {
        Some(dir) => builder.env("MOCK_LSP_CANCEL_DIR", dir.to_string_lossy()),
        None => builder,
    };
    let mut client = builder.build();
    let mut initialization_options = json!({ "languageServers": {
        "mock-document-link": {
            "cmd": [mock_formatter_bin(), mode],
            "languages": [language]
        }
    }});
    if host {
        initialization_options["languages"] = json!({
            (language): { "bridge": { "_self": { "enabled": true } } }
        });
    }
    let init = client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": {},
            "workspaceFolders": null,
            "initializationOptions": initialization_options
        }),
    );
    assert_eq!(
        init["result"]["capabilities"]["documentLinkProvider"]["resolveProvider"],
        json!(true)
    );
    client.send_notification("initialized", json!({}));
    (client, config_dir)
}

#[test]
fn e2e_document_link_resolve_round_trips_to_virtual_origin() {
    let config_dir = tempfile::TempDir::new().expect("config temp dir");
    let config_path = config_dir.path().join("document_link_resolve.toml");
    std::fs::write(&config_path, "").expect("write config");
    let mut client = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().expect("UTF-8 config path"))
        .build();
    let init = client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": {},
            "workspaceFolders": null,
            "initializationOptions": { "languageServers": {
                "mock-document-link": {
                    "cmd": [mock_formatter_bin(), "document-link-resolve"],
                    "languages": ["lua"]
                }
            }}
        }),
    );
    assert_eq!(
        init["result"]["capabilities"]["documentLinkProvider"]["resolveProvider"],
        json!(true)
    );
    client.send_notification("initialized", json!({}));

    let uri = "file:///test_document_link_resolve.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "# Test\n\n```lua\nlocal x = 1\n```\n"
        }}),
    );

    let links = document_links_with_retry(&mut client, uri);
    let link = &links[0];
    assert_eq!(link["range"]["start"]["line"], 3);
    assert!(link.get("target").is_none() || link["target"].is_null());
    assert_eq!(link["data"]["kakehashi"]["origin"], "mock-document-link");

    let response = client.send_request("documentLink/resolve", link.clone());
    assert!(
        response.get("error").is_none(),
        "unexpected response: {response}"
    );
    let resolved = &response["result"];
    assert_eq!(resolved["tooltip"], "mock resolved:link-1");
    assert_eq!(
        resolved["target"],
        resolved["data"]["kakehashi"]["inner"]["uri"]
    );
    assert_eq!(resolved["range"], link["range"]);
    assert_eq!(
        resolved["data"]["kakehashi"]["inner"]["receivedRange"]["start"],
        json!({ "line": 0, "character": 0 }),
        "the producer must receive its original injection-local range"
    );

    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 0 }
                },
                "text": "shift\n"
            }]
        }),
    );
    let stale_response = client.send_request("documentLink/resolve", link.clone());
    assert!(
        stale_response.get("error").is_none(),
        "unexpected stale response: {stale_response}"
    );
    let stale = &stale_response["result"];
    assert!(stale.get("target").is_none() || stale["target"].is_null());
    assert_eq!(stale["data"]["kakehashi"]["origin"], "mock-document-link");

    shutdown_client(&mut client);
}

#[test]
fn e2e_document_link_resolve_accepts_offset_frontmatter_region() {
    let (mut client, _config_dir) =
        init_mock_document_link_client("document-link-resolve", "yaml", false, None);
    let uri = "file:///test_document_link_resolve_frontmatter.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "---\ntitle: test\n---\n"
        }}),
    );

    let link = document_links_with_retry(&mut client, uri).remove(0);
    assert_eq!(link["range"]["start"], json!({ "line": 1, "character": 0 }));
    let response = client.send_request("documentLink/resolve", link.clone());
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(response["result"]["tooltip"], "mock resolved:link-1");
    assert_eq!(response["result"]["range"], link["range"]);
    assert_eq!(
        response["result"]["data"]["kakehashi"]["inner"]["receivedRange"]["start"],
        json!({ "line": 0, "character": 0 })
    );

    shutdown_client(&mut client);
}

fn assert_virtual_document_link_replacement_fails_soft(change_pool_key: bool) {
    let (mut client, _config_dir) =
        init_mock_document_link_client("document-link-resolve", "lua", false, None);
    let uri = "file:///test_document_link_replacement.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "# Test\n\n```lua\nlocal x = 1\n```\n"
        }}),
    );
    let old_link = document_links_with_retry(&mut client, uri).remove(0);

    let mut server = json!({
        "cmd": [mock_formatter_bin(), "document-link-resolve-replacement"],
        "languages": ["lua"]
    });
    if change_pool_key {
        server["preferSharedInstance"] = json!(true);
    }
    client.send_notification(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "languageServers": { "mock-document-link": server } } }),
    );
    client.send_notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": uri } }),
    );
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "# Test\n\n```lua\nlocal x = 1\n```\n"
        }}),
    );

    let replacement_link = document_links_with_retry(&mut client, uri).remove(0);
    let old_envelope = &old_link["data"]["kakehashi"];
    let replacement_envelope = &replacement_link["data"]["kakehashi"];
    if change_pool_key {
        assert_ne!(
            old_envelope["connection_key"],
            replacement_envelope["connection_key"]
        );
        assert_eq!(
            old_envelope["connection_generation"], replacement_envelope["connection_generation"],
            "different keys should demonstrate the equal-generation collision"
        );
    } else {
        assert_eq!(
            old_envelope["connection_key"],
            replacement_envelope["connection_key"]
        );
        assert_ne!(
            old_envelope["connection_generation"],
            replacement_envelope["connection_generation"]
        );
    }

    let replacement = client.send_request("documentLink/resolve", replacement_link.clone());
    assert_eq!(
        replacement["result"]["tooltip"],
        "replacement resolved:link-1"
    );

    let mut stale_link = replacement_link;
    stale_link["data"]["kakehashi"]["connection_key"] = old_envelope["connection_key"].clone();
    stale_link["data"]["kakehashi"]["connection_generation"] =
        old_envelope["connection_generation"].clone();
    stale_link["data"]["kakehashi"]["inner"] = old_envelope["inner"].clone();
    let stale_data = stale_link["data"].clone();
    let stale = client.send_request("documentLink/resolve", stale_link);
    assert!(stale.get("error").is_none(), "unexpected response: {stale}");
    assert!(stale["result"].get("target").is_none() || stale["result"]["target"].is_null());
    assert_eq!(stale["result"]["data"], stale_data);

    shutdown_client(&mut client);
}

#[test]
fn e2e_virtual_document_link_from_same_key_replacement_stays_unresolved() {
    assert_virtual_document_link_replacement_fails_soft(false);
}

#[test]
fn e2e_virtual_document_link_from_different_key_replacement_stays_unresolved() {
    assert_virtual_document_link_replacement_fails_soft(true);
}

#[test]
fn e2e_document_link_resolve_round_trips_to_host_origin() {
    let config_dir = tempfile::TempDir::new().expect("config temp dir");
    let config_path = config_dir.path().join("host_document_link_resolve.toml");
    std::fs::write(&config_path, "").expect("write config");
    let mut client = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().expect("UTF-8 config path"))
        .build();
    let init = client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": {},
            "workspaceFolders": null,
            "initializationOptions": {
                "languageServers": {
                    "mock-document-link": {
                        "cmd": [mock_formatter_bin(), "document-link-resolve"],
                        "languages": ["markdown"]
                    }
                },
                "languages": {
                    "markdown": { "bridge": { "_self": { "enabled": true } } }
                }
            }
        }),
    );
    assert_eq!(
        init["result"]["capabilities"]["documentLinkProvider"]["resolveProvider"],
        json!(true)
    );
    client.send_notification("initialized", json!({}));

    let uri = "file:///test_host_document_link_resolve.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "# Host link\n"
        }}),
    );

    let links = document_links_with_retry(&mut client, uri);
    let link = &links[0];
    assert_eq!(link["range"]["start"]["line"], 0);
    assert_eq!(link["data"]["kakehashi"]["host_layer"], true);

    let response = client.send_request("documentLink/resolve", link.clone());
    assert!(
        response.get("error").is_none(),
        "unexpected response: {response}"
    );
    let resolved = &response["result"];
    assert_eq!(resolved["tooltip"], "mock resolved:link-1");
    assert_eq!(resolved["target"], uri);
    assert_eq!(resolved["range"], link["range"]);
    assert_eq!(resolved["data"]["kakehashi"]["host_layer"], true);

    shutdown_client(&mut client);
}

fn assert_host_document_link_replacement_fails_soft(change_pool_key: bool) {
    let (mut client, _config_dir) =
        init_mock_document_link_client("document-link-resolve", "markdown", true, None);
    let uri = "file:///test_host_document_link_replacement.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "# Host link\n"
        }}),
    );
    let old_link = document_links_with_retry(&mut client, uri).remove(0);

    let mut server = json!({
        "cmd": [mock_formatter_bin(), "document-link-resolve-replacement"],
        "languages": ["markdown"]
    });
    if change_pool_key {
        server["preferSharedInstance"] = json!(true);
    }
    client.send_notification(
        "workspace/didChangeConfiguration",
        json!({ "settings": {
            "languageServers": { "mock-document-link": server },
            "languages": {
                "markdown": { "bridge": { "_self": { "enabled": true } } }
            }
        }}),
    );
    let replacement_link = document_links_with_retry(&mut client, uri).remove(0);
    let old_envelope = &old_link["data"]["kakehashi"];
    let replacement_envelope = &replacement_link["data"]["kakehashi"];
    if change_pool_key {
        assert_ne!(
            old_envelope["connection_key"],
            replacement_envelope["connection_key"]
        );
        assert_eq!(
            old_envelope["connection_generation"], replacement_envelope["connection_generation"],
            "different keys should demonstrate the equal-generation collision"
        );
    } else {
        assert_eq!(
            old_envelope["connection_key"],
            replacement_envelope["connection_key"]
        );
        assert_ne!(
            old_envelope["connection_generation"],
            replacement_envelope["connection_generation"]
        );
    }
    let replacement = client.send_request("documentLink/resolve", replacement_link);
    assert_eq!(
        replacement["result"]["tooltip"],
        "replacement resolved:link-1"
    );

    let old_data = old_link["data"].clone();
    let stale = client.send_request("documentLink/resolve", old_link);
    assert!(stale["result"].get("target").is_none() || stale["result"]["target"].is_null());
    assert_eq!(stale["result"]["data"], old_data);
    shutdown_client(&mut client);
}

#[test]
fn e2e_host_document_link_resolve_syncs_pending_edit() {
    let config_dir = tempfile::TempDir::new().expect("config temp dir");
    let config_path = config_dir.path().join("host_document_link_resolve.toml");
    std::fs::write(&config_path, "").expect("write config");
    let mut client = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().expect("UTF-8 config path"))
        .build();
    let init = client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": {},
            "workspaceFolders": null,
            "initializationOptions": {
                "diagnosticsDebounceMs": 60000,
                "languageServers": {
                    "mock-document-link": {
                        "cmd": [mock_formatter_bin(), "document-link-resolve"],
                        "languages": ["markdown"]
                    }
                },
                "languages": {
                    "markdown": { "bridge": { "_self": { "enabled": true } } }
                }
            }
        }),
    );
    assert_eq!(
        init["result"]["capabilities"]["documentLinkProvider"]["resolveProvider"],
        json!(true)
    );
    client.send_notification("initialized", json!({}));

    let uri = "file:///test_host_document_link_resolve.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "# Host link\n"
        }}),
    );

    let links = document_links_with_retry(&mut client, uri);
    let link = &links[0];
    assert_eq!(link["range"]["start"]["line"], 0);
    assert_eq!(link["data"]["kakehashi"]["host_layer"], true);

    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 2},
            "contentChanges": [{"text": "# Edited host link\n"}]
        }),
    );
    let response = client.send_request("documentLink/resolve", link.clone());
    assert!(
        response.get("error").is_none(),
        "unexpected response: {response}"
    );
    let resolved = &response["result"];
    assert_eq!(
        resolved["data"]["kakehashi"]["inner"]["documentText"],
        "# Edited host link\n"
    );
    assert_eq!(resolved["tooltip"], "mock resolved:link-1");
    assert_eq!(resolved["target"], uri);
    assert_eq!(resolved["range"], link["range"]);
    assert_eq!(resolved["data"]["kakehashi"]["host_layer"], true);

    shutdown_client(&mut client);
}

#[test]
fn e2e_host_document_link_from_same_key_replacement_stays_unresolved() {
    assert_host_document_link_replacement_fails_soft(false);
}

#[test]
fn e2e_host_document_link_from_different_key_replacement_stays_unresolved() {
    assert_host_document_link_replacement_fails_soft(true);
}

#[test]
fn e2e_host_document_link_from_closed_incarnation_stays_unresolved() {
    let (mut client, _config_dir) =
        init_mock_document_link_client("document-link-resolve", "markdown", true, None);
    let uri = "file:///test_host_document_link_reopen.md";
    let open = |client: &mut LspClient| {
        client.send_notification(
            "textDocument/didOpen",
            json!({ "textDocument": {
                "uri": uri,
                "languageId": "markdown",
                "version": 1,
                "text": "# Host link\n"
            }}),
        );
    };
    open(&mut client);
    let old_link = document_links_with_retry(&mut client, uri).remove(0);
    client.send_notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": uri } }),
    );
    open(&mut client);
    let _replacement = document_links_with_retry(&mut client, uri);

    let stale = client.send_request("documentLink/resolve", old_link);
    assert!(stale["result"].get("target").is_none() || stale["result"]["target"].is_null());
    assert_eq!(stale["result"]["data"]["kakehashi"]["host_layer"], true);
    shutdown_client(&mut client);
}

#[test]
fn e2e_virtual_document_link_from_non_resolving_server_keeps_its_data() {
    let (mut client, _config_dir) =
        init_mock_document_link_client("document-link-no-resolve-plain-data", "lua", false, None);
    let uri = "file:///test_virtual_document_link_plain_data.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "# Test\n\n```lua\nlocal x = 1\n```\n"
        }}),
    );
    let link = document_links_with_retry(&mut client, uri).remove(0);
    assert_eq!(
        link["range"]["start"]["line"], 3,
        "ranges are translated to host coordinates regardless of the envelope"
    );
    assert!(
        link["data"].get("kakehashi").is_none(),
        "a producer that cannot resolve must keep its own payload: {link}"
    );
    assert_eq!(link["data"]["mock"], "link-1");
    shutdown_client(&mut client);
}

#[test]
fn e2e_virtual_document_link_reserved_data_cannot_impersonate_routing_envelope() {
    let (mut client, _config_dir) = init_mock_document_link_client(
        "document-link-no-resolve-reserved-data",
        "lua",
        false,
        None,
    );
    let uri = "file:///test_virtual_document_link_reserved_data.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "# Test\n\n```lua\nlocal x = 1\n```\n"
        }}),
    );
    let link = document_links_with_retry(&mut client, uri).remove(0);
    assert_eq!(
        link["data"]["kakehashi"]["inner"]["kakehashi"]["origin"], "forged",
        "the foreign payload must be nested, not honored: {link}"
    );
    assert_eq!(link["data"]["kakehashi"]["origin"], "mock-document-link");
    assert!(
        !link["data"]["kakehashi"]["region_id"]
            .as_str()
            .expect("virtual envelopes carry a region id")
            .is_empty(),
        "this must be the injection layer, not a host-layer envelope"
    );

    let response = client.send_request("documentLink/resolve", link.clone());
    assert_eq!(
        response["result"], link,
        "a server without resolveProvider must not receive documentLink/resolve"
    );
    shutdown_client(&mut client);
}

#[test]
fn e2e_host_document_link_reserved_data_cannot_impersonate_routing_envelope() {
    let (mut client, _config_dir) = init_mock_document_link_client(
        "document-link-no-resolve-reserved-data",
        "markdown",
        true,
        None,
    );
    let uri = "file:///test_host_document_link_reserved_data.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "# Host link\n"
        }}),
    );
    let link = document_links_with_retry(&mut client, uri).remove(0);
    assert_eq!(
        link["data"]["kakehashi"]["inner"]["kakehashi"]["origin"],
        "forged"
    );
    assert_eq!(link["data"]["kakehashi"]["origin"], "mock-document-link");

    let response = client.send_request("documentLink/resolve", link.clone());
    assert_eq!(
        response["result"], link,
        "a server without resolveProvider must not receive documentLink/resolve"
    );
    shutdown_client(&mut client);
}

#[test]
fn e2e_host_document_link_resolve_cancel_targets_downstream_request() {
    let cancel_dir = tempfile::TempDir::new().expect("cancel dir");
    let request_file = cancel_dir
        .path()
        .join("document-link-slow-resolve.request.json");
    let cancel_file = cancel_dir
        .path()
        .join("document-link-slow-resolve.cancel.json");
    let (mut client, _config_dir) = init_mock_document_link_client(
        "document-link-slow-resolve",
        "markdown",
        true,
        Some(cancel_dir.path()),
    );
    let uri = "file:///test_host_document_link_cancel.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "# Host link\n"
        }}),
    );
    let link = document_links_with_retry(&mut client, uri).remove(0);

    let request_id = client.send_request_async("documentLink/resolve", link);
    assert!(
        client.wait_for_log_message(
            "document-link-resolve-started",
            std::time::Duration::from_secs(10)
        ),
        "resolve must reach the downstream sent-state barrier"
    );
    assert!(
        request_file.exists(),
        "downstream request event must be recorded"
    );
    client.send_notification("$/cancelRequest", json!({ "id": request_id }));
    let response = client.receive_response_for_id_public(request_id);
    assert_eq!(response["error"]["code"], -32800, "{response}");
    let forwarded = (0..200).any(|_| {
        if cancel_file.exists() {
            true
        } else {
            std::thread::sleep(std::time::Duration::from_millis(50));
            false
        }
    });
    assert!(forwarded, "cancel must reach the downstream server");
    let request_event: Value =
        serde_json::from_slice(&std::fs::read(&request_file).expect("read downstream request"))
            .expect("parse request event");
    let cancel_event: Value =
        serde_json::from_slice(&std::fs::read(&cancel_file).expect("read downstream cancel"))
            .expect("parse cancel event");
    assert_eq!(cancel_event["params"]["id"], request_event["id"]);
    shutdown_client(&mut client);
}

/// E2E test: document link request is handled without error
#[test]
fn e2e_document_link_request_handled() {
    let (mut client, _config_dir) = create_lua_configured_client();

    // Open markdown document with Lua code block containing require statement
    let markdown_content = r#"# Test Document

```lua
local json = require("cjson")
local data = json.decode('{"key": "value"}')
print(data.key)
```

More text.
"#;

    let markdown_uri = "file:///test_document_link.md";

    client.send_notification(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": markdown_uri,
                "languageId": "markdown",
                "version": 1,
                "text": markdown_content
            }
        }),
    );

    // Give lua-ls time to process
    std::thread::sleep(std::time::Duration::from_millis(1500));

    // Request document link for the file
    let link_response = client.send_request(
        "textDocument/documentLink",
        json!({
            "textDocument": { "uri": markdown_uri }
        }),
    );

    println!("Document link response: {:?}", link_response);

    // The request should complete without crashing
    // lua-ls may return:
    // - null (no links found)
    // - [] (empty array)
    // - array of DocumentLink objects
    // - error (method not supported by lua-ls)

    // All of these are valid - the important thing is kakehashi handled the request
    assert!(
        link_response.get("id").is_some(),
        "Response should have id field"
    );

    // Check that we didn't get an internal error from kakehashi itself
    if let Some(error) = link_response.get("error") {
        // Method not found (-32601) from downstream is acceptable
        // Internal errors from kakehashi would be different codes
        let code = error.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
        if code != -32601 {
            // -32601 is "method not found" which is OK (lua-ls doesn't support documentLink)
            panic!("Unexpected error: {:?}", error);
        }
        println!("E2E: lua-ls returned method not found (expected - documentLink not supported)");
    } else {
        // Got a result (null or array) - either is fine
        let result = link_response.get("result");
        if let Some(r) = result {
            if r.is_array() {
                let links = r.as_array().unwrap();
                println!("E2E: Got {} document links", links.len());

                // If we got links, verify they have been transformed to host coordinates
                for link in links {
                    if let Some(range) = link.get("range") {
                        let start_line = range["start"]["line"].as_u64().unwrap_or(0);
                        // Links should be in host coordinates (inside the code block, line 3+)
                        assert!(
                            start_line >= 2,
                            "Link line should be in host coordinates (expected >= 2, got {})",
                            start_line
                        );
                    }
                }
            } else if r.is_null() {
                println!("E2E: Got null result (no links found)");
            }
        }
    }

    println!("E2E: Document link request completed successfully");

    // Clean shutdown
    shutdown_client(&mut client);
}

/// E2E test: document link for markdown file without code blocks returns null
#[test]
fn e2e_document_link_no_injections_returns_null() {
    let (mut client, _config_dir) = create_lua_configured_client();

    // Open markdown document WITHOUT code blocks
    let markdown_content = r#"# Test Document

Just some plain text without any code blocks.

More text here.
"#;

    let markdown_uri = "file:///test_no_injections.md";

    client.send_notification(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": markdown_uri,
                "languageId": "markdown",
                "version": 1,
                "text": markdown_content
            }
        }),
    );

    // Request document link
    let link_response = client.send_request(
        "textDocument/documentLink",
        json!({
            "textDocument": { "uri": markdown_uri }
        }),
    );

    println!(
        "Document link (no injections) response: {:?}",
        link_response
    );

    // Should return null since there are no injection regions
    assert!(
        link_response.get("error").is_none(),
        "Should not return error for markdown without injections"
    );

    let result = link_response.get("result");
    assert!(
        result.is_some() && result.unwrap().is_null(),
        "Document link for markdown without injections should return null"
    );

    println!("E2E: Document link correctly returns null for markdown without code blocks");

    // Clean shutdown
    shutdown_client(&mut client);
}

/// A close and reopen can complete while the downstream is still answering a
/// resolve; the target then belongs to the closed document and must not be
/// surfaced into the reopened one.
#[test]
fn e2e_virtual_document_link_resolve_reply_after_a_reopen_is_discarded() {
    let (mut client, _config_dir) =
        init_mock_document_link_client("document-link-reopen-delayed-resolve", "lua", false, None);
    let uri = "file:///test_document_link_reopen_during_wait.md";
    let open = json!({ "textDocument": {
        "uri": uri,
        "languageId": "markdown",
        "version": 1,
        "text": "```lua\nlocal x = 1\n```\n"
    }});
    client.send_notification("textDocument/didOpen", open.clone());
    let link = document_links_with_retry(&mut client, uri).remove(0);

    let request_id = client.send_request_async("documentLink/resolve", link.clone());
    assert!(
        client.wait_for_log_message(
            "document-link-resolve-started",
            std::time::Duration::from_secs(10)
        ),
        "resolve must reach the downstream before the reopen"
    );
    client.send_notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": uri } }),
    );
    client.send_notification("textDocument/didOpen", open);
    // The mock answers the parked resolve on the reopened lifetime's didOpen.
    let response = client.receive_response_for_id_public(request_id);
    assert_eq!(
        response["result"], link,
        "a reply that lands after a reopen must leave the link unresolved: {response}"
    );

    shutdown_client(&mut client);
}

/// A `didChange` can land while the downstream is still answering a resolve;
/// the region is checked again after the reply, and one the edit moved refuses
/// the target.
#[test]
fn e2e_virtual_document_link_resolve_reply_after_an_edit_that_moved_the_region_is_discarded() {
    let (mut client, _config_dir) =
        init_mock_document_link_client("document-link-delayed-resolve", "lua", false, None);
    let uri = "file:///test_document_link_edit_during_wait.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "```lua\nlocal x = 1\n```\n\n```lua\nlocal y = 1\n```\n"
        }}),
    );
    let link = document_links_until(&mut client, uri, 2).remove(0);
    assert_eq!(link["range"]["start"]["line"], 1, "the first block's link");

    let asked = std::time::Instant::now();
    let request_id = client.send_request_async("documentLink/resolve", link.clone());
    assert!(
        client.wait_for_log_message(
            "document-link-resolve-started",
            std::time::Duration::from_secs(10)
        ),
        "resolve must reach the downstream before the edit"
    );
    // The line inserted above moves the first block without changing its text.
    // The second block does change, so the downstream receives the virtual
    // didChange that releases its parked reply.
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [
                {
                    "range": {
                        "start": { "line": 5, "character": 10 },
                        "end": { "line": 5, "character": 11 }
                    },
                    "text": "2"
                },
                {
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 0 }
                    },
                    "text": "moved\n"
                }
            ]
        }),
    );
    let response = client.receive_released_response_for_id(request_id, asked);
    assert_eq!(
        response["result"], link,
        "a reply that lands after the region moved must leave the link unresolved: {response}"
    );

    shutdown_client(&mut client);
}

const EDITED_LINK_URI: &str = "file:///test_document_link_equal_length_edit.md";

/// Open a document with one lua block, whose content is host line 3, and
/// return the block's unresolved link.
fn open_block_with_link(
    mode: &str,
    event_dir: Option<&std::path::Path>,
) -> (LspClient, tempfile::TempDir, Value) {
    let text = "# Test\n\n```lua\nlocal x = 1\n```\n";
    let (client, config_dir, mut links) = open_blocks_with_links(mode, event_dir, text, 1);
    (client, config_dir, links.remove(0))
}

/// Open `text`, which has `blocks` lua blocks, and return their links.
fn open_blocks_with_links(
    mode: &str,
    event_dir: Option<&std::path::Path>,
    text: &str,
    blocks: usize,
) -> (LspClient, tempfile::TempDir, Vec<Value>) {
    let (mut client, config_dir) = init_mock_document_link_client(mode, "lua", false, event_dir);
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": EDITED_LINK_URI,
            "languageId": "markdown",
            "version": 1,
            "text": text
        }}),
    );
    let links = document_links_until(&mut client, EDITED_LINK_URI, blocks);
    (client, config_dir, links)
}

/// Replace the character at `character` of host line `line` by `text`, which
/// keeps every line and column of the document in place.
fn replace_one_character(client: &mut LspClient, line: u32, character: u32, text: &str) {
    assert_eq!(text.len(), 1, "the edit must keep the line's length");
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": EDITED_LINK_URI, "version": 2 },
            "contentChanges": [{
                "range": {
                    "start": { "line": line, "character": character },
                    "end": { "line": line, "character": character + 1 }
                },
                "text": text
            }]
        }),
    );
}

/// An edit of equal length leaves the block where it was, but the link was
/// made for the text before it: `local x = 1` becomes `local x = 2`. The
/// server must not even see it: the check after the reply would refuse the
/// result as well, but the server would have worked on an item for old text.
#[test]
fn e2e_virtual_document_link_stays_unresolved_after_an_equal_length_edit_of_its_block() {
    let event_dir = tempfile::TempDir::new().expect("event dir");
    let (mut client, _config_dir, link) =
        open_block_with_link("document-link-slow-resolve", Some(event_dir.path()));

    // Not the block's first byte: an edit there gives the block a new id,
    // which refuses the link by itself.
    replace_one_character(&mut client, 3, 10, "2");
    // Listing again waits for the reparse, so the old link is not refused
    // merely because the parse is late, and shows that the block kept its id.
    let relisted = document_links_with_retry(&mut client, EDITED_LINK_URI).remove(0);
    assert_eq!(
        relisted["data"]["kakehashi"]["region_id"],
        link["data"]["kakehashi"]["region_id"]
    );
    assert_ne!(
        relisted["data"]["kakehashi"]["text_stamp"], link["data"]["kakehashi"]["text_stamp"],
        "a link listed after the edit must be stamped with the new text"
    );
    let response = client.send_request("documentLink/resolve", link.clone());
    assert_eq!(
        response["result"], link,
        "a link made for the old text must come back unchanged: {response}"
    );
    // The mock records a resolve on receipt, before anything else.
    assert!(
        !event_dir
            .path()
            .join("document-link-slow-resolve.request.json")
            .exists(),
        "the server must not be asked about a link for old text"
    );

    shutdown_client(&mut client);
}

/// Links can stay on screen while the user types somewhere else, so an edit
/// outside the block must not keep its link from being resolved.
#[test]
fn e2e_virtual_document_link_resolves_after_an_edit_outside_its_block() {
    let (mut client, _config_dir, link) = open_block_with_link("document-link-resolve", None);

    // `# Test` becomes `# Text`.
    replace_one_character(&mut client, 0, 4, "x");
    // Listing again waits for the reparse; a late one refuses the link too.
    document_links_with_retry(&mut client, EDITED_LINK_URI);
    // The second resolve sends back what the first one returned, without the
    // tooltip, so that only an answer of the server can supply it again.
    let mut item = link.clone();
    for _ in 0..2 {
        item.as_object_mut().expect("a link").remove("tooltip");
        let response = client.send_request("documentLink/resolve", item);
        item = response["result"].clone();
        assert_eq!(
            item["tooltip"], "mock resolved:link-1",
            "the block's text is unchanged, so its link must resolve: {response}"
        );
        assert_eq!(item["range"], link["range"]);
    }

    shutdown_client(&mut client);
}

/// The equal-length edit can also land while the downstream is still
/// answering; the target then belongs to the text before the edit.
#[test]
fn e2e_virtual_document_link_resolve_reply_after_an_equal_length_edit_is_discarded() {
    let (mut client, _config_dir, link) =
        open_block_with_link("document-link-delayed-resolve", None);

    let asked = std::time::Instant::now();
    let request_id = client.send_request_async("documentLink/resolve", link.clone());
    assert!(
        client.wait_for_log_message(
            "document-link-resolve-started",
            std::time::Duration::from_secs(10)
        ),
        "resolve must reach the downstream before the edit"
    );
    // The mock answers the parked resolve on the block's didChange.
    replace_one_character(&mut client, 3, 10, "2");
    let response = client.receive_released_response_for_id(request_id, asked);
    assert_eq!(
        response["result"], link,
        "a reply that lands after the block's text changed must leave the link unresolved: {response}"
    );

    shutdown_client(&mut client);
}

/// An editor can hand back a link whose stamp is gone or has another type.
/// Nothing then says which text it was made for, so it is not resolved.
#[test]
fn e2e_virtual_document_link_without_a_usable_stamp_stays_unresolved() {
    let (mut client, _config_dir, link) = open_block_with_link("document-link-resolve", None);

    let mut without = link.clone();
    without["data"]["kakehashi"]
        .as_object_mut()
        .expect("envelope")
        .remove("text_stamp")
        .expect("the link must carry a stamp");
    let mut number = link.clone();
    number["data"]["kakehashi"]["text_stamp"] = json!(1);
    for item in [without, number] {
        let response = client.send_request("documentLink/resolve", item.clone());
        assert_eq!(response["result"], item, "{response}");
    }

    let response = client.send_request("documentLink/resolve", link);
    assert_eq!(
        response["result"]["tooltip"], "mock resolved:link-1",
        "the untouched link must still resolve: {response}"
    );

    shutdown_client(&mut client);
}

/// An edit of another block while the downstream is still answering says
/// nothing about this link, so its answer must arrive.
#[test]
fn e2e_virtual_document_link_resolve_reply_after_an_edit_of_another_block_is_kept() {
    let (mut client, _config_dir, mut links) = open_blocks_with_links(
        "document-link-delayed-resolve",
        None,
        "# Test\n\n```lua\nlocal x = 1\n```\n\n```lua\nlocal y = 1\n```\n",
        2,
    );
    let link = links.remove(0);
    assert_eq!(link["range"]["start"]["line"], 3, "the first block's link");

    let request_id = client.send_request_async("documentLink/resolve", link.clone());
    assert!(
        client.wait_for_log_message(
            "document-link-resolve-started",
            std::time::Duration::from_secs(10)
        ),
        "resolve must reach the downstream before the edit"
    );
    // The mock answers the parked resolve on the second block's didChange.
    replace_one_character(&mut client, 7, 10, "2");
    let response = client.receive_response_for_id_public(request_id);
    assert_eq!(
        response["result"]["tooltip"], "mock resolved:link-1",
        "the link's own block is unchanged, so the answer must arrive: {response}"
    );
    assert_eq!(response["result"]["range"], link["range"]);

    shutdown_client(&mut client);
}

/// A link listed after an edit carries the stamp of the new text, so it must
/// resolve.
#[test]
fn e2e_virtual_document_link_listed_after_an_edit_of_its_block_resolves() {
    let (mut client, _config_dir, link) = open_block_with_link("document-link-resolve", None);

    replace_one_character(&mut client, 3, 10, "2");
    let relisted = document_links_with_retry(&mut client, EDITED_LINK_URI).remove(0);
    assert_ne!(
        relisted["data"]["kakehashi"]["text_stamp"],
        link["data"]["kakehashi"]["text_stamp"]
    );
    let response = client.send_request("documentLink/resolve", relisted);
    assert_eq!(
        response["result"]["tooltip"], "mock resolved:link-1",
        "a link listed after the edit must resolve: {response}"
    );

    shutdown_client(&mut client);
}

/// The stamp is of the block's own text, without the `> ` of its lines. If one
/// side took the lines as they stand in the document, no such link would
/// resolve.
#[test]
fn e2e_virtual_document_link_in_a_blockquote_resolves() {
    let (mut client, _config_dir, mut links) = open_blocks_with_links(
        "document-link-resolve",
        None,
        "> ```lua\n> local x = 1\n> local y = 2\n> ```\n",
        1,
    );
    let link = links.remove(0);
    assert_eq!(
        link["range"]["start"],
        json!({ "line": 1, "character": 2 }),
        "the block starts behind the prefix"
    );
    // The FNV-1a hash of "local x = 1\nlocal y = 2\n".
    assert_eq!(link["data"]["kakehashi"]["text_stamp"], "59de34901306e57f");

    let response = client.send_request("documentLink/resolve", link);
    assert_eq!(
        response["result"]["tooltip"], "mock resolved:link-1",
        "an unchanged block's link must resolve: {response}"
    );

    shutdown_client(&mut client);
}
