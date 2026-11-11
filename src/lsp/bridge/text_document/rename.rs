//! Rename request handling for bridge connections.
//!
//! This module provides rename request functionality for downstream language servers,
//! handling the coordinate transformation between host and virtual documents.
//!
//! # Single-Writer Loop (ls-bridge-message-ordering)
//!
//! This handler uses `send_request()` to queue requests via the channel-based
//! writer task, ensuring FIFO ordering with other messages.

use std::io;

use crate::config::settings::BridgeServerConfig;
use crate::lsp::bridge::RequestText;
use tower_lsp_server::ls_types::{
    NumberOrString, Position, Uri, WorkDoneProgressParams, WorkspaceEdit,
};
use url::Url;

use super::super::pool::{LanguageServerPool, UpstreamId};
use tower_lsp_server::ls_types::RenameParams;

use super::super::protocol::{
    JsonRpcRequest, RegionEditRefusal, RegionOffset, RequestId, VirtualDocumentUri,
    build_text_document_position_params, response_has_jsonrpc_error, strip_bridge_local_versions,
    transform_workspace_edit_into_region, workspace_edit_has_effect,
};

impl LanguageServerPool {
    /// Send a rename request and wait for the response.
    ///
    /// Delegates to [`execute_bridge_request_with_handle`](Self::execute_bridge_request_with_handle) for the
    /// full lifecycle, providing rename-specific request building and response
    /// transformation.
    ///
    /// The inner `Err` is a reply whose edit a prepared map refused: the
    /// server answered, and its rename cannot be placed in the host.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_rename_request(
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
        new_name: &str,
        upstream_request_id: Option<UpstreamId>,
        client_progress_token: Option<NumberOrString>,
    ) -> io::Result<Result<Option<WorkspaceEdit>, RegionEditRefusal>> {
        let handle = self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                host_uri,
                injection_language,
                region_id,
            )
            .await?;
        if !handle.has_capability("textDocument/rename") {
            return Ok(Ok(None));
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
            "textDocument/rename",
            |virtual_uri, request_id| {
                build_rename_request(
                    virtual_uri,
                    host_position,
                    &offset,
                    new_name,
                    request_id,
                    client_progress_token,
                )
            },
            |response, ctx| {
                transform_workspace_edit_response_to_host_bounded(
                    response,
                    &ctx.virtual_uri_string,
                    ctx.host_uri_lsp,
                    ctx.offset,
                    region_end,
                )
            },
        )
        .await
    }
}

/// Build a JSON-RPC rename request for a downstream language server.
///
/// Extends the position-based request pattern with the `newName` parameter.
fn build_rename_request(
    virtual_uri: &VirtualDocumentUri,
    host_position: tower_lsp_server::ls_types::Position,
    offset: &RegionOffset,
    new_name: &str,
    request_id: RequestId,
    client_progress_token: Option<NumberOrString>,
) -> JsonRpcRequest<RenameParams> {
    let params = RenameParams {
        text_document_position: build_text_document_position_params(
            virtual_uri,
            host_position,
            offset,
        ),
        new_name: new_name.to_string(),
        work_done_progress_params: WorkDoneProgressParams {
            work_done_token: client_progress_token,
        },
    };
    JsonRpcRequest::new(request_id.as_i64(), "textDocument/rename", params)
}

/// Transform a WorkspaceEdit response from virtual to host document coordinates.
///
/// Test helper for legacy unit cases whose edits are intentionally unbounded.
#[cfg(test)]
fn transform_workspace_edit_response_to_host(
    response: serde_json::Value,
    request_virtual_uri: &str,
    host_uri: &Uri,
    offset: &RegionOffset,
) -> Option<WorkspaceEdit> {
    transform_workspace_edit_response_to_host_bounded(
        response,
        request_virtual_uri,
        host_uri,
        offset,
        Position::new(u32::MAX, u32::MAX),
    )
    .unwrap_or(None)
}

