mod apply_edit_translation;
pub(crate) mod bridge_context;
mod cli;
mod coordinator;
mod cross_region_navigation;
mod settle_retry;
pub(crate) use coordinator::DiagnosticPublisher;
pub(crate) mod kakehashi;
mod lifecycle;
mod parse_scheduler;
mod region_offset;
mod show_document_translation;
mod snapshot_read;
pub(crate) mod text_document;
mod whole_document;
mod workspace;

use crate::error::LockResultExt;
use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::request::{
    GotoDeclarationParams, GotoDeclarationResponse, GotoImplementationParams,
    GotoImplementationResponse, GotoTypeDefinitionParams, GotoTypeDefinitionResponse,
};
use tower_lsp_server::ls_types::{
    CallHierarchyIncomingCall, CallHierarchyIncomingCallsParams, CallHierarchyItem,
    CallHierarchyOutgoingCall, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    CodeAction, CodeActionParams, CodeActionResponse, CodeLens, CodeLensParams, CompletionItem,
    CompletionParams, CompletionResponse, DidChangeConfigurationParams,
    DidChangeTextDocumentParams, DidChangeWorkspaceFoldersParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, DocumentDiagnosticParams,
    DocumentDiagnosticReportResult, DocumentFormattingParams, DocumentHighlight,
    DocumentHighlightParams, DocumentLink, DocumentLinkParams, DocumentOnTypeFormattingParams,
    DocumentRangeFormattingParams, DocumentSymbolParams, DocumentSymbolResponse,
    ExecuteCommandParams, FoldingRange, FoldingRangeParams, GotoDefinitionParams,
    GotoDefinitionResponse, Hover, HoverParams, InitializeParams, InitializeResult,
    InitializedParams, InlayHint, InlayHintParams, LinkedEditingRangeParams, LinkedEditingRanges,
    Location, Moniker, MonikerParams, PrepareRenameResponse, ReferenceParams, RenameParams,
    SelectionRange, SelectionRangeParams, SemanticTokensDeltaParams, SemanticTokensFullDeltaResult,
    SemanticTokensParams, SemanticTokensRangeParams, SemanticTokensRangeResult,
    SemanticTokensResult, SignatureHelp, SignatureHelpParams, TextDocumentPositionParams, TextEdit,
    TypeHierarchyItem, TypeHierarchyPrepareParams, TypeHierarchySubtypesParams,
    TypeHierarchySupertypesParams, Uri, WillSaveTextDocumentParams, WorkspaceEdit,
};
use tower_lsp_server::ls_types::{
    ColorInformation, ColorPresentation, ColorPresentationParams, DocumentColorParams,
};
use tower_lsp_server::{Client, LanguageServer};
use url::Url;

use crate::config::{RawWorkspaceSettings, WorkspaceSettings};
use crate::document::DocumentStore;
use crate::language::{DocumentParserPool, LanguageCoordinator};
use crate::lsp::bridge::BridgeCoordinator;
use crate::lsp::bridge::ResolvedServerConfig;
use crate::lsp::client::ClientNotifier;
use crate::lsp::settings_manager::SettingsManager;

use super::auto_install::{AutoInstallManager, InstallingLanguages};
use super::cache::CacheCoordinator;
use super::debounced_diagnostics::DebouncedDiagnosticsManager;
use super::synthetic_diagnostics::SyntheticDiagnosticsManager;

pub(super) fn uri_to_url(uri: &Uri) -> std::result::Result<Url, url::ParseError> {
    Url::parse(uri.as_str())
}

pub(super) fn build_notifier<'a>(
    client: &'a Client,
    settings_manager: &'a SettingsManager,
) -> ClientNotifier<'a> {
    ClientNotifier::new(
        client.clone(),
        settings_manager,
        settings_manager.client_capabilities_lock(),
    )
}

/// Detect the canonical language for a document using the full language-detection-fallback-chain.
///
/// This uses the stored document text and optional language_id so alias resolution
/// still works even if the document is accessed before didOpen fully completes.
pub(super) fn detect_document_language(
    language: &std::sync::Arc<LanguageCoordinator>,
    documents: &DocumentStore,
    uri: &Url,
) -> Option<String> {
    let path = uri.path();

    if let Some(doc) = documents.get(uri) {
        language.detect_language(path, doc.text(), None, doc.language_id())
    } else {
        language.detect_language(path, "", None, None)
    }
}

/// Load the document's stored language, so that [`detect_document_language`],
/// which sees only loaded languages, can find it.
/// A settings load retires every language that was loaded on demand.
///
/// Cheap once the language is loaded or known to be missing.
pub(super) async fn load_document_language(
    language: &std::sync::Arc<LanguageCoordinator>,
    documents: &DocumentStore,
    uri: &Url,
) -> crate::language::events::LanguageLoadResult {
    let stored = documents
        .get(uri)
        .and_then(|doc| doc.language_id().map(str::to_string));
    match stored {
        Some(name) => language.ensure_language_loaded_async(&name).await,
        None => crate::language::events::LanguageLoadResult::default(),
    }
}

pub(super) fn bridge_configs_for_injection_language(
    bridge: &BridgeCoordinator,
    settings_manager: &SettingsManager,
    host_language: &str,
    injection_language: &str,
) -> Vec<ResolvedServerConfig> {
    let settings = settings_manager.load_settings();
    bridge.cached_configs_for_injection_language(&settings, host_language, injection_language)
}

pub(super) struct ReloadLanguageState<'a> {
    language: &'a std::sync::Arc<LanguageCoordinator>,
    parser_pool: &'a std::sync::Mutex<DocumentParserPool>,
    documents: &'a DocumentStore,
    trigger: ReloadTrigger,
    /// The caller needs the language reload whatever a configuration
    /// reload's skip check finds: a failed query repair is retried only by a
    /// pass over its document in a new generation, which only a reload that
    /// reparses provides.
    reload_required: bool,
}

/// What caused a settings application. It decides whether a language reload
/// is followed by its two expensive steps, see [`Self::reaches_documents`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReloadTrigger {
    /// `initialize`: no document is open and no client has consumed tokens,
    /// and a refresh request is not valid before `initialized`.
    Initialize,
    /// A workspace-root change re-read the project configuration. Always a
    /// full reload: the root feeds bridge connection keying (the client-root
    /// fallback), an input no settings comparison sees.
    WorkspaceFolders,
    /// A `workspace/didChangeConfiguration` push or a `workspace/configuration`
    /// pull. Skips the language reload altogether when it would change
    /// nothing: the effective settings are equal and no parser or query file
    /// it would re-read changed on disk ([`configuration_reload_needed`]).
    Configuration,
}

impl ReloadTrigger {
    /// Whether a language reload has to invalidate every open document's
    /// parse (whose reparse loop also re-drives injection processing, eager
    /// bridge opens and diagnostics) and to ask the client to refresh semantic
    /// tokens.
    fn reaches_documents(self) -> bool {
        match self {
            Self::Initialize => false,
            Self::WorkspaceFolders | Self::Configuration => true,
        }
    }
}

