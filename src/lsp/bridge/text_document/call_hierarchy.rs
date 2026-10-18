//! Call-hierarchy preparation for host and virtual bridge layers.

use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower_lsp_server::ls_types::{
    CallHierarchyIncomingCall, CallHierarchyIncomingCallsParams, CallHierarchyItem,
    CallHierarchyOutgoingCall, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    NumberOrString, PartialResultParams, Position, TextDocumentIdentifier,
    TextDocumentPositionParams, Uri, WorkDoneProgressParams,
};
use url::Url;

use crate::config::settings::BridgeServerConfig;
use crate::config::{merge_bridge_server_configs, resolve_with_wildcard};
use crate::lsp::bridge::RequestText;

use super::super::pool::{
    ConnectionHandle, ConnectionKey, ConnectionState, LanguageServerPool, UpstreamId,
    VirtualUriObserver,
};
use super::super::protocol::{
    JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri, response_has_jsonrpc_error,
    translate_contained_ranges_to_host, translate_host_position_to_virtual,
    translate_host_range_to_virtual, translate_virtual_range_to_host, virtual_uri_to_lsp_uri,
};
use super::completion::EnvelopeOffset;
use crate::lsp::bridge::actor::RouterCleanupGuard;

const ENVELOPE_KEY: &str = "kakehashi";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct CallHierarchyEnvelope {
    pub(crate) origin: String,
    pub(crate) host_uri: String,
    pub(crate) region_id: String,
    pub(crate) injection_language: String,
    pub(crate) incarnation: Option<u64>,
    pub(crate) content_version: u64,
    pub(crate) connection_generation: u64,
    pub(crate) connection_key: ConnectionKey,
    pub(crate) offset: EnvelopeOffset,
    pub(crate) inner: Option<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) host_layer: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) projected_from_virtual: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl CallHierarchyEnvelope {
    pub(crate) fn is_host_layer(&self) -> bool {
        self.host_layer && self.region_id.is_empty()
    }
}

pub(crate) fn extract_call_hierarchy_envelope(
    item: &CallHierarchyItem,
) -> Option<CallHierarchyEnvelope> {
    serde_json::from_value(item.data.as_ref()?.get(ENVELOPE_KEY)?.clone()).ok()
}

fn strip_call_hierarchy_envelope(item: &mut CallHierarchyItem) -> Option<CallHierarchyEnvelope> {
    let mut envelope = extract_call_hierarchy_envelope(item)?;
    item.data = envelope.inner.take();
    Some(envelope)
}

fn prepare_incoming_params(
    mut params: CallHierarchyIncomingCallsParams,
) -> Option<(CallHierarchyIncomingCallsParams, CallHierarchyEnvelope)> {
    let envelope = strip_call_hierarchy_envelope(&mut params.item)?;
    // The bridge does not relay typed partial-result chunks or map these
    // progress tokens for this exact-producer request. Asking downstream to
    // stream would lose calls, so require one final aggregate result.
    params.work_done_progress_params = WorkDoneProgressParams::default();
    params.partial_result_params = PartialResultParams::default();
    Some((params, envelope))
}

fn prepare_outgoing_params(
    mut params: CallHierarchyOutgoingCallsParams,
) -> Option<(CallHierarchyOutgoingCallsParams, CallHierarchyEnvelope)> {
    let envelope = strip_call_hierarchy_envelope(&mut params.item)?;
    // As for incomingCalls, require one final aggregate response because this
    // exact-producer path cannot relay typed partial-result chunks.
    params.work_done_progress_params = WorkDoneProgressParams::default();
    params.partial_result_params = PartialResultParams::default();
    Some((params, envelope))
}

fn re_envelope_item(
    item: &mut CallHierarchyItem,
    envelope: &CallHierarchyEnvelope,
    projected_from_virtual: bool,
) {
    // Written as a fresh mint writes it, but keeping the mark of an item
    // minted from a prepared document (see `EnvelopeOffset::rewritten`).
    // Field by field: the offset is rewritten, not cloned to be dropped.
    let rebuilt = CallHierarchyEnvelope {
        origin: envelope.origin.clone(),
        host_uri: envelope.host_uri.clone(),
        region_id: envelope.region_id.clone(),
        injection_language: envelope.injection_language.clone(),
        incarnation: envelope.incarnation,
        content_version: envelope.content_version,
        connection_generation: envelope.connection_generation,
        connection_key: envelope.connection_key.clone(),
        offset: envelope.offset.rewritten(),
        inner: item.data.take(),
        host_layer: envelope.host_layer,
        projected_from_virtual,
    };
    item.data = Some(serde_json::json!({ ENVELOPE_KEY: rebuilt }));
}

pub(crate) struct CallHierarchyDocumentRevision {
    pub(crate) incarnation: Option<u64>,
    pub(crate) content_version: u64,
}

struct CallHierarchyEnvelopeContext<'a> {
    server_name: &'a str,
    host_uri: &'a str,
    region_id: &'a str,
    injection_language: &'a str,
    revision: CallHierarchyDocumentRevision,
    connection_generation: u64,
    connection_key: &'a ConnectionKey,
    offset: &'a RegionOffset,
    host_layer: bool,
    projected_from_virtual: bool,
}

fn envelope_item_data(item: &mut CallHierarchyItem, ctx: &CallHierarchyEnvelopeContext<'_>) {
    let inner = item.data.take();
    item.data = Some(serde_json::json!({ ENVELOPE_KEY: CallHierarchyEnvelope {
        origin: ctx.server_name.to_string(),
        host_uri: ctx.host_uri.to_string(),
        region_id: ctx.region_id.to_string(),
        injection_language: ctx.injection_language.to_string(),
        incarnation: ctx.revision.incarnation,
        content_version: ctx.revision.content_version,
        connection_generation: ctx.connection_generation,
        connection_key: ctx.connection_key.clone(),
        offset: EnvelopeOffset::from(ctx.offset),
        inner,
        host_layer: ctx.host_layer,
        projected_from_virtual: ctx.projected_from_virtual,
    }}));
}

pub(crate) fn envelope_host_call_hierarchy_items(
    items: &mut [CallHierarchyItem],
    server_name: &str,
    host_uri: &str,
    revision: CallHierarchyDocumentRevision,
    connection_generation: u64,
    connection_key: &ConnectionKey,
) {
    let offset = RegionOffset::new(0, 0);
    let ctx = CallHierarchyEnvelopeContext {
        server_name,
        host_uri,
        region_id: "",
        injection_language: "",
        revision,
        connection_generation,
        connection_key,
        offset: &offset,
        host_layer: true,
        projected_from_virtual: false,
    };
    for item in items {
        envelope_item_data(item, &ctx);
    }
}

