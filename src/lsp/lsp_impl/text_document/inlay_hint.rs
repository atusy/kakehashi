//! Inlay hint methods for Kakehashi.
//!
//! `textDocument/inlayHint` walks the resolved layer order
//! (cross-layer-aggregation): the virt layer bridges every injection region
//! the requested range intersects and merges their hints in document order,
//! the host layer (host-document-bridge) bridges
//! the host document itself with the real URI and its coordinates verbatim.
//! Either layer re-keys label-part commands for `workspace/executeCommand`
//! routing and, when the producer advertises `inlayHint/resolve` (or its
//! payload occupies the reserved key), envelopes `data` for resolve routing.
//! The first layer producing a non-empty result wins (`preferred`).
//!
//! `inlayHint/resolve` gates the echoed envelope on freshness (content
//! version, and for the virt layer the live region offset and contiguity),
//! forwards to the exact producing connection, and re-checks the content
//! version and host incarnation after the response.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::{InlayHint, InlayHintParams, NumberOrString, Range, Uri};

use super::super::Kakehashi;
use super::super::region_offset::resolve_region_offset;
use crate::lsp::aggregation::server::{
    FanInResult, FanOutTask, HostFanOutTask, dispatch_host_preferred, dispatch_preferred,
    dispatch_preferred_with_tokens, mint_region_progress_source,
};
use crate::lsp::bridge::{
    ClientProgressAggregator, ClientProgressDeregisterGuard, HostDocument,
    InlayHintDocumentRevision, InlayHintEnvelope, envelope_host_inlay_hints,
    extract_inlay_hint_envelope,
};
use crate::lsp::current_upstream_id;
use crate::lsp::lsp_impl::bridge_context::{RangeRequestContext, Sourced, parse_host_verbatim};

const METHOD: &str = "textDocument/inlayHint";

impl Kakehashi {
    pub(crate) async fn inlay_hint_impl(
        &self,
        params: InlayHintParams,
    ) -> Result<Option<Vec<InlayHint>>> {
        let raw_params = serde_json::to_value(&params).unwrap_or(serde_json::Value::Null);
        // Move (not clone) the token out — `params` is consumed below.
        let work_done_token = params.work_done_progress_params.work_done_token;
        let lsp_uri = params.text_document.uri;
        let range = params.range;
        let virt = self.inlay_hint_virt_layer(&lsp_uri, range, work_done_token);
        let host = async {
            let hints = self.inlay_hint_host_layer(&lsp_uri, raw_params).await?;
            Ok(hints.map(SourcedHints::unprepared))
        };
        let hints = self
            .walk_layer_futures(
                &lsp_uri,
                METHOD,
                METHOD,
                virt,
                host,
                std::future::ready(Ok(None)),
                |hints: &SourcedHints| !hints.hints.is_empty(),
            )
            .await?;
        // The final answer chosen: its edits checked once more against the
        // host text, which may have moved while it was held.
        let pool = self.bridge.pool();
        let tracker = self.bridge.node_tracker();
        Ok(hints.map(|hints| {
            hints.into_current(|source| {
                source.still_current(pool, tracker, || self.host_content_version(&lsp_uri))
            })
        }))
    }

    async fn inlay_hint_host_layer(
        &self,
        lsp_uri: &Uri,
        raw_params: serde_json::Value,
    ) -> Result<Option<Vec<InlayHint>>> {
        let Some(ctx) = self.resolve_host_bridge_context(lsp_uri, METHOD) else {
            return Ok(None);
        };
        // The stamps travel with the text they were read with, and a reply
        // synchronized under another lifetime is refused below: a close and
        // reopen racing the request would otherwise answer for the old text
        // under the reopened document's incarnation, and a reopened document
        // restarts its content version, so both stamps could pass.
        let (expected_incarnation, content_version) = (ctx.incarnation, ctx.content_version);
        let revision = crate::lsp::bridge::HostRevision {
            incarnation: expected_incarnation,
            content_version,
        };
        let (cancel_rx, _cancel_guard) = self.subscribe_cancel(ctx.upstream_request_id.as_ref());
        let pool = self.bridge.pool_arc();
        let fan_in = dispatch_host_preferred(
            &ctx,
            pool,
            move |t: HostFanOutTask| {
                let params = raw_params.clone();
                async move {
                    let raw = t
                        .pool
                        .send_host_raw_request(
                            &t.server_name,
                            &t.server_config,
                            &HostDocument {
                                uri: &t.uri,
                                language_id: &t.language_id,
                                text: &t.text,
                                revision: Some(revision),
                            },
                            METHOD,
                            params,
                            t.upstream_id,
                        )
                        .await?;
                    let Some(raw) = raw else {
                        return Ok(None);
                    };
                    if raw.incarnation != expected_incarnation {
                        log::debug!(
                            target: "kakehashi::bridge",
                            "textDocument/inlayHint (host): {} was reopened while {} answered; discarding hints computed on the closed text",
                            t.uri,
                            t.server_name
                        );
                        return Ok(None);
                    }
                    let Some(hints) = parse_host_verbatim::<Vec<InlayHint>>(raw.value) else {
                        return Ok(None);
                    };
                    Ok(Some(HostInlayHints {
                        hints,
                        server_name: t.server_name,
                        host_uri: t.uri.to_string(),
                        incarnation: Some(expected_incarnation),
                        content_version,
                        connection_generation: raw.connection_generation,
                        server_resolves: raw.handle.has_capability("inlayHint/resolve"),
                        connection_key: raw.handle.key().clone(),
                    }))
                }
            },
            |opt| matches!(opt, Some(v) if !v.hints.is_empty()),
            cancel_rx,
        )
        .await;
        self.host_layer_result(fan_in, &ctx, METHOD, |won| {
            won.map(HostInlayHints::into_enveloped_hints)
        })
        .await
    }

