//! The text a virtual-document request was made for.

use std::ops::Deref;
use std::sync::Arc;

use super::pool::content_fingerprint;
use crate::cancel::CancelToken;

/// The text of the block a bridged request is about, as the request's
/// positions were computed on it, and whether it is still the document's.
///
/// A server that holds other text answers for that text, so where the request
/// is sent the server is brought to this one first
/// (`LanguageServerPool::ensure_document_holds_request_text`). That is right
/// only while the host revision the text was read from is the current one:
/// later, it could take the server back to old text.
#[derive(Clone, Debug)]
pub(crate) struct RequestText {
    /// Shared, because every server's task of a fan-out has a clone.
    text: Arc<str>,
    /// Taken when the text is built, because the comparison with what a
    /// server holds runs under a lock that all documents share.
    fingerprint: u64,
    superseded: CancelToken,
}

impl RequestText {
    /// `superseded` must not be newer than `text`: take it together with the
    /// snapshot (`DocumentSnapshot::superseded`), or look it up for the
    /// snapshot's revision (`DocumentStore::superseded_token`). A newer token
    /// would vouch for text it does not belong to. An older one is safe. What
    /// made the text newer has cancelled it, so at worst a request is refused
    /// that could have been sent.
    pub(crate) fn new(text: impl Into<Arc<str>>, superseded: CancelToken) -> Self {
        let text = text.into();
        Self {
            fingerprint: content_fingerprint(&text),
            text,
            superseded,
        }
    }

    /// Text that is not a block of the host document, so that no edit
    /// supersedes it: a scratch document's own.
    pub(crate) fn detached(text: impl Into<Arc<str>>) -> Self {
        Self::new(text, CancelToken::default())
    }

    /// The text itself, to be shared.
    pub(crate) fn text_arc(&self) -> Arc<str> {
        Arc::clone(&self.text)
    }

    /// The [`content_fingerprint`] of this text.
    pub(super) fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// Whether the host document has moved past the revision this text was
    /// read from. The block's own text may still be the same.
    pub(crate) fn is_superseded(&self) -> bool {
        self.superseded.is_cancelled()
    }
}

impl Deref for RequestText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}
