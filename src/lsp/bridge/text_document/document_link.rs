//! Document link request handling for bridge connections, with host/virtual
//! coordinate transformation.
//!
//! Unlike position-based requests (hover, definition, etc.), document link
//! requests operate on the entire document — they take no position parameter.
//!
//! Requests are queued via the channel-based writer task (`send_request()`) for
//! FIFO ordering with other messages (ls-bridge-message-ordering single-writer loop).

use super::host::{HostResolveContext, HostResolveReader};
use std::io;
use std::sync::Arc;

use crate::config::settings::BridgeServerConfig;
use crate::lsp::bridge::RequestText;
use crate::lsp::bridge::envelope::{
    ENVELOPE_KEY, listed_text_stamp, nests_reserved_key, should_envelope, wrap_envelope,
};
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower_lsp_server::ls_types::DocumentLink;
use url::Url;

use super::super::pool::{
    ConnectionKey, ConnectionState, HeldNote, LanguageServerPool, UpstreamId,
};
use super::super::protocol::{
    DocumentParams, JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri,
    build_whole_document_request, response_has_jsonrpc_error,
};
use super::super::protocol::{translate_host_range_to_virtual, translate_virtual_range_to_host};
use super::completion::EnvelopeOffset;
use crate::config::{merge_bridge_server_configs, resolve_with_wildcard};
use crate::lsp::bridge::actor::RouterCleanupGuard;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct DocumentLinkEnvelope {
    pub(crate) origin: String,
    pub(crate) host_uri: String,
    pub(crate) region_id: String,
    pub(crate) injection_language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) incarnation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) connection_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) connection_key: Option<ConnectionKey>,
    pub(crate) offset: EnvelopeOffset,
    /// The block's text the link was made for
    /// ([`listed_text_stamp`]). `None` on the host layer, whose links are
    /// resolved against the document's current text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) text_stamp: Option<String>,
    pub(crate) inner: Option<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) host_layer: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl DocumentLinkEnvelope {
    pub(crate) fn is_host_layer(&self) -> bool {
        self.host_layer && self.region_id.is_empty()
    }
}

struct DocumentLinkEnvelopeContext<'a> {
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

