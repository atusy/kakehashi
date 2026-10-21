//! Rebuild an injection region's current host offset from the live parse.
//!
//! Shared by translators of inbound (downstream → editor) payloads that must
//! map virtual-document coordinates back to the host document —
//! `window/showDocument` ([`ShowDocumentTranslator`]) and `workspace/applyEdit`
//! ([`ApplyEditTranslator`]) — and by the `*/resolve` staleness gates
//! (completion, code action, code lens, document link, inlay hint), which
//! compare the rebuilt offset against the snapshot their envelope carries
//! (code lens and document link compare the region's text as well),
//! and by the cross-region navigation mapping, which translates goto and
//! references hits in other regions through the rebuilt geometry.
//! The offset is rebuilt exactly as the goto request path does (`region_id →
//! node byte range → resolve injection → RegionOffset`), so neither inbound
//! translation nor a resolve gate can disagree with goto on the same region.
//! The region's content-precise host end and contiguity are returned
//! alongside so an edit translator can reject a range that escapes the
//! region or targets a combined document with masked host gaps. The
//! lifetime (incarnation) gate every resolve shares, and the revision gate
//! the code action resolve adds, live here too.
//!
//! The live parse can be ahead of the text a downstream server has, because
//! the `didChange` goes out after the parse is published. A caller mapping
//! positions the server chose by itself must therefore compare the region's
//! text, which [`resolve_region`] returns with the geometry, with what that
//! server was last sent (`BridgeCoordinator::last_sent`).
//!
//! [`ShowDocumentTranslator`]: super::show_document_translation::ShowDocumentTranslator
//! [`ApplyEditTranslator`]: super::apply_edit_translation::ApplyEditTranslator

use std::sync::Arc;

use tower_lsp_server::ls_types::Position;
use url::Url;

use super::Kakehashi;
use crate::document::DocumentStore;
use crate::language::injection::ResolvedInjection;
use crate::language::{InjectionResolver, LanguageCoordinator};
use crate::lsp::bridge::{
    BridgeCoordinator, EnvelopeOffset, RegionOffset, block_text_stamp, region_host_end,
};

/// How long a resolve gate waits for the post-edit reparse before it reads the
/// region as stale. Matches the request handlers' stale-snapshot deadline.
const RESOLVE_PARSE_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

impl Kakehashi {
    /// Whether the host document is still at the text revision a resolve
    /// envelope was minted at. A same-shape edit inside a region keeps its
    /// geometry, so comparing the geometry alone admits it, yet the
    /// downstream's lazily materialized fields were computed against the
    /// previous text; the revision stamp is what refuses that. Envelopes
    /// without a stamp (a mangled echo) fail closed.
    pub(super) fn document_revision_is_current(
        &self,
        host_url: &Url,
        expected: Option<u64>,
    ) -> bool {
        expected.is_some_and(|expected| {
            self.documents
                .get(host_url)
                .is_some_and(|document| document.content_version() == expected)
        })
    }

    /// Whether the host document is still the lifetime a resolve envelope
    /// was minted under. A close and reopen restarts the revision count, so
    /// the revision alone cannot tell a reopened document from the one the
    /// item was computed on. Envelopes without a stamp fail closed.
    pub(super) fn host_incarnation_is_current(
        &self,
        host_url: &Url,
        expected: Option<u64>,
    ) -> bool {
        expected.is_some_and(|expected| {
            self.bridge.pool_arc().current_host_incarnation(host_url) == Some(expected)
        })
    }

    /// The parse wait a resolve gate pays before rebuilding its region: a hard
    /// bound, unlike the request handlers' wait, whose first-parse backstop
    /// (15s) is right for a request that needs an answer and wrong for a
    /// gate that fails soft. A reparse still running when it expires reads as
    /// a stale region; a close+reopen that lands between the lifetime check
    /// and this wait would otherwise park the resolve on the reopened
    /// lifetime's first parse.
    pub(super) async fn wait_for_resolve_parse(&self, host_url: &Url) {
        let _ = tokio::time::timeout(
            RESOLVE_PARSE_WAIT,
            self.wait_for_current_snapshot(host_url, RESOLVE_PARSE_WAIT),
        )
        .await;
    }

