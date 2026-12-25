//! A finished parser install leaves the languages of the open documents alone.
//!
//! The server installs `lua` for a Markdown fence by itself. The test holds the
//! installer's lock file until the document answers, puts the files in place and
//! lets go, so the install settles at a known moment and without network.

use std::collections::HashSet;
use std::fs::File;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::helpers::lsp_client::{LspClient, test_data_dir};

const URI: &str = "file:///install_reload.md";

/// A data directory whose `lua` install waits for [`Self::finish`].
struct HeldInstall {
    dir: tempfile::TempDir,
    lock: File,
}

impl HeldInstall {
    fn new() -> Self {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("kakehashi");
        // Not the whole directory: other tests may be installing into it.
        std::fs::create_dir_all(root.join("parser")).unwrap();
        for language in ["markdown", "markdown_inline", "lua"] {
            let library = format!("parser/{language}.{}", std::env::consts::DLL_EXTENSION);
            std::fs::copy(test_data_dir().join(&library), root.join(&library)).unwrap();
            let queries = format!("queries/{language}");
            std::fs::create_dir_all(root.join(&queries)).unwrap();
            for file in std::fs::read_dir(test_data_dir().join(&queries)).unwrap() {
                let file = file.unwrap();
                std::fs::copy(file.path(), root.join(&queries).join(file.file_name())).unwrap();
            }
        }
        // Fresh metadata, so that the support check asks no one.
        std::fs::create_dir_all(root.join("cache")).unwrap();
        std::fs::write(
            root.join("cache/parsers.lua"),
            "return {\n  lua = {\n    install_info = {\n      revision = 'abc123',\n      \
             url = 'https://example.invalid/tree-sitter-lua',\n    },\n    tier = 2,\n  },\n}\n",
        )
        .unwrap();
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("queries/.lua.language.lock"))
            .unwrap();
        lock.lock().unwrap();
        let held = Self { dir, lock };
        for file in Self::LUA {
            std::fs::rename(held.root().join(file()), held.aside(&file())).unwrap();
        }
        held
    }

    const LUA: [fn() -> String; 2] = [
        || "queries/lua".to_string(),
        || format!("parser/lua.{}", std::env::consts::DLL_EXTENSION),
    ];

    fn root(&self) -> PathBuf {
        self.dir.path().join("kakehashi")
    }

    fn aside(&self, file: &str) -> PathBuf {
        self.dir.path().join(file.replace('/', "-"))
    }

    fn finish(&self) {
        for file in Self::LUA {
            std::fs::rename(self.aside(&file()), self.root().join(file())).unwrap();
        }
        self.lock.unlock().unwrap();
    }
}

fn ask_code_action(client: &mut LspClient) -> i64 {
    client.send_request_async(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": URI },
            "range": {
                "start": { "line": 3, "character": 0 },
                "end": { "line": 3, "character": 5 }
            },
            "context": { "diagnostics": [] }
        }),
    )
}

fn says_lua_loaded(message: &Value) -> bool {
    message["params"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("Dynamically loaded language lua"))
}

fn has_actions(response: &Value) -> bool {
    response["result"]
        .as_array()
        .is_some_and(|actions| !actions.is_empty())
}

