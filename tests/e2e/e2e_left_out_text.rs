//! Edits of a block that a query leaves text of the host's own out of, in the
//! middle of a line, as Make's does with the `$(T)` of a recipe.
//!
//! The host here is a line of inline Markdown, whose code spans stand for
//! `$(T)`: they are children of the node injected, so the server gets the line
//! without them.

use crate::e2e_prefixed_region_edits::{apply_edits, request_until};
use crate::helpers::lsp_client::LspClient;
use crate::helpers::lua_bridge::shutdown_client;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const URI: &str = "file:///left_out_text.md";
/// The server has `echo    y  z`, the code span being left out behind column 6.
const HOST: &str = "echo  `T`  y  z\n";

/// kakehashi with `host` open and a server that answers with `edits`.
fn open_with_edits(host: &str, edits: &Value) -> (LspClient, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = dir.path().join("left_out_text.toml");
    std::fs::write(&config, "").expect("write config");
    let query = dir.path().join("injections.scm");
    std::fs::write(
        &query,
        "((inline) @injection.content (#set! injection.language \"lua\"))",
    )
    .expect("write query");

    let mut client = LspClient::builder()
        .arg("--config-file")
        .arg(config.to_str().expect("utf-8 path"))
        .env("RUST_LOG", "warn")
        .build();
    client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": { "textDocument": {
                "codeAction": {
                    "codeActionLiteralSupport": { "codeActionKind": { "valueSet": [] } },
                    "dataSupport": true,
                    "resolveSupport": { "properties": ["edit"] }
                },
                "completion": { "completionItem": {
                    "resolveSupport": { "properties": ["additionalTextEdits"] }
                }},
                "inlayHint": { "resolveSupport": { "properties": ["textEdits"] } }
            }},
            "initializationOptions": {
                "autoInstall": false,
                "languages": { "markdown_inline": {
                    "queries": [{ "path": query, "kind": "injections" }]
                }},
                "languageServers": { "mock": {
                    "cmd": [
                        env!("CARGO_BIN_EXE_mock-lsp-formatter"),
                        "scripted",
                        edits.to_string()
                    ],
                    "languages": ["lua"],
                    "onTypeFormattingTriggers": [";"]
                }}
            }
        }),
    );
    client.send_notification("initialized", json!({}));
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": URI, "languageId": "markdown_inline", "version": 1, "text": host
        }}),
    );
    // Its answer shows that the server is up: a request without an answer is
    // from then on one whose edits were refused.
    hover_at(&mut client, 0);
    (client, dir)
}

/// The position the server was asked at for a hover on `character` of the
/// host's line, and the range it answered as the client gets it.
fn hover_at(client: &mut LspClient, character: u32) -> (String, Value) {
    request_until(
        client,
        "textDocument/hover",
        json!({
            "textDocument": { "uri": URI },
            "position": { "line": 0, "character": character }
        }),
        |hover| {
            let asked_at = hover["contents"]["value"]
                .as_str()
                .or_else(|| hover["contents"].as_str())?;
            Some((asked_at.to_owned(), hover["range"].clone()))
        },
    )
}

fn edit(start: u32, end: u32, new_text: &str) -> Value {
    json!({
        "range": {
            "start": { "line": 0, "character": start },
            "end": { "line": 0, "character": end }
        },
        "newText": new_text
    })
}

/// What a request brings edits in, and where its answer has them: the label of
/// the item, if it has several, and the pointer to an edit or an array of them.
/// A `lazy` item has them once it is resolved.
const CARRIERS: &[(&str, &str, &str)] = &[
    ("textDocument/formatting", "", ""),
    ("textDocument/rangeFormatting", "", ""),
    ("textDocument/onTypeFormatting", "", ""),
    ("textDocument/rename", "", EDITS_OF_THE_HOST),
    ("textDocument/codeAction", "scripted", EDITS_OF_AN_ACTION),
    ("textDocument/codeAction", "lazy", EDITS_OF_AN_ACTION),
    ("textDocument/completion", "scripted", "/textEdit"),
    (
        "textDocument/completion",
        "additional",
        "/additionalTextEdits",
    ),
    ("textDocument/completion", "lazy", "/additionalTextEdits"),
    ("textDocument/inlayHint", "scripted", "/textEdits"),
    ("textDocument/inlayHint", "lazy", "/textEdits"),
    ("textDocument/colorPresentation", "scripted", "/textEdit"),
];
const EDITS_OF_THE_HOST: &str = "/changes/file:~1~1~1left_out_text.md";
const EDITS_OF_AN_ACTION: &str = "/edit/changes/file:~1~1~1left_out_text.md";

