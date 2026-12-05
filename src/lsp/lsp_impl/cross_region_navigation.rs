//! Map navigation results that land in ANOTHER injection region back onto
//! that region's host document.
//!
//! A downstream server that indexes every opened document — R's
//! languageserver does — answers a definition or references request from one
//! code chunk with locations in a sibling chunk's virtual document, of the
//! same host or another open one. The per-request transforms
//! (`transform_goto_response_to_host`) only know the requesting region's
//! offset, so they translate that region and keep any other virtual URI
//! verbatim; this pass resolves each such URI to its host document and live
//! region geometry and translates it there. Each fanned-out server maps its
//! own answer, so the preferred fan-in judges what the client would receive.
//!
//! A link is dropped — what happened to every such link before this pass
//! existed — when its target cannot be trusted:
//! - the URI names no open virtual document (closed, or never issued);
//! - the region no longer resolves (removed or invalidated by an edit, or
//!   its host is mid-reparse — this pass does not wait for the parse);
//! - the region lives in the requesting host and that host was edited after
//!   the request resolved its own region, so the answer may describe text
//!   the editor no longer holds;
//! - the answering connection did not last receive the region's live content
//!   before the request was enqueued (or an update to it is still in flight):
//!   a region keeps its identity across edits inside it, so an answer computed
//!   on other text would map onto the wrong line. Other connections holding
//!   the document do not matter: each answer is judged by its own producer;
//! - the translated range ends past the region's content or is reversed,
//!   as an answer against other content (or a malformed one) can — mapping
//!   it would land on unrelated host text.
//!
//! Hits in the requesting region itself are translated by the per-request
//! transforms with the request-time offset and are not end-checked here: that
//! path predates this pass and is unchanged by it.
//!
//! Navigation only reads locations, so the region's contiguity does not
//! matter here (a combined region's host gaps keep their line geometry); the
//! edit-carrying rename path keeps filtering other regions.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tower_lsp_server::ls_types::{Location, LocationLink, Position, Range, Uri};
use url::Url;

use super::Kakehashi;
use super::bridge_context::PositionRequestContext;
use super::region_offset::{resolve_regions_at, resolved_region_geometry};
use crate::document::DocumentStore;
use crate::language::LanguageCoordinator;
use crate::lsp::bridge::{
    BridgeCoordinator, NavigationAnswer, RegionOffset, SendReceipt, VirtualDocumentUri,
    translate_virtual_range_to_host,
};

const LOG_TARGET: &str = "kakehashi::bridge";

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

