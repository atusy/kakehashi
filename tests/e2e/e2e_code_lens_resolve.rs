//! E2E tests for bridged `codeLens/resolve` (#355 Phase 1), using the
//! `mock-lsp-formatter` test binary in `code-lens` mode (one unresolved lens,
//! resolve materializes a command echoing the lens data).
//!
//! Proves end-to-end:
//! - Unresolved lenses are forwarded (not dropped) with host-translated
//!   ranges, and `resolveProvider` is advertised.
//! - `codeLens/resolve` routes to the origin server, round-trips the
//!   downstream's own `data`, and returns the command with the range still in
//!   host coordinates.
//! - After an edit that shifts the region, resolve fails soft: the lens comes
//!   back unresolved instead of being translated with a stale offset.

use std::time::Duration;

use crate::helpers::lsp_client::LspClient;
use serde_json::{Value, json};

fn mock_formatter_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mock-lsp-formatter")
}

fn init_client() -> (LspClient, tempfile::TempDir) {
    init_client_with_mode("code-lens")
}

fn init_client_with_mode(mode: &str) -> (LspClient, tempfile::TempDir) {
    init_client_with_mode_and_language(mode, "lua")
}

fn init_client_with_mode_and_language(
    mode: &str,
    language: &str,
) -> (LspClient, tempfile::TempDir) {
    init_client_with_event_dir(mode, language, None)
}

/// `event_dir` is where the mock records the requests it receives.
fn init_client_with_event_dir(
    mode: &str,
    language: &str,
    event_dir: Option<&std::path::Path>,
) -> (LspClient, tempfile::TempDir) {
    let bin = mock_formatter_bin();
    let config_dir = tempfile::TempDir::new().expect("Failed to create config temp dir");
    let config_path = config_dir.path().join("code_lens_resolve.toml");
    std::fs::write(&config_path, "").expect("Failed to write config");

    let builder = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().expect("temp path should be UTF-8"));
    let builder = match event_dir {
        Some(dir) => builder.env("MOCK_LSP_CANCEL_DIR", dir.to_string_lossy()),
        None => builder,
    };
    let mut client = builder.build();

    let init_response = client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": {},
            "workspaceFolders": null,
            "initializationOptions": { "languageServers": {
                "mock-codelens": { "cmd": [bin, mode], "languages": [language] }
            }}
        }),
    );
    assert_eq!(
        init_response["result"]["capabilities"]["codeLensProvider"]["resolveProvider"],
        json!(true),
        "codeLens resolveProvider must be advertised (#355)"
    );
    client.send_notification("initialized", json!({}));
    (client, config_dir)
}

fn init_host_client_with_mode(mode: &str) -> (LspClient, tempfile::TempDir) {
    init_host_client_with_mode_and_cancel_dir(mode, None)
}

fn init_host_client_with_mode_and_cancel_dir(
    mode: &str,
    cancel_dir: Option<&std::path::Path>,
) -> (LspClient, tempfile::TempDir) {
    init_host_client_with_debounce(mode, cancel_dir, 100)
}

fn init_host_client_with_debounce(
    mode: &str,
    cancel_dir: Option<&std::path::Path>,
    debounce_ms: u64,
) -> (LspClient, tempfile::TempDir) {
    let bin = mock_formatter_bin();
    let config_dir = tempfile::TempDir::new().expect("Failed to create config temp dir");
    let config_path = config_dir.path().join("host_code_lens_resolve.toml");
    std::fs::write(&config_path, "").expect("Failed to write config");

    let builder = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().expect("temp path should be UTF-8"));
    let builder = match cancel_dir {
        Some(cancel_dir) => builder.env("MOCK_LSP_CANCEL_DIR", cancel_dir.to_string_lossy()),
        None => builder,
    };
    let mut client = builder.build();

    let init_response = client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": {},
            "workspaceFolders": null,
            "initializationOptions": {
                "diagnosticsDebounceMs": debounce_ms,
                "languageServers": {
                    "mock-codelens": {
                        "cmd": [bin, mode],
                        "languages": ["markdown"]
                    }
                },
                "languages": {
                    "markdown": {
                        "bridge": { "_self": { "enabled": true } }
                    }
                }
            }
        }),
    );
    assert_eq!(
        init_response["result"]["capabilities"]["codeLensProvider"]["resolveProvider"],
        json!(true),
        "codeLens resolveProvider must cover host-layer lenses"
    );
    client.send_notification("initialized", json!({}));
    (client, config_dir)
}