/// Open a Markdown document whose fence needs `lua`, and wait until the mock
/// server offers `mode`'s actions on it while the install of `lua` waits.
fn open_before_install(
    install: &HeldInstall,
    mode: &str,
    env: &[(&str, &str)],
) -> (LspClient, Vec<Value>) {
    let config = install.dir.path().join("config.toml");
    std::fs::write(&config, "").unwrap();
    let mut builder = LspClient::builder()
        .arg("--config-file")
        .arg(config.to_str().unwrap())
        .env("KAKEHASHI_DATA_DIR", install.root().to_str().unwrap())
        .env("RUST_LOG", "kakehashi::auto_install=debug")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1");
    for (name, value) in env {
        builder = builder.env(*name, *value);
    }
    let mut client = builder.build();
    client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": { "textDocument": { "codeAction": {
                "codeActionLiteralSupport": { "codeActionKind": { "valueSet": [] } }
            }}},
            "workspaceFolders": null,
            "initializationOptions": { "languageServers": { "mock-codeaction": {
                "cmd": [env!("CARGO_BIN_EXE_mock-lsp-formatter"), mode],
                "languages": ["lua"]
            }}}
        }),
    );
    client.send_notification("initialized", json!({}));
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": URI,
            "languageId": "markdown",
            "version": 1,
            "text": "# Test\n\n```lua\nlocal x = 1\n```\n"
        }}),
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    let actions = loop {
        let id = ask_code_action(&mut client);
        let response = client.receive_response_for_id_public(id);
        if has_actions(&response) {
            break response["result"].as_array().unwrap().clone();
        }
        assert!(
            Instant::now() < deadline,
            "no code action before the install"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    // Files put in place earlier than this would load without an install.
    let mut log = String::new();
    while !log.contains("Installing language 'lua'") {
        assert!(Instant::now() < deadline, "no install began: {log}");
        std::thread::sleep(Duration::from_millis(20));
        log += &client.drain_stderr();
    }

    (client, actions)
}

#[test]
fn an_open_document_keeps_answering_while_and_after_another_language_is_installed() {
    let install = HeldInstall::new();
    let (mut client, _) = open_before_install(&install, "code-action", &[]);

    // Always several requests on the way, because something else may load a
    // lost language again within milliseconds. They are answered in any order.
    let mut asked: HashSet<i64> = (0..8).map(|_| ask_code_action(&mut client)).collect();
    install.finish();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut answers = 0;
    let mut answers_after_load = 0;
    let mut loaded = false;
    // To the last one: a request that hangs would be missed among the others.
    while !asked.is_empty() {
        assert!(
            Instant::now() < deadline,
            "after {answers} answers (install reported: {loaded}) \
             {} requests are open",
            asked.len()
        );
        let Some(message) = client.receive_any_message(Duration::from_secs(1)) else {
            assert!(
                client.is_running(),
                "the server died: {}",
                client.drain_stderr()
            );
            continue;
        };
        loaded |= says_lua_loaded(&message);
        if message["id"].as_i64().is_some_and(|id| asked.remove(&id)) {
            assert!(
                has_actions(&message),
                "the document lost its code actions after {answers} answers \
                 (install reported: {loaded})"
            );
            answers += 1;
            answers_after_load += u32::from(loaded);
            if answers_after_load < 100 {
                asked.insert(ask_code_action(&mut client));
            }
        }
    }

    let _ = client.send_request("shutdown", json!(null));
    client.send_notification("exit", json!(null));
}

/// The server re-opens the documents of a downstream that crashed. An install
/// that ends meanwhile must not keep it from that: the command would then reach
/// a downstream that does not know the document.
#[test]
fn an_install_does_not_disturb_the_reopen_of_a_respawned_downstream() {
    let install = HeldInstall::new();
    let wire = install.dir.path().join("wire.log");
    // Offering the actions, the mock exits once. The re-open is then held for
    // longer than a command waits for it (2 s).
    let (mut client, actions) = open_before_install(
        &install,
        "code-action-reopen-order",
        &[
            ("MOCK_LSP_WIRE_LOG", wire.to_str().unwrap()),
            // The install needs a fraction of a second of it.
            ("KAKEHASHI_E2E_STALL_REOPEN_MS", "8000"),
        ],
    );
    let command = actions
        .iter()
        .find_map(|action| action["command"].as_str())
        .expect("a routed command");
    let execute = |client: &mut LspClient| {
        let response = client.send_request(
            "workspace/executeCommand",
            json!({ "command": command, "arguments": [] }),
        );
        assert!(response.get("error").is_none(), "{response:?}");
        response["result"].clone()
    };
    assert!(execute(&mut client).is_null(), "the re-open is still held");

    // A command sent before the server saw the crash starts no replacement; the
    // crash recovery does so a little later.
    let replaced = |wire: &str| wire.matches("initialize\t").count() > 1;
    let opened = |wire: &str| wire.matches("textDocument/didOpen").count() > 1;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !replaced(&std::fs::read_to_string(&wire).unwrap()) {
        assert!(Instant::now() < deadline, "the mock never came back");
        std::thread::sleep(Duration::from_millis(20));
    }

    install.finish();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(Instant::now() < deadline, "the install never finished");
        let message = client.receive_any_message(Duration::from_secs(1));
        if message.is_some_and(|message| says_lua_loaded(&message)) {
            break;
        }
    }
    let held = std::fs::read_to_string(&wire).unwrap();
    assert!(
        !opened(&held),
        "the install must end while the re-open is held:\n{held}"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while execute(&mut client).is_null() {
        assert!(Instant::now() < deadline, "the command never went through");
        std::thread::sleep(Duration::from_millis(100));
    }

    let wire = std::fs::read_to_string(&wire).unwrap();
    let methods: Vec<_> = wire
        .lines()
        .filter_map(|line| line.split('\t').next())
        .collect();
    let respawn = methods
        .iter()
        .rposition(|method| *method == "initialize")
        .unwrap();
    assert!(respawn > 0, "the mock must have crashed once:\n{wire}");
    let position = |wanted: &str| methods[respawn..].iter().position(|m| *m == wanted);
    let opened = position("textDocument/didOpen");
    assert!(
        opened.is_some() && opened < position("workspace/executeCommand"),
        "the command came without the document:\n{wire}"
    );

    let _ = client.send_request("shutdown", json!(null));
    client.send_notification("exit", json!(null));
}
