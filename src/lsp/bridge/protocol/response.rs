//! Translate JSON-RPC responses from downstream servers back to host
//! coordinates via `RegionOffset` (line offset + first-line column adjust),
//! returning strongly-typed LSP values. All transformers share the signature
//! `fn(response, request_virtual_uri, host_uri, offset: &RegionOffset)` and
//! the same URI rule: keep real files (cross-file jumps), translate
//! request-virtual-URI matches, and keep other virtual URIs verbatim — only
//! the requesting region's offset is known here, so the LSP layer maps those
//! onto their own regions afterwards (`cross_region_navigation`). Used by goto
//! definition/type_definition/implementation/declaration and references.

use super::jsonrpc::response_has_jsonrpc_error;
use super::translation::{
    RegionOffset, translate_contained_ranges_to_host, translate_virtual_range_to_host,
};
use super::virtual_uri::VirtualDocumentUri;
use tower_lsp_server::ls_types::{Location, LocationLink, Uri};

// =============================================================================
// Type-safe goto-family transformers
// =============================================================================

/// Normalize the `Location | Location[] | LocationLink[]` shapes returned by
/// goto-family endpoints (definition, type_definition, implementation, declaration)
/// into `Vec<LocationLink>`, rewriting URIs in the process: keep real files
/// (cross-file jumps), translate matches on the request's virtual URI, and
/// keep other virtual URIs verbatim for the LSP layer's cross-region pass.
///
/// An empty answer is preserved (not collapsed to `None`) so callers can
/// distinguish "searched, no results" from "search failed".
pub(crate) fn transform_goto_response_to_host(
    mut response: serde_json::Value,
    request_virtual_uri: &str,
    host_uri: &Uri,
    offset: &RegionOffset,
) -> Option<Vec<LocationLink>> {
    if response_has_jsonrpc_error(&response, "goto request") {
        return None;
    }
    let Some(result) = response.get_mut("result").map(serde_json::Value::take) else {
        log::warn!(
            target: "kakehashi::bridge",
            "goto response is missing result without a JSON-RPC error (protocol violation)"
        );
        return None;
    };
    if result.is_null() {
        return None;
    }

    // The LSP spec defines GotoDefinitionResponse as: Location | Location[] | LocationLink[]
    // Normalize all formats to Vec<LocationLink> for simpler internal handling

    if result.is_object() {
        // Single Location → convert to LocationLink
        if let Ok(location) = serde_json::from_value::<Location>(result) {
            return Some(vec![location_to_location_link(
                transform_location_for_goto(location, request_virtual_uri, host_uri, offset),
            )]);
        }
    } else if result.is_array() {
        // Could be Location[] or LocationLink[]
        let arr = result.as_array()?;
        if arr.is_empty() {
            // Preserve empty arrays (semantic: "searched, found nothing")
            return Some(vec![]);
        }

        // Check if first element has "targetUri" to distinguish LocationLink from Location
        if arr.first()?.get("targetUri").is_some() {
            // LocationLink[] → use directly
            if let Ok(links) = serde_json::from_value::<Vec<LocationLink>>(result) {
                return Some(
                    links
                        .into_iter()
                        .map(|link| {
                            transform_location_link_for_goto(
                                link,
                                request_virtual_uri,
                                host_uri,
                                offset,
                            )
                        })
                        .collect(),
                );
            }
        } else {
            // Location[] → convert each to LocationLink
            if let Ok(locations) = serde_json::from_value::<Vec<Location>>(result) {
                return Some(
                    locations
                        .into_iter()
                        .map(|location| {
                            location_to_location_link(transform_location_for_goto(
                                location,
                                request_virtual_uri,
                                host_uri,
                                offset,
                            ))
                        })
                        .collect(),
                );
            }
        }
    }

    log::warn!(
        target: "kakehashi::bridge",
        "goto response did not match Location | Location[] | LocationLink[]"
    );
    None
}

/// Convert a Location to LocationLink format.
///
/// This is a lossless conversion - LocationLink is the more feature-rich format.
/// We set `targetSelectionRange` equal to `targetRange` since Location doesn't
/// distinguish between the full symbol range and the selection range.
fn location_to_location_link(location: Location) -> LocationLink {
    LocationLink {
        origin_selection_range: None,
        target_uri: location.uri,
        target_range: location.range,
        target_selection_range: location.range, // Use same range for selection
    }
}

/// Convert a LocationLink to Location for clients that don't support linkSupport.
///
/// Uses `target_selection_range` (the symbol name) rather than `target_range`
/// (the whole definition) for more precise navigation to the symbol itself.
pub(crate) fn location_link_to_location(link: LocationLink) -> Location {
    Location {
        uri: link.target_uri,
        range: link.target_selection_range,
    }
}