    /// Virt layer: bridge every injection region the requested range
    /// intersects, each with the range clipped to it, and merge the hints in
    /// document order. Editors ask for the visible or the whole document's
    /// range, which usually starts in host text before any injection.
    async fn inlay_hint_virt_layer(
        &self,
        lsp_uri: &Uri,
        range: Range,
        client_progress_token: Option<NumberOrString>,
    ) -> Result<Option<SourcedHints>> {
        // Read before the region scan snapshots the document, so the stamp can
        // only be older than the content the hints were computed on, never
        // newer: an edit landing in between makes every hint of this
        // response fail soft on resolve until the editor's next request,
        // which follows an edit anyway. A reopen in that window is caught by
        // the region id, which the reopened document re-tracks.
        let Some(revision) = url::Url::parse(lsp_uri.as_str()).ok().and_then(|uri| {
            self.documents
                .get(&uri)
                .map(|doc| crate::lsp::bridge::HostRevision {
                    incarnation: doc.incarnation(),
                    content_version: doc.content_version(),
                })
        }) else {
            return Ok(None);
        };
        // A region's stripped prefixes (a blockquote's `> `, a list item's
        // indent) carry no embedded text: each endpoint is moved to where its
        // line's text starts, the end stops at the virtual document's end
        // (before the closing-fence line's prefix), and a region the range
        // meets only there is not asked at all, as translation would
        // otherwise saturate the range onto text it does not cover or past
        // the virtual EOF. A region without any text (empty front matter)
        // has nothing to hint.
        let contexts: Vec<_> = self
            .resolve_bridge_contexts_for_all_overlapping_regions(lsp_uri, range, METHOD)
            .await
            .into_iter()
            .filter_map(|mut ctx| {
                let resolved = &ctx.document.resolved;
                if resolved.virtual_content.is_empty() {
                    return None;
                }
                let offset = crate::lsp::bridge::RegionOffset::with_per_line_offsets(
                    resolved.region.line_range.start,
                    resolved.line_column_offsets.clone(),
                );
                let text_end = ctx.document.region_end.unwrap_or_else(|| {
                    crate::lsp::bridge::region_host_end(&resolved.virtual_content, &offset)
                });
                ctx.range = clip_to_region_text(ctx.range, &offset, text_end)?;
                Some(ctx)
            })
            .collect();
        let Some(first) = contexts.first() else {
            return Ok(None);
        };

        // Every region shares this request's upstream id, so the per-region
        // dispatches get no cancel subscription of their own. The one here is
        // usually refused, as the layer race already holds it for the whole
        // request and drops this future on cancel; it keeps the walk
        // cancellable when driven outside the race. Registry cleanup is left
        // to that race's sweep, as the host layer shares the id.
        let (cancel_rx, _cancel_guard) =
            self.subscribe_cancel(first.document.upstream_request_id.as_ref());

        // The editor's work-done progress spans the whole request: ONE
        // aggregator and ONE teardown guard, with each region's tracked
        // source minted into it, so the aggregator's winner rule shows one
        // `Begin → … → End` (ls-bridge-client-progress). The synthetic `End`
        // fires only after every region settled, or on cancel, but one that
        // the winner's server sends is relayed at once, even with other
        // regions in flight (#1173). `None` when the request carries no
        // `workDoneToken`.
        let pool = self.bridge.pool_arc();
        let shared_progress = client_progress_token.map(|client_token| {
            (
                Arc::new(Mutex::new(ClientProgressAggregator::new(client_token))),
                Arc::clone(pool.client_progress_registry()),
            )
        });
        let mut minted = Vec::new();
        let regions: Vec<_> = contexts
            .into_iter()
            .map(|ctx| {
                let tokens = shared_progress.as_ref().and_then(|(aggregator, registry)| {
                    mint_region_progress_source(&ctx.document, registry, aggregator)
                });
                if let Some(tokens) = &tokens {
                    minted.extend(tokens.values().cloned());
                }
                (ctx, tokens)
            })
            .collect();
        let sources = regions
            .iter()
            .map(|(ctx, _)| {
                Sourced::from_region(
                    &ctx.document,
                    (),
                    self.bridge.node_tracker(),
                    Some(revision.content_version),
                )
            })
            .collect();
        let progress_guard = shared_progress.map(|(aggregator, registry)| {
            ClientProgressDeregisterGuard::new(registry, minted, aggregator, pool.upstream_tx())
        });

        // The regions are independent documents, so they are asked at once;
        // `join_all` keeps region order for the merge. Each hint keeps the
        // index of its region, whose map its edits are checked by.
        let walk = futures::future::join_all(regions.into_iter().enumerate().map(
            |(region, (ctx, tokens))| async move {
                match self
                    .dispatch_virt_region_inlay_hint(ctx, tokens, revision)
                    .await
                {
                    FanInResult::Done(hints) => FanInResult::Done(hints.map(|hints| {
                        hints
                            .into_iter()
                            .map(|hint| (region, hint))
                            .collect::<Vec<_>>()
                    })),
                    FanInResult::NoResult { errors } => FanInResult::NoResult { errors },
                    FanInResult::Cancelled => FanInResult::Cancelled,
                }
            },
        ));
        let position = |(_, hint): &(usize, InlayHint)| hint.position;
        let result = match cancel_rx {
            Some(rx) => tokio::select! {
                biased;
                _ = rx => FanInResult::Cancelled,
                results = walk => merge_region_results(results, position),
            },
            None => merge_region_results(walk.await, position),
        };
        // Every region settled: end the editor's progress now, before the
        // no-result log, in the order a single dispatch tears its own guard
        // down. When the layer race drops this future instead, the guard's
        // drop ends the progress.
        drop(progress_guard);

        let hints = result
            .handle(&self.notifier(), "inlay hint", None, Ok)
            .await?;
        Ok(hints.map(|hints| SourcedHints { hints, sources }))
    }

