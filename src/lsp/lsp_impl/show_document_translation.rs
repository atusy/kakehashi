//! Virtual→host translation for inbound `window/showDocument` requests.
//!
//! A bridged downstream server only knows the *virtual* document it was handed
//! (one per isolated region or combined group), so a `window/showDocument` carries a
//! virtual URI and a `selection` in virtual coordinates. Before the bridge
//! forwards the request to the editor, [`ShowDocumentTranslator`] rewrites the
//! URI back to the host document and the selection back to host coordinates —
//! mirroring how goto/location responses are remapped (see
//! [`transform_goto_response_to_host`]) — so the editor opens the real file at
//! the right spot.
//!
//! The offset is rebuilt from the live parse exactly as the goto path does
//! (`region_id → node byte range → resolve injection → RegionOffset`) via the
//! shared [`resolve_region`](super::region_offset::resolve_region),
//! so a showDocument-to-a-region can't disagree with goto on the same region.
//!
//! Once the URI resolves to a currently-open virtual document, the editor always
//! gets the **host** document URI. The selection is translated when the region
//! offset can be rebuilt and the requesting server's text is the one the offset
//! belongs to; otherwise it is **dropped** (it would point at the wrong place)
//! but the host document still opens. That is the case when
//! - the region was invalidated by edits (`lookup_node` returns `None`), its
//!   `region_id` no longer matches the live parse at that byte (edit race), or
//!   the document/snapshot/language/query is missing;
//! - the text last sent to the process the request came from differs from the
//!   region's text in that parse: after a host edit, the parse is published
//!   before the `didChange` goes downstream (#1200);
//! - nothing says which text that process has: the document is not open on its
//!   connection, an update of it is not recorded as sent, or the process has
//!   been replaced.
//!
//! The request carries no version, so a selection computed for older text that
//! arrives after the `didChange` was sent cannot be told apart and is
//! translated.
//!
//! Forwarding the params **unchanged** (the pre-translation behavior) only
//! happens when the URI isn't a resolvable virtual document at all: not a
//! virtual URI / `external: true` / a `region_id` that isn't a valid id / no
//! host mapping for the URI / an unmappable host URI.
//!
//! [`transform_goto_response_to_host`]: crate::lsp::bridge::protocol::transform_goto_response_to_host

use std::sync::Arc;

use tower_lsp_server::ls_types::ShowDocumentParams;
use url::Url;

use crate::document::DocumentStore;
use crate::language::LanguageCoordinator;
use crate::lsp::bridge::{
    BridgeCoordinator, ConnectionKey, RegionOffset, translate_virtual_range_to_host,
};

use super::region_offset::{held_region_geometry, resolve_region};

/// Translates `window/showDocument` params whose URI is a virtual document back
/// to the host document + host coordinates. Holds shared (cheaply cloneable)
/// handles to the document store, language coordinator, and bridge so it can run
/// off the forwarding loop without the `Kakehashi` receiver.
pub(super) struct ShowDocumentTranslator {
    documents: Arc<DocumentStore>,
    language: Arc<LanguageCoordinator>,
    bridge: Arc<BridgeCoordinator>,
}

impl ShowDocumentTranslator {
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

    /// Translate a virtual-document `showDocument` to the host document (and host
    /// coordinates when the offset resolves); forward `params` unchanged only when
    /// the URI isn't a resolvable virtual document. `connection` is the
    /// `(server, root)` key of the downstream connection the request arrived
    /// on, and `connection_generation` identifies the process that sent it,
    /// because a replacement reuses the key; the selection refers to the text
    /// of that process. `held` is what the connection held as the request was
    /// read. See the module docs for the exact behavior.
    pub(super) async fn translate(
        &self,
        mut params: ShowDocumentParams,
        connection: &ConnectionKey,
        connection_generation: u64,
        held: Option<&crate::lsp::diagnostic_cache::HeldStamp>,
    ) -> ShowDocumentParams {
        // `external: true` is a browser/OS resource, never a virtual document.
        if params.external == Some(true) {
            return params;
        }
        // `resolve_virtual_uri` returns `None` for any non-virtual URI (it parses
        // the region_id first), so a separate `is_virtual_uri` check would just
        // parse the URL twice.
        let Some((host_url, region_id)) =
            self.bridge.resolve_virtual_uri(params.uri.as_str()).await
        else {
            return params; // not a currently-open virtual document
        };
        let Ok(host_uri) = super::url_to_uri(&host_url) else {
            return params;
        };

        // Only a selection needs the (live-parse) region offset, so skip
        // resolving it when there's nothing to translate.
        if params.selection.is_some() {
            let offset = self.selection_offset(
                params.uri.as_str(),
                connection,
                connection_generation,
                &host_url,
                &region_id,
                held,
            );
            match offset {
                Some(offset) => return Self::apply_host_translation(params, host_uri, &offset),
                // No offset the selection can be trusted with: drop it — it
                // would point at the wrong place — but still open the host
                // document below.
                None => {
                    log::debug!(
                        target: "kakehashi::bridge",
                        "dropped the selection of a window/showDocument in {}: its region does \
                         not resolve, or the server is not confirmed to have its current text",
                        params.uri.as_str()
                    );
                    params.selection = None;
                }
            }
        }
        params.uri = host_uri;
        params
    }

