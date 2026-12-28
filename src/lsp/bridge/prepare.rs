//! Blocks whose text a peer prepares before other servers see it
//! (`kakehashi/virtualDocument/prepare`).
//!
//! Each such block has one slot, which holds the question last asked for it.
//! Whoever needs the text first asks, all others share the question. Whoever
//! sends the text checks it against the slot by [`admit`].

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::watch;
use url::Url;

use super::coordinator::{BridgeInjection, ResolvedServerConfig};
use super::pool::{BlockText, ConnectionHandle, INIT_TIMEOUT_SECS, LanguageServerPool};
use super::protocol::{
    Answer, JsonRpcNotification, JsonRpcRequest, PrepareResult, RequestId, Segment,
    VirtualDocumentUri, apply_prepare_result, segments,
};
use crate::config::settings::{BridgeServerConfig, VIRTUAL_DOCUMENT_PREPARE_METHOD};
use crate::error::LockResultExt;
use crate::language::injection::{ResolvedInjection, VirtualGap};
use crate::text::terminal::escape_terminal_controls;

/// How long the peer may take for an answer once it is up, and how long a
/// request waits for one, whether it is up or not.
const PREPARE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A reason can hold anything, a position for instance, and be another one each
/// time.
const MAX_REPORTED_FAILURES: usize = 100;

/// Which state of the document, the settings and the languages a block was read
/// under.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) incarnation: u64,
    pub(crate) content_version: u64,
    pub(crate) settings: u64,
    pub(crate) languages: u64,
}

impl Stamp {
    /// The newer of both, each part by itself.
    fn max(self, other: Self) -> Self {
        Self {
            incarnation: self.incarnation.max(other.incarnation),
            content_version: self.content_version.max(other.content_version),
            settings: self.settings.max(other.settings),
            languages: self.languages.max(other.languages),
        }
    }
}

/// Who prepares the blocks of a language.
#[derive(Clone, Debug)]
pub(crate) enum Peer {
    /// Nobody is named: servers get the blocks as they are.
    Nobody,
    /// No server is named that serves the language, and this one is unknown or
    /// disabled.
    Missing(String),
    Server(ResolvedServerConfig),
}

/// One block as a snapshot of its host has it.
pub(crate) struct Block<'a> {
    pub(crate) host_uri: &'a Url,
    pub(crate) host_language: &'a str,
    pub(crate) host_text: &'a str,
    pub(crate) language: &'a str,
    pub(crate) region_id: &'a str,
    pub(crate) virtual_text: &'a str,
    pub(crate) gaps: &'a [VirtualGap],
}

impl<'a> Block<'a> {
    pub(crate) fn of_region(
        host_uri: &'a Url,
        host_language: &'a str,
        host_text: &'a str,
        region: &'a ResolvedInjection,
    ) -> Self {
        Self {
            host_uri,
            host_language,
            host_text,
            language: &region.injection_language,
            region_id: &region.region.region_id,
            virtual_text: &region.virtual_content,
            gaps: &region.gaps,
        }
    }
}

/// Everything an answer depends on. The settings generation is a part of it
/// because the peer can be told of new settings without being started anew.
#[derive(Debug, PartialEq)]
struct Key {
    peer: String,
    config: Arc<BridgeServerConfig>,
    settings: u64,
    host_language: String,
    language: String,
    virtual_text: String,
    segments: Vec<Segment>,
}

#[derive(Clone, Debug)]
enum State {
    Pending,
    Ready(Arc<Answer>),
    Failed {
        /// The peer gave no answer, or one that says to ask again, which the next
        /// edit does. Any other failure stands for its key.
        unanswered: bool,
    },
    /// Another question took the slot, or the block is gone.
    Dropped,
}

/// What the peer was asked about one block, and what came of it.
#[derive(Debug)]
pub(crate) struct Question {
    /// `None` for one that was out of date before it was asked.
    key: Option<Key>,
    state: watch::Sender<State>,
}

/// A block's text as the peer wants it.
#[derive(Clone, Debug)]
pub(crate) struct Prepared {
    pub(super) question: Arc<Question>,
    pub(crate) answer: Arc<Answer>,
}

impl Question {
    fn new(key: Option<Key>, state: State) -> Arc<Self> {
        Arc::new(Self {
            key,
            state: watch::Sender::new(state),
        })
    }

    #[cfg(test)]
    pub(crate) fn pending_for_test() -> Arc<Self> {
        Self::new(None, State::Pending)
    }

    #[cfg(test)]
    pub(crate) fn refused_for_test() -> Arc<Self> {
        Self::new(None, State::Failed { unanswered: false })
    }

    pub(crate) fn is_pending(&self) -> bool {
        matches!(*self.state.borrow(), State::Pending)
    }

    /// Whether a newer text was asked about before this one, or the host is gone.
    pub(crate) fn was_too_late(&self) -> bool {
        self.key.is_none()
    }

    pub(crate) fn has_failed(&self) -> bool {
        matches!(*self.state.borrow(), State::Failed { .. })
    }

    /// Wait for the answer. An error if there is none: the peer has failed, or
    /// the text asked about is out of date.
    pub(crate) async fn prepared(self: &Arc<Self>) -> io::Result<Prepared> {
        let mut state = self.state.subscribe();
        let state = state
            .wait_for(|state| !matches!(state, State::Pending))
            .await
            .expect("the question holds the sender")
            .clone();
        match state {
            State::Ready(answer) => Ok(self.with(answer)),
            State::Failed { .. } => Err(io::Error::other(
                "bridge: the peer could not prepare this block",
            )),
            State::Pending | State::Dropped => Err(io::Error::other(
                "bridge: the block changed while the peer prepared it",
            )),
        }
    }

    fn with(self: &Arc<Self>, answer: Arc<Answer>) -> Prepared {
        Prepared {
            question: Arc::clone(self),
            answer,
        }
    }

    /// [`Self::prepared`], if the answer is in. Reads the state itself: a future
    /// that is ready can still be pending when its task has run for long.
    pub(super) fn now_or_never(self: &Arc<Self>) -> Option<Prepared> {
        match &*self.state.borrow() {
            State::Ready(answer) => Some(self.with(answer.clone())),
            _ => None,
        }
    }

    /// [`Self::prepared`] for a request, which gives up in the end.
    pub(crate) async fn prepared_in_time(self: &Arc<Self>) -> io::Result<Prepared> {
        tokio::time::timeout(PREPARE_TIMEOUT, self.prepared())
            .await
            .unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "bridge: the peer has not prepared this block yet",
                ))
            })
    }

    async fn dropped(&self) {
        let mut state = self.state.subscribe();
        let _ = state
            .wait_for(|state| matches!(state, State::Dropped))
            .await;
    }

    /// The first end stands.
    fn settle(&self, end: State) -> bool {
        self.state.send_if_modified(|state| {
            let pending = matches!(state, State::Pending);
            if pending {
                *state = end;
            }
            pending
        })
    }
}

