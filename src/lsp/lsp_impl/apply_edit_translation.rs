//! Virtual→host translation for inbound `workspace/applyEdit` requests (#568).
//!
//! A bridged downstream server only knows the *virtual* document it was handed,
//! so a `workspace/applyEdit` it issues may carry edits keyed by a virtual URI
//! in virtual coordinates. Before the bridge forwards the request to the
//! editor, [`ApplyEditTranslator`] rewrites those edits back to the host
//! document via the shared
//! [`transform_workspace_edit_to_host`] (the same transform rename responses
//! use), so the editor applies the edit to the real file at the right spot.
//!
//! The host/virt distinction is made from the edit itself, not the connection:
//! an edit that touches **no** virtual URIs (every edit from a host-layer
//! connection, and real-file-only edits from virt connections) is forwarded
//! with every `TextDocumentEdit.version` nulled — downstream versions are
//! bridge-local and would read as stale to the editor — and no-op (empty)
//! virtual entries removed (a raw virtual URI must never reach the editor,
//! see [`remove_empty_virtual_entries`]); it is otherwise unchanged. An edit
//! that touches exactly one virtual document is translated
//! against that region's live geometry (rebuilt exactly as goto/showDocument
//! do, via [`resolve_region`](super::region_offset::resolve_region)).
//! For a prepared document, that geometry carries the map of the text the
//! sending connection held as the request arrived (its watermark: a text
//! recorded after it is not the one the edit was computed on, and none is
//! placed), and the edit maps back through it as a rename's does; decided
//! at once, never waited on, `applied: false` with the reason when it
//! cannot be placed. The text check below holds for it as for any other: the
//! virtual text it was prepared from must be the region's.
//!
//! **Text check**: after a host edit, the new parse is published before the
//! matching `didChange` goes downstream, so the live geometry can be ahead of
//! the text the server computed its edit for. The edit is translated only if
//! the text last sent to the process it came from equals the region's text in
//! the snapshot that supplies the geometry (a replaced process can still send
//! while it shuts down, and its successor's text does not count); otherwise it
//! is rejected with `applied: false` (#1200). The *text* is compared, not the
//! host revision: a host edit outside the region sends no `didChange` and must
//! not cause a rejection.
//!
//! **Version check** (before the nulling): a downstream that versions a
//! `TextDocumentEdit` for a VIRTUAL document pins the edit to the text it
//! computed against, in the bridge-local version space of the connection it
//! arrived on. The version must be the one the last-sent text went out with.
//! Both checks use one record ([`SentContent`]), read once per document, so the
//! version and the text belong to the same send even if a `didChange` lands
//! between them.
//!
//! What the message does not say cannot be checked. An unversioned edit
//! computed for older text that arrives after the `didChange` was sent passes,
//! as does a current-version edit whose positions the server took from stale
//! `workspace/executeCommand` arguments.
//!
//! Versions on REAL-file edits are nulled without validation: they are equally
//! bridge-local (a host-layer didOpen starts its own counter), but a real-file
//! edit may target a file the bridge never synced at all (a downstream can
//! edit any file it knows from disk), and the host-document sync state lives
//! in a separate tracker (`LanguageServerPool::host_documents`) not exposed to
//! this translator — nulling ("apply without a version check") is the
//! spec-sanctioned degradation there, and the editor still applies host
//! edits against its own live buffer. Validating host-document versions
//! through that tracker is follow-up hardening.
//!
//! The checks are a point-in-time read, not a lock: the user can still edit
//! the document between them and the editor applying the edit. CLOSING that
//! window needs a bridge→editor version mapping so the editor can do the
//! atomic check itself — follow-up hardening (see
//! `strip_bridge_local_versions`).
//!
//! Unlike `window/showDocument` — which degrades by dropping the selection —
//! an applyEdit whose coordinates can't be trusted must **not** be forwarded:
//! a mistranslated edit corrupts the user's buffer. Untranslatable edits
//! (unknown/stale virtual URI, region invalidated by edits, text the server was
//! not sent yet, file operations on a virtual document, or an edit spanning
//! multiple virtual documents) are rejected with `Err(failure_reason)`; the
//! caller answers the downstream `applied: false` locally without contacting
//! the editor.
//!
//! `label` and `changeAnnotations` pass through untouched (the transform only
//! rewrites URIs/ranges/versions).
//!
//! No-op (empty) virtual entries are removed before the forward —
//! [`remove_empty_virtual_entries`] on every path (a raw virtual URI must
//! never reach the editor), and the transform's foreign-virtual drop on the
//! translated path — which shifts the `documentChanges` indices the editor's
//! `failedChange` answer refers to. The forwarding loop compares the entry
//! count before/after translation (via [`document_change_count`]) and drops
//! `failedChange` from the relayed response when they differ, rather than
//! relaying a misaligned index. A real (non-empty) foreign entry rejects the
//! whole edit instead, so responses for edits that actually apply anything
//! keep their index.
//!
//! [`transform_workspace_edit_to_host`]: crate::lsp::bridge::transform_workspace_edit_to_host

use std::collections::HashMap;
use std::sync::Arc;

use tower_lsp_server::ls_types::{
    ApplyWorkspaceEditParams, DocumentChangeOperation, DocumentChanges, Position, ResourceOp,
    TextDocumentEdit, Uri, WorkspaceEdit,
};

use crate::document::DocumentStore;
use crate::language::LanguageCoordinator;
use crate::lsp::bridge::{
    BridgeCoordinator, ConnectionKey, RegionOffset, SentContent, VirtualDocumentUri,
    strip_bridge_local_versions, transform_workspace_edit_to_host,
    workspace_edit_preserves_line_prefixes, workspace_edit_within_region,
};

use super::region_offset::{held_region_geometry, resolve_region};

/// Translates `workspace/applyEdit` params whose edit targets a virtual
/// document back to the host document + host coordinates. Holds shared
/// (cheaply cloneable) handles to the document store, language coordinator,
/// and bridge so it can run off the forwarding loop without the `Kakehashi`
/// receiver — same shape as
/// [`ShowDocumentTranslator`](super::show_document_translation::ShowDocumentTranslator).
pub(super) struct ApplyEditTranslator {
    documents: Arc<DocumentStore>,
    language: Arc<LanguageCoordinator>,
    bridge: Arc<BridgeCoordinator>,
}

impl ApplyEditTranslator {
    pub(super) fn new(
        documents: Arc<DocumentStore>,
        language: Arc<LanguageCoordinator>,
        bridge: Arc<BridgeCoordinator>,
    ) -> Self {
        Self {
            documents,
            language,
            bridge,
        }
    }