    /// Fan `textDocument/inlayHint` out across the servers bridging ONE
    /// injection region (`preferred`). Cancellation and the client-progress
    /// teardown are held by the caller for the whole multi-region walk;
    /// `progress_tokens` routes this region's tracked source into the
    /// request's shared aggregator.
    async fn dispatch_virt_region_inlay_hint(
        &self,
        ctx: RangeRequestContext,
        progress_tokens: Option<HashMap<String, NumberOrString>>,
        revision: crate::lsp::bridge::HostRevision,
    ) -> FanInResult<Option<Vec<InlayHint>>> {
        let pool = self.bridge.pool_arc();
        let range = ctx.range;
        let send = |t: FanOutTask| async move {
            t.pool
                .send_inlay_hint_request(
                    &t.server_name,
                    &t.server_config,
                    &t.uri,
                    range,
                    t.region_end(),
                    &t.injection_language,
                    &t.region_id,
                    t.offset,
                    &t.virtual_content,
                    revision,
                    t.upstream_id,
                    t.client_progress_token,
                )
                .await
        };
        let is_nonempty = |opt: &Option<Vec<InlayHint>>| matches!(opt, Some(v) if !v.is_empty());
        match progress_tokens {
            Some(tokens) => {
                dispatch_preferred_with_tokens(&ctx.document, pool, send, is_nonempty, None, tokens)
                    .await
            }
            None => dispatch_preferred(&ctx.document, pool, send, is_nonempty, None).await,
        }
    }