    /// Whether the injection region a resolve envelope names still resolves
    /// to the offset snapshot the envelope carries, and still has the text the
    /// item was made for.
    ///
    /// Re-resolves the region from the live parse and compares the WHOLE
    /// effective offset (start line plus every per-line column offset), so a
    /// region that moved, was invalidated, or had an interior blockquote
    /// prefix edited is reported stale — translating the resolved payload with
    /// the snapshot offset would bind it to wrong host coordinates then. The
    /// live offset is the same `#offset!`/`#trim!`-adjusted geometry the
    /// envelope was minted from, so regions under those directives (markdown
    /// frontmatter, blockquote prose) compare equal while unchanged.
    ///
    /// The offset alone admits every edit that leaves the region's start and
    /// its line prefixes in place, such as a changed word or, without prefixes,
    /// an added line, so the text is compared as well ([`block_text_stamp`]).
    /// An edit outside the region that neither moves it nor changes its extent
    /// changes neither. An envelope without a stamp (a mangled echo) fails
    /// closed.
    ///
    /// The code-lens and document-link gates ask exactly this question and
    /// share this one answer, so they cannot drift. Completion, code action
    /// and inlay hint need the region end and contiguity as well, so they
    /// call [`resolve_region_offset`] directly and compare the same offset.
    ///
    /// The envelope's host incarnation is checked first, then the document
    /// is awaited to its current parse: `didChange` clears
    /// the tree and reparses off-ingress, and a resolve issued in that window
    /// would otherwise find no snapshot and report the region stale.
    ///
    /// Contiguity is deliberately NOT required here. A non-contiguous
    /// combined region masks its host gaps with whitespace, so its line
    /// geometry — and therefore range translation — stays valid; only
    /// edit-carrying methods are refused on such regions
    /// (`method_requires_contiguous_injection`), and code lenses and document
    /// links are minted for them on purpose. Refusing to resolve what was
    /// deliberately produced would leave those items permanently unresolved.
    pub(super) async fn region_is_fresh(
        &self,
        host_uri: &str,
        region_id: &str,
        offset: &EnvelopeOffset,
        incarnation: Option<u64>,
        injection_language: &str,
        text_stamp: Option<&str>,
    ) -> bool {
        let Ok(host_url) = Url::parse(host_uri) else {
            return false;
        };
        // Lifetime first: an item from a closed and reopened document would
        // otherwise park on the reopened lifetime's first parse only to be
        // refused by the region rebuild.
        if !self.host_incarnation_is_current(&host_url, incarnation) {
            return false;
        }
        self.wait_for_resolve_parse(&host_url).await;
        resolve_region(
            &self.documents,
            &self.language,
            &self.bridge,
            &host_url,
            region_id,
        )
        // The language too: an edit can re-route a region (a shebang change
        // under an `unknown` injection) while keeping its id and geometry,
        // and an item produced for the old language must not resolve on the
        // server the region now routes to. An envelope with no language
        // (cleared by the client) names no region.
        .is_some_and(|live| {
            let same_text = text_stamp == Some(block_text_stamp(&live.virtual_content).as_str());
            let (live_offset, _, _, live_language) = resolved_region_geometry(live);
            same_text
                && live_offset == RegionOffset::from(offset)
                && live_language == injection_language
        })
    }
}

/// Rebuild the region's current host offset from the live parse, keyed by its
/// `region_id` (a ULID in production). Returns `None` when the offset can't be
/// rebuilt: region invalidated by edits (`lookup_node` misses), a `region_id`
/// whose tracked geometry/layer no longer exists in the live parse, or a
/// missing document/snapshot/language/query. The third tuple field reports
/// whether the virtual content maps to one contiguous host span; the fourth
/// is the region's live injection language, so a resolve gate can refuse an
/// envelope whose echoed language no longer names this region.
pub(super) fn resolve_region_offset(
    documents: &DocumentStore,
    language: &Arc<LanguageCoordinator>,
    bridge: &BridgeCoordinator,
    host_url: &Url,
    region_id: &str,
) -> Option<(RegionOffset, Position, bool, String)> {
    resolve_region(documents, language, bridge, host_url, region_id).map(resolved_region_geometry)
}

/// Resolve geometry and content from the same current snapshot.
pub(super) fn resolve_region(
    documents: &DocumentStore,
    language: &Arc<LanguageCoordinator>,
    bridge: &BridgeCoordinator,
    host_url: &Url,
    region_id: &str,
) -> Option<ResolvedInjection> {
    resolve_regions_at(documents, language, bridge, host_url, &[region_id], None)
        .pop()
        .flatten()
}