/// `host` after the edits of each of [`CARRIERS`], `None` where they are
/// refused, and what kakehashi logged. The caret of the requests that have one
/// is at `character`.
fn host_after(host: &str, edits: &Value, character: u32) -> (Vec<Option<String>>, String) {
    let (mut client, _dir) = open_with_edits(host, edits);
    let hosts = CARRIERS
        .iter()
        .map(|&(method, label, edits_at)| {
            let response = client.send_request(
                method,
                json!({
                    "textDocument": { "uri": URI },
                    "position": { "line": 0, "character": character },
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 12 }
                    },
                    "options": { "tabSize": 4, "insertSpaces": true },
                    "ch": ";",
                    "newName": "n",
                    "context": { "diagnostics": [], "triggerKind": 1 },
                    "color": { "red": 0, "green": 0, "blue": 0, "alpha": 0 }
                }),
            );
            assert!(response.get("error").is_none(), "{method}: {response}");
            let result = &response["result"];
            // A completion comes as a list or as its items.
            let items = result.get("items").unwrap_or(result).as_array();
            let answer = if label.is_empty() {
                Some(result)
            } else {
                items.and_then(|items| {
                    items
                        .iter()
                        // An action's title goes on with the server's name.
                        .find(|item| {
                            [&item["label"], &item["title"]]
                                .iter()
                                .any(|name| name.as_str().is_some_and(|n| n.starts_with(label)))
                        })
                })
            };
            let resolved = answer.filter(|_| label == "lazy").map(|item| {
                let method = match method {
                    "textDocument/codeAction" => "codeAction/resolve",
                    "textDocument/completion" => "completionItem/resolve",
                    _ => "inlayHint/resolve",
                };
                // An action whose edit is refused comes back as an error.
                client.send_request(method, item.clone())["result"].take()
            });
            match resolved
                .as_ref()
                .or(answer)
                .and_then(|answer| answer.pointer(edits_at))
            {
                None | Some(Value::Null) => None,
                Some(Value::Array(edits)) if edits.is_empty() => None,
                Some(Value::Array(edits)) => Some(apply_edits(host, edits)),
                Some(edit) => Some(apply_edits(host, std::slice::from_ref(edit))),
            }
        })
        .collect();
    let log = client.drain_stderr();
    shutdown_client(&mut client);
    (hosts, log)
}

#[track_caller]
fn assert_all_give(edits: &Value, character: u32, host: Option<&str>) {
    for (carrier, after) in CARRIERS.iter().zip(host_after(HOST, edits, character).0) {
        assert_eq!(after.as_deref(), host, "{carrier:?}");
    }
}

#[test]
fn a_whole_text_edit_is_not_written_over_the_text_left_out() {
    assert_all_give(&json!([edit(0, 12, "echo y z")]), 11, None);
}

#[test]
fn small_edits_are_dropped_together_when_one_takes_in_the_text_left_out() {
    assert_all_give(&json!([edit(5, 8, ""), edit(10, 11, "")]), 11, None);
}

#[test]
fn an_edit_behind_the_text_left_out_lands_where_the_server_meant_it() {
    assert_all_give(&json!([edit(9, 11, " ")]), 14, Some("echo  `T`  y z\n"));
}

#[test]
fn an_edit_ahead_of_the_text_left_out_is_applied() {
    assert_all_give(&json!([edit(0, 4, "ls")]), 0, Some("ls  `T`  y  z\n"));
}