fn init_host_client() -> (LspClient, tempfile::TempDir) {
    init_host_client_with_mode("code-lens")
}

/// Markdown host: the lua fence content sits on host line 3.
const MARKDOWN: &str = "# Test\n\n```lua\nlocal x = 1\n```\n";
const MARKDOWN_URI: &str = "file:///test_code_lens_resolve.md";

fn open_markdown(client: &mut LspClient) {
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
    std::thread::sleep(Duration::from_millis(1000));
}

/// Issue `textDocument/codeLens` for `uri` until a non-empty result
/// satisfies `accept`, retrying while the result is null (cold downstream
/// still handshaking), empty (region not resolved yet), or rejected by
/// `accept`. One bounded loop: a caller's condition must not multiply the
/// retry budget.
fn code_lenses_until(
    client: &mut LspClient,
    uri: &str,
    accept: impl Fn(&[Value]) -> bool,
    waiting_for: &str,
) -> Vec<Value> {
    for _ in 0..300 {
        let response = client.send_request(
            "textDocument/codeLens",
            json!({ "textDocument": { "uri": uri } }),
        );
        assert!(
            response.get("error").is_none(),
            "unexpected codeLens error: {:?}",
            response.get("error")
        );
        let result = &response["result"];
        if !result.is_null() {
            let lenses = result
                .as_array()
                .cloned()
                .expect("non-null codeLens result must be an array");
            if !lenses.is_empty() && accept(&lenses) {
                return lenses;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {waiting_for}");
}

/// Issue `textDocument/codeLens` for the shared markdown fixture, retrying
/// while the result is null (cold downstream still handshaking).
fn code_lens_with_retry(client: &mut LspClient) -> Vec<Value> {
    code_lens_with_retry_for(client, MARKDOWN_URI)
}

fn code_lens_with_retry_for(client: &mut LspClient, uri: &str) -> Vec<Value> {
    code_lenses_until(client, uri, |_| true, "a non-empty codeLens result")
}

/// Poll `textDocument/codeLens` until the lens names a producer other than
/// `old_envelope`'s. Configuration changes propagate asynchronously, so the
/// first non-empty result after one may still come from the retired process.
fn replacement_code_lens_with_retry(client: &mut LspClient, old_envelope: &Value) -> Value {
    code_lenses_until(
        client,
        MARKDOWN_URI,
        |lenses| {
            let envelope = &lenses[0]["data"]["kakehashi"];
            envelope["connection_key"] != old_envelope["connection_key"]
                || envelope["connection_generation"] != old_envelope["connection_generation"]
        },
        "a lens from the replacement process",
    )
    .remove(0)
}

fn shutdown(client: &mut LspClient) {
    let _ = client.send_request("shutdown", json!(null));
    client.send_notification("exit", json!(null));
}

#[test]
fn e2e_code_lens_resolve_round_trips_to_origin_server() {
    let (mut client, _config_dir) = init_client();
    open_markdown(&mut client);

    // The mock's unresolved lens (virtual line 0) must arrive host-translated
    // (fence content is host line 3), command-less, with a routing envelope.
    let lenses = code_lens_with_retry(&mut client);
    assert_eq!(lenses.len(), 1);
    let lens = &lenses[0];
    assert_eq!(lens["range"]["start"]["line"], 3);
    assert!(
        lens.get("command").is_none() || lens["command"].is_null(),
        "lens must arrive unresolved; got: {lens:?}"
    );
    assert_eq!(
        lens["data"]["kakehashi"]["origin"], "mock-codelens",
        "lens must carry the routing envelope"
    );

    // Resolve: routed to the origin server, command materialized from the
    // downstream's own data (proving inner round-trip), range still host.
    let response = client.send_request("codeLens/resolve", lens.clone());
    assert!(response.get("error").is_none());
    let resolved = &response["result"];
    assert_eq!(
        resolved["command"]["title"], "mock resolved:lens-1",
        "resolve must reach the origin server with the downstream's original data; got: {resolved:?}"
    );
    assert_eq!(
        resolved["range"]["start"]["line"], 3,
        "resolved range must stay in host coordinates"
    );

    // Staleness: insert a line above the fence (shifts the region down one
    // line) and resolve the OLD lens again — it must fail soft (come back
    // unresolved) instead of translating with the stale offset. No sleep:
    // the ingress gate orders codeLens/resolve (a reader, keyed by the
    // envelope's host_uri) behind the wire-preceding didChange, so the
    // freshness check deterministically sees the post-edit tracker state.
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 2 },
            "contentChanges": [{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 0 }
                },
                "text": "extra line\n"
            }]
        }),
    );

    let response = client.send_request("codeLens/resolve", lens.clone());
    assert!(response.get("error").is_none());
    let stale = &response["result"];
    assert!(
        stale.get("command").is_none() || stale["command"].is_null(),
        "resolve against a shifted region must fail soft (stay unresolved); got: {stale:?}"
    );
    // The routing envelope must survive the fail-soft path intact — this
    // distinguishes the fail-soft return from any other command-less shape.
    assert_eq!(
        stale["data"]["kakehashi"]["origin"], "mock-codelens",
        "fail-soft must return the lens with its routing envelope intact; got: {stale:?}"
    );

    shutdown(&mut client);
}

