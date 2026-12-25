//! E2E: a region keeps its virtual document while it is edited, and one that
//! kakehashi mints anew leaves no virtual document behind.
//!
//! A server that has to open a document anew loses its diagnostics until it has
//! analyzed the text again. An unchanged virtual URI does not show that it kept
//! the document, which can be closed and opened again under the same one, so the
//! server also counts what it is asked to open.
//!
//! When an edit replaces a region as a whole, or splits it, the region is minted
//! under a new id and opened under a new virtual URI; the document opened under
//! the old id must be closed. A server that reads every open document together
//! (gopls) otherwise sees the same code twice and reports each declaration as a
//! redeclaration.
//!
//! Uses the `mock-lsp-formatter` binary in `open-documents` mode: its hover
//! names the asked document's text, every URI the process holds open and the
//! number of documents it was asked to open.
//!
//! Run with: `cargo test --features e2e --test e2e e2e_reminted_region_close::`

use std::time::{Duration, Instant};

use crate::helpers::lsp_client::LspClient;
use serde_json::{Value, json};

/// Path to the mock downstream server binary (built by Cargo for E2E runs).
fn mock_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mock-lsp-formatter")
}

fn init_client() -> (LspClient, tempfile::TempDir) {
    let config_dir = tempfile::TempDir::new().expect("temp dir");
    let config_path = config_dir.path().join("reminted_region_close.toml");
    std::fs::write(&config_path, "").expect("write config");

    let mut client = LspClient::builder()
        .arg("--config-file")
        .arg(config_path.to_str().expect("utf8 path"))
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
                    "mock-open": { "cmd": [mock_bin(), "open-documents"], "languages": ["lua", "python"] }
                }
            }
        }),
    );
    client.send_notification("initialized", json!({}));
    (client, config_dir)
}

/// What the downstream server holds, as its hover at `position` reports it:
/// the text of the document the position maps into, every open URI and the number
/// of documents opened so far.
fn downstream_state(
    client: &mut LspClient,
    uri: &str,
    position: (u32, u32),
) -> Option<(String, Vec<String>, u64)> {
    let response = client.send_request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": uri },
            "position": { "line": position.0, "character": position.1 },
        }),
    );
    assert!(
        response.get("error").is_none(),
        "hover must not error: {response:?}"
    );
    let contents = response.pointer("/result/contents")?.as_str()?;
    let state: Value = serde_json::from_str(contents).ok()?;
    let text = state.get("text")?.as_str()?.to_string();
    let open = state
        .get("open")?
        .as_array()?
        .iter()
        .filter_map(|uri| uri.as_str().map(str::to_string))
        .collect();
    Some((text, open, state.get("opens")?.as_u64()?))
}

/// Wait until the server holds the region as `text` in its only open document,
/// and return the URI of that document with the number of documents opened so far.
fn expect_single_document(
    client: &mut LspClient,
    uri: &str,
    position: (u32, u32),
    text: &str,
) -> (String, u64) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last = None;
    while Instant::now() < deadline {
        last = downstream_state(client, uri, position);
        if let Some((held, open, opens)) = &last
            && held == text
            && let [only] = open.as_slice()
        {
            return (only.clone(), *opens);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the server must hold {text:?} in its only open document, last saw {last:?}");
}

/// Wait until the server holds the region as another text than `text`, and return
/// it. An edit sent before that could cancel out the last one unseen.
fn expect_other_text(
    client: &mut LspClient,
    uri: &str,
    position: (u32, u32),
    text: &str,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some((held, ..)) = downstream_state(client, uri, position)
            && held != text
        {
            return held;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the server must get another text than {text:?}");
}

fn shutdown(client: &mut LspClient) {
    client.send_request("shutdown", json!(null));
    client.send_notification("exit", json!(null));
}

/// The text of the host, the line of the block's first content and the text of
/// the block.
type Host = (&'static str, u32, &'static str);

/// The start and end of a range, both as line and character, and its new text.
type Edit = ((u32, u32), (u32, u32), &'static str);

/// The virtual URI of the only block, with the number of documents opened so far,
/// before and after `edits`, sent one by one.
fn documents_around(
    before: Host,
    edits: &[Edit],
    after: (u32, &str),
) -> ((String, u64), (String, u64)) {
    let (mut client, _config_dir) = init_client();
    let uri = "file:///test_region_keeps_document.md";
    let (host_text, line, block_text) = before;
    client.send_notification(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": uri,
                "languageId": "markdown",
                "version": 1,
                "text": host_text
            }
        }),
    );
    let document_before = expect_single_document(&mut client, uri, (line, 4), block_text);
    let mut held = block_text.to_string();
    for (index, (start, end, text)) in edits.iter().enumerate() {
        client.send_notification(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": index + 2 },
                "contentChanges": [{
                    "range": {
                        "start": { "line": start.0, "character": start.1 },
                        "end": { "line": end.0, "character": end.1 }
                    },
                    "text": text
                }]
            }),
        );
        held = expect_other_text(&mut client, uri, (line, 4), &held);
    }
    let (line, block_text) = after;
    let document_after = expect_single_document(&mut client, uri, (line, 4), block_text);
    shutdown(&mut client);
    (document_before, document_after)
}

const FENCE: Host = (
    "# Title\n\n```lua\nlocal x = 1\nprint(x)\n```\n",
    3,
    "local x = 1\nprint(x)\n",
);
const OPEN_FENCE: Host = (
    "```lua\nlocal x = 1\n``\n\nsome text\n",
    1,
    "local x = 1\n``\n\nsome text\n",
);
const LIST_FENCE: (&str, u32, &str) = (
    "- item\n\n  ```lua\n  local x = 1\n  print(x)\n  ```\n",
    3,
    "local x = 1\nprint(x)\n",
);

