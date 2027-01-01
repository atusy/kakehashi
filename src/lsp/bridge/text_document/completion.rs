//! Completion request handling for bridge connections.
//!
//! Handles the coordinate transformation between host and virtual documents,
//! and drops items whose primary insertion (text edit, or the insertText/
//! label fallback at the request position) is unsafe for the injection region —
//! escape it, break per-line `> ` prefixes, or merge content into the closing
//! fence — if applied verbatim (see `transform_completion_item`).
//! Messages are queued via the channel-based writer task (ls-bridge-message-ordering) for FIFO
//! ordering with other messages.

use std::io;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::settings::BridgeServerConfig;
use crate::language::injection::LeftOutText;
use crate::lsp::bridge::RequestText;
use crate::lsp::bridge::envelope::{ENVELOPE_KEY, should_envelope, wrap_envelope};
use crate::text::fnv1a_hash;
use tower_lsp_server::ls_types::{
    CompletionItem, CompletionList, CompletionTextEdit, Position, Range, TextEdit,
};
use url::Url;

use super::super::pool::{LanguageServerPool, UpstreamId};
use super::super::protocol::translate_virtual_range_to_host;
use super::super::protocol::{
    JsonRpcRequest, RegionOffset, RequestId, VirtualDocumentUri, build_position_based_request,
    insertion_safe_in_region, place_text_edits_in_region, response_has_jsonrpc_error,
    rewritten_text_edits, text_edits_as_written,
};
use tower_lsp_server::ls_types::TextDocumentPositionParams;

/// Where a completion is asked for, in the host.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(from = "CaretFields", into = "CaretFields")]
pub(super) struct Caret {
    position: Position,
    /// What an item without a range may replace ([`RegionOffset::word_at`]).
    word: Option<Range>,
    /// Of the block then. Short, for an editor may round a longer number.
    text_stamp: u32,
}

/// Of the block's text and what is left out of it, which can change alone.
fn text_stamp(offset: &RegionOffset, virtual_content: &str) -> u32 {
    let left_out = offset.left_out_text();
    fnv1a_hash(&format!("{left_out:?}{virtual_content}")) as u32
}

/// The line, the character, those between which the word is, and the stamp of
/// the text: an envelope repeats them for every item.
type CaretFields = (u32, u32, Option<(u32, u32)>, u32);

impl From<CaretFields> for Caret {
    fn from((line, character, word, text_stamp): CaretFields) -> Self {
        let at = |character| Position { line, character };
        Self {
            position: at(character),
            word: word.map(|(start, end)| Range::new(at(start), at(end))),
            text_stamp,
        }
    }
}

impl From<Caret> for CaretFields {
    fn from(caret: Caret) -> Self {
        let Caret {
            position,
            word,
            text_stamp,
        } = caret;
        let word = word.map(|word| (word.start.character, word.end.character));
        (position.line, position.character, word, text_stamp)
    }
}

impl Caret {
    fn new(position: Position, offset: &RegionOffset, virtual_content: &str) -> Self {
        // Most blocks: nothing asks for the rest there, and it takes a pass over
        // the text on every completion.
        if offset.left_out_text().is_empty() {
            return Self {
                position,
                word: Some(Range::new(position, position)),
                text_stamp: 0,
            };
        }
        Self {
            position,
            word: offset.word_at(position, virtual_content),
            text_stamp: text_stamp(offset, virtual_content),
        }
    }
}

impl LanguageServerPool {
    /// Send a completion request and wait for the response.
    ///
    /// Delegates to [`execute_bridge_request_with_handle`](Self::execute_bridge_request_with_handle) for the
    /// full lifecycle, providing completion-specific request building and response
    /// transformation.
    ///
    /// Content synchronization (didChange) is handled by the notification pipeline
    /// in `forward_didchange_to_bridges`, which runs during `did_change()` processing
    /// before any subsequent request is handled.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_completion_request(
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
        upstream_request_id: Option<UpstreamId>,
    ) -> io::Result<Option<CompletionList>> {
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
        if !handle.has_capability("textDocument/completion") {
            return Ok(None);
        }
        // Read resolve support when the RESPONSE arrives, as the host layer
        // does: a dynamic `resolveProvider` registration can land between
        // send and reply, and the envelope decision should see it.
        let origin = std::sync::Arc::clone(&handle);
        self.execute_position_bridge_request_with_handle(
            handle,
            host_uri,
            injection_language,
            region_id,
            &offset,
            virtual_content,
            upstream_request_id,
            host_position,
            region_end,
            "textDocument/completion",
            |virtual_uri, request_id| {
                build_completion_request(virtual_uri, host_position, &offset, request_id)
            },
            |response, ctx| {
                transform_completion_response_to_host(
                    response,
                    ctx.offset,
                    region_end,
                    Some(Caret::new(
                        host_position,
                        ctx.offset,
                        &virtual_content.text_arc(),
                    )),
                    origin.has_capability("completionItem/resolve"),
                    &EnvelopeContext {
                        server_name,
                        injection_language,
                        incarnation: host_incarnation,
                        host_uri: host_uri.as_str(),
                        region_id,
                        offset: ctx.offset,
                        region_end: Some(region_end),
                        host_layer: false,
                    },
                )
            },
        )
        .await
    }
}

/// Build a JSON-RPC completion request for a downstream language server.
fn build_completion_request(
    virtual_uri: &VirtualDocumentUri,
    host_position: tower_lsp_server::ls_types::Position,
    offset: &RegionOffset,
    request_id: RequestId,
) -> JsonRpcRequest<TextDocumentPositionParams> {
    build_position_based_request(
        virtual_uri,
        host_position,
        offset,
        request_id,
        "textDocument/completion",
    )
}

/// Parse a JSON-RPC completion response and transform coordinates to host document space.
///
/// Normalizes all responses to `CompletionList` (an array result is wrapped as
/// `CompletionList { isIncomplete: false, items }`). Returns `None` for null
/// results, missing results, and deserialization failures. Each item that
/// [`should_envelope`] selects — the origin advertises
/// `completionItem/resolve`, or the payload squats on the reserved key — has
/// its `data` wrapped in a routing envelope; the rest pass through bare.
fn transform_completion_response_to_host(
    mut response: serde_json::Value,
    offset: &RegionOffset,
    region_end: Position,
    caret: Option<Caret>,
    server_resolves: bool,
    envelope_ctx: &EnvelopeContext<'_>,
) -> Option<CompletionList> {
    if response_has_jsonrpc_error(&response, "textDocument/completion") {
        return None;
    }
    let result = response.get_mut("result").map(serde_json::Value::take)?;
    if result.is_null() {
        return None;
    }

    // Determine format and deserialize into a unified CompletionList
    let mut list = if result.is_array() {
        // Legacy format: array of CompletionItem. Normalize to CompletionList.
        let Ok(items) = serde_json::from_value::<Vec<CompletionItem>>(result) else {
            return None;
        };
        CompletionList {
            is_incomplete: false,
            items,
        }
    } else {
        // Preferred format: CompletionList object
        let Ok(list) = serde_json::from_value::<CompletionList>(result) else {
            return None;
        };
        list
    };

    let remembered = caret.filter(|_| !offset.left_out_text().is_empty());
    // Transform all items in the list (dropping any whose primary edit is
    // unsafe for the injection region), then envelope for resolve routing
    // under the same policy as the host layer.
    let before = list.items.len();
    list.items.retain_mut(|item| {
        let enveloped = should_envelope(item.data.as_ref(), server_resolves);
        let written = enveloped
            .then(|| text_edits_as_written(item.additional_text_edits.as_ref(), offset))
            .flatten();
        if !transform_completion_item(item, offset, region_end, caret) {
            return false;
        }
        if enveloped {
            let written =
                rewritten_text_edits(written, item.additional_text_edits.as_ref(), offset);
            envelope_item_data(item, envelope_ctx, written, remembered);
        }
        true
    });
    let dropped = before - list.items.len();
    if dropped > 0 {
        log::warn!(
            target: "kakehashi::bridge",
            "completion: dropped {dropped} item(s) whose primary insertion/edit is unsafe for the injection region (escapes it, touches host text left out of it, breaks line prefixes, splits the host line, or merges content into the closing fence)"
        );
    }

    Some(list)
}

