//! Applying a client's edits to the stored text.

use std::sync::Arc;

use tower_lsp_server::ls_types::TextDocumentContentChangeEvent;
use ulid::Ulid;
use url::Url;

use super::Kakehashi;
use crate::document::DocumentStore;
use crate::language::node_tracker::{EditInfo, NodeTracker};
use crate::lsp::bridge::BridgeCoordinator;
use crate::lsp::text_sync::apply_content_changes_with_edits;

/// What an applied edit leaves to the `didChange` handler.
pub(crate) struct AppliedEdit {
    /// Nodes the edit removed. Their virtual documents are to be closed.
    pub(crate) invalidated: Vec<Ulid>,
}

/// The synchronous half of `didChange`: everything that must change together
/// with the text.
pub(crate) struct TextIngress {
    documents: Arc<DocumentStore>,
    bridge: Arc<BridgeCoordinator>,
}

impl TextIngress {
    pub(crate) fn new(server: &Kakehashi) -> Self {
        Self {
            documents: Arc::clone(&server.documents),
            bridge: Arc::clone(&server.bridge),
        }
    }

    /// Apply one `didChange` to the stored text and to the tracked nodes.
    /// `None` when the document is not open.
    pub(crate) fn apply_change(
        &self,
        uri: &Url,
        changes: Vec<TextDocumentContentChangeEvent>,
    ) -> Option<AppliedEdit> {
        // `text_arc()` is a refcount bump, not a full copy of the pre-edit
        // text — cheap on every keystroke (#498).
        let old_text = self.documents.get(uri)?.text_arc();
        let (text, edits) = apply_content_changes_with_edits(&old_text, changes);

        // lazy-node-identity-tracking: START-priority invalidation. The
        // client's own edits are precise; a full document sync carries none,
        // so they are derived from a comparison of the texts.
        let node_edits = if edits.is_empty() {
            NodeTracker::edits_between(&old_text, &text)
        } else {
            edits.iter().map(EditInfo::from).collect()
        };
        // The content-version bump makes the published snapshot non-current:
        // current-only readers see no tree until the reparse lands (#342/#374),
        // while `latest_snapshot` readers keep serving the stale-but-consistent
        // snapshot. The pre-edit tree is NOT discarded: `edits` are logged so
        // the off-ingress reparse can replay them onto the published tree and
        // parse incrementally. A full-text sync (`edits` empty) forbids seeding
        // and parses from scratch (#348).
        let invalidated = self.documents.apply_edit(uri, text, &edits, || {
            self.bridge.apply_input_edits(uri, &node_edits)
        })?;
        Some(AppliedEdit { invalidated })
    }
}