    /// Translate a virtual-document applyEdit to host coordinates; when the
    /// edit touches no virtual URIs, forward `params` with the bridge-local
    /// `TextDocumentEdit.version`s nulled and no-op virtual entries removed
    /// (otherwise unchanged). `connection` is the `(server, root)` key of the
    /// downstream connection the request arrived on, and
    /// `connection_generation` identifies the process that sent it, because a
    /// replacement reuses the key. An edit of a virtual document is checked
    /// against what that process was last sent for it. `Err` carries the
    /// `failureReason` for a local `applied: false` answer — the edit must not
    /// reach the editor. See the module docs for the exact behavior.
    pub(super) async fn translate(
        &self,
        mut params: ApplyWorkspaceEditParams,
        connection: &ConnectionKey,
        connection_generation: u64,
        held: Option<&crate::lsp::diagnostic_cache::HeldStamp>,
    ) -> Result<ApplyWorkspaceEditParams, String> {
        // A versioned virtual-document edit pins the content revision the
        // downstream computed against; validate it BEFORE the versions are
        // erased below — a stale edit's coordinates target content the bridge
        // has since replaced and must not be applied.
        let validated = self.validate_virtual_document_versions(
            &params.edit,
            connection,
            connection_generation,
        )?;
        // Downstream document versions live in the bridge's version space,
        // never the editor's — null them on every forward (see the helper).
        strip_bridge_local_versions(&mut params.edit);
        // No-op virtual entries skip the translation path below (they don't
        // count as touching a virtual document), so they must be dropped here
        // or a real-file-only forward would carry raw virtual URIs to the
        // editor. Runs after validation: a versioned no-op's precondition has
        // already been honored before its carrier is removed.
        remove_empty_virtual_entries(&mut params.edit);
        let virtual_uris = collect_virtual_uris(&params.edit);
        let virtual_uri = match virtual_uris.as_slice() {
            // No virtual URIs: a host-layer connection's edit (real URIs
            // throughout), or a virt connection editing only real files.
            [] => return Ok(params),
            [uri] => uri,
            // The shared transform is scoped to one region (it filters other
            // virtual URIs as cross-region); translating each region against
            // its own offset would still interleave documentChanges from
            // different transforms. A partially-applied edit is worse than
            // none, so reject the whole edit.
            _ => {
                return Err("kakehashi: the edit spans multiple injected regions; \
                     it cannot be applied to the host document"
                    .to_string());
            }
        };

        let Some((host_url, region_id)) = self.bridge.resolve_virtual_uri(virtual_uri).await else {
            return Err(format!(
                "kakehashi: the edit targets an unknown virtual document: {virtual_uri}"
            ));
        };
        let Ok(host_uri) = super::url_to_uri(&host_url) else {
            return Err(format!(
                "kakehashi: the virtual document's host URI is unmappable: {host_url}"
            ));
        };
        // The record the version was checked against, if there was one: a second
        // read could pair the old version with newer text. It is read before the
        // geometry and not checked again afterwards: the edit had already
        // arrived, so it was not computed for a text sent later, and if the
        // geometry belongs to this text, the edit is placed right even if
        // another one was sent and undone in between.
        let sent = match validated.get(virtual_uri.as_str()) {
            Some(sent) => sent.clone(),
            None => self.last_sent(virtual_uri, connection, connection_generation)?,
        };
        let Some(resolved) = resolve_region(
            &self.documents,
            &self.language,
            &self.bridge,
            &host_url,
            &region_id,
        ) else {
            // The region moved or was removed since the downstream produced
            // the edit; translating against a stale offset would edit the
            // wrong host text.
            return Err(
                "kakehashi: the injected region changed before the edit could be applied"
                    .to_string(),
            );
        };
        if !sent.is_text(&resolved.virtual_content) {
            return Err(format!(
                "kakehashi: the text of {virtual_uri} changed and the server has not been sent \
                 the current text yet; applying the edit could misplace it"
            ));
        }
        // Through the text the connection held as the request was read, where a
        // prepared one is or was involved.
        let Some((offset, region_end, contiguous, _)) = held_region_geometry(
            &self.bridge,
            &host_url,
            &region_id,
            virtual_uri,
            resolved,
            held,
        ) else {
            return Err(
                "kakehashi: the injected region changed before the edit could be applied"
                    .to_string(),
            );
        };
        ensure_editable_region(contiguous)?;
        // Through a prepared document, the edit maps back through the map of
        // the text its connection held as the request arrived (the offset
        // carries it), as a rename's does; decided at once, never waited on.

        transform_params_to_host(&mut params, virtual_uri, &host_uri, &offset, region_end)?;
        Ok(params)
    }

    /// What `connection` was last sent for `virtual_uri`, or the reason to
    /// reject an edit when nothing says which text the server has.
    fn last_sent(
        &self,
        virtual_uri: &str,
        connection: &ConnectionKey,
        connection_generation: u64,
    ) -> Result<SentContent, String> {
        self.bridge
            .last_sent(virtual_uri, connection, connection_generation)
            .ok_or_else(|| {
                format!(
                    "kakehashi: virtual document {virtual_uri} is not open on this connection, an \
                     update of it has not been sent yet, or the server process has been replaced; \
                     the text the edit was computed against cannot be confirmed"
                )
            })
    }

    /// Validate every versioned `TextDocumentEdit` targeting a VIRTUAL
    /// document against the version of the text last sent for that document on
    /// `connection` (didOpen = 1, each content-changing didChange bumps it).
    /// Returns the records validated against, for the text check.
    ///
    /// `Err` (→ `applied: false`) when the supplied version is STALE (older:
    /// the downstream computed the edit against content the bridge has since
    /// replaced — its coordinates may be misplaced), AHEAD (newer: from before
    /// the document was closed and reopened, which restarts the versions, or
    /// never announced at all), or there is no such text (see
    /// [`Self::last_sent`]). Only an equal version proceeds.
    ///
    /// Unversioned edits (`version: null`) and the `changes` map (which
    /// carries no versions) have nothing to validate here — the spec defines a
    /// missing version as "apply without a version check"; the text check in
    /// [`Self::translate`] still applies to them. A VERSIONED entry
    /// is validated even with an EMPTY edit vector: per spec the version is a
    /// per-document precondition on the whole apply, so a downstream may send
    /// `edits: []` purely to assert "only apply the rest if this document is
    /// still at version N" — stripping such an entry's version unvalidated
    /// would erase that precondition. The text check does not apply to it:
    /// nothing is placed with its document's geometry (see
    /// [`collect_virtual_uris`]).
    /// Real-file versions are out of scope here (see the module docs) and are
    /// nulled by `strip_bridge_local_versions`.
    ///
    /// Entries are grouped per URI BEFORE any record is read: two entries for
    /// the same document claiming different versions are self-contradictory
    /// (at most one can match) and are rejected up front — checking each
    /// entry with its own read would let a didChange land between them so that
    /// versions N and N+1 both pass. One read per distinct URI then keeps the
    /// equal-version case coherent.
    fn validate_virtual_document_versions(
        &self,
        edit: &WorkspaceEdit,
        connection: &ConnectionKey,
        connection_generation: u64,
    ) -> Result<HashMap<String, SentContent>, String> {
        let mut versions_by_uri: HashMap<&str, i32> = HashMap::new();
        for (uri, version) in versioned_virtual_text_document_edits(edit) {
            match versions_by_uri.entry(uri) {
                std::collections::hash_map::Entry::Occupied(seen) => {
                    let seen_version = *seen.get();
                    if seen_version != version {
                        return Err(format!(
                            "kakehashi: the edit claims two different versions ({seen_version} \
                             and {version}) for the same virtual document; at most one can be \
                             current, so the edit cannot be applied",
                        ));
                    }
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(version);
                }
            }
        }
        let mut validated = HashMap::new();
        for (uri, version) in versions_by_uri {
            let sent = self.last_sent(uri, connection, connection_generation)?;
            let current = sent.version();
            if version != current {
                return Err(if version < current {
                    format!(
                        "kakehashi: the edit was computed against version {version} of \
                         the virtual document, but the text last sent has version \
                         {current}; applying it could misplace the edit"
                    )
                } else {
                    format!(
                        "kakehashi: the edit claims version {version} of the virtual \
                         document, but the text last sent has version {current}; the \
                         edit cannot be validated"
                    )
                });
            }
            validated.insert(uri.to_string(), sent);
        }
        Ok(validated)
    }
}

