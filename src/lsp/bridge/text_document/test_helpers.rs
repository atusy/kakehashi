//! Shared test utilities for text_document module tests.
//!
//! Provides common helpers used across text_document submodule tests.
//! Import from submodule tests via `use super::super::test_helpers::*;`

use tower_lsp_server::ls_types::Position;

use super::super::protocol::RequestId;

/// Standard test request ID used across most tests.
pub(super) fn test_request_id() -> RequestId {
    RequestId::new(42)
}

/// Standard test host URI used across most tests.
pub(in crate::lsp::bridge) fn test_host_uri() -> tower_lsp_server::ls_types::Uri {
    let url = url::Url::parse("file:///project/doc.md").unwrap();
    crate::lsp::lsp_impl::url_to_uri(&url).expect("test URL should convert to URI")
}

/// A region end far past any test edit: keeps the prefix-safety guard out
/// of the way for tests that exercise coordinate translation only.
pub(super) const TEST_REGION_END: Position = Position {
    line: u32::MAX,
    character: u32::MAX,
};

/// Standard test position (line 5, character 10).
pub(super) fn test_position() -> Position {
    Position {
        line: 5,
        character: 10,
    }
}

/// Assert that a request uses a virtual URI with the expected extension.
pub(in crate::lsp::bridge) fn assert_uses_virtual_uri(
    request: &impl serde::Serialize,
    extension: &str,
) {
    let request = serde_json::to_value(request).unwrap();
    let uri_str = request["params"]["textDocument"]["uri"].as_str().unwrap();
    // Use url crate for robust parsing (handles query strings with slashes, fragments, etc.)
    let url = url::Url::parse(uri_str).expect("URI should be parseable");
    let filename = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .unwrap_or("");
    assert!(
        filename.starts_with("kakehashi-virtual-uri-")
            && filename.ends_with(&format!(".{}", extension)),
        "Request should use virtual URI with .{} extension: {}",
        extension,
        uri_str
    );
}

/// Assert that a position-based request has correct structure and translated coordinates.
pub(super) fn assert_position_request(
    request: &impl serde::Serialize,
    expected_method: &str,
    expected_virtual_line: u64,
) {
    let request = serde_json::to_value(request).unwrap();
    assert_eq!(request["jsonrpc"], "2.0");
    assert_eq!(request["id"], 42);
    assert_eq!(request["method"], expected_method);
    assert_eq!(
        request["params"]["position"]["line"], expected_virtual_line,
        "Position line should be translated"
    );
    assert_eq!(
        request["params"]["position"]["character"], 10,
        "Character should remain unchanged"
    );
}

/// Open a real host sync entry for resolve tests that bypass lsp_impl.
pub(super) async fn open_resolve_host(
    pool: &super::super::pool::LanguageServerPool,
    handle: &std::sync::Arc<super::super::pool::ConnectionHandle>,
    uri: &url::Url,
) {
    let snapshot = resolve_host_snapshot(uri).unwrap();
    super::host::sync_host_document(
        &mut super::super::pool::ConnectionHandleSender(handle),
        &mut *pool.host_documents().await,
        &super::host::HostDocument {
            uri,
            language_id: &snapshot.language_id,
            text: &snapshot.text,
            revision: Some(snapshot.revision),
        },
        None,
        handle.key(),
    )
    .await
    .unwrap();
}

pub(super) fn resolve_host_snapshot(_: &url::Url) -> Option<super::host::HostResolveSnapshot> {
    Some(super::host::HostResolveSnapshot {
        text: std::sync::Arc::from("local x = 1"),
        language_id: "lua".into(),
        revision: crate::lsp::bridge::HostRevision {
            incarnation: 1,
            content_version: 1,
        },
    })
}

/// The offset of a block at line 10 whose first line holds a gap of three
/// lines in the host, and that of the same block without its peer.
pub(super) fn offsets_across_a_gap() -> [crate::lsp::bridge::protocol::RegionOffset; 2] {
    let as_it_is = crate::lsp::bridge::protocol::RegionOffset::new(10, 0);
    let answer =
        crate::lsp::bridge::protocol::answer_for_test("x=  \n  \n ; a\nb", 2..9, "${\n y\n}", "_");
    [as_it_is.clone().with_answer(Some(answer)), as_it_is]
}