/// [`resolve_region`] for several regions of one host, in order, from one
/// snapshot: the host's injections are collected once for all of them. When
/// `revision` — the `(incarnation, content_version)` a request resolved its
/// own region at — is given, every region is refused (`None`) unless the
/// current snapshot is at it: a caller translating a downstream answer
/// computed for that revision must not map it through a later edit's
/// geometry.
pub(super) fn resolve_regions_at(
    documents: &DocumentStore,
    language: &Arc<LanguageCoordinator>,
    bridge: &BridgeCoordinator,
    host_url: &Url,
    region_ids: &[&str],
    revision: Option<(u64, u64)>,
) -> Vec<Option<ResolvedInjection>> {
    let resolve = || {
        // Snapshot is owned, so the document handle (a store lock) is released
        // before `detect_document_language` reaches back into the store.
        let snapshot = documents.get(host_url)?.snapshot()?;
        if revision.is_some_and(|revision| {
            revision != (snapshot.incarnation(), snapshot.content_version())
        }) {
            return None;
        }
        let language_name = super::detect_document_language(language, documents, host_url)?;
        let injection_query = language.injection_query(&language_name)?;
        // Exact-ID resolution also validates the tracker incarnation and
        // rejects an edit race: if this snapshot no longer contains the
        // tracked layer, no candidate has the ID and callers fall back safely.
        Some(InjectionResolver::resolve_by_region_ids(
            language,
            bridge.node_tracker(),
            host_url,
            snapshot.tree(),
            snapshot.text(),
            injection_query.as_ref(),
            region_ids,
            snapshot.incarnation(),
        ))
    };
    resolve().unwrap_or_else(|| region_ids.iter().map(|_| None).collect())
}

/// Same rebuild under the name the call hierarchy gate was written against
/// before the language joined the [`resolve_region_offset`] tuple.
pub(super) fn resolve_region_offset_and_language(
    documents: &DocumentStore,
    language: &Arc<LanguageCoordinator>,
    bridge: &BridgeCoordinator,
    host_url: &Url,
    region_id: &str,
) -> Option<(RegionOffset, Position, bool, String)> {
    resolve_region_offset(documents, language, bridge, host_url, region_id)
}

/// Consume a resolved region into the geometry shared by freshness and edit
/// validation. The end is derived from the exact virtual content rather than
/// the raw content-node range, whose trailing named children may be excluded.
pub(super) fn resolved_region_geometry(
    resolved: ResolvedInjection,
) -> (RegionOffset, Position, bool, String) {
    let start_line = resolved.region.line_range.start;
    let offset = RegionOffset::with_protected_blank_rows(
        start_line,
        resolved.line_column_offsets,
        &resolved.protected_blank_rows,
    );
    let region_end = region_host_end(&resolved.virtual_content, &offset);
    (
        offset,
        region_end,
        resolved.contiguous,
        resolved.injection_language,
    )
}

/// A parsed host document with one injected block, for testing the translators
/// of server-initiated payloads between a host edit and its `didChange`.
#[cfg(test)]
pub(super) mod test_support {
    use super::*;
    use crate::language::node_tracker::EditInfo;
    use crate::lsp::bridge::{ConnectionKey, VirtualDocumentUri};

    /// The block's content starts at host line 1, byte 7; `x` is its virtual
    /// `(0, 6)-(0, 7)`.
    const TEXT: &str = "```lua\nlocal x = 1\nlocal y = 2\nprint(x)\n```\n";

    pub(in crate::lsp::lsp_impl) struct HostWithBlock {
        pub(in crate::lsp::lsp_impl) documents: Arc<DocumentStore>,
        pub(in crate::lsp::lsp_impl) language: Arc<LanguageCoordinator>,
        pub(in crate::lsp::lsp_impl) bridge: Arc<BridgeCoordinator>,
        pub(in crate::lsp::lsp_impl) virtual_uri: VirtualDocumentUri,
        url: Url,
        text: String,
        grammar: tree_sitter::Language,
    }

