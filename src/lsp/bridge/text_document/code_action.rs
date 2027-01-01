//! Code action request handling for bridge connections (#568).
//!
//! Edit-carrying and lazy (resolve-deferred) actions are both bridged:
//! `codeAction/resolve` is routed back to the origin server via the
//! `CodeActionEnvelope` in `CodeAction.data` (PR 4), or eagerly resolved
//! downstream when the upstream client lacks `dataSupport`/`resolveSupport`.
//! Command-carrying actions are executable: the command name is rewritten to
//! encode the origin CONNECTION (`(server, root)`), so the bridged
//! `workspace/executeCommand` routes it back (PR 6, see
//! [`command_routing`](super::super::protocol)).
//!
//! Every bridged action title gets the `"{title} — {server}"` suffix so
//! users can see which downstream server each action comes from.

use std::io;
use std::sync::Arc;

use futures::StreamExt;
use log::warn;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::settings::{BridgeServerConfig, WorkspaceSettings};
use crate::config::{merge_bridge_server_configs, resolve_with_wildcard};
use crate::lsp::bridge::RequestText;
use crate::lsp::bridge::actor::RouterCleanupGuard;
use crate::lsp::bridge::envelope::{ENVELOPE_KEY, HostRevision, wrap_envelope};
use tower_lsp_server::ls_types::{
    CodeAction, CodeActionContext, CodeActionDisabled, CodeActionOrCommand, CodeActionParams,
    CodeActionResponse, DocumentChangeOperation, DocumentChanges, NumberOrString,
    PartialResultParams, Position, Range, TextDocumentIdentifier, Uri, WorkDoneProgressParams,
    WorkspaceEdit,
};
use url::Url;

use super::super::pool::{ConnectionHandle, ConnectionKey, LanguageServerPool, UpstreamId};
use super::super::protocol::{
    JsonRpcRequest, PreparedMap, RegionEditRefusal, RegionOffset, RequestId, VirtualDocumentUri,
    encode_command, host_position_within_region, response_has_jsonrpc_error,
    strip_bridge_local_versions, transform_workspace_edit_into_region,
    translate_host_range_to_virtual, translate_virtual_range_to_host, virtual_uri_to_lsp_uri,
    workspace_edit_has_effect,
};
use super::completion::EnvelopeOffset;
use super::host::{HostResolveContext, HostResolveReader};

/// Envelope stored in `CodeAction.data` for routing `codeAction/resolve`
/// (#568 PR 4), mirroring [`CodeLensEnvelope`](super::code_lens::CodeLensEnvelope).
///
/// Carries everything resolve-time routing and coordinate translation need:
/// the origin server, the host document + region the action came from, the
/// injection language (to reconstruct the virtual URI for edit re-keying), the
/// offset snapshot, the action's ORIGINAL (unsuffixed) title (servers may
/// match a resolve request by title/content, so it must be restored before
/// forwarding), and the downstream's own `data` preserved verbatim.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct CodeActionEnvelope {
    /// Server name identifying which downstream produced the action.
    pub(crate) origin: String,
    /// Host document URI the action belongs to (resolve params carry no
    /// textDocument, so the envelope must).
    pub(crate) host_uri: String,
    /// ULID of the injection region the action came from; the resolve handler's
    /// freshness gate looks it up in the node tracker (fail-soft when stale).
    pub(crate) region_id: String,
    /// Injection language of the region — needed together with `region_id` +
    /// `host_uri` to rebuild the virtual URI so a resolved edit's `changes`
    /// map can be re-keyed to the host document.
    pub(crate) injection_language: String,
    /// Region offset snapshot for coordinate translation at resolve time.
    pub(crate) offset: EnvelopeOffset,
    /// The action's original (unsuffixed) title, restored before forwarding a
    /// resolve so a server matching by title still matches.
    pub(crate) original_title: String,
    /// The downstream server's original `data` value (preserved verbatim).
    pub(crate) inner: Option<Value>,
    /// Text revision (mutation count since open) the action was computed
    /// against; a resolve refuses an action whose document has moved past
    /// it. Missing for legacy data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) content_version: Option<u64>,
    /// Host open incarnation that produced this action. Missing for legacy data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) incarnation: Option<u64>,
    /// Host-layer action (`bridge._self`): its edit/data are already in host
    /// coordinates, so resolve routes to the host server VERBATIM — no virtual
    /// URI, region, or offset translation. `region_id`/`injection_language`/
    /// `offset` are unused for these. Defaults to `false` (virt layer) so
    /// existing enveloped actions deserialize unchanged.
    #[serde(default)]
    pub(crate) host_layer: bool,
    /// For an action minted from a prepared document (`offset.prepared`),
    /// the generation of the text its server held as the action was listed
    /// (see `HeldText::generation`): a resolve maps its reply through the
    /// map the server holds then only while it holds that very text. The
    /// map itself is not carried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) held_generation: Option<u64>,
}

impl CodeActionEnvelope {
    /// Whether this is a genuine HOST-layer envelope: `host_layer` set AND no
    /// region identity. A host envelope is minted with an empty `region_id`
    /// ([`envelope_host_action`]), so requiring both here means a CONFORMING
    /// client that merely flips `host_layer = true` on a VIRT envelope (which
    /// keeps its `region_id`) still can't route it through the translation-free
    /// host path and skip the region freshness / coordinate validation. This is
    /// not a security boundary: the envelope round-trips through client-supplied
    /// `CodeAction.data` and is not integrity-protected, so a client could clear
    /// `region_id` too — the check guards against ACCIDENTAL bypass, not a
    /// malicious one (which the translation-free host path also fails soft on).
    pub(crate) fn is_host_layer(&self) -> bool {
        self.host_layer && self.region_id.is_empty()
    }
}

/// Everything needed to wrap an action's `data` in a routing envelope.
pub(crate) struct CodeActionEnvelopeContext<'a> {
    server_name: &'a str,
    host_uri: &'a str,
    region_id: &'a str,
    injection_language: &'a str,
    offset: &'a RegionOffset,
    incarnation: Option<u64>,
    content_version: Option<u64>,
    held_generation: Option<u64>,
}

/// Wrap `action.data` in a Kakehashi envelope for origin tracking, capturing
/// the CURRENT (unsuffixed) title as `original_title`. Call before suffixing.
///
/// Unlike the other resolve kinds, codeAction needs no reserved-key collision
/// rule (`bridge::envelope::should_envelope`): every action that leaves
/// without an envelope leaves with `data = None`, so a downstream payload can
/// never reach the client bare and be read back as routing metadata.
fn envelope_action_data(action: &mut CodeAction, ctx: &CodeActionEnvelopeContext) {
    let inner = action.data.take();
    let envelope = CodeActionEnvelope {
        origin: ctx.server_name.to_string(),
        host_uri: ctx.host_uri.to_string(),
        region_id: ctx.region_id.to_string(),
        injection_language: ctx.injection_language.to_string(),
        offset: EnvelopeOffset::from(ctx.offset),
        original_title: action.title.clone(),
        inner: None,
        content_version: ctx.content_version,
        incarnation: ctx.incarnation,
        host_layer: false,
        held_generation: ctx.held_generation,
    };
    action.data = Some(wrap_envelope(&envelope, inner));
}

/// Wrap a HOST-layer action's `data` in a routing envelope so a later
/// `codeAction/resolve` routes back to the host server. The host document is
/// forwarded verbatim, so no region/offset is captured (`host_layer = true`
/// tells the resolve path to skip all coordinate translation). Captures the
/// CURRENT (unsuffixed) title as `original_title`; call before suffixing.
fn envelope_host_action(
    action: &mut CodeAction,
    server_name: &str,
    host_uri: &str,
    revision: Option<HostRevision>,
) {
    let inner = action.data.take();
    let envelope = CodeActionEnvelope {
        origin: server_name.to_string(),
        host_uri: host_uri.to_string(),
        region_id: String::new(),
        injection_language: String::new(),
        // Unused on the host path (resolve forwards verbatim); a zero offset.
        offset: EnvelopeOffset {
            line: 0,
            column: 0,
            line_column_offsets: None,
            prepared: false,
        },
        original_title: action.title.clone(),
        inner: None,
        content_version: revision.map(|r| r.content_version),
        incarnation: revision.map(|r| r.incarnation),
        host_layer: true,
        held_generation: None,
    };
    action.data = Some(wrap_envelope(&envelope, inner));
}

/// Extract the envelope from an action's `data` without modifying the action.
pub(crate) fn extract_code_action_envelope(action: &CodeAction) -> Option<CodeActionEnvelope> {
    let data = action.data.as_ref()?;
    let wrapper = data.get(ENVELOPE_KEY)?;
    serde_json::from_value(wrapper.clone()).ok()
}

/// Extract the envelope and restore the downstream's original `data` value.
///
/// On success, `action.data` is set back to `inner` (the action's title is
/// left suffixed — the dispatch path restores `original_title` explicitly
/// before forwarding). Returns `None` if not an envelope (action unchanged).
fn strip_code_action_envelope(action: &mut CodeAction) -> Option<CodeActionEnvelope> {
    let mut envelope = extract_code_action_envelope(action)?;
    action.data = envelope.inner.take();
    Some(envelope)
}

/// Restore the envelope into an action's `data` field (fail-soft return path).
///
/// The action's CURRENT `data` becomes the new `inner` (mirrors
/// `re_envelope_lens`): `strip` moved the downstream's original data back into
/// `action.data`, and after a resolve the field may hold the server's updated
/// data — either way it is what a subsequent resolve must receive. The
/// `original_title` is taken from the envelope (the action's live title is the
/// suffixed one), so it survives repeated strip/re-envelope cycles.
fn re_envelope_action(action: &mut CodeAction, envelope: &CodeActionEnvelope) {
    let inner = action.data.take();
    action.data = Some(wrap_envelope(
        &CodeActionEnvelope {
            origin: envelope.origin.clone(),
            host_uri: envelope.host_uri.clone(),
            region_id: envelope.region_id.clone(),
            injection_language: envelope.injection_language.clone(),
            offset: envelope.offset.clone(),
            original_title: envelope.original_title.clone(),
            inner: None,
            content_version: envelope.content_version,
            incarnation: envelope.incarnation,
            host_layer: envelope.host_layer,
            held_generation: envelope.held_generation,
        },
        inner,
    ));
}

/// Shape a host server's `codeAction/resolve` RESPONSE for the client (host
/// layer — coordinates are already host-relative, so no translation). `resolved`
/// is the downstream's resolved action; `action`/`envelope` are the original
/// unresolved action + its envelope (for fail-soft and lazy re-envelope);
/// `suffixed_title` is the "` — {server}`"-suffixed title to re-apply.
///
/// Policy (mirrors the virt path): a disabled resolve is surfaced disabled; a
/// materialized command is name-encoded for `executeCommand` routing; a result
/// with no command and an empty edit is a no-op and is disabled
/// (`REASON_RESOLVE`); a still-lazy result remains an internal unresolved
/// fallback. Without `disabledSupport` every disable path returns that fallback
/// too. The public resolve handler reports RequestFailed for unusable fallbacks.
fn finalize_host_resolved_action(
    mut resolved: CodeAction,
    mut action: CodeAction,
    mut envelope: CodeActionEnvelope,
    suffixed_title: String,
    upstream_caps: UpstreamCodeActionCaps,
    connection_key: &ConnectionKey,
) -> CodeAction {
    // Borrowed, not cloned: this `&str` view of the origin is last used
    // (title resuffixing) before the lazy path's `envelope.original_title`
    // mutation, so NLL ends the borrow in time and no allocation is needed.
    let server_name = &envelope.origin;

    // Disabled resolve → surface disabled (strip payload) with disabledSupport,
    // else fail soft to the unresolved action.
    if resolved.disabled.is_some() {
        if !upstream_caps.disabled_support {
            re_envelope_action(&mut action, &envelope);
            return action;
        }
        resolved.title = resuffix_resolved_title(
            std::mem::take(&mut resolved.title),
            suffixed_title,
            server_name,
        );
        resolved.edit = None;
        resolved.command = None;
        resolved.data = None;
        resolved.is_preferred = None;
        return resolved;
    }

    // A materialized command must route back to the host server via
    // executeCommand; drop it if the routing name can't be encoded. Remember
    // whether a command was actually DROPPED (present but unencodable) — that is
    // distinct from a resolve that never carried a command. Encode under the
    // mutable borrow, then clear afterwards so the borrow is out of scope.
    if let Some(command) = resolved.command.as_mut() {
        command.command = encode_command(connection_key, &command.command);
    }

    // A resolved action with no command and a `Some`-but-empty edit is a no-op
    // — disable it rather than hand the client an enabled action that applies
    // nothing (mirrors the virt path's empty-edit policy). A response without
    // either payload remains an internal unresolved fallback below. The public
    // resolve handler reports RequestFailed for an unusable fallback, including
    // an empty edit when the client does not support disabled actions.
    let no_op_reason = if resolved.command.is_none()
        && resolved.edit.as_ref().is_some_and(workspace_edit_is_empty)
    {
        Some(REASON_RESOLVE)
    } else {
        None
    };
    if let Some(reason) = no_op_reason {
        if !upstream_caps.disabled_support {
            re_envelope_action(&mut action, &envelope);
            return action;
        }
        resolved.title = resuffix_resolved_title(
            std::mem::take(&mut resolved.title),
            suffixed_title,
            server_name,
        );
        resolved.edit = None;
        resolved.data = None;
        resolved.is_preferred = None;
        resolved.disabled = Some(CodeActionDisabled {
            reason: reason.to_string(),
        });
        return resolved;
    }

    if !upstream_caps.is_preferred_support {
        resolved.is_preferred = None;
    }

    // The resolved edit is already in host coordinates — kept verbatim (no
    // cross-region / translation concern the virt path guards against),
    // except versions, which are bridge-local and must not reach the editor.
    if let Some(edit) = &mut resolved.edit {
        strip_bridge_local_versions(edit);
    }
    let server_title = std::mem::take(&mut resolved.title);
    resolved.title = resuffix_resolved_title(server_title.clone(), suffixed_title, server_name);

    // Materialized (edit or command) → strip the envelope. Keep an internal
    // lazy fallback self-consistent; the public handler rejects that fallback.
    if resolved.edit.is_some() || resolved.command.is_some() {
        resolved.data = None;
    } else {
        if !server_title.is_empty() {
            envelope.original_title = server_title;
        }
        if resolved.data.is_none() {
            resolved.data = action.data.take();
        }
        re_envelope_action(&mut resolved, &envelope);
    }
    resolved
}

/// Whether a `WorkspaceEdit` carries no actual change. Checks the INNER edit
/// vectors, not just the outer containers: a `changes` map whose every value
/// is an empty `TextEdit[]`, or `documentChanges` whose every entry has empty
/// `edits`, is still a no-op. A file operation counts as a real change.
fn workspace_edit_is_empty(edit: &WorkspaceEdit) -> bool {
    !workspace_edit_has_effect(edit)
}

/// Translate an action's edit host-ward with resolve-grade validation, in
/// place. Returns `Err(reason)` (leaving the edit partially mutated — the caller
/// must discard the action and disable it with `reason`) when the edit can't be
/// faithfully represented in the host document. The reason distinguishes three
/// permanent failures the client shows to the user:
/// - [`REASON_CROSS_REGION`] — the edit touches another injection region (the
///   shared transform would silently filter those and partially apply the rest),
///   contains a virtual-URI file op (transform returns false), or a translated
///   range escapes the region end (`region_end`) — a stale/malformed downstream
///   edit whose virtual range runs past the region would otherwise land in
///   unrelated host text after the fence.
/// - [`REASON_RESOLVE`] — the edit ended up empty: the server produced nothing
///   applicable, which reads as "could not be resolved to an applicable edit",
///   not "cannot be represented in the host document".
/// - [`REASON_PREFIXED_REGION`] — the translated edit would corrupt the host
///   structure around the region: it spans/inserts lines in a line-prefixed
///   (e.g. blockquote) region and could not be given the prefixes its lines
///   need, or it merges content into the closing fence.
///
/// Used by BOTH the initial-response policy and the codeAction/resolve path so
/// these are rejected uniformly, never partially applied.
fn translate_edit_host_ward_strict(
    edit: &mut WorkspaceEdit,
    request_virtual_uri: &str,
    host_uri: &Uri,
    offset: &RegionOffset,
    region_end: Position,
) -> Result<(), &'static str> {
    if workspace_edit_touches_foreign_region(edit, request_virtual_uri) {
        return Err(REASON_CROSS_REGION);
    }
    transform_workspace_edit_into_region(edit, request_virtual_uri, host_uri, offset, region_end)
        .map_err(|refusal| match refusal {
        RegionEditRefusal::VirtualFileOperation | RegionEditRefusal::OutsideRegion => {
            REASON_CROSS_REGION
        }
        RegionEditRefusal::BreaksLinePrefixes => REASON_PREFIXED_REGION,
        RegionEditRefusal::DirectHostEditInRegion | RegionEditRefusal::Unmappable => {
            REASON_PREPARED
        }
    })?;
    // Reached directly by the client-driven resolve path (which bypasses
    // bridge_code_action's own strip): versions on OTHER real files are
    // bridge-local too and must not reach the editor.
    strip_bridge_local_versions(edit);
    if workspace_edit_is_empty(edit) {
        return Err(REASON_RESOLVE);
    }
    Ok(())
}

