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

use tower_lsp_server::ls_types::{Location, LocationLink, Position, Range, Uri};
use url::Url;

use super::Kakehashi;
use super::bridge_context::PositionRequestContext;
use super::region_offset::{resolve_region_at, resolved_region_geometry};
use crate::lsp::bridge::{RegionOffset, VirtualDocumentUri, translate_virtual_range_to_host};

/// The host revision a navigation request resolved its own region at.
pub(super) struct RequestRevision {
    pub(super) host: Url,
    pub(super) incarnation: u64,
    pub(super) content_version: u64,
}

impl RequestRevision {
    pub(super) fn of(ctx: &PositionRequestContext) -> Self {
        Self {
            host: ctx.document.uri.clone(),
            incarnation: ctx.incarnation,
            content_version: ctx.content_version,
        }
    }
}

/// Where a foreign virtual document's coordinates land on its host.
struct HostTarget {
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
    kakehashi: &'a Kakehashi,
    request: &'a RequestRevision,
    targets: HashMap<String, Option<HostTarget>>,
}

impl<'a> CrossRegionResolver<'a> {
    fn new(kakehashi: &'a Kakehashi, request: &'a RequestRevision) -> Self {
        Self {
            kakehashi,
            request,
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
        let kakehashi = self.kakehashi;
        let (host_url, region_id) = kakehashi.bridge.resolve_virtual_uri(virtual_uri).await?;
        // Only the requesting host has a revision the answer was computed
        // for; another open document's regions resolve at their live parse,
        // which the bridge keeps synchronized downstream.
        let revision = (host_url == self.request.host)
            .then_some((self.request.incarnation, self.request.content_version));
        let resolved = resolve_region_at(
            &kakehashi.documents,
            &kakehashi.language,
            &kakehashi.bridge,
            &host_url,
            &region_id,
            revision,
        )?;
        let (offset, region_end, _, _) = resolved_region_geometry(resolved);
        let host = super::url_to_uri(&host_url).ok()?;
        Some(HostTarget {
            host,
            offset,
            region_end,
        })
    }
}

impl Kakehashi {
    /// Translate goto-family links that target another injection region's
    /// virtual document; see the module docs for when a link is dropped.
    pub(super) async fn map_cross_region_links(
        &self,
        links: Vec<LocationLink>,
        request: &RequestRevision,
    ) -> Vec<LocationLink> {
        let mut resolver = CrossRegionResolver::new(self, request);
        let mut mapped = Vec::with_capacity(links.len());
        for mut link in links {
            if !VirtualDocumentUri::is_virtual_uri(link.target_uri.as_str()) {
                mapped.push(link);
                continue;
            }
            let Some(target) = resolver.target(link.target_uri.as_str()).await else {
                continue;
            };
            if target.translate(&mut link.target_range)
                && target.translate(&mut link.target_selection_range)
            {
                link.target_uri = target.host.clone();
                mapped.push(link);
            }
        }
        mapped
    }

    /// [`Self::map_cross_region_links`] for `Location`-shaped answers
    /// (references).
    pub(super) async fn map_cross_region_locations(
        &self,
        locations: Vec<Location>,
        request: &RequestRevision,
    ) -> Vec<Location> {
        let mut resolver = CrossRegionResolver::new(self, request);
        let mut mapped = Vec::with_capacity(locations.len());
        for mut location in locations {
            if !VirtualDocumentUri::is_virtual_uri(location.uri.as_str()) {
                mapped.push(location);
                continue;
            }
            let Some(target) = resolver.target(location.uri.as_str()).await else {
                continue;
            };
            if target.translate(&mut location.range) {
                location.uri = target.host.clone();
                mapped.push(location);
            }
        }
        mapped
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
