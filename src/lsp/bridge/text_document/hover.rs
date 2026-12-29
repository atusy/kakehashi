//! Hover request handling for bridge connections.
//!
//! This module provides hover request functionality for downstream language servers,
//! handling the coordinate transformation between host and virtual documents.
//!
//! # Single-Writer Loop (ls-bridge-message-ordering)
//!
//! This handler uses `send_request()` to queue requests via the channel-based
//! writer task, ensuring FIFO ordering with other messages.

use std::io;

use crate::config::settings::BridgeServerConfig;
use crate::lsp::bridge::RequestText;
use tower_lsp_server::ls_types::{Hover, HoverContents, MarkedString, Position, Range};
use url::Url;

use super::super::pool::{LanguageServerPool, UpstreamId};
use super::super::protocol::translate_virtual_range_to_host;
use super::super::protocol::{
    JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri, build_position_based_request,
    response_has_jsonrpc_error,
};
use tower_lsp_server::ls_types::TextDocumentPositionParams;

impl LanguageServerPool {
    /// Send a hover request and wait for the response.
    ///
    /// Delegates to [`execute_bridge_request_with_handle`](Self::execute_bridge_request_with_handle) for the
    /// full lifecycle, providing hover-specific request building and response
    /// transformation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_hover_request(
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
    ) -> io::Result<Option<Hover>> {
        let handle = self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                host_uri,
                injection_language,
                region_id,
            )
            .await?;
        if !handle.has_capability("textDocument/hover") {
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
            "textDocument/hover",
            |virtual_uri, request_id| {
                build_hover_request(virtual_uri, host_position, &offset, request_id)
            },
            |response, ctx| transform_hover_response_to_host(response, ctx.offset),
        )
        .await
    }
}

/// Build a JSON-RPC hover request for a downstream language server.
fn build_hover_request(
    virtual_uri: &VirtualDocumentUri,
    host_position: tower_lsp_server::ls_types::Position,
    offset: &RegionOffset,
    request_id: RequestId,
) -> JsonRpcRequest<TextDocumentPositionParams> {
    build_position_based_request(
        virtual_uri,
        host_position,
        offset,
        request_id,
        "textDocument/hover",
    )
}

/// A [`Hover`] decoded so that an array of `contents` stays an array.
///
/// `HoverContents` tries a scalar first, and serde reads a two-string
/// sequence as the fields of a `LanguageString`, so arrays are decoded
/// before the scalar and markup forms are tried.
pub(crate) struct WireHover(pub(crate) Hover);

impl<'de> serde::Deserialize<'de> for WireHover {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;

        #[derive(serde::Deserialize)]
        struct Raw {
            contents: serde_json::Value,
            range: Option<Range>,
        }
        let Raw { contents, range } = Raw::deserialize(deserializer)?;
        let contents = if contents.is_array() {
            Vec::<MarkedString>::deserialize(contents).map(HoverContents::Array)
        } else {
            HoverContents::deserialize(contents)
        }
        .map_err(D::Error::custom)?;
        Ok(Self(Hover { contents, range }))
    }
}