/// Transform textEdit range in a single completion item to host coordinates.
///
/// Handles both TextEdit format and InsertReplaceEdit format. Also transforms
/// additionalTextEdits if present.
///
/// Returns `false` when the item's primary insertion — its text edit, or the
/// insertText/label fallback applied at the request position — is unsafe for the
/// injection region — escapes it, corrupts per-line `> ` prefixes, or merges
/// content into the closing fence — if applied verbatim; the caller must
/// drop the whole item (same fail-closed rule as WorkspaceEdit bridging).
/// An unsafe `additionalTextEdits` member drops the whole array instead:
/// the primary insertion still applies, though possibly semantically
/// incomplete (e.g. without its auto-import) — availability over fidelity.
///
/// The two differ in a line-prefixed region. `additionalTextEdits` are
/// applied as written, so one that adds lines is given the region's prefix
/// on them ([`place_text_edits_in_region`]) and is unsafe only when that
/// cannot be done. The primary insertion is not applied as written: the
/// editor indents its lines after the first by its own rule
/// (`insertTextMode`, whose default is the client's), so no text this
/// transform could put there is right for every client, and an insertion
/// that breaks a line stays unsafe.
///
/// `caret` is the host position of the request, or `None` for an item that is
/// resolved in a region without text left out, whose envelope does not have it.
/// It tells on which side of a text left out of the line the
/// primary insertion belongs; what then stands beside that text is the user's
/// own doing, as if typed there.
pub(super) fn transform_completion_item(
    item: &mut CompletionItem,
    offset: &RegionOffset,
    region_end: Position,
    caret: Option<Caret>,
) -> bool {
    // A multi-line insertion is unsafe only where its INSERTION POINT's
    // neighborhood is prefixed — a mixed region (single-element `[n]` offsets:
    // line 0 starts mid-host-line, later lines are whole and unprefixed)
    // safely takes it on a later line. Checking the following line too covers
    // the inserted-lines-land-below shape, mirroring the shared predicate.
    // `None` (the resolve path, which has no position snapshot) falls back to
    // region-wide any-prefix: fail-closed.
    let prefixed_at_insertion = |host_line: Option<u32>| match host_line {
        Some(line) => {
            insertion_point_prefixed(offset, region_end, line)
                || insertion_point_prefixed(offset, region_end, line.saturating_add(1))
        }
        None => offset.columns().iter().any(|&column| column != 0),
    };
    // The literal newline scans below can't see what a SNIPPET expands to at
    // the client: runtime variables (`${CLIPBOARD}`, `$TM_SELECTED_TEXT`) may
    // be multiline. At a prefixed insertion point, fail closed on any snippet
    // variable in the primary insert text (tabstops/placeholders expand from
    // literal text the scans already cover; additionalTextEdits are never
    // snippets).
    let snippet =
        item.insert_text_format == Some(tower_lsp_server::ls_types::InsertTextFormat::SNIPPET);
    let snippet_unsafe = |text: &str, host_line: Option<u32>| {
        snippet && prefixed_at_insertion(host_line) && snippet_contains_variable(text)
    };

    let position = caret.map(|caret| caret.position);
    // Transform text_edit if present
    if let Some(ref mut text_edit) = item.text_edit {
        match text_edit {
            CompletionTextEdit::Edit(edit) => {
                translate_virtual_range_to_host(&mut edit.range, offset);
                if !offset.settle_at_caret(&mut edit.range, position)
                    || !insertion_safe_in_region(edit, offset, region_end)
                    || snippet_unsafe(&edit.new_text, Some(edit.range.start.line))
                {
                    return false;
                }
            }
            CompletionTextEdit::InsertAndReplace(edit) => {
                translate_virtual_range_to_host(&mut edit.insert, offset);
                translate_virtual_range_to_host(&mut edit.replace, offset);
                if !offset.settle_at_caret(&mut edit.insert, position)
                    || !offset.settle_at_caret(&mut edit.replace, position)
                {
                    return false;
                }
                // Check both ranges through one probe edit, moving new_text in
                // and out instead of cloning it per range.
                let mut probe = tower_lsp_server::ls_types::TextEdit {
                    range: edit.insert,
                    new_text: std::mem::take(&mut edit.new_text),
                };
                let insert_ok = insertion_safe_in_region(&probe, offset, region_end);
                probe.range = edit.replace;
                let replace_ok = insertion_safe_in_region(&probe, offset, region_end);
                edit.new_text = probe.new_text;
                // Check BOTH client-selectable ranges: with unequal starts,
                // the minimum line could be unprefixed while the other range
                // starts on a prefixed line.
                if !insert_ok
                    || !replace_ok
                    || snippet_unsafe(&edit.new_text, Some(edit.insert.start.line))
                    || snippet_unsafe(&edit.new_text, Some(edit.replace.start.line))
                {
                    return false;
                }
            }
        }
    }

    // No textEdit: the client inserts insertText (or the label) at the
    // completion position instead. In a prefixed region (per-line `> ` or an
    // inline region's host-line tail) a multi-line insertion creates
    // unprefixed/splitting lines — the same class the textEdit guard rejects —
    // and the transform has no range to check, so the newline itself is the
    // reject signal. All-zero (plain fenced) regions take multi-line
    // insertions safely and stay exempt.
    if item.text_edit.is_none() {
        // The client replaces the word it sees at the caret, which would
        // take in text left out or leave a part of the server's word standing.
        if caret.is_some_and(|caret| caret.word.is_none()) {
            return false;
        }
        let caret_line = position.map(|position| position.line);
        let effective = item.insert_text.as_deref().unwrap_or(&item.label);
        if (effective.contains('\n') || effective.contains('\r'))
            && prefixed_at_insertion(caret_line)
        {
            return false;
        }
        if snippet_unsafe(effective, caret_line) {
            return false;
        }
    }

    // Transform additional_text_edits if present. The editor applies them
    // verbatim, so one that adds or joins lines behind host line prefixes (an
    // import line in a blockquoted or list-item fence) is given those
    // prefixes. ALL-OR-NOTHING: the array can carry paired halves of one
    // operation (a deletion plus a reinsertion), so stripping only the unsafe
    // member could apply half and lose content — if any member is unsafe,
    // drop the whole array. The item is kept: its primary insertion still
    // applies, though possibly semantically incomplete (e.g. without its
    // auto-import) — availability over fidelity, never corruption.
    if let Some(ref mut additional_edits) = item.additional_text_edits {
        for edit in additional_edits.iter_mut() {
            translate_virtual_range_to_host(&mut edit.range, offset);
        }
        let primary = match &item.text_edit {
            Some(CompletionTextEdit::Edit(edit)) => vec![edit.range],
            Some(CompletionTextEdit::InsertAndReplace(edit)) => vec![edit.insert, edit.replace],
            None => caret.and_then(|caret| caret.word).into_iter().collect(),
        };
        let overlaps_primary = primary.into_iter().any(|primary| {
            let additional = additional_edits.iter().map(|edit| edit.range);
            offset.is_unsafe_to_overlap(additional.chain([primary]).collect())
        });
        if overlaps_primary
            || place_text_edits_in_region(additional_edits.iter_mut(), offset, region_end).is_err()
        {
            log::warn!(
                target: "kakehashi::bridge",
                "completion: dropped an item's additionalTextEdits ({}): a member overlaps the primary insertion or is unsafe for the injection region (escapes it, touches host text left out of it, breaks line prefixes, or merges content into the closing fence)",
                additional_edits.len()
            );
            item.additional_text_edits = None;
        }
    }
    true
}

/// Whether the host line carries region-adjacent host content an unprefixed
/// insertion would break. Lines before the region are fail-closed `true`.
/// Lines past
/// the recorded per-line array are the BOUNDARY in per-line (blockquote)
/// regions — fail-closed `true` (their real prefix is unrecorded) — but in
/// the single-element fallback shape (`[start_column]`: only line 0 starts
/// mid-host-line) later lines are whole and unprefixed: `false`.
fn insertion_point_prefixed(offset: &RegionOffset, region_end: Position, host_line: u32) -> bool {
    let columns = offset.columns();
    // Boundary rows of a per-line-prefixed region — the recorded trailing
    // zeros and everything past the array — carry an unrecorded real prefix
    // (the closing fence's `> `): fail-closed, mirroring the shared guard's
    // boundary rule. All-zero multi-line regions have no boundary semantics.
    let per_line_prefixed = columns.len() > 1 && columns.iter().any(|&column| column != 0);
    if per_line_prefixed && region_end.character == 0 && host_line >= region_end.line {
        return true;
    }
    match host_line.checked_sub(offset.line()) {
        None => true,
        Some(virtual_line) => match columns.get(virtual_line as usize) {
            // Single-element shape on line 0: in a MULTI-LINE region the
            // captured content runs to end-of-line, so an inserted newline
            // splits only injected content (mirror the shared guard's
            // `newline_splits_nothing`); in a SAME-LINE region the host line
            // continues past the region, so a non-zero start column (inline
            // content always sits behind its delimiter) is prefixed. A
            // column-0 same-line region is a one-line fenced block — safe.
            // Known limitation: a CUSTOM injection query (`#offset!`) could
            // capture a column-0 same-line range with a host suffix after it;
            // the offsets can't represent that, and treating column 0 as
            // unsafe breaks insertFinalNewline for one-line fences — the
            // built-in queries never produce the shape.
            Some(&column) => column != 0 && (columns.len() > 1 || region_end.line == offset.line()),
            None => per_line_prefixed,
        },
    }
}

/// Whether snippet-syntax text references a snippet VARIABLE — `$name` or
/// `${name...}` with a leading letter/underscore — whose expansion the client
/// resolves at insert time and may be multiline (`${CLIPBOARD}`,
/// `$TM_SELECTED_TEXT`). Numeric tabstops/placeholders (`$1`, `${1:text}`)
/// expand from literal text the caller's newline scans already cover, so they
/// don't count. An escaped `\\$` is literal per the snippet grammar; a
/// preceding backslash therefore skips the candidate (an over-escape here
/// would only reject, never admit).
fn snippet_contains_variable(text: &str) -> bool {
    let bytes = text.as_bytes();
    let starts_name = |c: u8| c.is_ascii_alphabetic() || c == b'_';
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            // A backslash escapes the next character (literal per the snippet
            // grammar) — skip both.
            b'\\' => i += 2,
            b'$' => {
                match bytes.get(i + 1).copied() {
                    Some(b'{') if bytes.get(i + 2).copied().is_some_and(starts_name) => {
                        return true;
                    }
                    Some(c) if starts_name(c) => return true,
                    _ => {}
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    false
}

// =============================================================================
// Envelope types for completionItem/resolve routing
// =============================================================================

/// Envelope stored in `CompletionItem.data` for routing `completionItem/resolve`.
///
/// When Kakehashi fans out completion to multiple downstream servers, the
/// `data` of each item whose origin advertises `completionItem/resolve` (or
/// whose payload squats on the reserved key) is wrapped in this envelope so
/// that a later `completionItem/resolve` can be routed back to the correct
/// server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct KakehashiEnvelope {
    /// Server name identifying which downstream produced the item.
    pub origin: String,
    /// Language used to construct the virtual document URI for resolve.
    /// Empty for host-layer and legacy envelopes.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub injection_language: String,
    /// Host open incarnation that produced this item. Missing for legacy data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<u64>,
    /// Host document URI the completion was requested on. Used to re-resolve the
    /// same `(server, root)` connection for `completionItem/resolve` so the
    /// resolve reaches the very process that produced the item (#382) — without
    /// it, resolve would land on the server's client-root fallback connection
    /// (or, for a `preferSharedInstance` server, its shared instance),
    /// a *different* process in a multi-root monorepo of per-root servers. Stored as a `String`
    /// (not `url::Url`) because this crate does not enable the `url/serde`
    /// feature; the resolve path parses it once. Empty (via `serde(default)`)
    /// for envelopes from before this field existed → falls back to root-less
    /// routing, matching the old behavior.
    #[serde(default)]
    pub host_uri: String,
    /// Stable injection region identity for live resolve-time geometry checks.
    /// Empty for envelopes minted before this field existed, and for every
    /// host-layer envelope (which has no region) — skipped on the wire in
    /// that case, since this rides in every enveloped item of a completion
    /// response.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub region_id: String,
    /// The downstream server's original `data` value (preserved verbatim).
    /// Absent — not `null` — when the server sent none, which is most items
    /// on most responses; `wrap_envelope` moves the value in afterwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inner: Option<Value>,
    /// Region offset snapshot for coordinate transformation of the resolved response.
    pub offset: EnvelopeOffset,
    /// Region end (host `(line, character)`) snapshot for the resolve-path
    /// safety guard (containment, prefixes, fence boundary) — the resolve has
    /// no region-content access, so it can't recompute this. `None` (via `serde(default)`) for envelopes
    /// minted before this field existed → the resolve path falls back to a
    /// fully fail-closed guard in prefixed regions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region_end: Option<(u32, u32)>,
    /// The item's `additionalTextEdits` as the server wrote them, in virtual
    /// coordinates — present only when the bridge rewrote them to keep the
    /// region's line prefixes. `completionItem/resolve` sends the item back
    /// to the server, and a server that resolves by filling fields into what
    /// it was sent answers with these edits again. Sending the served edits
    /// would hand the server text it never wrote, and the answer, placed
    /// like any other, would get the prefixes a second time: the rewrite
    /// cannot be told apart from text that starts its lines with whitespace
    /// of its own, so it cannot be undone or skipped by looking at the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) written_additional_text_edits: Option<Vec<TextEdit>>,
    /// Where the item was asked for, if text is left out of the region. The
    /// resolved item is held to the same side of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) caret: Option<Caret>,
    /// Host-layer item (`bridge._self`, #958): it is already in host
    /// coordinates, so `completionItem/resolve` routes to the host server
    /// VERBATIM — no virtual URI, region, or offset translation.
    /// `region_id`/`offset`/`region_end` are unused for these. Defaults to
    /// `false` (virt layer) so existing enveloped items deserialize unchanged
    /// — and is skipped on the wire in that case, so the far more numerous
    /// virt items pay nothing for a marker only host items use.
    #[serde(default, skip_serializing_if = "is_false")]
    pub host_layer: bool,
}

/// `skip_serializing_if` predicate for a `bool` that defaults to `false`.
fn is_false(value: &bool) -> bool {
    !*value
}

impl KakehashiEnvelope {
    /// Whether this is a genuine HOST-layer envelope: `host_layer` set AND no
    /// region identity. A host envelope is minted with an empty `region_id`
    /// ([`envelope_host_item`]), so requiring both here means a CONFORMING
    /// client that merely flips `host_layer = true` on a VIRT envelope (which
    /// keeps its `region_id`) still can't route it through the translation-free
    /// host path and skip the region freshness / coordinate validation. This is
    /// not a security boundary: the envelope round-trips through client-supplied
    /// `CompletionItem.data` and is not integrity-protected, so a client could
    /// clear `region_id` too — the check guards against ACCIDENTAL bypass, not a
    /// malicious one (which the translation-free host path also fails soft on).
    pub(crate) fn is_host_layer(&self) -> bool {
        self.host_layer && self.region_id.is_empty()
    }
}

/// Offset snapshot stored in the envelope for coordinate back-translation.
///
/// Serialized into `CompletionItem.data` and roundtripped through the client.
/// The optional `line_column_offsets` field preserves per-line column offsets
/// for blockquoted injections. Old envelopes without this field deserialize
/// with `None` thanks to `#[serde(default)]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct EnvelopeOffset {
    pub line: u32,
    pub column: u32,
    /// Per-line column offsets for blockquoted injections.
    /// `None` for non-blockquote injections (backwards-compatible default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_column_offsets: Option<Vec<u32>>,
    /// Host text left out of the region's lines, which moves what is behind it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOutText>,
}