/// The number of `documentChanges` entries in an applyEdit's edit — the index
/// space of the editor's `failedChange` answer. The forwarding loop compares
/// this count before and after translation: translation can REMOVE entries
/// (no-op virtual entries via [`remove_empty_virtual_entries`], foreign
/// no-op entries via the transform), which shifts the indices of everything
/// after them, so a `failedChange` computed by the editor against the
/// forwarded array would misindex the downstream's original array. It never
/// reorders or inserts, so an unchanged count means the indices still align.
pub(super) fn document_change_count(params: &ApplyWorkspaceEditParams) -> usize {
    match &params.edit.document_changes {
        None => 0,
        Some(DocumentChanges::Edits(edits)) => edits.len(),
        Some(DocumentChanges::Operations(ops)) => ops.len(),
    }
}

/// Remove no-op (empty) virtual-document entries so no raw virtual URI ever
/// crosses the editor boundary. An empty entry skips the translation path
/// ([`collect_virtual_uris`] ignores it), so on a real-file-only forward it
/// would otherwise reach the editor verbatim — and LSP does not require
/// clients to skip URI resolution for an empty `TextDocumentEdit`, so a
/// `kakehashi://` URI could make the client fail the whole apply (or open a
/// phantom document). Call AFTER version validation: a versioned no-op's
/// precondition is honored before its carrier is dropped. Dropping a no-op
/// shifts the `documentChanges` indices the editor's `failedChange` refers
/// to; the forwarding loop detects the count change and drops `failedChange`
/// from the relayed response rather than relaying a misaligned index (see
/// [`document_change_count`] and the module docs).
fn remove_empty_virtual_entries(edit: &mut WorkspaceEdit) {
    if let Some(changes) = &mut edit.changes {
        changes.retain(|uri, edits| {
            !(edits.is_empty() && VirtualDocumentUri::is_virtual_uri(uri.as_str()))
        });
        // Drop the map entirely rather than forwarding `Some({})`: a client
        // without `documentChanges` support processes `changes` (LSP 3.13's
        // preference rule only orders the two when both are meaningful), and
        // an empty map there would read as "whole edit is a no-op", silently
        // losing the real edits carried in documentChanges.
        if changes.is_empty() {
            edit.changes = None;
        }
    }
    let keep = |e: &TextDocumentEdit| {
        !(e.edits.is_empty() && VirtualDocumentUri::is_virtual_uri(e.text_document.uri.as_str()))
    };
    match &mut edit.document_changes {
        None => {}
        Some(DocumentChanges::Edits(edits)) => edits.retain(keep),
        Some(DocumentChanges::Operations(ops)) => ops.retain(|op| match op {
            DocumentChangeOperation::Edit(e) => keep(e),
            DocumentChangeOperation::Op(_) => true,
        }),
    }
    // Mirror the `changes` handling above: clients that prefer
    // `documentChanges` when both fields are present would read a forwarded
    // `Some([])` as "whole edit is a no-op" and drop the real edits still
    // carried in `changes`.
    let emptied = match &edit.document_changes {
        None => false,
        Some(DocumentChanges::Edits(edits)) => edits.is_empty(),
        Some(DocumentChanges::Operations(ops)) => ops.is_empty(),
    };
    if emptied {
        edit.document_changes = None;
    }
}

/// The `(virtual URI, version)` of every VERSIONED `TextDocumentEdit` that
/// targets a virtual document — INCLUDING entries with an empty edit vector,
/// whose version is still a per-document precondition on the apply (see
/// [`ApplyEditTranslator::validate_virtual_document_versions`]). Only
/// `documentChanges` can carry versions; the `changes` map cannot.
fn versioned_virtual_text_document_edits(edit: &WorkspaceEdit) -> Vec<(&str, i32)> {
    let mut versioned = Vec::new();
    let doc_edits: Box<dyn Iterator<Item = &tower_lsp_server::ls_types::TextDocumentEdit> + '_> =
        match &edit.document_changes {
            None => Box::new(std::iter::empty()),
            Some(DocumentChanges::Edits(edits)) => Box::new(edits.iter()),
            Some(DocumentChanges::Operations(ops)) => {
                Box::new(ops.iter().filter_map(|op| match op {
                    DocumentChangeOperation::Edit(e) => Some(e),
                    DocumentChangeOperation::Op(_) => None,
                }))
            }
        };
    for e in doc_edits {
        let uri = e.text_document.uri.as_str();
        if !VirtualDocumentUri::is_virtual_uri(uri) {
            continue;
        }
        if let Some(version) = e.text_document.version {
            versioned.push((uri, version));
        }
    }
    versioned
}

fn ensure_editable_region(contiguous: bool) -> Result<(), String> {
    if contiguous {
        Ok(())
    } else {
        Err("kakehashi: the edit targets a non-contiguous virtual document (whitespace-masked host bytes — gaps between combined captures, stripped prefixes, or excluded child ranges); it cannot be applied without overwriting that host text".to_string())
    }
}

/// Rewrite `params.edit` to host coordinates via the shared WorkspaceEdit
/// transform. Pure mutation, split out so it can be unit-tested without a live
/// parse. `Err` when the edit performs file operations on a virtual document
/// (the transform's whole-edit reject) or when a translated range escapes the
/// region end (`region_end`) — a stale/malformed downstream edit whose range
/// runs past the region would otherwise land in unrelated host text after the
/// fence and corrupt the buffer.
fn transform_params_to_host(
    params: &mut ApplyWorkspaceEditParams,
    virtual_uri: &str,
    host_uri: &Uri,
    offset: &RegionOffset,
    region_end: Position,
) -> Result<(), String> {
    if !transform_workspace_edit_to_host(&mut params.edit, virtual_uri, host_uri, offset) {
        return Err(if offset.prepared().is_some() {
            "kakehashi: the edit performs file operations on a virtual document, or cannot be \
             mapped back through the prepared virtual document it was computed on"
                .to_string()
        } else {
            "kakehashi: the edit performs file operations on a virtual document".to_string()
        });
    }
    // Bound the edit to the region on both ends, per line, so a pass-through
    // host-URI edit can't reach host text above/below the region or into a
    // line's prefix (blockquote `> `).
    if !workspace_edit_within_region(&params.edit, host_uri, offset, region_end) {
        return Err(
            "kakehashi: the edit extends outside the injected region; it cannot be applied to the \
             host document without corrupting surrounding text"
                .to_string(),
        );
    }
    // The transform translates ranges but emits newText verbatim: an edit that
    // spans or inserts lines in a line-prefixed (e.g. blockquote) region would
    // strip the prefixes it overlaps and leave the inserted lines unprefixed;
    // an edit reaching a character-0 region end without a trailing newline
    // would merge content into the closing fence.
    if !workspace_edit_preserves_line_prefixes(&params.edit, host_uri, offset, region_end) {
        return Err(
            "kakehashi: the edit would break the host document's structure around the \
             injected region (its line prefixes, e.g. a blockquote's, or the closing \
             fence); it cannot be applied without corrupting the host document"
                .to_string(),
        );
    }
    Ok(())
}

