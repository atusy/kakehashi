//! End-to-end tests for the configuration kakehashi reads from the editor with
//! `workspace/configuration`.
//!
//! The client here behaves as pull-model editors do: its
//! `didChangeConfiguration` carries no settings, and the settings are what it
//! answers when kakehashi asks.
//!
//! Run with: `cargo test --features e2e --test e2e e2e_configuration_pull::`

use crate::helpers::lsp_client::{LspClient, test_data_dir};
use crate::helpers::lsp_polling::poll_until;
use serde_json::{Value, json};
use std::time::Duration;
use tempfile::TempDir;

fn folder(dir: &TempDir) -> Value {
    json!({
        "uri": url::Url::from_directory_path(dir.path())
            .expect("valid file URI")
            .to_string(),
        "name": "project"
    })
}

/// Start a session on `project` whose editor answers the start-up pull with
/// `answer`.
fn start(project: &TempDir, initialization_options: Value, answer: Value) -> LspClient {
    let mut client = LspClient::new();
    client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "workspaceFolders": [folder(project)],
            "capabilities": { "workspace": { "configuration": true, "workspaceFolders": true } },
            "initializationOptions": initialization_options
        }),
    );
    client.send_notification("initialized", json!({}));
    answer_pull(&mut client, answer);
    client
}

/// Wait for kakehashi to ask for its section, and answer it with `section`.
/// Returns the scope it asked for.
fn answer_pull(client: &mut LspClient, section: Value) -> Value {
    let (id, params) = client
        .wait_for_server_request("workspace/configuration", Duration::from_secs(10))
        .expect("kakehashi should ask for its configuration");
    client.send_response(id, json!([section]));
    params["items"][0]["scopeUri"].clone()
}

/// The editor's settings changed, and hold `section` for kakehashi now.
fn change_settings(client: &mut LspClient, section: Value) {
    client.send_notification(
        "workspace/didChangeConfiguration",
        json!({ "settings": null }),
    );
    answer_pull(client, section);
}

fn switch_project(client: &mut LspClient, from: &TempDir, to: &TempDir) {
    client.send_notification(
        "workspace/didChangeWorkspaceFolders",
        json!({ "event": { "added": [folder(to)], "removed": [folder(from)] } }),
    );
}

fn effective_settings(client: &mut LspClient) -> Value {
    client.send_request("kakehashi/internal/effectiveConfiguration", json!({}))["result"]
        ["settings"]
        .clone()
}

/// Poll until the settings in effect satisfy `predicate`.
fn poll_settings(client: &mut LspClient, what: &str, predicate: impl Fn(&Value) -> bool) {
    let settled = poll_until(50, 100, || {
        predicate(&effective_settings(client)).then_some(())
    });
    assert!(
        settled.is_some(),
        "{what}; last seen: {}",
        effective_settings(client)
    );
}

/// The token types of `document`, in order.
fn token_types(client: &mut LspClient, document: &str) -> Vec<u64> {
    let tokens = client.send_request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": document } }),
    );
    tokens["result"]["data"]
        .as_array()
        .map(|data| {
            data.chunks(5)
                .filter_map(|token| token[3].as_u64())
                .collect()
        })
        .unwrap_or_default()
}

/// Editors answer on every settings change, most of them not kakehashi's, so
/// most answers repeat the previous one. Such an answer is still the moment
/// kakehashi looks at its query files again.
#[test]
fn an_identical_answer_picks_up_a_changed_query_file() {
    let project = TempDir::new().unwrap();
    let queries = project.path().join("queries").join("lua");
    std::fs::create_dir_all(&queries).unwrap();
    let highlights = queries.join("highlights.scm");
    std::fs::write(&highlights, "(identifier) @variable\n").unwrap();
    let settings = json!({ "searchPaths": [project.path(), test_data_dir()] });

    let mut client = start(&project, Value::Null, settings.clone());
    poll_settings(&mut client, "the answer should apply", |in_effect| {
        in_effect["searchPaths"] == settings["searchPaths"]
    });
    let document = "file:///configuration_pull.lua";
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": document, "languageId": "lua", "version": 1, "text": "x = 1\n"
        } }),
    );
    let before = poll_until(100, 50, || {
        let types = token_types(&mut client, document);
        (!types.is_empty()).then_some(types)
    })
    .expect("the document should be highlighted");

    std::fs::write(&highlights, "(identifier) @function\n").unwrap();
    change_settings(&mut client, settings);

    let changed = poll_until(100, 50, || {
        let types = token_types(&mut client, document);
        (!types.is_empty() && types != before).then_some(())
    });
    assert!(
        changed.is_some(),
        "the new query should take effect without an edit or a restart"
    );
}

/// A repeated answer changed nothing, so it is not worth a word in the
/// editor's log each time some unrelated setting changes.
#[test]
fn an_identical_answer_is_not_announced() {
    let project = TempDir::new().unwrap();
    let settings = json!({ "searchPaths": ["/pulled"] });
    let mut client = start(&project, Value::Null, settings.clone());
    poll_settings(&mut client, "the answer should apply", |in_effect| {
        in_effect["searchPaths"] == settings["searchPaths"]
    });

    change_settings(&mut client, settings.clone());
    // Asked only after the answer before was dealt with, so whatever that
    // answer had to say precedes this request.
    client.send_notification(
        "workspace/didChangeConfiguration",
        json!({ "settings": null }),
    );
    let (id, _, messages) = client
        .wait_for_server_request_watching(
            "workspace/configuration",
            Duration::from_secs(10),
            &["window/logMessage"],
        )
        .expect("kakehashi should ask again");
    client.send_response(id, json!([settings]));

    let announced = messages
        .iter()
        .filter(|(_, params)| {
            params["message"]
                .as_str()
                .is_some_and(|message| message.contains("Applied the configuration"))
        })
        .count();
    assert_eq!(announced, 0, "messages: {messages:?}");
}

