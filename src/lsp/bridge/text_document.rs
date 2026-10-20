//! Text document request handlers for bridge connections.
//!
//! This module provides LSP text document request functionality (hover, completion, etc.)
//! for downstream language servers via the bridge architecture.
//!
//! The structure mirrors `lsp_impl/text_document/` for consistency.

mod call_hierarchy;
mod code_action;
mod code_lens;
pub(crate) use call_hierarchy::{
    CallHierarchyDocumentRevision, CallHierarchyEnvelope, envelope_host_call_hierarchy_items,
    extract_call_hierarchy_envelope,
};
mod color_presentation;

#[cfg(test)]
pub(crate) use code_action::prepared_map_refusal_for_test;
pub(crate) use code_action::{
    CodeActionEnvelope, UpstreamCodeActionCaps, bridge_code_actions, extract_code_action_envelope,
    parse_code_actions_leniently, refused_by_prepared_map,
};
pub(crate) use code_lens::{envelope_host_code_lenses, extract_code_lens_envelope};
mod completion;
pub(crate) use completion::{
    EnvelopeOffset, KakehashiEnvelope, bridge_host_completion_items, extract_envelope,
};
pub(super) mod completion_item;
mod declaration;
mod definition;
mod diagnostic;
mod did_change;
mod did_close;
mod did_open;
pub(crate) use did_open::{OpenExpectation, OpenOutcome, OpenRevision};
mod document_color;
mod document_highlight;
mod document_link;
pub(crate) use document_link::{envelope_host_document_links, extract_document_link_envelope};
mod document_symbol;
mod folding_range;
mod formatting;
pub(super) mod host;
mod hover;
pub(crate) use hover::WireHover;
mod implementation;
mod inlay_hint;
pub(crate) use inlay_hint::{
    InlayHintDocumentRevision, InlayHintEnvelope, envelope_host_inlay_hints,
    extract_inlay_hint_envelope,
};
mod linked_editing_range;
mod moniker;
mod on_type_formatting;
mod prepare_rename;
pub(in crate::lsp::bridge) mod publish_diagnostics;
mod range_formatting;
mod references;
mod rename;
mod save;
mod signature_help;
mod snippet;
#[cfg(test)]
pub(in crate::lsp::bridge) mod test_helpers;
mod type_definition;
mod type_hierarchy;
pub(crate) use type_hierarchy::{
    TypeHierarchyDocumentRevision, TypeHierarchyEnvelope, envelope_host_type_hierarchy_items,
    extract_type_hierarchy_envelope, parse_type_hierarchy_items,
};

/// Drop an item's additional edits whole unless they were `kept` with its
/// main edit and every one is safe in the injection region
/// (`text_edit_safe_in_region`). ALL-OR-NOTHING: the array can carry paired
/// halves of one operation (a deletion plus a reinsertion), so stripping
/// only the unsafe member could apply half and lose content. The item is
/// kept: its main edit still applies, though possibly semantically
/// incomplete (e.g. without its auto-import) — availability over fidelity,
/// never corruption. `Some(count)` of the edits dropped, for the caller to
/// log.
fn keep_additional_edits_if_safe(
    additional: &mut Option<Vec<tower_lsp_server::ls_types::TextEdit>>,
    kept: bool,
    offset: &super::protocol::RegionOffset,
    region_end: tower_lsp_server::ls_types::Position,
) -> Option<usize> {
    let edits = additional.as_ref()?;
    if kept
        && edits
            .iter()
            .all(|edit| super::protocol::text_edit_safe_in_region(edit, offset, region_end))
    {
        return None;
    }
    let dropped = edits.len();
    *additional = None;
    Some(dropped)
}

/// [`keep_additional_edits_if_safe`] for edits the editor applies as written
/// (a completion item's): each is placed behind the region's line prefixes
/// (`place_text_edits_in_region`), and the set is dropped whole when one
/// cannot be.
fn keep_additional_edits_if_placed(
    additional: &mut Option<Vec<tower_lsp_server::ls_types::TextEdit>>,
    kept: bool,
    offset: &super::protocol::RegionOffset,
    region_end: tower_lsp_server::ls_types::Position,
) -> Option<usize> {
    let edits = additional.as_mut()?;
    if kept
        && super::protocol::place_text_edits_in_region(edits.iter_mut(), offset, region_end).is_ok()
    {
        return None;
    }
    let dropped = edits.len();
    *additional = None;
    Some(dropped)
}
