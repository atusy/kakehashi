//! The text a virtual-document request was made for.

use std::ops::Deref;

/// The text of the block a bridged request is about, as the request's
/// positions were computed on it. A type of its own, so that it cannot be
/// confused with other text on the way to where the request is sent.
#[derive(Clone, Debug)]
pub(crate) struct RequestText {
    text: String,
}

impl RequestText {
    pub(crate) fn new(text: String) -> Self {
        Self { text }
    }

    /// Text that is not a block of the host document: a scratch document's
    /// own.
    pub(crate) fn detached(text: impl Into<String>) -> Self {
        Self::new(text.into())
    }
}

impl Deref for RequestText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}