/// Whether a `WorkspaceEdit` touches a virtual document OTHER than
/// `request_virtual_uri` (a cross-region edit). The shared host transform
/// silently filters such text edits; the resolve path uses this to fail soft
/// instead, since a partially-applied resolved edit is worse than none.
///
/// A foreign key that carries ZERO edits is a no-op — the transform strips it
/// cleanly and it applies nothing — so it does NOT count as touching a foreign
/// region (consistent with `workspace_edit_is_empty`'s inner-vector check).
/// Only foreign entries with real edits would be silently dropped, and those
/// are what must reject the whole action.
fn workspace_edit_touches_foreign_region(edit: &WorkspaceEdit, request_virtual_uri: &str) -> bool {
    let is_foreign =
        |uri: &str| VirtualDocumentUri::is_virtual_uri(uri) && uri != request_virtual_uri;
    if let Some(changes) = &edit.changes
        && changes
            .iter()
            .any(|(k, edits)| is_foreign(k.as_str()) && !edits.is_empty())
    {
        return true;
    }
    match &edit.document_changes {
        None => false,
        Some(DocumentChanges::Edits(edits)) => edits
            .iter()
            .any(|e| is_foreign(e.text_document.uri.as_str()) && !e.edits.is_empty()),
        Some(DocumentChanges::Operations(ops)) => ops.iter().any(|op| match op {
            DocumentChangeOperation::Edit(e) => {
                is_foreign(e.text_document.uri.as_str()) && !e.edits.is_empty()
            }
            // File ops on virtual URIs are rejected by the transform itself
            // (it returns false), so they need no foreign check here.
            DocumentChangeOperation::Op(_) => false,
        }),
    }
}

impl LanguageServerPool {
    /// Send a code action request and wait for the response.
    ///
    /// The request's range and `context.diagnostics` ranges are translated
    /// host→virtual (diagnostic `data`/`source`/`code` stay byte-identical so
    /// the downstream can match them against what it published); the
    /// response's edits and action diagnostics are translated back.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_code_action_request(
        &self,
        server_name: &str,
        server_config: &BridgeServerConfig,
        host_uri: &Url,
        host_range: Range,
        context: CodeActionContext,
        injection_language: &str,
        region_id: &str,
        region_end: Position,
        offset: RegionOffset,
        virtual_content: &RequestText,
        revision: HostRevision,
        upstream_request_id: Option<UpstreamId>,
        client_progress_token: Option<NumberOrString>,
        upstream_caps: UpstreamCodeActionCaps,
    ) -> io::Result<Option<CodeActionResponse>> {
        let handle = self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                host_uri,
                injection_language,
                region_id,
            )
            .await?;
        if !handle.has_capability("textDocument/codeAction") {
            return Ok(None);
        }

        // Phase 1: send the request and parse the raw actions (still in virtual
        // coordinates, no policy applied) — the bridge policy is deferred to
        // phase 3 so phase 2 can eager-resolve lazy actions asynchronously.
        let raw = self
            .execute_bridge_request_with_handle(
                Arc::clone(&handle),
                host_uri,
                injection_language,
                region_id,
                &offset,
                virtual_content,
                upstream_request_id.clone(),
                |virtual_uri, request_id| {
                    build_code_action_request(
                        virtual_uri,
                        host_range,
                        context,
                        &offset,
                        region_end,
                        request_id,
                        client_progress_token,
                    )
                },
                |response, _ctx| parse_code_action_response_raw(response),
            )
            .await?;
        let Some(mut actions) = raw else {
            return Ok(None);
        };

        // An action minted from a prepared document resolves later through
        // the map its server then holds, only while it holds the very text
        // the action was listed on: the generation of the text it holds now
        // (as the reply was read), when that is still the request's.
        // Already another (a newer text sent meanwhile), the lazy actions
        // cannot be enveloped, and are resolved here or dropped as for an
        // editor that cannot resolve them.
        let listing = offset.prepared().map(|prepared| {
            let uri = crate::lsp::lsp_impl::url_to_uri(host_uri).ok().map(|host| {
                VirtualDocumentUri::new(&host, injection_language, region_id).to_uri_string()
            });
            self.listing_on_prepared(uri.as_deref(), handle.key(), prepared, upstream_caps)
        });
        let (held_generation, upstream_caps, listed_on_held) = match listing {
            Some(listing) => listing,
            None => (None, upstream_caps, true),
        };

        // Phase 2: eager-resolve fallback. A client without resolve+data
        // support can never complete a lazy action and may strip our routing
        // envelope, so resolve those actions downstream now (bounded: only the
        // lazy ones). Failures fall through to the phase-3 REASON_RESOLVE path.
        if resolves_within_request(upstream_caps, listed_on_held) {
            let region = ResolveRegion {
                host_uri,
                injection_language,
                region_id,
                offset: &offset,
                text: virtual_content,
                incarnation: Some(revision.incarnation),
                held_generation,
            };
            self.eager_resolve_lazy_actions(&handle, &region, &mut actions, upstream_request_id)
                .await;
        }

        // Phase 3: apply the bridge policy (coordinate translation, title
        // suffix, disable/drop, and — for envelope-capable clients — the
        // resolve routing envelope).
        // NOTE: a `url_to_uri` failure here is already unreachable — the shared
        // `execute_bridge_request_observed` converts the same `host_uri` first
        // (pool/execute.rs) and hard-fails there — so a local fail-soft would be
        // dead code. Making the host-URI conversion fail-soft end-to-end is a
        // shared-helper change tracked in #615.
        let host_uri_lsp = crate::lsp::lsp_impl::url_to_uri(host_uri)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let virtual_uri_string =
            VirtualDocumentUri::new(&host_uri_lsp, injection_language, region_id).to_uri_string();
        // The lifetime and revision the handler read together, not a fresh
        // read here: a close and reopen between the two would pair one
        // lifetime's revision with the other's incarnation, and a later
        // same-shape edit could then satisfy both stamps at once.
        let virt = VirtLayerContext {
            request_virtual_uri: &virtual_uri_string,
            host_uri: &host_uri_lsp,
            offset: &offset,
            // Reuse the value computed for phase 1 (line ~272): deterministic in
            // `(virtual_content, offset)`, which are unchanged here.
            region_end,
            region_id,
            injection_language,
            host_uri_string: host_uri.as_str(),
            server_name,
            incarnation: Some(revision.incarnation),
            content_version: Some(revision.content_version),
            held_generation,
        };
        Ok(Some(bridge_code_actions(
            actions,
            handle.key(),
            host_uri.as_str(),
            upstream_caps,
            handle.has_capability("codeAction/resolve"),
            Some(&virt),
            None,
        )))
    }

    /// Eager-resolve the lazy (data-only) actions in place: for a client that
    /// cannot resolve them itself, materialize their `edit`/`command` via a
    /// `codeAction/resolve` round-trip on the SAME connection while it is still
    /// live. Actions that fail to resolve stay lazy and are disabled/dropped by
    /// the phase-3 policy. Only lazy actions are touched (bounded fan-out).
    async fn eager_resolve_lazy_actions(
        &self,
        handle: &Arc<ConnectionHandle>,
        region: &ResolveRegion<'_>,
        actions: &mut [CodeActionOrCommand],
        upstream_id: Option<UpstreamId>,
    ) {
        if !handle.has_capability("codeAction/resolve") {
            return;
        }
        // Collect the lazy actions' indices + clones, resolve them CONCURRENTLY
        // on the shared connection (its ResponseRouter multiplexes by
        // request_id), then splice results back by index. Sequential awaits
        // would block the codeAction response for the SUM of resolve times when
        // a server returns several lazy actions (organize-imports / batch
        // quickfix). Concurrency is CAPPED (`buffer_unordered`) so a server that
        // returns a very large lazy-action list can't burst an unbounded number
        // of in-flight resolves onto one connection. Lazy = no edit/command, not
        // server-disabled; `data` is NOT required (already gated on the server
        // advertising resolve, so a title-only action here is a resolvable lazy
        // action per LSP 3.18).
        let pending: Vec<(usize, CodeAction)> = actions
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| match item {
                CodeActionOrCommand::CodeAction(action)
                    if action.edit.is_none()
                        && action.command.is_none()
                        && action.disabled.is_none() =>
                {
                    Some((idx, action.clone()))
                }
                _ => None,
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        /// Max concurrent eager `codeAction/resolve`s on one connection.
        const MAX_CONCURRENT_EAGER_RESOLVES: usize = 8;
        let resolved: Vec<(usize, Option<CodeAction>)> =
            futures::stream::iter(pending.into_iter().map(|(idx, action)| {
                let upstream_id = upstream_id.clone();
                async move {
                    (
                        idx,
                        self.send_virtual_code_action_resolve(handle, region, action, upstream_id)
                            .await,
                    )
                }
            }))
            .buffer_unordered(MAX_CONCURRENT_EAGER_RESOLVES)
            .collect()
            .await;
        let mut failed = 0usize;
        let total = resolved.len();
        for (idx, outcome) in resolved {
            match outcome {
                Some(materialized) => {
                    if let CodeActionOrCommand::CodeAction(slot) = &mut actions[idx] {
                        *slot = materialized;
                    }
                }
                None => failed += 1,
            }
        }
        // ONE aggregated warn per request, however many lazy actions the
        // server returned (per-result warns would be unbounded).
        if failed > 0 {
            warn!(
                target: "kakehashi::bridge",
                "codeAction: {failed} of {total} eager resolves failed on {:?} \
                 (transport error or malformed result; see debug logs); those \
                 actions stay lazy",
                handle.key()
            );
        }
    }

    /// Route a `codeAction/resolve` request to the origin downstream server,
    /// identified by the envelope in `action.data` (#568 PR 4). An action
    /// without an envelope (host-layer or foreign) passes through unchanged.
    /// Fails soft at every step: any failure returns the action unresolved
    /// with its envelope restored (mirrors `dispatch_code_lens_resolve`).
    ///
    /// `read_region` and `read_host` give the text the action's layer is
    /// resolved against. They are asked once the connection is ready, and give
    /// nothing when the document must not be opened on the origin any more.
    pub(crate) async fn dispatch_code_action_resolve(
        &self,
        mut action: CodeAction,
        settings: &WorkspaceSettings,
        upstream_caps: UpstreamCodeActionCaps,
        upstream_id: Option<UpstreamId>,
        read_region: ResolveRegionReader<'_>,
        read_host: HostResolveReader<'_>,
    ) -> CodeAction {
        let Some(envelope) = strip_code_action_envelope(&mut action) else {
            return action;
        };

        // resolve is USER-initiated (they selected the action): fail soft,
        // but never silently — a server removed/renamed since the action was
        // minted lands here.
        if !crate::config::is_server_spawnable(&settings.language_servers, &envelope.origin) {
            warn!(
                target: "kakehashi::bridge",
                "codeAction/resolve: origin {:?} is not spawnable (removed or \
                 misconfigured since the action was produced); returning unresolved",
                envelope.origin
            );
            re_envelope_action(&mut action, &envelope);
            return action;
        }
        let Some(config) = resolve_with_wildcard(
            &settings.language_servers,
            &envelope.origin,
            merge_bridge_server_configs,
        ) else {
            warn!(
                target: "kakehashi::bridge",
                "codeAction/resolve: origin {:?} has no resolvable config; returning unresolved",
                envelope.origin
            );
            re_envelope_action(&mut action, &envelope);
            return action;
        };

        // Host-layer actions are already in host coordinates — route their
        // resolve to the host server VERBATIM (no translation, #627). A genuine
        // host envelope has no region identity; requiring that blocks a client
        // flipping `host_layer` on a virt envelope to skip translation.
        if envelope.is_host_layer() {
            return self
                .send_host_code_action_resolve(
                    &config,
                    action,
                    envelope,
                    upstream_caps,
                    upstream_id,
                    read_host,
                )
                .await;
        }

        self.send_code_action_resolve_request(
            &config,
            action,
            envelope,
            upstream_caps,
            upstream_id,
            read_region,
        )
        .await
    }

    /// Route a HOST-layer `codeAction/resolve` back to its host server VERBATIM:
    /// the action is already in host coordinates, so nothing is translated. Same
    /// policy as [`Self::send_code_action_resolve_request`] (restore title →
    /// forward → disable / command-route / isPreferred / suffix / strip-or-
    /// re-envelope) MINUS coordinate translation and the host-ward edit
    /// validation (a host edit needs neither). Fails soft (returns the action
    /// unresolved, envelope restored) at every step.
    async fn send_host_code_action_resolve(
        &self,
        server_config: &BridgeServerConfig,
        mut action: CodeAction,
        envelope: CodeActionEnvelope,
        upstream_caps: UpstreamCodeActionCaps,
        upstream_id: Option<UpstreamId>,
        read_host: HostResolveReader<'_>,
    ) -> CodeAction {
        let server_name = &envelope.origin;
        // `host_uri` comes from client-supplied `data` (the resolve params echo
        // the action's envelope), so a malformed value must fail soft, NOT fall
        // through to `get_or_create_connection(.., None)` — a `None` document
        // hint routes to a rootless client-fallback / shared key that could run
        // the resolve against the wrong workspace. The bridge only ever mints a
        // valid `Url::as_str()` here, so a parse failure means a corrupt/foreign
        // envelope.
        let Ok(host_url) = Url::parse(&envelope.host_uri) else {
            warn!(
                target: "kakehashi::bridge",
                "codeAction/resolve (host): envelope host_uri {:?} is not a valid URL; ignoring",
                envelope.host_uri
            );
            re_envelope_action(&mut action, &envelope);
            return action;
        };
        if envelope
            .incarnation
            .is_some_and(|expected| self.current_host_incarnation(&host_url) != Some(expected))
        {
            re_envelope_action(&mut action, &envelope);
            return action;
        }
        let handle = match self
            .get_or_create_connection(server_name, server_config, Some(&host_url))
            .await
        {
            Ok(h) => h,
            Err(e) => {
                warn!(
                    target: "kakehashi::bridge",
                    "codeAction/resolve (host): failed to connect to {server_name}: {e}"
                );
                re_envelope_action(&mut action, &envelope);
                return action;
            }
        };
        if !handle.has_capability("codeAction/resolve") {
            // Anomalous: the envelope was only minted because the origin
            // advertised resolve, so reaching here means a respawn changed
            // capabilities under the action. (Unlike the other resolve kinds,
            // `has_capability` reads no `textDocument/codeAction`
            // registration-options `resolveProvider`, so a standard dynamic
            // unregister cannot flip it.)
            warn!(
                target: "kakehashi::bridge",
                "codeAction/resolve (host): {:?} no longer advertises resolveProvider; \
                 returning unresolved",
                envelope.origin
            );
            re_envelope_action(&mut action, &envelope);
            return action;
        }

        // Forward with the ORIGINAL (unsuffixed) title restored; keep the
        // suffixed title to re-apply. Host coordinates: no range translation.
        let mut outgoing = action.clone();
        let suffixed_title =
            std::mem::replace(&mut outgoing.title, envelope.original_title.clone());

        let Some(resolved) = self
            .send_host_code_action_resolve_on_handle(
                &handle,
                outgoing,
                upstream_id,
                HostResolveContext {
                    uri: &host_url,
                    incarnation: envelope.incarnation,
                    content_version: envelope.content_version,
                    // A code action is not bound to the process that made it:
                    // a replacement may answer, or reject the action's `data`.
                    connection_generation: None,
                    read: read_host,
                },
            )
            .await
        else {
            // Client-driven (one per user selection, so bounded): the resolve
            // failed in transport or returned a malformed result (debug logs
            // carry the detail); the action goes back unresolved.
            warn!(
                target: "kakehashi::bridge",
                "codeAction/resolve: no usable response from {server_name:?}; returning unresolved"
            );
            re_envelope_action(&mut action, &envelope);
            return action;
        };

        finalize_host_resolved_action(
            resolved,
            action,
            envelope,
            suffixed_title,
            upstream_caps,
            handle.key(),
        )
    }

    /// Reconnect to the origin `(server, root)`, restore the original title,
    /// translate coordinates back to virtual, forward `codeAction/resolve`,
    /// then translate the resolved edit/diagnostics host-ward, re-suffix, and
    /// re-envelope. Every failure path returns the action unresolved.
    async fn send_code_action_resolve_request(
        &self,
        server_config: &BridgeServerConfig,
        mut action: CodeAction,
        envelope: CodeActionEnvelope,
        upstream_caps: UpstreamCodeActionCaps,
        upstream_id: Option<UpstreamId>,
        read_region: ResolveRegionReader<'_>,
    ) -> CodeAction {
        let server_name = &envelope.origin;
        // Client-supplied `host_uri` (see the host path): a malformed value must
        // fail soft, not connect with a `None` document hint that routes to a
        // rootless client-fallback / shared key. The bridge only mints valid
        // URLs here, so a parse failure means a corrupt/foreign envelope.
        let Ok(host_url) = Url::parse(&envelope.host_uri) else {
            warn!(
                target: "kakehashi::bridge",
                "codeAction/resolve: envelope host_uri {:?} is not a valid URL; ignoring",
                envelope.host_uri
            );
            re_envelope_action(&mut action, &envelope);
            return action;
        };
        if envelope
            .incarnation
            .is_some_and(|expected| self.current_host_incarnation(&host_url) != Some(expected))
        {
            re_envelope_action(&mut action, &envelope);
            return action;
        }
        let handle = match self
            .get_or_create_virtual_connection(
                server_name,
                server_config,
                &host_url,
                &envelope.injection_language,
                &envelope.region_id,
            )
            .await
        {
            Ok(h) => h,
            Err(e) => {
                warn!(
                    target: "kakehashi::bridge",
                    "codeAction/resolve: failed to connect to {server_name}: {e}"
                );
                re_envelope_action(&mut action, &envelope);
                return action;
            }
        };
        if !handle.has_capability("codeAction/resolve") {
            // Anomalous: the envelope was only minted because the origin
            // advertised resolve, so reaching here means a respawn changed
            // capabilities under the action. (Unlike the other resolve kinds,
            // `has_capability` reads no `textDocument/codeAction`
            // registration-options `resolveProvider`, so a standard dynamic
            // unregister cannot flip it.)
            warn!(
                target: "kakehashi::bridge",
                "codeAction/resolve: {:?} no longer advertises resolveProvider; returning unresolved",
                envelope.origin
            );
            re_envelope_action(&mut action, &envelope);
            return action;
        }

        let Some((text, offset, region_end)) = read_region() else {
            re_envelope_action(&mut action, &envelope);
            return action;
        };
        let host_uri_lsp = crate::lsp::lsp_impl::url_to_uri(&host_url).ok();
        // Only with the prepare layer, where a server may hold a prepared
        // text.
        let virtual_uri = host_uri_lsp
            .as_ref()
            .filter(|_| self.prepares())
            .map(|host| {
                VirtualDocumentUri::new(host, &envelope.injection_language, &envelope.region_id)
                    .to_uri_string()
            });
        // An action minted from a prepared document: through the map its
        // server holds now, only while that is the very text the action was
        // listed on (the generation it was minted under), and the map the
        // action's coordinates are in.
        let held_map = if envelope.offset.prepared {
            let held = virtual_uri
                .as_deref()
                .and_then(|uri| self.prepared_action_held_map(uri, handle.key(), &envelope));
            let Some(map) = held else {
                log::debug!(
                    target: "kakehashi::bridge",
                    "codeAction/resolve: its server no longer holds the prepared text the action was listed on; returning unresolved"
                );
                re_envelope_action(&mut action, &envelope);
                return action;
            };
            Some(map)
        } else {
            None
        };
        // The live offset, which the caller found describing the envelope's;
        // a prepared action's through the held map.
        let offset = match &held_map {
            Some(map) => offset.with_prepared(Arc::clone(map)),
            None => offset,
        };

        // Forward with the ORIGINAL (unsuffixed) title restored and any
        // client-supplied ranges translated back to virtual coordinates. Keep
        // the suffixed title to re-apply to the resolved response.
        let mut outgoing = action.clone();
        let suffixed_title =
            std::mem::replace(&mut outgoing.title, envelope.original_title.clone());
        translate_action_ranges_host_to_virtual(&mut outgoing, &offset);

        let region = ResolveRegion {
            host_uri: &host_url,
            injection_language: &envelope.injection_language,
            region_id: &envelope.region_id,
            offset: &offset,
            text: &text,
            incarnation: envelope.incarnation,
            // The text the action was listed on, still at the reply: the
            // one its map was read for, not one a reopen sent after the
            // read (the text as is, recorded through the same map).
            held_generation: held_map.as_ref().and(envelope.held_generation),
        };
        let Some(resolved) = self
            .send_virtual_code_action_resolve(&handle, &region, outgoing, upstream_id)
            .await
        else {
            // Per-selection warn (bounded: one per user-selected action) — the
            // helper's transport failures log at debug and defer to callers.
            warn!(
                target: "kakehashi::bridge",
                "codeAction/resolve: no usable response from {server_name:?}; returning unresolved"
            );
            re_envelope_action(&mut action, &envelope);
            return action;
        };
        // The final check, as a rename's or a formatting answer's: the map's
        // region still the host's text (settled, not held, recorded with
        // those very coordinates, the map unrevoked). The host unedited
        // since the action was listed is the caller's to check, with the
        // envelope's revision.
        if let Some(map) = &held_map
            && !self.host_text_still_current(
                &host_url,
                &envelope.injection_language,
                &envelope.region_id,
                map,
            )
        {
            log::debug!(
                target: "kakehashi::bridge",
                "codeAction/resolve: the prepared text the action was listed on is no longer the host's; returning unresolved"
            );
            re_envelope_action(&mut action, &envelope);
            return action;
        }

        finalize_virt_resolved_action(
            resolved,
            action,
            envelope,
            &offset,
            region_end,
            host_uri_lsp.as_ref(),
            suffixed_title,
            upstream_caps,
            handle.key(),
        )
    }
}

