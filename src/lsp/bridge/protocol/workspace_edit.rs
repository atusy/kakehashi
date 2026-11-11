//! WorkspaceEdit coordinate transformation from virtual to host documents.
//!
//! Shared by the response paths that carry a `WorkspaceEdit` produced against
//! a virtual document: rename, codeAction, and workspace/applyEdit (#568).
//! Per LSP spec a WorkspaceEdit may carry edits via `changes` (URI→TextEdit
//! map) or `documentChanges`; both are handled.
//!
//! codeAction, rename, and applyEdit all go through
//! [`transform_workspace_edit_into_region`], which also holds every edit of
//! the host document to the injection region: inside it
//! ([`workspace_edit_within_region`]) and keeping its lines' host prefixes
//! ([`workspace_edit_preserves_line_prefixes`],
//! [`place_text_edits_in_region`]).

use std::collections::HashMap;

use tower_lsp_server::ls_types::{
    AnnotatedTextEdit, DocumentChangeOperation, DocumentChanges, OneOf, Position, Range,
    ResourceOp, TextDocumentEdit, TextEdit, Uri, WorkspaceEdit,
};

use super::line_prefixes::LinePrefixes;
use super::prepare::EditMode;
use super::translation::{
    RegionOffset, prepared_region_host_span, translate_virtual_range_to_host,
    translate_virtual_replayed_edits_to_host, translate_virtual_text_edits_to_host,
};
use super::virtual_uri::VirtualDocumentUri;

/// Transform a WorkspaceEdit in place from virtual to host document
/// coordinates, holding every edit of the host document to the injection
/// region.
///
/// For text edits: real-file URIs pass through, the request's own virtual URI
/// is re-keyed to the host URI (ranges translated, stale virtual-doc versions
/// dropped), and other (cross-region) virtual URIs are filtered out.
///
/// The request's own edits are placed in the region
/// ([`place_text_edits_in_region`]): one that adds or joins lines behind host
/// line prefixes is given those prefixes. That reads the edits against the
/// document as it stands, and against each other, so it is done only when
/// they are all the edit holds for the document, in one array. Spread over
/// several `TextDocumentEdit`s, which apply one after another, they are only
/// checked; so they are beside edits the server addressed to the host
/// document itself, which they would share an array or a sequence with, and
/// beside a file operation, which may leave another document under that URI.
/// Such a host-addressed edit is only ever checked
/// ([`workspace_edit_within_region`],
/// [`workspace_edit_preserves_line_prefixes`]): it is in host coordinates
/// already and relayed verbatim — the server wrote its text against the
/// host, and nothing tells whether that text carries the prefixes. Edits of
/// other real files keep their own extents.
///
/// On `Err` the edit may be half transformed: the caller must discard it
/// whole, never apply what is left. [`RegionEditRefusal::VirtualFileOperation`]
/// is a file operation (create/rename/delete) on a virtual URI: the spec
/// applies `documentChanges` in order, so dropping just the op (e.g. a
/// virtual→real rename) would misdirect later edits at an unrelated existing
/// file.
pub(crate) fn transform_workspace_edit_into_region(
    edit: &mut WorkspaceEdit,
    request_virtual_uri: &str,
    host_uri: &Uri,
    offset: &RegionOffset,
    region_end: Position,
) -> Result<(), RegionEditRefusal> {
    if let Some(DocumentChanges::Operations(ops)) = &edit.document_changes {
        let has_virtual_file_op = ops.iter().any(|op| match op {
            DocumentChangeOperation::Op(op) => !resource_op_targets_real_files_only(op),
            DocumentChangeOperation::Edit(_) => false,
        });
        if has_virtual_file_op {
            return Err(RegionEditRefusal::VirtualFileOperation);
        }
    }

    // Before the request's own edits are re-keyed to it, the host URI holds
    // only what the server addressed to the host document itself.
    if !workspace_edit_within_region(edit, host_uri, offset, region_end) {
        return Err(RegionEditRefusal::OutsideRegion);
    }
    if !workspace_edit_preserves_line_prefixes(edit, host_uri, offset, region_end) {
        return Err(RegionEditRefusal::BreaksLinePrefixes);
    }

    if offset.prepared().is_some() {
        return transform_prepared_workspace_edit(
            edit,
            request_virtual_uri,
            host_uri,
            offset,
            region_end,
        );
    }

    // Asked before the transform re-keys anything: afterwards the two kinds
    // share the host URI.
    let placement = Placement {
        offset,
        region_end,
        one_array: is_one_array_for(edit, [request_virtual_uri, host_uri.as_str()]),
    };
    transform_edits(edit, request_virtual_uri, host_uri, &mut Ranges(placement))
}

/// How the request's virtual document's edits are held to the region once
/// in host coordinates: placed ([`place_text_edits_in_region`]) where they
/// are all the edit holds for the document, in one array; only checked
/// otherwise.
struct Placement<'a> {
    offset: &'a RegionOffset,
    region_end: Position,
    one_array: bool,
}

impl Placement<'_> {
    fn hold(&self, edits: Vec<&mut TextEdit>) -> Result<(), RegionEditRefusal> {
        if self.one_array {
            place_text_edits_in_region(edits, self.offset, self.region_end)
        } else if !edits
            .iter()
            .all(|e| range_within_region(&e.range, self.offset, self.region_end))
        {
            Err(RegionEditRefusal::OutsideRegion)
        } else if !edits
            .iter()
            .all(|e| stands_as_written(e, self.offset, self.region_end))
        {
            Err(RegionEditRefusal::BreaksLinePrefixes)
        } else {
            Ok(())
        }
    }
}

/// The text edits of a `documentChanges` entry, annotated or not.
fn entry_text_edits(
    edits: &mut [OneOf<TextEdit, AnnotatedTextEdit>],
) -> impl Iterator<Item = &mut TextEdit> {
    edits.iter_mut().map(|one_of| match one_of {
        OneOf::Left(text_edit) => text_edit,
        OneOf::Right(annotated_edit) => &mut annotated_edit.text_edit,
    })
}

/// How the request's virtual document's edits translate to the host and are
/// held to the region (see [`transform_edits`]); `Err` refuses the whole
/// edit.
trait EditTranslation {
    /// A `changes` entry's edits.
    fn edits(&mut self, edits: &mut Vec<TextEdit>) -> Result<(), RegionEditRefusal>;
    /// A `documentChanges` entry's edits, annotated or not.
    fn entry(
        &mut self,
        edits: &mut Vec<OneOf<TextEdit, AnnotatedTextEdit>>,
    ) -> Result<(), RegionEditRefusal>;
}

/// An unprepared document's edits: each range translated on its own, in
/// place, then held to the region.
struct Ranges<'a>(Placement<'a>);

impl EditTranslation for Ranges<'_> {
    fn edits(&mut self, edits: &mut Vec<TextEdit>) -> Result<(), RegionEditRefusal> {
        for edit in edits.iter_mut() {
            translate_virtual_range_to_host(&mut edit.range, self.0.offset);
        }
        self.0.hold(edits.iter_mut().collect())
    }

    fn entry(
        &mut self,
        edits: &mut Vec<OneOf<TextEdit, AnnotatedTextEdit>>,
    ) -> Result<(), RegionEditRefusal> {
        for text_edit in entry_text_edits(edits) {
            translate_virtual_range_to_host(&mut text_edit.range, self.0.offset);
        }
        self.0.hold(entry_text_edits(edits).collect())
    }
}

/// A prepared document's edits: one set the client applies together,
/// replayed through its map ([`translate_virtual_replayed_edits_to_host`]).
/// An entry holding annotated edits, which must keep their identity, is
/// taken only where replaying maps one for each (every edit within one
/// line, apart from the others: [`EditMode::InLine`]); one whose edits add,
/// remove or rewrite lines is refused, since no edit of a replayed group
/// is any one of them. Then held to the region as on any document.
struct Replayed<'a> {
    placement: Placement<'a>,
    /// The host ranges the `changes` form's mapped edits came out at.
    mapped_changes: Vec<Range>,
}

impl EditTranslation for Replayed<'_> {
    fn edits(&mut self, edits: &mut Vec<TextEdit>) -> Result<(), RegionEditRefusal> {
        if !translate_virtual_replayed_edits_to_host(edits, self.placement.offset) {
            return Err(RegionEditRefusal::Unmappable);
        }
        self.placement.hold(edits.iter_mut().collect())?;
        self.mapped_changes
            .extend(edits.iter().map(|edit| edit.range));
        Ok(())
    }

    fn entry(
        &mut self,
        edits: &mut Vec<OneOf<TextEdit, AnnotatedTextEdit>>,
    ) -> Result<(), RegionEditRefusal> {
        let mapped = if edits.iter().all(|one_of| matches!(one_of, OneOf::Left(_))) {
            let mut plain: Vec<TextEdit> = std::mem::take(edits)
                .into_iter()
                .filter_map(|one_of| match one_of {
                    OneOf::Left(text_edit) => Some(text_edit),
                    OneOf::Right(_) => None,
                })
                .collect();
            let mapped =
                translate_virtual_replayed_edits_to_host(&mut plain, self.placement.offset);
            *edits = plain.into_iter().map(OneOf::Left).collect();
            mapped
        } else {
            let mut plain: Vec<TextEdit> = entry_text_edits(edits).map(|e| e.clone()).collect();
            let mapped = translate_virtual_text_edits_to_host(
                &mut plain,
                self.placement.offset,
                EditMode::InLine,
            );
            if mapped {
                for (text_edit, mapped_edit) in entry_text_edits(edits).zip(plain) {
                    *text_edit = mapped_edit;
                }
            }
            mapped
        };
        if !mapped {
            return Err(RegionEditRefusal::Unmappable);
        }
        self.placement.hold(entry_text_edits(edits).collect())
    }
}

/// Re-key the request's virtual document's edits to `host_uri`, `map`
/// translating them and holding them to the region (its first refusal
/// refuses the whole edit), keep real-file URIs' as they are, and drop
/// other (cross-region) virtual URIs': in the `changes` map, and in
/// `documentChanges`, where the virtual document's entries also lose their
/// version, which counted the virtual document.
fn transform_edits(
    edit: &mut WorkspaceEdit,
    request_virtual_uri: &str,
    host_uri: &Uri,
    map: &mut impl EditTranslation,
) -> Result<(), RegionEditRefusal> {
    let mut refusal = None;
    // Transform changes map: { [uri: string]: TextEdit[] }
    if let Some(changes) = &mut edit.changes {
        transform_changes_map(changes, request_virtual_uri, host_uri, map, &mut refusal);
    }

    // Transform documentChanges array
    if let Some(doc_changes) = &mut edit.document_changes {
        transform_document_changes(
            doc_changes,
            request_virtual_uri,
            host_uri,
            map,
            &mut refusal,
        );
    }

    refusal.map_or(Ok(()), Err)
}

/// Whether `edit` holds a single array of text edits for the document the
/// `uris` name, and no file operation. An empty array holds none.
fn is_one_array_for(edit: &WorkspaceEdit, uris: [&str; 2]) -> bool {
    let holds_edits =
        |uri: &Uri, is_empty: bool| !is_empty && uris.iter().any(|named| uri.as_str() == *named);
    let in_changes = edit
        .changes
        .iter()
        .flatten()
        .filter(|(uri, edits)| holds_edits(uri, edits.is_empty()))
        .count();
    let in_document_changes = match &edit.document_changes {
        None => 0,
        Some(DocumentChanges::Edits(edits)) => edits
            .iter()
            .filter(|e| holds_edits(&e.text_document.uri, e.edits.is_empty()))
            .count(),
        Some(DocumentChanges::Operations(_)) => return false,
    };
    in_changes + in_document_changes == 1
}

/// [`transform_workspace_edit_into_region`] for a prepared document: the
/// request's virtual document's edits go back through the prepared map as
/// one set the client applies together ([`Replayed`]), re-keyed to the
/// host URI and held to the region as on any document.
/// [`RegionEditRefusal::Unmappable`] — the whole edit refused — when a set
/// is refused, or when the edit cannot be read as one set of host edits
/// ([`RegionEditRefusal::DirectHostEditInRegion`] for the first case below):
///
/// - an edit made to the host URI directly reaches into the region's host
///   text (meeting it at an edge is not reaching in): it never went through
///   the map, so nothing keeps it off the text the prepared document hides
///   (its deleted edge lines, the indentation the peer removed), nor tells
///   which text it was computed on;
/// - `documentChanges` holds more than one entry with edits for the virtual
///   document, or one besides another with edits for the host URI: entries
///   apply in order, each to the text the ones before it left, while every
///   edit of the region maps through its map as the server's text was.
///
/// The region's mapped edits and the host URI's direct ones never overlap:
/// those reaching into the region are refused, and mapped ones stay inside
/// it, so the two can at most meet at its edges; where one inserts at the
/// other's start there, in `changes` (one set, whose order there no edit
/// states), the edit is refused too.
fn transform_prepared_workspace_edit(
    edit: &mut WorkspaceEdit,
    request_virtual_uri: &str,
    host_uri: &Uri,
    offset: &RegionOffset,
    region_end: Position,
) -> Result<(), RegionEditRefusal> {
    // The region's host span, read only for an edit holding edits to the
    // host URI directly: most hold none.
    let region = std::cell::OnceCell::new();
    let reaches_in = |range: &Range| {
        let Some(region) = region.get_or_init(|| prepared_region_host_span(offset)) else {
            return true;
        };
        if range.start == range.end {
            region.start < range.start && range.start < region.end
        } else {
            range.start < region.end && region.start < range.end
        }
    };
    let entries: Vec<&TextDocumentEdit> = match &edit.document_changes {
        None => Vec::new(),
        Some(DocumentChanges::Edits(edits)) => edits.iter().collect(),
        Some(DocumentChanges::Operations(ops)) => ops
            .iter()
            .filter_map(|op| match op {
                DocumentChangeOperation::Edit(edit) => Some(edit),
                DocumentChangeOperation::Op(_) => None,
            })
            .collect(),
    };
    let direct = edit
        .changes
        .as_ref()
        .and_then(|changes| changes.get(host_uri))
        .into_iter()
        .flatten()
        .map(|edit| &edit.range)
        .chain(
            entries
                .iter()
                .filter(|entry| entry.text_document.uri == *host_uri)
                .flat_map(|entry| entry.edits.iter().map(edit_range)),
        );
    if direct.into_iter().any(reaches_in) {
        return Err(RegionEditRefusal::DirectHostEditInRegion);
    }
    let with_edits = |uri: &str| {
        entries
            .iter()
            .filter(|entry| entry.text_document.uri.as_str() == uri && !entry.edits.is_empty())
            .count()
    };
    let region_entries = with_edits(request_virtual_uri);
    if region_entries > 1 || region_entries == 1 && with_edits(host_uri.as_str()) > 0 {
        return Err(RegionEditRefusal::Unmappable);
    }

    // Asked before anything is re-keyed, as on a document as is.
    let placement = Placement {
        offset,
        region_end,
        one_array: is_one_array_for(edit, [request_virtual_uri, host_uri.as_str()]),
    };
    let direct_changes: Vec<Range> = edit
        .changes
        .as_ref()
        .and_then(|changes| changes.get(host_uri))
        .into_iter()
        .flatten()
        .map(|edit| edit.range)
        .collect();
    let mut replayed = Replayed {
        placement,
        mapped_changes: Vec::new(),
    };
    transform_edits(edit, request_virtual_uri, host_uri, &mut replayed)?;
    // In `changes` the host's own edits and the mapped ones are one set,
    // applied in no order the set states where two share a start and one
    // inserts there (several insertions, or an insertion and a replacement
    // at one place): a direct and a mapped one so meeting at the region's
    // edge would leave the order of their text to the client. One ending
    // where the other starts is ordered by the text itself.
    let inserts_at = |insertion: &Range, other: &Range| {
        insertion.start == insertion.end && insertion.start == other.start
    };
    if direct_changes.iter().any(|direct| {
        replayed
            .mapped_changes
            .iter()
            .any(|mapped| inserts_at(direct, mapped) || inserts_at(mapped, direct))
    }) {
        return Err(RegionEditRefusal::Unmappable);
    }
    Ok(())
}

/// An edit's range, annotated or not.
fn edit_range(one_of: &OneOf<TextEdit, AnnotatedTextEdit>) -> &Range {
    match one_of {
        OneOf::Left(text_edit) => &text_edit.range,
        OneOf::Right(annotated) => &annotated.text_edit.range,
    }
}

/// Whether a `WorkspaceEdit` contains at least one actual change.
///
/// Empty `changes` maps, empty edit vectors, and empty `documentChanges` are
/// no-ops and must not win preferred fan-in over another server or layer that
/// can return real edits. Resource operations count as changes.
pub(crate) fn workspace_edit_has_effect(edit: &WorkspaceEdit) -> bool {
    let changes_has_edit = edit
        .changes
        .as_ref()
        .is_some_and(|changes| changes.values().any(|edits| !edits.is_empty()));
    let doc_changes_has_edit = match &edit.document_changes {
        None => false,
        Some(DocumentChanges::Edits(edits)) => edits.iter().any(|e| !e.edits.is_empty()),
        Some(DocumentChanges::Operations(ops)) => ops.iter().any(|op| match op {
            DocumentChangeOperation::Edit(e) => !e.edits.is_empty(),
            DocumentChangeOperation::Op(_) => true,
        }),
    };
    changes_has_edit || doc_changes_has_edit
}

/// Transform the `changes` map in a WorkspaceEdit.
///
/// Re-keys virtual URIs to host URI and transforms TextEdit ranges.
/// Cross-region virtual URIs are removed entirely.
fn transform_changes_map(
    changes: &mut HashMap<Uri, Vec<TextEdit>>,
    request_virtual_uri: &str,
    host_uri: &Uri,
    map: &mut impl EditTranslation,
    refusal: &mut Option<RegionEditRefusal>,
) {
    // Filter and translate in one allocation-free pass, extracting the
    // request's own edits for re-keying afterwards (keys can't change in place).
    let mut rekeyed_edits: Option<Vec<TextEdit>> = None;
    changes.retain(|key, edits| {
        let uri_str = key.as_str();

        // Case 1: Real file URI → keep as-is
        if !VirtualDocumentUri::is_virtual_uri(uri_str) {
            return true;
        }

        // Case 2: Same virtual URI → transform ranges, re-key to host URI
        if uri_str == request_virtual_uri {
            if let Err(refused) = map.edits(edits) {
                refusal.get_or_insert(refused);
            }
            rekeyed_edits = Some(std::mem::take(edits));
            return false;
        }

        // Case 3: Different virtual URI (cross-region) → filter out
        false
    });

    if let Some(edits) = rekeyed_edits {
        // get_mut before insert: clone the host key only on the miss path.
        if let Some(existing) = changes.get_mut(host_uri) {
            existing.extend(edits);
        } else {
            changes.insert(host_uri.clone(), edits);
        }
    }
}

