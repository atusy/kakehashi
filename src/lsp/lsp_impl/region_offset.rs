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
        resolve_unprepared_region(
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
            same_text && offset.describes(&live_offset) && live_language == injection_language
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
///
/// A prepared region is not rebuildable either (see
/// [`resolve_unprepared_region`]).
pub(super) fn resolve_region_offset(
    documents: &DocumentStore,
    language: &Arc<LanguageCoordinator>,
    bridge: &BridgeCoordinator,
    host_url: &Url,
    region_id: &str,
) -> Option<(RegionOffset, Position, bool, String)> {
    resolve_unprepared_region(documents, language, bridge, host_url, region_id)
        .map(resolved_region_geometry)
}

/// [`resolve_region`] for what is translated by the region's offset alone.
///
/// A region whose document is prepared (or held back for its peer), or a
/// prepared text of which a server still holds, reads as not rebuildable: an
/// offset kept from one of its texts — a resolve envelope's — carries no map
/// and describes nothing its servers hold.
fn resolve_unprepared_region(
    documents: &DocumentStore,
    language: &Arc<LanguageCoordinator>,
    bridge: &BridgeCoordinator,
    host_url: &Url,
    region_id: &str,
) -> Option<ResolvedInjection> {
    let resolved = resolve_region(documents, language, bridge, host_url, region_id)?;
    if bridge.region_coordinates_may_be_prepared(host_url, &resolved.injection_language, region_id)
    {
        return None;
    }
    Some(resolved)
}

/// The geometry of a region just resolved (see [`resolve_region`]) for
/// coordinates a connection sent about `origin_uri`: through the text it
/// held when they were read (`held`; see `BridgeCoordinator::place_held`).
/// `None` when they describe no current host position — among them, once
/// the region resolves to another document than `origin_uri` (a shebang
/// edit re-routing it to another language under the same id): the
/// coordinates are the old document's, whose text and record the live
/// region's do not describe. Whether the region's text is the one the server
/// was last sent is for the caller to check first.
pub(super) fn held_region_geometry(
    bridge: &BridgeCoordinator,
    host_url: &Url,
    region_id: &str,
    origin_uri: &str,
    resolved: ResolvedInjection,
    held: Option<&crate::lsp::diagnostic_cache::HeldStamp>,
) -> Option<(RegionOffset, Position, bool, String)> {
    // Only once preparing is in play: without it, both documents' text is
    // the region's text as is, and placement stays what it always was.
    if bridge.pool().prepares() {
        let host = crate::lsp::lsp_impl::url_to_uri(host_url).ok()?;
        if crate::lsp::bridge::VirtualDocumentUri::new(
            &host,
            &resolved.injection_language,
            region_id,
        )
        .to_uri_string()
            != origin_uri
        {
            return None;
        }
    }
    let presentation = bridge.place_held(
        host_url,
        &resolved.injection_language,
        region_id,
        &resolved.virtual_content,
        held,
    );
    let (offset, region_end, contiguous, language) = resolved_region_geometry(resolved);
    let offset = presentation.into_offset(offset)?;
    Some((offset, region_end, contiguous, language))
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
    let offset = RegionOffset::with_per_line_offsets(start_line, resolved.line_column_offsets);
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
            Self::with_bridge(BridgeCoordinator::new(), TEXT)
        }

        /// Like [`Self::new`], where a peer can prepare the block, whose first
        /// line is indented by two columns: `x` is its virtual `(0, 8)-(0, 9)`,
        /// and `(0, 6)-(0, 7)` in the text [`Self::send_prepared`] sends.
        pub(in crate::lsp::lsp_impl) fn preparing() -> Self {
            let pool = Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
            let cancel = crate::lsp::CancelForwarder::new(Arc::clone(&pool));
            Self::with_bridge(
                BridgeCoordinator::with_cancel_forwarder(pool, cancel),
                &TEXT.replacen("local x", "  local x", 1),
            )
        }

        fn with_bridge(bridge: BridgeCoordinator, text: &str) -> Self {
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
            let bridge = Arc::new(bridge);
            let url = Url::parse("file:///project/doc.md").unwrap();
            let tree = parse(&grammar, text);
            let incarnation = documents.insert(
                url.clone(),
                text.to_string(),
                Some("markdown".to_string()),
                Some(tree.clone()),
            );
            let query = language.injection_query("markdown").expect("registered");
            let block = InjectionResolver::resolve_all(
                &language,
                bridge.node_tracker(),
                &url,
                &tree,
                text,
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
                text: text.to_string(),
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

        /// Send `connection`, which has the block open, its current text
        /// prepared by removing the first line's indent. Returns the stamp of
        /// a request this process sends from now on.
        pub(in crate::lsp::lsp_impl) fn send_prepared(
            &self,
            connection: &ConnectionKey,
            connection_generation: u64,
        ) -> crate::lsp::diagnostic_cache::HeldStamp {
            use crate::lsp::bridge::{Observed, VirtualLayout, apply_prepare_result};
            let content = self.content();
            let answer = serde_json::from_value(serde_json::json!({ "segments": [{
                "type": "content",
                "changes": [{
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 2 }
                    },
                    "newText": ""
                }]
            }] }))
            .expect("valid answer");
            let prepared =
                apply_prepare_result(&content, &VirtualLayout::single(&content), Some(answer))
                    .expect("the indent can be removed");
            assert_ne!(prepared.text, content);
            self.bridge.record_sent_prepared_for_test(
                &self.virtual_uri,
                connection,
                &prepared.text,
                &prepared.map,
            );
            let held = self
                .bridge
                .pool()
                .held_text(&self.virtual_uri.to_uri_string(), connection)
                .expect("recorded");
            crate::lsp::diagnostic_cache::HeldStamp {
                connection: connection.clone(),
                observed: Observed::Through {
                    generation: held.generation,
                    incarnation: connection_generation,
                },
                origin: None,
            }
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

    /// Coordinates a connection sent about one virtual document are placed
    /// only while its region still resolves to that document: re-routed to
    /// another language under the same id (a shebang edit), the region's
    /// text and records are another document's.
    #[tokio::test]
    async fn coordinates_are_placed_only_through_the_document_they_came_from() {
        use std::sync::Arc;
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
        let uri = url::Url::parse("file:///hinted.rs").unwrap();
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
        let origin = |language: &str| {
            crate::lsp::bridge::VirtualDocumentUri::new(&host, language, &region.region_id)
                .to_uri_string()
        };
        let place = |origin_uri: &str| {
            let resolved = resolve_region(
                &server.documents,
                &server.language,
                &server.bridge,
                &uri,
                &region.region_id,
            )?;
            held_region_geometry(
                &server.bridge,
                &uri,
                &region.region_id,
                origin_uri,
                resolved,
                None,
            )
        };
        assert!(place(&origin("rust")).is_some());
        assert!(place(&origin("python")).is_none());
    }

    /// The text stamp of a code lens or document link does not reopen what
    /// preparing closes: an item listed from a prepared text, or any item of a
    /// region prepared by now, is refused though the block's text is the same.
    #[tokio::test]
    async fn an_equal_text_stamp_does_not_make_a_prepared_region_fresh() {
        use std::sync::Arc;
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
        server
            .bridge
            .prepare_settings_changed(&Arc::new(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: [(
                    "peer".to_string(),
                    crate::lsp::bridge::test_helpers::devnull_config_for_language("rust"),
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            }));
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let uri = url::Url::parse("file:///resolved.rs").unwrap();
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
        let incarnation = server
            .documents
            .get(&uri)
            .map(|document| document.incarnation())
            .unwrap();
        server
            .bridge
            .pool_arc()
            .open_host_incarnation(&uri, incarnation)
            .await;
        let resolved = resolve_region(
            &server.documents,
            &server.language,
            &server.bridge,
            &uri,
            &region.region_id,
        )
        .unwrap();
        let block_text = resolved.virtual_content.clone();
        let live = resolved_region_geometry(resolved).0;
        let as_is = EnvelopeOffset::from(&live);
        let from_prepared = EnvelopeOffset {
            prepared: true,
            ..EnvelopeOffset::from(&live)
        };
        let stamp = block_text_stamp(&block_text);
        let fresh = async |offset: &EnvelopeOffset, stamp: &str| {
            server
                .region_is_fresh(
                    uri.as_str(),
                    &region.region_id,
                    offset,
                    Some(incarnation),
                    "rust",
                    Some(stamp),
                )
                .await
        };
        assert!(fresh(&as_is, &stamp).await);
        assert!(!fresh(&as_is, &block_text_stamp("other text")).await);
        assert!(!fresh(&from_prepared, &stamp).await);

        // Prepared since (the pair gained its peer): not rebuilt.
        let target = server.bridge.prepare_target("rust", "rust").unwrap();
        let answer =
            serde_json::from_value(serde_json::json!({"segments": [{"type": "content"}]})).unwrap();
        server.bridge.answer_prepare_for_test(
            &target,
            crate::lsp::bridge::PrepareInput {
                host_uri: &uri,
                host_language: "rust",
                injection_language: "rust",
                region_id: &region.region_id,
                virtual_text: &block_text,
                gaps: &[],
            },
            crate::lsp::bridge::PrepareAnswer::Prepared(Arc::new(
                crate::lsp::bridge::apply_prepare_result(
                    &block_text,
                    &crate::lsp::bridge::VirtualLayout::single(&block_text),
                    Some(answer),
                )
                .unwrap(),
            )),
            true,
        );
        assert!(!fresh(&as_is, &stamp).await);
        assert!(!fresh(&from_prepared, &stamp).await);
    }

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
            contiguous: true,
            gaps: Default::default(),
        };

        let (_, region_end, _, _) = resolved_region_geometry(resolved);

        assert_eq!(region_end, Position::new(2, 4));
    }
}