    pub(crate) async fn inlay_hint_resolve_impl(&self, hint: InlayHint) -> Result<InlayHint> {
        let Some(envelope) = extract_inlay_hint_envelope(&hint) else {
            return Ok(hint);
        };
        // One parse serves every gate below. An unparsable host URI can only
        // be a mangled echo and fails soft like any other stale envelope.
        let Ok(host_url) = url::Url::parse(&envelope.host_uri) else {
            log::debug!(
                target: "kakehashi::bridge",
                "inlayHint/resolve: envelope host URI {:?} does not parse; returning hint unresolved",
                envelope.host_uri
            );
            return Ok(hint);
        };
        // Every fail-soft exit below is the steady state of a hint the editor
        // kept past an edit, so it logs at debug like the sibling gates do.
        // Lifetime first: a hint from a closed and reopened document (whose
        // revision can match the reopened one's) would otherwise park on the
        // reopened lifetime's parse only to be refused after the reply.
        if !self.host_incarnation_is_current(&host_url, envelope.incarnation) {
            log::debug!(
                target: "kakehashi::bridge",
                "inlayHint/resolve: {} was reopened since the hint was produced; returning hint unresolved",
                envelope.host_uri
            );
            return Ok(hint);
        }
        if !self.inlay_hint_content_is_fresh(&host_url, &envelope) {
            log::debug!(
                target: "kakehashi::bridge",
                "inlayHint/resolve: {} was revised since the hint was produced; returning hint unresolved",
                envelope.host_uri
            );
            return Ok(hint);
        }
        let region = if envelope.is_host_layer() {
            None
        } else {
            // `didChange` clears the tree and reparses off-ingress; a resolve
            // issued in that window would find no snapshot and fail soft as a
            // stale region. Wait (bounded) for the current parse before
            // rebuilding the region.
            self.wait_for_resolve_parse(&host_url).await;
            let Some((offset, region_end, contiguous, live_language)) =
                self.inlay_hint_region_geometry(&host_url, &envelope)
            else {
                log::debug!(
                    target: "kakehashi::bridge",
                    "inlayHint/resolve: region {} is stale; returning hint unresolved",
                    envelope.region_id
                );
                return Ok(hint);
            };
            if !inlay_hint_region_is_resolvable(&envelope, &offset, contiguous, &live_language) {
                log::debug!(
                    target: "kakehashi::bridge",
                    "inlayHint/resolve: region {} moved or is no longer contiguous; returning hint unresolved",
                    envelope.region_id
                );
                return Ok(hint);
            }
            Some((offset, region_end))
        };

        // Kept for the post-response check; the gates above return `hint`
        // itself, so only a resolve that is actually dispatched pays for it.
        let unresolved = hint.clone();
        let settings = self.settings_manager.load_settings();
        let pool = self.bridge.pool_arc();
        let upstream_id = current_upstream_id();
        let (cancel_rx, _cancel_guard) = self.subscribe_cancel(upstream_id.as_ref());
        let sweep_id = upstream_id.clone();
        let read_host = |uri: &url::Url| self.host_resolve_snapshot(uri);
        let dispatch =
            pool.dispatch_inlay_hint_resolve(hint, &settings, upstream_id, region, &read_host);
        let _sweep = crate::lsp::lsp_impl::bridge_context::UpstreamRegistrySweepGuard::new(
            std::sync::Arc::clone(&pool),
            sweep_id,
        );
        let resolved = match cancel_rx {
            Some(rx) => tokio::select! {
                biased;
                _ = rx => Err(tower_lsp_server::jsonrpc::Error::request_cancelled()),
                hint = dispatch => Ok(hint),
            },
            None => Ok(dispatch.await),
        }?;

        // A later didChange/didClose is allowed to proceed once the resolve was
        // enqueued. Revalidate after the response so lazy edits/locations
        // computed against the content this resolve observed are not
        // surfaced into a revised or reopened document. The region is
        // deliberately not rebuilt a second time (an injection walk over the
        // whole tree): a content edit advances the version, a reopen changes
        // the incarnation, and a settings/query reload that could re-track
        // the region invalidates every parse, which advances the version as
        // well (`Document::invalidate_parse`), so the two stamps cover every
        // way the geometry can move.
        if !self.inlay_hint_response_is_current(&host_url, &envelope, &pool) {
            log::debug!(
                target: "kakehashi::bridge",
                "inlayHint/resolve: {} was revised or reopened while resolving; returning hint unresolved",
                envelope.host_uri
            );
            return Ok(unresolved);
        }
        Ok(resolved)
    }

    /// Whether a resolved hint still belongs where its envelope was minted:
    /// the document is neither revised nor reopened, nor its region prepared
    /// meanwhile (an epoch move gaining its pair a peer), whose response is
    /// in a prepared text's coordinates the envelope's offset does not map.
    fn inlay_hint_response_is_current(
        &self,
        host_url: &url::Url,
        envelope: &InlayHintEnvelope,
        pool: &crate::lsp::bridge::LanguageServerPool,
    ) -> bool {
        self.inlay_hint_envelope_is_fresh(host_url, envelope, pool)
            && (envelope.is_host_layer()
                || !self.bridge.region_coordinates_may_be_prepared(
                    host_url,
                    &envelope.injection_language,
                    &envelope.region_id,
                ))
    }

    fn inlay_hint_envelope_is_fresh(
        &self,
        host_url: &url::Url,
        envelope: &InlayHintEnvelope,
        pool: &crate::lsp::bridge::LanguageServerPool,
    ) -> bool {
        self.inlay_hint_content_is_fresh(host_url, envelope)
            && envelope
                .incarnation
                .is_some_and(|expected| pool.current_host_incarnation(host_url) == Some(expected))
    }

    fn inlay_hint_content_is_fresh(
        &self,
        host_url: &url::Url,
        envelope: &InlayHintEnvelope,
    ) -> bool {
        envelope.content_version.is_some_and(|expected| {
            self.documents
                .get(host_url)
                .is_some_and(|document| document.content_version() == expected)
        })
    }