/// Transform the `documentChanges` array in a WorkspaceEdit.
///
/// Handles both `Edits(Vec<TextDocumentEdit>)` and
/// `Operations(Vec<DocumentChangeOperation>)` variants.
/// File operations (CreateFile, RenameFile, DeleteFile) are preserved as-is;
/// the caller has already rejected edits whose file ops reference virtual
/// URIs.
fn transform_document_changes(
    doc_changes: &mut DocumentChanges,
    request_virtual_uri: &str,
    host_uri: &Uri,
    map: &mut impl EditTranslation,
    refusal: &mut Option<RegionEditRefusal>,
) {
    match doc_changes {
        DocumentChanges::Edits(edits) => {
            edits.retain_mut(|edit| {
                transform_text_document_edit(edit, request_virtual_uri, host_uri, map, refusal)
            });
        }
        DocumentChanges::Operations(ops) => {
            ops.retain_mut(|op| match op {
                DocumentChangeOperation::Edit(edit) => {
                    transform_text_document_edit(edit, request_virtual_uri, host_uri, map, refusal)
                }
                DocumentChangeOperation::Op(_) => true, // Pre-validated real-file ops
            });
        }
    }
}

/// Whether a file operation references only real (non-virtual) URIs.
fn resource_op_targets_real_files_only(op: &ResourceOp) -> bool {
    match op {
        ResourceOp::Create(create) => !VirtualDocumentUri::is_virtual_uri(create.uri.as_str()),
        ResourceOp::Rename(rename) => {
            !VirtualDocumentUri::is_virtual_uri(rename.old_uri.as_str())
                && !VirtualDocumentUri::is_virtual_uri(rename.new_uri.as_str())
        }
        ResourceOp::Delete(delete) => !VirtualDocumentUri::is_virtual_uri(delete.uri.as_str()),
    }
}

/// Transform a single TextDocumentEdit's URI and edit ranges.
///
/// Returns `true` if the edit should be kept, `false` if it should be filtered out.
/// `map` translates the edits (`refusal` taking its first refusal).
fn transform_text_document_edit(
    edit: &mut TextDocumentEdit,
    request_virtual_uri: &str,
    host_uri: &Uri,
    map: &mut impl EditTranslation,
    refusal: &mut Option<RegionEditRefusal>,
) -> bool {
    let uri_str = edit.text_document.uri.as_str();

    // Case 1: Real file URI → keep as-is
    if !VirtualDocumentUri::is_virtual_uri(uri_str) {
        return true;
    }

    // Case 2: Same virtual URI → transform
    if uri_str == request_virtual_uri {
        edit.text_document.uri = host_uri.clone();
        // The version counted the virtual document; against the host URI it
        // would make clients reject the edit as stale.
        edit.text_document.version = None;
        if let Err(refused) = map.entry(&mut edit.edits) {
            refusal.get_or_insert(refused);
        }
        return true;
    }

    // Case 3: Cross-region → filter out
    false
}

/// Null every `TextDocumentEdit.version` in an editor-ward `WorkspaceEdit`.
///
/// A bridged downstream's document versions live in the BRIDGE's version
/// space (each connection's didOpen starts its own counter at 1), not the
/// editor's. Relaying a versioned `documentChanges` edit verbatim makes
/// version-checking editors (e.g. Neovim's `apply_text_document_edit`) skip
/// the edit as stale. `version: null` means "apply without a version check"
/// per spec — the same treatment the virtual→host transform gives the
/// request's own document. Call at every editor-ward relay boundary
/// (applyEdit forward, host-layer rename/codeAction results).
///
/// Deliberately erase-without-validate HERE: the version was never a working
/// cross-boundary protection (the spaces differ, so pre-strip it rejected
/// EVERYTHING), and the majority shape (`changes` map) carries no version at
/// all. On the applyEdit path, versioned VIRTUAL-document edits are validated
/// against the version last sent to the connection BEFORE this strip runs (see
/// `ApplyEditTranslator::validate_virtual_document_versions`), so the erase
/// only ever launders a version the bridge has confirmed current. What
/// remains unvalidated is real-file versions (see the applyEdit translation
/// module docs for that decision) and the host-layer rename/codeAction relay
/// paths, where the guards are COORDINATE validity (region freshness + region
/// bounds), not content freshness: an action whose edit aged in the editor's
/// menu while the user kept typing applies unconditionally, versioned shape
/// or not. A translated applyEdit names the editor's version instead; doing the
/// same for edits in answers is follow-up hardening.
pub(crate) fn strip_bridge_local_versions(edit: &mut WorkspaceEdit) {
    let Some(doc_changes) = &mut edit.document_changes else {
        return;
    };
    let strip = |e: &mut TextDocumentEdit| e.text_document.version = None;
    match doc_changes {
        DocumentChanges::Edits(edits) => edits.iter_mut().for_each(strip),
        DocumentChanges::Operations(ops) => ops
            .iter_mut()
            .filter_map(|op| match op {
                DocumentChangeOperation::Edit(e) => Some(e),
                DocumentChangeOperation::Op(_) => None,
            })
            .for_each(strip),
    }
}

/// An injection region's end-of-content in host coordinates: the position
/// one past the last character of its `virtual_content` — itself a valid LSP
/// position (the virtual document's EOF). Consumers compare against it
/// INCLUSIVELY (`<=`): the position-precise (line AND column) upper bound for
/// [`workspace_edit_within_region`] edit containment and for
/// position-request dispatch (`host_position_within_region_bounds`).
pub(crate) fn region_host_end(virtual_content: &str, offset: &RegionOffset) -> Position {
    let mut end = crate::text::PositionMapper::new(virtual_content)
        .byte_to_position(virtual_content.len())
        .unwrap_or(Position {
            line: 0,
            character: 0,
        });
    super::translation::translate_virtual_position_to_host(&mut end, offset);
    end
}

/// Whether every text edit targeting `host_uri` in a HOST-coordinate
/// `WorkspaceEdit` is CONTAINED in the injection region — bounded above by
/// `region_end` and below, PER LINE, by the region's line offset (`offset`).
///
/// Call this on host-coordinate edits ([`transform_workspace_edit_into_region`]
/// does, for the edits a server addressed to the host document itself). Two
/// escape vectors:
/// - a position PAST `region_end`: a stale/malformed downstream edit whose
///   virtual range runs beyond the (possibly shrunk) region content translates
///   to a plausible host range AFTER the fence — into unrelated host text.
/// - a position BELOW the region's per-line floor: virtual→host translation is
///   additive (`translate_virtual_position_to_host` adds the start line and the
///   line's column offset), so a *translated* position on virtual line `k`
///   lands at host column `>= column_for_line(k)` — the floor, with equality at
///   virtual column 0. But an edit already keyed to `host_uri` passes through
///   the transform verbatim (real-file URIs are kept), so a host-URI edit could
///   reach host text above the region OR into a line's prefix (e.g. a
///   blockquote `> ` before the injected content on any line). The per-line
///   floor rejects those and NEVER a legitimate translated edit.
///
/// Note: a single contiguous multi-line range inherently spans intermediate
/// lines' prefixes — that's equally true of a legitimate translated multi-line
/// edit, so only the range ENDPOINTS are floored, not every intermediate line.
///
/// Callers must REJECT, never clamp: applyEdit answers `applied: false`,
/// codeAction/resolve disables the action. Only `host_uri`'s edits are
/// region-bounded; edits to OTHER real files keep their own extents (a
/// downstream editing a genuinely different real file is a feature, not
/// corruption), and host-URI file operations (create/rename/delete) are out of
/// scope here — the transform already rejects *virtual*-URI file ops.
fn workspace_edit_within_region(
    edit: &WorkspaceEdit,
    host_uri: &Uri,
    offset: &RegionOffset,
    region_end: Position,
) -> bool {
    host_uri_text_edits_all(edit, host_uri, |e| {
        range_within_region(&e.range, offset, region_end)
    })
}

/// Whether a single already-host-translated range — a text edit's, or one
/// the editor replaces itself — stays inside the region (see
/// [`workspace_edit_within_region`]). Response transforms use this to
/// reject a downstream range that — via a stale/malformed virtual range —
/// lands past the region's content end (the closing fence, or the rest of an
/// inline region's host line), which range translation alone cannot prevent.
fn range_within_region(range: &Range, offset: &RegionOffset, region_end: Position) -> bool {
    // A REVERSED range (start after end) is malformed; some clients would
    // normalize it by swapping, turning it into an edit the checks below (and
    // the prefix/boundary rules, which assume start <= end) never inspected —
    // reject it outright.
    if position_after(range.start, range.end) {
        return false;
    }
    // A host position is in-region iff it's at/after the region's start line, at
    // /after that line's column floor, and at/before the region end.
    let in_region = |p: Position| {
        p.line >= offset.line() && {
            let virtual_line = p.line - offset.line();
            p.character >= offset.column_for_line(virtual_line) && !position_after(p, region_end)
        }
    };
    in_region(range.start) && in_region(range.end)
}

/// Combined per-edit safety check for response transforms: an
/// already-host-translated edit is safe iff it stays inside the region AND
/// preserves its structure (per-line prefixes and the newline separating
/// content from the closing fence). Range translation guarantees the
/// start bound, but not the end: a stale/oversized downstream range still
/// translates to a host range that overruns the closing fence (or the rest of
/// an inline region's host line), so containment must be checked explicitly.
///
/// This only checks. It is for edits the editor does not apply as written —
/// a completion item's own insertion, whose later lines the editor indents —
/// where an edit that breaks a prefix cannot be rewritten into one that
/// keeps it. Edits applied as written go through
/// [`place_text_edits_in_region`] instead, but for a color presentation's,
/// which are only checked.
pub(crate) fn text_edit_safe_in_region(
    e: &TextEdit,
    offset: &RegionOffset,
    region_end: Position,
) -> bool {
    range_within_region(&e.range, offset, region_end)
        && text_edit_preserves_line_prefixes(e, offset, region_end)
}

/// Whether a host-translated range the editor replaces with text of its own
/// — a linked editing range, a rename selection — is safe to hand over.
/// Nothing is applied through the bridge, so it cannot rewrite the range or
/// check the text that replaces it: the range must stay inside the region
/// ([`range_within_region`]), take no host prefix with it
/// ([`range_crosses_line_prefixes`]), and end before the closing fence's
/// row, or it is declined, never clamped.
pub(crate) fn range_safe_in_region(
    range: &Range,
    offset: &RegionOffset,
    region_end: Position,
) -> bool {
    // A region ending at column 0 (content ending with a line break, or
    // none) ends where the closing fence's row begins. Text typed over a
    // range reaching that point ends without a line break and joins the row
    // to the content ("y```"), even in a block without prefixes. An edit's
    // own new text can be checked for the line break
    // (`text_edit_preserves_line_prefixes`); the editor's cannot. An
    // unclosed block at the end of the document has no such row, but the
    // offsets cannot tell it from one, so the range is declined there too,
    // as the edit check does: a block still being written loses an answer,
    // a closed one keeps its fence.
    let reaches_fence_row = region_end.character == 0 && range.end == region_end;
    range_within_region(range, offset, region_end)
        && !reaches_fence_row
        && !range_crosses_line_prefixes(range, offset, region_end)
}

/// Why an edit produced against a virtual document — a `WorkspaceEdit`, or a
/// bare array of text edits — cannot be handed to the editor as an edit of
/// the host document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegionEditRefusal {
    /// A file operation (create/rename/delete) references a virtual URI.
    VirtualFileOperation,
    /// An edit of the host document reaches outside the injection region
    /// ([`range_within_region`]).
    OutsideRegion,
    /// An edit of the host document would break the host's structure around
    /// the region — its lines' prefixes or the line break ahead of the
    /// closing fence — and cannot be given what it lacks
    /// ([`place_text_edits_in_region`]), or an edit of the whole region would
    /// overwrite text left out of it as well
    /// ([`region_replacement`](super::region_replacement)).
    BreaksLinePrefixes,
    /// An edit made to the host URI directly reaches into a prepared
    /// region (see [`transform_prepared_workspace_edit`]).
    DirectHostEditInRegion,
    /// The edits to a prepared document cannot be mapped back through it,
    /// or read as one set of host edits (see
    /// [`transform_prepared_workspace_edit`]).
    Unmappable,
}

impl std::fmt::Display for RegionEditRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::VirtualFileOperation => "the edit performs file operations on a virtual document",
            Self::OutsideRegion => "the edit extends outside the injected region",
            Self::BreaksLinePrefixes => {
                "the edit would break the host document's structure around the injected region"
            }
            Self::DirectHostEditInRegion => {
                "the edit edits the host document directly inside a prepared virtual document's region"
            }
            Self::Unmappable => {
                "the edit cannot be mapped back through the prepared virtual document it was computed on"
            }
        })
    }
}

/// [`text_edit_safe_in_region`] for a set of edits whose text the editor
/// applies verbatim — a formatting answer, an `additionalTextEdits` array,
/// the edits a `WorkspaceEdit` holds for the document: an edit that is inside
/// the region but does not stand as written ([`stands_as_written`]) — it
/// would break its lines' host prefixes, or puts text behind a blank line's
/// shorter one — is given those prefixes instead of being refused, when the
/// offset knows what they say ([`RegionOffset::line_prefixes`]).
///
/// `edits` are already translated to host coordinates, and are all read
/// against the document as it stands, as LSP reads the edits of one array.
/// On `Ok` they are safe to apply as they now are — new texts, and where
/// [`keep_line_prefixes`] says so a range's bound, may have been rewritten.
/// On `Err` the set must be dropped whole, never applied in part; edits may
/// have been rewritten by then.
///
/// Each edit gives the lines it adds their prefixes without counting on what
/// another edit does to those lines, with two exceptions: an edit that
/// completes a blank line's prefix, and one that takes a line's prefix out,
/// both count on that prefix being in the host as it is now. Such an edit
/// must be the only one of the set on its line — unless every edit there
/// inserts whole lines ahead of it, as several imports added at one place do:
/// each of them leaves the line, with its prefix, as it found it.
///
/// An edit that opens with a line break at a line's start turns the prefix
/// standing there into that of an added empty line. It is given without its
/// trailing whitespace too, by drawing the range out over it, but only where
/// no other edit is on that line, whose place the drawn range could take.
pub(crate) fn place_text_edits_in_region<'a>(
    edits: impl IntoIterator<Item = &'a mut TextEdit>,
    offset: &RegionOffset,
    region_end: Position,
) -> Result<(), RegionEditRefusal> {
    // The lines whose prefix an edit counts on, and for every edit the lines
    // it starts and ends on and whether it only inserts whole lines there.
    let mut needs_its_line = Vec::new();
    let mut touched_lines = Vec::new();
    // The edits that make an empty line of a prefix with trailing whitespace,
    // and that prefix without it.
    let mut empty_first_lines = Vec::new();
    for e in edits {
        if !range_within_region(&e.range, offset, region_end) {
            return Err(RegionEditRefusal::OutsideRegion);
        }
        let (start, end) = (e.range.start, e.range.end);
        let ends_a_line = e.new_text.ends_with(['\n', '\r'])
            && start.character == offset.column_for_line(start.line - offset.line());
        if !stands_as_written(e, offset, region_end) {
            let kept = offset
                .line_prefixes()
                .and_then(|prefixes| keep_line_prefixes(e, offset, prefixes, region_end))
                .ok_or(RegionEditRefusal::BreaksLinePrefixes)?;
            // Read off the rewritten range: one drawn out over the line's
            // prefix does not leave the line as it was.
            let inserts_whole_lines = ends_a_line && e.range.start == e.range.end;
            touched_lines.push((start.line, end.line, inserts_whole_lines));
            if kept == Kept::CountingOnItsLine {
                needs_its_line.push(start.line);
            } else if let Some(bare) = bare_prefix_to_open_with(e, offset) {
                empty_first_lines.push((e, bare));
            }
            continue;
        }
        touched_lines.push((start.line, end.line, ends_a_line && start == end));
    }
    if needs_its_line.is_empty() && empty_first_lines.is_empty() {
        return Ok(());
    }
    // How many edits are on a line, and whether all of them insert whole
    // lines there.
    let mut edits_on_line: HashMap<u32, (usize, bool)> = HashMap::new();
    for (start_line, end_line, inserts_whole_lines) in touched_lines {
        let mut touch = |line| {
            let (count, all_insert) = edits_on_line.entry(line).or_insert((0, true));
            *count += 1;
            *all_insert &= inserts_whole_lines;
        };
        touch(start_line);
        if end_line != start_line {
            touch(end_line);
        }
    }
    if needs_its_line.iter().any(|line| {
        edits_on_line
            .get(line)
            .is_some_and(|&(count, all_insert)| count > 1 && !all_insert)
    }) {
        return Err(RegionEditRefusal::BreaksLinePrefixes);
    }
    for (e, bare) in empty_first_lines {
        if edits_on_line
            .get(&e.range.start.line)
            .is_some_and(|&(count, _)| count == 1)
        {
            e.range.start.character = 0;
            e.new_text.insert_str(0, bare);
        }
    }
    Ok(())
}

/// The prefix of the line `e` starts on, without its trailing whitespace, if
/// `e` turns that line into an empty one by opening with a line break at its
/// start, and there is such whitespace to leave out.
fn bare_prefix_to_open_with<'o>(e: &TextEdit, offset: &'o RegionOffset) -> Option<&'o str> {
    let start = e.range.start;
    let line = start.line.checked_sub(offset.line())?;
    let ahead_of_text = start.character == offset.column_for_line(line);
    if !e.new_text.starts_with(['\n', '\r']) || !ahead_of_text {
        return None;
    }
    let prefixes = offset.line_prefixes()?;
    let own = prefixes
        .of_short_line(line)
        .or_else(|| prefixes.uniform())?;
    let bare = own.trim_end();
    (bare.len() < own.len()).then_some(bare)
}

