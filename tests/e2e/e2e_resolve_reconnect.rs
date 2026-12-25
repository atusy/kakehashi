//! Completion and code-action resolves may use the current process for the same server.

use crate::helpers::lsp_client::LspClient;
use crate::helpers::lua_bridge::shutdown_client;
use crate::helpers::wire_log::replacement_segment;
use serde_json::{Value, json};

const URI: &str = "file:///producer_resolve.md";

fn item_until(
    client: &mut LspClient,
    completion: bool,
    host: bool,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    let line = if host { 0 } else { 3 };
    let (method, params) = if completion {
        (
            "textDocument/completion",
            json!({
                "textDocument": { "uri": URI },
                "position": { "line": line, "character": 1 }
            }),
        )
    } else {
        (
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": URI },
                "range": {
                    "start": { "line": line, "character": 0 },
                    "end": { "line": line, "character": 1 }
                },
                "context": { "diagnostics": [] }
            }),
        )
    };
    for _ in 0..300 {
        let response = client.send_request(method, params.clone());
        assert!(response.get("error").is_none(), "{response}");
        let items = if completion {
            &response["result"]["items"]
        } else {
            &response["result"]
        };
        if let Some(item) = items.as_array().and_then(|items| items.first())
            && ready(item)
        {
            return item.clone();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("no item from the expected producer");
}

#[rstest::rstest]
#[case::host_completion(true, true)]
#[case::virtual_completion(true, false)]
#[case::host_action(false, true)]
#[case::virtual_action(false, false)]
fn e2e_resolve_uses_replacement_process(
    #[case] completion: bool,
    #[case] host: bool,
    #[values(false, true)] reject_old: bool,
) {
    let mode = if completion {
        "completion-resolve-plain"
    } else {
        "code-action-lazy"
    };
    let method = if completion {
        "completionItem/resolve"
    } else {
        "codeAction/resolve"
    };
    let resolved_field = if completion { "detail" } else { "edit" };
    let bin = env!("CARGO_BIN_EXE_mock-lsp-formatter");
    let config_dir = tempfile::TempDir::new().unwrap();
    let config_path = config_dir.path().join("producer.toml");
    std::fs::write(&config_path, "").unwrap();
    let mut client = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().unwrap())
        .build();
    let mut settings = json!({
        "languageServers": { "mock-producer": {
            "cmd": [bin, mode, "--stamp-resolve-process"], "languages": [if host { "markdown" } else { "lua" }]
        }},
        "languages": { "markdown": { "bridge": { "_self": { "enabled": host } } } }
    });
    let init = client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(), "rootUri": null, "workspaceFolders": null,
            "capabilities": { "textDocument": { "codeAction": {
                "codeActionLiteralSupport": { "codeActionKind": { "valueSet": [] } },
                "dataSupport": true, "resolveSupport": { "properties": ["edit"] }
            }}},
            "initializationOptions": settings
        }),
    );
    assert!(init.get("error").is_none(), "{init}");
    client.send_notification("initialized", json!({}));
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": URI, "languageId": "markdown", "version": 1,
            "text": "# Test\n\n```lua\nlocal x = 1\n```\n"
        }}),
    );
    let old = item_until(&mut client, completion, host, |_| true);
    let old_pid = old["data"]["kakehashi"]["inner"]["mockPid"]
        .as_u64()
        .unwrap();
    let initial = client.send_request(method, old.clone());
    assert!(initial.get("error").is_none(), "{initial}");
    assert!(!initial["result"][resolved_field].is_null(), "{initial}");

    // Changing the launch configuration forces a real process replacement
    // under the same pool key. The replacement may reject process-local data.
    settings["languageServers"]["mock-producer"]["cmd"] = json!([
        bin,
        mode,
        "--stamp-resolve-process",
        if reject_old {
            "--reject-old-resolve"
        } else {
            "replacement"
        }
    ]);
    client.send_notification(
        "workspace/didChangeConfiguration",
        json!({ "settings": settings }),
    );
    let fresh = item_until(&mut client, completion, host, |item| {
        item["data"]["kakehashi"]["inner"]["mockPid"].as_u64() != Some(old_pid)
    });
    let new_pid = fresh["data"]["kakehashi"]["inner"]["mockPid"]
        .as_u64()
        .unwrap();
    assert_ne!(old_pid, new_pid, "a real process replacement is required");

    // Configuration reload may republish injection geometry. Refresh only the
    // document context so it cannot mask whether old opaque data reaches the
    // new process. Any producer key/generation stamps remain the original ones.
    let mut carried = old;
    for field in ["region_id", "offset", "incarnation", "content_version"] {
        if let Some(value) = fresh["data"]["kakehashi"].get(field) {
            carried["data"]["kakehashi"][field] = value.clone();
        }
    }
    let response = client.send_request(method, carried.clone());
    if reject_old {
        if completion {
            assert!(response.get("error").is_none(), "{response}");
            // Routing geometry may be normalized while the original completion
            // fields and the downstream's opaque data remain unchanged.
            assert_eq!(
                response["result"]["data"]["kakehashi"]["inner"],
                carried["data"]["kakehashi"]["inner"]
            );
            let mut actual = response["result"].clone();
            actual.as_object_mut().unwrap().remove("data");
            carried.as_object_mut().unwrap().remove("data");
            assert_eq!(actual, carried, "completion remains usable");
        } else {
            assert_eq!(response["error"]["code"], -32803, "{response}");
            assert!(response.get("result").is_none(), "{response}");
        }
    } else {
        assert_resolved(&response, completion, new_pid, old_pid);
    }
    // Requesting fresh items recovers even when the server rejects old data.
    let response = client.send_request(method, fresh);
    assert_resolved(&response, completion, new_pid, new_pid);
    shutdown_client(&mut client);
}

