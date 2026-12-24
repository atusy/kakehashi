//! End-to-end tests for semantic tokens of code interpolated into strings.
//!
//! Such code, including its punctuation and spaces, must not be covered by the
//! token of the string around it.
//!
//! Run with: `cargo test --features e2e --test e2e e2e_semantic_interpolation::`

use crate::helpers::lsp_client::LspClient;
use serde_json::{Value, json};
use tempfile::NamedTempFile;

fn init_client(initialization_options: Value) -> LspClient {
    let mut client = LspClient::new();
    client.send_request(
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": null,
            "capabilities": {
                "textDocument": {
                    "semanticTokens": {
                        "requests": { "full": true },
                        "tokenTypes": [],
                        "tokenModifiers": [],
                        "formats": ["relative"]
                    }
                }
            },
            "initializationOptions": initialization_options
        }),
    );
    client.send_notification("initialized", json!({}));
    client
}

/// A client that highlights a language with a query of the test. Keep the returned
/// query file while the client is in use.
fn init_client_with_query(language: &str, query: &str) -> (LspClient, NamedTempFile) {
    let file = tempfile::Builder::new()
        .suffix(".scm")
        .tempfile()
        .expect("create query file");
    std::fs::write(file.path(), query).expect("write query file");
    let client = init_client(json!({
        "languages": {
            language: {
                "queries": [{ "path": file.path(), "kind": "highlights" }]
            }
        }
    }));
    (client, file)
}

/// The parts of a one-line ASCII document covered by `string` tokens.
fn string_parts(client: &mut LspClient, language: &str, text: &str) -> Vec<String> {
    const STRING: u64 = 2;

    let uri = format!("file:///interpolation/{language}");
    client.send_notification(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": uri,
                "languageId": language,
                "version": 1,
                "text": text
            }
        }),
    );
    let response = client.send_request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": uri } }),
    );
    let data: Vec<u64> = response["result"]["data"]
        .as_array()
        .unwrap_or_else(|| panic!("no tokens in {response}"))
        .iter()
        .map(|value| value.as_u64().expect("token data are integers"))
        .collect();

    let mut start = 0;
    let mut parts = Vec::new();
    for &[_, delta_start, length, token_type, _] in data.as_chunks::<5>().0 {
        start += delta_start as usize;
        if token_type == STRING {
            parts.push(text[start..start + length as usize].to_owned());
        }
    }
    parts
}

#[test]
fn python_f_string_interpolation_is_not_string() {
    let mut client = init_client(json!({}));

    assert_eq!(
        string_parts(
            &mut client,
            "python",
            r#"f"hello { a[0], b.c } and {d:>{w}}!""#
        ),
        [r#"f"hello "#, " and ", r#"!""#],
    );
}

#[test]
fn javascript_template_substitution_is_not_string() {
    let mut client = init_client(json!({}));

    assert_eq!(
        string_parts(
            &mut client,
            "javascript",
            "`a ${ f(b, c.d) } z ${ `n ${ x } m` }`"
        ),
        ["`a ", " z ", "`n ", " m`", "`"],
    );
}

/// The first `(` is not a delimiter but text, like the first `$` in CMake's
/// `"$${name}"`. CMake's parser is not installed for the tests.
#[test]
fn literal_delimiter_before_an_interpolation_is_string() {
    let (mut client, _query) =
        init_client_with_query("javascript", r#"(array) @string "(" @punctuation.special"#);

    assert_eq!(
        string_parts(&mut client, "javascript", "[((a) => b)]"),
        ["[(", " => b)]"],
    );
}

/// Queries written for `@none` get the same result, whether an interpolation
/// is located by `@none`, by its delimiters, or by both.
#[test]
fn query_with_none_keeps_punching_and_gets_delimited_interpolations() {
    let (mut client, _query) = init_client_with_query(
        "python",
        r#"
        (string) @string
        (interpolation expression: (identifier)) @none
        (interpolation expression: (integer)) @none
        (interpolation
          "{" @punctuation.special
          expression: [(identifier) (attribute)]
          "}" @punctuation.special)
        "#,
    );

    assert_eq!(
        string_parts(
            &mut client,
            "python",
            r#"f"none { 1 } both { a } delimiters { b.c }!""#
        ),
        [r#"f"none "#, " both ", " delimiters ", r#"!""#],
    );
}
