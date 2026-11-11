//! Shared preamble for bridge endpoint implementations.
//!
//! All bridge endpoints (definition, type_definition, implementation, declaration,
//! references, hover, completion, color_presentation, etc.) follow the same pattern
//! of resolving injection context before sending requests. This module extracts
//! that shared preamble into a reusable method: `resolve_bridge_contexts`.

use crate::text::terminal::escape_terminal_controls;
use tower_lsp_server::ls_types::{Position, Range, Uri, WorkspaceEdit};
use url::Url;

use crate::config::WorkspaceSettings;
use crate::config::settings::{
    AggregationStrategy, BridgeLanguageConfig, LayerSource, ResolvedAggregationConfig,
    ResolvedLayerConfig,
};
use crate::language::injection::ResolvedInjection;
use crate::lsp::bridge::{ResolvedServerConfig, UpstreamId, workspace_edit_has_effect};
use crate::lsp::request_id::{CancelReceiver, CancelSubscriptionGuard, current_upstream_id};
use crate::text::PositionMapper;

use super::{Kakehashi, uri_to_url};

/// Whether the capability prefilter (capability-prefilter-fanout) may drop a
/// server known to lack `method` before fan-out.
///
/// The prefilter relies on `has_capability(method) == false` being observably
/// equivalent to the handler returning an empty result. That holds for every
/// routed method EXCEPT the ones whose handler falls back to a *different*
/// capability when the requested one is absent — dropping a server by the
/// requested capability alone would then discard a server that would have
/// answered via the fallback:
/// - `textDocument/prepareRename` → `send_prepare_rename_request` returns
///   `DefaultBehavior` (rename stays enabled) when the server advertises
///   `textDocument/rename` but not `prepareRename`.
/// - `textDocument/formatting` / `textDocument/rangeFormatting` → the
///   Concatenated pipeline (`pipeline_step_request_kind` in the
///   [`formatting`](crate::lsp::lsp_impl::text_document::formatting) module) uses
///   a server that supports EITHER full OR range formatting, sending whichever
///   it advertises; filtering by one alone would drop a server capable of the
///   other.
///
/// For exempt methods the per-handler capability gate still runs and handles
/// the fallback correctly.
fn capability_prefilter_applies(method: &str) -> bool {
    !matches!(
        method,
        "textDocument/prepareRename" | "textDocument/formatting" | "textDocument/rangeFormatting"
    )
}

/// Whether a bridge response can carry edits, apply edits, or initiate an
/// editor mutation. These methods require one contiguous host span even when
/// the response itself (for example linked-editing ranges) is only a precursor
/// to the client's edit.
///
/// Non-contiguous `injection.combined` documents mask bytes inside their outer
/// range, including inter-capture gaps, stripped line prefixes, and excluded
/// child ranges. Until edit translation carries the exact allowed spans,
/// forwarding these methods could apply virtual whitespace over real host text.
fn method_requires_contiguous_injection(method: &str) -> bool {
    matches!(
        method,
        "textDocument/codeAction"
            | "textDocument/colorPresentation"
            | "textDocument/completion"
            | "textDocument/formatting"
            | "textDocument/inlayHint"
            | "textDocument/linkedEditingRange"
            | "textDocument/onTypeFormatting"
            | "textDocument/prepareRename"
            | "textDocument/rangeFormatting"
            | "textDocument/rename"
    )
}

/// Whether `method` is closed to a region: one that is not contiguous
/// cannot take the edits the method answers with. A contiguous prepared one
/// can, every such method's edits mapping back through the prepared map
/// (`translate_virtual_text_edits_to_host` and
/// `translate_virtual_text_edit_to_host` for edits keeping their extents,
/// `translate_virtual_formatting_edits_to_host` for a formatter's answer,
/// `translate_virtual_replayed_edits_to_host` for a workspace edit), or its
/// ranges standing for their text reading alike in the host
/// (`translate_editable_virtual_range_to_host`: prepareRename's and
/// linkedEditingRange's).
pub(crate) fn method_closed_to(resolved: &ResolvedInjection, method: &str) -> bool {
    method_requires_contiguous_injection(method) && !resolved.contiguous
}

/// [`prepare_request_context`] for a `method` request: `Err` when the
/// document could not be prepared, `Ok(None)` when `method` is closed to its
/// region.
pub(crate) async fn prepare_request_context_for(
    bridge: &crate::lsp::bridge::BridgeCoordinator,
    host_language: &str,
    ctx: DocumentRequestContext,
    method: &str,
) -> Result<Option<DocumentRequestContext>, crate::lsp::bridge::PrepareMiss> {
    let ctx = prepare_request_context(bridge, host_language, ctx).await?;
    Ok((!method_closed_to(&ctx.resolved, method)).then_some(ctx))
}

/// Start the prepare attempts of every region `regions` names (of a host in
/// `host_language`), without waiting: a request that then waits for each
/// region's context in turn waits about the slowest attempt, not one after
/// another, its waits sharing the attempts already running.
pub(crate) fn start_prepare_attempts<'a>(
    bridge: &crate::lsp::bridge::BridgeCoordinator,
    host_language: &str,
    regions: impl IntoIterator<Item = (&'a Url, &'a crate::language::injection::ResolvedInjection)>,
) {
    for (host_uri, resolved) in regions {
        let Some(target) = bridge.prepare_target(host_language, &resolved.injection_language)
        else {
            continue;
        };
        let _ = bridge.prepared_document_now_for_request(
            &target,
            crate::lsp::bridge::PrepareInput {
                host_uri,
                host_language,
                injection_language: &resolved.injection_language,
                region_id: &resolved.region.region_id,
                virtual_text: &resolved.virtual_content,
                gaps: &resolved.gaps,
            },
        );
    }
}

/// Present `ctx`'s virtual document as downstream servers see it, waiting for
/// the prepare peer when the (host, injection) pair has one: the context's
/// virtual content becomes the prepared text and its fan-out translates
/// through the prepared map. A miss when the document could not be prepared:
/// the region is then not bridged at all, never bridged unprepared.
pub(crate) async fn prepare_request_context(
    bridge: &crate::lsp::bridge::BridgeCoordinator,
    host_language: &str,
    mut ctx: DocumentRequestContext,
) -> Result<DocumentRequestContext, crate::lsp::bridge::PrepareMiss> {
    let Some(target) = bridge.prepare_target(host_language, &ctx.resolved.injection_language)
    else {
        return Ok(ctx);
    };
    let input = crate::lsp::bridge::PrepareInput {
        host_uri: &ctx.uri,
        host_language,
        injection_language: &ctx.resolved.injection_language,
        region_id: &ctx.resolved.region.region_id,
        virtual_text: &ctx.resolved.virtual_content,
        gaps: &ctx.resolved.gaps,
    };
    match bridge.prepared_document(&target, input).await? {
        crate::lsp::bridge::PrepareAnswer::AsIs => {}
        crate::lsp::bridge::PrepareAnswer::Prepared(prepared) => {
            ctx.resolved.virtual_content = prepared.text.clone();
            ctx.prepared = Some(std::sync::Arc::clone(&prepared.map));
        }
        // Not given out as an answer: `prepared_document` reports it as a
        // miss.
        crate::lsp::bridge::PrepareAnswer::Unusable => {
            return Err(crate::lsp::bridge::PrepareMiss::Failed);
        }
    }
    Ok(ctx)
}

/// [`prepare_request_context`] without waiting, for paths that cannot: a
/// document whose answer is not in yet is skipped like a failed one (its
/// host is synced again when the answer arrives).
pub(crate) fn prepare_request_context_now(
    bridge: &crate::lsp::bridge::BridgeCoordinator,
    host_language: &str,
    mut ctx: DocumentRequestContext,
) -> Result<DocumentRequestContext, PrepareSkip> {
    let Some(target) = bridge.prepare_target(host_language, &ctx.resolved.injection_language)
    else {
        return Ok(ctx);
    };
    let input = crate::lsp::bridge::PrepareInput {
        host_uri: &ctx.uri,
        host_language,
        injection_language: &ctx.resolved.injection_language,
        region_id: &ctx.resolved.region.region_id,
        virtual_text: &ctx.resolved.virtual_content,
        gaps: &ctx.resolved.gaps,
    };
    match bridge.prepared_document_now_for_request(&target, input) {
        crate::lsp::bridge::PrepareLookup::Answered(crate::lsp::bridge::PrepareAnswer::AsIs) => {}
        crate::lsp::bridge::PrepareLookup::Answered(
            crate::lsp::bridge::PrepareAnswer::Prepared(prepared),
        ) => {
            ctx.resolved.virtual_content = prepared.text.clone();
            ctx.prepared = Some(std::sync::Arc::clone(&prepared.map));
        }
        crate::lsp::bridge::PrepareLookup::Answered(
            crate::lsp::bridge::PrepareAnswer::Unusable,
        ) => return Err(PrepareSkip::Failed),
        crate::lsp::bridge::PrepareLookup::Pending => return Err(PrepareSkip::Pending),
    }
    Ok(ctx)
}

/// Why [`prepare_request_context_now`] gave no context to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrepareSkip {
    /// The peer could not prepare the region.
    Failed,
    /// No answer yet. A collection runs again once it arrives, and covers
    /// the region.
    Pending,
}

/// The region-boundary rule a method's position resolves under.
///
/// Caret-shaped methods — whose request position is the insert-mode caret,
/// sitting *after* the last typed character — resolve with
/// [`RegionBoundary::CaretEndFallback`]: for an injection region ending
/// mid-line that caret is exactly the region's end byte, outside the default
/// half-open containment, and strict resolution would route the request away
/// from the injection the user is typing in (a `vim` `!cmd`, an embedded
/// string). Point-shaped methods (hover, definition, documentHighlight, …)
/// keep strict [`RegionBoundary::HalfOpen`] containment per
/// node-reference-protocol § Half-Open Intervals.
///
/// This returns the boundary itself (rather than a boolean the caller
/// branches on) so the unit test pins the exact value the preamble passes to
/// resolution — there is no untested branch between the tested function and
/// the resolve call.
///
/// [`RegionBoundary::CaretEndFallback`]: crate::language::injection::RegionBoundary::CaretEndFallback
/// [`RegionBoundary::HalfOpen`]: crate::language::injection::RegionBoundary::HalfOpen
fn region_boundary_for_method(method: &str) -> crate::language::injection::RegionBoundary {
    use crate::language::injection::RegionBoundary;
    match method {
        "textDocument/completion"
        | "textDocument/signatureHelp"
        | "textDocument/linkedEditingRange"
        | "textDocument/onTypeFormatting" => RegionBoundary::CaretEndFallback,
        _ => RegionBoundary::HalfOpen,
    }
}

/// Apply the LSP position defense to one client-supplied position: a
/// `character` past its line's end defaults back to the line length (LSP
/// 3.18), re-derived through the byte mapping so the caller sees the defended
/// location; a `line` past the document's end has no such spec default and
/// yields `None` (an invalid position, not a defended one).
fn normalize_client_position(mapper: &PositionMapper, position: Position) -> Option<Position> {
    let byte = mapper.position_to_byte_clamped(position);
    let normalized = mapper.byte_to_position(byte)?;
    (normalized.line == position.line).then_some(normalized)
}

/// The range-endpoint defense: unlike a caret ([`normalize_client_position`]),
/// range endpoints are BOUNDS — a line past the document's end clamps to the
/// document end rather than rejecting, because the whole-document idiom
/// `(0,0)..(u32::MAX, u32::MAX)` (codeActionsOnSave and friends) is a valid
/// request whose intent is "everything". Over-long characters still clamp
/// within their own lines. The end is floored at the start so a degenerate
/// all-overlong input stays well-formed.
fn normalize_range_endpoints(mapper: &PositionMapper, range: Range) -> Option<Range> {
    let start = mapper.byte_to_position(mapper.position_to_byte_clamped(range.start))?;
    let end = mapper.byte_to_position(mapper.position_to_byte_clamped(range.end))?;
    Some(Range {
        start,
        end: end.max(start),
    })
}

/// RAII sweep of the upstream-request registry for one request id: on drop,
/// removes every entry a dropped/aborted layer future did not get to
/// unregister itself. Idempotent with the arms' own refcounted unregisters.
/// Hold it across a layer race (or a standalone dispatch with no outer
/// sweep) so the sweep runs on every exit — normal completion, `?`,
/// cancellation, and even the whole request future being dropped.
pub(crate) struct UpstreamRegistrySweepGuard {
    pool: std::sync::Arc<crate::lsp::bridge::LanguageServerPool>,
    id: Option<UpstreamId>,
}

impl UpstreamRegistrySweepGuard {
    pub(crate) fn new(
        pool: std::sync::Arc<crate::lsp::bridge::LanguageServerPool>,
        id: Option<UpstreamId>,
    ) -> Self {
        Self { pool, id }
    }
}

impl Drop for UpstreamRegistrySweepGuard {
    fn drop(&mut self) {
        self.pool.unregister_all_for_upstream_id(self.id.as_ref());
    }
}

/// A layer's answer, with the prepared map its edits were mapped through,
/// if any, and the host revision its request read: what the final answer is
/// checked against once, as it is chosen (see [`Self::verdict`]).
#[derive(Clone)]
pub(crate) struct Sourced<T> {
    pub(crate) value: T,
    prepared: Option<PreparedSource>,
}

/// The request map a prepared answer was transformed through, and the
/// host's lifetime and content version read before the request's text was:
/// never newer than the text the answer was made on (`None`: no host
/// document to read them from).
#[derive(Clone)]
struct PreparedSource {
    map: std::sync::Arc<crate::lsp::bridge::PreparedMap>,
    revision: Option<crate::lsp::bridge::HostRevision>,
}

impl<T> Sourced<T> {
    /// An answer read through no prepared map (the host layer's, or an
    /// unprepared region's).
    pub(crate) fn unprepared(value: T) -> Self {
        Self {
            value,
            prepared: None,
        }
    }

    /// An answer mapped through `map`, its request having read the host at
    /// `content_version` of `incarnation`.
    #[cfg(test)]
    pub(crate) fn prepared_for_test(
        value: T,
        map: &std::sync::Arc<crate::lsp::bridge::PreparedMap>,
        incarnation: u64,
        content_version: u64,
    ) -> Self {
        Self {
            value,
            prepared: Some(PreparedSource {
                map: std::sync::Arc::clone(map),
                revision: Some(crate::lsp::bridge::HostRevision {
                    incarnation,
                    content_version,
                }),
            }),
        }
    }

    /// The virt layer's answer for `ctx`'s region: through its map, when
    /// the region is prepared, with the host's `revision` read before the
    /// request's text (see [`Kakehashi::prepared_request_revision`]).
    pub(crate) fn from_region(
        ctx: &DocumentRequestContext,
        value: T,
        revision: Option<crate::lsp::bridge::HostRevision>,
    ) -> Self {
        Self {
            value,
            prepared: ctx.prepared.as_ref().map(|map| PreparedSource {
                map: std::sync::Arc::clone(map),
                revision,
            }),
        }
    }

    /// The value apart from where it came from: for an answer combined with
    /// others, the source checked for its part alone.
    pub(crate) fn into_parts(self) -> (T, Sourced<()>) {
        (
            self.value,
            Sourced {
                value: (),
                prepared: self.prepared,
            },
        )
    }

    /// Whether the answer was mapped through a prepared map.
    pub(crate) fn is_prepared(&self) -> bool {
        self.prepared.is_some()
    }

    /// How the answer is judged against the host as it is `now` (its
    /// lifetime and content version; `None` once closed).
    ///
    /// Its edits were mapped through the request's own map, for the
    /// request's own text, into host coordinates of that text. So they
    /// still land where they were mapped exactly while the host is the
    /// revision the request read: an edit anywhere, above the region too,
    /// moves those coordinates, and a host closed or reopened is another
    /// document. Nothing else is read. What the lifecycle pass does with
    /// the region meanwhile — the edit the request read not synced yet, the
    /// region asked again under a new epoch, answered in other coordinates
    /// or sent as is, minted anew by a reparse — changes neither the host
    /// text nor the text the answer was made on.
    ///
    /// The one thing that withdraws an answer on an unmoved host is its
    /// map revoked (its peer failed that input since: see
    /// `PreparedMap::revoked`), which reads no more coordinates.
    ///
    /// The revision read before the request's text is never newer than the
    /// text answered: equal to the host's now, it is that text's. A request
    /// whose text was resolved after an edit it did not read is dropped as
    /// moved, though its text is the host's.
    ///
    /// Neither verdict comes back: an answer is judged at once, where it is
    /// chosen, and never waited on.
    pub(crate) fn verdict(&self, now: Option<crate::lsp::bridge::HostRevision>) -> Verdict {
        let Some(source) = &self.prepared else {
            return Verdict::Current;
        };
        match source.revision {
            Some(read) if now == Some(read) => {
                if source.map.revoked() {
                    Verdict::Stale
                } else {
                    Verdict::Current
                }
            }
            Some(_) => Verdict::Moved,
            // Read from no host document: no text it could still be.
            None => Verdict::Stale,
        }
    }

    /// Whether the edits mapped into the answer still land where they were
    /// mapped (see [`Self::verdict`]): always so without a map, and `now`
    /// is read only with one.
    pub(crate) fn still_current(
        &self,
        now: impl FnOnce() -> Option<crate::lsp::bridge::HostRevision>,
    ) -> bool {
        !self.is_prepared() || self.verdict(now()).keeps()
    }
}

/// How an answer mapped through prepared regions was judged as the final
/// answer was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The host is still the revision the request read, every map it was
    /// mapped through unrevoked.
    Current,
    /// The host was edited, closed or reopened since the request read it.
    Moved,
    /// The host unmoved, a map it was mapped through was revoked: its peer
    /// failed the text it prepared.
    Stale,
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Current => "the host text is current",
            Self::Moved => {
                "the host text moved under a prepared virtual document it was mapped through"
            }
            Self::Stale => {
                "a prepared virtual document it was mapped through is no longer the request's"
            }
        })
    }
}

impl Verdict {
    /// Whether the answer judged so is kept: only one still current.
    pub(crate) fn keeps(self) -> bool {
        self == Self::Current
    }
}

/// The verdict of an answer mapped through `sources` (see
/// [`Sourced::verdict`]), the host's revision read by `now`, and only for
/// an answer mapped through a prepared region: `Current` without one. Every
/// region must be current: moved, they all are; else one stale makes the
/// answer stale.
pub(crate) fn sources_verdict<'a, T: 'a>(
    now: impl FnOnce() -> Option<crate::lsp::bridge::HostRevision>,
    sources: impl Iterator<Item = &'a Sourced<T>>,
) -> Verdict {
    let mut sources = sources.filter(|source| source.is_prepared()).peekable();
    if sources.peek().is_none() {
        return Verdict::Current;
    }
    let now = now();
    let mut verdict = Verdict::Current;
    for source in sources {
        match source.verdict(now) {
            Verdict::Current => {}
            Verdict::Moved => return Verdict::Moved,
            Verdict::Stale => verdict = Verdict::Stale,
        }
    }
    verdict
}

/// One request's read of the host, and what its layers' race did with the
/// prepared answers it met: the rule by which an answer no longer current
/// gives way, the same for every method.
///
/// - The host's revision is read once as the request begins, before any
///   layer reads its text ([`Self::revision`], for the virt layer's answers:
///   see [`Sourced::from_region`]).
/// - As the race decides, a prepared answer no longer current is no answer
///   of its layer ([`Self::answers`], [`Self::keeps`]): the race goes on to
///   the next layer's, and the verdict that passed it over is kept.
/// - Another layer's answer chosen after one was passed over stands in for
///   it only while the host is still the revision read
///   ([`Self::unchanged`]): read for the text the host moved from, its
///   edits are as misplaced as the ones passed over.
/// - With nothing to stand in, the request is answered `ContentModified`
///   ([`Self::conclude`]), not `null`: the answer was lost to a change, and
///   can be asked again.
///
/// Nothing is read for a request that meets no prepared answer, beyond the
/// first read of the revision, which only a pool that prepares makes.
pub(crate) struct PreparedRace<N> {
    now: N,
    revision: Option<crate::lsp::bridge::HostRevision>,
    passed_over: std::sync::atomic::AtomicU8,
}

/// [`PreparedRace::passed_over`], stored: nothing, moved, stale.
const PASSED_NOTHING: u8 = 0;
const PASSED_MOVED: u8 = 1;
const PASSED_STALE: u8 = 2;

impl<N: Fn() -> Option<crate::lsp::bridge::HostRevision>> PreparedRace<N> {
    /// A race over a host whose revision `now` reads: read here, before any
    /// layer reads the host's text.
    pub(crate) fn new(now: N) -> Self {
        let revision = now();
        Self {
            now,
            revision,
            passed_over: std::sync::atomic::AtomicU8::new(PASSED_NOTHING),
        }
    }