/// Whether a configuration reload to `settings` must run the language
/// reload: the effective settings changed at all, or query or parser files
/// it would re-read changed on disk — the languages' own, or a
/// `kakehashi/captures` kind query compiled under the current generation,
/// which only the reload's generation bump would otherwise invalidate. The
/// disk checks run on the blocking pool and never touch the live
/// coordinator; if they cannot finish, reload.
///
/// Any settings change counts, even one no parse or token reads (diagnostic
/// timing, the log level): publishing changed settings advances the
/// settings generation, which fences in-flight work (a host document's
/// reopen, a diagnostic computed under the old settings) that only the
/// reload's reparse repairs. Only an equal push can skip without leaving
/// such work stranded.
///
/// # Known limits
///
/// The full reload also acted as a blanket retry for work that failed
/// earlier, and a skip retries only what this check can see pending (query
/// repairs waiting for a retry, parser and query files that changed or are
/// broken, loads in flight). Not covered:
///
/// - A bridge server whose eager open failed (say, its executable was
///   missing when the document opened) is not retried by an identical push;
///   the next edit's reparse or the next request that acquires the server
///   retries it (#1144).
/// - A document whose `workspaceMarkers` root moved on disk (a nearer marker
///   file appeared or went away) is not re-rooted onto the matching bridge
///   connection by an identical push; the next edit's reparse, any settings
///   change or a workspace-folder change re-roots it (#1145).
/// - Failed language loads are remembered for the trial only up to a bound
///   (`MAX_REMEMBERED_FAILED_LOADS` in the language coordinator); past it, a parser appearing
///   for a forgotten one is picked up by the next document that needs it,
///   not by an identical push.
async fn configuration_reload_needed(
    language: &std::sync::Arc<LanguageCoordinator>,
    cache: &CacheCoordinator,
    previous: &WorkspaceSettings,
    settings: &WorkspaceSettings,
) -> bool {
    if previous != settings {
        return true;
    }
    let language = std::sync::Arc::clone(language);
    let settings = settings.clone();
    let generation = cache.semantic_token_generation();
    tokio::task::spawn_blocking(move || {
        language.reload_would_change_languages(&settings)
            || kakehashi::captures::kind_queries_changed(&language.search_paths(), generation)
    })
    .await
    .unwrap_or(true)
}

/// What one settings application asked of the documents and the client.
pub(super) struct SettingsReloadOutcome {
    /// Documents whose parse was invalidated; the caller schedules their
    /// reparse.
    pub(super) reparse_uris: Vec<Url>,
    /// Whether a `workspace/semanticTokens/refresh` was requested (before the
    /// client-capability gate).
    pub(super) semantic_refresh_requested: bool,
    /// Whether the language reload ran; false only for a configuration
    /// application that changed nothing.
    pub(super) languages_reloaded: bool,
}

pub(super) struct SettingsReloadInput {
    raw_settings: Option<RawWorkspaceSettings>,
    settings: WorkspaceSettings,
}

/// One server process owns one effective workspace settings snapshot. Keep the
/// complete async reload transaction ordered across didChangeConfiguration
/// (including downstream propagation and SettingsManager publication after the
/// synchronous language/query swap) and finished installs ([`apply_install`]).
static SETTINGS_RELOAD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) async fn lock_settings_reload() -> tokio::sync::MutexGuard<'static, ()> {
    SETTINGS_RELOAD_LOCK.lock().await
}

struct ParserReloadGuard<'a> {
    parser_pool: &'a std::sync::Mutex<DocumentParserPool>,
}

impl<'a> ParserReloadGuard<'a> {
    fn begin(parser_pool: &'a std::sync::Mutex<DocumentParserPool>) -> Self {
        parser_pool
            .lock()
            .recover_poison("ParserReloadGuard::begin")
            .begin_reload();
        Self { parser_pool }
    }
}

impl Drop for ParserReloadGuard<'_> {
    fn drop(&mut self) {
        self.parser_pool
            .lock()
            .recover_poison("ParserReloadGuard::drop")
            .finish_reload();
    }
}

pub(super) async fn apply_shared_settings(
    client: &Client,
    language_state: ReloadLanguageState<'_>,
    settings_manager: &SettingsManager,
    cache: &CacheCoordinator,
    bridge: &BridgeCoordinator,
    raw_settings: Option<RawWorkspaceSettings>,
    settings: WorkspaceSettings,
) -> SettingsReloadOutcome {
    let reload = lock_settings_reload().await;
    apply_shared_settings_locked(
        &reload,
        client,
        language_state,
        settings_manager,
        cache,
        bridge,
        SettingsReloadInput {
            raw_settings,
            settings,
        },
    )
    .await
}

/// The synchronous language half of a settings application: swap the
/// parsers and queries, and invalidate open documents' parses if the trigger
/// asks for it. Returns the load summary and the documents to reparse.
fn reload_languages_locked(
    language_state: &ReloadLanguageState<'_>,
    cache: &CacheCoordinator,
    settings: &WorkspaceSettings,
) -> (crate::language::events::LanguageLoadSummary, Vec<Url>) {
    swap_languages(language_state.parser_pool, cache, || {
        let summary = language_state.language.load_settings(settings);
        let reparse_uris = if language_state.trigger.reaches_documents() {
            language_state.documents.invalidate_all_parses()
        } else {
            Vec::new()
        };
        (summary, reparse_uris)
    })
}

/// Run `swap`, which replaces parsers and queries that are in use, and fence
/// every generation-stamped product built across it.
fn swap_languages<T>(
    parser_pool: &std::sync::Mutex<DocumentParserPool>,
    cache: &CacheCoordinator,
    swap: impl FnOnce() -> T,
) -> T {
    // TRANSITIONAL generation bump BEFORE any query/config mutation: from
    // this instant, every generation-stamped product built from the OLD
    // queries (snapshot-riding discovery/bridge/resolved regions, layer
    // trees, kind queries, walk memos) stops matching and consumers fall
    // back inline — without it, `load_settings` swaps the queries first and
    // the (possibly long: `propagate_settings` awaits the network) window
    // until the post-reload bump kept serving old-query products as current.
    // The second bump below then also invalidates anything a racing request
    // built MID-swap against a half-updated query set.
    cache.bump_semantic_token_generation();
    crate::analysis::semantic::invalidate_thread_local_parser_caches();
    let parser_reload = ParserReloadGuard::begin(parser_pool);
    let swapped = swap();
    // Second bump IMMEDIATELY after the query swap, before any await and
    // BEFORE the reload guard is released: a request that started after the
    // transitional bump above but before the swap computed against the OLD
    // queries yet stamped the new generation — without this bump those
    // products would be accepted as current (for a settings application,
    // through the whole awaited propagate that follows), and a publish landing
    // between the guard's release and the bump would be accepted by readers
    // that treat "no reload in progress" plus a current stamp as settled. (The
    // caller's last bump covers what it changes afterwards.)
    cache.bump_semantic_token_generation();
    // Invalidate again after the synchronous swap: the first bump rejects
    // pre-reload checkouts, while this one rejects parsers acquired while the
    // registry and query stores were being replaced.
    drop(parser_reload);
    crate::analysis::semantic::invalidate_thread_local_parser_caches();
    swapped
}

/// What [`apply_install`] did.
#[derive(Default)]
struct InstallApplied {
    load_events: Vec<crate::language::LanguageEvent>,
    /// Whether the installed language can be used now.
    loaded: bool,
}

/// Make a finished install of `installed` usable, leaving every language that
/// did not change alone. Blocking; the caller holds the settings reload lock.
///
/// `added_search_path` carries the settings to publish when the install
/// directory was not among the search paths. Nothing else of the settings
/// changes, so the servers behind the bridge are not told.
fn apply_install(
    language: &LanguageCoordinator,
    parser_pool: &std::sync::Mutex<DocumentParserPool>,
    cache: &CacheCoordinator,
    settings_manager: &SettingsManager,
    settings: &WorkspaceSettings,
    added_search_path: Option<RawWorkspaceSettings>,
    installed: &str,
) -> InstallApplied {
    let mut reload = language.prepare_install_reload(settings, installed);
    let mut load_events = std::mem::take(&mut reload.events);
    if reload.changes_languages() {
        swap_languages(parser_pool, cache, || {
            language.publish_install_reload(reload)
        });
    }
    if let Some(raw_settings) = added_search_path {
        settings_manager.apply_settings_with_raw(raw_settings, settings.clone());
    }
    load_events.extend(language.ensure_language_loaded(installed).events);
    // A parser cached under this name may be of a grammar retired before.
    crate::analysis::semantic::invalidate_thread_local_parser_caches();
    // Once the language is there: everything built without it is out of date,
    // and what is built from now on finds it.
    cache.bump_semantic_token_generation();
    // One request to refresh, whatever the load reported: unchanged documents
    // may hold regions of the installed language.
    load_events.push(crate::language::LanguageEvent::semantic_tokens_refresh(
        installed,
    ));
    InstallApplied {
        load_events,
        loaded: language.has_parser_available(installed),
    }
}