#[rstest::rstest]
#[case::line_above_the_closing_fence(FENCE, &[((5, 0), (5, 0), "print(2)\n")], (3, "local x = 1\nprint(x)\nprint(2)\n"))]
#[case::text_at_the_start(FENCE, &[((3, 0), (3, 0), "-- ")], (3, "-- local x = 1\nprint(x)\n"))]
#[case::text_at_the_start_and_undo(FENCE, &[((3, 0), (3, 0), "-- "), ((3, 0), (3, 3), "")], (3, "local x = 1\nprint(x)\n"))]
#[case::first_character_deleted(FENCE, &[((3, 0), (3, 1), "")], (3, "ocal x = 1\nprint(x)\n"))]
#[case::first_word_replaced(FENCE, &[((3, 0), (3, 5), "global")], (3, "global x = 1\nprint(x)\n"))]
#[case::first_line_deleted(FENCE, &[((3, 0), (4, 0), "")], (3, "print(x)\n"))]
// Neovim's `O`: the replaced line break is that of the fence.
#[case::line_above_the_first(FENCE, &[((2, 6), (3, 0), "\n\n")], (4, "\nlocal x = 1\nprint(x)\n"))]
#[case::line_break_after_the_opener(FENCE, &[((2, 6), (2, 6), "\n")], (4, "\nlocal x = 1\nprint(x)\n"))]
#[case::first_line_deleted_in_a_list(LIST_FENCE, &[((3, 0), (4, 0), "")], (3, "print(x)\n"))]
fn e2e_an_edited_block_keeps_its_virtual_document(
    #[case] before: Host,
    #[case] edits: &[Edit],
    #[case] after: (u32, &str),
) {
    let (document_before, document_after) = documents_around(before, edits, after);
    assert_eq!(document_before.1, 1);
    assert_eq!(document_after, document_before);
}

/// The block cannot be told from one that was split, whose diagnostics can be
/// about the part that is gone.
#[rstest::rstest]
#[case::fence_closed(OPEN_FENCE, &[((2, 2), (2, 2), "`")], (1, "local x = 1\n"))]
#[case::text_and_fence_pasted_at_the_start(FENCE, &[((3, 0), (3, 0), "return 5\n```\n")], (3, "return 5\n"))]
#[case::fence_typed_in_the_middle(FENCE, &[((4, 0), (4, 0), "``"), ((4, 2), (4, 2), "`\n")], (3, "local x = 1\n"))]
fn e2e_a_block_that_loses_text_at_its_end_gets_a_new_virtual_document(
    #[case] before: Host,
    #[case] edits: &[Edit],
    #[case] after: (u32, &str),
) {
    let ((uri_before, _), (uri_after, _)) = documents_around(before, edits, after);
    assert_ne!(uri_after, uri_before);
}

/// One block split in two: neither part may take over its document, whose
/// diagnostics would then be shown on text the server reported nothing about.
#[rstest::rstest]
#[case::of_one_language("lua")]
#[case::of_two_languages("python")]
fn e2e_blocks_split_from_one_get_new_virtual_documents(#[case] language: &str) {
    let (mut client, _config_dir) = init_client();
    let uri = "file:///test_region_split.md";
    let (host_text, line, block_text) = FENCE;
    client.send_notification(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": uri,
                "languageId": "markdown",
                "version": 1,
                "text": host_text
            }
        }),
    );
    let (before, _) = expect_single_document(&mut client, uri, (line, 4), block_text);

    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{
                "range": {
                    "start": { "line": line, "character": 0 },
                    "end": { "line": line, "character": 0 }
                },
                "text": format!("return 5\n```\n\n```{language}\n")
            }]
        }),
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let state = downstream_state(&mut client, uri, (line, 4));
        if let Some((held, open, _)) = &state
            && held == "return 5\n"
            && open.len() == 2
            && !open.contains(&before)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{before} must be closed; last {state:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    shutdown(&mut client);
}

/// The new text has nothing of the old one, so the server gets it as another
/// document.
#[rstest::rstest]
#[case::with_the_last_line_break(&[((3, 0), (5, 0), "return 5\n")])]
// Selected up to the end of the last line.
#[case::without_the_last_line_break(&[((3, 0), (4, 8), "return 5")])]
fn e2e_a_block_replaced_as_a_whole_gets_a_new_virtual_document(#[case] edits: &[Edit]) {
    let ((uri_before, _), (uri_after, _)) = documents_around(FENCE, edits, (3, "return 5\n"));
    assert_ne!(uri_after, uri_before);
}

/// A whole-document replacement that moves the fence into a list item. Its
/// edits come from a comparison of the texts, which knows nothing of the tree.
#[test]
fn e2e_whole_document_replacement_leaves_one_virtual_document() {
    let (mut client, _config_dir) = init_client();
    let uri = "file:///test_reminted_region_replace.md";
    client.send_notification(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": uri,
                "languageId": "markdown",
                "version": 1,
                "text": "# Title\n\n```lua\n      local x = 1\n```\n\nafter\n"
            }
        }),
    );
    expect_single_document(&mut client, uri, (3, 12), "      local x = 1\n");

    client.send_notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{
                "text": "# Title\n\n- item\n\n  ```lua\n  local x = 1\n  ```\n\nafter\n"
            }]
        }),
    );

    expect_single_document(&mut client, uri, (5, 8), "local x = 1\n");
    shutdown(&mut client);
}