    /// The host's revision as the request began.
    pub(crate) fn revision(&self) -> Option<crate::lsp::bridge::HostRevision> {
        self.revision
    }

    /// Whether the host is still the revision the request began on:
    /// neither edited nor closed and reopened.
    pub(crate) fn unchanged(&self) -> bool {
        self.revision.is_some() && (self.now)() == self.revision
    }

    /// Whether a layer's answer is one the race may choose: it has a result
    /// (`has_result`) and, mapped through a prepared map, is still current.
    pub(crate) fn answers<T>(
        &self,
        sourced: &Sourced<T>,
        has_result: impl FnOnce(&T) -> bool,
    ) -> bool {
        has_result(&sourced.value) && self.keeps(std::iter::once(sourced))
    }

    /// Whether an answer mapped through `sources` is still current (see
    /// [`sources_verdict`]). One that is not is passed over: noted, the
    /// first time, with its verdict.
    pub(crate) fn keeps<'a, T: 'a>(&self, sources: impl Iterator<Item = &'a Sourced<T>>) -> bool {
        let verdict = sources_verdict(&self.now, sources);
        if verdict.keeps() {
            return true;
        }
        let passed = match verdict {
            Verdict::Moved => PASSED_MOVED,
            _ => PASSED_STALE,
        };
        let _ = self.passed_over.compare_exchange(
            PASSED_NOTHING,
            passed,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        );
        false
    }

    /// The verdict of the first prepared answer the race passed over, if
    /// it passed one over.
    pub(crate) fn passed_over(&self) -> Option<Verdict> {
        match self.passed_over.load(std::sync::atomic::Ordering::Relaxed) {
            PASSED_NOTHING => None,
            PASSED_MOVED => Some(Verdict::Moved),
            _ => Some(Verdict::Stale),
        }
    }

    /// What stops an answer that came through no prepared map from being
    /// the request's: nothing, unless it stands in for a prepared answer
    /// passed over and the host is no longer the revision read.
    pub(crate) fn stand_in_dropped(&self) -> Option<Verdict> {
        (self.passed_over().is_some() && !self.unchanged()).then_some(Verdict::Moved)
    }

    /// The request's answer, from the race's `result`: its value, or
    /// `ContentModified` saying why it was dropped (logged at `level` as
    /// `{method}`'s result dropped).
    ///
    /// - A prepared answer chosen is judged once more, after the last
    ///   await.
    /// - Another layer's stands in for one passed over only on an unchanged
    ///   host ([`Self::stand_in_dropped`]).
    /// - No answer (nothing, or a layer's error, which the answer passed
    ///   over would have outranked) where one was passed over is dropped by
    ///   that one's verdict.
    /// - A cancel stays a cancel, and with nothing passed over the result
    ///   goes out as it came.
    pub(crate) fn conclude<T>(
        &self,
        result: tower_lsp_server::jsonrpc::Result<Option<Sourced<T>>>,
        uri: &Uri,
        method: &str,
        level: log::Level,
    ) -> tower_lsp_server::jsonrpc::Result<Option<T>> {
        let passed_over = self.passed_over();
        let answer = match result {
            Ok(answer) => answer,
            Err(error)
                if passed_over.is_none()
                    || error.code == tower_lsp_server::jsonrpc::ErrorCode::RequestCancelled =>
            {
                return Err(error);
            }
            Err(_) => None,
        };
        let dropped = match &answer {
            Some(sourced) if sourced.is_prepared() => {
                Some(sourced.verdict((self.now)())).filter(|verdict| !verdict.keeps())
            }
            Some(_) => self.stand_in_dropped(),
            None => passed_over,
        };
        match dropped {
            Some(verdict) => Err(dropped_answer_error(uri, method, verdict, level)),
            None => Ok(answer.map(|sourced| sourced.value)),
        }
    }
}

/// The `ContentModified` (-32801) a `method` answer dropped at its final
/// check is answered with, its message saying why, logged at `level`.
/// `null` would read as nothing to do, though the answer was lost to a
/// change and can be asked again.
pub(crate) fn dropped_answer_error(
    uri: &Uri,
    method: &str,
    verdict: Verdict,
    level: log::Level,
) -> tower_lsp_server::jsonrpc::Error {
    log::log!(
        target: "kakehashi::bridge",
        level,
        "{method} result for {} dropped: {verdict}",
        uri.as_str()
    );
    let mut error = crate::error::content_modified_error();
    error.message = format!("kakehashi: {method} result dropped: {verdict}").into();
    error
}

/// A `preferred` race over [virt, host] as a handler runs it through a
/// [`PreparedRace`]: the virt layer answers `virt`, prepared, at once, the
/// host layer answers `host` after `host_delay_ms`, and by the time the
/// race decides the virt answer reads as `verdict`. The request's answer,
/// for a method's race test.
#[cfg(test)]
pub(crate) async fn race_prepared_virt_against_host<T>(
    virt: T,
    host: T,
    host_delay_ms: u64,
    verdict: Verdict,
    has_result: impl Fn(&T) -> bool,
) -> tower_lsp_server::jsonrpc::Result<Option<T>> {
    use crate::config::settings::LayerSource::{Host, Native, Virt};
    let mut prepared = crate::lsp::bridge::apply_prepare_result(
        "a",
        &crate::lsp::bridge::VirtualLayout::single("a"),
        None,
    )
    .unwrap();
    let revocation = std::sync::Arc::new(crate::lsp::bridge::Revocation::default());
    std::sync::Arc::get_mut(&mut prepared.map)
        .unwrap()
        .set_revocation(std::sync::Arc::clone(&revocation));
    let version = std::sync::atomic::AtomicU64::new(0);
    let race = PreparedRace::new(|| {
        Some(crate::lsp::bridge::HostRevision {
            incarnation: 1,
            content_version: version.load(std::sync::atomic::Ordering::SeqCst),
        })
    });
    let virt = Sourced::prepared_for_test(virt, &prepared.map, 1, 0);
    match verdict {
        Verdict::Current => {}
        Verdict::Moved => version.store(1, std::sync::atomic::Ordering::SeqCst),
        Verdict::Stale => revocation.revoke(u64::MAX),
    }
    let host = async move {
        tokio::time::sleep(std::time::Duration::from_millis(host_delay_ms)).await;
        Ok(Some(Sourced::unprepared(host)))
    };
    let result = race_layers_preferred(
        &[Virt, Host, Native],
        std::future::ready(Ok(Some(virt))),
        host,
        std::future::ready(Ok(None)),
        |sourced: &Sourced<T>| race.answers(sourced, &has_result),
    )
    .await;
    let uri: Uri = "file:///test/race.md".parse().unwrap();
    race.conclude(result, &uri, "test", log::Level::Debug)
}

impl Kakehashi {
    /// The host's lifetime and content version, read together: before a
    /// virt layer resolves the request's text, for its prepared answer's
    /// final check, and again as the answer is chosen (see
    /// [`Sourced::verdict`]). Read only by a pool that prepares: unprepared
    /// answers pay no lookup.
    pub(crate) fn prepared_request_revision(
        &self,
        lsp_uri: &Uri,
    ) -> Option<crate::lsp::bridge::HostRevision> {
        if !self.bridge.pool().prepares() {
            return None;
        }
        let uri = uri_to_url(lsp_uri).ok()?;
        self.documents
            .get(&uri)
            .map(|document| crate::lsp::bridge::HostRevision {
                incarnation: document.incarnation(),
                content_version: document.content_version(),
            })
    }

    /// Whether `sourced`'s edits, made for `lsp_uri`, still land where they
    /// were mapped (see [`Sourced::still_current`]), read against the host
    /// as it is now.
    pub(crate) fn sourced_still_current<T>(&self, sourced: &Sourced<T>, lsp_uri: &Uri) -> bool {
        sourced.still_current(|| self.prepared_request_revision(lsp_uri))
    }

    /// [`sources_verdict`] for an answer made for `lsp_uri` and mapped
    /// through `sources`, read against the host as it is now.
    pub(crate) fn verdict_of<'a, T: 'a>(
        &self,
        lsp_uri: &Uri,
        sources: impl Iterator<Item = &'a Sourced<T>>,
    ) -> Verdict {
        sources_verdict(|| self.prepared_request_revision(lsp_uri), sources)
    }

    /// A [`PreparedRace`] for a request on `lsp_uri`: the host's revision
    /// read now, before any layer reads its text.
    pub(crate) fn prepared_race<'a>(
        &'a self,
        lsp_uri: &'a Uri,
    ) -> PreparedRace<impl Fn() -> Option<crate::lsp::bridge::HostRevision> + 'a> {
        PreparedRace::new(move || self.prepared_request_revision(lsp_uri))
    }
}

/// All resolved context needed to send bridge requests to multiple servers.
///
/// Produced by `Kakehashi::resolve_bridge_contexts`. Returns ALL matching server
/// configs for the injection language, enabling fan-out to multiple downstream
/// servers via [`fan_out()`](crate::lsp::aggregation::server::fan_out::fan_out).
///
/// This is the document-level context (no position). Position-based handlers
/// use [`PositionRequestContext`] which wraps this struct.
pub(crate) struct DocumentRequestContext {
    /// The parsed document URL (url::Url).
    pub(crate) uri: Url,
    /// The resolved injection region with virtual content and region metadata.
    pub(crate) resolved: ResolvedInjection,
    /// The host document's text `resolved` was read from.
    pub(crate) host_text: std::sync::Arc<str>,
    /// Cancelled once the document has moved past the revision `resolved` was
    /// read from; what [`RequestText`](crate::lsp::bridge::RequestText) carries
    /// to the servers.
    pub(crate) superseded: crate::cancel::CancelToken,
    /// The region's end-of-content in host coordinates, when the producing
    /// path already derived it (the position/range preamble derives it for
    /// the bounds precheck). `None` on paths that never need it (diagnostics,
    /// whole-document fan-outs) — deriving it is O(virtual_content), so it is
    /// carried, not recomputed; the fan-out seeds its shared cell from this.
    pub(crate) region_end: Option<Position>,
    /// All matching bridge server configs for this injection language.
    pub(crate) configs: Vec<ResolvedServerConfig>,
    /// The upstream JSON-RPC request ID for cancel forwarding.
    pub(crate) upstream_request_id: Option<UpstreamId>,
    /// Server names in priority order for aggregation — an ordered allowlist
    /// (aggregation-priorities-wildcard). `"*"` stands for the unlisted rest
    /// (first-win group); the resolved default is `["*"]` (all servers,
    /// first-win). Empty means fan-out is disabled for this method.
    pub(crate) priorities: Vec<String>,
    /// Aggregation strategy for this region.
    ///
    /// Resolved from the bridge language config's aggregation settings via
    /// `Kakehashi::resolve_aggregation_config`, defaulting to
    /// `AggregationStrategy::Preferred` for position-based and range-based handlers.
    pub(crate) strategy: AggregationStrategy,
    /// Maximum number of servers to fan out to.
    /// `None` = no limit, `Some(0)` = disable fan-out.
    pub(crate) max_fan_out: Option<usize>,
    /// The editor's `workDoneToken` for this request, if any. When set, dispatch
    /// aggregates the fanned-out downstreams' `$/progress` onto it
    /// (ls-bridge-client-progress); `None` disables client-progress aggregation.
    pub(crate) client_progress_token: Option<tower_lsp_server::ls_types::NumberOrString>,
    /// Prepared ↔ virtual coordinates when `resolved.virtual_content` holds
    /// the prepared document downstream servers see (see
    /// [`prepare_request_context`]).
    pub(crate) prepared: Option<std::sync::Arc<crate::lsp::bridge::PreparedMap>>,
    /// The host's lifetime and content version `resolved` was read at, when
    /// the producing path has them: a request waiting for its servers to
    /// hold this text gives up at once when the host moved past it.
    pub(crate) host_revision: Option<crate::lsp::bridge::HostRevision>,
}

/// All resolved context needed to send a **host** bridge request
/// (host-document-bridge): the real URI, the host language and text
/// verbatim, plus the servers selected for the host role and the `_self`
/// aggregation settings.
///
/// `strategy` is the *within-host-layer* combine from
/// `bridge._self.aggregation` — consumed by diagnostics (concatenated
/// across host servers by default); the verbatim raw-request path combines
/// with `preferred` regardless. The *cross-layer* strategy lives in the
/// caller (`walk_layers` / the formatting pipeline / the diagnostics
/// layer merge).
pub(crate) struct HostRequestContext {
    /// The real client URI (forwarded verbatim — no virtual URI).
    pub(crate) uri: Url,
    /// The host language, used as the downstream `languageId`.
    pub(crate) language_id: String,
    /// The current host text, shared across per-server tasks.
    pub(crate) text: std::sync::Arc<str>,
    /// The document lifetime `text` was read from. A downstream reply
    /// synchronized under a later lifetime (close and reopen raced the
    /// request) answers for text the reopened document may not hold.
    pub(crate) incarnation: u64,
    /// The text mutation count `text` was read at, for producers that stamp
    /// items with the revision they were computed against.
    pub(crate) content_version: u64,
    /// Host-capable server configs (`languages` matches the host language —
    /// `handles_language`, so a `"*"` server qualifies too), gated on the
    /// explicit `bridge._self.enabled = true` opt-in.
    pub(crate) configs: Vec<ResolvedServerConfig>,
    /// Ordered allowlist from `bridge._self.aggregation` (wildcard-merged).
    pub(crate) priorities: Vec<String>,
    /// Within-host-layer combine strategy from `bridge._self.aggregation`.
    pub(crate) strategy: AggregationStrategy,
    /// Fan-out cap from `bridge._self.aggregation`.
    pub(crate) max_fan_out: Option<usize>,
    /// The upstream JSON-RPC request ID for cancel forwarding.
    pub(crate) upstream_request_id: Option<UpstreamId>,
}

/// Document context plus a cursor position.
///
/// Used by position-based handlers (definition, hover, completion, etc.).
pub(crate) struct PositionRequestContext {
    /// The document-level context.
    pub(crate) document: DocumentRequestContext,
    /// The cursor position within the document.
    pub(crate) position: Position,
    /// Open-document lifetime of the snapshot that produced the region.
    pub(crate) incarnation: u64,
    /// Input revision of the snapshot that produced the region.
    pub(crate) content_version: u64,
}

/// Document context plus a range.
///
/// Used by range-based handlers (inlay_hint, code_action, color_presentation).
pub(crate) struct RangeRequestContext {
    /// The document-level context.
    pub(crate) document: DocumentRequestContext,
    /// The range within the document.
    pub(crate) range: Range,
}

/// Intermediate result from the shared preamble, before server config lookup.
struct PreambleResult {
    uri: Url,
    resolved: ResolvedInjection,
    host_text: std::sync::Arc<str>,
    language_name: String,
    upstream_request_id: Option<UpstreamId>,
    /// End-of-content derived for the bounds precheck, carried so no later
    /// stage re-derives it.
    region_end: Position,
    incarnation: u64,
    content_version: u64,
    /// See [`DocumentRequestContext::superseded`].
    superseded: crate::cancel::CancelToken,
}

fn resolve_bridge_language_config_from_settings(
    settings: &WorkspaceSettings,
    host_language: &str,
    injection_language: &str,
) -> Option<BridgeLanguageConfig> {
    // Phase 2 (resolve_base_configs) generally resolves inherited settings, so
    // most configured languages already have "_" merged into them. However,
    // self-referential roots and detected cycles terminate before wildcard
    // defaults are applied. This helper only falls back to "_" when the host
    // language entry itself is missing, so blank-slate roots keep blocking
    // wildcard bridge inheritance here. Auto-discovered languages (not in
    // config) fall back to "_" so they still inherit bridge/aggregation
    // settings.
    settings
        .resolve_host_language_settings(host_language)
        .and_then(|lang_settings| lang_settings.bridge.as_ref())
        .and_then(|bridge_map| {
            crate::config::resolve_with_wildcard(
                bridge_map,
                injection_language,
                crate::config::merge_bridge_language_configs,
            )
        })
}

/// Resolve the cross-layer config (cross-layer-aggregation) for a host
/// language and method. Falls back to the built-in defaults — order
/// `[virt, host, native]`, per-method strategy — when the host language has
/// no settings entry at all.
pub(crate) fn resolve_layer_config_from_settings(
    settings: &WorkspaceSettings,
    host_language: &str,
    method_name: &str,
) -> ResolvedLayerConfig {
    settings
        .resolve_host_language_settings(host_language)
        .map(|lang_settings| lang_settings.resolve_layers(method_name))
        .unwrap_or_else(|| ResolvedLayerConfig::with_defaults(method_name))
}

/// Generic emptiness check for raw host-layer results in the `preferred`
/// fan-in: `null` and `[]` are "no result", as are the object-shaped
/// "empty but valid" responses whose single canonical list field is empty:
/// `CompletionList.items` when `isIncomplete` is not true,
/// `SignatureHelp.signatures`, `LinkedEditingRanges.ranges`, and
/// `WorkspaceEdit` `changes`/`documentChanges` with no effective edits. Keep
/// the completion-list rule in sync with `completion_list_has_result` in the
/// completion handler. Without the object shapes, a higher-priority host
/// server's empty list or edit would prematurely win the fan-in over a
/// lower-priority server with actual results.
pub(crate) fn is_empty_layer_value(value: &serde_json::Value) -> bool {
    if value.is_null() {
        return true;
    }
    if let Some(items) = value.as_array() {
        return items.is_empty();
    }
    if let Some(object) = value.as_object() {
        for key in ["items", "signatures", "ranges"] {
            if let Some(list) = object.get(key).and_then(serde_json::Value::as_array) {
                if key == "items"
                    && object
                        .get("isIncomplete")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                {
                    return false;
                }
                return list.is_empty();
            }
        }
        if object.contains_key("changes")
            || object.contains_key("documentChanges")
            || object.contains_key("changeAnnotations")
        {
            return serde_json::from_value::<WorkspaceEdit>(value.clone())
                .map(|edit| !workspace_edit_has_effect(&edit))
                .unwrap_or(false);
        }
    }
    false
}

fn is_empty_host_layer_value(request_method: &str, value: &serde_json::Value) -> bool {
    if request_method == "textDocument/rename" {
        // This is intentionally stricter than is_empty_layer_value: rename
        // must reject malformed WorkspaceEdits before host-server preferred
        // fan-in decides a winner; otherwise a bad higher-priority response
        // would parse to None later and mask lower-priority edits.
        return serde_json::from_value::<WorkspaceEdit>(value.clone())
            .map(|edit| !workspace_edit_has_effect(&edit))
            .unwrap_or(true);
    }
    is_empty_layer_value(value)
}

/// Race the virt, host, and native layer futures **concurrently** and decide
/// by the resolved layer `priorities` (cross-layer-aggregation, `preferred`
/// semantics) — the layer-level analogue of the stage-1 `preferred` fan-in:
///
/// - all layers' requests are in flight at once (latency = max, not sum);
/// - a completed lower-priority result is buffered while a higher-priority
///   layer is still pending — priority decides, not arrival order;
/// - a higher-priority layer that completes non-empty wins immediately and
///   the still-pending loser futures are dropped (best-effort abandonment,
///   like the stage-1 `abort_all`);
/// - layers absent from `priorities` are never polled (their future is
///   created but async blocks are lazy);
/// - native is the lexical-name-resolution contributor; handlers without one
///   pass a ready `Ok(None)`.
pub(crate) async fn race_layers_preferred<R>(
    priorities: &[LayerSource],
    virt: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
    host: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
    native: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
    is_nonempty: impl Fn(&R) -> bool,
) -> tower_lsp_server::jsonrpc::Result<Option<R>> {
    let mut virt_fut = std::pin::pin!(virt);
    let mut host_fut = std::pin::pin!(host);
    let mut native_fut = std::pin::pin!(native);
    // `None` = still pending; `Some(result)` = completed. Layers not in
    // `priorities` start as completed-empty so their guard never enables and
    // the decision walk skips them.
    let mut virt_state: Option<Option<R>> =
        (!priorities.contains(&LayerSource::Virt)).then_some(None);
    let mut host_state: Option<Option<R>> =
        (!priorities.contains(&LayerSource::Host)).then_some(None);
    let mut native_state: Option<Option<R>> =
        (!priorities.contains(&LayerSource::Native)).then_some(None);
    let mut first_error: Option<tower_lsp_server::jsonrpc::Error> = None;

    loop {
        // Decision walk in priority order: a pending higher-priority layer
        // blocks; a completed empty one falls through; a completed non-empty
        // one wins.
        let mut blocked = false;
        for layer in priorities {
            let slot = match layer {
                LayerSource::Virt => &mut virt_state,
                LayerSource::Host => &mut host_state,
                LayerSource::Native => &mut native_state,
            };
            match slot {
                None => {
                    blocked = true;
                    break;
                }
                Some(result) => {
                    if result.as_ref().is_some_and(&is_nonempty) {
                        return Ok(result.take());
                    }
                }
            }
        }
        if !blocked {
            return match first_error {
                Some(err) => Err(err),
                None => Ok(None),
            };
        }

        tokio::select! {
            result = &mut virt_fut, if virt_state.is_none() => {
                virt_state = Some(layer_result_or_empty(LayerSource::Virt, result, &mut first_error)?);
            }
            result = &mut host_fut, if host_state.is_none() => {
                host_state = Some(layer_result_or_empty(LayerSource::Host, result, &mut first_error)?);
            }
            result = &mut native_fut, if native_state.is_none() => {
                native_state = Some(layer_result_or_empty(LayerSource::Native, result, &mut first_error)?);
            }
        }
    }
}