/// Collect the distinct virtual-document URIs an edit touches, across the
/// `changes` map, `documentChanges` text edits, and file-operation URIs.
/// Deduplicated (a URI appearing in both shapes counts once); order follows
/// discovery and is only meaningful for the single-element case.
///
/// A text-edit entry (`changes` value or a `TextDocumentEdit`) with an EMPTY
/// edit vector is a no-op and does NOT count as touching its URI: an edit
/// that is real-file-only but carries a stray empty virtual entry must still
/// forward (the caller removes the no-op carrier via
/// [`remove_empty_virtual_entries`] before this runs), not be routed down
/// the virtual-translation path (and then fail `applied: false`). File
/// operations always count — a create/rename/delete is a real change even
/// with no accompanying text edits.
fn collect_virtual_uris(edit: &WorkspaceEdit) -> Vec<String> {
    let mut uris: Vec<String> = Vec::new();
    let mut push = |uri: &str| {
        if VirtualDocumentUri::is_virtual_uri(uri) && !uris.iter().any(|u| u == uri) {
            uris.push(uri.to_string());
        }
    };

    if let Some(changes) = &edit.changes {
        for (uri, edits) in changes {
            if !edits.is_empty() {
                push(uri.as_str());
            }
        }
    }
    match &edit.document_changes {
        Some(DocumentChanges::Edits(edits)) => {
            for edit in edits {
                if !edit.edits.is_empty() {
                    push(edit.text_document.uri.as_str());
                }
            }
        }
        Some(DocumentChanges::Operations(ops)) => {
            for op in ops {
                match op {
                    DocumentChangeOperation::Edit(edit) if !edit.edits.is_empty() => {
                        push(edit.text_document.uri.as_str())
                    }
                    DocumentChangeOperation::Edit(_) => {}
                    DocumentChangeOperation::Op(ResourceOp::Create(create)) => {
                        push(create.uri.as_str())
                    }
                    DocumentChangeOperation::Op(ResourceOp::Rename(rename)) => {
                        push(rename.old_uri.as_str());
                        push(rename.new_uri.as_str());
                    }
                    DocumentChangeOperation::Op(ResourceOp::Delete(delete)) => {
                        push(delete.uri.as_str())
                    }
                }
            }
        }
        None => {}
    }
    uris
}

#[cfg(test)]
mod tests {
    use super::super::region_offset::test_support::HostWithBlock;
    use super::*;
    use serde_json::json;
    use std::str::FromStr;

    #[test]
    fn non_contiguous_combined_region_rejects_apply_edit() {
        let reason = ensure_editable_region(false).expect_err("masked gaps are not editable");
        assert!(reason.contains("non-contiguous virtual document"));
        assert!(ensure_editable_region(true).is_ok());
    }

    fn translator() -> ApplyEditTranslator {
        translator_with_bridge(Arc::new(BridgeCoordinator::new()))
    }

    fn translator_with_bridge(bridge: Arc<BridgeCoordinator>) -> ApplyEditTranslator {
        ApplyEditTranslator::new(
            Arc::new(DocumentStore::new()),
            Arc::new(LanguageCoordinator::new()),
            bridge,
        )
    }

    fn test_connection() -> ConnectionKey {
        ConnectionKey::for_server("lua_ls")
    }

    fn host_uri() -> Uri {
        Uri::from_str("file:///project/doc.md").unwrap()
    }

    fn virtual_uri(region_id: &str) -> String {
        VirtualDocumentUri::new(&host_uri(), "lua", region_id).to_uri_string()
    }

    fn translator_for(host: &HostWithBlock) -> ApplyEditTranslator {
        ApplyEditTranslator::new(
            Arc::clone(&host.documents),
            Arc::clone(&host.language),
            Arc::clone(&host.bridge),
        )
    }

    /// The shapes a one-character replacement in a virtual document can take.
    #[derive(Clone, Copy, Debug)]
    enum Shape {
        Versioned,
        Unversioned,
        ChangesMap,
    }

    /// Replace the one character at virtual `(0, character)`.
    fn replace_char(
        host: &HostWithBlock,
        shape: Shape,
        version: i32,
        character: u32,
    ) -> ApplyWorkspaceEditParams {
        let uri = host.virtual_uri.to_uri_string();
        let edit = json!({
            "range": {
                "start": { "line": 0, "character": character },
                "end": { "line": 0, "character": character + 1 }
            },
            "newText": "z"
        });
        let version = match shape {
            Shape::ChangesMap => {
                return params_with_edit(json!({ "changes": { uri: [edit] } }));
            }
            Shape::Versioned => Some(version),
            Shape::Unversioned => None,
        };
        params_with_edit(json!({ "documentChanges": [{
            "textDocument": { "uri": uri, "version": version },
            "edits": [edit]
        }] }))
    }

    /// Where the single edit of a translated request starts in the host.
    fn host_start(params: &ApplyWorkspaceEditParams) -> (u32, u32) {
        let edit = serde_json::to_value(&params.edit).unwrap();
        let start = match edit["changes"]["file:///project/doc.md"].as_array() {
            Some(edits) => &edits[0]["range"]["start"],
            None => {
                assert_eq!(
                    edit["documentChanges"][0]["textDocument"]["uri"],
                    "file:///project/doc.md"
                );
                &edit["documentChanges"][0]["edits"][0]["range"]["start"]
            }
        };
        (
            start["line"].as_u64().unwrap() as u32,
            start["character"].as_u64().unwrap() as u32,
        )
    }

    /// The parse of a host edit is published before the `didChange` goes
    /// downstream. An edit arriving in between was computed for the old text;
    /// the new geometry would put it on the space after `x` (#1200).
    #[rstest::rstest]
    #[tokio::test]
    async fn rejects_an_edit_until_the_server_was_sent_the_current_text(
        #[values(Shape::Versioned, Shape::Unversioned, Shape::ChangesMap)] shape: Shape,
    ) {
        let connection = test_connection();
        let mut host = HostWithBlock::new();
        host.open_on(&connection).await;
        let translator = translator_for(&host);
        let translated = translator
            .translate(replace_char(&host, shape, 1, 6), &connection, 0, None)
            .await
            .expect("the server holds the current text");
        assert_eq!(host_start(&translated), (1, 6));

        // `local x` becomes `lcal x`.
        host.edit(8..9, "");
        let reason = translator
            .translate(replace_char(&host, shape, 1, 6), &connection, 0, None)
            .await
            .expect_err("the edit was computed for text the host no longer has");
        assert!(
            reason.contains("has not been sent the current text"),
            "reason should name the failure: {reason}"
        );

        assert_eq!(host.forward_to(&connection).await, Some(2));
        let translated = translator
            .translate(replace_char(&host, shape, 2, 5), &connection, 0, None)
            .await
            .expect("the server was sent the current text");
        assert_eq!(host_start(&translated), (1, 5));
    }

