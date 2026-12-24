//! Definition request handling for bridge connections.
//!
//! This module provides definition request functionality for downstream language servers,
//! handling the coordinate transformation between host and virtual documents.
//!
//! # Single-Writer Loop (ls-bridge-message-ordering)
//!
//! This handler uses `send_request()` to queue requests via the channel-based
//! writer task, ensuring FIFO ordering with other messages.

use crate::lsp::bridge::NavigationAnswer;
use std::io;

use crate::config::settings::BridgeServerConfig;
use crate::lsp::bridge::RequestText;
use tower_lsp_server::ls_types::{LocationLink, Position};
use url::Url;

use super::super::pool::{LanguageServerPool, UpstreamId};
use super::super::protocol::{
    JsonRpcRequest, PositionRequestParams, RegionOffset, RequestId, VirtualDocumentUri,
    build_position_based_request_with_progress, transform_goto_response_to_host,
};

impl LanguageServerPool {
    /// Send a definition request and wait for the response.
    ///
    /// Delegates to [`execute_bridge_request_with_handle`](Self::execute_bridge_request_with_handle) for the
    /// full lifecycle, providing definition-specific request building and response
    /// transformation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_definition_request(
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
        client_progress_token: Option<tower_lsp_server::ls_types::NumberOrString>,
    ) -> io::Result<NavigationAnswer<LocationLink>> {
        let handle = self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                host_uri,
                injection_language,
                region_id,
            )
            .await?;
        if !handle.has_capability("textDocument/definition") {
            return Ok(NavigationAnswer::unsent());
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
            "textDocument/definition",
            |virtual_uri, request_id| {
                build_definition_request(
                    virtual_uri,
                    host_position,
                    &offset,
                    request_id,
                    client_progress_token,
                )
            },
            |response, ctx| NavigationAnswer {
                items: transform_goto_response_to_host(
                    response,
                    &ctx.virtual_uri_string,
                    ctx.host_uri_lsp,
                    ctx.offset,
                ),
                receipt: Some(ctx.receipt.clone()),
            },
        )
        .await
    }
}

/// Build a JSON-RPC definition request for a downstream language server.
fn build_definition_request(
    virtual_uri: &VirtualDocumentUri,
    host_position: tower_lsp_server::ls_types::Position,
    offset: &RegionOffset,
    request_id: RequestId,
    client_progress_token: Option<tower_lsp_server::ls_types::NumberOrString>,
) -> JsonRpcRequest<PositionRequestParams> {
    build_position_based_request_with_progress(
        virtual_uri,
        host_position,
        offset,
        request_id,
        "textDocument/definition",
        client_progress_token,
    )
}

#[cfg(test)]
mod tests {
    use super::super::super::protocol::transform_goto_response_to_host;
    use super::super::test_helpers::*;
    use super::*;
    use tower_lsp_server::ls_types::Uri;

    // ==========================================================================
    // Definition request tests
    // ==========================================================================