fn layer_result_or_empty<R>(
    layer: LayerSource,
    result: tower_lsp_server::jsonrpc::Result<Option<R>>,
    first_error: &mut Option<tower_lsp_server::jsonrpc::Error>,
) -> tower_lsp_server::jsonrpc::Result<Option<R>> {
    match result {
        Ok(value) => Ok(value),
        Err(err) if err.code == tower_lsp_server::jsonrpc::ErrorCode::RequestCancelled => Err(err),
        Err(err) => {
            log::warn!("{layer:?} layer request failed during preferred race: {err}");
            if first_error.is_none() {
                *first_error = Some(err);
            }
            Ok(None)
        }
    }
}

/// Cross-layer `concatenated`: await ALL layers in `priorities` (a barrier,
/// unlike [`race_layers_preferred`]'s first-wins) and merge every `Some(_)`
/// contribution in priority order via `combine`. (It merges any `Some`, not
/// only non-empty ones — it can't test `R` for emptiness generically; the
/// codeAction layers already collapse empty→`None` before returning, so no
/// `Some(empty)` reaches the fold.) A layer not in `priorities` is never
/// awaited, so its future does no work. Unlike preferred-mode fallthrough,
/// the first layer error fails the aggregation fast, cancelling the other
/// in-flight layers because a concatenated result requires every prioritized
/// layer to succeed.
/// Ordering is stable by `priorities` regardless of which layer finishes
/// first, so the merged menu keeps muscle-memory order.
pub(crate) async fn race_layers_concatenated<R>(
    priorities: &[LayerSource],
    virt: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
    host: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
    native: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
    combine: impl Fn(R, R) -> R,
) -> tower_lsp_server::jsonrpc::Result<Option<R>> {
    // Only await a layer that's in `priorities`; a lazy future left un-awaited
    // never runs, matching `race_layers_preferred`, which never consults an
    // excluded layer. All included layers run concurrently under `try_join!`.
    let virt_arm = async {
        if priorities.contains(&LayerSource::Virt) {
            virt.await
        } else {
            Ok(None)
        }
    };
    let host_arm = async {
        if priorities.contains(&LayerSource::Host) {
            host.await
        } else {
            Ok(None)
        }
    };
    let native_arm = async {
        if priorities.contains(&LayerSource::Native) {
            native.await
        } else {
            Ok(None)
        }
    };
    let (mut virt_r, mut host_r, mut native_r) = tokio::try_join!(virt_arm, host_arm, native_arm)?;

    // Fold in priority order via `take()` so each layer contributes exactly
    // once even if a (malformed) config lists it twice.
    let mut acc: Option<R> = None;
    for layer in priorities {
        let contrib = match layer {
            LayerSource::Virt => virt_r.take(),
            LayerSource::Host => host_r.take(),
            LayerSource::Native => native_r.take(),
        };
        if let Some(items) = contrib {
            acc = Some(match acc {
                Some(existing) => combine(existing, items),
                None => items,
            });
        }
    }
    Ok(acc)
}

/// Deserialize a verbatim host-layer result into the handler's response
/// type, logging (not erroring) on shape mismatch.
pub(crate) fn parse_host_verbatim<R: serde::de::DeserializeOwned>(
    value: serde_json::Value,
) -> Option<R> {
    match serde_json::from_value::<R>(value) {
        Ok(parsed) => Some(parsed),
        Err(e) => {
            log::warn!(
                target: "kakehashi::bridge",
                "host response failed to deserialize: {e}"
            );
            None
        }
    }
}

pub(crate) fn resolve_aggregation_config_from_settings(
    settings: &WorkspaceSettings,
    host_language: &str,
    injection_language: &str,
    method_name: &str,
) -> ResolvedAggregationConfig {
    resolve_bridge_language_config_from_settings(settings, host_language, injection_language)
        .map(|bridge_config| bridge_config.resolve_aggregation(method_name))
        // Intentionally use a stable hard-coded fallback when no bridge config
        // resolves at all. The wildcard "_" strategy may evolve in the future,
        // but this path should remain predictable even if wildcard defaults do.
        .unwrap_or_else(ResolvedAggregationConfig::with_defaults)
}

/// Which servers may contribute **pushed** diagnostics to the injection
/// regions of one host, under one method's `priorities` allowlist (#916).
///
/// `priorities` is an allowlist over server names
/// (aggregation-priorities-wildcard), and a server the list omits must not
/// reach the editor through a push any more than through a dispatch. The
/// candidates are exactly the ones dispatch expands the list against (the
/// per-snapshot memo `cached_configs_for_injection_language`), so a server
/// the bridge filter, the `languages` list, or `enabled = false` removes is
/// excluded as well.
///
/// Resolved lazily, once per injection language: a caller walks every cached
/// region slot of one host, and a document usually holds many regions of a
/// few languages.
pub(crate) struct RegionPushAllowlist<'a> {
    bridge: &'a crate::lsp::bridge::BridgeCoordinator,
    settings: &'a std::sync::Arc<WorkspaceSettings>,
    host_language: &'a str,
    method: &'static str,
    by_language: std::collections::HashMap<String, PushAllowlist>,
}

impl<'a> RegionPushAllowlist<'a> {
    pub(crate) fn new(
        bridge: &'a crate::lsp::bridge::BridgeCoordinator,
        settings: &'a std::sync::Arc<WorkspaceSettings>,
        host_language: &'a str,
        method: &'static str,
    ) -> Self {
        Self {
            bridge,
            settings,
            host_language,
            method,
            by_language: std::collections::HashMap::new(),
        }
    }

    /// Whether `server`'s push for a region of `injection_language` is admitted.
    pub(crate) fn admits(&mut self, injection_language: &str, server: &str) -> bool {
        // `get` first: the language key is cloned only on the resolving miss.
        if let Some(allowlist) = self.by_language.get(injection_language) {
            return allowlist.admits(server);
        }
        let allowlist = PushAllowlist {
            candidates: self.bridge.cached_configs_for_injection_language(
                self.settings,
                self.host_language,
                injection_language,
            ),
            priorities: resolve_aggregation_config_from_settings(
                self.settings,
                self.host_language,
                injection_language,
                self.method,
            )
            .priorities,
        };
        let admits = allowlist.admits(server);
        self.by_language
            .insert(injection_language.to_string(), allowlist);
        admits
    }
}

/// One bridge target's candidates and the `priorities` allowlist over them.
pub(crate) struct PushAllowlist {
    candidates: Vec<ResolvedServerConfig>,
    priorities: Vec<String>,
}

impl PushAllowlist {
    /// The `_self` host servers whose **pushed** diagnostics `host_language`
    /// admits under `method`'s host-layer `priorities` — the host-layer sibling
    /// of [`RegionPushAllowlist`] (#916). Admits nothing when `_self` is off or
    /// has no configured server for the language.
    pub(crate) fn for_host(
        bridge: &crate::lsp::bridge::BridgeCoordinator,
        settings: &std::sync::Arc<WorkspaceSettings>,
        host_language: &str,
        method: &str,
    ) -> Self {
        let candidates = bridge.cached_host_configs_for_language(settings, host_language);
        let priorities = if candidates.is_empty() {
            Vec::new()
        } else {
            settings
                .resolve_host_language_settings(host_language)
                .map(|lang| lang.resolve_host_aggregation(method).priorities)
                .unwrap_or_default()
        };
        Self {
            candidates,
            priorities,
        }
    }

    /// Whether this allowlist admits nothing at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.candidates.is_empty() || self.priorities.is_empty()
    }

    /// Whether `server`'s push is admitted.
    pub(crate) fn admits(&self, server: &str) -> bool {
        // A target has a handful of candidates, so a linear scan beats
        // building a lookup set per republish.
        self.candidates.iter().any(|c| c.server_name == server)
            && crate::lsp::aggregation::server::priorities_admit(&self.priorities, server)
    }
}

/// Find every (host_language, injection_language) pair whose configured
/// aggregation for `textDocument/formatting` is the **misconfigured**
/// `Concatenated`-without-explicit-`priorities` combination.
///
/// Since the concatenated formatting pipeline landed
/// (concatenated-formatting-pipeline), `strategy = "concatenated"` with
/// explicit server names in `priorities` is a valid configuration that runs
/// the sequential pipeline. A `priorities` carrying no explicit name — only
/// the `"*"` wildcard, e.g. the resolved default for an absent list — is a
/// misconfiguration (the pipeline's order would be undefined, so the region
/// falls back to `preferred`; ADR Decision point 2). An explicit `[]` is the
/// deliberate per-method kill switch (aggregation-priorities-wildcard) and is
/// NOT warned about. We warn the user once at settings-apply time
/// (initialize + didChangeConfiguration) so the mistake surfaces immediately
/// rather than silently degrading every format request.
///
/// Each bridge entry is resolved through
/// [`BridgeLanguageConfig::resolve_aggregation`] — the same field-level
/// wildcard merge the runtime uses — so priorities supplied via the `_`
/// wildcard entry count as configured.
pub(crate) fn concatenated_formatting_pairs(settings: &WorkspaceSettings) -> Vec<(String, String)> {
    use crate::config::settings::{AggregationStrategy, PRIORITIES_WILDCARD};

    let mut pairs = Vec::new();
    for (host_language, lang_settings) in &settings.languages {
        let Some(bridge_map) = lang_settings.bridge.as_ref() else {
            continue;
        };
        for injection_language in bridge_map.keys() {
            // Resolve through the bridge-key wildcard merge so this warning
            // path sees exactly what the runtime sees: priorities supplied by
            // a `bridge._` entry must count for a `bridge.<lang>` that only
            // sets the strategy. (For the literal `_` key this self-merges,
            // which is idempotent for the field-level merge.)
            let Some(bridge_cfg) = crate::config::resolve_with_wildcard(
                bridge_map,
                injection_language,
                crate::config::merge_bridge_language_configs,
            ) else {
                continue;
            };
            let agg = bridge_cfg.resolve_aggregation("textDocument/formatting");
            let has_explicit_name = agg
                .priorities
                .iter()
                .any(|name| name != PRIORITIES_WILDCARD);
            if agg.strategy == AggregationStrategy::Concatenated
                && !agg.priorities.is_empty()
                && !has_explicit_name
            {
                pairs.push((host_language.clone(), injection_language.clone()));
            }
        }
    }
    pairs.sort();
    pairs
}

/// Names of concrete `languageServers` entries whose wildcard-resolved `cmd`
/// is still empty — unspawnable, so every lookup silently skips them
/// (wildcard-config-inheritance). Before cmd became optional (to allow a
/// defaults-only `languageServers._` entry) this was a hard deserialization
/// error; the warning restores that feedback at settings-apply time instead
/// of leaving the user with a server that never runs.
///
/// A server that resolves to `enabled: false` is excluded even if its `cmd`
/// is also empty: disabling a server is a deliberate choice, not the
/// misconfiguration this warning exists to surface. A server that WRITES
/// `cmd = []` is excluded for the same reason — that spelling now says the
/// entry has none, so it is a statement rather than an omission. What remains
/// worth naming is a server that said nothing about `cmd` and found nothing to
/// inherit.
pub(crate) fn unspawnable_language_servers(settings: &WorkspaceSettings) -> Vec<String> {
    let servers = &settings.language_servers;
    let mut names: Vec<String> = servers
        .iter()
        .filter(|(name, _)| name.as_str() != crate::config::WILDCARD_KEY)
        .filter(|(_, config)| {
            // Written as `cmd = []`: the entry says it has none, which is a
            // statement, not the omission this warning exists to surface.
            !config.cmd.as_ref().is_some_and(Vec::is_empty)
        })
        .map(|(name, _)| name)
        .filter(|name| {
            crate::config::resolve_with_wildcard(
                servers,
                name,
                crate::config::merge_bridge_server_configs,
            )
            // A deliberately disabled server is not a misconfiguration —
            // don't warn about its missing cmd.
            .is_none_or(|config| config.cmd().is_empty() && config.is_enabled())
        })
        .cloned()
        .collect();
    names.sort();
    names
}

/// Names of `forceStart` servers whose warm-up most documents will bypass.
///
/// A document-less acquire has no marker root to walk, so a `forceStart`
/// connection lands on the client-root fallback. A server that resolves
/// *marker* roots therefore serves its documents from different connections
/// entirely, and the warmed process sits idle for the session — paying a
/// process, a reader task, and a writer task for nothing
/// (bridge-routing-protocol records the same limit).
///
/// Three shapes are deliberately NOT warned about, because the warm-up is
/// exactly what they are for: a `preferSharedInstance` server (every document
/// joins the one shared connection), a server with no `languages` (the policy
/// server, which no document routes to by design), and a server whose marker
/// search names nothing (its documents fall back to the same client root the
/// warm-up used).
///
/// The `preferSharedInstance` exemption is a *preference*, and a downstream
/// that turns out not to support workspace-folder changes is downgraded to
/// per-root at handshake time — at which point its warm-up is bypassed after
/// all. Not warned about anyway: this runs at configuration load, where no
/// server has handshaken and the capability is unknowable, and warning every
/// shared-instance warm-up on the chance that one is incapable would be wrong
/// for the capable majority. The downgrade already logs once on its own.
pub(crate) fn bypassed_force_start_servers(settings: &WorkspaceSettings) -> Vec<String> {
    let servers = &settings.language_servers;
    let wildcard = servers.get(crate::config::WILDCARD_KEY);
    let mut names: Vec<String> = servers
        .iter()
        .filter(|(name, _)| name.as_str() != crate::config::WILDCARD_KEY)
        // Gate on the cheap fields first; only a force-started server is worth
        // resolving a whole config for.
        .filter(|(_, config)| {
            config.forces_start_with_wildcard(wildcard)
                && config.is_spawnable_with_wildcard(wildcard)
        })
        .filter(|(name, _)| {
            crate::config::resolve_with_wildcard(
                servers,
                name,
                crate::config::merge_bridge_server_configs,
            )
            .is_some_and(|resolved| {
                !resolved.prefers_shared_instance()
                    && !resolved.languages().is_empty()
                    && resolved.workspace_markers.as_ref().is_none_or(|markers| {
                        // A list that names nothing cannot resolve a root, so
                        // documents fall back to the same client root the
                        // warm-up used — `[]`, but also `[[]]` and any shape
                        // whose entries are all empty, which look configured
                        // and are not.
                        markers
                            .iter()
                            .flat_map(crate::config::settings::RootMarker::names)
                            .any(|name| !name.is_empty())
                    })
            })
        })
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names
}

/// Render the single aggregated client-facing warning for `forceStart` servers
/// whose warm-up most documents will bypass. `None` when there is nothing to
/// warn about.
pub(crate) fn format_bypassed_force_start_warning(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    Some(format!(
        "languageServers with 'forceStart' that most documents will not use: \
         {}. With no document to walk markers from, the warm-up connects at \
         the client root, while documents under a marker root get their own \
         connection — so this pre-spawns a process they bypass. It pays off \
         for 'preferSharedInstance' servers, for marker-less workspaces \
         ('workspaceMarkers = []'), and for a server no document routes to \
         ('languages = []').",
        names.join(", ")
    ))
}

/// Render the single aggregated client-facing warning for unspawnable
/// `languageServers` entries (empty resolved `cmd`). `None` when there is
/// nothing to warn about.
pub(crate) fn format_unspawnable_servers_warning(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    Some(format!(
        "languageServers with no 'cmd' (after merging the '_' wildcard \
         defaults): {}. Such servers cannot be spawned and are skipped by \
         every request.",
        names.join(", ")
    ))
}

