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
use super::super::protocol::range_safe_in_region;
use super::super::protocol::translate_editable_virtual_ranges_to_host;
use super::super::protocol::{
    JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri, build_position_based_request,
    response_has_jsonrpc_error,
};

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
                transform_linked_editing_range_response_to_host(response, ctx.offset, region_end)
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

    // The client types into every range at once, the same text in each: on
    // a prepared document each must cover in the host exactly the text it
    // covers there, or the answer is none (one range typed into elsewhere
    // than the server meant would desynchronize the others). Linked edits
    // must also update every occurrence together, never a subset: one range
    // unsafe in the region refuses them all.
    let alike = translate_editable_virtual_ranges_to_host(&mut linked.ranges, offset);
    if !alike {
        log::debug!(
            target: "kakehashi::bridge",
            "linkedEditingRange: a range covers other host text than it covers in the prepared virtual document; no answer"
        );
        return None;
    }
    linked
        .ranges
        .iter()
        .all(|range| range_safe_in_region(range, offset, region_end))
        .then_some(linked)
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;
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
    fn a_prepared_documents_linked_ranges_map_only_all_alike() {
        use super::super::super::protocol::{VirtualLayout, apply_prepare_result};
        let virtual_text = "  <a>\n  </a>\n";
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
        let offset = RegionOffset::new(5, 0).with_prepared(prepared.map);
        let response = |second: serde_json::Value| {
            json!({"jsonrpc": "2.0", "id": 1, "result": {"ranges": [
                {"start": {"line": 0, "character": 1}, "end": {"line": 0, "character": 2}},
                second
            ]}})
        };
        let linked = transform_linked_editing_range_response_to_host(
            response(
                json!({"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 3}}),
            ),
            &offset,
            TEST_REGION_END,
        )
        .expect("both ranges read alike");
        assert_eq!(linked.ranges[0].start, Position::new(5, 3));
        assert_eq!(linked.ranges[1].start, Position::new(6, 4));
        // One range reaching across a line break, into the host's indent.
        assert!(
            transform_linked_editing_range_response_to_host(
                response(json!({"start": {"line": 0, "character": 4}, "end": {"line": 1, "character": 1}})),
                &offset,
                TEST_REGION_END,
            )
            .is_none()
        );
    }

    /// A prepared blockquoted document: each host line opens with `> `,
    /// which the virtual document leaves out.
    fn prepared_blockquote_offset(virtual_text: &str) -> RegionOffset {
        use super::super::super::protocol::{VirtualLayout, apply_prepare_result};
        let answer =
            serde_json::from_value(json!({"segments": [{"type": "content", "changes": []}]}))
                .unwrap();
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap();
        let lines = virtual_text.lines().count();
        let mut columns = vec![2; lines];
        columns.push(0);
        RegionOffset::with_per_line_offsets(5, columns).with_prepared(prepared.map)
    }

    #[test]
    fn a_prepared_linked_range_across_a_quoted_line_break_maps_to_none() {
        let offset = prepared_blockquote_offset("foo\nbar\nfoo\nbar\n");
        // Content on host lines 5-8, the closing fence's row 9.
        let region_end = Position::new(9, 0);
        let response = |ranges: serde_json::Value| json!({"jsonrpc": "2.0", "id": 1, "result": {"ranges": ranges}});
        // In the host each would cover `foo\n> bar`: typing into it would
        // delete the next line's `> `.
        assert!(
            transform_linked_editing_range_response_to_host(
                response(json!([
                    {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 3}},
                    {"start": {"line": 2, "character": 0}, "end": {"line": 3, "character": 3}}
                ])),
                &offset,
                region_end,
            )
            .is_none()
        );
        // Ending at the next line's start still takes in its `> `.
        assert!(
            transform_linked_editing_range_response_to_host(
                response(json!([
                    {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}},
                    {"start": {"line": 2, "character": 0}, "end": {"line": 3, "character": 0}}
                ])),
                &offset,
                region_end,
            )
            .is_none()
        );
        // Within their lines they map, after each line's `> `.
        let linked = transform_linked_editing_range_response_to_host(
            response(json!([
                {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}},
                {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 3}}
            ])),
            &offset,
            region_end,
        )
        .expect("within their lines");
        assert_eq!(
            (linked.ranges[0].start, linked.ranges[0].end),
            (Position::new(5, 2), Position::new(5, 5))
        );
        assert_eq!(
            (linked.ranges[1].start, linked.ranges[1].end),
            (Position::new(7, 2), Position::new(7, 5))
        );
    }

    #[test]
    fn a_prepared_linked_range_is_checked_for_prefixes_on_the_host_lines_it_covers() {
        use super::super::super::protocol::{VirtualLayout, apply_prepare_result};
        // The peer deleted the leading blank line, so prepared line `n` is
        // virtual (host) line `n + 1`. Only the last content line opens with
        // a prefix the virtual document leaves out.
        let virtual_text = "\nfoo\nbar\n";
        let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}}, "newText": ""}
        ]}]}))
        .unwrap();
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap();
        let offset =
            RegionOffset::with_per_line_offsets(5, vec![0, 0, 2, 0]).with_prepared(prepared.map);
        // Content on host lines 5-7, the closing fence's row 8.
        let region_end = Position::new(8, 0);
        let response = |ranges: serde_json::Value| json!({"jsonrpc": "2.0", "id": 1, "result": {"ranges": ranges}});
        // Prepared `foo\nbar` is host lines 6-7: typing into it would delete
        // line 7's prefix. Read at the prepared lines (0-1), no prefix would
        // be crossed.
        assert!(
            transform_linked_editing_range_response_to_host(
                response(json!([
                    {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 3}}
                ])),
                &offset,
                region_end,
            )
            .is_none()
        );
    }

    /// Many linked ranges on one long line of a prepared document convert
    /// all at once, not one conversion each.
    #[test]
    fn many_linked_ranges_on_a_prepared_line_convert_at_once() {
        use super::super::super::protocol::{VirtualLayout, apply_prepare_result};
        let count = 1_000u32;
        let virtual_text = format!("  {}\n", vec!["\u{3042}a"; count as usize].join(" "));
        let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let prepared = apply_prepare_result(
            &virtual_text,
            &VirtualLayout::single(&virtual_text),
            Some(answer),
        )
        .unwrap();
        let offset = RegionOffset::new(5, 0).with_prepared(prepared.map);
        let ranges: Vec<serde_json::Value> = (0..count)
            .map(|at| {
                json!({"start": {"line": 0, "character": at * 3 + 1}, "end": {"line": 0, "character": at * 3 + 2}})
            })
            .collect();
        crate::lsp::bridge::protocol::CONVERSIONS.with(|conversions| conversions.set(0));
        let linked = transform_linked_editing_range_response_to_host(
            json!({"jsonrpc": "2.0", "id": 1, "result": {"ranges": ranges}}),
            &offset,
            TEST_REGION_END,
        )
        .expect("all alike");
        assert_eq!(linked.ranges.len(), count as usize);
        assert_eq!(linked.ranges[1].start, Position::new(5, 6));
        assert_eq!(
            crate::lsp::bridge::protocol::CONVERSIONS.with(|conversions| conversions.get()),
            0
        );
    }
}