/// Transform a WorkspaceEdit response and reject edits that escape the region.
///
/// `Ok(None)` is no rename (the server's, or one dropped as any document's
/// is); `Err` is a rename the server answered that a prepared map refused,
/// which the handler tells the editor when no other server renames.
fn transform_workspace_edit_response_to_host_bounded(
    mut response: serde_json::Value,
    request_virtual_uri: &str,
    host_uri: &Uri,
    offset: &RegionOffset,
    region_end: Position,
) -> Result<Option<WorkspaceEdit>, RegionEditRefusal> {
    if response_has_jsonrpc_error(&response, "textDocument/rename") {
        return Ok(None);
    }
    let Some(result) = response.get_mut("result").map(serde_json::Value::take) else {
        return Ok(None);
    };

    if result.is_null() {
        return Ok(None);
    }

    // Parse into typed WorkspaceEdit
    let Ok(mut edit) = serde_json::from_value::<WorkspaceEdit>(result) else {
        return Ok(None);
    };

    // The region's own edits must stay inside it and keep its lines' host
    // prefixes; one that adds or joins lines is given them.
    if let Err(refusal) = transform_workspace_edit_into_region(
        &mut edit,
        request_virtual_uri,
        host_uri,
        offset,
        region_end,
    ) {
        // Through a prepared document, an edit set the host cannot take:
        // said once per rename, its server then counting as not answering.
        let reason = match refusal {
            RegionEditRefusal::Unmappable => {
                Some("it cannot be mapped back through the prepared virtual document")
            }
            RegionEditRefusal::DirectHostEditInRegion => Some(
                "it edits the host document directly inside a prepared virtual document's region",
            ),
            _ => None,
        };
        if let Some(reason) = reason {
            log::warn!(
                target: "kakehashi::bridge",
                "rename edit for {request_virtual_uri} refused: {reason}"
            );
        }
        return match refusal {
            // Refused on any document, prepared or not: no rename.
            RegionEditRefusal::VirtualFileOperation
            | RegionEditRefusal::OutsideRegion
            | RegionEditRefusal::BreaksLinePrefixes => Ok(None),
            RegionEditRefusal::DirectHostEditInRegion | RegionEditRefusal::Unmappable => {
                Err(refusal)
            }
        };
    }
    // A multi-file rename's OTHER real files can carry versioned entries;
    // those versions are bridge-local (the downstream's own counters) and
    // would read as stale to version-checking editors.
    strip_bridge_local_versions(&mut edit);

    Ok(workspace_edit_has_effect(&edit).then_some(edit))
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;
    use rstest::rstest;
    use serde_json::json;
    use tower_lsp_server::ls_types::{DocumentChanges, OneOf};

    // ==========================================================================
    // Rename request builder tests
    // ==========================================================================

    #[test]
    fn rename_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_rename_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            "newName",
            RequestId::new(1),
            None,
        );

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn rename_request_translates_position_and_includes_new_name() {
        // Host line 5, region starts at line 3 -> virtual line 2
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_rename_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            "renamedVariable",
            test_request_id(),
            None,
        );

        assert_position_request(&request, "textDocument/rename", 2);
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["params"]["newName"], "renamedVariable");
    }

    #[test]
    fn rename_request_carries_work_done_token() {
        // Client-progress wiring (#437): the editor's workDoneToken is threaded
        // into the downstream rename request so its `$/progress` routes back.
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_rename_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            "newName",
            test_request_id(),
            Some(NumberOrString::String("wd-1".to_string())),
        );
        assert_eq!(
            serde_json::to_value(&request).unwrap()["params"]["workDoneToken"],
            "wd-1"
        );
    }

    #[test]
    fn rename_request_omits_work_done_token_when_absent() {
        // No editor token → no `workDoneToken` field (non-regressing default).
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_rename_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            "newName",
            test_request_id(),
            None,
        );
        assert!(
            serde_json::to_value(&request).unwrap()["params"]
                .get("workDoneToken")
                .is_none(),
            "absent token must not serialize a null workDoneToken"
        );
    }

    // ==========================================================================
    // Rename response transformation tests
    // ==========================================================================

    fn make_host_uri() -> Uri {
        use url::Url;
        crate::lsp::lsp_impl::url_to_uri(&Url::parse("file:///test.md").unwrap()).unwrap()
    }

    fn make_virtual_uri_string() -> String {
        let host_uri = make_host_uri();
        VirtualDocumentUri::new(&host_uri, "lua", "region-0").to_uri_string()
    }

    #[rstest]
    #[case::null_result(json!({"jsonrpc": "2.0", "id": 42, "result": null}))]
    #[case::without_result(json!({"jsonrpc": "2.0", "id": 42}))]
    fn workspace_edit_returns_none_for_invalid_response(#[case] response: serde_json::Value) {
        let result = transform_workspace_edit_response_to_host(
            response,
            &make_virtual_uri_string(),
            &make_host_uri(),
            &RegionOffset::new(5, 0),
        );
        assert!(result.is_none());
    }

    #[test]
    fn workspace_edit_strips_bridge_local_versions_on_real_files() {
        // A multi-file rename can carry versioned documentChanges entries for
        // OTHER real files; those versions are bridge-local (the downstream's
        // own counters) and would read as stale to version-checking editors,
        // silently skipping part of the rename.
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "documentChanges": [{
                    "textDocument": { "uri": "file:///other.lua", "version": 7 },
                    "edits": [{
                        "range": {
                            "start": { "line": 1, "character": 0 },
                            "end": { "line": 1, "character": 5 }
                        },
                        "newText": "newName"
                    }]
                }]
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        )
        .unwrap();

        match edit.document_changes.unwrap() {
            DocumentChanges::Edits(edits) => {
                assert_eq!(
                    edits[0].text_document.version, None,
                    "bridge-local version must not reach the editor"
                );
            }
            DocumentChanges::Operations(_) => panic!("Expected Edits variant"),
        }
    }

    #[test]
    fn workspace_edit_changes_transforms_ranges_and_rekeys_uri() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "changes": {
                    virtual_uri.clone(): [
                        {
                            "range": {
                                "start": { "line": 0, "character": 5 },
                                "end": { "line": 0, "character": 10 }
                            },
                            "newText": "newName"
                        },
                        {
                            "range": {
                                "start": { "line": 3, "character": 0 },
                                "end": { "line": 3, "character": 7 }
                            },
                            "newText": "newName"
                        }
                    ]
                }
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        )
        .unwrap();

        let changes = edit.changes.unwrap();
        // Virtual URI key should be replaced with host URI
        assert!(!changes.contains_key(&virtual_uri.as_str().parse::<Uri>().unwrap()));
        let edits = changes.get(&host_uri).expect("Should have host URI key");
        assert_eq!(edits.len(), 2);
        // Ranges transformed: line 0 + 10 = 10, line 3 + 10 = 13
        assert_eq!(edits[0].range.start.line, 10);
        assert_eq!(edits[0].range.end.line, 10);
        assert_eq!(edits[1].range.start.line, 13);
        assert_eq!(edits[1].range.end.line, 13);
    }

    #[test]
    fn workspace_edit_changes_cross_region_filtered_out() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let cross_region_uri =
            VirtualDocumentUri::new(&host_uri, "lua", "region-1").to_uri_string();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "changes": {
                    virtual_uri.clone(): [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 5 }
                        },
                        "newText": "kept"
                    }],
                    cross_region_uri: [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 5 }
                        },
                        "newText": "filtered"
                    }]
                }
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(5, 0),
        )
        .unwrap();

        let changes = edit.changes.unwrap();
        assert_eq!(
            changes.len(),
            1,
            "Cross-region entry should be filtered out"
        );
        assert!(changes.contains_key(&host_uri));
    }

    #[test]
    fn workspace_edit_changes_real_file_uri_preserved() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let real_file_uri = "file:///usr/local/lib/types.lua";

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "changes": {
                    real_file_uri: [{
                        "range": {
                            "start": { "line": 50, "character": 0 },
                            "end": { "line": 50, "character": 5 }
                        },
                        "newText": "newName"
                    }]
                }
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        )
        .unwrap();

        let changes = edit.changes.unwrap();
        let real_uri: Uri = real_file_uri.parse().unwrap();
        let edits = changes
            .get(&real_uri)
            .expect("Real file URI should be preserved");
        // Range NOT transformed for real file
        assert_eq!(edits[0].range.start.line, 50);
    }

    #[test]
    fn workspace_edit_changes_merges_virtual_and_real_uri_edits() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();

        // Downstream server returns edits under both the host URI (real file)
        // and the virtual URI. The virtual-URI edits get re-keyed to host URI,
        // so they must be merged with—not overwrite—the existing host-URI edits.
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "changes": {
                    host_uri.to_string(): [{
                        "range": {
                            "start": { "line": 100, "character": 0 },
                            "end": { "line": 100, "character": 5 }
                        },
                        "newText": "fromReal"
                    }],
                    virtual_uri.clone(): [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 5 }
                        },
                        "newText": "fromVirtual"
                    }]
                }
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        )
        .unwrap();

        let changes = edit.changes.unwrap();
        let edits = changes.get(&host_uri).expect("Should have host URI key");
        // Both edits should be present: the real-file edit and the transformed virtual edit
        assert_eq!(edits.len(), 2, "Real and virtual edits should be merged");
        // Real-file edit: range untouched
        assert_eq!(edits[0].range.start.line, 100);
        assert_eq!(edits[0].new_text, "fromReal");
        // Virtual edit: range transformed (0 + 10 = 10)
        assert_eq!(edits[1].range.start.line, 10);
        assert_eq!(edits[1].new_text, "fromVirtual");
    }

    #[test]
    fn workspace_edit_document_changes_transforms_edits_variant() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "documentChanges": [
                    {
                        "textDocument": { "uri": virtual_uri, "version": 1 },
                        "edits": [
                            {
                                "range": {
                                    "start": { "line": 2, "character": 0 },
                                    "end": { "line": 2, "character": 5 }
                                },
                                "newText": "newName"
                            }
                        ]
                    }
                ]
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        )
        .unwrap();

        let doc_changes = edit.document_changes.unwrap();
        match doc_changes {
            DocumentChanges::Edits(edits) => {
                assert_eq!(edits.len(), 1);
                assert_eq!(edits[0].text_document.uri, host_uri);
                match &edits[0].edits[0] {
                    OneOf::Left(text_edit) => {
                        assert_eq!(text_edit.range.start.line, 12); // 2 + 10
                    }
                    OneOf::Right(_) => panic!("Expected Left(TextEdit)"),
                }
            }
            DocumentChanges::Operations(_) => panic!("Expected Edits variant"),
        }
    }

    #[test]
    fn workspace_edit_document_changes_drops_virtual_doc_version() {
        // The downstream's version counts the VIRTUAL document, not the host
        // document. Re-keying the URI to the host while keeping that version
        // makes clients reject the whole WorkspaceEdit as stale whenever the
        // two counters disagree. The version must be dropped with the URI.
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "documentChanges": [
                    {
                        "textDocument": { "uri": virtual_uri, "version": 7 },
                        "edits": [{
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 5 }
                            },
                            "newText": "newName"
                        }]
                    }
                ]
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        )
        .unwrap();

        match edit.document_changes.unwrap() {
            DocumentChanges::Edits(edits) => {
                assert_eq!(edits.len(), 1);
                assert_eq!(edits[0].text_document.uri, host_uri);
                assert_eq!(
                    edits[0].text_document.version, None,
                    "virtual doc version must not survive re-keying to the host URI"
                );
            }
            DocumentChanges::Operations(_) => panic!("Expected Edits variant"),
        }
    }

    #[test]
    fn workspace_edit_document_changes_cross_region_filtered() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let cross_region_uri =
            VirtualDocumentUri::new(&host_uri, "lua", "region-1").to_uri_string();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "documentChanges": [
                    {
                        "textDocument": { "uri": virtual_uri, "version": 1 },
                        "edits": [{
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 5 }
                            },
                            "newText": "kept"
                        }]
                    },
                    {
                        "textDocument": { "uri": cross_region_uri, "version": 1 },
                        "edits": [{
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 5 }
                            },
                            "newText": "filtered"
                        }]
                    }
                ]
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(5, 0),
        )
        .unwrap();

        match edit.document_changes.unwrap() {
            DocumentChanges::Edits(edits) => {
                assert_eq!(edits.len(), 1, "Cross-region edit should be filtered out");
                assert_eq!(edits[0].text_document.uri, host_uri);
            }
            DocumentChanges::Operations(_) => panic!("Expected Edits variant"),
        }
    }

    #[test]
    fn workspace_edit_changes_transformation_saturates_on_overflow() {
        // Test defensive arithmetic: saturating_add prevents panic on overflow
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "changes": {
                    virtual_uri.clone(): [
                        {
                            "range": {
                                "start": { "line": u32::MAX, "character": 0 },
                                "end": { "line": u32::MAX, "character": 5 }
                            },
                            "newText": "newName"
                        }
                    ]
                }
            }
        });
        let region_start_line = 10;

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(region_start_line, 0),
        )
        .unwrap();

        let changes = edit.changes.unwrap();
        let edits = changes.get(&host_uri).expect("Should have host URI key");
        assert_eq!(edits.len(), 1);
        assert_eq!(
            edits[0].range.start.line,
            u32::MAX,
            "Overflow should saturate at u32::MAX, not panic"
        );
        assert_eq!(
            edits[0].range.end.line,
            u32::MAX,
            "Overflow should saturate at u32::MAX, not panic"
        );
    }

    #[test]
    fn workspace_edit_document_changes_transformation_saturates_on_overflow() {
        // Test defensive arithmetic: saturating_add prevents panic on overflow
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "documentChanges": [
                    {
                        "textDocument": { "uri": virtual_uri, "version": 1 },
                        "edits": [
                            {
                                "range": {
                                    "start": { "line": u32::MAX, "character": 0 },
                                    "end": { "line": u32::MAX, "character": 5 }
                                },
                                "newText": "newName"
                            }
                        ]
                    }
                ]
            }
        });
        let region_start_line = 10;

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(region_start_line, 0),
        )
        .unwrap();

        match edit.document_changes.unwrap() {
            DocumentChanges::Edits(edits) => {
                assert_eq!(edits.len(), 1);
                match &edits[0].edits[0] {
                    OneOf::Left(text_edit) => {
                        assert_eq!(
                            text_edit.range.start.line,
                            u32::MAX,
                            "Overflow should saturate at u32::MAX, not panic"
                        );
                        assert_eq!(
                            text_edit.range.end.line,
                            u32::MAX,
                            "Overflow should saturate at u32::MAX, not panic"
                        );
                    }
                    OneOf::Right(_) => panic!("Expected Left(TextEdit)"),
                }
            }
            DocumentChanges::Operations(_) => panic!("Expected Edits variant"),
        }
    }

    #[test]
    fn workspace_edit_empty_changes_returns_none() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "changes": {}
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(5, 0),
        );

        assert!(
            edit.is_none(),
            "empty WorkspaceEdit must fall through to lower-priority rename contributors"
        );
    }

    #[test]
    fn workspace_edit_cross_region_only_changes_returns_none() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let cross_region_uri =
            VirtualDocumentUri::new(&host_uri, "lua", "region-1").to_uri_string();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "changes": {
                    cross_region_uri: [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 5 }
                        },
                        "newText": "filtered"
                    }]
                }
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(5, 0),
        );

        assert!(
            edit.is_none(),
            "filtered-to-empty WorkspaceEdit must not mask another rename result"
        );
    }

    #[test]
    fn workspace_edit_cross_region_only_document_changes_returns_none() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let cross_region_uri =
            VirtualDocumentUri::new(&host_uri, "lua", "region-1").to_uri_string();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "documentChanges": [{
                    "textDocument": { "uri": cross_region_uri, "version": 1 },
                    "edits": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 5 }
                        },
                        "newText": "filtered"
                    }]
                }]
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(5, 0),
        );

        assert!(
            edit.is_none(),
            "documentChanges filtered to empty must not mask another rename result"
        );
    }

    #[test]
    fn workspace_edit_empty_document_changes_returns_none() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();

        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "documentChanges": [{
                    "textDocument": { "uri": virtual_uri, "version": 1 },
                    "edits": []
                }]
            }
        });

        let edit = transform_workspace_edit_response_to_host(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(5, 0),
        );

        assert!(
            edit.is_none(),
            "documentChanges with no edits must fall through to other rename contributors"
        );
    }

    #[test]
    fn workspace_edit_multiline_edit_in_prefixed_region_returns_none() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "changes": {
                    virtual_uri.clone(): [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 1, "character": 1 }
                        },
                        "newText": "renamed"
                    }]
                }
            }
        });

        let edit = transform_workspace_edit_response_to_host_bounded(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::with_per_line_offsets(3, vec![2, 2, 2]),
            Position::new(5, 0),
        );

        assert!(
            matches!(edit, Ok(None)),
            "rename must not strip host line prefixes in blockquoted regions"
        );
    }

    #[test]
    fn workspace_edit_newline_insert_in_prefixed_region_returns_none() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "changes": {
                    virtual_uri.clone(): [{
                        "range": {
                            "start": { "line": 0, "character": 1 },
                            "end": { "line": 0, "character": 1 }
                        },
                        "newText": "new\nname"
                    }]
                }
            }
        });

        let edit = transform_workspace_edit_response_to_host_bounded(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::with_per_line_offsets(3, vec![2, 2]),
            Position::new(5, 0),
        );

        assert!(
            matches!(edit, Ok(None)),
            "rename must not insert unprefixed lines into blockquoted regions"
        );
    }

    #[test]
    fn workspace_edit_newline_insert_gets_the_prefix_the_offset_knows() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "changes": {
                    virtual_uri.clone(): [{
                        "range": {
                            "start": { "line": 0, "character": 1 },
                            "end": { "line": 0, "character": 1 }
                        },
                        "newText": "new\nname"
                    }]
                }
            }
        });

        let edit = transform_workspace_edit_response_to_host_bounded(
            response,
            &virtual_uri,
            &host_uri,
            &RegionOffset::with_per_line_offsets(3, vec![2, 2, 0])
                .with_line_prefixes_for_test("> ", &[]),
            Position::new(5, 0),
        )
        .unwrap()
        .expect("the added line gets its prefix");

        assert_eq!(edit.changes.unwrap()[&host_uri][0].new_text, "new\n> name");
    }

    /// A rename the prepared map refuses is told apart from no rename, for
    /// the handler to say why; a file operation on a virtual document
    /// stays no rename, as on an unprepared document.
    #[test]
    fn a_rename_a_prepared_map_refuses_is_not_no_rename() {
        use super::super::super::protocol::{VirtualLayout, apply_prepare_result};
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let virtual_text = "  local x = 1\n";
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(
                serde_json::from_value(json!({"segments": [{"type": "content", "changes": [{
                    "range": {
                        "start": {"line": 0, "character": 0},
                        "end": {"line": 0, "character": 2}
                    },
                    "newText": ""
                }]}]}))
                .unwrap(),
            ),
        )
        .unwrap();
        let offset = RegionOffset::new(3, 0).with_prepared(prepared.map);
        let transform = |result: serde_json::Value, offset: &RegionOffset| {
            transform_workspace_edit_response_to_host_bounded(
                json!({"jsonrpc": "2.0", "id": 42, "result": result}),
                &virtual_uri,
                &host_uri,
                offset,
                Position::new(4, 0),
            )
        };
        let past_the_end = json!({"changes": {virtual_uri.clone(): [{
            "range": {
                "start": {"line": 99, "character": 0},
                "end": {"line": 99, "character": 0}
            },
            "newText": "x"
        }]}});
        assert_eq!(
            transform(past_the_end.clone(), &offset),
            Err(RegionEditRefusal::Unmappable)
        );
        // Unprepared, the same edit is dropped as it always was.
        assert_eq!(transform(past_the_end, &RegionOffset::new(3, 0)), Ok(None));
        let file_operation = json!({"documentChanges": [
            {"kind": "delete", "uri": virtual_uri.clone()}
        ]});
        assert_eq!(transform(file_operation.clone(), &offset), Ok(None));
        assert_eq!(
            transform(file_operation, &RegionOffset::new(3, 0)),
            Ok(None)
        );
        // One the map takes still maps.
        let in_line = json!({"changes": {virtual_uri.clone(): [{
            "range": {
                "start": {"line": 0, "character": 6},
                "end": {"line": 0, "character": 7}
            },
            "newText": "y"
        }]}});
        let mapped = transform(in_line, &offset).unwrap().unwrap();
        assert_eq!(
            mapped.changes.unwrap()[&host_uri][0].range.start,
            Position::new(3, 8)
        );
    }
}