/// Transform a single Location to host coordinates for goto endpoints. A
/// location in ANOTHER virtual document is returned verbatim: its region's
/// offset is unknown here, and the LSP layer maps it (`cross_region_navigation`).
pub(crate) fn transform_location_for_goto(
    mut location: Location,
    request_virtual_uri: &str,
    host_uri: &Uri,
    offset: &RegionOffset,
) -> Location {
    let uri_str = location.uri.as_str();

    // Case 1: NOT a virtual URI (real file reference) → preserve as-is
    if !VirtualDocumentUri::is_virtual_uri(uri_str) {
        return location;
    }

    // Case 2: Same virtual URI as request → use request's context
    if uri_str == request_virtual_uri {
        location.uri = host_uri.clone();
        translate_virtual_range_to_host(&mut location.range, offset);
        return location;
    }

    // Case 3: Different virtual URI (cross-region) → verbatim; the LSP layer
    // resolves that region's own offset.
    location
}

/// Transform a single LocationLink to host coordinates for goto endpoints.
///
/// `originSelectionRange` belongs to the requesting virtual document, so it is
/// always translated to host coordinates. Target ranges are translated only when
/// the target points back to the same virtual document; real-file targets are
/// preserved as-is. Targets pointing at a different virtual URI keep their
/// virtual coordinates for the LSP layer's cross-region pass.
fn transform_location_link_for_goto(
    mut link: LocationLink,
    request_virtual_uri: &str,
    host_uri: &Uri,
    offset: &RegionOffset,
) -> LocationLink {
    if let Some(ref mut origin_range) = link.origin_selection_range {
        translate_virtual_range_to_host(origin_range, offset);
    }
    let uri_str = link.target_uri.as_str();

    // Case 1: NOT a virtual URI (real file reference) → preserve as-is
    if !VirtualDocumentUri::is_virtual_uri(uri_str) {
        return link;
    }

    // Case 2: Same virtual URI as request → use request's context
    if uri_str == request_virtual_uri {
        link.target_uri = host_uri.clone();
        translate_contained_ranges_to_host(
            &mut link.target_range,
            &mut link.target_selection_range,
            offset,
        );
        return link;
    }

    // Case 3: Different virtual URI (cross-region) → verbatim target; the LSP
    // layer resolves that region's own offset.
    link
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::lsp::bridge::test_logging::captured_warnings_for;

    use super::*;

    /// Through a prepared document whose lines are dedented, a target range
    /// ending at a line's start maps before its indentation, while an empty
    /// selection there maps after it: the selection is clamped back into the
    /// target range, as LSP requires.
    #[test]
    fn a_prepared_links_target_selection_stays_inside_its_target_range() {
        let virtual_text = "  a\n  b\n";
        let answer = serde_json::from_value(serde_json::json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""},
            {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let map = crate::lsp::bridge::protocol::apply_prepare_result(
            virtual_text,
            &crate::lsp::bridge::protocol::VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap()
        .map;
        let offset = RegionOffset::new(0, 0).with_prepared(map);
        let virtual_uri = "file:///project/kakehashi-virtual-uri-region-0.lua";
        let response = json!({ "jsonrpc": "2.0", "id": 1, "result": [{
            "targetUri": virtual_uri,
            "targetRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 1, "character": 0 } },
            "targetSelectionRange": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 0 } }
        }]});
        let links = transform_goto_response_to_host(
            response,
            virtual_uri,
            &"file:///project/host.md".parse().unwrap(),
            &offset,
        )
        .unwrap();
        let link = &links[0];
        assert!(
            link.target_selection_range.start >= link.target_range.start,
            "{link:?}"
        );
        assert!(
            link.target_selection_range.end <= link.target_range.end,
            "{link:?}"
        );
    }

    #[test]
    fn goto_response_warns_on_malformed_success_result() {
        let warnings = captured_warnings_for(|| {
            let response = json!({
                "jsonrpc": "2.0",
                "id": 42,
                "result": "not a goto result"
            });

            let transformed = transform_goto_response_to_host(
                response,
                "file:///project/kakehashi-virtual-uri-region-0.lua",
                &"file:///project/host.lua".parse().unwrap(),
                &RegionOffset::new(5, 0),
            );

            assert!(transformed.is_none());
        });

        assert!(
            warnings.iter().any(|message| {
                message.contains("kakehashi::bridge")
                    && message.contains(
                        "goto response did not match Location | Location[] | LocationLink[]",
                    )
            }),
            "expected malformed goto response warning, got {warnings:?}"
        );
    }

    #[test]
    fn goto_response_warns_on_missing_result_success() {
        let warnings = captured_warnings_for(|| {
            let response = json!({
                "jsonrpc": "2.0",
                "id": 42
            });

            let transformed = transform_goto_response_to_host(
                response,
                "file:///project/kakehashi-virtual-uri-region-0.lua",
                &"file:///project/host.lua".parse().unwrap(),
                &RegionOffset::new(5, 0),
            );

            assert!(transformed.is_none());
        });

        assert!(
            warnings.iter().any(|message| {
                message.contains("kakehashi::bridge")
                    && message.contains(
                        "goto response is missing result without a JSON-RPC error (protocol violation)",
                    )
            }),
            "expected missing-result goto response warning, got {warnings:?}"
        );
    }
}