fn assert_resolved(response: &Value, completion: bool, new_pid: u64, data_pid: u64) {
    assert!(response.get("error").is_none(), "{response}");
    let actual = if completion {
        response["result"]["detail"].as_str().unwrap()
    } else {
        response["result"]["edit"]["changes"][URI][0]["newText"]
            .as_str()
            .unwrap()
    };
    assert_eq!(
        actual,
        format!("resolved-pid:{new_pid};data-pid:{data_pid}")
    );
}

/// A client whose server answered one resolve and then exited.
struct CrashedServer {
    client: LspClient,
    settings: Value,
    /// The item that was resolved, with the exited process's data.
    item: Value,
    pid: u64,
    log: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl CrashedServer {
    /// The server crashes instead of being replaced by a settings reload,
    /// because a reload opens the document by itself. `stall` holds the re-open
    /// sweep of the process that replaces it.
    fn new(completion: bool, host: bool, stall: std::time::Duration) -> Self {
        let mode = if completion {
            "completion-resolve-plain"
        } else {
            "code-action-lazy"
        };
        let dir = tempfile::TempDir::new().unwrap();
        let log = dir.path().join("wire.log");
        let config_path = dir.path().join("producer.toml");
        std::fs::write(&config_path, "").unwrap();
        let mut client = LspClient::builder()
            .arg("--config-file")
            .arg(config_path.to_str().unwrap())
            // The replacement inherits both: one wire log, one crash marker.
            .env("MOCK_LSP_WIRE_LOG", log.to_str().unwrap())
            .env(
                "KAKEHASHI_E2E_STALL_REOPEN_MS",
                stall.as_millis().to_string(),
            )
            .build();
        let settings = json!({
            "languageServers": { "mock-producer": {
                "cmd": [
                    env!("CARGO_BIN_EXE_mock-lsp-formatter"),
                    mode,
                    "--stamp-resolve-process",
                    "--exit-after-resolve-once"
                ],
                "languages": [if host { "markdown" } else { "lua" }]
            }},
            "languages": { "markdown": { "bridge": {
                "_self": { "enabled": host },
                "lua": { "enabled": true }
            }}}
        });
        let init = client.send_request(
            "initialize",
            json!({
                "processId": std::process::id(), "rootUri": null, "workspaceFolders": null,
                "capabilities": { "textDocument": { "codeAction": {
                    "codeActionLiteralSupport": { "codeActionKind": { "valueSet": [] } },
                    "dataSupport": true, "resolveSupport": { "properties": ["edit"] }
                }}},
                "initializationOptions": settings
            }),
        );
        assert!(init.get("error").is_none(), "{init}");
        client.send_notification("initialized", json!({}));
        client.send_notification(
            "textDocument/didOpen",
            json!({ "textDocument": {
                "uri": URI, "languageId": "markdown", "version": 1,
                "text": "# Test\n\n```lua\nlocal x = 1\n```\n"
            }}),
        );
        let item = item_until(&mut client, completion, host, |_| true);
        let pid = item["data"]["kakehashi"]["inner"]["mockPid"]
            .as_u64()
            .unwrap();
        let resolved = client.send_request(resolve_method(completion), item.clone());
        assert_resolved(&resolved, completion, pid, pid);
        Self {
            client,
            settings,
            item,
            pid,
            log,
            _dir: dir,
        }
    }

    fn wire(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

/// A resolve opens its own document on a process that replaced a crashed one:
/// it needs nothing from the re-open sweep, which is held here.
#[rstest::rstest]
#[case::host_completion(true, true)]
#[case::virtual_completion(true, false)]
#[case::host_action(false, true)]
#[case::virtual_action(false, false)]
fn e2e_first_resolve_on_a_replacement_opens_its_document(
    #[case] completion: bool,
    #[case] host: bool,
) {
    // Longer than any wait for the sweep, so a resolve that depended on it
    // could not succeed meanwhile.
    let stall = std::time::Duration::from_millis(5000);
    let mut server = CrashedServer::new(completion, host, stall);
    let method = resolve_method(completion);

    // Resolve the carried item with no other request in between. An attempt
    // that meets the dead process or the handshake may fail; one that starts
    // on the ready replacement may not.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut last_seen_unready = std::time::Instant::now();
    let response = loop {
        let looked_at = std::time::Instant::now();
        let ready = received(&server.wire(), "initialized") >= 2;
        if !ready {
            last_seen_unready = looked_at;
        } else {
            // `initialized` is on the wire slightly before the connection
            // counts as ready.
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let response = server.client.send_request(method, server.item.clone());
        if ready || is_resolved(&response, completion) {
            break response;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no replacement process:\n{}",
            server.wire()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // The wire looks the same if the resolve waits for the sweep to open the
    // document. The sweep is held from when the replacement is ready.
    let answered_after = last_seen_unready.elapsed();
    let wire = server.wire();
    assert!(
        answered_after < stall,
        "the answer took {answered_after:?}, so the sweep may have opened the document:\n{wire}"
    );
    assert!(
        is_resolved(&response, completion),
        "the first resolve on the replacement failed: {response}\n{wire}"
    );
    let new_pid = replacement_pid(&response, completion);
    assert_ne!(new_pid, server.pid, "the replacement must answer");
    assert_resolved(&response, completion, new_pid, server.pid);
    let segment: Vec<&str> = replacement_segment(&wire)
        .into_iter()
        .map(method_of)
        .collect();
    assert_eq!(
        segment,
        ["initialize", "initialized", "textDocument/didOpen", method],
        "one resolve, behind the didOpen of its document"
    );

    // The sweep, once released, finds the document open.
    std::thread::sleep(stall + std::time::Duration::from_millis(1000));
    assert_eq!(
        received(&server.wire(), "textDocument/didOpen"),
        2,
        "the late sweep opened the document again:\n{}",
        server.wire()
    );
    shutdown_client(&mut server.client);
}

/// A resolve neither starts a server that settings no longer select for the
/// item's language nor opens the document on it. A completion item, because it
/// outlives the settings change; a code action is refused after any.
#[rstest::rstest]
#[case::host_completion(true)]
#[case::virtual_completion(false)]
fn e2e_completion_resolve_opens_nothing_on_a_deselected_server(#[case] host: bool) {
    let completion = true;
    let mut server = CrashedServer::new(completion, host, std::time::Duration::from_secs(1));
    let layer = if host { "_self" } else { "lua" };
    server.settings["languages"]["markdown"]["bridge"][layer] = json!({ "enabled": false });
    server.client.send_notification(
        "workspace/didChangeConfiguration",
        json!({ "settings": server.settings }),
    );
    // The first attempts can meet the reload; later ones find it settled.
    for _ in 0..30 {
        let response = server
            .client
            .send_request(resolve_method(completion), server.item.clone());
        assert!(!is_resolved(&response, completion), "{response}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let wire = server.wire();
    assert_eq!(received(&wire, "initialize"), 1, "{wire}");
    assert_eq!(received(&wire, "textDocument/didOpen"), 1, "{wire}");
    shutdown_client(&mut server.client);
}

fn resolve_method(completion: bool) -> &'static str {
    if completion {
        "completionItem/resolve"
    } else {
        "codeAction/resolve"
    }
}

fn is_resolved(response: &Value, completion: bool) -> bool {
    let field = if completion { "detail" } else { "edit" };
    !response["result"][field].is_null()
}

/// How often all processes together received `method`.
fn received(wire: &str, method: &str) -> usize {
    wire.lines()
        .filter(|line| method_of(line) == method)
        .count()
}

fn method_of(line: &str) -> &str {
    line.split('\t').next().unwrap_or_default()
}

/// The process that answered, from the stamp in what it resolved.
fn replacement_pid(response: &Value, completion: bool) -> u64 {
    let stamp = if completion {
        &response["result"]["detail"]
    } else {
        &response["result"]["edit"]["changes"][URI][0]["newText"]
    };
    stamp
        .as_str()
        .and_then(|text| text.strip_prefix("resolved-pid:"))
        .and_then(|rest| rest.split(';').next())
        .and_then(|pid| pid.parse().ok())
        .unwrap_or_else(|| panic!("no process stamp in {response}"))
}
