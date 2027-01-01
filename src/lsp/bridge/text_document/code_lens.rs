//! Code lens request handling for bridge connections, with host/virtual
//! coordinate transformation and `codeLens/resolve` routing (#355).
//!
//! The `textDocument/codeLens` request operates on the entire document (no
//! position parameter, like document link); `codeLens/resolve` takes a single
//! lens as its complete params — see `dispatch_code_lens_resolve`.
//!
//! A lens gets a routing envelope in `lens.data` on either layer under one
//! rule (`bridge::envelope::should_envelope`): its origin advertises
//! `codeLens/resolve`, or its payload squats on the reserved key. That lets a
//! later `codeLens/resolve` be sent to the origin downstream server; lenses
//! from a non-resolving origin stay bare. Unresolved lenses (no `command`,
//! only `data`) are forwarded instead of dropped — servers like rust-analyzer
//! return mostly-unresolved lenses by design.
//!
//! Both layers bind a lens to the exact process that produced it: the
//! envelope carries the producing connection's pool key and generation, and
//! resolve looks that connection up by key instead of re-deriving one, so a
//! relaunch or a routing-key change never hands process-owned lens data to a
//! replacement (the documentLink twin follows the same rule).
//!
//! Resolution fails soft for regions that moved or whose text changed, missing
//! servers, replaced producers, connection errors, and parse failures: the
//! lens returns unresolved with its envelope intact. Client cancellation is the exception
//! and surfaces as `RequestCancelled`; clients re-request lenses on change,
//! so the ordinary fail-soft window is short (#355 maintainer decision).
//!
//! Requests are queued via the channel-based writer task (`send_request()`) for
//! FIFO ordering with other messages (ls-bridge-message-ordering single-writer loop).

use std::io;
use std::sync::Arc;

use log::{debug, warn};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower_lsp_server::ls_types::{CodeLens, NumberOrString};
use url::Url;

use super::super::pool::{
    ConnectionKey, ConnectionState, HeldNote, LanguageServerPool, UpstreamId,
};
use super::super::protocol::{
    JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri, WholeDocumentRequestParams,
    build_whole_document_request_with_progress, response_has_jsonrpc_error,
    translate_host_range_to_virtual, translate_virtual_range_to_host,
};
use super::completion::EnvelopeOffset;
use super::host::{HostResolveContext, HostResolveReader};
use crate::config::settings::{BridgeServerConfig, WorkspaceSettings};
use crate::config::{merge_bridge_server_configs, resolve_with_wildcard};
use crate::lsp::bridge::RequestText;
use crate::lsp::bridge::actor::RouterCleanupGuard;
use crate::lsp::bridge::envelope::{
    ENVELOPE_KEY, listed_text_stamp, nests_reserved_key, should_envelope, wrap_envelope,
};

/// Envelope stored in `CodeLens.data` for routing `codeLens/resolve` (#355).
///
/// Carries everything resolve-time routing and fail-soft staleness checking
/// need: the origin server, the host document and region the lens came from,
/// the offset snapshot for coordinate translation, and the downstream's
/// original `data` (preserved verbatim).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct CodeLensEnvelope {
    /// Server name identifying which downstream produced the lens.
    pub(crate) origin: String,
    /// Host document URI the lens belongs to (resolve params carry no
    /// textDocument, so the envelope must).
    pub(crate) host_uri: String,
    /// ULID of the injection region the lens came from; resolve-time staleness
    /// checks look it up in the node tracker (fail-soft when invalidated).
    pub(crate) region_id: String,
    /// Injection language needed to reconstruct the routed virtual URI during
    /// a later `codeLens/resolve` request.
    pub(crate) injection_language: String,
    /// Host open incarnation that produced this lens. Missing for legacy data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) incarnation: Option<u64>,
    /// Generation of the producing pooled connection, on either layer.
    /// Resolve must not hand process-owned data to a replacement process
    /// under the same key, so a moved generation fails soft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) connection_generation: Option<u64>,
    /// Exact pool key of the producing connection, on either layer.
    /// Generations are local to a key, so the key and generation together
    /// identify the process; resolve looks the producer up by this key and
    /// never re-derives one from the host URI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) connection_key: Option<ConnectionKey>,
    /// Region offset snapshot for coordinate translation at resolve time.
    pub(crate) offset: EnvelopeOffset,
    /// The block's text the lens was made for
    /// ([`listed_text_stamp`]). `None` on the host layer, whose lenses are
    /// resolved against the document's current text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) text_stamp: Option<String>,
    /// The downstream server's original `data` value (preserved verbatim).
    pub(crate) inner: Option<Value>,
    /// Host-layer lens: coordinates and URI already name the real document,
    /// so resolve forwards the item verbatim without region translation.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) host_layer: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl CodeLensEnvelope {
    pub(crate) fn is_host_layer(&self) -> bool {
        self.host_layer && self.region_id.is_empty()
    }
}

/// Context needed to create envelopes during code lens response processing.
struct CodeLensEnvelopeContext<'a> {
    server_name: &'a str,
    host_uri: &'a str,
    region_id: &'a str,
    injection_language: &'a str,
    incarnation: Option<u64>,
    connection_generation: Option<u64>,
    connection_key: Option<&'a ConnectionKey>,
    offset: &'a RegionOffset,
    text_stamp: Option<&'a str>,
    host_layer: bool,
}

/// Wrap `lens.data` in a Kakehashi envelope for origin tracking.
fn envelope_lens_data(lens: &mut CodeLens, ctx: &CodeLensEnvelopeContext) {
    let inner = lens.data.take();
    let envelope = CodeLensEnvelope {
        origin: ctx.server_name.to_string(),
        host_uri: ctx.host_uri.to_string(),
        region_id: ctx.region_id.to_string(),
        injection_language: ctx.injection_language.to_string(),
        incarnation: ctx.incarnation,
        connection_generation: ctx.connection_generation,
        connection_key: ctx.connection_key.cloned(),
        offset: EnvelopeOffset::from(ctx.offset),
        text_stamp: ctx.text_stamp.map(str::to_string),
        inner: None,
        host_layer: ctx.host_layer,
    };
    lens.data = Some(wrap_envelope(&envelope, inner));
}

/// Extract the envelope from a lens's `data` without modifying the lens.
///
/// Returns `None` if `data` is absent or not an envelope.
pub(crate) fn extract_code_lens_envelope(lens: &CodeLens) -> Option<CodeLensEnvelope> {
    let data = lens.data.as_ref()?;
    let wrapper = data.get(ENVELOPE_KEY)?;
    serde_json::from_value(wrapper.clone()).ok()
}

/// Extract the envelope and restore the original `data` value.
///
/// On success, `lens.data` is set back to the downstream's original value
/// (`inner`). Returns `None` if not an envelope (lens unchanged).
pub(crate) fn strip_code_lens_envelope(lens: &mut CodeLens) -> Option<CodeLensEnvelope> {
    let mut envelope = extract_code_lens_envelope(lens)?;
    lens.data = envelope.inner.take();
    Some(envelope)
}

