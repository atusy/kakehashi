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
use super::super::protocol::range_safe_in_region;
use super::super::protocol::translate_editable_virtual_range_to_host;
use super::super::protocol::{
    JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri, build_position_based_request,
    host_position_admitted, response_has_jsonrpc_error,
};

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
                return Ok(default_behavior_at(host_position, &offset, region_end));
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
                transform_prepare_rename_response_to_host(response, ctx.offset, region_end)
            },
        )
        .await?
    }
}

/// The answer for a server that renames but does not prepare: the client's
/// default behavior, where the caret is one the dispatch path would send.
/// The shortcut respects the same bounds: a caret outside the region's
/// content, or on host text the prepared document leaves out (a deleted
/// edge line, a gap), is not renameable-at-position, and a phantom
/// DefaultBehavior would win preferred aggregation over real lower-priority
/// results.
fn default_behavior_at(
    host_position: Position,
    offset: &RegionOffset,
    region_end: Position,
) -> Option<PrepareRenameResponse> {
    host_position_admitted(host_position, offset, region_end)
        .is_ok()
        .then_some(PrepareRenameResponse::DefaultBehavior {
            default_behavior: true,
        })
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

    // Transform range coordinates for variants that contain a Range: the
    // symbol the client shows as what the rename replaces (the rename's own
    // edit comes with its answer), so on a prepared document it must cover
    // the host text the server saw there, and it must be safe in the region;
    // otherwise no answer.
    match &mut prepare_rename {
        PrepareRenameResponse::Range(range)
        | PrepareRenameResponse::RangeWithPlaceholder { range, .. } => {
            if !translate_editable_virtual_range_to_host(range, offset) {
                log::debug!(
                    target: "kakehashi::bridge",
                    "prepareRename: the range covers other host text than it covers in the prepared virtual document; no answer"
                );
                return Ok(None);
            }
            if !range_safe_in_region(range, offset, region_end) {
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
                transform_prepare_rename_response_to_host(response, &offset, TEST_REGION_END)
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
            transform_prepare_rename_response_to_host(response(2), &offset, region_end)
                .unwrap()
                .is_none()
        );
        assert!(
            transform_prepare_rename_response_to_host(response(1), &offset, region_end)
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
                transform_prepare_rename_response_to_host(response, &offset, region_end).unwrap()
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

    /// A server that renames but does not prepare answers the default
    /// behavior only where the dispatch path would send the request: not on
    /// a blank line the prepare peer deleted, nor outside the region.
    #[test]
    fn the_default_behavior_shortcut_skips_host_text_the_prepared_document_leaves_out() {
        use super::super::super::protocol::{VirtualLayout, apply_prepare_result};
        // `\n  foo\n` at host line 10: the opening blank line goes, and the
        // indent of `foo`.
        let virtual_text = "\n  foo\n";
        let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}}, "newText": ""},
            {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap();
        let region_end = Position::new(12, 0);
        let offset = RegionOffset::new(10, 0).with_prepared(prepared.map);
        let default = Some(PrepareRenameResponse::DefaultBehavior {
            default_behavior: true,
        });
        assert_eq!(
            default_behavior_at(Position::new(10, 0), &offset, region_end),
            None
        );
        assert_eq!(
            default_behavior_at(Position::new(11, 3), &offset, region_end),
            default
        );
        assert_eq!(
            default_behavior_at(Position::new(13, 0), &offset, region_end),
            None
        );
        // Unprepared, the deleted line's place is the region's own.
        assert_eq!(
            default_behavior_at(Position::new(10, 0), &RegionOffset::new(10, 0), region_end),
            default
        );
    }

    /// `  a = 1\n  b\n`, dedented by two, at host line 3.
    fn prepared_offset() -> RegionOffset {
        use super::super::super::protocol::{VirtualLayout, apply_prepare_result};
        let virtual_text = "  a = 1\n  b\n";
        let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""},
            {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap();
        RegionOffset::new(3, 0).with_prepared(prepared.map)
    }

    #[test]
    fn a_prepared_rename_range_across_a_quoted_line_break_maps_to_none() {
        use super::super::super::protocol::{VirtualLayout, apply_prepare_result};
        // Blockquoted: each host line opens with `> `, left out of V.
        let virtual_text = "a\nb\n";
        let answer =
            serde_json::from_value(json!({"segments": [{"type": "content", "changes": []}]}))
                .unwrap();
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap();
        let offset =
            RegionOffset::with_per_line_offsets(3, vec![2, 2, 0]).with_prepared(prepared.map);
        // Content on host lines 3-4, the closing fence's row 5.
        let region_end = Position::new(5, 0);
        let response = |end: (u32, u32)| {
            json!({"jsonrpc": "2.0", "id": 1, "result": {
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": end.0, "character": end.1}},
                "placeholder": "a"
            }})
        };
        // In the host it would cover `a\n> b`: the new name would replace
        // the next line's `> ` too.
        assert!(
            transform_prepare_rename_response_to_host(response((1, 1)), &offset, region_end)
                .unwrap()
                .is_none()
        );
        // Within its line it maps, after the `> `.
        let Some(PrepareRenameResponse::RangeWithPlaceholder { range, .. }) =
            transform_prepare_rename_response_to_host(response((0, 1)), &offset, region_end)
                .unwrap()
        else {
            panic!("mapped");
        };
        assert_eq!(
            (range.start, range.end),
            (Position::new(3, 2), Position::new(3, 3))
        );
    }

    #[test]
    fn a_prepared_documents_rename_range_maps_where_it_reads_alike() {
        let response = |start: (u32, u32), end: (u32, u32)| {
            json!({"jsonrpc": "2.0", "id": 1, "result": {
                "range": {"start": {"line": start.0, "character": start.1}, "end": {"line": end.0, "character": end.1}},
                "placeholder": "a"
            }})
        };
        // `a` at the start of its dedented line: after the host's indent.
        let Some(PrepareRenameResponse::RangeWithPlaceholder { range, .. }) =
            transform_prepare_rename_response_to_host(
                response((0, 0), (0, 1)),
                &prepared_offset(),
                TEST_REGION_END,
            )
            .unwrap()
        else {
            panic!("mapped");
        };
        assert_eq!(
            (range.start, range.end),
            (Position::new(3, 2), Position::new(3, 3))
        );
        // Across the line break: the host has the next line's indent there.
        assert!(
            transform_prepare_rename_response_to_host(
                response((0, 6), (1, 1)),
                &prepared_offset(),
                TEST_REGION_END
            )
            .unwrap()
            .is_none()
        );
        // As is, an unprepared document's range maps as before.
        assert!(
            transform_prepare_rename_response_to_host(
                response((0, 6), (1, 1)),
                &RegionOffset::new(3, 0),
                TEST_REGION_END
            )
            .unwrap()
            .is_some()
        );
    }
}
