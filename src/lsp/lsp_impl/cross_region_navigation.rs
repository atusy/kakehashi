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
//! - the range does not address the region's content (it is reversed, or an
//!   end lies past the content or past the end of its line), as a malformed
//!   answer can — mapping it would land on unrelated host text.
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
use super::region_offset::resolve_regions_at;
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
    /// UTF-16 width of each line of the region's virtual content.
    line_widths: Vec<u32>,
}

impl HostTarget {
    /// Translate `range` onto the host; `false` when it does not address the
    /// region's content.
    fn translate(&self, range: &mut Range) -> bool {
        let within = addresses_content(range, &self.line_widths);
        translate_virtual_range_to_host(range, &self.offset);
        within
    }
}

/// Whether the virtual `range` is well ordered and both its ends name a real
/// position of content whose lines are `line_widths` wide. Mapping anything
/// else would land on host text outside the region (past its last line, or
/// on a line's host text past the region's part of it).
///
/// Positions in a combined region's masked gaps (whitespace standing in for
/// host text between captures) pass: telling them apart needs the included
/// spans in the translation model every bridged position shares (#996). The
/// content check before this one means the server saw those positions as
/// blank, so only a malformed answer names one.
fn addresses_content(range: &Range, line_widths: &[u32]) -> bool {
    let exists = |position: Position| {
        usize::try_from(position.line)
            .ok()
            .and_then(|line| line_widths.get(line))
            .is_some_and(|&width| position.character <= width)
    };
    (range.start.line, range.start.character) <= (range.end.line, range.end.character)
        && exists(range.start)
        && exists(range.end)
}

/// Whether an answer item's `uri` names another region's virtual document.
/// The per-request transform has already rewritten the requesting region's
/// hits to the requesting host's URI, which is not one even when its file
/// name happens to look like a virtual document's.
fn points_into_another_region(uri: &str, requesting_host: &str) -> bool {
    uri != requesting_host && VirtualDocumentUri::is_virtual_uri(uri)
}

/// The UTF-16 width of each LSP line of `text` (split at LF, CRLF and lone
/// CR, as LSP positions are); a trailing terminator leaves an empty last line.
fn lsp_line_widths(text: &str) -> Vec<u32> {
    let mut widths = Vec::new();
    let mut width = 0u32;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => widths.push(std::mem::take(&mut width)),
            '\r' => {
                chars.next_if_eq(&'\n');
                widths.push(std::mem::take(&mut width));
            }
            _ => width = width.saturating_add(ch.len_utf16() as u32),
        }
    }
    widths.push(width);
    widths
}

/// A navigation answer item that may point into a virtual document.
pub(super) trait NavigationTarget {
    fn target_uri(&self) -> &str;
    /// Move onto `target`'s host; `false` when any range does not address
    /// the region's content.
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
        let requesting_host = self.request.host.as_str();
        let foreign: HashSet<String> = items
            .iter()
            .map(NavigationTarget::target_uri)
            .filter(|uri| points_into_another_region(uri, requesting_host))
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
                        "dropped a cross-region target in {uri:?}: its range does not \
                         address the region's content"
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
                let line_widths = lsp_line_widths(&resolved.virtual_content);
                let offset = RegionOffset::with_per_line_offsets(
                    resolved.region.line_range.start,
                    resolved.line_column_offsets,
                );
                targets.insert(
                    (*virtual_uri).to_owned(),
                    HostTarget {
                        host: host.clone(),
                        offset,
                        line_widths,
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

    fn range(start: (u32, u32), end: (u32, u32)) -> Range {
        Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1))
    }

    #[test]
    fn a_range_on_real_positions_addresses_the_content() {
        // "ab\ncdef"
        let widths = [2, 4];
        assert!(addresses_content(&range((0, 0), (1, 4)), &widths));
        assert!(addresses_content(&range((0, 2), (0, 2)), &widths));
    }

    #[test]
    fn a_range_ending_past_the_content_does_not_address_it() {
        let widths = [2, 4];
        assert!(!addresses_content(&range((1, 0), (1, 5)), &widths));
        assert!(!addresses_content(&range((2, 0), (2, 0)), &widths));
    }

    #[test]
    fn a_column_past_an_inner_line_does_not_address_the_content() {
        let widths = [2, 4];
        assert!(!addresses_content(&range((0, 3), (1, 0)), &widths));
        assert!(!addresses_content(&range((0, 0), (0, 500)), &widths));
    }

    #[test]
    fn a_reversed_range_does_not_address_the_content() {
        let widths = [2, 4];
        assert!(!addresses_content(&range((1, 2), (0, 1)), &widths));
    }

    #[test]
    fn the_requesting_host_is_not_another_region_whatever_its_name() {
        let host = "file:///project/kakehashi-virtual-uri-notes.md";
        assert!(!points_into_another_region(host, host));
        assert!(points_into_another_region(host, "file:///project/notes.md"));
        assert!(!points_into_another_region(
            "file:///project/lib.rs",
            "file:///project/notes.md"
        ));
    }

    #[test]
    fn line_widths_follow_lsp_line_breaks_in_utf16() {
        assert_eq!(lsp_line_widths("ab\ncdef"), vec![2, 4]);
        assert_eq!(lsp_line_widths("a\r\nb\rc\n"), vec![1, 1, 1, 0]);
        assert_eq!(lsp_line_widths("\u{1F600}x"), vec![3]);
        assert_eq!(lsp_line_widths(""), vec![0]);
    }
}