    impl HostWithBlock {
        /// The document is parsed; no connection has the block open yet.
        pub(in crate::lsp::lsp_impl) fn new() -> Self {
            let grammar: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
            let query = tree_sitter::Query::new(
                &grammar,
                "(fenced_code_block (info_string (language) @injection.language) \
                 (code_fence_content) @injection.content)",
            )
            .expect("valid injection query");
            let language = Arc::new(LanguageCoordinator::new());
            language
                .language_registry_for_parallel()
                .register("markdown".to_string(), grammar.clone());
            language
                .query_store()
                .insert_injection_query("markdown".to_string(), Arc::new(query));

            let documents = Arc::new(DocumentStore::new());
            let bridge = Arc::new(BridgeCoordinator::new());
            let url = Url::parse("file:///project/doc.md").unwrap();
            let tree = parse(&grammar, TEXT);
            let incarnation = documents.insert(
                url.clone(),
                TEXT.to_string(),
                Some("markdown".to_string()),
                Some(tree.clone()),
            );
            let query = language.injection_query("markdown").expect("registered");
            let block = InjectionResolver::resolve_all(
                &language,
                bridge.node_tracker(),
                &url,
                &tree,
                TEXT,
                &query,
                incarnation,
            )
            .pop()
            .expect("the block resolves");
            let virtual_uri = VirtualDocumentUri::new(
                &crate::lsp::lsp_impl::url_to_uri(&url).unwrap(),
                &block.injection_language,
                &block.region.region_id,
            );
            Self {
                documents,
                language,
                bridge,
                virtual_uri,
                url,
                text: TEXT.to_string(),
                grammar,
            }
        }

        /// Edit the document and publish its new parse, but send nothing
        /// downstream: the state a server-initiated message can find.
        pub(in crate::lsp::lsp_impl) fn edit(
            &mut self,
            range: std::ops::Range<usize>,
            replacement: &str,
        ) {
            let invalidated = self.bridge.apply_input_edits(
                &self.url,
                &[EditInfo::new(
                    range.start,
                    range.end,
                    range.start + replacement.len(),
                )],
            );
            assert!(
                invalidated.is_empty(),
                "the test edit must keep the region alive, or a refusal would not come from the text check"
            );
            self.text.replace_range(range, replacement);
            self.documents.update_document(
                self.url.clone(),
                self.text.clone(),
                Some(parse(&self.grammar, &self.text)),
            );
        }

        /// The block's text as of the current parse.
        fn content(&self) -> String {
            resolve_region(
                &self.documents,
                &self.language,
                &self.bridge,
                &self.url,
                self.virtual_uri.region_id(),
            )
            .expect("the block resolves")
            .virtual_content
        }

        /// Open the block on `connection` with its current text.
        pub(in crate::lsp::lsp_impl) async fn open_on(&self, connection: &ConnectionKey) {
            self.bridge
                .pool()
                .open_document_with_content_for_test(
                    &self.url,
                    &self.virtual_uri,
                    connection,
                    &self.content(),
                )
                .await;
        }

        /// Replace the process of `connection` by one that has the block open
        /// with its current text.
        pub(in crate::lsp::lsp_impl) async fn replace_process(&self, connection: &ConnectionKey) {
            self.bridge
                .pool()
                .replace_process_for_test(connection)
                .await;
            self.open_on(connection).await;
        }

        /// Forward the block's current text to `connection`; returns the
        /// version sent, `None` when the text is unchanged.
        pub(in crate::lsp::lsp_impl) async fn forward_to(
            &self,
            connection: &ConnectionKey,
        ) -> Option<i32> {
            self.bridge
                .pool()
                .forward_content_for_test(&self.virtual_uri, connection, &self.content())
                .await
        }
    }

    fn parse(grammar: &tree_sitter::Language, text: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(grammar).expect("load grammar");
        parser.parse(text, None).expect("parse")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::language::injection::{CacheableInjectionRegion, ResolvedInjection};

    #[test]
    fn geometry_uses_virtual_content_end_not_raw_node_end() {
        let resolved = ResolvedInjection {
            region: CacheableInjectionRegion {
                language: "rust".to_string(),
                byte_range: 10..99,
                line_range: 2..3,
                start_column: 3,
                region_id: "region".to_string(),
                content_hash: 0,
            },
            injection_language: "rust".to_string(),
            virtual_content: "x".to_string(),
            line_column_offsets: vec![3],
            protected_blank_rows: Vec::new(),
            container_blank_rows: Vec::new(),
            contiguous: true,
        };

        let (_, region_end, _, _) = resolved_region_geometry(resolved);

        assert_eq!(region_end, Position::new(2, 4));
    }

    const FENCE_QUERY: &str = "((fenced_code_block (info_string (language) @injection.language) \
        (code_fence_content) @injection.content))";
    const COMBINED_FENCE_QUERY: &str = "((fenced_code_block (info_string (language) \
        @injection.language) (code_fence_content) @injection.content) \
        (#set! injection.combined))";
    const COMBINED_HOST: &str = "> ```py\n> a = 1\n> ```\n\n```py\nb = 2\n\nc = 3\n```\n";
    const INLINE_QUERY: &str =
        "((inline) @injection.content (#set! injection.language \"markdown_inline\"))";

    /// The regions injection discovery finds in a markdown `host`.
    fn discover(host: &str, query: &str) -> Vec<ResolvedInjection> {
        discover_in(tree_sitter_md::LANGUAGE.into(), host, query)
    }

    /// The regions injection discovery finds in a `host` of `language`.
    fn discover_in(
        language: tree_sitter::Language,
        host: &str,
        query: &str,
    ) -> Vec<ResolvedInjection> {
        let md = language;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&md).unwrap();
        let tree = parser.parse(host, None).unwrap();
        let query = tree_sitter::Query::new(&md, query).unwrap();
        crate::language::InjectionResolver::resolve_all(
            &LanguageCoordinator::new(),
            &crate::language::NodeTracker::new(),
            &Url::parse("file:///test.md").unwrap(),
            &tree,
            host,
            &query,
            0,
        )
    }