pub(super) async fn apply_shared_settings_locked(
    _reload: &tokio::sync::MutexGuard<'static, ()>,
    client: &Client,
    language_state: ReloadLanguageState<'_>,
    settings_manager: &SettingsManager,
    cache: &CacheCoordinator,
    bridge: &BridgeCoordinator,
    input: SettingsReloadInput,
) -> SettingsReloadOutcome {
    let SettingsReloadInput {
        raw_settings,
        settings,
    } = input;
    // Decide BEFORE touching anything: the language reload itself is what
    // disturbs open documents (the generation bumps null in-flight token
    // requests and stale every document's stored injection regions; the
    // coordinator's load marks registrations stale while it re-reads them),
    // and its follow-ups are what repair that. A reload that would change
    // nothing skips both halves.
    let reload_languages = language_state.trigger != ReloadTrigger::Configuration
        || language_state.reload_required
        || configuration_reload_needed(
            language_state.language,
            cache,
            &settings_manager.load_settings(),
            &settings,
        )
        .await;
    let (mut summary, reparse_uris) = if reload_languages {
        reload_languages_locked(&language_state, cache, &settings)
    } else {
        (
            crate::language::events::LanguageLoadSummary::default(),
            Vec::new(),
        )
    };
    // Publish the settings snapshot before invalidating downstream connections:
    // once propagation exposes a pool miss, a concurrent request must resolve
    // the NEW launch config rather than respawn from the old snapshot (#587).
    // A skipped reload has equal effective settings: keep their generation,
    // which would otherwise fence in-flight work with nothing to repair it,
    // and store only the raw layer the next merge accumulates onto.
    match (raw_settings, reload_languages) {
        (Some(raw_settings), true) => {
            settings_manager.apply_settings_with_raw(raw_settings, settings)
        }
        (None, true) => settings_manager.apply_settings(settings),
        (Some(raw_settings), false) => settings_manager.store_equivalent_raw_settings(raw_settings),
        (None, false) => {}
    }
    let settings = settings_manager.load_settings();
    // Update the reader-side copy before propagating downstream settings so a
    // newly suppressed log cannot occupy the bounded window queue after this
    // configuration application completes.
    bridge
        .pool()
        .set_log_message_level(settings.features.window_log_message)
        .await;
    // Supersede in-flight warm-ups BEFORE propagation, not with the pass that
    // launches the new ones. An acquire carrying the previous application's
    // configuration is admitted for as long as its generation is current, so
    // one holding the pool lock in the gap between propagation and the warm-up
    // pass would install a connection propagation has already walked past —
    // and if this application removed that server, nothing would evict it
    // until some later application ran. Claiming the generation up front makes
    // the whole of this application a no-admittance window for stale acquires.
    bridge.supersede_force_start();
    // Path c: apply downstream config at this single reload choke point
    // (initialize, didChangeConfiguration, workspace folders): push runtime
    // settings in place and recycle connections whose launch config changed.
    // At initialize time there are no connections yet, so it is a clean no-op
    // (downstream-settings-propagation).
    let pushed = bridge.propagate_settings(&settings).await;
    // After propagation, not before: propagation evicts connections whose
    // launch config changed, and a warm-up started ahead of it would be
    // spawned only to be torn down by the same reload. Every settings
    // application re-asserts the flag, so a server that gains `forceStart` on
    // reload starts then (bridge-routing-protocol).
    let force_started = bridge.force_start_servers(&settings);
    if force_started > 0 {
        log::debug!(
            target: "kakehashi::bridge",
            "Starting {force_started} language server(s) eagerly (forceStart)"
        );
    }
    if pushed > 0 {
        log::debug!(
            target: "kakehashi::bridge",
            "Propagated settings change to {} downstream connection(s)", pushed
        );
    }
    // A settings/query reload can change tokenization for unchanged text, so
    // bump the semantic-token cache generation once more: the ladder is one
    // bump per mutation boundary — before the query swap (kills old-query
    // stamps), after it (kills mid-swap stamps), and here after the settings
    // apply (kills stamps that read the new queries but the OLD
    // settings-side inputs, e.g. capture mappings, during the awaited
    // propagate).
    // Done at this single choke point so every settings application
    // (initialize, didChangeConfiguration, the workspace-folder change) is
    // covered — a configuration application that
    // skipped the language reload changed nothing it would fence — and
    // *before* the refresh below so the editor's re-request recomputes. The
    // generation bump (not a bare clear) also defeats a request that was
    // mid-tokenization across the reload and stores afterwards: it captured
    // an old generation, so its entry can't be served post-reload.
    // `didChange` deliberately does NOT invalidate (delta needs the previous
    // tokens); only a query/config reload or an install does.
    if reload_languages {
        cache.bump_semantic_token_generation();
    }
    // Query removal/replacement affects unchanged documents too. Request one
    // workspace refresh for every language reload; ClientNotifier
    // capability-gates and coalesces it with any language-specific refresh
    // events in this batch.
    let semantic_refresh_requested = reload_languages && language_state.trigger.reaches_documents();
    if semantic_refresh_requested {
        summary
            .events
            .push(crate::language::LanguageEvent::semantic_tokens_refresh(
                "workspace settings reload",
            ));
    } else {
        // Initialization may produce language-specific refresh events (for
        // example while registering a derived language). No refresh request is
        // valid before InitializeResult/initialized, and no document has yet
        // consumed tokens, so keep the logs while stripping every refresh. (A
        // skipped language reload has no events to strip.)
        summary.events.retain(|event| {
            !matches!(
                event,
                crate::language::LanguageEvent::SemanticTokensRefresh { .. }
            )
        });
    }
    build_notifier(client, settings_manager)
        .log_language_events(&summary.events)
        .await;
    SettingsReloadOutcome {
        reparse_uris,
        semantic_refresh_requested,
        languages_reloaded: reload_languages,
    }
}

/// Convert url::Url to ls_types::Uri, the reverse conversion for bridge protocol
/// functions that need ls_types::Uri while internal storage holds url::Url.
///
/// Both `url::Url` and `fluent_uri::Uri` implement RFC 3986, so an `Err`
/// (`LspError::Internal`) indicates an edge-case parser difference and should be
/// extremely rare.
pub(crate) fn url_to_uri(url: &Url) -> std::result::Result<Uri, crate::error::LspError> {
    use std::str::FromStr;
    Uri::from_str(url.as_str()).map_err(|e| {
        log::error!(
            target: "kakehashi::protocol",
            "URI conversion failed (potential library incompatibility): url={}, error={}",
            url.as_str(),
            e
        );
        crate::error::LspError::internal(format!(
            "Failed to convert URL to URI: {}. Please report this as a bug.",
            url.as_str()
        ))
    })
}

