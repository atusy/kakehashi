//! What the handlers answer between a settings reload and its reparse.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tower_lsp_server::LspService;
use tower_lsp_server::ls_types::{
    DocumentFormattingParams, DocumentRangeFormattingParams, FormattingOptions, Position, Range,
    SelectionRangeParams, SemanticTokensDeltaParams, SemanticTokensFullDeltaResult,
    SemanticTokensParams, SemanticTokensRangeParams, SemanticTokensResult, TextDocumentIdentifier,
};
use url::Url;

use crate::document::LanguageCheck;
use crate::document::snapshot::ParseSnapshot;
use crate::lsp::lsp_impl::Kakehashi;

const TEXT: &str = "fn main() { let x = 1; }";

/// A parsed document that a settings reload just invalidated.
fn reloading_server(uri: &Url) -> LspService<Kakehashi> {
    let (service, _socket) = LspService::new(Kakehashi::new);
    let server = service.inner();
    server
        .language
        .language_registry_for_parallel()
        .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
    server.documents.insert(
        uri.clone(),
        TEXT.to_string(),
        Some("rust".to_string()),
        Some(rust_tree()),
    );
    server.documents.invalidate_all_parses();
    service
}

fn rust_tree() -> tree_sitter::Tree {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .unwrap();
    parser.parse(TEXT, None).unwrap()
}

fn land_reparse(server: &Kakehashi, uri: &Url) {
    let view = server.documents.latest_snapshot(uri).unwrap();
    let installed = server.documents.install_parse(
        uri,
        LanguageCheck::Record,
        Arc::new(ParseSnapshot {
            text: Arc::from(TEXT),
            tree: Some(rust_tree()),
            language: Some("rust".to_string()),
            parsed_version: view.content_version,
            incarnation: view.slot.current_incarnation,
            injection_regions: None,
            regions: None,
            layer_trees: Arc::new(std::sync::OnceLock::new()),
        }),
    );
    assert!(installed.published, "the reparse must land");
}

fn document(uri: &Url) -> TextDocumentIdentifier {
    TextDocumentIdentifier {
        uri: crate::lsp::lsp_impl::url_to_uri(uri).unwrap(),
    }
}

fn params(uri: &Url) -> SelectionRangeParams {
    SelectionRangeParams {
        text_document: document(uri),
        positions: vec![Position::new(0, 16)],
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    }
}

#[rstest::rstest]
#[case::one_reload(false)]
#[case::another_reload_while_waiting(true)]
#[tokio::test(start_paused = true)]
async fn selection_range_waits_for_the_reparse_after_a_reload(#[case] reload_again: bool) {
    let uri = Url::parse("file:///selection_reload.rs").unwrap();
    let service = reloading_server(&uri);
    let server = service.inner();

    let reparse = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if reload_again {
            server.documents.invalidate_all_parses();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        land_reparse(server, &uri);
    };
    let (result, ()) = tokio::join!(server.selection_range_impl(params(&uri)), reparse);

    let ranges = result.unwrap().expect("the reparse answers the request");
    assert!(ranges[0].parent.is_some());
}

#[tokio::test(start_paused = true)]
async fn selection_range_reports_a_reparse_slower_than_the_wait() {
    let uri = Url::parse("file:///selection_slow_reload.rs").unwrap();
    let service = reloading_server(&uri);

    let result = service.inner().selection_range_impl(params(&uri)).await;

    assert_eq!(result, Err(crate::error::content_modified_error()));
}

#[rstest::rstest]
#[case::whole_document(false)]
#[case::range(true)]
#[tokio::test(start_paused = true)]
async fn formatting_waits_for_the_reparse_after_a_reload(#[case] range: bool) {
    let uri = Url::parse("file:///format_reload.rs").unwrap();
    let service = reloading_server(&uri);
    let server = service.inner();
    let landed = AtomicBool::new(false);
    let options = FormattingOptions {
        tab_size: 4,
        insert_spaces: true,
        ..Default::default()
    };

    let request = async {
        let result = if range {
            server
                .range_formatting_impl(DocumentRangeFormattingParams {
                    text_document: document(&uri),
                    range: Range::new(Position::new(0, 0), Position::new(0, 12)),
                    options,
                    work_done_progress_params: Default::default(),
                })
                .await
        } else {
            server
                .formatting_impl(DocumentFormattingParams {
                    text_document: document(&uri),
                    options,
                    work_done_progress_params: Default::default(),
                })
                .await
        };
        (result, landed.load(Ordering::SeqCst))
    };
    let reparse = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        land_reparse(server, &uri);
        landed.store(true, Ordering::SeqCst);
    };
    let ((result, answered_after_reparse), ()) = tokio::join!(request, reparse);

    assert!(result.is_ok(), "{result:?}");
    assert!(answered_after_reparse);
}

/// The reload raises the token generation once more after it has invalidated
/// the documents, while the request already waits for the reparse.
#[rstest::rstest]
#[case::full(false)]
#[case::delta(true)]
#[tokio::test(start_paused = true)]
async fn semantic_tokens_requested_during_the_reload_are_answered(#[case] delta: bool) {
    let uri = Url::parse("file:///tokens_reload.rs").unwrap();
    let service = reloading_server(&uri);
    let server = service.inner();
    let query =
        tree_sitter::Query::new(&tree_sitter_rust::LANGUAGE.into(), "\"fn\" @keyword").unwrap();
    server
        .language
        .query_store()
        .insert_highlight_query("rust".to_string(), Arc::new(query));

    let request = async {
        if delta {
            // No baseline is stored under this id, so all tokens come back.
            let result = server
                .semantic_tokens_full_delta_impl(SemanticTokensDeltaParams {
                    text_document: document(&uri),
                    previous_result_id: "unknown".to_string(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .await;
            match result.unwrap() {
                Some(SemanticTokensFullDeltaResult::Tokens(tokens)) => Some(tokens),
                _ => None,
            }
        } else {
            let result = server
                .semantic_tokens_full_impl(SemanticTokensParams {
                    text_document: document(&uri),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .await;
            match result.unwrap() {
                Some(SemanticTokensResult::Tokens(tokens)) => Some(tokens),
                _ => None,
            }
        }
    };
    let reload = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        server.cache.bump_semantic_token_generation();
        land_reparse(server, &uri);
    };
    let (tokens, ()) = tokio::join!(request, reload);

    let tokens = tokens.expect("the request should be answered with tokens");
    assert_eq!(tokens.data.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn semantic_tokens_range_registers_interest_when_a_reload_rejects_it() {
    let uri = Url::parse("file:///range_tokens_reload.rs").unwrap();
    let service = reloading_server(&uri);
    let server = service.inner();

    let result = server
        .semantic_tokens_range_impl(SemanticTokensRangeParams {
            text_document: document(&uri),
            range: Range::new(Position::new(0, 0), Position::new(0, 12)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await;

    assert_eq!(result, Err(crate::error::content_modified_error()));
    assert_eq!(server.cache.served_semantic_version(&uri), Some(0));
}