/// Restore the envelope into a lens's `data` field (fail-soft return path).
fn re_envelope_lens(lens: &mut CodeLens, envelope: &CodeLensEnvelope) {
    // Written as a fresh mint writes it, but keeping the mark of a lens
    // minted from a prepared document (see `EnvelopeOffset::rewritten`).
    // Field by field: the offset is rewritten, not cloned to be dropped.
    let rebuilt = CodeLensEnvelope {
        origin: envelope.origin.clone(),
        host_uri: envelope.host_uri.clone(),
        region_id: envelope.region_id.clone(),
        injection_language: envelope.injection_language.clone(),
        incarnation: envelope.incarnation,
        connection_generation: envelope.connection_generation,
        connection_key: envelope.connection_key.clone(),
        offset: envelope.offset.rewritten(),
        inner: None,
        text_stamp: envelope.text_stamp.clone(),
        host_layer: envelope.host_layer,
    };
    lens.data = Some(wrap_envelope(&rebuilt, lens.data.take()));
}

pub(crate) fn envelope_host_code_lenses(
    lenses: &mut [CodeLens],
    server_name: &str,
    host_uri: &str,
    incarnation: Option<u64>,
    connection_generation: u64,
    connection_key: &ConnectionKey,
    server_resolves: bool,
) {
    let offset = RegionOffset::new(0, 0);
    let ctx = CodeLensEnvelopeContext {
        server_name,
        host_uri,
        region_id: "",
        injection_language: "",
        incarnation,
        connection_generation: Some(connection_generation),
        connection_key: Some(connection_key),
        offset: &offset,
        text_stamp: None,
        host_layer: true,
    };
    for lens in lenses {
        if should_envelope(lens.data.as_ref(), server_resolves) {
            envelope_lens_data(lens, &ctx);
        }
    }
}

