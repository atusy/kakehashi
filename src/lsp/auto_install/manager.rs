//! Parser auto-install coordinator: dedupes concurrent installs
//! (`InstallingLanguages`) and runs the install.
//!
//! Returns `InstallResult` with events instead of calling `ClientNotifier`
//! directly — keeps this module free of LSP infrastructure so it can be
//! unit-tested in isolation. Kakehashi gates on `is_auto_install_enabled()`,
//! calls `try_install()`, dispatches the events, and then handles
//! post-install coordination (settings update, language reload).

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io::Write,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tower_lsp_server::ls_types::MessageType;

use crate::error::LockResultExt;
use crate::install::support_check::{
    TrackedSupportCheck, should_skip_unsupported_language_tracked,
};
use crate::text::terminal::escape_terminal_controls;

use super::{InstallingLanguages, InstallingLanguagesExt};

/// Result of an installation attempt with all events for Kakehashi to dispatch.
pub(crate) struct InstallResult {
    /// What happened during the installation attempt
    pub outcome: InstallOutcome,
    /// Events to be dispatched to ClientNotifier by Kakehashi
    pub events: Vec<InstallEvent>,
    /// Exact in-flight claim observed by an `AlreadyInstalling` caller.
    pub completion: Option<InstallCompletion>,
    claim: Option<InstallMarkerGuard>,
}

#[derive(Clone)]
pub(crate) struct InstallCompletion {
    pub(crate) receiver: tokio::sync::watch::Receiver<Option<InstallOutcome>>,
    settled: Arc<AtomicBool>,
}

impl InstallCompletion {
    /// Whether the owner completed the claim itself, which it does only after
    /// the post-install reload it owes. A cancelled owner's outcome is
    /// published without that reload. Meaningful once a terminal is observed.
    pub(crate) fn owner_settled(&self) -> bool {
        self.settled.load(Ordering::Acquire)
    }
}

struct ClaimState {
    /// Immutable inputs: only callers with the same paths can reuse the outcome.
    search_paths: Vec<PathBuf>,
    completion: tokio::sync::watch::Sender<Option<InstallOutcome>>,
    settled: Arc<AtomicBool>,
}

#[cfg(test)]
pub(crate) struct TestInstallClaim {
    guard: Option<InstallMarkerGuard>,
}

#[cfg(test)]
impl TestInstallClaim {
    pub(crate) fn complete(mut self, outcome: InstallOutcome) {
        self.guard
            .take()
            .expect("test claim is present")
            .complete(outcome);
    }

    /// End the claim the way a cancelled owner does: its outcome is published,
    /// but the post-install reload it owed never ran.
    pub(crate) fn publish_without_reload(mut self, outcome: InstallOutcome) {
        let mut guard = self.guard.take().expect("test claim is present");
        guard.preserve_terminal(outcome);
    }
}

impl Drop for InstallResult {
    fn drop(&mut self) {
        // An uncompleted claim fails closed through InstallMarkerGuard::drop.
        let _ = self.claim.take();
    }
}

impl InstallResult {
    fn with_claim(
        outcome: InstallOutcome,
        events: Vec<InstallEvent>,
        mut claim: InstallMarkerGuard,
    ) -> Self {
        claim.preserve_terminal(outcome.clone());
        Self {
            outcome,
            events,
            completion: None,
            claim: Some(claim),
        }
    }

    /// Move the claim to a result of its own, for a task that outlives the
    /// caller to complete.
    pub(crate) fn hand_over_claim(&mut self) -> Self {
        Self {
            outcome: self.outcome.clone(),
            events: Vec::new(),
            completion: None,
            claim: self.claim.take(),
        }
    }

    pub(crate) fn complete_claim(&mut self) {
        if let Some(claim) = self.claim.take() {
            claim.complete(self.outcome.clone());
        }
    }
}

/// Outcome of an installation attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallOutcome {
    /// Installation succeeded, parser is ready to use
    Success {
        /// Directory where parser and queries were installed
        data_dir: PathBuf,
    },
    /// This install failed, but another one completed the language while it
    /// ran, so both halves are on disk and it is still loadable.
    SuccessWithWarnings {
        /// Directory the language loads from. What is there is another
        /// install's work, not this one's.
        data_dir: PathBuf,
    },
    /// Parser already exists, just needs reload (no installation performed)
    AlreadyExists {
        /// Directory where parser already exists
        data_dir: PathBuf,
    },
    /// Installation already in progress for this language
    AlreadyInstalling,
    /// The owner disappeared before producing a terminal install result
    Abandoned,
    /// Language not supported by nvim-treesitter
    Unsupported,
    /// Installation failed
    Failed,
    /// Could not determine data directory
    NoDataDir,
}

impl InstallOutcome {
    /// Whether this attempt ended without the language being installable.
    /// `AlreadyInstalling` and `Abandoned` say nothing about the language.
    pub(crate) fn is_failure(&self) -> bool {
        matches!(self, Self::Unsupported | Self::Failed | Self::NoDataDir)
    }

    /// Get the data directory if installation was successful.
    pub(crate) fn data_dir(&self) -> Option<&PathBuf> {
        match self {
            InstallOutcome::Success { data_dir }
            | InstallOutcome::SuccessWithWarnings { data_dir }
            | InstallOutcome::AlreadyExists { data_dir } => Some(data_dir),
            _ => None,
        }
    }
}

/// Events generated during installation for Kakehashi to dispatch.
#[derive(Debug, Clone)]
pub(crate) enum InstallEvent {
    /// Log message to send to client
    Log { level: MessageType, message: String },
    /// Progress begin notification
    ProgressBegin,
    /// Progress end notification
    ProgressEnd { success: bool },
}

#[derive(Default)]
struct QueryDependencyChecks {
    generation: u64,
    languages: HashSet<String>,
    /// Languages whose query repair failed in `generation`.
    failed: HashSet<String>,
    /// Languages whose repair failed (or was dropped or found busy) and has
    /// not been retried since: no check's answer stood
    /// ([`AutoInstallManager::resolve_query_repair_retry`]) and no
    /// configuration reload ran for it
    /// ([`AutoInstallManager::retire_query_repair_retries`]). Unlike `failed`,
    /// a new generation does not clear it, because a generation that
    /// reparses nothing (a finished install's) retries nothing.
    awaiting_retry: HashSet<String>,
    /// Per waiting language, the revision of its latest failure or deferred
    /// repair: a check's answer ends a wait only when none landed since the
    /// check began. Per language so one language's failure cannot keep
    /// another's recovered wait open; kept only while the language waits, so
    /// it never outgrows `awaiting_retry`.
    failure_revisions: HashMap<String, u64>,
    /// Source of `failure_revisions` values. Monotonic across languages and
    /// waits, so a revision a check captured can never match a later wait's.
    revision_clock: u64,
}

/// How many languages may wait for a repair retry individually.
const MAX_AWAITING_RETRIES: usize = 256;

/// The wait standing in for every language past [`MAX_AWAITING_RETRIES`]; no
/// check answers for it, only a reload (`retire_query_repair_retries`). Not a
/// valid language id.
const RETRY_OVERFLOW: &str = "\u{0}overflow";