impl From<&RegionOffset> for EnvelopeOffset {
    fn from(o: &RegionOffset) -> Self {
        Self::with_left_out_text(o, o.left_out_text().to_vec())
    }
}

impl EnvelopeOffset {
    /// `o` with `left_out`, a part of its own, for the text left out.
    fn with_left_out_text(o: &RegionOffset, left_out: Vec<LeftOutText>) -> Self {
        Self {
            line: o.line(),
            column: o.column_for_line(0),
            line_column_offsets: Some(o.columns().to_vec()),
            left_out,
        }
    }

    /// Whether an item served at `caret` can still be told where its edits go in
    /// the `live` block, which has `virtual_content` now. An item has no caret
    /// if nothing was left out then.
    pub(super) fn still_holds_at(
        &self,
        caret: Option<Caret>,
        live: &RegionOffset,
        virtual_content: &str,
    ) -> bool {
        let Some(caret) = caret else {
            return live.left_out_text().is_empty();
        };
        let line = caret.position.line.saturating_sub(self.line);
        self.line == live.line()
            && caret.text_stamp == text_stamp(live, virtual_content)
            && RegionOffset::from(self).column_for_line(line) == live.column_for_line(line)
    }
}

impl From<&EnvelopeOffset> for RegionOffset {
    fn from(o: &EnvelopeOffset) -> Self {
        match &o.line_column_offsets {
            Some(columns) => Self::with_per_line_offsets(o.line, columns.clone()),
            None => Self::new(o.line, o.column),
        }
        .with_left_out_text(o.left_out.clone())
    }
}

/// Context needed to create envelopes during completion response processing.
pub(crate) struct EnvelopeContext<'a> {
    pub server_name: &'a str,
    pub injection_language: &'a str,
    pub incarnation: Option<u64>,
    /// Host document URI the completion ran on, stored in the envelope so
    /// `completionItem/resolve` can route back to the originating connection.
    pub host_uri: &'a str,
    pub region_id: &'a str,
    pub offset: &'a RegionOffset,
    /// Region end (host coords) snapshot for the resolve-path safety guard;
    /// `None` only when re-enveloping a legacy envelope that never carried it.
    pub region_end: Option<Position>,
    /// Carries the layer through a re-envelope: a host-layer item resolved
    /// once must still route through the host path on the NEXT resolve.
    /// Minting sites use `false` (virt) or [`envelope_host_item`].
    pub host_layer: bool,
}

/// Wrap `item.data` in a Kakehashi envelope for origin tracking.
///
/// The original `data` value is moved into `inner`, and the envelope is
/// serialized as `{"kakehashi": {...}}`.
///
/// `written` is the item's `additionalTextEdits` as the server wrote them when
/// the bridge rewrote them ([`rewritten_text_edits`]), kept for the
/// item's resolve; `None` for every other item. `caret` is where it was asked
/// for.
pub(super) fn envelope_item_data(
    item: &mut CompletionItem,
    ctx: &EnvelopeContext,
    written: Option<Vec<TextEdit>>,
    caret: Option<Caret>,
) {
    let inner = item.data.take();
    // An answer can have thousands of items, and the offset only leads the
    // item's own ranges back to the server's.
    let left_out = left_out_near_item(item, ctx.offset);
    let offset = EnvelopeOffset::with_left_out_text(ctx.offset, left_out);
    let envelope = KakehashiEnvelope {
        origin: ctx.server_name.to_string(),
        injection_language: ctx.injection_language.to_string(),
        incarnation: ctx.incarnation,
        host_uri: ctx.host_uri.to_string(),
        region_id: ctx.region_id.to_string(),
        inner: None,
        offset,
        region_end: ctx.region_end.map(|end| (end.line, end.character)),
        written_additional_text_edits: written,
        caret,
        host_layer: ctx.host_layer,
    };
    item.data = Some(wrap_envelope(&envelope, inner));
}

/// The texts left out of the lines that the edits of the host-translated `item`
/// are on.
fn left_out_near_item(item: &CompletionItem, offset: &RegionOffset) -> Vec<LeftOutText> {
    let [insert, replace] = match &item.text_edit {
        None => [None, None],
        Some(CompletionTextEdit::Edit(edit)) => [Some(edit.range), None],
        Some(CompletionTextEdit::InsertAndReplace(edit)) => [Some(edit.insert), Some(edit.replace)],
    };
    let additional = item.additional_text_edits.iter().flatten();
    let ranges = insert
        .into_iter()
        .chain(replace)
        .chain(additional.map(|edit| edit.range));
    let lines: Vec<_> = ranges
        .map(|range| range.start.line..=range.end.line)
        .collect();
    offset
        .left_out_text()
        .iter()
        .filter(|left_out| {
            let line = offset.line().saturating_add(left_out.line);
            lines.iter().any(|lines| lines.contains(&line))
        })
        .cloned()
        .collect()
}

/// Apply the HOST-layer completion policy to a host response (#958): envelope
/// each item so a later `completionItem/resolve` routes back to the server that
/// produced it. The bridge owns this the way it owns `bridge_code_actions` for
/// the codeAction host layer; the handler only supplies `server_resolves`.
///
/// `server_resolves` — whether the answering connection advertises
/// `completionItem/resolve` — gates the minting: without it the envelope would
/// be pure wire weight on every item of every completion, and the resolve would
/// fail soft back to the unresolved item anyway. An item whose OWN `data`
/// already carries the envelope key is enveloped regardless: served verbatim it
/// would be read back AS a Kakehashi envelope at resolve time, letting a
/// downstream server author routing (an origin to spawn, a URI to root it at)
/// that it never earned.
///
/// Both response shapes are covered — host servers answer with a bare array as
/// often as with a `CompletionList`, and a List-only loop would leave array
/// responses unresolvable, which is the very bug this fixes.
pub(crate) fn bridge_host_completion_items(
    response: &mut tower_lsp_server::ls_types::CompletionResponse,
    server_name: &str,
    host_uri: &str,
    incarnation: Option<u64>,
    server_resolves: bool,
) {
    use tower_lsp_server::ls_types::CompletionResponse;
    let items = match response {
        CompletionResponse::Array(items) => items,
        CompletionResponse::List(list) => &mut list.items,
    };
    for item in items.iter_mut() {
        if should_envelope(item.data.as_ref(), server_resolves) {
            envelope_host_item(item, server_name, host_uri, incarnation);
        }
    }
}

/// Wrap a HOST-layer item's `data` in a routing envelope so a later
/// `completionItem/resolve` routes back to the host server (#958). The host
/// document is forwarded verbatim, so no region/offset is captured
/// (`host_layer = true` tells the resolve path to skip all coordinate
/// translation and its region-geometry guards).
pub(super) fn envelope_host_item(
    item: &mut CompletionItem,
    server_name: &str,
    host_uri: &str,
    incarnation: Option<u64>,
) {
    let inner = item.data.take();
    let envelope = KakehashiEnvelope {
        origin: server_name.to_string(),
        injection_language: String::new(),
        incarnation,
        host_uri: host_uri.to_string(),
        region_id: String::new(),
        inner: None,
        // Unused on the host path (resolve forwards verbatim); a zero offset.
        offset: EnvelopeOffset {
            line: 0,
            column: 0,
            line_column_offsets: None,
            left_out: Vec::new(),
        },
        region_end: None,
        written_additional_text_edits: None,
        caret: None,
        host_layer: true,
    };
    item.data = Some(wrap_envelope(&envelope, inner));
}

/// Extract the envelope from a completion item's `data` without modifying the item.
///
/// Returns `None` if `data` is absent or not an envelope.
pub(crate) fn extract_envelope(item: &CompletionItem) -> Option<KakehashiEnvelope> {
    let data = item.data.as_ref()?;
    let wrapper = data.get(ENVELOPE_KEY)?;
    serde_json::from_value(wrapper.clone()).ok()
}

/// Extract the envelope and restore the original `data` value.
///
/// On success, `item.data` is set back to the downstream's original value (`inner`).
/// Returns the extracted envelope. Returns `None` if not an envelope (item unchanged).
pub(crate) fn strip_envelope(item: &mut CompletionItem) -> Option<KakehashiEnvelope> {
    let mut envelope = extract_envelope(item)?;
    item.data = envelope.inner.take();
    Some(envelope)
}

#[cfg(test)]
mod tests {
    use super::super::super::protocol::region_host_end;
    use super::super::test_helpers::*;
    use super::*;
    use crate::language::injection::marked_region::marked_region;
    use rstest::rstest;
    use serde_json::json;

    /// Run the virt transform for a NON-resolving origin, the shape most
    /// coordinate tests want: ranges translate, `data` passes through bare.
    /// (The codeLens and documentLink twins default the other way — their
    /// helper is named for a resolving origin.)
    fn transform_for_non_resolving_server(
        response: serde_json::Value,
        offset: &RegionOffset,
        region_end: Position,
        request_host_line: Option<u32>,
    ) -> Option<CompletionList> {
        transform_with_resolve_support(response, offset, region_end, request_host_line, false)
    }

    fn transform_with_resolve_support(
        response: serde_json::Value,
        offset: &RegionOffset,
        region_end: Position,
        request_host_line: Option<u32>,
        server_resolves: bool,
    ) -> Option<CompletionList> {
        transform_completion_response_to_host(
            response,
            offset,
            region_end,
            request_host_line.map(|line| Caret::new(Position::new(line, 0), offset, "")),
            server_resolves,
            &EnvelopeContext {
                server_name: "lua-ls",
                injection_language: "lua",
                incarnation: Some(1),
                host_uri: "file:///test.md",
                region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                offset,
                region_end: Some(region_end),
                host_layer: false,
            },
        )
    }