/// Post-response policy of the virt `codeAction/resolve` path, split from the
/// transport so it is unit-testable: translate the resolved payload host-ward,
/// route/drop the command, and decide materialized vs still-lazy vs disabled.
/// Mirrors [`finalize_host_resolved_action`] for the virt layer.
#[allow(clippy::too_many_arguments)]
fn finalize_virt_resolved_action(
    mut resolved: CodeAction,
    mut action: CodeAction,
    mut envelope: CodeActionEnvelope,
    offset: &RegionOffset,
    region_end: Position,
    host_uri_lsp: Option<&Uri>,
    suffixed_title: String,
    upstream_caps: UpstreamCodeActionCaps,
    connection_key: &ConnectionKey,
) -> CodeAction {
    let server_name = &envelope.origin;
    // Translate the resolved action's own diagnostics host-ward first, so
    // every surfaced action — including a disabled one returned below —
    // carries host coordinates (mirrors the initial-path order).
    if let Some(diagnostics) = &mut resolved.diagnostics {
        for diagnostic in diagnostics {
            translate_virtual_range_to_host(&mut diagnostic.range, offset);
        }
    }

    // A resolve that marks the action `disabled` makes it non-executable —
    // handle it BEFORE the command/edit policy (mirrors the initial path,
    // so a disabled+command resolve is surfaced disabled, not failed soft).
    // Without upstream `disabledSupport` the client can't render it, so
    // fail soft (return the original, already-sanitized action unresolved);
    // with it, strip the payload (a disabled action must never carry an
    // executable edit/command) and surface it disabled with reason + suffix.
    if resolved.disabled.is_some() {
        if !upstream_caps.disabled_support {
            re_envelope_action(&mut action, &envelope);
            return action;
        }
        resolved.title = resuffix_resolved_title(
            std::mem::take(&mut resolved.title),
            suffixed_title,
            server_name,
        );
        resolved.edit = None;
        resolved.command = None;
        resolved.data = None;
        resolved.is_preferred = None;
        return resolved;
    }

    // A resolve that materializes a `command` (or edit+command) is now
    // executable: rewrite the command name to encode the connection it must run
    // on so the bridged executeCommand routes back to it (mirrors the initial
    // codeAction path). An edit+command action keeps both — the edit is
    // translated below, then the client executes the command.
    if let Some(command) = resolved.command.as_mut() {
        command.command = encode_command(connection_key, &command.command);
    }

    // isPreferred is its own client capability (LSP 3.15); the downstream
    // baseline advertises it unconditionally, so strip it for clients that
    // did not opt in.
    if !upstream_caps.is_preferred_support {
        resolved.is_preferred = None;
    }

    // Translate the resolved edit host-ward. When it can't be faithfully
    // represented in the host document — a virtual-URI file op (transform
    // returns false); ANY cross-region edit (the shared transform would
    // silently filter it, partially applying the rest); or an edit that
    // ends up empty — disable the action (or, without disabledSupport, fail
    // soft to the unresolved action). Any of these is worse than a disabled
    // action: the user would apply it and get a partial or no-op change.
    // This is a PERMANENT failure, so `resolve_untranslatable_edit` disables
    // rather than transient-fail-softing.
    let disable_reason = match (resolved.edit.as_mut(), host_uri_lsp) {
        (Some(edit), Some(host_uri_lsp)) => {
            let virtual_uri = VirtualDocumentUri::new(
                host_uri_lsp,
                &envelope.injection_language,
                &envelope.region_id,
            )
            .to_uri_string();
            translate_edit_host_ward_strict(edit, &virtual_uri, host_uri_lsp, offset, region_end)
                .err()
        }
        // The server resolved an edit, but the host URI couldn't be rebuilt
        // to translate it (a `url`/`Uri` parser divergence). Shipping the
        // untranslated virtual-coordinate edit would be unappliable — same
        // permanent failure as the cross-region case.
        (Some(_), None) => Some(REASON_CROSS_REGION),
        (None, _) => None,
    };
    if let Some(reason) = disable_reason {
        return resolve_untranslatable_edit(
            resolved,
            action,
            &envelope,
            suffixed_title,
            server_name,
            upstream_caps,
            reason,
        );
    }

    // Re-apply the "{title} — {server}" suffix. The server normally echoes
    // the restored original title back, but if it changed the title during
    // resolve (allowed by LSP) that change is kept and re-suffixed. Capture
    // the raw (unsuffixed) server title first — the still-lazy path below
    // needs it to keep the envelope's title in sync.
    let server_title = std::mem::take(&mut resolved.title);
    resolved.title = resuffix_resolved_title(server_title.clone(), suffixed_title, server_name);

    // Once resolve has materialized an edit OR a command, the action is
    // complete (the edit is host-translated; the command name is routed).
    // Re-enveloping it would let a second resolve forward that host-
    // coordinate edit back downstream (no inverse transform) — so strip the
    // data instead, mirroring the initial-response policy. A still-lazy
    // result retains an internal envelope; the public handler rejects it.
    if resolved.edit.is_some() || resolved.command.is_some() {
        resolved.data = None;
    } else {
        // Keep the internal fallback's title and envelope consistent even
        // though the public resolve handler rejects this unusable result.
        if !server_title.is_empty() {
            envelope.original_title = server_title;
        }
        if resolved.data.is_none() {
            resolved.data = action.data.take();
        }
        re_envelope_action(&mut resolved, &envelope);
    }
    resolved
}

/// Gives the text, the offset and the host end of the region a virtual action
/// is resolved against (see
/// [`LanguageServerPool::dispatch_code_action_resolve`]). The offset is the
/// live parse's. It equals the one in the action's envelope but, unlike that,
/// knows what the region's line prefixes say, so an edit that adds lines can
/// be given them.
pub(crate) type ResolveRegionReader<'a> =
    &'a (dyn Fn() -> Option<(RequestText, RegionOffset, Position)> + Send + Sync);

/// The injection region a virtual `codeAction/resolve` is sent for.
struct ResolveRegion<'a> {
    host_uri: &'a Url,
    injection_language: &'a str,
    region_id: &'a str,
    offset: &'a RegionOffset,
    text: &'a RequestText,
    incarnation: Option<u64>,
    /// The generation of the text the resolve must be answered on, when it
    /// is one prepared (see [`CodeActionEnvelope::held_generation`]): held
    /// still as the reply arrives, nothing recorded for the document since.
    held_generation: Option<u64>,
}

impl LanguageServerPool {
    /// How a prepared list's lazy actions are handed out, read as its reply
    /// is: the generation of the text its server holds when that is still
    /// the one `prepared` describes (for its envelopes to record), the
    /// editor's capabilities as the policy reads them, and whether the
    /// list was computed on the text its server holds. Once another text
    /// was sent (other coordinates, or a newer generation), no envelope can
    /// record it: the actions go as for an editor that cannot resolve them,
    /// and are not resolved within the request either, whose every reply
    /// would be discarded.
    fn listing_on_prepared(
        &self,
        virtual_uri: Option<&str>,
        connection_key: &ConnectionKey,
        prepared: &PreparedMap,
        upstream_caps: UpstreamCodeActionCaps,
    ) -> (Option<u64>, UpstreamCodeActionCaps, bool) {
        let held_generation = virtual_uri
            .and_then(|uri| self.held_text(uri, connection_key))
            .filter(|held| PreparedMap::same_coordinates(held.map.as_deref(), Some(prepared)))
            .map(|held| held.generation);
        match held_generation {
            Some(_) => (held_generation, upstream_caps, true),
            None => (
                None,
                UpstreamCodeActionCaps {
                    data_support: false,
                    ..upstream_caps
                },
                false,
            ),
        }
    }

    /// The map an action minted from a prepared document resolves through:
    /// the one its server holds for `virtual_uri` now, while that is the
    /// very text the action was listed on (the generation its envelope
    /// records). `None` once another text was sent, or none prepared is
    /// held.
    fn prepared_action_held_map(
        &self,
        virtual_uri: &str,
        connection_key: &ConnectionKey,
        envelope: &CodeActionEnvelope,
    ) -> Option<Arc<PreparedMap>> {
        self.held_text(virtual_uri, connection_key)
            .filter(|held| Some(held.generation) == envelope.held_generation)
            .and_then(|held| held.map)
    }

    /// Send a virtual `codeAction/resolve` as every other request on a region
    /// is sent: behind the text it is for, with a `didOpen` if the server does
    /// not have the document yet, as after a restart. Returns `None` on any
    /// failure so callers can fail soft.
    async fn send_virtual_code_action_resolve(
        &self,
        handle: &Arc<ConnectionHandle>,
        region: &ResolveRegion<'_>,
        action: CodeAction,
        upstream_id: Option<UpstreamId>,
    ) -> Option<CodeAction> {
        let listed_generation = region.held_generation;
        let resolved = self
            .execute_bridge_request_observed(
                Arc::clone(handle),
                region.host_uri,
                region.injection_language,
                region.region_id,
                region.offset,
                region.text,
                upstream_id,
                region.incarnation,
                |_, request_id| {
                    JsonRpcRequest::new(request_id.as_i64(), "codeAction/resolve", action)
                },
                |response, ctx| {
                    // Queued behind the text it was made for, but a resolve
                    // has no text check after its reply: one computed after
                    // another text was recorded for the document (a prepared
                    // one, once its pair gained a peer, then the text as is
                    // again) is not in the coordinates of `region`'s offset.
                    //
                    // One for a prepared text: on that very text, the one
                    // the action was listed on, as generations only grow.
                    // A text recorded before the send (a reopen's) is
                    // older than the receipt yet not that one.
                    let recorded_since = self.prepares()
                        && self
                            .held_text(&ctx.virtual_uri_string, &ctx.receipt.connection)
                            .is_none_or(|held| match listed_generation {
                                Some(listed) => held.generation != listed,
                                None => held.generation > ctx.receipt.sent_by,
                            });
                    if recorded_since {
                        return None;
                    }
                    parse_code_action_resolve_response(response)
                },
                None,
            )
            .await;
        match resolved {
            Ok(resolved) => resolved,
            Err(error) => {
                // DEBUG: this runs once per action on the eager fan-out
                // (unbounded by a hostile lazy-action list); the callers own
                // the bounded warn (aggregate / per-selection).
                log::debug!(
                    target: "kakehashi::bridge",
                    "codeAction/resolve failed for {:?}: {error}",
                    handle.key()
                );
                None
            }
        }
    }

    /// Send a host-layer `codeAction/resolve` on an already-connected handle
    /// and parse the response into a resolved `CodeAction`. Returns `None` on
    /// any failure (register/send/wait/parse) so callers can fail soft.
    async fn send_host_code_action_resolve_on_handle(
        &self,
        handle: &Arc<ConnectionHandle>,
        action: CodeAction,
        upstream_id: Option<UpstreamId>,
        context: HostResolveContext<'_>,
    ) -> Option<CodeAction> {
        let connection_key = handle.key();
        if let Some(ref id) = upstream_id {
            self.register_upstream_request_for_handle(id.clone(), handle);
        }
        let (request_id, response_rx) =
            match handle.register_request_with_upstream(upstream_id.clone()) {
                Ok(pair) => pair,
                Err(e) => {
                    log::debug!(
                        target: "kakehashi::bridge",
                        "codeAction/resolve: failed to register request on {connection_key:?}: {e}"
                    );
                    if let Some(ref id) = upstream_id {
                        self.unregister_upstream_request(id, connection_key);
                    }
                    return None;
                }
            };

        let request = JsonRpcRequest::new(request_id.as_i64(), "codeAction/resolve", &action);
        let mut router_guard = RouterCleanupGuard::new(Arc::clone(handle.router()), request_id);

        if let Err(error) = self
            .enqueue_host_resolve(handle, context, request, request_id)
            .await
        {
            log::debug!(target: "kakehashi::bridge", "codeAction/resolve: host enqueue failed: {error}");
            if let Some(ref id) = upstream_id {
                self.unregister_upstream_request(id, connection_key);
            }
            return None;
        }

        let response = handle.wait_for_response(request_id, response_rx).await;
        router_guard.disarm();
        if let Some(ref id) = upstream_id {
            self.unregister_upstream_request(id, connection_key);
        }

        // DEBUG: the caller warns once per selected action.
        let response = match response {
            Ok(r) => r,
            Err(e) => {
                log::debug!(
                    target: "kakehashi::bridge",
                    "codeAction/resolve failed for {connection_key:?}: {e}"
                );
                return None;
            }
        };
        // Retirement alone does not invalidate a matched reply. Callers retain
        // their document freshness and edit translation checks. Returned commands
        // retain ConnectionKey-based reconnect routing: checking liveness here
        // cannot pin the process through the later client execute request, and
        // downstream servers own validation of their opaque command arguments.
        parse_code_action_resolve_response(response)
    }
}

/// Translate an action's host-space ranges (diagnostics) back to virtual
/// coordinates before forwarding a `codeAction/resolve`. A lazy action being
/// resolved normally carries no `edit`, so only diagnostic ranges are handled;
/// an inverse edit transform is not implemented (see `transform_workspace_edit_into_region`).
fn translate_action_ranges_host_to_virtual(action: &mut CodeAction, offset: &RegionOffset) {
    if let Some(diagnostics) = &mut action.diagnostics {
        for diagnostic in diagnostics {
            translate_host_range_to_virtual(&mut diagnostic.range, offset);
        }
    }
}

/// Parse a JSON-RPC `codeAction/resolve` response into a `CodeAction`.
/// Returns `None` for errors, null results, and deserialization failures.
fn parse_code_action_resolve_response(mut response: serde_json::Value) -> Option<CodeAction> {
    if response_has_jsonrpc_error(&response, "codeAction/resolve") {
        return None;
    }
    let result = response.get_mut("result").map(serde_json::Value::take)?;
    if result.is_null() {
        return None;
    }
    match serde_json::from_value(result) {
        Ok(resolved) => Some(resolved),
        // A present, non-null result that doesn't parse: without a log this
        // is undebuggable in the field (the action just stays unresolved).
        // Mirrors parse_code_actions_leniently's per-item warn.
        Err(e) => {
            // DEBUG and payload-free: serde's Display embeds downstream
            // payload snippets, and `from_value` reports a meaningless
            // line 0 column 0 — only the error class is trustworthy. The
            // call sites aggregate the user-facing warn (a hostile server
            // could return arbitrarily many lazy actions, so a per-result
            // warn here would be unbounded per request).
            log::debug!(
                target: "kakehashi::bridge",
                "codeAction/resolve: malformed resolve result: {:?}",
                e.classify()
            );
            None
        }
    }
}