/// A region whose injection query applies `#offset!` (markdown YAML
/// frontmatter: the content node spans the `---` fences, the effective
/// region starts one line below) must resolve like any other region. The
/// freshness gate compares the envelope's effective offset against the
/// region's LIVE effective offset, not its raw node position, so the
/// unchanged region is fresh and the lens comes back with its command.
#[test]
fn e2e_code_lens_resolve_accepts_offset_frontmatter_region() {
    let (mut client, _config_dir) = init_client_with_mode_and_language("code-lens", "yaml");
    let uri = "file:///test_code_lens_resolve_frontmatter.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri,
            "languageId": "markdown",
            "version": 1,
            "text": "---\ntitle: test\n---\n"
        }}),
    );

    let lens = code_lens_with_retry_for(&mut client, uri).remove(0);
    assert_eq!(
        lens["range"]["start"],
        json!({ "line": 1, "character": 0 }),
        "the mock's virtual line 0 is the frontmatter body on host line 1; got: {lens:?}"
    );

    let response = client.send_request("codeLens/resolve", lens.clone());
    assert!(response.get("error").is_none(), "{response}");
    let resolved = &response["result"];
    assert_eq!(
        resolved["command"]["title"], "mock resolved:lens-1",
        "an unchanged #offset! region is fresh, so resolve must reach the origin; got: {resolved:?}"
    );
    assert_eq!(resolved["range"], lens["range"]);

    shutdown(&mut client);
}

#[test]
fn e2e_host_code_lens_resolve_round_trips_verbatim() {
    let (mut client, _config_dir) = init_host_client();
    open_markdown(&mut client);

    let lenses = code_lens_with_retry(&mut client);
    assert_eq!(lenses.len(), 1);
    let lens = &lenses[0];
    assert_eq!(lens["range"]["start"]["line"], 0);
    assert_eq!(
        lens["data"]["kakehashi"]["origin"], "mock-codelens",
        "a resolvable host lens must carry its origin server: {lens}"
    );
    assert_eq!(
        lens["data"]["kakehashi"]["host_layer"], true,
        "the resolve path must distinguish verbatim host coordinates: {lens}"
    );

    let response = client.send_request("codeLens/resolve", lens.clone());
    assert!(
        response.get("error").is_none(),
        "unexpected host codeLens/resolve error: {:?}",
        response.get("error")
    );
    let resolved = &response["result"];
    assert_eq!(
        resolved["command"]["title"], "mock resolved:lens-1",
        "resolve must reach the host origin with its original data: {resolved}"
    );
    assert_eq!(
        resolved["range"], lens["range"],
        "the complete host range must pass through without virtual translation"
    );
    assert_eq!(resolved["data"]["kakehashi"]["host_layer"], true);

    shutdown(&mut client);
}

#[test]
fn e2e_host_code_lens_resolve_syncs_pending_edit() {
    let (mut client, _config_dir) = init_host_client_with_debounce("code-lens", None, 60000);
    open_markdown(&mut client);
    let lenses = code_lens_with_retry(&mut client);
    let edited = "# Changed\n\n```lua\nlocal x = 2\n```\n";
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": MARKDOWN_URI, "version": 2},
            "contentChanges": [{"text": edited}]
        }),
    );
    let response = client.send_request("codeLens/resolve", lenses[0].clone());
    assert_eq!(
        response["result"]["command"]["arguments"][0], edited,
        "resolve must see the edited text before the debounce fires: {response}"
    );
    shutdown(&mut client);
}