impl LanguageServerPool {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_call_hierarchy_prepare_request(
        &self,
        server_name: &str,
        server_config: &BridgeServerConfig,
        host_uri: &Url,
        host_position: Position,
        region_end: Position,
        injection_language: &str,
        region_id: &str,
        offset: RegionOffset,
        virtual_content: &RequestText,
        incarnation: u64,
        content_version: u64,
        upstream_request_id: Option<UpstreamId>,
        work_done_token: Option<NumberOrString>,
    ) -> io::Result<Option<Vec<CallHierarchyItem>>> {
        let handle = self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                host_uri,
                injection_language,
                region_id,
            )
            .await?;
        if !handle.has_capability("textDocument/prepareCallHierarchy") {
            return Ok(None);
        }
        let connection_key = handle.key().clone();
        let connection_generation = self.document_connection_generation(&connection_key);
        self.execute_position_bridge_request_with_handle_for_incarnation(
            handle,
            host_uri,
            injection_language,
            region_id,
            &offset,
            virtual_content,
            upstream_request_id,
            incarnation,
            host_position,
            region_end,
            "textDocument/prepareCallHierarchy",
            |virtual_uri, request_id| {
                build_call_hierarchy_prepare_request(
                    virtual_uri,
                    host_position,
                    &offset,
                    request_id,
                    work_done_token,
                )
            },
            |response, ctx| {
                transform_call_hierarchy_prepare_response_to_host(
                    response,
                    &ctx.virtual_uri_string,
                    ctx.host_uri_lsp,
                    ctx.offset,
                    &CallHierarchyEnvelopeContext {
                        server_name,
                        host_uri: host_uri.as_str(),
                        region_id,
                        injection_language,
                        revision: CallHierarchyDocumentRevision {
                            incarnation: Some(incarnation),
                            content_version,
                        },
                        connection_generation,
                        connection_key: &connection_key,
                        offset: ctx.offset,
                        host_layer: false,
                        projected_from_virtual: false,
                    },
                )
            },
        )
        .await?
    }

    pub(crate) async fn dispatch_call_hierarchy_incoming(
        &self,
        params: CallHierarchyIncomingCallsParams,
        settings: &crate::config::settings::WorkspaceSettings,
        upstream_id: Option<UpstreamId>,
    ) -> Option<Vec<CallHierarchyIncomingCall>> {
        let (params, envelope) = prepare_incoming_params(params)?;
        if !crate::config::is_server_spawnable(&settings.language_servers, &envelope.origin) {
            return None;
        }
        let config = resolve_with_wildcard(
            &settings.language_servers,
            &envelope.origin,
            merge_bridge_server_configs,
        )?;
        self.send_call_hierarchy_incoming_request(&config, params, envelope, upstream_id)
            .await
    }

    pub(crate) async fn dispatch_call_hierarchy_outgoing(
        &self,
        params: CallHierarchyOutgoingCallsParams,
        settings: &crate::config::settings::WorkspaceSettings,
        upstream_id: Option<UpstreamId>,
    ) -> Option<Vec<CallHierarchyOutgoingCall>> {
        let (params, envelope) = prepare_outgoing_params(params)?;
        if !crate::config::is_server_spawnable(&settings.language_servers, &envelope.origin) {
            return None;
        }
        let config = resolve_with_wildcard(
            &settings.language_servers,
            &envelope.origin,
            merge_bridge_server_configs,
        )?;
        self.send_call_hierarchy_outgoing_request(&config, params, envelope, upstream_id)
            .await
    }

    async fn send_call_hierarchy_incoming_request(
        &self,
        server_config: &BridgeServerConfig,
        mut params: CallHierarchyIncomingCallsParams,
        envelope: CallHierarchyEnvelope,
        upstream_id: Option<UpstreamId>,
    ) -> Option<Vec<CallHierarchyIncomingCall>> {
        let server_name = &envelope.origin;
        let host_uri = Url::parse(&envelope.host_uri).ok()?;
        let expected_incarnation = envelope.incarnation?;
        if self.current_host_incarnation(&host_uri) != Some(expected_incarnation) {
            return None;
        }
        if envelope.connection_key.server() != server_name
            || self.document_connection_generation(&envelope.connection_key)
                != envelope.connection_generation
        {
            return None;
        }
        let handle = self
            .ready_connection_by_key_for_config(&envelope.connection_key, Some(server_config))
            .await?;
        let _host_lifecycle = self
            .request_host_lifecycle_for_incarnation(&host_uri, expected_incarnation)
            .await
            .ok()?;
        let host_uri_lsp = crate::lsp::lsp_impl::url_to_uri(&host_uri).ok()?;
        let virtual_uri = (!envelope.is_host_layer()).then(|| {
            VirtualDocumentUri::new(
                &host_uri_lsp,
                &envelope.injection_language,
                &envelope.region_id,
            )
        });

        let connection_key = handle.key();
        if let Some(ref id) = upstream_id {
            self.register_upstream_request_for_handle(id.clone(), &handle);
        }
        let (request_id, response_rx) = match handle
            .register_request_with_upstream(upstream_id.clone())
        {
            Ok(pair) => pair,
            Err(error) => {
                log::warn!(
                    target: "kakehashi::bridge",
                    "callHierarchy/incomingCalls: failed to register request for {server_name}: {error}"
                );
                if let Some(ref id) = upstream_id {
                    self.unregister_upstream_request(id, connection_key);
                }
                return None;
            }
        };

        params.item =
            call_hierarchy_item_to_downstream(params.item, &envelope, virtual_uri.as_ref());
        let request =
            JsonRpcRequest::new(request_id.as_i64(), "callHierarchy/incomingCalls", params);
        let mut router_guard = RouterCleanupGuard::new(Arc::clone(handle.router()), request_id);
        // What the producer holds for the virtual document as the request
        // is queued: the reply must be computed on that text.
        let mut held = None;
        let (send_result, virtual_uri_observer) = {
            let connections = self.connections().await;
            let producer_is_live = connections.get(connection_key).is_some_and(|current| {
                Arc::ptr_eq(current, &handle) && current.state() == ConnectionState::Ready
            });
            let generation_matches = self.document_connection_generation(connection_key)
                == envelope.connection_generation;
            if !producer_is_live || !generation_matches {
                (
                    Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "producer connection was replaced before incomingCalls send",
                    )),
                    None,
                )
            } else {
                // Bind a shared view of the exact producer generation in the
                // same admission critical section as enqueue. Generation
                // history retains sibling URIs opened then closed in flight.
                let observer = self.observe_virtual_uris_for_connection(
                    connection_key,
                    envelope.connection_generation,
                );
                if let Some(uri) = virtual_uri.as_ref().map(VirtualDocumentUri::to_uri_string) {
                    held = Some(self.note_held(&uri, connection_key));
                    observer.insert(uri);
                }
                (
                    handle.send_request(request, request_id).map_err(Into::into),
                    Some(observer),
                )
            }
        };
        if let Err(error) = send_result {
            log::warn!(
                target: "kakehashi::bridge",
                "callHierarchy/incomingCalls: failed to send request for {server_name}: {error}"
            );
            if let Some(ref id) = upstream_id {
                self.unregister_upstream_request(id, connection_key);
            }
            return None;
        }
        let virtual_uri_observer = virtual_uri_observer?;

        // Admission is complete once the request is queued. A slow language
        // server must not hold didClose/reopen behind its response.
        drop(_host_lifecycle);
        let response = handle.wait_for_response(request_id, response_rx).await;
        router_guard.disarm();
        if let Some(ref id) = upstream_id {
            self.unregister_upstream_request(id, connection_key);
        }
        let response = response.ok()?;
        if !self
            .call_hierarchy_producer_is_live(
                connection_key,
                &handle,
                envelope.connection_generation,
            )
            .await
        {
            return None;
        }
        // Computed on another text than the one noted (a prepared one sent
        // ahead of it after its pair gained a peer, say): its items are not
        // in the envelope's coordinates.
        if held.is_some_and(|held| !self.held_unchanged(&held)) {
            return None;
        }
        transform_call_hierarchy_incoming_response_to_host(
            response,
            virtual_uri.as_ref().map(VirtualDocumentUri::to_uri_string),
            &host_uri_lsp,
            &envelope,
            &virtual_uri_observer,
        )
        .ok()?
    }

    async fn send_call_hierarchy_outgoing_request(
        &self,
        server_config: &BridgeServerConfig,
        mut params: CallHierarchyOutgoingCallsParams,
        envelope: CallHierarchyEnvelope,
        upstream_id: Option<UpstreamId>,
    ) -> Option<Vec<CallHierarchyOutgoingCall>> {
        let server_name = &envelope.origin;
        let host_uri = Url::parse(&envelope.host_uri).ok()?;
        let expected_incarnation = envelope.incarnation?;
        if self.current_host_incarnation(&host_uri) != Some(expected_incarnation) {
            return None;
        }
        if envelope.connection_key.server() != server_name
            || self.document_connection_generation(&envelope.connection_key)
                != envelope.connection_generation
        {
            return None;
        }
        let handle = self
            .ready_connection_by_key_for_config(&envelope.connection_key, Some(server_config))
            .await?;
        let host_lifecycle = self
            .request_host_lifecycle_for_incarnation(&host_uri, expected_incarnation)
            .await
            .ok()?;
        let host_uri_lsp = crate::lsp::lsp_impl::url_to_uri(&host_uri).ok()?;
        let virtual_uri = (!envelope.is_host_layer()).then(|| {
            VirtualDocumentUri::new(
                &host_uri_lsp,
                &envelope.injection_language,
                &envelope.region_id,
            )
        });

        let connection_key = handle.key();
        if let Some(ref id) = upstream_id {
            self.register_upstream_request_for_handle(id.clone(), &handle);
        }
        let (request_id, response_rx) = match handle
            .register_request_with_upstream(upstream_id.clone())
        {
            Ok(pair) => pair,
            Err(error) => {
                log::warn!(
                    target: "kakehashi::bridge",
                    "callHierarchy/outgoingCalls: failed to register request for {server_name}: {error}"
                );
                if let Some(ref id) = upstream_id {
                    self.unregister_upstream_request(id, connection_key);
                }
                return None;
            }
        };

        params.item =
            call_hierarchy_item_to_downstream(params.item, &envelope, virtual_uri.as_ref());
        let request =
            JsonRpcRequest::new(request_id.as_i64(), "callHierarchy/outgoingCalls", params);
        let mut router_guard = RouterCleanupGuard::new(Arc::clone(handle.router()), request_id);
        // What the producer holds for the virtual document as the request
        // is queued: the reply must be computed on that text.
        let mut held = None;
        let (send_result, virtual_uri_observer) = {
            let connections = self.connections().await;
            let producer_is_live = connections.get(connection_key).is_some_and(|current| {
                Arc::ptr_eq(current, &handle) && current.state() == ConnectionState::Ready
            });
            let generation_matches = self.document_connection_generation(connection_key)
                == envelope.connection_generation;
            if !producer_is_live || !generation_matches {
                (
                    Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "producer connection was replaced before outgoingCalls send",
                    )),
                    None,
                )
            } else {
                let observer = self.observe_virtual_uris_for_connection(
                    connection_key,
                    envelope.connection_generation,
                );
                if let Some(uri) = virtual_uri.as_ref().map(VirtualDocumentUri::to_uri_string) {
                    held = Some(self.note_held(&uri, connection_key));
                    observer.insert(uri);
                }
                (
                    handle.send_request(request, request_id).map_err(Into::into),
                    Some(observer),
                )
            }
        };
        if let Err(error) = send_result {
            log::warn!(
                target: "kakehashi::bridge",
                "callHierarchy/outgoingCalls: failed to send request for {server_name}: {error}"
            );
            if let Some(ref id) = upstream_id {
                self.unregister_upstream_request(id, connection_key);
            }
            return None;
        }
        let virtual_uri_observer = virtual_uri_observer?;

        drop(host_lifecycle);
        let response = handle.wait_for_response(request_id, response_rx).await;
        router_guard.disarm();
        if let Some(ref id) = upstream_id {
            self.unregister_upstream_request(id, connection_key);
        }
        let response = response.ok()?;
        if !self
            .call_hierarchy_producer_is_live(
                connection_key,
                &handle,
                envelope.connection_generation,
            )
            .await
        {
            return None;
        }
        // Computed on another text than the one noted (a prepared one sent
        // ahead of it after its pair gained a peer, say): its items are not
        // in the envelope's coordinates.
        if held.is_some_and(|held| !self.held_unchanged(&held)) {
            return None;
        }
        transform_call_hierarchy_outgoing_response_to_host(
            response,
            virtual_uri.as_ref().map(VirtualDocumentUri::to_uri_string),
            &host_uri_lsp,
            &envelope,
            &virtual_uri_observer,
        )
        .ok()?
    }

    async fn call_hierarchy_producer_is_live(
        &self,
        connection_key: &ConnectionKey,
        handle: &Arc<ConnectionHandle>,
        expected_generation: u64,
    ) -> bool {
        let connections = self.connections().await;
        connections.get(connection_key).is_some_and(|current| {
            Arc::ptr_eq(current, handle) && current.state() == ConnectionState::Ready
        }) && self.document_connection_generation(connection_key) == expected_generation
    }
}