/// The lazy item inserts at the caret, a place with two sides when the item is
/// resolved. Its other edits are lost if that is refused then.
#[test]
fn a_completion_right_at_the_text_left_out_keeps_its_edits_when_resolved() {
    for caret in [6, 9] {
        let (hosts, _) = host_after(HOST, &json!([edit(0, 4, "ls")]), caret);
        let lazy = CARRIERS
            .iter()
            .position(|carrier| (carrier.0, carrier.1) == ("textDocument/completion", "lazy"))
            .expect("is a carrier");
        assert_eq!(hosts[lazy].as_deref(), Some("ls  `T`  y  z\n"), "{caret}");
    }
}

/// An editor shows nothing for a rename without an answer.
#[test]
fn a_refused_rename_is_logged() {
    let (_, log) = host_after(HOST, &json!([edit(0, 12, "echo y z")]), 11);
    assert!(
        log.contains("textDocument/rename: dropped an edit"),
        "{log}"
    );
}

/// Nothing tells any more on which side of the text left out the edits belong.
#[test]
fn a_completion_resolved_after_a_change_of_the_block_is_only_described() {
    let (mut client, _dir) = open_with_edits(HOST, &json!([edit(0, 4, "ls")]));
    let position = json!({ "line": 0, "character": 6 });
    let response = client.send_request(
        "textDocument/completion",
        json!({ "textDocument": { "uri": URI }, "position": position }),
    );
    let result = &response["result"];
    let items = result.get("items").unwrap_or(result).as_array();
    let lazy = items
        .and_then(|items| items.iter().find(|item| item["label"] == "lazy"))
        .expect("has the lazy item");
    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": 2 },
            "contentChanges": [{ "text": HOST.replace("y", "yy") }]
        }),
    );
    let resolved = client.send_request("completionItem/resolve", lazy.clone());
    // The log comes over a pipe of its own, so it can be behind the answer.
    let warning = "completionItem/resolve: dropped the additionalTextEdits";
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut log = client.drain_stderr();
    while !log.contains(warning) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        log += &client.drain_stderr();
    }
    shutdown_client(&mut client);
    assert!(log.contains(warning), "{log}");
    let item = &resolved["result"];
    assert_eq!(item["detail"], "resolved", "{resolved}");
    assert_eq!(item["textEdit"], lazy["textEdit"]);
    assert_eq!(item.get("additionalTextEdits"), None);
}

/// Its lines are not the server's, so not even an edit ahead of it is asked for.
#[test]
fn a_block_with_a_line_break_in_the_text_left_out_brings_no_edits_and_says_so() {
    let (hosts, log) = host_after("echo  `T\nU`  y\n", &json!([edit(0, 4, "ls")]), 0);
    assert_eq!(hosts, vec![None; CARRIERS.len()]);
    // Full and range formatting.
    assert_eq!(
        log.matches("left 1 region(s) of file:///left_out_text.md unformatted")
            .count(),
        2,
        "{log}"
    );
}

#[test]
fn a_hover_behind_the_text_left_out_asks_about_what_is_under_the_cursor() {
    let (mut client, _dir) = open_with_edits(HOST, &json!([]));
    let (asked_at, range) = hover_at(&mut client, 11);
    shutdown_client(&mut client);
    assert_eq!(asked_at, json!({ "line": 0, "character": 8 }).to_string());
    assert_eq!(
        range,
        json!({
            "start": { "line": 0, "character": 11 },
            "end": { "line": 0, "character": 12 }
        })
    );
}

#[test]
fn a_diagnostic_behind_the_text_left_out_is_on_what_it_is_about() {
    let (mut client, _dir) = open_with_edits(HOST, &json!([edit(9, 11, "")]));
    let ranges = request_until(
        &mut client,
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": URI } }),
        |report| {
            let items = report["items"]
                .as_array()
                .filter(|items| !items.is_empty())?;
            Some(
                items
                    .iter()
                    .map(|item| item["range"].clone())
                    .collect::<Vec<_>>(),
            )
        },
    );
    shutdown_client(&mut client);
    assert_eq!(ranges, [edit(12, 14, "")["range"].clone()]);
}
