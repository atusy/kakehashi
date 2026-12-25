use super::config_store::ConfigStore;
use super::events::{LanguageEvent, LanguageLoadResult, LanguageLoadSummary, LanguageLogLevel};
use super::loader::ParserLoader;
use super::parser_pool::{DocumentParserPool, ParserFactory};
use super::query_loader::{ParseFailure, QueryLoader, format_search_paths};
use super::query_store::QueryStore;
use super::registry::LanguageRegistry;
use crate::config::settings::{LanguageSettings, QueryKind, infer_query_kind};
use crate::config::{CaptureMappings, WorkspaceSettings};
use crate::error::LockResultExt;
use crate::text::terminal::escape_terminal_controls;
use log::debug;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use tree_sitter::Language;

mod install_reload;

/// How many failed language loads are remembered (see
/// `LanguageCoordinator::failed_loads`). Every one is re-read by each reload
/// trial, and names can come from document text (code-fence info strings).
const MAX_REMEMBERED_FAILED_LOADS: usize = 256;

/// Maximum length (in characters) for pattern previews in log messages.
const MAX_PREVIEW_LEN: usize = 60;

/// Backstop wait for a loser parked in [`LanguageCoordinator::ensure_language_loaded_async`]'s
/// single-flight: bounds worst-case latency if a notification is ever
/// somehow missed. A first load is expected to finish in the tens of
/// milliseconds (dlopen + query compile); this is purely defense-in-depth,
/// not a tuning knob for expected load time.
const LANGUAGE_LOAD_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Context for loading a query, including metadata for log messages.
struct QueryLoadContext<'a> {
    language_id: &'a str,
    query_kind: QueryKind,
}

/// RAII single-flight marker for [`LanguageCoordinator::ensure_language_loaded_async`]:
/// on drop, removes this language's in-flight entry (only if it still points
/// at this guard's own `Notify` — a reload never touches this map, so
/// nothing else contends the removal) and wakes every
/// parked loser, whether the load succeeded, failed, or panicked mid-flight.
struct LanguageLoadFlightGuard<'a> {
    map: &'a dashmap::DashMap<String, Arc<tokio::sync::Notify>>,
    key: String,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for LanguageLoadFlightGuard<'_> {
    fn drop(&mut self) {
        self.map
            .remove_if(&self.key, |_, current| Arc::ptr_eq(current, &self.notify));
        self.notify.notify_waiters();
    }
}

/// Coordinates language runtime components (registry, queries, configs).
pub(crate) struct LanguageCoordinator {
    query_store: QueryStore,
    config_store: ConfigStore,
    language_registry: LanguageRegistry,
    /// Shared with [`Self::scratch_sharing_caches`] copies, so a trial load
    /// resolves the same grammar objects as the live one.
    parser_loader: Arc<RwLock<ParserLoader>>,
    /// Maps derived languageId → base language name.
    /// Built from `languages.<name>.base` in configuration.
    /// Example: "rmd" → "markdown" (when rmd has `base = "markdown"`)
    base_map: RwLock<HashMap<String, String>>,
    derived_languages: RwLock<HashSet<String>>,
    config_warnings: RwLock<Vec<String>>,
    /// Negative cache for parser-load attempts: a language whose load failed
    /// (no library found on the search paths) is recorded here — tagged with
    /// the [`load_generation`](Self::load_generation) the attempt captured
    /// BEFORE scanning — so repeated resolution attempts (per injection
    /// region, per compute, for a not-installed injected language like
    /// `latex` inside `markdown_inline`) return immediately instead of
    /// re-scanning the filesystem. Validity lives in the READ: an entry only
    /// suppresses when its generation equals the current one, so an insert
    /// racing a reload (any check-then-insert window) lands inert instead of
    /// re-poisoning — no clear-vs-store ordering to get right.
    failed_loads: dashmap::DashMap<String, u64>,
    /// Serializes [`Self::record_failed_load`]'s bound check with its insert.
    failed_load_bound: Mutex<()>,
    /// Explicit configured parser failures override dynamic discovery for as
    /// long as they stand (see [`Self::registrations_valid_from`]). This closes
    /// the reload window where fallback publication can race ahead of
    /// validating `languages.<id>.parser`.
    configured_load_failures: dashmap::DashMap<String, u64>,
    /// Reload-scoped registry entries, tagged with the load generation that
    /// resolved their library path. Manually pre-registered/built-in entries are
    /// untagged; configured and dynamically discovered parsers are cache hits
    /// only from [`Self::registrations_valid_from`] on.
    reload_scoped_registrations: dashmap::DashMap<String, u64>,
    /// Original query kinds displaced by configured overrides on untagged
    /// built-in registrations. Keeping each kind separately lets a partial
    /// override preserve and later restore all other built-in query kinds.
    builtin_queries: dashmap::DashMap<(String, QueryKind), Arc<tree_sitter::Query>>,
    /// Serializes load-generation changes with registry publication so a load
    /// resolved under an old configuration, or before an install, cannot
    /// overwrite or retag a parser registered since.
    registration_lock: Mutex<()>,
    /// Makes each config/query/registry reload one state transition. Without
    /// this, a concurrent didChangeConfiguration and a finished install could
    /// combine one settings payload's languages with another's search paths.
    settings_reload_lock: Mutex<()>,
    /// Bumped by every `load_settings` and every finished install (the only
    /// events that can make a failed load succeed). Read-validated against
    /// `failed_loads` entries; see there.
    load_generation: std::sync::atomic::AtomicU64,
    /// The oldest [`load_generation`](Self::load_generation) whose
    /// registrations and configured failures still stand. `load_generation`
    /// answers whether a running load may publish and whether a recorded
    /// failure still counts; this answers whether what is registered is valid.
    registrations_valid_from: std::sync::atomic::AtomicU64,
    /// An install changed how a language in use is injected. It leaves the open
    /// documents alone, so what depends on their regions (documents opened on
    /// language servers, diagnostics) waits for the next edit or reload, and
    /// the comparison with the disk no longer shows it.
    injections_replaced_by_install: std::sync::atomic::AtomicBool,
    /// Single-flight marker for [`ensure_language_loaded_async`](Self::ensure_language_loaded_async):
    /// a language with an in-flight first load has an entry here, so a
    /// concurrent request for the same language parks on the winner's
    /// `Notify` instead of independently dlopen-ing the parser and
    /// recompiling its queries (#575). Scoped to the async entry point only
    /// — the synchronous `ensure_language_loaded` (called from non-tokio
    /// contexts: the ComputePool-run selection-range walk, a finished install,
    /// tests) does not participate, so a sync caller racing an async one on the same
    /// language can still duplicate the load once; narrower than the
    /// pre-#575 free-for-all, and the common case (an LSP request burst)
    /// goes exclusively through the async path.
    load_inflight: dashmap::DashMap<String, Arc<tokio::sync::Notify>>,
    /// Compiled queries by grammar and complete source text. A reload that
    /// reads the same text for the same grammar gets the query it already
    /// published back, so the query store's `Arc` identity tracks content: a
    /// reload can tell "re-read, unchanged" from "re-read, edited" without
    /// comparing sources. Holds `Weak`s, so it never keeps a replaced query
    /// alive; dead entries are pruned on each settings load and install. Shared
    /// with [`Self::scratch_sharing_caches`] copies.
    compiled_queries: Arc<Mutex<CompiledQueries>>,
    /// Set on a [`Self::scratch_sharing_caches`] copy, whose load is not the
    /// live one: a reload trial discards its events, and an install reports
    /// those of the languages it changes. It keeps the one warning a settings
    /// load logs directly (deprecated `aliases`) out of the log; the query
    /// loader's rare pattern-split and combination warnings still fire.
    is_trial: bool,
    /// The queries the latest [`Self::reload_would_change_languages`] trial
    /// published into the compiled-query cache, held until the next trial.
    /// The cache keeps only `Weak`s and the scratch coordinator that owned
    /// them is gone, so without this a reload the trial calls for — the live
    /// one for configured languages, the next on-demand load for discovered
    /// ones — would compile the same text again.
    trial_queries: Mutex<Vec<Arc<tree_sitter::Query>>>,
    /// Registered languages the latest trial could no longer load or loaded
    /// differently, and failed ones it now could, for the next live load to
    /// settle (see `settle_trial_findings`).
    trial_vanished: Mutex<Vec<String>>,
    trial_appeared: Mutex<Vec<String>>,
    /// On-demand loads between reading their files and publishing (see
    /// [`DynamicLoadInFlight`]).
    dynamic_loads_in_flight: std::sync::atomic::AtomicUsize,
    /// Parser libraries that exist but failed to load, and query files that
    /// failed to load or compiled with skipped patterns — the file problems a
    /// load warns about (a parser that is simply missing is not one). Read
    /// on a trial's scratch copy.
    load_problems: std::sync::atomic::AtomicUsize,
}

/// Counts one on-demand load in [`LanguageCoordinator::dynamic_loads_in_flight`]
/// for as long as it lives, from before it reads its files through
/// publishing the parser and queries, or recording the failure.
///
/// Such a load may have read its files before they changed and publish
/// what it read after a reload trial compared the registrations: without a
/// settings reload or an install bumping the generation, nothing would reject
/// that stale publication, so the trial must not call the files unchanged meanwhile.
struct DynamicLoadInFlight<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> DynamicLoadInFlight<'a> {
    fn begin(counter: &'a std::sync::atomic::AtomicUsize) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self(counter)
    }
}

impl Drop for DynamicLoadInFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Published query per (grammar, complete source text), with the patterns
/// its tolerant compilation skipped, so a reuse reports them like a compile.
type CompiledQueries = HashMap<
    (Language, String),
    (
        std::sync::Weak<tree_sitter::Query>,
        Vec<super::query_loader::SkippedPattern>,
    ),
>;

/// A query compiled (or reused) for one grammar and source text.
struct CompiledQuery {
    query: Option<Arc<tree_sitter::Query>>,
    skipped: Vec<super::query_loader::SkippedPattern>,
    failure_reason: Option<ParseFailure>,
    multi_file: bool,
}

/// A registered language as documents see it. Equality is identity: the
/// grammar compares by its loaded library, and queries by `Arc`, which
/// [`LanguageCoordinator::compiled_queries`] keeps equal for equal text. The
/// held `Arc`s also keep a replaced query's address from being reused while
/// a comparison is pending.
struct LoadedLanguage {
    language: Language,
    queries: [Option<Arc<tree_sitter::Query>>; QueryKind::ALL.len()],
}

impl PartialEq for LoadedLanguage {
    fn eq(&self, other: &Self) -> bool {
        self.language == other.language
            && self
                .queries
                .iter()
                .zip(&other.queries)
                .all(|(mine, theirs)| match (mine, theirs) {
                    (Some(mine), Some(theirs)) => Arc::ptr_eq(mine, theirs),
                    (None, None) => true,
                    _ => false,
                })
    }
}