/// Whether `range` is well ordered and ends by `region_end`, so that it
/// lies inside the region (a translated range never starts before it).
fn ends_within(range: &Range, region_end: Position) -> bool {
    let (start, end) = (
        (range.start.line, range.start.character),
        (range.end.line, range.end.character),
    );
    start <= end && end <= (region_end.line, region_end.character)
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
    /// when one is dropped. `None` (no answer) stays `None`; the receipt says
    /// what the producing connection had been sent when it got the request.
    pub(super) async fn map<T: NavigationTarget>(
        &self,
        answer: NavigationAnswer<T>,
    ) -> Option<Vec<T>> {
        let items = answer.items?;
        let receipt = answer.receipt?;
        let foreign: HashSet<String> = items
            .iter()
            .map(NavigationTarget::target_uri)
            .filter(|uri| VirtualDocumentUri::is_virtual_uri(uri))
            .map(str::to_owned)
            .collect();
        if foreign.is_empty() {
            return Some(items);
        }
        let targets = self.resolve_targets(&foreign, &receipt).await;
        Some(
            items
                .into_iter()
                .filter_map(|mut item| {
                    if !foreign.contains(item.target_uri()) {
                        return Some(item);
                    }
                    let (uri, target) = targets.get_key_value(item.target_uri())?;
                    if item.retarget(target) {
                        return Some(item);
                    }
                    log::debug!(
                        target: LOG_TARGET,
                        "dropped a cross-region target in {uri:?}: it ends past its region, \
                         which ends at {:?} on the host",
                        target.region_end
                    );
                    None
                })
                .collect(),
        )
    }

    /// Resolve each foreign virtual URI once (a references answer may hold
    /// many hits in one region), batching the regions of one host so its
    /// injections are collected once. A URI absent from the result is
    /// dropped; see the module docs.
    async fn resolve_targets(
        &self,
        virtual_uris: &HashSet<String>,
        receipt: &SendReceipt,
    ) -> HashMap<String, HostTarget> {
        let mut open = self
            .bridge
            .resolve_virtual_uris(virtual_uris.iter().map(String::as_str))
            .await;
        let mut by_host: HashMap<Url, Vec<(&str, String)>> = HashMap::new();
        for virtual_uri in virtual_uris {
            match open.remove(virtual_uri.as_str()) {
                Some((host_url, region_id)) => by_host
                    .entry(host_url)
                    .or_default()
                    .push((virtual_uri, region_id)),
                None => log::debug!(
                    target: LOG_TARGET,
                    "dropped cross-region targets in {virtual_uri:?}: no open virtual document"
                ),
            }
        }
        let mut targets = HashMap::new();
        for (host_url, regions) in by_host {
            let Ok(host) = super::url_to_uri(&host_url) else {
                continue;
            };
            // The requesting host must still be at the revision the request
            // resolved its own region at; any region (this host's or
            // another's) must hold the content the downstream answered
            // against, below. Another host's target is not refused when only
            // the requesting host was edited: it is translated through its
            // own host's live geometry and content, so it is right for the
            // editor's current text either way. What the requesting host's
            // edit can stale — the origin range and hits in the requesting
            // region — the per-request transform translates with the
            // request-time offset, for every goto answer alike.
            let request = &self.request;
            let revision = (host_url == request.host)
                .then_some((request.incarnation, request.content_version));
            // The snapshot is not re-checked before returning. An edit
            // processed concurrently can outdate it, but it can as well land
            // after any re-check, before the editor reads the reply (LSP
            // responses carry no document version): a re-check only narrows
            // a window every response shares, by the synchronous mapping
            // work left after this host.
            let region_ids: Vec<&str> = regions.iter().map(|(_, id)| id.as_str()).collect();
            let resolved = resolve_regions_at(
                &self.documents,
                &self.language,
                &self.bridge,
                &host_url,
                &region_ids,
                revision,
            );
            for ((virtual_uri, _), resolved) in regions.iter().zip(resolved) {
                let Some(resolved) = resolved else {
                    log::debug!(
                        target: LOG_TARGET,
                        "dropped cross-region targets in {virtual_uri:?}: region does not resolve \
                         in {:?} (edited, reparsing, or the requesting host changed)",
                        host_url.as_str()
                    );
                    continue;
                };
                // A region keeps its identity across edits inside it, so the
                // live geometry only fits the answer when the answering
                // connection already held the live content when the request
                // was enqueued, and nothing was re-sent since: a pending sync
                // or a later edit means the answer describes other text.
                if !self.bridge.pool().downstream_holds(
                    virtual_uri,
                    &resolved.virtual_content,
                    receipt,
                ) {
                    log::debug!(
                        target: LOG_TARGET,
                        "dropped cross-region targets in {virtual_uri:?}: the downstream may \
                         have answered against other content"
                    );
                    continue;
                }
                let (offset, region_end, _, _) = resolved_region_geometry(resolved);
                targets.insert(
                    (*virtual_uri).to_owned(),
                    HostTarget {
                        host: host.clone(),
                        offset,
                        region_end,
                    },
                );
            }
        }
        targets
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

    #[test]
    fn a_reversed_range_starting_past_the_region_end_is_not_within() {
        let end = Position::new(3, 20);
        assert!(!ends_within(
            &Range::new(Position::new(5, 0), Position::new(3, 9)),
            end
        ));
    }
}