/// Parse a JSON-RPC hover response and transform coordinates to host document space.
///
/// Deserializes into `Option<Hover>` (not a modified JSON envelope) with
/// coordinates already transformed. Returns `None` for null/missing results and
/// deserialization failures.
fn transform_hover_response_to_host(
    mut response: serde_json::Value,
    offset: &RegionOffset,
) -> Option<Hover> {
    if response_has_jsonrpc_error(&response, "textDocument/hover") {
        return None;
    }
    let result = response.get_mut("result").map(serde_json::Value::take)?;
    if result.is_null() {
        return None;
    }

    let WireHover(mut hover) = serde_json::from_value(result).ok()?;

    // Transform range if present
    if let Some(range) = &mut hover.range {
        translate_virtual_range_to_host(range, offset);
    }

    Some(hover)
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;
    use rstest::rstest;
    use tower_lsp_server::ls_types::LanguageString;

    // ==========================================================================
    // Hover request tests
    // ==========================================================================

    #[test]
    fn hover_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_hover_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn hover_request_translates_position_to_virtual_coordinates() {
        // Host line 5, region starts at line 3 -> virtual line 2
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_hover_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_position_request(&request, "textDocument/hover", 2);
    }

    #[test]
    fn position_translation_at_region_start_becomes_line_zero() {
        // When cursor is at the first line of the region, virtual line should be 0
        let host_position = Position {
            line: 3, // Same as region_start_line
            character: 5,
        };

        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_hover_request(
            &virtual_uri,
            host_position,
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(
            json["params"]["position"]["line"], 0,
            "Position at region start should translate to line 0"
        );
    }

    #[test]
    fn position_translation_with_zero_region_start() {
        // Region starting at line 0 (e.g., first line of document)
        let host_position = Position {
            line: 5,
            character: 0,
        };

        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_hover_request(
            &virtual_uri,
            host_position,
            &RegionOffset::new(0, 0),
            test_request_id(),
        );

        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(
            json["params"]["position"]["line"], 5,
            "With region_start_line=0, virtual line equals host line"
        );
    }

    // ==========================================================================
    // Hover response transformation tests
    // ==========================================================================

    #[test]
    fn hover_response_transforms_range_to_host_coordinates() {
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "contents": {
                    "kind": "markdown",
                    "value": "docs"
                },
                "range": {
                    "start": { "line": 0, "character": 9 },
                    "end": { "line": 0, "character": 14 }
                }
            }
        });
        let region_start_line = 3;

        let transformed =
            transform_hover_response_to_host(response, &RegionOffset::new(region_start_line, 0));

        assert!(transformed.is_some());
        let hover = transformed.unwrap();
        assert!(hover.range.is_some());
        let range = hover.range.unwrap();
        assert_eq!(range.start.line, 3);
        assert_eq!(range.end.line, 3);
        assert_eq!(range.start.character, 9);
        assert_eq!(range.end.character, 14);
    }

    #[test]
    fn hover_response_without_range_passes_through() {
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "contents": "Simple hover text"
            }
        });

        let transformed = transform_hover_response_to_host(response, &RegionOffset::new(5, 0));
        assert!(transformed.is_some());
        let hover = transformed.unwrap();
        assert!(hover.range.is_none());
    }

    #[test]
    fn hover_response_keeps_two_string_array_as_array_in_order() {
        // A two-element array must not be mistaken for `{language, value}`.
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "contents": ["first", "second"],
                "range": {
                    "start": { "line": 0, "character": 1 },
                    "end": { "line": 0, "character": 4 }
                }
            }
        });

        let hover = transform_hover_response_to_host(response, &RegionOffset::new(3, 0)).unwrap();

        assert_eq!(
            hover.contents,
            HoverContents::Array(vec![
                MarkedString::String("first".to_string()),
                MarkedString::String("second".to_string()),
            ])
        );
        let range = hover.range.unwrap();
        assert_eq!((range.start.line, range.start.character), (3, 1));
        assert_eq!((range.end.line, range.end.character), (3, 4));
    }

    #[test]
    fn hover_response_keeps_scalar_language_string() {
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": { "contents": { "language": "lua", "value": "local x" } }
        });

        let hover = transform_hover_response_to_host(response, &RegionOffset::new(3, 0)).unwrap();

        assert_eq!(
            hover.contents,
            HoverContents::Scalar(MarkedString::LanguageString(LanguageString {
                language: "lua".to_string(),
                value: "local x".to_string(),
            }))
        );
    }

    #[rstest]
    #[case::null_result(serde_json::json!({"jsonrpc": "2.0", "id": 42, "result": null}))]
    #[case::no_result_key(serde_json::json!({"jsonrpc": "2.0", "id": 42, "error": {"code": -32600, "message": "Invalid Request"}}))]
    #[case::malformed_result(serde_json::json!({"jsonrpc": "2.0", "id": 42, "result": "not_a_hover_object"}))]
    fn hover_response_returns_none_for_invalid_response(#[case] response: serde_json::Value) {
        let transformed = transform_hover_response_to_host(response, &RegionOffset::new(5, 0));
        assert!(transformed.is_none());
    }

    #[test]
    fn hover_response_short_circuits_when_error_present_alongside_result() {
        // JSON-RPC 2.0: a response MUST NOT carry both `result` and `error`.
        // A misbehaving server that sends both must not have its (meaningless)
        // `result` parsed — the error takes precedence and we return None.
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "error": {"code": -32603, "message": "Internal error"},
            "result": {
                "contents": "this result must be ignored"
            }
        });

        let transformed = transform_hover_response_to_host(response, &RegionOffset::new(5, 0));
        assert!(transformed.is_none());
    }

    #[test]
    fn hover_response_transformation_with_zero_region_start() {
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "contents": { "kind": "markdown", "value": "docs" },
                "range": {
                    "start": { "line": 2, "character": 0 },
                    "end": { "line": 2, "character": 10 }
                }
            }
        });
        let region_start_line = 0;

        let transformed =
            transform_hover_response_to_host(response, &RegionOffset::new(region_start_line, 0));

        assert!(transformed.is_some());
        let hover = transformed.unwrap();
        let range = hover.range.unwrap();
        assert_eq!(
            range.start.line, 2,
            "With region_start_line=0, host line equals virtual line"
        );
    }

    #[test]
    fn hover_response_transformation_at_line_zero() {
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "contents": { "kind": "markdown", "value": "docs" },
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 5 }
                }
            }
        });
        let region_start_line = 10;

        let transformed =
            transform_hover_response_to_host(response, &RegionOffset::new(region_start_line, 0));

        assert!(transformed.is_some());
        let hover = transformed.unwrap();
        let range = hover.range.unwrap();
        assert_eq!(
            range.start.line, 10,
            "Virtual line 0 should map to region_start_line"
        );
        assert_eq!(
            range.end.line, 10,
            "Virtual line 0 should map to region_start_line"
        );
    }

    #[test]
    fn hover_response_transformation_saturates_on_overflow() {
        // Test defensive arithmetic: saturating_add prevents panic on overflow
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "contents": { "kind": "markdown", "value": "docs" },
                "range": {
                    "start": { "line": u32::MAX, "character": 0 },
                    "end": { "line": u32::MAX, "character": 5 }
                }
            }
        });
        let region_start_line = 10;

        let transformed =
            transform_hover_response_to_host(response, &RegionOffset::new(region_start_line, 0));

        assert!(transformed.is_some());
        let hover = transformed.unwrap();
        let range = hover.range.unwrap();
        assert_eq!(
            range.start.line,
            u32::MAX,
            "Overflow should saturate at u32::MAX, not panic"
        );
        assert_eq!(
            range.end.line,
            u32::MAX,
            "Overflow should saturate at u32::MAX, not panic"
        );
    }
}