#[test]
fn e2e_virtual_code_lens_from_non_resolving_server_keeps_its_data() {
    let (mut client, _config_dir) = init_client_with_mode("code-lens-no-resolve");
    open_markdown(&mut client);

    let lens = code_lens_with_retry(&mut client).remove(0);
    assert_eq!(
        lens["range"]["start"]["line"], 3,
        "ranges are translated to host coordinates regardless of the envelope"
    );
    assert!(
        lens["data"].get("kakehashi").is_none(),
        "a producer that cannot resolve must keep its own payload: {lens}"
    );
    assert_eq!(lens["data"], json!({ "mock": "lens-1" }));

    let response = client.send_request("codeLens/resolve", lens.clone());
    assert!(
        response.get("error").is_none(),
        "unexpected resolve error: {:?}",
        response.get("error")
    );
    assert_eq!(
        response["result"], lens,
        "a bare lens has no origin to route to and comes back unchanged"
    );

    shutdown(&mut client);
}

#[test]
fn e2e_host_code_lens_without_resolve_keeps_original_data_bare() {
    let (mut client, _config_dir) = init_host_client_with_mode("code-lens-no-resolve");
    open_markdown(&mut client);

    let lenses = code_lens_with_retry(&mut client);
    assert_eq!(lenses.len(), 1);
    assert_eq!(lenses[0]["data"], json!({ "mock": "lens-1" }));

    shutdown(&mut client);
}

#[test]
fn e2e_host_code_lens_reserved_data_cannot_impersonate_bridge_envelope() {
    let (mut client, _config_dir) =
        init_host_client_with_mode("code-lens-no-resolve-reserved-data");
    open_markdown(&mut client);

    let lens = code_lens_with_retry(&mut client).remove(0);
    assert_eq!(
        lens["data"]["kakehashi"]["inner"]["kakehashi"]["origin"], "forged",
        "foreign data using the reserved key must be nested under a bridge-owned envelope"
    );
    assert_eq!(lens["data"]["kakehashi"]["origin"], "mock-codelens");

    let response = client.send_request("codeLens/resolve", lens);
    assert_eq!(response["result"].get("command"), None);
    assert_eq!(
        response["result"]["data"]["kakehashi"]["inner"]["kakehashi"]["origin"],
        "forged"
    );

    shutdown(&mut client);
}

fn assert_replaced_connection_lens_stays_unresolved(change_pool_key: bool) {
    let bin = mock_formatter_bin();
    let (mut client, _config_dir) = init_host_client();
    open_markdown(&mut client);
    let old_lens = code_lens_with_retry(&mut client).remove(0);

    let mut server = json!({
        "cmd": [bin, "code-lens-replacement"],
        "languages": ["markdown"]
    });
    if change_pool_key {
        server["preferSharedInstance"] = json!(true);
    }
    client.send_notification(
        "workspace/didChangeConfiguration",
        json!({ "settings": {
            "languageServers": {
                "mock-codelens": server
            },
            "languages": {
                "markdown": { "bridge": { "_self": { "enabled": true } } }
            }
        }}),
    );
    let old_envelope = &old_lens["data"]["kakehashi"];
    let replacement_lens = replacement_code_lens_with_retry(&mut client, old_envelope);
    let replacement_envelope = &replacement_lens["data"]["kakehashi"];
    if change_pool_key {
        assert_ne!(
            old_envelope["connection_key"], replacement_envelope["connection_key"],
            "precondition: replacement must move from client-fallback to shared"
        );
        assert_eq!(
            old_envelope["connection_generation"], replacement_envelope["connection_generation"],
            "different keys should demonstrate the equal-generation collision"
        );
    } else {
        assert_eq!(
            old_envelope["connection_key"], replacement_envelope["connection_key"],
            "precondition: replacement must reuse the same pool key"
        );
        assert_ne!(
            old_envelope["connection_generation"], replacement_envelope["connection_generation"],
            "same-key replacement must advance its generation"
        );
    }
    let replacement = client.send_request("codeLens/resolve", replacement_lens);
    assert_eq!(
        replacement["result"]["command"]["title"], "replacement resolved:lens-1",
        "precondition: the replacement process must be active"
    );

    let old_data = old_lens["data"].clone();
    let response = client.send_request("codeLens/resolve", old_lens);
    assert!(
        response.get("error").is_none(),
        "stale producer data must fail soft, not as JSON-RPC error: {response}"
    );
    assert_eq!(
        response["result"].get("command"),
        None,
        "opaque lens data must not be sent to a replacement process"
    );
    assert_eq!(
        response["result"]["data"], old_data,
        "fail-soft resolve must preserve the original routing envelope"
    );

    shutdown(&mut client);
}

#[test]
fn e2e_host_code_lens_from_same_key_replacement_stays_unresolved() {
    assert_replaced_connection_lens_stays_unresolved(false);
}