    /// A host edit outside the block sends no `didChange`: the server's text
    /// stays right and only its place moves.
    #[rstest::rstest]
    #[tokio::test]
    async fn accepts_an_edit_after_a_host_edit_outside_the_region(
        #[values(Shape::Versioned, Shape::Unversioned, Shape::ChangesMap)] shape: Shape,
    ) {
        let connection = test_connection();
        let mut host = HostWithBlock::new();
        host.open_on(&connection).await;
        host.edit(0..0, "# title\n\n");
        assert_eq!(host.forward_to(&connection).await, None);

        let translated = translator_for(&host)
            .translate(replace_char(&host, shape, 1, 6), &connection, 0, None)
            .await
            .expect("the block's text did not change");
        assert_eq!(host_start(&translated), (3, 6));
    }

    /// A process being replaced can still send. Its successor uses the same key
    /// but was sent other text, which can be the current one.
    #[rstest::rstest]
    #[tokio::test]
    async fn rejects_an_edit_of_a_replaced_process(
        #[values(Shape::Versioned, Shape::Unversioned, Shape::ChangesMap)] shape: Shape,
    ) {
        let connection = test_connection();
        let mut host = HostWithBlock::new();
        host.open_on(&connection).await;
        // `local x` becomes `lcal x`.
        host.edit(8..9, "");
        host.replace_process(&connection).await;

        let translator = translator_for(&host);
        let reason = translator
            .translate(replace_char(&host, shape, 1, 6), &connection, 0, None)
            .await
            .expect_err("the edit was computed for text only the replaced process was sent");
        assert!(
            reason.contains("has been replaced"),
            "reason should name the failure: {reason}"
        );
        let translated = translator
            .translate(replace_char(&host, shape, 1, 5), &connection, 1, None)
            .await
            .expect("the new process was sent the current text");
        assert_eq!(host_start(&translated), (1, 5));
    }

    /// What another connection was sent says nothing about this one's text.
    #[rstest::rstest]
    #[tokio::test]
    async fn rejects_an_edit_for_a_document_only_another_connection_has_open(
        #[values(Shape::Versioned, Shape::Unversioned, Shape::ChangesMap)] shape: Shape,
    ) {
        let host = HostWithBlock::new();
        host.open_on(&ConnectionKey::for_server("emmylua")).await;

        let reason = translator_for(&host)
            .translate(
                replace_char(&host, shape, 1, 6),
                &test_connection(),
                0,
                None,
            )
            .await
            .expect_err("this connection was never sent the document");
        assert!(
            reason.contains("not open on this connection"),
            "reason should name the failure: {reason}"
        );
    }

    fn params_with_edit(edit: serde_json::Value) -> ApplyWorkspaceEditParams {
        serde_json::from_value(json!({ "edit": edit })).unwrap()
    }

    fn text_edit(line: u32) -> serde_json::Value {
        json!({
            "range": {
                "start": { "line": line, "character": 0 },
                "end": { "line": line, "character": 5 }
            },
            "newText": "newName"
        })
    }

    #[tokio::test]
    async fn passes_through_edit_touching_only_real_files() {
        // Host-layer connections (and virt connections editing real files)
        // produce edits with real URIs throughout: forwarded verbatim.
        let original: ApplyWorkspaceEditParams = serde_json::from_value(json!({
            "label": "quickfix",
            "edit": { "changes": { "file:///project/main.rs": [text_edit(3)] } }
        }))
        .unwrap();
        let out = translator()
            .translate(original.clone(), &test_connection(), 0, None)
            .await
            .expect("real-file edit must pass through");
        assert_eq!(out, original);
    }

    #[tokio::test]
    async fn strips_bridge_local_versions_from_forwarded_real_file_edits() {
        // A host-layer downstream's document versions live in the BRIDGE's
        // version space (didOpen starts its own counter at 1), not the
        // editor's. Relaying a versioned documentChanges edit verbatim makes
        // version-checking editors (Neovim) skip it as stale — the version
        // must be nulled ("apply without check") on the editor-ward relay.
        let original: ApplyWorkspaceEditParams = serde_json::from_value(json!({
            "edit": { "documentChanges": [{
                "textDocument": { "uri": "file:///project/doc.md", "version": 2 },
                "edits": [text_edit(3)]
            }] }
        }))
        .unwrap();
        let out = translator()
            .translate(original, &test_connection(), 0, None)
            .await
            .expect("real-file edit must pass through");
        match out.edit.document_changes.as_ref().unwrap() {
            DocumentChanges::Edits(edits) => {
                assert_eq!(
                    edits[0].text_document.version, None,
                    "bridge-local version must not reach the editor"
                );
            }
            DocumentChanges::Operations(_) => panic!("Expected Edits variant"),
        }
    }

    #[tokio::test]
    async fn rejects_edit_for_unknown_virtual_document() {
        // A well-formed virtual URI no open document maps to: forwarding it
        // would hand the editor a URI it can't apply — answer locally.
        let uri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let original = params_with_edit(json!({ "changes": { uri.clone(): [text_edit(0)] } }));
        let reason = translator()
            .translate(original, &test_connection(), 0, None)
            .await
            .expect_err("unknown virtual document must be rejected");
        assert!(
            reason.contains("unknown virtual document"),
            "reason should name the failure: {reason}"
        );
    }

    #[tokio::test]
    async fn rejects_edit_spanning_multiple_virtual_documents() {
        let uri_a = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let uri_b = virtual_uri("01BX5ZZKBKACTAV9WEVGEMMVRZ");
        let original = params_with_edit(json!({
            "changes": {
                uri_a: [text_edit(0)],
                uri_b: [text_edit(1)]
            }
        }));
        let reason = translator()
            .translate(original, &test_connection(), 0, None)
            .await
            .expect_err("multi-region edit must be rejected");
        assert!(
            reason.contains("multiple injected regions"),
            "reason should name the failure: {reason}"
        );
    }

    #[tokio::test]
    async fn same_virtual_uri_in_both_shapes_counts_as_one_region() {
        // The same virtual URI in `changes` AND `documentChanges` must dedup to
        // the single-region path (here it then fails resolution — empty bridge —
        // which proves it got past the multi-region reject).
        let uri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let original = params_with_edit(json!({
            "changes": { uri.clone(): [text_edit(0)] },
            "documentChanges": [{
                "textDocument": { "uri": uri, "version": null },
                "edits": [text_edit(1)]
            }]
        }));
        let reason = translator()
            .translate(original, &test_connection(), 0, None)
            .await
            .unwrap_err();
        assert!(
            reason.contains("unknown virtual document"),
            "dedup must reach the single-region path, not the multi-region reject: {reason}"
        );
    }

    /// Bridge with the test virtual document opened on `connection` at version
    /// 1, returning the typed virtual URI to forward changes with.
    async fn bridge_with_open_document(
        region_id: &str,
        connection: &ConnectionKey,
    ) -> (Arc<BridgeCoordinator>, VirtualDocumentUri) {
        let bridge = Arc::new(BridgeCoordinator::new());
        let host_url = url::Url::parse("file:///project/doc.md").unwrap();
        let typed_uri = VirtualDocumentUri::new(&host_uri(), "lua", region_id);
        bridge
            .pool()
            .open_document_with_content_for_test(&host_url, &typed_uri, connection, "text 1")
            .await;
        (bridge, typed_uri)
    }