    /// Rewrite `params` to the host document: set `uri`, and translate the
    /// `selection` (if any) from virtual to host coordinates. Pure mutation,
    /// split out so it can be unit-tested without a live parse.
    fn apply_host_translation(
        mut params: ShowDocumentParams,
        host_uri: tower_lsp_server::ls_types::Uri,
        offset: &RegionOffset,
    ) -> ShowDocumentParams {
        if let Some(range) = params.selection.as_mut() {
            translate_virtual_range_to_host(range, offset);
        }
        params.uri = host_uri;
        params
    }

    /// The region's current host offset, rebuilt from the live parse via the
    /// shared [`resolve_region`], if it belongs to the text the requesting
    /// process was last sent for `virtual_uri`, and through the text the
    /// connection held as the request was read (`held`; see
    /// [`held_region_geometry`]). showDocument only needs the offset (it
    /// translates a single selection, not an edit), so the region-end bound and
    /// contiguity marker are discarded.
    fn selection_offset(
        &self,
        virtual_uri: &str,
        connection: &ConnectionKey,
        connection_generation: u64,
        host_url: &Url,
        region_id: &str,
        held: Option<&crate::lsp::diagnostic_cache::HeldStamp>,
    ) -> Option<RegionOffset> {
        // Read before the geometry, for the reason given in
        // `ApplyEditTranslator::translate_arrived_at`.
        let sent = self
            .bridge
            .last_sent(virtual_uri, connection, connection_generation)?;
        let live = resolve_region(
            &self.documents,
            &self.language,
            &self.bridge,
            host_url,
            region_id,
        )
        .filter(|live| sent.is_text(&live.resolved.virtual_content))?;
        held_region_geometry(&self.bridge, host_url, region_id, virtual_uri, live, held)
            .map(|(offset, _region_end, _contiguous, _language)| offset)
    }
}

#[cfg(test)]
mod tests {
    use super::super::region_offset::test_support::HostWithBlock;
    use super::*;
    use crate::lsp::bridge::VirtualDocumentUri;
    use std::str::FromStr;
    use tower_lsp_server::ls_types::{Position, Range, Uri};

    fn translator() -> ShowDocumentTranslator {
        ShowDocumentTranslator::new(
            Arc::new(DocumentStore::new()),
            Arc::new(LanguageCoordinator::new()),
            Arc::new(BridgeCoordinator::new()),
        )
    }

    fn test_connection() -> ConnectionKey {
        ConnectionKey::for_server("lua_ls")
    }

    fn params(uri: &str) -> ShowDocumentParams {
        ShowDocumentParams {
            uri: Uri::from_str(uri).unwrap(),
            external: None,
            take_focus: None,
            selection: Some(Range::new(Position::new(1, 2), Position::new(3, 4))),
        }
    }

    #[tokio::test]
    async fn passes_through_non_virtual_uri_unchanged() {
        let original = params("file:///project/main.rs");
        let out = translator()
            .translate(original.clone(), &test_connection(), 0, None)
            .await;
        assert_eq!(out, original);
    }

    #[tokio::test]
    async fn passes_through_external_resource_unchanged() {
        let mut original = params("https://example.com/");
        original.external = Some(true);
        let out = translator()
            .translate(original.clone(), &test_connection(), 0, None)
            .await;
        assert_eq!(out, original);
    }

    #[tokio::test]
    async fn passes_through_unknown_virtual_uri_unchanged() {
        // A well-formed virtual URI that no open document maps to: the tracker
        // miss must fall back to verbatim forwarding (no host translation).
        let host = Uri::from_str("file:///project/doc.md").unwrap();
        let virtual_uri =
            VirtualDocumentUri::new(&host, "lua", "01ARZ3NDEKTSV4RRFFQ69G5FAV").to_uri_string();
        assert!(VirtualDocumentUri::is_virtual_uri(&virtual_uri));

        let original = params(&virtual_uri);
        let out = translator()
            .translate(original.clone(), &test_connection(), 0, None)
            .await;
        assert_eq!(out, original);
    }

    /// Ask to show virtual `(0, character)`, one character wide; returns where
    /// the host selection starts. The host document is opened either way.
    async fn show_char(
        host: &HostWithBlock,
        connection: &ConnectionKey,
        character: u32,
    ) -> Option<Position> {
        show_char_from(host, connection, 0, character).await
    }