pub struct Kakehashi {
    client: Client,
    language: std::sync::Arc<LanguageCoordinator>,
    parser_pool: std::sync::Arc<std::sync::Mutex<DocumentParserPool>>,
    /// Bounded compute pool for all synchronous tree-CPU (parse-snapshot ADR §4):
    /// keeps tree work off the tokio workers so timers and unrelated documents'
    /// handlers stay pollable.
    compute_pool: std::sync::Arc<crate::compute_pool::ComputePool>,
    documents: std::sync::Arc<DocumentStore>,
    /// Unified cache coordinator for semantic tokens, injections, and request tracking
    cache: std::sync::Arc<CacheCoordinator>,
    /// Consolidated settings, capabilities, and workspace root management
    settings_manager: std::sync::Arc<SettingsManager>,
    /// Ordered client-supplied settings layers kept separate from the merged
    /// effective snapshot so a workspace-root change can replay clears as well
    /// as values without carrying the previous project's layer forward.
    client_settings_overrides: std::sync::RwLock<Vec<RawWorkspaceSettings>>,
    /// Explicit config layers retained after their single allowed read, so a
    /// workspace-root change can replay relative client layers above them.
    explicit_config: std::sync::OnceLock<Option<crate::lsp::settings::ConfigFileLayers>>,
    /// Isolated coordinator for parser auto-installation
    auto_install: AutoInstallManager,
    /// Bridge coordinator for downstream LS pool and node tracking
    bridge: std::sync::Arc<BridgeCoordinator>,
    /// Manager for synthetic (background) diagnostic push tasks (pull-first-diagnostic-forwarding Phase 2).
    /// Wrapped in Arc for sharing with debounced diagnostics (Phase 3).
    synthetic_diagnostics: std::sync::Arc<SyntheticDiagnosticsManager>,
    /// Manager for debounced didChange diagnostic triggers (pull-first-diagnostic-forwarding Phase 3)
    debounced_diagnostics: std::sync::Arc<DebouncedDiagnosticsManager>,
    /// Per-host proactive diagnostic cache — the single source of truth for
    /// `textDocument/publishDiagnostics` (push-propagation-diagnostic-forwarding).
    /// Both the host-event pull feed and downstream pushes write slots here; one
    /// publisher merges and emits per host.
    diagnostics: std::sync::Arc<crate::lsp::diagnostic_cache::DiagnosticAggregator>,
    /// Token for cancelling the upstream forwarding task on shutdown.
    ///
    /// Without this, the forwarding task only exits when all channel senders are
    /// dropped. Cancelling the token gives deterministic shutdown: `shutdown()`
    /// cancels → task exits immediately → no waiting for channel drainage.
    shutdown_token: tokio_util::sync::CancellationToken,
    /// One settle-retry waiter per (kind, host) across the injection pass
    /// and the diagnostic republish.
    settle_retry_waiters: settle_retry::SettleRetryWaiters,
    /// Whether a `workspace/configuration` pull is already in flight, and
    /// whether a trigger arrived while one was; see
    /// `pull_client_configuration`.
    configuration_pull_in_flight: std::sync::atomic::AtomicBool,
    configuration_pull_pending: std::sync::atomic::AtomicBool,
    /// Pre-computed home directory for tilde expansion in config paths.
    /// Computed once at construction — `dirs::home_dir()` is stable for the
    /// process lifetime.
    home_dir: Option<String>,
    /// Previous full results per `(uri, kind)` for `kakehashi/captures/full/delta`
    /// (captures-protocol §"Delta semantics"). One lineage slot **per
    /// injection mode** — index `0` host-only, index `1` injection — each
    /// holding `(resultId, matches as wire JSON)`. Deltas carry no `injection`
    /// parameter: `previousResultId` selects its mode by matching a slot, so a
    /// host-only client and an injection client sharing a document never
    /// clobber each other's mode. Entries are dropped on `didClose` (the
    /// insert sites serialize with close via the per-URI edit lock); a stale
    /// `resultId` falls back to a full response only when a single mode slot
    /// is live (unambiguous), otherwise `null`.
    #[allow(clippy::type_complexity)]
    captures_cache: dashmap::DashMap<
        (Url, String),
        [Option<(String, std::sync::Arc<Vec<serde_json::Value>>)>; 2],
    >,
    /// Memoized captures walk results per `(uri, kind, injection-mode)`,
    /// tagged with the exact inputs they were computed from — snapshot
    /// `(parsed_version, incarnation)` and the token generation. A typing
    /// client sends `captures/full` AND `captures/full/delta` per keystroke;
    /// both walk the same snapshot, so the second (and any repeat on an
    /// unchanged document) serves the memo instead of re-executing the kind
    /// query over every layer. One entry per key (insert-overwrites), dropped
    /// with the lineage cache on `didClose`.
    #[allow(clippy::type_complexity)]
    captures_walk_cache:
        dashmap::DashMap<(Url, String, bool), kakehashi::captures::CachedCapturesWalk>,
    /// Single-flight state for in-progress captures walks, keyed like the
    /// walk memo above. Concurrent identical requests (a client's `full` +
    /// `delta`s for one kind and snapshot) park on the winner; a fresher
    /// `(incarnation, generation, parsed_version)` atomically replaces and
    /// cancels obsolete work. Entries are removed by a pointer-checked winner
    /// guard, so an old winner cannot erase its successor's marker.
    #[allow(clippy::type_complexity)]
    captures_walk_inflight: dashmap::DashMap<
        (Url, String, bool),
        std::sync::Arc<kakehashi::captures::CapturesWalkFlight>,
    >,
    /// Cross-snapshot, content-addressed cache of per-layer captures query
    /// matches: a layer whose content merely SHIFTED between snapshots (the
    /// per-keystroke common case — an edit above a fence) reuses its cached
    /// ID-free match data instead of re-executing the kind query. `Arc`'d
    /// because the compute-pool walk runs off `self`. Swept per completed
    /// current-at-entry full walk, dropped on `didClose`; see the
    /// `captures_match_cache` module docs.
    captures_match_cache: std::sync::Arc<kakehashi::captures_match_cache::CapturesMatchCache>,
    /// True when the process runs as a one-shot CLI (`kakehashi diagnose`/`format`)
    /// rather than a long-lived LSP server. Set once by `cli_initialize`. No editor
    /// consumes a proactive `publishDiagnostics` in CLI mode (the stub client pump
    /// discards it), so `did_open_impl` skips the synthetic diagnostic task — that
    /// avoids both the wasted downstream pull and the abort-vs-`didClose` race (#489).
    cli_mode: std::sync::atomic::AtomicBool,
    /// Runtime opt-in for experimental features (`KAKEHASHI_EXPERIMENTAL=true`,
    /// see [`crate::experimental`]) — currently the native lexical-resolution
    /// layer. Copied from the environment once at construction; atomic
    /// only so tests can toggle it per instance.
    experimental: std::sync::atomic::AtomicBool,
    /// Per-document coalescing scheduler for the off-ingress parse
    /// (per-document-parse-scheduler ADR): `did_change` applies the edit and clears the
    /// tree synchronously, then schedules the (re)parse here so the parse runs off
    /// the ingress writer ticket, coalescing bursts to one reparse over the latest
    /// text. Shared (`Arc`) with the spawned parse loops.
    parse_scheduler: std::sync::Arc<parse_scheduler::ParseScheduler>,
}

impl std::fmt::Debug for Kakehashi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kakehashi")
            .field("client", &self.client)
            .field("language", &"LanguageCoordinator")
            .field("parser_pool", &"Mutex<DocumentParserPool>")
            .field("documents", &"DocumentStore")
            .field("cache", &"CacheCoordinator")
            .field("settings_manager", &"SettingsManager")
            .field("auto_install", &"AutoInstallManager")
            .field("bridge", &"BridgeCoordinator")
            .field("synthetic_diagnostics", &"SyntheticDiagnosticsManager")
            .field("debounced_diagnostics", &"DebouncedDiagnosticsManager")
            .field("shutdown_token", &"CancellationToken")
            .field("configuration_pull_in_flight", &"AtomicBool")
            .field("configuration_pull_pending", &"AtomicBool")
            .field("home_dir", &self.home_dir)
            .finish_non_exhaustive()
    }
}

impl Kakehashi {
    pub fn new(client: Client) -> Self {
        Self::build(client, BridgeCoordinator::new())
    }

    /// Create a Kakehashi instance with an externally-provided pool and cancel forwarder.
    ///
    /// This is used when the pool/forwarder needs to be shared with other components,
    /// such as the cancel forwarding middleware.
    ///
    /// The `cancel_forwarder` MUST be created from the same `pool` to ensure cancel
    /// notifications are properly routed between the middleware and handlers.
    pub fn with_cancel_forwarder(
        client: Client,
        pool: std::sync::Arc<super::bridge::LanguageServerPool>,
        cancel_forwarder: super::request_id::CancelForwarder,
    ) -> Self {
        Self::build(
            client,
            BridgeCoordinator::with_cancel_forwarder(pool, cancel_forwarder),
        )
    }