impl LanguageServerPool {
    /// Send a code lens request and wait for the response.
    ///
    /// Delegates to [`execute_bridge_request_with_handle`](Self::execute_bridge_request_with_handle) for the
    /// full lifecycle, providing code-lens-specific request building and response
    /// transformation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_code_lens_request(
        &self,
        server_name: &str,
        server_config: &BridgeServerConfig,
        host_uri: &Url,
        injection_language: &str,
        region_id: &str,
        offset: RegionOffset,
        virtual_content: &RequestText,
        upstream_request_id: Option<UpstreamId>,
        client_progress_token: Option<NumberOrString>,
    ) -> io::Result<Option<Vec<CodeLens>>> {
        let host_incarnation = self.current_host_incarnation(host_uri);
        let handle = self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                host_uri,
                injection_language,
                region_id,
            )
            .await?;
        if !handle.has_capability("textDocument/codeLens") {
            return Ok(None);
        }
        // Bind the lenses to this exact process: resolve looks the producer
        // up by key and generation and never hands process-owned data to a
        // replacement (the host layer stamps the same pair). Reading the
        // generation before the send is safe: it only advances under the
        // `connections` lock as the handle is retired, and the send below
        // re-verifies this handle under that same lock — a bump before the
        // send fails the send, a bump after it leaves the lenses stamped with
        // a generation the resolve side rejects.
        let connection_key = handle.key().clone();
        let connection_generation = self.document_connection_generation(&connection_key);
        // Read resolve support when the RESPONSE arrives, as the host layer
        // does: a dynamic `resolveProvider` registration can land between
        // send and reply, and the envelope decision should see it.
        let origin = Arc::clone(&handle);
        let host_uri_string = host_uri.to_string();
        self.execute_bridge_request_with_handle(
            handle,
            host_uri,
            injection_language,
            region_id,
            &offset,
            virtual_content,
            upstream_request_id,
            |virtual_uri, request_id| {
                build_code_lens_request(virtual_uri, request_id, client_progress_token)
            },
            |response, ctx| {
                let text_stamp = listed_text_stamp(virtual_content, ctx.offset);
                let envelope_ctx = CodeLensEnvelopeContext {
                    server_name,
                    host_uri: &host_uri_string,
                    region_id,
                    injection_language,
                    incarnation: host_incarnation,
                    connection_generation: Some(connection_generation),
                    connection_key: Some(&connection_key),
                    offset: ctx.offset,
                    text_stamp: Some(&text_stamp),
                    host_layer: false,
                };
                transform_code_lens_response_to_host(
                    response,
                    ctx.offset,
                    origin.has_capability("codeLens/resolve"),
                    &envelope_ctx,
                )
            },
        )
        .await
    }

    /// Route a `codeLens/resolve` request to the origin downstream server.
    ///
    /// Strips the Kakehashi envelope to identify the origin server (a lens
    /// without one wasn't produced by the injection bridge and passes through
    /// unchanged), looks up the server config from `settings`, and forwards
    /// the lens with its range translated back to virtual coordinates. The
    /// caller (lsp_impl) has already verified the region is not stale. Every
    /// failure path returns the lens unresolved with its envelope restored
    /// (fail-soft, #355).
    pub(crate) async fn dispatch_code_lens_resolve(
        &self,
        mut lens: CodeLens,
        settings: &WorkspaceSettings,
        upstream_id: Option<UpstreamId>,
        read_host: HostResolveReader<'_>,
    ) -> CodeLens {
        let Some(envelope) = strip_code_lens_envelope(&mut lens) else {
            return lens;
        };

        // A server that is no longer configured, or that the user has since
        // disabled, must not be respawned just to resolve a stale lens. Check
        // the allocation-free predicate first to fail fast, before paying for
        // resolve_with_wildcard's full config clone/merge.
        if !crate::config::is_server_spawnable(&settings.language_servers, &envelope.origin) {
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        }
        let Some(config) = resolve_with_wildcard(
            &settings.language_servers,
            &envelope.origin,
            merge_bridge_server_configs,
        ) else {
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        };

        self.send_code_lens_resolve_request(&config, lens, envelope, upstream_id, read_host)
            .await
    }

    /// Send a `codeLens/resolve` request to the exact downstream process that
    /// produced the lens, re-enveloping the resolved lens for return.
    ///
    /// The envelope's connection key and generation identify that process on
    /// both layers; a lens whose producer was replaced (or that never carried
    /// the pair) comes back unresolved without any connection being consulted.
    async fn send_code_lens_resolve_request(
        &self,
        server_config: &BridgeServerConfig,
        mut lens: CodeLens,
        envelope: CodeLensEnvelope,
        upstream_id: Option<UpstreamId>,
        read_host: HostResolveReader<'_>,
    ) -> CodeLens {
        let server_name = &envelope.origin;
        // One function serves both layers; tag the host one like the
        // completion and codeAction host paths do.
        let layer = if envelope.is_host_layer() {
            " (host)"
        } else {
            ""
        };
        let Ok(host_uri) = Url::parse(&envelope.host_uri) else {
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        };
        if envelope
            .incarnation
            .is_some_and(|expected| self.current_host_incarnation(&host_uri) != Some(expected))
        {
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        }
        // Both layers bind the lens to the exact process that produced it:
        // the envelope must name a live connection under the origin's own
        // key at the generation it was minted for. Anything else fails soft
        // here, before any connection is consulted — resolve never spawns or
        // selects a replacement for process-owned lens data.
        let Some(expected_generation) = envelope.connection_generation else {
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        };
        let Some(connection_key) = envelope
            .connection_key
            .as_ref()
            .filter(|key| key.server() == server_name)
        else {
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        };
        // Lock-free fail-soft for the steady-state stale lens (a generation
        // the key has long moved past); the lookup below re-compares under
        // the `connections` lock, so a purge racing this check cannot hand
        // back the replacement it installed.
        if self.document_connection_generation(connection_key) != expected_generation {
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        }
        let handle_result = self
            .ready_producer_by_key(connection_key, Some(server_config), expected_generation)
            .await
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "producer connection is no longer live",
                )
            });
        let handle = match handle_result {
            Ok(h) => h,
            Err(e) => {
                warn!(
                    target: "kakehashi::bridge",
                    "codeLens/resolve{layer}: failed to connect to {server_name}: {e}"
                );
                re_envelope_lens(&mut lens, &envelope);
                return lens;
            }
        };

        if !handle.has_capability("codeLens/resolve") {
            // Two ways here. The payload nests the reserved key: as far as
            // this branch can tell, the origin never advertised resolve and
            // the wrap existed only to nest it — steady state, so every
            // client resolve of that lens that clears the gates above
            // lands here; say so quietly. Otherwise the origin did advertise
            // and a respawn or dynamic unregister withdrew the capability
            // under the lens: anomalous.
            if nests_reserved_key(lens.data.as_ref()) {
                debug!(
                    target: "kakehashi::bridge",
                    "codeLens/resolve{layer}: {server_name:?} does not advertise resolveProvider; the lens was \
                     enveloped only to nest a reserved-key payload; returning unresolved"
                );
            } else {
                warn!(
                    target: "kakehashi::bridge",
                    "codeLens/resolve{layer}: {server_name:?} no longer advertises resolveProvider; returning unresolved"
                );
            }
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        }

        if envelope.is_host_layer() && envelope.incarnation.is_none() {
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        }

        // Route per-connection cancel state by this handle's pool key (#382).
        let connection_key = handle.key();

        // Register in the upstream request registry FIRST for cancel lookup.
        if let Some(ref id) = upstream_id {
            self.register_upstream_request_for_handle(id.clone(), &handle);
        }

        let (request_id, response_rx) =
            match handle.register_request_with_upstream(upstream_id.clone()) {
                Ok(pair) => pair,
                Err(e) => {
                    warn!(
                        target: "kakehashi::bridge",
                        "codeLens/resolve{layer}: failed to register request for {server_name}: {e}"
                    );
                    if let Some(ref id) = upstream_id {
                        self.unregister_upstream_request(id, connection_key);
                    }
                    re_envelope_lens(&mut lens, &envelope);
                    return lens;
                }
            };

        // The downstream produced this lens in VIRTUAL coordinates; translate
        // the (host) range back before sending. `lens.data` already carries the
        // downstream's original value (the caller stripped the envelope).
        let mut outgoing = lens.clone();
        if !envelope.is_host_layer() {
            let offset = RegionOffset::from(&envelope.offset);
            translate_host_range_to_virtual(&mut outgoing.range, &offset);
        }
        let request = build_code_lens_resolve_request(&outgoing, request_id);

        let mut router_guard = RouterCleanupGuard::new(Arc::clone(handle.router()), request_id);

        let mut held = HeldNote::default();
        let send_result = if envelope.is_host_layer() {
            self.enqueue_host_resolve(
                &handle,
                HostResolveContext {
                    uri: &host_uri,
                    incarnation: envelope.incarnation,
                    content_version: None,
                    connection_generation: envelope.connection_generation,
                    read: read_host,
                },
                request,
                request_id,
            )
            .await
        } else {
            let connections = self.connections().await;
            let producer_is_live = connections.get(connection_key).is_some_and(|current| {
                Arc::ptr_eq(current, &handle) && current.state() == ConnectionState::Ready
            });
            let generation_matches = envelope.connection_generation.is_some_and(|expected| {
                self.document_connection_generation(connection_key) == expected
            });
            if !producer_is_live || !generation_matches {
                Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "producer connection was replaced before resolve send",
                ))
            } else {
                // What the producer holds for the virtual document as the
                // resolve is queued: the reply (a command computed from it)
                // must be computed on that text.
                held = self.note_region_held(
                    &host_uri,
                    &envelope.injection_language,
                    &envelope.region_id,
                    connection_key,
                );
                handle.send_request(request, request_id).map_err(Into::into)
            }
        };
        if let Err(e) = send_result {
            warn!(
                target: "kakehashi::bridge",
                "codeLens/resolve{layer}: failed to send request for {server_name}: {e}"
            );
            if let Some(ref id) = upstream_id {
                self.unregister_upstream_request(id, connection_key);
            }
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        }

        let response = handle.wait_for_response(request_id, response_rx).await;
        router_guard.disarm();

        if let Some(ref id) = upstream_id {
            self.unregister_upstream_request(id, connection_key);
        }

        let response = match response {
            Ok(r) => r,
            Err(e) => {
                warn!(
                    target: "kakehashi::bridge",
                    "codeLens/resolve{layer} failed for server {server_name}: {e}"
                );
                re_envelope_lens(&mut lens, &envelope);
                return lens;
            }
        };

        let producer_is_still_live = {
            let connections = self.connections().await;
            connections.get(connection_key).is_some_and(|current| {
                Arc::ptr_eq(current, &handle)
                    && current.state() == ConnectionState::Ready
                    && envelope.connection_generation.is_some_and(|expected| {
                        self.document_connection_generation(connection_key) == expected
                    })
            })
        };
        // Computed on another text than the one noted (a prepared one sent
        // ahead of it, or after it, once its region gained a peer): not on
        // the text the lens was minted from.
        if !producer_is_still_live || !self.held_unchanged(&held) {
            re_envelope_lens(&mut lens, &envelope);
            return lens;
        }

        match parse_code_lens_resolve_response(response) {
            Some(mut resolved) => {
                // Keep the ORIGINAL host range: resolve fills in lazy
                // properties (command), it does not relocate the lens, and the
                // original range was already validated/translated when the
                // lens was minted. Trusting a downstream-returned range here
                // would need fresh past-EOF bounds checks (cf. formatting's
                // guard) against a virtual document we no longer have.
                resolved.range = lens.range;
                // A downstream that omits `data` in its resolve response must
                // not erase the original data from the envelope — a later
                // resolve of the same lens would then send `data: null` to a
                // server that expects its own payload back. A downstream that
                // DOES return data is allowed to mutate it (the completion
                // resolve precedent).
                if resolved.data.is_none() {
                    resolved.data = lens.data.take();
                }
                re_envelope_lens(&mut resolved, &envelope);
                resolved
            }
            None => {
                re_envelope_lens(&mut lens, &envelope);
                lens
            }
        }
    }
}

/// Build a JSON-RPC code lens request for a downstream language server.
fn build_code_lens_request(
    virtual_uri: &VirtualDocumentUri,
    request_id: RequestId,
    client_progress_token: Option<NumberOrString>,
) -> JsonRpcRequest<WholeDocumentRequestParams> {
    build_whole_document_request_with_progress(
        virtual_uri,
        request_id,
        "textDocument/codeLens",
        client_progress_token,
    )
}

/// Build a JSON-RPC `codeLens/resolve` request.
///
/// Like `completionItem/resolve`, the params is the `CodeLens` itself.
fn build_code_lens_resolve_request(
    lens: &CodeLens,
    request_id: RequestId,
) -> JsonRpcRequest<&CodeLens> {
    JsonRpcRequest::new(request_id.as_i64(), "codeLens/resolve", lens)
}