/// Whether a host-translated edit of the request's own can be applied with
/// the text the server wrote: it breaks no prefix
/// ([`text_edit_preserves_line_prefixes`]) and puts nothing on a blank line
/// behind a short prefix ([`LinePrefixes::of_short_line`]). That check
/// knows widths only and lets such an edit pass, but behind a blank line's
/// prefix the text stands outside the region's container (a list item leaves
/// its blank lines without indentation) or loses a column of its own (a bare
/// `>` among lines behind `> ` takes the first space for theirs). Wherever on
/// that line the edit starts: a position past a line's end is its end.
///
/// Whitespace counts as text here: written there, it would be read as the
/// rest of the prefix. Line breaks alone do not. Without the prefixes' text
/// ([`RegionOffset::line_prefixes`]) the widths decide alone.
fn stands_as_written(e: &TextEdit, offset: &RegionOffset, region_end: Position) -> bool {
    text_edit_preserves_line_prefixes(e, offset, region_end)
        && !(e.new_text.contains(|c| !matches!(c, '\r' | '\n'))
            && e.range
                .start
                .line
                .checked_sub(offset.line())
                .zip(offset.line_prefixes())
                .is_some_and(|(line, prefixes)| prefixes.of_short_line(line).is_some()))
}

/// The edits an answer carries, as the server wrote them, set aside before
/// they are translated and placed ([`place_text_edits_in_region`]) when the
/// offset knows the region's line prefixes — the only case in which placing
/// can rewrite them. A later resolve must send them back like this
/// ([`rewritten_text_edits`]).
pub(crate) fn text_edits_as_written(
    edits: Option<&Vec<TextEdit>>,
    offset: &RegionOffset,
) -> Option<Vec<TextEdit>> {
    // The edits first: without any, the prefixes need not be read.
    let edits = edits?;
    offset.line_prefixes()?;
    Some(edits.clone())
}

/// `written` if placing the edits rewrote them rather than only translating
/// their ranges: what the envelope of the item they belong to must remember
/// for its resolve. `None` when the item keeps no edits, or keeps them as
/// plain translation would leave them.
pub(crate) fn rewritten_text_edits(
    written: Option<Vec<TextEdit>>,
    served: Option<&Vec<TextEdit>>,
    offset: &RegionOffset,
) -> Option<Vec<TextEdit>> {
    let (written, served) = (written?, served?);
    let rewritten = written.iter().zip(served).any(|(written, served)| {
        let mut range = written.range;
        translate_virtual_range_to_host(&mut range, offset);
        written.new_text != served.new_text || range != served.range
    });
    rewritten.then_some(written)
}

/// What [`keep_line_prefixes`] made of an edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// The edit stands on its own.
    Alone,
    /// The edit counts on the prefix of the line it starts on being in the
    /// host as it is now: no other edit of its set may be on that line.
    CountingOnItsLine,
}

/// Rewrite a host-translated edit that adds, joins or removes lines of a
/// line-prefixed region so that every line it leaves behind has its prefix.
/// `None` when it cannot be done; the edit is then untouched.
///
/// The range translation already put both ends behind their lines' prefixes,
/// so the host range holds the prefixes of every line after the first one it
/// spans, and they go with it. What the new text must bring back:
///
/// - **a line it adds** takes the region's prefix — the prefix of every line
///   of text. An added line left empty takes that prefix without its
///   trailing whitespace, as the host writes its own blank lines (`>` in a
///   blockquote, nothing in a list item).
/// - **the line the range ends on** takes the region's prefix like an added
///   line — unless the new text ends with a line break right at that line's
///   start. The line is then left exactly as it was: a range from an earlier
///   line is drawn back to its first column, ahead of the prefix it has, and
///   an empty one repeats that prefix behind the new text.
/// - **the line the range starts on** keeps its prefix in the host. If that
///   is a blank line's own prefix and the edit puts text there, the edit must
///   start at the line's start, and brings what is missing of the region's
///   prefix with it. A prefix that is no beginning of the region's (a tab
///   where the lines of text have spaces) is replaced: the range is drawn out
///   to the line's first column.
///
/// The line after the region's final line break — the closing fence's — is
/// not the region's to write on: the host has its own text there, behind a
/// prefix of its own. An edit reaching it must leave a line break as the last
/// thing before it. Lines it adds right there take the region's prefix from
/// their first character on, the position being ahead of any prefix. An edit
/// that removes whole lines up to it takes the first line's prefix out as
/// well: its range is drawn out to that line's first column.
fn keep_line_prefixes(
    e: &mut TextEdit,
    offset: &RegionOffset,
    prefixes: &LinePrefixes,
    region_end: Position,
) -> Option<Kept> {
    let uniform = prefixes.uniform()?;
    let blank = uniform.trim_end();
    let lead = |text: &str| if text.is_empty() { blank } else { uniform };

    let (start, end) = (e.range.start, e.range.end);
    let start_line = start.line.checked_sub(offset.line())?;
    let end_line = end.line.checked_sub(offset.line())?;
    // The region's bound keeps both ends at or before `region_end`, so a
    // position on that line is that position.
    let after_region = |position: Position| region_end.character == 0 && position == region_end;
    let at_line_start =
        |position: Position, line: u32| position.character == offset.column_for_line(line);

    let lines: Vec<_> = crate::text::lsp_lines(&e.new_text).collect();
    let (last_text, _) = lines[lines.len() - 1];
    // A lone CR ending the new text joins an LF standing right behind the
    // range into one line break, adding no line. Whether one stands there
    // is not known from the offsets, so neither is how many lines the edit
    // adds.
    if last_text.is_empty() && lines.len() > 1 && lines[lines.len() - 2].1 == "\r" {
        return None;
    }
    let mut new_text = String::with_capacity(e.new_text.len() + lines.len() * uniform.len());

    if after_region(start) {
        // Lines added between the region's last line and the host's own.
        if !last_text.is_empty() {
            return None;
        }
        for (text, line_break) in &lines[..lines.len() - 1] {
            new_text.push_str(lead(text));
            new_text.push_str(text);
            new_text.push_str(line_break);
        }
        e.new_text = new_text;
        return Some(Kept::Alone);
    }

    let mut kept = Kept::Alone;
    let (first_text, first_break) = lines[0];
    let other = prefixes
        .of_other_line(start_line)
        .filter(|_| at_line_start(start, start_line));
    let own_if_not_uniform = prefixes.of_short_line(start_line).or(other);
    let own = own_if_not_uniform.unwrap_or(uniform);
    let mut start_character = start.character;
    // Another prefix, with text about to stand behind it? When the edit joins
    // lines, the text may be what the range's last line keeps: a short
    // line's is none, any other line's is not known here and counts.
    let joins_text =
        lines.len() == 1 && end_line != start_line && prefixes.of_short_line(end_line).is_none();
    if own_if_not_uniform.is_some() && (!first_text.is_empty() || joins_text) {
        if !at_line_start(start, start_line) {
            return None;
        }
        if let Some(missing) = uniform.strip_prefix(own) {
            new_text.push_str(missing);
        } else {
            start_character = 0;
            new_text.push_str(uniform);
        }
        kept = Kept::CountingOnItsLine;
    }

    if lines.len() == 1 {
        if after_region(end) {
            // Nothing but whole lines may go from here to the region's end,
            // and their first prefix goes with them.
            if !first_text.is_empty() || !at_line_start(start, start_line) {
                return None;
            }
            e.range.start.character = 0;
            return Some(Kept::CountingOnItsLine);
        }
        new_text.push_str(first_text);
        e.new_text = new_text;
        e.range.start.character = start_character;
        return Some(kept);
    }

    new_text.push_str(first_text);
    new_text.push_str(first_break);
    for (text, line_break) in &lines[1..lines.len() - 1] {
        new_text.push_str(lead(text));
        new_text.push_str(text);
        new_text.push_str(line_break);
    }
    if after_region(end) {
        if !last_text.is_empty() {
            return None;
        }
    } else if last_text.is_empty() && at_line_start(end, end_line) {
        if end_line == start_line {
            // The range is empty, at this line's start: the line's prefix
            // stands ahead of it and now opens the first added line. What
            // was behind it needs the same prefix again.
            new_text.push_str(own);
        } else {
            e.range.end.character = 0;
        }
    } else {
        new_text.push_str(uniform);
        new_text.push_str(last_text);
    }
    e.new_text = new_text;
    e.range.start.character = start_character;
    Some(kept)
}

/// Whether every text edit targeting `host_uri` keeps the region's per-line
/// host prefixes (e.g. a blockquote's `> ` on every line) intact, and — in
/// every region shape — preserves the newline separating content from the
/// closing fence (the fence-boundary EOL rule).
///
/// This judges an edit as it is written; giving one the prefixes it lacks is
/// [`place_text_edits_in_region`]'s part. Applied as written, two edit
/// shapes would strip or omit prefixes and structurally corrupt the
/// host document (a broken blockquote un-fences the injected block):
/// - a MULTI-LINE range: the host range legitimately contains the interior/end
///   lines' prefixes, so replacing it deletes them. Unsafe iff any line after
///   the start line carries a non-zero prefix.
/// - a `newText` containing a NEWLINE: the inserted lines carry no prefix.
///   Unsafe iff the insertion point's neighborhood is prefixed (the start line
///   or the one after it has a non-zero prefix — a single-line inline/
///   blockquote region has no line after, so the start line's own offset is
///   the only signal there).
///
/// Plain fenced blocks (all-zero column offsets) are exempt from the prefix
/// rules — every edit is prefix-safe there, which keeps the common case
/// (whole-block refactors like organize-imports) working — but the
/// fence-boundary EOL rule still applies to edits reaching a character-0
/// region end. Known limitation: a CUSTOM injection query (`#offset!`) could
/// capture a column-0 same-line range with a host suffix after it; the
/// offsets cannot represent that shape (it is indistinguishable from a
/// one-line fenced block, where rejecting newlines would break
/// insertFinalNewline), and the built-in queries never produce it.
///
/// In a prefixed per-line region, the closing-fence
/// BOUNDARY row (recorded as a trailing zero entry, or falling past the array)
/// counts as prefixed, and edits touching it are rejected outright — the row's
/// real prefix is unrecorded, so even a no-newline insertion at its column 0
/// would land before the `> `. Callers must REJECT unsafe edits or place them,
/// never clamp — same contract as [`workspace_edit_within_region`]. Positions ABOVE the
/// region are this predicate's don't-care (the region bound rejects them).
fn workspace_edit_preserves_line_prefixes(
    edit: &WorkspaceEdit,
    host_uri: &Uri,
    offset: &RegionOffset,
    region_end: Position,
) -> bool {
    // In the per-line (blockquote) shape, content ending with a newline puts
    // the region end at column 0 of the NEXT host row — the closing fence,
    // whose recorded offset is 0 (`compute_line_column_offsets` leaves a
    // trailing zero for the row where the included ranges end) even though the
    // host line carries the `> ` prefix. That row is the prefixed BOUNDARY:
    // derived from the region end, not the array shape, because a trailing
    // zero entry can equally be a REAL unprefixed content row when an included
    // gap ends mid-row (region end at a non-zero character — no boundary row
    // is reachable then). Single-element arrays are the non-blockquote
    // fallback whose closing fence carries no prefix, so no boundary
    // semantics.
    //
    // The boundary row can also be the EOF row of an UNCLOSED blockquote fence
    // (no closing line exists); the offsets cannot distinguish that from the
    // closed-fence row, so the guard stays fail-closed there — rejecting a
    // boundary-touching edit in a transient malformed construct is acceptable,
    // corrupting a well-formed one is not.
    // No outer all-zero fast path: the per-edit predicate keeps its own for
    // the prefix rules, but its fence-boundary EOL rule must run even in
    // plain fenced regions (a boundary edit there can merge content into the
    // closing fence — "y```").
    host_uri_text_edits_all(edit, host_uri, |e| {
        text_edit_preserves_line_prefixes(e, offset, region_end)
    })
}

/// Per-edit form of [`workspace_edit_preserves_line_prefixes`], for response
/// shapes that carry bare `TextEdit`s rather than a `WorkspaceEdit`
/// (formatting-family responses, completion/inlayHint/colorPresentation item
/// edits). Same contract: `false` means applying the edit verbatim would
/// strip or omit the region's per-line host prefixes, or merge content into
/// the closing fence (the fence-boundary EOL rule) — callers must reject,
/// drop or place, never clamp.
fn text_edit_preserves_line_prefixes(
    e: &TextEdit,
    offset: &RegionOffset,
    region_end: Position,
) -> bool {
    // Fence-boundary EOL preservation — checked BEFORE the all-zero fast
    // path because it protects plain fenced regions too. When the region's
    // content end is the START of the closing-fence row (character 0 —
    // content ends with a newline), an edit reaching that boundary erases or
    // omits the newline separating content from fence: inserting "y" there
    // yields "y```" on the fence line. After the edit, the text before the
    // fence still ends with a newline iff the newText ends with one, or —
    // for a pure deletion — the range starts at a line start (whole trailing
    // lines removed; the preceding newline survives). Reject everything
    // else. The canonical insertFinalNewline ("\n" at the boundary) passes.
    if region_end.character == 0 && e.range.end == region_end {
        let ends_with_newline = e.new_text.ends_with('\n') || e.new_text.ends_with('\r');
        let whole_line_deletion = e.new_text.is_empty() && e.range.start.character == 0;
        if !ends_with_newline && !whole_line_deletion {
            return false;
        }
    }

    let columns = offset.columns();
    if columns.iter().all(|&column| column == 0) {
        return true;
    }
    if range_crosses_line_prefixes(&e.range, offset, region_end) {
        return false;
    }
    let start = e.range.start;
    let prefix_at = |host_line: u32| host_line_has_prefix(host_line, offset, region_end);
    // Single-element MULTI-LINE regions are exempt from the newline check:
    // later lines are designed unprefixed and line 0's region content runs
    // to end-of-line, so an inserted newline splits nothing. For a
    // SINGLE-LINE region (region end on the start line — e.g. inline code)
    // the host line continues past the region and a newline would split
    // it, so line 0's offset still rejects there.
    let newline_splits_nothing = columns.len() == 1 && region_end.line > offset.line();
    let inserts_unprefixed_line = !newline_splits_nothing
        && (e.new_text.contains('\n') || e.new_text.contains('\r'))
        && (prefix_at(start.line) || prefix_at(start.line.saturating_add(1)));
    !inserts_unprefixed_line
}

/// Whether replacing a host-translated range — an edit's, or one the editor
/// replaces itself — would consume host prefixes. The translated start is
/// already *after* its own prefix, but every following line through the end
/// counts, even when the virtual range ends at column zero: its host end is
/// after that line's prefix, and replacing up to it removes the previous
/// line's line break and the prefix both. Never clamp an unsafe range.
fn range_crosses_line_prefixes(range: &Range, offset: &RegionOffset, region_end: Position) -> bool {
    let columns = offset.columns();
    let (start, end) = (range.start.line, range.end.line);
    // The closing fence's actual prefix isn't in `columns` (recorded as 0),
    // so the per-line floor cannot protect it: even a same-line insertion at
    // (fence, 0) lands ahead of its `> `. Protect that row, but only in a
    // prefixed region.
    if host_line_is_boundary(start, offset, region_end)
        || host_line_is_boundary(end, offset, region_end)
    {
        return columns.iter().any(|&column| column != 0);
    }
    // Lines past the explicit offsets record no prefix: they are the
    // boundary row's, decided above (the test is monotone in the line, so
    // `end` decides for all of them), or outside the region, which
    // containment rejects. So the scan stays bounded by the offsets, even
    // for a malformed range.
    let first = start.saturating_add(1).max(offset.line());
    let last = offset
        .line()
        .saturating_add((columns.len() as u32).saturating_sub(1));
    end > start
        && (first..=end.min(last)).any(|line| offset.column_for_line(line - offset.line()) > 0)
}

/// Whether `host_line` is the closing fence's row of a region whose lines
/// have prefixes, when the region's content ends with a line break: a row
/// with a prefix the offsets do not record.
fn host_line_is_boundary(host_line: u32, offset: &RegionOffset, region_end: Position) -> bool {
    offset.columns().len() > 1 && region_end.character == 0 && host_line >= region_end.line
}

/// Whether `host_line` has a host prefix ahead of the region's text on it:
/// a recorded column past 0, or the boundary row
/// ([`host_line_is_boundary`]).
fn host_line_has_prefix(host_line: u32, offset: &RegionOffset, region_end: Position) -> bool {
    host_line_is_boundary(host_line, offset, region_end)
        || host_line
            .checked_sub(offset.line())
            .is_some_and(|v| offset.column_for_line(v) > 0)
}

/// Whether every text edit targeting `host_uri` (across both the `changes` map
/// and `documentChanges`, unwrapping annotated edits) satisfies `pred`.
/// Edits to other URIs are ignored; file operations carry no text edit.
fn host_uri_text_edits_all(
    edit: &WorkspaceEdit,
    host_uri: &Uri,
    pred: impl Fn(&TextEdit) -> bool,
) -> bool {
    if let Some(changes) = &edit.changes
        && let Some(edits) = changes.get(host_uri)
        && !edits.iter().all(&pred)
    {
        return false;
    }
    let doc_edits_all = |edits: &[OneOf<TextEdit, AnnotatedTextEdit>]| {
        edits.iter().all(|one_of| {
            let text_edit = match one_of {
                OneOf::Left(text_edit) => text_edit,
                OneOf::Right(annotated) => &annotated.text_edit,
            };
            pred(text_edit)
        })
    };
    match &edit.document_changes {
        None => {}
        Some(DocumentChanges::Edits(edits)) => {
            for e in edits {
                if e.text_document.uri == *host_uri && !doc_edits_all(&e.edits) {
                    return false;
                }
            }
        }
        Some(DocumentChanges::Operations(ops)) => {
            for op in ops {
                if let DocumentChangeOperation::Edit(e) = op
                    && e.text_document.uri == *host_uri
                    && !doc_edits_all(&e.edits)
                {
                    return false;
                }
            }
        }
    }
    true
}