/// Build a JSON-RPC code action request for a downstream language server.
///
/// Translates the range AND every `context.diagnostics` range host→virtual;
/// `only` and `triggerKind` pass through untouched (dropping `only` would
/// kill save-time flows like `editor.codeActionsOnSave`).
fn build_code_action_request(
    virtual_uri: &VirtualDocumentUri,
    host_range: Range,
    mut context: CodeActionContext,
    offset: &RegionOffset,
    region_end: Position,
    request_id: RequestId,
    client_progress_token: Option<NumberOrString>,
) -> JsonRpcRequest<CodeActionParams> {
    let mut virtual_range = host_range;
    translate_host_range_to_virtual(&mut virtual_range, offset);
    // Out-of-region diagnostics would translate to virtual coordinates that
    // don't exist: above-region ones saturate to (0,0) and can false-match a
    // different diagnostic at the top of the virtual document; ones past the
    // region land beyond the virtual document. Keep only diagnostics whose
    // WHOLE range fits the region — bounding by the region, NOT the (possibly
    // zero-length, cursor) request range, which would wrongly drop a
    // diagnostic sitting at the cursor.
    //
    // `region_end` is `virtual_content`'s end mapped to host coords, i.e. the
    // valid end-of-content LSP position (one past the last char / start of a
    // trailing empty line). `end <= region_end` is therefore INCLUSIVE on
    // purpose: an end-of-content diagnostic (e.g. "missing semicolon") is
    // real and maps to a valid virtual position. For a well-formed diagnostic
    // (`start <= end`), `end <= region_end` already forces any `start` at
    // `region_end` to be zero-length there — still valid, not a leak.
    context.diagnostics.retain(|diagnostic| {
        host_position_within_region(diagnostic.range.start, offset)
            && diagnostic.range.end <= region_end
    });
    for diagnostic in &mut context.diagnostics {
        translate_host_range_to_virtual(&mut diagnostic.range, offset);
    }

    let params = CodeActionParams {
        text_document: TextDocumentIdentifier {
            uri: virtual_uri_to_lsp_uri(virtual_uri),
        },
        range: virtual_range,
        context,
        work_done_progress_params: WorkDoneProgressParams {
            work_done_token: client_progress_token,
        },
        partial_result_params: PartialResultParams::default(),
    };
    JsonRpcRequest::new(request_id.as_i64(), "textDocument/codeAction", params)
}

/// Parse a code action response into raw (virtual-coordinate, unpoliced)
/// actions. The bridge policy is applied later so an eager-resolve pass can
/// materialize lazy actions in between (see `send_code_action_request`).
fn parse_code_action_response_raw(
    mut response: serde_json::Value,
) -> Option<Vec<CodeActionOrCommand>> {
    if response_has_jsonrpc_error(&response, "textDocument/codeAction") {
        return None;
    }
    let result = response.get_mut("result").map(serde_json::Value::take)?;
    parse_code_actions_leniently(result)
}

/// Parse a code action result value item by item: one malformed action must
/// not nuke the whole server response (a whole-`Vec` parse would return
/// `None` with zero valid actions and no log).
pub(crate) fn parse_code_actions_leniently(
    result: serde_json::Value,
) -> Option<CodeActionResponse> {
    if result.is_null() {
        return None;
    }
    let Ok(items) = serde_json::from_value::<Vec<serde_json::Value>>(result) else {
        log::warn!("textDocument/codeAction: response result is not an array");
        return None;
    };
    Some(
        items
            .into_iter()
            .filter_map(|item| match serde_json::from_value(item) {
                Ok(action) => Some(action),
                Err(error) => {
                    log::warn!("textDocument/codeAction: skipping malformed action: {error}");
                    None
                }
            })
            .collect(),
    )
}

/// Virtual-layer coordinate context for [`bridge_code_actions`]; `None`
/// means the host layer (real URIs and coordinates, nothing to translate).
pub(crate) struct VirtLayerContext<'a> {
    request_virtual_uri: &'a str,
    host_uri: &'a Uri,
    offset: &'a RegionOffset,
    /// The region's exclusive host-document end: bounds an edit-carrying
    /// action's translated ranges so a range past the region can't land in
    /// unrelated host text after the fence.
    region_end: Position,
    /// Origin routing metadata for the `codeAction/resolve` envelope; carried
    /// alongside the coordinate context so a kept action that still needs
    /// resolve can be enveloped in one pass.
    region_id: &'a str,
    injection_language: &'a str,
    /// The host document URI as a parseable string for the envelope
    /// (`host_uri` above is the `Uri` form used for edit re-keying).
    host_uri_string: &'a str,
    server_name: &'a str,
    incarnation: Option<u64>,
    content_version: Option<u64>,
    /// See [`CodeActionEnvelope::held_generation`].
    held_generation: Option<u64>,
}

impl VirtLayerContext<'_> {
    fn envelope_ctx(&self) -> CodeActionEnvelopeContext<'_> {
        CodeActionEnvelopeContext {
            server_name: self.server_name,
            host_uri: self.host_uri_string,
            region_id: self.region_id,
            injection_language: self.injection_language,
            offset: self.offset,
            incarnation: self.incarnation,
            content_version: self.content_version,
            held_generation: self.held_generation,
        }
    }
}

/// Whether a list's lazy actions are resolved within its request: for an
/// editor that cannot resolve them itself — but not for a prepared list its
/// server no longer holds the text of (`listed_on_held` false: another text
/// was sent since), whose every reply the resolve's text check would
/// discard, the list waiting for each meanwhile. Those are dropped or
/// disabled as unresolvable.
fn resolves_within_request(upstream_caps: UpstreamCodeActionCaps, listed_on_held: bool) -> bool {
    !upstream_caps.can_envelope() && listed_on_held
}

/// Upstream client capabilities that gate the bridge action policy
/// (LSP 3.15/3.16 `isPreferredSupport` / `disabledSupport`): fields the
/// client did not advertise must not reach it.
#[derive(Clone, Copy)]
pub(crate) struct UpstreamCodeActionCaps {
    pub(crate) disabled_support: bool,
    pub(crate) is_preferred_support: bool,
    /// LSP 3.16 `dataSupport`: the client round-trips `data` between
    /// `textDocument/codeAction` and `codeAction/resolve`.
    pub(crate) data_support: bool,
    /// LSP 3.16 `resolveSupport` includes `"edit"`: the client can lazily
    /// resolve an action's `edit` (not merely issue `codeAction/resolve`).
    pub(crate) resolve_edit_support: bool,
}

impl UpstreamCodeActionCaps {
    /// Whether a lazy (data-only) action can be handed to the client as-is
    /// with a routing envelope: needs BOTH `dataSupport` (the client preserves
    /// our envelope) and `resolveSupport` advertising `"edit"` (the client
    /// will actually resolve the edit). Otherwise the bridge must
    /// eager-resolve downstream instead.
    pub(crate) fn can_envelope(&self) -> bool {
        self.data_support && self.resolve_edit_support
    }
}

/// Apply the bridge policy to a downstream server's actions: title suffix,
/// command/lazy-action disabling, and (virt layer) coordinate translation.
///
/// `server_resolves` is whether the origin server advertises
/// `codeAction/resolve`: it decides whether a no-edit/no-command action with
/// no `data` is a resolvable lazy action (LSP 3.18 allows a title-only lazy
/// action) or a no-op to drop.
pub(crate) fn bridge_code_actions(
    actions: Vec<CodeActionOrCommand>,
    connection_key: &ConnectionKey,
    host_uri: &str,
    upstream_caps: UpstreamCodeActionCaps,
    server_resolves: bool,
    virt: Option<&VirtLayerContext<'_>>,
    host_revision: Option<HostRevision>,
) -> Vec<CodeActionOrCommand> {
    actions
        .into_iter()
        .filter_map(|item| {
            bridge_code_action(
                item,
                connection_key,
                host_uri,
                upstream_caps,
                server_resolves,
                virt,
                host_revision,
            )
        })
        .collect()
}

const REASON_RESOLVE: &str = "this action could not be resolved to an applicable edit";
const REASON_CROSS_REGION: &str = "the edit cannot be represented in the host document";
const REASON_PREPARED: &str =
    "the edit cannot be mapped back through the prepared virtual document it was computed on";

#[cfg(test)]
pub(crate) fn prepared_map_refusal_for_test() -> tower_lsp_server::ls_types::CodeActionDisabled {
    tower_lsp_server::ls_types::CodeActionDisabled {
        reason: REASON_PREPARED.into(),
    }
}

/// Whether `action` came back disabled because a prepared map refused its
/// edit: an answer only a prepared document gives, unlike an action its
/// server disabled, or one any document's edit transform refuses.
pub(crate) fn refused_by_prepared_map(action: &CodeAction) -> bool {
    action
        .disabled
        .as_ref()
        .is_some_and(|disabled| disabled.reason == REASON_PREPARED)
}
const REASON_PREFIXED_REGION: &str = "the edit would break the host document's structure \
     around the injected region (its line prefixes, e.g. a blockquote's, or the \
     closing fence)";

fn bridge_code_action(
    item: CodeActionOrCommand,
    connection_key: &ConnectionKey,
    host_uri: &str,
    upstream_caps: UpstreamCodeActionCaps,
    server_resolves: bool,
    virt: Option<&VirtLayerContext<'_>>,
    host_revision: Option<HostRevision>,
) -> Option<CodeActionOrCommand> {
    // The key's server IS the config server name the envelope and titles use;
    // deriving it here keeps one source of truth for the origin.
    let server_name = connection_key.server();
    let mut action = match item {
        // A bare Command is executable via workspace/executeCommand once its
        // name encodes the connection it must run on (the client sends only
        // command+arguments on execute — no data envelope to route by).
        // Arguments stay verbatim (checklist §10); suffix the title like every
        // bridged action.
        CodeActionOrCommand::Command(mut command) => {
            command.command = encode_command(connection_key, &command.command);
            command.title = suffix_title(command.title, server_name);
            return Some(CodeActionOrCommand::Command(command));
        }
        CodeActionOrCommand::CodeAction(action) => action,
    };

    // The action's own diagnostics came back in virtual coordinates —
    // translate them before any early return so every surfaced action
    // (including a disabled one) carries host coordinates.
    if let Some(virt) = virt
        && let Some(diagnostics) = &mut action.diagnostics
    {
        for diagnostic in diagnostics {
            translate_virtual_range_to_host(&mut diagnostic.range, virt.offset);
        }
    }

    // A server-side disabled action needs no further policy: its own reason
    // already explains why it can't run, and it's only representable with
    // disabledSupport. Suffix it, strip any payload (we can't execute it and
    // a virt edit here would still be in untranslated coordinates), and keep
    // the server's own reason — never overwrite it with a generic one.
    if action.disabled.is_some() {
        if !upstream_caps.disabled_support {
            return None;
        }
        action.title = suffix_title(action.title, server_name);
        action.edit = None;
        action.command = None;
        action.data = None;
        action.is_preferred = None;
        return Some(CodeActionOrCommand::CodeAction(action));
    }

    // isPreferred is its own client capability (LSP 3.15); the downstream
    // baseline advertises it unconditionally, so strip it for clients that
    // did not opt in.
    if !upstream_caps.is_preferred_support {
        action.is_preferred = None;
    }

    // A command makes the action executable via workspace/executeCommand.
    // Rewrite the command name to encode the connection it must run on so the
    // bridged executeCommand routes it back (the client sends only
    // command+arguments on execute — no data envelope). Arguments pass through
    // verbatim (they are the downstream's own coordinate system, checklist
    // §10). An edit+command action keeps BOTH: the client applies the
    // (translated) edit, then executes.
    let has_command = action.command.is_some();
    if let Some(command) = action.command.as_mut() {
        command.command = encode_command(connection_key, &command.command);
    }

    match &mut action.edit {
        Some(edit) => {
            // Versions in a downstream's edit are bridge-local (its own didOpen
            // counter) and would read as stale to version-checking editors —
            // null them on every layer before the edit can reach the client.
            strip_bridge_local_versions(edit);
            // Virt layer: translate host-ward with resolve-grade validation
            // (the same check the client-driven resolve path uses), so an
            // edit touching another region — including an eager-resolved lazy
            // action's edit, which flows through here — is disabled, never
            // partially applied.
            if let Some(virt) = virt
                && let Err(reason) = translate_edit_host_ward_strict(
                    edit,
                    virt.request_virtual_uri,
                    virt.host_uri,
                    virt.offset,
                    virt.region_end,
                )
            {
                return disable_action(action, reason, server_name, upstream_caps);
            }
        }
        None => {
            // Command-only action: executable via the bridged executeCommand
            // (its name was rewritten above), no edit to translate. Strip the
            // resolve `data` and surface it suffixed.
            if has_command {
                action.data = None;
                action.title = suffix_title(action.title, server_name);
                return Some(CodeActionOrCommand::CodeAction(action));
            }
            // No edit, no command: is this a lazy (resolve-deferred) action?
            //
            // Virt layer: the *bridge* issues the `codeAction/resolve`, so the
            // origin server must advertise `resolveProvider` — `data` alone
            // doesn't make it lazy (the bridge could never complete it), and
            // LSP 3.18 allows a lazy action to be title-only, so the server's
            // capability is the deciding factor.
            //
            // Host layer (`virt` is None): host-layer `codeAction/resolve` is now
            // bridged (#627), so a host lazy action from a resolving server is
            // enveloped for resolve-routing (below); one from a non-resolving
            // server is surfaced as a `REASON_RESOLVE` disabled placeholder so
            // `disabledSupport` clients see why it can't run.
            //
            // Now that host-layer resolve is bridged (#627), the host gate
            // mirrors the virt one: a title-only action (LSP 3.18, no `data`)
            // from a host server advertising `resolveProvider` is a resolvable
            // lazy action, not clutter — `server_resolves` recognizes it. A
            // `data`-carrying action stays lazy regardless (an intrinsic lazy
            // signal), so a resolving server can complete it and a non-resolving
            // one still surfaces it disabled below (#615 item 2).
            let is_lazy = match virt {
                Some(_) => server_resolves,
                None => action.data.is_some() || server_resolves,
            };
            if is_lazy {
                // Virt layer: envelope if the client can resolve the edit, so a
                // later `codeAction/resolve` routes back to the origin (an
                // eager-resolve pass already ran for non-envelope clients).
                if let Some(virt) = virt.filter(|_| upstream_caps.can_envelope()) {
                    envelope_action_data(&mut action, &virt.envelope_ctx());
                    action.title = suffix_title(action.title, server_name);
                    return Some(CodeActionOrCommand::CodeAction(action));
                }
                // Host layer: if the host server advertises `resolveProvider`
                // and the client can envelope, route resolve back to it VERBATIM
                // (host coordinates, no translation — #627). Otherwise it can
                // never be completed here, so disable it.
                if virt.is_none() && server_resolves && upstream_caps.can_envelope() {
                    envelope_host_action(&mut action, server_name, host_uri, host_revision);
                    action.title = suffix_title(action.title, server_name);
                    return Some(CodeActionOrCommand::CodeAction(action));
                }
                return disable_action(action, REASON_RESOLVE, server_name, upstream_caps);
            }
            // Nothing actionable (no edit, no command, and either no `data` or a
            // non-resolving virt origin): selecting it would do nothing — drop
            // it rather than clutter the menu.
            return None;
        }
    }

    // Kept edit-carrying action: strip its `data`. We deliberately do NOT
    // envelope an edit-carrying action for resolve — its `edit` has already
    // been translated to host coordinates, and forwarding a later
    // `codeAction/resolve` would send that host-coordinate edit back to a
    // server that produced virtual coordinates (there is no inverse edit
    // transform). The edit is the payload; resolving supplementary fields on
    // an already-complete action is not supported. Untranslated `data` can
    // also embed virtual URIs, so it must not leak.
    action.data = None;
    action.title = suffix_title(action.title, server_name);
    Some(CodeActionOrCommand::CodeAction(action))
}

/// `"{title} — {server}"`: applied to every bridged action, unconditionally.
fn suffix_title(title: String, server_name: &str) -> String {
    format!("{title} — {server_name}")
}

/// Re-apply the `"— {server}"` suffix after a `codeAction/resolve` round-trip.
/// The server normally echoes the original (restored) title back, but LSP lets
/// it change the title during resolve — keep that change and re-suffix it.
/// Fall back to the pre-resolve suffixed title only if the server cleared the
/// title entirely (a suffix-only `"— {server}"` would be meaningless).
fn resuffix_resolved_title(
    server_title: String,
    suffixed_fallback: String,
    server_name: &str,
) -> String {
    if server_title.is_empty() {
        suffixed_fallback
    } else {
        suffix_title(server_title, server_name)
    }
}

/// A resolved edit that cannot be represented in the host document
/// (cross-region, a virtual-URI file op, or an empty edit) is a PERMANENT
/// failure — re-requesting the resolve yields the identical result. Unlike the
/// TRANSIENT fail-softs (stale region, connect/send errors, where the client
/// re-requests and the window is short), the honest outcome here is to disable
/// the action with the `reason` the classifier returned (`REASON_CROSS_REGION`,
/// or `REASON_RESOLVE` for an empty resolved edit), mirroring the initial
/// codeAction path — otherwise the client shows an enabled action that applies
/// nothing.
///
/// `resolved` is the resolve RESPONSE (carrying the unusable edit plus any
/// server-provided title change and already-host-translated diagnostics);
/// `original` is the pre-resolve action (its `data` holds the inner payload,
/// and it carries no edit). The disabled outcome is built from `resolved` so
/// the user sees the server's most accurate title/diagnostics; only a client
/// without `disabledSupport` (which can't render a disabled action, and resolve
/// must return a `CodeAction` — it can't drop like the initial path) falls back
/// to the unresolved-with-envelope `original`, which must never carry the
/// untranslatable edit.
fn resolve_untranslatable_edit(
    mut resolved: CodeAction,
    mut original: CodeAction,
    envelope: &CodeActionEnvelope,
    suffixed_title: String,
    server_name: &str,
    upstream_caps: UpstreamCodeActionCaps,
    reason: &'static str,
) -> CodeAction {
    if !upstream_caps.disabled_support {
        re_envelope_action(&mut original, envelope);
        return original;
    }
    // Disable the RESOLVED action: keep its (resuffixed) title and its
    // already-host-translated diagnostics — both retrieved successfully — and
    // strip only the unusable payload. Mirrors the server-`disabled` branch.
    resolved.title = resuffix_resolved_title(
        std::mem::take(&mut resolved.title),
        suffixed_title,
        server_name,
    );
    resolved.edit = None;
    resolved.command = None;
    resolved.data = None;
    resolved.is_preferred = None;
    resolved.disabled = Some(CodeActionDisabled {
        reason: reason.to_string(),
    });
    resolved
}