/// Parse a JSON-RPC `codeLens/resolve` response into a `CodeLens`.
///
/// Returns `None` for null results, missing results, and deserialization
/// failures (the caller falls back to the unresolved lens).
fn parse_code_lens_resolve_response(mut response: serde_json::Value) -> Option<CodeLens> {
    if response_has_jsonrpc_error(&response, "codeLens/resolve") {
        return None;
    }
    let result = response.get_mut("result").map(serde_json::Value::take)?;
    if result.is_null() {
        return None;
    }
    serde_json::from_value(result).ok()
}

/// Transform a code lens response from virtual to host document coordinates.
///
/// Each lens's `range` is translated by `offset`, and the `data` of each lens
/// that [`should_envelope`] selects — the origin advertises
/// `codeLens/resolve`, or the payload squats on the reserved key — is wrapped
/// in a routing envelope so `codeLens/resolve` can find the origin server
/// later; the rest pass through bare. Unresolved lenses (no `command`) are
/// kept now that resolve is supported (#355) — dropping them wholesale
/// destroyed most of rust-analyzer's lenses.
fn transform_code_lens_response_to_host(
    mut response: serde_json::Value,
    offset: &RegionOffset,
    server_resolves: bool,
    envelope_ctx: &CodeLensEnvelopeContext<'_>,
) -> Option<Vec<CodeLens>> {
    if response_has_jsonrpc_error(&response, "textDocument/codeLens") {
        return None;
    }
    let result = response.get_mut("result").map(serde_json::Value::take)?;

    if result.is_null() {
        return None;
    }

    let mut lenses: Vec<CodeLens> = serde_json::from_value(result).ok()?;

    for lens in &mut lenses {
        translate_virtual_range_to_host(&mut lens.range, offset);
        // A code lens should span one line (LSP 3.18 `CodeLens.range`); one
        // on a prepared line that joins several host lines is kept where it
        // starts.
        if offset.prepared().is_some() && lens.range.end.line != lens.range.start.line {
            lens.range.end = lens.range.start;
        }
        if should_envelope(lens.data.as_ref(), server_resolves) {
            envelope_lens_data(lens, envelope_ctx);
        }
    }

    Some(lenses)
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;
    use crate::lsp::bridge::test_helpers::{
        create_handle_advertising_resolve_methods, wait_for_sent_request,
    };
    use rstest::rstest;
    use serde_json::json;

    /// Run the virt transform for a resolving origin: every lens is enveloped.
    /// (The completion twin defaults the other way — its helper is named for
    /// a non-resolving origin.)
    fn transform_for_resolving_server(
        response: serde_json::Value,
        offset: &RegionOffset,
    ) -> Option<Vec<CodeLens>> {
        transform_with_resolve_support(response, offset, true)
    }

    fn transform_with_resolve_support(
        response: serde_json::Value,
        offset: &RegionOffset,
        server_resolves: bool,
    ) -> Option<Vec<CodeLens>> {
        transform_code_lens_response_to_host(response, offset, server_resolves, &ctx_with(offset))
    }

    /// A lens re-enveloped after a refused resolve keeps the mark of a mint
    /// from a prepared document, and an as-is one is written as a fresh mint
    /// writes it.
    #[test]
    fn a_re_enveloped_lens_keeps_the_prepared_mark() {
        let envelope = |prepared| CodeLensEnvelope {
            origin: "lua-ls".into(),
            host_uri: "file:///test.md".to_string(),
            region_id: "region".to_string(),
            injection_language: "lua".to_string(),
            incarnation: Some(1),
            connection_generation: Some(2),
            connection_key: None,
            offset: EnvelopeOffset {
                prepared,
                ..EnvelopeOffset::from(&RegionOffset::new(3, 2))
            },
            inner: None,
            text_stamp: Some("a430d84680aabd0b".to_string()),
            host_layer: false,
        };
        for prepared in [false, true] {
            let mut lens = CodeLens {
                range: Default::default(),
                command: None,
                data: Some(json!({ "token": 1 })),
            };
            re_envelope_lens(&mut lens, &envelope(prepared));
            let back = extract_code_lens_envelope(&lens).unwrap();
            assert_eq!(back.offset.prepared, prepared);
            assert_eq!(back.inner, Some(json!({ "token": 1 })));
        }
        // As is: what a fresh mint writes.
        let mut minted = CodeLens {
            range: Default::default(),
            command: None,
            data: Some(json!({ "token": 1 })),
        };
        let as_is = envelope(false);
        envelope_lens_data(
            &mut minted,
            &CodeLensEnvelopeContext {
                server_name: &as_is.origin,
                host_uri: &as_is.host_uri,
                region_id: &as_is.region_id,
                injection_language: &as_is.injection_language,
                incarnation: as_is.incarnation,
                connection_generation: as_is.connection_generation,
                connection_key: None,
                offset: &RegionOffset::new(3, 2),
                text_stamp: Some("a430d84680aabd0b"),
                host_layer: false,
            },
        );
        let mut rewritten = CodeLens {
            range: Default::default(),
            command: None,
            data: Some(json!({ "token": 1 })),
        };
        re_envelope_lens(&mut rewritten, &as_is);
        assert_eq!(rewritten.data, minted.data);
    }

    #[test]
    fn virt_lenses_are_enveloped_only_when_the_server_resolves() {
        let response = |data: serde_json::Value| {
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": [{
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 5 }
                    },
                    "data": data
                }]
            })
        };
        let offset = RegionOffset::new(3, 0);

        let resolvable =
            transform_with_resolve_support(response(json!({"token": 1})), &offset, true).unwrap();
        let envelope =
            extract_code_lens_envelope(&resolvable[0]).expect("resolving origin envelopes");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(envelope.inner, Some(json!({"token": 1})));

        let bare =
            transform_with_resolve_support(response(json!({"token": 1})), &offset, false).unwrap();
        assert_eq!(
            bare[0].data,
            Some(json!({"token": 1})),
            "a non-resolving origin's payload must pass through untouched: the resolve \
             would only fail soft back to it, so the envelope is pure wire weight"
        );
        assert_eq!(bare[0].range.start.line, 3, "ranges are still translated");

        let forged = transform_with_resolve_support(
            response(json!({ ENVELOPE_KEY: { "origin": "spoofed" } })),
            &offset,
            false,
        )
        .unwrap();
        let envelope = extract_code_lens_envelope(&forged[0]).expect("collision envelope");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(
            envelope.inner,
            Some(json!({ ENVELOPE_KEY: { "origin": "spoofed" } })),
            "the foreign payload must be nested, not honored as routing metadata"
        );
    }

    fn ctx_with<'a>(offset: &'a RegionOffset) -> CodeLensEnvelopeContext<'a> {
        CodeLensEnvelopeContext {
            server_name: "lua-ls",
            host_uri: "file:///test.md",
            region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            injection_language: "lua",
            incarnation: Some(1),
            connection_generation: None,
            connection_key: None,
            offset,
            text_stamp: Some("a430d84680aabd0b"),
            host_layer: false,
        }
    }

    /// A lens on a prepared line joining several virtual ones is kept on
    /// one host line, where it starts: a code lens should span one line
    /// (LSP 3.18 `CodeLens.range`). Without a prepared text, a lens is
    /// translated as it was sent.
    #[test]
    fn a_lens_over_joined_prepared_lines_stays_on_its_start_line() {
        use crate::language::injection::VirtualGap;
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        use tower_lsp_server::ls_types::{Position, Range};
        let virtual_text = "ab\n  \ncd";
        let gaps = [VirtualGap {
            virtual_range: 2..6,
            host_text: "\n  \n".to_string(),
        }];
        let answer = serde_json::from_value(json!({"segments": [
            {"type": "content"},
            {"type": "gap", "content": ""},
            {"type": "content"}
        ]}))
        .unwrap();
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::from_gaps(virtual_text, &gaps),
            Some(answer),
        )
        .unwrap();
        assert_eq!(prepared.text, "abcd");
        let response = |end_line| {
            json!({"jsonrpc": "2.0", "id": 1, "result": [{
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": end_line, "character": 4}
                }
            }]})
        };
        let offset = RegionOffset::new(10, 0).with_prepared(prepared.map);
        let lenses = transform_with_resolve_support(response(0), &offset, false).unwrap();
        assert_eq!(
            lenses[0].range,
            Range::new(Position::new(10, 0), Position::new(10, 0))
        );

        let lenses =
            transform_with_resolve_support(response(2), &RegionOffset::new(10, 0), false).unwrap();
        assert_eq!(
            lenses[0].range,
            Range::new(Position::new(10, 0), Position::new(12, 4))
        );
    }

    /// A lens listed from a prepared text is stamped with the block's own
    /// text, as one listed from the text as is: a resolve compares the block
    /// it rebuilds from the host, which knows nothing of the prepared text.
    #[tokio::test]
    async fn a_lens_listed_from_a_prepared_text_is_stamped_with_the_blocks_own_text() {
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let dedented =
            apply_prepare_result("  a", &VirtualLayout::single("  a"), Some(answer)).unwrap();
        assert_eq!(dedented.text, "a");
        let offset = RegionOffset::new(0, 0);
        for (text, offset) in [
            ("  a", offset.clone()),
            (&*dedented.text, offset.with_prepared(dedented.map)),
        ] {
            let prepared = offset.prepared().is_some();
            let pool = Arc::new(LanguageServerPool::preparing());
            let key = ConnectionKey::for_server("lua-ls");
            let handle = create_handle_advertising_resolve_methods(key.clone()).await;
            pool.insert_connection(Arc::clone(&handle)).await;
            let host_uri = Url::parse("file:///test.md").unwrap();
            pool.open_host_incarnation(&host_uri, 1).await;
            let upstream_id = UpstreamId::Number(80);
            let request = {
                let pool = Arc::clone(&pool);
                let upstream_id = upstream_id.clone();
                let text = RequestText::detached(text);
                tokio::spawn(async move {
                    pool.send_code_lens_request(
                        "lua-ls",
                        &crate::lsp::bridge::test_helpers::devnull_config_for_language("lua"),
                        &host_uri,
                        "lua",
                        "01JPMQ8ZYYQA1W3AVPW4JDRZFR",
                        offset,
                        &text,
                        Some(upstream_id),
                        None,
                    )
                    .await
                })
            };
            let downstream_id = wait_for_sent_request(&handle, &upstream_id).await;
            let _ = handle.router().route(json!({
                "jsonrpc": "2.0",
                "id": downstream_id.as_i64(),
                "result": [{
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                    "data": { "token": 1 }
                }]
            }));
            let listed = request.await.unwrap().unwrap().unwrap();
            let envelope = extract_code_lens_envelope(&listed[0]).unwrap();
            assert_eq!(envelope.offset.prepared, prepared);
            assert_eq!(
                envelope.text_stamp,
                Some(crate::lsp::bridge::block_text_stamp("  a")),
                "prepared: {prepared}"
            );
        }
    }

    /// A resolve has no text check of its own: one whose reply was computed
    /// on a prepared text (sent before the resolve was queued, or after,
    /// once its region gained a peer) is dropped, its command computed on
    /// another text than the lens was minted from.
    #[tokio::test]
    async fn a_lens_resolve_computed_on_a_prepared_text_is_dropped() {
        use crate::lsp::bridge::pool::SentText;
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let record_prepared = |pool: &LanguageServerPool, virtual_uri: &VirtualDocumentUri| {
            let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
            ]}]}))
            .unwrap();
            let prepared =
                apply_prepare_result("  a", &VirtualLayout::single("  a"), Some(answer)).unwrap();
            pool.record_sent_for_test(
                virtual_uri,
                &ConnectionKey::for_server("lua-ls"),
                SentText {
                    text: &prepared.text,
                    map: Some(&prepared.map),
                },
            );
        };
        // When a prepared text is sent: never, before the resolve is queued,
        // after, or before and closed again (the server may still answer
        // from it); "closed as is" closes a document only ever held as is.
        for sent in [
            None,
            Some("before"),
            Some("after"),
            Some("closed"),
            Some("closed as is"),
        ] {
            let pool = Arc::new(LanguageServerPool::preparing());
            let key = ConnectionKey::for_server("lua-ls");
            let handle = create_handle_advertising_resolve_methods(key.clone()).await;
            pool.insert_connection(Arc::clone(&handle)).await;
            let host_uri = Url::parse("file:///test.md").unwrap();
            pool.open_host_incarnation(&host_uri, 1).await;
            let region_id = "01JPMQ8ZYYQA1W3AVPW4JDRZFR";
            let virtual_uri = VirtualDocumentUri::new(
                &crate::lsp::lsp_impl::url_to_uri(&host_uri).unwrap(),
                "lua",
                region_id,
            );
            pool.record_sent_for_test(&virtual_uri, &key, SentText::from("  a"));
            if matches!(sent, Some("before" | "closed")) {
                record_prepared(&pool, &virtual_uri);
            }
            if matches!(sent, Some("closed" | "closed as is")) {
                pool.untrack_document(&virtual_uri, &key).await;
            }
            let envelope = CodeLensEnvelope {
                origin: "lua-ls".into(),
                host_uri: host_uri.to_string(),
                region_id: region_id.to_string(),
                injection_language: "lua".to_string(),
                incarnation: Some(1),
                connection_generation: Some(pool.document_connection_generation(&key)),
                connection_key: Some(key.clone()),
                offset: EnvelopeOffset::from(&RegionOffset::new(0, 0)),
                inner: Some(json!({ "token": 1 })),
                text_stamp: Some("a430d84680aabd0b".to_string()),
                host_layer: false,
            };
            let upstream_id = UpstreamId::Number(79);
            let request = {
                let pool = Arc::clone(&pool);
                let upstream_id = upstream_id.clone();
                tokio::spawn(async move {
                    pool.send_code_lens_resolve_request(
                        &BridgeServerConfig::default(),
                        CodeLens {
                            range: Default::default(),
                            command: None,
                            data: Some(json!({ "token": 1 })),
                        },
                        envelope,
                        Some(upstream_id),
                        &super::super::test_helpers::resolve_host_snapshot,
                    )
                    .await
                })
            };
            let downstream_id = wait_for_sent_request(&handle, &upstream_id).await;
            if sent == Some("after") {
                record_prepared(&pool, &virtual_uri);
            }
            let _ = handle.router().route(json!({
                "jsonrpc": "2.0",
                "id": downstream_id.as_i64(),
                "result": {
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                    "command": { "title": "run", "command": "run" }
                }
            }));
            let result = request.await.unwrap();
            let surfaces = matches!(sent, None | Some("closed as is"));
            assert_eq!(result.command.is_some(), surfaces, "{sent:?}");
        }
    }

    #[tokio::test]
    async fn resolve_response_rejects_a_retired_producer_after_send() {
        let pool = Arc::new(LanguageServerPool::new());
        let key = ConnectionKey::for_server("lua-ls");
        let handle = create_handle_advertising_resolve_methods(key.clone()).await;
        pool.insert_connection(Arc::clone(&handle)).await;
        let host_uri = Url::parse("file:///test.lua").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        super::super::test_helpers::open_resolve_host(&pool, &handle, &host_uri).await;
        let generation = pool.document_connection_generation(&key);
        let lens = CodeLens {
            range: Default::default(),
            command: None,
            data: Some(json!({ "token": 1 })),
        };
        let envelope = CodeLensEnvelope {
            origin: "lua-ls".into(),
            host_uri: host_uri.to_string(),
            region_id: String::new(),
            injection_language: String::new(),
            incarnation: Some(1),
            connection_generation: Some(generation),
            connection_key: Some(key),
            offset: EnvelopeOffset::from(&RegionOffset::new(0, 0)),
            inner: Some(json!({ "token": 1 })),
            text_stamp: None,
            host_layer: true,
        };
        let upstream_id = UpstreamId::Number(77);
        let request = {
            let pool = Arc::clone(&pool);
            let upstream_id = upstream_id.clone();
            tokio::spawn(async move {
                pool.send_code_lens_resolve_request(
                    &BridgeServerConfig::default(),
                    lens,
                    envelope,
                    Some(upstream_id),
                    &super::super::test_helpers::resolve_host_snapshot,
                )
                .await
            })
        };
        let downstream_id = wait_for_sent_request(&handle, &upstream_id).await;
        handle.begin_shutdown();
        let _ = handle.router().route(json!({
            "jsonrpc": "2.0",
            "id": downstream_id.as_i64(),
            "result": {
                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                "command": { "title": "stale", "command": "stale" }
            }
        }));

        let result = request.await.unwrap();
        assert!(result.command.is_none());
        assert!(extract_code_lens_envelope(&result).is_some());
    }

    // ==========================================================================
    // Request builder tests
    // ==========================================================================

    #[test]
    fn code_lens_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_code_lens_request(&virtual_uri, RequestId::new(42), None);

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn code_lens_request_carries_work_done_token_only_when_present() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");

        let with = build_code_lens_request(
            &virtual_uri,
            RequestId::new(1),
            Some(NumberOrString::String("cprog-1".to_string())),
        );
        assert_eq!(
            serde_json::to_value(&with).unwrap()["params"]["workDoneToken"],
            "cprog-1"
        );

        let without = build_code_lens_request(&virtual_uri, RequestId::new(1), None);
        assert!(
            serde_json::to_value(&without).unwrap()["params"]
                .get("workDoneToken")
                .is_none(),
            "None omits the token"
        );
    }

    #[test]
    fn code_lens_request_has_correct_method_and_no_position() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_code_lens_request(&virtual_uri, RequestId::new(123), None);

        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["jsonrpc"], "2.0");
        assert_eq!(json["id"], 123);
        assert_eq!(json["method"], "textDocument/codeLens");
        assert!(
            json["params"].get("position").is_none(),
            "CodeLens request should not have position parameter"
        );
    }

    #[test]
    fn code_lens_resolve_request_carries_lens_as_params() {
        let lens = CodeLens {
            range: tower_lsp_server::ls_types::Range::default(),
            command: None,
            data: Some(json!({"kind": "references"})),
        };
        let request = build_code_lens_resolve_request(&lens, RequestId::new(7));

        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["jsonrpc"], "2.0");
        assert_eq!(json["id"], 7);
        assert_eq!(json["method"], "codeLens/resolve");
        assert_eq!(json["params"]["data"]["kind"], "references");
    }

    // ==========================================================================
    // Response transformation tests
    // ==========================================================================

    #[test]
    fn code_lens_response_transforms_ranges_to_host_coordinates() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 10 }
                    },
                    "command": {
                        "title": "3 references",
                        "command": "editor.action.showReferences"
                    }
                }
            ]
        });

        let offset = RegionOffset::new(5, 0);
        let transformed = transform_for_resolving_server(response, &offset);

        let lenses = transformed.expect("Should parse code lenses");
        assert_eq!(lenses.len(), 1);
        assert_eq!(lenses[0].range.start.line, 5);
        assert_eq!(lenses[0].range.end.line, 5);
        assert_eq!(
            lenses[0].command.as_ref().map(|c| c.title.as_str()),
            Some("3 references")
        );
    }

    #[test]
    fn code_lens_response_keeps_unresolved_lenses_and_envelopes_them() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 5 }
                    },
                    "data": { "kind": "references" }
                },
                {
                    "range": {
                        "start": { "line": 1, "character": 0 },
                        "end": { "line": 1, "character": 5 }
                    },
                    "command": { "title": "Run test", "command": "test.run" }
                }
            ]
        });

        let offset = RegionOffset::new(3, 0);
        let transformed = transform_for_resolving_server(response, &offset);

        let lenses = transformed.expect("Should parse code lenses");
        assert_eq!(
            lenses.len(),
            2,
            "unresolved lenses are kept now that codeLens/resolve is supported (#355)"
        );

        // Unresolved lens: enveloped, downstream data preserved in inner.
        assert!(lenses[0].command.is_none());
        assert_eq!(lenses[0].range.start.line, 3);
        let envelope =
            extract_code_lens_envelope(&lenses[0]).expect("unresolved lens carries envelope");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(envelope.host_uri, "file:///test.md");
        assert_eq!(envelope.region_id, "01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(envelope.inner, Some(json!({"kind": "references"})));
        assert_eq!(envelope.offset.line, 3);

        // Resolved lens: also enveloped (resolve may still be issued on it).
        assert_eq!(lenses[1].range.start.line, 4);
        assert!(extract_code_lens_envelope(&lenses[1]).is_some());
    }

    #[rstest]
    #[case::null_result(json!({"jsonrpc": "2.0", "id": 42, "result": null}))]
    #[case::no_result_key(json!({"jsonrpc": "2.0", "id": 42, "error": {"code": -32600, "message": "Invalid Request"}}))]
    #[case::malformed_result(json!({"jsonrpc": "2.0", "id": 42, "result": "not_an_array"}))]
    fn code_lens_response_returns_none_for_invalid(#[case] response: serde_json::Value) {
        let offset = RegionOffset::new(5, 0);
        let transformed = transform_for_resolving_server(response, &offset);
        assert!(transformed.is_none());
    }

    #[test]
    fn code_lens_response_with_empty_array_returns_empty_vec() {
        let response = json!({ "jsonrpc": "2.0", "id": 42, "result": [] });

        let offset = RegionOffset::new(5, 0);
        let transformed = transform_for_resolving_server(response, &offset);
        assert!(transformed.expect("Should parse empty array").is_empty());
    }

    #[test]
    fn code_lens_response_saturates_on_overflow() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [{
                "range": {
                    "start": { "line": u32::MAX, "character": 0 },
                    "end": { "line": u32::MAX, "character": 5 }
                },
                "command": { "title": "x", "command": "y" }
            }]
        });

        let offset = RegionOffset::new(10, 0);
        let transformed = transform_for_resolving_server(response, &offset);

        let lenses = transformed.expect("Should parse code lenses");
        assert_eq!(
            lenses[0].range.start.line,
            u32::MAX,
            "Overflow should saturate at u32::MAX, not panic"
        );
    }

    // ==========================================================================
    // Envelope round-trip tests
    // ==========================================================================

    #[test]
    fn strip_then_re_envelope_round_trips() {
        let offset = RegionOffset::new(3, 0);
        let mut lens = CodeLens {
            range: tower_lsp_server::ls_types::Range::default(),
            command: None,
            data: Some(json!({"kind": "references"})),
        };
        envelope_lens_data(&mut lens, &ctx_with(&offset));

        let envelope = strip_code_lens_envelope(&mut lens).expect("envelope present");
        assert_eq!(
            lens.data,
            Some(json!({"kind": "references"})),
            "strip restores the downstream's original data"
        );
        assert_eq!(envelope.origin, "lua-ls");

        re_envelope_lens(&mut lens, &envelope);
        let extracted = extract_code_lens_envelope(&lens).expect("re-enveloped");
        assert_eq!(extracted.origin, "lua-ls");
        assert_eq!(extracted.inner, Some(json!({"kind": "references"})));
    }

    #[test]
    fn strip_returns_none_for_non_envelope_data() {
        let mut lens = CodeLens {
            range: tower_lsp_server::ls_types::Range::default(),
            command: None,
            data: Some(json!({"custom": true})),
        };
        assert!(strip_code_lens_envelope(&mut lens).is_none());
        assert_eq!(
            lens.data,
            Some(json!({"custom": true})),
            "non-envelope lens is untouched"
        );
    }

    // ==========================================================================
    // parse_code_lens_resolve_response tests
    // ==========================================================================

    #[test]
    fn parse_resolve_response_happy_path() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": {
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 5 }
                },
                "command": { "title": "3 references", "command": "show" }
            }
        });
        let lens = parse_code_lens_resolve_response(response).expect("should parse");
        assert_eq!(
            lens.command.as_ref().map(|c| c.title.as_str()),
            Some("3 references")
        );
    }

    #[rstest]
    #[case::null_result(json!({"jsonrpc": "2.0", "id": 7, "result": null}))]
    #[case::missing_result(json!({"jsonrpc": "2.0", "id": 7}))]
    #[case::error(json!({"jsonrpc": "2.0", "id": 7, "error": {"code": -32600, "message": "bad"}}))]
    fn parse_resolve_response_returns_none_for_invalid(#[case] response: serde_json::Value) {
        assert!(parse_code_lens_resolve_response(response).is_none());
    }

    // ==========================================================================
    // dispatch_code_lens_resolve fail-soft tests
    // ==========================================================================

    /// dispatch re-envelopes and returns the lens when the origin server is
    /// not configured (fail-soft).
    #[tokio::test]
    async fn dispatch_re_envelopes_when_server_not_configured() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let settings = WorkspaceSettings::default(); // no language_servers configured

        let offset = RegionOffset::new(3, 0);
        let mut lens = CodeLens {
            range: tower_lsp_server::ls_types::Range::default(),
            command: None,
            data: Some(json!({"kind": "references"})),
        };
        envelope_lens_data(&mut lens, &ctx_with(&offset));

        let result = pool
            .dispatch_code_lens_resolve(lens, &settings, None, &|_| None)
            .await;

        let envelope = extract_code_lens_envelope(&result).expect("envelope restored");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(envelope.inner, Some(json!({"kind": "references"})));
        assert!(result.command.is_none(), "lens stays unresolved");
    }

    /// dispatch must not respawn a server the user has since disabled just
    /// to resolve a stale lens — same fail-soft degradation as "not
    /// configured".
    #[tokio::test]
    async fn dispatch_re_envelopes_when_origin_server_disabled() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "lua-ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["lua-language-server".to_string()]),
                enabled: Some(false),
                ..Default::default()
            },
        );

        let offset = RegionOffset::new(3, 0);
        let mut lens = CodeLens {
            range: tower_lsp_server::ls_types::Range::default(),
            command: None,
            data: Some(json!({"kind": "references"})),
        };
        envelope_lens_data(&mut lens, &ctx_with(&offset));

        let result = pool
            .dispatch_code_lens_resolve(lens, &settings, None, &|_| None)
            .await;

        let envelope = extract_code_lens_envelope(&result).expect("envelope restored");
        assert_eq!(
            envelope.origin, "lua-ls",
            "a disabled server's lens is returned unresolved, not respawned"
        );
        assert!(result.command.is_none(), "lens stays unresolved");
    }

    /// The disabled gate must also apply when the server inherits `enabled:
    /// false` from the `_` wildcard rather than setting it directly.
    #[tokio::test]
    async fn dispatch_re_envelopes_when_origin_server_disabled_via_wildcard() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "_".to_string(),
            BridgeServerConfig {
                enabled: Some(false),
                ..Default::default()
            },
        );
        settings.language_servers.insert(
            "lua-ls".to_string(),
            BridgeServerConfig {
                cmd: Some(vec!["lua-language-server".to_string()]),
                ..Default::default()
            },
        );

        let offset = RegionOffset::new(3, 0);
        let mut lens = CodeLens {
            range: tower_lsp_server::ls_types::Range::default(),
            command: None,
            data: Some(json!({"kind": "references"})),
        };
        envelope_lens_data(&mut lens, &ctx_with(&offset));

        let result = pool
            .dispatch_code_lens_resolve(lens, &settings, None, &|_| None)
            .await;

        let envelope = extract_code_lens_envelope(&result).expect("envelope restored");
        assert_eq!(
            envelope.origin, "lua-ls",
            "a server disabled via the wildcard default is not respawned either"
        );
        assert!(result.command.is_none(), "lens stays unresolved");
    }

    /// dispatch returns a non-envelope lens unchanged (foreign, or from a
    /// non-resolving origin on either layer).
    #[tokio::test]
    async fn dispatch_returns_non_envelope_lens_unchanged() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let settings = WorkspaceSettings::default();
        let lens = CodeLens {
            range: tower_lsp_server::ls_types::Range::default(),
            command: None,
            data: Some(json!({"custom": true})),
        };

        let result = pool
            .dispatch_code_lens_resolve(lens.clone(), &settings, None, &|_| None)
            .await;
        assert_eq!(result.data, Some(json!({"custom": true})));
    }

    /// The resolve-side capability gate is the authoritative one: an envelope
    /// is minted for a resolving origin, so reaching a non-resolving handle
    /// means the origin changed under the lens (dynamic unregister, respawn)
    /// or the payload was wrapped for squatting on the reserved key. Either
    /// way the lens comes back unresolved; the withdrawn-capability way is
    /// logged as an anomaly, as the codeAction and host-completion paths
    /// already did (the reserved-key way is the sibling test below).
    #[test]
    fn dispatch_warns_and_re_envelopes_when_origin_no_longer_resolves() {
        use crate::lsp::bridge::test_logging::captured_warnings_for;
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        let warnings = captured_warnings_for(|| {
            runtime.block_on(async {
                let pool = LanguageServerPool::new();
                let key = ConnectionKey::for_server("lua-ls");
                let handle = crate::lsp::bridge::test_helpers::create_handle_with_key(
                    crate::lsp::bridge::ConnectionState::Ready,
                    key.clone(),
                )
                .await;
                pool.insert_connection(handle).await;
                let mut settings = WorkspaceSettings::default();
                settings.language_servers.insert(
                    "lua-ls".to_string(),
                    BridgeServerConfig {
                        cmd: Some(vec!["lua-language-server".to_string()]),
                        ..Default::default()
                    },
                );
                let mut lenses = vec![CodeLens {
                    range: tower_lsp_server::ls_types::Range::default(),
                    command: None,
                    data: Some(json!({"kind": "references"})),
                }];
                envelope_host_code_lenses(
                    &mut lenses,
                    "lua-ls",
                    "file:///test.md",
                    None,
                    pool.document_connection_generation(&key),
                    &key,
                    true,
                );

                let result = pool
                    .dispatch_code_lens_resolve(lenses.remove(0), &settings, None, &|_| None)
                    .await;
                let envelope = extract_code_lens_envelope(&result).expect("envelope restored");
                assert_eq!(envelope.inner, Some(json!({"kind": "references"})));
                assert!(result.command.is_none(), "lens stays unresolved");
            });
        });
        assert!(
            warnings.iter().any(|w| w.contains("codeLens/resolve")
                && w.contains("no longer advertises resolveProvider")),
            "the capability miss must be logged, not silently swallowed: {warnings:?}"
        );
    }

    /// The other way to reach the capability miss is steady state, not an
    /// anomaly: a NON-resolving origin's payload squatted on the reserved key,
    /// so it was wrapped only to nest it, and every client resolve of that
    /// lens lands here. It must come back unresolved with the payload intact
    /// and must NOT be reported as a lost capability.
    #[test]
    fn dispatch_does_not_warn_for_a_reserved_key_wrap_from_a_non_resolving_origin() {
        use crate::lsp::bridge::test_logging::captured_warnings_for;
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        let warnings = captured_warnings_for(|| {
            runtime.block_on(async {
                let pool = LanguageServerPool::new();
                let key = ConnectionKey::for_server("lua-ls");
                let handle = crate::lsp::bridge::test_helpers::create_handle_with_key(
                    crate::lsp::bridge::ConnectionState::Ready,
                    key.clone(),
                )
                .await;
                pool.insert_connection(handle).await;
                let mut settings = WorkspaceSettings::default();
                settings.language_servers.insert(
                    "lua-ls".to_string(),
                    BridgeServerConfig {
                        cmd: Some(vec!["lua-language-server".to_string()]),
                        ..Default::default()
                    },
                );
                let forged = json!({ ENVELOPE_KEY: { "origin": "forged" } });
                let mut lenses = vec![CodeLens {
                    range: tower_lsp_server::ls_types::Range::default(),
                    command: None,
                    data: Some(forged.clone()),
                }];
                envelope_host_code_lenses(
                    &mut lenses,
                    "lua-ls",
                    "file:///test.md",
                    None,
                    pool.document_connection_generation(&key),
                    &key,
                    false,
                );

                let result = pool
                    .dispatch_code_lens_resolve(lenses.remove(0), &settings, None, &|_| None)
                    .await;
                let envelope = extract_code_lens_envelope(&result).expect("envelope restored");
                assert_eq!(envelope.origin, "lua-ls");
                assert_eq!(envelope.inner, Some(forged));
                assert!(result.command.is_none(), "lens stays unresolved");
            });
        });
        assert!(
            !warnings
                .iter()
                .any(|w| w.contains("no longer advertises resolveProvider")),
            "a reserved-key wrap is not a lost capability: {warnings:?}"
        );
    }

    /// A virt-layer lens is bound to the exact pooled process that produced
    /// it, as a host-layer lens already is: resolve requires the producing
    /// key and generation, refuses a key that names a different server, and
    /// fails soft BEFORE touching any connection when they do not match. The
    /// fixture's live handle advertises nothing, so reaching it would log the
    /// capability miss; a silent unresolved return therefore proves the gate
    /// fired before the handle was consulted (and that nothing was spawned).
    #[rstest]
    #[case::unbound(None, None)]
    #[case::stale_generation(Some("lua-ls"), Some(1))]
    #[case::key_names_another_server(Some("other-ls"), Some(0))]
    fn virt_dispatch_fails_soft_without_reaching_a_process_it_did_not_bind_to(
        #[case] key_server: Option<&str>,
        #[case] generation_delta: Option<u64>,
    ) {
        use crate::lsp::bridge::test_logging::captured_warnings_for;
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        let warnings = captured_warnings_for(|| {
            runtime.block_on(async {
                let pool = LanguageServerPool::new();
                let host_uri = Url::parse("file:///test.md").expect("valid url");
                pool.open_host_incarnation(&host_uri, 1).await;
                let live_key = ConnectionKey::for_server("lua-ls");
                let handle = crate::lsp::bridge::test_helpers::create_handle_with_key(
                    crate::lsp::bridge::ConnectionState::Ready,
                    live_key.clone(),
                )
                .await;
                pool.insert_connection(handle).await;
                let mut settings = WorkspaceSettings::default();
                settings.language_servers.insert(
                    "lua-ls".to_string(),
                    BridgeServerConfig {
                        cmd: Some(vec!["lua-language-server".to_string()]),
                        ..Default::default()
                    },
                );
                let stamped_key = key_server.map(ConnectionKey::for_server);
                let stamped_generation = generation_delta
                    .map(|delta| pool.document_connection_generation(&live_key) + delta);
                let offset = RegionOffset::new(3, 0);
                let mut lens = CodeLens {
                    range: tower_lsp_server::ls_types::Range::default(),
                    command: None,
                    data: Some(json!({"kind": "references"})),
                };
                envelope_lens_data(
                    &mut lens,
                    &CodeLensEnvelopeContext {
                        connection_generation: stamped_generation,
                        connection_key: stamped_key.as_ref(),
                        ..ctx_with(&offset)
                    },
                );

                let result = pool
                    .dispatch_code_lens_resolve(lens, &settings, None, &|_| None)
                    .await;
                let envelope = extract_code_lens_envelope(&result).expect("envelope restored");
                assert_eq!(envelope.inner, Some(json!({"kind": "references"})));
                assert_eq!(envelope.connection_key, stamped_key);
                assert_eq!(envelope.connection_generation, stamped_generation);
                assert!(result.command.is_none(), "lens stays unresolved");
            });
        });
        // Capture is limited to this thread; method filtering excludes
        // unrelated fixture warnings from the same thread.
        let own: Vec<&String> = warnings
            .iter()
            .filter(|w| w.contains("codeLens/resolve"))
            .collect();
        assert!(
            own.is_empty(),
            "an unbound or mismatched envelope must fail soft before any connection is consulted: {own:?}"
        );
    }
}