    #[tokio::test]
    async fn rejects_stale_virtual_document_version() {
        // The downstream computed the edit against version 2, but the bridge's
        // last-sent version advanced to 3 (a content-changing didChange): the
        // edit's coordinates target replaced content and applying it could
        // misplace the edit. Reject with applied:false, never strip-and-apply.
        let connection = test_connection();
        let (bridge, typed_uri) =
            bridge_with_open_document("01ARZ3NDEKTSV4RRFFQ69G5FAV", &connection).await;
        for expected in [2, 3] {
            assert_eq!(
                bridge
                    .pool()
                    .forward_content_for_test(&typed_uri, &connection, &format!("text {expected}"))
                    .await,
                Some(expected)
            );
        }
        let params = params_with_edit(json!({
            "documentChanges": [{
                "textDocument": { "uri": typed_uri.to_uri_string(), "version": 2 },
                "edits": [text_edit(0)]
            }]
        }));

        let reason = translator_with_bridge(bridge)
            .translate(params, &connection, 0, None)
            .await
            .expect_err("a stale versioned edit must be rejected");
        assert!(
            reason.contains("version 2") && reason.contains("last sent has version 3"),
            "reason should name both versions: {reason}"
        );
    }

    #[tokio::test]
    async fn rejects_virtual_document_version_ahead_of_the_last_sent() {
        // The document was reopened, which restarts the versions, and the edit
        // was computed before that (or claims a version never announced): fail
        // closed rather than un-version and apply.
        let connection = test_connection();
        let (bridge, typed_uri) =
            bridge_with_open_document("01ARZ3NDEKTSV4RRFFQ69G5FAV", &connection).await;
        let params = params_with_edit(json!({
            "documentChanges": [{
                "textDocument": { "uri": typed_uri.to_uri_string(), "version": 5 },
                "edits": [text_edit(0)]
            }]
        }));

        let reason = translator_with_bridge(bridge)
            .translate(params, &connection, 0, None)
            .await
            .expect_err("a version ahead of the last-sent one must be rejected");
        assert!(
            reason.contains("version 5") && reason.contains("last sent has version 1"),
            "reason should name both versions: {reason}"
        );
    }

    #[tokio::test]
    async fn rejects_versioned_edit_for_document_not_open_on_this_connection() {
        // The document is open on ANOTHER connection only (this one was
        // purged/closed since the downstream saw the doc): the content basis
        // for the versioned edit is gone on the requesting connection — fail
        // closed. Version spaces are per connection, so the sibling's tracked
        // version must not vouch for this connection's edit.
        let other = ConnectionKey::for_server("emmylua");
        let (bridge, typed_uri) =
            bridge_with_open_document("01ARZ3NDEKTSV4RRFFQ69G5FAV", &other).await;
        let params = params_with_edit(json!({
            "documentChanges": [{
                "textDocument": { "uri": typed_uri.to_uri_string(), "version": 1 },
                "edits": [text_edit(0)]
            }]
        }));

        let reason = translator_with_bridge(bridge)
            .translate(params, &test_connection(), 0, None)
            .await
            .expect_err(
                "a versioned edit for a doc this connection no longer has must be rejected",
            );
        assert!(
            reason.contains("not open on this connection"),
            "reason should name the failure: {reason}"
        );
    }

    #[tokio::test]
    async fn current_version_passes_validation() {
        // A version matching the tracked one proceeds as before: validation
        // lets it through to the translation pipeline, whose next stage
        // (region-offset resolution against an empty document store) fails
        // with the REGION error — proof the version gate did not fire.
        let connection = test_connection();
        let (bridge, typed_uri) =
            bridge_with_open_document("01ARZ3NDEKTSV4RRFFQ69G5FAV", &connection).await;
        assert_eq!(
            bridge
                .pool()
                .forward_content_for_test(&typed_uri, &connection, "text 2")
                .await,
            Some(2)
        );
        let params = params_with_edit(json!({
            "documentChanges": [{
                "textDocument": { "uri": typed_uri.to_uri_string(), "version": 2 },
                "edits": [text_edit(0)]
            }]
        }));

        let reason = translator_with_bridge(bridge)
            .translate(params, &connection, 0, None)
            .await
            .expect_err("empty document store cannot resolve the region");
        assert!(
            reason.contains("the injected region changed"),
            "a matching version must pass the gate and fail only at region \
             resolution: {reason}"
        );
    }

    #[tokio::test]
    async fn versioned_empty_virtual_entry_is_still_a_validated_precondition() {
        // A versioned virtual TextDocumentEdit with an EMPTY edit vector is a
        // pure precondition per spec ("only apply the rest if this document is
        // still at version N"): its version must be validated even though it
        // carries no edits of its own — here the doc is untracked, so the
        // whole edit (including the real-file part) fails closed.
        let connection = test_connection();
        let params = params_with_edit(json!({
            "documentChanges": [
                {
                    "textDocument": {
                        "uri": virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV"),
                        "version": 99
                    },
                    "edits": []
                },
                {
                    "textDocument": { "uri": "file:///project/main.rs", "version": null },
                    "edits": [text_edit(3)]
                }
            ]
        }));

        let reason = translator()
            .translate(params, &connection, 0, None)
            .await
            .expect_err("a versioned no-op entry is a precondition and must be validated");
        assert!(
            reason.contains("not open on this connection"),
            "reason should name the failure: {reason}"
        );
    }

    #[tokio::test]
    async fn unversioned_empty_virtual_entry_does_not_trip_validation() {
        // An UNVERSIONED empty virtual entry asserts nothing (no version, no
        // edits): the real-file-only edit around it must still pass through,
        // and the empty entry must not route it down the virtual path either
        // (collect_virtual_uris ignores empty entries). The no-op carrier is
        // REMOVED on the forward — LSP doesn't require clients to skip URI
        // resolution for empty entries, so a raw kakehashi:// URI (in either
        // shape) could fail the whole apply editor-side.
        let vuri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let params = params_with_edit(json!({
            "changes": { vuri.clone(): [] },
            "documentChanges": [
                {
                    "textDocument": { "uri": vuri, "version": null },
                    "edits": []
                },
                {
                    "textDocument": { "uri": "file:///project/main.rs", "version": null },
                    "edits": [text_edit(3)]
                }
            ]
        }));

        let out = translator()
            .translate(params, &test_connection(), 0, None)
            .await
            .expect("an unversioned no-op virtual entry must not trip anything");
        assert_eq!(
            out.edit.changes, None,
            "the emptied `changes` map must be dropped, not forwarded as `Some({{}})` \
             (a documentChanges-unaware client would read that as a no-op edit)"
        );
        match out.edit.document_changes.as_ref().unwrap() {
            DocumentChanges::Edits(edits) => {
                assert_eq!(edits.len(), 1, "only the real-file edit survives");
                assert_eq!(
                    edits[0].text_document.uri.as_str(),
                    "file:///project/main.rs"
                );
            }
            DocumentChanges::Operations(_) => panic!("Expected Edits variant"),
        }
    }