/// Render the single aggregated client-facing warning for misconfigured
/// `textDocument/formatting` aggregation strategies.
///
/// The previous implementation emitted one `window/logMessage` per
/// (host, injection) pair — N notifications per initialize AND every
/// `didChangeConfiguration` — which floods the editor log for workspaces
/// that configure many bridge entries.
///
/// Returns `None` when `pairs` is empty (nothing to warn about); callers
/// should skip emitting in that case. Pairs are listed in their incoming
/// (already sorted) order so the message is deterministic across runs.
pub(crate) fn format_concatenated_formatting_warning(pairs: &[(String, String)]) -> Option<String> {
    if pairs.is_empty() {
        return None;
    }
    let listed = pairs
        .iter()
        .map(|(host, injection)| {
            // A `_` injection key is the wildcard template: it is not one
            // request path but the default every injection language without
            // its own override inherits — render it so the warning does not
            // read as a literal language named "_".
            if injection == crate::config::WILDCARD_KEY {
                format!("{}->(any other injection)", host)
            } else {
                format!("{}->{}", host, injection)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Bridge config sets aggregation strategy 'concatenated' for \
         textDocument/formatting with no explicit server names in \
         'priorities' on {} (host->injection) pair(s): {}. The concatenated \
         formatting pipeline requires explicitly named servers ('priorities' \
         defines which servers run and in what order; '*' has no \
         deterministic order and is ignored); these pairs fall back to \
         'preferred'.",
        pairs.len(),
        listed
    ))
}

impl Kakehashi {
    pub(crate) fn host_resolve_snapshot(
        &self,
        uri: &url::Url,
    ) -> Option<crate::lsp::bridge::HostResolveSnapshot> {
        // Keep detection and the stamped text under one store read: an edit
        // can change a content-detected language between separate lookups.
        let document = self.documents.get(uri)?;
        let language_id = self.language.detect_language(
            uri.path(),
            document.text(),
            None,
            document.language_id(),
        )?;
        Some(crate::lsp::bridge::HostResolveSnapshot {
            text: document.text_arc(),
            language_id,
            revision: crate::lsp::bridge::HostRevision {
                incarnation: document.incarnation(),
                content_version: document.content_version(),
            },
        })
    }

    /// Subscribe to cancel notifications for an upstream request.
    ///
    /// Returns `(Some(receiver), Some(guard))` on success, or `(None, None)` if
    /// subscription fails (e.g., duplicate subscription). The guard ensures
    /// automatic unsubscribe on drop.
    ///
    /// The tuple return type allows callers to destructure directly:
    /// ```ignore
    /// let (cancel_rx, _cancel_guard) = self.subscribe_cancel(ctx.upstream_request_id.as_ref());
    /// ```
    pub(crate) fn subscribe_cancel(
        &self,
        upstream_id: Option<&UpstreamId>,
    ) -> (Option<CancelReceiver>, Option<CancelSubscriptionGuard<'_>>) {
        let Some(upstream_id) = upstream_id else {
            return (None, None);
        };
        match self
            .bridge
            .cancel_forwarder()
            .subscribe(upstream_id.clone())
        {
            Ok(rx) => {
                let guard = CancelSubscriptionGuard::new(
                    self.bridge.cancel_forwarder(),
                    upstream_id.clone(),
                );
                (Some(rx), Some(guard))
            }
            Err(e) => {
                // Expected under concurrent layer fan-out: `walk_layers`
                // subscribes for the whole walk, so the virt/host arms'
                // own subscribe attempts find the id taken. The arm runs
                // without a local receiver; prompt cancellation is provided
                // by the walk-level select (and downstream forwarding by the
                // upstream-request registry, which is independent of this).
                log::debug!(
                    "Cancel subscribe for {}: already subscribed (another \
                     layer holds it); proceeding without a local receiver",
                    e.0
                );
                (None, None)
            }
        }
    }

    /// Shared preamble for bridge endpoint resolution.
    ///
    /// Handles all common steps before server config lookup:
    /// 1. Converts URI from ls_types to url::Url
    /// 2. Logs the method invocation
    /// 3. Gets document snapshot
    /// 4. Detects document language
    /// 5. Gets injection query
    /// 6. Resolves injection region at position
    /// 7. Extracts upstream request ID from task-local storage
    ///
    /// Returns `None` for any early-exit condition (invalid URI, no document,
    /// no language, no injection at position).
    /// Returns the preamble plus the NORMALIZED position: per LSP 3.18 a
    /// `character` past the line's end defaults back to the line length
    /// rather than failing, so the byte lookup, the bounds precheck, and the
    /// downstream dispatch must all see the same defended position —
    /// position-based callers thread it into their request context in place
    /// of the client's raw position. A `line` past the document's end has no
    /// such spec default and is REJECTED (no virtual context).
    fn resolve_bridge_preamble(
        &self,
        lsp_uri: &Uri,
        position: Position,
        range_end: Option<Position>,
        method_name: &str,
    ) -> Option<(PreambleResult, Position, Option<Position>)> {
        // Convert ls_types::Uri to url::Url for internal use
        let Ok(uri) = uri_to_url(lsp_uri) else {
            log::warn!("Invalid URI in {}: {}", method_name, lsp_uri.as_str());
            return None;
        };

        log::debug!(
            "{} called for {} at line {} col {}",
            method_name,
            uri,
            position.line,
            position.character
        );

        // Get document snapshot (minimizes lock duration)
        let snapshot = match self.documents.get(&uri) {
            None => {
                log::debug!("{}: No document found for {}", method_name, uri);
                return None;
            }
            Some(doc) => match doc.snapshot() {
                None => {
                    log::debug!(
                        "{}: Document not fully initialized for {}",
                        method_name,
                        uri
                    );
                    return None;
                }
                Some(snapshot) => snapshot,
            },
            // doc automatically dropped here, lock released
        };

        // Get the language for this document
        let Some(language_name) = self.document_language(&uri) else {
            log::debug!("kakehashi::{}: No language detected", method_name);
            return None;
        };

        // Get injection query to detect injection regions
        let injection_query = self.language.injection_query(&language_name)?;

        // Resolve injection region at position, after the LSP position
        // defense (see [`normalize_client_position`]): the clamp also keeps
        // an over-long column from spilling into a later line's bytes and
        // containment-matching a region the caret is not visually in, and
        // every later consumer sees the defended location, not the client's
        // raw one. A range request's end gets the identical defense with the
        // same mapper.
        let mapper = PositionMapper::new(snapshot.text());
        let position = normalize_client_position(&mapper, position)?;
        let byte_offset = mapper.position_to_byte(position)?;
        // The range END is a bound, not a caret: clamp a past-EOF line to the
        // document end (see `normalize_range_endpoints`) instead of rejecting
        // the whole request.
        let range_end = match range_end {
            None => None,
            Some(end) => Some(mapper.byte_to_position(mapper.position_to_byte_clamped(end))?),
        };

        let Some(resolved) = crate::language::InjectionResolver::resolve_at_byte_offset(
            &self.language,
            self.bridge.node_tracker(),
            &uri,
            snapshot.tree(),
            snapshot.text(),
            injection_query.as_ref(),
            byte_offset,
            snapshot.incarnation(),
            region_boundary_for_method(method_name),
        ) else {
            // Not in an injection region — the virt layer stays silent and the
            // host/native layers own the answer.
            return None;
        };

        if method_closed_to(&resolved, method_name) {
            return None;
        }

        // Bounds precheck at the resolution choke point: a position inside the
        // region's span but outside the extracted content (excluded trailing
        // children, inter-capture gaps — #996 item 6) would otherwise be
        // rejected only per-server by the dispatch guard — after every fan-out
        // arm has acquired (possibly spawned) its connection. Rejecting here
        // keeps the virt layer silent without touching any connection. The
        // dispatch guard stays: it covers callers that bypass this preamble
        // (stored-region paths) and remains the stale-race backstop.
        //
        // `#offset!` trims no longer reach here: the region lookup measures the
        // effective span, so a trimmed byte is in no region at all.
        let precheck_offset = crate::lsp::bridge::RegionOffset::with_per_line_offsets(
            resolved.region.line_range.start,
            resolved.line_column_offsets.clone(),
        );
        let region_end =
            crate::lsp::bridge::region_host_end(&resolved.virtual_content, &precheck_offset);
        if !crate::lsp::bridge::host_position_within_region_bounds(
            position,
            &precheck_offset,
            region_end,
        ) {
            log::debug!(
                "{}: position (line {}, char {}) is outside the region's content bounds; \
                 skipping the virt layer",
                method_name,
                position.line,
                position.character,
            );
            return None;
        }

        // Get upstream request ID from task-local storage (set by RequestIdCapture middleware)
        let upstream_request_id = current_upstream_id();

        Some((
            PreambleResult {
                uri,
                resolved,
                language_name,
                upstream_request_id,
                region_end,
                host_text: snapshot.text_arc(),
                incarnation: snapshot.incarnation(),
                content_version: snapshot.content_version(),
                superseded: snapshot.superseded(),
            },
            position,
            range_end,
        ))
    }

    /// Resolve the cross-layer config (cross-layer-aggregation) for a host
    /// language and LSP method from the current settings.
    pub(crate) fn resolve_layer_config(
        &self,
        host_language: &str,
        method_name: &str,
    ) -> ResolvedLayerConfig {
        let settings = self.settings_manager.load_settings();
        resolve_layer_config_from_settings(&settings, host_language, method_name)
    }

    /// Whether the virt layer participates for this host language and LSP
    /// method (cross-layer-aggregation): when `"virt"` is absent from the
    /// resolved `layers.priorities`, the bridge dispatch is skipped entirely.
    ///
    /// Used by entry points outside the [`Self::walk_layers`] race — the
    /// shared bridge preamble and rangeFormatting's virtual-region pass.
    /// Handlers on the walk get layer membership from the race itself, and
    /// the diagnostics paths resolve the full layer config directly (they
    /// gate virt and host independently).
    pub(crate) fn virt_layer_enabled(&self, host_language: &str, method_name: &str) -> bool {
        self.resolve_layer_config(host_language, method_name)
            .allows(LayerSource::Virt)
    }

    /// Shared capability prefilter (capability-prefilter-fanout): the set of
    /// server names to drop from `method`'s virt fan-out across the given
    /// `injection_languages` — those with a live `Ready` connection already
    /// known to lack the capability (so the fan-out never spawns a task +
    /// connection lookup only to hit the per-handler gate and return empty).
    ///
    /// One pool query for the whole request; every virt fan-out entry point
    /// (per-region diagnostic loop, whole-document helper, documentSymbol /
    /// documentColor, position/range preamble) routes through here so the drop
    /// policy is uniform. Returns an empty set — a cheap no-op for callers —
    /// when `method` is exempt (see [`capability_prefilter_applies`]) or nothing
    /// is configured. `injection_languages` may repeat; it is deduped here.
    ///
    /// The owned `configs_by_lang` exists only so the candidate `&str`s can
    /// borrow across the `await`; the per-language resolution is a cached lookup
    /// and callers re-resolve their own per-region configs (same cached call).
    pub(super) async fn incapable_virt_servers<'a>(
        &self,
        host_language: &str,
        injection_languages: impl IntoIterator<Item = &'a str>,
        method: &str,
    ) -> std::collections::HashSet<String> {
        if !capability_prefilter_applies(method) {
            return std::collections::HashSet::new();
        }
        let mut langs: Vec<&str> = injection_languages.into_iter().collect();
        langs.sort_unstable();
        langs.dedup();
        let configs_by_lang: Vec<_> = langs
            .into_iter()
            .map(|lang| self.bridge_configs_for_injection_language(host_language, lang))
            .collect();
        let candidates: std::collections::HashSet<&str> = configs_by_lang
            .iter()
            .flatten()
            .map(|c| c.server_name.as_str())
            .collect();
        if candidates.is_empty() {
            return std::collections::HashSet::new();
        }
        self.bridge
            .pool_arc()
            .servers_known_incapable(&candidates, method)
            .await
    }

    /// Convert a preamble result into a `DocumentRequestContext` by looking up
    /// bridge server configs for the injection language.
    ///
    /// `method_name` is the LSP method (e.g., `"textDocument/definition"`) used
    /// to resolve per-method aggregation priorities from the bridge language config.
    ///
    /// Returns `None` if no configs are found.
    async fn preamble_to_document_context(
        &self,
        preamble: PreambleResult,
        method_name: &str,
    ) -> Option<DocumentRequestContext> {
        // Drop servers already known (a live, `Ready` connection) NOT to support
        // this method, so the fan-out never spawns a task + connection lookup
        // only to hit the per-handler capability gate and return empty
        // (capability-prefilter-fanout).
        let incapable = self
            .incapable_virt_servers(
                &preamble.language_name,
                std::iter::once(preamble.resolved.injection_language.as_str()),
                method_name,
            )
            .await;
        self.preamble_to_capable_document_context(preamble, method_name, &incapable)
            .await
    }

    /// [`Self::preamble_to_document_context`] with the servers to drop already
    /// known, so a request over many regions asks the pool once for all.
    async fn preamble_to_capable_document_context(
        &self,
        preamble: PreambleResult,
        method_name: &str,
        incapable: &std::collections::HashSet<String>,
    ) -> Option<DocumentRequestContext> {
        if !self.virt_layer_enabled(&preamble.language_name, method_name) {
            log::debug!(
                "{}: virt layer disabled for {} via layers.aggregation priorities",
                method_name,
                escape_terminal_controls(&preamble.language_name)
            );
            return None;
        }

        let mut configs = self.bridge_configs_for_injection_language(
            &preamble.language_name,
            &preamble.resolved.injection_language,
        );

        if configs.is_empty() {
            log::debug!(
                "No bridge server configured for language: {} (host: {})",
                escape_terminal_controls(&preamble.resolved.injection_language),
                escape_terminal_controls(&preamble.language_name)
            );
            return None;
        }

        if !incapable.is_empty() {
            configs.retain(|c| !incapable.contains(&c.server_name));
            if configs.is_empty() {
                log::debug!(
                    "{}: all configured servers for {} are known-incapable; skipping virt layer",
                    method_name,
                    escape_terminal_controls(&preamble.resolved.injection_language)
                );
                return None;
            }
        }

        // Routing is decided per virtual document. Filter an explicitly
        // suppressed server before fan-out so expected routing choices do not
        // become transport errors in the aggregation layer. The execution
        // guard remains as a defense against a stale decision or a race with
        // routing cleanup.
        if let Ok(host_uri_lsp) = crate::lsp::lsp_impl::url_to_uri(&preamble.uri)
            && let Ok(virtual_uri) = url::Url::parse(
                &crate::lsp::bridge::VirtualDocumentUri::new(
                    &host_uri_lsp,
                    &preamble.resolved.injection_language,
                    &preamble.resolved.region.region_id,
                )
                .to_uri_string(),
            )
        {
            let pool = self.bridge.pool_arc();
            configs.retain(|config| {
                let suppressed = pool
                    .host_routing_by_server(&virtual_uri, &config.server_name)
                    .is_some_and(|enabled| !enabled);
                if suppressed {
                    log::debug!(
                        "{}: routing suppressed server '{}' for virtual document {}",
                        method_name,
                        config.server_name,
                        virtual_uri
                    );
                }
                !suppressed
            });
        }
        if configs.is_empty() {
            return None;
        }

        let agg = self.resolve_aggregation_config(
            &preamble.language_name,
            &preamble.resolved.injection_language,
            method_name,
        );

        let ctx = DocumentRequestContext {
            prepared: None,
            host_revision: Some(crate::lsp::bridge::HostRevision {
                incarnation: preamble.incarnation,
                content_version: preamble.content_version,
            }),
            uri: preamble.uri,
            resolved: preamble.resolved,
            host_text: preamble.host_text,
            superseded: preamble.superseded,
            region_end: Some(preamble.region_end),
            configs,
            upstream_request_id: preamble.upstream_request_id,
            priorities: agg.priorities,
            strategy: agg.strategy,
            max_fan_out: agg.max_fan_out,
            client_progress_token: None,
        };
        prepare_request_context_for(&self.bridge, &preamble.language_name, ctx, method_name)
            .await
            .ok()
            .flatten()
    }

    /// Resolve all aggregation settings (strategy, priorities, max_fan_out) for a
    /// given host language, injection language, and LSP method in a single call.
    ///
    /// Performs one config lookup instead of three, avoiding redundant
    /// `resolve_bridge_language_config` calls when all settings are needed.
    pub(crate) fn resolve_aggregation_config(
        &self,
        host_language: &str,
        injection_language: &str,
        method_name: &str,
    ) -> ResolvedAggregationConfig {
        let settings = self.settings_manager.load_settings();
        resolve_aggregation_config_from_settings(
            &settings,
            host_language,
            injection_language,
            method_name,
        )
    }

    /// Resolve the context for a **host** bridge request
    /// (host-document-bridge): the host language's own servers, gated on the
    /// explicit `bridge._self.enabled = true` opt-in.
    ///
    /// Returns `None` when the document is missing, host bridging is not
    /// opted in, or no configured server lists the host language.
    pub(crate) fn resolve_host_bridge_context(
        &self,
        lsp_uri: &Uri,
        method_name: &str,
    ) -> Option<HostRequestContext> {
        let uri = uri_to_url(lsp_uri).ok()?;
        let language_name = self.document_language(&uri)?;
        self.resolve_host_bridge_context_for_language(lsp_uri, method_name, &language_name)
    }

    /// Resolve host routing for the language chosen by a settled parse snapshot.
    pub(crate) fn resolve_host_bridge_context_for_language(
        &self,
        lsp_uri: &Uri,
        method_name: &str,
        language_name: &str,
    ) -> Option<HostRequestContext> {
        let uri = uri_to_url(lsp_uri).ok()?;
        // Host tier needs only the text, never the parse tree
        // (parse-decoupled-document-lifecycle ADR): read `text_arc()` directly
        // rather than `snapshot()?`, which requires a tree. Otherwise — now that
        // `didChange` clears the tree and reparses off-ingress — every host-bridged
        // request (hover / definition / formatting / will-save / diagnostics) would
        // bail to `None` for the whole reparse window after each edit, even though
        // it forwards the real URI + text verbatim and depends on no tree.
        // Text, lifetime and revision come from ONE store read: separate
        // reads let a close and reopen in between pair the old text with the
        // reopened document's stamps.
        let (text, incarnation, content_version) = {
            let document = self.documents.get(&uri)?;
            (
                document.text_arc(),
                document.incarnation(),
                document.content_version(),
            )
        };

        let settings = self.settings_manager.load_settings();
        let lang_settings = settings.resolve_host_language_settings(language_name)?;
        if !lang_settings.is_host_bridging_enabled() {
            log::debug!(
                "{}: host bridging not opted in for {} (bridge._self.enabled)",
                method_name,
                escape_terminal_controls(language_name)
            );
            return None;
        }

        let configs = self
            .bridge
            .cached_host_configs_for_language(&settings, language_name);
        if configs.is_empty() {
            log::debug!(
                "{}: no host-capable server configured for {}",
                method_name,
                escape_terminal_controls(language_name)
            );
            return None;
        }

        let agg = lang_settings.resolve_host_aggregation(method_name);

        Some(HostRequestContext {
            uri,
            text,
            incarnation,
            content_version,
            language_id: language_name.to_owned(),
            configs,
            priorities: agg.priorities,
            strategy: agg.strategy,
            max_fan_out: agg.max_fan_out,
            upstream_request_id: current_upstream_id(),
        })
    }

    /// Dispatch a host bridge request over a resolved [`HostRequestContext`]:
    /// the upstream `params` are forwarded verbatim (real URI, real
    /// coordinates) and the raw `result` value comes back untranslated.
    pub(crate) async fn host_layer_value_with_ctx(
        &self,
        ctx: &HostRequestContext,
        request_method: &'static str,
        params: serde_json::Value,
    ) -> tower_lsp_server::jsonrpc::Result<Option<serde_json::Value>> {
        let (cancel_rx, _cancel_guard) = self.subscribe_cancel(ctx.upstream_request_id.as_ref());
        let pool = self.bridge.pool_arc();
        let result = crate::lsp::aggregation::server::dispatch_host_preferred(
            ctx,
            pool.clone(),
            move |t| {
                let params = params.clone();
                async move {
                    t.pool
                        .send_host_raw_request(
                            &t.server_name,
                            &t.server_config,
                            &crate::lsp::bridge::HostDocument {
                                uri: &t.uri,
                                language_id: &t.language_id,
                                text: &t.text,
                                revision: Some(t.revision),
                            },
                            request_method,
                            params,
                            t.upstream_id,
                        )
                        .await
                        // This generic raw walk relays the value verbatim; only
                        // codeAction needs the connection the response came from.
                        .map(|raw| raw.map(|raw| raw.value))
                }
            },
            |opt| matches!(opt, Some(v) if !is_empty_host_layer_value(request_method, v)),
            cancel_rx,
        )
        .await;
        // No `unregister_all` here: as a walk arm this future runs
        // concurrently with the virt/native layers under the SAME upstream id
        // (`run_layer_race` sweeps after the whole race), and wiping the
        // registry on this arm's completion would drop a live sibling's
        // cancel registrations. The one non-walk caller
        // (`will_save_wait_until`) sweeps for itself.
        self.host_layer_result(result, ctx, request_method, |value| value)
            .await
    }

    /// Fold a host-layer fan-in result into a handler's return.
    ///
    /// Quieter than [`FanInResult::handle`](crate::lsp::aggregation::server::FanInResult::handle):
    /// an all-empty host layer is the normal outcome whenever virt answers,
    /// and the virt arm already emits the client-visible "no response" LOG —
    /// only real host failures get surfaced here. That deviation is exactly
    /// why this is shared rather than written per handler: every host arm
    /// (the verbatim raw walk above, codeAction, completion, inlayHint) must
    /// quiet the same way, and four hand-copies would drift the moment the
    /// policy moves.
    ///
    /// `on_done` maps the winning fan-in payload to the handler's response —
    /// identity for the arms whose payload already IS the response, and the
    /// hook where a handler post-processes the winner (completion mints its
    /// resolve envelopes there, so only the winner pays for them).
    /// `ctx` is the context the fan-out ran under: a result is surfaced only
    /// while the document is still the lifetime that context read. Each
    /// task discards a reply the downstream synchronized under another
    /// lifetime, but a close and reopen can land after a task finished and
    /// before the fan-in returned (a higher-priority server still pending,
    /// concatenation still draining), and the task's own check compared two
    /// values of the finished request.
    pub(crate) async fn host_layer_result<T, R>(
        &self,
        result: crate::lsp::aggregation::server::FanInResult<T>,
        ctx: &HostRequestContext,
        request_method: &str,
        on_done: impl FnOnce(T) -> Option<R>,
    ) -> tower_lsp_server::jsonrpc::Result<Option<R>> {
        match result {
            crate::lsp::aggregation::server::FanInResult::Done(value) => {
                if !self.host_incarnation_is_current(&ctx.uri, Some(ctx.incarnation)) {
                    log::debug!(
                        target: "kakehashi::bridge",
                        "{request_method} (host): {} was reopened before its result was surfaced; discarding it",
                        ctx.uri
                    );
                    return Ok(None);
                }
                Ok(on_done(value))
            }
            crate::lsp::aggregation::server::FanInResult::NoResult { errors } => {
                if errors > 0 {
                    self.notifier()
                        .log(
                            tower_lsp_server::ls_types::MessageType::WARNING,
                            format!("No {request_method} response from any host bridge server"),
                        )
                        .await;
                }
                Ok(None)
            }
            crate::lsp::aggregation::server::FanInResult::Cancelled => {
                Err(tower_lsp_server::jsonrpc::Error::request_cancelled())
            }
        }
    }

    /// Walk the resolved layer order for a request method
    /// (cross-layer-aggregation, `preferred` semantics): the virt and host
    /// layers fan out **concurrently** ([`race_layers_preferred`]) and the
    /// highest-priority non-empty result wins.
    ///
    /// - `virt` is the handler's existing injection-bridge future, polled
    ///   only when the virt layer is in `priorities`.
    /// - The host layer forwards `raw_params` verbatim
    ///   (host-document-bridge) and maps the raw result via `host_parse`.
    /// - `layer_method` keys `layers.priorities` and the `_self` aggregation
    ///   (e.g. rangeFormatting shares `textDocument/formatting`);
    ///   `request_method` is what goes on the wire and gates capability.
    /// - Native has no contributor for bridged methods.
    ///
    /// A losing in-flight future is dropped; its RAII guards clean up the
    /// response router and cancel subscription, and the request-scoped
    /// [`UpstreamRegistrySweepGuard`] in [`run_layer_race`](Self::run_layer_race)
    /// sweeps any upstream-registry entries the dropped future did not get to
    /// remove itself — on drop, so the sweep also runs when this whole request
    /// is cancelled.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn walk_layers<R>(
        &self,
        lsp_uri: &Uri,
        layer_method: &'static str,
        request_method: &'static str,
        raw_params: serde_json::Value,
        virt: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        host_parse: impl Fn(serde_json::Value) -> Option<R>,
        is_nonempty: impl Fn(&R) -> bool,
    ) -> tower_lsp_server::jsonrpc::Result<Option<R>> {
        // Methods without a native contributor: the native layer completes
        // empty immediately and the walk falls through it.
        self.walk_layers_with_native(
            lsp_uri,
            layer_method,
            request_method,
            raw_params,
            virt,
            std::future::ready(Ok(None)),
            host_parse,
            is_nonempty,
        )
        .await
    }

    /// [`Self::walk_layers`] with a native-layer contributor
    /// (lexical-name-resolution) racing alongside virt and host.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn walk_layers_with_native<R>(
        &self,
        lsp_uri: &Uri,
        layer_method: &'static str,
        request_method: &'static str,
        raw_params: serde_json::Value,
        virt: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        native: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        host_parse: impl Fn(serde_json::Value) -> Option<R>,
        is_nonempty: impl Fn(&R) -> bool,
    ) -> tower_lsp_server::jsonrpc::Result<Option<R>> {
        let host = async {
            match self.resolve_host_bridge_context(lsp_uri, layer_method) {
                Some(ctx) => Ok(self
                    .host_layer_value_with_ctx(&ctx, request_method, raw_params.clone())
                    .await?
                    .and_then(&host_parse)),
                None => Ok(None),
            }
        };

        self.walk_layer_futures(
            lsp_uri,
            layer_method,
            request_method,
            virt,
            host,
            native,
            is_nonempty,
        )
        .await
    }

    /// Race pre-built virt/host/native layer futures under the resolved
    /// layer priorities (cross-layer-aggregation, `preferred` semantics),
    /// with walk-wide cancel subscription and upstream-registry sweep.
    ///
    /// This is the walk core behind [`Self::walk_layers_with_native`];
    /// handlers that need a custom host arm (e.g. codeAction's per-server
    /// title suffixing, which the verbatim raw-value host arm cannot
    /// express) build their own host future and call this directly.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn walk_layer_futures<R>(
        &self,
        lsp_uri: &Uri,
        layer_method: &'static str,
        request_method: &'static str,
        virt: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        host: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        native: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        is_nonempty: impl Fn(&R) -> bool,
    ) -> tower_lsp_server::jsonrpc::Result<Option<R>> {
        self.walk_layer_futures_in_order(
            lsp_uri,
            layer_method,
            request_method,
            virt,
            host,
            native,
            is_nonempty,
        )
        .await
        .0
    }

    /// [`Self::walk_layer_futures`], also handing back the layer order the
    /// walk raced in (empty when it did not run), read from the same
    /// settings snapshot.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn walk_layer_futures_in_order<R>(
        &self,
        lsp_uri: &Uri,
        layer_method: &'static str,
        request_method: &'static str,
        virt: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        host: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        native: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        is_nonempty: impl Fn(&R) -> bool,
    ) -> (
        tower_lsp_server::jsonrpc::Result<Option<R>>,
        Vec<LayerSource>,
    ) {
        let Ok(uri) = uri_to_url(lsp_uri) else {
            log::warn!("Invalid URI in {}: {}", request_method, lsp_uri.as_str());
            return (Ok(None), Vec::new());
        };
        let Some(host_language) = self.document_language(&uri) else {
            return (Ok(None), Vec::new());
        };
        let layer_cfg = self.resolve_layer_config(&host_language, layer_method);
        let result = self
            .run_layer_race(race_layers_preferred(
                &layer_cfg.priorities,
                virt,
                host,
                native,
                is_nonempty,
            ))
            .await;
        (result, layer_cfg.priorities)
    }

    /// Run a pre-built layer race under a walk-wide cancel subscription, then
    /// sweep the upstream registry — shared by [`Self::walk_layer_futures`] and
    /// [`Self::walk_layers_by_strategy`].
    ///
    /// Subscribe for the WHOLE walk before the race runs: the arms' own
    /// subscribe attempts then find the id taken and proceed without a local
    /// receiver (logged at debug), and this select cancels the race — dropping
    /// all in-flight arms — the moment `$/cancelRequest` arrives. Best-effort
    /// gap: between the race's completion and the next request there is no
    /// subscriber; a cancel landing there is only forwarded downstream via the
    /// upstream-request registry.
    pub(crate) async fn run_layer_race<R>(
        &self,
        race: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
    ) -> tower_lsp_server::jsonrpc::Result<Option<R>> {
        let upstream_id = current_upstream_id();
        let (cancel_rx, _cancel_guard) = self.subscribe_cancel(upstream_id.as_ref());
        // RAII: sweep upstream-registry entries a dropped (losing or
        // cancelled) layer future did not get to unregister itself.
        // Idempotent; a completed arm already cleaned up its own. A guard
        // (not a trailing statement) so the sweep also runs if this whole
        // request future is ever dropped mid-race.
        let _sweep = UpstreamRegistrySweepGuard::new(self.bridge.pool_arc(), upstream_id);
        match cancel_rx {
            Some(mut cancel_rx) => {
                tokio::select! {
                    biased;
                    _ = &mut cancel_rx => Err(tower_lsp_server::jsonrpc::Error::request_cancelled()),
                    result = race => result,
                }
            }
            None => race.await,
        }
    }

    /// Cross-layer walk that picks `preferred` (first-wins) vs `concatenated`
    /// (barrier merge in priority order) from the SAME resolved layer config, so
    /// the strategy and priorities can't come from two different settings
    /// snapshots if a reload interleaves. `is_nonempty` gates the preferred race;
    /// `combine` merges the concatenated race; whichever strategy is chosen only
    /// the matching closure is used. Shares the walk-wide cancel subscription +
    /// registry sweep with [`Self::walk_layer_futures`] (#568 PR 7).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn walk_layers_by_strategy<R>(
        &self,
        lsp_uri: &Uri,
        layer_method: &'static str,
        request_method: &'static str,
        virt: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        host: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        native: impl Future<Output = tower_lsp_server::jsonrpc::Result<Option<R>>>,
        is_nonempty: impl Fn(&R) -> bool,
        combine: impl Fn(R, R) -> R,
    ) -> tower_lsp_server::jsonrpc::Result<Option<R>> {
        let Ok(uri) = uri_to_url(lsp_uri) else {
            log::warn!("Invalid URI in {}: {}", request_method, lsp_uri.as_str());
            return Ok(None);
        };
        let Some(host_language) = self.document_language(&uri) else {
            return Ok(None);
        };
        // ONE resolve for both the strategy decision and the priorities passed
        // into the race — no torn read across a concurrent settings reload.
        let layer_cfg = self.resolve_layer_config(&host_language, layer_method);
        match layer_cfg.strategy {
            AggregationStrategy::Preferred => {
                self.run_layer_race(race_layers_preferred(
                    &layer_cfg.priorities,
                    virt,
                    host,
                    native,
                    is_nonempty,
                ))
                .await
            }
            AggregationStrategy::Concatenated => {
                self.run_layer_race(race_layers_concatenated(
                    &layer_cfg.priorities,
                    virt,
                    host,
                    native,
                    combine,
                ))
                .await
            }
        }
    }

    /// Resolve injection context for a bridge endpoint request (all matching servers).
    ///
    /// Delegates to the shared preamble, then looks up ALL bridge server configs
    /// for the injection language. Returns `None` if no configs found.
    pub(crate) async fn resolve_bridge_contexts(
        &self,
        lsp_uri: &Uri,
        position: Position,
        method_name: &str,
    ) -> Option<PositionRequestContext> {
        // Ensure a fresh tree before the (sync) preamble snapshots it: `didChange`
        // now clears the tree and reparses off-ingress, so without this an injection
        // request (hover / definition / completion / …) issued in the reparse window
        // would find `snapshot()` empty and return null after every edit.
        self.ensure_fresh_tree_for_bridge(lsp_uri).await;
        let (preamble, position, _) =
            self.resolve_bridge_preamble(lsp_uri, position, None, method_name)?;
        let incarnation = preamble.incarnation;
        let content_version = preamble.content_version;
        let document = self
            .preamble_to_document_context(preamble, method_name)
            .await?;

        Some(PositionRequestContext {
            document,
            position,
            incarnation,
            content_version,
        })
    }

    /// Wait for / on-demand the document's tree before a sync bridge-preamble
    /// snapshot (shared by the position and range resolvers).
    async fn ensure_fresh_tree_for_bridge(&self, lsp_uri: &Uri) {
        if let Ok(uri) = uri_to_url(lsp_uri) {
            self.ensure_document_parsed(&uri).await;
        }
    }

    /// Resolve injection context for a range-based bridge endpoint request.
    ///
    /// Uses `range.start` to find the injection region, then returns a
    /// [`RangeRequestContext`] with the full range for the handler to use.
    pub(crate) async fn resolve_bridge_contexts_for_range(
        &self,
        lsp_uri: &Uri,
        range: Range,
        method_name: &str,
    ) -> Option<RangeRequestContext> {
        self.ensure_fresh_tree_for_bridge(lsp_uri).await;
        let (preamble, start, end) =
            self.resolve_bridge_preamble(lsp_uri, range.start, Some(range.end), method_name)?;
        let document = self
            .preamble_to_document_context(preamble, method_name)
            .await?;

        // Dispatch must see the same defended endpoints the region was
        // resolved with — this path (color presentations) forwards
        // the range verbatim, with no later clamp. Both endpoints
        // are normalized by the preamble; `max` keeps the range well-formed
        // even for a degenerate all-overlong input.
        let end = end.unwrap_or(range.end);
        let range = Range {
            start,
            end: end.max(start),
        };
        Some(RangeRequestContext { document, range })
    }

    /// Range-overlap variant of [`Self::resolve_bridge_contexts_for_range`]:
    /// bridge EVERY region (document order) that intersects the range and
    /// resolves to bridge server configs, clamping the request range to each
    /// region so coordinate translation stays in-region — a range that merely
    /// starts inside a region can still overshoot its end, and save-time flows
    /// (`editor.codeActionsOnSave`) request with a whole-document range starting
    /// at (0,0), outside any injection. Unconfigured injections (e.g.
    /// `markdown_inline`) contribute nothing but never shadow a configured region
    /// further down. A range spanning several injection fences yields one context
    /// per fence, and the caller merges their results (#628 multi-region). A
    /// range within a single fence returns at most one, unless injections
    /// overlap there.
    pub(crate) async fn resolve_bridge_contexts_for_all_overlapping_regions(
        &self,
        lsp_uri: &Uri,
        range: Range,
        method_name: &str,
    ) -> Vec<RangeRequestContext> {
        // The parse derives no regions then, so each request would resolve
        // them all only to find no server for any.
        if !self
            .settings_manager
            .load_settings()
            .any_bridge_server_runnable()
        {
            return Vec::new();
        }
        self.ensure_fresh_tree_for_bridge(lsp_uri).await;
        self.resolve_all_regions_overlapping_range(lsp_uri, range, method_name)
            .await
    }

    /// Whole-document region scan behind
    /// [`Self::resolve_bridge_contexts_for_all_overlapping_regions`]; the tree is
    /// already fresh (the caller awaited it).
    async fn resolve_all_regions_overlapping_range(
        &self,
        lsp_uri: &Uri,
        range: Range,
        method_name: &str,
    ) -> Vec<RangeRequestContext> {
        let Ok(uri) = uri_to_url(lsp_uri) else {
            return Vec::new();
        };
        // Read before the query, so that regions resolved under newer settings
        // are not taken for this query's.
        let generation = self.cache.semantic_token_generation();
        let Some(snapshot) = self.documents.get(&uri).and_then(|d| d.snapshot()) else {
            return Vec::new();
        };
        let Some(language_name) = self.document_language(&uri) else {
            return Vec::new();
        };
        let Some(injection_query) = self.language.injection_query(&language_name) else {
            return Vec::new();
        };

        // One upstream request ID for the whole scan: every overlapping
        // region's context shares it — with the OTHER layers too, so nothing
        // in the virt walk may wipe the registry for it; `run_layer_race`'s
        // request-wide sweep guard owns the cleanup after all layers finish.
        // Hoisted out of the loop so that shared-ID invariant is explicit and
        // can't drift if this scan is reused under a different request-id scope.
        let upstream_request_id = current_upstream_id();

        let mapper = PositionMapper::new(snapshot.text());
        // The same LSP position defense the single-region preamble applies:
        // an over-long `character` defaults to its line's end; an endpoint
        // whose line does not exist means an invalid range (no regions). This
        // path never goes through `resolve_bridge_preamble`, so without it a
        // raw over-long offset would survive `clamp_range_to_region` (which
        // bounds by the region's ends, not the line's) and reach the
        // downstream server as an invalid virtual coordinate.
        let Some(range) = normalize_range_endpoints(&mapper, range) else {
            return Vec::new();
        };
        // The parse resolved the regions already, normally: running the
        // injection query again would block this worker thread for the whole
        // document. The regions come with the text and tree of `snapshot`, so
        // an edit cannot pair them with another version.
        let regions = snapshot.resolved_regions(generation).unwrap_or_else(|| {
            std::sync::Arc::new(crate::language::InjectionResolver::resolve_all(
                &self.language,
                self.bridge.node_tracker(),
                &uri,
                snapshot.tree(),
                snapshot.text(),
                injection_query.as_ref(),
                snapshot.incarnation(),
            ))
        });

        let touched: Vec<_> = regions
            .iter()
            .filter(|resolved| !method_closed_to(resolved, method_name))
            // Clamp to the region so the translated range is in-region; skip a
            // region the range never touches.
            .filter_map(|resolved| {
                let clamped = clamp_range_to_region(resolved, &range, &mapper)?;
                Some((resolved.clone(), clamped))
            })
            .collect();
        let incapable = self
            .incapable_virt_servers(
                &language_name,
                touched
                    .iter()
                    .map(|(resolved, _)| resolved.injection_language.as_str()),
                method_name,
            )
            .await;

        // Every region's prepare attempt started before any is waited for:
        // the waits in the loop below then share attempts already running,
        // the request waiting about the slowest, not one after another.
        start_prepare_attempts(
            &self.bridge,
            &language_name,
            touched.iter().map(|(resolved, _)| (&uri, resolved)),
        );
        let mut contexts = Vec::new();
        for (resolved, clamped) in touched {
            let preamble = PreambleResult {
                uri: uri.clone(),
                region_end: crate::lsp::bridge::region_host_end(
                    &resolved.virtual_content,
                    &crate::lsp::bridge::RegionOffset::with_per_line_offsets(
                        resolved.region.line_range.start,
                        resolved.line_column_offsets.clone(),
                    ),
                ),
                resolved,
                language_name: language_name.clone(),
                upstream_request_id: upstream_request_id.clone(),
                host_text: snapshot.text_arc(),
                incarnation: snapshot.incarnation(),
                content_version: snapshot.content_version(),
                superseded: snapshot.superseded(),
            };
            // A region that resolves to no bridge config contributes nothing.
            let Some(document) = self
                .preamble_to_capable_document_context(preamble, method_name, &incapable)
                .await
            else {
                continue;
            };
            contexts.push(RangeRequestContext {
                document,
                range: clamped,
            });
        }
        contexts
    }
}

