//! Which answer of the peer each version of a prepared document was made from,
//! so that a push can be placed through the answer of the version it names.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use super::ConnectionKey;
use crate::error::LockResultExt;
use crate::lsp::bridge::protocol::Answer;

const MAX_KEPT: usize = 32;

/// Each answer with the first version made from it, oldest first. Empty while
/// the document is closed.
type History = VecDeque<(i32, Option<Arc<Answer>>)>;

/// Documents that have only ever been sent as they are have no history, and
/// cost nothing.
#[derive(Default)]
pub(super) struct SentAnswers(Mutex<HashMap<ConnectionKey, HashMap<String, History>>>);

impl SentAnswers {
    /// `version` is about to be sent. Called before that, because the server
    /// may push for it at once. If the send then fails, [`Self::take_back`] it.
    pub(super) fn record(
        &self,
        connection: &ConnectionKey,
        uri: &str,
        version: i32,
        answer: Option<&Arc<Answer>>,
    ) {
        let mut connections = self.lock();
        let known = connections
            .get(connection)
            .is_some_and(|documents| documents.contains_key(uri));
        if !known && answer.is_none() {
            return;
        }
        let history = connections
            .entry(connection.clone())
            .or_default()
            .entry(uri.to_string())
            .or_insert_with(|| VecDeque::from([(i32::MIN, None)]));
        while history.back().is_some_and(|(from, _)| *from >= version) {
            history.pop_back();
        }
        if history
            .back()
            .is_none_or(|(_, last)| last.as_ref() != answer)
        {
            history.push_back((version, answer.cloned()));
        }
        if history.len() > MAX_KEPT {
            history.pop_front();
        }
    }

    /// `version` was not sent after all. A push that names none would be taken for
    /// one for it.
    pub(super) fn take_back(&self, connection: &ConnectionKey, uri: &str, version: i32) {
        if let Some(history) = self
            .lock()
            .get_mut(connection)
            .and_then(|documents| documents.get_mut(uri))
        {
            history.retain(|(from, _)| *from != version);
        }
    }

    /// What the push of a server for `version` was made from: the inner `None`
    /// for the block as it is, the outer one if that is not known any more. A
    /// push without a version counts as made for the text last sent. A server
    /// does not go back, so what is older than its push is forgotten, unless the
    /// push is from a process that is not current.
    pub(super) fn made_from(
        &self,
        connection: &ConnectionKey,
        uri: &str,
        version: Option<i32>,
        is_current: impl FnOnce() -> bool,
    ) -> Option<Option<Arc<Answer>>> {
        let mut connections = self.lock();
        // Under the lock: a purge ends the generation before it clears the records.
        if !is_current() {
            return None;
        }
        let Some(history) = connections
            .get_mut(connection)
            .and_then(|documents| documents.get_mut(uri))
        else {
            return Some(None);
        };
        let Some(version) = version else {
            let answer = history.back().map(|(_, answer)| answer.clone());
            // The last one may be taken back yet.
            history.drain(..history.len().saturating_sub(2));
            return answer;
        };
        let index = history.iter().rposition(|(from, _)| *from <= version)?;
        history.drain(..index);
        history.front().map(|(_, answer)| answer.clone())
    }

    /// Whether a prepared text was ever sent on the connection, be it by a process
    /// that has been replaced since.
    pub(super) fn knows(&self, connection: &ConnectionKey) -> bool {
        self.lock().contains_key(connection)
    }

    /// Pushes for a closed document are late ones, and are dropped.
    pub(super) fn close(&self, connection: &ConnectionKey, uri: &str) {
        if let Some(history) = self
            .lock()
            .get_mut(connection)
            .and_then(|documents| documents.get_mut(uri))
        {
            history.clear();
        }
    }

