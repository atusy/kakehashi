//! LinkedEditingRange request handling for bridge connections.
//!
//! This module provides linkedEditingRange request functionality for downstream
//! language servers, handling the coordinate transformation between host and
//! virtual documents.
//!
//! # Single-Writer Loop (ls-bridge-message-ordering)
//!
//! This handler uses `send_request()` to queue requests via the channel-based
//! writer task, ensuring FIFO ordering with other messages.

use std::io;

use crate::config::settings::BridgeServerConfig;
use crate::lsp::bridge::RequestText;
use tower_lsp_server::ls_types::{LinkedEditingRanges, Position, TextDocumentPositionParams};
use url::Url;

use super::super::pool::{LanguageServerPool, UpstreamId};
use super::super::protocol::{
    JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri, build_position_based_request,
    response_has_jsonrpc_error,
};
use super::super::protocol::{range_safe_in_region, translate_virtual_range_to_host};

impl LanguageServerPool {
    /// Send a linkedEditingRange request and wait for the response.
    ///
    /// Delegates to [`execute_position_bridge_request_with_handle`](Self::execute_position_bridge_request_with_handle)
    /// for the full lifecycle, providing linkedEditingRange-specific request
    /// building and response transformation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_linked_editing_range_request(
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
    ) -> io::Result<Option<LinkedEditingRanges>> {
        let handle = self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                host_uri,
                injection_language,
                region_id,
            )
            .await?;
        if !handle.has_capability("textDocument/linkedEditingRange") {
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
            "textDocument/linkedEditingRange",
            |virtual_uri, request_id| {
                build_linked_editing_range_request(virtual_uri, host_position, &offset, request_id)
            },
            |response, ctx| {
                let linked = transform_linked_editing_range_response_to_host(
                    response, ctx.offset, region_end,
                )?;
                is_linked_at(&linked, host_position, ctx.offset).then_some(linked)
            },
        )
        .await
    }
}

/// Build a JSON-RPC linkedEditingRange request for a downstream language server.
///
/// LinkedEditingRange is a simple position-based request with no additional
/// parameters beyond the text document position.
fn build_linked_editing_range_request(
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
        "textDocument/linkedEditingRange",
    )
}

/// Parse a JSON-RPC linkedEditingRange response and transform coordinates to
/// host document space.
///
/// All ranges describe occurrences of the same text inside the injection
/// region, so each one is translated by the region offset. `wordPattern`
/// carries no coordinates and passes through unchanged.
///
/// The editor edits the ranges itself, so each translated range must be
/// safe to replace ([`range_safe_in_region`]). One that is not declines the
/// whole set: editing only the other occurrences would let them drift
/// apart.
///
/// An empty `ranges` list normalizes to `None`: the preferred fan-in treats
/// any `Some` as a winning result, so passing it through would let one
/// server's "nothing here" mask another server's actual ranges and would
/// surface an empty list instead of `null` upstream.
fn transform_linked_editing_range_response_to_host(
    mut response: serde_json::Value,
    offset: &RegionOffset,
    region_end: Position,
) -> Option<LinkedEditingRanges> {
    if response_has_jsonrpc_error(&response, "textDocument/linkedEditingRange") {
        return None;
    }
    let result = response.get_mut("result").map(serde_json::Value::take)?;
    if result.is_null() {
        return None;
    }

    let mut linked: LinkedEditingRanges = serde_json::from_value(result).ok()?;
    if linked.ranges.is_empty() {
        return None;
    }

    for range in &mut linked.ranges {
        translate_virtual_range_to_host(range, offset);
        // Linked edits must update every occurrence together, never a subset.
        if !range_safe_in_region(range, offset, region_end) {
            return None;
        }
    }
    // Typing in one range replaces the text of the others, all of it.
    if linked
        .ranges
        .iter()
        .any(|range| offset.takes_in_left_out_text(*range))
    {
        return None;
    }

    Some(linked)
}

