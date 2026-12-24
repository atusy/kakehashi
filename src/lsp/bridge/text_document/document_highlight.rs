//! Document highlight request handling for bridge connections.
//!
//! This module provides document highlight request functionality for downstream language servers,
//! handling the coordinate transformation between host and virtual documents.
//!
//! # Single-Writer Loop (ls-bridge-message-ordering)
//!
//! This handler uses `send_request()` to queue requests via the channel-based
//! writer task, ensuring FIFO ordering with other messages.

use std::io;

use crate::config::settings::BridgeServerConfig;
use crate::lsp::bridge::RequestText;
use tower_lsp_server::ls_types::{DocumentHighlight, Position};
use url::Url;

use super::super::pool::{LanguageServerPool, UpstreamId};
use super::super::protocol::translate_virtual_range_to_host;
use super::super::protocol::{
    JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri, build_position_based_request,
    response_has_jsonrpc_error,
};
use tower_lsp_server::ls_types::TextDocumentPositionParams;

impl LanguageServerPool {
    /// Send a document highlight request and wait for the response.
    ///
    /// Delegates to [`execute_bridge_request_with_handle`](Self::execute_bridge_request_with_handle) for the
    /// full lifecycle, providing document-highlight-specific request building and response
    /// transformation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_document_highlight_request(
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
    ) -> io::Result<Option<Vec<DocumentHighlight>>> {
        let handle = self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                host_uri,
                injection_language,
                region_id,
            )
            .await?;
        if !handle.has_capability("textDocument/documentHighlight") {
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
            "textDocument/documentHighlight",
            |virtual_uri, request_id| {
                build_document_highlight_request(virtual_uri, host_position, &offset, request_id)
            },
            |response, ctx| transform_document_highlight_response_to_host(response, ctx.offset),
        )
        .await?
    }
}

/// Build a JSON-RPC document highlight request for a downstream language server.
///
/// This is a thin wrapper around `build_position_based_request` with the method
/// name "textDocument/documentHighlight".
fn build_document_highlight_request(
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
        "textDocument/documentHighlight",
    )
}