#[test]
fn e2e_host_code_lens_from_different_key_replacement_stays_unresolved() {
    assert_replaced_connection_lens_stays_unresolved(true);
}

#[test]
fn e2e_host_code_lens_from_closed_incarnation_stays_unresolved() {
    let (mut client, _config_dir) = init_host_client();
    open_markdown(&mut client);
    let lens = code_lens_with_retry(&mut client).remove(0);

    client.send_notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": MARKDOWN_URI } }),
    );
    open_markdown(&mut client);
    let replacement_lenses = code_lens_with_retry(&mut client);
    assert_eq!(replacement_lenses.len(), 1);

    let response = client.send_request("codeLens/resolve", lens);
    assert_eq!(response["result"].get("command"), None);
    assert_eq!(response["result"]["data"]["kakehashi"]["host_layer"], true);

    shutdown(&mut client);
}

/// A virt-layer lens is bound to the pooled process that produced it, as
/// a host-layer lens is: after the origin server is relaunched (same pool
/// key, new generation) or rerouted (different pool key), data minted by the
/// old process must not be handed to the replacement. The old lens itself
/// is already rejected by the incarnation gate (the reopen below), so the
/// stale probe is the replacement's lens carrying the OLD producer identity.
fn assert_replaced_virtual_connection_lens_stays_unresolved(change_pool_key: bool) {
    let bin = mock_formatter_bin();
    let (mut client, _config_dir) = init_client();
    open_markdown(&mut client);
    let old_lens = code_lens_with_retry(&mut client).remove(0);

    let mut server = json!({
        "cmd": [bin, "code-lens-replacement"],
        "languages": ["lua"]
    });
    if change_pool_key {
        server["preferSharedInstance"] = json!(true);
    }
    client.send_notification(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "languageServers": { "mock-codelens": server } } }),
    );
    client.send_notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": MARKDOWN_URI } }),
    );
    open_markdown(&mut client);

    let old_envelope = &old_lens["data"]["kakehashi"];
    let replacement_lens = replacement_code_lens_with_retry(&mut client, old_envelope);
    let replacement_envelope = &replacement_lens["data"]["kakehashi"];
    assert!(
        !old_envelope["connection_key"].is_null(),
        "virt lenses must be bound to their producing connection: {old_envelope}"
    );
    if change_pool_key {
        assert_ne!(
            old_envelope["connection_key"], replacement_envelope["connection_key"],
            "precondition: replacement must move from client-fallback to shared"
        );
        assert_eq!(
            old_envelope["connection_generation"], replacement_envelope["connection_generation"],
            "different keys should demonstrate the equal-generation collision"
        );
    } else {
        assert_eq!(
            old_envelope["connection_key"], replacement_envelope["connection_key"],
            "precondition: replacement must reuse the same pool key"
        );
        assert_ne!(
            old_envelope["connection_generation"], replacement_envelope["connection_generation"],
            "same-key replacement must advance its generation"
        );
    }
    let replacement = client.send_request("codeLens/resolve", replacement_lens.clone());
    assert_eq!(
        replacement["result"]["command"]["title"], "replacement resolved:lens-1",
        "precondition: the replacement process must be active"
    );

    let mut stale_lens = replacement_lens;
    stale_lens["data"]["kakehashi"]["connection_key"] = old_envelope["connection_key"].clone();
    stale_lens["data"]["kakehashi"]["connection_generation"] =
        old_envelope["connection_generation"].clone();
    stale_lens["data"]["kakehashi"]["inner"] = old_envelope["inner"].clone();
    let stale_data = stale_lens["data"].clone();
    let response = client.send_request("codeLens/resolve", stale_lens);
    assert!(
        response.get("error").is_none(),
        "stale producer data must fail soft, not as JSON-RPC error: {response}"
    );
    assert_eq!(
        response["result"].get("command"),
        None,
        "opaque lens data must not be sent to a replacement process"
    );
    assert_eq!(
        response["result"]["data"], stale_data,
        "fail-soft resolve must preserve the original routing envelope"
    );

    shutdown(&mut client);
}

#[test]
fn e2e_virtual_code_lens_from_same_key_replacement_stays_unresolved() {
    assert_replaced_virtual_connection_lens_stays_unresolved(false);
}

#[test]
fn e2e_virtual_code_lens_from_different_key_replacement_stays_unresolved() {
    assert_replaced_virtual_connection_lens_stays_unresolved(true);
}