    #[test]
    fn virt_items_are_enveloped_only_when_the_server_resolves() {
        let response = |data: serde_json::Value| {
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": [{
                    "label": "print",
                    "textEdit": {
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 2 }
                        },
                        "newText": "print"
                    },
                    "data": data
                }]
            })
        };
        let offset = RegionOffset::new(3, 2);

        let resolvable = transform_with_resolve_support(
            response(json!({"token": 1})),
            &offset,
            TEST_REGION_END,
            None,
            true,
        )
        .unwrap();
        let envelope = extract_envelope(&resolvable.items[0]).expect("resolving origin envelopes");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(envelope.inner, Some(json!({"token": 1})));

        let bare = transform_for_non_resolving_server(
            response(json!({"token": 1})),
            &offset,
            TEST_REGION_END,
            None,
        )
        .unwrap();
        assert_eq!(
            bare.items[0].data,
            Some(json!({"token": 1})),
            "a non-resolving origin's payload must pass through untouched: the resolve \
             would only fail soft back to it, so the envelope is pure wire weight"
        );
        let Some(CompletionTextEdit::Edit(edit)) = &bare.items[0].text_edit else {
            panic!("the bare item keeps its edit");
        };
        assert_eq!(
            (edit.range.start.line, edit.range.start.character),
            (3, 2),
            "ranges are still translated for a bare item"
        );

        let forged = transform_for_non_resolving_server(
            response(json!({ ENVELOPE_KEY: { "origin": "spoofed" } })),
            &offset,
            TEST_REGION_END,
            None,
        )
        .unwrap();
        let envelope = extract_envelope(&forged.items[0]).expect("collision envelope");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(
            envelope.inner,
            Some(json!({ ENVELOPE_KEY: { "origin": "spoofed" } })),
            "the foreign payload must be nested, not honored as routing metadata"
        );
    }

    // ==========================================================================
    // Completion request tests
    // ==========================================================================

    #[test]
    fn completion_request_uses_virtual_uri() {
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_completion_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_uses_virtual_uri(&request, "lua");
    }

    #[test]
    fn completion_request_translates_position_to_virtual_coordinates() {
        // Host line 5, region starts at line 3 -> virtual line 2
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let request = build_completion_request(
            &virtual_uri,
            test_position(),
            &RegionOffset::new(3, 0),
            test_request_id(),
        );

        assert_position_request(&request, "textDocument/completion", 2);
    }

    // ==========================================================================
    // Completion response transformation tests
    // ==========================================================================

    #[test]
    fn completion_response_transforms_textedit_ranges() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "isIncomplete": false,
                "items": [
                    {
                        "label": "print",
                        "kind": 3,
                        "textEdit": {
                            "range": {
                                "start": { "line": 1, "character": 0 },
                                "end": { "line": 1, "character": 3 }
                            },
                            "newText": "print"
                        }
                    },
                    { "label": "pairs", "kind": 3 }
                ]
            }
        });
        let region_start_line = 3;

        let transformed = transform_for_non_resolving_server(
            response,
            &RegionOffset::new(region_start_line, 0),
            TEST_REGION_END,
            None,
        );

        assert!(transformed.is_some());
        let list = transformed.unwrap();
        assert_eq!(list.items.len(), 2);

        // First item should have transformed range
        let item = &list.items[0];
        assert_eq!(item.label, "print");
        if let Some(CompletionTextEdit::Edit(ref edit)) = item.text_edit {
            assert_eq!(edit.range.start.line, 4); // 1 + 3 = 4
            assert_eq!(edit.range.end.line, 4);
        } else {
            panic!("Expected TextEdit");
        }

        // Second item has no textEdit
        assert_eq!(list.items[1].label, "pairs");
        assert!(list.items[1].text_edit.is_none());
    }

    #[rstest]
    #[case::null_result(json!({"jsonrpc": "2.0", "id": 42, "result": null}))]
    #[case::without_result(json!({"jsonrpc": "2.0", "id": 42}))]
    #[case::malformed_result(json!({"jsonrpc": "2.0", "id": 42, "result": "not_a_completion_response"}))]
    #[case::error_response(json!({"jsonrpc": "2.0", "id": 42, "error": {"code": -32600, "message": "Invalid Request"}}))]
    fn completion_response_returns_none_for_invalid_response(#[case] response: serde_json::Value) {
        let transformed = transform_for_non_resolving_server(
            response,
            &RegionOffset::new(3, 0),
            TEST_REGION_END,
            None,
        );
        assert!(transformed.is_none());
    }

    #[test]
    fn completion_response_handles_array_format() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [{
                "label": "print",
                "textEdit": {
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 2 }
                    },
                    "newText": "print"
                }
            }]
        });
        let region_start_line = 5;

        let transformed = transform_for_non_resolving_server(
            response,
            &RegionOffset::new(region_start_line, 0),
            TEST_REGION_END,
            None,
        );

        assert!(transformed.is_some());
        let list = transformed.unwrap();
        // Array format is normalized to CompletionList with isIncomplete=false
        assert!(!list.is_incomplete);
        assert_eq!(list.items.len(), 1);

        if let Some(CompletionTextEdit::Edit(ref edit)) = list.items[0].text_edit {
            assert_eq!(edit.range.start.line, 5); // 0 + 5 = 5
            assert_eq!(edit.range.end.line, 5);
        } else {
            panic!("Expected TextEdit");
        }
    }

    #[test]
    fn completion_response_transforms_insert_replace_edit() {
        // InsertReplaceEdit format used by rust-analyzer, tsserver, etc.
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "isIncomplete": false,
                "items": [{
                    "label": "println!",
                    "textEdit": {
                        "insert": {
                            "start": { "line": 2, "character": 0 },
                            "end": { "line": 2, "character": 3 }
                        },
                        "replace": {
                            "start": { "line": 2, "character": 0 },
                            "end": { "line": 2, "character": 8 }
                        },
                        "newText": "println!"
                    }
                }]
            }
        });
        let region_start_line = 10;

        let transformed = transform_for_non_resolving_server(
            response,
            &RegionOffset::new(region_start_line, 0),
            TEST_REGION_END,
            None,
        );

        assert!(transformed.is_some());
        let list = transformed.unwrap();

        let item = &list.items[0];
        if let Some(CompletionTextEdit::InsertAndReplace(ref edit)) = item.text_edit {
            // Insert range transformed: line 2 + 10 = 12
            assert_eq!(edit.insert.start.line, 12);
            assert_eq!(edit.insert.end.line, 12);
            // Replace range transformed: line 2 + 10 = 12
            assert_eq!(edit.replace.start.line, 12);
            assert_eq!(edit.replace.end.line, 12);
        } else {
            panic!("Expected InsertReplaceEdit");
        }
    }

    #[test]
    fn completion_response_transforms_additional_text_edits() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "isIncomplete": false,
                "items": [{
                    "label": "import",
                    "additionalTextEdits": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 0 }
                        },
                        "newText": "import module\n"
                    }]
                }]
            }
        });
        let region_start_line = 5;

        let transformed = transform_for_non_resolving_server(
            response,
            &RegionOffset::new(region_start_line, 0),
            TEST_REGION_END,
            None,
        );

        assert!(transformed.is_some());
        let list = transformed.unwrap();

        let item = &list.items[0];
        assert!(item.additional_text_edits.is_some());
        let edits = item.additional_text_edits.as_ref().unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].range.start.line, 5); // 0 + 5 = 5
    }

    // ==========================================================================
    // Column offset tests for completion response transformation
    // ==========================================================================

    #[test]
    fn completion_response_applies_column_offset_on_first_virtual_line() {
        // Item on virtual line 0 → column offset added to character positions
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "isIncomplete": false,
                "items": [{
                    "label": "func",
                    "textEdit": {
                        "range": {
                            "start": { "line": 0, "character": 2 },
                            "end": { "line": 0, "character": 5 }
                        },
                        "newText": "function"
                    }
                }]
            }
        });

        let transformed = transform_for_non_resolving_server(
            response,
            &RegionOffset::new(10, 4),
            TEST_REGION_END,
            None,
        );

        let list = transformed.unwrap();
        if let Some(CompletionTextEdit::Edit(ref edit)) = list.items[0].text_edit {
            assert_eq!(edit.range.start.line, 10); // 0 + 10
            assert_eq!(edit.range.start.character, 6); // 2 + 4 (first line)
            assert_eq!(edit.range.end.line, 10);
            assert_eq!(edit.range.end.character, 9); // 5 + 4 (first line)
        } else {
            panic!("Expected TextEdit");
        }
    }

    #[test]
    fn completion_response_ignores_column_offset_on_non_first_virtual_line() {
        // Item on virtual line 1 → only line offset, character unchanged
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "isIncomplete": false,
                "items": [{
                    "label": "func",
                    "textEdit": {
                        "range": {
                            "start": { "line": 1, "character": 2 },
                            "end": { "line": 1, "character": 5 }
                        },
                        "newText": "function"
                    }
                }]
            }
        });

        let transformed = transform_for_non_resolving_server(
            response,
            &RegionOffset::new(10, 4),
            TEST_REGION_END,
            None,
        );

        let list = transformed.unwrap();
        if let Some(CompletionTextEdit::Edit(ref edit)) = list.items[0].text_edit {
            assert_eq!(edit.range.start.line, 11); // 1 + 10
            assert_eq!(edit.range.start.character, 2); // unchanged
            assert_eq!(edit.range.end.line, 11);
            assert_eq!(edit.range.end.character, 5); // unchanged
        } else {
            panic!("Expected TextEdit");
        }
    }

    #[test]
    fn completion_response_column_offset_with_insert_replace_edit() {
        // InsertReplaceEdit on virtual line 0 → column offset on both ranges
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "isIncomplete": false,
                "items": [{
                    "label": "println!",
                    "textEdit": {
                        "insert": {
                            "start": { "line": 0, "character": 3 },
                            "end": { "line": 0, "character": 6 }
                        },
                        "replace": {
                            "start": { "line": 0, "character": 3 },
                            "end": { "line": 0, "character": 10 }
                        },
                        "newText": "println!"
                    }
                }]
            }
        });

        let transformed = transform_for_non_resolving_server(
            response,
            &RegionOffset::new(5, 7),
            TEST_REGION_END,
            None,
        );

        let list = transformed.unwrap();
        if let Some(CompletionTextEdit::InsertAndReplace(ref edit)) = list.items[0].text_edit {
            // Insert range: line 0→5, char +7
            assert_eq!(edit.insert.start.line, 5);
            assert_eq!(edit.insert.start.character, 10); // 3 + 7
            assert_eq!(edit.insert.end.line, 5);
            assert_eq!(edit.insert.end.character, 13); // 6 + 7
            // Replace range: line 0→5, char +7
            assert_eq!(edit.replace.start.line, 5);
            assert_eq!(edit.replace.start.character, 10); // 3 + 7
            assert_eq!(edit.replace.end.line, 5);
            assert_eq!(edit.replace.end.character, 17); // 10 + 7
        } else {
            panic!("Expected InsertReplaceEdit");
        }
    }

    #[test]
    fn completion_response_column_offset_with_additional_text_edits_on_first_line() {
        // additionalTextEdits on virtual line 0 → column offset applied
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "isIncomplete": false,
                "items": [{
                    "label": "import",
                    "additionalTextEdits": [{
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 0 }
                        },
                        "newText": "use std::io;\n"
                    }]
                }]
            }
        });

        let transformed = transform_for_non_resolving_server(
            response,
            &RegionOffset::new(5, 3),
            TEST_REGION_END,
            None,
        );

        let list = transformed.unwrap();
        let edits = list.items[0].additional_text_edits.as_ref().unwrap();
        assert_eq!(edits[0].range.start.line, 5);
        assert_eq!(edits[0].range.start.character, 3); // 0 + 3
        assert_eq!(edits[0].range.end.line, 5);
        assert_eq!(edits[0].range.end.character, 3); // 0 + 3
    }

    #[test]
    fn completion_request_applies_column_offset_on_first_line() {
        // Host position on first line of region → column subtracted in request
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let host_pos = Position {
            line: 5,
            character: 14,
        };
        let request = build_completion_request(
            &virtual_uri,
            host_pos,
            &RegionOffset::new(5, 4),
            test_request_id(),
        );

        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["params"]["position"]["line"], 0); // 5 - 5
        assert_eq!(json["params"]["position"]["character"], 10); // 14 - 4
    }

    #[test]
    fn completion_request_ignores_column_offset_on_non_first_line() {
        // Host position on non-first line → column NOT subtracted
        let virtual_uri = VirtualDocumentUri::new(&test_host_uri(), "lua", "region-0");
        let host_pos = Position {
            line: 7,
            character: 14,
        };
        let request = build_completion_request(
            &virtual_uri,
            host_pos,
            &RegionOffset::new(5, 4),
            test_request_id(),
        );

        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["params"]["position"]["line"], 2); // 7 - 5
        assert_eq!(json["params"]["position"]["character"], 14); // unchanged
    }

    #[test]
    fn completion_range_transformation_saturates_on_overflow() {
        // Test defensive arithmetic: saturating_add prevents panic on overflow
        let response = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": [{
                "label": "test",
                "textEdit": {
                    "range": {
                        "start": { "line": 4294967295u32, "character": 0 },  // u32::MAX
                        "end": { "line": 4294967295u32, "character": 5 }
                    },
                    "newText": "test"
                }
            }]
        });
        let region_start_line = 10;

        let transformed = transform_for_non_resolving_server(
            response,
            &RegionOffset::new(region_start_line, 0),
            TEST_REGION_END,
            None,
        );

        assert!(transformed.is_some());
        let list = transformed.unwrap();
        // Array format is normalized to CompletionList with isIncomplete=false
        assert!(!list.is_incomplete);

        if let Some(CompletionTextEdit::Edit(ref edit)) = list.items[0].text_edit {
            assert_eq!(edit.range.start.line, u32::MAX);
            assert_eq!(edit.range.end.line, u32::MAX);
        } else {
            panic!("Expected TextEdit");
        }
    }

    // ==========================================================================
    // Envelope round-trip tests
    // ==========================================================================

    #[test]
    fn envelope_round_trip_with_data() {
        let mut item = CompletionItem {
            label: "print".to_string(),
            data: Some(json!({"resolve_id": 42})),
            ..Default::default()
        };
        let offset = RegionOffset::new(3, 4);
        let ctx = EnvelopeContext {
            server_name: "lua-ls",
            injection_language: "markdown",
            incarnation: Some(1),
            host_uri: "file:///test/doc.md",
            region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            offset: &offset,
            region_end: Some(TEST_REGION_END),
            host_layer: false,
        };
        envelope_item_data(&mut item, &ctx, None, None);

        // data should now be wrapped
        let envelope = extract_envelope(&item).expect("should extract envelope");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(
            envelope.host_uri, "file:///test/doc.md",
            "host URI must survive the envelope round-trip for resolve routing (#382)"
        );
        assert_eq!(envelope.inner, Some(json!({"resolve_id": 42})));
        assert_eq!(
            envelope.offset,
            EnvelopeOffset {
                line: 3,
                column: 4,
                line_column_offsets: Some(vec![4]),
                left_out: Vec::new(),
            }
        );

        // strip restores original data
        let stripped = strip_envelope(&mut item).expect("should strip");
        assert_eq!(stripped.origin, "lua-ls");
        assert_eq!(item.data, Some(json!({"resolve_id": 42})));
    }

    /// A pre-#382 envelope serialized without a `host_uri` field still
    /// deserializes (to an empty host URI), so resolve degrades to root-less
    /// routing rather than failing — `serde(default)` backward compatibility.
    #[test]
    fn envelope_without_host_uri_deserializes_to_empty() {
        let legacy = json!({
            "origin": "lua-ls",
            "inner": null,
            "offset": { "line": 1, "column": 0 }
        });
        let envelope: KakehashiEnvelope =
            serde_json::from_value(legacy).expect("legacy envelope must still deserialize");
        assert_eq!(envelope.origin, "lua-ls");
        assert_eq!(
            envelope.host_uri, "",
            "missing host_uri must default to empty, not fail"
        );
    }

    /// A pre-#958 envelope carries no `host_layer` field; it must deserialize
    /// as a VIRT envelope, not fail — `serde(default)` backward compatibility.
    #[test]
    fn envelope_without_host_layer_field_defaults_to_virt() {
        let legacy = json!({
            "origin": "lua-ls",
            "host_uri": "file:///test/doc.md",
            "region_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "inner": null,
            "offset": { "line": 1, "column": 0 }
        });
        let envelope: KakehashiEnvelope =
            serde_json::from_value(legacy).expect("legacy envelope must still deserialize");
        assert!(!envelope.host_layer);
        assert!(!envelope.is_host_layer());
    }

    /// The BARE-ARRAY response shape must be enveloped too. Host servers
    /// answer with an array as often as with a `CompletionList`, and a
    /// List-only loop would leave array responses unresolvable — the very bug
    /// #958 is about.
    #[test]
    fn host_policy_envelopes_both_response_shapes() {
        use tower_lsp_server::ls_types::{CompletionList, CompletionResponse};

        let item = || CompletionItem {
            label: "./test".to_string(),
            ..Default::default()
        };
        let mut array = CompletionResponse::Array(vec![item()]);
        let mut list = CompletionResponse::List(CompletionList {
            is_incomplete: false,
            items: vec![item()],
        });
        for response in [&mut array, &mut list] {
            bridge_host_completion_items(response, "tsudoi-ls", "file:///doc.txt", Some(1), true);
        }

        for (shape, items) in [("array", must_items(&array)), ("list", must_items(&list))] {
            let envelope = extract_envelope(&items[0])
                .unwrap_or_else(|| panic!("{shape} response must be enveloped"));
            assert!(envelope.is_host_layer(), "{shape} envelope is host-layer");
        }
    }

    /// Without `completionItem/resolve` the envelope is pure wire weight, so
    /// items pass through bare — EXCEPT one whose own `data` already occupies
    /// the envelope key. Served verbatim, that item would be read back AS a
    /// Kakehashi envelope at resolve time, letting a downstream server author
    /// an origin to spawn and a URI to root it at that it never earned.
    #[test]
    fn host_policy_wraps_a_colliding_data_even_without_resolve_support() {
        use tower_lsp_server::ls_types::CompletionResponse;

        let mut response = CompletionResponse::Array(vec![
            CompletionItem {
                label: "plain".to_string(),
                data: Some(json!({"server": "own data"})),
                ..Default::default()
            },
            CompletionItem {
                label: "forged".to_string(),
                data: Some(json!({ ENVELOPE_KEY: {
                    "origin": "some-other-server",
                    "host_uri": "file:///elsewhere",
                    "region_id": "",
                    "inner": null,
                    "offset": { "line": 0, "column": 0 },
                    "host_layer": true
                }})),
                ..Default::default()
            },
        ]);
        bridge_host_completion_items(
            &mut response,
            "tsudoi-ls",
            "file:///doc.txt",
            Some(1),
            false,
        );

        let items = must_items(&response);
        assert_eq!(
            items[0].data,
            Some(json!({"server": "own data"})),
            "an ordinary item from a non-resolving server stays bare"
        );
        let envelope = extract_envelope(&items[1]).expect("the forged item is wrapped");
        assert_eq!(
            envelope.origin, "tsudoi-ls",
            "the wrap must route to the server that actually answered, not the forged origin"
        );
        assert_eq!(
            envelope.host_uri, "file:///doc.txt",
            "and to the real host document, not the forged URI"
        );
    }

    fn must_items(response: &tower_lsp_server::ls_types::CompletionResponse) -> &[CompletionItem] {
        match response {
            tower_lsp_server::ls_types::CompletionResponse::Array(items) => items,
            tower_lsp_server::ls_types::CompletionResponse::List(list) => &list.items,
        }
    }

    /// A host-layer item is enveloped with the layer marker and NO region
    /// identity — the resolve path routes it verbatim off those two facts.
    #[test]
    fn host_envelope_is_marked_and_carries_no_region() {
        let mut item = CompletionItem {
            label: "./test".to_string(),
            data: Some(json!({"pathCompletion": "/tmp/test"})),
            ..Default::default()
        };
        envelope_host_item(&mut item, "tsudoi-ls", "file:///test/doc.txt", Some(1));

        // The two fields a host envelope leaves at their defaults must not
        // ride the wire — this rides in every enveloped item of a response.
        let wire = item.data.clone().expect("enveloped");
        assert!(
            wire["kakehashi"].get("region_id").is_none(),
            "an empty region_id must be skipped on the wire: {wire}"
        );
        assert_eq!(
            wire["kakehashi"]["host_layer"], true,
            "the host marker is the one flag that must be serialized: {wire}"
        );

        let envelope = extract_envelope(&item).expect("should extract envelope");
        assert!(envelope.is_host_layer());
        assert_eq!(envelope.origin, "tsudoi-ls");
        assert_eq!(envelope.host_uri, "file:///test/doc.txt");
        assert_eq!(envelope.region_id, "");
        assert_eq!(envelope.region_end, None);
        assert_eq!(envelope.inner, Some(json!({"pathCompletion": "/tmp/test"})));
        assert_eq!(
            envelope.incarnation,
            Some(1),
            "the host lifetime the items were computed under rides in the envelope"
        );
    }

    /// `host_layer` alone does not make an envelope host-layer: a conforming
    /// client flipping the flag on a VIRT envelope (which keeps its
    /// `region_id`) must not skip the region freshness / coordinate guards.
    #[test]
    fn is_host_layer_requires_an_empty_region_id() {
        let mut item = CompletionItem {
            label: "print".to_string(),
            ..Default::default()
        };
        let offset = RegionOffset::new(3, 4);
        envelope_item_data(
            &mut item,
            &EnvelopeContext {
                server_name: "lua-ls",
                injection_language: "markdown",
                incarnation: Some(1),
                host_uri: "file:///test/doc.md",
                region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                offset: &offset,
                region_end: Some(TEST_REGION_END),
                host_layer: true,
            },
            None,
            None,
        );

        let envelope = extract_envelope(&item).expect("should extract envelope");
        assert!(envelope.host_layer);
        assert!(
            !envelope.is_host_layer(),
            "a region-carrying envelope stays on the virt resolve path"
        );

        // The virt envelope — minted for every item of a resolving origin's
        // completion — must not carry the host marker on the wire at all.
        let mut virt = CompletionItem::default();
        envelope_item_data(
            &mut virt,
            &EnvelopeContext {
                server_name: "lua-ls",
                injection_language: "markdown",
                incarnation: Some(1),
                host_uri: "file:///test/doc.md",
                region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                offset: &offset,
                region_end: Some(TEST_REGION_END),
                host_layer: false,
            },
            None,
            None,
        );
        let wire = virt.data.expect("enveloped");
        assert!(
            wire["kakehashi"].get("host_layer").is_none(),
            "a virt envelope must not pay for the host marker: {wire}"
        );
    }

    #[test]
    fn envelope_round_trip_with_none_data() {
        let mut item = CompletionItem {
            label: "pairs".to_string(),
            data: None,
            ..Default::default()
        };
        let offset = RegionOffset::new(3, 4);
        let ctx = EnvelopeContext {
            server_name: "lua-ls",
            injection_language: "markdown",
            incarnation: Some(1),
            host_uri: "file:///test/doc.md",
            region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            offset: &offset,
            region_end: Some(TEST_REGION_END),
            host_layer: false,
        };
        envelope_item_data(&mut item, &ctx, None, None);

        let envelope = extract_envelope(&item).expect("should extract envelope");
        assert_eq!(envelope.inner, None);
        assert!(
            item.data.as_ref().expect("enveloped")["kakehashi"]
                .get("inner")
                .is_none(),
            "an item whose server sent no data must not carry `inner: null`"
        );

        let stripped = strip_envelope(&mut item).expect("should strip");
        assert_eq!(stripped.inner, None);
        assert_eq!(item.data, None);
    }

    /// `wrap_envelope` moves the downstream's `data` in rather than
    /// re-serializing it (which would deep-copy every item's data on every
    /// keystroke). Nested structure must survive the move byte for byte.
    #[test]
    fn envelope_moves_nested_downstream_data_in_unchanged() {
        let original = json!({
            "resolve_id": 42,
            "nested": { "deep": ["a", 1, null, {"k": true}] }
        });
        let mut item = CompletionItem {
            label: "print".to_string(),
            data: Some(original.clone()),
            ..Default::default()
        };
        let offset = RegionOffset::new(3, 4);
        envelope_item_data(
            &mut item,
            &EnvelopeContext {
                server_name: "lua-ls",
                injection_language: "markdown",
                incarnation: Some(1),
                host_uri: "file:///test/doc.md",
                region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                offset: &offset,
                region_end: Some(TEST_REGION_END),
                host_layer: false,
            },
            None,
            None,
        );

        assert_eq!(
            item.data.as_ref().expect("enveloped")["kakehashi"]["inner"],
            original,
            "the moved-in data must be identical to what the server sent"
        );
        assert_eq!(
            extract_envelope(&item).expect("enveloped").inner,
            Some(original.clone()),
            "and must deserialize back to that same value"
        );
        // `strip_envelope` moves `inner` back out into the item's own data.
        strip_envelope(&mut item).expect("should strip");
        assert_eq!(item.data, Some(original));
    }

    #[test]
    fn extract_envelope_returns_none_for_non_envelope_data() {
        let item = CompletionItem {
            label: "test".to_string(),
            data: Some(json!({"some_other_key": "value"})),
            ..Default::default()
        };
        assert!(extract_envelope(&item).is_none());
    }

    #[test]
    fn extract_envelope_returns_none_for_no_data() {
        let item = CompletionItem {
            label: "test".to_string(),
            data: None,
            ..Default::default()
        };
        assert!(extract_envelope(&item).is_none());
    }

    #[test]
    fn strip_envelope_leaves_non_envelope_data_unchanged() {
        let original_data = json!({"custom": true});
        let mut item = CompletionItem {
            label: "test".to_string(),
            data: Some(original_data.clone()),
            ..Default::default()
        };
        assert!(strip_envelope(&mut item).is_none());
        assert_eq!(item.data, Some(original_data));
    }

    #[test]
    fn envelope_offset_deserializes_without_line_column_offsets() {
        // Old envelopes serialized before the line_column_offsets field was added
        // should still deserialize correctly with None for the new field.
        let json = json!({"line": 5, "column": 3});
        let offset: EnvelopeOffset =
            serde_json::from_value(json).expect("should deserialize old format");
        assert_eq!(offset.line, 5);
        assert_eq!(offset.column, 3);
        assert_eq!(offset.line_column_offsets, None);
    }

    #[test]
    fn envelope_offset_round_trips_with_line_column_offsets() {
        let offset = EnvelopeOffset {
            line: 5,
            column: 2,
            line_column_offsets: Some(vec![2, 2, 2]),
            left_out: Vec::new(),
        };
        let json = serde_json::to_value(&offset).expect("should serialize");
        let deserialized: EnvelopeOffset =
            serde_json::from_value(json).expect("should deserialize");
        assert_eq!(deserialized, offset);
    }

    #[test]
    fn envelope_offset_without_line_column_offsets_omits_field() {
        // skip_serializing_if = "Option::is_none" should omit the field
        let offset = EnvelopeOffset {
            line: 5,
            column: 0,
            line_column_offsets: None,
            left_out: Vec::new(),
        };
        let json = serde_json::to_value(&offset).expect("should serialize");
        assert!(json.get("line_column_offsets").is_none());
    }

    #[test]
    fn transform_drops_prefix_breaking_items_in_blockquote_regions() {
        // Blockquote region (per-line `> ` widths plus the trailing
        // boundary-row zero), content host lines 3-4, region end (5, 0).
        // An item whose primary textEdit inserts a newline behind the prefix
        // would produce an unprefixed continuation line — the whole item must
        // be dropped. A same-line item survives.
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [
                { "label": "unsafe",
                  "textEdit": { "range": { "start": { "line": 0, "character": 0 },
                                           "end": { "line": 0, "character": 3 } },
                                "newText": "multi\nline" } },
                { "label": "safe",
                  "textEdit": { "range": { "start": { "line": 0, "character": 0 },
                                           "end": { "line": 0, "character": 3 } },
                                "newText": "single" } }
            ]
        });

        let list = transform_for_non_resolving_server(response, &offset, region_end, None).unwrap();

        assert_eq!(list.items.len(), 1, "prefix-breaking item must be dropped");
        assert_eq!(list.items[0].label, "safe");
    }

    #[test]
    fn transform_drops_whole_additional_edit_array_but_keeps_item() {
        // An import-style additionalTextEdit that inserts a raw newline at a
        // prefixed line would break the `> ` prefix — the array drops WHOLE
        // (it can carry paired halves of one operation); the item's primary
        // insertion stays mechanically applicable, though possibly
        // semantically incomplete without its auxiliaries.
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [
                { "label": "item",
                  "textEdit": { "range": { "start": { "line": 1, "character": 0 },
                                           "end": { "line": 1, "character": 3 } },
                                "newText": "single" },
                  "additionalTextEdits": [
                      { "range": { "start": { "line": 0, "character": 0 },
                                   "end": { "line": 0, "character": 0 } },
                        "newText": "import x\n" },
                      { "range": { "start": { "line": 0, "character": 3 },
                                   "end": { "line": 0, "character": 5 } },
                        "newText": "ok" }
                  ] }
            ]
        });

        let list = transform_for_non_resolving_server(response, &offset, region_end, None).unwrap();

        assert_eq!(list.items.len(), 1, "item with safe primary edit is kept");
        assert!(
            list.items[0].additional_text_edits.is_none(),
            "an unsafe member drops the whole additionalTextEdits array \
             (halves of one operation must not apply separately)"
        );
    }

    #[test]
    fn transform_gives_an_added_import_line_the_prefix_when_the_offset_knows_it() {
        // The same import, in a region whose offset was built from the host
        // text: the line it adds takes the `> `, and the item keeps it.
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0])
            .with_line_prefixes_for_test("> ", &[]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [
                { "label": "item",
                  "additionalTextEdits": [
                      { "range": { "start": { "line": 0, "character": 0 },
                                   "end": { "line": 0, "character": 0 } },
                        "newText": "import x\n" }
                  ] }
            ]
        });

        let list = transform_for_non_resolving_server(response, &offset, region_end, None).unwrap();

        let edits = list.items[0]
            .additional_text_edits
            .as_ref()
            .expect("the import stays with the item");
        assert_eq!(edits[0].new_text, "import x\n> ");
        assert_eq!(
            edits[0].range.start,
            Position {
                line: 3,
                character: 2
            }
        );
    }

    #[test]
    fn the_envelope_remembers_additional_edits_only_when_they_were_rewritten() {
        let prefixed = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0])
            .with_line_prefixes_for_test("> ", &[]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let item_with = |new_text: &str| -> CompletionItem {
            serde_json::from_value(json!({
                "label": "item",
                "additionalTextEdits": [
                    { "range": { "start": { "line": 0, "character": 0 },
                                 "end": { "line": 0, "character": 0 } },
                      "newText": new_text }
                ]
            }))
            .unwrap()
        };
        let remembered = |new_text: &str, offset: &RegionOffset| {
            let mut item = item_with(new_text);
            let written = text_edits_as_written(item.additional_text_edits.as_ref(), offset);
            assert!(transform_completion_item(
                &mut item, offset, region_end, None
            ));
            rewritten_text_edits(written, item.additional_text_edits.as_ref(), offset)
        };

        // A line added behind a prefix: the edits as the server wrote them.
        assert_eq!(
            remembered("import x\n", &prefixed),
            item_with("import x\n").additional_text_edits
        );
        // Only translated: the served edits map back to what was written.
        assert_eq!(remembered("x", &prefixed), None);
        // A fence without prefixes, or an offset that does not know them.
        let plain = RegionOffset::with_per_line_offsets(3, vec![0, 0, 0]);
        assert_eq!(remembered("import x\n", &plain), None);
        let widths_only = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0]);
        assert_eq!(remembered("import x\n", &widths_only), None);
    }

    #[test]
    fn written_additional_edits_ride_in_the_envelope_only_when_present() {
        let offset = RegionOffset::new(3, 0);
        let ctx = EnvelopeContext {
            server_name: "lua-ls",
            injection_language: "lua",
            incarnation: Some(1),
            host_uri: "file:///test.md",
            region_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            offset: &offset,
            region_end: None,
            host_layer: false,
        };
        let written: Vec<TextEdit> = serde_json::from_value(json!([
            { "range": { "start": { "line": 0, "character": 0 },
                         "end": { "line": 0, "character": 0 } },
              "newText": "import x\n" }
        ]))
        .unwrap();

        let mut bare = CompletionItem::default();
        envelope_item_data(&mut bare, &ctx, None, None);
        assert!(
            bare.data.as_ref().unwrap()[ENVELOPE_KEY]
                .get("written_additional_text_edits")
                .is_none(),
            "an item nothing was rewritten for pays nothing on the wire"
        );
        assert_eq!(
            extract_envelope(&bare)
                .unwrap()
                .written_additional_text_edits,
            None
        );

        let mut rewritten = CompletionItem::default();
        envelope_item_data(&mut rewritten, &ctx, Some(written.clone()), None);
        assert_eq!(
            extract_envelope(&rewritten)
                .unwrap()
                .written_additional_text_edits,
            Some(written)
        );
    }

    #[test]
    fn transform_still_drops_an_item_whose_own_text_breaks_a_line() {
        // What the item itself inserts is not given prefixes even when they
        // are known: how its lines after the first are indented is the
        // editor's doing (`insertTextMode`), which this transform cannot see.
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0])
            .with_line_prefixes_for_test("> ", &[]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [
                { "label": "multi",
                  "textEdit": { "range": { "start": { "line": 0, "character": 0 },
                                           "end": { "line": 0, "character": 3 } },
                                "newText": "multi\nline" } }
            ]
        });

        let list = transform_for_non_resolving_server(response, &offset, region_end, None).unwrap();

        assert!(list.items.is_empty(), "{:?}", list.items);
    }

    #[test]
    fn transform_drops_prefix_breaking_insert_replace_items() {
        // InsertReplaceEdit variant: reject when EITHER range is unsafe.
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [
                { "label": "unsafe",
                  "textEdit": { "insert": { "start": { "line": 0, "character": 0 },
                                            "end": { "line": 0, "character": 3 } },
                                "replace": { "start": { "line": 0, "character": 0 },
                                             "end": { "line": 1, "character": 3 } },
                                "newText": "x" } }
            ]
        });

        let list = transform_for_non_resolving_server(response, &offset, region_end, None).unwrap();

        assert!(
            list.items.is_empty(),
            "item whose replace range spans a prefixed line must be dropped"
        );
    }

    #[test]
    fn transform_drops_items_whose_edit_escapes_the_region() {
        // Plain fenced region (all-zero offsets — the prefix rules fast-path),
        // content host lines 3-4, region end (5, 0). A stale/oversized range
        // translates past the closing fence; containment must drop the item.
        let offset = RegionOffset::with_per_line_offsets(3, vec![0, 0, 0]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [
                { "label": "escapes",
                  "textEdit": { "range": { "start": { "line": 0, "character": 0 },
                                           "end": { "line": 9, "character": 0 } },
                                "newText": "x" } },
                { "label": "contained",
                  "textEdit": { "range": { "start": { "line": 0, "character": 0 },
                                           "end": { "line": 0, "character": 3 } },
                                "newText": "y" } }
            ]
        });

        let list = transform_for_non_resolving_server(response, &offset, region_end, None).unwrap();

        assert_eq!(list.items.len(), 1, "region-escaping item must drop");
        assert_eq!(list.items[0].label, "contained");
    }

    #[test]
    fn transform_drops_multiline_insert_text_fallback_in_prefixed_regions() {
        // No textEdit: the client inserts insertText (or the label) at the
        // completion position. Multi-line fallback text in a prefixed region
        // creates unprefixed lines — drop the item. Single-line fallbacks and
        // multi-line fallbacks in plain (all-zero) regions are kept.
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [
                { "label": "multiline", "insertText": "for x in y:\n    pass" },
                { "label": "single", "insertText": "print" }
            ]
        });

        let list = transform_for_non_resolving_server(response.clone(), &offset, region_end, None)
            .unwrap();
        assert_eq!(list.items.len(), 1, "multiline fallback must drop");
        assert_eq!(list.items[0].label, "single");

        // Same response in a plain fenced region: both survive.
        let plain = RegionOffset::with_per_line_offsets(3, vec![0, 0, 0]);
        let list = transform_for_non_resolving_server(response, &plain, region_end, None).unwrap();
        assert_eq!(list.items.len(), 2, "plain regions take multiline inserts");
    }

    #[test]
    fn transform_drops_snippet_variables_in_prefixed_regions() {
        // A snippet VARIABLE (`${CLIPBOARD}`) expands client-side and may be
        // multiline — the literal newline scan can't see it, so a prefixed
        // region must fail closed. Numeric tabstops/placeholders expand from
        // literal text and stay allowed; plain regions are exempt.
        let offset = RegionOffset::with_per_line_offsets(3, vec![2, 2, 0]);
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [
                { "label": "clipboard", "insertTextFormat": 2,
                  "textEdit": { "range": { "start": { "line": 0, "character": 0 },
                                           "end": { "line": 0, "character": 3 } },
                                "newText": "${CLIPBOARD}" } },
                { "label": "tabstop", "insertTextFormat": 2,
                  "textEdit": { "range": { "start": { "line": 0, "character": 0 },
                                           "end": { "line": 0, "character": 3 } },
                                "newText": "print(${1:msg})" } },
                { "label": "fallback-variable", "insertTextFormat": 2,
                  "insertText": "$TM_SELECTED_TEXT" }
            ]
        });

        let list = transform_for_non_resolving_server(response.clone(), &offset, region_end, None)
            .unwrap();
        let labels: Vec<_> = list.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["tabstop"],
            "snippet variables must drop in prefixed regions (both textEdit and fallback)"
        );

        // Plain (all-zero) region: everything survives.
        let plain = RegionOffset::with_per_line_offsets(3, vec![0, 0, 0]);
        let list = transform_for_non_resolving_server(response, &plain, region_end, None).unwrap();
        assert_eq!(list.items.len(), 3, "plain regions are exempt");
    }

    #[test]
    fn snippet_variable_detection_handles_escapes_and_tabstops() {
        assert!(snippet_contains_variable("${CLIPBOARD}"));
        assert!(snippet_contains_variable("$TM_SELECTED_TEXT"));
        assert!(snippet_contains_variable("x${_private}y"));
        assert!(!snippet_contains_variable("$1"));
        assert!(!snippet_contains_variable("${1:placeholder}"));
        assert!(!snippet_contains_variable("plain text"));
        assert!(!snippet_contains_variable("price: \\$100"));
        assert!(
            !snippet_contains_variable("\\$CLIPBOARD"),
            "escaped dollar is literal per the snippet grammar"
        );
    }

    #[test]
    fn mixed_region_allows_multiline_fallback_on_unprefixed_later_lines() {
        // Single-element offsets `[7]`: line 0 starts mid-host-line but its
        // captured content runs to end-of-line in a MULTI-LINE region, and
        // later lines are whole and unprefixed — multi-line no-textEdit
        // insertions are safe on every content line; only a SAME-LINE inline
        // region rejects them. The region-wide any-prefix shortcut used to
        // drop all of these.
        let offset = RegionOffset::new(3, 7);
        let region_end = Position {
            line: 9,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [ { "label": "multiline", "insertText": "a\nb" } ]
        });

        // Requested on host line 5 (virtual line 2, unprefixed): kept.
        let list =
            transform_for_non_resolving_server(response.clone(), &offset, region_end, Some(5))
                .unwrap();
        assert_eq!(list.items.len(), 1, "later-line insertion is safe");

        // Requested on host line 3 (virtual line 0): in a MULTI-LINE region
        // line 0's captured content runs to end-of-line, so the inserted
        // newline splits only injected content — kept.
        let list =
            transform_for_non_resolving_server(response.clone(), &offset, region_end, Some(3))
                .unwrap();
        assert_eq!(list.items.len(), 1, "multi-line region line 0 is safe");

        // Same shape but a SAME-LINE inline region (region end on the start
        // line): the host line continues past the region, so a newline
        // splits it — dropped.
        let inline_end = Position {
            line: 3,
            character: 20,
        };
        let list =
            transform_for_non_resolving_server(response, &offset, inline_end, Some(3)).unwrap();
        assert!(
            list.items.is_empty(),
            "inline-region line-0 insertion would split the host line"
        );
    }

    #[test]
    fn insert_replace_snippet_checks_both_start_lines() {
        // Malformed InsertReplaceEdit with unequal starts in a MIXED-offset
        // region ([0,0,2,0]): the insert range anchors on virtual line 0
        // (host 3 — unprefixed, and host 4 is unprefixed too), the replace
        // range on virtual line 2 (host 5 — prefixed). A minimum-start
        // implementation anchors at the unprefixed line and would ADMIT the
        // snippet variable; checking both starts rejects it.
        let offset = RegionOffset::with_per_line_offsets(3, vec![0, 0, 2, 0]);
        let region_end = Position {
            line: 7,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [
                { "label": "unequal", "insertTextFormat": 2,
                  "textEdit": { "insert": { "start": { "line": 0, "character": 0 },
                                            "end": { "line": 0, "character": 3 } },
                                "replace": { "start": { "line": 2, "character": 2 },
                                             "end": { "line": 2, "character": 5 } },
                                "newText": "${CLIPBOARD}" } }
            ]
        });

        let list = transform_for_non_resolving_server(response, &offset, region_end, None).unwrap();
        assert!(
            list.items.is_empty(),
            "either prefixed start line must reject the snippet variable"
        );
    }

    #[test]
    fn mixed_offset_boundary_rows_reject_multiline_fallbacks() {
        // Mixed per-line offsets [2,0,0] (a blockquote with a lazy
        // continuation line): host 4 is the lazy-continuation CONTENT row
        // (recorded 0); host 5 is the BOUNDARY row, whose real prefix is
        // unrecorded. A multi-line
        // fallback insertion on host 4 must reject — its following row is
        // the boundary; the same shape in an all-zero region has no boundary
        // semantics and passes.
        let region_end = Position {
            line: 5,
            character: 0,
        };
        let response = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": [ { "label": "multiline", "insertText": "a\nb" } ]
        });

        let mixed = RegionOffset::with_per_line_offsets(3, vec![2, 0, 0]);
        let list =
            transform_for_non_resolving_server(response.clone(), &mixed, region_end, Some(4))
                .unwrap();
        assert!(
            list.items.is_empty(),
            "boundary-adjacent insertion in a prefixed region must drop"
        );

        let plain = RegionOffset::with_per_line_offsets(3, vec![0, 0, 0]);
        let list =
            transform_for_non_resolving_server(response, &plain, region_end, Some(4)).unwrap();
        assert_eq!(list.items.len(), 1, "all-zero regions keep no boundary");
    }

    /// The host after accepting the only item of an answer at the `¦` of
    /// `marked`, or `None` when it is dropped. An editor replaces what is
    /// between the start of the item's range, or of the word, and the caret.
    fn accepted_at_caret(marked: &str, item: serde_json::Value) -> Option<String> {
        let unmarked = marked.replace(['«', '‹', '›', '»'], "");
        let (ahead, _) = unmarked.split_once('¦').expect("marks the caret");
        let caret = ahead.encode_utf16().count() as u32;
        let (host, region) = marked_region(&marked.replace('¦', ""));
        let offset = RegionOffset::of(&region);
        let region_end = region_host_end(&region.virtual_content, &offset);
        let mut item: CompletionItem = serde_json::from_value(item).unwrap();
        if !transform_completion_item(
            &mut item,
            &offset,
            region_end,
            Some(Caret::new(
                Position::new(0, caret),
                &offset,
                &region.virtual_content,
            )),
        ) {
            return None;
        }
        let (start, end, text) = match item.text_edit {
            Some(CompletionTextEdit::Edit(edit)) => (
                edit.range.start.character,
                edit.range.end.character,
                edit.new_text,
            ),
            Some(CompletionTextEdit::InsertAndReplace(edit)) => (
                edit.replace.start.character,
                edit.replace.end.character,
                edit.new_text,
            ),
            None => (caret, caret, item.label),
        };
        assert!(
            start <= caret && caret <= end,
            "the range is around the caret"
        );
        let (start, end) = (start as usize, end as usize);
        Some(format!("{}{text}{}", &host[..start], &host[end..]))
    }

    fn completing(start: u32, end: u32, text: &str) -> serde_json::Value {
        let mut edit = range_edit(start, end);
        edit["newText"] = json!(text);
        json!({ "label": text, "textEdit": edit })
    }

    fn range_edit(start: u32, end: u32) -> serde_json::Value {
        json!({
            "range": {
                "start": { "line": 0, "character": start },
                "end": { "line": 0, "character": end }
            },
            "newText": "x"
        })
    }

    #[rstest]
    #[case::a_word_ahead("«fo¦‹$x› b»", completing(0, 2, "foobar"), Some("foobar$x b"))]
    #[case::a_word_behind("«a ‹$x›fo¦»", completing(2, 4, "foobar"), Some("a $xfoobar"))]
    // Both sides are one position to the server.
    #[case::nothing_yet_ahead("«a ¦‹$x› b»", completing(2, 2, "foo"), Some("a foo$x b"))]
    #[case::nothing_yet_behind("«a ‹$x›¦ b»", completing(2, 2, "foo"), Some("a $xfoo b"))]
    #[case::at_the_end("«a ¦‹$x›»", completing(2, 2, "foo"), Some("a foo$x"))]
    // The server takes `fo` for the word ahead of the caret.
    #[case::a_word_on_the_other_side("«fo‹$x›¦ b»", completing(0, 2, "foobar"), None)]
    #[case::a_word_around_it("«fo‹$x›o¦ b»", completing(0, 3, "foobar"), None)]
    #[case::a_word_after_the_caret("«a ¦‹$x›foo»", completing(2, 5, "foobar"), None)]
    #[case::a_combining_mark_ahead_of_the_caret("«a ‹$x›cafe\u{301}¦»", json!({ "label": "x" }), None)]
    #[case::no_range("«a fo¦ ‹$x› b»", json!({ "label": "o" }), Some("a foo $x b"))]
    // The editor's word around the caret may be `fo$x` or `foo$x`.
    #[case::no_range_ahead_of_one("«a fo¦‹$x› b»", json!({ "label": "foo" }), None)]
    #[case::no_range_ahead_of_its_rest("«a fo¦o‹$x› b»", json!({ "label": "foo" }), None)]
    #[case::no_range_ahead_of_another_word("«a fo¦,o‹$x› b»", json!({ "label": "o" }), Some("a foo,o$x b"))]
    #[case::ahead_of_one_that_opens_the_block("«¦‹$x› b»", completing(0, 0, "a"), Some("a$x b"))]
    #[case::punctuation_ahead_of_the_caret("«a ‹$x›.foo¦»", json!({ "label": "x" }), None)]
    #[case::no_range_behind_no_word("«a ‹$(x)›¦ b»", json!({ "label": "o" }), Some("a $(x)o b"))]
    #[case::no_range_nor_a_word("«(‹$(x)›/¦»", json!({ "label": "o" }), Some("($(x)/o"))]
    // The editor's word ahead of the caret is `$x` or `$xfo`.
    #[case::no_range_behind_one("«a ‹$x›¦ b»", json!({ "label": "o" }), None)]
    #[case::no_range_in_a_longer_one("«a ‹$x›fo¦ b»", json!({ "label": "foo" }), None)]
    // The server's is `fo`.
    #[case::no_range_in_a_shorter_one("«f‹$(x)›o¦ b»", json!({ "label": "foo" }), None)]
    #[case::no_range_behind_a_word("«fo‹$(x)›¦ b»", json!({ "label": "foo" }), None)]
    fn the_caret_tells_the_side_of_text_left_out(
        #[case] marked: &str,
        #[case] item: serde_json::Value,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(accepted_at_caret(marked, item).as_deref(), expected);
    }

    #[test]
    fn both_ranges_of_an_insert_replace_edit_are_held_to_the_caret() {
        let range = |start: u32, end: u32| {
            json!({
                "start": { "line": 0, "character": start },
                "end": { "line": 0, "character": end }
            })
        };
        let item = |insert, replace| {
            json!({ "label": "foobar", "textEdit": {
                "insert": insert, "replace": replace, "newText": "foobar"
            } })
        };
        let marked = "«fo¦o‹$x›o b»";
        assert_eq!(
            accepted_at_caret(marked, item(range(0, 2), range(0, 3))).as_deref(),
            Some("foobar$xo b")
        );
        assert_eq!(
            accepted_at_caret(marked, item(range(0, 2), range(0, 4))),
            None
        );
    }

    /// Beside text left out: applied one after another they could reach it.
    #[rstest]
    #[case::overlapping(json!({ "label": "x", "textEdit": range_edit(0, 3) }), (1, 4), false)]
    #[case::side_by_side(json!({ "label": "x", "textEdit": range_edit(0, 3) }), (3, 4), true)]
    #[case::overlapping_when_replacing(
        json!({ "label": "x", "textEdit": {
            "insert": range_edit(0, 2)["range"], "replace": range_edit(0, 3)["range"], "newText": "x"
        } }),
        (2, 4),
        false
    )]
    #[case::overlapping_the_word(json!({ "label": "x" }), (1, 4), false)]
    #[case::the_rest_of_the_word(json!({ "label": "x" }), (2, 4), false)]
    #[case::behind_the_word(json!({ "label": "x" }), (5, 7), true)]
    fn additional_edits_that_overlap_the_primary_one_are_dropped(
        #[case] mut item: serde_json::Value,
        #[case] (start, end): (u32, u32),
        #[case] kept: bool,
    ) {
        let (_, region) = marked_region("«abcd ef‹$(T)›gh»");
        let offset = RegionOffset::of(&region);
        item["additionalTextEdits"] = json!([range_edit(start, end)]);
        let mut item: CompletionItem = serde_json::from_value(item).unwrap();
        let caret = Caret::new(Position::new(0, 2), &offset, &region.virtual_content);
        assert!(transform_completion_item(
            &mut item,
            &offset,
            Position::new(0, 13),
            Some(caret)
        ));
        assert_eq!(item.additional_text_edits.is_some(), kept);
    }

    /// The envelope of `item` as asked for at `caret` in `marked`, and it as
    /// served.
    fn served(marked: &str, caret: u32, item: serde_json::Value) -> CompletionItem {
        let (_, region) = marked_region(marked);
        let offset = RegionOffset::of(&region);
        let region_end = region_host_end(&region.virtual_content, &offset);
        let position = Position::new(0, caret);
        transform_completion_response_to_host(
            json!({ "jsonrpc": "2.0", "id": 1, "result": [item] }),
            &offset,
            region_end,
            Some(Caret::new(position, &offset, &region.virtual_content)),
            true,
            &EnvelopeContext {
                server_name: "server",
                injection_language: "test",
                incarnation: Some(1),
                host_uri: "file:///test",
                region_id: "region",
                offset: &offset,
                region_end: Some(region_end),
                host_layer: false,
            },
        )
        .unwrap()
        .items
        .remove(0)
    }

    /// `resolved` as served for the item that `served` was, if it is.
    fn resolved(
        marked: &str,
        served: &CompletionItem,
        resolved: serde_json::Value,
    ) -> Option<CompletionItem> {
        let (_, region) = marked_region(marked);
        let offset = RegionOffset::of(&region);
        let region_end = region_host_end(&region.virtual_content, &offset);
        let mut item = serde_json::from_value(resolved).unwrap();
        let caret = extract_envelope(served).unwrap().caret;
        transform_completion_item(&mut item, &offset, region_end, caret).then_some(item)
    }

    #[rstest]
    #[case::ahead(2)]
    #[case::behind(4)]
    fn a_resolved_insertion_stays_on_its_side_of_text_left_out(#[case] caret: u32) {
        let marked = "«a ‹$x› b»";
        let insertion = completing(2, 2, "foo");
        let served = served(marked, caret, insertion.clone());
        let resolved = resolved(marked, &served, insertion).expect("is served");
        assert_eq!(resolved.text_edit, served.text_edit);
    }

    #[rstest]
    #[case::the_same("«a ‹$x› b ‹$y› c»", true)]
    #[case::another_word("«a ‹$x› bb ‹$y› c»", false)]
    #[case::text_left_out_elsewhere("«a ‹$x› b  c‹$y›»", false)]
    #[case::a_wider_text_ahead("«a ‹$xxx› b ‹$y› c»", false)]
    #[case::a_new_text_ahead("«‹$z›a ‹$x› b ‹$y› c»", false)]
    #[case::another_line("\n«a ‹$x› b ‹$y› c»", false)]
    #[case::another_column("  «a ‹$x› b ‹$y› c»", false)]
    fn a_caret_is_good_only_while_the_text_around_it_is_as_it_was(
        #[case] live: &str,
        #[case] expected: bool,
    ) {
        for item in [json!({ "label": "x" }), completing(3, 4, "x")] {
            let served = served("«a ‹$x› b ‹$y› c»", 6, item);
            let envelope = extract_envelope(&served).unwrap();
            let (_, live) = marked_region(live);
            let holds = envelope.offset.still_holds_at(
                envelope.caret,
                &RegionOffset::of(&live),
                &live.virtual_content,
            );
            assert_eq!(holds, expected);
        }
    }

    #[rstest]
    #[case::nothing_left_out("«a foo c»", true)]
    #[case::text_left_out_since("«a ‹$x›foo»", false)]
    fn an_item_without_a_caret_is_good_only_where_nothing_is_left_out(
        #[case] live: &str,
        #[case] expected: bool,
    ) {
        let served = served("«a foo»", 2, completing(2, 2, "x"));
        let envelope = extract_envelope(&served).unwrap();
        assert_eq!(envelope.caret, None);
        let (_, live) = marked_region(live);
        let holds = envelope.offset.still_holds_at(
            envelope.caret,
            &RegionOffset::of(&live),
            &live.virtual_content,
        );
        assert_eq!(holds, expected);
    }

    #[test]
    fn a_resolved_replacement_on_the_other_side_of_text_left_out_is_refused() {
        let marked = "«a ‹$x›foo»";
        let served = served(marked, 2, completing(2, 2, "bar"));
        assert_eq!(resolved(marked, &served, completing(2, 5, "bar")), None);
    }

    #[rstest]
    #[case::overlapping((0, 2), false)]
    #[case::apart((3, 5), true)]
    #[case::behind_the_caret((1, 2), false)]
    fn resolved_edits_that_overlap_the_word_around_the_caret_are_dropped(
        #[case] (start, end): (u32, u32),
        #[case] kept: bool,
    ) {
        let marked = "«ab cd ‹$(T)›»";
        let served = served(marked, 1, json!({ "label": "abc" }));
        let answer = json!({
            "label": "abc", "additionalTextEdits": [range_edit(start, end)]
        });
        let resolved = resolved(marked, &served, answer).expect("is served");
        assert_eq!(resolved.additional_text_edits.is_some(), kept);
    }

    /// Without one an insertion could be on either side.
    #[test]
    fn an_insertion_at_text_left_out_needs_a_caret() {
        let (_, region) = marked_region("«a ‹$x› b»");
        let offset = RegionOffset::of(&region);
        let resolved = |start, end| {
            let mut item = serde_json::from_value(completing(start, end, "foo")).unwrap();
            transform_completion_item(&mut item, &offset, Position::new(0, 6), None)
        };
        assert!(!resolved(2, 2));
        assert!(resolved(0, 1));
        assert!(resolved(3, 4));
    }

    #[test]
    fn an_envelope_has_only_the_text_left_out_of_the_items_lines() {
        let (_, region) = marked_region("«a ‹$x› b\nc ‹$y› d\ne ‹$z› f»");
        let offset = RegionOffset::of(&region);
        let region_end = region_host_end(&region.virtual_content, &offset);
        let mut item = completing(3, 4, "bar");
        for end in ["start", "end"] {
            item["textEdit"]["range"][end]["line"] = json!(1);
        }
        let response = json!({ "jsonrpc": "2.0", "id": 1, "result": [item, { "label": "e" }] });
        let list = transform_completion_response_to_host(
            response,
            &offset,
            region_end,
            Some(Caret::new(
                Position::new(1, 6),
                &offset,
                &region.virtual_content,
            )),
            true,
            &EnvelopeContext {
                server_name: "server",
                injection_language: "test",
                incarnation: Some(1),
                host_uri: "file:///test",
                region_id: "region",
                offset: &offset,
                region_end: Some(region_end),
                host_layer: false,
            },
        )
        .unwrap();
        let left_out = |item: &CompletionItem| {
            let data = item.data.as_ref().unwrap();
            data["kakehashi"]["offset"]["left_out"].clone()
        };
        assert_eq!(left_out(&list.items[0]), json!([[1, 2, 2, "b", "b", true]]));
        assert_eq!(left_out(&list.items[1]), json!(null));
        let envelope = extract_envelope(&list.items[0]).unwrap();
        assert_eq!(envelope.offset.left_out, region.left_out[1..2]);
    }
}
