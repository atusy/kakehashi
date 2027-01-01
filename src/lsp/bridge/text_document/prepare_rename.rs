//! PrepareRename request handling for bridge connections.
//!
//! This module provides prepareRename request functionality for downstream language servers,
//! handling the coordinate transformation between host and virtual documents.
//!
//! # Single-Writer Loop (ls-bridge-message-ordering)
//!
//! This handler uses `send_request()` to queue requests via the channel-based
//! writer task, ensuring FIFO ordering with other messages.

use std::io;

use crate::config::settings::BridgeServerConfig;
use crate::lsp::bridge::RequestText;
use tower_lsp_server::ls_types::{Position, PrepareRenameResponse, TextDocumentPositionParams};
use url::Url;

use super::super::pool::{LanguageServerPool, UpstreamId};
use super::super::protocol::{
    JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri, build_position_based_request,
    host_position_within_region_bounds, response_has_jsonrpc_error,
};
use super::super::protocol::{range_safe_in_region, translate_virtual_range_to_host};

impl LanguageServerPool {
    /// Send a prepareRename request and wait for the response.
    ///
    /// Delegates to [`execute_bridge_request_with_handle`](Self::execute_bridge_request_with_handle) for the
    /// full lifecycle, providing prepareRename-specific request building and response
    /// transformation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_prepare_rename_request(
        &self,
        server_name: &str,
        server_config: &BridgeServerConfig,
        host_uri: &Url,
        host_position: Position,
        region_end: Position,
        injection_language: &str,
        region_id: &str,
        offset: RegionOffset,
        virtual_content: &RequestText,
        upstream_request_id: Option<UpstreamId>,
    ) -> io::Result<Option<PrepareRenameResponse>> {
        let handle = self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                host_uri,
                injection_language,
                region_id,
            )
            .await?;
        if !handle.has_capability("textDocument/prepareRename") {
            // Returning None would cause clients to treat the symbol as "not renameable",
            // silently disabling rename for servers that only advertise textDocument/rename.
            if handle.has_capability("textDocument/rename") {
                // The shortcut must respect the same bounds the dispatch path
                // enforces: a caret outside the region's content is not
                // renameable-at-position, and a phantom DefaultBehavior would
                // win preferred aggregation over real lower-priority results.
                if !host_position_within_region_bounds(host_position, &offset, region_end) {
                    return Ok(None);
                }
                return Ok(Some(PrepareRenameResponse::DefaultBehavior {
                    default_behavior: true,
                }));
            }
            return Ok(None);
        }
        self.execute_position_bridge_request_with_handle(
            handle,
            host_uri,
            injection_language,
            region_id,
            &offset,
            virtual_content,
            upstream_request_id,
            host_position,
            region_end,
            "textDocument/prepareRename",
            |virtual_uri, request_id| {
                build_prepare_rename_request(virtual_uri, host_position, &offset, request_id)
            },
            |response, ctx| {
                transform_prepare_rename_response_to_host(
                    response,
                    host_position,
                    ctx.offset,
                    region_end,
                )
            },
        )
        .await?
    }
}

/// Build a JSON-RPC prepareRename request for a downstream language server.
///
/// PrepareRename is a simple position-based request with no additional parameters
/// beyond the text document position.
fn build_prepare_rename_request(
    virtual_uri: &VirtualDocumentUri,
    host_position: Position,
    offset: &RegionOffset,
    request_id: RequestId,
) -> JsonRpcRequest<TextDocumentPositionParams> {
    build_position_based_request(
        virtual_uri,
        host_position,
        offset,
        request_id,
        "textDocument/prepareRename",
    )
}