impl QueryDependencyChecks {
    /// A failure or deferred repair of `language`: it waits for a retry,
    /// under a revision newer than any a running check captured.
    fn await_retry(&mut self, language: &str) {
        self.revision_clock += 1;
        // Language ids can come from document text: past the bound, collapse
        // every wait into one that only the next reload ends.
        let language = if self.awaiting_retry.len() >= MAX_AWAITING_RETRIES
            && !self.awaiting_retry.contains(language)
        {
            self.awaiting_retry.clear();
            self.failure_revisions.clear();
            RETRY_OVERFLOW
        } else {
            language
        };
        self.awaiting_retry.insert(language.to_string());
        self.failure_revisions
            .insert(language.to_string(), self.revision_clock);
    }

    /// End `language`'s wait if nothing newer than `revision` landed.
    fn end_wait(&mut self, language: &str, revision: u64) {
        if self.failure_revisions.get(language).copied().unwrap_or(0) == revision {
            self.awaiting_retry.remove(language);
            self.failure_revisions.remove(language);
        }
    }

    /// Move to `generation` if it is newer; false when it is already stale.
    fn observe(&mut self, generation: u64) -> bool {
        if generation < self.generation {
            return false;
        }
        if generation > self.generation {
            self.generation = generation;
            self.languages.clear();
            self.failed.clear();
        }
        true
    }
}

/// Isolated coordinator for parser auto-installation.
///
/// Handles installation state and execution without depending on other
/// coordinators, returning events that Kakehashi dispatches to `ClientNotifier`.
/// Thread-safe and cheaply cloneable (all `Arc`-based) for sharing across async
/// tasks: `InstallingLanguages` is `Arc<Mutex<HashSet>>`.
#[derive(Clone)]
pub(crate) struct AutoInstallManager {
    /// Tracks languages currently being installed to prevent duplicates
    installing_languages: InstallingLanguages,
    claims: Arc<Mutex<HashMap<String, ClaimState>>>,
    query_dependency_checks: Arc<Mutex<QueryDependencyChecks>>,
    /// Outcome the next `try_install` of a language owns without installing.
    #[cfg(test)]
    scripted_outcomes: Arc<Mutex<HashMap<String, InstallOutcome>>>,
}

impl std::fmt::Debug for AutoInstallManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutoInstallManager")
            .field("installing_languages", &"InstallingLanguages")
            .finish()
    }
}

/// RAII marker for an in-flight install: clears the `InstallingLanguages`
/// entry on drop. Manual `finish_install` calls would leak the marker if the
/// calling future were dropped at an await, leaving the language stuck
/// `AlreadyInstalling` (and therefore never parsed) for the
/// server's lifetime. The guard first moves into the support-check task, then
/// into the install task on success, so it tracks detached work's true
/// lifetime rather than the caller's.
struct InstallMarkerGuard {
    installing: InstallingLanguages,
    claims: Arc<Mutex<HashMap<String, ClaimState>>>,
    completion: tokio::sync::watch::Sender<Option<InstallOutcome>>,
    /// Set by an explicit [`Self::complete`], before the terminal is sent.
    settled: Arc<AtomicBool>,
    language: String,
    terminal: Option<InstallOutcome>,
}

impl InstallMarkerGuard {
    fn preserve_terminal(&mut self, outcome: InstallOutcome) {
        self.terminal = Some(outcome);
    }

    fn complete(mut self, outcome: InstallOutcome) {
        self.terminal = Some(outcome);
        // Published by the watch send in Drop, which follows.
        self.settled.store(true, Ordering::Release);
    }
}

impl Drop for InstallMarkerGuard {
    fn drop(&mut self) {
        let terminal = self.terminal.take().unwrap_or(InstallOutcome::Abandoned);
        self.installing.finish_install(&self.language);
        self.claims
            .lock()
            .recover_poison("AutoInstallManager::finish_claim")
            .remove(&self.language);
        self.completion.send_replace(Some(terminal));
    }
}