/// The question a block's servers get their text from.
struct Slot {
    question: Arc<Question>,
    /// The newest version of the host that it was asked for.
    content_version: u64,
}

/// The slots of one host's blocks.
#[derive(Default)]
pub(in crate::lsp::bridge) struct Slots {
    by_region: HashMap<String, Slot>,
    /// The newest of each part that anybody asked under, also about a block
    /// without a slot. If something changed between two reads of an asker, this
    /// is newer than any stamp so far, and whoever reads next has it.
    newest: Stamp,
}

impl Slots {
    pub(in crate::lsp::bridge) fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.by_region.retain(|region_id, _| keep(region_id));
    }

    /// Whether nobody asked under anything newer than `stamp` yet.
    fn is_newest(&mut self, stamp: Stamp) -> bool {
        self.newest = self.newest.max(stamp);
        self.newest == stamp
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.question.settle(State::Dropped);
    }
}

/// What came of bringing a block's servers up to date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Forwarded {
    Done,
    /// Some server's queue was full.
    NotQueued,
    /// Another text of the block came first.
    Overtaken,
    /// The block has no text for servers, and is not open anywhere.
    Closed,
}

/// What may be done with a text that a server is to have.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Admission {
    /// It has it, and reads its positions as the sender does.
    Held,
    Send,
    /// The text is not, or no longer, what the block's servers get.
    Refuse,
}

/// The one rule for sending a block's text to a server, asked where nothing else
/// can be sent for the block in between. `slot` is the block's present question,
/// `asked` the one the text comes from: `None` for the block as it is.
pub(super) fn admit(
    slot: Option<&Arc<Question>>,
    asked: Option<&Arc<Question>>,
    held: bool,
    superseded: bool,
) -> Admission {
    let current = match (slot, asked) {
        (None, None) => true,
        (Some(slot), Some(asked)) => Arc::ptr_eq(slot, asked),
        _ => false,
    };
    if slot.is_some_and(|question| question.has_failed()) {
        Admission::Refuse
    } else if held {
        Admission::Held
    } else if current && !superseded {
        Admission::Send
    } else {
        Admission::Refuse
    }
}

struct Underway(Arc<watch::Sender<usize>>);

impl Drop for Underway {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

/// Takes a request back unless it is answered.
struct Unanswered<'a> {
    handle: &'a ConnectionHandle,
    /// `None` once it is.
    request: Option<RequestId>,
}

impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        let Some(request) = self.request else {
            return;
        };
        self.handle.router().retire_on_timeout(request);
        let cancel = JsonRpcNotification::new(
            "$/cancelRequest",
            serde_json::json!({ "id": request.as_i64() }),
        );
        self.handle.send_notification(cancel);
    }
}

/// Why there is no answer, and [`State::Failed::unanswered`].
struct Failure {
    reason: String,
    unanswered: bool,
}

impl Failure {
    fn unanswered(error: impl std::fmt::Display) -> Self {
        Self {
            reason: error.to_string(),
            unanswered: true,
        }
    }

    fn invalid(error: impl std::fmt::Display) -> Self {
        Self {
            reason: error.to_string(),
            unanswered: false,
        }
    }
}

fn parse_response(response: &serde_json::Value) -> Result<Option<PrepareResult>, Failure> {
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        // RequestFailed is an answer. The codes before it tell a client that it
        // may ask again: ServerCancelled, ContentModified, RequestCancelled.
        let ask_again = matches!(error["code"].as_i64(), Some(-32802..=-32800));
        return Err(Failure {
            reason: format!("it answered with an error: {error}"),
            unanswered: ask_again,
        });
    }
    let result = response
        .get("result")
        .ok_or_else(|| Failure::invalid("its response has no result"))?;
    <Option<PrepareResult> as serde::Deserialize>::deserialize(result).map_err(Failure::invalid)
}

impl LanguageServerPool {
    /// The question for `block`, asked now if it is not out yet, or `None` if
    /// its servers get it as it is. A question that is out for an older text is
    /// taken back.
    pub(crate) fn ask_to_prepare(
        self: &Arc<Self>,
        block: &Block<'_>,
        peer: &Peer,
        stamp: Stamp,
    ) -> Option<Arc<Question>> {
        let host = self
            .host_virtual_contents(block.host_uri)
            .filter(|host| host.incarnation == stamp.incarnation);
        let (name, config) = match peer {
            Peer::Nobody => {
                if let Some(host) = host {
                    let mut slots = host.slots();
                    if slots.is_newest(stamp) {
                        slots.by_region.remove(block.region_id);
                    }
                }
                return None;
            }
            Peer::Missing(name) => (name.as_str(), None),
            Peer::Server(server) => (server.server_name.as_str(), Some(&server.config)),
        };
        // Closed, or opened anew.
        let Some(host) = host else {
            return Some(Question::new(None, State::Dropped));
        };
        let key = Key {
            peer: name.to_string(),
            config: config.cloned().unwrap_or_default(),
            settings: stamp.settings,
            host_language: block.host_language.to_string(),
            language: block.language.to_string(),
            virtual_text: block.virtual_text.to_string(),
            segments: segments(block.virtual_text, block.host_text, block.gaps),
        };
        let mut slots = host.slots();
        let is_newest = slots.is_newest(stamp);
        match slots.by_region.get_mut(block.region_id) {
            Some(slot) if slot.question.key.as_ref() == Some(&key) => {
                let ask_again = stamp.content_version > slot.content_version
                    && matches!(
                        *slot.question.state.borrow(),
                        State::Failed { unanswered: true }
                    );
                if !is_newest || !ask_again {
                    if is_newest {
                        slot.content_version = stamp.content_version;
                    }
                    return Some(Arc::clone(&slot.question));
                }
            }
            _ if !is_newest => return Some(Question::new(None, State::Dropped)),
            _ => {}
        }
        self.has_prepare_slots.store(true, Ordering::SeqCst);
        let question = Question::new(Some(key), State::Pending);
        let slot = Slot {
            question: Arc::clone(&question),
            content_version: stamp.content_version,
        };
        slots.by_region.insert(block.region_id.to_string(), slot);
        // What a server that opens the block late would get without its peer.
        host.forget_content(block.language, block.region_id);
        drop(slots);
        drop(host);

        let config = config.cloned();
        let pool = Arc::clone(self);
        let host_uri = block.host_uri.clone();
        let region_id = block.region_id.to_string();
        let asked = Arc::clone(&question);
        tokio::spawn(async move {
            let answer = tokio::select! {
                biased;
                () = asked.dropped() => return,
                answer = pool.consult(&asked, config, &host_uri, &region_id, stamp) => answer,
            };
            let key = asked.key.as_ref().expect("asked with a key");
            match answer {
                Ok(answer) => {
                    asked.settle(State::Ready(Arc::new(answer)));
                }
                Err(failure) => {
                    let settled = asked.settle(State::Failed {
                        unanswered: failure.unanswered,
                    });
                    if settled {
                        pool.warn_of_prepare_failure(key, &failure.reason);
                    }
                }
            }
        });
        Some(question)
    }