fn envelope_link_data(link: &mut DocumentLink, ctx: &DocumentLinkEnvelopeContext<'_>) {
    let inner = link.data.take();
    let envelope = DocumentLinkEnvelope {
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
    link.data = Some(wrap_envelope(&envelope, inner));
}

pub(crate) fn extract_document_link_envelope(link: &DocumentLink) -> Option<DocumentLinkEnvelope> {
    let wrapper = link.data.as_ref()?.get(ENVELOPE_KEY)?;
    serde_json::from_value(wrapper.clone()).ok()
}

fn strip_document_link_envelope(link: &mut DocumentLink) -> Option<DocumentLinkEnvelope> {
    let mut envelope = extract_document_link_envelope(link)?;
    link.data = envelope.inner.take();
    Some(envelope)
}

fn re_envelope_link(link: &mut DocumentLink, envelope: &DocumentLinkEnvelope) {
    // Written as a fresh mint writes it, but keeping the mark of a link
    // minted from a prepared document (see `EnvelopeOffset::rewritten`).
    // Field by field: the offset is rewritten, not cloned to be dropped.
    let rebuilt = DocumentLinkEnvelope {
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
    link.data = Some(wrap_envelope(&rebuilt, link.data.take()));
}

pub(crate) fn envelope_host_document_links(
    links: &mut [DocumentLink],
    server_name: &str,
    host_uri: &str,
    incarnation: Option<u64>,
    connection_generation: u64,
    connection_key: &ConnectionKey,
    server_resolves: bool,
) {
    let offset = RegionOffset::new(0, 0);
    let ctx = DocumentLinkEnvelopeContext {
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
    for link in links {
        if should_envelope(link.data.as_ref(), server_resolves) {
            envelope_link_data(link, &ctx);
        }
    }
}

impl LanguageServerPool {
    /// Send a document link request and wait for the response.
    ///
    /// Delegates to [`execute_bridge_request_with_handle`](Self::execute_bridge_request_with_handle) for the
    /// full lifecycle, providing document-link-specific request building and response
    /// transformation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_document_link_request(
        &self,
        server_name: &str,
        server_config: &BridgeServerConfig,
        host_uri: &Url,
        injection_language: &str,
        region_id: &str,
        offset: RegionOffset,
        virtual_content: &RequestText,
        upstream_request_id: Option<UpstreamId>,
    ) -> io::Result<Option<Vec<DocumentLink>>> {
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
        if !handle.has_capability("textDocument/documentLink") {
            return Ok(None);
        }
        let connection_key = handle.key().clone();
        let connection_generation = self.document_connection_generation(&connection_key);
        // Read resolve support when the RESPONSE arrives, as the host layer
        // does: a dynamic `resolveProvider` registration can land between
        // send and reply, and the envelope decision should see it.
        let origin = Arc::clone(&handle);
        self.execute_bridge_request_with_handle(
            handle,
            host_uri,
            injection_language,
            region_id,
            &offset,
            virtual_content,
            upstream_request_id,
            build_document_link_request,
            |response, ctx| {
                let text_stamp = listed_text_stamp(virtual_content, ctx.offset);
                transform_document_link_response_to_host(
                    response,
                    ctx.offset,
                    origin.has_capability("documentLink/resolve"),
                    &DocumentLinkEnvelopeContext {
                        server_name,
                        host_uri: host_uri.as_str(),
                        region_id,
                        injection_language,
                        incarnation: host_incarnation,
                        connection_generation: Some(connection_generation),
                        connection_key: Some(&connection_key),
                        offset: ctx.offset,
                        text_stamp: Some(&text_stamp),
                        host_layer: false,
                    },
                )
            },
        )
        .await
    }

    pub(crate) async fn dispatch_document_link_resolve(
        &self,
        mut link: DocumentLink,
        settings: &crate::config::settings::WorkspaceSettings,
        upstream_id: Option<UpstreamId>,
        read_host: HostResolveReader<'_>,
    ) -> DocumentLink {
        let Some(envelope) = strip_document_link_envelope(&mut link) else {
            return link;
        };

        if !crate::config::is_server_spawnable(&settings.language_servers, &envelope.origin) {
            re_envelope_link(&mut link, &envelope);
            return link;
        }
        let Some(config) = resolve_with_wildcard(
            &settings.language_servers,
            &envelope.origin,
            merge_bridge_server_configs,
        ) else {
            re_envelope_link(&mut link, &envelope);
            return link;
        };

        self.send_document_link_resolve_request(&config, link, envelope, upstream_id, read_host)
            .await
    }

    async fn send_document_link_resolve_request(
        &self,
        server_config: &BridgeServerConfig,
        mut link: DocumentLink,
        envelope: DocumentLinkEnvelope,
        upstream_id: Option<UpstreamId>,
        read_host: HostResolveReader<'_>,
    ) -> DocumentLink {
        let server_name = &envelope.origin;
        // One function serves both layers; tag the host one like the
        // completion and codeAction host paths do.
        let layer = if envelope.is_host_layer() {
            " (host)"
        } else {
            ""
        };
        let Ok(host_uri) = Url::parse(&envelope.host_uri) else {
            re_envelope_link(&mut link, &envelope);
            return link;
        };
        if envelope
            .incarnation
            .is_some_and(|expected| self.current_host_incarnation(&host_uri) != Some(expected))
        {
            re_envelope_link(&mut link, &envelope);
            return link;
        }

        let Some(expected_generation) = envelope.connection_generation else {
            re_envelope_link(&mut link, &envelope);
            return link;
        };
        let Some(connection_key) = envelope
            .connection_key
            .as_ref()
            .filter(|key| key.server() == server_name)
        else {
            re_envelope_link(&mut link, &envelope);
            return link;
        };
        // Lock-free fail-soft for the steady-state stale link (a generation
        // the key has long moved past); the lookup below re-compares under
        // the `connections` lock, so a purge racing this check cannot hand
        // back the replacement it installed.
        if self.document_connection_generation(connection_key) != expected_generation {
            re_envelope_link(&mut link, &envelope);
            return link;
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
            Ok(handle) => handle,
            Err(error) => {
                warn!(
                    target: "kakehashi::bridge",
                    "documentLink/resolve{layer}: failed to connect to {server_name}: {error}"
                );
                re_envelope_link(&mut link, &envelope);
                return link;
            }
        };

        if !handle.has_capability("documentLink/resolve") {
            // Two ways here. The payload nests the reserved key: as far as
            // this branch can tell, the origin never advertised resolve and
            // the wrap existed only to nest it — steady state, so every
            // client resolve of that link that clears the gates above
            // lands here; say so quietly. Otherwise the origin did advertise
            // and a respawn or dynamic unregister withdrew the capability
            // under the link: anomalous.
            if nests_reserved_key(link.data.as_ref()) {
                debug!(
                    target: "kakehashi::bridge",
                    "documentLink/resolve{layer}: {server_name:?} does not advertise resolveProvider; the link was \
                     enveloped only to nest a reserved-key payload; returning unresolved"
                );
            } else {
                warn!(
                    target: "kakehashi::bridge",
                    "documentLink/resolve{layer}: {server_name:?} no longer advertises resolveProvider; returning unresolved"
                );
            }
            re_envelope_link(&mut link, &envelope);
            return link;
        }

        if envelope.is_host_layer() && envelope.incarnation.is_none() {
            re_envelope_link(&mut link, &envelope);
            return link;
        }
        let connection_key = handle.key();
        if let Some(ref id) = upstream_id {
            self.register_upstream_request_for_handle(id.clone(), &handle);
        }
        let (request_id, response_rx) = match handle
            .register_request_with_upstream(upstream_id.clone())
        {
            Ok(pair) => pair,
            Err(error) => {
                warn!(
                    target: "kakehashi::bridge",
                    "documentLink/resolve{layer}: failed to register request for {server_name}: {error}"
                );
                if let Some(ref id) = upstream_id {
                    self.unregister_upstream_request(id, connection_key);
                }
                re_envelope_link(&mut link, &envelope);
                return link;
            }
        };

        let mut outgoing = link.clone();
        if !envelope.is_host_layer() {
            translate_host_range_to_virtual(
                &mut outgoing.range,
                &RegionOffset::from(&envelope.offset),
            );
        }
        let request = build_document_link_resolve_request(&outgoing, request_id);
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
                // resolve is queued: the reply (a target computed from it)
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
        if let Err(error) = send_result {
            warn!(
                target: "kakehashi::bridge",
                "documentLink/resolve{layer}: failed to send request for {server_name}: {error}"
            );
            if let Some(ref id) = upstream_id {
                self.unregister_upstream_request(id, connection_key);
            }
            re_envelope_link(&mut link, &envelope);
            return link;
        }

        let response = handle.wait_for_response(request_id, response_rx).await;
        router_guard.disarm();
        if let Some(ref id) = upstream_id {
            self.unregister_upstream_request(id, connection_key);
        }

        let response = match response {
            Ok(response) => response,
            Err(error) => {
                warn!(
                    target: "kakehashi::bridge",
                    "documentLink/resolve{layer} failed for server {server_name}: {error}"
                );
                re_envelope_link(&mut link, &envelope);
                return link;
            }
        };

        let producer_is_still_live = {
            let connections = self.connections().await;
            connections.get(connection_key).is_some_and(|current| {
                Arc::ptr_eq(current, &handle)
                    && current.state() == ConnectionState::Ready
                    && self.document_connection_generation(connection_key) == expected_generation
            })
        };
        // Computed on another text than the one noted (a prepared one sent
        // ahead of it, or after it, once its region gained a peer): not on
        // the text the link was minted from.
        if !producer_is_still_live || !self.held_unchanged(&held) {
            re_envelope_link(&mut link, &envelope);
            return link;
        }

        match parse_document_link_resolve_response(response) {
            Some(mut resolved) => {
                // Resolve materializes target/tooltip; the range belongs to the
                // original document-link result and was already translated and
                // freshness-checked.
                resolved.range = link.range;
                if resolved.data.is_none() {
                    resolved.data = link.data.take();
                }
                re_envelope_link(&mut resolved, &envelope);
                resolved
            }
            None => {
                re_envelope_link(&mut link, &envelope);
                link
            }
        }
    }
}

/// Build a JSON-RPC document link request for a downstream language server.
fn build_document_link_request(
    virtual_uri: &VirtualDocumentUri,
    request_id: RequestId,
) -> JsonRpcRequest<DocumentParams> {
    build_whole_document_request(virtual_uri, request_id, "textDocument/documentLink")
}

fn build_document_link_resolve_request(
    link: &DocumentLink,
    request_id: RequestId,
) -> JsonRpcRequest<&DocumentLink> {
    JsonRpcRequest::new(request_id.as_i64(), "documentLink/resolve", link)
}

fn parse_document_link_resolve_response(mut response: serde_json::Value) -> Option<DocumentLink> {
    if response_has_jsonrpc_error(&response, "documentLink/resolve") {
        return None;
    }
    let result = response.get_mut("result").map(serde_json::Value::take)?;
    if result.is_null() {
        return None;
    }
    serde_json::from_value(result).ok()
}

/// Transform a document link response from virtual to host document coordinates.
///
/// Each link's `range` is translated by `offset`; `target` and `tooltip` are
/// preserved. `data` is wrapped in a routing envelope for each link that
/// `should_envelope` selects (the origin advertises `documentLink/resolve`,
/// or the payload squats on the reserved key); the rest pass through bare.
fn transform_document_link_response_to_host(
    mut response: serde_json::Value,
    offset: &RegionOffset,
    server_resolves: bool,
    envelope_ctx: &DocumentLinkEnvelopeContext<'_>,
) -> Option<Vec<DocumentLink>> {
    if response_has_jsonrpc_error(&response, "textDocument/documentLink") {
        return None;
    }
    let result = response.get_mut("result").map(serde_json::Value::take)?;

    if result.is_null() {
        return None;
    }

    // Parse into typed Vec<DocumentLink>
    let mut links: Vec<DocumentLink> = serde_json::from_value(result).ok()?;

    // Transform ranges to host coordinates
    for link in &mut links {
        translate_virtual_range_to_host(&mut link.range, offset);
        if should_envelope(link.data.as_ref(), server_resolves) {
            envelope_link_data(link, envelope_ctx);
        }
    }

    Some(links)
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

    /// Run the virt transform for a resolving origin: every link is enveloped.
    /// (The completion twin defaults the other way — its helper is named for
    /// a non-resolving origin.)
    fn transform_for_resolving_server(
        response: serde_json::Value,
        offset: &RegionOffset,
    ) -> Option<Vec<DocumentLink>> {
        transform_with_resolve_support(response, offset, true)
    }

    fn transform_with_resolve_support(
        response: serde_json::Value,
        offset: &RegionOffset,
        server_resolves: bool,
    ) -> Option<Vec<DocumentLink>> {
        let connection_key = ConnectionKey::shared("lua-ls");
        transform_document_link_response_to_host(
            response,
            offset,
            server_resolves,
            &DocumentLinkEnvelopeContext {
                server_name: "lua-ls",
                host_uri: "file:///test.md",
                region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                injection_language: "lua",
                incarnation: Some(1),
                connection_generation: Some(4),
                connection_key: Some(&connection_key),
                offset,
                text_stamp: Some("a430d84680aabd0b"),
                host_layer: false,
            },
        )
    }

    /// A link listed from a prepared text is stamped with the block's own
    /// text, as one listed from the text as is: a resolve compares the block
    /// it rebuilds from the host, which knows nothing of the prepared text.
    #[tokio::test]
    async fn a_link_listed_from_a_prepared_text_is_stamped_with_the_blocks_own_text() {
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
                    pool.send_document_link_request(
                        "lua-ls",
                        &crate::lsp::bridge::test_helpers::devnull_config_for_language("lua"),
                        &host_uri,
                        "lua",
                        "01JPMQ8ZYYQA1W3AVPW4JDRZFR",
                        offset,
                        &text,
                        Some(upstream_id),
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
            let envelope = extract_document_link_envelope(&listed[0]).unwrap();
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
    /// once its region gained a peer) is dropped, its target computed on
    /// another text than the link was minted from.
    #[tokio::test]
    async fn a_link_resolve_computed_on_a_prepared_text_is_dropped() {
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
            let envelope = DocumentLinkEnvelope {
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
                    pool.send_document_link_resolve_request(
                        &BridgeServerConfig::default(),
                        unresolved_link(Some(json!({ "token": 1 }))),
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
                    "target": "file:///resolved.lua"
                }
            }));
            let result = request.await.unwrap();
            let surfaces = matches!(sent, None | Some("closed as is"));
            assert_eq!(result.target.is_some(), surfaces, "{sent:?}");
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
        let link = unresolved_link(Some(json!({ "token": 1 })));
        let envelope = DocumentLinkEnvelope {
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
                pool.send_document_link_resolve_request(
                    &BridgeServerConfig::default(),
                    link,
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
                "target": "file:///stale.lua"
            }
        }));

        let result = request.await.unwrap();
        assert!(result.target.is_none());
        assert!(extract_document_link_envelope(&result).is_some());
    }

    fn unresolved_link(data: Option<serde_json::Value>) -> DocumentLink {
        DocumentLink {
            range: tower_lsp_server::ls_types::Range::default(),
            target: None,
            tooltip: None,
            data,
        }
    }

    // ==========================================================================
    // Document link request tests
    // ==========================================================================

    #[test]
    fn document_link_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_document_link_request(&virtual_uri, RequestId::new(42));

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn document_link_request_has_correct_method_and_no_position() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_document_link_request(&virtual_uri, RequestId::new(123));

        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["jsonrpc"], "2.0");
        assert_eq!(json["id"], 123);
        assert_eq!(json["method"], "textDocument/documentLink");
        assert!(
            json["params"].get("position").is_none(),
            "DocumentLink request should not have position parameter"
        );
    }

    #[test]
    fn document_link_resolve_request_carries_the_link_as_params() {
        let link = unresolved_link(Some(json!({"token": 7})));
        let request = build_document_link_resolve_request(&link, RequestId::new(9));
        let value = serde_json::to_value(request).expect("request should serialize");

        assert_eq!(value["method"], "documentLink/resolve");
        assert_eq!(value["params"]["data"]["token"], 7);
    }

    #[test]
    fn document_link_response_wraps_downstream_data_for_resolve_routing() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [{
                "range": {
                    "start": { "line": 0, "character": 1 },
                    "end": { "line": 0, "character": 4 }
                },
                "data": { "token": "link-1" }
            }]
        });

        let links = transform_for_resolving_server(response, &RegionOffset::new(3, 2)).unwrap();
        let envelope = extract_document_link_envelope(&links[0]).expect("routing envelope");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(envelope.host_uri, "file:///test.md");
        assert_eq!(envelope.inner, Some(json!({"token": "link-1"})));
        assert_eq!(envelope.connection_generation, Some(4));
        assert_eq!(
            envelope.connection_key,
            Some(ConnectionKey::shared("lua-ls"))
        );
        assert_eq!(links[0].range.start.line, 3);
        assert_eq!(links[0].range.start.character, 3);
    }

    /// A downstream that cannot resolve gains nothing from the envelope, and
    /// wrapping its `data` anyway hides the payload it asked to get back. The
    /// host helper already gates on the capability; the virtual layer must use
    /// the same rule — including the reserved-key exception, so a downstream
    /// cannot smuggle its own `kakehashi` object through as routing metadata.
    #[test]
    fn virtual_links_are_enveloped_only_when_the_server_resolves() {
        let response = |data: serde_json::Value| {
            json!({
                "jsonrpc": "2.0",
                "id": 42,
                "result": [{
                    "range": {
                        "start": { "line": 0, "character": 1 },
                        "end": { "line": 0, "character": 4 }
                    },
                    "data": data
                }]
            })
        };

        let bare = transform_with_resolve_support(
            response(json!({"token": 1})),
            &RegionOffset::new(3, 2),
            false,
        )
        .unwrap();
        assert_eq!(
            bare[0].data,
            Some(json!({"token": 1})),
            "a non-resolving server's payload must pass through untouched"
        );
        assert_eq!(bare[0].range.start.line, 3, "ranges are still translated");

        let forged = transform_with_resolve_support(
            response(json!({ ENVELOPE_KEY: { "origin": "spoofed" } })),
            &RegionOffset::new(3, 2),
            false,
        )
        .unwrap();
        let envelope = extract_document_link_envelope(&forged[0]).expect("collision envelope");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(
            envelope.inner,
            Some(json!({ ENVELOPE_KEY: { "origin": "spoofed" } })),
            "the foreign payload must be nested, not honored as routing metadata"
        );
    }

    #[test]
    fn host_links_are_enveloped_only_when_the_server_resolves() {
        let key = ConnectionKey::shared("lua-ls");
        let mut resolvable = vec![unresolved_link(Some(json!({"token": 1})))];
        envelope_host_document_links(
            &mut resolvable,
            "lua-ls",
            "file:///test.lua",
            Some(2),
            5,
            &key,
            true,
        );
        let envelope = extract_document_link_envelope(&resolvable[0]).unwrap();
        assert!(envelope.is_host_layer());
        assert_eq!(envelope.connection_generation, Some(5));
        assert_eq!(envelope.connection_key, Some(key));

        let mut bare = vec![unresolved_link(Some(json!({"token": 2})))];
        envelope_host_document_links(
            &mut bare,
            "lua-ls",
            "file:///test.lua",
            Some(2),
            5,
            &ConnectionKey::shared("lua-ls"),
            false,
        );
        assert_eq!(bare[0].data, Some(json!({"token": 2})));
    }

    // ==========================================================================
    // Document link response transformation tests
    // ==========================================================================

    #[test]
    fn document_link_response_transforms_ranges_to_host_coordinates() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [
                {
                    "range": {
                        "start": { "line": 0, "character": 10 },
                        "end": { "line": 0, "character": 25 }
                    },
                    "target": "file:///some/module.lua"
                },
                {
                    "range": {
                        "start": { "line": 2, "character": 5 },
                        "end": { "line": 2, "character": 15 }
                    }
                }
            ]
        });
        let region_start_line = 5;

        let transformed =
            transform_for_resolving_server(response, &RegionOffset::new(region_start_line, 0));

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].range.start.line, 5);
        assert_eq!(links[0].range.end.line, 5);
        assert_eq!(links[0].range.start.character, 10);
        assert_eq!(
            links[0].target.as_ref().map(|u| u.as_str()),
            Some("file:///some/module.lua")
        );
        assert_eq!(links[1].range.start.line, 7);
        assert_eq!(links[1].range.end.line, 7);
    }

    #[rstest]
    #[case::null_result(json!({"jsonrpc": "2.0", "id": 42, "result": null}))]
    #[case::no_result_key(json!({"jsonrpc": "2.0", "id": 42, "error": {"code": -32600, "message": "Invalid Request"}}))]
    #[case::malformed_result(json!({"jsonrpc": "2.0", "id": 42, "result": "not_an_array"}))]
    fn document_link_response_returns_none_for_invalid_response(
        #[case] response: serde_json::Value,
    ) {
        let transformed = transform_for_resolving_server(response, &RegionOffset::new(5, 0));
        assert!(transformed.is_none());
    }

    #[test]
    fn document_link_response_with_empty_array_returns_empty_vec() {
        let response = json!({ "jsonrpc": "2.0", "id": 42, "result": [] });

        let transformed = transform_for_resolving_server(response, &RegionOffset::new(5, 0));
        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert!(links.is_empty());
    }

    #[test]
    fn document_link_response_preserves_target_and_tooltip() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 10 }
                },
                "target": "file:///target.lua",
                "tooltip": "Go to definition"
            }]
        });
        let region_start_line = 3;

        let transformed =
            transform_for_resolving_server(response, &RegionOffset::new(region_start_line, 0));

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(links[0].range.start.line, 3);
        assert_eq!(
            links[0].target.as_ref().map(|u| u.as_str()),
            Some("file:///target.lua")
        );
        assert_eq!(links[0].tooltip.as_deref(), Some("Go to definition"));
    }

    #[test]
    fn document_link_response_without_target_transforms_range() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [{
                "range": {
                    "start": { "line": 1, "character": 5 },
                    "end": { "line": 1, "character": 20 }
                }
            }]
        });
        let region_start_line = 10;

        let transformed =
            transform_for_resolving_server(response, &RegionOffset::new(region_start_line, 0));

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(links[0].range.start.line, 11);
        assert_eq!(links[0].range.end.line, 11);
        assert!(links[0].target.is_none());
    }

    #[test]
    fn document_link_response_transformation_saturates_on_overflow() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [{
                "range": {
                    "start": { "line": u32::MAX, "character": 0 },
                    "end": { "line": u32::MAX, "character": 5 }
                }
            }]
        });
        let region_start_line = 10;

        let transformed =
            transform_for_resolving_server(response, &RegionOffset::new(region_start_line, 0));

        assert!(transformed.is_some());
        let links = transformed.unwrap();
        assert_eq!(
            links[0].range.start.line,
            u32::MAX,
            "Overflow should saturate at u32::MAX, not panic"
        );
    }

    #[test]
    fn parse_document_link_resolve_response_materializes_target_and_tooltip() {
        let resolved = parse_document_link_resolve_response(json!({
            "jsonrpc": "2.0",
            "id": 9,
            "result": {
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 3 }
                },
                "target": "file:///resolved.lua",
                "tooltip": "resolved"
            }
        }))
        .expect("valid resolve response");

        assert_eq!(
            resolved.target.as_ref().map(|uri| uri.as_str()),
            Some("file:///resolved.lua")
        );
        assert_eq!(resolved.tooltip.as_deref(), Some("resolved"));
    }

    #[tokio::test]
    async fn dispatch_re_envelopes_when_origin_server_is_not_configured() {
        let pool = LanguageServerPool::new();
        let settings = crate::config::settings::WorkspaceSettings::default();
        let offset = RegionOffset::new(3, 2);
        let mut link = unresolved_link(Some(json!({"token": "link-1"})));
        envelope_link_data(
            &mut link,
            &DocumentLinkEnvelopeContext {
                server_name: "lua-ls",
                host_uri: "file:///test.md",
                region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                injection_language: "lua",
                incarnation: Some(1),
                connection_generation: None,
                connection_key: None,
                offset: &offset,
                text_stamp: Some("a430d84680aabd0b"),
                host_layer: false,
            },
        );

        let result = pool
            .dispatch_document_link_resolve(link, &settings, None, &|_| None)
            .await;
        let envelope = extract_document_link_envelope(&result).expect("envelope restored");
        assert_eq!(envelope.inner, Some(json!({"token": "link-1"})));
        assert!(result.target.is_none());
    }

    /// The resolve-side capability gate is the authoritative one: an envelope
    /// is minted for a resolving origin, so reaching a non-resolving handle
    /// means the origin changed under the link (dynamic unregister, respawn)
    /// or the payload was wrapped for squatting on the reserved key. Either
    /// way the link comes back unresolved; the withdrawn-capability way is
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
                let mut settings = crate::config::settings::WorkspaceSettings::default();
                settings.language_servers.insert(
                    "lua-ls".to_string(),
                    crate::config::settings::BridgeServerConfig {
                        cmd: Some(vec!["lua-language-server".to_string()]),
                        ..Default::default()
                    },
                );
                let mut links = vec![unresolved_link(Some(json!({"token": "link-1"})))];
                envelope_host_document_links(
                    &mut links,
                    "lua-ls",
                    "file:///test.md",
                    None,
                    pool.document_connection_generation(&key),
                    &key,
                    true,
                );

                let result = pool
                    .dispatch_document_link_resolve(links.remove(0), &settings, None, &|_| None)
                    .await;
                let envelope = extract_document_link_envelope(&result).expect("envelope restored");
                assert_eq!(envelope.inner, Some(json!({"token": "link-1"})));
                assert!(result.target.is_none(), "link stays unresolved");
            });
        });
        assert!(
            warnings.iter().any(|w| w.contains("documentLink/resolve")
                && w.contains("no longer advertises resolveProvider")),
            "the capability miss must be logged, not silently swallowed: {warnings:?}"
        );
    }

    /// The other way to reach the capability miss is steady state, not an
    /// anomaly: a NON-resolving origin's payload squatted on the reserved key,
    /// so it was wrapped only to nest it, and every client resolve of that
    /// link lands here. It must come back unresolved with the payload intact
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
                let mut settings = crate::config::settings::WorkspaceSettings::default();
                settings.language_servers.insert(
                    "lua-ls".to_string(),
                    crate::config::settings::BridgeServerConfig {
                        cmd: Some(vec!["lua-language-server".to_string()]),
                        ..Default::default()
                    },
                );
                let forged = json!({ ENVELOPE_KEY: { "origin": "forged" } });
                let mut links = vec![unresolved_link(Some(forged.clone()))];
                envelope_host_document_links(
                    &mut links,
                    "lua-ls",
                    "file:///test.md",
                    None,
                    pool.document_connection_generation(&key),
                    &key,
                    false,
                );

                let result = pool
                    .dispatch_document_link_resolve(links.remove(0), &settings, None, &|_| None)
                    .await;
                let envelope = extract_document_link_envelope(&result).expect("envelope restored");
                assert_eq!(envelope.origin, "lua-ls");
                assert_eq!(envelope.inner, Some(forged));
                assert!(result.target.is_none(), "link stays unresolved");
            });
        });
        assert!(
            !warnings
                .iter()
                .any(|w| w.contains("no longer advertises resolveProvider")),
            "a reserved-key wrap is not a lost capability: {warnings:?}"
        );
    }
}