fn call_hierarchy_item_to_downstream(
    mut item: CallHierarchyItem,
    envelope: &CallHierarchyEnvelope,
    virtual_uri: Option<&VirtualDocumentUri>,
) -> CallHierarchyItem {
    if envelope.projected_from_virtual
        && let Some(virtual_uri) = virtual_uri
        && item.uri.as_str() == envelope.host_uri
    {
        item.uri = virtual_uri_to_lsp_uri(virtual_uri);
        let offset = RegionOffset::from(&envelope.offset);
        translate_host_range_to_virtual(&mut item.range, &offset);
        translate_host_range_to_virtual(&mut item.selection_range, &offset);
    }
    item
}

trait KnownVirtualUris {
    fn contains_uri(&self, uri: &str) -> bool;
}

impl KnownVirtualUris for HashSet<String> {
    fn contains_uri(&self, uri: &str) -> bool {
        self.contains(uri)
    }
}

impl KnownVirtualUris for VirtualUriObserver {
    fn contains_uri(&self, uri: &str) -> bool {
        self.contains(uri)
    }
}

fn transform_call_hierarchy_incoming_response_to_host(
    mut response: Value,
    request_virtual_uri: Option<String>,
    host_uri: &Uri,
    envelope: &CallHierarchyEnvelope,
    known_virtual_uris: &impl KnownVirtualUris,
) -> io::Result<Option<Vec<CallHierarchyIncomingCall>>> {
    const METHOD: &str = "callHierarchy/incomingCalls";
    if response_has_jsonrpc_error(&response, METHOD) {
        return Ok(None);
    }
    let Some(result) = response.get_mut("result").map(Value::take) else {
        return Err(io::Error::other(
            "callHierarchy/incomingCalls response carries neither result nor error (protocol violation)",
        ));
    };
    if result.is_null() {
        return Ok(None);
    }
    let calls: Vec<CallHierarchyIncomingCall> =
        serde_json::from_value(result).map_err(|error| {
            io::Error::other(format!(
                "malformed callHierarchy/incomingCalls result from downstream server: {error}"
            ))
        })?;
    let offset = RegionOffset::from(&envelope.offset);
    let calls = calls
        .into_iter()
        .filter_map(|mut call| {
            if is_known_scratch_uri(call.from.uri.as_str(), known_virtual_uris) {
                return None;
            }
            let projected_from_virtual = if known_virtual_uris.contains_uri(call.from.uri.as_str())
            {
                if request_virtual_uri.as_deref() != Some(call.from.uri.as_str()) {
                    return None;
                }
                call.from.uri = host_uri.clone();
                translate_contained_ranges_to_host(
                    &mut call.from.range,
                    &mut call.from.selection_range,
                    &offset,
                );
                for range in &mut call.from_ranges {
                    translate_virtual_range_to_host(range, &offset);
                }
                true
            } else {
                false
            };
            re_envelope_item(&mut call.from, envelope, projected_from_virtual);
            Some(call)
        })
        .collect();
    Ok(Some(calls))
}