impl Default for LanguageCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageCoordinator {
    pub(crate) fn new() -> Self {
        Self {
            query_store: QueryStore::new(),
            config_store: ConfigStore::new(),
            language_registry: LanguageRegistry::new(),
            parser_loader: Arc::new(RwLock::new(ParserLoader::new())),
            base_map: RwLock::new(HashMap::new()),
            derived_languages: RwLock::new(HashSet::new()),
            failed_loads: dashmap::DashMap::new(),
            failed_load_bound: Mutex::new(()),
            configured_load_failures: dashmap::DashMap::new(),
            reload_scoped_registrations: dashmap::DashMap::new(),
            builtin_queries: dashmap::DashMap::new(),
            registration_lock: Mutex::new(()),
            settings_reload_lock: Mutex::new(()),
            load_generation: std::sync::atomic::AtomicU64::new(0),
            registrations_valid_from: std::sync::atomic::AtomicU64::new(0),
            injections_replaced_by_install: std::sync::atomic::AtomicBool::new(false),
            config_warnings: RwLock::new(Vec::new()),
            load_inflight: dashmap::DashMap::new(),
            compiled_queries: Arc::new(Mutex::new(HashMap::new())),
            is_trial: false,
            trial_queries: Mutex::new(Vec::new()),
            trial_vanished: Mutex::new(Vec::new()),
            trial_appeared: Mutex::new(Vec::new()),
            dynamic_loads_in_flight: std::sync::atomic::AtomicUsize::new(0),
            load_problems: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Ensure a language parser is loaded, attempting dynamic load if needed.
    ///
    /// Visibility: pub(crate) - called by LSP layer (semantic_tokens, selection_range)
    /// and analysis modules to ensure parsers are available before use.
    pub(crate) fn ensure_language_loaded(&self, language_id: &str) -> LanguageLoadResult {
        loop {
            let current_generation = self
                .load_generation
                .load(std::sync::atomic::Ordering::Acquire);
            if let Some(result) = self.cached_load_verdict(language_id, current_generation) {
                return result;
            }
            // Through the failure record below: a recorded failure is a
            // publication as much as a registration is.
            let _in_flight = DynamicLoadInFlight::begin(&self.dynamic_loads_in_flight);
            let result = self.try_load_language_by_id(language_id, current_generation);
            if self.load_overtaken(language_id, &result, current_generation) {
                continue;
            }
            if self.configured_load_failed(language_id) {
                return LanguageLoadResult::default();
            }
            if !result.success {
                self.record_failed_load(language_id, current_generation);
            }
            return result;
        }
    }

    /// Whether a load that began under `generation` has to be decided again.
    ///
    /// One that published before an install stands if the install left its
    /// registration as it was. Deciding it again would find the registration
    /// and lose what the load had to report. Where a settings load or an
    /// install has replaced something since, that may be out of date.
    fn load_overtaken(
        &self,
        language_id: &str,
        result: &LanguageLoadResult,
        generation: u64,
    ) -> bool {
        self.load_generation
            .load(std::sync::atomic::Ordering::Acquire)
            != generation
            && !(result.success
                && self.still_stands(generation)
                && self
                    .reload_scoped_registrations
                    .get(language_id)
                    .is_some_and(|registered| *registered == generation))
    }

    /// Already-decided verdict for a load, or `None` when a real attempt is
    /// needed. Single-sources the negative-cache/generation protocol shared by
    /// the sync [`ensure_language_loaded`](Self::ensure_language_loaded) and the
    /// async [`ensure_language_loaded_async`](Self::ensure_language_loaded_async)
    /// so the twins cannot drift.
    ///
    /// A known-failed load UNDER THE CURRENT GENERATION skips the filesystem
    /// scan (and the warning events — the first attempt already surfaced them).
    /// An old-generation entry is inert garbage, not a suppression (see
    /// [`failed_loads`](Self::failed_loads)).
    fn cached_load_verdict(
        &self,
        language_id: &str,
        current_generation: u64,
    ) -> Option<LanguageLoadResult> {
        if self.configured_load_failed(language_id) {
            return Some(LanguageLoadResult::default());
        }
        if self.has_current_parser_registration(language_id) {
            return Some(LanguageLoadResult::success_with(Vec::new()));
        }
        if self
            .failed_loads
            .get(language_id)
            .is_some_and(|generation| *generation == current_generation)
        {
            return Some(LanguageLoadResult::default());
        }
        None
    }

    fn configured_load_failed(&self, language_id: &str) -> bool {
        self.configured_load_failures
            .get(language_id)
            .is_some_and(|generation| self.still_stands(*generation))
    }

    fn has_current_parser_registration(&self, language_id: &str) -> bool {
        self.language_registry.contains(language_id)
            && self
                .reload_scoped_registrations
                .get(language_id)
                .is_none_or(|generation| self.still_stands(*generation))
    }

    /// Whether what was registered under `generation` is still valid.
    fn still_stands(&self, generation: u64) -> bool {
        generation
            >= self
                .registrations_valid_from
                .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Record a failed load, tagged with the generation captured BEFORE the
    /// scan: if a reload landed mid-scan, the tag is already stale and this
    /// entry suppresses nothing — the store itself cannot re-poison, closing
    /// the check-then-insert window an insert-time gate had.
    fn record_failed_load(&self, language_id: &str, current_generation: u64) {
        // Past the bound, forget the rest, as every settings load used to:
        // configuration pushes that skip the reload never load settings, so
        // the bound is kept here. Forgetting only costs a language a fresh
        // lookup (or the reload trial's attention) until it fails again.
        // Serialized so concurrent failures cannot all pass the check.
        let _bound = self
            .failed_load_bound
            .lock()
            .recover_poison("LanguageCoordinator::record_failed_load");
        if self.failed_loads.len() >= MAX_REMEMBERED_FAILED_LOADS {
            self.failed_loads.clear();
        }
        self.failed_loads
            .insert(language_id.to_string(), current_generation);
    }

    /// Async twin of [`ensure_language_loaded`](Self::ensure_language_loaded)
    /// for tokio-worker call sites (document-open/reparse, injection
    /// discovery): a language's first load runs the parser `.so` dlopen plus
    /// disk reads and `tree_sitter::Query` compilation for every query kind
    /// — tens of milliseconds of blocking work that must not run inline on
    /// an async task (#575). Runs the same [`try_load_language_by_id`]
    /// through `spawn_blocking`, and single-flights concurrent callers for
    /// the same language through [`load_inflight`](Self::load_inflight) so a
    /// request burst against one cold language (or a host document injecting
    /// it into many regions) collapses to a single load in the common case.
    /// Not a hard exactly-once guarantee: the synchronous
    /// `ensure_language_loaded` path does not participate (see `load_inflight`),
    /// and a cancelled winner can be briefly double-loaded — both are benign,
    /// idempotent re-registers.
    ///
    /// Only the winner's [`LanguageLoadResult`] carries the load's events
    /// (log messages, warnings) — a loser that parked and woke re-derives
    /// its own success/failure from `language_registry`/`failed_loads`
    /// (never the winner's result directly), so on a failed load every
    /// loser in the burst gets an empty `LanguageLoadResult::default()`
    /// with no events, even though the winner already logged the error
    /// once. Matches the synchronous [`ensure_language_loaded`](Self::ensure_language_loaded)'s
    /// existing cached-failure behavior — a caller must not assume every
    /// invocation surfaces load events for a language it didn't win the
    /// race to load.
    pub(crate) async fn ensure_language_loaded_async(
        self: &Arc<Self>,
        language_id: &str,
    ) -> LanguageLoadResult {
        loop {
            let current_generation = self
                .load_generation
                .load(std::sync::atomic::Ordering::Acquire);
            if let Some(result) = self.cached_load_verdict(language_id, current_generation) {
                return result;
            }

            // `get` before `entry`: the loser path (marker present) is the
            // common case under a burst, and `entry` would clone the owned
            // key just to find it occupied.
            let notify = if let Some(current) = self.load_inflight.get(language_id) {
                Arc::clone(&current)
            } else {
                match self.load_inflight.entry(language_id.to_string()) {
                    dashmap::mapref::entry::Entry::Occupied(occupied) => Arc::clone(occupied.get()),
                    dashmap::mapref::entry::Entry::Vacant(vacant) => {
                        // Re-check inside the claim: a winner may have
                        // registered the language (success) or recorded its
                        // failure and dropped its marker between the
                        // top-of-loop check and this claim — either verdict
                        // spares us a redundant dlopen scan and re-log.
                        if let Some(result) =
                            self.cached_load_verdict(language_id, current_generation)
                        {
                            return result;
                        }
                        let notify = Arc::new(tokio::sync::Notify::new());
                        vacant.insert(Arc::clone(&notify));
                        // RAII: removes the marker and wakes every parked
                        // loser on ANY exit from this arm — a normal return
                        // (load succeeded or failed), a panic INSIDE the
                        // closure (caught and surfaced as a `JoinError` value
                        // below, so the fn still returns normally), OR this
                        // future being dropped mid-`.await` by request
                        // cancellation. Cancellation is why RAII is required:
                        // the detached `spawn_blocking` closure runs on to
                        // completion and registers the language, but the
                        // marker must be cleared and losers woken NOW, or a
                        // loser re-parks every backstop interval indefinitely.
                        // A loser promoted by that cancellation may briefly
                        // double-load; benign — `immortal_library` caches the
                        // dlopen and registry/query inserts are idempotent
                        // overwrites.
                        let _guard = LanguageLoadFlightGuard {
                            map: &self.load_inflight,
                            key: language_id.to_string(),
                            notify: Arc::clone(&notify),
                        };

                        let coordinator = Arc::clone(self);
                        let owned_id = language_id.to_string();
                        let result = tokio::task::spawn_blocking(move || {
                            // Through the failure record below: a recorded
                            // failure is a publication as much as a
                            // registration is.
                            let _in_flight =
                                DynamicLoadInFlight::begin(&coordinator.dynamic_loads_in_flight);
                            let result = coordinator
                                .try_load_language_by_id(&owned_id, current_generation);
                            // Record the failure INSIDE the blocking task so a
                            // winner cancelled mid-`.await` (its future dropped)
                            // still populates the negative cache: the detached
                            // task runs to completion regardless of the awaiting
                            // task's fate, so without this the scan+log would
                            // repeat for every later caller until one survives
                            // the await. Idempotent with the JoinError branch's
                            // record below.
                            if !result.success {
                                coordinator.record_failed_load(&owned_id, current_generation);
                            }
                            result
                        })
                        .await
                        .unwrap_or_else(|join_error| {
                            // Reached only when the closure PANICKED (the
                            // awaiting task is alive here, so this is not the
                            // cancellation path) — the in-closure record never
                            // ran, so record the synthetic failure here.
                            self.record_failed_load(language_id, current_generation);
                            LanguageLoadResult::failure_with(LanguageEvent::log(
                                LanguageLogLevel::Error,
                                format!(
                                    "language load for '{}' failed on the blocking pool: {join_error}",
                                    escape_terminal_controls(language_id),
                                ),
                            ))
                        });

                        if self.load_overtaken(language_id, &result, current_generation) {
                            continue;
                        }
                        if self.configured_load_failed(language_id) {
                            return LanguageLoadResult::default();
                        }
                        return result;
                    }
                }
            };
            // Register interest BEFORE re-validating the marker (mirrors
            // `captures.rs`'s single-flight): `enable()` makes a
            // `notify_waiters()` call that happens between here and the
            // `.await` below visible to this waiter — awaiting bare
            // `notify.notified()` without it has a lost-wakeup window
            // between reading the `Arc<Notify>` above and this future's
            // first poll, where a winner whose load finishes in that gap
            // (e.g. the `search_paths.is_empty()` fast-fail) removes the
            // marker and calls `notify_waiters()` before we're registered
            // to receive it. A bare `notify.notified().await` here would then
            // block on a notification that already fired, resolving only via
            // the 1s backstop below (and, without it, never — no future
            // winner for this language creates a fresh `Notify` to wake it).
            // The
            // re-check after `enable()` catches a winner that already
            // exited before we registered — its `notify_waiters()` preceded
            // our `enable()`, so we skip waiting and loop back immediately
            // instead of awaiting a notification that already happened.
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let winner_live = self
                .load_inflight
                .get(language_id)
                .is_some_and(|current| Arc::ptr_eq(&current, &notify));
            if winner_live {
                tokio::select! {
                    _ = &mut notified => {}
                    _ = tokio::time::sleep(LANGUAGE_LOAD_WAIT_TIMEOUT) => {}
                }
            }
            // Loop back: re-check registry/failed_loads/in-flight from
            // scratch rather than trusting the winner's outcome directly —
            // the winner may have failed (loser re-derives the same
            // failed_loads verdict) or a reload may have landed concurrently.
        }
    }

    /// Initialize from workspace-level settings and return coordination events.
    ///
    /// Visibility: pub(crate) - called by LSP layer during initialization and
    /// settings updates to configure language support.
    pub(crate) fn load_settings(&self, settings: &WorkspaceSettings) -> LanguageLoadSummary {
        let results = self.load_settings_by_language(settings);
        let mut summary = LanguageLoadSummary::default();
        summary.events.extend(self.config_warning_events());
        for (language_id, result) in results {
            summary.record(&language_id, result);
        }
        summary
    }

    /// [`Self::load_settings`] with each language's result kept apart.
    fn load_settings_by_language(
        &self,
        settings: &WorkspaceSettings,
    ) -> Vec<(String, LanguageLoadResult)> {
        let _reload = self
            .settings_reload_lock
            .lock()
            .recover_poison("LanguageCoordinator::load_settings(reload)");
        self.prune_compiled_queries();
        self.config_store.update_from_settings(settings);
        self.clear_derived_languages();
        // A reload is one of the two events (a finished install is the other)
        // that can turn a failed load into a success — bump the
        // generation so every existing negative entry stops suppressing
        // (validity is read-side; see `failed_loads`). The stale entries stay:
        // they are how a later reload trial knows which languages documents
        // were waiting for, which a finished install does not retry. A success
        // removes its entry.
        {
            let _registration = self
                .registration_lock
                .lock()
                .recover_poison("LanguageCoordinator::load_settings(generation)");
            let generation = 1 + self
                .load_generation
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            self.registrations_valid_from
                .store(generation, std::sync::atomic::Ordering::Release);
            self.injections_replaced_by_install
                .store(false, std::sync::atomic::Ordering::Release);
        }
        self.configured_load_failures.clear();

        // Build base map from language configs
        self.build_base_map(&settings.languages);

        // Partition languages into (no-base, has-base) groups.
        // HashMap iteration order is arbitrary, so explicit partitioning
        // ensures base languages are loaded before derived ones.
        let (eager_load_candidates, skipped_languages): (Vec<_>, Vec<_>) = settings
            .languages
            .iter()
            .partition(|(lang_name, config)| should_eager_load_language(lang_name, config));
        let (base_languages, derived_languages): (Vec<_>, Vec<_>) = eager_load_candidates
            .into_iter()
            .partition(|(_, config)| config.base.is_none());
        let mut results = Vec::new();
        let search_paths = self.config_store.search_paths();

        for (lang_name, _) in skipped_languages {
            debug!(
                target: "kakehashi::config",
                "Skipping eager load for inheritance-only language root '{}'",
                escape_terminal_controls(lang_name)
            );
        }

        // Pass 1: Load all languages WITHOUT base (normal path)
        for (lang_name, config) in &base_languages {
            let result = self.load_single_language(lang_name, config, &search_paths);
            results.push((String::from(*lang_name), result));
        }

        // Pass 2: For each language WITH base, register base's parser and queries
        // under the derived name.
        // A single visiting set is shared across all iterations so that cycle
        // detection spans the entire pass (each recursive load_derived_language
        // call already shares the set via &mut, but a shared top-level set
        // avoids redundant cycle re-discovery between iterations).
        let mut visiting = HashSet::new();
        for (derived_name, config) in &derived_languages {
            let result = self.load_derived_language(
                derived_name,
                config,
                &settings.languages,
                &search_paths,
                &mut visiting,
            );
            results.push((String::from(*derived_name), result));
        }

        self.settle_trial_findings();
        results
    }

    /// Settle what the latest trial found, now that the reload it called for
    /// has run. Nothing else would, and the trial would report the same
    /// change on every push from now on:
    ///
    /// - An older-generation registration it could no longer load (the parser
    ///   went away) or loaded differently (a query changed) stays registered
    ///   as it was until something loads that language again; it is
    ///   unregistered, so the next document that needs it loads what is on
    ///   disk. Registrations this load made current stay.
    /// - A failed language it could now load (the parser appeared) is not
    ///   loaded by this load unless configured; its failure is forgotten, so
    ///   the next document that needs it loads it.
    fn settle_trial_findings(&self) {
        if self.is_trial {
            return;
        }
        for language_id in std::mem::take(
            &mut *self
                .trial_appeared
                .lock()
                .recover_poison("LanguageCoordinator::settle_trial_findings(appeared)"),
        ) {
            self.failed_loads.remove(&language_id);
        }
        let vanished = std::mem::take(
            &mut *self
                .trial_vanished
                .lock()
                .recover_poison("LanguageCoordinator::settle_trial_findings"),
        );
        if vanished.is_empty() {
            return;
        }
        let _registration = self
            .registration_lock
            .lock()
            .recover_poison("LanguageCoordinator::settle_trial_findings(registration)");
        for language_id in vanished {
            if self.reload_scoped_registrations.contains_key(&language_id)
                && !self.has_current_parser_registration(&language_id)
            {
                self.language_registry.unregister(&language_id);
                self.reload_scoped_registrations.remove(&language_id);
                self.query_store.remove_queries(&language_id);
            }
        }
    }

    /// Whether applying `settings` would change any language a document can be
    /// parsed or highlighted with — a parser or query appearing, disappearing,
    /// or now resolving to a different grammar or query text — WITHOUT
    /// touching this coordinator.
    ///
    /// Runs the whole reload on a scratch copy sharing only the grammar and
    /// compiled-query caches: every parser and query file is re-read, for the
    /// configured languages and for every language loaded or attempted on
    /// demand. The live registrations, generation and query store stay as
    /// they are, so a caller that finds nothing changed can skip the reload
    /// entirely. Blocking: reads files and compiles queries.
    pub(crate) fn reload_would_change_languages(&self, settings: &WorkspaceSettings) -> bool {
        // A load that read its files before they changed can still publish
        // them after this comparison; only a real reload rejects it.
        if self
            .dynamic_loads_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
        {
            return true;
        }
        // Snapshot before the trial: the held `Arc`s keep every currently
        // published query interned, so an unchanged re-read resolves to it.
        // Every registration and every recorded failure counts, whatever
        // generation tagged it: a finished install leaves the failures from
        // before it to the next document that needs them, and what an earlier
        // reload retired may not have been loaded again yet. Their re-read is
        // as much this reload's job as a current one's.
        let current = self.registered_languages();
        let failed: Vec<String> = self
            .failed_loads
            .iter()
            .map(|entry| entry.key().clone())
            .collect();

        let scratch = self.scratch_sharing_caches();
        let _ = scratch.load_settings(settings);
        let _ = scratch.load_on_demand(current.keys().chain(&failed));
        let trial = scratch.current_languages();
        *self
            .trial_vanished
            .lock()
            .recover_poison("LanguageCoordinator::reload_would_change_languages(vanished)") =
            current
                .iter()
                .filter(|(language_id, loaded)| trial.get(*language_id) != Some(*loaded))
                .map(|(language_id, _)| language_id.clone())
                .collect();
        *self
            .trial_appeared
            .lock()
            .recover_poison("LanguageCoordinator::reload_would_change_languages(appeared)") =
            failed
                .iter()
                .filter(|language_id| trial.contains_key(*language_id))
                .cloned()
                .collect();
        // A broken parser or query file loads to the same (absent or partial)
        // result however it is broken, so identity cannot tell a newly broken
        // file from an old one. Reload whenever the files have problems, as
        // every configuration push did before the skip existed: that is the
        // only way their warnings reach the user.
        let changed = current != trial
            || self
                .injections_replaced_by_install
                .load(std::sync::atomic::Ordering::Acquire)
            || scratch
                .load_problems
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0;
        *self
            .trial_queries
            .lock()
            .recover_poison("LanguageCoordinator::reload_would_change_languages") = trial
            .into_values()
            .flat_map(|loaded| loaded.queries.into_iter().flatten())
            .collect();
        changed
    }

    /// A fresh coordinator sharing this one's grammar and compiled-query
    /// caches, carrying over the registrations no settings load produces
    /// (built-in grammars, untagged) with their current and original queries.
    fn scratch_sharing_caches(&self) -> Self {
        let scratch = Self {
            parser_loader: Arc::clone(&self.parser_loader),
            compiled_queries: Arc::clone(&self.compiled_queries),
            is_trial: true,
            ..Self::new()
        };
        for language_id in self.language_registry.language_ids() {
            if self.reload_scoped_registrations.contains_key(&language_id) {
                continue;
            }
            let Some(language) = self.language_registry.get(&language_id) else {
                continue;
            };
            for kind in QueryKind::ALL {
                if let Some(query) = self.query_store.get_query(kind, &language_id) {
                    scratch
                        .query_store
                        .insert_query(kind, language_id.clone(), query);
                }
            }
            scratch.language_registry.register(language_id, language);
        }
        for entry in self.builtin_queries.iter() {
            scratch
                .builtin_queries
                .insert(entry.key().clone(), Arc::clone(entry.value()));
        }
        scratch
    }

    /// The load generation, for tests that pin a reload skipped
    /// the load entirely.
    #[cfg(test)]
    pub(crate) fn load_generation(&self) -> u64 {
        self.load_generation
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Every registered language, retired ones included.
    fn registered_languages(&self) -> HashMap<String, LoadedLanguage> {
        self.language_registry
            .language_ids()
            .into_iter()
            .filter_map(|language_id| {
                let loaded = self.registered_language(&language_id)?;
                Some((language_id, loaded))
            })
            .collect()
    }

    /// Every registered language whose registration still stands.
    fn current_languages(&self) -> HashMap<String, LoadedLanguage> {
        let mut languages = self.registered_languages();
        languages.retain(|language_id, _| self.has_current_parser_registration(language_id));
        languages
    }

    /// The grammar and queries a document of `language_id` is parsed and
    /// highlighted with.
    fn registered_language(&self, language_id: &str) -> Option<LoadedLanguage> {
        Some(LoadedLanguage {
            language: self.language_registry.get(language_id)?,
            queries: QueryKind::ALL.map(|kind| self.query_store.get_query(kind, language_id)),
        })
    }

    /// Load each of `languages` that the settings did not already decide,
    /// returning the results of the attempts made.
    fn load_on_demand<'a>(
        &self,
        languages: impl Iterator<Item = &'a String>,
    ) -> Vec<(String, LanguageLoadResult)> {
        languages
            .filter(|language_id| {
                !self.has_current_parser_registration(language_id)
                    && !self.configured_load_failed(language_id)
            })
            .map(|language_id| {
                (
                    language_id.clone(),
                    self.ensure_language_loaded(language_id),
                )
            })
            .collect()
    }

    /// Load a derived language by copying parser and queries from its base.
    ///
    /// The base's parser is loaded first (if not already available), then
    /// registered under the derived name. Queries are similarly copied.
    ///
    /// Manages the `visiting` set to detect circular chains: inserts before
    /// the load attempt and removes after, regardless of outcome.
    fn load_derived_language(
        &self,
        derived_name: &str,
        config: &LanguageSettings,
        languages: &HashMap<String, LanguageSettings>,
        search_paths: &[PathBuf],
        visiting: &mut HashSet<String>,
    ) -> LanguageLoadResult {
        let inserted = visiting.insert(derived_name.to_string());
        let outcome = self.load_derived_language_inner(
            derived_name,
            config,
            languages,
            search_paths,
            visiting,
        );
        if inserted {
            visiting.remove(derived_name);
        }
        outcome
    }

    /// Core logic for loading a derived language, separated from visiting-set
    /// management. All early returns are plain returns — no IIFE needed.
    fn load_derived_language_inner(
        &self,
        derived_name: &str,
        config: &LanguageSettings,
        languages: &HashMap<String, LanguageSettings>,
        search_paths: &[PathBuf],
        visiting: &mut HashSet<String>,
    ) -> LanguageLoadResult {
        let base_name = match &config.base {
            Some(name) if name != derived_name => name.as_str(),
            Some(_) => {
                // Self-reference: load as a normal language using its own config
                return self.load_standalone_derived_language(derived_name, config, search_paths);
            }
            None => {
                return LanguageLoadResult::failure_with(LanguageEvent::log(
                    LanguageLogLevel::Error,
                    format!(
                        "load_derived_language called for '{derived_name}' without base",
                        derived_name = escape_terminal_controls(derived_name)
                    ),
                ));
            }
        };

        let base_config = languages.get(base_name);
        let base_is_inheritance_only = base_config
            .is_some_and(|base_config| !should_eager_load_language(base_name, base_config));

        if base_is_inheritance_only {
            return self.load_standalone_derived_language(derived_name, config, search_paths);
        }

        if base_config.is_none() && config.parser.is_some() {
            return self.load_standalone_derived_language(derived_name, config, search_paths);
        }

        // Ensure base language is loaded (may need dynamic load from search paths)
        if let Err(result) = self.ensure_base_loaded(
            derived_name,
            base_name,
            config,
            languages,
            search_paths,
            visiting,
        ) {
            return result;
        }

        // Get the base's Language object and register under derived name
        let Some(language) = self.language_registry.get(base_name) else {
            return LanguageLoadResult::failure_with(LanguageEvent::log(
                LanguageLogLevel::Error,
                format!(
                    "Base language '{base_name}' was loaded but not found in registry",
                    base_name = escape_terminal_controls(base_name)
                ),
            ));
        };

        if let Some(base_config) = base_config
            && config.parser != base_config.parser
        {
            return self.load_standalone_derived_language(derived_name, config, search_paths);
        }

        self.register_derived_from_base(
            derived_name,
            base_name,
            config,
            base_config,
            search_paths,
            &language,
        )
    }

    /// Register a derived language by reusing the base's parser and copying
    /// (or loading) queries. Marks the language as derived in the tracking set.
    fn register_derived_from_base(
        &self,
        derived_name: &str,
        base_name: &str,
        config: &LanguageSettings,
        base_config: Option<&LanguageSettings>,
        search_paths: &[PathBuf],
        language: &tree_sitter::Language,
    ) -> LanguageLoadResult {
        // One registration section from query removal through registration,
        // like the configured and dynamic paths, so a same-generation dynamic
        // load of this name cannot slip its queries in between.
        let _registration = self
            .registration_lock
            .lock()
            .recover_poison("LanguageCoordinator::register_derived_from_base");
        self.query_store.remove_queries(derived_name);

        let mut events = Vec::new();
        let should_load_derived_queries = config.queries.is_some()
            && base_config.is_none_or(|base_config| config.queries != base_config.queries);
        if should_load_derived_queries {
            events.extend(self.load_queries_for_language(
                derived_name,
                config,
                search_paths,
                language,
            ));
        } else {
            for kind in QueryKind::ALL {
                if let Some(query) = self.query_store.get_query(kind, base_name) {
                    self.query_store
                        .insert_query(kind, derived_name.to_string(), query);
                }
            }
        }

        // Queries BEFORE the parser, as on every other publication path: a
        // reader that finds the derived parser must find its queries.
        self.register_configured_language(derived_name, language.clone());
        self.derived_languages
            .write()
            .recover_poison("LanguageCoordinator::register_derived_from_base(derived_languages)")
            .insert(derived_name.to_string());

        events.push(LanguageEvent::log(
            LanguageLogLevel::Info,
            format!(
                "Derived language '{derived_name}' loaded from base '{base_name}'",
                derived_name = escape_terminal_controls(derived_name),
                base_name = escape_terminal_controls(base_name)
            ),
        ));
        if self.has_queries(derived_name) {
            events.push(LanguageEvent::semantic_tokens_refresh(
                derived_name.to_string(),
            ));
        }

        LanguageLoadResult::success_with(events)
    }

    /// Ensure the base language is loaded into the registry.
    ///
    /// Returns `Ok(())` if the base is already loaded or was successfully loaded.
    /// Returns `Err(LanguageLoadResult)` if loading failed — the caller should
    /// return that result directly (it may be a standalone fallback or an error).
    fn ensure_base_loaded(
        &self,
        derived_name: &str,
        base_name: &str,
        derived_config: &LanguageSettings,
        languages: &HashMap<String, LanguageSettings>,
        search_paths: &[PathBuf],
        visiting: &mut HashSet<String>,
    ) -> Result<(), LanguageLoadResult> {
        let current_generation = self
            .load_generation
            .load(std::sync::atomic::Ordering::Acquire);
        if self.has_current_parser_registration(base_name) {
            return Ok(());
        }

        let base_config = languages.get(base_name);
        let base_result = match base_config {
            Some(base_config) if !visiting.contains(base_name) => {
                if base_config.base.is_some() {
                    self.load_derived_language(
                        base_name,
                        base_config,
                        languages,
                        search_paths,
                        visiting,
                    )
                } else {
                    self.load_single_language(base_name, base_config, search_paths)
                }
            }
            Some(_) => LanguageLoadResult::failure_with(LanguageEvent::log(
                LanguageLogLevel::Error,
                format!(
                    "Cannot load derived language '{derived_name}': \
                     base language '{base_name}' is part of a circular chain",
                    derived_name = escape_terminal_controls(derived_name),
                    base_name = escape_terminal_controls(base_name)
                ),
            )),
            None => self.try_load_language_by_id(base_name, current_generation),
        };

        if base_result.success {
            Ok(())
        } else if derived_config.parser.is_some() {
            Err(self.load_standalone_derived_language(derived_name, derived_config, search_paths))
        } else {
            Err(LanguageLoadResult::failure_with(LanguageEvent::log(
                LanguageLogLevel::Error,
                format!(
                    "Cannot load derived language '{derived_name}': \
                     base language '{base_name}' not found",
                    derived_name = escape_terminal_controls(derived_name),
                    base_name = escape_terminal_controls(base_name)
                ),
            )))
        }
    }

    fn load_standalone_derived_language(
        &self,
        derived_name: &str,
        config: &LanguageSettings,
        search_paths: &[PathBuf],
    ) -> LanguageLoadResult {
        let result = self.load_single_language(derived_name, config, search_paths);
        if result.success {
            self.derived_languages
                .write()
                .recover_poison(
                    "LanguageCoordinator::load_standalone_derived_language(derived_languages)",
                )
                .insert(derived_name.to_string());
        }
        result
    }

    fn clear_derived_languages(&self) {
        let mut derived_languages = self
            .derived_languages
            .write()
            .recover_poison("LanguageCoordinator::clear_derived_languages");

        for language_id in derived_languages.drain() {
            self.language_registry.unregister(&language_id);
            self.query_store.remove_queries(&language_id);
        }
    }

    /// Build the derived → base language map from configuration.
    ///
    /// For each language with `base = "markdown"`, maps derived_name → "markdown".
    /// This enables editors sending languageId "rmd" to use the "markdown" parser.
    ///
    /// Also warns if the deprecated `aliases` field is still in use.
    fn build_base_map(&self, languages: &HashMap<String, LanguageSettings>) {
        let mut base_map = self
            .base_map
            .write()
            .recover_poison("LanguageCoordinator::build_base_map");
        let mut config_warnings = self
            .config_warnings
            .write()
            .recover_poison("LanguageCoordinator::build_base_map(config_warnings)");

        base_map.clear();
        config_warnings.clear();

        for (lang_name, config) in languages {
            if let Some(base) = &config.base {
                if lang_name == base {
                    log::debug!(
                        target: "kakehashi::config",
                        "Language '{}' has base='{}' (self-reference, chain terminator)",
                        escape_terminal_controls(lang_name), escape_terminal_controls(base)
                    );
                } else if config.parser.is_some()
                    && languages
                        .get(base)
                        .is_none_or(|base_config| config.parser != base_config.parser)
                {
                    log::debug!(
                        target: "kakehashi::language_detection",
                        "Skipping base fallback for '{}' because it defines its own parser",
                        escape_terminal_controls(lang_name)
                    );
                } else {
                    base_map.insert(lang_name.clone(), base.clone());
                    log::debug!(
                        target: "kakehashi::language_detection",
                        "Registered base '{}' → '{}'",
                        escape_terminal_controls(lang_name),
                        escape_terminal_controls(base)
                    );
                }
            }

            if let Some(aliases) = &config.aliases {
                let message =
                    crate::config::deprecation::aliases_deprecation_notice(lang_name, aliases);
                if !self.is_trial {
                    log::warn!(target: "kakehashi::config", "{message}");
                }
                config_warnings.push(message);
            }
        }
    }

    /// Test probe: a base mapping installed mid-flight, so a test can tell
    /// which side of a hand-off a language resolution ran on.
    #[cfg(test)]
    pub(crate) fn set_base_mapping(&self, language_id: &str, base: &str) {
        self.base_map
            .write()
            .recover_poison("LanguageCoordinator::set_base_mapping")
            .insert(language_id.to_string(), base.to_string());
    }

    /// Resolve a derived languageId to its base language name.
    ///
    /// Returns the registered base mapping, otherwise `None`. A declaration is
    /// intentionally not registered when the derived language owns a distinct
    /// parser; see [`Self::build_base_map`].
    /// Example: "rmd" → Some("markdown") when its base mapping is eligible.
    fn resolve_base(&self, language_id: &str) -> Option<String> {
        let base_map = self
            .base_map
            .read()
            .recover_poison("LanguageCoordinator::resolve_base");

        base_map.get(language_id).cloned()
    }

    fn config_warning_events(&self) -> Vec<LanguageEvent> {
        let mut warnings = self
            .config_warnings
            .write()
            .recover_poison("LanguageCoordinator::config_warning_events");

        warnings
            .drain(..)
            .map(|message| LanguageEvent::show_message(LanguageLogLevel::Warning, message))
            .collect()
    }

    /// language-detection-fallback-chain: Try candidate directly, then with config-based base fallback.
    ///
    /// Returns the language name if a parser is available (either directly or via base).
    /// This is applied as a sub-step after each detection method.
    fn try_with_base_fallback(&self, candidate: &str) -> Option<String> {
        // Direct match
        if self.has_parser_available(candidate) {
            return Some(candidate.to_string());
        }
        // Config-based base resolution
        if let Some(base) = self.resolve_base(candidate)
            && self.has_parser_available(&base)
        {
            return Some(base);
        }
        None
    }

    /// Try to dynamically load a language by ID from configured search paths
    ///
    /// Visibility: Internal only - called by ensure_language_loaded.
    /// Not exposed as public API to keep interface minimal (YAGNI).
    fn try_load_language_by_id(
        &self,
        language_id: &str,
        current_generation: u64,
    ) -> LanguageLoadResult {
        let search_paths = self.config_store.search_paths();
        if search_paths.is_empty() {
            return LanguageLoadResult::failure_with(LanguageEvent::log(
                LanguageLogLevel::Warning,
                format!(
                    "No search paths configured, cannot load language '{language_id}'",
                    language_id = escape_terminal_controls(language_id)
                ),
            ));
        }

        // Warning: parser may not exist yet (dynamic discovery)
        let language =
            match self.load_parser(language_id, None, &search_paths, LanguageLogLevel::Warning) {
                Ok(lang) => lang,
                Err(result) => return result,
            };
        let mut events = Vec::new();
        if !self.publish_dynamic_language(language_id, language.clone(), current_generation, || {
            // Publish queries under the same generation gate as the parser.
            // A reload cannot advance the generation and then be overwritten
            // by queries resolved from the previous search paths.
            self.load_all_queries(
                &language,
                &search_paths,
                language_id,
                "Dynamically loaded",
                &mut events,
            );
        }) {
            return LanguageLoadResult::default();
        }

        events.push(LanguageEvent::log(
            LanguageLogLevel::Info,
            format!(
                "Dynamically loaded language {language_id} from search paths",
                language_id = escape_terminal_controls(language_id)
            ),
        ));
        if self.has_queries(language_id) {
            events.push(LanguageEvent::semantic_tokens_refresh(
                language_id.to_string(),
            ));
        }

        LanguageLoadResult::success_with(events)
    }

    fn publish_dynamic_language<F>(
        &self,
        language_id: &str,
        language: Language,
        expected_generation: u64,
        publish_queries: F,
    ) -> bool
    where
        F: FnOnce(),
    {
        let _registration = self
            .registration_lock
            .lock()
            .recover_poison("LanguageCoordinator::register_dynamic_language");
        if self
            .load_generation
            .load(std::sync::atomic::Ordering::Acquire)
            != expected_generation
            || self.configured_load_failed(language_id)
        {
            return false;
        }
        // A duplicate of a load that already published (concurrent first
        // loads are admitted): the language is in place, and clearing its
        // queries again would reopen the parser-without-queries window.
        if self.has_current_parser_registration(language_id) {
            return true;
        }
        // Queries BEFORE the parser: `has_parser_available` reads the registry
        // without this lock, so a parse admitted the instant the parser lands
        // would otherwise run its injection pass against a store the queries
        // have not reached yet and record the document as injection-free.
        self.query_store.remove_queries(language_id);
        publish_queries();
        self.language_registry
            .register(language_id.to_string(), language);
        self.reload_scoped_registrations
            .insert(language_id.to_string(), expected_generation);
        self.failed_loads.remove(language_id);
        true
    }

    /// Resolve and load a parser for the given language.
    ///
    /// Publication is deliberately separate so the caller can serialize it
    /// with load-generation changes. Returns `Ok(Language)` on success,
    /// or `Err(LanguageLoadResult)` with an appropriate failure event.
    ///
    /// `missing_parser_level` controls how a missing parser is reported:
    /// - `Warning` for dynamic loading — the parser may not exist yet (normal)
    /// - `Error` for config-driven loading — the parser was explicitly configured
    ///   but cannot be found (configuration problem)
    fn load_parser(
        &self,
        lang_name: &str,
        parser_config: Option<&str>,
        search_paths: &[PathBuf],
        missing_parser_level: LanguageLogLevel,
    ) -> Result<Language, LanguageLoadResult> {
        let library_path =
            QueryLoader::resolve_library_path(parser_config, lang_name, search_paths);
        let Some(lib_path) = library_path else {
            let message = if !super::query_loader::is_single_path_component(lang_name) {
                format!(
                    "Refused parser lookup for language '{}': not a single path component",
                    escape_terminal_controls(lang_name),
                )
            } else {
                format!(
                    "No parser path found for language '{}' in search paths: {}",
                    escape_terminal_controls(lang_name),
                    format_search_paths(search_paths),
                )
            };
            return Err(LanguageLoadResult::failure_with(LanguageEvent::log(
                missing_parser_level,
                message,
            )));
        };

        let language = {
            let result = self
                .parser_loader
                .write()
                .recover_poison("LanguageCoordinator::load_parser")
                .load_language(&lib_path, lang_name);
            match result {
                Ok(lang) => lang,
                Err(err) => {
                    // A configured parser path that does not exist yet is a
                    // missing parser, not a broken one. One whose existence
                    // cannot even be checked (no permission, a symlink loop)
                    // is broken.
                    if !matches!(lib_path.try_exists(), Ok(false)) {
                        self.note_load_problem();
                    }
                    return Err(LanguageLoadResult::failure_with(LanguageEvent::log(
                        LanguageLogLevel::Error,
                        format!(
                            "Failed to load language {} from {}: {}",
                            escape_terminal_controls(lang_name),
                            escape_terminal_controls(&lib_path.to_string_lossy()),
                            escape_terminal_controls(&err.to_string())
                        ),
                    )));
                }
            }
        };

        Ok(language)
    }

    /// Load all three query types (highlights, bindings, injections) for a language.
    fn load_all_queries(
        &self,
        language: &Language,
        search_paths: &[PathBuf],
        lang_name: &str,
        context: &str,
        events: &mut Vec<LanguageEvent>,
    ) {
        for query_kind in QueryKind::ALL {
            self.load_query(
                language,
                search_paths,
                QueryLoadContext {
                    language_id: lang_name,
                    query_kind,
                },
                context,
                events,
                |store, query| store.insert_query(query_kind, lang_name.to_string(), query),
            );
        }
    }

    /// Load a query file with inheritance resolution.
    fn load_query(
        &self,
        language: &Language,
        paths: &[PathBuf],
        ctx: QueryLoadContext<'_>,
        context: &str,
        events: &mut Vec<LanguageEvent>,
        insert_fn: impl FnOnce(&QueryStore, Arc<tree_sitter::Query>),
    ) {
        let filename = ctx.query_kind.filename();
        let result = match QueryLoader::resolve_query(paths, ctx.language_id, filename) {
            Ok(resolved) => self.compile_query(language, resolved.content, resolved.file_count > 1),
            Err(err @ crate::language::query_loader::QueryLoadError::RefusedLanguage(_)) => {
                debug!("{err}");
                return;
            }
            Err(crate::language::query_loader::QueryLoadError::NotFound) => {
                debug!(
                    "Query file {}/{} not found in search paths (this is normal if not provided)",
                    escape_terminal_controls(ctx.language_id),
                    filename
                );
                return;
            }
            Err(err) => {
                self.note_load_problem();
                events.push(LanguageEvent::log(
                    LanguageLogLevel::Warning,
                    format!(
                        "Failed to load {} query for {}: {err}",
                        ctx.query_kind.name(),
                        escape_terminal_controls(ctx.language_id)
                    ),
                ));
                return;
            }
        };

        let query_label = format!("{}/{}", escape_terminal_controls(ctx.language_id), filename);
        let success_prefix = format!(
            "{} {} for {}",
            context,
            ctx.query_kind.name(),
            escape_terminal_controls(ctx.language_id)
        );
        self.process_query_result(result, &query_label, &success_prefix, events, insert_fn);
    }

    /// Load a query from explicit paths (unified queries configuration).
    fn load_query_from_paths<P: AsRef<Path>>(
        &self,
        language: &Language,
        paths: &[P],
        ctx: QueryLoadContext<'_>,
        events: &mut Vec<LanguageEvent>,
        insert_fn: impl FnOnce(&QueryStore, Arc<tree_sitter::Query>),
    ) {
        let result = match QueryLoader::load_content_from_paths(paths) {
            Ok(source) => self.compile_query(language, source, paths.len() > 1),
            Err(err) => {
                self.note_load_problem();
                events.push(LanguageEvent::log(
                    LanguageLogLevel::Error,
                    format!(
                        "Failed to load {} query for {}: {err}",
                        ctx.query_kind.name(),
                        escape_terminal_controls(ctx.language_id)
                    ),
                ));
                return;
            }
        };

        let query_label = format!(
            "{} {} query",
            escape_terminal_controls(ctx.language_id),
            ctx.query_kind.name()
        );
        let success_prefix = format!(
            "{} query loaded for {}",
            ctx.query_kind.name(),
            escape_terminal_controls(ctx.language_id)
        );
        self.process_query_result(result, &query_label, &success_prefix, events, insert_fn);
    }

    /// Compile `source` for `language`, or reuse the query already published
    /// for exactly that grammar and text without compiling. See
    /// [`Self::compiled_queries`].
    fn compile_query(
        &self,
        language: &Language,
        source: String,
        multi_file: bool,
    ) -> CompiledQuery {
        let key = (language.clone(), source);
        if let Some((published, skipped)) = self
            .compiled_queries
            .lock()
            .recover_poison("LanguageCoordinator::compile_query(lookup)")
            .get(&key)
            .and_then(|(query, skipped)| Some((query.upgrade()?, skipped.clone())))
        {
            return CompiledQuery {
                query: Some(published),
                skipped,
                failure_reason: None,
                multi_file,
            };
        }
        // Compile outside the lock; a concurrent compile of the same text
        // settles on whichever published first.
        let parsed = QueryLoader::parse_query(language, &key.1, multi_file);
        let query = parsed.query.map(|query| {
            let mut compiled = self
                .compiled_queries
                .lock()
                .recover_poison("LanguageCoordinator::compile_query(publish)");
            let (entry, skipped) = compiled
                .entry(key)
                .or_insert_with(|| (std::sync::Weak::new(), Vec::new()));
            if let Some(published) = entry.upgrade() {
                return published;
            }
            let query = Arc::new(query);
            *entry = Arc::downgrade(&query);
            *skipped = parsed.skipped.clone();
            query
        });
        CompiledQuery {
            query,
            skipped: parsed.skipped,
            failure_reason: parsed.failure_reason,
            multi_file: parsed.multi_file,
        }
    }

    /// Drop the [`Self::compiled_queries`] entries nothing references anymore.
    fn prune_compiled_queries(&self) {
        self.compiled_queries
            .lock()
            .recover_poison("LanguageCoordinator::prune_compiled_queries")
            .retain(|_, (query, _)| query.strong_count() > 0);
    }

    fn note_load_problem(&self) {
        self.load_problems
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Process a ParseResult: log skipped patterns, insert query, log outcome.
    fn process_query_result(
        &self,
        result: CompiledQuery,
        query_label: &str,
        success_prefix: &str,
        events: &mut Vec<LanguageEvent>,
        insert_fn: impl FnOnce(&QueryStore, Arc<tree_sitter::Query>),
    ) {
        if !result.skipped.is_empty() || result.query.is_none() {
            self.note_load_problem();
        }
        // Log warnings for skipped patterns
        for skipped in &result.skipped {
            let preview = truncate_preview(&skipped.text, MAX_PREVIEW_LEN);
            // When several files were combined (inherits parents, extends
            // overlays), line numbers refer to the combined query, not any
            // one source file
            let line_note = if result.multi_file {
                " (in combined query)"
            } else {
                ""
            };
            events.push(LanguageEvent::log(
                LanguageLogLevel::Warning,
                format!(
                    "Skipped invalid pattern in {query_label} (lines {}-{}{}): {} | pattern: {}",
                    skipped.start_line, skipped.end_line, line_note, skipped.error, preview
                ),
            ));
        }

        match result.query {
            Some(query) => {
                insert_fn(&self.query_store, query);
                let skipped_count = result.skipped.len();
                let msg = if skipped_count > 0 {
                    format!("{success_prefix} ({skipped_count} pattern(s) skipped)")
                } else {
                    success_prefix.to_string()
                };
                events.push(LanguageEvent::log(LanguageLogLevel::Info, msg));
            }
            None => {
                if let Some(reason) = &result.failure_reason {
                    let msg = match reason {
                        ParseFailure::PatternSplitFailed(err) => {
                            format!(
                                "Failed to parse {query_label}: could not split patterns ({err})"
                            )
                        }
                        ParseFailure::AllPatternsInvalid => {
                            format!(
                                "Failed to load {query_label}: all {} pattern(s) were invalid",
                                result.skipped.len()
                            )
                        }
                        ParseFailure::CombinationFailed(err) => {
                            format!("Failed to combine patterns in {query_label}: {err}")
                        }
                    };
                    events.push(LanguageEvent::log(LanguageLogLevel::Warning, msg));
                }
            }
        }
    }

    /// Path-only language detection for CLI directory walks
    /// (`kakehashi format <dir>`), loading the parser on first sight.
    ///
    /// [`Self::detect_language`] only accepts a candidate whose parser is
    /// already **loaded**, which works in LSP mode because `didOpen` loads
    /// parsers before anything queries the chain — but a directory walk
    /// filters paths before any document is opened, when the registry is
    /// still empty. This variant tries to load the candidate (and its
    /// configured base) from the search paths, so "installed but not yet
    /// loaded" counts as formattable. Auto-install is never triggered:
    /// a language whose parser is not installed is silently skipped.
    pub(crate) fn loadable_language_for_path(&self, path: &str) -> Option<String> {
        let token = super::heuristic::extract_token_from_path(path)?;
        // Normalize via syntect ("md" → "markdown"); fall back to the
        // raw token for extensions syntect doesn't know but a config
        // entry (possibly via `base`) might.
        let candidate =
            super::heuristic::detect_from_token(token).unwrap_or_else(|| token.to_string());

        self.load_candidate_or_base(candidate)
    }

    /// Like [`Self::loadable_language_for_path`], but falls back to
    /// first-line content detection (shebang, mode line) for extensionless
    /// files. `detect_language`'s own first-line stage only accepts
    /// already-loaded parsers, so an explicit CLI path like a
    /// `#!/usr/bin/env lua` script would otherwise silently fail detection
    /// before anything had a chance to load the lua parser.
    pub(crate) fn loadable_language_for_document(
        &self,
        path: &str,
        content: &str,
    ) -> Option<String> {
        if let Some(lang) = self.loadable_language_for_path(path) {
            return Some(lang);
        }
        let candidate = super::heuristic::detect_from_first_line(content)?;
        self.load_candidate_or_base(candidate)
    }

    /// Candidate-only document detection for unknown LSP language IDs.
    ///
    /// Unlike [`Self::loadable_language_for_document`], this does not load
    /// parsers. It only normalizes path/first-line heuristics and resolves a
    /// configured base, leaving didOpen's existing async load/auto-install path
    /// to do any parser work.
    pub(crate) fn candidate_language_for_document(
        &self,
        path: &str,
        content: &str,
    ) -> Option<String> {
        if let Some(token) = super::heuristic::extract_token_from_path(path) {
            if let Some(candidate) = super::heuristic::detect_from_token(token) {
                return Some(self.resolve_base(&candidate).unwrap_or(candidate));
            }
            if let Some(base) = self.resolve_base(token) {
                return Some(base);
            }
            if Path::new(path).extension().is_some() {
                return Some(token.to_string());
            }
        }

        if let Some(candidate) = super::heuristic::detect_from_first_line(content) {
            return Some(self.resolve_base(&candidate).unwrap_or(candidate));
        }

        None
    }

    /// Possible document grammars, without depending on parser availability.
    /// A rejection must cover every fallback: an unavailable parser can finish
    /// loading while a re-open barrier is waiting for the document's parse.
    pub(crate) fn document_language_candidates(
        &self,
        path: &str,
        content: &str,
        language_id: Option<&str>,
    ) -> Vec<String> {
        let mut candidates = Vec::new();
        let mut add = |candidate: &str| {
            if !candidates.iter().any(|existing| existing == candidate) {
                candidates.push(candidate.to_string());
            }
            if let Some(base) = self.resolve_base(candidate)
                && !candidates.contains(&base)
            {
                candidates.push(base);
            }
        };
        if let Some(language) = language_id {
            add(language);
        }
        if let Some(token) = super::heuristic::extract_token_from_path(path) {
            if let Some(candidate) = super::heuristic::detect_from_token(token) {
                add(&candidate);
            } else {
                add(token);
            }
        }
        if let Some(candidate) = super::heuristic::detect_from_first_line(content) {
            add(&candidate);
        }
        candidates
    }

    /// Load `candidate` (or its configured base) from the search paths,
    /// returning the name that actually loaded.
    fn load_candidate_or_base(&self, candidate: String) -> Option<String> {
        if self.ensure_language_loaded(&candidate).success {
            return Some(candidate);
        }
        let base = self.resolve_base(&candidate)?;
        self.ensure_language_loaded(&base).success.then_some(base)
    }

    /// Check if a parser is available for a given language name.
    ///
    /// Used by the detection fallback chain (language-detection-fallback-chain) to determine whether
    /// to accept a detection result or continue to the next method.
    ///
    /// Visibility: pub(crate) - called by LSP layer (lsp_impl) to check parser
    /// availability before attempting language operations.
    pub(crate) fn has_parser_available(&self, language_name: &str) -> bool {
        !self.configured_load_failed(language_name)
            && self.has_current_parser_registration(language_name)
    }

    /// Whether a stored host label carries parser or configuration identity
    /// that a fallback parse must preserve. Explicit bridge languages count even
    /// without a Tree-sitter parser; a wildcard server does not declare every
    /// unknown client label to be a language.
    pub(crate) fn is_declared_host_language(
        &self,
        language_id: &str,
        settings: &WorkspaceSettings,
    ) -> bool {
        settings.languages.contains_key(language_id)
            || self.resolve_base(language_id).is_some()
            || self.has_parser_available(language_id)
            || settings.language_servers.values().any(|server| {
                server.languages.as_ref().is_some_and(|languages| {
                    languages
                        .iter()
                        .any(|language| language != "*" && language == language_id)
                })
            })
    }

    /// Parser-aware language-detection fallback chain for host documents;
    /// returns the first language with an available parser. Each stage is
    /// detect → base resolution → availability:
    /// (1) LSP `languageId` (if not `"plaintext"`); (2) heuristics — explicit
    /// token (`"py"`, `"js"`), path token via `extract_token_from_path`, then
    /// first-line content (shebang, mode line, Emacs markers).
    /// Host call: `detect_language(path, content, None, language_id)`.
    pub(crate) fn detect_language(
        &self,
        path: &str,
        content: &str,
        token: Option<&str>,
        language_id: Option<&str>,
    ) -> Option<String> {
        self.detect_language_logged(path, content, token, language_id, log::Level::Debug)
    }

    /// Host-language detection for high-frequency paths that log at TRACE.
    pub(crate) fn detect_language_trace(
        &self,
        path: &str,
        content: &str,
        token: Option<&str>,
        language_id: Option<&str>,
    ) -> Option<String> {
        self.detect_language_logged(path, content, token, language_id, log::Level::Trace)
    }

    /// Canonical injection language for bridge selection and virtual URIs.
    ///
    /// Candidate selection deliberately does not inspect parser state: eager
    /// bridge selection and virtual URIs must stay stable before and after a
    /// parser loads. An eligible configured base mapping for the explicit
    /// identifier takes precedence. An otherwise unconfigured explicit
    /// `plaintext` remains `plaintext`; other identifiers proceed through syntect
    /// token normalization and then first-line fallback. Consequently,
    /// registering a parser under a non-canonical key such as `py` or `js` does
    /// not change bridge keys/URIs: bridge configuration uses
    /// `python`/`javascript` unless the explicit identifier itself has an
    /// eligible base mapping (for example, `py.base`).
    ///
    /// `None` only when `cancel` fired during the first-line scan.
    pub(crate) fn canonical_injection_language(
        &self,
        identifier: &str,
        content: &str,
        cancel: Option<&crate::cancel::CancelToken>,
    ) -> Option<String> {
        if let Some(base) = self.resolve_base(identifier) {
            return Some(base);
        }
        if identifier == "plaintext" {
            return Some(identifier.to_string());
        }
        if let Some(candidate) = super::heuristic::detect_from_token(identifier) {
            return Some(self.resolve_base(&candidate).unwrap_or(candidate));
        }
        if let Some(candidate) =
            super::heuristic::detect_from_first_line_cancellable(content, cancel)?
        {
            return Some(self.resolve_base(&candidate).unwrap_or(candidate));
        }
        Some(identifier.to_string())
    }

    fn detect_language_logged(
        &self,
        path: &str,
        content: &str,
        token: Option<&str>,
        language_id: Option<&str>,
        level: log::Level,
    ) -> Option<String> {
        let (result, method, candidate) =
            self.detect_language_with_method(path, content, token, language_id);

        match result {
            Some(ref lang) => {
                log::log!(
                    target: "kakehashi::language_detection",
                    level,
                    "Detected '{}' via {} for path='{}'",
                    escape_terminal_controls(lang),
                    method,
                    escape_terminal_controls(path)
                );
            }
            None => {
                if let Some(detected) = candidate {
                    log::log!(
                        target: "kakehashi::language_detection",
                        level,
                        "Detected '{}' but no parser available for path='{}'",
                        escape_terminal_controls(&detected),
                        escape_terminal_controls(path)
                    );
                } else {
                    log::log!(
                        target: "kakehashi::language_detection",
                        level,
                        "No language detected for path='{}'",
                        escape_terminal_controls(path)
                    );
                }
            }
        }

        result
    }

    /// Internal detection returning (result, method, last_candidate_without_parser).
    ///
    /// - `result`: The detected language with an available parser, if found
    /// - `method`: Description of the detection method that succeeded
    /// - `last_candidate`: The last detected candidate without a parser (for logging)
    fn detect_language_with_method(
        &self,
        path: &str,
        content: &str,
        token: Option<&str>,
        language_id: Option<&str>,
    ) -> (Option<String>, &'static str, Option<String>) {
        // Track last detected candidate without parser for logging
        let mut last_candidate: Option<String> = None;

        // 1. Try languageId (with base fallback)
        if let Some(lang_id) = language_id
            && lang_id != "plaintext"
        {
            if let Some(result) = self.try_with_base_fallback(lang_id) {
                return (Some(result), "languageId", None);
            }
            last_candidate = Some(lang_id.to_string());
        }

        // 2. Try heuristic detection: token, path-derived token, first line (shebang)
        //    Short-circuits on first successful match.
        //
        // Token priority (language-detection-fallback-chain):
        // - Explicit token (e.g., code fence identifier) takes precedence
        // - Path-derived token (extension or basename) is used as fallback
        // - First line (shebang/mode line) for extensionless files
        let effective_token = token.or_else(|| super::heuristic::extract_token_from_path(path));

        if let Some(tok) = effective_token {
            // First try syntect-based detection (normalizes "py" → "python", etc.)
            if let Some(candidate) = super::heuristic::detect_from_token(tok) {
                if let Some(result) = self.try_with_base_fallback(&candidate) {
                    let method = if token.is_some() {
                        "token"
                    } else {
                        "path-token"
                    };
                    return (Some(result), method, None);
                }
                // Syntect recognized but no parser available - record for logging
                last_candidate = Some(candidate);
            } else if let Some(result) = self.try_with_base_fallback(tok) {
                // Syntect doesn't recognize the token, try it directly as base
                // This handles extensions like "jsx", "tsx" that syntect doesn't know
                // but may be configured with base (e.g., jsx has base = "javascript")
                let method = if token.is_some() {
                    "token"
                } else {
                    "path-token"
                };
                return (Some(result), method, None);
            } else {
                // Neither syntect nor base resolved - record raw token for logging
                last_candidate = Some(tok.to_string());
            }
        }

        if let Some(candidate) = super::heuristic::detect_from_first_line(content) {
            if let Some(result) = self.try_with_base_fallback(&candidate) {
                return (Some(result), "first-line", None);
            }
            last_candidate = Some(candidate);
        }

        (None, "none", last_candidate)
    }

    /// language-detection-fallback-chain injection-language detection. Normally uses the same chain as `detect_language`
    /// (1: direct id, 2: syntect normalisation `py→python`, `js→javascript`,
    /// 3: first-line shebang/mode-line) but *loads* the parser instead of
    /// only checking availability — injection discovery runs before we know
    /// which parsers are needed. Each step runs through `try_load_with_base`
    /// for config-based base resolution (e.g. `rmd→markdown`). Explicit
    /// `plaintext` is the exception: only an eligible configured base is loaded,
    /// otherwise it remains featureless and returns `None` without heuristics.
    pub(crate) fn resolve_injection_language(
        &self,
        identifier: &str,
        content: &str,
    ) -> Option<(String, LanguageLoadResult)> {
        // trace!, not debug!: this runs per injection region per parse/walk
        // (thousands per keystroke on injection-heavy documents), and at
        // debug level the log volume itself becomes a measurable cost.
        log::trace!(
            target: "kakehashi::language_detection",
            "Resolving injection language for identifier='{}', content_len={}",
            escape_terminal_controls(identifier),
            content.len()
        );

        // 1. Try the identifier first. Explicit plaintext remains featureless
        // unless it has an eligible configured base mapping; loading plaintext
        // itself or applying content heuristics would violate that explicit key.
        if identifier == "plaintext" {
            let base = self.resolve_base(identifier)?;
            let found = self.try_load_with_base(&base)?;
            log::trace!(
                target: "kakehashi::language_detection",
                "Resolved injection '{}' -> '{}' via configured plaintext base",
                escape_terminal_controls(identifier), escape_terminal_controls(&found.0)
            );
            return Some(found);
        }
        if let Some(found) = self.try_load_with_base(identifier) {
            log::trace!(
                target: "kakehashi::language_detection",
                "Resolved injection '{}' -> '{}' via identifier (direct or base)",
                escape_terminal_controls(identifier), escape_terminal_controls(&found.0)
            );
            return Some(found);
        }

        // 2. Try syntect token normalization (handles py -> python, js -> javascript, etc.)
        if let Some(normalized) = super::heuristic::detect_from_token(identifier)
            && let Some(found) = self.try_load_with_base(&normalized)
        {
            log::trace!(
                target: "kakehashi::language_detection",
                "Resolved injection '{}' -> '{}' via syntect token (direct or base)",
                escape_terminal_controls(identifier), escape_terminal_controls(&found.0)
            );
            return Some(found);
        }

        // 3. Try first-line detection (shebang, mode line)
        if let Some(first_line_lang) = super::heuristic::detect_from_first_line(content)
            && let Some(found) = self.try_load_with_base(&first_line_lang)
        {
            log::trace!(
                target: "kakehashi::language_detection",
                "Resolved injection '{}' -> '{}' via first-line detection (direct or base)",
                escape_terminal_controls(identifier), escape_terminal_controls(&found.0)
            );
            return Some(found);
        }

        log::trace!(
            target: "kakehashi::language_detection",
            "Failed to resolve injection language for identifier='{}'",
            escape_terminal_controls(identifier)
        );
        None
    }

    /// Try to load a language directly, then via config base resolution.
    ///
    /// Returns `(resolved_name, load_result)` on success, or `None` if
    /// neither direct load nor base resolution succeeded.
    fn try_load_with_base(&self, candidate: &str) -> Option<(String, LanguageLoadResult)> {
        let result = self.ensure_language_loaded(candidate);
        if result.success {
            return Some((candidate.to_string(), result));
        }
        if let Some(base) = self.resolve_base(candidate) {
            let result = self.ensure_language_loaded(&base);
            if result.success {
                return Some((base, result));
            }
        }
        None
    }

    /// Create a document parser pool.
    ///
    /// Visibility: pub(crate) - called by LSP layer (lsp_impl) and analysis modules
    /// to obtain parser instances for document processing.
    pub(crate) fn create_document_parser_pool(&self) -> DocumentParserPool {
        let parser_factory = ParserFactory::new(self.language_registry.clone());
        DocumentParserPool::new(parser_factory)
    }

    /// Access the query store.
    ///
    /// Visibility: pub(crate) - used internally by coordinator methods and
    /// by test code that needs to register queries directly.
    pub(crate) fn query_store(&self) -> &QueryStore {
        &self.query_store
    }

    /// Check if queries exist for a language.
    ///
    /// Visibility: pub(crate) - called by LSP layer (lsp_impl) to determine if
    /// semantic tokens should be refreshed after language load.
    pub(crate) fn has_queries(&self, lang_name: &str) -> bool {
        self.query_store().has_highlight_query(lang_name)
    }

    /// Get highlight query for a language.
    ///
    /// Visibility: pub(crate) - called by LSP layer (semantic_tokens) and analysis
    /// layer (refactor, semantic) for syntax highlighting and token analysis.
    pub(crate) fn highlight_query(&self, lang_name: &str) -> Option<Arc<tree_sitter::Query>> {
        self.query_store().highlight_query(lang_name)
    }

    /// Get injection query for a language.
    ///
    /// Visibility: pub(crate) - called by LSP layer (multiple handlers) and analysis
    /// layer (refactor, semantic, selection) for nested language support.
    pub(crate) fn injection_query(&self, lang_name: &str) -> Option<Arc<tree_sitter::Query>> {
        self.query_store().injection_query(lang_name)
    }

    /// Get bindings query for a language (lexical name resolution).
    ///
    /// Visibility: pub(crate) - called by the LSP layer's native
    /// definition/references/documentHighlight/rename contributors.
    pub(crate) fn bindings_query(&self, lang_name: &str) -> Option<Arc<tree_sitter::Query>> {
        self.query_store().bindings_query(lang_name)
    }

    /// Get capture mappings.
    ///
    /// Visibility: pub(crate) - called by LSP layer (semantic_tokens) and analysis
    /// layer (refactor) for custom capture-to-token-type mapping.
    pub(crate) fn capture_mappings(&self) -> Arc<CaptureMappings> {
        self.config_store.capture_mappings()
    }

    fn load_single_language(
        &self,
        lang_name: &str,
        config: &LanguageSettings,
        search_paths: &[PathBuf],
    ) -> LanguageLoadResult {
        // One critical section from query removal through parser
        // registration, like `publish_dynamic_language`: a same-generation
        // dynamic load of this language would otherwise slip its queries in
        // between the configured queries and the configured parser, leaving
        // the registry with a configured parser over dynamic queries.
        let _registration = self
            .registration_lock
            .lock()
            .recover_poison("LanguageCoordinator::load_single_language");
        let generation = self
            .load_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let pre_registered =
            config.parser.is_none() && self.has_current_parser_registration(lang_name);
        let pre_registered_is_builtin =
            pre_registered && self.reload_scoped_registrations.get(lang_name).is_none();
        let configured_query_kinds = config.queries.as_ref().map(|queries| {
            queries
                .iter()
                .filter_map(|query| query.kind.or_else(|| infer_query_kind(&query.path)))
                .collect::<HashSet<_>>()
        });
        if pre_registered_is_builtin {
            for kind in QueryKind::ALL {
                let key = (lang_name.to_string(), kind);
                if !self.builtin_queries.contains_key(&key)
                    && let Some(query) = self.query_store.get_query(kind, lang_name)
                {
                    self.builtin_queries.insert(key, query);
                }
            }
        }
        if !pre_registered_is_builtin {
            // Query kinds absent from the new configuration must disappear; the
            // insertion helpers only replace kinds that successfully load.
            self.query_store.remove_queries(lang_name);
        } else {
            self.query_store.remove_queries(lang_name);
            for kind in QueryKind::ALL {
                let restore_kind = match &configured_query_kinds {
                    None => true,
                    Some(kinds) if kinds.is_empty() => false,
                    Some(kinds) => !kinds.contains(&kind),
                };
                if !restore_kind {
                    continue;
                }
                if let Some(query) = self
                    .builtin_queries
                    .get(&(lang_name.to_string(), kind))
                    .map(|entry| Arc::clone(entry.value()))
                {
                    self.query_store
                        .insert_query(kind, lang_name.to_string(), query);
                }
            }
        }
        let language = if pre_registered {
            self.language_registry
                .get(lang_name)
                .expect("current parser registration disappeared")
        } else {
            match self.load_parser(
                lang_name,
                config.parser.as_deref(),
                search_paths,
                LanguageLogLevel::Error,
            ) {
                Ok(lang) => lang,
                Err(result) => {
                    self.record_configured_load_failure(lang_name, generation);
                    self.record_failed_load(lang_name, generation);
                    return result;
                }
            }
        };
        // Queries BEFORE the parser, for the same reason as
        // `publish_dynamic_language`: a reader that finds the parser must find
        // its queries.
        let mut events = self.load_queries_for_language(lang_name, config, search_paths, &language);
        if !pre_registered_is_builtin {
            self.register_configured_language(lang_name, language.clone());
        }
        events.push(LanguageEvent::log(
            LanguageLogLevel::Info,
            format!(
                "Language {lang_name} loaded.",
                lang_name = escape_terminal_controls(lang_name)
            ),
        ));
        LanguageLoadResult::success_with(events)
    }

    /// Register a configured (or derived) language's parser. The caller holds
    /// `registration_lock`: every publication path runs as one section from
    /// query removal through this registration.
    fn register_configured_language(&self, language_id: &str, language: Language) {
        self.language_registry
            .register(language_id.to_string(), language);
        self.configured_load_failures.remove(language_id);
        self.failed_loads.remove(language_id);
        let generation = self
            .load_generation
            .load(std::sync::atomic::Ordering::Acquire);
        self.reload_scoped_registrations
            .insert(language_id.to_string(), generation);
    }

    /// Record that `language_id`'s configured parser failed to load under
    /// `generation`. The caller holds `registration_lock` (the configured load
    /// runs as one registration section).
    fn record_configured_load_failure(&self, language_id: &str, generation: u64) {
        self.configured_load_failures
            .insert(language_id.to_string(), generation);
        self.language_registry.unregister(language_id);
        self.reload_scoped_registrations.remove(language_id);
        self.query_store.remove_queries(language_id);
    }

    fn load_queries_for_language(
        &self,
        lang_name: &str,
        config: &LanguageSettings,
        search_paths: &[PathBuf],
        language: &Language,
    ) -> Vec<LanguageEvent> {
        let mut events = Vec::new();

        // Process unified queries field if present
        if let Some(queries) = &config.queries {
            events.extend(self.load_unified_queries(lang_name, queries, language));
            return events;
        }

        // Fall back to search paths when queries field is not specified
        if !search_paths.is_empty() {
            self.load_all_queries(
                language,
                search_paths,
                lang_name,
                "Loaded from search paths",
                &mut events,
            );
        }

        events
    }

    /// Load queries from the unified queries field (new format).
    ///
    /// Processes each QueryItem, using explicit kind or inferring from filename.
    /// Unknown patterns (where kind is None and cannot be inferred) are skipped.
    fn load_unified_queries(
        &self,
        lang_name: &str,
        queries: &[crate::config::settings::QueryItem],
        language: &Language,
    ) -> Vec<LanguageEvent> {
        let mut events = Vec::new();

        // Group query paths by their effective kind
        let mut highlights: Vec<String> = Vec::new();
        let mut bindings: Vec<String> = Vec::new();
        let mut injections: Vec<String> = Vec::new();

        for query in queries {
            let effective_kind = query.kind.or_else(|| infer_query_kind(&query.path));
            match effective_kind {
                Some(QueryKind::Highlights) => highlights.push(query.path.clone()),
                Some(QueryKind::Bindings) => bindings.push(query.path.clone()),
                Some(QueryKind::Injections) => injections.push(query.path.clone()),
                None => {
                    // Skip unrecognized patterns silently
                }
            }
        }

        for (query_kind, paths) in [
            (QueryKind::Highlights, &highlights),
            (QueryKind::Bindings, &bindings),
            (QueryKind::Injections, &injections),
        ] {
            if !paths.is_empty() {
                self.load_query_from_paths(
                    language,
                    paths,
                    QueryLoadContext {
                        language_id: lang_name,
                        query_kind,
                    },
                    &mut events,
                    |store, q| store.insert_query(query_kind, lang_name.to_string(), q),
                );
            }
        }

        events
    }

    /// Get a clone of the language registry for parallel processing.
    ///
    /// This allows the parallel injection processor to create thread-local
    /// parser factories without going through the coordinator's document
    /// parser pool. The registry is safely clonable (uses Arc internally).
    pub(crate) fn language_registry_for_parallel(&self) -> LanguageRegistry {
        self.language_registry.clone()
    }

    /// Configured root search paths, for request-time resolution of dynamic
    /// capture query kinds — `queries/<lang>/<kind>.scm` lookups against the
    /// same bases config-time loading uses (captures-protocol §"Kind resolution").
    pub(crate) fn search_paths(&self) -> Vec<std::path::PathBuf> {
        self.config_store.search_paths()
    }
}

/// Truncate a pattern string for display in log messages.
///
/// Collapses whitespace and truncates to max_len characters, adding "..." if truncated.
fn truncate_preview(pattern: &str, max_len: usize) -> String {
    // Collapse all whitespace (including newlines) to single spaces
    let collapsed: String = pattern.split_whitespace().collect::<Vec<_>>().join(" ");
    let char_count = collapsed.chars().count();
    if char_count <= max_len {
        collapsed
    } else {
        // Truncate to max_len characters (including the "...")
        let truncate_at = max_len.saturating_sub(3);
        let truncated: String = collapsed.chars().take(truncate_at).collect();
        format!("{truncated}...")
    }
}

/// Self-referential entries without an explicit parser are configuration roots.
/// They participate in base-chain resolution but should not be eager-loaded.
fn should_eager_load_language(language_id: &str, config: &LanguageSettings) -> bool {
    !(config.base.as_deref() == Some(language_id) && config.parser.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::expand::make_env;
    use crate::config::settings::RawWorkspaceSettings;
    use std::fs;
    use tempfile::tempdir;

    /// Pins the #575 single-flight fix: a caller that arrives while another
    /// caller already claimed the in-flight marker for a language must PARK
    /// on that marker (not independently attempt its own load), and must
    /// wake once the marker is cleared and notified. Simulates a winner
    /// mid-load by claiming the marker directly (mirroring
    /// `captures_full_single_flight_loser_serves_winner_memo`'s technique) —
    /// a real dlopen fixture isn't needed to pin the coordination mechanic.
    #[tokio::test(start_paused = true)]
    async fn concurrent_load_for_the_same_language_parks_on_the_in_flight_winner() {
        let coordinator = Arc::new(LanguageCoordinator::new());
        let notify = Arc::new(tokio::sync::Notify::new());
        coordinator
            .load_inflight
            .insert("nosuchlang".to_string(), Arc::clone(&notify));

        let loser = Arc::clone(&coordinator);
        let request =
            tokio::spawn(async move { loser.ensure_language_loaded_async("nosuchlang").await });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !request.is_finished(),
            "a concurrent caller must park on the in-flight winner, not race it"
        );

        coordinator.load_inflight.remove("nosuchlang");
        notify.notify_waiters();

        // Woken, the loser loops back: the registry still doesn't contain
        // the language and no `failed_loads` entry exists (the simulated
        // winner never really ran), so it becomes its own winner and
        // attempts a fresh load — which fails fast (no search paths
        // configured) rather than hanging or panicking.
        let result = request
            .await
            .expect("the parked task must not panic on wake");
        assert!(
            !result.success,
            "a language with no search paths configured cannot load"
        );
    }

    /// Two callers racing the SAME cold language must run the load exactly
    /// once: only the winner's `try_load_language_by_id` runs and returns the
    /// "no search paths" event; the other caller (parked-then-cached, or
    /// arrived after the negative-cache entry landed) re-derives its verdict
    /// and returns an empty `LanguageLoadResult::default()`. Deleting the
    /// single-flight would let BOTH run the load -> two event-bearing results.
    /// Also pins the loser-gets-empty-events-on-failure contract.
    #[tokio::test]
    async fn two_concurrent_callers_run_the_load_once() {
        let coordinator = Arc::new(LanguageCoordinator::new());
        let a = Arc::clone(&coordinator);
        let b = Arc::clone(&coordinator);
        let (ra, rb) = tokio::join!(
            async move { a.ensure_language_loaded_async("nosuchlang").await },
            async move { b.ensure_language_loaded_async("nosuchlang").await },
        );

        let with_events = [&ra, &rb].iter().filter(|r| !r.events.is_empty()).count();
        assert_eq!(
            with_events, 1,
            "the load must run once, not once per caller"
        );
        assert!(!ra.success && !rb.success, "no search paths -> both fail");
        assert!(
            coordinator.load_inflight.is_empty(),
            "the RAII guard must clear the in-flight marker on exit"
        );
    }

    /// The 1s [`LANGUAGE_LOAD_WAIT_TIMEOUT`] backstop must free a loser whose
    /// wakeup was lost. Simulate the lost wakeup by removing the winner's
    /// marker WITHOUT notifying: only the backstop can now unpark the loser,
    /// which loops back and (finding no marker) becomes its own winner.
    /// Deleting the `sleep` arm makes this hang -> test timeout.
    ///
    /// NOTE: this pins the backstop's *recovery value*, not the `enable()` +
    /// `winner_live` recheck of the lost-wakeup fix (b428a1f9c) directly. That
    /// recheck branch is only reachable under true cross-thread timing — the
    /// loser prologue from `load_inflight.get()` through the recheck runs in a
    /// single uninterrupted poll with no `.await` seam, so a current-thread
    /// runtime cannot place a winner's `remove_if`+`notify_waiters()` at the
    /// one instant that would diverge the two branches. It is therefore not
    /// deterministically testable; a timing-based stress test was
    /// deliberately omitted to keep the suite flake-free.
    #[tokio::test(start_paused = true)]
    async fn parked_loser_recovers_via_backstop_when_wake_is_lost() {
        let coordinator = Arc::new(LanguageCoordinator::new());
        let notify = Arc::new(tokio::sync::Notify::new());
        coordinator
            .load_inflight
            .insert("nosuchlang".to_string(), Arc::clone(&notify));

        let loser = Arc::clone(&coordinator);
        let request =
            tokio::spawn(async move { loser.ensure_language_loaded_async("nosuchlang").await });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !request.is_finished(),
            "the loser must park while the marker is live"
        );

        // Remove the marker but never notify: a lost wakeup. Only the backstop
        // can free the loser now.
        coordinator.load_inflight.remove("nosuchlang");
        tokio::time::sleep(LANGUAGE_LOAD_WAIT_TIMEOUT + std::time::Duration::from_millis(1)).await;

        let result = request.await.expect("the loser must not panic");
        assert!(
            !result.success,
            "loops back, becomes winner, fast-fails on no search paths"
        );
    }

    #[test]
    fn test_injection_direct_identifier_first() {
        let coordinator = LanguageCoordinator::new();
        // Register "python" parser
        coordinator
            .language_registry_for_parallel()
            .register("python".to_string(), tree_sitter_python::LANGUAGE.into());

        // Direct identifier "python" should work
        let result = coordinator.resolve_injection_language("python", "print('hello')");
        assert!(result.is_some());
        let (resolved, load_result) = result.unwrap();
        assert_eq!(resolved, "python");
        assert!(load_result.success);
    }

    #[test]
    fn test_injection_uses_syntect_token() {
        let coordinator = LanguageCoordinator::new();
        // Register "python" parser (not "py")
        coordinator
            .language_registry_for_parallel()
            .register("python".to_string(), tree_sitter_python::LANGUAGE.into());

        // Token "py" should resolve to "python" via syntect's detect_from_token
        let result = coordinator.resolve_injection_language("py", "print('hello')");
        assert!(result.is_some());
        let (resolved, load_result) = result.unwrap();
        assert_eq!(resolved, "python");
        assert!(load_result.success);
    }

    #[test]
    fn test_injection_unknown_base_returns_none() {
        let coordinator = LanguageCoordinator::new();
        // No parsers registered

        // Unknown language with no parser should return None
        let result = coordinator.resolve_injection_language("unknown_lang", "");
        assert!(result.is_none());

        // Known token but no parser should also return None
        let result = coordinator.resolve_injection_language("py", "");
        assert!(result.is_none());
    }

    #[test]
    fn test_injection_uses_config_base() {
        // When config has rmd.base = "markdown", injection resolution should use it
        let coordinator = LanguageCoordinator::new();

        // Register "markdown" parser (not "rmd")
        coordinator
            .language_registry_for_parallel()
            .register("markdown".to_string(), tree_sitter_rust::LANGUAGE.into());

        // Build base map: "rmd" → "markdown"
        let mut languages = HashMap::new();
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                ..Default::default()
            },
        );
        coordinator.build_base_map(&languages);

        // Injection "rmd" should resolve to "markdown" via base
        let result = coordinator.resolve_injection_language("rmd", "");
        assert!(result.is_some(), "rmd should resolve via config base");
        let (resolved, load_result) = result.unwrap();
        assert_eq!(resolved, "markdown");
        assert!(load_result.success);
    }

    #[test]
    fn test_injection_plaintext_uses_eligible_config_base() {
        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry_for_parallel()
            .register("python".to_string(), tree_sitter_python::LANGUAGE.into());
        coordinator.build_base_map(&HashMap::from([(
            "plaintext".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("python".to_string()),
                ..Default::default()
            },
        )]));

        let (resolved, load_result) = coordinator
            .resolve_injection_language("plaintext", "#!/usr/bin/env ruby")
            .expect("eligible plaintext base must drive parser resolution");

        assert_eq!(resolved, "python");
        assert!(load_result.success);
    }

