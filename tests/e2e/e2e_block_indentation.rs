//! A block whose lines share an indentation that is part of its text keeps it
//! through formatting: a formatter lays the text out from column 0, and there a
//! YAML block scalar ends.
//!
//! Each test applies the answered edits to the host and compares the whole
//! result.

use std::time::Duration;

use crate::helpers::lsp_client::LspClient;
use crate::helpers::lua_bridge::shutdown_client;
use rstest::rstest;
use serde_json::{Value, json};

const URI: &str = "file:///test_block_indentation.yaml";

const WORKFLOW: &str = "\
jobs:
  a:
    steps:
      - run: |
          cd   app
          if true; then
          echo hi

          fi
      - run: echo done
";
const WORKFLOW_FORMATTED: &str = "\
jobs:
  a:
    steps:
      - run: |
          cd app
          if true; then
              echo hi

          fi
      - run: echo done
";

const STRING: &str = "a: |\n    x  = [[\n    y]]\n    if x then\n    y()\n    end\n    z  = 1\n";
const STRING_FORMATTED: &str =
    "a: |\n    x = [[\n    y]]\n    if x then\n        y()\n    end\n    z = 1\n";

/// An injection query of the test's own, for a language with a grammar in the
/// test data. kakehashi asks it which lines a string goes on in.
const LUA_QUERY: &str = r#"
((block_scalar) @injection.content
  (#set! injection.language "lua")
  (#offset! @injection.content 0 1 0 0))
"#;

fn start(mode: &str, strategy: &str, language: &str) -> (LspClient, tempfile::TempDir) {
    let config_dir = tempfile::TempDir::new().expect("temp dir");
    let config_path = config_dir.path().join("block_indentation.toml");
    let mut config = String::new();
    if language == "lua" {
        std::fs::write(config_dir.path().join("injections.scm"), LUA_QUERY).expect("write query");
        config.push_str("[languages.yaml]\nqueries = [{ path = \"./injections.scm\" }]\n");
    }
    config.push_str(&format!(
        "[languages.yaml.bridge.{language}.aggregation.\"textDocument/formatting\"]\n\
         strategy = \"{strategy}\"\npriorities = [\"mock\"]\n"
    ));
    std::fs::write(&config_path, config).expect("write config");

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
                    "cmd": [env!("CARGO_BIN_EXE_mock-lsp-formatter"), mode],
                    "languages": [language]
                }
            }}
        }),
    );
    client.send_notification("initialized", json!({}));
    (client, config_dir)
}

fn open(client: &mut LspClient, text: &str) {
    client.send_notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": URI, "languageId": "yaml", "version": 1, "text": text
        }}),
    );
}

fn close(client: &mut LspClient) {
    client.send_notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": URI } }),
    );
}