    fn build(client: Client, bridge: BridgeCoordinator) -> Self {
        let language = std::sync::Arc::new(LanguageCoordinator::new());
        let parser_pool = language.create_document_parser_pool();

        let auto_install = AutoInstallManager::new(InstallingLanguages::new());

        Self {
            client,
            language,
            parser_pool: std::sync::Arc::new(std::sync::Mutex::new(parser_pool)),
            compute_pool: std::sync::Arc::new(crate::compute_pool::ComputePool::new()),
            documents: std::sync::Arc::new(DocumentStore::new()),
            cache: std::sync::Arc::new(CacheCoordinator::new()),
            settings_manager: std::sync::Arc::new(SettingsManager::new()),
            client_settings_overrides: std::sync::RwLock::new(Vec::new()),
            explicit_config: std::sync::OnceLock::new(),
            auto_install,
            bridge: std::sync::Arc::new(bridge),
            synthetic_diagnostics: std::sync::Arc::new(SyntheticDiagnosticsManager::new()),
            debounced_diagnostics: std::sync::Arc::new(DebouncedDiagnosticsManager::new()),
            diagnostics: std::sync::Arc::new(
                crate::lsp::diagnostic_cache::DiagnosticAggregator::new(),
            ),
            shutdown_token: tokio_util::sync::CancellationToken::new(),
            settle_retry_waiters: settle_retry::SettleRetryWaiters::default(),
            configuration_pull_in_flight: std::sync::atomic::AtomicBool::new(false),
            configuration_pull_pending: std::sync::atomic::AtomicBool::new(false),
            home_dir: dirs::home_dir().map(|p| p.to_string_lossy().into_owned()),
            captures_cache: dashmap::DashMap::new(),
            captures_walk_cache: dashmap::DashMap::new(),
            captures_walk_inflight: dashmap::DashMap::new(),
            captures_match_cache: std::sync::Arc::new(
                kakehashi::captures_match_cache::CapturesMatchCache::new(),
            ),
            cli_mode: std::sync::atomic::AtomicBool::new(false),
            experimental: std::sync::atomic::AtomicBool::new(crate::experimental::enabled()),
            parse_scheduler: std::sync::Arc::new(parse_scheduler::ParseScheduler::default()),
        }
    }