    #[test]
    fn test_injection_plaintext_without_base_stays_featureless() {
        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry_for_parallel()
            .register("python".to_string(), tree_sitter_python::LANGUAGE.into());

        assert!(
            coordinator
                .resolve_injection_language("plaintext", "#!/usr/bin/env python")
                .is_none()
        );
    }

    #[test]
    fn test_injection_prefers_direct_over_base() {
        let coordinator = LanguageCoordinator::new();
        // Register both "js" and "javascript" as separate parsers
        let registry = coordinator.language_registry_for_parallel();
        registry.register("js".to_string(), tree_sitter_rust::LANGUAGE.into());
        registry.register("javascript".to_string(), tree_sitter_rust::LANGUAGE.into());

        // "js" should resolve to "js" (direct), not "javascript" (base)
        let result = coordinator.resolve_injection_language("js", "");
        assert!(result.is_some());
        let (resolved, _) = result.unwrap();
        assert_eq!(
            resolved, "js",
            "Direct identifier should be preferred over base"
        );
    }

    #[test]
    fn test_injection_uses_first_line_detection() {
        // When identifier doesn't match and token normalization fails,
        // fall back to first-line (shebang/mode line) detection
        let coordinator = LanguageCoordinator::new();

        // Register "python" parser
        coordinator
            .language_registry_for_parallel()
            .register("python".to_string(), tree_sitter_python::LANGUAGE.into());

        // Injection with unknown identifier but Python shebang in content
        let content = "#!/usr/bin/env python\nprint('hello')";
        let result = coordinator.resolve_injection_language("script", content);

        assert!(
            result.is_some(),
            "Should detect python via shebang when identifier is unknown"
        );
        let (resolved, load_result) = result.unwrap();
        assert_eq!(resolved, "python");
        assert!(load_result.success);
    }