/// Whether the host's `position` is in one of the `linked` ranges. To the server
/// both sides of a text left out are one place, so it can answer for a name on
/// the other one.
fn is_linked_at(linked: &LinkedEditingRanges, position: Position, offset: &RegionOffset) -> bool {
    offset.left_out_text().is_empty()
        || linked
            .ranges
            .iter()
            .any(|range| (range.start..=range.end).contains(&position))
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;
    use crate::language::injection::marked_region::marked_region;
    use rstest::rstest;
    use serde_json::json;

    // ==========================================================================
    // Request builder tests
    // ==========================================================================

    #[test]
    fn linked_editing_range_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_linked_editing_range_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn linked_editing_range_request_translates_position() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_linked_editing_range_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_position_request(&request, "textDocument/linkedEditingRange", 2);
    }

    // ==========================================================================
    // Response transformation tests
    // ==========================================================================

    #[test]
    fn linked_editing_range_response_transforms_ranges_to_host() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "ranges": [
                    {
                        "start": { "line": 0, "character": 4 },
                        "end": { "line": 0, "character": 9 }
                    },
                    {
                        "start": { "line": 2, "character": 6 },
                        "end": { "line": 2, "character": 11 }
                    }
                ]
            }
        });

        let result = transform_linked_editing_range_response_to_host(
            response,
            &RegionOffset::new(10, 0),
            TEST_REGION_END,
        );

        let linked = result.expect("Should parse LinkedEditingRanges");
        assert_eq!(linked.ranges.len(), 2);
        assert_eq!(linked.ranges[0].start.line, 10);
        assert_eq!(linked.ranges[0].end.line, 10);
        assert_eq!(linked.ranges[0].start.character, 4);
        assert_eq!(linked.ranges[1].start.line, 12);
        assert_eq!(linked.ranges[1].end.line, 12);
        assert!(linked.word_pattern.is_none());
    }

    #[test]
    fn linked_editing_range_response_preserves_word_pattern() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "ranges": [
                    {
                        "start": { "line": 1, "character": 0 },
                        "end": { "line": 1, "character": 3 }
                    }
                ],
                "wordPattern": "[a-zA-Z_]+"
            }
        });

        let result = transform_linked_editing_range_response_to_host(
            response,
            &RegionOffset::new(5, 0),
            TEST_REGION_END,
        );

        let linked = result.expect("Should parse LinkedEditingRanges");
        assert_eq!(linked.ranges[0].start.line, 6);
        assert_eq!(linked.word_pattern.as_deref(), Some("[a-zA-Z_]+"));
    }

    #[rstest]
    #[case::null_result(json!({"jsonrpc": "2.0", "id": 42, "result": null}))]
    #[case::no_result_key(json!({"jsonrpc": "2.0", "id": 42}))]
    #[case::error_response(json!({"jsonrpc": "2.0", "id": 42, "error": {"code": -32600, "message": "Invalid Request"}}))]
    #[case::malformed_result(json!({"jsonrpc": "2.0", "id": 42, "result": "not_an_object"}))]
    #[case::empty_ranges(json!({"jsonrpc": "2.0", "id": 42, "result": {"ranges": []}}))]
    fn linked_editing_range_response_returns_none_for_invalid(#[case] response: serde_json::Value) {
        let result = transform_linked_editing_range_response_to_host(
            response,
            &RegionOffset::new(5, 0),
            TEST_REGION_END,
        );
        assert!(result.is_none());
    }

    #[test]
    fn linked_editing_range_response_saturates_on_overflow() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "ranges": [
                    {
                        "start": { "line": u32::MAX, "character": 0 },
                        "end": { "line": u32::MAX, "character": 5 }
                    }
                ]
            }
        });

        let result = transform_linked_editing_range_response_to_host(
            response,
            &RegionOffset::new(10, 0),
            TEST_REGION_END,
        );

        let linked = result.expect("Should parse LinkedEditingRanges");
        assert_eq!(
            linked.ranges[0].start.line,
            u32::MAX,
            "Should saturate, not panic"
        );
    }

    #[test]
    fn linked_editing_rejects_a_set_crossing_a_prefix() {
        // The second range ends at column zero, behind the next host prefix.
        let response = json!({"jsonrpc": "2.0", "id": 1, "result": {"ranges": [
            {"start": {"line":0,"character":0}, "end": {"line":0,"character":2}},
            {"start": {"line":1,"character":0}, "end": {"line":2,"character":0}}
        ]}});
        let offset = RegionOffset::with_per_line_offsets(5, vec![2, 0, 2]);
        assert!(
            transform_linked_editing_range_response_to_host(
                response.clone(),
                &offset,
                TEST_REGION_END
            )
            .is_none()
        );
        let offset = RegionOffset::with_per_line_offsets(5, vec![2, 2, 0]);
        assert_eq!(
            transform_linked_editing_range_response_to_host(response, &offset, TEST_REGION_END)
                .unwrap()
                .ranges
                .len(),
            2
        );
    }

    #[test]
    fn linked_editing_rejects_a_set_leaving_the_region() {
        // Inline region on host line 3, columns 10..15: the second range
        // runs over the rest of the host line.
        let response = json!({"jsonrpc": "2.0", "id": 1, "result": {"ranges": [
            {"start": {"line":0,"character":0}, "end": {"line":0,"character":2}},
            {"start": {"line":0,"character":3}, "end": {"line":0,"character":8}}
        ]}});
        let offset = RegionOffset::new(3, 10);
        let region_end = |character| Position { line: 3, character };
        assert!(
            transform_linked_editing_range_response_to_host(
                response.clone(),
                &offset,
                region_end(15)
            )
            .is_none()
        );
        assert!(
            transform_linked_editing_range_response_to_host(response, &offset, region_end(18))
                .is_some()
        );
    }

    #[test]
    fn linked_editing_rejects_the_set_whatever_member_crosses_a_prefix() {
        // Blockquoted block: content on host lines 1-4 behind `> `, the
        // closing fence's row 5. Only the FIRST range spans a prefix.
        let offset = RegionOffset::with_per_line_offsets(1, vec![2, 2, 2, 2, 0]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let response = |first_end_line: u32| {
            json!({"jsonrpc": "2.0", "id": 1, "result": {"ranges": [
                {"start": {"line":0,"character":0}, "end": {"line":first_end_line,"character":3}},
                {"start": {"line":2,"character":0}, "end": {"line":2,"character":3}}
            ]}})
        };
        assert!(
            transform_linked_editing_range_response_to_host(response(1), &offset, region_end)
                .is_none()
        );
        let linked =
            transform_linked_editing_range_response_to_host(response(0), &offset, region_end)
                .expect("ranges within single prefixed lines are safe");
        assert_eq!(
            linked.ranges[0].start,
            Position {
                line: 1,
                character: 2
            }
        );
        assert_eq!(
            linked.ranges[1].end,
            Position {
                line: 3,
                character: 5
            }
        );
    }

    #[test]
    fn ranges_on_both_sides_of_text_left_out_are_not_edited_together() {
        let (_, region) = marked_region("«fo‹$x›o foo»");
        let offset = RegionOffset::of(&region);
        let answer = |ranges: [(u32, u32); 2]| {
            let ranges = ranges.map(|(start, end)| {
                json!({
                    "start": { "line": 0, "character": start },
                    "end": { "line": 0, "character": end }
                })
            });
            let response = json!({ "jsonrpc": "2.0", "id": 1, "result": { "ranges": ranges } });
            transform_linked_editing_range_response_to_host(response, &offset, TEST_REGION_END)
                .map(|linked| linked.ranges.len())
        };
        assert_eq!(answer([(0, 3), (4, 7)]), None);
        assert_eq!(answer([(0, 2), (4, 6)]), Some(2));
    }

    #[rstest]
    #[case::ahead_of_the_text_left_out(1, false)]
    #[case::behind_it(3, true)]
    fn ranges_are_linked_only_from_inside_one_of_them(#[case] caret: u32, #[case] expected: bool) {
        let (_, region) = marked_region("«<‹$x›foo></foo>»");
        let offset = RegionOffset::of(&region);
        let range = |start: u32, end: u32| {
            json!({
                "start": { "line": 0, "character": start },
                "end": { "line": 0, "character": end }
            })
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1, "result": { "ranges": [range(1, 4), range(7, 10)] }
        });
        let linked =
            transform_linked_editing_range_response_to_host(response, &offset, TEST_REGION_END)
                .unwrap();
        assert_eq!(
            is_linked_at(&linked, Position::new(0, caret), &offset),
            expected
        );
    }
}
