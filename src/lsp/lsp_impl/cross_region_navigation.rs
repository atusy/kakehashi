//! Map navigation results that land in ANOTHER injection region back onto
//! that region's host document.
//!
//! A downstream server that indexes every opened document — R's
//! languageserver does — answers a definition or references request from one
//! code chunk with locations in a sibling chunk's virtual document. The
//! per-request transforms (`transform_goto_response_to_host`) only know the
//! requesting region's offset, so they translate that region and keep any
//! other virtual URI verbatim; this post-pass resolves each such URI to its
//! host document and live region geometry and translates it there.
//!
//! A link is dropped — the pre-existing behavior, never worse than before —
//! when its target cannot be trusted:
//! - the URI names no open virtual document (closed, or never issued);
//! - the region no longer resolves (removed or invalidated by an edit);
//! - the region lives in the requesting host and that host was edited after
//!   the request resolved its own region, so the answer may describe text
//!   the editor no longer holds;
//! - the translated range ends past the region's content, which only a
//!   downstream still holding older, longer content can produce — mapping it
//!   would land on unrelated host text.
//!
//! Navigation only reads locations, so the region's contiguity does not
//! matter here (a combined region's host gaps keep their line geometry); the
//! edit-carrying rename path keeps filtering other regions.

use std::collections::HashMap;
use std::sync::Arc;

use tower_lsp_server::ls_types::{Location, LocationLink, Position, Range, Uri};
use url::Url;

use super::Kakehashi;
use super::bridge_context::PositionRequestContext;
use super::region_offset::{resolve_region_at, resolved_region_geometry};
use crate::document::DocumentStore;
use crate::language::LanguageCoordinator;
use crate::lsp::bridge::{
    BridgeCoordinator, RegionOffset, VirtualDocumentUri, translate_virtual_range_to_host,
};

/// The host revision a navigation request resolved its own region at.
struct RequestRevision {
    host: Url,
    incarnation: u64,
    content_version: u64,
}

/// Owned handles for mapping one navigation request's answers, so a
/// fanned-out server task can map its own answer.
#[derive(Clone)]
pub(super) struct CrossRegionMapper {
    documents: Arc<DocumentStore>,
    language: Arc<LanguageCoordinator>,
    bridge: Arc<BridgeCoordinator>,
    request: Arc<RequestRevision>,
}

impl Kakehashi {
    /// A mapper for answers to the request `ctx` describes.
    pub(super) fn cross_region_mapper(&self, ctx: &PositionRequestContext) -> CrossRegionMapper {
        CrossRegionMapper {
            documents: Arc::clone(&self.documents),
            language: Arc::clone(&self.language),
            bridge: Arc::clone(&self.bridge),
            request: Arc::new(RequestRevision {
                host: ctx.document.uri.clone(),
                incarnation: ctx.incarnation,
                content_version: ctx.content_version,
            }),
        }
    }
}

/// Where a foreign virtual document's coordinates land on its host.
pub(super) struct HostTarget {
    host: Uri,
    offset: RegionOffset,
    region_end: Position,
}

impl HostTarget {
    /// Translate `range` onto the host; `false` when it ends past the region.
    fn translate(&self, range: &mut Range) -> bool {
        translate_virtual_range_to_host(range, &self.offset);
        ends_within(range, self.region_end)
    }
}

fn ends_within(range: &Range, region_end: Position) -> bool {
    (range.end.line, range.end.character) <= (region_end.line, region_end.character)
}

/// Resolves foreign virtual URIs once per URI: a references answer may hold
/// many hits in one region, and each resolution walks the host's injections.
struct CrossRegionResolver<'a> {
    mapper: &'a CrossRegionMapper,
    sent_by: u64,
    targets: HashMap<String, Option<HostTarget>>,
}

impl<'a> CrossRegionResolver<'a> {
    fn new(mapper: &'a CrossRegionMapper, sent_by: u64) -> Self {
        Self {
            mapper,
            sent_by,
            targets: HashMap::new(),
        }
    }