    #[test]
    fn test_injection_first_line_with_base() {
        // First-line detection should also try config base resolution
        let coordinator = LanguageCoordinator::new();

        // Register "bash" parser
        coordinator
            .language_registry_for_parallel()
            .register("bash".to_string(), tree_sitter_rust::LANGUAGE.into());

        // Content with bash shebang - syntect detects "bash" for #!/bin/bash
        let content = "#!/bin/bash\necho hello";
        let result = coordinator.resolve_injection_language("unknown", content);

        assert!(result.is_some(), "Should detect bash via shebang");
        let (resolved, load_result) = result.unwrap();
        assert_eq!(resolved, "bash");
        assert!(load_result.success);
    }

    #[test]
    fn unavailable_dynamic_language_message_escapes_controls() {
        let coordinator = LanguageCoordinator::new();
        let result = coordinator.ensure_language_loaded("日本語\n\u{1b}[31m");
        assert!(!result.success);
        let LanguageEvent::Log { level, message } = &result.events[0] else {
            panic!("expected language availability diagnostic");
        };
        assert_eq!(*level, LanguageLogLevel::Warning);
        assert!(message.contains(r"日本語\n\u{1b}[31m"), "{message:?}");
        assert!(!message.chars().any(char::is_control));
    }

    #[test]
    fn query_messages_escape_names_without_changing_store_identity() {
        let coordinator = LanguageCoordinator::new();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("highlights.scm");
        std::fs::write(&path, "(identifier) @variable").unwrap();
        let name = "日本語\n\u{1b}[31m\u{202e}";
        let events = coordinator.load_unified_queries(
            name,
            &[crate::config::settings::QueryItem {
                path: path.to_str().unwrap().to_owned(),
                kind: Some(QueryKind::Highlights),
            }],
            &tree_sitter_rust::LANGUAGE.into(),
        );
        assert!(coordinator.highlight_query(name).is_some());
        let LanguageEvent::Log { message, .. } = &events[0] else {
            panic!("expected successful query log");
        };
        assert!(
            message.contains(r"日本語\n\u{1b}[31m\u{202e}"),
            "{message:?}"
        );
        assert!(!message.chars().any(char::is_control));
    }