impl AutoInstallManager {
    /// Create a new `AutoInstallManager`.
    pub fn new(installing_languages: InstallingLanguages) -> Self {
        Self {
            installing_languages,
            claims: Arc::new(Mutex::new(HashMap::new())),
            query_dependency_checks: Arc::new(Mutex::new(QueryDependencyChecks::default())),
            #[cfg(test)]
            scripted_outcomes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Make the next `try_install` of `language` claim it and own `outcome`,
    /// so the coordinator's owner path runs without support checks or I/O.
    #[cfg(test)]
    pub(crate) fn script_next_install(&self, language: &str, outcome: InstallOutcome) {
        self.scripted_outcomes
            .lock()
            .recover_poison("AutoInstallManager::script_next_install")
            .insert(language.to_string(), outcome);
    }

    /// Remember that repairing `language`'s queries failed in `generation`.
    pub(crate) fn record_query_repair_failure(&self, language: &str, generation: u64) {
        let mut checked = self
            .query_dependency_checks
            .lock()
            .recover_poison("AutoInstallManager::record_query_repair_failure");
        if checked.observe(generation) {
            checked.failed.insert(language.to_string());
        }
        // Whatever generation it failed in: a failure that lands after a
        // newer generation began suppresses nothing there, but nothing has
        // retried it either.
        checked.await_retry(language);
    }

    /// Whether a query dependency check of `language` is due in `generation`,
    /// recording it when it is. A repair that already failed in this
    /// generation declines even an initial pass; otherwise an initial pass
    /// always checks and a later one only first in the generation. One lock
    /// covers both, so a failure recorded meanwhile cannot slip between them.
    pub(crate) fn begin_query_dependency_check(
        &self,
        language: &str,
        generation: u64,
        initial_pass: bool,
    ) -> bool {
        let mut checked = self
            .query_dependency_checks
            .lock()
            .recover_poison("AutoInstallManager::begin_query_dependency_check");
        let current = checked.observe(generation);
        if current && checked.failed.contains(language) {
            return false;
        }
        // Edit passes land here on every keystroke: allocate only on a miss.
        let first = current
            && !checked.languages.contains(language)
            && checked.languages.insert(language.to_string());
        initial_pass || first
    }

    /// A dependency check of `language` reached an answer that stands: the
    /// chain is settled, or a repair is about to be attempted (whose failure
    /// records itself again). Only then is a failed repair no longer waiting
    /// for a retry; a busy, dropped or overruled probe leaves it waiting.
    ///
    /// `revision` is [`Self::query_repair_revision`] from before the check
    /// began; a failure recorded since then (in any generation) is newer
    /// than the answer, so the wait stands.
    pub(crate) fn resolve_query_repair_retry(&self, language: &str, revision: u64) {
        let mut checked = self
            .query_dependency_checks
            .lock()
            .recover_poison("AutoInstallManager::resolve_query_repair_retry");
        checked.end_wait(language, revision);
    }

    /// The failure revision a check starting now answers against; see
    /// [`Self::resolve_query_repair_retry`].
    pub(crate) fn query_repair_revision(&self, language: &str) -> u64 {
        self.query_dependency_checks
            .lock()
            .recover_poison("AutoInstallManager::query_repair_revision")
            .failure_revisions
            .get(language)
            .copied()
            .unwrap_or(0)
    }

    /// A repair judged needed that never ran (its document went away before
    /// the install started) is work still waiting for a retry.
    /// Like a failure, it is newer than any answer from a check already
    /// running, so it bumps the revision too.
    pub(crate) fn defer_query_repair_retry(&self, language: &str) {
        let mut checked = self
            .query_dependency_checks
            .lock()
            .recover_poison("AutoInstallManager::defer_query_repair_retry");
        checked.await_retry(language);
    }

    /// The repairs waiting for a retry, each with its language's revision,
    /// for [`Self::retire_query_repair_retries`].
    pub(crate) fn query_repair_retries(&self) -> Vec<(String, u64)> {
        let checked = self
            .query_dependency_checks
            .lock()
            .recover_poison("AutoInstallManager::query_repair_retries");
        checked
            .awaiting_retry
            .iter()
            .map(|language| {
                let revision = checked
                    .failure_revisions
                    .get(language)
                    .copied()
                    .unwrap_or(0);
                (language.clone(), revision)
            })
            .collect()
    }

    /// A reload ran for `retries` (from [`Self::query_repair_retries`]): end
    /// each wait, unless its language failed or deferred again since.
    pub(crate) fn retire_query_repair_retries(&self, retries: &[(String, u64)]) {
        let mut checked = self
            .query_dependency_checks
            .lock()
            .recover_poison("AutoInstallManager::retire_query_repair_retries");
        for (language, revision) in retries {
            checked.end_wait(language, *revision);
        }
    }

    /// Whether a failed query repair has not been answered for since. A
    /// retry needs a new generation AND a pass over the document, which only
    /// a reload that reparses provides, so a configuration push must not
    /// skip that reload meanwhile.
    #[cfg(test)]
    pub(crate) fn has_query_repairs_awaiting_retry(&self) -> bool {
        !self
            .query_dependency_checks
            .lock()
            .recover_poison("AutoInstallManager::has_query_repairs_awaiting_retry")
            .awaiting_retry
            .is_empty()
    }

    /// Whether a repair of `language` already failed in `generation`, for a
    /// probe admitting its answer after other repairs may have finished.
    pub(crate) fn query_repair_failed(&self, language: &str, generation: u64) -> bool {
        let checked = self
            .query_dependency_checks
            .lock()
            .recover_poison("AutoInstallManager::query_repair_failed");
        generation == checked.generation && checked.failed.contains(language)
    }

    /// Undo [`Self::begin_query_dependency_check`]'s mark for a check that could not
    /// reach an answer, so a later pass in the same generation checks again.
    pub(crate) fn forget_query_dependency_check(&self, language: &str, generation: u64) {
        let mut checked = self
            .query_dependency_checks
            .lock()
            .recover_poison("AutoInstallManager::forget_query_dependency_check");
        if generation == checked.generation {
            checked.languages.remove(language);
        }
    }

    #[cfg(test)]
    pub(crate) fn begin_test_claim(
        &self,
        language: &str,
        search_paths: Vec<PathBuf>,
    ) -> TestInstallClaim {
        let mut claims = self
            .claims
            .lock()
            .recover_poison("AutoInstallManager::begin_test_claim");
        assert!(!claims.contains_key(language));
        let (completion, _) = tokio::sync::watch::channel(None);
        let settled = Arc::new(AtomicBool::new(false));
        claims.insert(
            language.to_string(),
            ClaimState {
                search_paths,
                completion: completion.clone(),
                settled: Arc::clone(&settled),
            },
        );
        assert!(self.installing_languages.try_start_install(language));
        TestInstallClaim {
            guard: Some(InstallMarkerGuard {
                installing: self.installing_languages.clone(),
                claims: Arc::clone(&self.claims),
                completion,
                settled,
                language: language.to_string(),
                terminal: None,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn begin_test_result(
        &self,
        language: &str,
        outcome: InstallOutcome,
    ) -> InstallResult {
        let TestInstallClaim { guard } = self.begin_test_claim(language, Vec::new());
        InstallResult::with_claim(
            outcome,
            Vec::new(),
            guard.expect("test result claim is present"),
        )
    }

    /// Attempt to install a language parser.
    ///
    /// Intentionally isolated to enable unit testing without LSP infrastructure:
    /// it does NOT call `ClientNotifier` (returns events instead), access
    /// `SettingsManager` (Kakehashi checks settings first), or reload the
    /// language (Kakehashi handles post-install).
    pub async fn try_install(&self, language: &str, search_paths: Vec<PathBuf>) -> InstallResult {
        #[cfg(test)]
        if let Some(outcome) = self
            .scripted_outcomes
            .lock()
            .recover_poison("AutoInstallManager::try_install")
            .remove(language)
        {
            return self.begin_test_result(language, outcome);
        }
        self.try_install_with_support_check(
            language,
            search_paths,
            |language, default_data_dir| async move {
                let fetch_options =
                    default_data_dir
                        .as_ref()
                        .map(|dir| crate::install::metadata::FetchOptions {
                            data_dir: Some(dir.as_path()),
                            use_cache: true,
                        });
                should_skip_unsupported_language_tracked(&language, fetch_options.as_ref()).await
            },
        )
        .await
    }

    async fn try_install_with_support_check<F, Fut>(
        &self,
        language: &str,
        search_paths: Vec<PathBuf>,
        support_check: F,
    ) -> InstallResult
    where
        F: FnOnce(String, Option<PathBuf>) -> Fut + Send + 'static,
        Fut: Future<Output = TrackedSupportCheck> + Send + 'static,
    {
        self.try_install_with_support_check_and_executor(
            language,
            search_paths,
            support_check,
            |language, data_dir, search_paths| async move {
                crate::install::install_language_async(
                    language,
                    search_paths,
                    data_dir,
                    false,
                    crate::install::parser::ParserCompile::KillableSubprocess,
                )
                .await
            },
        )
        .await
    }

    async fn try_install_with_support_check_and_executor<F, Fut, I, IFut>(
        &self,
        language: &str,
        search_paths: Vec<PathBuf>,
        support_check: F,
        install_executor: I,
    ) -> InstallResult
    where
        F: FnOnce(String, Option<PathBuf>) -> Fut + Send + 'static,
        Fut: Future<Output = TrackedSupportCheck> + Send + 'static,
        I: FnOnce(String, PathBuf, Vec<PathBuf>) -> IFut + Send + 'static,
        IFut: Future<Output = crate::install::InstallResult> + Send + 'static,
    {
        let mut events = Vec::new();

        // Claim before the network-backed support lookup so concurrent calls
        // for the same language do not all fetch metadata. Ordinary early
        // returns release the RAII claim; a timeout transfers it to a detached
        // keeper until the still-running blocking lookup exits.
        let install_marker = loop {
            let mut previous_completion = {
                let mut claims = self
                    .claims
                    .lock()
                    .recover_poison("AutoInstallManager::claim_install");
                if let Some(claim) = claims.get(language) {
                    if claim.search_paths == search_paths {
                        events.push(InstallEvent::Log {
                            level: MessageType::INFO,
                            message: format!(
                                "Language '{}' support is already being checked or installed",
                                escape_terminal_controls(language)
                            ),
                        });
                        return InstallResult {
                            outcome: InstallOutcome::AlreadyInstalling,
                            events,
                            completion: Some(InstallCompletion {
                                receiver: claim.completion.subscribe(),
                                settled: Arc::clone(&claim.settled),
                            }),
                            claim: None,
                        };
                    }
                    // Different configuration inputs cannot reuse this outcome.
                    // Subscribe before releasing the lock to avoid missing release.
                    claim.completion.subscribe()
                } else {
                    let (completion, _) = tokio::sync::watch::channel(None);
                    let settled = Arc::new(AtomicBool::new(false));
                    claims.insert(
                        language.to_string(),
                        ClaimState {
                            search_paths: search_paths.clone(),
                            completion: completion.clone(),
                            settled: Arc::clone(&settled),
                        },
                    );
                    if !self.installing_languages.try_start_install(language) {
                        let _ = writeln!(
                            std::io::stderr(),
                            "Auto-install state mismatch for '{}': repairing a stale installing marker",
                            escape_terminal_controls(language)
                        );
                        events.push(InstallEvent::Log {
                            level: MessageType::WARNING,
                            message: format!(
                                "Auto-install state for '{}' was inconsistent; retrying with repaired state",
                                escape_terminal_controls(language)
                            ),
                        });
                        self.installing_languages.finish_install(language);
                        if !self.installing_languages.try_start_install(language) {
                            claims.remove(language);
                            return InstallResult {
                                outcome: InstallOutcome::Failed,
                                events,
                                completion: None,
                                claim: None,
                            };
                        }
                    }
                    break InstallMarkerGuard {
                        installing: self.installing_languages.clone(),
                        claims: Arc::clone(&self.claims),
                        completion,
                        settled,
                        language: language.to_string(),
                        terminal: None,
                    };
                }
            };
            // Await admission, not an install retry: our support check and
            // executor have not run. Cancellation here owns no claim. Another
            // caller may win admission first, so recheck under the lock.
            while previous_completion.borrow().is_none() {
                if previous_completion.changed().await.is_err() {
                    break;
                }
            }
        };

        // Check if language is supported by nvim-treesitter
        let default_data_dir = crate::install::default_data_dir();
        // The task owns the claim so cancellation of this caller cannot release
        // it while the lookup (which contains spawn_blocking work) continues.
        // On normal completion the claim returns here and is either dropped by
        // an early return or transferred to the parser-install task below.
        let lookup_language = language.to_string();
        let lookup_data_dir = default_data_dir.clone();
        let support_task = tokio::spawn(async move {
            let mut result = support_check(lookup_language, lookup_data_dir).await;
            if let Some(completion) = result.completion.take() {
                let terminal = if result.should_skip {
                    InstallOutcome::Unsupported
                } else {
                    InstallOutcome::Failed
                };
                // Start the keeper inside this detached task. If the caller
                // dropped our JoinHandle while the check was running, task
                // output would be discarded and could not safely carry the
                // marker/completion pair back to it.
                tokio::spawn(async move {
                    if let Err(join_error) = completion.await {
                        log::error!(
                            target: "kakehashi::auto_install",
                            "Metadata support-check completion task failed: {}",
                            join_error
                        );
                    } else {
                        install_marker.complete(terminal);
                    }
                });
                (result, None)
            } else {
                (result, Some(install_marker))
            }
        });
        let (support_result, install_marker) = match support_task.await {
            Ok(result) => result,
            Err(join_error) => {
                events.push(InstallEvent::Log {
                    level: MessageType::ERROR,
                    message: format!(
                        "Support check task for '{}' failed: {}",
                        escape_terminal_controls(language),
                        join_error
                    ),
                });
                return InstallResult {
                    outcome: InstallOutcome::Failed,
                    events,
                    completion: None,
                    claim: None,
                };
            }
        };
        let TrackedSupportCheck {
            should_skip,
            reason,
            completion: _,
        } = support_result;

        if let Some(reason) = &reason {
            events.push(InstallEvent::Log {
                level: reason.message_type(),
                message: reason.message(),
            });
        }

        if should_skip {
            return match install_marker {
                Some(claim) => {
                    InstallResult::with_claim(InstallOutcome::Unsupported, events, claim)
                }
                None => InstallResult {
                    outcome: InstallOutcome::Unsupported,
                    events,
                    completion: None,
                    claim: None,
                },
            };
        }
        let Some(install_marker) = install_marker else {
            events.push(InstallEvent::Log {
                level: MessageType::ERROR,
                message: format!(
                    "Support check for '{}' completed without its install claim",
                    escape_terminal_controls(language)
                ),
            });
            return InstallResult {
                outcome: InstallOutcome::Failed,
                events,
                completion: None,
                claim: None,
            };
        };

        // Progress begin
        events.push(InstallEvent::ProgressBegin);

        // Get data directory
        let data_dir = match default_data_dir {
            Some(dir) => dir,
            None => {
                events.push(InstallEvent::Log {
                    level: MessageType::ERROR,
                    message: "Could not determine data directory for auto-install".to_string(),
                });
                events.push(InstallEvent::ProgressEnd { success: false });
                return InstallResult::with_claim(
                    InstallOutcome::NoDataDir,
                    events,
                    install_marker,
                );
            }
        };

        // Both halves already present — skip installation and just signal reload.
        //
        // The parser alone is not enough: a data directory written before
        // installs became all-or-nothing can hold a parser whose queries never
        // arrived, and skipping on the parser meant that language could never
        // repair itself. Falling through costs a stat per half when everything
        // is there, since staging short-circuits on both.
        if language_is_complete_off_worker(language, &data_dir, &search_paths).await {
            events.push(InstallEvent::Log {
                level: MessageType::INFO,
                message: format!(
                    "Parser and queries for '{}' already exist. Loading without reinstall...",
                    escape_terminal_controls(language)
                ),
            });
            events.push(InstallEvent::ProgressEnd { success: true });
            let outcome = InstallOutcome::AlreadyExists {
                data_dir: data_dir.clone(),
            };
            return InstallResult::with_claim(outcome, events, install_marker);
        }

        // Log installation start. The event reaches the client only when the
        // installation has ended, which can take minutes.
        log::debug!(
            target: "kakehashi::auto_install",
            "Installing language '{}'",
            escape_terminal_controls(language)
        );
        events.push(InstallEvent::Log {
            level: MessageType::INFO,
            message: format!(
                "Auto-installing language '{}' in background...",
                escape_terminal_controls(language)
            ),
        });

        // Run the actual installation in its own task that owns the marker:
        // the blocking install keeps running even if this caller is cancelled
        // at the await, so clearing the marker on caller-drop would let a
        // retry race the still-running install on the same parser/query
        // paths. Owned by the task, the marker is held until the install
        // truly finishes (the task itself is never cancelled).
        let lang = language.to_string();
        let task_lang = lang.clone();
        let task_data_dir = data_dir.clone();
        let install_task = tokio::spawn(async move {
            // Auto-install runs inside the LSP server, whose `current_exe()` is the
            // kakehashi binary — so the killable subprocess (re-exec
            // `__compile-parser`) is valid and bounds a hung `cc`.
            let result = install_executor(
                task_lang.clone(),
                task_data_dir.clone(),
                search_paths.clone(),
            )
            .await;
            let complete =
                language_is_complete_off_worker(&task_lang, &task_data_dir, &search_paths).await;
            let terminal = classify_install_outcome(&result, complete, &task_data_dir);
            let mut install_marker = install_marker;
            // If the caller awaiting this task is cancelled, the task output is
            // dropped. Keep the real install result on the guard so waiters see
            // success rather than the guard's fail-closed fallback.
            install_marker.preserve_terminal(terminal);
            (result, complete, install_marker)
        });
        let (result, complete, install_marker) = match install_task.await {
            Ok(result) => result,
            Err(join_error) => {
                events.push(InstallEvent::ProgressEnd { success: false });
                events.push(InstallEvent::Log {
                    level: MessageType::ERROR,
                    message: format!(
                        "Install task for '{}' failed: {}",
                        escape_terminal_controls(&lang),
                        join_error
                    ),
                });
                return InstallResult {
                    outcome: InstallOutcome::Failed,
                    events,
                    completion: None,
                    claim: None,
                };
            }
        };

        let outcome = classify_install_outcome(&result, complete, &data_dir);
        if result.is_success() {
            events.push(InstallEvent::ProgressEnd { success: true });
            events.push(InstallEvent::Log {
                level: MessageType::INFO,
                message: format!(
                    "Successfully installed language '{}'. Reloading...",
                    escape_terminal_controls(&lang)
                ),
            });
            InstallResult::with_claim(outcome, events, install_marker)
        } else if matches!(outcome, InstallOutcome::SuccessWithWarnings { .. }) {
            // This install published nothing, but the language is complete on
            // disk because another one finished it while this ran, so it loads.
            events.push(InstallEvent::ProgressEnd { success: true });

            let mut warnings = Vec::new();
            for error in [&result.parser_error, &result.queries_error]
                .into_iter()
                .flatten()
            {
                warnings.push(error.clone());
            }
            events.push(InstallEvent::Log {
                level: MessageType::WARNING,
                message: format!(
                    "Language '{}' was not installed by this attempt ({}), but another install \
                     completed it. Reloading...",
                    escape_terminal_controls(&lang),
                    warnings.join("; ")
                ),
            });

            InstallResult::with_claim(outcome, events, install_marker)
        } else {
            // Installation failed
            events.push(InstallEvent::ProgressEnd { success: false });

            let mut errors = Vec::new();
            if let Some(e) = result.parser_error {
                errors.push(format!("parser: {}", e));
            }
            if let Some(e) = result.queries_error {
                errors.push(format!("queries: {}", e));
            }
            events.push(InstallEvent::Log {
                level: MessageType::ERROR,
                message: format!(
                    "Failed to install language '{}': {}",
                    escape_terminal_controls(&lang),
                    errors.join("; ")
                ),
            });

            InstallResult::with_claim(outcome, events, install_marker)
        }
    }
}

/// [`language_is_complete`] on the blocking pool: the chain walk canonicalizes
/// and reads query files on every configured search path, which may sit on a
/// slow filesystem, and must not stall a Tokio worker serving other requests.
/// A walk that cannot finish answers "not complete", the side that installs.
async fn language_is_complete_off_worker(
    language: &str,
    data_dir: &std::path::Path,
    search_paths: &[PathBuf],
) -> bool {
    let language = language.to_string();
    let data_dir = data_dir.to_path_buf();
    let search_paths = search_paths.to_vec();
    tokio::task::spawn_blocking(move || language_is_complete(&language, &data_dir, &search_paths))
        .await
        .unwrap_or(false)
}

/// Whether both halves of a language are on disk and usable.
///
/// Read from disk rather than from an `InstallResult`, so it answers for
/// whatever another process published while this install ran.
fn language_is_complete(
    language: &str,
    data_dir: &std::path::Path,
    search_paths: &[PathBuf],
) -> bool {
    // An install that is mid-publish can still roll its queries back, so what is
    // on disk right now is not yet an answer. Hold the language's lock across
    // both reads — releasing it first would leave room for an entire publish and
    // rollback between the probe and the reads. Non-blocking: this runs on the
    // async path, and "busy" is as useful an answer as waiting for one. A data
    // directory that cannot be locked at all — read-only, or predating the lock
    // files — is settled by definition, and must still be readable.
    // The whole chain, not just this language's own queries: a missing inherited
    // parent makes the query load fail outright, and skipping the install over
    // it is what leaves such a language unrepairable. Every managed language in
    // the chain is held still while this decides — an install mid-publish can still
    // roll its queries back, and a base language can be uninstalled out from
    // under the walk. Non-blocking, so a busy language answers "not ready"
    // rather than waiting for the install that holds it.
    let Some(chain) =
        crate::install::queries::lock_complete_chain(data_dir, language, search_paths)
    else {
        return false;
    };
    let complete = crate::install::parser_file_exists(language, data_dir).is_some();
    // The guards live until here: the parser read must not straddle a publish.
    drop(chain);
    complete
}

/// Decide what an install attempt means for the client.
///
/// A failed install is still worth reloading for in exactly one case: another
/// process published the language while this one ran. That takes BOTH halves —
/// a parser on its own is what the failed install was trying to complete, and
/// reloading it registers a language with no highlighting while reporting
/// success.
fn classify_install_outcome(
    result: &crate::install::InstallResult,
    language_is_complete: bool,
    data_dir: &std::path::Path,
) -> InstallOutcome {
    if result.is_success() {
        InstallOutcome::Success {
            data_dir: data_dir.to_path_buf(),
        }
    } else if language_is_complete {
        InstallOutcome::SuccessWithWarnings {
            data_dir: data_dir.to_path_buf(),
        }
    } else {
        InstallOutcome::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed install must not be dressed up as a near-success by a parser
    /// that is on disk without its queries — that is the half-installed
    /// language the attempt was trying to repair, and reloading it registers a
    /// language with no highlighting while reporting success.
    #[test]
    fn a_failed_install_over_an_incomplete_language_stays_failed() {
        let data_dir = PathBuf::from("/data");
        let result = crate::install::InstallResult {
            parser_path: None,
            queries_path: None,
            parser_error: None,
            queries_error: Some("network unreachable".to_string()),
            rollback_residue: None,
            files_downloaded: Vec::new(),
        };

        assert_eq!(
            classify_install_outcome(&result, false, &data_dir),
            InstallOutcome::Failed
        );
    }

    /// Another install finished the language while this one was failing, so
    /// both halves are there and it loads.
    #[test]
    fn a_failed_install_over_a_complete_language_still_reloads() {
        let data_dir = PathBuf::from("/data");
        let result = crate::install::InstallResult {
            parser_path: None,
            queries_path: None,
            parser_error: Some("compile failed".to_string()),
            queries_error: None,
            rollback_residue: None,
            files_downloaded: Vec::new(),
        };

        assert_eq!(
            classify_install_outcome(&result, true, &data_dir),
            InstallOutcome::SuccessWithWarnings {
                data_dir: data_dir.clone()
            }
        );
    }

    #[test]
    fn external_overlay_parent_must_be_installed_before_language_is_complete() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let queries = data.join("queries/child");
        std::fs::create_dir_all(&queries).unwrap();
        std::fs::write(queries.join("highlights.scm"), "(comment) @comment\n").unwrap();
        crate::install::queries::write_install_marker_for_tests(&queries).unwrap();
        std::fs::create_dir_all(data.join("parser")).unwrap();
        std::fs::write(
            data.join(format!("parser/child.{}", std::env::consts::DLL_EXTENSION)),
            "parser fixture",
        )
        .unwrap();
        let overlay = runtime.join("queries/child");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::write(
            overlay.join("highlights.scm"),
            ";; extends\n;; inherits: parent\n",
        )
        .unwrap();
        assert!(language_is_complete("child", &data, &[]));
        assert!(!language_is_complete(
            "child",
            &data,
            std::slice::from_ref(&runtime)
        ));
        let parent = data.join("queries/parent");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::write(parent.join("highlights.scm"), "(comment) @comment\n").unwrap();
        crate::install::queries::write_install_marker_for_tests(&parent).unwrap();
        assert!(language_is_complete("child", &data, &[runtime]));
    }

    fn create_test_manager() -> AutoInstallManager {
        AutoInstallManager::new(InstallingLanguages::new())
    }

    async fn wait_for_terminal(
        receiver: &mut tokio::sync::watch::Receiver<Option<InstallOutcome>>,
    ) -> InstallOutcome {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(outcome) = receiver.borrow().clone() {
                    break outcome;
                }
                receiver.changed().await.unwrap();
            }
        })
        .await
        .expect("install claim must publish a terminal outcome")
    }

    #[test]
    fn install_marker_guard_releases_on_drop() {
        let installing = InstallingLanguages::new();
        assert!(installing.try_start_install("lua"));
        let claims = Arc::new(Mutex::new(HashMap::new()));
        let (completion, _) = tokio::sync::watch::channel(None);
        claims.lock().unwrap().insert(
            "lua".to_string(),
            ClaimState {
                search_paths: Vec::new(),
                completion: completion.clone(),
                settled: Arc::new(AtomicBool::new(false)),
            },
        );

        let guard = InstallMarkerGuard {
            installing: installing.clone(),
            claims,
            completion,
            settled: Arc::new(AtomicBool::new(false)),
            language: "lua".to_string(),
            terminal: None,
        };
        drop(guard);

        assert!(
            installing.try_start_install("lua"),
            "marker must be released when the guard drops, even if try_install \
             is cancelled at its install await"
        );
    }

    /// A failed repair waits for a retry until a check's answer stands; a
    /// new generation, a check that merely began, or one forgotten as busy
    /// must not end the wait.
    #[test]
    fn failed_query_repair_waits_until_an_answer_stands() {
        let manager = create_test_manager();
        assert!(!manager.has_query_repairs_awaiting_retry());
        manager.record_query_repair_failure("lua", 10);
        assert!(manager.has_query_repairs_awaiting_retry());

        assert!(manager.begin_query_dependency_check("lua", 11, true));
        manager.forget_query_dependency_check("lua", 11);
        assert!(
            manager.has_query_repairs_awaiting_retry(),
            "a probe that began and was forgotten answered nothing"
        );

        // A failure landing after a newer generation began still waits.
        manager.resolve_query_repair_retry("lua", manager.query_repair_revision("lua"));
        assert!(manager.begin_query_dependency_check("lua", 20, true));
        manager.record_query_repair_failure("lua", 19);
        assert!(manager.has_query_repairs_awaiting_retry());

        // An answer from a check that began before a newer failure does not
        // end the newer failure's wait.
        let revision = manager.query_repair_revision("lua");
        manager.record_query_repair_failure("lua", 12);
        manager.resolve_query_repair_retry("lua", revision);
        assert!(manager.has_query_repairs_awaiting_retry());

        manager.resolve_query_repair_retry("lua", manager.query_repair_revision("lua"));
        assert!(!manager.has_query_repairs_awaiting_retry());

        // Past the bound, the waits collapse into one only a reload ends.
        let many = create_test_manager();
        for index in 0..=MAX_AWAITING_RETRIES {
            many.record_query_repair_failure(&format!("unsupported_{index}"), 1);
        }
        let retries = many.query_repair_retries();
        assert!(retries.len() <= MAX_AWAITING_RETRIES);
        many.retire_query_repair_retries(&retries);
        assert!(!many.has_query_repairs_awaiting_retry());

        // A repair judged needed but dropped before it ran still waits, even
        // against an answer from a check that began before the deferral.
        let revision = manager.query_repair_revision("python");
        manager.defer_query_repair_retry("python");
        manager.resolve_query_repair_retry("python", revision);
        assert!(manager.has_query_repairs_awaiting_retry());

        // Another language's failure does not keep a recovered one waiting.
        let revision = manager.query_repair_revision("python");
        manager.record_query_repair_failure("rust", 12);
        manager.resolve_query_repair_retry("python", revision);
        manager.resolve_query_repair_retry("rust", manager.query_repair_revision("rust"));
        assert!(!manager.has_query_repairs_awaiting_retry());

        // Ended waits leave no revision behind, and a revision captured
        // during an ended wait never matches a later one.
        let stale = manager.query_repair_revision("lua");
        manager.record_query_repair_failure("lua", 13);
        manager.resolve_query_repair_retry("lua", manager.query_repair_revision("lua"));
        assert!(
            manager
                .query_dependency_checks
                .lock()
                .unwrap()
                .failure_revisions
                .is_empty()
        );
        manager.record_query_repair_failure("lua", 13);
        manager.resolve_query_repair_retry("lua", stale);
        assert!(manager.has_query_repairs_awaiting_retry());
    }

    #[test]
    fn query_dependency_checks_follow_generation_not_parser_load_events() {
        let manager = create_test_manager();
        let sibling = manager.clone();
        assert!(manager.begin_query_dependency_check("lua", 10, false));
        assert!(!sibling.begin_query_dependency_check("lua", 10, false));
        assert!(sibling.begin_query_dependency_check("python", 10, false));
        // An initial pass checks even after the generation's mark is used.
        assert!(sibling.begin_query_dependency_check("lua", 10, true));
        assert!(manager.begin_query_dependency_check("lua", 11, false));
        // A stale generation neither marks nor sees the newer marks...
        assert!(!sibling.begin_query_dependency_check("lua", 10, false));
        // ...but its initial pass still checks.
        assert!(sibling.begin_query_dependency_check("lua", 10, true));
        assert!(!manager.begin_query_dependency_check("lua", 11, false));
        assert!(manager.begin_query_dependency_check("python", 11, false));
        // A failed repair declines even an initial pass, until a new generation.
        manager.record_query_repair_failure("python", 11);
        assert!(!manager.begin_query_dependency_check("python", 11, true));
        assert!(manager.begin_query_dependency_check("python", 12, true));
    }

    #[tokio::test]
    async fn duplicate_install_message_escapes_name_without_changing_claim_identity() {
        let manager = create_test_manager();
        let language = "日本語\n\u{1b}[31m\u{202e}";
        let _owner = manager.begin_test_claim(language, Vec::new());
        let result = manager
            .try_install_with_support_check(language, Vec::new(), |_, _| async {
                panic!("must join the raw-name claim")
            })
            .await;
        assert_eq!(result.outcome, InstallOutcome::AlreadyInstalling);
        let InstallEvent::Log { level, message } = &result.events[0] else {
            panic!("expected duplicate-install log");
        };
        assert_eq!(*level, MessageType::INFO);
        assert!(
            message.contains(r"日本語\n\u{1b}[31m\u{202e}"),
            "{message:?}"
        );
        assert!(!message.chars().any(char::is_control));
    }

    #[tokio::test]
    async fn cancelling_a_different_paths_waiter_preserves_the_owner_claim() {
        let manager = create_test_manager();
        let owner = manager.begin_test_claim("different-paths", Vec::new());
        let mut waiter = Box::pin(manager.try_install_with_support_check(
            "different-paths",
            vec![PathBuf::from("/new-runtime")],
            |_, _| async { panic!("waiting must not start a support check") },
        ));
        assert!(futures::poll!(waiter.as_mut()).is_pending());
        drop(waiter);
        assert!(
            manager
                .claims
                .lock()
                .unwrap()
                .contains_key("different-paths")
        );
        owner.complete(InstallOutcome::Failed);
        assert!(
            !manager
                .claims
                .lock()
                .unwrap()
                .contains_key("different-paths")
        );
        assert!(
            manager
                .installing_languages
                .try_start_install("different-paths")
        );
    }

    #[tokio::test]
    async fn different_runtime_paths_wait_then_run_their_own_install_attempt() {
        for terminal in [
            InstallOutcome::Failed,
            InstallOutcome::Success {
                data_dir: PathBuf::from("/old-install"),
            },
        ] {
            let manager = create_test_manager();
            let owner = manager.begin_test_claim("different-paths", Vec::new());
            let expected_paths = vec![PathBuf::from("/new-runtime")];
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let executor_calls = Arc::clone(&calls);
            let mut waiter = Box::pin(manager.try_install_with_support_check_and_executor(
                "different-paths",
                expected_paths.clone(),
                |_, _| async { TrackedSupportCheck::completed(false, None) },
                move |_, _, paths| async move {
                    assert_eq!(paths, expected_paths);
                    executor_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    crate::install::InstallResult {
                        parser_path: Some(PathBuf::from("/new-install/parser")),
                        queries_path: Some(PathBuf::from("/new-install/queries")),
                        parser_error: None,
                        queries_error: None,
                        rollback_residue: None,
                        files_downloaded: Vec::new(),
                    }
                },
            ));
            assert!(
                futures::poll!(waiter.as_mut()).is_pending(),
                "different paths must wait for the owner, not reuse its outcome"
            );
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            owner.complete(terminal);
            let mut result = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                .await
                .expect("new-path attempt must run after owner finishes");
            assert!(matches!(result.outcome, InstallOutcome::Success { .. }));
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            result.complete_claim();
        }
    }

    #[tokio::test]
    async fn cancelled_owner_preserves_detached_install_success_for_exact_waiter() {
        let manager = create_test_manager();
        let owner_manager = manager.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let owner = tokio::spawn(async move {
            owner_manager
                .try_install_with_support_check_and_executor(
                    "controlled-detached-success",
                    Vec::new(),
                    |_, _| async { TrackedSupportCheck::completed(false, None) },
                    |_, _, _| async move {
                        let _ = started_tx.send(());
                        let _ = release_rx.await;
                        crate::install::InstallResult {
                            parser_path: Some(PathBuf::from("/installed/parser")),
                            queries_path: Some(PathBuf::from("/installed/queries")),
                            parser_error: None,
                            queries_error: None,
                            rollback_residue: None,
                            files_downloaded: Vec::new(),
                        }
                    },
                )
                .await
        });
        started_rx.await.expect("install executor must start");

        let duplicate = manager
            .try_install_with_support_check(
                "controlled-detached-success",
                Vec::new(),
                |_, _| async { panic!("the exact waiter must not start another support check") },
            )
            .await;
        assert_eq!(duplicate.outcome, InstallOutcome::AlreadyInstalling);
        let mut completion = duplicate
            .completion
            .clone()
            .expect("waiter observes the owner's exact claim")
            .receiver;

        owner.abort();
        let _ = owner.await;
        let _ = release_tx.send(());
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(outcome) = completion.borrow().clone() {
                    break outcome;
                }
                completion.changed().await.unwrap();
            }
        })
        .await
        .expect("detached install must publish its actual result");

        assert!(matches!(terminal, InstallOutcome::Success { .. }));
    }