#[test]
fn e2e_host_code_lens_resolve_cancel_returns_request_cancelled() {
    let cancel_dir = tempfile::TempDir::new().expect("cancel dir");
    let request_file = cancel_dir
        .path()
        .join("code-lens-slow-resolve.request.json");
    let cancel_file = cancel_dir.path().join("code-lens-slow-resolve.cancel.json");
    let (mut client, _config_dir) = init_host_client_with_mode_and_cancel_dir(
        "code-lens-slow-resolve",
        Some(cancel_dir.path()),
    );
    open_markdown(&mut client);
    let lens = code_lens_with_retry(&mut client).remove(0);

    let request_id = client.send_request_async("codeLens/resolve", lens);
    let started = (0..100).any(|_| {
        if request_file.exists() {
            true
        } else {
            std::thread::sleep(Duration::from_millis(50));
            false
        }
    });
    assert!(started, "resolve request must reach the downstream server");
    client.send_notification("$/cancelRequest", json!({ "id": request_id }));
    let response = client.receive_response_for_id_public(request_id);
    assert_eq!(response["error"]["code"], -32800, "{response}");
    let forwarded = (0..100).any(|_| {
        if cancel_file.exists() {
            true
        } else {
            std::thread::sleep(Duration::from_millis(50));
            false
        }
    });
    assert!(
        forwarded,
        "cancel must be forwarded to the downstream server"
    );
    let request_event: Value = serde_json::from_slice(
        &std::fs::read(&request_file).expect("read downstream request event"),
    )
    .expect("parse downstream request event");
    let cancel_event: Value =
        serde_json::from_slice(&std::fs::read(&cancel_file).expect("read downstream cancel event"))
            .expect("parse downstream cancel event");
    assert_eq!(
        cancel_event["params"]["id"], request_event["id"],
        "cancel must target the exact downstream resolve request"
    );

    shutdown(&mut client);
}

/// A close and reopen can complete while the downstream is still answering a
/// resolve; the command then belongs to the closed document and must not be
/// surfaced into the reopened one.
#[test]
fn e2e_virtual_code_lens_resolve_reply_after_a_reopen_is_discarded() {
    let (mut client, _config_dir) = init_client_with_mode("code-lens-reopen-delayed-resolve");
    open_markdown(&mut client);
    let lens = code_lens_with_retry(&mut client).remove(0);

    let request_id = client.send_request_async("codeLens/resolve", lens.clone());
    assert!(
        client.wait_for_log_message("code-lens-resolve-started", Duration::from_secs(10)),
        "resolve must reach the downstream before the reopen"
    );
    client.send_notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": MARKDOWN_URI } }),
    );
    open_markdown(&mut client);
    // The mock answers the parked resolve on the reopened lifetime's didOpen.
    let response = client.receive_response_for_id_public(request_id);
    assert_eq!(
        response["result"], lens,
        "a reply that lands after a reopen must leave the lens unresolved: {response}"
    );

    shutdown(&mut client);
}

