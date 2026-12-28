//! End-to-end tests for the configuration kakehashi reads from the editor with
//! `workspace/configuration`.
//!
//! The client here behaves as pull-model editors do: its
//! `didChangeConfiguration` carries no settings, and the settings are what it
//! answers when kakehashi asks.
//!
//! Run with: `cargo test --features e2e --test e2e e2e_configuration_pull::`

use crate::helpers::lsp_client::LspClient;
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
    let response = client.send_request("kakehashi/internal/effectiveConfiguration", json!({}));
    let settings = &response["result"]["settings"];
    assert!(settings.is_object(), "response: {response}");
    settings.clone()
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

/// A repeated answer changed nothing, so it is not worth announcing again, nor
/// is what is wrong with it, each time some unrelated setting changes.
#[test]
fn an_identical_answer_is_not_announced() {
    let project = TempDir::new().unwrap();
    let mut client = start(&project, Value::Null, json!({}));
    let missing_command = json!({ "languageServers": { "no-command": { "languages": ["zz"] } } });

    let changed = messages_while_applying(&mut client, "window/logMessage", &missing_command);
    let repeated = messages_while_applying(&mut client, "window/logMessage", &missing_command);

    let said = |what: &str| changed.iter().filter(|said| said.contains(what)).count();
    assert_eq!(said("Applied the configuration"), 1, "{changed:#?}");
    assert_eq!(said("no-command"), 1, "{changed:#?}");
    assert!(repeated.is_empty(), "{repeated:#?}");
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
/// `method` says how: in a pop-up or in the log.
fn messages_while_applying(client: &mut LspClient, method: &str, section: &Value) -> Vec<String> {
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
            &[method],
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

    let shown = messages_while_applying(
        &mut client,
        "window/showMessage",
        &publish_diagnostics(json!({ "maxWaitMs": 0 })),
    );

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

/// The previous project's answer can also hide what is wrong with the new
/// project's file, until the answer that replaces it. The editor's settings
/// are fine then, so the message must not send the user looking there only.
#[test]
fn an_invalid_file_that_an_answer_hid_is_reported_as_such() {
    let patient = TempDir::new().unwrap();
    let broken = TempDir::new().unwrap();
    std::fs::write(
        broken.path().join("kakehashi.toml"),
        "[features.\"textDocument/publishDiagnostics\"]\ndebounceMs = 2000\n",
    )
    .unwrap();
    let mut client = start(
        &patient,
        Value::Null,
        publish_diagnostics(json!({ "maxWaitMs": 5000 })),
    );
    poll_settings(&mut client, "the answer should apply", |settings| {
        settings["features"]["textDocument/publishDiagnostics"]["maxWaitMs"] == 5000
    });
    switch_project(&mut client, &patient, &broken);
    answer_pull(&mut client, json!({}));

    let shown = client
        .wait_for_notification("window/showMessage", Duration::from_secs(10))
        .expect("the invalid file should be reported");
    let message = shown["message"].as_str().unwrap_or_default();
    assert!(message.contains("debounceMs"), "shown: {shown}");
    assert!(message.contains("configuration file"), "shown: {shown}");
}