    #[tokio::test]
    async fn panicked_support_task_abandons_exact_claim_and_allows_retry() {
        let manager = create_test_manager();
        let owner_manager = manager.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let owner = tokio::spawn(async move {
            owner_manager
                .try_install_with_support_check("panic-support", Vec::new(), |_, _| async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    panic!("controlled support panic");
                })
                .await
        });
        started_rx.await.unwrap();
        let duplicate = manager
            .try_install_with_support_check("panic-support", Vec::new(), |_, _| async {
                panic!("exact waiter must not run support check")
            })
            .await;
        let mut completion = duplicate.completion.clone().unwrap().receiver;

        let _ = release_tx.send(());
        assert_eq!(owner.await.unwrap().outcome, InstallOutcome::Failed);
        assert_eq!(
            wait_for_terminal(&mut completion).await,
            InstallOutcome::Abandoned
        );
        let retry = manager
            .try_install_with_support_check("panic-support", Vec::new(), |_, _| async {
                TrackedSupportCheck::completed(true, None)
            })
            .await;
        assert_eq!(retry.outcome, InstallOutcome::Unsupported);
    }

    #[tokio::test]
    async fn panicked_install_task_abandons_exact_claim_and_allows_retry() {
        let manager = create_test_manager();
        let owner_manager = manager.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let owner = tokio::spawn(async move {
            owner_manager
                .try_install_with_support_check_and_executor(
                    "panic-install",
                    Vec::new(),
                    |_, _| async { TrackedSupportCheck::completed(false, None) },
                    |_, _, _| async move {
                        let _ = started_tx.send(());
                        let _ = release_rx.await;
                        panic!("controlled install panic");
                    },
                )
                .await
        });
        started_rx.await.unwrap();
        let duplicate = manager
            .try_install_with_support_check("panic-install", Vec::new(), |_, _| async {
                panic!("exact waiter must not run support check")
            })
            .await;
        let mut completion = duplicate.completion.clone().unwrap().receiver;

        let _ = release_tx.send(());
        assert_eq!(owner.await.unwrap().outcome, InstallOutcome::Failed);
        assert_eq!(
            wait_for_terminal(&mut completion).await,
            InstallOutcome::Abandoned
        );
        let retry = manager
            .try_install_with_support_check("panic-install", Vec::new(), |_, _| async {
                TrackedSupportCheck::completed(true, None)
            })
            .await;
        assert_eq!(retry.outcome, InstallOutcome::Unsupported);
    }

    #[tokio::test]
    async fn concurrent_duplicate_install_skips_support_lookup() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let manager = create_test_manager();
        let lookup_count = Arc::new(AtomicUsize::new(0));
        let first_manager = manager.clone();
        let first_lookup_count = Arc::clone(&lookup_count);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let first = tokio::spawn(async move {
            first_manager
                .try_install_with_support_check("lua", Vec::new(), |_, _| async move {
                    first_lookup_count.fetch_add(1, Ordering::SeqCst);
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    TrackedSupportCheck::completed(true, None)
                })
                .await
        });
        started_rx.await.expect("first support lookup must start");

        let duplicate_lookup_count = Arc::clone(&lookup_count);
        let result = manager
            .try_install_with_support_check("lua", Vec::new(), move |_, _| {
                duplicate_lookup_count.fetch_add(1, Ordering::SeqCst);
                async { TrackedSupportCheck::completed(false, None) }
            })
            .await;

        assert_eq!(result.outcome, InstallOutcome::AlreadyInstalling);
        assert_eq!(lookup_count.load(Ordering::SeqCst), 1);
        assert!(result.events.iter().any(|e| matches!(
            e,
            InstallEvent::Log { level: MessageType::INFO, message }
                if message.contains("already being checked or installed")
        )));

        let mut completion = result
            .completion
            .clone()
            .expect("duplicate receives exact claim")
            .receiver;
        let waiter = tokio::spawn(async move {
            loop {
                if let Some(outcome) = completion.borrow().clone() {
                    return outcome;
                }
                completion.changed().await.unwrap();
            }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        let _ = release_tx.send(());
        let mut first_result = first.await.expect("first install task must finish");
        assert_eq!(first_result.outcome, InstallOutcome::Unsupported);
        first_result.complete_claim();
        drop(first_result);

        let second_manager = manager.clone();
        let (second_started_tx, second_started_rx) = tokio::sync::oneshot::channel();
        let (second_release_tx, second_release_rx) = tokio::sync::oneshot::channel();
        let second = tokio::spawn(async move {
            second_manager
                .try_install_with_support_check("lua", Vec::new(), |_, _| async move {
                    let _ = second_started_tx.send(());
                    let _ = second_release_rx.await;
                    TrackedSupportCheck::completed(true, None)
                })
                .await
        });
        second_started_rx.await.expect("second claim must start");

        assert_eq!(
            waiter
                .await
                .expect("a failed winner must still release install waiters"),
            InstallOutcome::Unsupported
        );
        let _ = second_release_tx.send(());
        assert_eq!(
            second.await.expect("second claim must finish").outcome,
            InstallOutcome::Unsupported
        );
    }

    #[tokio::test]
    async fn skipped_support_lookup_releases_install_claim() {
        let manager = create_test_manager();

        let result = manager
            .try_install_with_support_check("unsupported", Vec::new(), |_, _| async {
                TrackedSupportCheck::completed(true, None)
            })
            .await;

        assert_eq!(result.outcome, InstallOutcome::Unsupported);
        drop(result);
        assert!(
            manager
                .installing_languages
                .try_start_install("unsupported"),
            "unsupported and metadata-error exits share this skip path and must release the claim"
        );
    }

    #[tokio::test]
    async fn stale_installing_marker_is_repaired_without_panicking() {
        let installing = InstallingLanguages::new();
        assert!(installing.try_start_install("stale-marker"));
        let manager = AutoInstallManager::new(installing.clone());

        let result = manager
            .try_install_with_support_check("stale-marker", Vec::new(), |_, _| async {
                TrackedSupportCheck::completed(true, None)
            })
            .await;

        assert_eq!(result.outcome, InstallOutcome::Unsupported);
        drop(result);
        assert!(installing.try_start_install("stale-marker"));
    }

    #[tokio::test]
    async fn timed_out_support_work_keeps_claim_until_completion() {
        let manager = create_test_manager();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let result = manager
            .try_install_with_support_check("lua", Vec::new(), |_, _| async move {
                TrackedSupportCheck {
                    should_skip: true,
                    reason: None,
                    completion: Some(tokio::spawn(async move {
                        let _ = release_rx.await;
                    })),
                }
            })
            .await;
        assert_eq!(result.outcome, InstallOutcome::Unsupported);

        let duplicate = manager
            .try_install_with_support_check("lua", Vec::new(), |_, _| async {
                TrackedSupportCheck::completed(false, None)
            })
            .await;
        assert_eq!(duplicate.outcome, InstallOutcome::AlreadyInstalling);
        let mut completion = duplicate
            .completion
            .clone()
            .expect("duplicate observes timed-out claim")
            .receiver;

        let _ = release_tx.send(());
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(outcome) = completion.borrow().clone() {
                    return outcome;
                }
                completion.changed().await.unwrap();
            }
        })
        .await
        .expect("timed-out claim must publish its terminal outcome");
        assert_eq!(terminal, InstallOutcome::Unsupported);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !manager.installing_languages.try_start_install("lua") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("claim keeper must release after timed-out work finishes");
    }

    #[tokio::test]
    async fn supported_result_without_returned_claim_fails_closed() {
        let manager = create_test_manager();

        let result = manager
            .try_install_with_support_check("lua", Vec::new(), |_, _| async {
                TrackedSupportCheck {
                    should_skip: false,
                    reason: None,
                    completion: Some(tokio::spawn(async {})),
                }
            })
            .await;

        assert_eq!(result.outcome, InstallOutcome::Failed);
        assert!(result.events.iter().any(|event| matches!(
            event,
            InstallEvent::Log { level: MessageType::ERROR, message }
                if message.contains("completed without its install claim")
        )));
    }

    #[tokio::test]
    async fn cancelled_caller_keeps_claim_until_support_lookup_finishes() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let manager = create_test_manager();
        let task_manager = manager.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let task = tokio::spawn(async move {
            task_manager
                .try_install_with_support_check("lua", Vec::new(), |_, _| async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    TrackedSupportCheck::completed(true, None)
                })
                .await
        });
        started_rx.await.expect("support lookup must start");
        task.abort();
        let _ = task.await;

        let duplicate_lookups = Arc::new(AtomicUsize::new(0));
        let duplicate_count = Arc::clone(&duplicate_lookups);
        let duplicate = manager
            .try_install_with_support_check("lua", Vec::new(), move |_, _| {
                duplicate_count.fetch_add(1, Ordering::SeqCst);
                async { TrackedSupportCheck::completed(false, None) }
            })
            .await;
        assert_eq!(duplicate.outcome, InstallOutcome::AlreadyInstalling);
        assert_eq!(duplicate_lookups.load(Ordering::SeqCst), 0);
        let mut completion = duplicate
            .completion
            .clone()
            .expect("waiter observes the abandoned owner's exact claim")
            .receiver;

        let _ = release_tx.send(());
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(outcome) = completion.borrow().clone() {
                    break outcome;
                }
                completion.changed().await.unwrap();
            }
        })
        .await
        .expect("abandoned support owner must publish a retryable outcome");
        assert_eq!(terminal, InstallOutcome::Abandoned);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !manager.installing_languages.try_start_install("lua") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the detached lookup task must release the claim after its support check finishes");
    }

    #[tokio::test]
    async fn cancelled_caller_keeps_claim_after_lookup_timeout() {
        let manager = create_test_manager();
        let task_manager = manager.clone();
        let (lookup_started_tx, lookup_started_rx) = tokio::sync::oneshot::channel();
        let (timeout_tx, timeout_rx) = tokio::sync::oneshot::channel();
        let (timed_out_tx, timed_out_rx) = tokio::sync::oneshot::channel();
        let (work_release_tx, work_release_rx) = tokio::sync::oneshot::channel();

        let caller = tokio::spawn(async move {
            task_manager
                .try_install_with_support_check("lua", Vec::new(), |_, _| async move {
                    let _ = lookup_started_tx.send(());
                    let _ = timeout_rx.await;
                    let completion = tokio::spawn(async move {
                        let _ = work_release_rx.await;
                    });
                    let _ = timed_out_tx.send(());
                    TrackedSupportCheck {
                        should_skip: true,
                        reason: None,
                        completion: Some(completion),
                    }
                })
                .await
        });
        lookup_started_rx.await.expect("support lookup must start");
        caller.abort();
        let _ = caller.await;

        let _ = timeout_tx.send(());
        timed_out_rx
            .await
            .expect("detached support lookup must report timeout");
        tokio::task::yield_now().await;
        assert!(
            !manager.installing_languages.try_start_install("lua"),
            "timeout completion must retain the claim after caller cancellation"
        );

        let _ = work_release_tx.send(());
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !manager.installing_languages.try_start_install("lua") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("claim keeper must release after timed-out blocking work finishes");
    }

    #[test]
    fn test_install_outcome_data_dir() {
        let path = PathBuf::from("/test/path");

        assert_eq!(
            InstallOutcome::Success {
                data_dir: path.clone()
            }
            .data_dir(),
            Some(&path)
        );
        assert_eq!(
            InstallOutcome::SuccessWithWarnings {
                data_dir: path.clone()
            }
            .data_dir(),
            Some(&path)
        );
        assert_eq!(
            InstallOutcome::AlreadyExists {
                data_dir: path.clone()
            }
            .data_dir(),
            Some(&path)
        );

        assert_eq!(InstallOutcome::AlreadyInstalling.data_dir(), None);
        assert_eq!(InstallOutcome::Failed.data_dir(), None);
    }
}