    /// Say why servers do not get a block, once for each reason. Typing in one
    /// that the peer refuses would repeat it otherwise.
    fn warn_of_prepare_failure(&self, key: &Key, reason: &str) {
        // An error can hold a whole stack trace.
        let message = format!(
            "{} could not prepare a block of {} in {}, so no other language server gets it: {:.500}",
            escape_terminal_controls(&key.peer),
            escape_terminal_controls(&key.language),
            escape_terminal_controls(&key.host_language),
            escape_terminal_controls(reason),
        );
        let mut reported = self
            .reported_prepare_failures
            .lock()
            .recover_poison("LanguageServerPool::reported_prepare_failures");
        if reported.len() < MAX_REPORTED_FAILURES && reported.insert(message.clone()) {
            log::warn!(target: "kakehashi::bridge::prepare", "{message}");
            self.warn_to_editor(message);
        } else {
            log::debug!(target: "kakehashi::bridge::prepare", "{message}");
        }
    }

    /// Count a block that waits for its peer until the guard is dropped.
    pub(crate) fn prepared_block_underway(&self) -> impl Send + 'static {
        self.prepared_blocks_underway
            .send_modify(|count| *count += 1);
        Underway(Arc::clone(&self.prepared_blocks_underway))
    }

    /// Wait until no block waits for its peer.
    pub(crate) async fn wait_for_prepared_blocks(&self) {
        let mut underway = self.prepared_blocks_underway.subscribe();
        let _ = underway.wait_for(|count| *count == 0).await;
    }

    /// The question in the slot of a block, if it has one.
    pub(super) fn prepare_slot(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
    ) -> Option<Arc<Question>> {
        self.slot_question(host_uri, virtual_uri.region_id())
            // Formatting has scratch documents of its own beside the block's.
            .filter(|question| {
                let key = question.key.as_ref();
                key.is_some_and(|key| key.language == virtual_uri.language())
            })
    }

    fn slot_question(&self, host_uri: &Url, region_id: &str) -> Option<Arc<Question>> {
        // Asked for each block that is sent, also where nobody names a peer.
        if !self.has_prepare_slots.load(Ordering::SeqCst) {
            return None;
        }
        let host = self.host_virtual_contents(host_uri)?;
        let slots = host.slots();
        let slot = slots.by_region.get(region_id)?;
        Some(Arc::clone(&slot.question))
    }

    /// Send the servers that have a prepared block open its text, once the
    /// answer is in. Closes it there if the peer has failed.
    pub(crate) async fn forward_prepared_block(
        &self,
        host_uri: &Url,
        injection: &BridgeInjection,
        question: &Arc<Question>,
    ) -> Forwarded {
        let Ok(host_uri_lsp) = crate::lsp::lsp_impl::url_to_uri(host_uri) else {
            return Forwarded::NotQueued;
        };
        let virtual_uri =
            VirtualDocumentUri::new(&host_uri_lsp, &injection.language, &injection.region_id);
        match question.prepared().await {
            Ok(prepared) => {
                let text = BlockText::of(&injection.content, Some(&prepared.answer));
                self.forward_block(host_uri, &virtual_uri, text, Some(question))
                    .await
            }
            Err(_) if question.has_failed() => {
                self.close_unprepared_docs(host_uri, &virtual_uri, question)
                    .await;
                if self.is_unprepared(host_uri, &injection.region_id, question) {
                    Forwarded::Closed
                } else {
                    // The peer was asked again meanwhile. The block's servers may
                    // have been taken for open then.
                    Forwarded::Overtaken
                }
            }
            Err(_) => Forwarded::Overtaken,
        }
    }

    /// Whether the block has no text for servers because `question` has failed.
    pub(crate) fn is_unprepared(
        &self,
        host_uri: &Url,
        region_id: &str,
        question: &Arc<Question>,
    ) -> bool {
        question.has_failed()
            && self
                .slot_question(host_uri, region_id)
                .is_some_and(|current| Arc::ptr_eq(&current, question))
    }

    #[cfg(test)]
    pub(crate) fn pending_blocks(&self, host_uri: &Url) -> usize {
        self.host_virtual_contents(host_uri).map_or(0, |host| {
            let slots = host.slots();
            let questions = slots.by_region.values().map(|slot| &slot.question);
            questions.filter(|question| question.is_pending()).count()
        })
    }

    /// How many blocks of the host have no text for servers.
    pub(crate) fn unprepared_blocks(&self, host_uri: &Url) -> usize {
        self.host_virtual_contents(host_uri).map_or(0, |host| {
            let slots = host.slots();
            let questions = slots.by_region.values().map(|slot| &slot.question);
            questions.filter(|question| question.has_failed()).count()
        })
    }

    /// The answer that servers get the block's text from now, if it is in.
    pub(crate) fn current_answer(&self, host_uri: &Url, region_id: &str) -> Option<Arc<Answer>> {
        let prepared = self.slot_question(host_uri, region_id)?.now_or_never()?;
        Some(prepared.answer)
    }

    /// Whether the text servers have of the block may be another than its own,
    /// so that what they made for the one does not fit the other.
    pub(crate) fn may_be_changed(&self, host_uri: &Url, region_id: &str) -> bool {
        self.slot_question(host_uri, region_id)
            .is_some_and(|question| {
                question
                    .now_or_never()
                    .is_none_or(|prepared| !prepared.answer.changes_nothing())
            })
    }

    async fn consult(
        &self,
        question: &Question,
        config: Option<Arc<BridgeServerConfig>>,
        host_uri: &Url,
        region_id: &str,
        stamp: Stamp,
    ) -> Result<Answer, Failure> {
        let key = question.key.as_ref().expect("asked with a key");
        let config = config.ok_or_else(|| {
            // Only other settings help, and they ask anew.
            Failure::invalid("it is disabled, has no command, or is not configured")
        })?;
        let host_uri_lsp =
            crate::lsp::lsp_impl::url_to_uri(host_uri).map_err(Failure::unanswered)?;
        let uri = VirtualDocumentUri::new(&host_uri_lsp, &key.language, region_id).to_uri_string();
        let handle = self
            .get_or_create_connection_wait_ready(
                &key.peer,
                &config,
                Url::parse(&uri).ok().as_ref(),
                std::time::Duration::from_secs(INIT_TIMEOUT_SECS),
            )
            .await
            .map_err(Failure::unanswered)?;
        // As a peer request, so that a connection that is lost is told apart from
        // an error the peer answers with. Nobody watches it once it is given up.
        let (request_id, response, _) = handle
            .register_peer_request()
            .map_err(Failure::unanswered)?;
        let params = serde_json::json!({
            "textDocument": {
                "uri": uri,
                "languageId": key.language,
                "version": i32::try_from(stamp.content_version).unwrap_or(i32::MAX),
            },
            "hostTextDocument": { "uri": host_uri.as_str(), "languageId": key.host_language },
            "segments": key.segments,
        });
        handle
            .send_request(
                JsonRpcRequest::new(request_id.as_i64(), VIRTUAL_DOCUMENT_PREPARE_METHOD, params),
                request_id,
            )
            .map_err(Failure::unanswered)?;
        let mut unanswered = Unanswered {
            handle: &handle,
            request: Some(request_id),
        };
        let response = handle
            // Leaves it to `unanswered` to take the request back. Done twice, that
            // would hide a peer that stopped reading from the liveness timer.
            .wait_for_peer_response_until(
                request_id,
                response,
                tokio::time::Instant::now() + PREPARE_TIMEOUT,
            )
            .await
            .map_err(Failure::unanswered)?;
        unanswered.request = None;
        let result = parse_response(&response)?;
        apply_prepare_result(&key.virtual_text, &key.segments, result).map_err(Failure::invalid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancel::CancelToken;
    use crate::lsp::bridge::RequestText;
    use crate::lsp::bridge::pool::test_helpers::{create_handle_with_key, url_to_uri};
    use crate::lsp::bridge::pool::{ConnectionHandleSender, ConnectionKey, ConnectionState};
    use crate::lsp::bridge::protocol::answer_for_test;
    use proptest::prelude::*;
    use rstest::rstest;
    use serde_json::json;

    const REGION: &str = "01JPMQ8ZYYQA1W3AVPW4JDRZFR";

    /// A peer that never gets to answer by itself, so that a test does.
    fn peer() -> Peer {
        Peer::Missing("peer".to_string())
    }

    fn stamp(content_version: u64) -> Stamp {
        Stamp {
            incarnation: 1,
            content_version,
            settings: 1,
            languages: 1,
        }
    }

    /// A host with one block, open on one server.
    struct Bench {
        pool: Arc<LanguageServerPool>,
        host_uri: Url,
        virtual_uri: VirtualDocumentUri,
        handle: Arc<ConnectionHandle>,
    }

    impl Bench {
        async fn new() -> Self {
            let key = ConnectionKey::for_server("server");
            Self::with(create_handle_with_key(ConnectionState::Ready, key).await).await
        }

        async fn with(handle: Arc<ConnectionHandle>) -> Self {
            let pool = Arc::new(LanguageServerPool::new());
            let host_uri = Url::parse("file:///prepare/host.nix").unwrap();
            pool.open_host_incarnation(&host_uri, 1).await;
            pool.insert_connection(Arc::clone(&handle)).await;
            Self {
                virtual_uri: VirtualDocumentUri::new(&url_to_uri(&host_uri), "bash", REGION),
                pool,
                host_uri,
                handle,
            }
        }

        /// Ask about the block `<word>${x}`.
        fn ask(&self, word: &str, peer: &Peer, stamp: Stamp) -> Option<Arc<Question>> {
            let host_text = format!("{word}${{x}}");
            let gap = VirtualGap {
                virtual_range: word.len()..word.len() + 4,
                host_range: word.len()..word.len() + 4,
            };
            let block = Block {
                host_uri: &self.host_uri,
                host_language: "nix",
                host_text: &host_text,
                language: "bash",
                region_id: REGION,
                virtual_text: &as_it_is(word),
                gaps: &[gap],
            };
            self.pool.ask_to_prepare(&block, peer, stamp)
        }

        fn slot(&self) -> Option<Arc<Question>> {
            self.pool.prepare_slot(&self.host_uri, &self.virtual_uri)
        }

        /// Send `word`'s text ahead of a request, as `question` has it.
        async fn request(
            &self,
            word: &str,
            question: Option<&Arc<Question>>,
            superseded: bool,
        ) -> io::Result<()> {
            let prepared = question.map(|question| question.now_or_never().expect("an answer"));
            let superseded = if superseded {
                CancelToken::already_cancelled()
            } else {
                CancelToken::default()
            };
            let text = RequestText::prepared(as_it_is(word).into(), superseded, prepared);
            self.pool
                .ensure_document_holds_request_text(
                    &mut ConnectionHandleSender(&self.handle),
                    &self.host_uri,
                    &self.virtual_uri,
                    &text,
                    self.handle.key(),
                )
                .await
        }

        /// What the edit pass does with `word` for its question.
        async fn pass(&self, word: &str, question: Option<&Arc<Question>>) -> Forwarded {
            let prepared = question.map(|question| question.now_or_never().expect("an answer"));
            let answer = prepared.map(|prepared| prepared.answer);
            let text = as_it_is(word);
            self.pool
                .forward_block(
                    &self.host_uri,
                    &self.virtual_uri,
                    BlockText::of(&text, answer.as_ref()),
                    question,
                )
                .await
        }

        /// The record of the text last sent.
        fn sent(&self) -> Option<crate::lsp::bridge::SentContent> {
            self.pool.last_sent(
                &self.virtual_uri.to_uri_string(),
                self.handle.key(),
                self.pool.document_connection_generation(self.handle.key()),
            )
        }

        fn holds(&self, word: &str, question: Option<&Arc<Question>>) -> bool {
            let prepared = question.map(|question| question.now_or_never().expect("an answer"));
            let text =
                RequestText::prepared(as_it_is(word).into(), CancelToken::default(), prepared);
            self.sent().is_some_and(|sent| sent.is_request_text(&text))
        }
    }

    /// The block without its peer.
    fn as_it_is(word: &str) -> String {
        format!("{word}    ")
    }

    /// The block with a placeholder.
    fn answered(word: &str) -> State {
        let gap = word.len()..word.len() + 4;
        State::Ready(answer_for_test(&as_it_is(word), gap, "${x}", "_"))
    }

    const NO_ANSWER: State = State::Failed { unanswered: true };
    const REFUSED: State = State::Failed { unanswered: false };

    #[tokio::test]
    async fn all_who_ask_about_one_text_share_the_question() {
        let bench = Bench::new().await;
        let first = bench.ask("a", &peer(), stamp(1)).unwrap();
        let second = bench.ask("a", &peer(), stamp(2)).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(first.is_pending());
    }

    #[tokio::test]
    async fn an_edit_takes_the_question_about_the_older_text_back() {
        let bench = Bench::new().await;
        let old = bench.ask("a", &peer(), stamp(1)).unwrap();
        let new = bench.ask("b", &peer(), stamp(2)).unwrap();
        assert!(old.prepared().await.is_err());
        assert!(!old.settle(answered("a")), "a late answer is no answer");
        assert!(Arc::ptr_eq(&bench.slot().unwrap(), &new));
    }

    #[tokio::test]
    async fn an_old_request_that_asks_after_an_edit_changes_nothing() {
        let bench = Bench::new().await;
        let new = bench.ask("b", &peer(), stamp(2)).unwrap();
        let old = bench.ask("a", &peer(), stamp(1)).unwrap();
        assert!(old.prepared().await.is_err());
        assert!(Arc::ptr_eq(&bench.slot().unwrap(), &new));
        assert!(new.is_pending());
    }

    #[tokio::test]
    async fn an_old_request_that_asks_after_an_edit_and_its_undo_gets_the_new_answer() {
        let bench = Bench::new().await;
        bench.ask("b", &peer(), stamp(2)).unwrap();
        let new = bench.ask("a", &peer(), stamp(3)).unwrap();
        let old = bench.ask("a", &peer(), stamp(1)).unwrap();
        assert!(Arc::ptr_eq(&old, &new));
        // Its text is the current one, so it holds once somebody has sent it.
        new.settle(answered("a"));
        bench.request("a", Some(&new), false).await.unwrap();
        assert!(bench.request("a", Some(&old), true).await.is_ok());
    }

    #[tokio::test]
    async fn new_settings_ask_again_about_the_same_text() {
        let bench = Bench::new().await;
        let old = bench.ask("a", &peer(), stamp(1)).unwrap();
        old.settle(answered("a"));
        let new = bench
            .ask(
                "a",
                &peer(),
                Stamp {
                    settings: 2,
                    ..stamp(1)
                },
            )
            .unwrap();
        assert!(new.is_pending());
        assert!(
            bench.request("a", Some(&old), false).await.is_err(),
            "an answer does not outlive its settings"
        );
    }

    #[tokio::test]
    async fn an_install_that_leaves_the_block_alone_keeps_its_question() {
        let bench = Bench::new().await;
        let old = bench.ask("a", &peer(), stamp(1)).unwrap();
        let installed = Stamp {
            languages: 2,
            ..stamp(1)
        };
        let new = bench.ask("a", &peer(), installed).unwrap();
        assert!(Arc::ptr_eq(&old, &new));
        // One that read other settings, but not the installed language yet, is
        // neither older nor newer.
        let beside = Stamp {
            settings: 2,
            ..stamp(1)
        };
        let beside = bench.ask("a", &peer(), beside).unwrap();
        assert!(beside.prepared().await.is_err());
        assert!(new.is_pending());
    }

    #[tokio::test]
    async fn naming_a_peer_stops_a_request_with_the_block_as_it_is() {
        let bench = Bench::new().await;
        bench.request("a", None, false).await.unwrap();
        // The peer is named, and the text edited; the request is from before.
        let question = bench.ask("b", &peer(), stamp(2)).unwrap();
        assert!(bench.request("b", None, false).await.is_err());
        question.settle(answered("b"));
        bench.request("b", Some(&question), false).await.unwrap();
        assert!(bench.holds("b", Some(&question)));
        assert!(bench.request("b", None, false).await.is_err());
    }

    #[tokio::test]
    async fn a_block_that_loses_its_peer_or_gaps_goes_out_as_it_is() {
        let bench = Bench::new().await;
        let question = bench.ask("a", &peer(), stamp(2)).unwrap();
        question.settle(answered("a"));
        bench.request("a", Some(&question), false).await.unwrap();

        // Read before the peer was named.
        assert!(bench.ask("a", &Peer::Nobody, stamp(1)).is_none());
        assert!(bench.request("a", None, false).await.is_err());

        assert!(bench.ask("a", &Peer::Nobody, stamp(3)).is_none());
        assert!(bench.request("a", Some(&question), false).await.is_ok());
        assert_eq!(bench.pass("a", None).await, Forwarded::Done);
        assert!(bench.holds("a", None));
        assert!(bench.request("a", Some(&question), false).await.is_err());
    }

    #[tokio::test]
    async fn an_old_request_does_not_take_the_slot_of_a_block_that_lost_its_gap() {
        let bench = Bench::new().await;
        assert!(bench.ask("b", &Peer::Nobody, stamp(2)).is_none());
        let old = bench.ask("a", &peer(), stamp(1)).unwrap();
        assert!(old.prepared().await.is_err());
        // An open for the current text that comes last still goes out.
        assert_eq!(bench.request("b", None, false).await.ok(), Some(()));
    }

    #[tokio::test]
    async fn a_host_that_closed_or_opened_anew_has_no_questions_out() {
        let bench = Bench::new().await;
        let old = bench.ask("a", &peer(), stamp(1)).unwrap();
        bench.pool.close_host_incarnation(&bench.host_uri, 1).await;
        assert!(old.prepared().await.is_err());
        bench.pool.open_host_incarnation(&bench.host_uri, 2).await;
        let late = bench.ask("a", &peer(), stamp(9)).unwrap();
        assert!(late.prepared().await.is_err());
        assert!(bench.slot().is_none());
    }

    #[rstest]
    #[case::edited(NO_ANSWER, 2, true)]
    #[case::not_edited(NO_ANSWER, 1, false)]
    #[case::refused(REFUSED, 2, false)]
    #[tokio::test]
    async fn a_failure_is_asked_about_again_after_an_edit_if_nobody_answered(
        #[case] failure: State,
        #[case] version: u64,
        #[case] again: bool,
    ) {
        let bench = Bench::new().await;
        let failed = bench.ask("a", &peer(), stamp(1)).unwrap();
        failed.settle(failure);
        let next = bench.ask("a", &peer(), stamp(version)).unwrap();
        assert_eq!(!Arc::ptr_eq(&failed, &next), again);
    }

    fn injection(word: &str, question: &Arc<Question>) -> BridgeInjection {
        BridgeInjection {
            language: "bash".to_string(),
            region_id: REGION.to_string(),
            content: as_it_is(word),
            question: Some(Arc::clone(question)),
        }
    }

    #[tokio::test]
    async fn a_block_the_peer_failed_on_is_closed_and_asked_nothing() {
        let bench = Bench::new().await;
        bench.request("a", None, false).await.unwrap();
        let failed = bench.ask("a", &peer(), stamp(2)).unwrap();
        failed.settle(REFUSED);
        assert!(bench.request("a", None, false).await.is_err());
        let forwarded = bench
            .pool
            .forward_prepared_block(&bench.host_uri, &injection("a", &failed), &failed)
            .await;
        assert_eq!(forwarded, Forwarded::Closed);
        assert!(bench.sent().is_none());
    }

    /// Taking the host's documents holds the lock an open needs to be registered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_block_that_fails_while_it_is_being_opened_is_not_opened() {
        let bench = Arc::new(Bench::new().await);
        let other = VirtualDocumentUri::new(&url_to_uri(&bench.host_uri), "bash", "other");
        bench
            .pool
            .ensure_document_opened(
                &mut ConnectionHandleSender(&bench.handle),
                &bench.host_uri,
                &other,
                "b",
                bench.handle.key(),
            )
            .await
            .unwrap();
        let (locked, is_locked) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holding = Arc::clone(&bench);
        let taking = tokio::spawn(async move {
            let mut locked = Some(locked);
            let take = move |_: &crate::lsp::bridge::pool::OpenedVirtualDoc| {
                if let Some(locked) = locked.take() {
                    locked.send(()).unwrap();
                    released.recv().unwrap();
                }
                false
            };
            holding
                .pool
                .take_host_virtual_docs_where(&holding.host_uri, take)
                .await;
        });
        is_locked.await.unwrap();
        let opening = Arc::clone(&bench);
        let request = tokio::spawn(async move { opening.request("a", None, false).await });
        while bench
            .pool
            .connections_opening_or_opened(&bench.virtual_uri)
            .await
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let failed = bench.ask("a", &peer(), stamp(2)).unwrap();
        failed.settle(REFUSED);
        release.send(()).unwrap();
        taking.await.unwrap();
        assert!(request.await.unwrap().is_err());
        assert!(bench.sent().is_none());
    }

    #[tokio::test]
    async fn an_open_that_was_given_up_is_not_closed() {
        let dir = tempfile::TempDir::new().unwrap();
        let wire = dir.path().join("wire");
        let handle = crate::lsp::bridge::pool::test_helpers::create_handle_with_command(
            ConnectionState::Ready,
            ConnectionKey::for_server("server"),
            vec!["tee".to_string(), wire.to_str().unwrap().to_string()],
            None,
        )
        .await;
        let bench = Bench::with(handle.0).await;
        bench.request("a", None, false).await.unwrap();
        // What is left if the open is rolled back once the failure has taken it.
        let key = bench.handle.key();
        bench.pool.untrack_document(&bench.virtual_uri, key).await;
        let failed = bench.ask("a", &peer(), stamp(2)).unwrap();
        failed.settle(REFUSED);
        let forwarded = bench
            .pool
            .forward_prepared_block(&bench.host_uri, &injection("a", &failed), &failed)
            .await;
        assert_eq!(forwarded, Forwarded::Closed);
        let next = bench.ask("next", &peer(), stamp(3)).unwrap();
        next.settle(answered("next"));
        bench.request("next", Some(&next), false).await.unwrap();
        let sent = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let sent = std::fs::read_to_string(&wire).unwrap_or_default();
                if sent.contains("next_") {
                    break sent;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        assert!(!sent.await.unwrap().contains("didClose"));
    }

    #[tokio::test]
    async fn a_failure_closes_nothing_once_the_peer_was_asked_again() {
        let bench = Bench::new().await;
        bench.request("a", None, false).await.unwrap();
        let failed = bench.ask("a", &peer(), stamp(2)).unwrap();
        failed.settle(NO_ANSWER);
        let retried = bench.ask("a", &peer(), stamp(3)).unwrap();
        retried.settle(answered("a"));
        bench.request("a", Some(&retried), false).await.unwrap();
        let forwarded = bench
            .pool
            .forward_prepared_block(&bench.host_uri, &injection("a", &failed), &failed)
            .await;
        assert_eq!(forwarded, Forwarded::Overtaken);
        assert!(bench.holds("a", Some(&retried)));
    }

    #[tokio::test]
    async fn an_older_pass_does_not_overwrite_a_newer_one() {
        let bench = Bench::new().await;
        let old = bench.ask("a", &peer(), stamp(1)).unwrap();
        old.settle(answered("a"));
        bench.request("a", Some(&old), false).await.unwrap();
        let new = bench.ask("b", &peer(), stamp(2)).unwrap();
        new.settle(answered("b"));
        assert_eq!(bench.pass("b", Some(&new)).await, Forwarded::Done);
        assert_eq!(bench.pass("a", Some(&old)).await, Forwarded::Overtaken);
        assert!(bench.holds("b", Some(&new)));
    }

    #[tokio::test]
    async fn only_a_text_that_the_peer_left_alone_is_the_blocks_own() {
        for (placeholder, is_own) in [("    ", true), ("_", false)] {
            let bench = Bench::new().await;
            let question = bench.ask("a", &peer(), stamp(1)).unwrap();
            let answer = answer_for_test("a    ", 1..5, "${x}", placeholder);
            let text = answer.text().to_string();
            question.settle(State::Ready(answer));
            bench.request("a", Some(&question), false).await.unwrap();
            assert_eq!(bench.sent().unwrap().is_text(&text), is_own);
        }
    }

    /// The gap grew, and what stands for it did not.
    #[tokio::test]
    async fn another_answer_with_the_same_text_is_recorded_and_not_sent() {
        let bench = Bench::new().await;
        let old = bench.ask("a", &peer(), stamp(1)).unwrap();
        old.settle(answered("a"));
        bench.request("a", Some(&old), false).await.unwrap();
        let version = bench.sent().unwrap().version();
        let new = bench.ask("b", &peer(), stamp(2)).unwrap();
        let grown = answer_for_test("a      ", 1..7, "${xyz}", "_");
        new.settle(State::Ready(grown));
        assert_eq!(bench.pass("b", Some(&new)).await, Forwarded::Done);
        assert!(bench.holds("b", Some(&new)));
        assert!(!bench.holds("a", Some(&old)));
        assert_eq!(bench.sent().unwrap().version(), version);
    }

    #[tokio::test]
    async fn a_push_from_a_replaced_process_is_placed_nowhere_if_blocks_were_prepared() {
        let bench = Bench::new().await;
        let key = bench.handle.key();
        let generation = bench.pool.document_connection_generation(key);
        let uri = bench.virtual_uri.to_uri_string();
        let made_from = || {
            bench
                .pool
                .peer_directory
                .push_made_from(&uri, key, generation, None)
        };
        bench.pool.replace_process_for_test(key).await;
        assert_eq!(made_from(), Some(None), "as without a peer");

        let generation = bench.pool.document_connection_generation(key);
        let made_from = || {
            bench
                .pool
                .peer_directory
                .push_made_from(&uri, key, generation, None)
        };
        let question = bench.ask("a", &peer(), stamp(1)).unwrap();
        question.settle(answered("a"));
        bench.request("a", Some(&question), false).await.unwrap();
        assert!(made_from().is_some_and(|answer| answer.is_some()));
        bench.pool.replace_process_for_test(key).await;
        assert_eq!(made_from(), None);

        // Nor does it cost the new process what is known of its texts.
        let push = |generation, version| {
            let directory = &bench.pool.peer_directory;
            directory.push_made_from(&uri, key, generation, Some(version))
        };
        let current = bench.pool.document_connection_generation(key);
        bench.request("a", Some(&question), false).await.unwrap();
        let first = push(current, 1);
        assert!(first.as_ref().is_some_and(|answer| answer.is_some()));
        let next = bench.ask("b", &peer(), stamp(2)).unwrap();
        next.settle(answered("b"));
        bench.request("b", Some(&next), false).await.unwrap();
        assert_eq!(push(generation, 9), None);
        assert_eq!(push(current, 1), first);
    }

    #[tokio::test]
    async fn a_block_the_peer_is_slow_with_holds_up_the_open_of_no_other() {
        const OTHER: &str = "01JPMQ8ZYYQA1W3AVPW4JDRZFS";
        let bench = Bench::new().await;
        // It never gets ready.
        let silent = Peer::Server(ResolvedServerConfig {
            server_name: "silent".to_string(),
            config: Arc::new(crate::lsp::bridge::pool::test_helpers::devnull_config()),
        });
        let injections = [REGION, OTHER].map(|region_id| {
            let block = Block {
                host_uri: &bench.host_uri,
                host_language: "nix",
                host_text: "a${x}",
                language: "bash",
                region_id,
                virtual_text: &as_it_is("a"),
                gaps: &[],
            };
            BridgeInjection {
                question: bench.pool.ask_to_prepare(&block, &silent, stamp(1)),
                language: "bash".to_string(),
                region_id: region_id.to_string(),
                content: as_it_is("a"),
            }
        });
        let second = injections[1].question.clone().expect("a peer");
        let host_uri = url_to_uri(&bench.host_uri);
        let other = VirtualDocumentUri::new(&host_uri, "bash", OTHER);
        let config = crate::lsp::bridge::pool::test_helpers::devnull_config();
        let expect = crate::lsp::bridge::OpenExpectation {
            incarnation: 1,
            connection: Some(bench.handle.key()),
            expected_connection: None,
            revision: None,
        };
        let open = bench.pool.eager_open_virtual_documents(
            "server",
            &config,
            &bench.host_uri,
            &host_uri,
            expect,
            injections.into(),
        );
        let opened = async {
            tokio::task::yield_now().await;
            second.settle(answered("a"));
            let key = bench.handle.key();
            while !bench.pool.is_document_opened_on_connection(&other, key) {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        };
        tokio::select! {
            _ = open => panic!("the first is still with the peer"),
            () = opened => {}
            () = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("not opened"),
        }
    }

    #[tokio::test]
    async fn blocks_that_wait_for_the_peer_are_waited_for() {
        let pool = LanguageServerPool::new();
        let first = pool.prepared_block_underway();
        let second = pool.prepared_block_underway();
        let mut waiting = tokio_test::task::spawn(pool.wait_for_prepared_blocks());
        assert!(waiting.poll().is_pending());
        drop(first);
        assert!(waiting.poll().is_pending());
        drop(second);
        assert!(waiting.poll().is_ready());
    }

    #[rstest]
    #[case::cancelled(json!({ "error": { "code": -32800, "message": "" } }), Some(true))]
    #[case::content_modified(json!({ "error": { "code": -32801, "message": "" } }), Some(true))]
    #[case::server_cancelled(json!({ "error": { "code": -32802, "message": "" } }), Some(true))]
    #[case::request_failed(json!({ "error": { "code": -32803, "message": "" } }), Some(false))]
    #[case::internal(json!({ "error": { "code": -32603, "message": "" } }), Some(false))]
    #[case::neither(json!({}), Some(false))]
    #[case::malformed(json!({ "result": 1 }), Some(false))]
    #[case::unchanged(json!({ "result": null }), None)]
    fn a_response_is_an_answer_or_a_failure(
        #[case] response: serde_json::Value,
        #[case] unanswered: Option<bool>,
    ) {
        let failure = parse_response(&response).err();
        assert_eq!(failure.map(|failure| failure.unanswered), unanswered);
    }

    #[test]
    fn a_failure_is_reported_once_for_each_reason_and_not_at_length() {
        let pool = LanguageServerPool::new();
        let mut upstream = pool.take_window_rx().expect("the first to take it");
        let key = Key {
            peer: "peer".to_string(),
            config: Arc::default(),
            settings: 1,
            host_language: "nix".to_string(),
            language: "bash".to_string(),
            virtual_text: String::new(),
            segments: Vec::new(),
        };
        let mut warned = |reason: &str| {
            pool.warn_of_prepare_failure(&key, reason);
            match upstream.try_recv().ok()? {
                crate::lsp::bridge::actor::UpstreamNotification::LogMessage { message, .. } => {
                    Some(message)
                }
                other => panic!("{other:?}"),
            }
        };
        let first = warned("no\u{1b}[31m").expect("a warning");
        assert!(first.contains("peer could not prepare a block of bash in nix"));
        assert!(!first.contains('\u{1b}'), "{first:?}");
        assert_eq!(warned("no\u{1b}[31m"), None);
        let long = warned(&"é".repeat(100_000)).expect("another reason");
        assert!(long.chars().count() < 1000 && long.ends_with('é'));
        for reason in 0..200 {
            warned(&reason.to_string());
        }
        assert_eq!(warned("one more"), None);
    }

    #[tokio::test]
    async fn an_open_that_is_not_queued_leaves_no_answer() {
        let bench = Bench::new().await;
        let question = bench.ask("a", &peer(), stamp(1)).expect("a peer");
        question.settle(answered("a"));
        let prepared = question.now_or_never();
        let text = RequestText::prepared(as_it_is("a").into(), CancelToken::default(), prepared);
        let (mut full, _queue) = tokio::sync::mpsc::channel(1);
        full.try_send(crate::lsp::bridge::actor::OutboundMessage::Untracked(
            json!({}),
        ))
        .expect("room for one");
        let key = bench.handle.key();
        bench
            .pool
            .ensure_document_holds_request_text(
                &mut full,
                &bench.host_uri,
                &bench.virtual_uri,
                &text,
                key,
            )
            .await
            .expect_err("no room for the open");
        let made_from = bench.pool.peer_directory.push_made_from(
            &bench.virtual_uri.to_uri_string(),
            key,
            bench.pool.document_connection_generation(key),
            None,
        );
        assert_eq!(made_from, Some(None), "as if it had never been sent");
    }

    #[derive(Clone, Copy, Debug)]
    enum Step {
        /// The host gets a new text, or the one from before again.
        Edit { undo: bool },
        /// The settings name the peer, or nobody.
        Name(bool),
        /// A parser or a query is installed.
        Install,
        /// The block's slot is cleared away.
        Forget,
        /// Somebody reads the host; `true` if the last install came between
        /// two of the reads.
        Read(bool),
        /// One of the readers asks.
        Ask(usize),
        /// The peer answers one of them, or fails, with or without an answer.
        Answer(usize, Option<bool>),
        /// One of them sends its text, as a request or as the edit pass.
        Send(usize, bool),
        /// The last three at once, by one of them.
        Through(usize, bool),
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            1 => any::<bool>().prop_map(|undo| Step::Edit { undo }),
            1 => any::<bool>().prop_map(Step::Name),
            1 => Just(Step::Install),
            1 => Just(Step::Forget),
            3 => any::<bool>().prop_map(Step::Read),
            4 => any::<usize>().prop_map(Step::Ask),
            4 => (any::<usize>(), prop::sample::select(&[None, None, None, Some(true), Some(false)]))
                .prop_map(|(who, failure)| Step::Answer(who, failure)),
            6 => (any::<usize>(), any::<bool>()).prop_map(|(who, pass)| Step::Send(who, pass)),
            6 => (any::<usize>(), any::<bool>()).prop_map(|(who, pass)| Step::Through(who, pass)),
        ]
    }

    /// Somebody who read the host once and works with that.
    #[derive(Clone)]
    struct Reader {
        word: String,
        stamp: Stamp,
        named: bool,
        /// `Some(None)` if it may send the block as it is.
        asked: Option<Option<Arc<Question>>>,
    }

    async fn no_text_goes_back(steps: Vec<Step>) {
        let bench = Bench::new().await;
        let mut now = Reader {
            word: "w0".to_string(),
            stamp: stamp(1),
            named: true,
            asked: None,
        };
        let mut before = now.word.clone();
        let mut readers: Vec<Reader> = Vec::new();
        // Whoever's text the server has.
        let mut sender: Option<Reader> = None;
        let steps = steps.into_iter().flat_map(|step| match step {
            Step::Through(who, pass) => {
                vec![
                    Step::Ask(who),
                    Step::Answer(who, None),
                    Step::Send(who, pass),
                ]
            }
            Step::Edit { .. } | Step::Name(_) | Step::Install => {
                vec![step, Step::Read(false)]
            }
            step => vec![step],
        });
        for step in steps {
            // One of the last few, so that what they do is about each other.
            let pick = |who: usize| {
                let few = readers.len().min(3);
                (few > 0).then(|| readers.len() - 1 - who % few)
            };
            match step {
                Step::Edit { undo } => {
                    now.stamp.content_version += 1;
                    let next = if undo {
                        before.clone()
                    } else {
                        format!("w{}", now.stamp.content_version)
                    };
                    before = std::mem::replace(&mut now.word, next);
                }
                Step::Name(named) => {
                    now.stamp.settings += 1;
                    now.named = named;
                }
                Step::Through(..) => unreachable!("taken apart above"),
                Step::Install => now.stamp.languages += 1,
                Step::Forget => {
                    let host = bench.pool.host_virtual_contents(&bench.host_uri).unwrap();
                    host.slots().retain(|_| false);
                }
                Step::Read(torn) => {
                    let mut reader = now.clone();
                    reader.stamp.languages -= u64::from(torn);
                    readers.push(reader);
                }
                Step::Ask(who) => {
                    if let Some(who) = pick(who) {
                        let reader = &mut readers[who];
                        let peer = if reader.named { peer() } else { Peer::Nobody };
                        let asked = bench.ask(&reader.word, &peer, reader.stamp);
                        assert!(
                            reader.stamp != now.stamp
                                || asked.as_ref().is_none_or(|asked| !asked.was_too_late()),
                            "who has read the newest is not too late"
                        );
                        reader.asked = Some(asked);
                    }
                }
                Step::Answer(who, failure) => {
                    if let Some(reader) = pick(who).map(|who| &readers[who])
                        && let Some(Some(question)) = &reader.asked
                    {
                        question.settle(match failure {
                            None => answered(&reader.word),
                            Some(unanswered) => State::Failed { unanswered },
                        });
                    }
                }
                Step::Send(who, pass) => {
                    let Some(reader) = pick(who).map(|who| readers[who].clone()) else {
                        continue;
                    };
                    let Some(asked) = &reader.asked else {
                        continue;
                    };
                    let asked = asked.as_ref();
                    if asked.is_some_and(|question| question.now_or_never().is_none()) {
                        continue;
                    }
                    let version = |bench: &Bench| bench.sent().map(|sent| sent.version());
                    let had = version(&bench);
                    let superseded = reader.stamp.content_version != now.stamp.content_version;
                    if pass {
                        if superseded && asked.is_none() {
                            // Main orders these passes by the document's own lock.
                            continue;
                        }
                        bench.pass(&reader.word, asked).await;
                    } else if bench.request(&reader.word, asked, superseded).await.is_ok() {
                        assert!(bench.holds(&reader.word, asked), "{reader:?}");
                    }
                    if version(&bench) != had {
                        let slot = bench.slot();
                        assert_eq!(
                            slot.as_ref().map(Arc::as_ptr),
                            asked.map(Arc::as_ptr),
                            "sent beside the slot: {reader:?}"
                        );
                        if let Some(sender) = &sender {
                            assert!(
                                reader.stamp.content_version >= sender.stamp.content_version
                                    || reader.word == now.word,
                                "{reader:?} after {sender:?}"
                            );
                        }
                        sender = Some(reader);
                    }
                }
            }
        }
        // Whoever comes last has the newest text sent, whatever went before.
        let peer = if now.named { peer() } else { Peer::Nobody };
        let question = bench.ask(&now.word, &peer, now.stamp);
        if let Some(question) = &question {
            question.settle(answered(&now.word));
        }
        if question
            .as_ref()
            .is_none_or(|question| !question.has_failed())
        {
            let question = question.as_ref();
            bench.request(&now.word, question, false).await.unwrap();
            assert!(bench.holds(&now.word, question));
        }
    }

    impl std::fmt::Debug for Reader {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "{} read at {:?}, named: {}",
                self.word, self.stamp, self.named
            )
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]
        #[test]
        fn no_text_goes_back_whoever_asks_answers_and_sends_when(
            steps in prop::collection::vec(step(), 1..60)
        ) {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(no_text_goes_back(steps));
        }
    }
}
