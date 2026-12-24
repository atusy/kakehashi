//! TypeDefinition request handling for bridge connections.
//!
//! This module provides type definition request functionality for downstream language servers,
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
    /// Send a type definition request and wait for the response.
    ///
    /// Delegates to [`execute_bridge_request_with_handle`](Self::execute_bridge_request_with_handle) for the
    /// full lifecycle, providing type-definition-specific request building and response
    /// transformation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_type_definition_request(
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
        if !handle.has_capability("textDocument/typeDefinition") {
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
            "textDocument/typeDefinition",
            |virtual_uri, request_id| {
                build_type_definition_request(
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

/// Build a JSON-RPC type definition request for a downstream language server.
fn build_type_definition_request(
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
        "textDocument/typeDefinition",
        client_progress_token,
    )
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;

    #[test]
    fn type_definition_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_type_definition_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
            None,
        );

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn type_definition_request_translates_position_to_virtual_coordinates() {
        // Host line 5, region starts at line 3 -> virtual line 2
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_type_definition_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
            None,
        );

        assert_position_request(&request, "textDocument/typeDefinition", 2);
    }

    #[test]
    fn type_definition_request_carries_work_done_token() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_type_definition_request(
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
}
