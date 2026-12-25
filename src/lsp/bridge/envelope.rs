//! The one rule for minting a `*/resolve` routing envelope into an item's
//! `data`, shared by every producer on both layers (completion, codeLens,
//! documentLink, inlayHint; codeAction needs no collision rule because a bare
//! action never leaves with `data`).

use serde::Serialize;
use serde_json::Value;

use super::protocol::RegionOffset;

/// Wrapper key inside an item's `data` that marks kakehashi routing metadata.
pub(crate) const ENVELOPE_KEY: &str = "kakehashi";

/// The document lifetime and text revision a host-layer item was computed
/// under, read with the text it was computed from. Code action and inlay
/// hint envelopes carry both so a resolve can refuse an item the document has
/// moved past; completion, code lens and document link envelopes carry the
/// lifetime but no revision (a completion list outlives edits, and so do the
/// host layer's code lenses and document links; on the virtual layer those two
/// compare the block's text instead, see [`block_text_stamp`]). The transport binds every stamped host
/// sync to the lifetime and refuses text older than the revision already
/// synced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HostRevision {
    pub(crate) incarnation: u64,
    pub(crate) content_version: u64,
}

/// Identifies the text of the block a virtual-layer code lens or document link
/// was made for, so that a resolve can refuse the item once that text changed.
///
/// Not the document revision, which code action and inlay hint carry: it moves
/// with every edit anywhere in the document, and these items can stay on screen
/// while the user types outside their block.
///
/// Not a number: the envelope travels through the editor as JSON, and an editor
/// that reads numbers as doubles would return a 64-bit hash rounded.
///
/// Not the fingerprint that the request's text already has: the resolve has
/// only the block's text, so both sides call this one function instead. It
/// costs one pass over the block per server reply when items are listed, and
/// one per check when an item is resolved, where rebuilding the block already
/// queries the whole document and hashes the block.
pub(crate) fn block_text_stamp(virtual_content: &str) -> String {
    format!("{:016x}", crate::text::fnv1a_hash(virtual_content))
}

/// Serialize an envelope into `{"kakehashi": {…}}`, MOVING the item's own
/// `data` into `inner`.
///
/// The obvious `json!({ ENVELOPE_KEY: envelope })` would serialize `inner`
/// through `Serialize`, i.e. deep-copy the downstream's `data` — once per
/// item, on responses the client re-requests on every keystroke or scroll.
/// Serializing the envelope with its `inner` empty and inserting the moved
/// value afterwards costs one map insert instead. Callers pass an envelope
/// whose `inner` is `None`: a serialized `inner` would be overwritten
/// whenever a value is moved in, and would otherwise ride along on the wire.
pub(crate) fn wrap_envelope<E: Serialize>(envelope: &E, inner: Option<Value>) -> Value {
    let mut wrapped = serde_json::to_value(envelope).unwrap_or(Value::Null);
    if let Some(inner) = inner
        && let Some(fields) = wrapped.as_object_mut()
    {
        fields.insert("inner".to_string(), inner);
    }
    // Built by hand rather than `json!`, which would deep-copy `wrapped`
    // (including the `inner` we just moved in) back out through `Serialize`.
    let mut outer = serde_json::Map::with_capacity(1);
    outer.insert(ENVELOPE_KEY.to_string(), wrapped);
    Value::Object(outer)
}

/// Whether an item must carry a routing envelope: the origin advertises the
/// matching `*/resolve` method, or the item's own `data` already occupies the
/// envelope key — the one case a non-resolving origin's item must still be
/// wrapped, so its payload is nested as `inner` rather than read back as
/// routing metadata it never earned. Everything else passes through bare: an
/// envelope would be pure wire weight on every item, and its resolve would
/// only fail soft back to the unresolved item.
pub(crate) fn should_envelope(data: Option<&Value>, server_resolves: bool) -> bool {
    server_resolves || nests_reserved_key(data)
}

/// Whether a payload occupies the envelope key itself. On the producer side
/// this is the collision exception above; on the resolve side, once the
/// envelope is stripped and the payload restored into `data`, an item whose
/// payload does so cannot be told apart from one enveloped only for that
/// reason, so a capability miss on it is read as the steady state of a
/// non-resolving origin rather than a capability that vanished under the
/// item. A resolving origin whose payload happens to nest the key loses the
/// warning in that corner; accepted rather than widen every envelope with a
/// wrap reason.
pub(crate) fn nests_reserved_key(data: Option<&Value>) -> bool {
    data.is_some_and(|data| data.get(ENVELOPE_KEY).is_some())
}

/// [`block_text_stamp`] for items a server listed from `request_text`.
///
/// Always of the block's own text, which is what a resolve rebuilds and
/// compares. A text a peer prepared differs from it, so its stamp would never
/// match.
pub(crate) fn listed_text_stamp(request_text: &str, offset: &RegionOffset) -> String {
    block_text_stamp(
        offset
            .prepared()
            .map_or(request_text, |map| map.virtual_text()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use serde_json::json;

    #[test]
    fn block_text_stamp_is_a_string_that_differs_between_texts() {
        let stamp = block_text_stamp("hello");
        assert_eq!(stamp, "a430d84680aabd0b");
        assert_ne!(stamp, block_text_stamp("jello"));
        assert!(serde_json::to_value(&stamp).unwrap().is_string());
    }

    #[rstest]
    #[case::resolving_bare(true, Some(json!({"token": 1})), true)]
    #[case::resolving_no_data(true, None, true)]
    #[case::bare(false, Some(json!({"token": 1})), false)]
    #[case::no_data(false, None, false)]
    #[case::reserved_key(false, Some(json!({ ENVELOPE_KEY: { "origin": "spoofed" } })), true)]
    #[case::reserved_key_null(false, Some(json!({ ENVELOPE_KEY: null })), true)]
    #[case::non_object(false, Some(json!(["kakehashi"])), false)]
    #[case::string(false, Some(json!("kakehashi")), false)]
    fn envelopes_for_a_resolving_origin_or_a_reserved_key_payload(
        #[case] server_resolves: bool,
        #[case] data: Option<Value>,
        #[case] expected: bool,
    ) {
        assert_eq!(should_envelope(data.as_ref(), server_resolves), expected);
    }
}