/// A `didChange` can land while the downstream is still answering a resolve;
/// the region is checked again after the reply, and one the edit moved refuses
/// the command.
#[test]
fn e2e_virtual_code_lens_resolve_reply_after_an_edit_that_moved_the_region_is_discarded() {
    let (mut client, _config_dir) = init_client_with_mode("code-lens-delayed-resolve");
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": MARKDOWN_URI,
            "languageId": "markdown",
            "version": 1,
            "text": "# Test\n\n```lua\nlocal x = 1\n```\n\n```lua\nlocal y = 1\n```\n"
        }}),
    );
    let lens = code_lenses_until(
        &mut client,
        MARKDOWN_URI,
        |lenses| lenses.len() == 2,
        "a lens of each block",
    )
    .remove(0);
    assert_eq!(lens["range"]["start"]["line"], 3, "the first block's lens");

    let asked = std::time::Instant::now();
    let request_id = client.send_request_async("codeLens/resolve", lens.clone());
    assert!(
        client.wait_for_log_message("code-lens-resolve-started", Duration::from_secs(10)),
        "resolve must reach the downstream before the edit"
    );
    // The line inserted above moves the first block without changing its text.
    // The second block does change, so the downstream receives the virtual
    // didChange that releases its parked reply.
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 2 },
            "contentChanges": [
                {
                    "range": {
                        "start": { "line": 7, "character": 10 },
                        "end": { "line": 7, "character": 11 }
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
        response["result"], lens,
        "a reply that lands after the region moved must leave the lens unresolved: {response}"
    );

    shutdown(&mut client);
}

/// Replace the character at `character` of host line `line` by `text`, which
/// keeps every line and column of the document in place.
fn replace_one_character(client: &mut LspClient, line: u32, character: u32, text: &str) {
    assert_eq!(text.len(), 1, "the edit must keep the line's length");
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 2 },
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

/// An edit of equal length leaves the block where it was, but the lens was
/// made for the text before it: `local x = 1` becomes `local x = 2`. The
/// server must not even see it: the check after the reply would refuse the
/// result as well, but the server would have worked on an item for old text.
#[test]
fn e2e_virtual_code_lens_stays_unresolved_after_an_equal_length_edit_of_its_block() {
    let event_dir = tempfile::TempDir::new().expect("event dir");
    let (mut client, _config_dir) =
        init_client_with_event_dir("code-lens-slow-resolve", "lua", Some(event_dir.path()));
    open_markdown(&mut client);
    let lens = code_lens_with_retry(&mut client).remove(0);

    // Not the block's first byte: an edit there gives the block a new id,
    // which refuses the lens by itself.
    replace_one_character(&mut client, 3, 10, "2");
    // Listing again waits for the reparse, so the old lens is not refused
    // merely because the parse is late, and shows that the block kept its id.
    let relisted = code_lens_with_retry(&mut client).remove(0);
    assert_eq!(
        relisted["data"]["kakehashi"]["region_id"],
        lens["data"]["kakehashi"]["region_id"]
    );
    assert_ne!(
        relisted["data"]["kakehashi"]["text_stamp"], lens["data"]["kakehashi"]["text_stamp"],
        "a lens listed after the edit must be stamped with the new text"
    );
    let response = client.send_request("codeLens/resolve", lens.clone());
    assert_eq!(
        response["result"], lens,
        "a lens made for the old text must come back unchanged: {response}"
    );
    // The mock records a resolve on receipt, before anything else.
    assert!(
        !event_dir
            .path()
            .join("code-lens-slow-resolve.request.json")
            .exists(),
        "the server must not be asked about a lens for old text"
    );

    shutdown(&mut client);
}

/// Lenses can stay on screen while the user types somewhere else, so an edit
/// outside the block must not keep its lens from being resolved.
#[test]
fn e2e_virtual_code_lens_resolves_after_an_edit_outside_its_block() {
    let (mut client, _config_dir) = init_client();
    open_markdown(&mut client);
    let lens = code_lens_with_retry(&mut client).remove(0);

    // `# Test` becomes `# Text`.
    replace_one_character(&mut client, 0, 4, "x");
    // Listing again waits for the reparse; a late one refuses the lens too.
    code_lens_with_retry(&mut client);
    // The second resolve sends back what the first one returned, without the
    // command, so that only an answer of the server can supply it again.
    let mut item = lens.clone();
    for _ in 0..2 {
        item.as_object_mut().expect("a lens").remove("command");
        let response = client.send_request("codeLens/resolve", item);
        item = response["result"].clone();
        assert_eq!(
            item["command"]["title"], "mock resolved:lens-1",
            "the block's text is unchanged, so its lens must resolve: {response}"
        );
        assert_eq!(item["range"], lens["range"]);
    }

    shutdown(&mut client);
}

/// The equal-length edit can also land while the downstream is still
/// answering; the command then belongs to the text before the edit.
#[test]
fn e2e_virtual_code_lens_resolve_reply_after_an_equal_length_edit_is_discarded() {
    let (mut client, _config_dir) = init_client_with_mode("code-lens-delayed-resolve");
    open_markdown(&mut client);
    let lens = code_lens_with_retry(&mut client).remove(0);

    let asked = std::time::Instant::now();
    let request_id = client.send_request_async("codeLens/resolve", lens.clone());
    assert!(
        client.wait_for_log_message("code-lens-resolve-started", Duration::from_secs(10)),
        "resolve must reach the downstream before the edit"
    );
    // The mock answers the parked resolve on the block's didChange.
    replace_one_character(&mut client, 3, 10, "2");
    let response = client.receive_released_response_for_id(request_id, asked);
    assert_eq!(
        response["result"], lens,
        "a reply that lands after the block's text changed must leave the lens unresolved: {response}"
    );

    shutdown(&mut client);
}

/// An editor can hand back a lens whose stamp is gone or has another type.
/// Nothing then says which text it was made for, so it is not resolved.
#[test]
fn e2e_virtual_code_lens_without_a_usable_stamp_stays_unresolved() {
    let (mut client, _config_dir) = init_client();
    open_markdown(&mut client);
    let lens = code_lens_with_retry(&mut client).remove(0);

    let mut without = lens.clone();
    without["data"]["kakehashi"]
        .as_object_mut()
        .expect("envelope")
        .remove("text_stamp")
        .expect("the lens must carry a stamp");
    let mut number = lens.clone();
    number["data"]["kakehashi"]["text_stamp"] = json!(1);
    for item in [without, number] {
        let response = client.send_request("codeLens/resolve", item.clone());
        assert_eq!(response["result"], item, "{response}");
    }

    let response = client.send_request("codeLens/resolve", lens);
    assert_eq!(
        response["result"]["command"]["title"], "mock resolved:lens-1",
        "the untouched lens must still resolve: {response}"
    );

    shutdown(&mut client);
}

/// A block without line prefixes keeps its position when a line is added to
/// it, so only its text tells that the lens is old.
#[test]
fn e2e_virtual_code_lens_stays_unresolved_after_a_line_is_added_to_its_block() {
    let (mut client, _config_dir) = init_client();
    open_markdown(&mut client);
    let lens = code_lens_with_retry(&mut client).remove(0);

    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": MARKDOWN_URI, "version": 2 },
            "contentChanges": [{
                "range": {
                    "start": { "line": 3, "character": 11 },
                    "end": { "line": 3, "character": 11 }
                },
                "text": "\nlocal y = 2"
            }]
        }),
    );
    // Listing again waits for the reparse and shows that the block kept its
    // id, which it does not when text is added at its very end.
    let relisted = code_lens_with_retry(&mut client).remove(0);
    assert_eq!(
        relisted["data"]["kakehashi"]["region_id"],
        lens["data"]["kakehashi"]["region_id"]
    );
    let response = client.send_request("codeLens/resolve", lens.clone());
    assert_eq!(
        response["result"], lens,
        "a lens made for the shorter block must come back unchanged: {response}"
    );
    let response = client.send_request("codeLens/resolve", relisted);
    assert_eq!(
        response["result"]["command"]["title"], "mock resolved:lens-1",
        "a lens listed after the edit must resolve: {response}"
    );

    shutdown(&mut client);
}