    /// Mark this instance as running in one-shot CLI mode. Called by
    /// `cli_initialize`; see the `cli_mode` field.
    pub(crate) fn mark_cli_mode(&self) {
        self.cli_mode
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether this instance runs as a one-shot CLI rather than an LSP server.
    pub(crate) fn is_cli_mode(&self) -> bool {
        self.cli_mode.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether experimental features are enabled for this instance; see the
    /// `experimental` field.
    pub(crate) fn experimental_enabled(&self) -> bool {
        self.experimental.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Toggle experimental features for this instance — tests only; the
    /// production value comes from the environment at construction.
    #[cfg(test)]
    pub(crate) fn set_experimental(&self, enabled: bool) {
        self.experimental
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    /// Create a `ClientNotifier` for centralized client communication.
    ///
    /// The notifier wraps the LSP client and references the stored capabilities,
    /// providing a clean API for logging, progress notifications, and semantic
    /// token refresh requests.
    pub(super) fn notifier(&self) -> ClientNotifier<'_> {
        build_notifier(&self.client, &self.settings_manager)
    }

    #[cfg(test)]
    async fn apply_raw_settings(
        &self,
        raw_settings: RawWorkspaceSettings,
        settings: WorkspaceSettings,
    ) -> SettingsReloadOutcome {
        let reload = lock_settings_reload().await;
        self.apply_raw_settings_locked(
            &reload,
            ReloadTrigger::Configuration,
            raw_settings,
            settings,
        )
        .await
    }

    async fn apply_raw_settings_locked(
        &self,
        reload: &tokio::sync::MutexGuard<'static, ()>,
        trigger: ReloadTrigger,
        raw_settings: RawWorkspaceSettings,
        settings: WorkspaceSettings,
    ) -> SettingsReloadOutcome {
        let pending_repairs = self.auto_install.query_repair_retries();
        let outcome = apply_shared_settings_locked(
            reload,
            &self.client,
            ReloadLanguageState {
                language: &self.language,
                parser_pool: &self.parser_pool,
                documents: &self.documents,
                trigger,
                reload_required: !pending_repairs.is_empty(),
            },
            &self.settings_manager,
            &self.cache,
            &self.bridge,
            SettingsReloadInput {
                raw_settings: Some(raw_settings),
                settings,
            },
        )
        .await;
        log::debug!(
            target: "kakehashi::config",
            "Settings applied ({trigger:?}): {} document(s) to reparse, semantic tokens refresh {}",
            outcome.reparse_uris.len(),
            if outcome.semantic_refresh_requested {
                "requested"
            } else {
                "not needed"
            }
        );
        for uri in &outcome.reparse_uris {
            self.schedule_reparse(uri.clone(), None);
        }
        // The reload is the retry a pending repair was waiting for, as every
        // configuration push was before the skip existed: whatever the
        // reparses retry, a failure they meet records itself again. Without
        // this, a repair no reparse probes (a host language's) would force a
        // reload on every push from now on.
        if outcome.languages_reloaded {
            self.auto_install
                .retire_query_repair_retries(&pending_repairs);
        }
        // The new settings can change what a client pull returns with no
        // publish to show it — e.g. a server newly excluded by
        // `textDocument/diagnostic` `priorities` (#916), whose folded pushes
        // the pull drops at once. A pull client re-pulls only when told to,
        // so ask it to. Forced past the coverage gate: no coverage version
        // moved, the configuration did. Refresh-capability-gated and
        // single-flighted like every other nudge; the re-pull waits for the
        // reparse scheduled above. An application that skipped the reload
        // changed nothing a pull returns, so it asks for nothing.
        if outcome.languages_reloaded {
            DiagnosticPublisher::new(self).request_pull_diagnostic_refresh(true);
        }
        outcome
    }

    async fn apply_initial_settings(
        &self,
        raw_settings: RawWorkspaceSettings,
        settings: WorkspaceSettings,
    ) {
        let warnings = Self::misconfigured_settings_warnings(&settings);
        apply_shared_settings(
            &self.client,
            ReloadLanguageState {
                language: &self.language,
                parser_pool: &self.parser_pool,
                documents: &self.documents,
                trigger: ReloadTrigger::Initialize,
                reload_required: false,
            },
            &self.settings_manager,
            &self.cache,
            &self.bridge,
            Some(raw_settings),
            settings,
        )
        .await
        .reparse_uris
        .into_iter()
        .for_each(|uri| self.schedule_reparse(uri, None));
        self.warn_on_misconfigured_settings(&warnings).await;
    }

    /// Build client-visible warnings for settings misconfigurations.
    ///
    /// One warning summarizes all (host, injection) pairs whose configured
    /// `textDocument/formatting` aggregation is the misconfigured
    /// `Concatenated`-with-empty-`priorities` combination. The concatenated
    /// formatting pipeline requires a non-empty `priorities` list (it defines
    /// pipeline membership and order — ADR concatenated-formatting-pipeline
    /// Decision point 2); without one the region falls back to `preferred`.
    /// Another warning summarizes all language servers that cannot be spawned.
    /// Surfacing these mismatches at settings-apply time avoids silent
    /// misbehavior on every affected request.
    ///
    /// Previously this emitted one notification per pair, which floods the
    /// editor log on `didChangeConfiguration` reloads for workspaces with
    /// many bridge entries.
    fn misconfigured_settings_warnings(settings: &WorkspaceSettings) -> Vec<String> {
        let mut warnings = Vec::new();
        let pairs = bridge_context::concatenated_formatting_pairs(settings);
        if let Some(msg) = bridge_context::format_concatenated_formatting_warning(&pairs) {
            warnings.push(msg);
        }
        let unspawnable = bridge_context::unspawnable_language_servers(settings);
        if let Some(msg) = bridge_context::format_unspawnable_servers_warning(&unspawnable) {
            warnings.push(msg);
        }
        let bypassed = bridge_context::bypassed_force_start_servers(settings);
        if let Some(msg) = bridge_context::format_bypassed_force_start_warning(&bypassed) {
            warnings.push(msg);
        }
        warnings
    }

    async fn warn_on_misconfigured_settings(&self, warnings: &[String]) {
        for warning in warnings {
            self.notifier().log_warning(warning).await;
        }
    }

    pub(super) fn parse_coordinator(&self) -> coordinator::ParseCoordinator {
        coordinator::ParseCoordinator::new(self)
    }

    pub(super) fn document_language(&self, uri: &Url) -> Option<String> {
        detect_document_language(&self.language, &self.documents, uri)
    }

    pub(super) fn bridge_configs_for_injection_language(
        &self,
        host_language: &str,
        injection_language: &str,
    ) -> Vec<ResolvedServerConfig> {
        bridge_configs_for_injection_language(
            &self.bridge,
            &self.settings_manager,
            host_language,
            injection_language,
        )
    }

    pub(super) fn install_coordinator(&self) -> coordinator::InstallCoordinator {
        coordinator::InstallCoordinator::new(self)
    }

    pub(super) fn injection_coordinator(&self) -> coordinator::InjectionCoordinator {
        coordinator::InjectionCoordinator::new(self)
    }

    pub(super) fn diagnostic_scheduler(&self) -> coordinator::DiagnosticScheduler {
        coordinator::DiagnosticScheduler::new(self)
    }

    /// Schedule the **off-ingress** (re)parse of `uri` after a `did_change` applied
    /// the edit and made the current tree stale (per-document-parse-scheduler ADR). The parse runs
    /// in a spawned loop off the writer ticket, so `did_change` returns without
    /// waiting on it; the [`ParseScheduler`](parse_scheduler::ParseScheduler)
    /// coalesces a burst of edits into a single follow-up reparse over the latest
    /// text. The loop reparses, then runs the tree-dependent downstream work
    /// (injected-language processing + bridge `didChange` forwarding, then the
    /// diagnostic geometry re-merge), then loops if another edit arrived.
    ///
    /// Resurrection-safe with no teardown: the parse's non-inserting `install_parse` no-ops
    /// once a `didClose` removed the document, so a `Close` needs no actor
    /// coordination.
    pub(crate) fn schedule_reparse(&self, uri: Url, ticket: Option<u64>) {
        if !self.parse_scheduler.schedule(&uri, ticket) {
            // A parse loop is already running for this document; it has been
            // marked dirty and will reparse the latest text when it finishes.
            return;
        }

        let parse = self.parse_coordinator();
        let injection = self.injection_coordinator();
        let publisher = DiagnosticPublisher::new(self);
        let diagnostic_scheduler = self.diagnostic_scheduler();
        let diagnostics = std::sync::Arc::clone(&self.diagnostics);
        let documents = std::sync::Arc::clone(&self.documents);
        let scheduler = std::sync::Arc::clone(&self.parse_scheduler);
        let shutdown = self.shutdown_token.clone();

        tokio::spawn(async move {
            // If the loop panics in its glue (the parse work-unit is already
            // panic-isolated by the compute pool), this guard clears the stuck
            // `parsing` entry on unwind so the next edit re-spawns rather than the
            // document wedging tree-less forever.
            let mut guard = parse_scheduler::ParseLoopGuard::new(
                std::sync::Arc::clone(&scheduler),
                uri.clone(),
            );

            // Stop the loop and clear the scheduler entry so a later edit re-spawns
            // (leaving the entry at `parsing: true` would wedge the URI — the same
            // failure the panic guard prevents). Used by the shutdown and
            // closed-document early exits, which bypass the normal `finish()`.
            let stop = |scheduler: &parse_scheduler::ParseScheduler,
                        guard: &mut parse_scheduler::ParseLoopGuard| {
                scheduler.clear(&uri);
                guard.disarm();
            };

            loop {
                // Stop promptly on server shutdown rather than running another
                // parse + injection/bridge round into a tearing-down bridge.
                if shutdown.is_cancelled() {
                    stop(&scheduler, &mut guard);
                    break;
                }

                // Start the pass: clear `dirty` and take the latest ticket, so an
                // edit folded into this text doesn't trigger a redundant reparse and
                // a later edit still loops. (`flatten`: outer = entry present, inner
                // = the ticket.)
                let ticket = scheduler.start_pass(&uri).flatten();
                parse.reparse_latest(&uri, ticket).await;

                // If the document was closed during the parse, skip ALL downstream
                // work: process_injections / republish on a gone URI could re-publish
                // diagnostics that `didClose` just cleared (resurrecting them in the
                // editor) and act on removed state.
                if documents.get(&uri).is_none() {
                    stop(&scheduler, &mut guard);
                    break;
                }

                // Re-check shutdown after the (awaited) parse and BEFORE the
                // downstream work: shutdown could have been requested while parsing,
                // and process_injections can spawn fresh eager bridge connections
                // that would escape `shutdown_all`'s snapshot.
                if shutdown.is_cancelled() {
                    stop(&scheduler, &mut guard);
                    break;
                }

                // Tree-dependent downstream, in the order did_change ran it inline:
                // injected-language processing + forwarding, then geometry re-merge
                // (which re-anchors region push slots against the now-current
                // injection geometry).
                injection.process_injections(&uri, true).await;
                // This gate is the geometry-deferral's retry backstop —
                // `republish`'s `needs_geometry` is the same shared predicate
                // (`has_live_region_slots`), so a deferred publish always has
                // this retry (diagnostic_publisher.rs).
                if diagnostics.has_region_slots(&uri) {
                    publisher.republish(&uri).await;
                }
                // Degraded-pull recovery: a pull answered while THIS parse was
                // pending couldn't fold the region slots and skipped
                // `mark_served` — and no later event re-nudges a pull-first
                // client until the next push. The per-host debt (recorded by
                // that pull, consumed here exactly once) keys the recovery, so
                // an ordinary edit cycle — or an unrelated host being dirty —
                // never turns a parse pass into a refresh trigger. FORCED past
                // the coverage gate (still single-flighted): the debt proves
                // the client holds a non-covering answer, which the
                // version-based gate cannot see — an edit-race degradation
                // leaves served == current, so a gated request would be
                // suppressed while the client displays the region-less set.
                if diagnostics.take_degraded_pull(&uri) {
                    publisher.request_pull_diagnostic_refresh(true);
                }

                // Schedule the debounced diagnostic HERE, after the reparse published
                // a current tree — NOT in the did_change handler, where the tree has
                // just gone stale. `prepare_diagnostic_snapshot` returns `None` without
                // a tree (`Document::snapshot()` requires one), and a `None` snapshot
                // makes the debounce a no-op — skipping the on-edit host re-sync
                // (#431) that keeps a push-only `_self` host server's diagnostics
                // following edits. Running it post-parse captures a snapshot with the
                // fresh tree; the debounce coalesces across loop iterations.
                diagnostic_scheduler.schedule_debounced_diagnostic(uri.clone());

                if !scheduler.finish(&uri) {
                    // Normal exit: finish() removed the entry.
                    guard.disarm();
                    break;
                }
            }
        });
    }
}

impl LanguageServer for Kakehashi {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        self.initialize_impl(params).await
    }

    async fn initialized(&self, params: InitializedParams) {
        self.initialized_impl(params).await
    }

    async fn shutdown(&self) -> Result<()> {
        self.shutdown_impl().await
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        self.did_open_impl(params).await
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.did_close_impl(params).await
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        self.did_change_impl(params).await
    }

    async fn will_save(&self, params: WillSaveTextDocumentParams) {
        self.will_save_impl(params).await
    }

    async fn will_save_wait_until(
        &self,
        params: WillSaveTextDocumentParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        self.will_save_wait_until_impl(params).await
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        self.did_save_impl(params).await
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        self.did_change_configuration_impl(params).await
    }

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        self.did_change_workspace_folders_impl(params).await
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        self.semantic_tokens_full_impl(params).await
    }

    async fn semantic_tokens_full_delta(
        &self,
        params: SemanticTokensDeltaParams,
    ) -> Result<Option<SemanticTokensFullDeltaResult>> {
        self.semantic_tokens_full_delta_impl(params).await
    }

    async fn semantic_tokens_range(
        &self,
        params: SemanticTokensRangeParams,
    ) -> Result<Option<SemanticTokensRangeResult>> {
        self.semantic_tokens_range_impl(params).await
    }

    async fn selection_range(
        &self,
        params: SelectionRangeParams,
    ) -> Result<Option<Vec<SelectionRange>>> {
        self.selection_range_impl(params).await
    }

    async fn goto_declaration(
        &self,
        params: GotoDeclarationParams,
    ) -> Result<Option<GotoDeclarationResponse>> {
        self.goto_declaration_impl(params).await
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        self.goto_definition_impl(params).await
    }

    async fn goto_type_definition(
        &self,
        params: GotoTypeDefinitionParams,
    ) -> Result<Option<GotoTypeDefinitionResponse>> {
        self.goto_type_definition_impl(params).await
    }

    async fn goto_implementation(
        &self,
        params: GotoImplementationParams,
    ) -> Result<Option<GotoImplementationResponse>> {
        self.goto_implementation_impl(params).await
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        self.hover_impl(params).await
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        self.completion_impl(params).await
    }

    async fn completion_resolve(&self, params: CompletionItem) -> Result<CompletionItem> {
        self.completion_resolve_impl(params).await
    }

    async fn signature_help(&self, params: SignatureHelpParams) -> Result<Option<SignatureHelp>> {
        self.signature_help_impl(params).await
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        self.references_impl(params).await
    }

    async fn prepare_call_hierarchy(
        &self,
        params: CallHierarchyPrepareParams,
    ) -> Result<Option<Vec<CallHierarchyItem>>> {
        self.prepare_call_hierarchy_impl(params).await
    }

    async fn incoming_calls(
        &self,
        params: CallHierarchyIncomingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyIncomingCall>>> {
        self.call_hierarchy_incoming_impl(params).await
    }

    async fn outgoing_calls(
        &self,
        params: CallHierarchyOutgoingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyOutgoingCall>>> {
        self.call_hierarchy_outgoing_impl(params).await
    }

    async fn prepare_type_hierarchy(
        &self,
        params: TypeHierarchyPrepareParams,
    ) -> Result<Option<Vec<TypeHierarchyItem>>> {
        self.prepare_type_hierarchy_impl(params).await
    }

    async fn supertypes(
        &self,
        params: TypeHierarchySupertypesParams,
    ) -> Result<Option<Vec<TypeHierarchyItem>>> {
        self.type_hierarchy_supertypes_impl(params).await
    }

    async fn subtypes(
        &self,
        params: TypeHierarchySubtypesParams,
    ) -> Result<Option<Vec<TypeHierarchyItem>>> {
        self.type_hierarchy_subtypes_impl(params).await
    }

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        self.document_highlight_impl(params).await
    }

    async fn document_link(&self, params: DocumentLinkParams) -> Result<Option<Vec<DocumentLink>>> {
        self.document_link_impl(params).await
    }

    async fn document_link_resolve(&self, params: DocumentLink) -> Result<DocumentLink> {
        self.document_link_resolve_impl(params).await
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        self.code_lens_impl(params).await
    }

    async fn code_lens_resolve(&self, params: CodeLens) -> Result<CodeLens> {
        self.code_lens_resolve_impl(params).await
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        self.document_symbol_impl(params).await
    }

    async fn folding_range(&self, params: FoldingRangeParams) -> Result<Option<Vec<FoldingRange>>> {
        self.folding_range_impl(params).await
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        self.rename_impl(params).await
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        self.code_action_impl(params).await
    }

    async fn code_action_resolve(&self, params: CodeAction) -> Result<CodeAction> {
        self.code_action_resolve_impl(params).await
    }

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        self.execute_command_impl(params).await
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        self.formatting_impl(params).await
    }

    async fn range_formatting(
        &self,
        params: DocumentRangeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        self.range_formatting_impl(params).await
    }

    async fn on_type_formatting(
        &self,
        params: DocumentOnTypeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        self.on_type_formatting_impl(params).await
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        self.prepare_rename_impl(params).await
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        self.inlay_hint_impl(params).await
    }

    async fn inlay_hint_resolve(&self, params: InlayHint) -> Result<InlayHint> {
        self.inlay_hint_resolve_impl(params).await
    }

    async fn linked_editing_range(
        &self,
        params: LinkedEditingRangeParams,
    ) -> Result<Option<LinkedEditingRanges>> {
        self.linked_editing_range_impl(params).await
    }

    async fn document_color(&self, params: DocumentColorParams) -> Result<Vec<ColorInformation>> {
        self.document_color_impl(params).await
    }

    async fn color_presentation(
        &self,
        params: ColorPresentationParams,
    ) -> Result<Vec<ColorPresentation>> {
        self.color_presentation_impl(params).await
    }

    async fn moniker(&self, params: MonikerParams) -> Result<Option<Vec<Moniker>>> {
        self.moniker_impl(params).await
    }

    async fn diagnostic(
        &self,
        params: DocumentDiagnosticParams,
    ) -> Result<DocumentDiagnosticReportResult> {
        self.diagnostic_impl(params).await
    }
}

#[cfg(test)]
mod discovery_lifecycle_tests;

#[cfg(test)]
mod request_order_tests;

#[cfg(test)]
mod settings_reload_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::auto_install::InstallingLanguagesExt;