/// Transform a document highlight response from virtual to host document coordinates.
///
/// DocumentHighlight responses are arrays of items with range and optional kind;
/// each range is translated by the region offset.
fn transform_document_highlight_response_to_host(
    mut response: serde_json::Value,
    offset: &RegionOffset,
) -> io::Result<Option<Vec<DocumentHighlight>>> {
    if response_has_jsonrpc_error(&response, "textDocument/documentHighlight") {
        return Ok(None);
    }
    let Some(result) = response.get_mut("result").map(serde_json::Value::take) else {
        return Err(io::Error::other(
            "textDocument/documentHighlight response carries neither result nor error (protocol violation)",
        ));
    };

    if result.is_null() {
        return Ok(None);
    }

    // Parse into typed Vec<DocumentHighlight>
    let mut highlights: Vec<DocumentHighlight> = serde_json::from_value(result).map_err(|err| {
        log::warn!(
            target: "kakehashi::bridge",
            "malformed textDocument/documentHighlight result from downstream server: {err}"
        );
        io::Error::other(format!(
            "malformed textDocument/documentHighlight result from downstream server: {err}"
        ))
    })?;

    // Transform ranges to host coordinates
    for highlight in &mut highlights {
        translate_virtual_range_to_host(&mut highlight.range, offset);
    }

    Ok(Some(highlights))
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn document_highlight_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_document_highlight_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn document_highlight_request_translates_position_to_virtual_coordinates() {
        // Host line 5, region starts at line 3 -> virtual line 2
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_document_highlight_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_position_request(&request, "textDocument/documentHighlight", 2);
    }

    #[test]
    fn document_highlight_response_transforms_ranges_to_host_coordinates() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "range": {
                        "start": { "line": 0, "character": 6 },
                        "end": { "line": 0, "character": 11 }
                    },
                    "kind": 1
                },
                {
                    "range": {
                        "start": { "line": 2, "character": 0 },
                        "end": { "line": 2, "character": 5 }
                    },
                    "kind": 2
                },
                {
                    "range": {
                        "start": { "line": 4, "character": 0 },
                        "end": { "line": 4, "character": 5 }
                    }
                }
            ]
        });
        let region_start_line = 3;

        let transformed = transform_document_highlight_response_to_host(
            response,
            &RegionOffset::new(region_start_line, 0),
        );

        let highlights = transformed.unwrap().unwrap();
        assert_eq!(highlights.len(), 3);
        assert_eq!(highlights[0].range.start.line, 3);
        assert_eq!(highlights[0].range.end.line, 3);
        assert!(highlights[0].kind.is_some());
        assert_eq!(highlights[1].range.start.line, 5);
        assert_eq!(highlights[1].range.end.line, 5);
        assert!(highlights[1].kind.is_some());
        assert_eq!(highlights[2].range.start.line, 7);
    }

    #[test]
    fn document_highlight_response_returns_none_for_null_result() {
        let response = json!({"jsonrpc": "2.0", "id": 42, "result": null});
        let transformed =
            transform_document_highlight_response_to_host(response, &RegionOffset::new(5, 0));
        assert!(transformed.unwrap().is_none());
    }

    #[test]
    fn document_highlight_response_returns_none_for_jsonrpc_error() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "error": {"code": -32600, "message": "Invalid Request"}
        });
        let transformed =
            transform_document_highlight_response_to_host(response, &RegionOffset::new(5, 0));
        assert!(transformed.unwrap().is_none());
    }

    #[test]
    fn document_highlight_response_errors_on_missing_result_success() {
        let response = json!({"jsonrpc": "2.0", "id": 42});
        let transformed =
            transform_document_highlight_response_to_host(response, &RegionOffset::new(5, 0));
        assert!(transformed.is_err());
    }

    #[test]
    fn document_highlight_response_errors_on_malformed_success_result() {
        let response = json!({"jsonrpc": "2.0", "id": 42, "result": "not_an_array"});
        let transformed =
            transform_document_highlight_response_to_host(response, &RegionOffset::new(5, 0));
        assert!(transformed.is_err());
    }

    #[test]
    fn document_highlight_response_with_empty_array_returns_empty_vec() {
        let response = json!({ "jsonrpc": "2.0", "id": 42, "result": [] });

        let transformed =
            transform_document_highlight_response_to_host(response, &RegionOffset::new(5, 0));
        let highlights = transformed.unwrap().unwrap();
        assert!(highlights.is_empty());
    }

    #[test]
    fn document_highlight_response_transformation_saturates_on_overflow() {
        // Test defensive arithmetic: saturating_add prevents panic on overflow
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "range": {
                        "start": { "line": u32::MAX, "character": 0 },
                        "end": { "line": u32::MAX, "character": 5 }
                    },
                    "kind": 1
                }
            ]
        });
        let region_start_line = 10;

        let transformed = transform_document_highlight_response_to_host(
            response,
            &RegionOffset::new(region_start_line, 0),
        );

        let highlights = transformed.unwrap().unwrap();
        assert_eq!(highlights.len(), 1);
        assert_eq!(
            highlights[0].range.start.line,
            u32::MAX,
            "Overflow should saturate at u32::MAX, not panic"
        );
        assert_eq!(
            highlights[0].range.end.line,
            u32::MAX,
            "Overflow should saturate at u32::MAX, not panic"
        );
    }

    #[test]
    fn document_highlight_response_preserves_character_coordinates() {
        // Character coordinates should not be transformed, only line numbers
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "range": {
                        "start": { "line": 0, "character": 15 },
                        "end": { "line": 1, "character": 20 }
                    }
                }
            ]
        });
        let region_start_line = 10;

        let transformed = transform_document_highlight_response_to_host(
            response,
            &RegionOffset::new(region_start_line, 0),
        );

        let highlights = transformed.unwrap().unwrap();
        assert_eq!(highlights.len(), 1);
        assert_eq!(highlights[0].range.start.line, 10); // 0 + 10
        assert_eq!(highlights[0].range.start.character, 15); // Preserved
        assert_eq!(highlights[0].range.end.line, 11); // 1 + 10
        assert_eq!(highlights[0].range.end.character, 20); // Preserved
    }
}