/// An edit of another block while the downstream is still answering says
/// nothing about this lens, so its answer must arrive.
#[test]
fn e2e_virtual_code_lens_resolve_reply_after_an_edit_of_another_block_is_kept() {
    let (mut client, _config_dir) = init_client_with_mode("code-lens-delayed-resolve");
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": MARKDOWN_URI,
            "languageId": "markdown",
            "version": 1,
            "text": "# Test\n\n```lua\nlocal x = 1\n```\n\n```lua\nlocal y = 1\n```\n"
        }}),
    );
    let lens = code_lenses_until(
        &mut client,
        MARKDOWN_URI,
        |lenses| lenses.len() == 2,
        "a lens of each block",
    )
    .remove(0);
    assert_eq!(lens["range"]["start"]["line"], 3, "the first block's lens");

    let request_id = client.send_request_async("codeLens/resolve", lens.clone());
    assert!(
        client.wait_for_log_message("code-lens-resolve-started", Duration::from_secs(10)),
        "resolve must reach the downstream before the edit"
    );
    // The mock answers the parked resolve on the second block's didChange.
    replace_one_character(&mut client, 7, 10, "2");
    let response = client.receive_response_for_id_public(request_id);
    assert_eq!(
        response["result"]["command"]["title"], "mock resolved:lens-1",
        "the lens's own block is unchanged, so the answer must arrive: {response}"
    );
    assert_eq!(response["result"]["range"], lens["range"]);

    shutdown(&mut client);
}

/// The stamp is of the block's own text, without the `> ` of its lines. If one
/// side took the lines as they stand in the document, no such lens would
/// resolve.
#[test]
fn e2e_virtual_code_lens_in_a_blockquote_resolves() {
    let (mut client, _config_dir) = init_client();
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": MARKDOWN_URI,
            "languageId": "markdown",
            "version": 1,
            "text": "> ```lua\n> local x = 1\n> local y = 2\n> ```\n"
        }}),
    );
    let lens = code_lens_with_retry(&mut client).remove(0);
    assert_eq!(
        lens["range"]["start"],
        json!({ "line": 1, "character": 2 }),
        "the block starts behind the prefix"
    );
    // The FNV-1a hash of "local x = 1\nlocal y = 2\n".
    assert_eq!(lens["data"]["kakehashi"]["text_stamp"], "59de34901306e57f");

    let response = client.send_request("codeLens/resolve", lens);
    assert_eq!(
        response["result"]["command"]["title"], "mock resolved:lens-1",
        "an unchanged block's lens must resolve: {response}"
    );

    shutdown(&mut client);
}
