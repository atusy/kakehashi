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
//!   end lies on a line past the content), as a malformed answer can —
//!   mapping it would land on unrelated host text. A column past its line's
//!   end is clamped to the line's end, as LSP defines it, in the region's
//!   own coordinates.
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
use super::region_offset::{LiveRegion, resolve_regions_at};
use crate::document::DocumentStore;
use crate::language::LanguageCoordinator;
use crate::lsp::bridge::{
    BridgeCoordinator, NavigationAnswer, RegionOffset, SendReceipt, VirtualDocumentUri,
    translate_virtual_range_to_host, translate_virtual_ranges_to_host,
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
        let within = clamp_to_content(range, &self.line_widths);
        translate_virtual_range_to_host(range, &self.offset);
        within
    }
}

/// Clamp the virtual `range` onto content whose lines are `line_widths`
/// wide; `false` when it does not address that content. A column past its
/// line's end means the line's end (LSP `Position`), so it is clamped here,
/// in virtual space: left to the client, it would clamp to the end of the
/// HOST line, which may lie past the region's part of it. A line past the
/// content or a reversed range would land outside the region and is refused.
///
/// Positions in a combined region's masked gaps (whitespace standing in for
/// host text between captures) pass: telling them apart needs the included
/// spans in the translation model every bridged position shares (#996). The
/// content check before this one means the server saw those positions as
/// blank, so only a malformed answer names one.
fn clamp_to_content(range: &mut Range, line_widths: &[u32]) -> bool {
    let clamp = |position: &mut Position| {
        let Some(&width) = usize::try_from(position.line)
            .ok()
            .and_then(|line| line_widths.get(line))
        else {
            return false;
        };
        position.character = position.character.min(width);
        true
    };
    clamp(&mut range.start)
        && clamp(&mut range.end)
        && (range.start.line, range.start.character) <= (range.end.line, range.end.character)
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
        let (range, selection) = (&mut self.target_range, &mut self.target_selection_range);
        let within = clamp_to_content(range, &target.line_widths)
            && clamp_to_content(selection, &target.line_widths);
        translate_virtual_ranges_to_host(range, selection, &target.offset);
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
                        "dropped a cross-region target in {uri:?}: its range is reversed \
                         or runs past the region's last line"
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
                let Some(LiveRegion { resolved, .. }) = resolved else {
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
                let offset = RegionOffset::of(&resolved);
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

    /// The range after clamping, or `None` when it is refused.
    fn clamped(start: (u32, u32), end: (u32, u32), widths: &[u32]) -> Option<Range> {
        let mut range = range(start, end);
        clamp_to_content(&mut range, widths).then_some(range)
    }

    #[test]
    fn a_range_on_real_positions_is_kept_as_is() {
        // "ab\ncdef"
        let widths = [2, 4];
        assert_eq!(
            clamped((0, 0), (1, 4), &widths),
            Some(range((0, 0), (1, 4)))
        );
        assert_eq!(
            clamped((0, 2), (0, 2), &widths),
            Some(range((0, 2), (0, 2)))
        );
    }

    #[test]
    fn a_column_past_its_line_is_clamped_to_the_line_end() {
        let widths = [2, 4];
        assert_eq!(
            clamped((0, 0), (0, 500), &widths),
            Some(range((0, 0), (0, 2)))
        );
        assert_eq!(
            clamped((0, 3), (1, 9), &widths),
            Some(range((0, 2), (1, 4)))
        );
    }

    #[test]
    fn a_line_past_the_content_is_refused() {
        let widths = [2, 4];
        assert_eq!(clamped((1, 0), (2, 0), &widths), None);
        assert_eq!(clamped((2, 0), (2, 0), &widths), None);
    }

    #[test]
    fn a_reversed_range_is_refused() {
        let widths = [2, 4];
        assert_eq!(clamped((1, 2), (0, 1), &widths), None);
        // Reversed only once clamped: (0, 5) means (0, 2), past (0, 1).
        assert_eq!(clamped((0, 5), (0, 1), &widths), None);
    }

    /// A region starting on host line 10 with its lines indented by 2 and 4
    /// columns, holding "ab\ncdef".
    fn host_target() -> HostTarget {
        HostTarget {
            host: "file:///project/doc.md".parse().unwrap(),
            offset: RegionOffset::with_per_line_offsets(10, vec![2, 4]),
            line_widths: vec![2, 4],
        }
    }

    #[test]
    fn the_selection_of_a_link_stays_in_its_range_beside_text_left_out() {
        let (_, region) = crate::language::injection::marked_region::marked_region("«ab‹$(T)›cd»");
        let target = HostTarget {
            offset: RegionOffset::of(&region),
            line_widths: vec![4],
            ..host_target()
        };
        let mut item = link(range((0, 0), (0, 2)), range((0, 2), (0, 2)));
        assert!(item.retarget(&target));
        assert_eq!(item.target_range, range((0, 0), (0, 2)));
        assert_eq!(item.target_selection_range, range((0, 2), (0, 2)));
    }

    fn link(target_range: Range, target_selection_range: Range) -> LocationLink {
        LocationLink {
            origin_selection_range: None,
            target_uri: "file:///project/kakehashi-virtual-uri-01J.lua"
                .parse()
                .unwrap(),
            target_range,
            target_selection_range,
        }
    }

    #[test]
    fn a_link_translates_its_two_ranges_independently() {
        let mut item = link(range((0, 0), (1, 4)), range((1, 1), (1, 3)));
        assert!(item.retarget(&host_target()));
        assert_eq!(item.target_uri.as_str(), "file:///project/doc.md");
        assert_eq!(item.target_range, range((10, 2), (11, 8)));
        assert_eq!(item.target_selection_range, range((11, 5), (11, 7)));
    }

    #[test]
    fn a_link_whose_selection_range_leaves_the_content_is_refused() {
        let mut item = link(range((0, 0), (1, 4)), range((2, 0), (2, 1)));
        assert!(!item.retarget(&host_target()));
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