    // Note: Wildcard config resolution tests are in src/config.rs
    // Note: apply_content_changes_with_edits tests are in src/lsp/text_sync.rs

    /// Applying settings is what starts a `forceStart` server — there is no
    /// other trigger for one, and a server with `languages = []` has no
    /// document path that could stand in.
    ///
    /// Worth a test at this level rather than only on the coordinator: the
    /// coordinator's own tests call `force_start_servers` directly, so
    /// deleting the call from the reload transaction leaves every one of them
    /// green while the feature stops working entirely.
    #[tokio::test]
    async fn applying_settings_starts_a_force_start_server() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let server = service.inner();

        let mut settings = WorkspaceSettings::default();
        settings.language_servers.insert(
            "policy-server".to_string(),
            crate::config::settings::BridgeServerConfig {
                cmd: Some(vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "cat > /dev/null".to_string(),
                ]),
                languages: Some(Vec::new()),
                force_start: Some(true),
                ..Default::default()
            },
        );

        server
            .apply_raw_settings(RawWorkspaceSettings::default(), settings)
            .await;

        // The acquire is detached and inserts its handle before the handshake
        // this server never answers, so the observable event is the insertion.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let started = server.bridge.pool().connection_count().await;
            if started > 0 {
                break;
            }
            assert!(
                std::time::Instant::now() <= deadline,
                "the settings application never started the forceStart server"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// A reload retires an old detached warm-up before propagation walks the
    /// pool. If the retirement moved after propagation, the paused old acquire
    /// would be admitted in that gap and resurrect a server removed by the
    /// reload.
    #[tokio::test]
    async fn settings_reload_supersedes_warmups_before_propagation() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let server = service.inner();
        let control = std::sync::Arc::new(crate::lsp::bridge::coordinator::ForceStartTestControl {
            before_admission: std::sync::Arc::new(tokio::sync::Notify::new()),
            release_admission: std::sync::Arc::new(tokio::sync::Notify::new()),
            admission_finished: std::sync::Arc::new(tokio::sync::Notify::new()),
            pause_propagation: std::sync::atomic::AtomicBool::new(false),
            after_propagation: std::sync::Arc::new(tokio::sync::Notify::new()),
            release_propagation: std::sync::Arc::new(tokio::sync::Notify::new()),
        });
        server
            .bridge
            .set_force_start_test_control(std::sync::Arc::clone(&control));

        let mut old_settings = WorkspaceSettings::default();
        old_settings.language_servers.insert(
            "policy-server".to_string(),
            crate::config::settings::BridgeServerConfig {
                cmd: Some(vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "cat > /dev/null".to_string(),
                ]),
                languages: Some(Vec::new()),
                force_start: Some(true),
                ..Default::default()
            },
        );
        server
            .apply_raw_settings(RawWorkspaceSettings::default(), old_settings)
            .await;
        control.before_admission.notified().await;

        control
            .pause_propagation
            .store(true, std::sync::atomic::Ordering::Release);
        let reload = server.apply_raw_settings(
            RawWorkspaceSettings::default(),
            WorkspaceSettings::default(),
        );
        tokio::pin!(reload);
        tokio::select! {
            _ = control.after_propagation.notified() => {}
            _ = &mut reload => panic!("reload reached forceStart before propagation was released"),
        }

        control.release_admission.notify_one();
        control.admission_finished.notified().await;
        assert_eq!(server.bridge.pool().connection_count().await, 0);

        control.release_propagation.notify_one();
        reload.await;
    }

    #[tokio::test]
    async fn settings_reload_discards_available_document_parsers() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        service
            .inner()
            .parser_pool
            .lock()
            .unwrap()
            .release("stale".to_string(), tree_sitter::Parser::new());

        service
            .inner()
            .apply_raw_settings(
                RawWorkspaceSettings::default(),
                WorkspaceSettings::default(),
            )
            .await;

        assert!(
            service
                .inner()
                .parser_pool
                .lock()
                .unwrap()
                .acquire("stale")
                .is_none(),
            "settings reload must not reuse a parser configured before the reload"
        );
    }

    #[tokio::test]
    async fn parser_released_after_settings_reload_is_discarded() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let (parser, generation) = {
            let mut pool = service.inner().parser_pool.lock().unwrap();
            pool.release("stale".to_string(), tree_sitter::Parser::new());
            match pool.acquire_versioned("stale") {
                crate::language::parser_pool::ParserCheckout::Acquired(parser, generation) => {
                    (parser, generation)
                }
                _ => panic!("precondition: stale parser is available"),
            }
        };

        service
            .inner()
            .apply_raw_settings(
                RawWorkspaceSettings::default(),
                WorkspaceSettings::default(),
            )
            .await;
        let parser_is_current = service
            .inner()
            .parser_pool
            .lock()
            .unwrap()
            .release_versioned("stale".to_string(), parser, generation)
            .is_ok();

        assert!(
            !parser_is_current,
            "a parse from the previous pool generation must not publish its result"
        );

        assert!(
            service
                .inner()
                .parser_pool
                .lock()
                .unwrap()
                .acquire("stale")
                .is_none(),
            "a parser checked out before reload must not re-enter the new pool generation"
        );
    }

    #[tokio::test]
    async fn parse_retries_after_parser_generation_changes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        service
            .inner()
            .parser_pool
            .lock()
            .unwrap()
            .release("test".to_string(), tree_sitter::Parser::new());
        let parser_pool = std::sync::Arc::clone(&service.inner().parser_pool);
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls_for_parse = std::sync::Arc::clone(&calls);

        let parsed = service
            .inner()
            .parse_coordinator()
            .parse_with_pool(
                "test",
                &url::Url::parse("file:///reload-race.test").unwrap(),
                0,
                None,
                move |parser, _deadline, generation_retry, _cancel| {
                    let call = calls_for_parse.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(generation_retry, call != 0);
                    if call == 0 {
                        let mut pool = parser_pool.lock().unwrap();
                        pool.begin_reload();
                        pool.finish_reload();
                        pool.release("test".to_string(), tree_sitter::Parser::new());
                    }
                    (parser, Some(call + 1))
                },
            )
            .await;

        assert_eq!(parsed, Some(2), "only the current-generation parse lands");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn parser_checkout_is_rejected_throughout_reload() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let mut pool = service.inner().parser_pool.lock().unwrap();
        pool.release("test".to_string(), tree_sitter::Parser::new());

        pool.begin_reload();
        pool.begin_reload();
        assert!(
            matches!(
                pool.acquire_versioned("test"),
                crate::language::parser_pool::ParserCheckout::Reloading
            ),
            "no parser checkout may start inside the reload window"
        );
        pool.finish_reload();
        assert!(
            matches!(
                pool.acquire_versioned("test"),
                crate::language::parser_pool::ParserCheckout::Reloading
            ),
            "one reload finishing must not close an overlapping reload window"
        );
        pool.finish_reload();
        pool.release("test".to_string(), tree_sitter::Parser::new());
        assert!(matches!(
            pool.acquire_versioned("test"),
            crate::language::parser_pool::ParserCheckout::Acquired(_, _)
        ));
    }

    #[test]
    fn parser_reload_guard_finishes_reload_during_unwind() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        let parser_pool = &service.inner().parser_pool;
        let unwind = std::panic::catch_unwind(|| {
            let _reload = ParserReloadGuard::begin(parser_pool);
            panic!("simulate reload failure");
        });

        assert!(unwind.is_err());
        assert!(!matches!(
            parser_pool.lock().unwrap().acquire_versioned("test"),
            crate::language::parser_pool::ParserCheckout::Reloading
        ));
    }

    #[tokio::test]
    async fn parse_gives_up_when_reload_never_finishes() {
        let (service, _socket) = tower_lsp_server::LspService::new(Kakehashi::new);
        service.inner().parser_pool.lock().unwrap().begin_reload();

        let parsed = service
            .inner()
            .parse_coordinator()
            .parse_with_pool(
                "test",
                &url::Url::parse("file:///stuck-reload.test").unwrap(),
                0,
                None,
                |parser, _deadline, _generation_retry, _cancel| (parser, Some(1)),
            )
            .await;

        service.inner().parser_pool.lock().unwrap().finish_reload();
        assert_eq!(parsed, None);
    }

    #[test]
    fn test_check_injected_languages_identifies_missing_parsers() {
        // Test that check_injected_languages_auto_install correctly identifies
        // which injected languages need auto-installation (parsers not loaded).
        //
        // The function should:
        // 1. Get injected languages from resolve_injection_data()
        // 2. For each language, call ensure_language_loaded() to check if parser exists
        // 3. If parser is NOT loaded AND autoInstall is enabled, trigger maybe_auto_install_language()
        // 4. Skip languages that are already loaded or already being installed
        //
        // This test verifies the logic by checking what languages would be identified
        // as needing installation based on ensure_language_loaded() results.

        use crate::language::LanguageCoordinator;

        // Create a LanguageCoordinator to test ensure_language_loaded behavior
        let coordinator = LanguageCoordinator::new();

        // Test that ensure_language_loaded returns false for unknown languages
        // These are the languages that should trigger auto-install
        let unknown_langs = vec!["lua", "python", "rust"];
        for lang in &unknown_langs {
            let result = coordinator.ensure_language_loaded(lang);
            // Without any language configured, ensure_language_loaded should fail
            assert!(
                !result.success,
                "Expected ensure_language_loaded to fail for unconfigured language '{}'",
                lang
            );
        }

        // This verifies the core logic: if ensure_language_loaded().success is false,
        // the language should be a candidate for auto-installation.

        // The check_injected_languages_auto_install method uses this pattern:
        // 1. let injections = self.resolve_injection_data(uri);
        // 2. let languages = derive unique set from injections;
        // 3. for lang in languages {
        //        let load_result = self.language.ensure_language_loaded(&lang);
        //        if !load_result.success {
        //            self.maybe_auto_install_language(&lang, uri, text).await;
        //        }
        //    }

        // Verify that InstallingLanguages tracker would prevent duplicate installs
        let tracker = InstallingLanguages::new();
        assert!(tracker.try_start_install("lua"));
        assert!(!tracker.try_start_install("lua")); // Second attempt fails
        tracker.finish_install("lua");
        assert!(tracker.try_start_install("lua")); // After finish, can start again
    }

    // Note: Large integration tests for auto-install are in tests/test_auto_install_integration.rs
}