fn transform_call_hierarchy_outgoing_response_to_host(
    mut response: Value,
    request_virtual_uri: Option<String>,
    host_uri: &Uri,
    envelope: &CallHierarchyEnvelope,
    known_virtual_uris: &impl KnownVirtualUris,
) -> io::Result<Option<Vec<CallHierarchyOutgoingCall>>> {
    const METHOD: &str = "callHierarchy/outgoingCalls";
    if response_has_jsonrpc_error(&response, METHOD) {
        return Ok(None);
    }
    let Some(result) = response.get_mut("result").map(Value::take) else {
        return Err(io::Error::other(
            "callHierarchy/outgoingCalls response carries neither result nor error (protocol violation)",
        ));
    };
    if result.is_null() {
        return Ok(None);
    }
    let calls: Vec<CallHierarchyOutgoingCall> =
        serde_json::from_value(result).map_err(|error| {
            io::Error::other(format!(
                "malformed callHierarchy/outgoingCalls result from downstream server: {error}"
            ))
        })?;
    let offset = RegionOffset::from(&envelope.offset);
    let calls = calls
        .into_iter()
        .filter_map(|mut call| {
            if envelope.projected_from_virtual {
                for range in &mut call.from_ranges {
                    translate_virtual_range_to_host(range, &offset);
                }
            }
            if is_known_scratch_uri(call.to.uri.as_str(), known_virtual_uris) {
                return None;
            }
            let projected_from_virtual = if known_virtual_uris.contains_uri(call.to.uri.as_str()) {
                if request_virtual_uri.as_deref() != Some(call.to.uri.as_str()) {
                    return None;
                }
                call.to.uri = host_uri.clone();
                translate_contained_ranges_to_host(
                    &mut call.to.range,
                    &mut call.to.selection_range,
                    &offset,
                );
                true
            } else {
                false
            };
            re_envelope_item(&mut call.to, envelope, projected_from_virtual);
            Some(call)
        })
        .collect();
    Ok(Some(calls))
}

fn is_known_scratch_uri(uri: &str, known_virtual_uris: &impl KnownVirtualUris) -> bool {
    VirtualDocumentUri::canonical_uri_for_scratch(uri).is_some()
        && known_virtual_uris.contains_uri(uri)
}

fn build_call_hierarchy_prepare_request(
    virtual_uri: &VirtualDocumentUri,
    mut host_position: Position,
    offset: &RegionOffset,
    request_id: RequestId,
    work_done_token: Option<NumberOrString>,
) -> JsonRpcRequest<CallHierarchyPrepareParams> {
    translate_host_position_to_virtual(&mut host_position, offset);
    JsonRpcRequest::new(
        request_id.as_i64(),
        "textDocument/prepareCallHierarchy",
        CallHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: virtual_uri_to_lsp_uri(virtual_uri),
                },
                position: host_position,
            },
            work_done_progress_params: WorkDoneProgressParams { work_done_token },
        },
    )
}