    #[tokio::test]
    async fn emptied_document_changes_is_dropped_not_forwarded_as_some_empty() {
        // When every documentChanges entry is a removed no-op virtual carrier
        // but `changes` still holds a real edit, forwarding
        // `documentChanges: []` would overshadow `changes` for clients that
        // prefer documentChanges when both are present — the real edit would
        // silently no-op. The emptied container must become None.
        let vuri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let params = params_with_edit(json!({
            "changes": { "file:///project/main.rs": [text_edit(3)] },
            "documentChanges": [
                {
                    "textDocument": { "uri": vuri, "version": null },
                    "edits": []
                }
            ]
        }));

        let out = translator()
            .translate(params, &test_connection(), 0, None)
            .await
            .expect("a removable no-op virtual entry must not fail the apply");
        assert_eq!(
            out.edit.document_changes, None,
            "an emptied documentChanges must be dropped, not forwarded as `Some([])`"
        );
        let changes = out.edit.changes.expect("the real edit must survive");
        assert!(
            changes.contains_key(&"file:///project/main.rs".parse().unwrap()),
            "the real-file edit in `changes` survives: {changes:?}"
        );
    }

    #[tokio::test]
    async fn rejects_conflicting_versions_for_the_same_virtual_document() {
        // Two entries for the same document claiming different versions are
        // self-contradictory (at most one can be current). Rejected BEFORE any
        // tracker read: per-entry reads could interleave with a didChange bump
        // so that versions 2 and 3 both matched, once each.
        let connection = test_connection();
        let (bridge, typed_uri) =
            bridge_with_open_document("01ARZ3NDEKTSV4RRFFQ69G5FAV", &connection).await;
        let params = params_with_edit(json!({
            "documentChanges": [
                {
                    "textDocument": { "uri": typed_uri.to_uri_string(), "version": 1 },
                    "edits": [text_edit(0)]
                },
                {
                    "textDocument": { "uri": typed_uri.to_uri_string(), "version": 2 },
                    "edits": [text_edit(1)]
                }
            ]
        }));

        let reason = translator_with_bridge(bridge)
            .translate(params, &connection, 0, None)
            .await
            .expect_err("conflicting versions for one document must be rejected");
        assert!(
            reason.contains("two different versions"),
            "reason should name the failure: {reason}"
        );
    }

    #[test]
    fn transform_params_to_host_translates_and_preserves_annotations() {
        let uri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let mut params: ApplyWorkspaceEditParams = serde_json::from_value(json!({
            "label": "extract function",
            "edit": {
                "changes": { uri.clone(): [text_edit(0)] },
                "changeAnnotations": {
                    "refactor": { "label": "Extract", "needsConfirmation": true }
                }
            }
        }))
        .unwrap();
        let host = host_uri();

        // Generous region end: this test exercises translation + annotation
        // passthrough, not the region-bounds guard (which has its own test).
        transform_params_to_host(
            &mut params,
            &uri,
            &host,
            &RegionOffset::new(10, 2),
            Position::new(u32::MAX, u32::MAX),
        )
        .expect("text-only edit must transform");

        assert_eq!(params.label.as_deref(), Some("extract function"));
        let changes = params.edit.changes.expect("changes survive");
        let edits = changes.get(&host).expect("re-keyed to the host URI");
        assert_eq!(
            edits[0].range.start,
            tower_lsp_server::ls_types::Position::new(10, 2),
            "line-0 edit shifts by the region's (line, column) offset"
        );
        let annotations = params
            .edit
            .change_annotations
            .expect("changeAnnotations pass through untouched");
        assert!(annotations.contains_key("refactor"));
    }

    #[test]
    fn transform_params_to_host_rejects_virtual_file_ops() {
        let uri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let mut params = params_with_edit(json!({
            "documentChanges": [
                { "kind": "rename", "oldUri": uri.clone(), "newUri": "file:///renamed.lua" }
            ]
        }));

        let reason = transform_params_to_host(
            &mut params,
            &uri,
            &host_uri(),
            &RegionOffset::new(10, 0),
            Position::default(),
        )
        .expect_err("virtual-URI file ops must reject the whole edit");
        assert!(
            reason.contains("file operations on a virtual document"),
            "reason should name the failure: {reason}"
        );
    }

    #[test]
    fn transform_params_to_host_rejects_edit_past_region_end() {
        // The region occupies a single host line (offset line 10). An edit whose
        // virtual range runs onto virtual line 3 translates to host line 13 —
        // past the region end — and would corrupt unrelated host text. It must
        // be rejected, not forwarded.
        let uri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let mut params = params_with_edit(json!({
            "changes": { uri.clone(): [{
                "range": {
                    "start": { "line": 3, "character": 0 },
                    "end": { "line": 3, "character": 4 }
                },
                "newText": "oops"
            }] }
        }));
        // Region end is host line 10 (a one-line region at the offset line).
        let region_end = Position::new(10, 11);
        let reason = transform_params_to_host(
            &mut params,
            &uri,
            &host_uri(),
            &RegionOffset::new(10, 0),
            region_end,
        )
        .expect_err("an edit past the region end must reject the whole edit");
        assert!(
            reason.contains("outside the injected region"),
            "reason should name the failure: {reason}"
        );
    }