    fn inlay_hint_region_geometry(
        &self,
        host_url: &url::Url,
        envelope: &InlayHintEnvelope,
    ) -> Option<(
        crate::lsp::bridge::RegionOffset,
        tower_lsp_server::ls_types::Position,
        bool,
        String,
    )> {
        resolve_region_offset(
            &self.documents,
            &self.language,
            &self.bridge,
            host_url,
            &envelope.region_id,
        )
    }
}

/// Whether the live region still matches what the envelope was minted from:
/// contiguous, at the same offset, and of the same injection language. The
/// language is client-echoed data that names the virtual document the
/// request goes to; an empty or different one would address a document the
/// producer never opened (and trips the virtual-URI invariant in debug
/// builds), so it fails soft here with the rest.
fn inlay_hint_region_is_resolvable(
    envelope: &InlayHintEnvelope,
    offset: &crate::lsp::bridge::RegionOffset,
    contiguous: bool,
    live_language: &str,
) -> bool {
    contiguous && envelope.offset.describes(offset) && envelope.injection_language == live_language
}

/// Clip a host `range` already clamped to a region to the region's embedded
/// text. Each endpoint moves past its line's stripped prefix (`offset`'s
/// per-line column), and the end stops at `text_end`, the host position of
/// the virtual document's end: the closing-fence line's prefix lies past it
/// (the virtual document's last line is the empty one after the final line
/// break), and an end there would translate past the virtual EOF. `None`
/// when no embedded text remains: a range starting past `text_end`, a
/// non-empty range covering only prefix bytes, or a caret inside a prefix.
fn clip_to_region_text(
    range: Range,
    offset: &crate::lsp::bridge::RegionOffset,
    text_end: tower_lsp_server::ls_types::Position,
) -> Option<Range> {
    if range.start > text_end {
        return None;
    }
    let snap = |position: tower_lsp_server::ls_types::Position| {
        let text_start = position
            .line
            .checked_sub(offset.line())
            .map_or(0, |virtual_line| offset.column_for_line(virtual_line));
        tower_lsp_server::ls_types::Position {
            character: position.character.max(text_start),
            ..position
        }
    };
    let start = snap(range.start);
    let end = snap(range.end.min(text_end)).min(text_end);
    if start > end {
        return None;
    }
    let clipped = Range { start, end };
    let emptied = clipped.start == clipped.end && (range.start != range.end || clipped != range);
    (!emptied).then_some(clipped)
}

/// Merge the per-region fan-in results of one request in document order.
///
/// Any region that answered makes the merge an answer, with every answering
/// region's hints. Only when none answered does it report no result (once,
/// counting every region's errors), so a request over several regions logs
/// as one request; next to an answer, a region's errors are only in the
/// server log, where the fan-in wrote them. When a single region answered,
/// its hints keep the server's order.
///
/// When several regions answered, the hints are stably sorted by `position`:
/// regions come in document order of their starts, but overlapping
/// same-depth regions interleave, so appending alone would not keep the
/// hints in document order. Hints at one position keep the order of their
/// regions, then of the server's answer.
fn merge_region_results<T, K: Ord>(
    results: Vec<FanInResult<Option<Vec<T>>>>,
    position: impl Fn(&T) -> K,
) -> FanInResult<Option<Vec<T>>> {
    let mut merged: Option<Vec<T>> = None;
    let mut answered = 0usize;
    let mut errors = None;
    for result in results {
        match result {
            FanInResult::Done(Some(items)) => {
                answered += 1;
                merged.get_or_insert_with(Vec::new).extend(items);
            }
            FanInResult::Done(None) => {}
            FanInResult::NoResult { errors: e } => *errors.get_or_insert(0) += e,
            FanInResult::Cancelled => return FanInResult::Cancelled,
        }
    }
    if answered > 1
        && let Some(items) = merged.as_mut()
    {
        items.sort_by_key(|item| position(item));
    }
    match (merged, errors) {
        (Some(items), _) => FanInResult::Done(Some(items)),
        (None, Some(errors)) => FanInResult::NoResult { errors },
        (None, None) => FanInResult::Done(None),
    }
}

struct HostInlayHints {
    hints: Vec<InlayHint>,
    server_name: String,
    host_uri: String,
    incarnation: Option<u64>,
    content_version: u64,
    connection_generation: u64,
    server_resolves: bool,
    connection_key: crate::lsp::bridge::ConnectionKey,
}

impl HostInlayHints {
    fn into_enveloped_hints(mut self) -> Vec<InlayHint> {
        envelope_host_inlay_hints(
            &mut self.hints,
            &self.server_name,
            &self.host_uri,
            InlayHintDocumentRevision {
                incarnation: self.incarnation,
                content_version: self.content_version,
            },
            self.connection_generation,
            &self.connection_key,
            self.server_resolves,
        );
        self.hints
    }
}

/// One layer's hints in the order they are shown, each with the index of its
/// source in `sources`: the virt layer's hints of several regions interleave,
/// and each prepared region has its own map.
struct SourcedHints {
    hints: Vec<(usize, InlayHint)>,
    sources: Vec<Sourced<()>>,
}

