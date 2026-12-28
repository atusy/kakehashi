//! Blocks whose text a peer prepares before other servers see it
//! (`kakehashi/virtualDocument/prepare`).
//!
//! Each such block has one slot, which holds the question last asked for it.
//! Whoever needs the text first asks, all others share the question.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use tokio::sync::watch;
use url::Url;

use super::coordinator::ResolvedServerConfig;
use super::pool::{ConnectionHandle, INIT_TIMEOUT_SECS, LanguageServerPool};
use super::protocol::{
    Answer, JsonRpcNotification, JsonRpcRequest, PrepareHostTextDocument, PrepareParams,
    PrepareResult, PrepareTextDocument, RequestId, Segment, VirtualDocumentUri,
    apply_prepare_result, segments,
};
use crate::config::settings::{BridgeServerConfig, VIRTUAL_DOCUMENT_PREPARE_METHOD};
use crate::error::LockResultExt;
use crate::language::injection::{ResolvedInjection, VirtualGap};
use crate::text::terminal::escape_terminal_controls;

/// How long the peer may take for an answer once it is up, and how long a
/// request waits for one, whether it is up or not.
const PREPARE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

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
    /// Only servers are named that cannot be started.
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
    /// `None` if the servers get the block as it is.
    Ready(Option<Arc<Answer>>),
    Failed {
        /// The peer gave no answer, so the next edit asks again. An answer that
        /// is an error or not valid stands for its key.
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

/// A block's text as the peer wants it: with an [`Answer`], or as it is.
#[derive(Clone, Debug)]
pub(crate) struct Prepared {
    question: Arc<Question>,
    pub(crate) answer: Option<Arc<Answer>>,
}

impl Question {
    fn new(key: Option<Key>, state: State) -> Arc<Self> {
        Arc::new(Self {
            key,
            state: watch::Sender::new(state),
        })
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

    fn with(self: &Arc<Self>, answer: Option<Arc<Answer>>) -> Prepared {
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
pub(in crate::lsp::bridge) struct Slot {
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
    pub(in crate::lsp::bridge) fn get(&self, region_id: &str) -> Option<&Slot> {
        self.by_region.get(region_id)
    }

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

/// Takes a request back unless it is answered.
struct Unanswered<'a> {
    handle: &'a ConnectionHandle,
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
        if self.handle.send_notification(cancel) != super::pool::NotificationSendResult::Queued {
            log::warn!(
                target: "kakehashi::bridge::prepare",
                "{}: could not queue the cancellation of prepare request {}",
                self.handle.key(),
                request.as_i64()
            );
        }
    }
}

/// Why there is no answer, and whether the peer gave one at all.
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
                    asked.settle(State::Ready(answer.map(Arc::new)));
                    pool.forget_prepare_warning(&key.peer);
                }
                Err(failure) => {
                    let settled = asked.settle(State::Failed {
                        unanswered: failure.unanswered,
                    });
                    if settled {
                        pool.warn_of_prepare_failure(&key.peer, &failure.reason);
                    }
                }
            }
        });
        Some(question)
    }

    fn warn_of_prepare_failure(&self, peer: &str, reason: &str) {
        let new = self
            .failed_peers
            .lock()
            .recover_poison("LanguageServerPool::failed_peers")
            .insert(peer.to_string());
        let message = format!(
            "{} could not prepare a code block, so no other language server gets it: {}",
            escape_terminal_controls(peer),
            escape_terminal_controls(reason)
        );
        if new {
            log::warn!(target: "kakehashi::bridge::prepare", "{message}");
            self.warn_to_editor(message);
        } else {
            log::debug!(target: "kakehashi::bridge::prepare", "{message}");
        }
    }

    fn forget_prepare_warning(&self, peer: &str) {
        self.failed_peers
            .lock()
            .recover_poison("LanguageServerPool::failed_peers")
            .remove(peer);
    }

    /// The question in the slot of a block, if it has one.
    pub(super) fn prepare_slot(
        &self,
        host_uri: &Url,
        virtual_uri: &VirtualDocumentUri,
    ) -> Option<Arc<Question>> {
        let host = self.host_virtual_contents(host_uri)?;
        let slots = host.slots();
        let slot = slots.get(virtual_uri.region_id())?;
        // Formatting has scratch documents of its own beside the block's.
        (slot.question.key.as_ref()?.language == virtual_uri.language())
            .then(|| Arc::clone(&slot.question))
    }

    async fn consult(
        &self,
        question: &Question,
        config: Option<Arc<BridgeServerConfig>>,
        host_uri: &Url,
        region_id: &str,
        stamp: Stamp,
    ) -> Result<Option<Answer>, Failure> {
        let key = question.key.as_ref().expect("asked with a key");
        let config = config.ok_or_else(|| {
            Failure::unanswered("it is disabled, has no command, or is not configured")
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
        let (request_id, response) = handle.register_request().map_err(Failure::unanswered)?;
        let mut unanswered = Unanswered {
            handle: &handle,
            request: None,
        };
        let params = PrepareParams::new(
            PrepareTextDocument {
                uri: &uri,
                language_id: &key.language,
                version: i32::try_from(stamp.content_version).unwrap_or(i32::MAX),
            },
            PrepareHostTextDocument {
                uri: host_uri.as_str(),
                language_id: &key.host_language,
            },
            &key.segments,
        );
        handle
            .send_request(
                JsonRpcRequest::new(request_id.as_i64(), VIRTUAL_DOCUMENT_PREPARE_METHOD, params),
                request_id,
            )
            .map_err(Failure::unanswered)?;
        unanswered.request = Some(request_id);
        let response = handle
            .wait_for_response_until(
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
    use crate::lsp::bridge::pool::test_helpers::url_to_uri;
    use crate::lsp::bridge::protocol::answer_for_test;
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

    /// A host with one block.
    struct Bench {
        pool: Arc<LanguageServerPool>,
        host_uri: Url,
        virtual_uri: VirtualDocumentUri,
    }

    impl Bench {
        async fn new() -> Self {
            let pool = Arc::new(LanguageServerPool::new());
            let host_uri = Url::parse("file:///prepare/host.nix").unwrap();
            pool.open_host_incarnation(&host_uri, 1).await;
            Self {
                virtual_uri: VirtualDocumentUri::new(&url_to_uri(&host_uri), "bash", REGION),
                pool,
                host_uri,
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
    }

    /// The block without its peer.
    fn as_it_is(word: &str) -> String {
        format!("{word}    ")
    }

    /// The block with a placeholder.
    fn answered(word: &str) -> State {
        let gap = word.len()..word.len() + 4;
        State::Ready(Some(answer_for_test(&as_it_is(word), gap, "${x}", "_")))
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
}