    #[test]
    fn rejected_parser_name_reports_refusal_instead_of_absence() {
        let coordinator = LanguageCoordinator::new();
        let failure = coordinator
            .load_parser("../bad\n", None, &[], LanguageLogLevel::Error)
            .expect_err("implicit lookup must reject traversal");
        let LanguageEvent::Log { level, message } = &failure.events[0] else {
            panic!("expected parser diagnostic");
        };
        assert_eq!(*level, LanguageLogLevel::Error);
        assert!(message.contains("not a single path component"), "{message}");
        assert!(message.contains(r"../bad\n"));
        assert!(!message.contains("not found"));
    }

    #[test]
    fn missing_parser_message_escapes_language_controls() {
        let coordinator = LanguageCoordinator::new();
        let language = "日本語\n\u{1b}[31m\u{202e}";
        let failure = coordinator
            .load_parser(language, None, &[], LanguageLogLevel::Warning)
            .expect_err("no parser exists");
        let LanguageEvent::Log { level, message } = &failure.events[0] else {
            panic!("expected parser diagnostic");
        };
        assert_eq!(*level, LanguageLogLevel::Warning);
        assert!(
            message.contains(r"日本語\n\u{1b}[31m\u{202e}"),
            "{message:?}"
        );
        assert!(!message.chars().any(char::is_control));
    }

    #[test]
    fn test_load_settings_does_not_make_parser_available() {
        // Documents that load_settings alone does NOT make parsers available.
        // ensure_language_loaded must be called to actually load the parser.
        // This is important for reload_language_after_install to work correctly.
        use crate::config::WorkspaceSettings;

        let coordinator = LanguageCoordinator::new();

        // Initially, parser is not available
        assert!(
            !coordinator.has_parser_available("rust"),
            "Parser should not be available before load_settings"
        );

        // Load settings (simulating apply_settings behavior)
        let settings = WorkspaceSettings::default();
        let _summary = coordinator.load_settings(&settings);

        // After load_settings, parser is STILL not available
        assert!(
            !coordinator.has_parser_available("rust"),
            "Parser should not be available after load_settings alone - ensure_language_loaded must be called"
        );
    }

    // Smoke tests for coordinator API (moved from integration tests)
    // These verify the API surface exists and basic functionality works

    #[test]
    fn test_coordinator_has_parser_available() {
        let coordinator = LanguageCoordinator::new();

        // No languages loaded initially - should return false
        assert!(!coordinator.has_parser_available("rust"));

        // Full behavior (true when loaded) is tested in other unit tests.
    }

    #[test]
    fn test_heuristic_used_when_language_id_plaintext() {
        let coordinator = LanguageCoordinator::new();

        // When languageId is "plaintext", skip it and fall through to heuristic.
        // Python shebang detected but no parser loaded.
        let content = "#!/usr/bin/env python\nprint('hello')";
        let (result, method, last_candidate) =
            coordinator.detect_language_with_method("/script", content, None, Some("plaintext"));

        assert_eq!(result, None);
        assert_eq!(method, "none");
        assert_eq!(last_candidate, Some("python".to_string()));
    }

    #[test]
    fn test_falls_back_to_heuristic_when_language_id_missing_parser() {
        let coordinator = LanguageCoordinator::new();

        // languageId "rust" has no parser, falls through to heuristic.
        // Python shebang overrides "rust" as last_candidate.
        let content = "#!/usr/bin/env python\nprint('hello')";
        let (result, method, last_candidate) =
            coordinator.detect_language_with_method("/script", content, None, Some("rust"));

        assert_eq!(result, None);
        assert_eq!(method, "none");
        assert_eq!(last_candidate, Some("python".to_string()));
    }

    #[test]
    fn test_extension_fallback_after_heuristic() {
        let coordinator = LanguageCoordinator::new();

        // No languageId. Path extension "rs" → syntect detects "rust" (no parser).
        // Then first-line shebang detects "python" (no parser) → last candidate.
        let content = "#!/usr/bin/env python\nprint('hello')";
        let (result, method, last_candidate) =
            coordinator.detect_language_with_method("/path/to/file.rs", content, None, None);

        assert_eq!(result, None);
        assert_eq!(method, "none");
        assert_eq!(last_candidate, Some("python".to_string()));
    }

    #[test]
    fn test_full_detection_chain() {
        let coordinator = LanguageCoordinator::new();

        // Full chain: "plaintext" skipped, "rs" extension → "rust" (no parser),
        // first-line shebang → "python" (no parser).
        let content = "#!/usr/bin/env python\nprint('hello')";
        let (result, method, last_candidate) = coordinator.detect_language_with_method(
            "/path/to/file.rs",
            content,
            None,
            Some("plaintext"),
        );

        assert_eq!(result, None);
        assert_eq!(method, "none");
        assert_eq!(last_candidate, Some("python".to_string()));
    }

    #[test]
    fn candidate_language_for_document_does_not_require_loaded_parser() {
        let coordinator = LanguageCoordinator::new();

        assert_eq!(
            coordinator.candidate_language_for_document("/path/to/file.rs", ""),
            Some("rust".to_string())
        );
        assert_eq!(
            coordinator.candidate_language_for_document("/script", "#!/usr/bin/env python\n"),
            Some("python".to_string())
        );
        assert_eq!(
            coordinator.candidate_language_for_document("/path/to/file.my_lang", ""),
            Some("my_lang".to_string())
        );
    }

    #[test]
    fn test_detection_chain_returns_none_when_all_fail() {
        let coordinator = LanguageCoordinator::new();

        // No languageId, syntect doesn't recognize "random_file", no shebang.
        let (result, method, last_candidate) = coordinator.detect_language_with_method(
            "/random_file",
            "random content without shebang",
            None,
            None,
        );

        assert_eq!(result, None);
        assert_eq!(method, "none");
        // "random_file" basename is tried as token but syntect doesn't recognize it
        assert_eq!(last_candidate, Some("random_file".to_string()));
    }

    #[test]
    fn test_heuristic_detects_makefile_by_filename() {
        let coordinator = LanguageCoordinator::new();

        // Basename "Makefile" → syntect maps to "make" (no parser loaded).
        let (result, method, last_candidate) =
            coordinator.detect_language_with_method("/path/to/Makefile", "all: build", None, None);

        assert_eq!(result, None);
        assert_eq!(method, "none");
        assert_eq!(last_candidate, Some("make".to_string()));
    }

    // Tests for load_unified_queries

    #[test]
    fn test_load_unified_queries_with_explicit_kind() {
        use crate::config::settings::QueryItem;
        use std::fs;
        use std::io::Write;
        use tempfile::TempDir;

        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());

        // Create a temporary query file with valid highlights content
        let temp_dir = TempDir::new().unwrap();
        let query_path = temp_dir.path().join("my_highlights.scm");
        let mut file = fs::File::create(&query_path).unwrap();
        writeln!(file, "(identifier) @variable").unwrap();

        // Create QueryItem with explicit kind
        let queries = vec![QueryItem {
            path: query_path.to_str().unwrap().to_string(),
            kind: Some(QueryKind::Highlights),
        }];

        // Get the language
        let language = coordinator
            .language_registry
            .get("rust")
            .expect("Language should be registered");

        // Load queries
        let events = coordinator.load_unified_queries("rust", &queries, &language);