/// Neovim and vscode-languageclient answer `null` for a section the user has
/// not set, so that is what removing the last setting looks like.
#[test]
fn removing_the_last_setting_restores_what_was_below_it() {
    let project = TempDir::new().unwrap();
    let mut client = start(
        &project,
        json!({ "searchPaths": ["/from-initialization-options"] }),
        json!({ "searchPaths": ["/from-settings"] }),
    );
    poll_settings(&mut client, "the setting should apply", |settings| {
        settings["searchPaths"] == json!(["/from-settings"])
    });

    change_settings(&mut client, Value::Null);

    poll_settings(&mut client, "the setting should be gone", |settings| {
        settings["searchPaths"] == json!(["/from-initialization-options"])
    });
}

#[test]
fn switching_to_a_project_without_settings_drops_the_previous_projects() {
    let configured = TempDir::new().unwrap();
    let plain = TempDir::new().unwrap();
    let mut client = start(
        &configured,
        Value::Null,
        json!({ "languageServers": { "project-server": { "cmd": ["x"], "languages": ["zz"] } } }),
    );
    let has_server =
        |settings: &Value| settings["languageServers"]["project-server"]["cmd"] == json!(["x"]);
    poll_settings(&mut client, "the project's server should apply", has_server);

    switch_project(&mut client, &configured, &plain);
    let scope = answer_pull(&mut client, Value::Null);
    assert_eq!(scope, folder(&plain)["uri"], "asked for the new project");

    poll_settings(
        &mut client,
        "the previous project's server should be gone",
        |settings| !has_server(settings),
    );
}

/// The messages `kakehashi` showed the user while it dealt with `section`.
fn shown_while_applying(client: &mut LspClient, section: Value) -> Vec<String> {
    change_settings(client, section.clone());
    // Asked only after the answer before was dealt with, so whatever that
    // answer had to say precedes this request.
    client.send_notification(
        "workspace/didChangeConfiguration",
        json!({ "settings": null }),
    );
    let (id, _, messages) = client
        .wait_for_server_request_watching(
            "workspace/configuration",
            Duration::from_secs(10),
            &["window/showMessage"],
        )
        .expect("kakehashi should ask again");
    client.send_response(id, json!([section]));
    messages
        .iter()
        .filter_map(|(_, params)| params["message"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn an_invalid_answer_is_reported_once() {
    let project = TempDir::new().unwrap();
    let mut client = start(&project, Value::Null, Value::Null);

    let shown = shown_while_applying(&mut client, publish_diagnostics(json!({ "maxWaitMs": 0 })));

    assert_eq!(shown.len(), 1, "messages: {shown:#?}");
    assert!(shown[0].contains("maxWaitMs"), "messages: {shown:#?}");
}

fn publish_diagnostics(settings: Value) -> Value {
    json!({ "features": { "textDocument/publishDiagnostics": settings } })
}

/// The new project's own file is what is wrong, so nothing can put it in
/// effect; the user has to hear about it.
#[test]
fn switching_to_a_project_with_an_invalid_file_is_reported() {
    let first = TempDir::new().unwrap();
    let broken = TempDir::new().unwrap();
    std::fs::write(
        broken.path().join("kakehashi.toml"),
        "[features.\"textDocument/publishDiagnostics\"]\nmaxWaitMs = 0\n",
    )
    .unwrap();
    let mut client = start(&first, Value::Null, Value::Null);

    switch_project(&mut client, &first, &broken);

    let shown = client
        .wait_for_notification("window/showMessage", Duration::from_secs(10))
        .expect("the rejected configuration should be shown");
    assert!(
        shown["message"]
            .as_str()
            .is_some_and(|message| message.contains("maxWaitMs")),
        "shown: {shown}"
    );
}

/// Each project is fine on its own; only the previous project's answer over
/// the new project's file is not. That answer is about to be replaced anyway,
/// so it must not keep the session in the project it left.
#[test]
fn the_previous_projects_answer_does_not_prevent_the_switch() {
    let quick = TempDir::new().unwrap();
    let slow = TempDir::new().unwrap();
    std::fs::write(
        slow.path().join("kakehashi.toml"),
        "[features.\"textDocument/publishDiagnostics\"]\ndebounceMs = 400\n",
    )
    .unwrap();
    let mut client = start(
        &quick,
        Value::Null,
        publish_diagnostics(json!({ "maxWaitMs": 200 })),
    );
    let timing = |settings: &Value, key: &str| {
        settings["features"]["textDocument/publishDiagnostics"][key].clone()
    };
    poll_settings(&mut client, "the answer should apply", |settings| {
        timing(settings, "maxWaitMs") == 200
    });

    switch_project(&mut client, &quick, &slow);
    let (id, params, shown) = client
        .wait_for_server_request_watching(
            "workspace/configuration",
            Duration::from_secs(10),
            &["window/showMessage"],
        )
        .expect("kakehashi should ask for the new project");
    client.send_response(id, json!([null]));

    assert_eq!(params["items"][0]["scopeUri"], folder(&slow)["uri"]);
    assert!(shown.is_empty(), "nothing is wrong: {shown:?}");
    poll_settings(&mut client, "the new project should apply", |settings| {
        timing(settings, "debounceMs") == 400
    });
}