/// `a` is strictly after `b` in `(line, character)` order.
fn position_after(a: Position, b: Position) -> bool {
    (a.line, a.character) > (b.line, b.character)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_host_uri() -> Uri {
        crate::lsp::lsp_impl::url_to_uri(&url::Url::parse("file:///test.md").unwrap()).unwrap()
    }

    fn make_virtual_uri_string() -> String {
        VirtualDocumentUri::new(&make_host_uri(), "lua", "region-0").to_uri_string()
    }

    /// The transform with a region that bounds nothing: `false` only for a
    /// file operation on a virtual URI.
    fn transform_workspace_edit_to_host(
        edit: &mut WorkspaceEdit,
        request_virtual_uri: &str,
        host_uri: &Uri,
        offset: &RegionOffset,
    ) -> bool {
        let unbounded = Position {
            line: u32::MAX,
            character: u32::MAX,
        };
        transform_workspace_edit_into_region(edit, request_virtual_uri, host_uri, offset, unbounded)
            != Err(RegionEditRefusal::VirtualFileOperation)
    }

    fn parse_workspace_edit(value: serde_json::Value) -> WorkspaceEdit {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn document_changes_operations_preserves_file_ops_and_transforms_edits() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let mut edit = parse_workspace_edit(json!({
            "documentChanges": [
                { "kind": "create", "uri": "file:///new.lua" },
                {
                    "textDocument": { "uri": virtual_uri, "version": 3 },
                    "edits": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 5 }
                        },
                        "newText": "newName"
                    }]
                }
            ]
        }));

        transform_workspace_edit_to_host(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        );

        match edit.document_changes.unwrap() {
            DocumentChanges::Operations(ops) => {
                assert_eq!(ops.len(), 2, "file op and edit must both survive");
                assert!(
                    matches!(&ops[0], DocumentChangeOperation::Op(_)),
                    "file operation must pass through untouched"
                );
                match &ops[1] {
                    DocumentChangeOperation::Edit(edit) => {
                        assert_eq!(edit.text_document.uri, host_uri);
                        assert_eq!(edit.text_document.version, None);
                        match &edit.edits[0] {
                            OneOf::Left(text_edit) => {
                                assert_eq!(
                                    text_edit.range.start.line, 10,
                                    "range must be translated by the region offset (0 + 10)"
                                );
                            }
                            OneOf::Right(_) => panic!("Expected Left(TextEdit)"),
                        }
                    }
                    DocumentChangeOperation::Op(_) => panic!("Expected Edit operation"),
                }
            }
            DocumentChanges::Edits(_) => panic!("Expected Operations variant"),
        }
    }

    #[test]
    fn document_changes_rejects_whole_edit_on_virtual_uri_file_ops() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        // A file op against a virtual URI would leak the synthetic resource
        // to the client, and documentChanges apply IN ORDER — dropping just
        // the op (e.g. a virtual→real rename) would misdirect later edits at
        // an unrelated existing file. The whole edit must be rejected.
        let mut edit = parse_workspace_edit(json!({
            "documentChanges": [
                { "kind": "rename", "oldUri": virtual_uri, "newUri": "file:///renamed.lua" },
                {
                    "textDocument": { "uri": "file:///renamed.lua", "version": null },
                    "edits": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 5 }
                        },
                        "newText": "dependsOnRename"
                    }]
                }
            ]
        }));

        let representable = transform_workspace_edit_to_host(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        );

        assert!(
            !representable,
            "a virtual-URI file op must reject the whole WorkspaceEdit"
        );
    }

    #[rstest::rstest]
    #[case::create(json!({ "kind": "create", "uri": "kakehashi://virtual" }))]
    #[case::rename_new(
        json!({ "kind": "rename", "oldUri": "file:///a.lua", "newUri": "kakehashi://virtual" })
    )]
    #[case::delete(json!({ "kind": "delete", "uri": "kakehashi://virtual" }))]
    fn document_changes_rejects_each_virtual_file_op_kind(#[case] mut op: serde_json::Value) {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        // Substitute a well-formed virtual URI for the placeholder
        for key in ["uri", "oldUri", "newUri"] {
            if op.get(key).is_some_and(|v| v == "kakehashi://virtual") {
                op[key] = json!(virtual_uri.clone());
            }
        }
        let mut edit = parse_workspace_edit(json!({ "documentChanges": [op] }));

        let representable = transform_workspace_edit_to_host(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        );

        assert!(!representable);
    }

    #[test]
    fn document_changes_translates_annotated_edits() {
        use tower_lsp_server::ls_types::{
            AnnotatedTextEdit, OptionalVersionedTextDocumentIdentifier, Position, Range,
        };

        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        // Constructed in code: serde's untagged OneOf parses annotated edits as
        // plain TextEdits (unknown fields are ignored), so responses
        // deserialized from JSON never reach Right and silently lose their
        // annotationId (an upstream ls-types limitation, tracked in #568
        // checklist item 7). This pins the arm for typed construction.
        let mut edit = WorkspaceEdit {
            document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
                text_document: OptionalVersionedTextDocumentIdentifier {
                    uri: virtual_uri.parse().unwrap(),
                    version: Some(1),
                },
                edits: vec![OneOf::Right(AnnotatedTextEdit {
                    text_edit: TextEdit {
                        range: Range {
                            start: Position {
                                line: 2,
                                character: 0,
                            },
                            end: Position {
                                line: 2,
                                character: 5,
                            },
                        },
                        new_text: "newName".to_string(),
                    },
                    annotation_id: "refactor".to_string(),
                })],
            }])),
            ..Default::default()
        };

        transform_workspace_edit_to_host(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        );

        match edit.document_changes.unwrap() {
            DocumentChanges::Edits(edits) => match &edits[0].edits[0] {
                OneOf::Right(annotated) => {
                    assert_eq!(annotated.text_edit.range.start.line, 12); // 2 + 10
                    assert_eq!(annotated.annotation_id, "refactor");
                }
                OneOf::Left(_) => panic!("Expected Right(AnnotatedTextEdit)"),
            },
            DocumentChanges::Operations(_) => panic!("Expected Edits variant"),
        }
    }

    #[test]
    fn document_changes_real_file_edit_preserved_untouched() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let real_uri = "file:///usr/local/lib/types.lua";
        let mut edit = parse_workspace_edit(json!({
            "documentChanges": [{
                "textDocument": { "uri": real_uri, "version": 5 },
                "edits": [{
                    "range": {
                        "start": { "line": 50, "character": 0 },
                        "end": { "line": 50, "character": 5 }
                    },
                    "newText": "newName"
                }]
            }]
        }));

        transform_workspace_edit_to_host(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
        );

        match edit.document_changes.unwrap() {
            DocumentChanges::Edits(edits) => {
                assert_eq!(edits[0].text_document.uri.as_str(), real_uri);
                assert_eq!(
                    edits[0].text_document.version,
                    Some(5),
                    "real-file version must survive untouched"
                );
                match &edits[0].edits[0] {
                    OneOf::Left(text_edit) => {
                        assert_eq!(text_edit.range.start.line, 50, "real-file range untouched");
                    }
                    OneOf::Right(_) => panic!("Expected Left(TextEdit)"),
                }
            }
            DocumentChanges::Operations(_) => panic!("Expected Edits variant"),
        }
    }

    #[test]
    fn preserves_line_prefixes_rejects_multi_line_edit_spanning_prefixed_lines() {
        let host_uri = make_host_uri();
        // A 3-line BLOCKQUOTE region starting at host line 3: every line's
        // injected content sits behind a `> ` prefix (width 2).
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2, 2]);
        // A downstream multi-line replacement (host lines 3-5). The host range
        // legitimately contains lines 4 and 5's `> ` prefixes, but the verbatim
        // newText carries no prefixes — applying it would strip them and break
        // the blockquote.
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 2}, "end": {"line": 5, "character": 6}},
                  "newText": "import a\nimport b" }
            ] }
        }));

        assert!(!workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: 5,
                character: 8,
            },
        ));
    }

    #[test]
    fn preserves_line_prefixes_rejects_newline_insertion_in_prefixed_region() {
        let host_uri = make_host_uri();
        // Single-line blockquote region: `> code` at host line 3, prefix width 2.
        let offset = RegionOffset::with_per_line_offsets(3, vec![2]);
        // Inserting a newline splits the host line; the continuation line has
        // no `> ` prefix, so the blockquote breaks.
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 4}},
                  "newText": "a\nb" }
            ] }
        }));

        // Single-LINE region: the region end sits on the start line.
        assert!(!workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: 3,
                character: 6,
            },
        ));
    }

    #[rstest::rstest]
    // The PRODUCTION blockquote shape: included ranges end at column 0 of the
    // closing-fence line, so `compute_line_column_offsets` leaves a trailing
    // EXPLICIT zero entry for that row — content on host lines 3-4, fence on
    // host line 5 recorded as offset 0 despite its real `> ` prefix.
    #[case::trailing_zero_entry(vec![2, 2, 0], 4, 5)]
    // Defensive shape: no trailing artifact (content ends mid-line); the
    // fence line falls PAST the array and must count as prefixed too.
    #[case::past_the_array(vec![2, 2, 2], 5, 6)]
    fn preserves_line_prefixes_rejects_edit_reaching_the_boundary_of_prefixed_region(
        #[case] columns: Vec<u32>,
        #[case] last_content_line: u32,
        #[case] fence_line: u32,
    ) {
        let host_uri = make_host_uri();
        let offset = RegionOffset::with_per_line_offsets(3, columns);
        // "Delete the last line": ends at (fence_line, 0), which the region
        // end admits. Applying removes the previous line's newline and merges
        // the PREFIXED fence line up into `> `, yielding `> > ```` —
        // structural corruption at the boundary row.
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": last_content_line, "character": 2},
                            "end": {"line": fence_line, "character": 0}},
                  "newText": "" }
            ] }
        }));

        assert!(!workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: fence_line,
                character: 0,
            },
        ));
    }

    #[test]
    fn preserves_line_prefixes_rejects_plain_insertion_on_the_boundary_row() {
        let host_uri = make_host_uri();
        // Production blockquote shape: trailing zero entry = the closing-fence
        // row. A same-line, no-newline insertion at (5, 0) — which the region
        // end admits and the per-line floor (recorded 0) lets through — would
        // land BEFORE the fence line's `> `, producing `x> ````. No span, no
        // newline: only boundary awareness catches it.
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0]);
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 5, "character": 0}, "end": {"line": 5, "character": 0}},
                  "newText": "x" }
            ] }
        }));

        assert!(!workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: 5,
                character: 0,
            },
        ));
    }

    #[test]
    fn preserves_line_prefixes_allows_newline_insertion_in_multi_line_single_element_region() {
        let host_uri = make_host_uri();
        // Production single-element shape over a MULTI-LINE region: later
        // lines are designed unprefixed, and line 0's region content runs to
        // end-of-line (the region continues on the next host line), so a
        // newline-bearing replacement starting on line 0 splits nothing and
        // its continuation lines correctly land at column 0.
        let offset = RegionOffset::new(3, 4);
        let region_end = Position {
            line: 5,
            character: 2,
        };
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 6}},
                  "newText": "x\ny" }
            ] }
        }));

        assert!(workspace_edit_preserves_line_prefixes(
            &edit, &host_uri, &offset, region_end
        ));
    }

    #[test]
    fn preserves_line_prefixes_allows_edit_on_trailing_zero_content_row() {
        let host_uri = make_host_uri();
        // A trailing zero entry is NOT always the closing-fence boundary:
        // custom injection queries can produce an included gap that spans into
        // a real second row and ends MID-row, yielding [start_column, 0] where
        // row 1 is genuine unprefixed content. The region end then sits at a
        // non-zero character on that row — no boundary row is reachable, and
        // edits touching it must stay allowed.
        let offset = RegionOffset::with_per_line_offsets(3, vec![4, 0]);
        let region_end = Position {
            line: 4,
            character: 3,
        };
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 4, "character": 0}, "end": {"line": 4, "character": 2}},
                  "newText": "x" }
            ] }
        }));

        assert!(workspace_edit_preserves_line_prefixes(
            &edit, &host_uri, &offset, region_end
        ));
    }

    #[test]
    fn preserves_line_prefixes_rejects_lone_cr_newline_insertion() {
        let host_uri = make_host_uri();
        let offset = RegionOffset::with_per_line_offsets(3, vec![2]);
        // LSP admits bare `\r` as an EOL: it inserts an unprefixed line just
        // like `\n` and must be caught by the same guard.
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 4}},
                  "newText": "a\rb" }
            ] }
        }));

        // Single-LINE region, like the \n sibling above.
        assert!(!workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: 3,
                character: 6,
            },
        ));
    }

    #[test]
    fn preserves_line_prefixes_allows_edits_in_unprefixed_fence() {
        let host_uri = make_host_uri();
        // Plain fenced block: content starts at column 0 on every line.
        let offset = RegionOffset::new(3, 0);
        // Whole-block multi-line replacement with newlines — the
        // organize-imports shape. Nothing to corrupt; must stay allowed.
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 0}, "end": {"line": 6, "character": 0}},
                  "newText": "import a\nimport b\n" }
            ] }
        }));

        assert!(workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: 6,
                character: 0,
            },
        ));
    }

    #[test]
    fn preserves_line_prefixes_allows_single_line_edit_in_prefixed_region() {
        let host_uri = make_host_uri();
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2]);
        // A rename-shaped single-line replacement behind the prefix: the
        // prefix is outside the range and no line structure changes.
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 4, "character": 2}, "end": {"line": 4, "character": 7}},
                  "newText": "renamed" }
            ] }
        }));

        assert!(workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: 4,
                character: 9,
            },
        ));
    }

    #[test]
    fn preserves_line_prefixes_allows_multi_line_edit_over_unprefixed_tail() {
        let host_uri = make_host_uri();
        // The PRODUCTION non-blockquote shape (`vec![start_column]`): per the
        // RegionOffset contract, lines past the first are DESIGNED unprefixed
        // — a single-element array never means "blockquote", which always
        // carries one entry per content line plus the trailing boundary row.
        // A multi-line edit starting on line 0 never deletes a prefix: line
        // 0's offset sits before the range start, and the tail carries none.
        let offset = RegionOffset::new(3, 4);
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 4}, "end": {"line": 5, "character": 2}},
                  "newText": "x" }
            ] }
        }));

        assert!(workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: 5,
                character: 2,
            },
        ));
    }

    #[test]
    fn preserves_line_prefixes_rejects_insertion_when_only_the_next_line_is_prefixed() {
        let host_uri = make_host_uri();
        // Start line unprefixed, the FOLLOWING line prefixed (lazy-continuation
        // first line): an inserted newline puts the new unprefixed line into a
        // prefixed neighborhood. Pins the second disjunct of the insertion
        // check — prefix_at(start.line) alone would let this through.
        let offset = RegionOffset::with_per_line_offsets(3, vec![0, 2]);
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 1}, "end": {"line": 3, "character": 1}},
                  "newText": "a\nb" }
            ] }
        }));

        assert!(!workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: 4,
                character: 9,
            },
        ));
    }

    #[test]
    fn preserves_line_prefixes_rejects_span_when_only_the_end_line_is_prefixed() {
        let host_uri = make_host_uri();
        // Interior line unprefixed, END line prefixed: the range's tail eats
        // the end line's prefix. Pins the `..=end.line` inclusivity — an
        // exclusive range would miss it. Deletion-only (empty newText) shows
        // the span check is independent of the replacement text.
        let offset = RegionOffset::with_per_line_offsets(3, vec![0, 0, 2]);
        let edit = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 0}, "end": {"line": 5, "character": 1}},
                  "newText": "" }
            ] }
        }));

        assert!(!workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: 5,
                character: 9,
            },
        ));
    }

    #[test]
    fn preserves_line_prefixes_checks_annotated_document_changes_operations() {
        use tower_lsp_server::ls_types::{
            AnnotatedTextEdit, OptionalVersionedTextDocumentIdentifier, Range, TextDocumentEdit,
        };

        let host_uri = make_host_uri();
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2]);
        // Typed construction: serde's untagged OneOf never parses Right from
        // JSON (annotationId is silently dropped), so exercise the annotated
        // arm and the Operations arm of the shared walk in code. A newline-
        // bearing annotated edit in a prefixed region must be rejected.
        let edit = WorkspaceEdit {
            document_changes: Some(DocumentChanges::Operations(vec![
                DocumentChangeOperation::Edit(TextDocumentEdit {
                    text_document: OptionalVersionedTextDocumentIdentifier {
                        uri: host_uri.clone(),
                        version: None,
                    },
                    edits: vec![OneOf::Right(AnnotatedTextEdit {
                        text_edit: TextEdit {
                            range: Range {
                                start: Position {
                                    line: 3,
                                    character: 2,
                                },
                                end: Position {
                                    line: 3,
                                    character: 2,
                                },
                            },
                            new_text: "a\nb".to_string(),
                        },
                        annotation_id: "refactor".to_string(),
                    })],
                }),
            ])),
            ..Default::default()
        };

        assert!(!workspace_edit_preserves_line_prefixes(
            &edit,
            &host_uri,
            &offset,
            Position {
                line: 4,
                character: 9,
            },
        ));
    }

    #[test]
    fn within_region_accepts_exact_boundary_positions() {
        let host_uri = make_host_uri();
        // Region: blockquote, host lines 3-4 behind a `> ` floor of 2,
        // region end at (4, 11). Both boundaries are INCLUSIVE: an edit
        // ending exactly at region_end (whole-region replacement — the
        // organize-imports shape) and one starting exactly at the column
        // floor must be accepted; `position_after` is strict and rejecting
        // equality would silently disable every full-region action.
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2]);
        let region_end = Position {
            line: 4,
            character: 11,
        };
        let check = |edit: &WorkspaceEdit| {
            workspace_edit_within_region(edit, &host_uri, &offset, region_end)
        };

        let ends_at_region_end = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 2}, "end": {"line": 4, "character": 11}}, "newText": "x" }
            ] }
        }));
        assert!(check(&ends_at_region_end), "end == region_end must pass");

        let starts_at_floor = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 4, "character": 2}, "end": {"line": 4, "character": 5}}, "newText": "x" }
            ] }
        }));
        assert!(check(&starts_at_floor), "start == column floor must pass");
    }

    #[test]
    fn range_safe_in_region_keeps_ranges_inside_the_region() {
        let p = |line: u32, character: u32| Position { line, character };
        let range = |start: Position, end: Position| Range { start, end };

        // Inline region on host line 3, columns 10..15: the rest of the host
        // line is not the region's, though no prefix is crossed.
        let inline = RegionOffset::new(3, 10);
        assert!(range_safe_in_region(
            &range(p(3, 10), p(3, 15)),
            &inline,
            p(3, 15)
        ));
        assert!(!range_safe_in_region(
            &range(p(3, 10), p(3, 30)),
            &inline,
            p(3, 15)
        ));

        // Plain fenced block on host lines 1-2, closing fence on line 3.
        let fenced = RegionOffset::new(1, 0);
        assert!(!range_safe_in_region(
            &range(p(2, 0), p(3, 3)),
            &fenced,
            p(3, 0)
        ));

        // A reversed range would cover line 6's `> ` once a client swaps
        // its ends.
        let quoted = RegionOffset::with_per_line_offsets(5, vec![2, 2, 2]);
        assert!(!range_safe_in_region(
            &range(p(7, 3), p(5, 3)),
            &quoted,
            p(7, 5)
        ));
        assert!(range_safe_in_region(
            &range(p(6, 2), p(6, 5)),
            &quoted,
            p(7, 5)
        ));
    }

    #[test]
    fn range_safe_in_region_keeps_the_fence_rows_line_break() {
        let p = |line: u32, character: u32| Position { line, character };
        let range = |start: Position, end: Position| Range { start, end };
        // Plain fenced block on host lines 3-4, closing fence on line 5.
        let fenced = RegionOffset::new(3, 0);
        let region_end = p(5, 0);
        // Typing over either range joins the fence to the content.
        assert!(!range_safe_in_region(
            &range(p(4, 2), p(5, 0)),
            &fenced,
            region_end
        ));
        assert!(!range_safe_in_region(
            &range(p(5, 0), p(5, 0)),
            &fenced,
            region_end
        ));
        assert!(range_safe_in_region(
            &range(p(4, 0), p(4, 3)),
            &fenced,
            region_end
        ));
    }

    #[test]
    fn transform_translates_utf16_prefix_widths() {
        // Per-line offsets are UTF-16 code units by contract: the transform
        // adds the STORED width verbatim, so this test pins only that
        // addition (offset 2 → +2 columns). The byte-vs-UTF-16 distinction is
        // enforced where offsets are MINTED — see
        // compute_line_column_offsets_converts_non_ascii_prefix_to_utf16 in
        // language/injection/content.rs, whose fullwidth prefix would mint 4
        // if the width were byte-derived.
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2]);
        let mut edit = parse_workspace_edit(json!({
            "changes": { virtual_uri.clone(): [
                { "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 7}}, "newText": "x" }
            ] }
        }));

        transform_workspace_edit_to_host(&mut edit, &virtual_uri, &host_uri, &offset);

        let edits = edit.changes.unwrap().remove(&host_uri).unwrap();
        assert_eq!(edits[0].range.start.line, 4);
        assert_eq!(
            edits[0].range.start.character, 6,
            "virtual col 4 + UTF-16 prefix width 2 (NOT the 4-byte width)"
        );
        assert_eq!(edits[0].range.end.character, 9);
    }

    #[test]
    fn within_region_bounds_the_host_uri_edits_only() {
        let host_uri = make_host_uri();
        // A 2-line BLOCKQUOTE region: starts at host line 3, and every line has a
        // `> ` prefix (column floor 2). Region end is host (4, 11).
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2]);
        let region_end = Position {
            line: 4,
            character: 11,
        };
        let check = |edit: &WorkspaceEdit| {
            workspace_edit_within_region(edit, &host_uri, &offset, region_end)
        };

        // In-region: line 3 at/after the floor (col 2), end within region.
        let in_bounds = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 2}, "end": {"line": 3, "character": 5}}, "newText": "x" }
            ] }
        }));
        assert!(check(&in_bounds));

        // range.end PAST region_end line — escape after the fence. Rejected.
        let past_end_line = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 2}, "end": {"line": 8, "character": 0}}, "newText": "x" }
            ] }
        }));
        assert!(!check(&past_end_line));

        // Past the end COLUMN on the end line. Rejected.
        let past_end_col = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 3, "character": 2}, "end": {"line": 4, "character": 20}}, "newText": "x" }
            ] }
        }));
        assert!(!check(&past_end_col));

        // start ABOVE the region (line 0). Rejected.
        let before_start = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 0, "character": 0}, "end": {"line": 3, "character": 5}}, "newText": "x" }
            ] }
        }));
        assert!(!check(&before_start));

        // PER-LINE FLOOR: a pass-through host edit into the SECOND line's `> `
        // prefix (line 4, column 0 < that line's floor 2). A single line-0-derived
        // region_start would let this through (line 4 > start line 3); the
        // per-line floor rejects it. This is the blockquote-prefix escape.
        let into_line_prefix = parse_workspace_edit(json!({
            "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 4, "character": 0}, "end": {"line": 4, "character": 5}}, "newText": "x" }
            ] }
        }));
        assert!(!check(&into_line_prefix));

        // A REAL file (different URI) is not region-bounded — fine.
        let real_file = parse_workspace_edit(json!({
            "changes": { "file:///other.lua": [
                { "range": {"start": {"line": 99, "character": 0}, "end": {"line": 99, "character": 0}}, "newText": "x" }
            ] }
        }));
        assert!(check(&real_file));

        // documentChanges (Edits) host-URI edits are bounded the same way.
        let doc_changes_past_end = parse_workspace_edit(json!({
            "documentChanges": [{
                "textDocument": { "uri": host_uri.as_str(), "version": null },
                "edits": [
                    { "range": {"start": {"line": 3, "character": 2}, "end": {"line": 9, "character": 0}}, "newText": "x" }
                ]
            }]
        }));
        assert!(!check(&doc_changes_past_end));
        let doc_changes_into_prefix = parse_workspace_edit(json!({
            "documentChanges": [{
                "textDocument": { "uri": host_uri.as_str(), "version": null },
                "edits": [
                    { "range": {"start": {"line": 4, "character": 1}, "end": {"line": 4, "character": 3}}, "newText": "x" }
                ]
            }]
        }));
        assert!(!check(&doc_changes_into_prefix));
    }

    #[test]
    fn boundary_edits_must_preserve_the_fence_separating_newline() {
        // PLAIN fenced region (all-zero offsets): content host lines 3-4,
        // closing fence at line 5, region end (5, 0) — the boundary is the
        // fence row's start. Containment is inclusive there and the all-zero
        // fast path skips the prefix rules, so the EOL-preservation rule is
        // the only thing keeping "y" from landing as "y```".
        let offset = RegionOffset::with_per_line_offsets(3, vec![0, 0, 0]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let edit = |start: Position, end: Position, new_text: &str| TextEdit {
            range: tower_lsp_server::ls_types::Range { start, end },
            new_text: new_text.to_string(),
        };
        let p = |line: u32, character: u32| Position { line, character };
        let check = |e: &TextEdit| text_edit_safe_in_region(e, &offset, region_end);

        // Insert without a trailing newline at the boundary → "y```". Reject.
        assert!(!check(&edit(p(5, 0), p(5, 0), "y")));
        // Canonical insertFinalNewline. Accept.
        assert!(check(&edit(p(5, 0), p(5, 0), "\n")));
        // Whole-block replacement ending at the boundary with a trailing
        // newline (organize-imports shape). Accept.
        assert!(check(&edit(p(3, 0), p(5, 0), "import a\nimport b\n")));
        // Same replacement WITHOUT the trailing newline → fence merges into
        // the last content line. Reject.
        assert!(!check(&edit(p(3, 0), p(5, 0), "import a\nimport b")));
        // Whole trailing-line deletion: preceding newline survives. Accept.
        assert!(check(&edit(p(4, 0), p(5, 0), "")));
        // Mid-line deletion ending at the boundary eats the separating
        // newline → "x```". Reject.
        assert!(!check(&edit(p(4, 2), p(5, 0), "")));
    }

    #[test]
    fn workspace_edit_boundary_rule_applies_to_plain_fenced_regions() {
        // Regression: the wrapper used to fast-path all-zero regions before
        // the per-edit predicate ran, so codeAction/rename/applyEdit edits
        // could still merge content into the closing fence ("y```"). The
        // fence-boundary EOL rule must fire through the WorkspaceEdit form.
        let host_uri = make_host_uri();
        let offset = RegionOffset::with_per_line_offsets(3, vec![0, 0, 0]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let check = |new_text: &str| {
            let edit = parse_workspace_edit(json!({
                "changes": { host_uri.as_str(): [
                    { "range": {"start": {"line": 5, "character": 0},
                                "end": {"line": 5, "character": 0}},
                      "newText": new_text }
                ] }
            }));
            workspace_edit_preserves_line_prefixes(&edit, &host_uri, &offset, region_end)
        };

        assert!(!check("y"), "non-newline boundary insert must reject");
        assert!(check("\n"), "insertFinalNewline must pass");
    }

    #[test]
    fn reversed_ranges_are_rejected_in_every_region_shape() {
        // A reversed range (start after end) is malformed, and a client that
        // normalizes it by swapping would apply an edit none of the rules
        // inspected (the boundary rule keys on range.end; the multi-line scan
        // assumes start <= end). Containment must reject it outright.
        let p = |line: u32, character: u32| Position { line, character };
        let edit = |start: Position, end: Position, new_text: &str| TextEdit {
            range: tower_lsp_server::ls_types::Range { start, end },
            new_text: new_text.to_string(),
        };
        let region_end = Position {
            line: 5,
            character: 0,
        };

        // Plain fence: reversed {start: region_end, end: earlier} would
        // normalize to a replacement ending at the fence without a newline.
        let plain = RegionOffset::with_per_line_offsets(3, vec![0, 0, 0]);
        assert!(!text_edit_safe_in_region(
            &edit(p(5, 0), p(4, 0), "x"),
            &plain,
            region_end
        ));

        // Prefixed region: reversed multi-line span would normalize to a
        // prefix-stripping replacement.
        let prefixed = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0]);
        assert!(!text_edit_safe_in_region(
            &edit(p(4, 4), p(3, 2), "x"),
            &prefixed,
            region_end
        ));
    }

    #[test]
    fn boundary_deletion_accepts_a_lone_cr_terminator() {
        // LSP recognizes lone '\r' as an EOL; a replacement ending with it
        // still separates content from the closing fence.
        let offset = RegionOffset::with_per_line_offsets(3, vec![0, 0, 0]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let e = TextEdit {
            range: tower_lsp_server::ls_types::Range {
                start: Position {
                    line: 3,
                    character: 0,
                },
                end: region_end,
            },
            new_text: "replaced\r".to_string(),
        };
        assert!(text_edit_safe_in_region(&e, &offset, region_end));
    }

    /// The transform with a region that bounds nothing: `false` for any
    /// refusal, as a prepared document's tell.
    fn transform_prepared_edit(
        edit: &mut WorkspaceEdit,
        request_virtual_uri: &str,
        host_uri: &Uri,
        offset: &RegionOffset,
    ) -> bool {
        let unbounded = Position {
            line: u32::MAX,
            character: u32::MAX,
        };
        transform_workspace_edit_into_region(edit, request_virtual_uri, host_uri, offset, unbounded)
            .is_ok()
    }

    /// `  def f(a):\n    return a\n`, dedented by two by its peer, at host
    /// line 10.
    fn prepared_offset() -> RegionOffset {
        use super::super::prepare::{VirtualLayout, apply_prepare_result};
        let virtual_text = "  def f(a):\n    return a\n";
        let result = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""},
            {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(result),
        )
        .unwrap();
        RegionOffset::new(10, 0).with_prepared(prepared.map)
    }

    /// The host lines 10 and 11 of [`prepared_offset`] once `edits` apply.
    fn host_region_after(edits: &[TextEdit]) -> String {
        let host = format!("{}  def f(a):\n    return a\n", "\n".repeat(10));
        crate::text::edit::apply_text_edits(&host, edits)
            .split_inclusive('\n')
            .skip(10)
            .collect()
    }

    fn range_json(start: (u32, u32), end: (u32, u32)) -> serde_json::Value {
        json!({"start": {"line": start.0, "character": start.1}, "end": {"line": end.0, "character": end.1}})
    }

    #[test]
    fn a_prepared_documents_rename_maps_through_its_map() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        // `a` renamed at both sites of the prepared `def f(a):\n  return a\n`.
        let mut edit = parse_workspace_edit(json!({"changes": {virtual_uri.clone(): [
            {"range": range_json((0, 6), (0, 7)), "newText": "xy"},
            {"range": range_json((1, 9), (1, 10)), "newText": "xy"}
        ]}}));
        assert!(transform_prepared_edit(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &prepared_offset()
        ));
        let changes = edit.changes.unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(
            host_region_after(&changes[&host_uri]),
            "  def f(xy):\n    return xy\n"
        );
    }

    #[test]
    fn a_prepared_documents_lines_regain_their_indent_in_document_changes() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        // A block wrapped: the header and the indents as touching edits.
        let mut edit = parse_workspace_edit(json!({"documentChanges": [{
            "textDocument": {"uri": virtual_uri.clone(), "version": 3},
            "edits": [
                {"range": range_json((0, 0), (0, 0)), "newText": "if x:\n"},
                {"range": range_json((0, 0), (0, 0)), "newText": "  "},
                {"range": range_json((1, 0), (1, 0)), "newText": "  "}
            ]
        }]}));
        assert!(transform_prepared_edit(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &prepared_offset()
        ));
        let Some(DocumentChanges::Edits(entries)) = edit.document_changes else {
            panic!("edits variant kept");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text_document.uri, host_uri);
        assert_eq!(entries[0].text_document.version, None);
        let edits: Vec<TextEdit> = entries[0].edits.iter().map(edit_range_and_text).collect();
        assert_eq!(
            host_region_after(&edits),
            "  if x:\n    def f(a):\n      return a\n"
        );
    }

    /// `changes` and `documentChanges` are alternatives, the latter
    /// preferred by a client handling versioned edits: an edit giving the
    /// same change in both maps each on its own, to the same host text,
    /// whichever the client applies.
    #[test]
    fn a_prepared_change_given_in_both_representations_maps_each_alike() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let wrap = json!([
            {"range": range_json((0, 0), (0, 0)), "newText": "if x:\n"},
            {"range": range_json((0, 0), (0, 0)), "newText": "  "},
            {"range": range_json((1, 0), (1, 0)), "newText": "  "}
        ]);
        let mut edit = parse_workspace_edit(json!({
            "changes": {virtual_uri.clone(): wrap.clone()},
            "documentChanges": [{
                "textDocument": {"uri": virtual_uri.clone(), "version": 3},
                "edits": wrap
            }]
        }));
        assert_eq!(
            transform_workspace_edit_into_region(
                &mut edit,
                &virtual_uri,
                &host_uri,
                &prepared_offset(),
                Position::new(12, 0),
            ),
            Ok(())
        );
        let expected = "  if x:\n    def f(a):\n      return a\n";
        let changes = edit.changes.unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(host_region_after(&changes[&host_uri]), expected);
        let Some(DocumentChanges::Edits(entries)) = edit.document_changes else {
            panic!("edits variant kept");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text_document.uri, host_uri);
        let edits: Vec<TextEdit> = entries[0].edits.iter().map(edit_range_and_text).collect();
        assert_eq!(host_region_after(&edits), expected);
    }

    fn edit_range_and_text(one_of: &OneOf<TextEdit, AnnotatedTextEdit>) -> TextEdit {
        match one_of {
            OneOf::Left(text_edit) => text_edit.clone(),
            OneOf::Right(annotated) => annotated.text_edit.clone(),
        }
    }

    #[test]
    fn annotated_prepared_edits_keep_their_extents_and_annotations() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let text_edit =
            |value: serde_json::Value| -> TextEdit { serde_json::from_value(value).unwrap() };
        let mut edit = WorkspaceEdit {
            document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
                text_document:
                    tower_lsp_server::ls_types::OptionalVersionedTextDocumentIdentifier {
                        uri: virtual_uri.parse().unwrap(),
                        version: None,
                    },
                edits: vec![
                    OneOf::Right(AnnotatedTextEdit {
                        text_edit: text_edit(
                            json!({"range": range_json((0, 6), (0, 7)), "newText": "xy"}),
                        ),
                        annotation_id: "rename".to_string(),
                    }),
                    OneOf::Left(text_edit(
                        json!({"range": range_json((1, 9), (1, 10)), "newText": "xy"}),
                    )),
                ],
            }])),
            ..Default::default()
        };
        assert!(transform_prepared_edit(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &prepared_offset()
        ));
        let Some(DocumentChanges::Edits(entries)) = edit.document_changes else {
            panic!("edits variant kept");
        };
        let OneOf::Right(annotated) = &entries[0].edits[0] else {
            panic!("annotation kept");
        };
        assert_eq!(annotated.annotation_id, "rename");
        let edits: Vec<TextEdit> = entries[0].edits.iter().map(edit_range_and_text).collect();
        assert_eq!(host_region_after(&edits), "  def f(xy):\n    return xy\n");
    }

    #[test]
    fn a_refused_prepared_set_refuses_the_whole_edit() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        // Past P's last line: no place in it.
        let mut edit = parse_workspace_edit(json!({"changes": {
            virtual_uri.clone(): [{"range": range_json((7, 0), (7, 0)), "newText": "x"}],
            "file:///other.py": [{"range": range_json((0, 0), (0, 0)), "newText": "y"}]
        }}));
        assert!(!transform_prepared_edit(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &prepared_offset()
        ));
    }

    #[test]
    fn direct_host_edits_keep_out_of_a_prepared_region() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let with_direct = |range: serde_json::Value| {
            parse_workspace_edit(json!({"changes": {
                virtual_uri.clone(): [{"range": range_json((0, 6), (0, 7)), "newText": "xy"}],
                host_uri.as_str(): [{"range": range, "newText": "z"}]
            }}))
        };
        // Into the removed indentation, or the region's text: refused.
        for range in [range_json((11, 0), (11, 1)), range_json((10, 3), (10, 3))] {
            let mut edit = with_direct(range.clone());
            assert!(
                !transform_prepared_edit(&mut edit, &virtual_uri, &host_uri, &prepared_offset()),
                "{range}"
            );
            // An unprepared document takes it, as it always did.
            let mut edit = with_direct(range.clone());
            assert!(
                transform_prepared_edit(
                    &mut edit,
                    &virtual_uri,
                    &host_uri,
                    &RegionOffset::new(10, 0)
                ),
                "{range}"
            );
        }
        // Above the region, or meeting it at its start: refused, as every
        // direct host edit outside the region is.
        for range in [range_json((2, 0), (2, 1)), range_json((9, 0), (10, 0))] {
            let mut edit = with_direct(range.clone());
            assert!(
                !transform_prepared_edit(&mut edit, &virtual_uri, &host_uri, &prepared_offset()),
                "{range}"
            );
        }
        // Meeting it at its start from inside: kept, beside the mapped edits.
        let mut edit = with_direct(range_json((10, 0), (10, 0)));
        assert!(transform_prepared_edit(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &prepared_offset()
        ));
        assert_eq!(edit.changes.unwrap()[&host_uri].len(), 2);
    }

    #[test]
    fn prepared_document_changes_entries_applied_in_turn_are_refused() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let entry = |uri: &str, range: serde_json::Value| {
            json!({"textDocument": {"uri": uri, "version": null}, "edits": [
                {"range": range, "newText": "z"}
            ]})
        };
        for entries in [
            // Two for the virtual document: the second applies to the text
            // the first left.
            vec![
                entry(&virtual_uri, range_json((0, 0), (0, 1))),
                entry(&virtual_uri, range_json((1, 0), (1, 1))),
            ],
            // One for the host before it: shifting the region.
            vec![
                entry(host_uri.as_str(), range_json((0, 0), (0, 0))),
                entry(&virtual_uri, range_json((0, 0), (0, 1))),
            ],
        ] {
            let mut edit = parse_workspace_edit(json!({ "documentChanges": entries }));
            assert!(!transform_prepared_edit(
                &mut edit,
                &virtual_uri,
                &host_uri,
                &prepared_offset()
            ));
        }
    }

    #[test]
    fn a_prepared_document_drops_other_regions_edits_and_takes_insertions_at_its_edges() {
        let virtual_uri = make_virtual_uri_string();
        let other_region =
            VirtualDocumentUri::new(&make_host_uri(), "lua", "region-1").to_uri_string();
        let host_uri = make_host_uri();
        let mut edit = parse_workspace_edit(json!({
            "changes": {
                virtual_uri.clone(): [{"range": range_json((0, 6), (0, 7)), "newText": "xy"}],
                other_region.clone(): [{"range": range_json((0, 0), (0, 1)), "newText": "q"}],
                // Insertions right where the region starts and ends.
                host_uri.as_str(): [
                    {"range": range_json((10, 0), (10, 0)), "newText": "<"},
                    {"range": range_json((12, 0), (12, 0)), "newText": ">"}
                ]
            },
            "documentChanges": [
                {"textDocument": {"uri": other_region, "version": 1}, "edits": [
                    {"range": range_json((0, 0), (0, 1)), "newText": "q"}
                ]},
                {"textDocument": {"uri": virtual_uri.clone(), "version": 1}, "edits": [
                    {"range": range_json((0, 6), (0, 7)), "newText": "xy"}
                ]}
            ]
        }));
        assert!(transform_prepared_edit(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &prepared_offset()
        ));
        let changes = edit.changes.unwrap();
        assert_eq!(changes.keys().collect::<Vec<_>>(), vec![&host_uri]);
        assert_eq!(changes[&host_uri].len(), 3);
        let Some(DocumentChanges::Edits(entries)) = edit.document_changes else {
            panic!("edits variant kept");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text_document.uri, host_uri);
    }

    #[test]
    fn annotated_prepared_edits_reaching_across_lines_refuse_the_edit() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let text_edit =
            |value: serde_json::Value| -> TextEdit { serde_json::from_value(value).unwrap() };
        let annotated = |edits: Vec<serde_json::Value>| WorkspaceEdit {
            document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
                text_document:
                    tower_lsp_server::ls_types::OptionalVersionedTextDocumentIdentifier {
                        uri: virtual_uri.parse().unwrap(),
                        version: None,
                    },
                edits: edits
                    .into_iter()
                    .map(|edit| {
                        OneOf::Right(AnnotatedTextEdit {
                            text_edit: text_edit(edit),
                            annotation_id: "fix".to_string(),
                        })
                    })
                    .collect(),
            }])),
            ..Default::default()
        };
        for edits in [
            // A whole-document fix-all.
            vec![
                json!({"range": range_json((0, 0), (2, 0)), "newText": "def g(a):\n  return a\n"}),
            ],
            // A line inserted.
            vec![json!({"range": range_json((0, 0), (0, 0)), "newText": "import m\n"})],
            // Two edits touching on one line.
            vec![
                json!({"range": range_json((0, 4), (0, 5)), "newText": "g"}),
                json!({"range": range_json((0, 5), (0, 6)), "newText": "["}),
            ],
        ] {
            let mut edit = annotated(edits.clone());
            assert!(
                !transform_prepared_edit(&mut edit, &virtual_uri, &host_uri, &prepared_offset()),
                "{edits:?}"
            );
        }
    }

    #[test]
    fn a_direct_host_insertion_where_a_mapped_edit_starts_refuses_the_edit() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let edit = |mapped: serde_json::Value, direct: serde_json::Value| {
            parse_workspace_edit(json!({"changes": {
                virtual_uri.clone(): [mapped],
                host_uri.as_str(): [direct]
            }}))
        };
        let refused = [
            // A line appended at P's end, and text inserted on the host
            // right where the region ends: which goes first no edit states.
            (
                json!({"range": range_json((2, 0), (2, 0)), "newText": "x\n"}),
                json!({"range": range_json((12, 0), (12, 0)), "newText": "after\n"}),
            ),
            // The region's first line deleted (its indent with it), and text
            // inserted on the host right where the region starts.
            (
                json!({"range": range_json((0, 0), (1, 0)), "newText": ""}),
                json!({"range": range_json((10, 0), (10, 0)), "newText": "before\n"}),
            ),
        ];
        for (mapped, direct) in refused {
            let mut edit = edit(mapped.clone(), direct.clone());
            assert!(
                !transform_prepared_edit(&mut edit, &virtual_uri, &host_uri, &prepared_offset()),
                "{mapped} {direct}"
            );
        }
        // One ending where the other starts: ordered by their text. (A
        // direct edit ending where the region starts lies outside it, which
        // every region refuses.)
        let kept = [(
            json!({"range": range_json((1, 0), (2, 0)), "newText": ""}),
            json!({"range": range_json((12, 0), (12, 0)), "newText": "after\n"}),
        )];
        for (mapped, direct) in kept {
            let mut edit = edit(mapped.clone(), direct.clone());
            assert!(
                transform_prepared_edit(&mut edit, &virtual_uri, &host_uri, &prepared_offset()),
                "{mapped} {direct}"
            );
        }
    }

    #[test]
    fn a_refused_prepared_workspace_edit_says_why() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let refusal = |value: serde_json::Value| {
            transform_workspace_edit_into_region(
                &mut parse_workspace_edit(value),
                &virtual_uri,
                &host_uri,
                &prepared_offset(),
                Position {
                    line: u32::MAX,
                    character: u32::MAX,
                },
            )
        };
        assert_eq!(
            refusal(json!({"documentChanges": [
                {"kind": "delete", "uri": virtual_uri.clone()}
            ]})),
            Err(RegionEditRefusal::VirtualFileOperation)
        );
        assert_eq!(
            refusal(json!({"changes": {
                host_uri.as_str(): [{"range": range_json((10, 3), (10, 4)), "newText": "z"}]
            }})),
            Err(RegionEditRefusal::DirectHostEditInRegion)
        );
        assert_eq!(
            refusal(json!({"changes": {
                virtual_uri.clone(): [{"range": range_json((7, 0), (7, 0)), "newText": "x"}]
            }})),
            Err(RegionEditRefusal::Unmappable)
        );
    }

    #[test]
    fn a_prepared_whole_document_replacement_ending_past_the_last_line_maps() {
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        // A fix-all replacing P whole, up to `(lineCount, 0)`.
        let mut edit = parse_workspace_edit(json!({"changes": {virtual_uri.clone(): [
            {"range": range_json((0, 0), (3, 0)), "newText": "def g(a):\n  return a\n"}
        ]}}));
        let offset = prepared_offset();
        let region_end = region_host_end(
            offset.prepared().unwrap().virtual_text(),
            &RegionOffset::new(10, 0),
        );
        assert_eq!(
            transform_workspace_edit_into_region(
                &mut edit,
                &virtual_uri,
                &host_uri,
                &offset,
                region_end
            ),
            Ok(())
        );
        assert!(workspace_edit_within_region(
            &edit, &host_uri, &offset, region_end
        ));
        assert_eq!(
            host_region_after(&edit.changes.unwrap()[&host_uri]),
            "  def g(a):\n    return a\n"
        );
    }

    // ---------------------------------------------------------------------
    // place_text_edits_in_region
    // ---------------------------------------------------------------------

    /// A line-prefixed region as the host holds it: an opening line, the
    /// region's lines behind their prefixes, and — when the region ends with
    /// a line break — the host's own closing line behind the region's prefix.
    struct PrefixedRegion {
        host: String,
        offset: RegionOffset,
        region_end: Position,
    }

    /// `rows` are the region's lines as (host prefix, content). `closed`
    /// says whether the last one ends with a line break, after which the
    /// host's closing fence follows.
    fn prefixed_region(uniform: &str, rows: &[(&str, &str)], closed: bool) -> PrefixedRegion {
        let mut host = format!("{uniform}```lua\n");
        let mut virtual_content = String::new();
        let mut columns = Vec::new();
        let start = host.len() + rows[0].0.len();
        for (line, (prefix, content)) in rows.iter().enumerate() {
            let last = line + 1 == rows.len();
            let line_break = if last && !closed { "" } else { "\n" };
            host.push_str(&format!("{prefix}{content}{line_break}"));
            virtual_content.push_str(&format!("{content}{line_break}"));
            columns.push(prefix.encode_utf16().count() as u32);
        }
        let mut end = host.len();
        if closed {
            host.push_str(&format!("{uniform}```\n"));
            end += uniform.len();
            columns.push(0);
        }
        let offset = RegionOffset::with_per_line_offsets(1, columns).with_host_text(
            &host.as_str().into(),
            start..end,
            virtual_content.as_str(),
        );
        let region_end = region_host_end(&virtual_content, &offset);
        PrefixedRegion {
            host,
            offset,
            region_end,
        }
    }

    /// A blockquoted fence holding `a` and `b`.
    fn quoted_ab() -> PrefixedRegion {
        prefixed_region("> ", &[("> ", "a"), ("> ", "b")], true)
    }

    fn text_edit(start: (u32, u32), end: (u32, u32), new_text: &str) -> TextEdit {
        TextEdit {
            range: tower_lsp_server::ls_types::Range {
                start: Position {
                    line: start.0,
                    character: start.1,
                },
                end: Position {
                    line: end.0,
                    character: end.1,
                },
            },
            new_text: new_text.to_string(),
        }
    }

    /// `text` with `edits` applied, all read against `text` as it stands
    /// (ASCII only: a UTF-16 column is a byte).
    fn apply(text: &str, edits: &[TextEdit]) -> String {
        let at = |position: Position| {
            let mut offset = 0;
            for (line, content) in text.split_inclusive('\n').enumerate() {
                if line as u32 == position.line {
                    return offset + position.character as usize;
                }
                offset += content.len();
            }
            offset + position.character as usize
        };
        let mut spans: Vec<_> = edits
            .iter()
            .enumerate()
            .map(|(index, edit)| (at(edit.range.start), at(edit.range.end), index))
            .collect();
        // Insertions at one position apply in the order they were given.
        spans.sort_by_key(|(start, end, index)| (*start, *end, *index));
        let mut out = String::new();
        let mut copied = 0;
        for (start, end, index) in spans {
            assert!(start >= copied && end >= start, "overlapping edits");
            out.push_str(&text[copied..start]);
            out.push_str(&edits[index].new_text);
            copied = end;
        }
        out.push_str(&text[copied..]);
        out
    }

    /// The host after the given edits of the VIRTUAL document, translated
    /// and placed as a response transform does; `None` when one is refused.
    fn host_after(region: &PrefixedRegion, virtual_edits: &[TextEdit]) -> Option<String> {
        let mut edits = virtual_edits.to_vec();
        for edit in &mut edits {
            translate_virtual_range_to_host(&mut edit.range, &region.offset);
        }
        place_text_edits_in_region(&mut edits, &region.offset, region.region_end).ok()?;
        Some(apply(&region.host, &edits))
    }

    #[test]
    fn placing_gives_each_added_line_the_region_prefix() {
        let region = quoted_ab();

        // A line above the first one, one between the two, one after them.
        assert_eq!(
            host_after(&region, &[text_edit((0, 0), (0, 0), "x\n")]).as_deref(),
            Some("> ```lua\n> x\n> a\n> b\n> ```\n")
        );
        assert_eq!(
            host_after(&region, &[text_edit((0, 1), (0, 1), "\nx")]).as_deref(),
            Some("> ```lua\n> a\n> x\n> b\n> ```\n")
        );
        assert_eq!(
            host_after(&region, &[text_edit((2, 0), (2, 0), "x\ny\n")]).as_deref(),
            Some("> ```lua\n> a\n> b\n> x\n> y\n> ```\n")
        );
        // A line split in two.
        assert_eq!(
            host_after(
                &prefixed_region("  ", &[("  ", "ab")], true),
                &[text_edit((0, 1), (0, 1), "\n")]
            )
            .as_deref(),
            Some("  ```lua\n  a\n  b\n  ```\n")
        );
    }

    #[test]
    fn placing_keeps_the_prefixes_of_the_lines_a_replacement_spans() {
        let region = quoted_ab();

        // The whole document, as a formatter replaces it.
        assert_eq!(
            host_after(&region, &[text_edit((0, 0), (2, 0), "A\nB\nC\n")]).as_deref(),
            Some("> ```lua\n> A\n> B\n> C\n> ```\n")
        );
        // From the middle of one line into the next.
        assert_eq!(
            host_after(&region, &[text_edit((0, 1), (1, 1), "1\n2\n3")]).as_deref(),
            Some("> ```lua\n> a1\n> 2\n> 3\n> ```\n")
        );
        // Two lines joined: the second one's prefix goes with the line break.
        assert_eq!(
            host_after(&region, &[text_edit((0, 1), (1, 0), " ")]).as_deref(),
            Some("> ```lua\n> a b\n> ```\n")
        );
    }

    #[test]
    fn placing_writes_an_added_blank_line_as_the_host_writes_its_own() {
        // `>` in a blockquote, nothing in a list item.
        assert_eq!(
            host_after(&quoted_ab(), &[text_edit((0, 1), (0, 1), "\n\nx")]).as_deref(),
            Some("> ```lua\n> a\n>\n> x\n> b\n> ```\n")
        );
        assert_eq!(
            host_after(
                &prefixed_region("  ", &[("  ", "a"), ("  ", "b")], true),
                &[text_edit((0, 1), (0, 1), "\n\nx")]
            )
            .as_deref(),
            Some("  ```lua\n  a\n\n  x\n  b\n  ```\n")
        );
        // The line break a formatter adds at the end of the document.
        assert_eq!(
            host_after(&quoted_ab(), &[text_edit((2, 0), (2, 0), "\n")]).as_deref(),
            Some("> ```lua\n> a\n> b\n>\n> ```\n")
        );
    }

    #[test]
    fn placing_leaves_the_line_after_the_new_text_as_it_was() {
        // The new text ends with a line break right where the blank line
        // starts: that line keeps the bare `>` it had.
        let region = prefixed_region("> ", &[("> ", "a"), (">", ""), ("> ", "b")], true);

        assert_eq!(
            host_after(&region, &[text_edit((0, 0), (1, 0), "A\nx\n")]).as_deref(),
            Some("> ```lua\n> A\n> x\n>\n> b\n> ```\n")
        );
    }

    #[test]
    fn placing_completes_a_blank_lines_prefix_when_text_lands_on_it() {
        let region = prefixed_region("> ", &[("> ", "a"), (">", ""), ("> ", "b")], true);

        // Text on the blank line itself, and on the line after it.
        assert_eq!(
            host_after(&region, &[text_edit((1, 0), (1, 0), "x\ny")]).as_deref(),
            Some("> ```lua\n> a\n> x\n> y\n> b\n> ```\n")
        );
        // The blank line joined with the line of text below it.
        assert_eq!(
            host_after(&region, &[text_edit((1, 0), (2, 0), "")]).as_deref(),
            Some("> ```lua\n> a\n> b\n> ```\n")
        );
        // Still blank afterwards: nothing to complete.
        let two_blanks = prefixed_region("> ", &[("> ", "a"), (">", ""), (">", "")], true);
        assert_eq!(
            host_after(&two_blanks, &[text_edit((1, 0), (2, 0), "")]).as_deref(),
            Some("> ```lua\n> a\n>\n> ```\n")
        );
    }

    #[test]
    fn placing_leaves_a_complete_blank_line_its_own_indentation() {
        // The first tab is the item's indentation, the second the region's.
        let region = prefixed_region("  ", &[("  ", "a"), ("\t", "\t")], true);
        assert_eq!(
            host_after(&region, &[text_edit((1, 0), (1, 0), "x\n")]).as_deref(),
            Some("  ```lua\n  a\n  x\n\t\t\n  ```\n")
        );
        assert_eq!(
            host_after(&region, &[text_edit((1, 0), (1, 1), "x\ny")]).as_deref(),
            Some("  ```lua\n  a\n  x\n  y\n  ```\n")
        );
        // Behind its whitespace, the line stays as it is.
        assert_eq!(
            host_after(&region, &[text_edit((1, 1), (1, 1), "x\ny")]).as_deref(),
            Some("  ```lua\n  a\n\t\tx\n  y\n  ```\n")
        );
    }

    #[test]
    fn placing_refuses_text_past_the_end_of_an_empty_line() {
        // LSP reads such a position as the line's end, which is its start.
        let list = prefixed_region("  ", &[("  ", "a"), ("", ""), ("  ", "b")], true);
        assert_eq!(host_after(&list, &[text_edit((1, 3), (1, 3), "x")]), None);
    }

    #[test]
    fn placing_never_writes_onto_the_line_after_the_region() {
        let region = quoted_ab();

        // Text there would stand ahead of the closing fence's own prefix...
        assert_eq!(host_after(&region, &[text_edit((2, 0), (2, 0), "x")]), None);
        assert_eq!(
            host_after(&region, &[text_edit((2, 0), (2, 0), "x\ny")]),
            None
        );
        // ... and a replacement that drops the final line break would pull
        // the fence up onto the last line.
        assert_eq!(
            host_after(&region, &[text_edit((0, 0), (2, 0), "A\nB")]),
            None
        );
        assert_eq!(host_after(&region, &[text_edit((1, 1), (2, 0), "")]), None);
    }

    #[test]
    fn placing_removes_whole_last_lines_with_their_first_prefix() {
        // Otherwise that prefix would be left standing ahead of the fence's.
        assert_eq!(
            host_after(&quoted_ab(), &[text_edit((1, 0), (2, 0), "")]).as_deref(),
            Some("> ```lua\n> a\n> ```\n")
        );
        let blank_tail = prefixed_region("> ", &[("> ", "a"), (">", ""), (">", "")], true);
        assert_eq!(
            host_after(&blank_tail, &[text_edit((1, 0), (3, 0), "")]).as_deref(),
            Some("> ```lua\n> a\n> ```\n")
        );
    }

    #[test]
    fn placing_reaches_the_end_of_a_region_the_host_closes_nothing_after() {
        // No final line break: the last line is the region's own.
        let region = prefixed_region("> ", &[("> ", "a"), ("> ", "b")], false);

        assert_eq!(
            host_after(&region, &[text_edit((1, 1), (1, 1), "\nc")]).as_deref(),
            Some("> ```lua\n> a\n> b\n> c")
        );
    }

    #[test]
    fn placing_keeps_the_line_breaks_the_new_text_uses() {
        assert_eq!(
            host_after(&quoted_ab(), &[text_edit((0, 0), (1, 0), "x\r\ny\rz\n")]).as_deref(),
            Some("> ```lua\n> x\r\n> y\r> z\n> b\n> ```\n")
        );
    }

    #[test]
    fn placing_never_reads_a_cr_that_joins_the_next_line_break_as_an_added_line() {
        // A new text ending in a lone CR adds no line when an LF stands
        // right behind the range: the two read as one CRLF. Which character
        // stands there is not known from the region's offsets, so such an
        // edit is refused rather than given a prefix ahead of that LF.
        let region = quoted_ab();
        let blank_inside = prefixed_region("> ", &[("> ", "a"), (">", ""), ("> ", "b")], true);

        for (region, edit) in [
            // LF to CRLF at the end of a line of text…
            (&region, text_edit((0, 1), (0, 1), "\r")),
            // …on a blank line…
            (&blank_inside, text_edit((1, 0), (1, 0), "\r")),
            // …and across lines, up to a blank one.
            (&blank_inside, text_edit((0, 1), (1, 0), "\r")),
        ] {
            let edits = std::slice::from_ref(&edit);
            assert_eq!(host_after(region, edits), None, "{edit:?}");
        }
    }

    #[test]
    fn placing_leaves_no_trailing_space_on_an_empty_line_added_ahead_of_a_line() {
        let after = |edits: &[TextEdit]| host_after(&quoted_ab(), edits);
        assert_eq!(
            after(&[text_edit((1, 0), (1, 0), "\n")]).as_deref(),
            Some("> ```lua\n> a\n>\n> b\n> ```\n")
        );
        assert_eq!(
            after(&[text_edit((1, 0), (1, 1), "\r\nx")]).as_deref(),
            Some("> ```lua\n> a\n>\r\n> x\n> ```\n")
        );
        // Drawn out over the prefix, the range would take the place of
        // another edit on the line: the space stays rather than the order of
        // the two changing.
        assert_eq!(
            after(&[
                text_edit((1, 0), (1, 0), "x\n"),
                text_edit((1, 0), (1, 0), "\n"),
            ])
            .as_deref(),
            Some("> ```lua\n> a\n> x\n> \n> b\n> ```\n")
        );
    }

    #[test]
    fn placing_leaves_text_behind_a_blank_lines_own_whitespace_as_written() {
        // The first tab is the item's indentation, the second the region's.
        let region = prefixed_region("  ", &[("  ", "a"), ("\t", "\t")], true);
        assert_eq!(
            host_after(&region, &[text_edit((1, 1), (1, 1), "x")]).as_deref(),
            Some("  ```lua\n  a\n\t\tx\n  ```\n")
        );
    }

    #[test]
    fn placing_writes_text_right_behind_a_bare_marker_all_lines_share() {
        // The code stands right behind the marker, and so does what an edit
        // adds, as the server wrote it: no space is put between.
        let region = prefixed_region(">", &[(">", "a"), (">", ""), ("> ", "")], true);
        for (edit, expected) in [
            (text_edit((0, 0), (0, 0), "x\n"), ">x\n>a\n>\n> \n"),
            (text_edit((0, 0), (0, 0), "  x\n"), ">  x\n>a\n>\n> \n"),
            (text_edit((0, 1), (0, 1), "\n\nx"), ">a\n>\n>x\n>\n> \n"),
            (text_edit((1, 0), (1, 0), "x"), ">a\n>x\n> \n"),
            (text_edit((1, 0), (1, 0), "  x\ny"), ">a\n>  x\n>y\n> \n"),
            (text_edit((0, 0), (3, 0), "x\ny\n"), ">x\n>y\n"),
            // This blank line has a space of its own ahead of the text.
            (text_edit((2, 0), (2, 0), "  x"), ">a\n>\n>   x\n"),
        ] {
            assert_eq!(
                host_after(&region, std::slice::from_ref(&edit)),
                Some(format!(">```lua\n{expected}>```\n")),
                "{edit:?}"
            );
        }
    }

    #[test]
    fn placing_adds_lines_ahead_of_a_blank_line_with_a_space_of_its_own() {
        // The space stays on the blank line: on the added one it would give
        // the lines of text two prefixes.
        let region = prefixed_region(">", &[(">", "a"), ("> ", ""), (">", "b")], true);
        let adds_a_line = text_edit((1, 0), (1, 0), "x\n");
        assert_eq!(
            host_after(&region, std::slice::from_ref(&adds_a_line)).as_deref(),
            Some(">```lua\n>a\n>x\n> \n>b\n>```\n")
        );
        // A text written for the line as it is finds its space gone.
        assert_eq!(
            host_after(&region, &[adds_a_line, text_edit((1, 0), (1, 0), "  y")]),
            None
        );
    }

    #[test]
    fn placing_refuses_text_where_no_line_shows_the_prefix() {
        // The closing fence shows that the blank lines are in a container.
        // Text at the start of one would leave it.
        for region in [
            prefixed_region("  ", &[("", ""), ("", "")], true),
            prefixed_region(">   ", &[(">", "")], true),
        ] {
            let end = region.region_end.line - region.offset.line();
            for edit in [
                text_edit((0, 0), (0, 0), "x"),
                text_edit((0, 0), (0, 0), "x\n"),
                text_edit((end, 0), (end, 0), "x\n"),
            ] {
                assert_eq!(
                    host_after(&region, std::slice::from_ref(&edit)),
                    None,
                    "{edit:?}"
                );
            }
        }
    }

    #[test]
    fn placing_reads_each_edit_of_a_set_against_the_document_as_it_was() {
        // Two lines inserted at one position, and a third edit starting on
        // the line the first two end at.
        let region = quoted_ab();

        assert_eq!(
            host_after(
                &region,
                &[
                    text_edit((1, 0), (1, 0), "x\n"),
                    text_edit((1, 0), (1, 0), "y\n"),
                    text_edit((1, 1), (2, 0), "!\n"),
                ]
            )
            .as_deref(),
            Some("> ```lua\n> a\n> x\n> y\n> b!\n> ```\n")
        );
    }

    #[test]
    fn placing_refuses_what_it_cannot_prefix() {
        let region = quoted_ab();
        let adds_a_line = text_edit((0, 0), (0, 0), "x\n");

        // The offset does not know what the prefixes say (it crossed the
        // wire, or the region has no single prefix).
        let widths_only = PrefixedRegion {
            offset: RegionOffset::with_per_line_offsets(1, vec![2, 2, 0]),
            host: region.host.clone(),
            region_end: region.region_end,
        };
        assert_eq!(
            host_after(&widths_only, std::slice::from_ref(&adds_a_line)),
            None
        );

        // Nor does it for a region opening after a delimiter on its line, the
        // host's own text there.
        let after_delimiter = prefixed_region("  ", &[("x = ''", ""), ("  ", "a")], true);
        assert_eq!(host_after(&after_delimiter, &[adds_a_line]), None);

        // An edit outside the region stays refused.
        assert_eq!(
            host_after(&region, &[text_edit((0, 0), (3, 0), "x\n")]),
            None
        );
    }

    #[test]
    fn placing_refuses_a_second_edit_on_a_line_whose_prefix_one_counts_on() {
        // Each of two texts landing on one blank line would complete its
        // prefix: the second completion would end up in the content. So it
        // is when they break no line and each could stand alone.
        let blank = prefixed_region("> ", &[("> ", "a"), (">", ""), ("> ", "b")], true);
        assert_eq!(
            host_after(
                &blank,
                &[
                    text_edit((1, 0), (1, 0), "x\ny"),
                    text_edit((1, 0), (1, 0), "z\nw")
                ]
            ),
            None
        );
        assert_eq!(
            host_after(
                &blank,
                &[
                    text_edit((1, 0), (1, 0), "x"),
                    text_edit((1, 0), (1, 0), "z")
                ]
            ),
            None
        );
        // An edit joining the blank line to the one above takes its prefix
        // out from under a line inserted there.
        assert_eq!(
            host_after(
                &blank,
                &[
                    text_edit((0, 1), (1, 0), "c"),
                    text_edit((1, 0), (1, 0), "x\n")
                ]
            ),
            None
        );

        // Removing the last line with its prefix counts on the line break
        // ahead of it; an edit that joins that line to the one above takes
        // the break away.
        assert_eq!(
            host_after(
                &quoted_ab(),
                &[
                    text_edit((0, 1), (1, 0), "c"),
                    text_edit((1, 0), (2, 0), "")
                ]
            ),
            None
        );
    }

    #[test]
    fn placing_keeps_the_whitespace_of_a_blank_line_joined_to_a_short_one() {
        // Behind the first line's two spaces alone, the list item would take
        // the joined tab for the rest of its indentation.
        let list = prefixed_region("    ", &[("  ", ""), ("\t", "\t"), ("    ", "a")], true);
        let joins = text_edit((0, 0), (1, 0), "");
        assert_eq!(
            host_after(&list, std::slice::from_ref(&joins)).as_deref(),
            Some("    ```lua\n    \t\n    a\n    ```\n")
        );
        assert_eq!(
            host_after(&list, &[joins, text_edit((1, 1), (1, 1), "x")]).as_deref(),
            Some("    ```lua\n    \tx\n    a\n    ```\n")
        );
    }

    #[test]
    fn placing_takes_several_whole_lines_inserted_at_one_blank_line() {
        // Each leaves the blank line as it found it, prefix and all: two
        // imports a server adds at one place.
        for (region, expected) in [
            (
                prefixed_region("> ", &[(">", ""), ("> ", "a")], true),
                "> ```lua\n> x\n> y\n>\n> a\n> ```\n",
            ),
            (
                prefixed_region("  ", &[("", ""), ("", ""), ("  ", "a")], true),
                "  ```lua\n  x\n  y\n\n\n  a\n  ```\n",
            ),
        ] {
            assert_eq!(
                host_after(
                    &region,
                    &[
                        text_edit((0, 0), (0, 0), "x\n"),
                        text_edit((0, 0), (0, 0), "y\n")
                    ]
                )
                .as_deref(),
                Some(expected)
            );
        }
        // Where the prefix has to be replaced, each would replace it.
        let tab = prefixed_region("  ", &[("\t", ""), ("  ", "a")], true);
        assert_eq!(
            host_after(
                &tab,
                &[
                    text_edit((0, 0), (0, 0), "x\n"),
                    text_edit((0, 0), (0, 0), "y\n")
                ]
            ),
            None
        );
    }

    #[test]
    fn placing_brings_what_a_list_items_blank_line_lacks() {
        // Neither the blank line nor the next one has a prefix, so an edit
        // there breaks none, and the widths alone say nothing of the
        // indentation its text needs.
        let region = prefixed_region("  ", &[("  ", "a"), ("", ""), ("", ""), ("  ", "b")], true);
        for (edit, expected) in [
            (text_edit((1, 0), (1, 0), "x"), "  a\n  x\n\n  b"),
            (text_edit((1, 0), (1, 0), "  x\n"), "  a\n    x\n\n\n  b"),
            (text_edit((1, 0), (1, 0), "\nx"), "  a\n\n  x\n\n  b"),
            (
                text_edit((1, 0), (1, 0), "x\n\ny"),
                "  a\n  x\n\n  y\n\n  b",
            ),
            (text_edit((1, 0), (2, 0), "x"), "  a\n  x\n  b"),
            (text_edit((1, 0), (2, 0), "x\n"), "  a\n  x\n\n  b"),
            // A no-break space is text to markdown; so is every whitespace
            // here, or it would be read as part of the indentation.
            (text_edit((1, 0), (1, 0), "\u{a0}"), "  a\n  \u{a0}\n\n  b"),
            (text_edit((1, 0), (1, 0), "  "), "  a\n    \n\n  b"),
            // Line breaks alone and deletions leave blank lines as they are.
            (text_edit((1, 0), (1, 0), "\n"), "  a\n\n\n\n  b"),
            (text_edit((1, 0), (2, 0), ""), "  a\n\n  b"),
        ] {
            assert_eq!(
                host_after(&region, std::slice::from_ref(&edit)),
                Some(format!("  ```lua\n{expected}\n  ```\n")),
                "{edit:?}"
            );
        }
    }

    #[test]
    fn placing_replaces_a_blank_lines_prefix_that_does_not_begin_the_regions() {
        // Editors leave a tab on a blank line. Whether text behind it is
        // still in the item depends on the item's width, so the line gets
        // the prefix every line of text has.
        for (own, uniform) in [("\t", "  "), ("\t", "      "), (">\t", ">   ")] {
            let region = prefixed_region(uniform, &[(uniform, "a"), (own, "")], true);
            for (new_text, rest) in [
                ("x", String::new()),
                ("x\n", format!("{own}\n")),
                ("x\ny\n", format!("{own}\n")),
            ] {
                let mut added = String::new();
                for line in new_text.lines() {
                    added.push_str(&format!("{uniform}{line}\n"));
                }
                assert_eq!(
                    host_after(&region, &[text_edit((1, 0), (1, 0), new_text)]),
                    Some(format!(
                        "{uniform}```lua\n{uniform}a\n{added}{rest}{uniform}```\n"
                    )),
                    "{new_text:?} behind {own:?}"
                );
            }
        }
    }

    #[test]
    fn placing_refuses_text_on_a_blank_line_where_the_prefix_is_not_known() {
        // The lines of text disagree on tabs and spaces: which of the two a
        // text on the blank line needs is not known, and it needs one.
        let PrefixedRegion {
            offset, region_end, ..
        } = prefixed_region(
            "  ",
            &[("  ", "a"), ("", ""), ("", ""), ("\t", "b"), ("  ", "")],
            true,
        );
        let place = |mut edit: TextEdit| {
            place_text_edits_in_region([&mut edit], &offset, region_end).map(|()| edit)
        };
        assert_eq!(
            place(text_edit((2, 0), (2, 0), "x")),
            Err(RegionEditRefusal::BreaksLinePrefixes)
        );
        // Everything else is judged by the widths, as without any prefixes.
        for edit in [
            text_edit((2, 0), (2, 0), "\n"),
            text_edit((2, 0), (3, 0), ""),
            text_edit((1, 2), (1, 3), "x"),
            text_edit((4, 1), (4, 1), "x"),
            // The blank line has what one of the lines of text has.
            text_edit((5, 2), (5, 2), "x"),
        ] {
            assert_eq!(place(edit.clone()), Ok(edit));
        }
    }

    #[test]
    fn placing_leaves_text_behind_an_opening_delimiter_as_written() {
        // The delimiter's line is blank up to the text, but what stands
        // ahead of it is the host's own, and nothing of a prefix is missing.
        let region = prefixed_region("  ", &[("x = ''", ""), ("  ", "a")], true);
        assert_eq!(
            host_after(&region, &[text_edit((0, 0), (0, 0), "b")]).as_deref(),
            Some("  ```lua\nx = ''b\n  a\n  ```\n")
        );
    }

    // ---------------------------------------------------------------------
    // transform_workspace_edit_into_region
    // ---------------------------------------------------------------------

    /// The new texts `edit` ends up holding for the host document, in order.
    fn host_new_texts(edit: &WorkspaceEdit, host_uri: &Uri) -> Vec<String> {
        let mut texts = Vec::new();
        if let Some(edits) = edit
            .changes
            .as_ref()
            .and_then(|changes| changes.get(host_uri))
        {
            texts.extend(edits.iter().map(|e| e.new_text.clone()));
        }
        if let Some(DocumentChanges::Edits(document_edits)) = &edit.document_changes {
            for document_edit in document_edits {
                assert_eq!(&document_edit.text_document.uri, host_uri);
                texts.extend(document_edit.edits.iter().map(|one_of| match one_of {
                    OneOf::Left(text_edit) => text_edit.new_text.clone(),
                    OneOf::Right(annotated) => annotated.text_edit.new_text.clone(),
                }));
            }
        }
        texts
    }

    /// A line added above the document's first one, in virtual coordinates.
    fn adds_a_line() -> serde_json::Value {
        json!({ "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
                "newText": "x\n" })
    }

    #[test]
    fn transform_into_region_gives_the_requests_own_edits_the_line_prefixes() {
        let region = quoted_ab();
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let shapes = [
            json!({ "changes": { virtual_uri.clone(): [adds_a_line()] } }),
            json!({ "documentChanges": [
                { "textDocument": { "uri": virtual_uri, "version": 1 }, "edits": [adds_a_line()] }
            ] }),
            json!({ "documentChanges": [
                { "textDocument": { "uri": virtual_uri, "version": 1 }, "edits": [{
                    "range": adds_a_line()["range"], "newText": "x\n", "annotationId": "a"
                }] }
            ] }),
            // Another document's edits are no concern of the region's.
            json!({ "changes": {
                virtual_uri.clone(): [adds_a_line()],
                "file:///project/other.lua": [adds_a_line()],
            } }),
        ];

        for shape in shapes {
            let mut edit = parse_workspace_edit(shape.clone());
            assert_eq!(
                transform_workspace_edit_into_region(
                    &mut edit,
                    &virtual_uri,
                    &host_uri,
                    &region.offset,
                    region.region_end,
                ),
                Ok(()),
                "{shape}"
            );
            assert_eq!(host_new_texts(&edit, &host_uri), ["x\n> "], "{shape}");
        }
    }

    #[test]
    fn transform_into_region_only_checks_edits_spread_over_several_arrays() {
        // `TextDocumentEdit`s apply one after another: the second one's
        // positions are in a document the first has changed, where this
        // offset's lines no longer tell which prefix is where.
        let region = quoted_ab();
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let two_arrays = |second: serde_json::Value| {
            let mut edit = parse_workspace_edit(json!({ "documentChanges": [
                { "textDocument": { "uri": virtual_uri, "version": 1 }, "edits": [
                    { "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                      "newText": "A" }
                ] },
                { "textDocument": { "uri": virtual_uri, "version": 2 }, "edits": [second] }
            ] }));
            transform_workspace_edit_into_region(
                &mut edit,
                &virtual_uri,
                &host_uri,
                &region.offset,
                region.region_end,
            )
            .map(|()| host_new_texts(&edit, &host_uri))
        };

        assert_eq!(
            two_arrays(adds_a_line()),
            Err(RegionEditRefusal::BreaksLinePrefixes)
        );
        assert_eq!(
            two_arrays(json!({
                "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 1}},
                "newText": "B"
            })),
            Ok(vec!["A".to_string(), "B".to_string()])
        );
        // Checked is not relayed: this one reaches past the region.
        assert_eq!(
            two_arrays(json!({
                "range": {"start": {"line": 1, "character": 0}, "end": {"line": 4, "character": 0}},
                "newText": "B\n"
            })),
            Err(RegionEditRefusal::OutsideRegion)
        );
    }

    #[test]
    fn transform_into_region_places_edits_beside_an_empty_array() {
        let region = quoted_ab();
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        for shape in [
            json!({ "changes": {
                host_uri.as_str(): [],
                virtual_uri.clone(): [adds_a_line()],
            } }),
            json!({ "documentChanges": [
                { "textDocument": { "uri": virtual_uri, "version": 1 }, "edits": [adds_a_line()] },
                { "textDocument": { "uri": virtual_uri, "version": 1 }, "edits": [] },
            ] }),
        ] {
            assert_eq!(
                transform_workspace_edit_into_region(
                    &mut parse_workspace_edit(shape.clone()),
                    &virtual_uri,
                    &host_uri,
                    &region.offset,
                    region.region_end,
                ),
                Ok(()),
                "{shape}"
            );
        }
    }

    #[test]
    fn transform_into_region_refuses_text_on_a_blank_line_it_cannot_place() {
        // Spread over several arrays nothing is placed, and as written the
        // text would stand outside the list item.
        let region = prefixed_region("  ", &[("  ", "a"), ("", ""), ("", ""), ("  ", "b")], true);
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let at_the_blank_line = |new_text: &str| {
            let edits = json!([{
                "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 0}},
                "newText": new_text
            }]);
            transform_workspace_edit_into_region(
                &mut parse_workspace_edit(json!({ "documentChanges": [
                    { "textDocument": { "uri": virtual_uri, "version": 1 }, "edits": edits },
                    { "textDocument": { "uri": virtual_uri, "version": 1 }, "edits": [{
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                        "newText": "A"
                    }] }
                ] })),
                &virtual_uri,
                &host_uri,
                &region.offset,
                region.region_end,
            )
        };
        assert_eq!(
            at_the_blank_line("x"),
            Err(RegionEditRefusal::BreaksLinePrefixes)
        );
        assert_eq!(at_the_blank_line("\n"), Ok(()));
    }

    #[test]
    fn transform_into_region_only_checks_edits_addressed_to_the_host_document() {
        // Written against the host, in host coordinates: whether its text
        // already carries the prefixes is not ours to tell, so it is relayed
        // as it came or not at all.
        let region = quoted_ab();
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let host_edit = |new_text: &str| {
            let mut edit = parse_workspace_edit(json!({ "changes": { host_uri.as_str(): [
                { "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 3}},
                  "newText": new_text }
            ] } }));
            transform_workspace_edit_into_region(
                &mut edit,
                &virtual_uri,
                &host_uri,
                &region.offset,
                region.region_end,
            )
            .map(|()| host_new_texts(&edit, &host_uri))
        };

        assert_eq!(host_edit("A"), Ok(vec!["A".to_string()]));
        assert_eq!(
            host_edit("A\n> x"),
            Err(RegionEditRefusal::BreaksLinePrefixes)
        );
    }

    #[test]
    fn transform_into_region_only_checks_beside_edits_addressed_to_the_host_document() {
        // The request's own edits end up in one array with the ones the
        // server addressed to the host document — or, as `TextDocumentEdit`s,
        // apply one after another with them. A rewrite reads its edit alone
        // against the document as it stands, so beside such edits there is
        // none: removing the last line would take that line's prefix out
        // from under the insertion the server put right behind it.
        let region = quoted_ab();
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let host_insertion = json!({
            "range": {"start": {"line": 2, "character": 2}, "end": {"line": 2, "character": 2}},
            "newText": "B"
        });
        let removes_the_last_line = json!({
            "range": {"start": {"line": 1, "character": 0}, "end": {"line": 2, "character": 0}},
            "newText": ""
        });
        let shapes = [
            json!({ "changes": {
                host_uri.as_str(): [host_insertion],
                virtual_uri.clone(): [removes_the_last_line],
            } }),
            json!({ "documentChanges": [
                { "textDocument": { "uri": virtual_uri, "version": 1 },
                  "edits": [removes_the_last_line] },
                { "textDocument": { "uri": host_uri.as_str(), "version": 1 },
                  "edits": [host_insertion] },
            ] }),
        ];

        for shape in shapes {
            assert_eq!(
                transform_workspace_edit_into_region(
                    &mut parse_workspace_edit(shape.clone()),
                    &virtual_uri,
                    &host_uri,
                    &region.offset,
                    region.region_end,
                ),
                Err(RegionEditRefusal::BreaksLinePrefixes),
                "{shape}"
            );
        }
    }

    #[test]
    fn transform_into_region_only_checks_beside_a_file_operation_on_the_host_document() {
        // `documentChanges` apply in order: after such an operation the host
        // URI names no document, or another one than the prefixes were read
        // from.
        let region = quoted_ab();
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let beside = |operation: serde_json::Value, text_edit: serde_json::Value| {
            transform_workspace_edit_into_region(
                &mut parse_workspace_edit(json!({ "documentChanges": [
                    operation,
                    { "textDocument": { "uri": virtual_uri, "version": 1 }, "edits": [text_edit] }
                ] })),
                &virtual_uri,
                &host_uri,
                &region.offset,
                region.region_end,
            )
        };
        let host = host_uri.as_str();
        for operation in [
            json!({ "kind": "rename", "oldUri": host, "newUri": "file:///new.md" }),
            json!({ "kind": "rename", "oldUri": "file:///old.md", "newUri": host }),
            json!({ "kind": "delete", "uri": host }),
            json!({ "kind": "create", "uri": host }),
        ] {
            assert_eq!(
                beside(operation.clone(), adds_a_line()),
                Err(RegionEditRefusal::BreaksLinePrefixes),
                "{operation}"
            );
        }
        // What needs no prefix is taken as ever.
        assert_eq!(
            beside(
                json!({ "kind": "create", "uri": "file:///new.lua" }),
                json!({
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                    "newText": "A"
                })
            ),
            Ok(())
        );
    }

    #[test]
    fn transform_into_region_says_why_it_refuses() {
        let region = quoted_ab();
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let refusal = |value: serde_json::Value| {
            transform_workspace_edit_into_region(
                &mut parse_workspace_edit(value),
                &virtual_uri,
                &host_uri,
                &region.offset,
                region.region_end,
            )
        };

        assert_eq!(
            refusal(json!({ "documentChanges": [
                { "kind": "create", "uri": virtual_uri }
            ] })),
            Err(RegionEditRefusal::VirtualFileOperation)
        );
        assert_eq!(
            refusal(json!({ "changes": { virtual_uri.clone(): [
                { "range": {"start": {"line": 0, "character": 0}, "end": {"line": 7, "character": 0}},
                  "newText": "x" }
            ] } })),
            Err(RegionEditRefusal::OutsideRegion)
        );
        assert_eq!(
            refusal(json!({ "changes": { virtual_uri.clone(): [
                { "range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 0}},
                  "newText": "x" }
            ] } })),
            Err(RegionEditRefusal::BreaksLinePrefixes)
        );
    }

    mod round_trip {
        //! The property the placement exists for, checked against the real
        //! markdown grammar: applying the placed edits to the host and
        //! reading the fence's content back gives what applying the same
        //! edits to the virtual document gives — with the document around
        //! the fence untouched. The one exception is the space or tab a line
        //! written right behind a bare marker loses to it.

        use super::super::super::nested_fence::*;
        use super::*;
        use proptest::prelude::*;

        /// Up to three edits of a document of the given lines, none
        /// overlapping another: each is (start, end, new text) with the ends
        /// drawn as indexes into the document's positions, or without an end
        /// for an insertion.
        fn edits()
        -> impl Strategy<Value = Vec<(prop::sample::Index, Option<prop::sample::Index>, String)>>
        {
            let piece = prop_oneof![
                Just("x"),
                Just("  y"),
                Just("\n"),
                Just("\n"),
                Just("\r\n"),
                Just(" "),
                Just("z = 2")
            ];
            let new_text =
                proptest::collection::vec(piece, 0..5).prop_map(|pieces| pieces.concat());
            proptest::collection::vec(
                (
                    any::<prop::sample::Index>(),
                    any::<Option<prop::sample::Index>>(),
                    new_text,
                ),
                1..4,
            )
        }

        /// Every position of `text`, in order.
        fn positions(text: &str) -> Vec<Position> {
            let mut all = Vec::new();
            for (line, content) in text.split('\n').enumerate() {
                for character in 0..=content.trim_end_matches('\r').len() {
                    all.push(Position {
                        line: line as u32,
                        character: character as u32,
                    });
                }
            }
            all
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 3000,
                max_global_rejects: 100_000,
                failure_persistence: None,
                ..ProptestConfig::default()
            })]

            #[test]
            fn placed_edits_read_back_as_the_edited_virtual_document(
                (container, lines) in document(),
                line_break in prop_oneof![3 => Just("\n"), 1 => Just("\r\n")],
                drawn in edits(),
            ) {
                let host = host_of(&container, &lines, line_break);
                let resolved = resolve(&host).expect("the fence resolves");
                let virtual_content = resolved.virtual_content.clone();
                let offset = RegionOffset::with_per_line_offsets(
                    resolved.region.line_range.start,
                    resolved.line_column_offsets.clone(),
                )
                .with_host_text(
                    &host.as_str().into(),
                    resolved.region.byte_range.clone(),
                    virtual_content.as_str(),
                );
                prop_assert!(
                    offset.line_prefixes().is_some(),
                    "a nested fence shows its prefix: {host:?}"
                );
                let region_end = region_host_end(&virtual_content, &offset);

                // Non-overlapping edits, in document order.
                let all = positions(&virtual_content);
                let mut bounds: Vec<usize> = drawn
                    .iter()
                    .flat_map(|(start, end, _)| {
                        [start, end.as_ref().unwrap_or(start)].map(|at| at.index(all.len()))
                    })
                    .collect();
                bounds.sort_unstable();
                let virtual_edits: Vec<TextEdit> = drawn
                    .iter()
                    .enumerate()
                    .map(|(index, (_, end, new_text))| TextEdit {
                        range: tower_lsp_server::ls_types::Range {
                            start: all[bounds[2 * index]],
                            end: all[bounds[2 * index + usize::from(end.is_some())]],
                        },
                        new_text: new_text.clone(),
                    })
                    .collect();

                let mut host_edits = virtual_edits.clone();
                for edit in &mut host_edits {
                    translate_virtual_range_to_host(&mut edit.range, &offset);
                }
                // A refusal is always allowed: the set is then dropped.
                prop_assume!(
                    place_text_edits_in_region(&mut host_edits, &offset, region_end).is_ok()
                );

                let mut expected = apply(&virtual_content, &virtual_edits);
                let edited_host = apply(&host, &host_edits);
                if container.prefix == BARE_MARKER {
                    let first_line = resolved.region.line_range.start as usize;
                    expected = read_behind_bare_markers(&expected, &edited_host, first_line);
                }
                // A fence left without a line has no content to resolve.
                let read_back = resolve(&edited_host)
                    .map(|resolved| resolved.virtual_content)
                    .unwrap_or_default();
                prop_assert_eq!(
                    without_blanks(&read_back),
                    without_blanks(&expected),
                    "host {:?} became {:?} by {:?}",
                    host,
                    edited_host,
                    host_edits
                );
                let above = format!("# T\n\n{}{}```lua\n", container.above, container.prefix)
                    .replace('\n', line_break);
                let below = format!("{}```\n\nafter\n", container.prefix)
                    .replace('\n', line_break);
                prop_assert!(
                    edited_host.starts_with(&above) && edited_host.ends_with(&below),
                    "the document around the fence changed: {edited_host:?}"
                );
            }
        }
    }

    mod untouched {
        //! What the prefix check accepted before any text was placed is
        //! relayed as it was, unless it puts text on a blank line that lacks
        //! something of the prefix the lines of text have.

        use super::*;
        use proptest::prelude::*;

        /// The rows of a region as (host prefix, content), with the prefix
        /// its lines of text have.
        #[derive(Debug, Clone)]
        struct Rows {
            uniform: &'static str,
            rows: Vec<(&'static str, &'static str)>,
            closed: bool,
        }

        fn rows() -> impl Strategy<Value = Rows> {
            // The prefix of a line of text, those of blank lines, and what
            // may stand ahead of the first line instead.
            let container = prop_oneof![
                Just(("> ", vec![">", "> ", ">\t"], None)),
                Just((">", vec![">", "> "], None)),
                Just(("  ", vec!["", "", "  ", " ", "\t"], None)),
                Just(("  ", vec!["", ""], Some("x = ''"))),
                Just(("      ", vec!["", "", "\t"], None)),
                Just(("", vec!["", ""], None)),
            ];
            let row = prop_oneof![Just(Some("a")), Just(Some("  bc")), Just(None), Just(None)];
            (
                container,
                proptest::collection::vec((row, any::<prop::sample::Index>()), 1..7),
                any::<bool>(),
            )
                .prop_map(|((uniform, blank, opening), rows, closed)| Rows {
                    uniform,
                    rows: rows
                        .into_iter()
                        .enumerate()
                        .map(|(line, (content, form))| match (line, opening, content) {
                            (0, Some(opening), content) => (opening, content.unwrap_or("")),
                            (_, _, Some(content)) => (uniform, content),
                            (_, _, None) => (*form.get(&blank), ""),
                        })
                        .collect(),
                    closed,
                })
        }

        fn new_text() -> impl Strategy<Value = String> {
            let piece = prop_oneof![
                Just("x"),
                Just(" "),
                Just("\n"),
                Just("\n"),
                Just("\r"),
                Just("\r\n"),
            ];
            proptest::collection::vec(piece, 0..4).prop_map(|pieces| pieces.concat())
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 20_000,
                max_global_rejects: 100_000,
                failure_persistence: None,
                ..ProptestConfig::default()
            })]

            #[test]
            fn accepted_edits_off_short_lines_come_out_as_they_were(
                Rows { uniform, rows, closed } in rows(),
                drawn in proptest::collection::vec(
                    (any::<prop::sample::Index>(), any::<prop::sample::Index>(), new_text()),
                    1..4,
                ),
            ) {
                let region = prefixed_region(uniform, &rows, closed);
                // The region's positions in the host, in order.
                let mut positions: Vec<Position> = Vec::new();
                for (line, (prefix, content)) in rows.iter().enumerate() {
                    for character in prefix.len()..=prefix.len() + content.len() {
                        positions.push(Position {
                            line: line as u32 + 1,
                            character: character as u32,
                        });
                    }
                }
                if closed {
                    positions.push(region.region_end);
                }
                let mut bounds: Vec<usize> = drawn
                    .iter()
                    .flat_map(|(a, b, _)| [a.index(positions.len()), b.index(positions.len())])
                    .collect();
                bounds.sort_unstable();
                let edits: Vec<TextEdit> = drawn
                    .into_iter()
                    .enumerate()
                    .map(|(index, (_, _, new_text))| TextEdit {
                        range: tower_lsp_server::ls_types::Range {
                            start: positions[bounds[2 * index]],
                            end: positions[bounds[2 * index + 1]],
                        },
                        new_text,
                    })
                    .filter(|edit| text_edit_safe_in_region(edit, &region.offset, region.region_end))
                    .filter(|edit| {
                        let no_text = rows.iter().all(|(_, content)| content.is_empty());
                        let on_a_short_line = rows
                            .get(edit.range.start.line as usize - 1)
                            // The line behind the region is one where nothing
                            // but it shows the container.
                            .map_or(no_text, |(prefix, content)| {
                                content.is_empty() && (no_text || !prefix.starts_with(uniform))
                            });
                        !on_a_short_line || edit.new_text.trim_matches(['\r', '\n']).is_empty()
                    })
                    .collect();
                prop_assume!(!edits.is_empty());

                let mut placed = edits.clone();
                prop_assert_eq!(
                    place_text_edits_in_region(&mut placed, &region.offset, region.region_end),
                    Ok(())
                );
                prop_assert_eq!(placed, edits);
            }
        }
    }
}