    #[test]
    fn definition_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_definition_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
            None,
        );

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn definition_request_translates_position_to_virtual_coordinates() {
        // Host line 5, region starts at line 3 -> virtual line 2
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_definition_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
            None,
        );

        assert_position_request(&request, "textDocument/definition", 2);
    }

    #[test]
    fn definition_request_carries_work_done_token() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_definition_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
            Some(tower_lsp_server::ls_types::NumberOrString::String(
                "wd-1".to_string(),
            )),
        );
        assert_eq!(
            serde_json::to_value(&request).unwrap()["params"]["workDoneToken"],
            "wd-1"
        );
    }

    // ==========================================================================
    // Definition response transformation tests
    // ==========================================================================

    #[test]
    fn definition_response_transforms_single_location() {
        let virtual_uri = "file:///project/kakehashi-virtual-uri-region-0.lua";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "uri": virtual_uri,
                "range": {
                    "start": { "line": 0, "character": 9 },
                    "end": { "line": 0, "character": 14 }
                }
            }
        });
        let host_uri = test_host_uri();
        let region_start_line = 3;

        let transformed = transform_goto_response_to_host(
            response,
            virtual_uri,
            &host_uri,
            &RegionOffset::new(region_start_line, 0),
        );

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target_uri, host_uri);
        assert_eq!(links[0].target_range.start.line, 3);
        assert_eq!(links[0].target_range.end.line, 3);
        assert_eq!(links[0].target_selection_range.start.line, 3);
        assert_eq!(links[0].target_selection_range.end.line, 3);
    }

    #[test]
    fn definition_response_transforms_location_array() {
        let virtual_uri = "file:///project/kakehashi-virtual-uri-region-0.lua";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "uri": virtual_uri,
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 5 }
                    }
                },
                {
                    "uri": virtual_uri,
                    "range": {
                        "start": { "line": 2, "character": 0 },
                        "end": { "line": 2, "character": 8 }
                    }
                }
            ]
        });
        let host_uri = test_host_uri();
        let region_start_line = 3;

        let transformed = transform_goto_response_to_host(
            response,
            virtual_uri,
            &host_uri,
            &RegionOffset::new(region_start_line, 0),
        );

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].target_range.start.line, 3);
        assert_eq!(links[1].target_range.start.line, 5);
    }

    #[test]
    fn definition_response_transforms_location_link_array() {
        let virtual_uri = "file:///project/kakehashi-virtual-uri-region-0.lua";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "targetUri": virtual_uri,
                    "targetRange": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 10 }
                    },
                    "targetSelectionRange": {
                        "start": { "line": 0, "character": 4 },
                        "end": { "line": 0, "character": 9 }
                    }
                }
            ]
        });
        let host_uri = test_host_uri();
        let region_start_line = 3;

        let transformed = transform_goto_response_to_host(
            response,
            virtual_uri,
            &host_uri,
            &RegionOffset::new(region_start_line, 0),
        );

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target_uri, host_uri);
        assert_eq!(links[0].target_range.start.line, 3);
        assert_eq!(links[0].target_selection_range.start.line, 3);
    }

    #[test]
    fn definition_response_preserves_real_file_uris() {
        let virtual_uri = "file:///project/kakehashi-virtual-uri-region-0.lua";
        let real_file_uri = "file:///project/real_file.lua";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "uri": real_file_uri,
                    "range": {
                        "start": { "line": 10, "character": 0 },
                        "end": { "line": 10, "character": 5 }
                    }
                }
            ]
        });
        let host_uri = test_host_uri();
        let region_start_line = 5;

        let transformed = transform_goto_response_to_host(
            response,
            virtual_uri,
            &host_uri,
            &RegionOffset::new(region_start_line, 0),
        );

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target_uri.as_str(), real_file_uri);
        assert_eq!(links[0].target_range.start.line, 10); // Unchanged
    }

    #[test]
    fn definition_response_keeps_cross_region_virtual_uris_verbatim() {
        let request_virtual_uri = "file:///project/kakehashi-virtual-uri-region-0.lua";
        let other_virtual_uri = "file:///project/kakehashi-virtual-uri-region-1.lua";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "uri": other_virtual_uri,
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 5 }
                    }
                }
            ]
        });
        let host_uri = test_host_uri();
        let region_start_line = 5;

        let transformed = transform_goto_response_to_host(
            response,
            request_virtual_uri,
            &host_uri,
            &RegionOffset::new(region_start_line, 0),
        );

        // Another region's offset is unknown here: the target stays in that
        // region's virtual coordinates for the LSP layer's cross-region pass.
        let links = transformed.unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target_uri.as_str(), other_virtual_uri);
        assert_eq!(links[0].target_range.start.line, 0); // Untranslated
    }

    #[test]
    fn definition_response_translates_only_the_requesting_region() {
        let request_virtual_uri = "file:///project/kakehashi-virtual-uri-region-0.lua";
        let other_virtual_uri = "file:///project/kakehashi-virtual-uri-region-1.lua";
        let real_file_uri = "file:///project/real_file.lua";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "uri": request_virtual_uri,
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 5 }
                    }
                },
                {
                    "uri": other_virtual_uri,
                    "range": {
                        "start": { "line": 5, "character": 0 },
                        "end": { "line": 5, "character": 5 }
                    }
                },
                {
                    "uri": real_file_uri,
                    "range": {
                        "start": { "line": 10, "character": 0 },
                        "end": { "line": 10, "character": 5 }
                    }
                }
            ]
        });
        let host_uri = test_host_uri();
        let region_start_line = 3;

        let transformed = transform_goto_response_to_host(
            response,
            request_virtual_uri,
            &host_uri,
            &RegionOffset::new(region_start_line, 0),
        );

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(links.len(), 3);
        assert_eq!(links[0].target_uri, host_uri);
        assert_eq!(links[0].target_range.start.line, 3); // Transformed
        assert_eq!(links[1].target_uri.as_str(), other_virtual_uri);
        assert_eq!(links[1].target_range.start.line, 5); // Left for the LSP layer
        assert_eq!(links[2].target_uri.as_str(), real_file_uri);
        assert_eq!(links[2].target_range.start.line, 10); // Preserved
    }

    #[test]
    fn definition_response_with_null_result_returns_none() {
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": null
        });

        let transformed = transform_goto_response_to_host(
            response,
            "file:///virtual.lua",
            &test_host_uri(),
            &RegionOffset::new(5, 0),
        );

        assert!(transformed.is_none());
    }

    #[test]
    fn definition_response_with_empty_array_preserves_empty() {
        // Server explicitly returns [] - preserve it to distinguish from null
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": []
        });

        let transformed = transform_goto_response_to_host(
            response,
            "file:///project/kakehashi-virtual-uri-region-0.lua",
            &test_host_uri(),
            &RegionOffset::new(5, 0),
        );

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert!(links.is_empty(), "Should preserve empty array from server");
    }

    #[test]
    fn definition_response_transformation_saturates_on_overflow() {
        // Test defensive arithmetic: saturating_add prevents panic on overflow
        let virtual_uri = "file:///project/kakehashi-virtual-uri-region-0.lua";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "uri": virtual_uri,
                "range": {
                    "start": { "line": u32::MAX, "character": 0 },
                    "end": { "line": u32::MAX, "character": 5 }
                }
            }
        });
        let host_uri = test_host_uri();
        let region_start_line = 10;

        let transformed = transform_goto_response_to_host(
            response,
            virtual_uri,
            &host_uri,
            &RegionOffset::new(region_start_line, 0),
        );

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(
            links[0].target_range.start.line,
            u32::MAX,
            "Overflow should saturate at u32::MAX, not panic"
        );
    }

    #[test]
    fn definition_response_transforms_origin_selection_range_in_location_link() {
        // originSelectionRange is returned in virtual coordinates by the downstream
        // server; it must be translated to host coordinates just like target_range
        // and target_selection_range.
        let virtual_uri = "file:///project/kakehashi-virtual-uri-region-0.lua";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "originSelectionRange": {
                        "start": { "line": 2, "character": 4 },
                        "end": { "line": 2, "character": 9 }
                    },
                    "targetUri": virtual_uri,
                    "targetRange": {
                        "start": { "line": 5, "character": 0 },
                        "end": { "line": 8, "character": 1 }
                    },
                    "targetSelectionRange": {
                        "start": { "line": 5, "character": 4 },
                        "end": { "line": 5, "character": 9 }
                    }
                }
            ]
        });
        let host_uri = test_host_uri();
        let region_start_line = 10;

        let transformed = transform_goto_response_to_host(
            response,
            virtual_uri,
            &host_uri,
            &RegionOffset::new(region_start_line, 0),
        );

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target_uri, host_uri);
        // target_range: line 5 + 10 = 15
        assert_eq!(links[0].target_range.start.line, 15);
        assert_eq!(links[0].target_range.end.line, 18);
        // target_selection_range: line 5 + 10 = 15
        assert_eq!(links[0].target_selection_range.start.line, 15);
        assert_eq!(links[0].target_selection_range.end.line, 15);
        // origin_selection_range: line 2 + 10 = 12
        let origin = links[0]
            .origin_selection_range
            .expect("origin_selection_range should be present");
        assert_eq!(
            origin.start.line, 12,
            "origin_selection_range start line should be translated from virtual (2) to host (12)"
        );
        assert_eq!(
            origin.end.line, 12,
            "origin_selection_range end line should be translated from virtual (2) to host (12)"
        );
        assert_eq!(origin.start.character, 4);
        assert_eq!(origin.end.character, 9);
    }

    #[test]
    fn definition_response_transforms_origin_selection_range_for_real_file_location_link() {
        let virtual_uri = "file:///project/kakehashi-virtual-uri-region-0.lua";
        let target_uri: Uri = "file:///project/lib.rs".parse().unwrap();
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "originSelectionRange": {
                        "start": { "line": 2, "character": 4 },
                        "end": { "line": 2, "character": 9 }
                    },
                    "targetUri": target_uri.as_str(),
                    "targetRange": {
                        "start": { "line": 20, "character": 0 },
                        "end": { "line": 22, "character": 1 }
                    },
                    "targetSelectionRange": {
                        "start": { "line": 21, "character": 4 },
                        "end": { "line": 21, "character": 9 }
                    }
                }
            ]
        });
        let host_uri = test_host_uri();

        let transformed = transform_goto_response_to_host(
            response,
            virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        )
        .expect("real file LocationLink should be preserved");

        assert_eq!(transformed.len(), 1);
        assert_eq!(transformed[0].target_uri, target_uri);
        assert_eq!(transformed[0].target_range.start.line, 20);
        assert_eq!(transformed[0].target_selection_range.start.line, 21);
        let origin = transformed[0]
            .origin_selection_range
            .expect("origin_selection_range should be present");
        assert_eq!(origin.start.line, 12);
        assert_eq!(origin.end.line, 12);
        assert_eq!(origin.start.character, 4);
        assert_eq!(origin.end.character, 9);
    }
}