    async fn target(&mut self, virtual_uri: &str) -> Option<&HostTarget> {
        if !self.targets.contains_key(virtual_uri) {
            let target = self.resolve(virtual_uri).await;
            self.targets.insert(virtual_uri.to_string(), target);
        }
        self.targets.get(virtual_uri).and_then(Option::as_ref)
    }

    async fn resolve(&self, virtual_uri: &str) -> Option<HostTarget> {
        let mapper = self.mapper;
        let request = &mapper.request;
        let (host_url, region_id) = mapper.bridge.resolve_virtual_uri(virtual_uri).await?;
        // The requesting host must still be at the revision the request
        // resolved its own region at; any region (this host's or another's)
        // must hold the content the downstream answered against, below.
        let revision =
            (host_url == request.host).then_some((request.incarnation, request.content_version));
        let resolved = resolve_region_at(
            &mapper.documents,
            &mapper.language,
            &mapper.bridge,
            &host_url,
            &region_id,
            revision,
        )?;
        // A region keeps its identity across edits inside it, so the live
        // geometry only fits the answer when the downstream already held the
        // live content when the request was sent, and nothing was re-sent
        // since: a pending sync or a later edit means the answer describes
        // other text.
        if !mapper.bridge.pool().downstream_holds(
            virtual_uri,
            &resolved.virtual_content,
            self.sent_by,
        ) {
            return None;
        }
        let (offset, region_end, _, _) = resolved_region_geometry(resolved);
        let host = super::url_to_uri(&host_url).ok()?;
        Some(HostTarget {
            host,
            offset,
            region_end,
        })
    }
}

/// A navigation answer item that may point into a virtual document.
pub(super) trait NavigationTarget {
    fn target_uri(&self) -> &str;
    /// Move onto `target`'s host; `false` when any range escapes the region.
    fn retarget(&mut self, target: &HostTarget) -> bool;
}

impl NavigationTarget for LocationLink {
    fn target_uri(&self) -> &str {
        self.target_uri.as_str()
    }

    fn retarget(&mut self, target: &HostTarget) -> bool {
        let within = target.translate(&mut self.target_range)
            && target.translate(&mut self.target_selection_range);
        self.target_uri = target.host.clone();
        within
    }
}

impl NavigationTarget for Location {
    fn target_uri(&self) -> &str {
        self.uri.as_str()
    }

    fn retarget(&mut self, target: &HostTarget) -> bool {
        let within = target.translate(&mut self.range);
        self.uri = target.host.clone();
        within
    }
}

impl CrossRegionMapper {
    /// Translate goto-family links and reference locations that target
    /// another injection region's virtual document; see the module docs for
    /// when one is dropped. `None` (no answer) stays `None`. `sent_by` is the
    /// bridge's sync sequence read before the request was sent.
    pub(super) async fn map<T: NavigationTarget>(
        &self,
        items: Option<Vec<T>>,
        sent_by: u64,
    ) -> Option<Vec<T>> {
        let items = items?;
        let mut resolver = CrossRegionResolver::new(self, sent_by);
        let mut mapped = Vec::with_capacity(items.len());
        for mut item in items {
            if !VirtualDocumentUri::is_virtual_uri(item.target_uri()) {
                mapped.push(item);
                continue;
            }
            let uri = item.target_uri().to_string();
            if let Some(target) = resolver.target(&uri).await
                && item.retarget(target)
            {
                mapped.push(item);
            }
        }
        Some(mapped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_ending_at_the_region_end_is_within() {
        let end = Position::new(3, 20);
        let range = Range::new(Position::new(3, 9), Position::new(3, 20));
        assert!(ends_within(&range, end));
    }

    #[test]
    fn a_range_ending_past_the_region_end_is_not_within() {
        let end = Position::new(3, 20);
        assert!(!ends_within(
            &Range::new(Position::new(3, 9), Position::new(3, 21)),
            end
        ));
        assert!(!ends_within(
            &Range::new(Position::new(4, 0), Position::new(4, 1)),
            end
        ));
    }
}