/// Turn an action the bridge cannot execute into a `disabled` entry: the
/// unusable payload (edit/command/data) is stripped so a client that applies
/// it anyway cannot act on untranslated coordinates.
fn disable_action(
    mut action: CodeAction,
    reason: &str,
    server_name: &str,
    upstream_caps: UpstreamCodeActionCaps,
) -> Option<CodeActionOrCommand> {
    if !upstream_caps.disabled_support {
        // Without disabledSupport the action vanishes from the menu — the
        // only trace of a server bug (e.g. an out-of-region edit) is this log.
        // No title in the log: titles are downstream-controlled free text.
        log::debug!(
            target: "kakehashi::bridge",
            "codeAction from {server_name:?} dropped ({reason}); the client \
             lacks disabledSupport to show it disabled"
        );
        return None;
    }
    log::debug!(
        target: "kakehashi::bridge",
        "codeAction from {server_name:?} disabled: {reason}"
    );
    action.title = suffix_title(action.title, server_name);
    action.edit = None;
    action.command = None;
    action.data = None;
    // A disabled action must not steer the client's auto-fix keybinding.
    action.is_preferred = None;
    // `disable_action` is only reached for actions the SERVER did not disable:
    // `bridge_code_action` handles a server-disabled action (keeping its own
    // reason) and returns before ever calling here. So the bridge always owns
    // the reason on this path — assign it unconditionally.
    action.disabled = Some(CodeActionDisabled {
        reason: reason.to_string(),
    });
    Some(CodeActionOrCommand::CodeAction(action))
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::*;
    use super::*;
    use crate::lsp::bridge::ConnectionState;
    use crate::lsp::bridge::test_helpers::create_handle_with_key;
    use serde_json::json;
    use tower_lsp_server::ls_types::{CodeActionKind, CodeActionTriggerKind, Diagnostic, Position};

    fn make_host_uri() -> Uri {
        crate::lsp::lsp_impl::url_to_uri(&Url::parse("file:///test.md").unwrap()).unwrap()
    }

    /// The connection these tests pretend the downstream response arrived on.
    /// Marker-rooted so the encoded routing name exercises the root segment.
    fn test_key() -> ConnectionKey {
        ConnectionKey::new("ruff", Some("file:///repo".to_string()))
    }

    fn make_virtual_uri_string() -> String {
        VirtualDocumentUri::new(&make_host_uri(), "lua", "region-0").to_uri_string()
    }

    /// A prepared action resolves through the map its server holds only
    /// while that is the text it was listed on.
    #[test]
    fn a_prepared_action_resolves_only_through_the_text_it_was_listed_on() {
        use crate::lsp::bridge::pool::SentText;
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let dedented = |text: &str| {
            let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
            ]}]}))
            .unwrap();
            apply_prepare_result(text, &VirtualLayout::single(text), Some(answer)).unwrap()
        };
        let pool = LanguageServerPool::preparing();
        let key = ConnectionKey::for_server("ruff");
        let host = Url::parse("file:///test.md").unwrap();
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host).unwrap(),
            "lua",
            "01JPMQ8ZYYQA1W3AVPW4JDRZFR",
        );
        let uri = virtual_uri.to_uri_string();
        let listed = dedented("  a");
        pool.record_sent_for_test(
            &virtual_uri,
            &key,
            SentText {
                text: &listed.text,
                map: Some(&listed.map),
            },
        );
        let generation = pool.held_text(&uri, &key).unwrap().generation;
        let offset = RegionOffset::new(3, 0).with_prepared(Arc::clone(&listed.map));
        let mut action = CodeAction {
            title: "Fix".to_string(),
            data: Some(json!({ "id": 1 })),
            ..CodeAction::default()
        };
        envelope_action_data(
            &mut action,
            &CodeActionEnvelopeContext {
                held_generation: Some(generation),
                ..envelope_ctx_for_test(&offset)
            },
        );
        let envelope = extract_code_action_envelope(&action).unwrap();
        assert!(envelope.offset.prepared);
        let map = pool
            .prepared_action_held_map(&uri, &key, &envelope)
            .expect("the text it was listed on");
        assert!(Arc::ptr_eq(&map, &listed.map));
        // Another text sent since: not resolved through its map.
        let other = dedented("  b");
        pool.record_sent_for_test(
            &virtual_uri,
            &key,
            SentText {
                text: &other.text,
                map: Some(&other.map),
            },
        );
        assert!(
            pool.prepared_action_held_map(&uri, &key, &envelope)
                .is_none()
        );
    }

    /// A prepared list's lazy actions are enveloped with the generation of
    /// the text its server holds while that is the list's; once another text
    /// was sent, none is enveloped nor resolved within the request.
    #[test]
    fn a_prepared_list_envelopes_its_lazy_actions_only_while_its_text_is_held() {
        use crate::lsp::bridge::pool::SentText;
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let dedented = |text: &str| {
            let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
            ]}]}))
            .unwrap();
            apply_prepare_result(text, &VirtualLayout::single(text), Some(answer)).unwrap()
        };
        let listed = dedented("  a");
        for sent_after in [None, Some("  b"), Some("  a")] {
            let pool = LanguageServerPool::preparing();
            let key = ConnectionKey::for_server("ruff");
            let virtual_uri =
                VirtualDocumentUri::new(&make_host_uri(), "lua", "01ARZ3NDEKTSV4RRFFQ69G5FAV");
            let uri = virtual_uri.to_uri_string();
            pool.record_sent_for_test(
                &virtual_uri,
                &key,
                SentText {
                    text: &listed.text,
                    map: Some(&listed.map),
                },
            );
            let generation = pool.held_text(&uri, &key).unwrap().generation;
            // A newer text, or the same one under other coordinates.
            if let Some(text) = sent_after {
                let mut other = dedented(text);
                if text == "  a" {
                    other =
                        apply_prepare_result("  a", &VirtualLayout::single("  a"), None).unwrap();
                }
                pool.record_sent_for_test(
                    &virtual_uri,
                    &key,
                    SentText {
                        text: &other.text,
                        map: Some(&other.map),
                    },
                );
            }
            let (held, caps, listed_on_held) =
                pool.listing_on_prepared(Some(&uri), &key, &listed.map, caps_resolve());
            if sent_after.is_none() {
                assert_eq!(held, Some(generation));
                assert!(caps.can_envelope() && listed_on_held);
            } else {
                assert_eq!(held, None, "{sent_after:?}");
                assert!(!caps.can_envelope(), "{sent_after:?}");
                assert!(
                    !resolves_within_request(caps, listed_on_held),
                    "{sent_after:?}"
                );
            }
        }
    }

    /// Lazy actions are resolved within their request for an editor that
    /// cannot resolve them, never for a prepared list whose text its server
    /// no longer holds.
    #[test]
    fn lazy_actions_resolve_within_the_request_only_on_the_text_held() {
        let cannot = UpstreamCodeActionCaps {
            data_support: false,
            ..caps_resolve()
        };
        assert!(resolves_within_request(cannot, true));
        assert!(!resolves_within_request(cannot, false));
        assert!(!resolves_within_request(caps_resolve(), true));
    }

    /// A prepared action's resolve reply is mapped only while its region
    /// still passes the final check: its map revoked meanwhile (or the
    /// region re-prepared, held), the action comes back unresolved.
    #[tokio::test]
    async fn a_prepared_actions_resolve_is_judged_as_its_reply_arrives() {
        use crate::lsp::bridge::pool::SentText;
        use crate::lsp::bridge::pool::test_helpers::{
            create_handle_advertising_resolve_methods, devnull_config, wait_for_sent_request,
        };
        use crate::lsp::bridge::protocol::{Revocation, VirtualLayout, apply_prepare_result};
        let source = "  a";
        for revoked in [false, true] {
            let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
            ]}]}))
            .unwrap();
            let mut listed =
                apply_prepare_result(source, &VirtualLayout::single(source), Some(answer)).unwrap();
            let revocation = Arc::new(Revocation::default());
            Arc::get_mut(&mut listed.map)
                .unwrap()
                .set_revocation(Arc::clone(&revocation));
            let pool = Arc::new(LanguageServerPool::preparing());
            let key = ConnectionKey::for_server("ruff");
            let handle = create_handle_advertising_resolve_methods(key.clone()).await;
            pool.insert_connection(Arc::clone(&handle)).await;
            // The host open, under the envelope's incarnation, and its
            // region's document open on the connection with the listed text,
            // as a lifecycle pass leaves them: a resolve is sent only for an
            // open host, onto the text its connection already holds.
            let host = Url::parse("file:///test.md").unwrap();
            pool.open_host_incarnation(&host, 1).await;
            let virtual_uri =
                VirtualDocumentUri::new(&make_host_uri(), "lua", "01ARZ3NDEKTSV4RRFFQ69G5FAV");
            pool.register_opened_document(&host, &virtual_uri, &key)
                .await;
            pool.record_sent_for_test(
                &virtual_uri,
                &key,
                SentText {
                    text: &listed.text,
                    map: Some(&listed.map),
                },
            );
            let generation = pool
                .held_text(&virtual_uri.to_uri_string(), &key)
                .unwrap()
                .generation;
            let offset = RegionOffset::new(3, 0).with_prepared(Arc::clone(&listed.map));
            let mut action = CodeAction {
                title: "Fix".to_string(),
                data: Some(json!({ "id": 1 })),
                ..CodeAction::default()
            };
            envelope_action_data(
                &mut action,
                &CodeActionEnvelopeContext {
                    held_generation: Some(generation),
                    ..envelope_ctx_for_test(&offset)
                },
            );
            let mut settings = WorkspaceSettings::default();
            settings
                .language_servers
                .insert("ruff".to_string(), devnull_config());
            let upstream_id = UpstreamId::Number(80);
            let resolve = {
                let pool = Arc::clone(&pool);
                let upstream_id = upstream_id.clone();
                tokio::spawn(async move {
                    pool.dispatch_code_action_resolve(
                        action,
                        &settings,
                        caps_resolve(),
                        Some(upstream_id),
                        // The live region: its text as is and its offset,
                        // the bridge mapping the latter through the held map.
                        &|| {
                            let offset = RegionOffset::new(3, 0);
                            let end = crate::lsp::bridge::region_host_end(source, &offset);
                            Some((RequestText::detached(source), offset, end))
                        },
                        &|_| None,
                    )
                    .await
                })
            };
            let request_id = wait_for_sent_request(&handle, &upstream_id).await;
            if revoked {
                revocation.revoke(u64::MAX);
            }
            let uri = virtual_uri.to_uri_string();
            let _ = handle.router().route(json!({
                "jsonrpc": "2.0",
                "id": request_id.as_i64(),
                "result": {
                    "title": "Fix",
                    "edit": { "changes": { uri: [{
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                        "newText": "b"
                    }] } }
                }
            }));
            let resolved = resolve.await.unwrap();
            assert_eq!(
                resolved.edit.is_none(),
                revoked,
                "revoked: {revoked}: {resolved:?}"
            );
        }
    }

    /// A resolve has no text check after its reply: one whose reply was
    /// computed after a prepared text was sent past it (once its pair gained
    /// a peer) is dropped, its edit being in other coordinates than the
    /// region's as-is ones. One that opened its own document is kept.
    #[tokio::test]
    async fn a_resolve_computed_on_a_text_sent_after_it_was_queued_is_dropped() {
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
                &ConnectionKey::for_server("ruff"),
                SentText {
                    text: &prepared.text,
                    map: Some(&prepared.map),
                },
            );
        };
        let region_id = "01JPMQ8ZYYQA1W3AVPW4JDRZFR";
        // Whether a prepared text is sent after the resolve is queued.
        for sent_after in [false, true] {
            let pool = Arc::new(LanguageServerPool::preparing());
            let key = ConnectionKey::for_server("ruff");
            let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
            pool.insert_connection(Arc::clone(&handle)).await;
            let host = Url::parse("file:///test.md").unwrap();
            pool.open_host_incarnation(&host, 1).await;
            let virtual_uri = VirtualDocumentUri::new(
                &crate::lsp::lsp_impl::url_to_uri(&host).unwrap(),
                "lua",
                region_id,
            );
            let upstream_id = UpstreamId::Number(78);
            let request = {
                let pool = Arc::clone(&pool);
                let handle = Arc::clone(&handle);
                let upstream_id = upstream_id.clone();
                let host = host.clone();
                tokio::spawn(async move {
                    pool.send_virtual_code_action_resolve(
                        &handle,
                        &ResolveRegion {
                            host_uri: &host,
                            injection_language: "lua",
                            region_id,
                            offset: &RegionOffset::new(0, 0),
                            text: &RequestText::detached("  a"),
                            incarnation: Some(1),
                            held_generation: None,
                        },
                        CodeAction {
                            title: "lazy".into(),
                            ..Default::default()
                        },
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
            .expect("resolve request must be admitted");
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while !handle.router().is_sent(downstream_id) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("resolve request must be sent");
            if sent_after {
                record_prepared(&pool, &virtual_uri);
            }
            let _ = handle.router().route(json!({
                "jsonrpc": "2.0",
                "id": downstream_id.as_i64(),
                "result": { "title": "resolved" }
            }));
            assert_eq!(
                request.await.unwrap().is_some(),
                !sent_after,
                "prepared text sent after the resolve was queued: {sent_after}"
            );
        }
    }

    /// A resolve as is for a document its connection holds prepared (sent
    /// before the resolve, once its pair gained a peer) is refused, never
    /// answered in the prepared text's coordinates.
    #[tokio::test(start_paused = true)]
    async fn a_resolve_as_is_over_a_text_held_prepared_is_refused() {
        use crate::lsp::bridge::pool::SentText;
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let pool = Arc::new(LanguageServerPool::preparing());
        let key = ConnectionKey::for_server("ruff");
        let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
        pool.insert_connection(Arc::clone(&handle)).await;
        let host = Url::parse("file:///test.md").unwrap();
        pool.open_host_incarnation(&host, 1).await;
        let region_id = "01JPMQ8ZYYQA1W3AVPW4JDRZFR";
        let virtual_uri = VirtualDocumentUri::new(
            &crate::lsp::lsp_impl::url_to_uri(&host).unwrap(),
            "lua",
            region_id,
        );
        pool.register_opened_document(&host, &virtual_uri, &key)
            .await;
        pool.record_sent_for_test(&virtual_uri, &key, SentText::from("  a"));
        let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let prepared =
            apply_prepare_result("  a", &VirtualLayout::single("  a"), Some(answer)).unwrap();
        pool.record_sent_for_test(
            &virtual_uri,
            &key,
            SentText {
                text: &prepared.text,
                map: Some(&prepared.map),
            },
        );

        let resolved = pool
            .send_virtual_code_action_resolve(
                &handle,
                &ResolveRegion {
                    host_uri: &host,
                    injection_language: "lua",
                    region_id,
                    offset: &RegionOffset::new(0, 0),
                    text: &RequestText::detached("  a"),
                    incarnation: Some(1),
                    held_generation: None,
                },
                CodeAction {
                    title: "lazy".into(),
                    ..Default::default()
                },
                Some(UpstreamId::Number(79)),
            )
            .await;

        assert!(resolved.is_none());
    }

    /// A resolve for a prepared action is answered only on the very text
    /// the action was listed on. Its document closed and opened again
    /// before the send, the open records the text as is through the map
    /// that was read for the listed text, ahead of the resolve: the reply
    /// is dropped, though nothing was recorded after it was queued.
    #[tokio::test]
    async fn a_prepared_resolve_sent_behind_a_reopen_of_its_document_is_dropped() {
        use crate::lsp::bridge::pool::SentText;
        use crate::lsp::bridge::protocol::{VirtualLayout, apply_prepare_result};
        let region_id = "01JPMQ8ZYYQA1W3AVPW4JDRZFR";
        // Whether the document was closed, to be opened again by the
        // resolve, after the action was listed.
        for reopened in [false, true] {
            let pool = Arc::new(LanguageServerPool::preparing());
            let key = ConnectionKey::for_server("ruff");
            let handle = create_handle_with_key(ConnectionState::Ready, key.clone()).await;
            pool.insert_connection(Arc::clone(&handle)).await;
            let host = Url::parse("file:///test.md").unwrap();
            pool.open_host_incarnation(&host, 1).await;
            let virtual_uri = VirtualDocumentUri::new(
                &crate::lsp::lsp_impl::url_to_uri(&host).unwrap(),
                "lua",
                region_id,
            );
            if !reopened {
                pool.register_opened_document(&host, &virtual_uri, &key)
                    .await;
            }
            let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""}
            ]}]}))
            .unwrap();
            let listed =
                apply_prepare_result("  a", &VirtualLayout::single("  a"), Some(answer)).unwrap();
            pool.record_sent_for_test(
                &virtual_uri,
                &key,
                SentText {
                    text: &listed.text,
                    map: Some(&listed.map),
                },
            );
            let listed_generation = pool
                .held_text(&virtual_uri.to_uri_string(), &key)
                .unwrap()
                .generation;
            let upstream_id = UpstreamId::Number(81);
            let request = {
                let pool = Arc::clone(&pool);
                let handle = Arc::clone(&handle);
                let upstream_id = upstream_id.clone();
                let host = host.clone();
                let map = Arc::clone(&listed.map);
                tokio::spawn(async move {
                    pool.send_virtual_code_action_resolve(
                        &handle,
                        &ResolveRegion {
                            host_uri: &host,
                            injection_language: "lua",
                            region_id,
                            // As the resolve reads its region: the text as
                            // is, through the map read for the listed text.
                            offset: &RegionOffset::new(0, 0).with_prepared(map),
                            text: &RequestText::detached("  a"),
                            incarnation: Some(1),
                            held_generation: Some(listed_generation),
                        },
                        CodeAction {
                            title: "lazy".into(),
                            ..Default::default()
                        },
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
            .expect("resolve request must be admitted");
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while !handle.router().is_sent(downstream_id) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("resolve request must be sent");
            assert_eq!(
                pool.held_text(&virtual_uri.to_uri_string(), &key)
                    .map(|held| held.generation)
                    != Some(listed_generation),
                reopened,
                "a text recorded before the send only by the reopen"
            );
            let _ = handle.router().route(json!({
                "jsonrpc": "2.0",
                "id": downstream_id.as_i64(),
                "result": { "title": "resolved" }
            }));
            assert_eq!(
                request.await.unwrap().is_some(),
                !reopened,
                "document reopened before the resolve was sent: {reopened}"
            );
        }
    }

    #[tokio::test]
    async fn resolve_response_accepts_a_retired_producer_after_send() {
        let pool = Arc::new(LanguageServerPool::new());
        let key = ConnectionKey::for_server("ruff");
        let handle = create_handle_with_key(ConnectionState::Ready, key).await;
        pool.insert_connection(Arc::clone(&handle)).await;
        pool.open_host_incarnation(&Url::parse("file:///test.md").unwrap(), 1)
            .await;
        let upstream_id = UpstreamId::Number(77);
        let request = {
            let pool = Arc::clone(&pool);
            let handle = Arc::clone(&handle);
            let upstream_id = upstream_id.clone();
            tokio::spawn(async move {
                pool.send_virtual_code_action_resolve(
                    &handle,
                    &ResolveRegion {
                        host_uri: &Url::parse("file:///test.md").unwrap(),
                        injection_language: "lua",
                        region_id: "region-0",
                        offset: &RegionOffset::new(0, 0),
                        text: &RequestText::detached("local x = 1"),
                        incarnation: Some(1),
                        held_generation: None,
                    },
                    CodeAction {
                        title: "old".into(),
                        ..Default::default()
                    },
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
        .expect("resolve request must be admitted");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !handle.router().is_sent(downstream_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("resolve request must be sent before retirement");

        handle.begin_shutdown();
        let _ = handle.router().route(json!({
            "jsonrpc": "2.0",
            "id": downstream_id.as_i64(),
            "result": { "title": "resolved" }
        }));

        assert_eq!(request.await.unwrap().unwrap().title, "resolved");
    }

    #[tokio::test]
    async fn host_code_action_resolve_syncs_before_enqueue() {
        use crate::lsp::bridge::test_helpers::wait_for_sent_request;
        let pool = Arc::new(LanguageServerPool::new());
        let key = ConnectionKey::for_server("ruff");
        let handle = crate::lsp::bridge::test_helpers::create_handle_advertising_resolve_methods(
            key.clone(),
        )
        .await;
        pool.insert_connection(Arc::clone(&handle)).await;
        let host_uri = Url::parse("file:///test.lua").unwrap();
        pool.open_host_incarnation(&host_uri, 1).await;
        super::super::test_helpers::open_resolve_host(&pool, &handle, &host_uri).await;
        let envelope = CodeActionEnvelope {
            origin: "ruff".into(),
            host_uri: host_uri.to_string(),
            region_id: String::new(),
            injection_language: String::new(),
            incarnation: Some(1),
            content_version: Some(2),
            offset: EnvelopeOffset::from(&RegionOffset::new(0, 0)),
            original_title: "old".into(),
            inner: None,
            host_layer: true,
            held_generation: None,
        };
        let upstream_id = UpstreamId::Number(77);
        let request = {
            let pool = Arc::clone(&pool);
            let upstream_id = upstream_id.clone();
            tokio::spawn(async move {
                pool.send_host_code_action_resolve(
                    &BridgeServerConfig::default(),
                    CodeAction {
                        title: "old".into(),
                        ..Default::default()
                    },
                    envelope,
                    caps_resolve(),
                    Some(upstream_id),
                    &|uri| {
                        let mut snapshot = super::super::test_helpers::resolve_host_snapshot(uri)?;
                        snapshot.text = Arc::from("local x = 2");
                        snapshot.revision.content_version = 2;
                        Some(snapshot)
                    },
                )
                .await
            })
        };
        let downstream_id = wait_for_sent_request(&handle, &upstream_id).await;
        let docs = pool.host_documents().await;
        assert_eq!(
            docs[host_uri.as_str()][&key].content_version,
            Some(2),
            "host action resolve must synchronize its snapshot before enqueue"
        );
        drop(docs);
        let _ = handle.router().route(json!({
            "jsonrpc": "2.0", "id": downstream_id.as_i64(), "result": {"title": "resolved"}
        }));
        assert!(request.await.unwrap().title.starts_with("resolved"));
    }

    fn range(start_line: u32, end_line: u32) -> Range {
        Range {
            start: Position {
                line: start_line,
                character: 0,
            },
            end: Position {
                line: end_line,
                character: 5,
            },
        }
    }

    fn diagnostic_at(line: u32) -> Diagnostic {
        Diagnostic {
            range: range(line, line),
            message: "unused import".to_string(),
            code: Some(tower_lsp_server::ls_types::NumberOrString::String(
                "F401".to_string(),
            )),
            data: Some(json!({"fix": "remove"})),
            ..Diagnostic::default()
        }
    }

    // ==========================================================================
    // Request builder
    // ==========================================================================

    #[test]
    fn code_action_request_translates_range_and_diagnostics() {
        // Host line 5, region starts at line 3 → virtual line 2.
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let context = CodeActionContext {
            diagnostics: vec![diagnostic_at(5)],
            only: Some(vec![CodeActionKind::SOURCE_ORGANIZE_IMPORTS]),
            trigger_kind: Some(CodeActionTriggerKind::INVOKED),
        };
        let request = build_code_action_request(
            &virtual_uri,
            range(5, 5),
            context,
            &RegionOffset::new(3, 0),
            Position {
                line: 13,
                character: 0,
            },
            RequestId::new(1),
            None,
        );

        assert_uses_virtual_uri(&request, "lua");
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["params"]["range"]["start"]["line"], 2);
        let diag = &json["params"]["context"]["diagnostics"][0];
        assert_eq!(diag["range"]["start"]["line"], 2);
        // Identity fields must survive byte-identical for downstream matching.
        assert_eq!(diag["code"], "F401");
        assert_eq!(diag["data"], json!({"fix": "remove"}));
        // `only` + `triggerKind` pass through.
        assert_eq!(
            json["params"]["context"]["only"][0],
            "source.organizeImports"
        );
        assert_eq!(json["params"]["context"]["triggerKind"], 1);
    }

    /// A diagnostic a server published through a prepared document comes
    /// back in a code action request with the range it published: servers
    /// match their quick fixes by range.
    #[test]
    fn a_prepared_documents_diagnostics_reach_its_server_as_it_published_them() {
        use super::super::super::protocol::{VirtualLayout, apply_prepare_result};
        let virtual_text = "  local x = 1\n  return x\n";
        let answer = serde_json::from_value(json!({"segments": [{"type": "content", "changes": [
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""},
            {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}, "newText": ""}
        ]}]}))
        .unwrap();
        let prepared = apply_prepare_result(
            virtual_text,
            &VirtualLayout::single(virtual_text),
            Some(answer),
        )
        .unwrap();
        let offset = RegionOffset::new(3, 0).with_prepared(prepared.map);
        // Published over P's (1, 0)-(1, 6), `return`, at a dedented line's
        // start.
        let mut published = Range {
            start: Position::new(1, 0),
            end: Position::new(1, 6),
        };
        translate_virtual_range_to_host(&mut published, &offset);
        assert_eq!(
            (published.start, published.end),
            (Position::new(4, 2), Position::new(4, 8))
        );
        let context = CodeActionContext {
            diagnostics: vec![Diagnostic {
                range: published,
                ..diagnostic_at(4)
            }],
            only: None,
            trigger_kind: None,
        };
        let request = build_code_action_request(
            &VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0"),
            published,
            context,
            &offset,
            Position::new(5, 0),
            RequestId::new(1),
            None,
        );
        let json = serde_json::to_value(&request).unwrap();
        let expected =
            json!({"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 6}});
        assert_eq!(json["params"]["range"], expected);
        assert_eq!(
            json["params"]["context"]["diagnostics"][0]["range"],
            expected
        );
    }

    #[test]
    fn code_action_request_drops_diagnostic_straddling_region_end() {
        // A diagnostic that starts in-region but ends past the region end
        // would translate to a virtual end beyond the virtual document — the
        // whole range must fit the region, so it's dropped.
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let straddling = Diagnostic {
            range: Range {
                start: Position {
                    line: 5,
                    character: 0,
                },
                end: Position {
                    line: 14,
                    character: 0,
                },
            },
            ..Diagnostic::default()
        };
        let context = CodeActionContext {
            diagnostics: vec![straddling],
            ..CodeActionContext::default()
        };
        let request = build_code_action_request(
            &virtual_uri,
            range(5, 5),
            context,
            &RegionOffset::new(3, 0),
            Position {
                line: 13,
                character: 0,
            },
            RequestId::new(1),
            None,
        );

        let json = serde_json::to_value(&request).unwrap();
        assert!(
            json["params"]["context"]["diagnostics"]
                .as_array()
                .unwrap()
                .is_empty(),
            "a diagnostic ending past the region end must be dropped"
        );
    }

    #[test]
    fn code_action_request_drops_out_of_region_diagnostics() {
        // A diagnostic above the region clamps to virtual (0,0) and could
        // false-match a different diagnostic at the top of the virtual
        // document; one below the (region-clamped) request range lands past
        // the virtual document's end — both must be dropped, not clamped.
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let context = CodeActionContext {
            diagnostics: vec![diagnostic_at(0), diagnostic_at(5), diagnostic_at(40)],
            ..CodeActionContext::default()
        };
        let request = build_code_action_request(
            &virtual_uri,
            range(5, 5),
            context,
            &RegionOffset::new(3, 0),
            // Region spans host lines 3..13; line-5 diagnostic is in, line-40 is out.
            Position {
                line: 13,
                character: 0,
            },
            RequestId::new(1),
            None,
        );

        let json = serde_json::to_value(&request).unwrap();
        let diags = json["params"]["context"]["diagnostics"].as_array().unwrap();
        assert_eq!(
            diags.len(),
            1,
            "diagnostics above and below the region must be dropped"
        );
        assert_eq!(diags[0]["range"]["start"]["line"], 2, "5 - region start 3");
    }

    #[test]
    fn code_action_request_keeps_in_region_diagnostic_for_cursor_request() {
        // A zero-length (cursor) request: a diagnostic exactly at the cursor
        // is in-region and must survive — the region span, not the request
        // range end, bounds the filter.
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let cursor = Position {
            line: 5,
            character: 3,
        };
        let context = CodeActionContext {
            diagnostics: vec![Diagnostic {
                range: Range {
                    start: cursor,
                    end: cursor,
                },
                ..Diagnostic::default()
            }],
            ..CodeActionContext::default()
        };
        let request = build_code_action_request(
            &virtual_uri,
            Range {
                start: cursor,
                end: cursor,
            },
            context,
            &RegionOffset::new(3, 0),
            Position {
                line: 13,
                character: 0,
            },
            RequestId::new(1),
            None,
        );

        let json = serde_json::to_value(&request).unwrap();
        let diags = json["params"]["context"]["diagnostics"].as_array().unwrap();
        assert_eq!(diags.len(), 1, "the cursor diagnostic must survive");
        assert_eq!(diags[0]["range"]["start"]["line"], 2, "5 - region start 3");
    }

    #[test]
    fn code_action_request_carries_work_done_token() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_code_action_request(
            &virtual_uri,
            range(5, 5),
            CodeActionContext::default(),
            &RegionOffset::new(3, 0),
            Position {
                line: 13,
                character: 0,
            },
            test_request_id(),
            Some(NumberOrString::String("wd-1".to_string())),
        );
        assert_eq!(
            serde_json::to_value(&request).unwrap()["params"]["workDoneToken"],
            "wd-1"
        );
    }

    // ==========================================================================
    // Response transform
    // ==========================================================================

    /// Caps WITHOUT data/resolve support: lazy actions are disabled and kept
    /// actions have their `data` stripped (no routing envelope).
    fn caps(disabled_support: bool) -> UpstreamCodeActionCaps {
        UpstreamCodeActionCaps {
            disabled_support,
            is_preferred_support: true,
            data_support: false,
            resolve_edit_support: false,
        }
    }

    /// Caps WITH data + resolve support: actions carrying `data` are kept and
    /// wrapped in the routing envelope.
    fn caps_resolve() -> UpstreamCodeActionCaps {
        UpstreamCodeActionCaps {
            disabled_support: true,
            is_preferred_support: true,
            data_support: true,
            resolve_edit_support: true,
        }
    }

    /// The full sync response transform (parse + bridge policy), matching the
    /// production virt-layer path minus the async eager-resolve step.
    /// Assumes the origin server does NOT advertise resolve (title-only lazy
    /// actions drop); use [`transform_server_resolves`] for the resolve case.
    fn transform(
        result: serde_json::Value,
        upstream_caps: UpstreamCodeActionCaps,
    ) -> Option<CodeActionResponse> {
        transform_impl(result, upstream_caps, false)
    }

    /// Like [`transform`] but with the origin server advertising resolve, so a
    /// title-only action is a resolvable lazy action rather than a no-op.
    fn transform_server_resolves(
        result: serde_json::Value,
        upstream_caps: UpstreamCodeActionCaps,
    ) -> Option<CodeActionResponse> {
        transform_impl(result, upstream_caps, true)
    }

    fn transform_impl(
        result: serde_json::Value,
        upstream_caps: UpstreamCodeActionCaps,
        server_resolves: bool,
    ) -> Option<CodeActionResponse> {
        transform_impl_with_offset(
            result,
            upstream_caps,
            server_resolves,
            RegionOffset::new(10, 0),
        )
    }

    fn transform_impl_with_offset(
        result: serde_json::Value,
        upstream_caps: UpstreamCodeActionCaps,
        server_resolves: bool,
        offset: RegionOffset,
    ) -> Option<CodeActionResponse> {
        let host_uri = make_host_uri();
        let virtual_uri = make_virtual_uri_string();
        let actions = parse_code_action_response_raw(json!({
            "jsonrpc": "2.0", "id": 42, "result": result
        }))?;
        let virt = VirtLayerContext {
            request_virtual_uri: &virtual_uri,
            host_uri: &host_uri,
            offset: &offset,
            // Generous end: these tests exercise the envelope/title/cross-region
            // policy, not the region-bounds guard (which has its own test), so
            // the region-end must not reject their in-region edits.
            region_end: Position {
                line: u32::MAX,
                character: u32::MAX,
            },
            region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            injection_language: "lua",
            host_uri_string: "file:///test.md",
            server_name: "ruff",
            incarnation: Some(1),
            content_version: Some(0),
            held_generation: None,
        };
        Some(bridge_code_actions(
            actions,
            &test_key(),
            "file:///test.md",
            upstream_caps,
            server_resolves,
            Some(&virt),
            None,
        ))
    }

    fn edit_carrying_action(title: &str) -> serde_json::Value {
        json!({
            "title": title,
            "kind": "quickfix",
            "edit": {
                "changes": {
                    make_virtual_uri_string(): [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 5 }
                        },
                        "newText": "fixed"
                    }]
                }
            }
        })
    }

    #[test]
    fn null_result_returns_none() {
        assert!(transform(serde_json::Value::Null, caps(true)).is_none());
    }

    #[test]
    fn malformed_action_is_skipped_not_fatal() {
        // One malformed item (no title) must not nuke the whole server
        // response — the valid action survives.
        let actions = transform(
            json!([
                { "kind": "quickfix" },
                edit_carrying_action("Remove unused import")
            ]),
            caps(true),
        )
        .unwrap();
        assert_eq!(actions.len(), 1, "valid action must survive: {actions:?}");
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(action.title, "Remove unused import — ruff");
    }

    #[test]
    fn edit_carrying_action_is_translated_and_suffixed() {
        let actions = transform(
            json!([edit_carrying_action("Remove unused import")]),
            caps(true),
        )
        .unwrap();

        assert_eq!(actions.len(), 1);
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(action.title, "Remove unused import — ruff");
        assert!(action.disabled.is_none());
        let changes = action.edit.as_ref().unwrap().changes.as_ref().unwrap();
        let edits = changes
            .get(&make_host_uri())
            .expect("edit must be re-keyed to the host URI");
        assert_eq!(edits[0].range.start.line, 10, "0 + region offset 10");
    }

    #[test]
    fn action_diagnostics_are_translated_back_to_host() {
        let mut action = edit_carrying_action("Fix");
        action["diagnostics"] = json!([{
            "range": {
                "start": { "line": 2, "character": 0 },
                "end": { "line": 2, "character": 5 }
            },
            "message": "unused"
        }]);
        let actions = transform(json!([action]), caps(true)).unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(
            action.diagnostics.as_ref().unwrap()[0].range.start.line,
            12,
            "2 + region offset 10"
        );
    }

    #[test]
    fn bare_command_is_surfaced_with_a_routed_name() {
        use crate::lsp::bridge::decode_command;
        let actions = transform(
            json!([{ "title": "Run organize imports", "command": "ruff.organizeImports" }]),
            caps(true),
        )
        .unwrap();

        let CodeActionOrCommand::Command(command) = &actions[0] else {
            panic!("Expected an executable Command");
        };
        assert_eq!(command.title, "Run organize imports — ruff");
        // The command name encodes the CONNECTION so executeCommand routes back
        // to it; arguments (none here) stay verbatim.
        let route = decode_command(&command.command).expect("routed name");
        assert_eq!(route.key, test_key());
        assert_eq!(route.command, "ruff.organizeImports");
    }

    #[test]
    fn bare_command_is_surfaced_even_without_disabled_support() {
        // A command is executable, not disabled, so disabledSupport is
        // irrelevant — it must still be surfaced.
        let actions = transform(
            json!([{ "title": "Run organize imports", "command": "ruff.organizeImports" }]),
            caps(false),
        )
        .unwrap();
        assert!(matches!(actions[0], CodeActionOrCommand::Command(_)));
    }

    #[test]
    fn edit_command_action_keeps_both_with_a_routed_command() {
        use crate::lsp::bridge::decode_command;
        let mut action = edit_carrying_action("Fix all");
        action["command"] = json!({ "title": "post", "command": "ruff.postFix" });
        let actions = transform(json!([action]), caps(true)).unwrap();

        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(action.title, "Fix all — ruff");
        // The client applies the (translated) edit, then executes the routed
        // command — both halves survive.
        assert!(action.edit.is_some(), "the translated edit is kept");
        let route = decode_command(&action.command.as_ref().unwrap().command).expect("routed name");
        assert_eq!(route.key, test_key());
        assert_eq!(route.command, "ruff.postFix");
    }

    #[test]
    fn lazy_data_only_action_is_disabled() {
        // Server resolves but the client can't envelope (no data/resolve
        // support); the sync path disables it (eager-resolve covers prod).
        let actions = transform_server_resolves(
            json!([{ "title": "Lazy fix", "data": { "id": 7 } }]),
            caps(true),
        )
        .unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(action.disabled.as_ref().unwrap().reason, REASON_RESOLVE);
        assert!(action.data.is_none());
    }

    #[test]
    fn kept_action_strips_untranslated_data() {
        let mut action = edit_carrying_action("Fix");
        action["data"] = json!({ "virtualUri": make_virtual_uri_string() });
        let actions = transform(json!([action]), caps(true)).unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert!(action.edit.is_some(), "edit must survive");
        assert!(
            action.data.is_none(),
            "for a client without data/resolve support the untranslated data \
             is stripped (the routing envelope is only added for envelope-capable \
             clients — see edit_carrying_action_with_data_is_enveloped_not_stripped)"
        );
    }

    #[test]
    fn is_preferred_stripped_without_client_support() {
        let mut action = edit_carrying_action("Fix");
        action["isPreferred"] = json!(true);
        let no_pref = UpstreamCodeActionCaps {
            disabled_support: true,
            is_preferred_support: false,
            data_support: false,
            resolve_edit_support: false,
        };
        let actions = transform(json!([action.clone()]), no_pref).unwrap();
        let CodeActionOrCommand::CodeAction(bridged) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(
            bridged.is_preferred, None,
            "isPreferred must not reach a client without isPreferredSupport"
        );

        // With support it passes through.
        let actions = transform(json!([action]), caps(true)).unwrap();
        let CodeActionOrCommand::CodeAction(bridged) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(bridged.is_preferred, Some(true));
    }

    #[test]
    fn server_disabled_command_action_keeps_server_reason() {
        let actions = transform(
            json!([{
                "title": "Not here",
                "command": { "title": "x", "command": "mock.x" },
                "disabled": { "reason": "wrong scope" },
                "isPreferred": true
            }]),
            caps(true),
        )
        .unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(
            action.disabled.as_ref().unwrap().reason,
            "wrong scope",
            "the server's own disabled reason must not be overwritten"
        );
        assert_eq!(
            action.is_preferred, None,
            "a disabled action must not steer auto-fix"
        );
    }

    #[test]
    fn server_disabled_action_diagnostics_are_translated_to_host() {
        // A disabled action can still carry diagnostics; on the virt layer
        // those are in virtual coordinates and must reach the client in host
        // coordinates even though the action short-circuits the policy.
        let actions = transform(
            json!([{
                "title": "Not here",
                "disabled": { "reason": "wrong scope" },
                "diagnostics": [{
                    "range": {
                        "start": { "line": 2, "character": 0 },
                        "end": { "line": 2, "character": 5 }
                    },
                    "message": "unused"
                }]
            }]),
            caps(true),
        )
        .unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(
            action.diagnostics.as_ref().unwrap()[0].range.start.line,
            12,
            "2 + region offset 10 — disabled actions get translated too"
        );
        assert_eq!(action.disabled.as_ref().unwrap().reason, "wrong scope");
    }

    #[test]
    fn payloadless_action_is_dropped() {
        // No edit, no command, no data, not server-disabled: selecting it can
        // do nothing, so it must not clutter the menu.
        let actions = transform(json!([{ "title": "Ghost" }]), caps(true)).unwrap();
        assert!(actions.is_empty(), "got: {actions:?}");
    }

    #[test]
    fn unrepresentable_edit_disables_the_action() {
        // A file op on the virtual URI makes the edit unrepresentable in host
        // coordinates (see workspace_edit.rs); the whole action is disabled
        // and the edit stripped.
        let action = json!({
            "title": "Extract to new file",
            "edit": {
                "documentChanges": [
                    { "kind": "create", "uri": make_virtual_uri_string() }
                ]
            }
        });
        let actions = transform(json!([action]), caps(true)).unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(
            action.disabled.as_ref().unwrap().reason,
            REASON_CROSS_REGION
        );
        assert!(action.edit.is_none(), "untranslated edit must not leak");
    }

    #[test]
    fn empty_edit_is_disabled_as_unresolvable_not_cross_region() {
        // An edit that ends up empty (an empty `TextEdit[]` on the request's OWN
        // region — not foreign, not a file op) is a "could not be resolved to an
        // applicable edit" outcome, so it disables with REASON_RESOLVE. Using
        // REASON_CROSS_REGION here (the pre-fix behavior) would misleadingly
        // claim a host-representation problem where none exists (#615 item 1).
        let action = json!({
            "title": "Organize imports",
            "edit": { "changes": { make_virtual_uri_string(): [] } }
        });
        let actions = transform(json!([action]), caps(true)).unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(
            action.disabled.as_ref().unwrap().reason,
            REASON_RESOLVE,
            "empty edit must disable as unresolvable, not cross-region"
        );
        assert!(action.edit.is_none(), "unusable edit must not leak");
    }

    #[test]
    fn prefix_breaking_edit_disables_the_action() {
        // A blockquote region (`> ` prefix, width 2, on every line): a
        // multi-line replacement's host range contains the interior lines'
        // prefixes, but its newText carries none, and this offset does not
        // tell what they say. The action must be
        // disabled with the prefix-specific reason, not applied.
        let action = json!({
            "title": "Organize imports",
            "edit": { "changes": { make_virtual_uri_string(): [{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 1, "character": 3 }
                },
                "newText": "import a\nimport b"
            }] } }
        });
        let actions = transform_impl_with_offset(
            json!([action]),
            caps(true),
            false,
            RegionOffset::with_per_line_offsets(10, vec![2, 2]),
        )
        .unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(
            action.disabled.as_ref().unwrap().reason,
            REASON_PREFIXED_REGION
        );
        assert!(action.edit.is_none(), "prefix-breaking edit must not leak");
    }

    #[test]
    fn unrepresentable_edit_drops_action_without_disabled_support() {
        let action = json!({
            "title": "Extract to new file",
            "edit": {
                "documentChanges": [
                    { "kind": "create", "uri": make_virtual_uri_string() }
                ]
            }
        });
        let actions = transform(json!([action]), caps(false)).unwrap();
        assert!(actions.is_empty());
    }

    #[test]
    fn server_disabled_action_dropped_without_disabled_support() {
        let actions = transform(
            json!([{ "title": "Not applicable here", "disabled": { "reason": "wrong scope" } }]),
            caps(false),
        )
        .unwrap();
        assert!(actions.is_empty());
    }

    #[test]
    fn host_layer_policy_keeps_edit_uris_and_ranges_untranslated() {
        // Host layer (virt = None): real URIs/coordinates, no translation —
        // but the suffix and command policy still apply (and versions are
        // nulled, pinned separately by host_layer_edit_versions_are_stripped).
        let actions: Vec<CodeActionOrCommand> = serde_json::from_value(json!([
            {
                "title": "Sort imports",
                "edit": {
                    "changes": {
                        "file:///test.md": [{
                            "range": {
                                "start": { "line": 50, "character": 0 },
                                "end": { "line": 50, "character": 5 }
                            },
                            "newText": "sorted"
                        }]
                    }
                }
            },
            { "title": "Run linter", "command": "lint.run" }
        ]))
        .unwrap();

        let bridged = bridge_code_actions(
            actions,
            &ConnectionKey::new("marksman", None),
            "file:///test.md",
            caps(true),
            false,
            None,
            None,
        );
        assert_eq!(bridged.len(), 2);
        let CodeActionOrCommand::CodeAction(action) = &bridged[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(action.title, "Sort imports — marksman");
        let changes = action.edit.as_ref().unwrap().changes.as_ref().unwrap();
        let edits = changes.get(&make_host_uri()).unwrap();
        assert_eq!(edits[0].range.start.line, 50, "host edits stay verbatim");
        // The bare command is surfaced executable (host layer routes back to
        // the host server, whose arguments reference the real URI).
        let CodeActionOrCommand::Command(command) = &bridged[1] else {
            panic!("Expected an executable Command");
        };
        assert_eq!(command.title, "Run linter — marksman");
        let route = crate::lsp::bridge::decode_command(&command.command).expect("routed name");
        assert_eq!(route.key, ConnectionKey::new("marksman", None));
        assert_eq!(route.command, "lint.run");
    }

    #[test]
    fn host_lazy_action_is_enveloped_for_host_resolve_when_server_resolves() {
        // A data-carrying host lazy action + a host server advertising resolve +
        // an envelope-capable client → enveloped with `host_layer = true` so its
        // resolve routes back to the host server, NOT disabled (#627).
        let actions: Vec<CodeActionOrCommand> =
            serde_json::from_value(json!([{ "title": "Organize imports", "data": { "id": 1 } }]))
                .unwrap();
        let bridged = bridge_code_actions(
            actions,
            &ConnectionKey::new("marksman", None),
            "file:///test.md",
            caps_resolve(),
            true, // host server advertises codeAction/resolve
            None, // host layer
            Some(HostRevision {
                incarnation: 1,
                content_version: 0,
            }),
        );
        assert_eq!(bridged.len(), 1);
        let CodeActionOrCommand::CodeAction(action) = &bridged[0] else {
            panic!("Expected CodeAction");
        };
        assert!(
            action.disabled.is_none(),
            "a resolvable host lazy action must be enveloped, not disabled"
        );
        assert_eq!(action.title, "Organize imports — marksman");
        let env = extract_code_action_envelope(action).expect("host envelope present");
        assert!(
            env.host_layer,
            "host_layer must be set for host-resolve routing"
        );
        assert_eq!(env.origin, "marksman");
        assert_eq!(env.host_uri, "file:///test.md");
        assert_eq!(
            env.incarnation,
            Some(1),
            "the host lifetime the actions were computed under rides in the envelope"
        );
        assert_eq!(env.original_title, "Organize imports");
    }

    #[test]
    fn host_lazy_action_is_disabled_when_host_server_does_not_resolve() {
        // Same action, but the host server does NOT advertise resolve → the
        // bridge can't complete it, so it is disabled (pre-#627 behavior).
        let actions: Vec<CodeActionOrCommand> =
            serde_json::from_value(json!([{ "title": "Organize imports", "data": { "id": 1 } }]))
                .unwrap();
        let bridged = bridge_code_actions(
            actions,
            &ConnectionKey::new("marksman", None),
            "file:///test.md",
            caps_resolve(),
            false, // host server does NOT advertise resolve
            None,
            None,
        );
        let CodeActionOrCommand::CodeAction(action) = &bridged[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(action.disabled.as_ref().unwrap().reason, REASON_RESOLVE);
        assert!(extract_code_action_envelope(action).is_none());
    }

    #[test]
    fn envelope_without_host_layer_field_defaults_to_virt() {
        // Backward compat: an envelope serialized before the field existed must
        // deserialize as a virt-layer envelope (host_layer = false).
        let env: CodeActionEnvelope = serde_json::from_value(json!({
            "origin": "ruff",
            "host_uri": "file:///x.md",
            "region_id": "REGION",
            "injection_language": "python",
            "offset": { "line": 0, "column": 0 },
            "original_title": "t",
            "inner": null
        }))
        .expect("deserializes without host_layer");
        assert!(!env.host_layer);
    }

    #[test]
    fn title_only_host_lazy_action_is_enveloped_when_server_resolves() {
        // #615 item 2: a TITLE-ONLY host action (no data/edit/command) from a
        // host server advertising resolve is a resolvable lazy action —
        // enveloped for host-resolve routing, not dropped as clutter.
        let actions: Vec<CodeActionOrCommand> =
            serde_json::from_value(json!([{ "title": "Fix all" }])).unwrap();
        let bridged = bridge_code_actions(
            actions,
            &ConnectionKey::new("marksman", None),
            "file:///test.md",
            caps_resolve(),
            true,
            None,
            None,
        );
        assert_eq!(bridged.len(), 1);
        let CodeActionOrCommand::CodeAction(action) = &bridged[0] else {
            panic!("Expected CodeAction");
        };
        assert!(action.disabled.is_none(), "must be enveloped, not disabled");
        let env = extract_code_action_envelope(action).expect("host envelope present");
        assert!(env.host_layer);
        assert_eq!(env.original_title, "Fix all");
    }

    #[test]
    fn title_only_host_action_is_dropped_when_server_does_not_resolve() {
        // When the host server does not advertise `codeAction/resolve`, a
        // title-only host action can never do anything, so it is dropped (not
        // surfaced as menu clutter).
        let actions: Vec<CodeActionOrCommand> =
            serde_json::from_value(json!([{ "title": "Fix all" }])).unwrap();
        let bridged = bridge_code_actions(
            actions,
            &ConnectionKey::new("marksman", None),
            "file:///test.md",
            caps_resolve(),
            false,
            None,
            None,
        );
        assert!(
            bridged.is_empty(),
            "a title-only non-resolvable host action is dropped"
        );
    }

    // ==========================================================================
    // PR 4: envelope + codeAction/resolve
    // ==========================================================================

    #[test]
    fn lazy_action_is_enveloped_for_resolve_capable_client() {
        // With data+resolve support (client) AND a resolve-capable server, a
        // lazy (data-only) action is kept and its `data` wrapped in the
        // routing envelope instead of being disabled.
        let actions = transform_server_resolves(
            json!([{ "title": "Lazy fix", "data": { "id": 7 } }]),
            caps_resolve(),
        )
        .unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert!(action.disabled.is_none(), "lazy action must be kept");
        assert_eq!(action.title, "Lazy fix — ruff", "suffix still applies");
        let envelope = extract_code_action_envelope(action).expect("envelope present");
        assert_eq!(envelope.origin, "ruff");
        assert_eq!(envelope.region_id, "01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(envelope.injection_language, "lua");
        assert_eq!(
            envelope.original_title, "Lazy fix",
            "the UNSUFFIXED title is stored for resolve-time restore"
        );
        assert_eq!(envelope.inner, Some(json!({ "id": 7 })));
        assert_eq!(envelope.offset.line, 10);
    }

    #[test]
    fn title_only_action_is_lazy_when_server_resolves() {
        // LSP 3.18: a lazy action may be title-only (no data) when the origin
        // server advertises resolve — it must be enveloped, not dropped.
        let actions = transform_server_resolves(
            json!([{ "title": "Lazy organize imports" }]),
            caps_resolve(),
        )
        .unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction, got: {actions:?}");
        };
        let envelope = extract_code_action_envelope(action).expect("envelope present");
        assert_eq!(envelope.origin, "ruff");
        assert_eq!(
            envelope.inner, None,
            "a title-only action has no inner data"
        );
        assert_eq!(envelope.original_title, "Lazy organize imports");
    }

    #[test]
    fn title_only_action_is_dropped_when_server_cannot_resolve() {
        // Same shape, but the server does NOT advertise resolve → the action
        // is a no-op and must be dropped, not enveloped.
        let actions = transform(json!([{ "title": "Ghost" }]), caps_resolve()).unwrap();
        assert!(actions.is_empty(), "got: {actions:?}");
    }

    #[test]
    fn data_only_action_dropped_when_server_cannot_resolve() {
        // A data-carrying action from a server that does NOT advertise resolve
        // can never be resolved (data is only the resolve round-trip payload),
        // so it must be dropped, not enveloped forever.
        let actions = transform(
            json!([{ "title": "Lazy fix", "data": { "id": 7 } }]),
            caps_resolve(),
        )
        .unwrap();
        assert!(actions.is_empty(), "got: {actions:?}");
    }

    #[test]
    fn workspace_edit_is_empty_detects_no_edits() {
        assert!(workspace_edit_is_empty(&WorkspaceEdit::default()));
        assert!(workspace_edit_is_empty(&WorkspaceEdit {
            changes: Some(Default::default()),
            ..Default::default()
        }));
        // A changes map whose only value is an empty TextEdit[] is still empty.
        let vacuous: WorkspaceEdit = serde_json::from_value(json!({
            "changes": { "file:///x.lua": [] }
        }))
        .unwrap();
        assert!(
            workspace_edit_is_empty(&vacuous),
            "a changes map of empty edit vectors is a no-op"
        );
        // A non-empty changes map is not empty.
        let edit: WorkspaceEdit = serde_json::from_value(json!({
            "changes": { "file:///x.lua": [{
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                "newText": "y"
            }] }
        }))
        .unwrap();
        assert!(!workspace_edit_is_empty(&edit));
    }

    #[test]
    fn workspace_edit_touches_foreign_region_detects_other_virtual_uris() {
        let host_uri = make_host_uri();
        let own = VirtualDocumentUri::new(&host_uri, "lua", "region-0").to_uri_string();
        let other = VirtualDocumentUri::new(&host_uri, "lua", "region-1").to_uri_string();

        // Own region + a real file: not foreign.
        let clean: WorkspaceEdit = serde_json::from_value(json!({
            "changes": {
                own.clone(): [{ "range": {"start": {"line":0,"character":0}, "end": {"line":0,"character":1}}, "newText": "y" }],
                "file:///real.lua": []
            }
        }))
        .unwrap();
        assert!(!workspace_edit_touches_foreign_region(&clean, &own));

        // A different region's virtual URI carrying a REAL edit is foreign.
        let cross: WorkspaceEdit = serde_json::from_value(json!({
            "changes": {
                own.clone(): [],
                other.clone(): [{ "range": {"start": {"line":0,"character":0}, "end": {"line":0,"character":1}}, "newText": "z" }]
            }
        }))
        .unwrap();
        assert!(workspace_edit_touches_foreign_region(&cross, &own));

        // A foreign key carrying ZERO edits is a vacuous no-op — the transform
        // strips it cleanly — so a mix of a real own-region edit and an EMPTY
        // foreign entry is NOT cross-region (the action must not be rejected).
        let mixed: WorkspaceEdit = serde_json::from_value(json!({
            "changes": {
                own.clone(): [{ "range": {"start": {"line":0,"character":0}, "end": {"line":0,"character":1}}, "newText": "y" }],
                other: []
            }
        }))
        .unwrap();
        assert!(!workspace_edit_touches_foreign_region(&mixed, &own));
    }

    #[test]
    fn lazy_action_not_enveloped_when_resolve_support_lacks_edit() {
        // dataSupport is on but resolveSupport does NOT advertise "edit" — the
        // client cannot materialize the edit lazily, so the action must not be
        // handed out enveloped; it's disabled (an eager-resolve pass covers the
        // real request path).
        let no_edit_resolve = UpstreamCodeActionCaps {
            disabled_support: true,
            is_preferred_support: true,
            data_support: true,
            resolve_edit_support: false,
        };
        let actions = transform_server_resolves(
            json!([{ "title": "Lazy fix", "data": { "id": 7 } }]),
            no_edit_resolve,
        )
        .unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert_eq!(
            action.disabled.as_ref().unwrap().reason,
            REASON_RESOLVE,
            "a client that can't resolve `edit` must not receive an envelope"
        );
    }

    #[test]
    fn edit_carrying_action_with_data_is_stripped_not_enveloped() {
        // An edit+data action keeps the host-translated edit but has its data
        // STRIPPED, never enveloped: the edit is already complete, and
        // forwarding a resolve would send the host-coordinate edit back to a
        // server expecting virtual coordinates (no inverse edit transform).
        let mut action = edit_carrying_action("Fix");
        action["data"] = json!({ "server": "state" });
        let actions = transform(json!([action]), caps_resolve()).unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        let changes = action.edit.as_ref().unwrap().changes.as_ref().unwrap();
        assert_eq!(
            changes.get(&make_host_uri()).unwrap()[0].range.start.line,
            10,
            "edit still host-translated"
        );
        assert!(
            action.data.is_none(),
            "an edit-carrying action's data must be stripped, not enveloped: {action:?}"
        );
    }

    #[test]
    fn dataless_action_is_not_enveloped() {
        // An edit-only action has nothing to resolve; no envelope is attached.
        let actions = transform(json!([edit_carrying_action("Fix")]), caps_resolve()).unwrap();
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("Expected CodeAction");
        };
        assert!(
            action.data.is_none(),
            "an action with no data needs no routing envelope"
        );
    }

    // -- envelope round-trip -------------------------------------------------

    fn envelope_ctx_for_test<'a>(offset: &'a RegionOffset) -> CodeActionEnvelopeContext<'a> {
        CodeActionEnvelopeContext {
            server_name: "ruff",
            host_uri: "file:///test.md",
            region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            injection_language: "lua",
            offset,
            incarnation: Some(1),
            content_version: None,
            held_generation: None,
        }
    }

    #[test]
    fn strip_restores_data_and_captures_original_title() {
        let offset = RegionOffset::new(3, 0);
        let mut action = CodeAction {
            title: "Organize imports".to_string(),
            data: Some(json!({ "kind": "organize" })),
            ..CodeAction::default()
        };
        envelope_action_data(&mut action, &envelope_ctx_for_test(&offset));
        // Suffix happens after enveloping in production; simulate it.
        action.title = suffix_title(action.title, "ruff");

        let envelope = strip_code_action_envelope(&mut action).expect("envelope present");
        assert_eq!(
            action.data,
            Some(json!({ "kind": "organize" })),
            "strip restores the downstream's original data"
        );
        assert_eq!(
            envelope.original_title, "Organize imports",
            "the pre-suffix title is preserved for downstream title matching"
        );
        // strip moves `inner` back into `action.data` (asserted above), so the
        // returned envelope's own `inner` is drained — matching the code_lens
        // strip contract.
        assert_eq!(envelope.inner, None);
    }

    #[test]
    fn re_envelope_round_trips_after_strip() {
        let offset = RegionOffset::new(3, 0);
        let mut action = CodeAction {
            title: "Fix".to_string(),
            data: Some(json!({ "id": 1 })),
            ..CodeAction::default()
        };
        envelope_action_data(&mut action, &envelope_ctx_for_test(&offset));
        // The full envelope before the round-trip; strip drains inner into
        // action.data and re_envelope must restore every field identically.
        let original = extract_code_action_envelope(&action).expect("enveloped");
        let envelope = strip_code_action_envelope(&mut action).expect("envelope");
        re_envelope_action(&mut action, &envelope);
        let extracted = extract_code_action_envelope(&action).expect("re-enveloped");
        assert_eq!(
            extracted, original,
            "re-envelope must preserve EVERY field (a dropped field would leak here)"
        );
    }

    #[test]
    fn strip_leaves_non_envelope_data_intact() {
        // The mutating strip must not touch a non-envelope `data` (mirrors the
        // code_lens strip contract); only `extract`/`dispatch` cover it otherwise.
        let mut action = CodeAction {
            title: "x".to_string(),
            data: Some(json!({ "custom": true })),
            ..CodeAction::default()
        };
        assert!(strip_code_action_envelope(&mut action).is_none());
        assert_eq!(
            action.data,
            Some(json!({ "custom": true })),
            "non-envelope data must survive a strip attempt untouched"
        );
    }

    #[test]
    fn extract_returns_none_for_non_envelope_data() {
        let action = CodeAction {
            title: "x".to_string(),
            data: Some(json!({ "custom": true })),
            ..CodeAction::default()
        };
        assert!(extract_code_action_envelope(&action).is_none());
    }

    // -- host resolve finalization -------------------------------------------

    #[test]
    fn host_layer_edit_versions_are_stripped() {
        // Host-layer edits are verbatim EXCEPT versions: the downstream's
        // document versions live in the bridge's version space (its own
        // didOpen counter), so relaying them verbatim makes version-checking
        // editors (Neovim) skip the edit as stale.
        let actions: Vec<CodeActionOrCommand> = serde_json::from_value(json!([
            {
                "title": "Sort imports",
                "edit": {
                    "documentChanges": [{
                        "textDocument": { "uri": "file:///test.md", "version": 2 },
                        "edits": [{
                            "range": {
                                "start": { "line": 50, "character": 0 },
                                "end": { "line": 50, "character": 5 }
                            },
                            "newText": "sorted"
                        }]
                    }]
                }
            }
        ]))
        .unwrap();

        let bridged = bridge_code_actions(
            actions,
            &ConnectionKey::new("marksman", None),
            "file:///test.md",
            caps(true),
            false,
            None,
            None,
        );
        let CodeActionOrCommand::CodeAction(action) = &bridged[0] else {
            panic!("Expected CodeAction");
        };
        match action.edit.as_ref().unwrap().document_changes.as_ref() {
            Some(DocumentChanges::Edits(edits)) => {
                assert_eq!(
                    edits[0].text_document.version, None,
                    "bridge-local version must not reach the editor"
                );
            }
            other => panic!("Expected Edits variant, got {other:?}"),
        }
    }

    #[test]
    fn strict_translate_strips_bridge_local_versions_on_real_files() {
        // The client-driven virt resolve path reaches the shared strict
        // translate directly (not via bridge_code_action), so the strip must
        // live inside it too: a resolved multi-file edit's OTHER real files
        // carry bridge-local versions that would read as stale to the editor.
        let virtual_uri = make_virtual_uri_string();
        let host_uri = make_host_uri();
        let mut edit: WorkspaceEdit = serde_json::from_value(json!({
            "documentChanges": [
                {
                    "textDocument": { "uri": virtual_uri, "version": 3 },
                    "edits": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 5 }
                        },
                        "newText": "x"
                    }]
                },
                {
                    "textDocument": { "uri": "file:///other.lua", "version": 7 },
                    "edits": [{
                        "range": {
                            "start": { "line": 1, "character": 0 },
                            "end": { "line": 1, "character": 5 }
                        },
                        "newText": "x"
                    }]
                }
            ]
        }))
        .unwrap();

        translate_edit_host_ward_strict(
            &mut edit,
            &virtual_uri,
            &host_uri,
            &RegionOffset::new(10, 0),
            Position {
                line: u32::MAX,
                character: u32::MAX,
            },
        )
        .expect("edit must translate");

        match edit.document_changes.unwrap() {
            DocumentChanges::Edits(edits) => {
                assert!(
                    edits.iter().all(|e| e.text_document.version.is_none()),
                    "no bridge-local version may reach the editor"
                );
            }
            DocumentChanges::Operations(_) => panic!("Expected Edits variant"),
        }
    }

    #[test]
    fn host_resolve_strips_bridge_local_edit_versions() {
        let resolved: CodeAction = serde_json::from_value(json!({
            "title": "Sort imports",
            "edit": { "documentChanges": [{
                "textDocument": { "uri": "file:///test.md", "version": 3 },
                "edits": [{
                    "range": {
                        "start": { "line": 1, "character": 0 },
                        "end": { "line": 1, "character": 5 }
                    },
                    "newText": "sorted"
                }]
            }] }
        }))
        .unwrap();
        let action: CodeAction = serde_json::from_value(json!({
            "title": "Sort imports — srv", "data": { "id": 1 }
        }))
        .unwrap();
        let envelope: CodeActionEnvelope = serde_json::from_value(json!({
            "origin": "srv",
            "host_uri": "file:///test.md",
            "region_id": "",
            "injection_language": "",
            "offset": { "line": 0, "column": 0 },
            "original_title": "Sort imports",
            "inner": null,
            "host_layer": true
        }))
        .unwrap();

        let out = finalize_host_resolved_action(
            resolved,
            action,
            envelope,
            "Sort imports — srv".to_string(),
            caps_resolve(),
            &ConnectionKey::new("srv", None),
        );

        match out.edit.as_ref().unwrap().document_changes.as_ref() {
            Some(DocumentChanges::Edits(edits)) => {
                assert_eq!(
                    edits[0].text_document.version, None,
                    "bridge-local version must not reach the editor"
                );
            }
            other => panic!("Expected Edits variant, got {other:?}"),
        }
    }

    #[test]
    fn host_resolve_routes_a_command_whose_server_name_contains_the_separator() {
        // The predecessor encoding could not mint an unambiguous name when the
        // server name contained the routing separator, so it DROPPED the command
        // and disabled the action. Escaping makes such a name routable, so the
        // command must survive — and decode back to the same connection.
        let resolved: CodeAction = serde_json::from_value(json!({
            "title": "Run fix",
            "command": { "title": "Run fix", "command": "server.fix" }
        }))
        .unwrap();
        let action: CodeAction = serde_json::from_value(json!({
            "title": "Run fix — srv", "data": { "id": 1 }
        }))
        .unwrap();
        let envelope: CodeActionEnvelope = serde_json::from_value(json!({
            "origin": "sr|v",
            "host_uri": "file:///test.md",
            "region_id": "",
            "injection_language": "",
            "offset": { "line": 0, "column": 0 },
            "original_title": "Run fix",
            "inner": null,
            "host_layer": true
        }))
        .unwrap();
        let key = ConnectionKey::new("sr|v", Some("file:///repo".to_string()));

        let out = finalize_host_resolved_action(
            resolved,
            action,
            envelope,
            "Run fix — sr|v".to_string(),
            caps_resolve(),
            &key,
        );

        assert!(out.disabled.is_none(), "a routable command is not disabled");
        let command = out.command.expect("command must survive");
        let route = crate::lsp::bridge::decode_command(&command.command).expect("routable");
        assert_eq!(route.key, key);
        assert_eq!(route.command, "server.fix");
    }

    #[test]
    fn initial_response_routes_a_command_whose_server_name_contains_the_separator() {
        // Initial-surfacing twin: this shape used to be disabled up front as a
        // permanent failure. It is now an ordinary routable command-only action.
        let actions: Vec<CodeActionOrCommand> = serde_json::from_value(json!([
            {
                "title": "Run fix",
                "command": { "title": "Run fix", "command": "server.fix" }
            }
        ]))
        .unwrap();
        let key = ConnectionKey::new("sr|v", Some("file:///repo".to_string()));

        let bridged = bridge_code_actions(
            actions,
            &key,
            "file:///test.md",
            caps_resolve(),
            true,
            None,
            None,
        );
        let CodeActionOrCommand::CodeAction(action) = &bridged[0] else {
            panic!("Expected CodeAction");
        };
        assert!(
            action.disabled.is_none(),
            "a routable command is not disabled"
        );
        let command = action.command.as_ref().expect("command must survive");
        let route = crate::lsp::bridge::decode_command(&command.command).expect("routable");
        assert_eq!(route.key, key);
        assert_eq!(route.command, "server.fix");
        assert!(
            action.data.is_none(),
            "a materialized command-only action carries no resolve envelope"
        );
    }

    #[test]
    fn host_resolve_keeps_command_only_action_when_routing_name_encodable() {
        // The happy path for the same shape: an encodable origin keeps the
        // command (name-encoded) and stays enabled.
        let resolved: CodeAction = serde_json::from_value(json!({
            "title": "Run fix",
            "command": { "title": "Run fix", "command": "server.fix" }
        }))
        .unwrap();
        let action: CodeAction = serde_json::from_value(json!({
            "title": "Run fix — srv", "data": { "id": 1 }
        }))
        .unwrap();
        let envelope: CodeActionEnvelope = serde_json::from_value(json!({
            "origin": "srv",
            "host_uri": "file:///test.md",
            "region_id": "",
            "injection_language": "",
            "offset": { "line": 0, "column": 0 },
            "original_title": "Run fix",
            "inner": null,
            "host_layer": true
        }))
        .unwrap();

        let out = finalize_host_resolved_action(
            resolved,
            action,
            envelope,
            "Run fix — srv".to_string(),
            caps_resolve(),
            &ConnectionKey::new("srv", None),
        );

        assert!(
            out.disabled.is_none(),
            "an encodable command must stay enabled"
        );
        let command = out.command.expect("command kept");
        let route = crate::lsp::bridge::decode_command(&command.command).expect("routed name");
        assert_eq!(route.key, ConnectionKey::new("srv", None));
        assert_eq!(route.command, "server.fix");
    }

    #[test]
    fn host_resolve_re_envelopes_still_lazy_result_with_no_command_and_no_edit() {
        // The low-level helper preserves an internal unresolved fallback.
        // The public handler turns this unusable result into RequestFailed;
        // this test checks only the helper's envelope consistency.
        let resolved: CodeAction =
            serde_json::from_value(json!({ "title": "Organize imports" })).unwrap();
        let action: CodeAction = serde_json::from_value(json!({
            "title": "Organize imports — srv", "data": { "id": 1 }
        }))
        .unwrap();
        let envelope: CodeActionEnvelope = serde_json::from_value(json!({
            "origin": "srv",
            "host_uri": "file:///test.md",
            "region_id": "",
            "injection_language": "",
            "offset": { "line": 0, "column": 0 },
            "original_title": "Organize imports",
            "inner": null,
            "host_layer": true
        }))
        .unwrap();

        let out = finalize_host_resolved_action(
            resolved,
            action,
            envelope,
            "Organize imports — srv".to_string(),
            caps_resolve(),
            &ConnectionKey::new("srv", None),
        );

        assert!(
            out.disabled.is_none(),
            "a still-lazy (no-command, no-edit) resolve must be re-enveloped, not disabled"
        );
        let env = extract_code_action_envelope(&out)
            .expect("internal unresolved fallback keeps its envelope");
        assert!(env.host_layer);
    }

    // -- resolve response parsing --------------------------------------------

    #[test]
    fn parse_resolve_response_happy_path() {
        let response = json!({
            "jsonrpc": "2.0", "id": 7,
            "result": { "title": "Fix", "edit": { "changes": {} } }
        });
        let action = parse_code_action_resolve_response(response).expect("parsed");
        assert_eq!(action.title, "Fix");
        assert!(action.edit.is_some());
    }

    #[test]
    fn parse_resolve_response_none_for_invalid() {
        for response in [
            json!({ "jsonrpc": "2.0", "id": 7, "result": null }),
            json!({ "jsonrpc": "2.0", "id": 7 }),
            json!({ "jsonrpc": "2.0", "id": 7, "error": { "code": -1, "message": "x" } }),
        ] {
            assert!(parse_code_action_resolve_response(response).is_none());
        }
    }

    #[test]
    fn outgoing_resolve_translates_diagnostics_to_virtual() {
        // Before forwarding a resolve, host-space diagnostic ranges are pulled
        // back to virtual coordinates so the downstream matches its own.
        let offset = RegionOffset::new(10, 0);
        let mut action = CodeAction {
            title: "Fix".to_string(),
            diagnostics: Some(vec![tower_lsp_server::ls_types::Diagnostic {
                range: range(12, 12),
                ..Default::default()
            }]),
            ..CodeAction::default()
        };
        translate_action_ranges_host_to_virtual(&mut action, &offset);
        assert_eq!(
            action.diagnostics.unwrap()[0].range.start.line,
            2,
            "12 - region offset 10"
        );
    }

    // -- dispatch fail-soft ---------------------------------------------------

    #[tokio::test]
    async fn dispatch_returns_non_envelope_action_unchanged() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let settings = WorkspaceSettings::default();
        let action = CodeAction {
            title: "x".to_string(),
            data: Some(json!({ "custom": true })),
            ..CodeAction::default()
        };
        let result = pool
            .dispatch_code_action_resolve(
                action.clone(),
                &settings,
                caps_resolve(),
                None,
                &|| None,
                &|_| None,
            )
            .await;
        assert_eq!(result.data, Some(json!({ "custom": true })));
    }

    #[tokio::test]
    async fn dispatch_re_envelopes_when_server_not_configured() {
        let pool = std::sync::Arc::new(LanguageServerPool::new());
        let settings = WorkspaceSettings::default();
        let offset = RegionOffset::new(3, 0);
        let mut action = CodeAction {
            title: "Fix".to_string(),
            data: Some(json!({ "id": 1 })),
            ..CodeAction::default()
        };
        envelope_action_data(&mut action, &envelope_ctx_for_test(&offset));

        let result = pool
            .dispatch_code_action_resolve(
                action,
                &settings,
                caps_resolve(),
                None,
                &|| None,
                &|_| None,
            )
            .await;
        let envelope = extract_code_action_envelope(&result).expect("envelope restored");
        assert_eq!(envelope.origin, "ruff");
        assert_eq!(envelope.inner, Some(json!({ "id": 1 })));
        assert!(result.edit.is_none(), "action stays unresolved");
    }
}