/// Parse a JSON-RPC prepareRename response and transform coordinates to host document space.
///
/// The response can be one of three variants per LSP spec:
/// 1. `Range` - just the range of the symbol
/// 2. `{ range, placeholder }` - range plus suggested name
/// 3. `{ defaultBehavior: true }` - use client default behavior
///
/// For variants 1 and 2, the range must be translated from virtual to host coordinates,
/// and the result is `None` unless the translated range is safe to replace
/// ([`range_safe_in_region`]). The range tells the editor what the rename
/// replaces, in either form: one taking host text with it misstates that,
/// and without a placeholder the editor offers its text, host text and all,
/// as the name to rename.
/// Variant 3 has no coordinates to transform.
fn transform_prepare_rename_response_to_host(
    mut response: serde_json::Value,
    host_position: Position,
    offset: &RegionOffset,
    region_end: Position,
) -> io::Result<Option<PrepareRenameResponse>> {
    if response_has_jsonrpc_error(&response, "textDocument/prepareRename") {
        return Ok(None);
    }
    let Some(result) = response.get_mut("result").map(serde_json::Value::take) else {
        return Err(io::Error::other(
            "textDocument/prepareRename response carries neither result nor error (protocol violation)",
        ));
    };
    if result.is_null() {
        return Ok(None);
    }

    let mut prepare_rename: PrepareRenameResponse = match serde_json::from_value(result) {
        Ok(response) => response,
        Err(err) => {
            return Err(io::Error::other(format!(
                "malformed textDocument/prepareRename result from downstream server: {err}"
            )));
        }
    };

    // Transform range coordinates for variants that contain a Range
    match &mut prepare_rename {
        PrepareRenameResponse::Range(range)
        | PrepareRenameResponse::RangeWithPlaceholder { range, .. } => {
            translate_virtual_range_to_host(range, offset);
            if !range_safe_in_region(range, offset, region_end) {
                return Ok(None);
            }
            // One word to the server, but not in the host: its rename would be
            // refused. Or it is the word on the other side.
            if offset.takes_in_left_out_text(*range)
                || !offset.answers_for(host_position, &[*range])
            {
                return Ok(None);
            }
        }
        PrepareRenameResponse::DefaultBehavior { .. } => {
            // No coordinates to transform
        }
    }

    Ok(Some(prepare_rename))
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;
    use crate::language::injection::marked_region::marked_region;
    use serde_json::json;

    // ==========================================================================
    // Request builder tests
    // ==========================================================================

    #[test]
    fn prepare_rename_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_prepare_rename_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn prepare_rename_request_translates_position() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_prepare_rename_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_position_request(&request, "textDocument/prepareRename", 2);
    }

    // ==========================================================================
    // Response transformation tests
    // ==========================================================================

    #[test]
    fn prepare_rename_response_range_transforms_to_host() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "start": { "line": 2, "character": 6 },
                "end": { "line": 2, "character": 11 }
            }
        });

        let result = transform_prepare_rename_response_to_host(
            response,
            test_position(),
            &RegionOffset::new(10, 0),
            TEST_REGION_END,
        );

        let result = result
            .expect("Should not fail")
            .expect("Should parse Range variant");
        match result {
            PrepareRenameResponse::Range(range) => {
                assert_eq!(range.start.line, 12); // 2 + 10
                assert_eq!(range.end.line, 12);
                assert_eq!(range.start.character, 6);
                assert_eq!(range.end.character, 11);
            }
            _ => panic!("Expected Range variant"),
        }
    }

    #[test]
    fn prepare_rename_response_range_with_placeholder_transforms_to_host() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "range": {
                    "start": { "line": 0, "character": 6 },
                    "end": { "line": 0, "character": 7 }
                },
                "placeholder": "x"
            }
        });

        let result = transform_prepare_rename_response_to_host(
            response,
            test_position(),
            &RegionOffset::new(5, 0),
            TEST_REGION_END,
        );

        let result = result
            .expect("Should not fail")
            .expect("Should parse RangeWithPlaceholder variant");
        match result {
            PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
                assert_eq!(range.start.line, 5); // 0 + 5
                assert_eq!(range.end.line, 5);
                assert_eq!(range.start.character, 6);
                assert_eq!(range.end.character, 7);
                assert_eq!(placeholder, "x");
            }
            _ => panic!("Expected RangeWithPlaceholder variant"),
        }
    }

    #[test]
    fn prepare_rename_response_default_behavior_passes_through() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "defaultBehavior": true
            }
        });

        let result = transform_prepare_rename_response_to_host(
            response,
            test_position(),
            &RegionOffset::new(5, 0),
            TEST_REGION_END,
        );

        let result = result
            .expect("Should not fail")
            .expect("Should parse DefaultBehavior variant");
        match result {
            PrepareRenameResponse::DefaultBehavior { default_behavior } => {
                assert!(default_behavior);
            }
            _ => panic!("Expected DefaultBehavior variant"),
        }
    }

    #[test]
    fn prepare_rename_response_returns_none_for_null_result() {
        let response = json!({"jsonrpc": "2.0", "id": 42, "result": null});
        let result = transform_prepare_rename_response_to_host(
            response,
            test_position(),
            &RegionOffset::new(5, 0),
            TEST_REGION_END,
        );
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn prepare_rename_response_returns_none_for_jsonrpc_error() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "error": {
                "code": -32000,
                "message": "not renameable"
            }
        });

        let result = transform_prepare_rename_response_to_host(
            response,
            test_position(),
            &RegionOffset::new(5, 0),
            TEST_REGION_END,
        );

        assert!(result.unwrap().is_none());
    }

    #[test]
    fn prepare_rename_response_errors_on_missing_result_success() {
        let response = json!({"jsonrpc": "2.0", "id": 42});
        let result = transform_prepare_rename_response_to_host(
            response,
            test_position(),
            &RegionOffset::new(5, 0),
            TEST_REGION_END,
        );
        assert!(result.is_err());
    }

    #[test]
    fn prepare_rename_response_errors_on_malformed_success_result() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "range": {
                    "start": { "line": 0, "character": 6 }
                },
                "placeholder": "x"
            }
        });

        let result = transform_prepare_rename_response_to_host(
            response,
            test_position(),
            &RegionOffset::new(5, 0),
            TEST_REGION_END,
        );

        assert!(result.is_err());
    }

    #[test]
    fn prepare_rename_response_range_saturates_on_overflow() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "start": { "line": u32::MAX, "character": 0 },
                "end": { "line": u32::MAX, "character": 5 }
            }
        });

        let result = transform_prepare_rename_response_to_host(
            response,
            test_position(),
            &RegionOffset::new(10, 0),
            TEST_REGION_END,
        );

        let result = result
            .expect("Should not fail")
            .expect("Should parse Range variant");
        match result {
            PrepareRenameResponse::Range(range) => {
                assert_eq!(range.start.line, u32::MAX, "Should saturate, not panic");
                assert_eq!(range.end.line, u32::MAX, "Should saturate, not panic");
            }
            _ => panic!("Expected Range variant"),
        }
    }

    #[test]
    fn prepare_rename_rejects_prefixes_in_either_range_form() {
        let offset = RegionOffset::with_per_line_offsets(5, vec![2, 2, 0]);
        let range =
            serde_json::json!({"start": {"line":0,"character":0}, "end": {"line":2,"character":1}});
        for result in [
            range.clone(),
            serde_json::json!({"range":range,"placeholder":"foo"}),
        ] {
            let response = serde_json::json!({"jsonrpc":"2.0","id":1,"result":result});
            assert!(
                transform_prepare_rename_response_to_host(
                    response,
                    test_position(),
                    &offset,
                    TEST_REGION_END
                )
                .unwrap()
                .is_none()
            );
        }
    }

    #[test]
    fn prepare_rename_rejects_a_range_leaving_the_region() {
        // Plain fenced block on host lines 6-7, closing fence on line 8.
        let offset = RegionOffset::new(6, 0);
        let response = |end_line: u32| {
            serde_json::json!({"jsonrpc":"2.0","id":1,"result":{
                "start": {"line":1,"character":0}, "end": {"line":end_line,"character":3}
            }})
        };
        let region_end = Position {
            line: 8,
            character: 0,
        };
        assert!(
            transform_prepare_rename_response_to_host(
                response(2),
                test_position(),
                &offset,
                region_end
            )
            .unwrap()
            .is_none()
        );
        assert!(
            transform_prepare_rename_response_to_host(
                response(1),
                test_position(),
                &offset,
                region_end
            )
            .unwrap()
            .is_some()
        );
    }

    #[test]
    fn prepare_rename_keeps_a_range_on_one_line_but_not_one_ending_behind_a_prefix() {
        // Blockquoted block: content on host lines 5-7 behind `> `, the
        // closing fence's row 8.
        let offset = RegionOffset::with_per_line_offsets(5, vec![2, 2, 2, 0]);
        let region_end = Position {
            line: 8,
            character: 0,
        };
        let transform = |range: serde_json::Value| {
            let ranges = [
                range.clone(),
                serde_json::json!({"range":range,"placeholder":"foo"}),
            ];
            ranges.map(|result| {
                let response = serde_json::json!({"jsonrpc":"2.0","id":1,"result":result});
                transform_prepare_rename_response_to_host(
                    response,
                    test_position(),
                    &offset,
                    region_end,
                )
                .unwrap()
            })
        };
        // Ending at column zero, the host range still takes line 6's `> `.
        let crossing =
            serde_json::json!({"start": {"line":0,"character":1}, "end": {"line":1,"character":0}});
        assert!(transform(crossing).iter().all(Option::is_none));
        let on_one_line =
            serde_json::json!({"start": {"line":1,"character":0}, "end": {"line":1,"character":3}});
        assert!(transform(on_one_line).iter().all(Option::is_some));
    }

    #[test]
    fn a_word_on_both_sides_of_text_left_out_is_not_renameable() {
        let (_, region) = marked_region("«a fo‹$x›o b»");
        let offset = RegionOffset::of(&region);
        let answer = |caret: u32, start: u32, end: u32| {
            let range = json!({
                "start": { "line": 0, "character": start },
                "end": { "line": 0, "character": end }
            });
            let response = json!({ "jsonrpc": "2.0", "id": 1, "result": range });
            transform_prepare_rename_response_to_host(
                response,
                Position::new(0, caret),
                &offset,
                TEST_REGION_END,
            )
            .unwrap()
        };
        assert_eq!(answer(2, 2, 5), None);
        let Some(PrepareRenameResponse::Range(range)) = answer(8, 6, 7) else {
            panic!("`b` can be renamed");
        };
        assert_eq!((range.start.character, range.end.character), (8, 9));
    }

    #[test]
    fn a_word_on_the_other_side_of_text_left_out_is_not_the_one_asked_about() {
        let (_, region) = marked_region("«a ‹$x›foo»");
        let offset = RegionOffset::of(&region);
        let is_renameable = |caret: u32| {
            let response = json!({ "jsonrpc": "2.0", "id": 1, "result": {
                "start": { "line": 0, "character": 2 },
                "end": { "line": 0, "character": 5 }
            } });
            let caret = Position::new(0, caret);
            let answer = transform_prepare_rename_response_to_host(
                response,
                caret,
                &offset,
                TEST_REGION_END,
            );
            answer.unwrap().is_some()
        };
        assert!(!is_renameable(2));
        assert!(is_renameable(4));
    }
}