/// `text` with the first edits that `method` answers, asked until there are
/// some: the server is still starting when the first request arrives.
fn edited(client: &mut LspClient, method: &str, more: &Value, text: &str) -> String {
    for _ in 0..300 {
        let edits = request(client, method, more);
        if !edits.is_empty() {
            return apply(text, &edits);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{method} never answered an edit");
}

fn request(client: &mut LspClient, method: &str, more: &Value) -> Vec<Value> {
    let mut params = json!({
        "textDocument": { "uri": URI },
        "options": { "tabSize": 4, "insertSpaces": true },
    });
    for (key, value) in more.as_object().expect("an object") {
        params[key] = value.clone();
    }
    let response = client.send_request(method, params);
    assert!(response.get("error").is_none(), "{method}: {response}");
    response["result"].as_array().cloned().unwrap_or_default()
}

/// The texts here are ASCII, so columns are bytes.
fn apply(text: &str, edits: &[Value]) -> String {
    let at = |position: &Value| {
        let line = position["line"].as_u64().expect("a line") as usize;
        let character = position["character"].as_u64().expect("a column") as usize;
        text.split_inclusive('\n')
            .take(line)
            .map(str::len)
            .sum::<usize>()
            + character
    };
    let mut edits: Vec<_> = edits
        .iter()
        .map(|edit| {
            let range = &edit["range"];
            let new_text = edit["newText"].as_str().expect("a new text");
            (at(&range["start"]), at(&range["end"]), new_text)
        })
        .collect();
    edits.sort_by_key(|&(start, end, _)| std::cmp::Reverse((start, end)));
    let mut text = text.to_string();
    for (start, end, new_text) in edits {
        text.replace_range(start..end, new_text);
    }
    text
}

#[rstest]
#[case::one_edit("reindent", "preferred")]
#[case::one_edit_in_the_pipeline("reindent", "concatenated")]
#[case::an_edit_by_line("reindent-by-line", "preferred")]
#[case::an_edit_by_line_in_the_pipeline("reindent-by-line", "concatenated")]
fn e2e_a_formatted_yaml_block_keeps_its_indentation(#[case] mode: &str, #[case] strategy: &str) {
    let (mut client, _config_dir) = start(mode, strategy, "bash");
    open(&mut client, WORKFLOW);
    let after = edited(&mut client, "textDocument/formatting", &json!({}), WORKFLOW);
    assert_eq!(after, WORKFLOW_FORMATTED);

    // Again, with a line that shows that there was an answer.
    close(&mut client);
    let again = after.replace("echo hi", "echo  hi");
    open(&mut client, &again);
    assert_eq!(
        edited(&mut client, "textDocument/formatting", &json!({}), &again),
        after,
        "a second run changes nothing else"
    );
    shutdown_client(&mut client);
}

/// Four columns are both the block's indentation and one level of the
/// formatter's: only the block's grammar tells that `echo` was indented and
/// that the string's line was left alone.
#[rstest]
#[case::preferred("reindent", "preferred")]
#[case::by_line("reindent-by-line", "preferred")]
#[case::pipeline("reindent", "concatenated")]
fn e2e_a_line_of_a_string_stays_where_it_is(#[case] mode: &str, #[case] strategy: &str) {
    let (mut client, _config_dir) = start(mode, strategy, "lua");
    open(&mut client, STRING);
    assert_eq!(
        edited(&mut client, "textDocument/formatting", &json!({}), STRING),
        STRING_FORMATTED
    );
    shutdown_client(&mut client);
}

/// The later lines of what the formatter ignores come back with the block's
/// indentation, which must not be put ahead of them once more on every run.
#[rstest]
#[case::preferred("reindent", "preferred")]
#[case::by_line("reindent-by-line", "preferred")]
#[case::pipeline("reindent", "concatenated")]
fn e2e_code_the_formatter_ignores_stays_where_it_is(#[case] mode: &str, #[case] strategy: &str) {
    let text = "a: |\n    x  = 1\n    -- ignore\n    m  = {\n      1,  0,\n    }\n    y  = 2\n";
    let formatted = text.replace("x  =", "x =").replace("y  =", "y =");
    let (mut client, _config_dir) = start(mode, strategy, "lua");
    open(&mut client, text);
    assert_eq!(
        edited(&mut client, "textDocument/formatting", &json!({}), text),
        formatted
    );

    // Again, with a line that shows that there was an answer.
    close(&mut client);
    let again = formatted.replace("y =", "y  =");
    open(&mut client, &again);
    assert_eq!(
        edited(&mut client, "textDocument/formatting", &json!({}), &again),
        formatted,
        "a second run changes nothing else"
    );
    shutdown_client(&mut client);
}

/// The answer writes `y()` as it stands, or leaves it out: it is the grammar
/// again that tells it from the string's line.
#[rstest]
#[case::range("textDocument/rangeFormatting", json!({ "range": {
    "start": { "line": 1, "character": 0 },
    "end": { "line": 6, "character": 10 }
}}), "        y()")]
// All it writes on that line is what was there, and it was not asked about it.
#[case::on_type("textDocument/onTypeFormatting", json!({
    "position": { "line": 5, "character": 6 }, "ch": "i"
}), "    y()")]
fn e2e_the_grammar_is_asked_about_a_part_as_well(
    #[case] method: &str,
    #[case] more: Value,
    #[case] call: &str,
) {
    let (mut client, _config_dir) = start("reindent-by-line", "preferred", "lua");
    open(&mut client, STRING);
    assert_eq!(
        edited(&mut client, method, &more, STRING),
        STRING_FORMATTED.replace("        y()", call)
    );
    shutdown_client(&mut client);
}

#[test]
fn e2e_range_formatting_keeps_the_indentation_of_the_block() {
    let (mut client, _config_dir) = start("reindent-by-line", "preferred", "bash");
    open(&mut client, WORKFLOW);
    let range = json!({ "range": {
        "start": { "line": 5, "character": 0 },
        "end": { "line": 6, "character": 19 }
    }});
    assert_eq!(
        edited(
            &mut client,
            "textDocument/rangeFormatting",
            &range,
            WORKFLOW
        ),
        WORKFLOW.replace("          echo hi", "              echo hi")
    );
    shutdown_client(&mut client);
}

#[test]
fn e2e_on_type_formatting_keeps_the_indentation_of_the_block() {
    let (mut client, _config_dir) = start("reindent-by-line", "preferred", "bash");
    open(&mut client, WORKFLOW);
    let typed = json!({ "position": { "line": 8, "character": 12 }, "ch": "i" });
    assert_eq!(
        edited(
            &mut client,
            "textDocument/onTypeFormatting",
            &typed,
            WORKFLOW
        ),
        WORKFLOW_FORMATTED
    );
    shutdown_client(&mut client);
}