        // Should have one info event for successful load
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            LanguageEvent::Log {
                level: LanguageLogLevel::Info,
                ..
            }
        ));

        // Verify the query was actually loaded
        assert!(
            coordinator.highlight_query("rust").is_some(),
            "Highlight query should be loaded"
        );
    }

    #[test]
    fn test_load_unified_queries_with_filename_inference() {
        use crate::config::settings::QueryItem;
        use std::fs;
        use std::io::Write;
        use tempfile::TempDir;

        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());

        // Create a temporary query file with the exact filename "highlights.scm"
        let temp_dir = TempDir::new().unwrap();
        let query_path = temp_dir.path().join("highlights.scm");
        let mut file = fs::File::create(&query_path).unwrap();
        writeln!(file, "(identifier) @variable").unwrap();

        // Create QueryItem WITHOUT explicit kind - should infer from filename
        let queries = vec![QueryItem {
            path: query_path.to_str().unwrap().to_string(),
            kind: None, // No explicit kind - will be inferred
        }];

        // Get the language
        let language = coordinator
            .language_registry
            .get("rust")
            .expect("Language should be registered");

        // Load queries
        let events = coordinator.load_unified_queries("rust", &queries, &language);

        // Should have one info event for successful load
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            LanguageEvent::Log {
                level: LanguageLogLevel::Info,
                ..
            }
        ));

        // Verify the query was actually loaded via inference
        assert!(
            coordinator.highlight_query("rust").is_some(),
            "Highlight query should be loaded via filename inference"
        );
    }

    /// A skipped-pattern warning quotes line numbers of the text that was
    /// compiled. When an overlay was merged that text is not any one file,
    /// so the warning must say so; for a single file it must not, or the
    /// reader hunts for an offset that does not exist.
    #[test]
    fn skipped_pattern_warning_notes_a_combined_query_only_when_files_merged() {
        use tempfile::TempDir;

        fn write_highlights(base: &Path, lang: &str, content: &str) {
            let dir = base.join("queries").join(lang);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("highlights.scm"), content).unwrap();
        }
        fn skipped_warnings(
            coordinator: &LanguageCoordinator,
            bases: &[PathBuf],
            lang: &str,
        ) -> Vec<String> {
            let language: Language = tree_sitter_rust::LANGUAGE.into();
            let mut events = Vec::new();
            coordinator.load_all_queries(&language, bases, lang, "test", &mut events);
            events
                .into_iter()
                .filter_map(|event| match event {
                    LanguageEvent::Log { message, .. }
                        if message.contains("Skipped invalid pattern") =>
                    {
                        Some(message)
                    }
                    _ => None,
                })
                .collect()
        }

        let coordinator = LanguageCoordinator::new();
        let base = TempDir::new().unwrap();
        let overlay = TempDir::new().unwrap();
        // `(no_such_node)` is invalid against the Rust grammar and is skipped.
        write_highlights(
            base.path(),
            "alone",
            "(identifier) @variable\n(no_such_node) @bogus\n",
        );
        write_highlights(base.path(), "extended", "(identifier) @variable\n");
        write_highlights(
            overlay.path(),
            "extended",
            ";; extends\n(no_such_node) @bogus\n",
        );
        let bases = [base.path().to_path_buf(), overlay.path().to_path_buf()];

        let alone = skipped_warnings(&coordinator, &bases, "alone");
        assert_eq!(alone.len(), 1, "{alone:?}");
        assert!(
            !alone[0].contains("(in combined query)"),
            "one file, the line numbers are its own: {}",
            alone[0]
        );

        let extended = skipped_warnings(&coordinator, &bases, "extended");
        assert_eq!(extended.len(), 1, "{extended:?}");
        assert!(
            extended[0].contains("(in combined query)"),
            "an overlay shifted the line numbers: {}",
            extended[0]
        );
    }

    #[test]
    fn test_load_unified_queries_unknown_patterns_skipped() {
        use crate::config::settings::QueryItem;
        use std::fs;
        use std::io::Write;
        use tempfile::TempDir;

        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());

        // Create a temporary query file with a non-standard filename
        let temp_dir = TempDir::new().unwrap();
        let query_path = temp_dir.path().join("custom.scm");
        let mut file = fs::File::create(&query_path).unwrap();
        writeln!(file, "(identifier) @variable").unwrap();

        // Create QueryItem with unknown pattern (no explicit kind, non-standard filename)
        let queries = vec![QueryItem {
            path: query_path.to_str().unwrap().to_string(),
            kind: None, // No explicit kind and filename won't match inference patterns
        }];

        // Get the language
        let language = coordinator
            .language_registry
            .get("rust")
            .expect("Language should be registered");

        // Load queries - should silently skip the unknown pattern
        let events = coordinator.load_unified_queries("rust", &queries, &language);

        // Should have NO events because the unknown pattern was silently skipped
        assert_eq!(
            events.len(),
            0,
            "Unknown patterns should be silently skipped with no events"
        );

        // Verify no queries were loaded
        assert!(
            coordinator.highlight_query("rust").is_none(),
            "No highlight query should be loaded for unknown pattern"
        );
    }

    #[test]
    fn test_load_unified_queries_grouped_by_type() {
        use crate::config::settings::QueryItem;
        use std::fs;
        use std::io::Write;
        use tempfile::TempDir;

        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());

        // Create temporary query files for different types
        let temp_dir = TempDir::new().unwrap();

        // Highlights query
        let highlights_path = temp_dir.path().join("highlights.scm");
        let mut highlights_file = fs::File::create(&highlights_path).unwrap();
        writeln!(highlights_file, "(identifier) @variable").unwrap();

        // Bindings query
        let bindings_path = temp_dir.path().join("bindings.scm");
        let mut bindings_file = fs::File::create(&bindings_path).unwrap();
        writeln!(bindings_file, "(identifier) @reference").unwrap();

        // Injections query
        let injections_path = temp_dir.path().join("injections.scm");
        let mut injections_file = fs::File::create(&injections_path).unwrap();
        writeln!(injections_file, "; empty injection query").unwrap();

        // Create mixed QueryItems - some with explicit kind, some with inference
        let queries = vec![
            QueryItem {
                path: highlights_path.to_str().unwrap().to_string(),
                kind: None, // Will be inferred as Highlights
            },
            QueryItem {
                path: bindings_path.to_str().unwrap().to_string(),
                kind: Some(QueryKind::Bindings), // Explicit kind
            },
            QueryItem {
                path: injections_path.to_str().unwrap().to_string(),
                kind: None, // Will be inferred as Injections
            },
        ];

        // Get the language
        let language = coordinator
            .language_registry
            .get("rust")
            .expect("Language should be registered");

        // Load queries
        let events = coordinator.load_unified_queries("rust", &queries, &language);

        // Should have 3 info events (one for each query type)
        assert_eq!(events.len(), 3, "Should have 3 events for 3 query types");
        for event in &events {
            assert!(
                matches!(
                    event,
                    LanguageEvent::Log {
                        level: LanguageLogLevel::Info,
                        ..
                    }
                ),
                "All events should be Info level"
            );
        }

        // Verify highlight query was loaded (bindings and injections confirmed by events)
        assert!(
            coordinator.highlight_query("rust").is_some(),
            "Highlight query should be loaded"
        );
    }

    #[test]
    fn bindings_query_stays_absent_without_disk_sources() {
        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
        let language = coordinator.language_registry.get("rust").unwrap();

        // No search paths, no unified queries: nothing is bundled into the
        // binary, so the native layer stays silent for this language.
        let config = crate::config::settings::LanguageSettings::default();
        let _events = coordinator.load_queries_for_language("rust", &config, &[], &language);
        assert!(
            coordinator.bindings_query("rust").is_none(),
            "no bindings.scm may appear out of thin air"
        );
    }

    #[test]
    fn search_path_bindings_load() {
        use std::io::Write;

        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry_for_parallel()
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
        let language = coordinator.language_registry.get("rust").unwrap();

        let temp_dir = tempfile::TempDir::new().unwrap();
        let lang_dir = temp_dir.path().join("queries").join("rust");
        std::fs::create_dir_all(&lang_dir).unwrap();
        let mut file = std::fs::File::create(lang_dir.join("bindings.scm")).unwrap();
        writeln!(file, "(identifier) @reference").unwrap();

        let config = crate::config::settings::LanguageSettings::default();
        let _events = coordinator.load_queries_for_language(
            "rust",
            &config,
            &[temp_dir.path().to_path_buf()],
            &language,
        );
        let query = coordinator.bindings_query("rust").expect("loaded");
        assert_eq!(query.pattern_count(), 1);
    }

    // Tests for base resolution

    #[test]
    fn test_base_resolution_detects_canonical_language() {
        // When languageId "rmd" has base = "markdown" and markdown parser exists,
        // detect_language should return "markdown"
        let coordinator = LanguageCoordinator::new();

        // Register "markdown" parser (using rust as a stand-in)
        coordinator
            .language_registry_for_parallel()
            .register("markdown".to_string(), tree_sitter_rust::LANGUAGE.into());

        // Build base map: "rmd" → "markdown", "qmd" → "markdown"
        let mut languages = HashMap::new();
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                ..Default::default()
            },
        );
        languages.insert(
            "qmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                ..Default::default()
            },
        );
        coordinator.build_base_map(&languages);

        // Detection with languageId "rmd" should resolve to "markdown"
        let result = coordinator.detect_language("/path/to/file.Rmd", "", None, Some("rmd"));
        assert_eq!(
            result,
            Some("markdown".to_string()),
            "rmd should resolve to markdown via base"
        );

        // Also test qmd
        let result = coordinator.detect_language("/path/to/file.qmd", "", None, Some("qmd"));
        assert_eq!(
            result,
            Some("markdown".to_string()),
            "qmd should also resolve to markdown via base"
        );
    }

    #[test]
    fn test_load_settings_surfaces_deprecated_aliases_to_client() {
        let coordinator = LanguageCoordinator::new();

        let mut languages = HashMap::new();
        languages.insert(
            "markdown".to_string(),
            crate::config::settings::LanguageSettings {
                aliases: Some(vec!["rmd".to_string(), "qmd".to_string()]),
                ..Default::default()
            },
        );
        let settings = WorkspaceSettings {
            languages,
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        assert!(
            summary.events.iter().any(|event| matches!(
                event,
                LanguageEvent::ShowMessage { level, message }
                    if *level == LanguageLogLevel::Warning
                        && message.contains("deprecated 'aliases' field")
                        && message.contains("Use 'base' on each derived language instead")
            )),
            "load_settings should emit a client-visible migration warning for deprecated aliases"
        );
    }

    #[test]
    fn test_load_settings_self_ref_base_no_warning() {
        let coordinator = LanguageCoordinator::new();

        let mut languages = HashMap::new();
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("rmd".to_string()),
                ..Default::default()
            },
        );
        let settings = WorkspaceSettings {
            languages,
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        // Self-referential base is a normal chain terminator, not a warning
        assert!(
            !summary.events.iter().any(|event| matches!(
                event,
                LanguageEvent::ShowMessage { level, .. }
                    if *level == LanguageLogLevel::Warning
            )),
            "load_settings should not emit warnings for self-referencing base. Events: {:?}",
            summary.events
        );
    }

    #[test]
    fn test_load_settings_skips_wildcard_inheritance_root() {
        let coordinator = LanguageCoordinator::new();

        let settings = WorkspaceSettings {
            languages: HashMap::from([(
                "_".to_string(),
                crate::config::settings::LanguageSettings {
                    base: Some("_".to_string()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        assert!(
            !summary.loaded.contains(&"_".to_string()),
            "wildcard inheritance root should not be recorded as loaded"
        );
        assert!(
            !summary.events.iter().any(|event| matches!(
                event,
                LanguageEvent::Log { level, message }
                    if *level == LanguageLogLevel::Error && message.contains("'_'")
            )),
            "wildcard inheritance root should not emit parser load errors: {:?}",
            summary.events
        );
    }

    #[test]
    fn test_load_settings_skips_named_inheritance_root() {
        let coordinator = LanguageCoordinator::new();

        let settings = WorkspaceSettings {
            languages: HashMap::from([(
                "custom_default".to_string(),
                crate::config::settings::LanguageSettings {
                    base: Some("custom_default".to_string()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        assert!(
            !summary.loaded.contains(&"custom_default".to_string()),
            "named inheritance root should not be recorded as loaded"
        );
        assert!(
            !summary.events.iter().any(|event| matches!(
                event,
                LanguageEvent::Log { level, message }
                    if *level == LanguageLogLevel::Error && message.contains("custom_default")
            )),
            "named inheritance root should not emit parser load errors: {:?}",
            summary.events
        );
    }

    #[test]
    fn test_load_settings_loads_language_through_named_inheritance_root() {
        let coordinator = LanguageCoordinator::new();

        let cwd = std::env::current_dir().expect("cwd");
        let grammar_dir = std::env::var("TREE_SITTER_GRAMMARS")
            .unwrap_or_else(|_| cwd.join("deps/tree-sitter").to_string_lossy().to_string());
        let parser_path = std::path::PathBuf::from(&grammar_dir)
            .join("parser")
            .join(format!("markdown.{}", std::env::consts::DLL_EXTENSION));
        if !parser_path.exists() {
            eprintln!(
                "skipping test_load_settings_loads_language_through_named_inheritance_root: parser '{}' does not exist",
                parser_path.display()
            );
            return;
        }

        let raw_settings = RawWorkspaceSettings {
            search_paths: Some(vec![grammar_dir]),
            languages: HashMap::from([
                (
                    "markdown".to_string(),
                    crate::config::settings::LanguageSettings {
                        base: Some("custom_default".to_string()),
                        ..Default::default()
                    },
                ),
                (
                    "custom_default".to_string(),
                    crate::config::settings::LanguageSettings {
                        base: Some("custom_default".to_string()),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };
        let settings = WorkspaceSettings::try_from_settings(&raw_settings, None, make_env(&[]))
            .expect("settings should resolve");

        let summary = coordinator.load_settings(&settings);

        assert!(
            coordinator.has_parser_available("markdown"),
            "markdown should load via its own language id through the inheritance-only root, summary={summary:?}"
        );
        assert!(
            summary.loaded.contains(&"markdown".to_string()),
            "markdown should be recorded as loaded, summary={summary:?}"
        );
        assert!(
            !summary.loaded.contains(&"custom_default".to_string()),
            "named inheritance root should not be recorded as loaded, summary={summary:?}"
        );
    }

    #[test]
    fn test_base_resolution_prefers_direct_language() {
        // When languageId directly has a parser, use it (don't check base)
        let coordinator = LanguageCoordinator::new();

        // Register both "rmd" and "markdown" as separate parsers
        let registry = coordinator.language_registry_for_parallel();
        registry.register("rmd".to_string(), tree_sitter_rust::LANGUAGE.into());
        registry.register("markdown".to_string(), tree_sitter_rust::LANGUAGE.into());

        // Build base map: "rmd" → "markdown"
        let mut languages = HashMap::new();
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                ..Default::default()
            },
        );
        coordinator.build_base_map(&languages);

        // Detection with languageId "rmd" should use "rmd" directly (not base)
        let result = coordinator.detect_language("/path/to/file.Rmd", "", None, Some("rmd"));
        assert_eq!(
            result,
            Some("rmd".to_string()),
            "Direct languageId should be preferred over base"
        );
    }

    #[test]
    fn test_base_resolution_skips_base_fallback_for_custom_parser_languages() {
        let coordinator = LanguageCoordinator::new();

        coordinator
            .language_registry_for_parallel()
            .register("markdown".to_string(), tree_sitter_rust::LANGUAGE.into());

        let mut languages = HashMap::new();
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                parser: Some("/missing/rmd-parser.dylib".to_string()),
                ..Default::default()
            },
        );
        coordinator.build_base_map(&languages);

        let result = coordinator.detect_language("/path/to/file.Rmd", "", None, Some("rmd"));
        assert_eq!(
            result, None,
            "language with its own parser should not fall back to its base language"
        );
    }

    #[test]
    fn test_injection_resolution_skips_base_fallback_for_custom_parser_languages() {
        let coordinator = LanguageCoordinator::new();

        coordinator
            .language_registry_for_parallel()
            .register("markdown".to_string(), tree_sitter_rust::LANGUAGE.into());

        let mut languages = HashMap::new();
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                parser: Some("/missing/rmd-parser.dylib".to_string()),
                ..Default::default()
            },
        );
        coordinator.build_base_map(&languages);

        let result = coordinator.resolve_injection_language("rmd", "");
        assert!(
            result.is_none(),
            "injection language with its own parser should not fall back to its base language"
        );
    }

    #[test]
    fn test_inherited_parser_preserves_base_fallback_after_try_from_settings() {
        let coordinator = LanguageCoordinator::new();

        coordinator
            .language_registry_for_parallel()
            .register("markdown".to_string(), tree_sitter_rust::LANGUAGE.into());

        let mut languages = HashMap::new();
        languages.insert(
            "markdown".to_string(),
            crate::config::settings::LanguageSettings {
                parser: Some("/opt/parsers/markdown.so".to_string()),
                ..Default::default()
            },
        );
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                ..Default::default()
            },
        );

        let settings = RawWorkspaceSettings {
            languages,
            ..Default::default()
        };
        let settings =
            crate::config::WorkspaceSettings::try_from_settings(&settings, None, make_env(&[]))
                .expect("settings should resolve inherited parser");

        coordinator.build_base_map(&settings.languages);

        let result = coordinator.resolve_injection_language("rmd", "");
        assert!(
            result.is_some(),
            "derived language that only inherits parser should still fall back to base"
        );

        let (resolved, _) = result.unwrap();
        assert_eq!(resolved, "markdown");
    }

    #[test]
    fn test_base_resolution_skipped_when_no_parser_for_base() {
        // When base points to a language without a parser, continue fallback
        let coordinator = LanguageCoordinator::new();

        // Don't register any parser - only the base mapping

        // Build base map: "rmd" → "markdown"
        let mut languages = HashMap::new();
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                ..Default::default()
            },
        );
        coordinator.build_base_map(&languages);

        // Detection should return None (base found but no parser for "markdown")
        let result = coordinator.detect_language("/path/to/file.Rmd", "", None, Some("rmd"));
        assert_eq!(
            result, None,
            "Should return None when base target has no parser"
        );
    }

    #[test]
    fn test_base_map_cleared_on_reload() {
        // Verify that base map is cleared and rebuilt when settings change
        let coordinator = LanguageCoordinator::new();

        // First config: "rmd" → "markdown"
        let mut languages1 = HashMap::new();
        languages1.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                ..Default::default()
            },
        );
        coordinator.build_base_map(&languages1);

        // Verify first mapping
        assert_eq!(
            coordinator.resolve_base("rmd"),
            Some("markdown".to_string())
        );

        // Second config: no base for rmd, "jsx" → "javascript"
        let mut languages2 = HashMap::new();
        languages2.insert(
            "jsx".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("javascript".to_string()),
                ..Default::default()
            },
        );
        coordinator.build_base_map(&languages2);

        // Old base should be gone
        assert_eq!(
            coordinator.resolve_base("rmd"),
            None,
            "Old base should be cleared after rebuild"
        );
        // New base should work
        assert_eq!(
            coordinator.resolve_base("jsx"),
            Some("javascript".to_string())
        );
    }

    // language-detection-fallback-chain: Base resolution as sub-step for extension detection

    #[test]
    fn test_extension_detection_with_base_fallback() {
        // When extension is "jsx" and base maps "jsx" → "javascript",
        // detect_language should return "javascript"
        let coordinator = LanguageCoordinator::new();

        // Register "javascript" parser (using rust as a stand-in)
        coordinator
            .language_registry_for_parallel()
            .register("javascript".to_string(), tree_sitter_rust::LANGUAGE.into());

        // Build base map: "jsx" → "javascript"
        let mut languages = HashMap::new();
        languages.insert(
            "jsx".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("javascript".to_string()),
                ..Default::default()
            },
        );
        coordinator.build_base_map(&languages);

        // No languageId, no shebang, extension = jsx
        let result = coordinator.detect_language("/path/to/component.jsx", "", None, None);

        assert_eq!(
            result,
            Some("javascript".to_string()),
            "jsx extension should resolve to javascript via base"
        );
    }

    // Tests for two-pass loading of base languages

    #[test]
    fn test_load_settings_registers_derived_language_from_base() {
        // When rmd has base = "markdown" and markdown parser is loadable,
        // load_settings should register "rmd" with markdown's parser
        let coordinator = LanguageCoordinator::new();

        // Manually register "markdown" parser (simulating it being loaded)
        let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query =
            std::sync::Arc::new(tree_sitter::Query::new(&lang, "(identifier) @variable").unwrap());
        coordinator
            .language_registry_for_parallel()
            .register("markdown".to_string(), lang);
        coordinator
            .query_store()
            .insert_highlight_query("markdown".to_string(), query.clone());

        let mut languages = HashMap::new();
        languages.insert(
            "markdown".to_string(),
            crate::config::settings::LanguageSettings::default(),
        );
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                ..Default::default()
            },
        );
        let settings = WorkspaceSettings {
            languages,
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        // rmd should now have a parser available
        assert!(
            coordinator.has_parser_available("rmd"),
            "rmd should have parser from base markdown"
        );

        // rmd should also have the highlight query
        assert!(
            coordinator.has_queries("rmd"),
            "rmd should have queries from base markdown"
        );

        // rmd should be recorded as loaded
        assert!(
            summary.loaded.contains(&"rmd".to_string()),
            "rmd should be recorded as loaded"
        );
    }

    #[test]
    fn test_load_settings_derived_language_uses_effective_queries() {
        let coordinator = LanguageCoordinator::new();

        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let base_query = std::sync::Arc::new(
            tree_sitter::Query::new(&language, "(identifier) @variable").unwrap(),
        );
        coordinator
            .language_registry_for_parallel()
            .register("markdown".to_string(), language);
        coordinator
            .query_store()
            .insert_highlight_query("markdown".to_string(), base_query);

        let dir = tempdir().unwrap();
        let custom_query = dir.path().join("rmd-highlights.scm");
        fs::write(&custom_query, "(identifier) @function").unwrap();

        let mut languages = HashMap::new();
        languages.insert(
            "markdown".to_string(),
            crate::config::settings::LanguageSettings::default(),
        );
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                queries: Some(vec![crate::config::settings::QueryItem {
                    path: custom_query.display().to_string(),
                    kind: Some(crate::config::settings::QueryKind::Highlights),
                }]),
                ..Default::default()
            },
        );
        let settings = WorkspaceSettings {
            languages,
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        assert!(
            summary.loaded.contains(&"rmd".to_string()),
            "rmd should be recorded as loaded"
        );

        let rmd_query = coordinator
            .highlight_query("rmd")
            .expect("rmd should have a highlight query");
        assert_eq!(
            rmd_query.capture_names(),
            &["function".to_string()],
            "derived language should use its effective queries instead of copying base queries"
        );
    }

    #[test]
    fn test_load_settings_derived_language_uses_effective_queries_with_dynamic_base() {
        let coordinator = LanguageCoordinator::new();

        let cwd = std::env::current_dir().expect("cwd");
        let grammar_dir = std::env::var("TREE_SITTER_GRAMMARS")
            .unwrap_or_else(|_| cwd.join("deps/tree-sitter").to_string_lossy().to_string());
        let parser_path = std::path::PathBuf::from(&grammar_dir)
            .join("parser")
            .join(format!("markdown.{}", std::env::consts::DLL_EXTENSION));
        if !parser_path.exists() {
            eprintln!(
                "skipping test_load_settings_derived_language_uses_effective_queries_with_dynamic_base: parser '{}' does not exist",
                parser_path.display()
            );
            return;
        }

        let search_dir = tempdir().unwrap();
        let markdown_query_dir = search_dir.path().join("queries").join("markdown");
        fs::create_dir_all(&markdown_query_dir).unwrap();
        fs::write(
            markdown_query_dir.join("highlights.scm"),
            "(paragraph) @markup.heading",
        )
        .unwrap();

        let custom_query = search_dir.path().join("rmd-highlights.scm");
        fs::write(&custom_query, "(paragraph) @function").unwrap();

        let settings = WorkspaceSettings {
            search_paths: vec![
                search_dir.path().to_string_lossy().into_owned(),
                grammar_dir.clone(),
            ],
            languages: HashMap::from([(
                "rmd".to_string(),
                crate::config::settings::LanguageSettings {
                    base: Some("markdown".to_string()),
                    queries: Some(vec![crate::config::settings::QueryItem {
                        path: custom_query.display().to_string(),
                        kind: Some(crate::config::settings::QueryKind::Highlights),
                    }]),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        assert!(
            summary.loaded.contains(&"rmd".to_string()),
            "rmd should be recorded as loaded, summary={summary:?}"
        );

        let rmd_query = coordinator
            .highlight_query("rmd")
            .expect("rmd should have a highlight query");
        assert_eq!(
            rmd_query.capture_names(),
            &["function".to_string()],
            "derived language should use its explicit queries even when base loads from search paths"
        );
    }

    #[test]
    fn test_load_settings_loads_circular_base_chain_from_resolved_config() {
        let coordinator = LanguageCoordinator::new();

        let cwd = std::env::current_dir().expect("cwd");
        let grammar_dir = std::env::var("TREE_SITTER_GRAMMARS")
            .unwrap_or_else(|_| cwd.join("deps/tree-sitter").to_string_lossy().to_string());
        let parser_path = std::path::PathBuf::from(&grammar_dir)
            .join("parser")
            .join(format!("rust.{}", std::env::consts::DLL_EXTENSION));
        if !parser_path.exists() {
            eprintln!(
                "skipping test_load_settings_loads_circular_base_chain_from_resolved_config: parser '{}' does not exist",
                parser_path.display()
            );
            return;
        }

        let query_dir = tempdir().unwrap();
        let highlight_path = query_dir.path().join("rust-highlights.scm");
        fs::write(&highlight_path, "(identifier) @variable").unwrap();

        let unresolved_languages = HashMap::from([
            (
                "rust".to_string(),
                crate::config::settings::LanguageSettings {
                    base: Some("derived-rust".to_string()),
                    parser: Some(parser_path.to_string_lossy().into_owned()),
                    queries: Some(vec![crate::config::settings::QueryItem {
                        path: highlight_path.to_string_lossy().into_owned(),
                        kind: Some(crate::config::settings::QueryKind::Highlights),
                    }]),
                    ..Default::default()
                },
            ),
            (
                "derived-rust".to_string(),
                crate::config::settings::LanguageSettings {
                    base: Some("rust".to_string()),
                    ..Default::default()
                },
            ),
        ]);
        let settings = WorkspaceSettings {
            languages: crate::config::merge::resolve_base_configs(&unresolved_languages),
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        assert!(
            coordinator.has_parser_available("rust"),
            "rust should load from its resolved parser config, summary={summary:?}"
        );
        assert!(
            coordinator.has_parser_available("derived-rust"),
            "derived-rust should load from the resolved circular chain, summary={summary:?}"
        );
        assert!(
            coordinator.has_queries("derived-rust"),
            "derived-rust should inherit effective queries from the resolved circular chain, summary={summary:?}"
        );
        assert!(
            summary.loaded.contains(&"rust".to_string()),
            "rust should be recorded as loaded, summary={summary:?}"
        );
        assert!(
            summary.loaded.contains(&"derived-rust".to_string()),
            "derived-rust should be recorded as loaded, summary={summary:?}"
        );
    }

    #[test]
    fn test_load_settings_detects_mutual_cycle_between_derived_languages() {
        // Two derived languages that reference each other: A base=B, B base=A
        // Neither has a parser, so neither can fall back to standalone loading.
        // Both should fail with cycle/not-found errors (not hang or succeed silently).
        let coordinator = LanguageCoordinator::new();

        let unresolved_languages = HashMap::from([
            (
                "lang_a".to_string(),
                crate::config::settings::LanguageSettings {
                    base: Some("lang_b".to_string()),
                    ..Default::default()
                },
            ),
            (
                "lang_b".to_string(),
                crate::config::settings::LanguageSettings {
                    base: Some("lang_a".to_string()),
                    ..Default::default()
                },
            ),
        ]);
        let settings = WorkspaceSettings {
            languages: crate::config::merge::resolve_base_configs(&unresolved_languages),
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        assert!(
            !coordinator.has_parser_available("lang_a"),
            "lang_a should not load (mutual cycle), summary={summary:?}"
        );
        assert!(
            !coordinator.has_parser_available("lang_b"),
            "lang_b should not load (mutual cycle), summary={summary:?}"
        );
        assert!(
            !summary.loaded.contains(&"lang_a".to_string()),
            "lang_a should not be in loaded list, summary={summary:?}"
        );
        assert!(
            !summary.loaded.contains(&"lang_b".to_string()),
            "lang_b should not be in loaded list, summary={summary:?}"
        );
    }

    #[test]
    fn test_load_settings_clears_removed_derived_language_registrations() {
        let coordinator = LanguageCoordinator::new();

        let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query =
            std::sync::Arc::new(tree_sitter::Query::new(&lang, "(identifier) @variable").unwrap());
        coordinator
            .language_registry_for_parallel()
            .register("markdown".to_string(), lang);
        coordinator
            .query_store()
            .insert_highlight_query("markdown".to_string(), query);

        let mut initial_languages = HashMap::new();
        initial_languages.insert(
            "markdown".to_string(),
            crate::config::settings::LanguageSettings::default(),
        );
        initial_languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                ..Default::default()
            },
        );
        coordinator.load_settings(&WorkspaceSettings {
            languages: initial_languages,
            ..Default::default()
        });
        assert!(coordinator.has_parser_available("rmd"), "precondition");
        assert!(coordinator.has_queries("rmd"), "precondition");

        let mut reloaded_languages = HashMap::new();
        reloaded_languages.insert(
            "markdown".to_string(),
            crate::config::settings::LanguageSettings::default(),
        );
        coordinator.load_settings(&WorkspaceSettings {
            languages: reloaded_languages,
            ..Default::default()
        });
        assert!(
            coordinator.has_parser_available("markdown"),
            "an untagged pre-registered base must survive repeated reloads"
        );

        assert!(
            !coordinator.has_parser_available("rmd"),
            "removed derived language should be unregistered on reload"
        );
        assert!(
            !coordinator.has_queries("rmd"),
            "removed derived language queries should be cleared on reload"
        );
        assert_eq!(
            coordinator.detect_language("/path/to/file.Rmd", "", None, Some("rmd")),
            None,
            "removed derived language should no longer resolve"
        );
    }

    #[test]
    fn test_load_settings_clears_removed_standalone_loaded_derived_language() {
        let coordinator = LanguageCoordinator::new();

        let cwd = std::env::current_dir().expect("cwd");
        let grammar_dir = std::env::var("TREE_SITTER_GRAMMARS")
            .unwrap_or_else(|_| cwd.join("deps/tree-sitter").to_string_lossy().to_string());
        let parser_path = std::path::PathBuf::from(&grammar_dir)
            .join("parser")
            .join(format!("markdown.{}", std::env::consts::DLL_EXTENSION));
        if !parser_path.exists() {
            eprintln!(
                "skipping test_load_settings_clears_removed_standalone_loaded_derived_language: parser '{}' does not exist",
                parser_path.display()
            );
            return;
        }

        let query_dir = tempdir().unwrap();
        let highlight_path = query_dir.path().join("markdown-highlights.scm");
        fs::write(&highlight_path, "(paragraph) @function").unwrap();

        let mut initial_languages = HashMap::new();
        initial_languages.insert(
            "markdown".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("missing-markdown".to_string()),
                parser: Some(parser_path.to_string_lossy().into_owned()),
                queries: Some(vec![crate::config::settings::QueryItem {
                    path: highlight_path.to_string_lossy().into_owned(),
                    kind: Some(crate::config::settings::QueryKind::Highlights),
                }]),
                ..Default::default()
            },
        );
        let summary = coordinator.load_settings(&WorkspaceSettings {
            languages: initial_languages,
            ..Default::default()
        });
        assert!(
            coordinator.has_parser_available("markdown"),
            "precondition: expected custom parser to load, summary={summary:?}"
        );
        assert!(
            coordinator.has_queries("markdown"),
            "precondition: expected custom queries to load, summary={summary:?}"
        );

        coordinator.load_settings(&WorkspaceSettings {
            languages: HashMap::new(),
            ..Default::default()
        });

        assert!(
            !coordinator.has_parser_available("markdown"),
            "removed standalone-loaded derived language should be unregistered on reload"
        );
        assert!(
            !coordinator.has_queries("markdown"),
            "removed standalone-loaded derived language should have queries cleared on reload"
        );
    }

    #[test]
    fn settings_reload_invalidates_dynamic_registry_hits() {
        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry
            .register("dynamic".to_string(), tree_sitter_rust::LANGUAGE.into());
        coordinator
            .reload_scoped_registrations
            .insert("dynamic".to_string(), 0);
        assert!(
            coordinator.ensure_language_loaded("dynamic").success,
            "the dynamic parser is current before reload"
        );

        coordinator.load_settings(&WorkspaceSettings::default());

        assert!(
            coordinator.language_registry.contains("dynamic"),
            "the regression requires a stale registry entry to remain present"
        );
        assert!(
            !coordinator.has_parser_available("dynamic"),
            "detection must not accept a stale registration"
        );
        assert!(
            !coordinator.ensure_language_loaded("dynamic").success,
            "a prior-generation dynamic entry must not bypass current search-path resolution"
        );
    }

    /// A parser library that exists but fails to load registers nothing,
    /// like a missing one; only its error shows the difference, so a trial
    /// meeting one must reload.
    #[test]
    fn reload_trial_reports_a_change_while_a_parser_library_is_broken() {
        let dir = tempdir().unwrap();
        let settings = WorkspaceSettings {
            languages: HashMap::from([(
                "broken".to_string(),
                LanguageSettings {
                    parser: Some(dir.path().join("broken.so").to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let coordinator = LanguageCoordinator::new();
        coordinator.load_settings(&settings);
        assert!(!coordinator.reload_would_change_languages(&settings));

        fs::write(dir.path().join("broken.so"), b"not a library").unwrap();
        assert!(
            coordinator.reload_would_change_languages(&settings),
            "an unloadable parser library must keep surfacing its error"
        );

        #[cfg(unix)]
        {
            fs::remove_file(dir.path().join("broken.so")).unwrap();
            coordinator.load_settings(&settings);
            assert!(!coordinator.reload_would_change_languages(&settings));
            std::os::unix::fs::symlink("broken.so", dir.path().join("broken.so")).unwrap();
            assert!(
                coordinator.reload_would_change_languages(&settings),
                "a parser path whose existence cannot be checked is broken, not missing"
            );
        }
    }

    /// A query file that fails to compile loads no query, before and after
    /// it breaks, so only its warnings show the problem; a trial meeting one
    /// must reload so they reach the user.
    #[test]
    fn reload_trial_reports_a_change_while_a_query_file_is_broken() {
        let dir = tempdir().unwrap();
        let query_path = dir.path().join("highlights.scm");
        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
        let settings = WorkspaceSettings {
            languages: HashMap::from([(
                "rust".to_string(),
                LanguageSettings {
                    queries: Some(vec![crate::config::settings::QueryItem {
                        path: query_path.to_string_lossy().into_owned(),
                        kind: Some(QueryKind::Highlights),
                    }]),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        fs::write(&query_path, "(identifier) @variable\n").unwrap();
        coordinator.load_settings(&settings);
        assert!(!coordinator.reload_would_change_languages(&settings));

        fs::write(&query_path, "(no_such_node) @broken\n").unwrap();
        coordinator.load_settings(&settings);
        assert!(coordinator.highlight_query("rust").is_none());
        assert!(
            coordinator.reload_would_change_languages(&settings),
            "a broken query file must keep surfacing its warning"
        );
    }

    /// An on-demand load between reading its files and publishing them can
    /// land a query read before an edit; with no reload rejecting it, the
    /// trial cannot call the languages unchanged while one is running.
    #[test]
    fn reload_trial_reports_a_change_while_an_on_demand_load_is_in_flight() {
        let coordinator = LanguageCoordinator::new();
        let settings = WorkspaceSettings::default();
        assert!(!coordinator.reload_would_change_languages(&settings));

        let in_flight = DynamicLoadInFlight::begin(&coordinator.dynamic_loads_in_flight);
        assert!(coordinator.reload_would_change_languages(&settings));
        drop(in_flight);
        assert!(!coordinator.reload_would_change_languages(&settings));
    }

    /// Configuration pushes that skip the reload never run a settings load,
    /// so the bound on remembered failures holds as they are recorded.
    #[test]
    fn remembered_failed_loads_stay_bounded_without_a_settings_load() {
        let coordinator = LanguageCoordinator::new();
        for index in 0..(MAX_REMEMBERED_FAILED_LOADS * 2) {
            coordinator.record_failed_load(&format!("missing_{index}"), 0);
        }
        assert!(coordinator.failed_loads.len() <= MAX_REMEMBERED_FAILED_LOADS);
    }

    /// An intervening reload must not make the trial forget a language a
    /// document failed to load: when its parser appears later, an identical
    /// push has to pick it up.
    #[test]
    fn reload_trial_retries_a_language_that_failed_before_an_intervening_reload() {
        let grammars = std::env::var("TREE_SITTER_GRAMMARS").unwrap_or_else(|_| {
            std::env::current_dir()
                .unwrap()
                .join("deps/tree-sitter")
                .to_string_lossy()
                .into_owned()
        });
        let parser = Path::new(&grammars)
            .join("parser")
            .join(format!("lua.{}", std::env::consts::DLL_EXTENSION));
        if !parser.exists() {
            eprintln!("skipping: lua parser not built");
            return;
        }
        let dir = tempdir().unwrap();
        let settings = WorkspaceSettings {
            search_paths: vec![dir.path().to_string_lossy().into_owned()],
            ..Default::default()
        };
        let coordinator = LanguageCoordinator::new();
        coordinator.load_settings(&settings);
        assert!(!coordinator.ensure_language_loaded("lua").success);
        coordinator.load_settings(&settings);

        fs::create_dir_all(dir.path().join("parser")).unwrap();
        fs::copy(
            &parser,
            dir.path()
                .join("parser")
                .join(format!("lua.{}", std::env::consts::DLL_EXTENSION)),
        )
        .unwrap();
        assert!(
            coordinator.reload_would_change_languages(&settings),
            "the parser a document was waiting for appeared"
        );

        // The reload that change calls for loads only configured languages;
        // the appeared one must not keep reporting the same change.
        coordinator.load_settings(&settings);
        assert!(!coordinator.reload_would_change_languages(&settings));
        assert!(coordinator.ensure_language_loaded("lua").success);
    }

    /// A reload leaves a language open documents still use tagged with an
    /// older generation until something loads it again.
    /// The trial must re-read it like a current one: here it no longer loads
    /// at all, which documents would see on the next reload.
    #[test]
    fn reload_trial_rereads_languages_tagged_by_an_older_generation() {
        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry
            .register("dynamic".to_string(), tree_sitter_rust::LANGUAGE.into());
        coordinator
            .reload_scoped_registrations
            .insert("dynamic".to_string(), 0);
        coordinator.load_settings(&WorkspaceSettings::default());
        assert!(!coordinator.has_parser_available("dynamic"));

        assert!(
            coordinator.reload_would_change_languages(&WorkspaceSettings::default()),
            "the stale registration no longer resolves, so a reload changes it"
        );

        // The reload that change calls for retires the vanished registration;
        // otherwise every later push would report the same change again.
        coordinator.load_settings(&WorkspaceSettings::default());
        assert!(!coordinator.language_registry.contains("dynamic"));
        assert!(!coordinator.reload_would_change_languages(&WorkspaceSettings::default()));
    }

    /// A trial that finds an edited query compiles the new text; the
    /// coordinator holds it so the live reload reuses the query instead of
    /// compiling the same text a second time.
    #[test]
    fn live_reload_reuses_the_queries_a_held_trial_compiled() {
        let dir = tempdir().unwrap();
        let query_path = dir.path().join("highlights.scm");
        fs::write(&query_path, "(identifier) @variable\n").unwrap();
        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
        let settings = WorkspaceSettings {
            languages: HashMap::from([(
                "rust".to_string(),
                LanguageSettings {
                    queries: Some(vec![crate::config::settings::QueryItem {
                        path: query_path.to_string_lossy().into_owned(),
                        kind: None,
                    }]),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        coordinator.load_settings(&settings);
        assert!(!coordinator.reload_would_change_languages(&settings));

        fs::write(
            &query_path,
            "(identifier) @variable\n(string_literal) @string\n",
        )
        .unwrap();
        assert!(coordinator.reload_would_change_languages(&settings));
        let trial_compiled: Vec<_> = coordinator.trial_queries.lock().unwrap().clone();
        coordinator.load_settings(&settings);

        let live = coordinator.highlight_query("rust").unwrap();
        assert!(
            trial_compiled.iter().any(|query| Arc::ptr_eq(query, &live)),
            "the live reload must reuse the query the trial compiled"
        );
    }

    /// A discovered language whose query changed after its documents closed
    /// is not reloaded by the live load either; unless the reload retires
    /// the stale registration, every later push compares the old query with
    /// the new file and reloads again.
    #[test]
    fn reload_retires_a_discovered_language_whose_query_changed() {
        let grammars = std::env::var("TREE_SITTER_GRAMMARS").unwrap_or_else(|_| {
            std::env::current_dir()
                .unwrap()
                .join("deps/tree-sitter")
                .to_string_lossy()
                .into_owned()
        });
        let parser = Path::new(&grammars)
            .join("parser")
            .join(format!("lua.{}", std::env::consts::DLL_EXTENSION));
        if !parser.exists() {
            eprintln!("skipping: lua parser not built");
            return;
        }
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("parser")).unwrap();
        fs::copy(
            &parser,
            dir.path()
                .join("parser")
                .join(format!("lua.{}", std::env::consts::DLL_EXTENSION)),
        )
        .unwrap();
        let highlights = dir
            .path()
            .join("queries")
            .join("lua")
            .join("highlights.scm");
        fs::create_dir_all(highlights.parent().unwrap()).unwrap();
        fs::write(&highlights, "(identifier) @variable\n").unwrap();
        let settings = WorkspaceSettings {
            search_paths: vec![dir.path().to_string_lossy().into_owned()],
            ..Default::default()
        };
        let coordinator = LanguageCoordinator::new();
        coordinator.load_settings(&settings);
        assert!(coordinator.ensure_language_loaded("lua").success);
        coordinator.load_settings(&settings);

        fs::write(&highlights, "(identifier) @variable\n(string) @string\n").unwrap();
        assert!(coordinator.reload_would_change_languages(&settings));
        coordinator.load_settings(&settings);
        assert!(
            !coordinator.reload_would_change_languages(&settings),
            "the reload that change called for must settle it"
        );
    }

    /// A discovered language is not reloaded by the live settings load but
    /// by the next on-demand load, which must still reuse what the trial
    /// compiled rather than compile the edited text again.
    #[test]
    fn on_demand_reload_reuses_the_queries_the_trial_compiled() {
        let grammars = std::env::var("TREE_SITTER_GRAMMARS").unwrap_or_else(|_| {
            std::env::current_dir()
                .unwrap()
                .join("deps/tree-sitter")
                .to_string_lossy()
                .into_owned()
        });
        let parser = Path::new(&grammars)
            .join("parser")
            .join(format!("lua.{}", std::env::consts::DLL_EXTENSION));
        if !parser.exists() {
            eprintln!("skipping: lua parser not built");
            return;
        }
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("parser")).unwrap();
        fs::copy(
            &parser,
            dir.path()
                .join("parser")
                .join(format!("lua.{}", std::env::consts::DLL_EXTENSION)),
        )
        .unwrap();
        let highlights = dir
            .path()
            .join("queries")
            .join("lua")
            .join("highlights.scm");
        fs::create_dir_all(highlights.parent().unwrap()).unwrap();
        fs::write(&highlights, "(identifier) @variable\n").unwrap();
        let settings = WorkspaceSettings {
            search_paths: vec![dir.path().to_string_lossy().into_owned()],
            ..Default::default()
        };
        let coordinator = LanguageCoordinator::new();
        coordinator.load_settings(&settings);
        assert!(coordinator.ensure_language_loaded("lua").success);

        fs::write(&highlights, "(identifier) @variable\n(string) @string\n").unwrap();
        assert!(coordinator.reload_would_change_languages(&settings));
        let trial_compiled: Vec<_> = coordinator
            .trial_queries
            .lock()
            .unwrap()
            .iter()
            .map(Arc::downgrade)
            .collect();
        coordinator.load_settings(&settings);
        assert!(coordinator.ensure_language_loaded("lua").success);

        let live = coordinator.highlight_query("lua").unwrap();
        assert!(
            trial_compiled
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .any(|query| Arc::ptr_eq(&query, &live)),
            "the on-demand reload must reuse the query the trial compiled"
        );
    }

    /// Reusing a published query must report the patterns its compile
    /// skipped exactly like the compile did, or a reload would silently drop
    /// the warning for a still-broken query file.
    #[test]
    fn reused_query_reports_its_skipped_patterns_again() {
        let dir = tempdir().unwrap();
        let query_path = dir.path().join("highlights.scm");
        fs::write(
            &query_path,
            "(identifier) @variable\n(no_such_node) @broken\n",
        )
        .unwrap();
        let coordinator = LanguageCoordinator::new();
        coordinator
            .language_registry
            .register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
        let settings = WorkspaceSettings {
            languages: HashMap::from([(
                "rust".to_string(),
                LanguageSettings {
                    queries: Some(vec![crate::config::settings::QueryItem {
                        path: query_path.to_string_lossy().into_owned(),
                        kind: None,
                    }]),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let skipped_warnings = |summary: &LanguageLoadSummary| {
            summary
                .events
                .iter()
                .filter(|event| {
                    matches!(event, LanguageEvent::Log { message, .. }
                        if message.contains("Skipped invalid pattern"))
                })
                .count()
        };

        let first = coordinator.load_settings(&settings);
        let published = coordinator.highlight_query("rust").unwrap();
        let second = coordinator.load_settings(&settings);

        assert!(
            Arc::ptr_eq(&published, &coordinator.highlight_query("rust").unwrap()),
            "the second load must reuse the published query"
        );
        assert_eq!(skipped_warnings(&first), 1);
        assert_eq!(skipped_warnings(&second), 1);
    }

    #[test]
    fn stale_dynamic_load_cannot_retag_configured_registration() {
        let coordinator = LanguageCoordinator::new();
        coordinator.load_settings(&WorkspaceSettings::default());
        coordinator.register_configured_language("dynamic", tree_sitter_rust::LANGUAGE.into());

        assert!(
            !coordinator.publish_dynamic_language(
                "dynamic",
                tree_sitter_rust::LANGUAGE.into(),
                0,
                || {},
            ),
            "a load resolved before the reload must lose publication"
        );
        assert!(coordinator.language_registry.contains("dynamic"));
        assert!(
            coordinator
                .reload_scoped_registrations
                .get("dynamic")
                .is_some_and(|generation| *generation == 1),
            "the current configured parser must keep its newer generation"
        );
    }

    #[test]
    fn failed_config_reload_does_not_revalidate_old_parser() {
        let coordinator = LanguageCoordinator::new();
        coordinator.register_configured_language("configured", tree_sitter_rust::LANGUAGE.into());
        assert!(coordinator.ensure_language_loaded("configured").success);

        coordinator.load_settings(&WorkspaceSettings::default());

        assert!(
            !coordinator.ensure_language_loaded("configured").success,
            "an old configured registration must not survive a generation where it was not loaded"
        );
    }

    #[test]
    fn configured_parser_failure_blocks_dynamic_fallback() {
        let coordinator = LanguageCoordinator::new();
        let rust_language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        coordinator.query_store.insert_highlight_query(
            "markdown".to_string(),
            std::sync::Arc::new(
                tree_sitter::Query::new(&rust_language, "(identifier) @variable").unwrap(),
            ),
        );
        let cwd = std::env::current_dir().expect("cwd");
        let grammar_dir = std::env::var("TREE_SITTER_GRAMMARS")
            .unwrap_or_else(|_| cwd.join("deps/tree-sitter").to_string_lossy().to_string());
        let dynamic_parser = std::path::PathBuf::from(&grammar_dir)
            .join("parser")
            .join(format!("markdown.{}", std::env::consts::DLL_EXTENSION));
        if !dynamic_parser.exists() {
            eprintln!(
                "skipping configured_parser_failure_blocks_dynamic_fallback: '{}' does not exist",
                dynamic_parser.display()
            );
            return;
        }
        let mut languages = HashMap::new();
        languages.insert(
            "markdown".to_string(),
            crate::config::settings::LanguageSettings {
                parser: Some("/definitely/missing/parser.so".to_string()),
                ..Default::default()
            },
        );

        coordinator.load_settings(&WorkspaceSettings {
            languages,
            search_paths: vec![grammar_dir],
            ..Default::default()
        });
        let generation = coordinator
            .load_generation
            .load(std::sync::atomic::Ordering::Acquire);
        assert!(
            !coordinator.publish_dynamic_language(
                "markdown",
                tree_sitter_rust::LANGUAGE.into(),
                generation,
                || {},
            ),
            "configured failure must reject same-generation dynamic publication"
        );
        assert!(!coordinator.language_registry.contains("markdown"));
        assert!(
            coordinator.highlight_query("markdown").is_none(),
            "queries from the previous configured grammar must be removed"
        );

        assert!(
            !coordinator.ensure_language_loaded("markdown").success,
            "an explicit configured parser failure must not fall back to dynamic discovery"
        );
    }

    #[test]
    fn configured_failure_removes_racing_dynamic_publication() {
        let coordinator = LanguageCoordinator::new();
        coordinator.load_settings(&WorkspaceSettings::default());
        let generation = coordinator
            .load_generation
            .load(std::sync::atomic::Ordering::Acquire);
        assert!(coordinator.publish_dynamic_language(
            "racing",
            tree_sitter_rust::LANGUAGE.into(),
            generation,
            || {},
        ));

        coordinator.record_configured_load_failure("racing", generation);

        assert!(!coordinator.language_registry.contains("racing"));
        assert!(
            coordinator
                .reload_scoped_registrations
                .get("racing")
                .is_none()
        );
        assert!(coordinator.configured_load_failed("racing"));
    }

    /// A reader that finds the parser registered must also find its queries:
    /// `has_parser_available` does not take the registration lock, so a parse
    /// admitted between the two publishes would run its injection query pass
    /// against an empty store and record the document as injection-free.
    #[test]
    fn dynamic_publication_registers_the_parser_after_its_queries() {
        let coordinator = LanguageCoordinator::new();
        coordinator.load_settings(&WorkspaceSettings::default());
        let generation = coordinator
            .load_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let parser_seen_while_publishing_queries = std::cell::Cell::new(None);
        assert!(coordinator.publish_dynamic_language(
            "ordered",
            tree_sitter_rust::LANGUAGE.into(),
            generation,
            || {
                parser_seen_while_publishing_queries
                    .set(Some(coordinator.has_parser_available("ordered")));
            },
        ));
        assert_eq!(
            parser_seen_while_publishing_queries.get(),
            Some(false),
            "the queries must be published before the parser becomes visible"
        );
        assert!(coordinator.has_parser_available("ordered"));
    }

    /// Duplicate loads of one language are admitted concurrently; once the
    /// first has published, a second must not clear the queries again while
    /// the parser it published stays visible.
    #[test]
    fn duplicate_dynamic_publication_keeps_the_published_queries() {
        let coordinator = LanguageCoordinator::new();
        coordinator.load_settings(&WorkspaceSettings::default());
        let generation = coordinator
            .load_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        let query = tree_sitter::Query::new(&language, "(identifier) @injection.content")
            .expect("valid query");
        assert!(coordinator.publish_dynamic_language(
            "twice",
            language.clone(),
            generation,
            || {
                coordinator
                    .query_store
                    .insert_injection_query("twice".to_string(), std::sync::Arc::new(query));
            },
        ));
        let second_published_queries = std::cell::Cell::new(false);
        assert!(
            coordinator.publish_dynamic_language("twice", language, generation, || {
                second_published_queries.set(true);
            }),
            "a duplicate load of a published language is a success"
        );
        assert!(
            !second_published_queries.get(),
            "the duplicate must not republish (and so not clear) the queries"
        );
        assert!(
            coordinator.query_store.injection_query("twice").is_some(),
            "the first publication's queries must survive the duplicate"
        );
    }

    #[test]
    fn reload_without_override_preserves_builtin_queries() {
        let coordinator = LanguageCoordinator::new();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        coordinator
            .language_registry
            .register("builtin".to_string(), language.clone());
        coordinator.query_store.insert_highlight_query(
            "builtin".to_string(),
            std::sync::Arc::new(
                tree_sitter::Query::new(&language, "(identifier) @variable").unwrap(),
            ),
        );
        let mut languages = HashMap::new();
        languages.insert("builtin".to_string(), LanguageSettings::default());

        coordinator.load_settings(&WorkspaceSettings {
            languages,
            ..Default::default()
        });

        assert!(coordinator.highlight_query("builtin").is_some());
        assert!(coordinator.has_parser_available("builtin"));
    }

    #[test]
    fn partial_builtin_query_override_preserves_and_restores_other_kinds() {
        let coordinator = LanguageCoordinator::new();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        coordinator
            .language_registry
            .register("builtin".to_string(), language.clone());
        let builtin_highlight =
            Arc::new(tree_sitter::Query::new(&language, "(identifier) @variable").unwrap());
        let builtin_injection = Arc::new(
            tree_sitter::Query::new(&language, "(string_literal) @injection.content").unwrap(),
        );
        coordinator
            .query_store
            .insert_highlight_query("builtin".to_string(), Arc::clone(&builtin_highlight));
        coordinator
            .query_store
            .insert_injection_query("builtin".to_string(), Arc::clone(&builtin_injection));

        let dir = tempdir().unwrap();
        let configured_highlight_path = dir.path().join("highlights.scm");
        fs::write(&configured_highlight_path, "(identifier) @function").unwrap();
        let configured = LanguageSettings {
            queries: Some(vec![crate::config::settings::QueryItem {
                path: configured_highlight_path.to_string_lossy().into_owned(),
                kind: Some(QueryKind::Highlights),
            }]),
            ..Default::default()
        };
        coordinator.load_settings(&WorkspaceSettings {
            languages: HashMap::from([("builtin".to_string(), configured)]),
            ..Default::default()
        });

        assert!(Arc::ptr_eq(
            &coordinator.injection_query("builtin").unwrap(),
            &builtin_injection
        ));
        assert!(!Arc::ptr_eq(
            &coordinator.highlight_query("builtin").unwrap(),
            &builtin_highlight
        ));

        coordinator.load_settings(&WorkspaceSettings {
            languages: HashMap::from([("builtin".to_string(), LanguageSettings::default())]),
            ..Default::default()
        });
        assert!(Arc::ptr_eq(
            &coordinator.highlight_query("builtin").unwrap(),
            &builtin_highlight
        ));
        assert!(Arc::ptr_eq(
            &coordinator.injection_query("builtin").unwrap(),
            &builtin_injection
        ));

        coordinator.load_settings(&WorkspaceSettings {
            languages: HashMap::from([(
                "builtin".to_string(),
                LanguageSettings {
                    queries: Some(Vec::new()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        });
        assert!(coordinator.highlight_query("builtin").is_none());
        assert!(coordinator.injection_query("builtin").is_none());
    }

    #[test]
    fn test_load_settings_multi_level_derived_chain() {
        // Verifies that a 3-level chain (rmd → markdown_custom → markdown)
        // loads correctly via on-demand recursive resolution, regardless of
        // HashMap iteration order.
        let coordinator = LanguageCoordinator::new();

        // Pre-register a parser under "markdown" so derived languages can find it
        // (any grammar works here — we only test load mechanics, not parsing)
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        coordinator
            .language_registry_for_parallel()
            .register("markdown".to_string(), language);

        let mut languages = HashMap::new();
        languages.insert(
            "markdown".to_string(),
            crate::config::settings::LanguageSettings::default(),
        );
        languages.insert(
            "markdown_custom".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown".to_string()),
                ..Default::default()
            },
        );
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("markdown_custom".to_string()),
                ..Default::default()
            },
        );
        let settings = WorkspaceSettings {
            languages,
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        assert!(
            summary.loaded.contains(&"markdown_custom".to_string()),
            "intermediate derived 'markdown_custom' should load"
        );
        assert!(
            summary.loaded.contains(&"rmd".to_string()),
            "leaf derived 'rmd' should load"
        );
    }

    #[test]
    fn derived_registration_replaces_standalone_queries() {
        let coordinator = LanguageCoordinator::new();
        let language: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
        coordinator.query_store.insert_highlight_query(
            "derived".to_string(),
            std::sync::Arc::new(
                tree_sitter::Query::new(&language, "(identifier) @variable").unwrap(),
            ),
        );

        let result = coordinator.register_derived_from_base(
            "derived",
            "base",
            &crate::config::settings::LanguageSettings {
                base: Some("base".to_string()),
                ..Default::default()
            },
            None,
            &[],
            &language,
        );

        assert!(result.success);
        assert!(
            coordinator.highlight_query("derived").is_none(),
            "query kinds absent from the new base must not survive standalone-to-derived reload"
        );
    }

    #[test]
    fn test_load_settings_derived_with_missing_base_fails() {
        // When rmd has base = "nonexistent" and no parser for it exists,
        // it should fail gracefully
        let coordinator = LanguageCoordinator::new();

        let mut languages = HashMap::new();
        languages.insert(
            "rmd".to_string(),
            crate::config::settings::LanguageSettings {
                base: Some("nonexistent".to_string()),
                ..Default::default()
            },
        );
        let settings = WorkspaceSettings {
            languages,
            ..Default::default()
        };

        let summary = coordinator.load_settings(&settings);

        assert!(
            !coordinator.has_parser_available("rmd"),
            "rmd should not have parser when base is missing"
        );
        assert!(
            !summary.loaded.contains(&"rmd".to_string()),
            "rmd should not be recorded as loaded"
        );
    }

    // Tests for truncate_preview

    #[test]
    fn test_truncate_preview_short_string() {
        let result = truncate_preview("(identifier) @variable", 60);
        assert_eq!(result, "(identifier) @variable");
    }

    #[test]
    fn test_truncate_preview_long_string() {
        let long_pattern = "a".repeat(100);
        let result = truncate_preview(&long_pattern, 20);
        assert!(result.ends_with("..."));
        assert_eq!(result.chars().count(), 20); // 17 'a's + "..."
    }

    #[test]
    fn test_truncate_preview_collapses_whitespace() {
        let result = truncate_preview("(identifier)\n    @variable", 60);
        assert_eq!(result, "(identifier) @variable");
    }

    #[test]
    fn test_truncate_preview_multibyte_characters() {
        // Pattern with multi-byte UTF-8 characters (Japanese)
        // "こんにちは世界" = 7 characters
        let pattern = "こんにちは世界";
        // Truncate to 5 characters - should include 2 chars + "..."
        let result = truncate_preview(pattern, 5);
        assert!(result.ends_with("..."));
        assert_eq!(result.chars().count(), 5); // 2 Japanese chars + "..."
        assert_eq!(result, "こん...");
    }

    #[test]
    fn test_truncate_preview_mixed_ascii_multibyte() {
        // Mix of ASCII and multi-byte characters
        // "abc日本語def" = 10 characters
        let pattern = "abc日本語def";
        let result = truncate_preview(pattern, 8);
        assert!(result.ends_with("..."));
        assert_eq!(result.chars().count(), 8); // 5 chars + "..."
        assert_eq!(result, "abc日本...");
    }

    #[test]
    fn ensure_language_loaded_fails_with_empty_search_paths() {
        let coordinator = LanguageCoordinator::new();
        // No settings loaded → search_paths is empty Vec
        let result = coordinator.ensure_language_loaded("lua");
        assert!(!result.success, "Should fail when search paths are empty");
        match &result.events[0] {
            LanguageEvent::Log { level, message } => {
                assert!(matches!(level, LanguageLogLevel::Warning));
                assert!(
                    message.contains("No search paths configured"),
                    "Expected 'No search paths configured' warning, got: {message}"
                );
            }
            other => panic!("Expected Log event, got: {other:?}"),
        }
    }

    #[test]
    fn load_single_language_with_empty_search_paths_skips_queries() {
        use crate::config::settings::LanguageSettings;

        let coordinator = LanguageCoordinator::new();

        let cwd = std::env::current_dir().expect("cwd");
        let grammar_dir = std::env::var("TREE_SITTER_GRAMMARS")
            .unwrap_or_else(|_| cwd.join("deps/tree-sitter").to_string_lossy().to_string());
        let parser_path = std::path::PathBuf::from(&grammar_dir)
            .join("parser")
            .join(format!("lua.{}", std::env::consts::DLL_EXTENSION));
        if !parser_path.exists() {
            eprintln!(
                "skipping load_single_language_with_empty_search_paths_skips_queries: parser '{}' does not exist",
                parser_path.display()
            );
            return;
        }

        let config = LanguageSettings {
            parser: Some(parser_path.to_string_lossy().into_owned()),
            queries: None,
            ..Default::default()
        };
        const NO_SEARCH_PATHS: &[PathBuf] = &[];
        let result = coordinator.load_single_language("lua", &config, NO_SEARCH_PATHS);
        assert!(result.success, "Language should load with explicit parser");
        assert!(
            coordinator.has_parser_available("lua"),
            "Parser should be registered"
        );
        assert!(
            !coordinator.has_queries("lua"),
            "No queries should be loaded when search_paths is empty and no queries field"
        );
    }

    #[test]
    fn dynamic_lua_load_from_search_paths() {
        let coordinator = LanguageCoordinator::new();

        let cwd = std::env::current_dir().expect("cwd");
        let search_path = std::env::var("TREE_SITTER_GRAMMARS")
            .unwrap_or_else(|_| cwd.join("deps/tree-sitter").to_string_lossy().to_string());
        if !std::path::Path::new(&search_path).exists() {
            eprintln!(
                "skipping dynamic_lua_load_from_search_paths: grammar path '{}' does not exist",
                search_path
            );
            return;
        }

        let settings = WorkspaceSettings {
            search_paths: vec![search_path.clone()],
            ..Default::default()
        };
        let _summary = coordinator.load_settings(&settings);

        assert!(
            !coordinator.config_store.search_paths().is_empty(),
            "Search paths should be set after load_settings"
        );

        let result = coordinator.ensure_language_loaded("lua");

        assert!(
            result.success,
            "Lua should load successfully from {}",
            search_path
        );

        assert!(
            coordinator.has_parser_available("lua"),
            "Lua should be registered in language registry"
        );
        assert!(
            coordinator.has_queries("lua"),
            "Lua should have highlight queries"
        );
    }
}