    /// [`show_char`], from the process of `connection_generation`.
    async fn show_char_from(
        host: &HostWithBlock,
        connection: &ConnectionKey,
        connection_generation: u64,
        character: u32,
    ) -> Option<Position> {
        let mut request = params(&host.virtual_uri.to_uri_string());
        request.selection = Some(Range::new(
            Position::new(0, character),
            Position::new(0, character + 1),
        ));
        let shown = ShowDocumentTranslator::new(
            Arc::clone(&host.documents),
            Arc::clone(&host.language),
            Arc::clone(&host.bridge),
        )
        .translate(request, connection, connection_generation, None)
        .await;
        assert_eq!(shown.uri.as_str(), "file:///project/doc.md");
        shown.selection.map(|selection| selection.start)
    }

    /// Between the parse of a host edit and its `didChange`, a selection is
    /// computed for the old text and would cover the wrong characters, wherever
    /// in the block the host edit was.
    #[rstest::rstest]
    #[case::inside(8..9, "", 5)]
    #[case::first_byte_deleted(7..8, "", 5)]
    #[case::text_added_at_the_start(7..7, "zz", 8)]
    #[tokio::test]
    async fn drops_the_selection_until_the_server_was_sent_the_current_text(
        #[case] range: std::ops::Range<usize>,
        #[case] replacement: &str,
        #[case] x_after: u32,
    ) {
        let connection = test_connection();
        let mut host = HostWithBlock::new();
        host.open_on(&connection).await;
        assert_eq!(
            show_char(&host, &connection, 6).await,
            Some(Position::new(1, 6))
        );

        host.edit(range, replacement);
        assert_eq!(show_char(&host, &connection, 6).await, None);

        assert_eq!(host.forward_to(&connection).await, Some(2));
        assert_eq!(
            show_char(&host, &connection, x_after).await,
            Some(Position::new(1, x_after))
        );
    }

    /// A host edit outside the block sends no `didChange`: the server's text
    /// stays right and only its place moves.
    #[tokio::test]
    async fn keeps_the_selection_after_a_host_edit_outside_the_region() {
        let connection = test_connection();
        let mut host = HostWithBlock::new();
        host.open_on(&connection).await;
        host.edit(0..0, "# title\n\n");
        assert_eq!(host.forward_to(&connection).await, None);
        assert_eq!(
            show_char(&host, &connection, 6).await,
            Some(Position::new(3, 6))
        );
    }

    /// What another connection was sent says nothing about this one's text.
    #[tokio::test]
    async fn drops_the_selection_in_a_document_only_another_connection_has_open() {
        let host = HostWithBlock::new();
        host.open_on(&ConnectionKey::for_server("emmylua")).await;
        assert_eq!(show_char(&host, &test_connection(), 6).await, None);
    }

    /// A process being replaced can still send. Its successor uses the same key
    /// but was sent other text.
    #[tokio::test]
    async fn drops_the_selection_of_a_replaced_process() {
        let connection = test_connection();
        let mut host = HostWithBlock::new();
        host.open_on(&connection).await;
        // `local x` becomes `lcal x`.
        host.edit(8..9, "");
        host.replace_process(&connection).await;

        assert_eq!(show_char_from(&host, &connection, 0, 6).await, None);
        assert_eq!(
            show_char_from(&host, &connection, 1, 5).await,
            Some(Position::new(1, 5))
        );
    }

    #[test]
    fn apply_host_translation_rewrites_uri_and_translates_selection() {
        let host = Uri::from_str("file:///project/doc.md").unwrap();
        let virtual_uri =
            VirtualDocumentUri::new(&host, "lua", "01ARZ3NDEKTSV4RRFFQ69G5FAV").to_uri_string();
        let mut original = params(&virtual_uri);
        // Selection on virtual line 0 so both the line and column offsets apply.
        original.selection = Some(Range::new(Position::new(0, 2), Position::new(0, 6)));

        // Region starts at host line 10, column 5.
        let out = ShowDocumentTranslator::apply_host_translation(
            original,
            host.clone(),
            &RegionOffset::new(10, 5),
        );

        assert_eq!(out.uri, host);
        assert_eq!(
            out.selection,
            Some(Range::new(Position::new(10, 7), Position::new(10, 11))),
            "line 0 selection shifts by the region's (line, column) offset"
        );
    }

    #[test]
    fn apply_host_translation_without_selection_only_rewrites_uri() {
        let host = Uri::from_str("file:///project/doc.md").unwrap();
        let mut original = params("file:///ignored.lua");
        original.selection = None;

        let out = ShowDocumentTranslator::apply_host_translation(
            original,
            host.clone(),
            &RegionOffset::new(3, 0),
        );

        assert_eq!(out.uri, host);
        assert_eq!(out.selection, None);
    }
}