    #[test]
    fn transform_params_to_host_rejects_edit_before_region_start() {
        // A pass-through host-URI edit above the region: keyed to the HOST doc
        // (not the virtual URI), so the transform leaves it untranslated. Its
        // range sits before the region start — must be rejected, not forwarded.
        let mut params = params_with_edit(json!({
            "changes": { "file:///project/doc.md": [{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 2, "character": 0 }
                },
                "newText": "sneaky"
            }] }
        }));
        // Region starts at host line 10; the host edit above it (lines 0-2) is
        // fully below the region start.
        let uri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let reason = transform_params_to_host(
            &mut params,
            &uri,
            &host_uri(),
            &RegionOffset::new(10, 0),
            Position::new(10, 11),
        )
        .expect_err("a host edit before the region start must reject the whole edit");
        assert!(
            reason.contains("outside the injected region"),
            "reason should name the failure: {reason}"
        );
    }

    #[test]
    fn transform_params_to_host_rejects_prefix_breaking_edit() {
        // A blockquote region (per-line `> ` prefixes, width 2): a downstream
        // multi-line replacement translates to a host range containing the
        // interior lines' prefixes, but its newText carries none — applying it
        // would strip the prefixes and break the blockquote. Reject with
        // applied:false, never corrupt.
        let uri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let mut params = params_with_edit(json!({
            "changes": { uri.clone(): [{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 1, "character": 4 }
                },
                "newText": "import a\nimport b"
            }] }
        }));

        let reason = transform_params_to_host(
            &mut params,
            &uri,
            &host_uri(),
            &RegionOffset::with_per_line_offsets(10, vec![2, 2]),
            Position::new(11, 6),
        )
        .expect_err("a prefix-breaking edit must reject the whole edit");
        assert!(
            reason.contains("line prefixes"),
            "reason should name the failure: {reason}"
        );
    }

    #[test]
    fn collect_virtual_uris_covers_file_operation_uris() {
        let uri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let edit: WorkspaceEdit = serde_json::from_value(json!({
            "documentChanges": [
                { "kind": "rename", "oldUri": "file:///a.lua", "newUri": uri }
            ]
        }))
        .unwrap();
        assert_eq!(collect_virtual_uris(&edit), vec![uri]);
    }

    #[test]
    fn collect_virtual_uris_ignores_empty_text_edit_entries() {
        // An edit with real-file changes plus a STRAY EMPTY virtual entry must
        // not be routed down the virtual-translation path: the empty virtual
        // entry is a no-op, so it doesn't count as touching a virtual document.
        let uri = virtual_uri("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let changes_edit: WorkspaceEdit = serde_json::from_value(json!({
            "changes": {
                uri.clone(): [],
                "file:///real.lua": [text_edit(0)]
            }
        }))
        .unwrap();
        assert!(
            collect_virtual_uris(&changes_edit).is_empty(),
            "an empty virtual `changes` entry must not count as touched"
        );

        // Same for a `documentChanges` TextDocumentEdit with no edits.
        let doc_changes_edit: WorkspaceEdit = serde_json::from_value(json!({
            "documentChanges": [
                { "textDocument": { "uri": uri.clone(), "version": null }, "edits": [] }
            ]
        }))
        .unwrap();
        assert!(
            collect_virtual_uris(&doc_changes_edit).is_empty(),
            "an empty virtual `documentChanges` edit must not count as touched"
        );

        // A NON-empty virtual entry still counts.
        let non_empty: WorkspaceEdit = serde_json::from_value(json!({
            "changes": { uri.clone(): [text_edit(0)] }
        }))
        .unwrap();
        assert_eq!(collect_virtual_uris(&non_empty), vec![uri]);
    }

    /// What the server of a prepared document was sent is the prepared text;
    /// what must still be the region's is the virtual text behind it.
    #[tokio::test]
    async fn rejects_an_edit_of_a_prepared_document_until_the_server_was_sent_the_current_text() {
        let connection = test_connection();
        let mut host = HostWithBlock::preparing();
        host.open_on(&connection).await;
        let held = host.send_prepared(&connection, 0);
        let translator = translator_for(&host);
        let edit = |character| replace_char(&host, Shape::ChangesMap, 1, character);
        let (before, after) = (edit(6), edit(5));
        let translated = translator
            .translate(before.clone(), &connection, 0, Some(&held))
            .await
            .expect("the server holds the current text, prepared");
        assert_eq!(host_start(&translated), (1, 8));

        // `  local x` becomes `  lcal x`; its prepared text is not sent yet.
        host.edit(10..11, "");
        let reason = translator
            .translate(before, &connection, 0, Some(&held))
            .await
            .expect_err("the edit was computed for text the host no longer has");
        assert!(
            reason.contains("has not been sent the current text"),
            "reason should name the failure: {reason}"
        );

        let held = host.send_prepared(&connection, 0);
        let translated = translator
            .translate(after, &connection, 0, Some(&held))
            .await
            .expect("the server was sent the current text, prepared");
        assert_eq!(host_start(&translated), (1, 7));
    }

    /// The successor of a process holds the current text prepared; what the
    /// replaced process still sends is not placed through it.
    #[tokio::test]
    async fn rejects_an_edit_of_a_replaced_process_of_a_prepared_document() {
        let connection = test_connection();
        let mut host = HostWithBlock::preparing();
        host.open_on(&connection).await;
        let retired = host.send_prepared(&connection, 0);
        host.edit(10..11, "");
        host.replace_process(&connection).await;
        let held = host.send_prepared(&connection, 1);

        let translator = translator_for(&host);
        let edit = |character| replace_char(&host, Shape::ChangesMap, 1, character);
        translator
            .translate(edit(6), &connection, 0, Some(&retired))
            .await
            .expect_err("the edit was computed for text only the replaced process was sent");
        let translated = translator
            .translate(edit(5), &connection, 1, Some(&held))
            .await
            .expect("the successor was sent the current text");
        assert_eq!(host_start(&translated), (1, 7));
    }

    /// An inbound edit to a prepared document maps through the text its
    /// connection held when the request was read: placed while that is
    /// still the text held, refused once a newer one was recorded after
    /// the read (whatever the edit's version, an unversioned one included).
    #[tokio::test]
    async fn an_inbound_edit_maps_only_through_the_text_held_when_it_was_read() {
        use crate::lsp::bridge::{Observed, VirtualLayout, apply_prepare_result};
        use crate::lsp::diagnostic_cache::HeldStamp;
        let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = tower_lsp_server::LspService::new(|client| {
            crate::lsp::lsp_impl::Kakehashi::with_cancel_forwarder(
                client,
                Arc::clone(&pool),
                crate::lsp::CancelForwarder::new(Arc::clone(&pool)),
            )
        });
        let server = service.inner();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        server
            .language
            .language_registry_for_parallel()
            .register("rust".into(), language.clone());
        server.language.query_store().insert_injection_query(
            "rust".into(),
            Arc::new(
                tree_sitter::Query::new(
                    &language,
                    r#"((string_literal) @injection.content (#set! injection.language "rust"))"#,
                )
                .unwrap(),
            ),
        );
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = url::Url::parse("file:///edited.rs").unwrap();
        let text = r#"fn main() { let x = "a"; }"#;
        server.documents.insert(
            uri.clone(),
            text.into(),
            Some("rust".into()),
            parser.parse(text, None),
        );
        let region = server
            .injection_coordinator()
            .resolve_injection_data(&uri, "rust")
            .unwrap()
            .remove(0);
        let host = crate::lsp::lsp_impl::url_to_uri(&uri).unwrap();
        let virtual_uri = VirtualDocumentUri::new(&host, "rust", &region.region_id);
        let key = ConnectionKey::for_server("peer");
        server.bridge.insert_ready_test_connection("peer").await;
        server
            .bridge
            .register_opened_document_for_test(&uri, &virtual_uri, &key)
            .await;
        let map = apply_prepare_result(
            &region.content,
            &VirtualLayout::single(&region.content),
            None,
        )
        .unwrap()
        .map;
        server
            .bridge
            .record_sent_prepared_for_test(&virtual_uri, &key, &region.content, &map);
        let uri_string = virtual_uri.to_uri_string();
        let generation = server
            .bridge
            .pool()
            .held_text(&uri_string, &key)
            .unwrap()
            .generation;
        let stamp = HeldStamp {
            connection: key.clone(),
            observed: Observed::Read {
                generation: Some(generation),
                prepared: true,
                stale_version: false,
                incarnation: 0,
            },
            origin: None,
        };
        let translator = ApplyEditTranslator::new(
            Arc::clone(&server.documents),
            Arc::clone(&server.language),
            Arc::clone(&server.bridge),
        );
        let params = || {
            params_with_edit(json!({ "changes": { uri_string.clone(): [{
                "range": {
                    "start": { "line": 0, "character": 1 },
                    "end": { "line": 0, "character": 2 }
                },
                "newText": "b"
            }] } }))
        };
        let placed = translator
            .translate(params(), &key, 0, Some(&stamp))
            .await
            .expect("placed through the text held");
        assert!(placed.edit.changes.unwrap().contains_key(&host));
        // A newer text recorded since the request was read.
        server
            .bridge
            .record_sent_prepared_for_test(&virtual_uri, &key, "\"z\"", &map);
        assert!(
            translator
                .translate(params(), &key, 0, Some(&stamp))
                .await
                .is_err()
        );
        // Read after that text was recorded: placed through it.
        let newer = HeldStamp {
            observed: Observed::Read {
                generation: Some(generation + 1),
                prepared: true,
                stale_version: false,
                incarnation: 0,
            },
            ..stamp
        };
        assert!(
            translator
                .translate(params(), &key, 0, Some(&newer))
                .await
                .is_ok()
        );
    }
}