    /// Whether the edit checks the bridge applies take a host `edit` on the
    /// region discovered from `host`, through the production geometry.
    fn accepts(resolved: ResolvedInjection, edit: &tower_lsp_server::ls_types::TextEdit) -> bool {
        let host_uri: tower_lsp_server::ls_types::Uri = "file:///test.md".parse().unwrap();
        let workspace_edit = tower_lsp_server::ls_types::WorkspaceEdit {
            changes: Some(
                [(host_uri.clone(), vec![edit.clone()])]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        };
        let (offset, region_end, _, _) = resolved_region_geometry(resolved);
        crate::lsp::bridge::workspace_edit_within_region(
            &workspace_edit,
            &host_uri,
            &offset,
            region_end,
        ) && crate::lsp::bridge::workspace_edit_preserves_line_prefixes(
            &workspace_edit,
            &host_uri,
            &offset,
            region_end,
        )
    }

    fn edit(
        start: (u32, u32),
        end: (u32, u32),
        new_text: &str,
    ) -> tower_lsp_server::ls_types::TextEdit {
        tower_lsp_server::ls_types::TextEdit {
            range: tower_lsp_server::ls_types::Range::new(
                Position::new(start.0, start.1),
                Position::new(end.0, end.1),
            ),
            new_text: new_text.to_string(),
        }
    }

    /// Edits on rows recording no prefix that are not blank rows of a
    /// prefixed block are judged as on any content row. Each accepted edit
    /// is applied to the host, and discovery reads back the edited text.
    #[rstest::rstest]
    // A blockquote paragraph's lazy continuation row "b".
    #[case::lazy_continuation_in_a_blockquote(
        "> a\nb\n> c\n", INLINE_QUERY, 0, ((1, 0), (1, 1), "x"), "a\nx\nc"
    )]
    // A list item paragraph's lazy continuation row "b".
    #[case::lazy_continuation_in_a_list_item(
        "- a\nb\n  c\n", INLINE_QUERY, 0, ((1, 0), (1, 1), "x"), "a\nx\nc"
    )]
    // A combined region: a blockquoted fence, then a plain fence whose rows
    // record no prefix. Its code row "b = 2" ...
    #[case::plain_fence_row_after_a_blockquoted_fence(
        COMBINED_HOST,
        COMBINED_FENCE_QUERY,
        0,
        ((5, 0), (5, 1), "z"),
        "a = 1\n\n\n\nz = 2\n\nc = 3\n"
    )]
    // ... and its own blank row.
    #[case::plain_fence_blank_row_after_a_blockquoted_fence(
        COMBINED_HOST,
        COMBINED_FENCE_QUERY,
        0,
        ((6, 0), (6, 0), "x"),
        "a = 1\n\n\n\nb = 2\nx\nc = 3\n"
    )]
    fn an_edit_on_an_unprefixed_content_row_is_accepted(
        #[case] host: &str,
        #[case] query: &str,
        #[case] region: usize,
        #[case] change: ((u32, u32), (u32, u32), &str),
        #[case] expected_virtual: &str,
    ) {
        let resolved = discover(host, query).swap_remove(region);
        let change = edit(change.0, change.1, change.2);
        assert!(accepts(resolved, &change), "{change:?} must be accepted");
        let edited = crate::text::edit::apply_text_edits(host, &[change]);
        assert_eq!(
            discover(&edited, query)[region].virtual_content,
            expected_virtual
        );
    }

    /// Discovery's list-item fence: its blank rows stay protected through
    /// the production geometry, and a blank line added there still applies.
    #[test]
    fn a_list_item_fence_keeps_its_blank_rows_protected() {
        let host = "- item\n\n  ```py\n  a = 1\n\n\n  ```\n";
        let resolved = || discover(host, FENCE_QUERY).swap_remove(0);
        assert!(!accepts(resolved(), &edit((4, 0), (4, 0), "b = 2")));
        assert!(!accepts(resolved(), &edit((5, 0), (5, 0), "b = 2\n")));
        assert!(accepts(resolved(), &edit((4, 0), (4, 0), "\n")));
    }

    /// A string whose content has an escape sequence records per-line
    /// offsets, the first being where the string opens mid-line. That is no
    /// container prefix: the blank rows inside the string are content rows
    /// of the host language, and text written there is judged as anywhere.
    #[test]
    fn a_blank_row_inside_a_string_opening_mid_line_is_not_protected() {
        let host = "x = \"\"\"a\n\nb\\tc\n\nd\"\"\"\n";
        let query = "((string (string_content) @injection.content) \
            (#set! injection.language \"sql\"))";
        let discover = |host: &str| discover_in(tree_sitter_python::LANGUAGE.into(), host, query);
        let resolved = discover(host).swap_remove(0);
        assert_eq!(resolved.line_column_offsets, vec![7, 0, 3, 0, 0]);

        let change = edit((1, 0), (1, 0), "z");
        assert!(accepts(resolved, &change), "{change:?} must be accepted");
        let edited = crate::text::edit::apply_text_edits(host, &[change]);
        assert_eq!(discover(&edited)[0].virtual_content, "a\nz\nbc\n\nd");
    }

    /// Discovery marks only blank rows of markdown container blocks.
    #[rstest::rstest]
    #[case::list_fence_trailing_blank_rows("- item\n\n  ```py\n  a = 1\n\n\n  ```\n", FENCE_QUERY, vec![1, 2])]
    #[case::list_fence_leading_blank_rows("- item\n\n  ```py\n\n\n  a = 1\n  ```\n", FENCE_QUERY, vec![0, 1])]
    #[case::ordered_list_fence("1. item\n\n   ```py\n   a\n\n   b\n   ```\n", FENCE_QUERY, vec![1])]
    #[case::blockquote_fence("> ```py\n> a\n>\n> b\n> ```\n", FENCE_QUERY, vec![])]
    // A list fence holding only blank rows: the opener's indentation anchors.
    #[case::blank_only_list_fence("- item\n\n  ```py\n\n  ```\n", FENCE_QUERY, vec![0])]
    #[case::two_blank_rows_only_list_fence("- item\n\n  ```py\n\n\n  ```\n", FENCE_QUERY, vec![0, 1])]
    #[case::blank_only_blockquote_fence("> ```py\n>\n> ```\n", FENCE_QUERY, vec![])]
    // Opened on the item's own line: the marker gives the content column.
    #[case::blank_only_fence_on_the_marker_line("- ```py\n\n  ```\n", FENCE_QUERY, vec![0])]
    #[case::blank_only_fence_on_an_ordered_marker_line("10. ```py\n\n    ```\n", FENCE_QUERY, vec![0])]
    #[case::blank_only_fence_on_an_indented_marker_line("  - ```py\n\n    ```\n", FENCE_QUERY, vec![0])]
    #[case::blank_only_plain_fence("```py\n\n```\n", FENCE_QUERY, vec![])]
    // A blank row keeping less whitespace than the item's indentation.
    #[case::list_fence_short_whitespace_row("- item\n\n  ```py\n  a\n \n  b\n  ```\n", FENCE_QUERY, vec![1])]
    #[case::list_fence_short_whitespace_row_crlf("- item\r\n\r\n  ```py\r\n  a\r\n \r\n  b\r\n  ```\r\n", FENCE_QUERY, vec![1])]
    // A tab reaches the next tab stop (column 4), past a two-space item's
    // content, but short of a six-space item's.
    #[case::list_fence_tab_row("- item\n\n  ```py\n  a\n\t\n  b\n  ```\n", FENCE_QUERY, vec![])]
    #[case::six_space_list_fence_tab_row(
        "10.   item\n\n      ```py\n      a\n\t\n      b\n      ```\n",
        FENCE_QUERY,
        vec![1]
    )]
    // A blank row keeping the item's whole indentation is a content row.
    #[case::list_fence_full_whitespace_row("- item\n\n  ```py\n  a\n  \n  b\n  ```\n", FENCE_QUERY, vec![])]
    #[case::lazy_continuation("> a\nb\n> c\n", INLINE_QUERY, vec![])]
    fn discovery_marks_the_blank_rows_of_container_blocks(
        #[case] host: &str,
        #[case] query: &str,
        #[case] expected: Vec<u32>,
    ) {
        assert_eq!(discover(host, query)[0].protected_blank_rows, expected);
    }

    /// A blank row keeping one space of a two-space item records offset 1:
    /// text written there lands at host column 1, outside the item.
    #[test]
    fn a_short_whitespace_blank_row_of_a_list_item_fence_is_protected() {
        let host = "- item\n\n  ```py\n  a\n \n  b\n  ```\n";
        let resolved = || discover(host, FENCE_QUERY).swap_remove(0);
        assert_eq!(resolved().line_column_offsets, vec![2, 1, 2, 0]);
        assert!(!accepts(resolved(), &edit((4, 1), (4, 1), "x")));
        // Deleting the row's content still applies.
        assert!(accepts(resolved(), &edit((4, 1), (4, 1), "")));
    }

    /// A host that is not markdown never protects a row, even where an
    /// excluded child at a line start reads like a list marker (`123`,
    /// `1.`): only tree-sitter-md's container continuations are prefixes.
    #[rstest::rstest]
    #[case::digits("const a = [\n123,\n\n456];\n", "[\n,\n,\n]")]
    #[case::ordered_marker_like("const a = [\n1.,\n\n2.];\n", "[\n,\n,\n]")]
    fn a_non_markdown_host_with_list_like_children_protects_nothing(
        #[case] host: &str,
        #[case] expected_virtual: &str,
    ) {
        let query = "((array) @injection.content (#set! injection.language \"json\"))";
        let discover =
            |host: &str| discover_in(tree_sitter_javascript::LANGUAGE.into(), host, query);
        let resolved = discover(host).swap_remove(0);
        assert!(resolved.line_column_offsets.len() > 1 && resolved.line_column_offsets[1] > 0);
        assert_eq!(resolved.protected_blank_rows, Vec::<u32>::new());

        // A comma (no child node of its own) written on the blank row.
        let change = edit((2, 0), (2, 0), ",");
        assert!(accepts(resolved, &change), "{change:?} must be accepted");
        let edited = crate::text::edit::apply_text_edits(host, &[change]);
        assert_eq!(discover(&edited)[0].virtual_content, expected_virtual);
    }

    /// A blank row holding a tab gives a two-space item its indentation:
    /// text written after the tab stays in the item and reads back as
    /// written.
    #[test]
    fn a_tab_blank_row_of_a_two_space_list_item_fence_takes_text() {
        let host = "- item\n\n  ```py\n  a\n\t\n  b\n  ```\n";
        let resolved = discover(host, FENCE_QUERY).swap_remove(0);
        assert_eq!(resolved.line_column_offsets, vec![2, 1, 2, 0]);
        let change = edit((4, 1), (4, 1), "x");
        assert!(accepts(resolved, &change), "{change:?} must be accepted");
        let edited = crate::text::edit::apply_text_edits(host, &[change]);
        assert_eq!(
            discover(&edited, FENCE_QUERY)[0].virtual_content,
            "a\nx\nb\n"
        );
    }

    /// In a six-space item a tab reaches column 4, short of the content: text
    /// written after it would leave the item, so it is refused.
    #[test]
    fn a_tab_blank_row_of_a_six_space_list_item_fence_is_protected() {
        let host = "10.   item\n\n      ```py\n      a\n\t\n      b\n      ```\n";
        let resolved = discover(host, FENCE_QUERY).swap_remove(0);
        assert_eq!(resolved.line_column_offsets, vec![6, 1, 6, 0]);
        let change = edit((4, 1), (4, 1), "x");
        assert!(!accepts(resolved, &change));
        // Applied anyway, the text does not read back as written.
        let edited = crate::text::edit::apply_text_edits(host, &[change]);
        assert_ne!(
            discover(&edited, FENCE_QUERY)
                .first()
                .map(|r| r.virtual_content.as_str()),
            Some("a\nx\nb\n")
        );
    }

    /// A list fence holding only blank rows has no row with the item's
    /// indentation; the opener's anchors its rows. Text written there is
    /// refused, and a blank line added still applies and reads back.
    #[test]
    fn a_list_fence_holding_only_blank_rows_keeps_them_protected() {
        let host = "- item\n\n  ```py\n\n\n  ```\n";
        let resolved = || discover(host, FENCE_QUERY).swap_remove(0);
        assert_eq!(resolved().line_column_offsets, vec![0, 0, 0]);
        assert!(!accepts(resolved(), &edit((3, 0), (3, 0), "pass")));
        let change = edit((3, 0), (3, 0), "\n");
        assert!(accepts(resolved(), &change));
        let edited = crate::text::edit::apply_text_edits(host, &[change]);
        assert_eq!(discover(&edited, FENCE_QUERY)[0].virtual_content, "\n\n\n");
    }

    /// A fence holding only blank rows records no prefix anywhere: apart from
    /// refusing text on its protected rows, its edits are judged as main
    /// judges a plain fence. Blank lines, whitespace and deletions apply and
    /// read back as the server meant them.
    #[rstest::rstest]
    #[case::blank_line_added((3, 0), (3, 0), "\n", "\n\n")]
    #[case::row_deleted((3, 0), (4, 0), "", "")]
    #[case::whitespace_written((3, 0), (3, 0), "  ", "\n")]
    fn a_list_fence_holding_one_blank_row_takes_blank_edits(
        #[case] start: (u32, u32),
        #[case] end: (u32, u32),
        #[case] new_text: &str,
        #[case] expected_virtual: &str,
    ) {
        let host = "- item\n\n  ```py\n\n  ```\n";
        let resolved = || discover(host, FENCE_QUERY).swap_remove(0);
        assert_eq!(resolved().protected_blank_rows, vec![0]);
        assert!(!accepts(resolved(), &edit((3, 0), (3, 0), "pass")));

        let change = edit(start, end, new_text);
        assert!(accepts(resolved(), &change), "{change:?} must be accepted");
        let edited = crate::text::edit::apply_text_edits(host, &[change]);
        let read_back = discover(&edited, FENCE_QUERY);
        assert_eq!(
            read_back.first().map_or("", |r| r.virtual_content.as_str()),
            expected_virtual
        );
    }

    /// A fence opened on its list item's own line takes the item's content
    /// column from the marker: text written on its blank row is refused, a
    /// blank line still applies and reads back.
    #[test]
    fn a_blank_only_fence_on_the_marker_line_keeps_its_row_protected() {
        let host = "- ```py\n\n  ```\n";
        let resolved = || discover(host, FENCE_QUERY).swap_remove(0);
        assert_eq!(resolved().line_column_offsets, vec![0, 0]);
        assert!(!accepts(resolved(), &edit((1, 0), (1, 0), "x")));
        let change = edit((1, 0), (1, 0), "\n");
        assert!(accepts(resolved(), &change));
        let edited = crate::text::edit::apply_text_edits(host, &[change]);
        assert_eq!(discover(&edited, FENCE_QUERY)[0].virtual_content, "\n\n");
    }

    /// A blank-only list fence's region ends at column 0 of its closing
    /// fence's row, which records no prefix either: text written there lands
    /// before the fence's indentation and ends the item, so it is refused,
    /// as on the boundary row of a fence with text. A blank line inserted
    /// there still applies and reads back, and so does text on the leading
    /// protected row's refusal.
    #[test]
    fn a_blank_only_list_fence_refuses_text_at_its_region_end() {
        let host = "- item\n\n  ```py\n\n  ```\n";
        let resolved = || discover(host, FENCE_QUERY).swap_remove(0);
        let (_, region_end, _, _) = resolved_region_geometry(resolved());
        assert_eq!(region_end, Position::new(4, 0));
        assert!(!accepts(resolved(), &edit((4, 0), (4, 0), "pass\n")));
        // The leading edge: the protected first row refuses text already.
        assert!(!accepts(resolved(), &edit((3, 0), (3, 0), "pass")));

        let change = edit((4, 0), (4, 0), "\n");
        assert!(accepts(resolved(), &change));
        let edited = crate::text::edit::apply_text_edits(host, &[change]);
        assert_eq!(discover(&edited, FENCE_QUERY)[0].virtual_content, "\n\n");
    }
}