    pub(super) fn purge(&self, connection: &ConnectionKey) {
        if let Some(documents) = self.lock().get_mut(connection) {
            documents.clear();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ConnectionKey, HashMap<String, History>>> {
        self.0.lock().recover_poison("SentAnswers")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::bridge::protocol::answer_for_test;

    const URI: &str = "file:///block.bash";

    /// The answer `a<placeholder>` for the block `a${x}`.
    fn answer(placeholder: &str) -> Arc<Answer> {
        answer_for_test("a    ", 1..5, "${x}", placeholder)
    }

    struct Records {
        answers: SentAnswers,
        connection: ConnectionKey,
    }

    impl Records {
        fn new() -> Self {
            Self {
                answers: SentAnswers::default(),
                connection: ConnectionKey::for_server("server"),
            }
        }

        fn sent(&self, version: i32, answer: Option<&Arc<Answer>>) {
            self.answers.record(&self.connection, URI, version, answer);
        }

        fn made_from(&self, version: Option<i32>) -> Option<Option<Arc<Answer>>> {
            self.answers
                .made_from(&self.connection, URI, version, || true)
        }
    }

    #[test]
    fn a_push_without_a_version_is_not_for_a_text_that_was_never_sent() {
        let records = Records::new();
        let [first, second] = [answer("_"), answer("__")];
        records.sent(1, Some(&first));
        records.sent(2, Some(&second));
        // One that comes in between must not cost the first its place.
        records.made_from(None);
        records.answers.take_back(&records.connection, URI, 2);
        assert_eq!(records.made_from(None), Some(Some(first)));
    }

    #[test]
    fn a_push_is_made_from_the_answer_of_its_version() {
        let records = Records::new();
        let (first, second) = (answer("_"), answer("__"));
        records.sent(1, None);
        records.sent(2, Some(&first));
        records.sent(3, Some(&second));
        assert_eq!(records.made_from(Some(1)), Some(None));
        assert_eq!(records.made_from(Some(2)), Some(Some(first)));
        assert_eq!(records.made_from(Some(3)), Some(Some(second.clone())));
        assert_eq!(records.made_from(None), Some(Some(second)));
    }

    #[test]
    fn a_version_with_the_answer_of_the_one_before_finds_it() {
        let records = Records::new();
        let same = answer("_");
        records.sent(2, Some(&same));
        records.sent(3, Some(&same));
        assert_eq!(records.made_from(Some(3)), Some(Some(same)));
    }

    #[test]
    fn a_server_does_not_go_back_to_a_version_before_its_last_push() {
        let records = Records::new();
        records.sent(1, Some(&answer("_")));
        records.sent(2, Some(&answer("__")));
        assert!(records.made_from(Some(2)).is_some());
        assert_eq!(records.made_from(Some(1)), None);
    }

    #[test]
    fn a_push_for_a_version_long_gone_is_not_placed() {
        let records = Records::new();
        let answers = [answer("_"), answer("__")];
        for version in 0..100 {
            records.sent(version, Some(&answers[version as usize % 2]));
        }
        assert_eq!(records.made_from(Some(1)), None);
        assert_eq!(
            records.made_from(Some(98)),
            Some(Some(Arc::clone(&answers[0])))
        );
    }

    #[test]
    fn a_push_for_a_closed_document_is_not_placed_nor_one_from_before_a_reopen() {
        let records = Records::new();
        records.sent(4, Some(&answer("_")));
        records.answers.close(&records.connection, URI);
        assert_eq!(records.made_from(Some(4)), None);
        assert_eq!(records.made_from(None), None);
        // Versions go on counting.
        let reopened = answer("__");
        records.sent(5, Some(&reopened));
        assert_eq!(records.made_from(Some(4)), None);
        assert_eq!(records.made_from(Some(5)), Some(Some(reopened)));
    }

    #[test]
    fn a_new_process_has_none_of_the_answers_of_the_one_before() {
        let records = Records::new();
        records.sent(3, Some(&answer("_")));
        records.answers.purge(&records.connection);
        assert_eq!(records.made_from(Some(3)), Some(None));
    }

    #[test]
    fn a_document_no_peer_ever_changed_has_no_record() {
        let records = Records::new();
        records.sent(1, None);
        records.answers.close(&records.connection, URI);
        assert_eq!(records.made_from(Some(1)), Some(None));
        assert!(records.answers.lock().is_empty());
    }
}