fn transform_call_hierarchy_prepare_response_to_host(
    mut response: Value,
    request_virtual_uri: &str,
    host_uri: &Uri,
    offset: &RegionOffset,
    envelope_ctx: &CallHierarchyEnvelopeContext<'_>,
) -> io::Result<Option<Vec<CallHierarchyItem>>> {
    if response_has_jsonrpc_error(&response, "textDocument/prepareCallHierarchy") {
        return Ok(None);
    }
    let Some(result) = response.get_mut("result").map(Value::take) else {
        return Err(io::Error::other(
            "textDocument/prepareCallHierarchy response carries neither result nor error (protocol violation)",
        ));
    };
    if result.is_null() {
        return Ok(None);
    }
    let items: Vec<CallHierarchyItem> = serde_json::from_value(result).map_err(|error| {
        io::Error::other(format!(
            "malformed textDocument/prepareCallHierarchy result from downstream server: {error}"
        ))
    })?;
    let items = items
        .into_iter()
        .filter_map(|mut item| {
            let uri = item.uri.as_str();
            let projected_from_virtual = if VirtualDocumentUri::is_virtual_uri(uri) {
                if uri != request_virtual_uri {
                    return None;
                }
                item.uri = host_uri.clone();
                translate_contained_ranges_to_host(
                    &mut item.range,
                    &mut item.selection_range,
                    offset,
                );
                true
            } else {
                false
            };
            let envelope_ctx = CallHierarchyEnvelopeContext {
                server_name: envelope_ctx.server_name,
                host_uri: envelope_ctx.host_uri,
                region_id: envelope_ctx.region_id,
                injection_language: envelope_ctx.injection_language,
                revision: CallHierarchyDocumentRevision {
                    incarnation: envelope_ctx.revision.incarnation,
                    content_version: envelope_ctx.revision.content_version,
                },
                connection_generation: envelope_ctx.connection_generation,
                connection_key: envelope_ctx.connection_key,
                offset: envelope_ctx.offset,
                host_layer: envelope_ctx.host_layer,
                projected_from_virtual,
            };
            envelope_item_data(&mut item, &envelope_ctx);
            Some(item)
        })
        .collect();
    Ok(Some(items))
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;
    use crate::lsp::bridge::ConnectionState;
    use crate::lsp::bridge::test_helpers::create_handle_with_key;
    use serde_json::json;

    fn incoming_test_envelope(host_uri: &Uri, key: &ConnectionKey) -> CallHierarchyEnvelope {
        CallHierarchyEnvelope {
            origin: "lua-ls".into(),
            host_uri: host_uri.to_string(),
            region_id: "region".into(),
            injection_language: "lua".into(),
            incarnation: Some(2),
            content_version: 3,
            connection_generation: 4,
            connection_key: key.clone(),
            offset: EnvelopeOffset::from(&RegionOffset::new(3, 2)),
            inner: Some(json!({ "token": 9 })),
            host_layer: false,
            projected_from_virtual: true,
        }
    }

    fn call_item(uri: &str, data: Value) -> CallHierarchyItem {
        serde_json::from_value(json!({
            "name": "f",
            "kind": 12,
            "uri": uri,
            "range": {
                "start": { "line": 3, "character": 2 },
                "end": { "line": 3, "character": 5 }
            },
            "selectionRange": {
                "start": { "line": 3, "character": 2 },
                "end": { "line": 3, "character": 3 }
            },
            "data": data
        }))
        .unwrap()
    }

    #[test]
    fn prepare_request_uses_virtual_position_and_progress_token() {
        let request = build_call_hierarchy_prepare_request(
            &VirtualDocumentUri::new(&test_host_uri(), "lua", "region"),
            Position::new(3, 4),
            &RegionOffset::new(3, 2),
            RequestId::new(7),
            Some(NumberOrString::String("progress".into())),
        );
        let value = serde_json::to_value(request).unwrap();
        assert!(
            value["params"]["textDocument"]["uri"]
                .as_str()
                .is_some_and(|uri| uri.contains("kakehashi-virtual-uri-region.lua"))
        );
        assert_eq!(
            value["params"]["position"],
            json!({ "line": 0, "character": 2 })
        );
        assert_eq!(value["params"]["workDoneToken"], "progress");
    }

    /// Through a prepared document, an item's selection is clamped into its
    /// range, as LSP requires (see `translate_contained_ranges_to_host`).
    #[test]
    fn a_prepared_items_selection_stays_inside_its_range() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("lua-ls");
        let virtual_text = "  a\n  b\n";
        let answer = serde_json::from_value(serde_json::json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""},
            {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let map = crate::lsp::bridge::protocol::apply_prepare_result(
            virtual_text,
            &crate::lsp::bridge::protocol::VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap()
        .map;
        let offset = RegionOffset::new(0, 0).with_prepared(map);
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region");
        let response = json!({ "jsonrpc": "2.0", "id": 7, "result": [{
            "name": "f",
            "kind": 12,
            "uri": virtual_uri.to_uri_string(),
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 1, "character": 0 } },
            "selectionRange": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 0 } },
            "data": null
        }]});
        let items = transform_call_hierarchy_prepare_response_to_host(
            response,
            &virtual_uri.to_uri_string(),
            &host_uri,
            &offset,
            &CallHierarchyEnvelopeContext {
                server_name: "lua-ls",
                host_uri: host_uri.as_str(),
                region_id: "region",
                injection_language: "lua",
                revision: CallHierarchyDocumentRevision {
                    incarnation: Some(2),
                    content_version: 3,
                },
                connection_generation: 4,
                connection_key: &key,
                offset: &offset,
                host_layer: false,
                projected_from_virtual: false,
            },
        )
        .unwrap()
        .unwrap();
        assert!(
            items[0].selection_range.start >= items[0].range.start,
            "{:?}",
            items[0]
        );
        assert!(
            items[0].selection_range.end <= items[0].range.end,
            "{:?}",
            items[0]
        );
    }

    #[test]
    fn prepare_response_translates_and_envelopes_same_virtual_item() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("lua-ls");
        let offset = RegionOffset::new(3, 2);
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region");
        let response = json!({ "jsonrpc": "2.0", "id": 7, "result": [{
            "name": "f",
            "kind": 12,
            "uri": virtual_uri.to_uri_string(),
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 1, "character": 1 }
            },
            "selectionRange": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 1 }
            },
            "data": { "token": 9 }
        }]});
        let items = transform_call_hierarchy_prepare_response_to_host(
            response,
            &virtual_uri.to_uri_string(),
            &host_uri,
            &offset,
            &CallHierarchyEnvelopeContext {
                server_name: "lua-ls",
                host_uri: host_uri.as_str(),
                region_id: "region",
                injection_language: "lua",
                revision: CallHierarchyDocumentRevision {
                    incarnation: Some(2),
                    content_version: 3,
                },
                connection_generation: 4,
                connection_key: &key,
                offset: &offset,
                host_layer: false,
                projected_from_virtual: false,
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(items[0].uri, host_uri);
        assert_eq!(items[0].range.start, Position::new(3, 2));
        assert_eq!(items[0].range.end, Position::new(4, 1));
        assert_eq!(items[0].selection_range.start, Position::new(3, 2));
        assert_eq!(
            items[0].data.as_ref().unwrap()["kakehashi"]["inner"],
            json!({ "token": 9 })
        );
        assert_eq!(
            items[0].data.as_ref().unwrap()["kakehashi"]["content_version"],
            3
        );
    }

    #[test]
    fn prepare_response_filters_cross_region_virtual_item() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("lua-ls");
        let offset = RegionOffset::new(3, 0);
        let request_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-a");
        let other_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-b");
        let response = json!({ "jsonrpc": "2.0", "id": 7, "result": [{
            "name": "f", "kind": 12, "uri": other_uri.to_uri_string(),
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
            "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
        }]});
        let items = transform_call_hierarchy_prepare_response_to_host(
            response,
            &request_uri.to_uri_string(),
            &host_uri,
            &offset,
            &CallHierarchyEnvelopeContext {
                server_name: "lua-ls",
                host_uri: host_uri.as_str(),
                region_id: "region-a",
                injection_language: "lua",
                revision: CallHierarchyDocumentRevision {
                    incarnation: Some(1),
                    content_version: 1,
                },
                connection_generation: 1,
                connection_key: &key,
                offset: &offset,
                host_layer: false,
                projected_from_virtual: false,
            },
        )
        .unwrap()
        .unwrap();
        assert!(items.is_empty());
    }

    #[test]
    fn incoming_request_restores_virtual_item_and_inner_data() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("lua-ls");
        let envelope = incoming_test_envelope(&host_uri, &key);
        let mut item = call_item(host_uri.as_str(), json!({ "kakehashi": envelope.clone() }));
        let stripped = strip_call_hierarchy_envelope(&mut item).unwrap();
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "lua", "region");
        let outgoing = call_hierarchy_item_to_downstream(item, &stripped, Some(&virtual_uri));

        assert_eq!(outgoing.uri.as_str(), virtual_uri.to_uri_string());
        assert_eq!(outgoing.range.start, Position::new(0, 0));
        assert_eq!(outgoing.selection_range.end, Position::new(0, 1));
        assert_eq!(outgoing.data, Some(json!({ "token": 9 })));
    }

    #[test]
    fn incoming_request_strips_unroutable_progress_tokens() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("lua-ls");
        let envelope = incoming_test_envelope(&host_uri, &key);
        let params: CallHierarchyIncomingCallsParams = serde_json::from_value(json!({
            "item": call_item(host_uri.as_str(), json!({ "kakehashi": envelope })),
            "workDoneToken": "work",
            "partialResultToken": "partial"
        }))
        .unwrap();

        let (params, _) = prepare_incoming_params(params).unwrap();
        let value = serde_json::to_value(params).unwrap();
        assert!(value.get("workDoneToken").is_none());
        assert!(value.get("partialResultToken").is_none());
    }

    #[test]
    fn outgoing_request_strips_unroutable_progress_tokens() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("lua-ls");
        let envelope = incoming_test_envelope(&host_uri, &key);
        let params: CallHierarchyOutgoingCallsParams = serde_json::from_value(json!({
            "item": call_item(host_uri.as_str(), json!({ "kakehashi": envelope })),
            "workDoneToken": "work",
            "partialResultToken": "partial"
        }))
        .unwrap();

        let (params, _) = prepare_outgoing_params(params).unwrap();
        let value = serde_json::to_value(params).unwrap();
        assert!(value.get("workDoneToken").is_none());
        assert!(value.get("partialResultToken").is_none());
    }

    #[test]
    fn incoming_request_preserves_real_item_matching_the_host_uri() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("lua-ls");
        let offset = RegionOffset::new(3, 2);
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "lua", "region");
        let response = json!({ "result": [{
            "name": "real", "kind": 12, "uri": host_uri,
            "range": { "start": { "line": 3, "character": 2 }, "end": { "line": 3, "character": 5 } },
            "selectionRange": { "start": { "line": 3, "character": 2 }, "end": { "line": 3, "character": 3 } }
        }]});
        let mut item = transform_call_hierarchy_prepare_response_to_host(
            response,
            &virtual_uri.to_uri_string(),
            &host_uri,
            &offset,
            &CallHierarchyEnvelopeContext {
                server_name: "lua-ls",
                host_uri: host_uri.as_str(),
                region_id: "region",
                injection_language: "lua",
                revision: CallHierarchyDocumentRevision {
                    incarnation: Some(2),
                    content_version: 3,
                },
                connection_generation: 4,
                connection_key: &key,
                offset: &offset,
                host_layer: false,
                projected_from_virtual: false,
            },
        )
        .unwrap()
        .unwrap()
        .remove(0);
        let envelope = strip_call_hierarchy_envelope(&mut item).unwrap();

        assert!(!envelope.projected_from_virtual);
        let outgoing = call_hierarchy_item_to_downstream(item, &envelope, Some(&virtual_uri));
        assert_eq!(outgoing.uri, host_uri);
        assert_eq!(outgoing.range.start, Position::new(3, 2));
    }

    #[test]
    fn incoming_response_translates_same_virtual_and_preserves_real_callers() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("lua-ls");
        let envelope = incoming_test_envelope(&host_uri, &key);
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "lua", "region");
        let other_virtual_uri = VirtualDocumentUri::new(&host_uri, "lua", "other");
        let scratch_uri = VirtualDocumentUri::new(
            &host_uri,
            "lua",
            &format!("region{}0-1", VirtualDocumentUri::SCRATCH_ID_MARKER),
        );
        let virtual_item = json!({
            "name": "virtual", "kind": 12, "uri": virtual_uri.to_uri_string(),
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
            "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
            "data": { "caller": "virtual" }
        });
        let external_item = json!({
            "name": "external", "kind": 12, "uri": "file:///external.lua",
            "range": { "start": { "line": 8, "character": 0 }, "end": { "line": 8, "character": 3 } },
            "selectionRange": { "start": { "line": 8, "character": 0 }, "end": { "line": 8, "character": 1 } },
            "data": { "caller": "external" }
        });
        let shaped_real_item = json!({
            "name": "shaped-real", "kind": 12,
            "uri": "file:///kakehashi-virtual-uri-region-kakehashi-scratch-1-2.lua",
            "range": { "start": { "line": 9, "character": 0 }, "end": { "line": 9, "character": 3 } },
            "selectionRange": { "start": { "line": 9, "character": 0 }, "end": { "line": 9, "character": 1 } }
        });
        let mut cross_item = virtual_item.clone();
        cross_item["uri"] = json!(other_virtual_uri.to_uri_string());
        let mut scratch_item = virtual_item.clone();
        scratch_item["uri"] = json!(scratch_uri.to_uri_string());
        let response = json!({ "result": [
            { "from": virtual_item, "fromRanges": [{ "start": { "line": 0, "character": 1 }, "end": { "line": 0, "character": 2 } }] },
            { "from": external_item, "fromRanges": [{ "start": { "line": 8, "character": 1 }, "end": { "line": 8, "character": 2 } }] },
            { "from": shaped_real_item, "fromRanges": [] },
            { "from": cross_item, "fromRanges": [] },
            { "from": scratch_item, "fromRanges": [] }
        ]});

        let known_virtual_uris = HashSet::from([
            virtual_uri.to_uri_string(),
            other_virtual_uri.to_uri_string(),
            scratch_uri.to_uri_string(),
        ]);

        let calls = transform_call_hierarchy_incoming_response_to_host(
            response,
            Some(virtual_uri.to_uri_string()),
            &host_uri,
            &envelope,
            &known_virtual_uris,
        )
        .unwrap()
        .unwrap();

        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].from.uri, host_uri);
        assert_eq!(calls[0].from.range.start, Position::new(3, 2));
        assert_eq!(calls[0].from_ranges[0].start, Position::new(3, 3));
        assert_eq!(calls[1].from.uri.as_str(), "file:///external.lua");
        assert_eq!(calls[1].from.range.start, Position::new(8, 0));
        assert_eq!(calls[1].from_ranges[0].start, Position::new(8, 1));
        assert_eq!(
            calls[2].from.uri.as_str(),
            "file:///kakehashi-virtual-uri-region-kakehashi-scratch-1-2.lua"
        );
        assert_eq!(
            extract_call_hierarchy_envelope(&calls[1].from)
                .unwrap()
                .inner,
            Some(json!({ "caller": "external" }))
        );
    }

    #[test]
    fn outgoing_response_translates_caller_ranges_and_same_virtual_callee() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("lua-ls");
        let envelope = incoming_test_envelope(&host_uri, &key);
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "lua", "region");
        let other_virtual_uri = VirtualDocumentUri::new(&host_uri, "lua", "other");
        let scratch_uri = VirtualDocumentUri::new(
            &host_uri,
            "lua",
            &format!("region{}0-1", VirtualDocumentUri::SCRATCH_ID_MARKER),
        );
        let virtual_item = json!({
            "name": "virtual", "kind": 12, "uri": virtual_uri.to_uri_string(),
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
            "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
            "data": { "callee": "virtual" }
        });
        let external_item = json!({
            "name": "external", "kind": 12, "uri": "file:///kakehashi-virtual-uri-region-kakehashi-scratch-1-2.lua",
            "range": { "start": { "line": 8, "character": 0 }, "end": { "line": 8, "character": 3 } },
            "selectionRange": { "start": { "line": 8, "character": 0 }, "end": { "line": 8, "character": 1 } },
            "data": { "callee": "external" }
        });
        let mut cross_item = virtual_item.clone();
        cross_item["uri"] = json!(other_virtual_uri.to_uri_string());
        let mut scratch_item = virtual_item.clone();
        scratch_item["uri"] = json!(scratch_uri.to_uri_string());
        let response = json!({ "result": [
            { "to": virtual_item, "fromRanges": [{ "start": { "line": 0, "character": 1 }, "end": { "line": 0, "character": 2 } }] },
            { "to": external_item, "fromRanges": [{ "start": { "line": 0, "character": 2 }, "end": { "line": 0, "character": 3 } }] },
            { "to": cross_item, "fromRanges": [] },
            { "to": scratch_item, "fromRanges": [] }
        ]});

        let calls = transform_call_hierarchy_outgoing_response_to_host(
            response,
            Some(virtual_uri.to_uri_string()),
            &host_uri,
            &envelope,
            &HashSet::from([
                virtual_uri.to_uri_string(),
                other_virtual_uri.to_uri_string(),
                scratch_uri.to_uri_string(),
            ]),
        )
        .unwrap()
        .unwrap();

        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].to.uri, host_uri);
        assert_eq!(calls[0].to.range.start, Position::new(3, 2));
        assert_eq!(calls[0].from_ranges[0].start, Position::new(3, 3));
        assert_eq!(
            calls[1].to.uri.as_str(),
            "file:///kakehashi-virtual-uri-region-kakehashi-scratch-1-2.lua"
        );
        assert_eq!(calls[1].to.range.start, Position::new(8, 0));
        assert_eq!(calls[1].from_ranges[0].start, Position::new(3, 4));
        assert_eq!(
            extract_call_hierarchy_envelope(&calls[1].to).unwrap().inner,
            Some(json!({ "callee": "external" }))
        );
    }

    #[test]
    fn marker_bearing_language_canonical_items_are_projected_not_scratch() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("custom-ls");
        let envelope = incoming_test_envelope(&host_uri, &key);
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "foo-kakehashi-scratch-bar", "region");
        let item = json!({
            "name": "canonical", "kind": 12, "uri": virtual_uri.to_uri_string(),
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
            "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
        });
        let known = HashSet::from([virtual_uri.to_uri_string()]);

        let incoming = transform_call_hierarchy_incoming_response_to_host(
            json!({ "result": [{ "from": item.clone(), "fromRanges": [] }] }),
            Some(virtual_uri.to_uri_string()),
            &host_uri,
            &envelope,
            &known,
        )
        .unwrap()
        .unwrap();
        let outgoing = transform_call_hierarchy_outgoing_response_to_host(
            json!({ "result": [{ "to": item, "fromRanges": [] }] }),
            Some(virtual_uri.to_uri_string()),
            &host_uri,
            &envelope,
            &known,
        )
        .unwrap()
        .unwrap();

        assert_eq!(incoming[0].from.uri, host_uri);
        assert_eq!(outgoing[0].to.uri, host_uri);
    }

    #[test]
    fn outgoing_response_preserves_ranges_for_real_caller_from_virtual_producer() {
        let host_uri: Uri = "file:///test.md".parse().unwrap();
        let key = ConnectionKey::shared("lua-ls");
        let mut envelope = incoming_test_envelope(&host_uri, &key);
        envelope.projected_from_virtual = false;
        let virtual_uri = VirtualDocumentUri::new(&host_uri, "lua", "region");
        let response = json!({ "result": [{
            "to": {
                "name": "external-callee", "kind": 12, "uri": "file:///callee.lua",
                "range": { "start": { "line": 8, "character": 0 }, "end": { "line": 8, "character": 3 } },
                "selectionRange": { "start": { "line": 8, "character": 0 }, "end": { "line": 8, "character": 1 } }
            },
            "fromRanges": [{ "start": { "line": 20, "character": 1 }, "end": { "line": 20, "character": 2 } }]
        }]});

        let calls = transform_call_hierarchy_outgoing_response_to_host(
            response,
            Some(virtual_uri.to_uri_string()),
            &host_uri,
            &envelope,
            &HashSet::from([virtual_uri.to_uri_string()]),
        )
        .unwrap()
        .unwrap();

        assert_eq!(calls[0].from_ranges[0].start, Position::new(20, 1));
    }

    #[tokio::test]
    async fn virtual_uri_snapshot_uses_producer_tracking_not_filename_shape() {
        let pool = LanguageServerPool::new();
        let host_uri = url::Url::parse("file:///project/test.md").unwrap();
        let host_uri_lsp: Uri = host_uri.as_str().parse().unwrap();
        let virtual_uri = VirtualDocumentUri::new(&host_uri_lsp, "lua", "region");
        let key = ConnectionKey::for_server("lua-ls");
        pool.register_opened_document(&host_uri, &virtual_uri, &key)
            .await;
        let shaped_real_uri = "file:///external/kakehashi-virtual-uri-other.lua";
        let generation = pool.document_connection_generation(&key);
        let known = pool.observe_virtual_uris_for_connection(&key, generation);

        assert!(known.contains(&virtual_uri.to_uri_string()));
        assert!(!known.contains(shaped_real_uri));
    }

    #[tokio::test]
    async fn retired_exact_producer_is_not_live() {
        let pool = LanguageServerPool::new();
        let key = ConnectionKey::for_server("lua-ls");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&handle)).await;
        let generation = pool.document_connection_generation(&key);
        handle.begin_shutdown();

        assert!(
            !pool
                .call_hierarchy_producer_is_live(&key, &handle, generation)
                .await,
            "pointer and generation equality must not revive a retired producer"
        );
    }

    #[tokio::test]
    async fn incoming_response_rejects_a_replaced_producer_after_admission() {
        let pool = Arc::new(LanguageServerPool::new());
        let key = ConnectionKey::for_server("lua-ls");
        let admitted = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&admitted)).await;
        let host_uri = url::Url::parse("file:///test.lua").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        let admitted_generation = pool.document_connection_generation(&key);
        let host_uri_lsp: Uri = host_uri.as_str().parse().unwrap();
        let envelope = CallHierarchyEnvelope {
            origin: "lua-ls".into(),
            host_uri: host_uri.to_string(),
            region_id: String::new(),
            injection_language: String::new(),
            incarnation: Some(1),
            content_version: 1,
            connection_generation: admitted_generation,
            connection_key: key.clone(),
            offset: EnvelopeOffset::from(&RegionOffset::new(0, 0)),
            inner: Some(json!({ "token": 9 })),
            host_layer: true,
            projected_from_virtual: false,
        };
        let params = CallHierarchyIncomingCallsParams {
            item: call_item(host_uri.as_str(), json!({ "token": 9 })),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let upstream_id = UpstreamId::Number(77);
        let request = {
            let pool = Arc::clone(&pool);
            let upstream_id = upstream_id.clone();
            tokio::spawn(async move {
                pool.send_call_hierarchy_incoming_request(
                    &BridgeServerConfig::default(),
                    params,
                    envelope,
                    Some(upstream_id),
                )
                .await
            })
        };
        let downstream_id = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(id) = admitted
                    .router()
                    .lookup_downstream_ids(&upstream_id)
                    .into_iter()
                    .next()
                {
                    break id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("incoming request must be admitted");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !admitted.router().is_sent(downstream_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("incoming request must be sent before replacement");

        let replacement = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(replacement).await;
        let _ = admitted.router().route(json!({
            "jsonrpc": "2.0",
            "id": downstream_id.as_i64(),
            "result": [{
                "from": {
                    "name": "old-producer", "kind": 12, "uri": host_uri_lsp,
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                    "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
                },
                "fromRanges": []
            }]
        }));

        assert!(
            request.await.unwrap().is_none(),
            "the full response path must discard an admitted old-producer response"
        );
    }

    #[tokio::test]
    async fn incoming_response_classifies_sibling_opened_then_closed_in_flight() {
        let pool = Arc::new(LanguageServerPool::new());
        let key = ConnectionKey::for_server("lua-ls");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&handle)).await;
        let host_uri = url::Url::parse("file:///test.lua").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        let generation = pool.document_connection_generation(&key);
        let envelope = CallHierarchyEnvelope {
            origin: "lua-ls".into(),
            host_uri: host_uri.to_string(),
            region_id: String::new(),
            injection_language: String::new(),
            incarnation: Some(1),
            content_version: 1,
            connection_generation: generation,
            connection_key: key.clone(),
            offset: EnvelopeOffset::from(&RegionOffset::new(0, 0)),
            inner: Some(json!({ "token": 9 })),
            host_layer: true,
            projected_from_virtual: false,
        };
        let params = CallHierarchyIncomingCallsParams {
            item: call_item(host_uri.as_str(), json!({ "token": 9 })),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let upstream_id = UpstreamId::Number(79);
        let request = {
            let pool = Arc::clone(&pool);
            let upstream_id = upstream_id.clone();
            tokio::spawn(async move {
                pool.send_call_hierarchy_incoming_request(
                    &BridgeServerConfig::default(),
                    params,
                    envelope,
                    Some(upstream_id),
                )
                .await
            })
        };
        let downstream_id = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(id) = handle
                    .router()
                    .lookup_downstream_ids(&upstream_id)
                    .into_iter()
                    .next()
                {
                    break id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("incoming request must be admitted");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !handle.router().is_sent(downstream_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("incoming request must be sent");

        let sibling_host = url::Url::parse("file:///sibling.md").unwrap();
        let sibling_host_lsp: Uri = sibling_host.as_str().parse().unwrap();
        let sibling_virtual = VirtualDocumentUri::new(&sibling_host_lsp, "lua", "sibling");
        pool.register_opened_document(&sibling_host, &sibling_virtual, &key)
            .await;
        pool.untrack_document(&sibling_virtual, &key).await;
        assert!(!pool.is_document_opened_on_connection(&sibling_virtual, &key));
        let _ = handle.router().route(json!({
            "jsonrpc": "2.0",
            "id": downstream_id.as_i64(),
            "result": [{
                "from": {
                    "name": "sibling", "kind": 12,
                    "uri": sibling_virtual.to_uri_string(),
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                    "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
                },
                "fromRanges": []
            }]
        }));

        assert_eq!(request.await.unwrap(), Some(Vec::new()));
    }

    #[tokio::test]
    async fn outgoing_response_rejects_a_replaced_producer_after_admission() {
        let pool = Arc::new(LanguageServerPool::new());
        let key = ConnectionKey::for_server("lua-ls");
        let admitted = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&admitted)).await;
        let host_uri = url::Url::parse("file:///test.lua").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        let admitted_generation = pool.document_connection_generation(&key);
        let host_uri_lsp: Uri = host_uri.as_str().parse().unwrap();
        let envelope = CallHierarchyEnvelope {
            origin: "lua-ls".into(),
            host_uri: host_uri.to_string(),
            region_id: String::new(),
            injection_language: String::new(),
            incarnation: Some(1),
            content_version: 1,
            connection_generation: admitted_generation,
            connection_key: key.clone(),
            offset: EnvelopeOffset::from(&RegionOffset::new(0, 0)),
            inner: Some(json!({ "token": 9 })),
            host_layer: true,
            projected_from_virtual: false,
        };
        let params = CallHierarchyOutgoingCallsParams {
            item: call_item(host_uri.as_str(), json!({ "token": 9 })),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let upstream_id = UpstreamId::Number(78);
        let request = {
            let pool = Arc::clone(&pool);
            let upstream_id = upstream_id.clone();
            tokio::spawn(async move {
                pool.send_call_hierarchy_outgoing_request(
                    &BridgeServerConfig::default(),
                    params,
                    envelope,
                    Some(upstream_id),
                )
                .await
            })
        };
        let downstream_id = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(id) = admitted
                    .router()
                    .lookup_downstream_ids(&upstream_id)
                    .into_iter()
                    .next()
                {
                    break id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("outgoing request must be admitted");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !admitted.router().is_sent(downstream_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("outgoing request must be sent before replacement");

        let replacement = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(replacement).await;
        let _ = admitted.router().route(json!({
            "jsonrpc": "2.0",
            "id": downstream_id.as_i64(),
            "result": [{
                "to": {
                    "name": "old-producer", "kind": 12, "uri": host_uri_lsp,
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                    "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
                },
                "fromRanges": []
            }]
        }));

        assert!(
            request.await.unwrap().is_none(),
            "the full outgoing response path must discard an admitted old-producer response"
        );
    }

    #[tokio::test]
    async fn outgoing_response_classifies_scratch_only_sibling_closed_before_request() {
        let pool = Arc::new(LanguageServerPool::new());
        let key = ConnectionKey::for_server("lua-ls");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&handle)).await;
        let sibling_host = url::Url::parse("file:///sibling.md").unwrap();
        let sibling_host_lsp: Uri = sibling_host.as_str().parse().unwrap();
        let sibling_virtual = VirtualDocumentUri::new(
            &sibling_host_lsp,
            "lua",
            &format!("sibling{}0-1", VirtualDocumentUri::SCRATCH_ID_MARKER),
        );
        pool.register_opened_document(&sibling_host, &sibling_virtual, &key)
            .await;
        pool.untrack_document(&sibling_virtual, &key).await;
        let host_uri = url::Url::parse("file:///test.lua").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        let generation = pool.document_connection_generation(&key);
        let envelope = CallHierarchyEnvelope {
            origin: "lua-ls".into(),
            host_uri: host_uri.to_string(),
            region_id: String::new(),
            injection_language: String::new(),
            incarnation: Some(1),
            content_version: 1,
            connection_generation: generation,
            connection_key: key.clone(),
            offset: EnvelopeOffset::from(&RegionOffset::new(0, 0)),
            inner: Some(json!({ "token": 9 })),
            host_layer: true,
            projected_from_virtual: false,
        };
        let params = CallHierarchyOutgoingCallsParams {
            item: call_item(host_uri.as_str(), json!({ "token": 9 })),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let upstream_id = UpstreamId::Number(80);
        let request = {
            let pool = Arc::clone(&pool);
            let upstream_id = upstream_id.clone();
            tokio::spawn(async move {
                pool.send_call_hierarchy_outgoing_request(
                    &BridgeServerConfig::default(),
                    params,
                    envelope,
                    Some(upstream_id),
                )
                .await
            })
        };
        let downstream_id = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(id) = handle
                    .router()
                    .lookup_downstream_ids(&upstream_id)
                    .into_iter()
                    .next()
                {
                    break id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("outgoing request must be admitted");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !handle.router().is_sent(downstream_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("outgoing request must be sent");

        let _ = handle.router().route(json!({
            "jsonrpc": "2.0",
            "id": downstream_id.as_i64(),
            "result": [{
                "to": {
                    "name": "sibling", "kind": 12,
                    "uri": sibling_virtual.to_uri_string(),
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                    "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
                },
                "fromRanges": []
            }]
        }));

        assert_eq!(request.await.unwrap(), Some(Vec::new()));
    }
}