impl SourcedHints {
    /// Hints read through no prepared map: the host layer's.
    fn unprepared(hints: Vec<InlayHint>) -> Self {
        Self {
            hints: hints.into_iter().map(|hint| (0, hint)).collect(),
            sources: vec![Sourced::unprepared(())],
        }
    }

    /// The chosen hints once their edits were checked against the host text
    /// (`current` for each source): as they are, or, their own region's
    /// edits stale, shown without them, as a position still is.
    fn into_current(self, current: impl Fn(&Sourced<()>) -> bool) -> Vec<InlayHint> {
        let current: Vec<bool> = self.sources.iter().map(current).collect();
        self.hints
            .into_iter()
            .map(|(source, mut hint)| {
                if !current[source] {
                    hint.text_edits = None;
                }
                hint
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_hints_stay_shown_without_their_edits() {
        let hint: InlayHint = serde_json::from_value(serde_json::json!({
            "position": {"line": 0, "character": 1},
            "label": ": x",
            "textEdits": [{
                "range": {"start": {"line": 0, "character": 1}, "end": {"line": 0, "character": 1}},
                "newText": ": x"
            }]
        }))
        .unwrap();
        let kept = SourcedHints::unprepared(vec![hint.clone()]).into_current(|_| true);
        assert!(kept[0].text_edits.is_some());
        let stale = SourcedHints::unprepared(vec![hint.clone()]).into_current(|_| false);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].text_edits, None);
        assert_eq!(stale[0].position, hint.position);

        // Hints of two regions, interleaved: only the stale region's lose
        // their edits.
        let answered = std::cell::Cell::new(false);
        let hints = SourcedHints {
            hints: [0, 1, 0].map(|region| (region, hint.clone())).to_vec(),
            sources: vec![Sourced::unprepared(()), Sourced::unprepared(())],
        }
        .into_current(|_| !answered.replace(true));
        let edits: Vec<_> = hints.iter().map(|hint| hint.text_edits.is_some()).collect();
        assert_eq!(edits, [true, false, true]);
    }

    fn envelope() -> InlayHintEnvelope {
        serde_json::from_value(serde_json::json!({
            "origin": "test",
            "host_uri": "file:///test.md",
            "region_id": "region",
            "injection_language": "lua",
            "incarnation": 1,
            "content_version": 1,
            "connection_generation": 1,
            "offset": { "line": 3, "column": 2 },
            "inner": null
        }))
        .unwrap()
    }

    fn render(result: FanInResult<Option<Vec<u8>>>) -> String {
        format!("{result:?}")
    }

    /// One region's result passes through as it is.
    #[test]
    fn merge_region_results_passes_a_single_region_through() {
        for single in [
            FanInResult::Done(Some(vec![1])),
            FanInResult::Done(Some(vec![])),
            FanInResult::Done(None),
            FanInResult::NoResult { errors: 0 },
            FanInResult::NoResult { errors: 2 },
            FanInResult::Cancelled,
        ] {
            let expected = render(match &single {
                FanInResult::Done(v) => FanInResult::Done(v.clone()),
                FanInResult::NoResult { errors } => FanInResult::NoResult { errors: *errors },
                FanInResult::Cancelled => FanInResult::Cancelled,
            });
            assert_eq!(
                render(merge_region_results(vec![single], |item| *item)),
                expected
            );
        }
    }

    #[test]
    fn merge_region_results_appends_answers_in_document_order() {
        let merged = merge_region_results(
            vec![
                FanInResult::Done(Some(vec![1, 2])),
                FanInResult::NoResult { errors: 1 },
                FanInResult::Done(None),
                FanInResult::Done(Some(vec![3])),
            ],
            |item| *item,
        );
        assert_eq!(
            render(merged),
            render(FanInResult::Done(Some(vec![1, 2, 3])))
        );
    }

    /// Overlapping same-depth regions (#350) interleave their hints, so
    /// appending them region by region would break document order: the
    /// merge sorts by position, stably, so hints at one position keep the
    /// order they arrived in (region order, then each response's order).
    #[test]
    fn merge_region_results_orders_interleaved_regions_by_position() {
        let merged = merge_region_results(
            vec![
                FanInResult::Done(Some(vec![(3, 'a'), (9, 'a')])),
                FanInResult::Done(Some(vec![(4, 'b'), (3, 'b'), (8, 'b')])),
            ],
            |&(line, _)| line,
        );
        let FanInResult::Done(Some(items)) = merged else {
            panic!("expected merged hints");
        };
        assert_eq!(items, [(3, 'a'), (3, 'b'), (4, 'b'), (8, 'b'), (9, 'a')]);
    }

    /// Enough hints at few positions that an unstable sort would reorder
    /// them; short slices are sorted stably either way.
    #[test]
    fn merge_region_results_keeps_the_order_of_hints_at_one_position() {
        let region = |tag: u32| (0..100).map(|n| (n % 3, tag, n)).collect::<Vec<_>>();
        let merged = merge_region_results(
            vec![
                FanInResult::Done(Some(region(0))),
                FanInResult::Done(Some(region(1))),
            ],
            |&(position, _, _)| position,
        );
        let FanInResult::Done(Some(items)) = merged else {
            panic!("expected merged hints");
        };
        assert_eq!(items.len(), 200);
        assert!(items.is_sorted(), "{items:?}");
    }

    /// A single region's hints keep the server's own order, even unsorted.
    #[test]
    fn merge_region_results_leaves_a_single_regions_order_alone() {
        let merged = merge_region_results(
            vec![
                FanInResult::Done(Some(vec![9, 3])),
                FanInResult::Done(None),
                FanInResult::NoResult { errors: 0 },
            ],
            |item| *item,
        );
        assert_eq!(render(merged), render(FanInResult::Done(Some(vec![9, 3]))));
    }

    /// With no region answering, the request reports no result once, with
    /// every region's errors, so its log level reflects any failure.
    #[test]
    fn merge_region_results_reports_no_result_once_with_all_errors() {
        let merged = merge_region_results(
            vec![
                FanInResult::<Option<Vec<u8>>>::NoResult { errors: 1 },
                FanInResult::Done(None),
                FanInResult::NoResult { errors: 2 },
            ],
            |item| *item,
        );
        assert_eq!(render(merged), render(FanInResult::NoResult { errors: 3 }));
        let merged = merge_region_results(
            vec![
                FanInResult::<Option<Vec<u8>>>::Done(None),
                FanInResult::Done(None),
            ],
            |item| *item,
        );
        assert_eq!(render(merged), render(FanInResult::Done(None)));
    }

    fn range(start: (u32, u32), end: (u32, u32)) -> Range {
        Range {
            start: tower_lsp_server::ls_types::Position::new(start.0, start.1),
            end: tower_lsp_server::ls_types::Position::new(end.0, end.1),
        }
    }

    /// A virtual end past every range the prefix tests use.
    const FAR: tower_lsp_server::ls_types::Position = tower_lsp_server::ls_types::Position {
        line: 9,
        character: 0,
    };

    /// A quoted fence whose one content line is host line 1. The virtual
    /// document's empty last line maps to the closing-fence line with offset
    /// 0, so its end is host (2,0), before the closing `> `.
    fn blockquoted() -> (
        crate::lsp::bridge::RegionOffset,
        tower_lsp_server::ls_types::Position,
    ) {
        (
            crate::lsp::bridge::RegionOffset::with_per_line_offsets(1, vec![2, 0]),
            tower_lsp_server::ls_types::Position::new(2, 0),
        )
    }

    #[test]
    fn clip_to_region_text_stops_at_the_virtual_end() {
        let (offset, text_end) = blockquoted();
        assert_eq!(
            clip_to_region_text(range((1, 2), (2, 2)), &offset, text_end),
            Some(range((1, 2), (2, 0)))
        );
        assert_eq!(
            clip_to_region_text(range((1, 4), (1, 6)), &offset, text_end),
            Some(range((1, 4), (1, 6)))
        );
    }

    #[test]
    fn clip_to_region_text_drops_a_range_inside_the_closing_prefix() {
        let (offset, text_end) = blockquoted();
        assert_eq!(
            clip_to_region_text(range((2, 0), (2, 1)), &offset, text_end),
            None
        );
        assert_eq!(
            clip_to_region_text(range((2, 0), (2, 2)), &offset, text_end),
            None
        );
        assert_eq!(
            clip_to_region_text(range((2, 1), (2, 1)), &offset, text_end),
            None
        );
        // A caret exactly at the virtual end is a valid position there.
        assert_eq!(
            clip_to_region_text(range((2, 0), (2, 0)), &offset, text_end),
            Some(range((2, 0), (2, 0)))
        );
    }

    /// A region at host line 1 whose lines carry a two-column prefix.
    fn prefixed() -> crate::lsp::bridge::RegionOffset {
        crate::lsp::bridge::RegionOffset::with_per_line_offsets(1, vec![2, 2, 2])
    }

    #[test]
    fn clip_to_region_text_drops_a_range_inside_a_prefix() {
        assert_eq!(
            clip_to_region_text(range((2, 0), (2, 1)), &prefixed(), FAR),
            None
        );
        assert_eq!(
            clip_to_region_text(range((2, 0), (2, 2)), &prefixed(), FAR),
            None
        );
        assert_eq!(
            clip_to_region_text(range((2, 1), (2, 1)), &prefixed(), FAR),
            None
        );
    }

    #[test]
    fn clip_to_region_text_moves_prefix_endpoints_to_the_text() {
        assert_eq!(
            clip_to_region_text(range((2, 1), (2, 5)), &prefixed(), FAR),
            Some(range((2, 2), (2, 5)))
        );
        assert_eq!(
            clip_to_region_text(range((1, 4), (3, 0)), &prefixed(), FAR),
            Some(range((1, 4), (3, 2)))
        );
    }

    /// Ranges already on embedded text, including a caret at a line's text
    /// start and any range in a region without prefixes, are kept as they
    /// are.
    #[test]
    fn clip_to_region_text_keeps_ranges_on_text() {
        for kept in [
            range((2, 2), (2, 2)),
            range((1, 2), (3, 7)),
            range((2, 3), (2, 4)),
        ] {
            assert_eq!(clip_to_region_text(kept, &prefixed(), FAR), Some(kept));
        }
        let unprefixed = crate::lsp::bridge::RegionOffset::with_per_line_offsets(3, vec![0, 0]);
        for kept in [range((3, 0), (4, 0)), range((4, 0), (4, 0))] {
            assert_eq!(clip_to_region_text(kept, &unprefixed, FAR), Some(kept));
        }
    }

    /// A hint minted while its document went as is, resolved once the
    /// region is prepared: the region is not rebuilt for it, so the resolve
    /// goes nowhere — edits its server computes now are in a prepared
    /// text's coordinates, which the as-is envelope cannot map back.
    #[tokio::test]
    async fn a_hint_minted_as_is_is_not_resolved_once_its_region_is_prepared() {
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
        let mut envelope = envelope();
        envelope.host_uri = uri.to_string();
        envelope.region_id = region.region_id.clone();
        envelope.injection_language = "rust".to_string();

        let (incarnation, content_version) = server
            .documents
            .get(&uri)
            .map(|document| (document.incarnation(), document.content_version()))
            .unwrap();
        envelope.incarnation = Some(incarnation);
        envelope.content_version = Some(content_version);
        let pool = server.bridge.pool_arc();
        pool.open_host_incarnation(&uri, incarnation).await;

        // As is: the region is rebuilt for the resolve, and its response
        // surfaces.
        assert!(server.inlay_hint_region_geometry(&uri, &envelope).is_some());
        assert!(server.inlay_hint_response_is_current(&uri, &envelope, &pool));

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
                virtual_text: &region.content,
                gaps: &[],
            },
            crate::lsp::bridge::PrepareAnswer::Prepared(Arc::new(
                crate::lsp::bridge::apply_prepare_result(
                    &region.content,
                    &crate::lsp::bridge::VirtualLayout::single(&region.content),
                    Some(answer),
                )
                .unwrap(),
            )),
            true,
        );
        assert!(server.inlay_hint_region_geometry(&uri, &envelope).is_none());
        // Nor does a response for it that was asked before.
        assert!(!server.inlay_hint_response_is_current(&uri, &envelope, &pool));
    }

    #[test]
    fn inlay_hint_resolve_rejects_non_contiguous_region() {
        let envelope = envelope();
        let offset = crate::lsp::bridge::RegionOffset::new(3, 2);

        assert!(inlay_hint_region_is_resolvable(
            &envelope, &offset, true, "lua"
        ));
        assert!(!inlay_hint_region_is_resolvable(
            &envelope, &offset, false, "lua"
        ));
    }

    /// The envelope's language is client-echoed and names the virtual
    /// document the request is sent to; one that no longer matches the live
    /// region, or was emptied, must fail soft before a URI is built from it.
    #[test]
    fn inlay_hint_resolve_rejects_a_region_whose_language_differs() {
        let mut envelope = envelope();
        let offset = crate::lsp::bridge::RegionOffset::new(3, 2);

        assert!(!inlay_hint_region_is_resolvable(
            &envelope, &offset, true, "python"
        ));
        envelope.injection_language.clear();
        assert!(!inlay_hint_region_is_resolvable(
            &envelope, &offset, true, "lua"
        ));
    }

    /// A region that moved (a different start line or first-line column) or
    /// whose per-line column table changed is a different geometry from the
    /// one the envelope was minted under; contiguity alone must not admit it.
    #[test]
    fn inlay_hint_resolve_rejects_a_region_whose_offset_moved() {
        let envelope = envelope();

        let moved = crate::lsp::bridge::RegionOffset::new(4, 2);
        assert!(!inlay_hint_region_is_resolvable(
            &envelope, &moved, true, "lua"
        ));
        let shifted_column = crate::lsp::bridge::RegionOffset::new(3, 3);
        assert!(!inlay_hint_region_is_resolvable(
            &envelope,
            &shifted_column,
            true,
            "lua"
        ));
        let per_line = crate::lsp::bridge::RegionOffset::with_per_line_offsets(3, vec![2, 1]);
        assert!(!inlay_hint_region_is_resolvable(
            &envelope, &per_line, true, "lua"
        ));
    }
}