/// Clamp `range` to `resolved`'s injection region for an in-region translated
/// request, or `None` when the region does not intersect the range (or its
/// byte-precise end is unmappable). Pure geometry — no bridge-config lookup, so
/// the async region scan stays focused on config resolution.
fn clamp_range_to_region(
    resolved: &ResolvedInjection,
    range: &Range,
    mapper: &PositionMapper,
) -> Option<Range> {
    let region_start = Position {
        line: resolved.region.line_range.start,
        character: resolved.region.start_column,
    };
    // Byte-precise end: synthesizing (line_range.end, 0) would over-approximate
    // a same-line inline injection through the end of its line, matching ranges
    // entirely after the injected content and clamping to columns outside the
    // virtual document.
    let region_end = mapper.byte_to_position(resolved.region.byte_range.end)?;
    if !range_intersects_region(range, region_start, region_end) {
        return None;
    }
    Some(Range {
        start: range.start.max(region_start),
        end: range.end.min(region_end),
    })
}

/// Position-precise intersection of an LSP request range with an injection
/// region `[region_start, region_end)`. Line-only comparison would bridge a
/// region the range never touches — e.g. a range ending exactly AT the
/// region start, or a same-line range entirely before an inline region's
/// start column. A zero-length (cursor) request counts as inside when the
/// position sits within the region, inclusive of its start.
fn range_intersects_region(range: &Range, region_start: Position, region_end: Position) -> bool {
    if range.start == range.end {
        return region_start <= range.start && range.start < region_end;
    }
    range.start < region_end && region_start < range.end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::settings::{
        AggregationConfig, AggregationStrategy, BridgeLanguageConfig, BridgeServerConfig,
        LanguageSettings,
    };

    /// A prepared map whose text its peer can fail, and the handle that
    /// revokes it.
    fn revocable_map() -> (
        std::sync::Arc<crate::lsp::bridge::PreparedMap>,
        std::sync::Arc<crate::lsp::bridge::Revocation>,
    ) {
        use crate::lsp::bridge::{VirtualLayout, apply_prepare_result};
        let answer = serde_json::from_value(serde_json::json!({"segments": [{
            "type": "content", "changes": [{
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}},
                "newText": ""
            }]
        }]}))
        .unwrap();
        let mut prepared =
            apply_prepare_result("  red\n", &VirtualLayout::single("  red\n"), Some(answer))
                .unwrap();
        let revocation = std::sync::Arc::new(crate::lsp::bridge::Revocation::default());
        std::sync::Arc::get_mut(&mut prepared.map)
            .unwrap()
            .set_revocation(std::sync::Arc::clone(&revocation));
        (prepared.map, revocation)
    }

    fn revision(
        incarnation: u64,
        content_version: u64,
    ) -> Option<crate::lsp::bridge::HostRevision> {
        Some(crate::lsp::bridge::HostRevision {
            incarnation,
            content_version,
        })
    }

    /// An answer is current, at once, while the host is still the revision
    /// its request read and its map is unrevoked, whatever the lifecycle
    /// pass is doing with the region meanwhile: its edits were mapped
    /// through the request's own map for the request's own text, which the
    /// host still is. The judgement reads the host's revision and the map,
    /// and nothing of the pool: not whether the request's edit settled, nor
    /// a hold, nor the text recorded for the region.
    #[test]
    fn an_answer_is_current_while_the_host_is_the_revision_its_request_read() {
        let (map, revocation) = revocable_map();
        let answer = Sourced::prepared_for_test((), &map, 1, 1);
        assert_eq!(answer.verdict(revision(1, 1)), Verdict::Current);
        assert!(answer.still_current(|| revision(1, 1)));
        // Edited since, above the region or in it: the host coordinates its
        // edits were translated to moved.
        assert_eq!(answer.verdict(revision(1, 2)), Verdict::Moved);
        // Closed and reopened, though the reopened document's content
        // version came back to the number read: another document.
        assert_eq!(answer.verdict(revision(2, 1)), Verdict::Moved);
        // Closed.
        assert_eq!(answer.verdict(None), Verdict::Moved);
        assert!(!answer.still_current(|| None));
        // Its peer failed the text it prepared: read through no more, the
        // host unmoved.
        revocation.revoke(u64::MAX);
        assert_eq!(answer.verdict(revision(1, 1)), Verdict::Stale);
        // Moved all the same once the host is edited.
        assert_eq!(answer.verdict(revision(1, 2)), Verdict::Moved);
        // An answer through no map reads nothing.
        assert!(Sourced::unprepared(()).still_current(|| unreachable!()));
        assert_eq!(Sourced::unprepared(()).verdict(None), Verdict::Current);
    }

    /// Every region of an answer must be current: the host moved, they all
    /// did; unmoved, one stale region makes the answer stale. The host is
    /// read once, and only for an answer mapped through a prepared region.
    #[test]
    fn an_answer_is_current_only_when_every_region_is() {
        let (first, _) = revocable_map();
        let (second, revocation) = revocable_map();
        let sources = [
            Sourced::unprepared(()),
            Sourced::prepared_for_test((), &first, 1, 0),
            Sourced::prepared_for_test((), &second, 1, 0),
        ];
        let reads = std::cell::Cell::new(0);
        let now = |version| {
            reads.set(reads.get() + 1);
            revision(1, version)
        };
        assert_eq!(sources_verdict(|| now(0), sources.iter()), Verdict::Current);
        assert_eq!(reads.get(), 1);
        revocation.revoke(u64::MAX);
        assert_eq!(sources_verdict(|| now(0), sources.iter()), Verdict::Stale);
        assert_eq!(sources_verdict(|| now(1), sources.iter()), Verdict::Moved);
        assert_eq!(
            sources_verdict(|| unreachable!(), sources[..1].iter()),
            Verdict::Current
        );
        assert_eq!(
            sources_verdict(|| unreachable!(), std::iter::empty::<&Sourced<()>>()),
            Verdict::Current
        );
    }

    /// A region's answer carries the revision its handler read before the
    /// text: read under one lifetime and resolved in the next (the host
    /// closed and reopened meanwhile), it is never the reopened document's,
    /// whatever content version that one comes back to. One read from no
    /// host document is never current.
    #[test]
    fn a_regions_answer_is_stamped_with_the_revision_its_handler_read() {
        use crate::lsp::bridge::HostRevision;
        let (map, _) = revocable_map();
        let ctx = DocumentRequestContext {
            superseded: crate::cancel::CancelToken::default(),
            prepared: Some(std::sync::Arc::clone(&map)),
            host_revision: None,
            uri: Url::parse("file:///test/reopened-mid-request.md").unwrap(),
            resolved: crate::language::injection::ResolvedInjection {
                region: crate::language::injection::CacheableInjectionRegion {
                    language: "lua".to_string(),
                    byte_range: 0..6,
                    line_range: 0..1,
                    start_column: 0,
                    region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
                    content_hash: 0,
                },
                injection_language: "lua".to_string(),
                virtual_content: "red\n".to_string(),
                line_column_offsets: vec![0],
                contiguous: true,
                gaps: Default::default(),
            },
            host_text: "a\n".into(),
            region_end: None,
            configs: Vec::new(),
            upstream_request_id: None,
            priorities: vec!["*".to_string()],
            strategy: AggregationStrategy::Preferred,
            max_fan_out: None,
            client_progress_token: None,
        };
        let answer_read_under = |incarnation| {
            Sourced::from_region(
                &ctx,
                (),
                Some(HostRevision {
                    incarnation,
                    content_version: 3,
                }),
            )
        };
        assert!(
            answer_read_under(2).still_current(|| revision(2, 3)),
            "read under the lifetime it resolved in"
        );
        assert!(!answer_read_under(1).still_current(|| revision(2, 3)));
        assert_eq!(
            Sourced::from_region(&ctx, (), None).verdict(revision(2, 3)),
            Verdict::Stale
        );
        // An unprepared region's answer carries no map: nothing is read.
        let unprepared = DocumentRequestContext {
            prepared: None,
            host_revision: None,
            ..ctx
        };
        assert!(Sourced::from_region(&unprepared, (), None).still_current(|| unreachable!()));
    }

    /// A Kakehashi over a preparing pool whose markdown lua documents have
    /// one candidate, and a region of it no lifecycle pass looked up.
    fn kakehashi_with_an_unlooked_region() -> (
        tower_lsp_server::LspService<crate::lsp::lsp_impl::Kakehashi>,
        crate::language::injection::ResolvedInjection,
        Url,
    ) {
        let pool = std::sync::Arc::new(crate::lsp::bridge::LanguageServerPool::preparing());
        let (service, _socket) = tower_lsp_server::LspService::new(|client| {
            crate::lsp::lsp_impl::Kakehashi::with_cancel_forwarder(
                client,
                std::sync::Arc::clone(&pool),
                crate::lsp::CancelForwarder::new(std::sync::Arc::clone(&pool)),
            )
        });
        let settings = std::sync::Arc::new(crate::config::WorkspaceSettings {
            auto_install: false,
            language_servers: [(
                "peer".to_string(),
                crate::lsp::bridge::test_helpers::devnull_config_for_language("lua"),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });
        service.inner().bridge.prepare_settings_changed(&settings);
        let resolved = crate::language::injection::ResolvedInjection {
            region: crate::language::injection::CacheableInjectionRegion {
                language: "lua".to_string(),
                byte_range: 0..1,
                line_range: 0..1,
                start_column: 0,
                region_id: "01J0000000000000000000000A".to_string(),
                content_hash: 0,
            },
            injection_language: "lua".to_string(),
            virtual_content: "  a".to_string(),
            line_column_offsets: vec![0],
            contiguous: true,
            gaps: Default::default(),
        };
        (
            service,
            resolved,
            Url::parse("file:///test/unlooked.md").unwrap(),
        )
    }

    /// Answer the region's current text with `answer`, as a request's
    /// attempt would — the lifecycle pass still holds nothing.
    fn answer(
        server: &crate::lsp::lsp_impl::Kakehashi,
        uri: &Url,
        resolved: &crate::language::injection::ResolvedInjection,
        answer: crate::lsp::bridge::PrepareAnswer,
    ) {
        answer_held(server, uri, resolved, answer, false);
        // The lifecycle pass neither prepares the region's document nor
        // holds it back for its peer.
        assert!(
            !server
                .bridge
                .prepare_region(
                    uri,
                    &resolved.injection_language,
                    &resolved.region.region_id,
                )
                .prepared
        );
    }

    /// [`answer`], the lifecycle pass holding the document on it when
    /// `held`.
    fn answer_held(
        server: &crate::lsp::lsp_impl::Kakehashi,
        uri: &Url,
        resolved: &crate::language::injection::ResolvedInjection,
        answer: crate::lsp::bridge::PrepareAnswer,
        held: bool,
    ) {
        let target = server.bridge.prepare_target("markdown", "lua").unwrap();
        server.bridge.answer_prepare_for_test(
            &target,
            crate::lsp::bridge::PrepareInput {
                host_uri: uri,
                host_language: "markdown",
                injection_language: "lua",
                region_id: &resolved.region.region_id,
                virtual_text: &resolved.virtual_content,
                gaps: &resolved.gaps,
            },
            answer,
            held,
        );
    }

    fn dedented() -> crate::lsp::bridge::PrepareAnswer {
        let answer = serde_json::from_value(serde_json::json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        crate::lsp::bridge::PrepareAnswer::Prepared(std::sync::Arc::new(
            crate::lsp::bridge::apply_prepare_result(
                "  a",
                &crate::lsp::bridge::VirtualLayout::single("  a"),
                Some(answer),
            )
            .unwrap(),
        ))
    }

    /// An edit method on a contiguous region the lifecycle pass has not
    /// looked up yet stays open once its answer is in, its context prepared:
    /// every one maps its edits back.
    #[tokio::test]
    async fn an_answer_in_before_the_lifecycle_pass_looks_prepares_edit_methods() {
        let (service, resolved, uri) = kakehashi_with_an_unlooked_region();
        let server = service.inner();
        answer(server, &uri, &resolved, dedented());

        let ctx = || DocumentRequestContext {
            superseded: crate::cancel::CancelToken::default(),
            prepared: None,
            host_revision: None,
            uri: uri.clone(),
            resolved: resolved.clone(),
            host_text: "".into(),
            region_end: None,
            configs: Vec::new(),
            upstream_request_id: None,
            priorities: vec!["*".to_string()],
            strategy: AggregationStrategy::Preferred,
            max_fan_out: None,
            client_progress_token: None,
        };
        let for_method = |method| async move {
            prepare_request_context_for(&server.bridge, "markdown", ctx(), method)
                .await
                .ok()
                .flatten()
        };
        for method in [
            "textDocument/codeAction",
            "textDocument/rename",
            "textDocument/inlayHint",
            "textDocument/completion",
            "textDocument/formatting",
            "textDocument/rangeFormatting",
        ] {
            let open = for_method(method)
                .await
                .unwrap_or_else(|| panic!("{method} stays open"));
            assert!(open.prepared.is_some());
            assert_eq!(open.resolved.virtual_content, "a");
        }
    }

    /// Several regions of one request whose peer never answers: their
    /// attempts all started before the first is waited for, the request
    /// waits about as long as for one region, not one wait per region.
    #[tokio::test(start_paused = true)]
    async fn a_request_waits_for_its_regions_prepare_attempts_together() {
        let waited = |count: usize| async move {
            let (service, first, uri) = kakehashi_with_an_unlooked_region();
            let server = service.inner();
            server.bridge.pool().record_prepare_advertisement(
                &crate::lsp::bridge::ConnectionKey::for_server("peer"),
                true,
            );
            let regions: Vec<_> = (0..count)
                .map(|index| {
                    let mut resolved = first.clone();
                    resolved.region.region_id = format!("01J000000000000000000000{index}B");
                    resolved.virtual_content = format!("  a{index}");
                    resolved
                })
                .collect();
            let start = tokio::time::Instant::now();
            start_prepare_attempts(
                &server.bridge,
                "markdown",
                regions.iter().map(|resolved| (&uri, resolved)),
            );
            for resolved in &regions {
                let _ = prepare_request_context_for(
                    &server.bridge,
                    "markdown",
                    formatting_ctx(&uri, resolved),
                    "textDocument/formatting",
                )
                .await;
            }
            start.elapsed()
        };
        let one = waited(1).await;
        let three = waited(3).await;
        assert!(
            three < one + std::time::Duration::from_secs(1),
            "one region {one:?}, three {three:?}"
        );
    }

    /// A context for `resolved` of `uri` as the formatting fan-out builds
    /// one.
    fn formatting_ctx(
        uri: &Url,
        resolved: &crate::language::injection::ResolvedInjection,
    ) -> DocumentRequestContext {
        DocumentRequestContext {
            superseded: crate::cancel::CancelToken::default(),
            prepared: None,
            host_revision: None,
            uri: uri.clone(),
            resolved: resolved.clone(),
            host_text: "".into(),
            region_end: None,
            configs: Vec::new(),
            upstream_request_id: None,
            priorities: vec!["*".to_string()],
            strategy: AggregationStrategy::Preferred,
            max_fan_out: None,
            client_progress_token: None,
        }
    }

    /// A region the lifecycle pass holds on an unusable answer is not
    /// bridged: formatting tells it apart from a closed one, as a failure.
    #[tokio::test]
    async fn a_region_its_peer_failed_is_unprepared_for_edit_methods() {
        let (service, resolved, uri) = kakehashi_with_an_unlooked_region();
        let server = service.inner();
        answer_held(
            server,
            &uri,
            &resolved,
            crate::lsp::bridge::PrepareAnswer::Unusable,
            true,
        );
        assert!(matches!(
            prepare_request_context(&server.bridge, "markdown", formatting_ctx(&uri, &resolved))
                .await,
            Err(crate::lsp::bridge::PrepareMiss::Failed)
        ));
    }

    /// Formatting is answered for the text being formatted: an unusable
    /// answer the lifecycle pass holds the document on, for an older text,
    /// does not make a text answered as is unprepared.
    #[tokio::test]
    async fn formatting_is_answered_for_the_text_being_formatted() {
        let (service, older, uri) = kakehashi_with_an_unlooked_region();
        let server = service.inner();
        answer_held(
            server,
            &uri,
            &older,
            crate::lsp::bridge::PrepareAnswer::Unusable,
            true,
        );
        let mut current = older.clone();
        current.virtual_content = "b".to_string();
        answer_held(
            server,
            &uri,
            &current,
            crate::lsp::bridge::PrepareAnswer::AsIs,
            false,
        );
        let ctx =
            prepare_request_context(&server.bridge, "markdown", formatting_ctx(&uri, &current))
                .await
                .expect("answered as is");
        assert!(ctx.prepared.is_none());
    }

    #[tokio::test]
    async fn an_answer_sending_the_document_as_is_keeps_edit_methods_open() {
        let (service, resolved, uri) = kakehashi_with_an_unlooked_region();
        let server = service.inner();
        answer(
            server,
            &uri,
            &resolved,
            crate::lsp::bridge::PrepareAnswer::AsIs,
        );
        for method in ["textDocument/rename", "textDocument/formatting"] {
            let ctx = prepare_request_context_for(
                &server.bridge,
                "markdown",
                formatting_ctx(&uri, &resolved),
                method,
            )
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| panic!("a document sent as is takes {method}"));
            assert!(ctx.prepared.is_none());
        }
    }

    #[test]
    fn a_contiguous_prepared_document_is_open_to_every_edit_method() {
        let mut resolved = crate::language::injection::ResolvedInjection {
            region: crate::language::injection::CacheableInjectionRegion {
                language: "lua".to_string(),
                byte_range: 0..1,
                line_range: 0..1,
                start_column: 0,
                region_id: String::new(),
                content_hash: 0,
            },
            injection_language: "lua".to_string(),
            virtual_content: String::new(),
            line_column_offsets: vec![],
            contiguous: true,
            gaps: Default::default(),
        };
        for method in [
            "textDocument/codeAction",
            "textDocument/inlayHint",
            "textDocument/colorPresentation",
            "textDocument/completion",
            "textDocument/formatting",
            "textDocument/rangeFormatting",
            "textDocument/onTypeFormatting",
            "textDocument/prepareRename",
            "textDocument/rename",
            "textDocument/linkedEditingRange",
        ] {
            assert!(!method_closed_to(&resolved, method), "{method}");
        }
        assert!(!method_closed_to(&resolved, "textDocument/hover"));
        resolved.contiguous = false;
        assert!(method_closed_to(&resolved, "textDocument/inlayHint"));
    }

    /// The carriers mapping edits back through a prepared map open on
    /// contiguous regions only: a noncontiguous one, whose map has gaps
    /// (where `map_edits`' indentation is not exact in every shape), never
    /// reaches it, prepared or not.
    #[test]
    fn edit_carriers_mapping_prepared_edits_stay_closed_to_noncontiguous_regions() {
        let resolved = crate::language::injection::ResolvedInjection {
            region: crate::language::injection::CacheableInjectionRegion {
                language: "lua".to_string(),
                byte_range: 0..1,
                line_range: 0..1,
                start_column: 0,
                region_id: String::new(),
                content_hash: 0,
            },
            injection_language: "lua".to_string(),
            virtual_content: String::new(),
            line_column_offsets: vec![],
            contiguous: false,
            gaps: Default::default(),
        };
        for method in [
            "textDocument/codeAction",
            "textDocument/completion",
            "textDocument/inlayHint",
            "textDocument/colorPresentation",
            "textDocument/formatting",
            "textDocument/linkedEditingRange",
            "textDocument/onTypeFormatting",
            "textDocument/prepareRename",
            "textDocument/rangeFormatting",
            "textDocument/rename",
        ] {
            assert!(method_closed_to(&resolved, method), "{method}");
        }
    }

    #[tokio::test]
    async fn host_resolve_snapshot_keeps_language_and_text_together_during_edits() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let server = service.inner();
        let registry = server.language.language_registry_for_parallel();
        registry.register("python".into(), tree_sitter_python::LANGUAGE.into());
        registry.register("bash".into(), tree_sitter_bash::LANGUAGE.into());
        let uri = url::Url::parse("file:///script").unwrap();
        let texts = [
            "#!/usr/bin/env python\nprint(1)\n",
            "#!/usr/bin/env bash\necho 1\n",
        ];
        server
            .documents
            .insert(uri.clone(), texts[0].into(), Some("plaintext".into()), None);
        let barrier = std::sync::Barrier::new(2);
        let mut mismatches = 0;
        // Coordinate each edit/read race without sleeps; either revision is
        // valid, but language and text must always describe the same one.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for index in 0..2000 {
                    barrier.wait();
                    server
                        .documents
                        .update_document(uri.clone(), texts[index % 2].into(), None);
                    barrier.wait();
                }
            });
            for _ in 0..2000 {
                barrier.wait();
                let snapshot = server.host_resolve_snapshot(&uri);
                barrier.wait();
                match snapshot {
                    Some(snapshot) => {
                        let expected = if snapshot.text.as_ref() == texts[0] {
                            "python"
                        } else {
                            "bash"
                        };
                        mismatches += usize::from(snapshot.language_id != expected);
                    }
                    None => mismatches += 1,
                }
            }
        });
        assert_eq!(
            mismatches, 0,
            "language must be detected from the captured text"
        );
    }

    fn pos(line: u32, character: u32) -> Position {
        Position { line, character }
    }

    fn concat_vec(mut a: Vec<i32>, b: Vec<i32>) -> Vec<i32> {
        a.extend(b);
        a
    }

    #[tokio::test]
    async fn concatenated_merges_all_layers_in_priority_order() {
        use std::future::ready;
        let r = race_layers_concatenated(
            &[LayerSource::Virt, LayerSource::Host, LayerSource::Native],
            ready(Ok(Some(vec![1]))),
            ready(Ok(Some(vec![2]))),
            ready(Ok(None)),
            concat_vec,
        )
        .await
        .unwrap();
        assert_eq!(
            r,
            Some(vec![1, 2]),
            "both non-empty layers appear, in order"
        );
    }

    #[tokio::test]
    async fn concatenated_order_follows_priorities_not_argument_order() {
        use std::future::ready;
        // Priorities put host BEFORE virt, so host's items lead even though virt
        // is the first argument — proves ordering is by priority, not position.
        let r = race_layers_concatenated(
            &[LayerSource::Host, LayerSource::Virt],
            ready(Ok(Some(vec![1]))), // virt
            ready(Ok(Some(vec![2]))), // host
            ready(Ok(None)),
            concat_vec,
        )
        .await
        .unwrap();
        assert_eq!(r, Some(vec![2, 1]));
    }

    #[tokio::test]
    async fn concatenated_drops_a_layer_absent_from_priorities() {
        use std::future::ready;
        // Only virt is in priorities; host's non-empty result is excluded.
        let r = race_layers_concatenated(
            &[LayerSource::Virt],
            ready(Ok(Some(vec![1]))),
            ready(Ok(Some(vec![99]))),
            ready(Ok(None)),
            concat_vec,
        )
        .await
        .unwrap();
        assert_eq!(r, Some(vec![1]));
    }

    #[tokio::test]
    async fn concatenated_all_empty_is_none() {
        use std::future::ready;
        let r = race_layers_concatenated(
            &[LayerSource::Virt, LayerSource::Host, LayerSource::Native],
            ready(Ok(None::<Vec<i32>>)),
            ready(Ok(None)),
            ready(Ok(None)),
            concat_vec,
        )
        .await
        .unwrap();
        assert_eq!(r, None);
    }

    #[test]
    fn range_intersection_is_position_precise() {
        // Fenced region: content [(3,0), (4,0)).
        let (rs, re) = (pos(3, 0), pos(4, 0));
        let range = |s: Position, e: Position| Range { start: s, end: e };

        // Overlapping and containing ranges intersect.
        assert!(range_intersects_region(
            &range(pos(0, 0), pos(5, 0)),
            rs,
            re
        ));
        assert!(range_intersects_region(
            &range(pos(3, 1), pos(3, 5)),
            rs,
            re
        ));
        // Ending exactly AT the region start does not touch it.
        assert!(!range_intersects_region(
            &range(pos(0, 0), pos(3, 0)),
            rs,
            re
        ));
        // Starting at the exclusive region end does not touch it.
        assert!(!range_intersects_region(
            &range(pos(4, 0), pos(5, 0)),
            rs,
            re
        ));

        // Cursor (zero-length) requests: inclusive start, exclusive end.
        assert!(range_intersects_region(
            &range(pos(3, 0), pos(3, 0)),
            rs,
            re
        ));
        assert!(!range_intersects_region(
            &range(pos(4, 0), pos(4, 0)),
            rs,
            re
        ));

        // Inline region starting mid-line: a same-line range entirely
        // before the start column must not match.
        let (rs, re) = (pos(3, 5), pos(4, 0));
        assert!(!range_intersects_region(
            &range(pos(3, 0), pos(3, 2)),
            rs,
            re
        ));
        assert!(range_intersects_region(
            &range(pos(3, 0), pos(3, 6)),
            rs,
            re
        ));
    }
    use std::collections::HashMap;

    fn settings_with(languages: HashMap<String, LanguageSettings>) -> WorkspaceSettings {
        WorkspaceSettings {
            search_paths: Vec::new(),
            languages,
            capture_mappings: Default::default(),
            auto_install: false,
            diagnostics_debounce_ms: crate::config::settings::DEFAULT_DEBOUNCE_MS,
            features: Default::default(),
            language_servers: HashMap::new(),
        }
    }

    fn lang_settings(bridge: HashMap<String, BridgeLanguageConfig>) -> LanguageSettings {
        LanguageSettings {
            bridge: Some(bridge),
            ..Default::default()
        }
    }

    /// A server that says nothing about `cmd` — the spelling that inherits, and
    /// the only one this warning is about.
    fn cmd_unspecified() -> crate::config::settings::BridgeServerConfig {
        crate::config::settings::BridgeServerConfig {
            cmd: None,
            ..server(&[])
        }
    }

    /// A server that writes `cmd` explicitly — an empty slice means "this
    /// server has no command", which no longer inherits the wildcard's.
    fn server(cmd: &[&str]) -> crate::config::settings::BridgeServerConfig {
        crate::config::settings::BridgeServerConfig {
            cmd: Some(cmd.iter().map(|s| s.to_string()).collect()),
            languages: Some(vec!["lua".to_string()]),
            initialization_options: None,
            workspace_markers: None,
            on_type_formatting_triggers: None,
            prefer_shared_instance: None,
            force_start: None,
            enabled: None,
            settings: None,
        }
    }

    /// A `forceStart` warm-up connects at the client root, because with no
    /// document there is no marker to walk. A server that resolves marker
    /// roots therefore serves its documents from other connections entirely,
    /// and the warmed process is pure cost — worth saying at config load,
    /// since nothing later will make it visible.
    #[test]
    fn bypassed_force_start_flags_only_the_warm_ups_documents_will_not_use() {
        let warmed = |mutate: fn(&mut crate::config::settings::BridgeServerConfig)| {
            let mut config = server(&["lua-language-server"]);
            config.force_start = Some(true);
            mutate(&mut config);
            config
        };

        let mut settings = settings_with(HashMap::new());
        settings.language_servers = HashMap::from([
            // Marker-rooted, serves a language: documents bypass the warm-up.
            ("bypassed".to_string(), warmed(|_| {})),
            // Every document joins the one shared connection.
            (
                "shared".to_string(),
                warmed(|c| c.prefer_shared_instance = Some(true)),
            ),
            // No document routes to it at all — the policy-server pattern,
            // which is the whole point of the flag.
            (
                "policy".to_string(),
                warmed(|c| c.languages = Some(Vec::new())),
            ),
            // Marker search disabled: its documents fall back to the same
            // client root the warm-up used, so they DO reuse the connection.
            (
                "marker-less".to_string(),
                warmed(|c| c.workspace_markers = Some(Vec::new())),
            ),
            // Configured-looking but equally rootless: an empty group names
            // nothing to search for, so it resolves no root either.
            (
                "empty-group".to_string(),
                warmed(|c| {
                    c.workspace_markers =
                        Some(vec![crate::config::settings::RootMarker::Group(Vec::new())])
                }),
            ),
            // Not warmed at all.
            ("lazy".to_string(), server(&["lua-language-server"])),
            // Warmed but unspawnable: already covered by its own warning, and
            // naming it twice would just be noise.
            ("disabled".to_string(), warmed(|c| c.enabled = Some(false))),
        ]);

        assert_eq!(
            bypassed_force_start_servers(&settings),
            vec!["bypassed".to_string()]
        );
        let message = format_bypassed_force_start_warning(&bypassed_force_start_servers(&settings))
            .expect("a flagged server produces a warning");
        assert!(message.contains("bypassed"), "{message}");
        assert!(
            format_bypassed_force_start_warning(&[]).is_none(),
            "nothing to say means no notification at all"
        );
    }

    /// The flag inherits from the wildcard like every other field, so the
    /// advisory has to resolve it the same way — a blanket
    /// `languageServers._.forceStart` is exactly the shape that warms a fleet
    /// of processes most documents bypass.
    #[test]
    fn bypassed_force_start_resolves_the_wildcard() {
        let mut settings = settings_with(HashMap::new());
        let mut opted_out = server(&["lua-language-server"]);
        opted_out.force_start = Some(false);
        settings.language_servers = HashMap::from([
            ("_".to_string(), {
                let mut wildcard = cmd_unspecified();
                wildcard.force_start = Some(true);
                wildcard
            }),
            ("inheritor".to_string(), server(&["lua-language-server"])),
            ("opted-out".to_string(), opted_out),
        ]);

        assert_eq!(
            bypassed_force_start_servers(&settings),
            vec!["inheritor".to_string()],
            "the wildcard opt-in reaches a server that said nothing, and an \
             explicit false still outranks it"
        );
    }

    #[test]
    fn unspawnable_language_servers_flags_empty_cmd_but_not_wildcard() {
        let mut settings = settings_with(HashMap::new());
        settings.language_servers = HashMap::from([
            ("_".to_string(), cmd_unspecified()), // defaults-only entry: never flagged
            ("good".to_string(), server(&["lua-language-server"])),
            ("broken".to_string(), cmd_unspecified()),
            ("also-broken".to_string(), cmd_unspecified()),
        ]);

        assert_eq!(
            unspawnable_language_servers(&settings),
            vec!["also-broken".to_string(), "broken".to_string()],
        );
    }

    #[test]
    fn unspawnable_language_servers_honors_cmd_inherited_from_wildcard() {
        let mut settings = settings_with(HashMap::new());
        let mut inherits_cmd = server(&[]);
        // Omitted, not empty: that is what inherits.
        inherits_cmd.cmd = None;
        settings.language_servers = HashMap::from([
            ("_".to_string(), server(&["shared-ls", "--stdio"])),
            ("inherits-cmd".to_string(), inherits_cmd),
        ]);

        assert!(
            unspawnable_language_servers(&settings).is_empty(),
            "cmd supplied by the '_' wildcard makes the entry spawnable"
        );
    }

    #[test]
    fn unspawnable_language_servers_excludes_an_explicitly_empty_cmd() {
        let mut settings = settings_with(HashMap::new());
        settings.language_servers = HashMap::from([
            ("_".to_string(), server(&["shared-ls", "--stdio"])),
            ("declines".to_string(), server(&[])),
        ]);

        assert!(
            unspawnable_language_servers(&settings).is_empty(),
            "`cmd = []` states that the entry has none — a deliberate choice, \
             like `enabled = false`, not the omission this warning surfaces"
        );
    }

    #[test]
    fn unspawnable_language_servers_excludes_deliberately_disabled_servers() {
        // A server with `enabled: false` is a deliberate user opt-out, not a
        // misconfiguration — it must not be flagged alongside genuinely
        // broken (empty-cmd) entries.
        let mut settings = settings_with(HashMap::new());
        let mut disabled = server(&["lua-language-server"]);
        disabled.enabled = Some(false);
        settings.language_servers = HashMap::from([
            ("_".to_string(), cmd_unspecified()),
            ("disabled".to_string(), disabled),
            ("broken".to_string(), cmd_unspecified()),
        ]);

        assert_eq!(
            unspawnable_language_servers(&settings),
            vec!["broken".to_string()],
            "a deliberately disabled server is not an unspawnable misconfiguration"
        );
    }

    #[test]
    fn unspawnable_language_servers_excludes_disabled_server_with_empty_cmd() {
        // The meaningful case: a server disabled AND left with no cmd (e.g.
        // a placeholder entry the user hasn't filled in yet, or one they
        // turned off without deleting). Must not be flagged either.
        let mut settings = settings_with(HashMap::new());
        let mut disabled = cmd_unspecified();
        disabled.enabled = Some(false);
        settings.language_servers = HashMap::from([
            ("_".to_string(), cmd_unspecified()),
            ("disabled".to_string(), disabled),
            ("broken".to_string(), cmd_unspecified()),
        ]);

        assert_eq!(
            unspawnable_language_servers(&settings),
            vec!["broken".to_string()],
            "a disabled server with an empty cmd is an intentional no-op, not a misconfiguration"
        );
    }

    #[test]
    fn format_unspawnable_servers_warning_lists_names_or_is_silent() {
        assert_eq!(format_unspawnable_servers_warning(&[]), None);
        let msg = format_unspawnable_servers_warning(&["broken".to_string()])
            .expect("non-empty list warns");
        assert!(msg.contains("broken"), "warning names the server: {msg}");
        assert!(msg.contains("cmd"), "warning explains the cause: {msg}");
    }

    fn bridge_cfg_with_aggregation(
        method: &str,
        strategy: AggregationStrategy,
    ) -> BridgeLanguageConfig {
        let mut agg = HashMap::new();
        agg.insert(
            method.to_string(),
            AggregationConfig {
                priorities: None,
                strategy: Some(strategy),
                max_fan_out: None,
                ..Default::default()
            },
        );
        BridgeLanguageConfig {
            enabled: None,
            aggregation: Some(agg),
        }
    }

    // ==========================================================================
    // is_empty_layer_value (host-layer fan-in emptiness)
    // ==========================================================================

    #[test]
    fn empty_layer_value_recognizes_null_and_empty_array() {
        assert!(is_empty_layer_value(&serde_json::Value::Null));
        assert!(is_empty_layer_value(&serde_json::json!([])));
        assert!(!is_empty_layer_value(&serde_json::json!([1])));
    }

    #[test]
    fn empty_layer_value_recognizes_object_shaped_empties() {
        // CompletionList / SignatureHelp / LinkedEditingRanges with empty
        // canonical lists are "empty but valid" — they must not win the
        // host fan-in over a server with actual results.
        assert!(is_empty_layer_value(&serde_json::json!({
            "isIncomplete": false, "items": []
        })));
        assert!(is_empty_layer_value(
            &serde_json::json!({ "signatures": [] })
        ));
        assert!(is_empty_layer_value(&serde_json::json!({ "ranges": [] })));
        assert!(!is_empty_layer_value(&serde_json::json!({
            "isIncomplete": false, "items": [{ "label": "x" }]
        })));
    }

    #[test]
    fn empty_layer_value_recognizes_empty_workspace_edits() {
        assert!(is_empty_layer_value(&serde_json::json!({ "changes": {} })));
        assert!(is_empty_layer_value(&serde_json::json!({
            "changes": {
                "file:///test.md": []
            }
        })));
        assert!(is_empty_layer_value(&serde_json::json!({
            "documentChanges": []
        })));
        assert!(is_empty_layer_value(&serde_json::json!({
            "changeAnnotations": {
                "rename": { "label": "rename symbol" }
            }
        })));
    }

    #[test]
    fn empty_layer_value_treats_workspace_edits_with_effect_as_results() {
        assert!(!is_empty_layer_value(&serde_json::json!({
            "changes": {
                "file:///test.md": [{
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 1 }
                    },
                    "newText": "x"
                }]
            }
        })));
        assert!(!is_empty_layer_value(&serde_json::json!({
            "documentChanges": [{
                "kind": "rename",
                "oldUri": "file:///old.md",
                "newUri": "file:///new.md"
            }]
        })));
    }

    #[test]
    fn host_layer_rename_treats_bare_empty_workspace_edit_as_empty() {
        assert!(is_empty_host_layer_value(
            "textDocument/rename",
            &serde_json::json!({})
        ));
        assert!(is_empty_host_layer_value(
            "textDocument/rename",
            &serde_json::json!({
                "changeAnnotations": {
                    "rename": { "label": "rename symbol" }
                }
            })
        ));
    }

    #[test]
    fn host_layer_non_rename_keeps_bare_object_as_result() {
        assert!(!is_empty_host_layer_value(
            "textDocument/hover",
            &serde_json::json!({})
        ));
    }

    #[test]
    fn host_layer_rename_treats_workspace_edit_with_effect_as_result() {
        assert!(!is_empty_host_layer_value(
            "textDocument/rename",
            &serde_json::json!({
                "changes": {
                    "file:///test.md": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 1 }
                        },
                        "newText": "x"
                    }]
                }
            })
        ));
    }

    #[test]
    fn host_layer_rename_treats_malformed_workspace_edit_as_empty() {
        for value in [
            serde_json::json!({ "changes": "bad" }),
            serde_json::json!("bad"),
            serde_json::json!(42),
            serde_json::json!(true),
            serde_json::json!([{ "not": "a WorkspaceEdit" }]),
        ] {
            assert!(
                is_empty_host_layer_value("textDocument/rename", &value),
                "{value:?} must not win host rename fan-in"
            );
        }
    }

    #[test]
    fn empty_layer_value_treats_other_objects_as_results() {
        // Hover and friends: object results without a canonical list field
        // count as results.
        assert!(!is_empty_layer_value(&serde_json::json!({
            "contents": "docs"
        })));
    }

    // ==========================================================================
    // race_layers_preferred (cross-layer-aggregation, parallel fan-out)
    // ==========================================================================

    const VHN: &[LayerSource] = &[LayerSource::Virt, LayerSource::Host, LayerSource::Native];

    fn ok<R>(value: Option<R>) -> tower_lsp_server::jsonrpc::Result<Option<R>> {
        Ok(value)
    }

    #[tokio::test]
    async fn race_prefers_higher_layer_even_when_lower_arrives_first() {
        // Host completes instantly with a result; virt completes later but
        // non-empty. Priority decides, not arrival order.
        let virt = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            ok(Some("virt"))
        };
        let host = async { ok(Some("host")) };
        let won = race_layers_preferred(VHN, virt, host, async { ok(None) }, |_| true)
            .await
            .unwrap();
        assert_eq!(won, Some("virt"));
    }

    #[tokio::test]
    async fn race_falls_back_to_host_when_virt_is_empty() {
        let virt = async { ok(None) };
        let host = async { ok(Some("host")) };
        let won = race_layers_preferred(VHN, virt, host, async { ok(None) }, |_| true)
            .await
            .unwrap();
        assert_eq!(won, Some("host"));
    }

    #[tokio::test]
    async fn race_polls_layers_concurrently_not_serially() {
        // The virt future only completes AFTER the host future completed
        // (oneshot handshake). A serial walk (virt awaited to completion
        // before host is even polled) would deadlock here; the concurrent
        // race completes promptly.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let virt = async move {
            let _ = rx.await;
            ok(Some("virt"))
        };
        let host = async move {
            let _ = tx.send(());
            // Stay pending long enough that the race must keep polling virt.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            ok(Some("host"))
        };
        let won = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            race_layers_preferred(VHN, virt, host, async { ok(None) }, |_| true),
        )
        .await
        .expect("layers must fan out concurrently — a serial walk deadlocks this handshake")
        .unwrap();
        assert_eq!(won, Some("virt"), "priority still decides");
    }

    #[tokio::test]
    async fn race_never_polls_layers_absent_from_order() {
        // An allowlist without virt must not poll the virt future at all.
        let virt = async {
            panic!("virt must not be polled when absent from order");
            #[allow(unreachable_code)]
            ok(Some("virt"))
        };
        let host = async { ok(Some("host")) };
        let won =
            race_layers_preferred(&[LayerSource::Host], virt, host, async { ok(None) }, |_| {
                true
            })
            .await
            .unwrap();
        assert_eq!(won, Some("host"));
    }

    #[tokio::test]
    async fn race_returns_none_when_all_layers_are_empty() {
        let virt = async { ok(None) };
        let host = async { ok(None) };
        let won: Option<&str> =
            race_layers_preferred(VHN, virt, host, async { ok(None) }, |_| true)
                .await
                .unwrap();
        assert_eq!(won, None);
    }

    #[tokio::test]
    async fn race_treats_empty_results_via_is_nonempty() {
        // A Some result that the emptiness check rejects falls through.
        let virt = async { ok(Some(Vec::<i32>::new())) };
        let host = async { ok(Some(vec![1])) };
        let won = race_layers_preferred(VHN, virt, host, async { ok(None) }, |v: &Vec<i32>| {
            !v.is_empty()
        })
        .await
        .unwrap();
        assert_eq!(won, Some(vec![1]));
    }

    #[tokio::test]
    async fn race_falls_through_to_native_when_bridge_layers_are_empty() {
        // The lexical-name-resolution contributor answers when no bridge
        // layer produced anything.
        let virt = async { ok(None) };
        let host = async { ok(None) };
        let native = async { ok(Some("native")) };
        let won = race_layers_preferred(VHN, virt, host, native, |_| true)
            .await
            .unwrap();
        assert_eq!(won, Some("native"));
    }

    #[tokio::test]
    async fn race_prefers_bridge_layers_over_native() {
        // The bridge stays the accuracy path: a non-empty host beats a
        // completed native result under the default [virt, host, native].
        let virt = async { ok(None) };
        let host = async { ok(Some("host")) };
        let native = async { ok(Some("native")) };
        let won = race_layers_preferred(VHN, virt, host, native, |_| true)
            .await
            .unwrap();
        assert_eq!(won, Some("host"));
    }

    #[tokio::test]
    async fn race_propagates_cancellation() {
        let virt =
            async { Err::<Option<&str>, _>(tower_lsp_server::jsonrpc::Error::request_cancelled()) };
        let host = async { ok(Some("host")) };
        let result = race_layers_preferred(VHN, virt, host, async { ok(None) }, |_| true).await;
        assert!(result.is_err(), "client cancellation must propagate");
    }

    #[tokio::test]
    async fn preferred_higher_priority_error_falls_through_to_lower_priority_result() {
        use std::future::ready;
        let r = race_layers_preferred(
            &[LayerSource::Host, LayerSource::Virt],
            ready(Ok(Some("virt"))),
            ready(Err(tower_lsp_server::jsonrpc::Error::invalid_params(
                "host failed",
            ))),
            ready(Ok(None)),
            |value: &&str| !value.is_empty(),
        )
        .await
        .expect("non-cancellation layer errors should not abort the preferred race");

        assert_eq!(r, Some("virt"));
    }

    #[tokio::test]
    async fn preferred_lower_priority_error_waits_for_higher_priority_result() {
        let virt = async {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            ok(Some("virt"))
        };
        let host = async {
            Err::<Option<&str>, _>(tower_lsp_server::jsonrpc::Error::invalid_params(
                "host failed",
            ))
        };
        let r = race_layers_preferred(
            &[LayerSource::Virt, LayerSource::Host],
            virt,
            host,
            async { ok(None) },
            |value: &&str| !value.is_empty(),
        )
        .await
        .expect("a lower-priority layer error must not abort before a higher layer answers");

        assert_eq!(r, Some("virt"));
    }

    #[tokio::test]
    async fn preferred_error_surfaces_when_no_layer_answers() {
        use std::future::ready;
        let err = race_layers_preferred(
            &[LayerSource::Host, LayerSource::Virt],
            ready(Ok(None::<&str>)),
            ready(Err(tower_lsp_server::jsonrpc::Error::invalid_params(
                "host failed",
            ))),
            ready(Ok(None)),
            |value: &&str| !value.is_empty(),
        )
        .await
        .expect_err("the stored layer error should surface when no layer answers");

        assert_eq!(
            err.code,
            tower_lsp_server::jsonrpc::ErrorCode::InvalidParams
        );
    }

    #[tokio::test]
    async fn preferred_layer_cancellation_remains_fatal() {
        use std::future::ready;
        let err = race_layers_preferred(
            &[LayerSource::Host, LayerSource::Virt],
            ready(Ok(Some("virt"))),
            ready(Err(tower_lsp_server::jsonrpc::Error::request_cancelled())),
            ready(Ok(None)),
            |value: &&str| !value.is_empty(),
        )
        .await
        .expect_err("cancellation should abort the preferred race");

        assert_eq!(
            err.code,
            tower_lsp_server::jsonrpc::ErrorCode::RequestCancelled
        );
    }

    // ==========================================================================
    // resolve_layer_config_from_settings (cross-layer-aggregation)
    // ==========================================================================

    #[test]
    fn resolve_layer_config_defaults_when_language_has_no_settings() {
        let settings = settings_with(HashMap::new());
        let resolved =
            resolve_layer_config_from_settings(&settings, "markdown", "textDocument/hover");
        assert_eq!(
            resolved.priorities,
            vec![LayerSource::Virt, LayerSource::Host, LayerSource::Native]
        );
    }

    #[test]
    fn resolve_layer_config_respects_language_entry() {
        let mut langs = HashMap::new();
        langs.insert(
            "markdown".to_string(),
            LanguageSettings {
                layers: Some(crate::config::settings::LayersConfig {
                    aggregation: Some(HashMap::from([(
                        "textDocument/hover".to_string(),
                        crate::config::settings::LayerAggregationConfig {
                            priorities: Some(vec![LayerSource::Native]),
                            strategy: None,
                        },
                    )])),
                }),
                ..Default::default()
            },
        );
        let settings = settings_with(langs);

        let hover = resolve_layer_config_from_settings(&settings, "markdown", "textDocument/hover");
        assert_eq!(hover.priorities, vec![LayerSource::Native]);
        assert!(!hover.allows(LayerSource::Virt));

        let definition =
            resolve_layer_config_from_settings(&settings, "markdown", "textDocument/definition");
        assert!(
            definition.allows(LayerSource::Virt),
            "unconfigured methods keep the default order"
        );
    }

    #[test]
    fn resolve_layer_config_falls_back_to_language_wildcard_entry() {
        // resolve_host_language_settings falls back to the "_" language for
        // hosts without their own entry, so layers configured there apply.
        let mut langs = HashMap::new();
        langs.insert(
            "_".to_string(),
            LanguageSettings {
                layers: Some(crate::config::settings::LayersConfig {
                    aggregation: Some(HashMap::from([(
                        "_".to_string(),
                        crate::config::settings::LayerAggregationConfig {
                            priorities: Some(vec![]),
                            strategy: None,
                        },
                    )])),
                }),
                ..Default::default()
            },
        );
        let settings = settings_with(langs);
        let resolved =
            resolve_layer_config_from_settings(&settings, "markdown", "textDocument/hover");
        assert!(
            resolved.priorities.is_empty(),
            "wildcard-language layers must apply to unconfigured hosts"
        );
    }

    #[test]
    fn concatenated_formatting_pairs_finds_explicit_method_entry() {
        // Host "markdown" → injection "python" with concatenated formatting.
        let mut bridge = HashMap::new();
        bridge.insert(
            "python".to_string(),
            bridge_cfg_with_aggregation(
                "textDocument/formatting",
                AggregationStrategy::Concatenated,
            ),
        );
        let mut langs = HashMap::new();
        langs.insert("markdown".to_string(), lang_settings(bridge));

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert_eq!(pairs, vec![("markdown".to_string(), "python".to_string())]);
    }

    #[test]
    fn concatenated_formatting_pairs_finds_wildcard_method_entry() {
        // Wildcard "_" method entry with Concatenated applies to formatting too.
        let mut bridge = HashMap::new();
        bridge.insert(
            "python".to_string(),
            bridge_cfg_with_aggregation("_", AggregationStrategy::Concatenated),
        );
        let mut langs = HashMap::new();
        langs.insert("markdown".to_string(), lang_settings(bridge));

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert_eq!(
            pairs,
            vec![("markdown".to_string(), "python".to_string())],
            "wildcard '_' aggregation entry must apply to formatting"
        );
    }

    #[test]
    fn concatenated_formatting_pairs_method_entry_overrides_wildcard() {
        // Wildcard says Concatenated, but explicit formatting entry says Preferred.
        // Result: not warned (method entry wins).
        let mut agg = HashMap::new();
        agg.insert(
            "_".to_string(),
            AggregationConfig {
                priorities: None,
                strategy: Some(AggregationStrategy::Concatenated),
                max_fan_out: None,
                ..Default::default()
            },
        );
        agg.insert(
            "textDocument/formatting".to_string(),
            AggregationConfig {
                priorities: None,
                strategy: Some(AggregationStrategy::Preferred),
                max_fan_out: None,
                ..Default::default()
            },
        );
        let mut bridge = HashMap::new();
        bridge.insert(
            "python".to_string(),
            BridgeLanguageConfig {
                enabled: None,
                aggregation: Some(agg),
            },
        );
        let mut langs = HashMap::new();
        langs.insert("markdown".to_string(), lang_settings(bridge));

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert!(
            pairs.is_empty(),
            "method-specific Preferred must override wildcard Concatenated"
        );
    }

    #[test]
    fn concatenated_formatting_pairs_excludes_pairs_with_non_empty_priorities() {
        // Since the concatenated formatting pipeline landed (#327), a
        // `concatenated` strategy WITH a non-empty `priorities` list is a valid
        // configuration that runs the pipeline — it must NOT be warned about.
        let mut agg = HashMap::new();
        agg.insert(
            "textDocument/formatting".to_string(),
            AggregationConfig {
                priorities: Some(vec!["black".to_string(), "isort".to_string()]),
                strategy: Some(AggregationStrategy::Concatenated),
                max_fan_out: None,
                ..Default::default()
            },
        );
        let mut bridge = HashMap::new();
        bridge.insert(
            "python".to_string(),
            BridgeLanguageConfig {
                enabled: None,
                aggregation: Some(agg),
            },
        );
        let mut langs = HashMap::new();
        langs.insert("markdown".to_string(), lang_settings(bridge));

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert!(
            pairs.is_empty(),
            "concatenated formatting with non-empty priorities runs the \
             pipeline and must not be flagged as a misconfiguration"
        );
    }

    #[test]
    fn concatenated_formatting_pairs_inherits_priorities_from_wildcard_entry() {
        // Field-level wildcard inheritance: the method entry sets the strategy,
        // the "_" wildcard supplies the priorities. The resolved config has a
        // non-empty priorities list, so the pipeline runs — no warning.
        let mut agg = HashMap::new();
        agg.insert(
            "textDocument/formatting".to_string(),
            AggregationConfig {
                priorities: None,
                strategy: Some(AggregationStrategy::Concatenated),
                max_fan_out: None,
                ..Default::default()
            },
        );
        agg.insert(
            "_".to_string(),
            AggregationConfig {
                priorities: Some(vec!["black".to_string()]),
                strategy: None,
                max_fan_out: None,
                ..Default::default()
            },
        );
        let mut bridge = HashMap::new();
        bridge.insert(
            "python".to_string(),
            BridgeLanguageConfig {
                enabled: None,
                aggregation: Some(agg),
            },
        );
        let mut langs = HashMap::new();
        langs.insert("markdown".to_string(), lang_settings(bridge));

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert!(
            pairs.is_empty(),
            "priorities inherited from the wildcard entry must count as \
             a configured (non-empty) pipeline definition"
        );
    }

    #[test]
    fn format_concatenated_formatting_warning_explains_empty_priorities_fallback() {
        // The warning is now scoped to the actual misconfiguration —
        // `concatenated` with EMPTY priorities — so the message must say the
        // pipeline needs a non-empty priorities list and that these pairs fall
        // back to 'preferred', not that the strategy is always ignored.
        let msg = format_concatenated_formatting_warning(&[(
            "markdown".to_string(),
            "python".to_string(),
        )])
        .expect("non-empty input must yield a message");
        assert!(
            msg.contains("priorities"),
            "message must mention the empty priorities cause; got: {msg}"
        );
        assert!(
            msg.contains("preferred"),
            "message must state the preferred fallback; got: {msg}"
        );
        assert!(
            !msg.contains("the configured strategy is ignored"),
            "stale 'strategy is ignored' phrasing must be retired; got: {msg}"
        );
    }

    #[test]
    fn concatenated_formatting_pairs_resolves_bridge_key_wildcard_inheritance() {
        // Priorities supplied by the `bridge._` wildcard entry, strategy by
        // the concrete `bridge.python` entry. The runtime merges the two
        // (resolve_with_wildcard), so the warning path must too — flagging
        // this valid configuration would be a false positive.
        let mut python_agg = HashMap::new();
        python_agg.insert(
            "textDocument/formatting".to_string(),
            AggregationConfig {
                priorities: None,
                strategy: Some(AggregationStrategy::Concatenated),
                max_fan_out: None,
                ..Default::default()
            },
        );
        let mut wildcard_agg = HashMap::new();
        wildcard_agg.insert(
            "textDocument/formatting".to_string(),
            AggregationConfig {
                priorities: Some(vec!["black".to_string()]),
                strategy: None,
                max_fan_out: None,
                ..Default::default()
            },
        );
        let mut bridge = HashMap::new();
        bridge.insert(
            "python".to_string(),
            BridgeLanguageConfig {
                enabled: None,
                aggregation: Some(python_agg),
            },
        );
        bridge.insert(
            "_".to_string(),
            BridgeLanguageConfig {
                enabled: None,
                aggregation: Some(wildcard_agg),
            },
        );
        let mut langs = HashMap::new();
        langs.insert("markdown".to_string(), lang_settings(bridge));

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert!(
            pairs.is_empty(),
            "priorities inherited from the bridge._ wildcard entry must count \
             as a configured pipeline definition; got: {pairs:?}"
        );
    }

    #[test]
    fn concatenated_formatting_pairs_excludes_explicit_empty_priorities() {
        // priorities = [] is the deliberate per-method kill switch
        // (aggregation-priorities-wildcard): the region runs nothing. That is
        // intended behavior, not a misconfiguration — no warning.
        let mut agg = HashMap::new();
        agg.insert(
            "textDocument/formatting".to_string(),
            AggregationConfig {
                priorities: Some(vec![]),
                strategy: Some(AggregationStrategy::Concatenated),
                max_fan_out: None,
                ..Default::default()
            },
        );
        let mut bridge = HashMap::new();
        bridge.insert(
            "python".to_string(),
            BridgeLanguageConfig {
                enabled: None,
                aggregation: Some(agg),
            },
        );
        let mut langs = HashMap::new();
        langs.insert("markdown".to_string(), lang_settings(bridge));

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert!(
            pairs.is_empty(),
            "an explicit [] disables the method deliberately and must not be warned about"
        );
    }

    #[test]
    fn concatenated_formatting_pairs_flags_wildcard_only_priorities() {
        // priorities = ["*"] (also the resolved default for an absent list)
        // carries no explicit name: the pipeline's order is undefined, so the
        // pair must be flagged for the settings-apply warning.
        let mut agg = HashMap::new();
        agg.insert(
            "textDocument/formatting".to_string(),
            AggregationConfig {
                priorities: Some(vec![
                    crate::config::settings::PRIORITIES_WILDCARD.to_string(),
                ]),
                strategy: Some(AggregationStrategy::Concatenated),
                max_fan_out: None,
                ..Default::default()
            },
        );
        let mut bridge = HashMap::new();
        bridge.insert(
            "python".to_string(),
            BridgeLanguageConfig {
                enabled: None,
                aggregation: Some(agg),
            },
        );
        let mut langs = HashMap::new();
        langs.insert("markdown".to_string(), lang_settings(bridge));

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert_eq!(pairs, vec![("markdown".to_string(), "python".to_string())]);
    }

    #[test]
    fn concatenated_formatting_pairs_returns_empty_for_preferred() {
        let mut bridge = HashMap::new();
        bridge.insert(
            "python".to_string(),
            bridge_cfg_with_aggregation("textDocument/formatting", AggregationStrategy::Preferred),
        );
        let mut langs = HashMap::new();
        langs.insert("markdown".to_string(), lang_settings(bridge));

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert!(pairs.is_empty());
    }

    #[test]
    fn concatenated_formatting_pairs_ignores_other_methods() {
        // Concatenated for diagnostic (its default) — must NOT warn.
        let mut bridge = HashMap::new();
        bridge.insert(
            "python".to_string(),
            bridge_cfg_with_aggregation(
                "textDocument/diagnostic",
                AggregationStrategy::Concatenated,
            ),
        );
        let mut langs = HashMap::new();
        langs.insert("markdown".to_string(), lang_settings(bridge));

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert!(pairs.is_empty());
    }

    // ==========================================================================
    // format_concatenated_formatting_warning (review MEDIUM follow-up)
    // ==========================================================================
    //
    // The previous emitter looped over pairs and called `log_warning` N times,
    // spamming the editor log on every settings reload. The aggregated
    // formatter renders a single message; these tests pin the shape so
    // changes to the warning text remain deliberate.

    #[test]
    fn format_concatenated_formatting_warning_returns_none_for_empty_input() {
        assert_eq!(
            format_concatenated_formatting_warning(&[]),
            None,
            "no pairs => no warning to emit (caller skips log_warning entirely)"
        );
    }

    #[test]
    fn format_concatenated_formatting_warning_lists_single_pair() {
        let msg = format_concatenated_formatting_warning(&[(
            "markdown".to_string(),
            "python".to_string(),
        )])
        .expect("non-empty input must yield a message");
        assert!(
            msg.contains("1 (host->injection) pair(s)"),
            "message must report count; got: {msg}"
        );
        assert!(
            msg.contains("markdown->python"),
            "message must contain the pair; got: {msg}"
        );
    }

    #[test]
    fn format_concatenated_formatting_warning_aggregates_multiple_pairs_into_single_message() {
        let pairs = vec![
            ("markdown".to_string(), "lua".to_string()),
            ("markdown".to_string(), "python".to_string()),
            ("rust".to_string(), "python".to_string()),
        ];

        let msg = format_concatenated_formatting_warning(&pairs)
            .expect("non-empty input must yield a message");

        assert!(
            msg.contains("3 (host->injection) pair(s)"),
            "count must reflect input length; got: {msg}"
        );
        // All three pairs must appear, separated for readability. We don't
        // pin the exact separator beyond "comma-separated" so future tidying
        // can choose a different delimiter without breaking this test.
        for needle in ["markdown->lua", "markdown->python", "rust->python"] {
            assert!(msg.contains(needle), "missing '{needle}' in: {msg}");
        }
    }

    #[test]
    fn format_concatenated_formatting_warning_renders_wildcard_injection_meaningfully() {
        // A `_` injection key is the wildcard template every unlisted
        // injection language inherits — the warning must not present it as a
        // literal language named "_".
        let msg =
            format_concatenated_formatting_warning(&[("markdown".to_string(), "_".to_string())])
                .expect("non-empty input must yield a message");
        assert!(
            msg.contains("markdown->(any other injection)"),
            "wildcard pair must be rendered as a template, got: {msg}"
        );
        assert!(
            !msg.contains("markdown->_"),
            "raw '_' rendering must be replaced; got: {msg}"
        );
    }

    #[test]
    fn format_concatenated_formatting_warning_preserves_input_order() {
        // Caller passes a sorted vec; the message should list them in that
        // order so consecutive emissions are byte-identical and editors can
        // dedupe notifications. (Sorting at this layer would hide bugs in
        // the upstream `concatenated_formatting_pairs.sort()` call.)
        let pairs = vec![
            ("zeta".to_string(), "alpha".to_string()),
            ("alpha".to_string(), "zeta".to_string()),
        ];

        let msg = format_concatenated_formatting_warning(&pairs).unwrap();

        let zeta_idx = msg.find("zeta->alpha").expect("first pair must appear");
        let alpha_idx = msg.find("alpha->zeta").expect("second pair must appear");
        assert!(
            zeta_idx < alpha_idx,
            "input order must be preserved verbatim; got: {msg}"
        );
    }

    #[test]
    fn concatenated_formatting_pairs_sorts_deterministically() {
        // HashMap iteration order is non-deterministic; the function must
        // sort the output so warnings are emitted in a stable order.
        let mut langs = HashMap::new();
        for (host, injection) in [
            ("rust", "python"),
            ("markdown", "lua"),
            ("markdown", "python"),
        ] {
            let mut bridge = HashMap::new();
            bridge.insert(
                injection.to_string(),
                bridge_cfg_with_aggregation(
                    "textDocument/formatting",
                    AggregationStrategy::Concatenated,
                ),
            );
            langs
                .entry(host.to_string())
                .or_insert_with(|| lang_settings(HashMap::new()))
                .bridge
                .as_mut()
                .unwrap()
                .extend(bridge);
        }

        let pairs = concatenated_formatting_pairs(&settings_with(langs));

        assert_eq!(
            pairs,
            vec![
                ("markdown".to_string(), "lua".to_string()),
                ("markdown".to_string(), "python".to_string()),
                ("rust".to_string(), "python".to_string()),
            ]
        );
    }

    /// The capability prefilter is exempt for the methods whose capability-absent
    /// handler branch is NOT empty because it falls back to a different
    /// capability: `prepareRename` (→ `rename`'s `DefaultBehavior`) and
    /// `formatting`/`rangeFormatting` (→ the other formatting kind via the
    /// Concatenated pipeline). Dropping a server by the requested capability
    /// alone would discard one that would have answered via the fallback. All
    /// other routed methods are prefiltered.
    #[test]
    fn capability_prefilter_exempts_fallback_methods() {
        for exempt in [
            "textDocument/prepareRename",
            "textDocument/formatting",
            "textDocument/rangeFormatting",
        ] {
            assert!(
                !capability_prefilter_applies(exempt),
                "{exempt} must be exempt"
            );
        }
        for method in [
            "textDocument/hover",
            "textDocument/definition",
            "textDocument/completion",
            "textDocument/references",
            "textDocument/rename",
            "textDocument/documentColor",
            "textDocument/documentSymbol",
            "textDocument/foldingRange",
            "textDocument/diagnostic",
        ] {
            assert!(
                capability_prefilter_applies(method),
                "{method} must be prefiltered"
            );
        }
    }

    #[test]
    fn edit_producing_methods_require_contiguous_injections() {
        for method in [
            "textDocument/codeAction",
            "textDocument/colorPresentation",
            "textDocument/completion",
            "textDocument/formatting",
            "textDocument/inlayHint",
            "textDocument/linkedEditingRange",
            "textDocument/onTypeFormatting",
            "textDocument/prepareRename",
            "textDocument/rangeFormatting",
            "textDocument/rename",
        ] {
            assert!(method_requires_contiguous_injection(method), "{method}");
        }
        for method in [
            "textDocument/definition",
            "textDocument/hover",
            "textDocument/references",
            "textDocument/signatureHelp",
        ] {
            assert!(!method_requires_contiguous_injection(method), "{method}");
        }
    }

    /// Range endpoints are bounds, not carets: the whole-document idiom
    /// `(0,0)..(u32::MAX, u32::MAX)` (codeActionsOnSave and friends) must
    /// clamp to the document end, never reject — rejection would silently
    /// disable the virt layer for exactly those flows.
    #[test]
    fn range_endpoints_clamp_rather_than_reject() {
        let mapper = PositionMapper::new("ab\ncd\n");
        let range = normalize_range_endpoints(
            &mapper,
            Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: u32::MAX,
                    character: u32::MAX,
                },
            },
        )
        .expect("a whole-document range is valid");
        assert_eq!(
            range.end,
            Position {
                line: 2,
                character: 0
            },
            "an end past EOF clamps to the document end"
        );
        // An over-long character clamps within its own line.
        let range = normalize_range_endpoints(
            &mapper,
            Range {
                start: Position {
                    line: 0,
                    character: 99,
                },
                end: Position {
                    line: 1,
                    character: 99,
                },
            },
        )
        .expect("in-document lines are valid");
        assert_eq!(
            (range.start.character, range.end.character),
            (2, 2),
            "over-long characters clamp to their lines' ends"
        );
    }

    /// The caret defense stays strict: a line past the document's end has no
    /// LSP default and must reject, while the character clamp applies.
    #[test]
    fn caret_position_rejects_line_past_eof() {
        let mapper = PositionMapper::new("ab\n");
        assert!(
            normalize_client_position(
                &mapper,
                Position {
                    line: 5,
                    character: 0
                }
            )
            .is_none()
        );
        assert_eq!(
            normalize_client_position(
                &mapper,
                Position {
                    line: 0,
                    character: 99
                }
            ),
            Some(Position {
                line: 0,
                character: 2
            })
        );
    }

    #[test]
    fn caret_shaped_methods_resolve_with_caret_end_fallback() {
        use crate::language::injection::RegionBoundary;
        for method in [
            "textDocument/completion",
            "textDocument/signatureHelp",
            "textDocument/linkedEditingRange",
            // onTypeFormatting has no point-invocation mode at all: its
            // position is the caret right after the typed trigger character.
            "textDocument/onTypeFormatting",
        ] {
            assert_eq!(
                region_boundary_for_method(method),
                RegionBoundary::CaretEndFallback,
                "{method}"
            );
        }
        // Point-shaped methods keep strict half-open containment.
        for method in [
            "textDocument/definition",
            "textDocument/hover",
            "textDocument/references",
            "textDocument/documentHighlight",
            "textDocument/rename",
        ] {
            assert_eq!(
                region_boundary_for_method(method),
                RegionBoundary::HalfOpen,
                "{method}"
            );
        }
    }

    #[test]
    fn incomplete_empty_completion_list_is_not_empty_layer_value() {
        let value = serde_json::json!({
            "isIncomplete": true,
            "items": []
        });

        assert!(!is_empty_layer_value(&value));
    }

    #[test]
    fn complete_empty_completion_list_is_empty_layer_value() {
        let value = serde_json::json!({
            "isIncomplete": false,
            "items": []
        });

        assert!(is_empty_layer_value(&value));
    }

    /// A context whose token no edit cancels would let its late request take
    /// the server back to old text, and nothing about the answer would show it.
    /// Handlers that build their contexts themselves are not covered here: the
    /// formatting ones, the editor's diagnostic pull and those that ask about
    /// all blocks.
    #[tokio::test]
    async fn an_edit_supersedes_the_contexts_built_before_it() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let server = service.inner();
        let grammar: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
        let query = tree_sitter::Query::new(
            &grammar,
            r#"((fenced_code_block (code_fence_content) @injection.content)
                (#set! injection.language "lua"))"#,
        )
        .expect("valid query");
        server
            .language
            .query_store()
            .insert_injection_query("markdown".to_string(), std::sync::Arc::new(query));
        server
            .language
            .language_registry_for_parallel()
            .register("markdown".to_string(), grammar.clone());
        server
            .settings_manager
            .apply_settings(crate::config::WorkspaceSettings {
                auto_install: false,
                language_servers: HashMap::from([(
                    "lua-server".to_string(),
                    BridgeServerConfig {
                        cmd: Some(vec!["never-started".to_string()]),
                        languages: Some(vec!["lua".to_string()]),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            });

        let uri = url::Url::parse("file:///superseded.md").unwrap();
        let lsp_uri = crate::lsp::lsp_impl::url_to_uri(&uri).unwrap();
        let text = "```lua\nlocal x\n```\n";
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&grammar).unwrap();
        let tree = parser.parse(text, None).unwrap();
        server.documents.insert(
            uri.clone(),
            text.to_string(),
            Some("markdown".to_string()),
            Some(tree),
        );

        let position = Position::new(1, 0);
        let at_position = server
            .resolve_bridge_contexts(&lsp_uri, position, "textDocument/hover")
            .await
            .expect("the block has a server");
        let mut contexts = vec![("position", at_position.document)];
        for context in server
            .resolve_bridge_contexts_for_all_overlapping_regions(
                &lsp_uri,
                Range::new(position, position),
                "textDocument/codeAction",
            )
            .await
        {
            contexts.push(("overlap", context.document));
        }
        let pull = server
            .diagnostic_scheduler()
            .prepare_diagnostic_snapshot(&uri)
            .expect("the block has a server");
        for context in pull.virt_contexts {
            contexts.push(("background pull", context));
        }
        let superseded = |contexts: &[(&'static str, DocumentRequestContext)]| {
            contexts
                .iter()
                .map(|(kind, context)| (*kind, context.superseded.is_cancelled()))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            superseded(&contexts),
            [
                ("position", false),
                ("overlap", false),
                ("background pull", false)
            ]
        );
        server
            .documents
            .apply_edit(&uri, "```lua\nlocal xy\n```\n".to_string(), &[], || ());
        assert_eq!(
            superseded(&contexts),
            [
                ("position", true),
                ("overlap", true),
                ("background pull", true)
            ]
        );
    }
}
