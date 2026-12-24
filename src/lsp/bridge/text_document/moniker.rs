//! Moniker request handling for bridge connections.
//!
//! This module provides moniker request functionality for downstream language servers,
//! handling the coordinate transformation between host and virtual documents.
//!
//! # Single-Writer Loop (ls-bridge-message-ordering)
//!
//! This handler uses `send_request()` to queue requests via the channel-based
//! writer task, ensuring FIFO ordering with other messages.

use std::io;

use crate::config::settings::BridgeServerConfig;
use crate::lsp::bridge::RequestText;
use tower_lsp_server::ls_types::{Moniker, Position};
use url::Url;

use super::super::pool::{LanguageServerPool, UpstreamId};
use super::super::protocol::{
    JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri, build_position_based_request,
    response_has_jsonrpc_error,
};
use tower_lsp_server::ls_types::TextDocumentPositionParams;

impl LanguageServerPool {
    /// Send a moniker request and wait for the response.
    ///
    /// Delegates to [`execute_bridge_request_with_handle`](Self::execute_bridge_request_with_handle) for the
    /// full lifecycle, providing moniker-specific request building and response
    /// transformation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_moniker_request(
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
    ) -> io::Result<Option<Vec<Moniker>>> {
        let handle = self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                host_uri,
                injection_language,
                region_id,
            )
            .await?;
        if !handle.has_capability("textDocument/moniker") {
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
            "textDocument/moniker",
            |virtual_uri, request_id| {
                build_moniker_request(virtual_uri, host_position, &offset, request_id)
            },
            |response, _ctx| transform_moniker_response_to_host(response),
        )
        .await?
    }
}

/// Build a JSON-RPC moniker request for a downstream language server.
fn build_moniker_request(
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
        "textDocument/moniker",
    )
}

/// Transform a moniker response from the downstream language server.
///
/// Moniker fields (scheme, identifier, unique, kind) are non-coordinate data,
/// so no line/range transformation is needed.
fn transform_moniker_response_to_host(
    mut response: serde_json::Value,
) -> io::Result<Option<Vec<Moniker>>> {
    if response_has_jsonrpc_error(&response, "textDocument/moniker") {
        return Ok(None);
    }
    let Some(result) = response.get_mut("result").map(serde_json::Value::take) else {
        return Err(io::Error::other(
            "textDocument/moniker response carries neither result nor error (protocol violation)",
        ));
    };

    if result.is_null() {
        return Ok(None);
    }

    // Parse into typed Vec<Moniker>
    // Moniker doesn't have ranges that need transformation.
    // scheme, identifier, unique, and kind are all non-coordinate data.
    serde_json::from_value(result).map(Some).map_err(|err| {
        io::Error::other(format!(
            "malformed textDocument/moniker result from downstream server: {err}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn moniker_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_moniker_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn moniker_request_translates_position_to_virtual_coordinates() {
        // Host line 5, region starts at line 3 -> virtual line 2
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_moniker_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_position_request(&request, "textDocument/moniker", 2);
    }

    #[test]
    fn moniker_response_returns_typed_vec() {
        // Moniker[] has scheme/identifier/unique/kind - no position/range data
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "scheme": "tsc",
                    "identifier": "typescript:foo:bar:Baz",
                    "unique": "document",
                    "kind": "export"
                },
                {
                    "scheme": "npm",
                    "identifier": "package:module:Class.method",
                    "unique": "scheme",
                    "kind": "local"
                }
            ]
        });

        let transformed = transform_moniker_response_to_host(response);

        let monikers = transformed.unwrap().unwrap();
        assert_eq!(monikers.len(), 2);
        assert_eq!(monikers[0].scheme, "tsc");
        assert_eq!(monikers[0].identifier, "typescript:foo:bar:Baz");
        assert_eq!(monikers[1].scheme, "npm");
        assert_eq!(monikers[1].identifier, "package:module:Class.method");
    }

    #[test]
    fn moniker_response_returns_none_for_null_result() {
        let response = json!({"jsonrpc": "2.0", "id": 42, "result": null});
        let transformed = transform_moniker_response_to_host(response);
        assert!(transformed.unwrap().is_none());
    }

    #[test]
    fn moniker_response_returns_none_for_jsonrpc_error() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "error": {"code": -32600, "message": "Invalid Request"}
        });
        let transformed = transform_moniker_response_to_host(response);
        assert!(transformed.unwrap().is_none());
    }

    #[test]
    fn moniker_response_errors_on_missing_result_success() {
        let response = json!({"jsonrpc": "2.0", "id": 42});
        let transformed = transform_moniker_response_to_host(response);
        assert!(transformed.is_err());
    }

    #[test]
    fn moniker_response_errors_on_malformed_success_result() {
        let response = json!({"jsonrpc": "2.0", "id": 42, "result": "not_an_array"});
        let transformed = transform_moniker_response_to_host(response);
        assert!(transformed.is_err());
    }

    #[test]
    fn moniker_response_with_empty_array_returns_empty_vec() {
        let response = json!({ "jsonrpc": "2.0", "id": 42, "result": [] });

        let transformed = transform_moniker_response_to_host(response);
        let monikers = transformed.unwrap().unwrap();
        assert!(monikers.is_empty());
    }
}
