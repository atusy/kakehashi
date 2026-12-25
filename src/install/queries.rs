//! Query file downloading from nvim-treesitter repository.

use crate::language::query_modeline::{InheritedLanguage, parse_modeline};
use path_clean::PathClean;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::http::agent_with_timeout;
#[cfg(test)]
use super::http::agent_with_timeout_allowing_http;

/// Base URL for nvim-treesitter query files on GitHub (main branch).
/// Note: In the main branch, queries are under runtime/queries instead of queries.
pub(crate) const NVIM_TREESITTER_QUERIES_URL: &str =
    "https://raw.githubusercontent.com/nvim-treesitter/nvim-treesitter/main/runtime/queries";

/// Query file types to download.
const QUERY_FILES: &[&str] = &["highlights.scm", "injections.scm"];

/// HTTP timeout for query file downloads; keeps installs bounded when a
/// response stalls (query files are small text files, so 60s is generous).
const QUERY_HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const QUERY_INSTALL_COMPLETE_MARKER: &str = ".kakehashi-install-complete";
const QUERY_BACKUP_OWNERSHIP_MARKER: &str = ".kakehashi-backup";
const QUERY_UNINSTALL_TOMBSTONE_SUFFIX: &str = ".uninstalled";
/// Suffix of the per-language lock that orders a whole install against a whole
/// uninstall. Distinct from the per-directory replace lock (`.replace.lock`).
const LANGUAGE_LOCK_SUFFIX: &str = ".language.lock";

static QUERY_TMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Error types for query installation.
#[derive(Debug)]
pub enum QueryInstallError {
    /// The language is not supported (queries don't exist in nvim-treesitter).
    LanguageNotSupported(String),
    /// The language name is not a valid path/URL segment (see
    /// [`is_safe_language_name`]) — invalid input, not a missing upstream.
    InvalidLanguageName(String),
    /// HTTP request failed.
    HttpError(String),
    /// HTTP response returned a structured non-success status code.
    HttpStatus { code: u16, url: String },
    /// Plain HTTP was rejected by the production HTTPS-only policy.
    HttpsOnly { url: String },
    /// File system operation failed.
    IoError(std::io::Error),
    /// Queries already exist and --force not specified.
    AlreadyExists(PathBuf),
    /// A dependency disappeared or its query declarations changed after staging.
    /// Not an upstream problem: retry using the new dependency graph.
    DependencyChanged(String),
    /// Publishing moved the live queries aside and could not put anything back:
    /// the language has no queries, and the previous ones are in `backup`.
    PreviousQueriesStranded {
        language: String,
        backup: PathBuf,
        reason: String,
    },
}

impl std::fmt::Display for QueryInstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LanguageNotSupported(lang) => {
                write!(
                    f,
                    "Language '{}' is not supported or queries not found in nvim-treesitter",
                    lang
                )
            }
            Self::InvalidLanguageName(lang) => {
                write!(
                    f,
                    "Invalid language name '{}' (allowed: lowercase ASCII letters, digits, underscore)",
                    lang
                )
            }
            Self::HttpError(msg) => write!(f, "HTTP error: {}", msg),
            Self::HttpStatus { code, url } => write!(f, "HTTP {} for {}", code, url),
            Self::HttpsOnly { url } => write!(f, "HTTPS-only policy rejected {}", url),
            Self::IoError(e) => write!(f, "IO error: {}", e),
            Self::AlreadyExists(path) => {
                write!(
                    f,
                    "Queries already exist at {}. Use --force to overwrite.",
                    path.display()
                )
            }
            Self::DependencyChanged(language) => {
                write!(
                    f,
                    "Query dependencies for '{}' changed or became unreadable while it was being \
                     installed; retry the installation",
                    language
                )
            }
            Self::PreviousQueriesStranded {
                language,
                backup,
                reason,
            } => {
                write!(
                    f,
                    "'{}' now has no queries: {}. The previous ones are kept at {}.",
                    language,
                    reason,
                    backup.display()
                )
            }
        }
    }
}

impl std::error::Error for QueryInstallError {}

impl From<std::io::Error> for QueryInstallError {
    fn from(e: std::io::Error) -> Self {
        Self::IoError(e)
    }
}

/// Result of installing queries for a language.
pub struct QueryInstallResult {
    /// The language that was installed.
    pub language: String,
    /// Path where queries were installed.
    pub install_path: PathBuf,
    /// List of files that were downloaded.
    pub files_downloaded: Vec<String>,
}

pub use crate::language::query_modeline::is_safe_language_name;

fn validate_safe_language_name(language: &str) -> Result<(), QueryInstallError> {
    if is_safe_language_name(language) {
        Ok(())
    } else {
        Err(QueryInstallError::InvalidLanguageName(
            language.escape_default().to_string(),
        ))
    }
}

/// Languages an installed query directory inherits, across the kinds the
/// installer manages (`QUERY_FILES`).
///
/// Each kind resolves its own `; inherits:` chain when it loads, and a parent it
/// names that no search path has makes that load fail outright — so
/// injections.scm's parents matter exactly as much as highlights.scm's. A
/// kind the installer does not fetch (bindings, captures kinds) resolves its
/// parents the same way, but only from files the user placed on a search
/// path; nothing here can install those.
fn inherited_languages_on_disk(queries_dir: &Path) -> Option<Vec<InheritedLanguage>> {
    inherited_languages_in(queries_dir, UnreadableQuery::Undetermined, None)
}

/// Whether `file` resolves into `managed_root`, the canonical managed
/// directory of the language being read: through any link, it is then that
/// language's managed copy, never a runtime source. A link to another
/// language's managed file is left alone; the loader reads it as this
/// language's query.
fn resolves_into(file: &Path, managed_root: Option<&Path>) -> bool {
    managed_root.is_some_and(|root| fs::canonicalize(file).is_ok_and(|file| file.starts_with(root)))
}

/// What an unreadable query file means for the dependency set.
#[derive(Clone, Copy)]
enum UnreadableQuery {
    /// A managed copy: the chain cannot be determined, so it is not complete.
    Undetermined,
    /// A user's runtime file: the loader fails only that kind, and no install
    /// repairs it, so it declares nothing here.
    Skipped,
}

/// `managed_root`, the language's canonical managed directory, is given when
/// reading a runtime directory: files resolving into it are skipped as
/// managed copies.
fn inherited_languages_in(
    queries_dir: &Path,
    unreadable: UnreadableQuery,
    managed_root: Option<&Path>,
) -> Option<Vec<InheritedLanguage>> {
    let mut parents: Vec<InheritedLanguage> = Vec::new();
    for query_file in QUERY_FILES {
        let path = queries_dir.join(query_file);
        if resolves_into(&path, managed_root) {
            continue;
        }
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            // A kind this language does not have — but only when there is no
            // entry at all. The loader probes with `symlink_metadata` and
            // counts a dangling symlink as a present, broken hit that fails
            // the load; calling the chain complete over it would leave the
            // user with a language nothing will install and nothing can load.
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && fs::symlink_metadata(&path).is_err() =>
            {
                continue;
            }
            // A kind it has but that cannot be read. For a managed copy,
            // answering "no parents" would let a caller call the chain complete
            // on a file it never saw, so say the chain cannot be determined.
            Err(_) if matches!(unreadable, UnreadableQuery::Undetermined) => return None,
            // Debug, not warn: the probe runs on every open, and the loader
            // already reports the kind this file breaks.
            Err(e) => {
                log::debug!(
                    target: "kakehashi::install",
                    "Ignoring unreadable runtime query {:?} while collecting dependencies: {e}",
                    path
                );
                continue;
            }
        };
        for parent in parse_modeline(&content).inherits {
            match parents.iter_mut().find(|p| p.name == parent.name) {
                // Required by one kind, required for the language.
                Some(known) => known.optional &= parent.optional,
                None => parents.push(parent),
            }
        }
    }
    Some(parents)
}

/// Include configured runtime files as dependency declarations. The loader reads
/// modelines from every hit (including shadowed plain files), so scan all hits.
/// Download destinations remain under the data directory; these paths are read-only.
/// Only the managed copy must be readable: an unreadable runtime file is skipped.
fn inherited_languages_with_search_paths(
    queries_dir: &Path,
    language: &str,
    search_paths: &[PathBuf],
) -> Option<Vec<InheritedLanguage>> {
    inherited_languages_replacing(queries_dir, queries_dir, language, search_paths)
}

/// [`inherited_languages_with_search_paths`] for `queries_dir` standing in for
/// the live copy at `managed`, as a staged replacement does. A runtime path
/// reaching the live copy, directly or through a link, would otherwise feed
/// the replacement the declarations it is replacing.
fn inherited_languages_replacing(
    queries_dir: &Path,
    managed: &Path,
    language: &str,
    search_paths: &[PathBuf],
) -> Option<Vec<InheritedLanguage>> {
    let mut parents = inherited_languages_on_disk(queries_dir)?;
    let managed_root = fs::canonicalize(managed).ok();
    for base in search_paths {
        let directory = base.join("queries").join(language).clean();
        if same_directory(&directory, queries_dir) || same_directory(&directory, managed) {
            continue;
        }
        for parent in inherited_languages_in(
            &directory,
            UnreadableQuery::Skipped,
            managed_root.as_deref(),
        )? {
            match parents.iter_mut().find(|known| known.name == parent.name) {
                Some(known) => known.optional &= parent.optional,
                None => parents.push(parent),
            }
        }
    }
    Some(parents)
}

/// The configured search paths as dependency sources: normalized the way the
/// loader folds them, and without any that resolve to the data directory,
/// whose copies are read as managed ones rather than as runtime files.
fn runtime_search_paths(data_dir: &Path, search_paths: &[PathBuf]) -> Vec<PathBuf> {
    let data_dir = data_dir.clean();
    let managed_queries = data_dir.join("queries");
    search_paths
        .iter()
        .map(|path| path.clean())
        // A root aliasing the data directory, or one whose `queries` does.
        .filter(|path| {
            !same_directory(path, &data_dir)
                && !same_directory(&path.join("queries"), &managed_queries)
        })
        .collect()
}

/// Whether two paths name the same directory, through symlinks too.
fn same_directory(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (fs::canonicalize(a), fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// Whether a search path outside the data directory supplies `language` as an
/// inherited parent: a readable base (not `extends`) `highlights.scm` there is
/// what the loader resolves the parent from, so no managed copy is needed.
///
/// An overlay alone does not count: the loader would load it without the base
/// the child expects, so the base still has to be installed. `highlights.scm`
/// stands for the language as it does in [`query_install_is_complete`]; the
/// installer's per-language union does not resolve each kind separately.
fn provided_outside_data_dir(
    queries_parent: &Path,
    language: &str,
    search_paths: &[PathBuf],
) -> bool {
    let managed = queries_parent.join(language).clean();
    // A managed base of any kind, even an empty leftover, is what the loader
    // takes first when the data directory precedes the runtime path; only
    // with none at all is the runtime base the one it reads.
    if fs::symlink_metadata(managed.join("highlights.scm")).is_ok() {
        return false;
    }
    let managed_root = fs::canonicalize(&managed).ok();
    search_paths.iter().any(|base| {
        let directory = base.join("queries").join(language).clean();
        let highlights = directory.join("highlights.scm");
        // Compared by identity: a link to the managed copy, of the directory
        // or of the file, is not another source.
        !same_directory(&directory, &managed)
            && !resolves_into(&highlights, managed_root.as_deref())
            && fs::read_to_string(&highlights).is_ok_and(|content| {
                let modeline = parse_modeline(&content);
                // Reached as a parent, so an optional self-name is skipped as
                // the loader skips it, and does not mark an overlay.
                !modeline.extends
                    && !modeline
                        .inherits
                        .iter()
                        .any(|parent| !parent.optional && parent.name == language)
            })
    })
}

/// The parents a language actually needs on disk, given how it is reached.
///
/// The loader inherits an optional parent, `(cpp)`, only when the file is
/// loaded for its own language; a language reached as another's parent skips
/// its optional parents, so a chain stops there. The installer asks the same
/// question the same way, or it would fetch and lock a grandparent the loader
/// never looks for — and call a chain incomplete over a language the loader
/// would load.
///
/// One coarsening remains: the loader resolves each kind's chain on its own,
/// while the installer works per language, on the union of its kinds. A
/// parent one kind names bare and another in parentheses is required here
/// whenever either kind would need it — a superset of what any one kind
/// loads, never less.
fn required_parents(
    parents: Vec<InheritedLanguage>,
    is_included: bool,
) -> impl Iterator<Item = String> {
    parents
        .into_iter()
        .filter(move |parent| !(parent.optional && is_included))
        .map(|parent| parent.name)
}

/// Hold every language in an inheritance chain still, and report
/// whether the chain is complete: every language installed, or, for an
/// inherited parent with no complete managed copy, provided as a base query by
/// a search path outside the data directory.
///
/// `Some(guards)` means the managed chain is complete and protected from
/// install/uninstall while the guards live, so a caller can also read its parser.
/// External runtime files are observed but not locked; user edits may change
/// their declarations after this check. `None` means a language in the chain
/// is missing, or one of them is held by an install (staging or publishing, so
/// its queries can still change or be rolled back) or an uninstall, or the
/// name is not one that could be installed.
///
/// Locks are taken with [`try_lock_language`], so this never waits: it runs on
/// the LSP's async path, and there "someone is publishing, look again later" is
/// as useful as an answer as blocking for one. Because nothing waits, taking
/// them in discovery order cannot deadlock.
pub(crate) fn lock_complete_chain(
    data_dir: &Path,
    language: &str,
    search_paths: &[PathBuf],
) -> Option<Vec<LanguageLock>> {
    match probe_chain(data_dir, language, search_paths) {
        ChainProbe::Complete(guards) => Some(guards),
        ChainProbe::Incomplete | ChainProbe::Busy => None,
    }
}

/// What [`probe_chain`] found for an inheritance chain.
pub(crate) enum ChainProbe {
    /// Every language is installed or provided by a search path; the guards
    /// keep installs from replacing any of them while they live.
    Complete(Vec<LanguageLock>),
    /// A language is missing, unreadable, or not installable by name.
    Incomplete,
    /// A language's lock is held exclusively by an install (staging or
    /// publishing it) or an uninstall, so the chain cannot be judged right
    /// now. Other probes never cause this.
    Busy,
}

/// [`lock_complete_chain`], telling a held lock apart from a missing language.
/// The walk stops at the first language that fails, so a chain reported busy
/// may also turn out incomplete once the lock is released.
pub(crate) fn probe_chain(data_dir: &Path, language: &str, search_paths: &[PathBuf]) -> ChainProbe {
    fn walk(
        data_dir: &Path,
        language: &str,
        is_included: bool,
        search_paths: &[PathBuf],
        seen: &mut Vec<String>,
        guards: &mut Vec<LanguageLock>,
        busy: &mut bool,
    ) -> bool {
        // A language already on the path — a file naming its own language
        // (read as `extends`), or an A↔B cycle for the loader to report — is
        // not a reason to call the install incomplete and re-download forever.
        if seen.iter().any(|visited| visited == language) {
            return true;
        }
        seen.push(language.to_string());
        let queries_dir = data_dir.join("queries").join(language);
        // Locked before anything is read, a provided parent included: a
        // forced install of it removes its managed copy between two renames,
        // and that transient absence must read as busy, not as "provided".
        match try_lock_language(data_dir, language) {
            LanguageLockProbe::Idle(guard) => guards.push(guard),
            // Nothing can publish into a data directory nothing can write, so
            // what is there is settled without a guard to prove it.
            LanguageLockProbe::Unlockable => {}
            LanguageLockProbe::Busy => {
                *busy = true;
                return false;
            }
            LanguageLockProbe::UnusableName | LanguageLockProbe::Unavailable => return false,
        }
        // A parent the loader resolves from a search path needs no managed
        // copy; its own declarations are still part of the chain.
        if is_included
            && !query_install_is_complete(&queries_dir)
            && provided_outside_data_dir(&data_dir.join("queries"), language, search_paths)
        {
            return inherited_languages_with_search_paths(&queries_dir, language, search_paths)
                .is_some_and(|parents| {
                    required_parents(parents, true).all(|parent| {
                        walk(data_dir, &parent, true, search_paths, seen, guards, busy)
                    })
                });
        }
        query_install_is_complete(&queries_dir)
            && inherited_languages_with_search_paths(&queries_dir, language, search_paths)
                .is_some_and(|parents| {
                    required_parents(parents, is_included).all(|parent| {
                        walk(data_dir, &parent, true, search_paths, seen, guards, busy)
                    })
                })
    }

    // The same view staging uses: the managed copy is judged as the data
    // directory, never again through an alias as if another path provided it.
    let search_paths = runtime_search_paths(data_dir, search_paths);
    let mut guards = Vec::new();
    let mut busy = false;
    let complete = walk(
        data_dir,
        language,
        false,
        &search_paths,
        &mut Vec::new(),
        &mut guards,
        &mut busy,
    );
    match (complete, busy) {
        (true, _) => ChainProbe::Complete(guards),
        (false, true) => ChainProbe::Busy,
        (false, false) => ChainProbe::Incomplete,
    }
}

/// Download and install query files for a language, including inherited dependencies.
///
/// This recursively downloads parent queries (e.g., ecma, jsx for TypeScript).
pub fn install_queries_with_dependencies(
    language: &str,
    data_dir: &Path,
    force: bool,
) -> Result<QueryInstallResult, QueryInstallError> {
    // No tombstone clear here either: staging does it once per language, under
    // that language's lock. See `install_language`.
    install_queries_with_dependencies_from_with_http_policy(
        NVIM_TREESITTER_QUERIES_URL,
        language,
        data_dir,
        force,
        QueryHttpPolicy::HttpsOnly,
    )
}

/// Stage the queries for `language` and its `; inherits:` chain from
/// `base_url`, leaving publication to the caller.
///
/// Used by the language installer, which stages both halves of a language
/// before publishing either.
pub(crate) fn stage_queries_with_dependencies_from(
    base_url: &str,
    language: &str,
    data_dir: &Path,
    force: bool,
    search_paths: &[PathBuf],
) -> Result<StagedQueryInstall, QueryInstallError> {
    stage_queries_with_dependencies(
        base_url,
        language,
        data_dir,
        force,
        QueryHttpPolicy::HttpsOnly,
        search_paths,
    )
}

/// Like [`stage_queries_with_dependencies_from`] but disables the HTTPS-only
/// policy for tests that serve fixture query files over local plain HTTP.
#[cfg(test)]
pub(crate) fn stage_queries_with_dependencies_from_allowing_http_for_tests(
    base_url: &str,
    language: &str,
    data_dir: &Path,
    force: bool,
    search_paths: &[PathBuf],
) -> Result<StagedQueryInstall, QueryInstallError> {
    stage_queries_with_dependencies(
        base_url,
        language,
        data_dir,
        force,
        QueryHttpPolicy::AllowHttpForTests,
        search_paths,
    )
}

/// Like [`install_queries_with_dependencies`] but downloading from `base_url`.
///
/// Production installs stage and publish in separate steps (see
/// [`stage_queries_with_dependencies_from`]); this one-shot form is what the
/// tests that only exercise the queries half use.
#[cfg(test)]
pub(crate) fn install_queries_with_dependencies_from(
    base_url: &str,
    language: &str,
    data_dir: &Path,
    force: bool,
) -> Result<QueryInstallResult, QueryInstallError> {
    install_queries_with_dependencies_from_with_http_policy(
        base_url,
        language,
        data_dir,
        force,
        QueryHttpPolicy::HttpsOnly,
    )
}

/// Like [`install_queries_with_dependencies_from`] but disables the HTTPS-only
/// policy for tests that serve fixture query files over local plain HTTP.
#[cfg(test)]
pub(crate) fn install_queries_with_dependencies_from_allowing_http_for_tests(
    base_url: &str,
    language: &str,
    data_dir: &Path,
    force: bool,
) -> Result<QueryInstallResult, QueryInstallError> {
    install_queries_with_dependencies_from_with_http_policy(
        base_url,
        language,
        data_dir,
        force,
        QueryHttpPolicy::AllowHttpForTests,
    )
}

#[derive(Clone, Copy)]
enum QueryHttpPolicy {
    HttpsOnly,
    #[cfg(test)]
    AllowHttpForTests,
}

fn install_queries_with_dependencies_from_with_http_policy(
    base_url: &str,
    language: &str,
    data_dir: &Path,
    force: bool,
    http_policy: QueryHttpPolicy,
) -> Result<QueryInstallResult, QueryInstallError> {
    let staged =
        stage_queries_with_dependencies(base_url, language, data_dir, force, http_policy, &[])?;
    // One lock per language this install depends on, in the sorted order
    // `dependencies()` returns, so publishing a base language cannot interleave
    // with an install or uninstall of that language elsewhere.
    let transaction = lock_languages(data_dir, staged.dependencies())?;
    if transaction
        .iter()
        .any(LanguageLock::language_was_uninstalled)
    {
        return Err(QueryInstallError::IoError(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            format!("Query install for {language} was superseded by uninstall"),
        )));
    }
    if let Some(unstable) = staged.unstable_dependency() {
        return Err(QueryInstallError::DependencyChanged(unstable.to_string()));
    }
    let published = staged.publish().map_err(|failure| failure.error)?;
    match published.commit() {
        CommittedQueryInstall::Installed(result) => Ok(result),
        // The `install_queries_*` entry points predate staging and report an
        // untouched language as `AlreadyExists`; their callers read it as a
        // successful no-op.
        CommittedQueryInstall::AlreadyInstalled(path) => {
            Err(QueryInstallError::AlreadyExists(path))
        }
    }
}

fn validate_url_http_policy(
    url: &str,
    http_policy: QueryHttpPolicy,
) -> Result<(), QueryInstallError> {
    match http_policy {
        QueryHttpPolicy::HttpsOnly if url.starts_with("http://") => {
            Err(QueryInstallError::HttpsOnly {
                url: url.to_string(),
            })
        }
        _ => Ok(()),
    }
}

/// One language's query files downloaded into a staging directory, waiting to
/// be renamed into `queries/<language>`.
struct StagedQueryDir {
    language: String,
    queries_dir: PathBuf,
    /// The `force` this language was staged with — the install's flag for the
    /// requested language, and always `false` for an inherited parent, which is
    /// only ever fetched when it is missing.
    force: bool,
    tmp: TempQueryDirGuard,
}

/// Everything one install needs to publish: the requested language plus every
/// language it reaches through `; inherits:`.
///
/// Staging the whole dependency chain before publishing any of it is what makes
/// an install all-or-nothing — a parent that fails to download aborts the
/// install before anything is published, instead of leaving a language whose
/// inherited queries are missing.
pub(crate) struct StagedQueryInstall {
    language: String,
    /// Where the requested language's queries live once published.
    install_path: PathBuf,
    files_downloaded: Vec<String>,
    /// True when the requested language was already installed and only its
    /// missing parents (if any) were staged.
    requested_already_complete: bool,
    entries: Vec<StagedQueryDir>,
    /// Every language this install needs on disk — the requested one and its
    /// `; inherits:` chain, whether staged or found already complete, except
    /// the parents in `external`.
    /// Sorted, so locking them in this order cannot deadlock against another
    /// install locking an overlapping set.
    dependencies: Vec<String>,
    /// Inherited parents a search path outside the data directory provides
    /// (see [`provided_outside_data_dir`]): part of the chain, but neither
    /// staged nor locked, so they are re-checked before publication instead.
    external: Vec<String>,
    /// Where those languages live, for the completeness re-check.
    queries_parent: PathBuf,
    search_paths: Vec<PathBuf>,
}

/// A query directory that has been renamed into place, with the directory it
/// displaced kept aside until the install as a whole is committed.
struct PublishedQueryDir {
    language: String,
    queries_dir: PathBuf,
    backup: Option<PathBuf>,
    /// Whether this is the language the install was asked for, as opposed to
    /// one it pulled in through `; inherits:`. Only the requested language is
    /// un-published on rollback (see [`PublishedQueryInstall::rollback`]).
    requested: bool,
}

/// The outcome of publishing a [`StagedQueryInstall`], still undoable.
pub(crate) struct PublishedQueryInstall {
    language: String,
    install_path: PathBuf,
    files_downloaded: Vec<String>,
    requested_already_complete: bool,
    published: Vec<PublishedQueryDir>,
}

impl StagedQueryInstall {
    /// Publish the requested language's queries even if a copy appeared since
    /// staging.
    ///
    /// Yielding to a concurrent winner is right when this install is not
    /// publishing a parser either — the whole language stays that install's.
    /// But when this one publishes the parser, its queries have to come with
    /// it: an install of a *different* language that inherits this one can
    /// publish these queries without holding this language's lock, and the pair
    /// would then be one install's grammar beside another's queries.
    pub(crate) fn claim_requested_language(&mut self) {
        for entry in &mut self.entries {
            if entry.language == self.language {
                entry.force = true;
            }
        }
    }

    /// Languages this install needs to lock before publishing: the requested
    /// one and every language it reaches through `; inherits:` other than
    /// those a search path provides, sorted.
    pub(crate) fn dependencies(&self) -> &[String] {
        &self.dependencies
    }

    /// The first dependency that disappeared, became unreadable, or now names
    /// a parent outside the staged dependency set. Check after acquiring the
    /// managed-language locks. External runtime files are not locked, so this
    /// catches edits visible now but cannot serialize later user edits.
    pub(crate) fn unstable_dependency(&self) -> Option<&str> {
        for language in &self.dependencies {
            let queries_dir = self
                .entries
                .iter()
                .find(|entry| &entry.language == language)
                .map(|entry| entry.tmp.path.clone())
                .unwrap_or_else(|| self.queries_parent.join(language));
            if !query_install_is_complete(&queries_dir) {
                return Some(language);
            }
            // A forced reinstall of this language by someone else can replace
            // it with queries that inherit something new — a language this
            // install never discovered, so never locked and never checked. The
            // chain it publishes would then be one nobody is holding still.
            let Some(parents) = inherited_languages_replacing(
                &queries_dir,
                &self.queries_parent.join(language),
                language,
                &self.search_paths,
            ) else {
                return Some(language);
            };
            // Only the requested language is loaded for itself; every other
            // dependency is reached as a parent, where its optional parents
            // are not needed.
            let is_included = language != &self.language;
            if required_parents(parents, is_included).any(|parent| !self.covers(&parent)) {
                return Some(language);
            }
        }
        // A provided parent is a user's file: it may since have been removed,
        // turned into an overlay, or made to inherit something new.
        for language in &self.external {
            // A managed copy another install completed meanwhile serves too.
            if !query_install_is_complete(&self.queries_parent.join(language))
                && !provided_outside_data_dir(&self.queries_parent, language, &self.search_paths)
            {
                return Some(language);
            }
            let Some(parents) = inherited_languages_with_search_paths(
                &self.queries_parent.join(language),
                language,
                &self.search_paths,
            ) else {
                return Some(language);
            };
            if required_parents(parents, true).any(|parent| !self.covers(&parent)) {
                return Some(language);
            }
        }
        None
    }

    /// Whether this install accounts for `language` as part of its chain.
    fn covers(&self, language: &str) -> bool {
        self.dependencies.iter().any(|known| known == language)
            || self.external.iter().any(|known| known == language)
    }

    /// Rename every staged directory into place, keeping the displaced
    /// directories so the whole install can still be undone.
    pub(crate) fn publish(self) -> Result<PublishedQueryInstall, PublishFailure> {
        let Self {
            language: requested_language,
            install_path,
            files_downloaded,
            requested_already_complete,
            entries,
            dependencies,
            external,
            queries_parent: _,
            search_paths,
        } = self;
        let mut publish = PublishedQueryInstall {
            install_path,
            files_downloaded,
            requested_already_complete,
            language: requested_language.clone(),
            published: Vec::new(),
        };
        // Staging appends a language only once every language it inherits is
        // already in the list, so publishing in order puts each base language
        // in place before the one that needs it. A reader that catches the
        // install mid-publish then sees a language whose chain is already
        // there, never a dangling `; inherits:`.
        for entry in entries {
            let requested = entry.language == requested_language;
            // Each entry publishes with the `force` it was staged with, so an
            // inherited parent never overwrites a copy that appeared while this
            // install was busy compiling the parser.
            match publish_query_dir(
                &entry.tmp.path,
                &entry.queries_dir,
                &entry.language,
                entry.force,
            ) {
                Ok(PublishQueryDirOutcome::Published { backup }) => {
                    publish.published.push(PublishedQueryDir {
                        language: entry.language,
                        queries_dir: entry.queries_dir,
                        backup,
                        requested,
                    });
                }
                // A concurrent installer completed this language while we were
                // downloading. Its files are as good as ours, so keep them —
                // but only if they need the same base languages. A winner that
                // inherits something this install never discovered leaves that
                // language unlocked and unchecked, which is the dangling chain
                // the whole dependency set exists to prevent.
                Ok(PublishQueryDirOutcome::AlreadyComplete) => {
                    let chain_matches = inherited_languages_with_search_paths(
                        &entry.queries_dir,
                        &entry.language,
                        &search_paths,
                    )
                    .is_some_and(|parents| {
                        required_parents(parents, !requested).all(|parent| {
                            dependencies.contains(&parent) || external.contains(&parent)
                        })
                    });
                    if !chain_matches {
                        let residue = publish.rollback();
                        return Err(PublishFailure {
                            error: QueryInstallError::DependencyChanged(entry.language),
                            residue,
                        });
                    }
                    if requested {
                        publish.requested_already_complete = true;
                    }
                }
                Ok(PublishQueryDirOutcome::Uninstalled) => {
                    let residue = publish.rollback();
                    return Err(PublishFailure {
                        error: QueryInstallError::DependencyChanged(entry.language),
                        residue,
                    });
                }
                Err(e) => {
                    let residue = publish.rollback();
                    return Err(PublishFailure { error: e, residue });
                }
            }
        }
        Ok(publish)
    }
}

/// What committing a publish left in place.
pub(crate) enum CommittedQueryInstall {
    /// This install published the requested language's queries.
    Installed(QueryInstallResult),
    /// The requested language's queries were already there, so only the
    /// parents it was missing (if any) were published.
    AlreadyInstalled(PathBuf),
}

impl PublishedQueryInstall {
    /// Make the publish final by discarding the displaced directories.
    ///
    /// Infallible on purpose. It runs after the parser has been published, so
    /// there is no half-installed state left to report — and a fallible commit
    /// would give callers an error arm whose only honest handling is to undo
    /// work that already succeeded.
    pub(crate) fn commit(mut self) -> CommittedQueryInstall {
        for published in std::mem::take(&mut self.published) {
            discard_backup_locked(&published);
        }
        if self.requested_already_complete {
            return CommittedQueryInstall::AlreadyInstalled(std::mem::take(&mut self.install_path));
        }
        CommittedQueryInstall::Installed(QueryInstallResult {
            language: std::mem::take(&mut self.language),
            install_path: std::mem::take(&mut self.install_path),
            files_downloaded: std::mem::take(&mut self.files_downloaded),
        })
    }

    /// Un-publish the requested language, restoring the entry it displaced.
    ///
    /// Only the requested language is un-published. Query files for the base
    /// languages it inherits are shared: another install running concurrently
    /// may already have seen ours and skipped staging its own, so removing them
    /// would break *its* language rather than undo ours. A base language whose
    /// queries are present but unused is inert — no parser is registered for it
    /// — so keeping them is the safe direction, and their backups are simply
    /// discarded.
    ///
    /// Best-effort: every step is the inverse of a rename that already
    /// succeeded, and a failure here is reported rather than retried, because
    /// the alternative — leaving a half-restored directory — is worse than
    /// telling the user what state they are in.
    ///
    /// Known gap: the lock keeps this out of another process's critical
    /// section, but nothing records *whose* publish the live directory is. A
    /// second process that installed the same language and committed while this
    /// one was compiling would have its work undone here. Closing that needs
    /// provenance in the install marker; same-language cross-process installs
    /// are rare enough that the marker format has not been changed for it.
    #[must_use = "a rollback that could not finish leaves published queries behind"]
    pub(crate) fn rollback(mut self) -> RollbackOutcome {
        let mut outcome = RollbackOutcome::Undone;
        for published in std::mem::take(&mut self.published) {
            if !published.requested {
                discard_backup_locked(&published);
                continue;
            }
            // Take the same lock the publish held, so the un-publish cannot
            // land inside another installer's or the uninstaller's critical
            // section.
            let Some(queries_parent) = published.queries_dir.parent() else {
                outcome = RollbackOutcome::NewQueriesRemain;
                continue;
            };
            let _replace_lock =
                match QueryReplaceLockGuard::acquire(queries_parent, &published.language) {
                    Ok(guard) => guard,
                    Err(e) => {
                        eprintln!(
                            "Warning: could not lock '{}' to undo its query install: {}",
                            published.language, e
                        );
                        // Not undone: without the lock the queries stay live,
                        // and the caller must not say nothing was published.
                        outcome = RollbackOutcome::NewQueriesRemain;
                        continue;
                    }
                };
            if let Err(e) = fs::remove_dir_all(&published.queries_dir)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!(
                    "Warning: failed to remove the queries published for '{}': {}. The data \
                     directory still holds them; run `kakehashi language uninstall {}` before \
                     retrying.",
                    published.language, e, published.language
                );
                outcome = RollbackOutcome::NewQueriesRemain;
                continue;
            }
            let Some(backup) = &published.backup else {
                continue;
            };
            // An uninstall that landed while this install ran wants the
            // language gone; restoring the backup would resurrect it.
            if uninstall_tombstone_path(queries_parent, &published.language).is_file() {
                discard_backup(&published);
                continue;
            }
            match fs::rename(backup, &published.queries_dir) {
                Ok(()) => {
                    let _ = fs::remove_file(backup_ownership_sidecar(backup));
                }
                Err(e) => {
                    eprintln!(
                        "Warning: failed to restore the previous queries for '{}': {}. They are \
                         kept at {}.",
                        published.language,
                        e,
                        backup.display()
                    );
                    outcome = RollbackOutcome::PreviousQueriesStranded;
                }
            }
        }
        outcome
    }
}

/// A publish that failed, and what its rollback could not put back.
///
/// The two travel together because the caller reports them together: an error
/// on its own would let a command say nothing was published while the queries
/// this install wrote are still live.
#[derive(Debug)]
pub(crate) struct PublishFailure {
    pub(crate) error: QueryInstallError,
    pub(crate) residue: RollbackOutcome,
}

/// What a rollback managed to put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RollbackOutcome {
    /// Nothing this install published is still published, and whatever it
    /// displaced is back.
    Undone,
    /// The queries this install published are still live: they could not be
    /// removed, or the lock needed to remove them could not be taken.
    NewQueriesRemain,
    /// The new queries are gone but the ones they displaced could not be put
    /// back, so the language has no queries and the previous ones are in a
    /// backup. The warnings name it.
    PreviousQueriesStranded,
}

impl Drop for PublishedQueryInstall {
    /// Backstop for an install abandoned without committing or rolling back —
    /// today only a panic between the two.
    ///
    /// Keep the publish and drop the backups: a stranded backup is only
    /// reachable by a later `language status`/`uninstall` sweep, so dropping it
    /// here is what keeps the common case clean.
    ///
    /// Unlocked, unlike `commit`: this can run while unwinding, and blocking a
    /// panic on another process's `flock` is worse than the race the lock
    /// avoids (a concurrent uninstall reporting a failure for work that did
    /// happen).
    fn drop(&mut self) {
        for published in std::mem::take(&mut self.published) {
            discard_backup(&published);
        }
    }
}

/// [`discard_backup`] under the language's replace lock.
///
/// `language uninstall` enumerates and removes owned backups while holding that
/// lock; deleting one underneath it makes its own removal fail on a directory
/// that is vanishing as it reads it, and the uninstall reports a failure for
/// work that did happen.
///
/// Never call this while already holding the lock for the same language: the
/// guard opens its own file descriptor, and `flock` blocks a second one even
/// within one process.
fn discard_backup_locked(published: &PublishedQueryDir) {
    let _replace_lock = published
        .queries_dir
        .parent()
        .map(|parent| QueryReplaceLockGuard::acquire(parent, &published.language))
        .transpose()
        .inspect_err(|e| {
            // Still discard: an uncollected backup is worse than an unlocked
            // removal, and the lock only avoids making a concurrent uninstall
            // report a failure for work that did happen.
            eprintln!(
                "Warning: could not lock '{}' before dropping its query backup: {}",
                published.language, e
            )
        });
    discard_backup(published);
}

/// Drop a displaced query entry and the sidecar that marks it as ours.
///
/// The sidecar is removed even when the backup is already gone: gating it on
/// a successful removal is how orphaned `.kakehashi-backup` files accumulate
/// when a concurrent uninstall collects the backup first.
fn discard_backup(published: &PublishedQueryDir) {
    let Some(backup) = &published.backup else {
        return;
    };
    discard_backup_entry(backup);
}

/// Remove a backup (a directory, or whatever shape sat in the slot) and, once
/// it is confirmed gone, the sidecar that marks it as ours.
///
/// The sidecar outlives a removal that *failed*: every collector — uninstall,
/// the recovery sweep, `newest_complete_backup_dir` — gates on it, so dropping
/// it while the backup survives would make that backup unreachable by all of
/// them. It is dropped when the backup is confirmed absent, which is how
/// a concurrent uninstall's collection stops leaving sidecars behind.
fn discard_backup_entry(backup: &Path) {
    // Whatever shape it has: a backup is what sat in the slot before, and a
    // regular file there makes a regular-file backup that `remove_dir_all`
    // cannot take (#1006).
    match remove_entry_tolerating_vanished(backup) {
        Ok(_) => {
            let _ = fs::remove_file(backup_ownership_sidecar(backup));
        }
        Err(e) => eprintln!(
            "Warning: failed to remove the superseded query backup at {}: {}",
            backup.display(),
            e
        ),
    }
}

/// What staging found for one language.
enum StageOutcome {
    /// Query files were downloaded and are waiting to be published.
    Staged { files_downloaded: Vec<String> },
    /// The language's queries are already installed; nothing was downloaded.
    NothingToDo,
}

/// Stage the queries for `language` and everything it inherits from.
fn stage_queries_with_dependencies(
    base_url: &str,
    language: &str,
    data_dir: &Path,
    force: bool,
    http_policy: QueryHttpPolicy,
    search_paths: &[PathBuf],
) -> Result<StagedQueryInstall, QueryInstallError> {
    // The staged copy replaces the data-directory view. Do not rediscover
    // dependencies from the old live copy during a forced replacement.
    let search_paths = runtime_search_paths(data_dir, search_paths);
    let mut entries = Vec::new();
    // Every language the recursion visits, staged or already complete, other
    // than those a search path provides: the set this install needs to still
    // be there when it publishes.
    let mut staged = std::collections::HashSet::new();
    let mut external = std::collections::HashSet::new();
    // On any error the entries collected so far are dropped here, and with them
    // every staging directory: a failed install publishes nothing.
    let source = QueryDependencySource {
        base_url,
        data_dir,
        http_policy,
        search_paths: &search_paths,
    };
    let outcome = stage_queries_recursive(
        &source,
        language,
        StageRole::Requested { force },
        &mut StageVisits {
            staged: &mut staged,
            external: &mut external,
        },
        &mut entries,
    )?;
    let (files_downloaded, requested_already_complete) = match outcome {
        StageOutcome::Staged { files_downloaded } => (files_downloaded, false),
        StageOutcome::NothingToDo => (Vec::new(), true),
    };
    let mut dependencies: Vec<String> = staged.into_iter().collect();
    dependencies.sort();
    let mut external: Vec<String> = external.into_iter().collect();
    external.sort();
    Ok(StagedQueryInstall {
        language: language.to_string(),
        install_path: data_dir.join("queries").join(language),
        files_downloaded,
        requested_already_complete,
        entries,
        dependencies,
        external,
        queries_parent: data_dir.join("queries"),
        search_paths,
    })
}

/// How a language is reached while staging an install.
///
/// Only the requested language is loaded for itself, and only it may be
/// forced; every other language in the chain is reached as a parent, where
/// its optional parents are not needed and an existing copy is kept.
#[derive(Clone, Copy)]
enum StageRole {
    Requested { force: bool },
    Parent,
}

impl StageRole {
    fn is_included(self) -> bool {
        matches!(self, Self::Parent)
    }

    fn force(self) -> bool {
        matches!(self, Self::Requested { force: true })
    }
}

/// Languages a staging walk has visited: `staged` ones (downloaded or found
/// complete in the data directory) are locked, and published when downloaded;
/// `external` ones are provided by a search path and only re-checked.
struct StageVisits<'a> {
    staged: &'a mut std::collections::HashSet<String>,
    external: &'a mut std::collections::HashSet<String>,
}

struct QueryDependencySource<'a> {
    base_url: &'a str,
    data_dir: &'a Path,
    http_policy: QueryHttpPolicy,
    search_paths: &'a [PathBuf],
}

/// Internal recursive helper for staging queries with dependencies.
///
/// Appends a language's staging directory to `entries` *after* recursing into
/// the languages it inherits, so `entries` comes out in dependency order and
/// publishing it forward puts every base language in place before the language
/// that needs it.
fn stage_queries_recursive(
    source: &QueryDependencySource<'_>,
    language: &str,
    role: StageRole,
    visits: &mut StageVisits<'_>,
    entries: &mut Vec<StagedQueryDir>,
) -> Result<StageOutcome, QueryInstallError> {
    let QueryDependencySource {
        base_url,
        data_dir,
        http_policy,
        search_paths,
    } = *source;
    let is_included = role.is_included();
    let force = role.force();
    // The name becomes a path and URL segment below; reject anything that
    // could escape the data dir (e.g. a caller-provided `../../x`).
    // Escape the untrusted name: the error's Display is printed raw by
    // the CLI, so control characters must not reach the terminal.
    validate_safe_language_name(language)?;

    // Skip if already staged (or found complete or provided) in this session
    if visits.staged.contains(language) || visits.external.contains(language) {
        return Ok(StageOutcome::NothingToDo);
    }

    let queries_dir = data_dir.join("queries").join(language);
    let queries_parent = data_dir.join("queries");

    // Clear any uninstall tombstone here rather than at the call sites, so a
    // language the graph reaches twice — a cycle, or two languages sharing a
    // base — is cleared once. A second clear on the revisit would erase a
    // marker written by an uninstall that completed in between, and the
    // transaction would then republish what that uninstall had removed.
    clear_uninstall_tombstone_for_dependency(data_dir, language)?;

    fs::create_dir_all(&queries_parent)?;
    recover_interrupted_query_install(&queries_parent, language)?;

    // Check if queries already exist. A previous interrupted install may
    // leave a directory without the required highlights.scm; that is treated
    // as incomplete so a later install can repair it without --force.
    if query_install_is_complete(&queries_dir) && !force {
        // Mark as staged BEFORE recursing into parents: an inheritance
        // cycle among on-disk query files (a file naming its own language,
        // A↔B) would otherwise recurse forever and overflow the stack. The
        // download branch below already inserts before its parent loop.
        visits.staged.insert(language.to_string());

        // Even if skipping, we need to check for inherited dependencies
        let parents = inherited_languages_with_search_paths(&queries_dir, language, search_paths)
            .ok_or_else(|| {
            QueryInstallError::IoError(std::io::Error::other(format!(
                "cannot read the query files installed for '{language}' to find what it inherits"
            )))
        })?;
        for parent in required_parents(parents, is_included) {
            // Stage parent dependencies (don't force, just ensure they exist)
            stage_queries_recursive(source, &parent, StageRole::Parent, visits, entries)?;
        }
        return Ok(StageOutcome::NothingToDo);
    }

    let tmp_queries_dir = create_unique_temp_query_dir(&queries_parent, language)?;
    let staged_dir = StagedQueryDir {
        language: language.to_string(),
        queries_dir,
        force,
        tmp: TempQueryDirGuard {
            path: tmp_queries_dir.clone(),
        },
    };

    let mut files_downloaded = Vec::new();
    let mut any_success = false;

    // Download each query file
    for query_file in QUERY_FILES {
        let url = format!("{}/{}/{}", base_url, language, query_file);

        match download_file(&url, http_policy) {
            Ok(content) => {
                let file_path = tmp_queries_dir.join(query_file);
                write_query_file(&file_path, &content)?;
                files_downloaded.push(query_file.to_string());
                any_success = true;
            }
            Err(e) => {
                // highlights.scm is required, others are optional
                if *query_file == "highlights.scm" {
                    return match e {
                        // A parent upstream does not publish, such as a
                        // user's own language, is left to the search path
                        // that provides it. Only when upstream lacks it: the
                        // loader resolves each kind separately, and a
                        // provided highlights base says nothing about the
                        // other kinds an upstream copy would supply.
                        QueryInstallError::HttpStatus { code: 404, .. }
                            if role.is_included()
                                && provided_outside_data_dir(
                                    &queries_parent,
                                    language,
                                    search_paths,
                                ) =>
                        {
                            drop(staged_dir);
                            stage_provided_parent(source, language, visits, entries)
                        }
                        QueryInstallError::HttpStatus { code: 404, .. } => Err(
                            QueryInstallError::LanguageNotSupported(language.to_string()),
                        ),
                        other => Err(other),
                    };
                }
                // Only a 404 says upstream does not have the file. After any
                // other failure it may well exist, and going on would publish
                // a language that counts as complete, so nothing would fetch
                // the file later.
                if !matches!(e, QueryInstallError::HttpStatus { code: 404, .. }) {
                    return Err(e);
                }
                eprintln!(
                    "Note: {} not available for {} ({})",
                    query_file, language, e
                );
            }
        }
    }

    if !any_success {
        return Err(QueryInstallError::LanguageNotSupported(
            language.to_string(),
        ));
    }

    write_install_marker(&tmp_queries_dir)?;

    // Marked as staged before recursing, so an inheritance cycle terminates;
    // the entry itself is appended after, so `entries` comes out in dependency
    // order and can be published base-language-first.
    visits.staged.insert(language.to_string());

    // Stage parent dependencies. A parent that cannot be downloaded fails the
    // whole install: propagating the error here drops every staging directory
    // collected so far, so a language is never published without the queries it
    // inherits.
    let parents = inherited_languages_replacing(
        &tmp_queries_dir,
        &staged_dir.queries_dir,
        language,
        search_paths,
    )
    .ok_or_else(|| {
        QueryInstallError::IoError(std::io::Error::other(format!(
            "cannot read query dependencies for '{language}'"
        )))
    })?;
    for parent in required_parents(parents, is_included) {
        eprintln!("Staging inherited queries: {}", parent);
        stage_queries_recursive(source, &parent, StageRole::Parent, visits, entries)?;
    }
    entries.push(staged_dir);

    Ok(StageOutcome::Staged { files_downloaded })
}

/// Record a parent a search path provides and walk the parents it declares.
///
/// Nothing is published for it, so it is neither staged, published, nor held
/// in the publish transaction. Only the tombstone clear before its fetch took
/// its lock, briefly; the tombstone was an old uninstall's leftover, and
/// nothing here republishes the language.
fn stage_provided_parent(
    source: &QueryDependencySource<'_>,
    language: &str,
    visits: &mut StageVisits<'_>,
    entries: &mut Vec<StagedQueryDir>,
) -> Result<StageOutcome, QueryInstallError> {
    visits.external.insert(language.to_string());
    let queries_dir = source.data_dir.join("queries").join(language);
    let parents = inherited_languages_with_search_paths(
        &queries_dir,
        language,
        source.search_paths,
    )
    // Runtime files are read leniently, so only the data directory's
    // leftover copy can be unreadable here.
    .ok_or_else(|| {
        QueryInstallError::IoError(std::io::Error::other(format!(
            "cannot read the query files left in {:?} for '{language}' to find what it inherits",
            queries_dir
        )))
    })?;
    for parent in required_parents(parents, true) {
        stage_queries_recursive(source, &parent, StageRole::Parent, visits, entries)?;
    }
    Ok(StageOutcome::NothingToDo)
}

pub fn query_install_is_complete(queries_dir: &Path) -> bool {
    let highlights_path = queries_dir.join("highlights.scm");
    let Ok(metadata) = fs::metadata(&highlights_path) else {
        return false;
    };
    // The marker is written only after a staged install has written all
    // required files. Legacy direct-write directories did not have it, so a
    // non-empty highlights.scm still counts as installed to avoid clobbering
    // valid user-managed or pre-marker query directories.
    metadata.is_file()
        && (queries_dir.join(QUERY_INSTALL_COMPLETE_MARKER).is_file() || metadata.len() > 0)
}

/// RAII cleanup for a staging directory: removes it on drop so every error
/// path (including `?` propagation added later) leaves nothing stranded. On
/// the success path `publish_query_dir` renames the directory away, making
/// the drop-time removal a harmless no-op.
struct TempQueryDirGuard {
    path: PathBuf,
}

impl Drop for TempQueryDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn create_unique_temp_query_dir(
    queries_parent: &Path,
    language: &str,
) -> Result<PathBuf, QueryInstallError> {
    loop {
        let candidate = queries_parent.join(format!(
            ".{}.{}.{}.tmp",
            language,
            std::process::id(),
            QUERY_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(QueryInstallError::IoError(e)),
        }
    }
}

fn unique_backup_query_dir(queries_dir: &Path, language: &str) -> PathBuf {
    loop {
        let candidate = queries_dir.with_file_name(format!(
            ".{}.{}.{}.backup",
            language,
            std::process::id(),
            QUERY_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        if !candidate.exists() {
            return candidate;
        }
    }
}

/// Recover query directories stranded by a process exit during replacement,
/// and collect the backups a completed replacement left behind.
pub fn recover_interrupted_query_installs(queries_parent: &Path) -> Result<(), QueryInstallError> {
    let entries = match fs::read_dir(queries_parent) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(QueryInstallError::IoError(e)),
    };

    // Recover at most once per language: a single recovery pass already
    // considers every backup for that language (newest_complete_backup_dir
    // rescans the parent), so running it per backup would redo the same scan
    // and lock acquisition for each stranded backup.
    let mut recovered_languages = std::collections::HashSet::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // A backup is recognised by its generated name, whatever its shape:
        // a publish moves an existing slot entry aside, so a regular file
        // there makes a regular-file backup. Restoring still takes only a complete
        // directory (newest_complete_backup_dir), so this widens collection,
        // not recovery.
        if let Some(language) = backup_language_name(&path) {
            if recovered_languages.insert(language.clone()) {
                recover_interrupted_query_install(queries_parent, &language)?;
                collect_superseded_backups(queries_parent, &language)?;
            }
        } else if path.is_dir()
            && let Some((language, _)) = temp_language_name_and_pid(&path)
        {
            // Staging entries are always directories this process created.
            remove_interrupted_temp_query_install(queries_parent, &language, &path)?;
        }
    }

    Ok(())
}

#[derive(Debug)]
pub struct QueryRemoval {
    pub removed_queries: bool,
    pub removed_backups: bool,
    /// Whether the language's query entry is gone — removed by this call or
    /// already absent when it started. Distinct from `removed_queries`, which
    /// only says whether *this* call did the removing: a caller deciding
    /// whether it may now remove the parser needs the state, not the action.
    pub queries_absent: bool,
}

impl QueryRemoval {
    pub fn removed_anything(&self) -> bool {
        self.removed_queries || self.removed_backups
    }
}

/// Remove a language's queries and every backup kakehashi made of them.
///
/// Takes the [`LanguageLock`] rather than a path and a name so the transaction
/// protocol is enforced by the signature: removing one half while an install is
/// between its two publishes is exactly how a language ends up parser-only, and
/// the lock is what an install waits on.
pub fn remove_query_install_and_backups(
    lock: &LanguageLock,
) -> Result<QueryRemoval, QueryRemovalFailure> {
    let mut removal = QueryRemoval {
        removed_queries: false,
        removed_backups: false,
        queries_absent: false,
    };
    match remove_query_install_and_backups_inner(lock, &mut removal) {
        Ok(()) => Ok(removal),
        // The caller decides what to do next from how far this got — leaving a
        // parser beside queries that *are* gone is the half-removed language
        // the whole path avoids, so the progress travels with the error.
        Err(error) => Err(QueryRemovalFailure { error, removal }),
    }
}

/// A removal that failed, and how much of it had already happened.
#[derive(Debug)]
pub struct QueryRemovalFailure {
    pub error: QueryInstallError,
    pub removal: QueryRemoval,
}

impl std::fmt::Display for QueryRemovalFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}

fn remove_query_install_and_backups_inner(
    lock: &LanguageLock,
    removal: &mut QueryRemoval,
) -> Result<(), QueryInstallError> {
    let queries_parent = lock.queries_parent.as_path();
    let language = lock.language.as_str();
    validate_safe_language_name(language)?;
    fs::create_dir_all(queries_parent)?;
    let _replace_lock = QueryReplaceLockGuard::acquire(queries_parent, language)?;
    write_uninstall_tombstone(queries_parent, language)?;
    let queries_dir = queries_parent.join(language);

    // Classified under the replace lock, rather than trusting whatever
    // discovery saw: a shape decided earlier is a statement about what the
    // path WAS.
    removal.removed_queries = remove_entry_tolerating_vanished(&queries_dir)?;
    // Every branch of that call leaves the entry gone; anything else
    // returned an error above.
    removal.queries_absent = true;

    // Propagate per-entry read_dir errors: uninstall must not report success
    // while backups it could not even enumerate stay behind.
    for entry in fs::read_dir(queries_parent)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // Any shape: a publish moves an existing slot entry aside, so a backup
        // is a regular file when a regular file was there. The generated name
        // and the ownership sidecar are what make it ours; the removal
        // classifies it and propagates a failure to remove it, rather than
        // reading it as "not a backup" and reporting success over it.
        if generated_backup_matches_language(name, language) && backup_is_owned(&path) {
            let ownership = backup_ownership_sidecar(&path);
            // Same NotFound tolerance as the canonical entry above: a backup
            // deleted externally after enumeration is already the end state.
            let removed_backup = remove_entry_tolerating_vanished(&path)?;
            // The sidecar is a kakehashi-owned artifact too: deleting it
            // counts as removal even when the backup itself vanished first —
            // and, like every other I/O in this loop, only NotFound is
            // tolerated (an unremovable marker must fail the uninstall, not
            // linger behind a success report).
            let removed_sidecar = match fs::remove_file(ownership) {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(QueryInstallError::IoError(e)),
            };
            if removed_backup || removed_sidecar {
                removal.removed_backups = true;
            }
        }
    }
    Ok(())
}

/// `fs::remove_dir_all` that treats a CONFIRMED-vanished directory as the
/// desired end state. Returns whether this call actually removed anything
/// (`false` = the dir was already gone).
///
/// NotFound = the dir disappeared between the caller's observation and the
/// removal (external cleanup — the replace lock only serializes kakehashi's
/// own installers): already gone is the desired end state. Confirmed via
/// `try_exists` because (a) remove_dir_all can also surface NotFound for a
/// child that vanished mid-recursion while the dir survives partially
/// deleted, and (b) `Path::exists()` returns false on ANY metadata error
/// (e.g. PermissionDenied), which must propagate the original error instead
/// of being mistaken for absence.
fn remove_dir_all_tolerating_vanished(dir: &Path) -> Result<bool, QueryInstallError> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(true),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && matches!(dir.try_exists(), Ok(false)) =>
        {
            Ok(false)
        }
        Err(e) => Err(QueryInstallError::IoError(e)),
    }
}

/// Remove whatever occupies a path kakehashi owns, whatever its shape, treating
/// an entry already gone as the desired end state. Returns whether this call
/// removed anything.
///
/// Classified by `symlink_metadata`, not `exists()`, which reads false on
/// metadata errors (e.g. PermissionDenied) and would skip removal and report
/// "not installed" over a still-present unreadable entry.
fn remove_entry_tolerating_vanished(path: &Path) -> Result<bool, QueryInstallError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            remove_symlink_tolerating_vanished(path)
        }
        Ok(metadata) if metadata.is_dir() => remove_dir_all_tolerating_vanished(path),
        // Anything else — a regular file, FIFO or socket — still occupies a
        // name kakehashi owns, and a publish moves such an entry aside too.
        // `remove_dir_all` cannot take it, and `unlink` never opens it, so a
        // FIFO cannot block the removal (#1006).
        Ok(_) => remove_file_tolerating_vanished(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(QueryInstallError::IoError(e)),
    }
}

/// Remove a symlink itself, never its target, whatever it points at.
///
/// `remove_file` is `unlink` on unix, which takes any link. Windows splits
/// links by kind: a file symlink needs `DeleteFileW` (which `remove_dir_all`
/// refuses, since the link is not a directory), while a directory symlink or
/// junction needs `RemoveDirectoryW`. So try the first, and fall back to the
/// second only while the entry is still a symlink — the same shape as the
/// parser side's removal in `src/bin/main.rs`.
fn remove_symlink_tolerating_vanished(path: &Path) -> Result<bool, QueryInstallError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => {
            let still_a_symlink =
                fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink());
            if !still_a_symlink {
                return Err(QueryInstallError::IoError(e));
            }
            match fs::remove_dir(path) {
                Ok(()) => Ok(true),
                Err(second) if second.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(_) => Err(QueryInstallError::IoError(e)),
            }
        }
    }
}

/// `fs::remove_file` that treats an entry already gone as the desired end
/// state. Returns whether this call removed anything. Unlike a directory
/// removal, `unlink` is a single step, so its `NotFound` cannot mean a
/// partially removed entry and needs no confirmation.
fn remove_file_tolerating_vanished(path: &Path) -> Result<bool, QueryInstallError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(QueryInstallError::IoError(e)),
    }
}

fn backup_language_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let (language, _, _) = generated_backup_parts(name)?;
    if is_safe_language_name(language) {
        Some(language.to_string())
    } else {
        None
    }
}

fn temp_language_name_and_pid(path: &Path) -> Option<(String, u32)> {
    let name = path.file_name()?.to_str()?;
    let (language, pid, _) = generated_temp_parts(name)?;
    if is_safe_language_name(language) {
        Some((language.to_string(), pid.parse().ok()?))
    } else {
        None
    }
}

fn generated_backup_matches_language(name: &str, language: &str) -> bool {
    matches!(
        generated_backup_parts(name),
        Some((backup_language, _, _)) if backup_language == language
    )
}

fn generated_backup_parts(name: &str) -> Option<(&str, &str, &str)> {
    let rest = name.strip_prefix('.')?.strip_suffix(".backup")?;
    let mut parts = rest.split('.');
    let language = parts.next()?;
    let pid = parts.next()?;
    let counter = parts.next()?;
    if parts.next().is_none()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && counter.bytes().all(|b| b.is_ascii_digit())
    {
        Some((language, pid, counter))
    } else {
        None
    }
}

fn generated_temp_parts(name: &str) -> Option<(&str, &str, &str)> {
    let rest = name.strip_prefix('.')?.strip_suffix(".tmp")?;
    let mut parts = rest.split('.');
    let language = parts.next()?;
    let pid = parts.next()?;
    let counter = parts.next()?;
    if parts.next().is_none()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && counter.bytes().all(|b| b.is_ascii_digit())
    {
        Some((language, pid, counter))
    } else {
        None
    }
}

fn remove_interrupted_temp_query_install(
    queries_parent: &Path,
    language: &str,
    tmp_dir: &Path,
) -> Result<(), QueryInstallError> {
    validate_safe_language_name(language)?;
    let Some(name) = tmp_dir.file_name().and_then(|name| name.to_str()) else {
        return Ok(());
    };
    let Some((tmp_language, pid, _)) = generated_temp_parts(name) else {
        return Ok(());
    };
    if tmp_language != language || process_is_running(pid) {
        return Ok(());
    }

    let _replace_lock = QueryReplaceLockGuard::acquire(queries_parent, language)?;
    match fs::remove_dir_all(tmp_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(QueryInstallError::IoError(e)),
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn process_is_running(pid: &str) -> bool {
    let Ok(pid) = pid.parse::<i32>() else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
        Ok(()) | Err(nix::errno::Errno::EPERM) => true,
        Err(nix::errno::Errno::ESRCH) => false,
        Err(_) => true,
    }
}

#[cfg(not(unix))]
pub(crate) fn process_is_running(pid: &str) -> bool {
    // No portable std API can test another process's liveness. Be
    // conservative: generated temp names contain numeric PIDs, so treat them
    // as possibly live and leave cleanup to a future platform-specific pass.
    pid.parse::<u32>().is_ok()
}

fn recover_interrupted_query_install(
    queries_parent: &Path,
    language: &str,
) -> Result<(), QueryInstallError> {
    validate_safe_language_name(language)?;
    if uninstall_tombstone_path(queries_parent, language).is_file() {
        return Ok(());
    }
    let queries_dir = queries_parent.join(language);
    if queries_dir.exists() {
        return Ok(());
    }

    let _replace_lock = QueryReplaceLockGuard::acquire(queries_parent, language)?;
    if uninstall_tombstone_path(queries_parent, language).is_file() {
        return Ok(());
    }
    if queries_dir.exists() {
        return Ok(());
    }

    // Select the backup UNDER the lock: chosen before it, a concurrent
    // uninstall/cleanup could delete the directory between selection and the
    // rename, turning a clean "nothing to restore" into a NotFound error.
    let Some(backup_dir) = newest_complete_backup_dir(queries_parent, language)? else {
        return Ok(());
    };

    let ownership = backup_ownership_sidecar(&backup_dir);
    match fs::rename(&backup_dir, queries_dir) {
        Ok(()) => {}
        // The backup vanished after selection (external cleanup — the lock
        // only serializes kakehashi's own installers): nothing to restore,
        // but drop the now-orphaned ownership sidecar so markers don't
        // accumulate under queries/ (idempotent if it is already gone).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = fs::remove_file(ownership);
            return Ok(());
        }
        Err(e) => return Err(QueryInstallError::IoError(e)),
    }
    let _ = fs::remove_file(ownership);
    Ok(())
}

/// Drop backups left behind by an install that died after publishing a query
/// directory but before committing.
///
/// [`recover_interrupted_query_install`] restores a backup only when the live
/// directory is missing. Once the publish landed, the entry it displaced is
/// superseded — and invisible to that recovery for exactly that reason — so
/// without this it would sit under `queries/` until the user uninstalled the
/// language by name. An install publishes one such backup per language in the
/// `; inherits:` chain, so the leak is per-chain, not per-install.
///
/// Only backups whose owning process is gone are collected, mirroring
/// [`remove_interrupted_temp_query_install`]; a live install's backup is still
/// its rollback target. As there, `process_is_running` is conservative off
/// unix, so nothing is collected there.
fn collect_superseded_backups(
    queries_parent: &Path,
    language: &str,
) -> Result<(), QueryInstallError> {
    validate_safe_language_name(language)?;
    // "Superseded" means a *complete* directory took the backup's place. A live
    // directory that is merely present is not enough: an interrupted uninstall
    // can leave a partially emptied one, and then the backup is the only intact
    // copy — the same reason `newest_complete_backup_dir` refuses to restore an
    // incomplete backup, applied in the other direction. A publish always
    // produces a complete directory, so this still covers the case the sweep
    // exists for.
    if !query_install_is_complete(&queries_parent.join(language)) {
        return Ok(());
    }

    let _replace_lock = QueryReplaceLockGuard::acquire(queries_parent, language)?;
    // Re-check under the lock: a concurrent uninstall may have removed the
    // directory, which makes these backups restore candidates again.
    if !query_install_is_complete(&queries_parent.join(language)) {
        return Ok(());
    }

    let entries = match fs::read_dir(queries_parent) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(QueryInstallError::IoError(e)),
    };
    for entry in entries {
        // Propagated, not skipped: a sweep that reports success over entries it
        // could not even read is how residue it never saw becomes permanent.
        let entry = entry.map_err(QueryInstallError::IoError)?;
        let path = entry.path();
        // Any shape, as in uninstall's sweep: a displaced regular file is a
        // backup too, and `discard_backup_entry` takes one.
        if !backup_is_owned(&path) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some((backup_language, pid, _)) = generated_backup_parts(name) else {
            continue;
        };
        if backup_language != language || process_is_running(pid) {
            continue;
        }
        discard_backup_entry(&path);
    }
    Ok(())
}

/// Serialize one language's install against another install or an uninstall.
///
/// The per-directory replace lock covers a single query directory, so it cannot
/// order the two artifacts a language is made of. Without something wider, an
/// uninstall that removed the queries and then the parser could interleave with
/// an install that published them in the same order, and both would report
/// success over a half-removed language; two forced installs could likewise
/// cross and leave one's parser beside the other's queries.
///
/// Held by an install from before it publishes anything until it commits, and
/// by an uninstall across both removals. It is a different file from the
/// replace lock — the operations it covers take that one underneath, and
/// `flock` blocks a second descriptor even within one process.
pub fn lock_language(data_dir: &Path, language: &str) -> Result<LanguageLock, QueryInstallError> {
    let (file, queries_parent) = open_language_lock_file(data_dir, language)?;
    file.lock()?;
    Ok(LanguageLock {
        _file: file,
        queries_parent,
        language: language.to_string(),
    })
}

/// A shared [`lock_language`] without the wait.
///
/// For callers that must not block — the LSP's async path — and that only need
/// to know whether the language is settled. The guard is returned rather than
/// the answer, because releasing it before reading the artifacts would put the
/// whole publish back inside the window.
fn try_lock_language(data_dir: &Path, language: &str) -> LanguageLockProbe {
    if !is_safe_language_name(language) {
        // Nothing this module manages can be under such a name, so there is no
        // on-disk state to call settled — and a caller that believed otherwise
        // would go on to build paths out of it.
        return LanguageLockProbe::UnusableName;
    }
    let (file, queries_parent) = match open_language_lock_file(data_dir, language) {
        Ok(opened) => opened,
        // The data directory cannot be written at all. Nobody can be publishing
        // into it either, so what is on disk is settled — answering otherwise
        // would make a perfectly good preinstalled language unusable.
        Err(QueryInstallError::IoError(e))
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            return LanguageLockProbe::Unlockable;
        }
        // Anything else — out of descriptors, an I/O error — says nothing about
        // whether an install is in flight, so do not pretend it does.
        Err(_) => return LanguageLockProbe::Unavailable,
    };
    // Shared: probes only read, so they must not see each other as busy.
    // Installs and uninstalls lock exclusively and still exclude them.
    match file.try_lock_shared() {
        Ok(()) => LanguageLockProbe::Idle(LanguageLock {
            _file: file,
            queries_parent,
            language: language.to_string(),
        }),
        // Only contention means an install or uninstall holds the language:
        // probes share the lock, so they never contend. A filesystem that
        // cannot do advisory locks at all — some NFS and FUSE mounts — errors
        // here too, and calling that busy would make every language on such a
        // mount read as unusable while the repair it triggers fails for the
        // same reason. Nobody can lock there, so nobody can publish there.
        Err(std::fs::TryLockError::WouldBlock) => LanguageLockProbe::Busy,
        Err(std::fs::TryLockError::Error(_)) => LanguageLockProbe::Unlockable,
    }
}

/// What [`try_lock_language`] found.
enum LanguageLockProbe {
    /// No install holds the lock, and none can take it while this shared
    /// guard lives; other probes may hold it too.
    Idle(LanguageLock),
    /// An install (staging or publishing) or uninstall holds the language
    /// exclusively: what is on disk can still change or be rolled back.
    Busy,
    /// The lock cannot be taken at all, so nothing can be publishing either.
    /// Whatever is on disk is as settled as it will ever be.
    Unlockable,
    /// The name is not one this module could have installed under.
    UnusableName,
    /// The lock could not be probed for a reason that says nothing about
    /// whether an install is in flight — no descriptors left, an I/O error.
    Unavailable,
}

/// Open (creating if needed) the file behind a language's lock.
///
/// The lock lives beside the query directories, so the directory has to exist
/// to take it. Staging already created it; this also covers a caller that
/// skipped straight here.
fn open_language_lock_file(
    data_dir: &Path,
    language: &str,
) -> Result<(fs::File, PathBuf), QueryInstallError> {
    validate_safe_language_name(language)?;
    let queries_parent = data_dir.join("queries");
    fs::create_dir_all(&queries_parent)?;
    let path = queries_parent.join(format!(".{}{}", language, LANGUAGE_LOCK_SUFFIX));
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    Ok((file, queries_parent))
}

/// Take [`lock_language`] for every language an install depends on.
///
/// `languages` must be sorted: two installs whose dependency sets overlap
/// acquire the same exclusive locks in the same order, so they queue instead of
/// deadlocking. Holding the parents' locks too is what stops an install of one
/// language from publishing over — or uninstalling — a base language another
/// install has already decided to rely on.
pub(crate) fn lock_languages(
    data_dir: &Path,
    languages: &[String],
) -> Result<Vec<LanguageLock>, QueryInstallError> {
    debug_assert!(
        languages.windows(2).all(|pair| pair[0] <= pair[1]),
        "dependency locks must be acquired in sorted order"
    );
    languages
        .iter()
        .map(|language| lock_language(data_dir, language))
        .collect()
}

/// Exclusive claim on one language's artifacts. See [`lock_language`].
pub struct LanguageLock {
    _file: fs::File,
    queries_parent: PathBuf,
    language: String,
}

impl LanguageLock {
    /// Whether an uninstall claimed this language before the lock was taken.
    ///
    /// Publishing over that would resurrect half of what the user removed, so
    /// an install that sees it gives up instead.
    pub fn language_was_uninstalled(&self) -> bool {
        uninstall_tombstone_path(&self.queries_parent, &self.language).is_file()
    }
}

fn uninstall_tombstone_path(queries_parent: &Path, language: &str) -> PathBuf {
    queries_parent.join(format!(".{language}{QUERY_UNINSTALL_TOMBSTONE_SUFFIX}"))
}

fn write_uninstall_tombstone(
    queries_parent: &Path,
    language: &str,
) -> Result<(), QueryInstallError> {
    validate_safe_language_name(language)?;
    let path = uninstall_tombstone_path(queries_parent, language);
    // Existence records uninstall intent; marker contents are never read.
    // Create exclusively so an existing leaf is never opened for writing,
    // including a symlink swapped in before open. Parent symlinks are allowed.
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(&path)?.is_file() {
                return Ok(());
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing non-regular uninstall tombstone {path:?}"),
            )
            .into());
        }
        Err(error) => return Err(error.into()),
    };
    file.write_all(b"ok\n")?;
    Ok(())
}

fn clear_uninstall_tombstone(
    queries_parent: &Path,
    language: &str,
) -> Result<(), QueryInstallError> {
    validate_safe_language_name(language)?;
    let _replace_lock = if queries_parent.exists() {
        Some(QueryReplaceLockGuard::acquire(queries_parent, language)?)
    } else {
        None
    };
    match fs::remove_file(uninstall_tombstone_path(queries_parent, language)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(QueryInstallError::IoError(e)),
    }
}

/// Clear a base language's uninstall tombstone while holding that language's
/// lock.
///
/// Staging clears the tombstone of every base language it is about to fetch, so
/// the later publish is not refused by a marker left by an old uninstall. Doing
/// it without the language's own lock let it land *inside* a running
/// `language uninstall` — between the marker that uninstall writes and the
/// parser it removes — after which the uninstall reported success while this
/// install went on to republish what it had just removed. Taking the lock orders
/// the two: either the uninstall finishes first and this install knowingly
/// refetches the base language it needs, or it supersedes this install through
/// the tombstone check the publish makes under the same lock.
fn clear_uninstall_tombstone_for_dependency(
    data_dir: &Path,
    language: &str,
) -> Result<(), QueryInstallError> {
    let _transaction = lock_language(data_dir, language)?;
    clear_uninstall_tombstone(&data_dir.join("queries"), language)
}

pub fn clear_uninstall_tombstone_for_install(
    data_dir: &Path,
    language: &str,
) -> Result<(), QueryInstallError> {
    clear_uninstall_tombstone(&data_dir.join("queries"), language)
}

fn backup_is_owned(path: &Path) -> bool {
    backup_ownership_sidecar(path).is_file()
}

fn newest_complete_backup_dir(
    queries_parent: &Path,
    language: &str,
) -> Result<Option<PathBuf>, QueryInstallError> {
    let entries = match fs::read_dir(queries_parent) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(QueryInstallError::IoError(e)),
    };
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !generated_backup_matches_language(name, language) {
            continue;
        }
        if !backup_is_owned(&path) || !query_install_is_complete(&path) {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if newest
            .as_ref()
            .is_none_or(|(current, _)| modified > *current)
        {
            newest = Some((modified, path));
        }
    }

    Ok(newest.map(|(_, path)| path))
}

fn write_query_file(file_path: &Path, content: &str) -> Result<(), QueryInstallError> {
    let mut file = fs::File::create(file_path)?;
    file.write_all(content.as_bytes())?;
    Ok(())
}

fn write_install_marker(queries_dir: &Path) -> Result<(), QueryInstallError> {
    let mut file = fs::File::create(queries_dir.join(QUERY_INSTALL_COMPLETE_MARKER))?;
    file.write_all(b"ok\n")?;
    Ok(())
}

fn backup_ownership_sidecar(backup_dir: &Path) -> PathBuf {
    backup_dir.with_file_name(format!(
        "{}{}",
        backup_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(".query.backup"),
        QUERY_BACKUP_OWNERSHIP_MARKER
    ))
}

fn write_backup_ownership_marker(backup_dir: &Path) -> Result<(), QueryInstallError> {
    let mut file = fs::File::create(backup_ownership_sidecar(backup_dir))?;
    file.write_all(b"ok\n")?;
    Ok(())
}

/// [`write_uninstall_tombstone`] for tests in sibling modules.
#[cfg(test)]
pub(crate) fn write_uninstall_tombstone_for_tests(
    queries_parent: &Path,
    language: &str,
) -> Result<(), QueryInstallError> {
    write_uninstall_tombstone(queries_parent, language)
}

#[cfg(test)]
pub(crate) fn write_install_marker_for_tests(queries_dir: &Path) -> Result<(), QueryInstallError> {
    write_install_marker(queries_dir)
}

enum PublishQueryDirOutcome {
    /// The staged directory is now the live one. `backup` holds the directory
    /// it displaced, kept until the install commits so a later failure can put
    /// it back.
    Published {
        backup: Option<PathBuf>,
    },
    AlreadyComplete,
    Uninstalled,
}

fn publish_query_dir(
    tmp_queries_dir: &Path,
    queries_dir: &Path,
    language: &str,
    force: bool,
) -> Result<PublishQueryDirOutcome, QueryInstallError> {
    let _replace_lock = QueryReplaceLockGuard::acquire(
        queries_dir
            .parent()
            .ok_or_else(|| QueryInstallError::IoError(std::io::Error::other("missing parent")))?,
        language,
    )?;

    if !force && query_install_is_complete(queries_dir) {
        return Ok(PublishQueryDirOutcome::AlreadyComplete);
    }
    if uninstall_tombstone_path(
        queries_dir
            .parent()
            .ok_or_else(|| QueryInstallError::IoError(std::io::Error::other("missing parent")))?,
        language,
    )
    .is_file()
    {
        return Ok(PublishQueryDirOutcome::Uninstalled);
    }

    if !queries_dir.exists() {
        fs::rename(tmp_queries_dir, queries_dir)?;
        return Ok(PublishQueryDirOutcome::Published { backup: None });
    }

    let backup_dir = unique_backup_query_dir(queries_dir, language);
    write_backup_ownership_marker(&backup_dir)?;
    if let Err(e) = fs::rename(queries_dir, &backup_dir) {
        let _ = fs::remove_file(backup_ownership_sidecar(&backup_dir));
        // The target vanished between the exists() check above and this
        // rename (external cleanup — the lock only serializes kakehashi's own
        // installers): nothing to back up, so publish the staged dir instead
        // of aborting the install.
        if e.kind() == std::io::ErrorKind::NotFound {
            fs::rename(tmp_queries_dir, queries_dir)?;
            return Ok(PublishQueryDirOutcome::Published { backup: None });
        }
        return Err(QueryInstallError::IoError(e));
    }

    if let Err(e) = fs::rename(tmp_queries_dir, queries_dir) {
        match fs::rename(&backup_dir, queries_dir) {
            Ok(()) => {
                let _ = fs::remove_file(backup_ownership_sidecar(&backup_dir));
            }
            Err(rollback_error) => {
                // The live directory was moved aside and neither the staged copy
                // nor the original could be put in its place. The language has
                // no queries at all now, and the caller has to say where the
                // previous ones went — a typed error rather than a message,
                // because "nothing was published" would be a lie.
                return Err(QueryInstallError::PreviousQueriesStranded {
                    language: language.to_string(),
                    backup: backup_dir,
                    reason: format!(
                        "failed to publish staged queries: {e}; failed to restore backup: \
                         {rollback_error}"
                    ),
                });
            }
        }
        return Err(QueryInstallError::IoError(e));
    }

    // The backup outlives this function: it is dropped by
    // `PublishedQueryInstall::commit` once every language in the install has
    // been published. A process killed inside that window strands it —
    // `recover_interrupted_query_install` will not restore it, `queries_dir`
    // exists again — which is what `collect_superseded_backups` sweeps up.
    Ok(PublishQueryDirOutcome::Published {
        backup: Some(backup_dir),
    })
}

struct QueryReplaceLockGuard {
    _file: fs::File,
}

impl QueryReplaceLockGuard {
    fn acquire(queries_parent: &Path, language: &str) -> Result<Self, QueryInstallError> {
        validate_safe_language_name(language)?;
        let path = queries_parent.join(format!(".{}.replace.lock", language));
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        file.lock()?;
        Ok(Self { _file: file })
    }
}

/// Download a file from a URL.
fn download_file(url: &str, http_policy: QueryHttpPolicy) -> Result<String, QueryInstallError> {
    validate_url_http_policy(url, http_policy)?;
    let agent = match http_policy {
        QueryHttpPolicy::HttpsOnly => agent_with_timeout(QUERY_HTTP_TIMEOUT),
        #[cfg(test)]
        QueryHttpPolicy::AllowHttpForTests => agent_with_timeout_allowing_http(QUERY_HTTP_TIMEOUT),
    };

    let mut response = agent.get(url).call().map_err(|e| match e {
        ureq::Error::StatusCode(code) => QueryInstallError::HttpStatus {
            code,
            url: url.to_string(),
        },
        ureq::Error::RequireHttpsOnly(_) => QueryInstallError::HttpsOnly {
            url: url.to_string(),
        },
        e => QueryInstallError::HttpError(format!("{e} for {url}")),
    })?;

    response
        .body_mut()
        .read_to_string()
        .map_err(|e| QueryInstallError::HttpError(format!("{e} for {url}")))
}

#[cfg(test)]
mod staging_tests {
    use super::*;
    use tempfile::TempDir;

    /// Entries under `queries/` that an install is expected to leave behind.
    ///
    /// The per-language locks are long-lived by design: they serialize
    /// concurrent installers and are reused, so they are not install residue.
    fn residue(queries_parent: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(queries_parent)
            .expect("read queries parent")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| !name.ends_with(".lock"))
            .collect();
        names.sort();
        names
    }

    /// Stage a query directory by hand, without touching the network.
    fn stage(queries_parent: &Path, language: &str, contents: &str, force: bool) -> StagedQueryDir {
        fs::create_dir_all(queries_parent).expect("create queries parent");
        let tmp_dir = create_unique_temp_query_dir(queries_parent, language).expect("stage dir");
        fs::write(tmp_dir.join("highlights.scm"), contents).expect("write staged highlights");
        write_install_marker(&tmp_dir).expect("write staged marker");
        StagedQueryDir {
            language: language.to_string(),
            queries_dir: queries_parent.join(language),
            force,
            tmp: TempQueryDirGuard { path: tmp_dir },
        }
    }

    /// An install abandoned before publication must leave `queries/` exactly as
    /// it was — including for the inherited parents staged alongside the
    /// requested language.
    #[test]
    fn dropping_a_staged_install_publishes_nothing() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_parent.join("child"),
            files_downloaded: vec!["highlights.scm".to_string()],
            requested_already_complete: false,
            entries: vec![
                stage(&queries_parent, "child", "; inherits: parent\n", false),
                stage(&queries_parent, "parent", "(comment) @comment\n", false),
            ],
            dependencies: vec!["child".to_string(), "parent".to_string()],
            queries_parent: queries_parent.clone(),
        };

        drop(staged);

        let leftovers = residue(&queries_parent);
        assert!(
            leftovers.is_empty(),
            "an unpublished staged install must leave nothing behind, found {:?}",
            leftovers
        );
    }

    /// Rolling back an install that replaced existing queries must put the
    /// previous directory back and drop the ownership sidecar, so the next run
    /// sees a clean data dir rather than an orphaned backup.
    #[test]
    fn rolling_back_a_publish_restores_the_previous_queries() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let queries_dir = queries_parent.join("child");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "previous").unwrap();
        write_install_marker(&queries_dir).unwrap();
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_parent.join("child"),
            files_downloaded: vec!["highlights.scm".to_string()],
            requested_already_complete: false,
            entries: vec![stage(&queries_parent, "child", "replacement", true)],
            dependencies: Vec::new(),
            queries_parent: queries_parent.clone(),
        };

        let published = staged.publish().expect("publish should succeed");
        assert_eq!(
            fs::read_to_string(queries_dir.join("highlights.scm")).unwrap(),
            "replacement",
            "publish must make the staged queries visible"
        );
        assert_eq!(published.rollback(), RollbackOutcome::Undone);

        assert_eq!(
            fs::read_to_string(queries_dir.join("highlights.scm")).unwrap(),
            "previous",
            "rollback must restore the queries that were there before"
        );
        let leftovers: Vec<_> = residue(&queries_parent)
            .into_iter()
            .filter(|name| name != "child")
            .collect();
        assert!(
            leftovers.is_empty(),
            "rollback must not strand a backup or its sidecar, found {:?}",
            leftovers
        );
    }

    /// The requested language had no queries before, so rollback must remove it
    /// again — leaving it behind is exactly the half-installed state staging
    /// exists to prevent. Its inherited parent stays: another install may
    /// already have skipped staging its own copy because ours was there.
    #[test]
    fn rolling_back_a_first_install_removes_only_the_requested_queries() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_parent.join("child"),
            files_downloaded: vec!["highlights.scm".to_string()],
            requested_already_complete: false,
            entries: vec![
                stage(&queries_parent, "child", "; inherits: parent\n", false),
                stage(&queries_parent, "parent", "(comment) @comment\n", false),
            ],
            dependencies: vec!["child".to_string(), "parent".to_string()],
            queries_parent: queries_parent.clone(),
        };

        let _ = staged.publish().expect("publish should succeed").rollback();

        assert!(
            !queries_parent.join("child").exists(),
            "the requested language must not stay published"
        );
        assert_eq!(
            residue(&queries_parent),
            vec!["parent".to_string()],
            "an inherited parent must survive, with no backup or sidecar beside it"
        );
    }

    /// A published install that is neither committed nor rolled back — only a
    /// panic gets here — must still drop the directories it displaced, because
    /// nothing else collects them once the live directory is back in place.
    #[test]
    fn dropping_a_published_install_discards_the_backups() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let queries_dir = queries_parent.join("child");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "previous").unwrap();
        write_install_marker(&queries_dir).unwrap();
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_dir.clone(),
            files_downloaded: vec!["highlights.scm".to_string()],
            requested_already_complete: false,
            entries: vec![stage(&queries_parent, "child", "replacement", true)],
            dependencies: Vec::new(),
            queries_parent: queries_parent.clone(),
        };

        drop(staged.publish().expect("publish should succeed"));

        assert_eq!(
            fs::read_to_string(queries_dir.join("highlights.scm")).unwrap(),
            "replacement",
            "an abandoned publish keeps the queries it made visible"
        );
        assert_eq!(
            residue(&queries_parent),
            vec!["child".to_string()],
            "the displaced directory and its sidecar must not be stranded"
        );
    }

    /// The chain check is what a caller needs before deciding a language is
    /// ready: its own queries being complete says nothing about the parents its
    /// load will go looking for.
    #[test]
    fn the_inheritance_chain_decides_completeness() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let child_dir = queries_parent.join("child");
        fs::create_dir_all(&child_dir).unwrap();
        fs::write(child_dir.join("highlights.scm"), "; inherits: parent\n").unwrap();
        write_install_marker(&child_dir).unwrap();

        assert!(
            query_install_is_complete(&child_dir),
            "the language's own queries are complete"
        );
        assert!(
            lock_complete_chain(temp.path(), "child", &[]).is_none(),
            "but the parent it inherits is missing"
        );

        let parent_dir = queries_parent.join("parent");
        fs::create_dir_all(&parent_dir).unwrap();
        fs::write(parent_dir.join("highlights.scm"), "(comment) @comment\n").unwrap();
        write_install_marker(&parent_dir).unwrap();

        assert!(lock_complete_chain(temp.path(), "child", &[]).is_some());
    }

    /// A cycle among on-disk files is the loader's problem to report; treating
    /// it as incomplete would make every caller reinstall forever.
    #[test]
    fn an_inheritance_cycle_does_not_read_as_incomplete() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        for (language, inherits) in [("cyc_a", "cyc_b"), ("cyc_b", "cyc_a")] {
            let dir = queries_parent.join(language);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("highlights.scm"),
                format!("; inherits: {}\n", inherits),
            )
            .unwrap();
            write_install_marker(&dir).unwrap();
        }

        assert!(
            lock_complete_chain(temp.path(), "cyc_a", &[]).is_some(),
            "a cycle is the loader's problem to report, not a reason to reinstall forever"
        );
    }

    /// Publishing can fail after it has already moved the live queries aside,
    /// leaving the language with none. Reaching that needs two renames to fail
    /// in a row, so what is pinned here is the part that matters to whoever
    /// hits it: the error says where the previous queries went.
    #[test]
    fn the_stranded_queries_error_names_the_backup() {
        let error = QueryInstallError::PreviousQueriesStranded {
            language: "lua".to_string(),
            backup: PathBuf::from("/data/queries/.lua.42.0.backup"),
            reason: "rename failed".to_string(),
        };

        let reported = error.to_string();
        assert!(
            reported.contains("'lua' now has no queries"),
            "the message must not read as a routine failure: {reported}"
        );
        assert!(
            reported.contains(".lua.42.0.backup"),
            "and it must say where to find them: {reported}"
        );
    }

    /// Clearing a base language's tombstone goes through that language's own
    /// lock, so it cannot land inside a running uninstall of it. The lock is
    /// released again, or the staging that follows would block on itself.
    #[test]
    fn clearing_a_dependency_tombstone_takes_and_releases_its_lock() {
        let temp = TempDir::new().unwrap();
        let data_dir = temp.path();
        let queries_parent = data_dir.join("queries");
        fs::create_dir_all(&queries_parent).unwrap();
        write_uninstall_tombstone(&queries_parent, "parent").unwrap();

        clear_uninstall_tombstone_for_dependency(data_dir, "parent").unwrap();

        assert!(
            !uninstall_tombstone_path(&queries_parent, "parent").is_file(),
            "the tombstone must be gone"
        );
        assert!(
            matches!(
                try_lock_language(data_dir, "parent"),
                LanguageLockProbe::Idle(_)
            ),
            "and the lock it took must be free again"
        );
    }

    /// A query file that exists but cannot be read is not the same as a
    /// language with no parents: answering "no parents" would let a caller call
    /// the chain complete on a file it never saw.
    #[test]
    #[cfg(unix)]
    fn an_unreadable_query_file_makes_the_chain_undecidable() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let queries_dir = temp.path().join("queries").join("child");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "(x) @y\n").unwrap();
        write_install_marker(&queries_dir).unwrap();
        let injections = queries_dir.join("injections.scm");
        fs::write(&injections, "; inherits: parent\n").unwrap();
        let mut permissions = fs::metadata(&injections).unwrap().permissions();
        permissions.set_mode(0o000);
        fs::set_permissions(&injections, permissions).unwrap();

        let parents = inherited_languages_on_disk(&queries_dir);
        let chained = lock_complete_chain(temp.path(), "child", &[]).is_some();

        // Restore before asserting so a failure cannot leave the file locked.
        let mut permissions = fs::metadata(&injections).unwrap().permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(&injections, permissions).unwrap();
        assert!(parents.is_none(), "an unreadable kind hides its parents");
        assert!(
            !chained,
            "so the chain cannot be called complete on the strength of it"
        );
    }

    /// A base language that is mid-publish, or missing, makes the whole chain
    /// unusable — and the guards must be released when the answer is no, or the
    /// install that follows would block on them.
    #[test]
    fn locking_a_chain_reports_and_releases() {
        let temp = TempDir::new().unwrap();
        let data_dir = temp.path();
        let queries_parent = data_dir.join("queries");
        for (language, content) in [
            ("child", "; inherits: parent\n"),
            ("parent", "(comment) @comment\n"),
        ] {
            let dir = queries_parent.join(language);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("highlights.scm"), content).unwrap();
            write_install_marker(&dir).unwrap();
        }

        let held = lock_complete_chain(data_dir, "child", &[]).expect("a complete chain locks");
        assert_eq!(held.len(), 2, "both languages in the chain are held");
        let (publisher, _) = open_language_lock_file(data_dir, "parent").unwrap();
        assert!(
            matches!(publisher.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            "an install cannot publish the base language, which is the point"
        );
        // Probes only read: a concurrent open of another language sharing
        // the base must not read this probe as an install in flight.
        assert!(
            lock_complete_chain(data_dir, "child", &[]).is_some(),
            "a second probe still judges the chain"
        );
        drop(held);

        // A base language mid-publish makes the chain unusable...
        let publishing_parent = lock_language(data_dir, "parent").unwrap();
        assert!(lock_complete_chain(data_dir, "child", &[]).is_none());
        drop(publishing_parent);
        assert!(
            lock_complete_chain(data_dir, "child", &[]).is_some(),
            "and usable again once it is done"
        );

        // ...as does one that is simply gone.
        fs::remove_dir_all(queries_parent.join("parent")).unwrap();
        assert!(lock_complete_chain(data_dir, "child", &[]).is_none());
        assert!(
            matches!(
                try_lock_language(data_dir, "child"),
                LanguageLockProbe::Idle(_)
            ),
            "a chain that answered no must not leave its locks held"
        );
    }

    /// A data directory nothing can write to has nothing in flight either, so
    /// its languages must still read as settled — answering "busy" there would
    /// make a read-only installation unusable.
    #[test]
    #[cfg(unix)]
    fn an_unlockable_data_dir_is_settled() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        fs::create_dir_all(&queries_parent).unwrap();
        let mut permissions = fs::metadata(&queries_parent).unwrap().permissions();
        permissions.set_mode(0o500);
        fs::set_permissions(&queries_parent, permissions).unwrap();

        let probe = try_lock_language(temp.path(), "lua");

        let settled = matches!(probe, LanguageLockProbe::Unlockable);
        // Restore before asserting, so a failure does not leave an
        // undeletable directory behind for the whole test run.
        let mut permissions = fs::metadata(&queries_parent).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&queries_parent, permissions).unwrap();
        assert!(
            settled,
            "an unwritable data dir cannot have a publish in flight"
        );
    }

    /// A language nobody is publishing can be claimed without waiting; one an
    /// install holds cannot, because that install can still roll it back.
    #[test]
    fn a_publish_in_flight_is_visible_without_waiting_for_it() {
        let temp = TempDir::new().unwrap();
        let data_dir = temp.path();

        let probe = try_lock_language(data_dir, "lua");
        assert!(
            matches!(probe, LanguageLockProbe::Idle(_)),
            "a language nobody has touched is settled"
        );
        drop(probe);

        let lock = lock_language(data_dir, "lua").unwrap();
        assert!(
            matches!(try_lock_language(data_dir, "lua"), LanguageLockProbe::Busy),
            "a held lock means an install is between publishing and committing"
        );
        drop(lock);
        assert!(
            matches!(
                try_lock_language(data_dir, "lua"),
                LanguageLockProbe::Idle(_)
            ),
            "and it is settled again once that install is done"
        );
    }

    /// Staging does not copy queries it found complete, so nothing else would
    /// notice an uninstall removing them before the publish.
    #[test]
    fn a_skipped_dependency_is_rechecked() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let queries_dir = queries_parent.join("child");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "complete").unwrap();
        write_install_marker(&queries_dir).unwrap();
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_dir.clone(),
            files_downloaded: Vec::new(),
            requested_already_complete: true,
            entries: Vec::new(),
            dependencies: vec!["child".to_string()],
            queries_parent: queries_parent.clone(),
        };

        assert_eq!(staged.unstable_dependency(), None);
        fs::remove_dir_all(&queries_dir).unwrap();
        assert_eq!(
            staged.unstable_dependency(),
            Some("child"),
            "queries removed after staging must not pass as already installed"
        );
    }

    /// A skipped language that grew a new base language while this install was
    /// staging is as unstable as one that vanished: the new base was never
    /// discovered, so it is neither locked nor checked, and publishing over it
    /// would report success on a chain nobody was holding still.
    #[test]
    fn a_skipped_dependency_that_gained_a_parent_is_rechecked() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let parent_dir = queries_parent.join("parent");
        fs::create_dir_all(&parent_dir).unwrap();
        fs::write(parent_dir.join("highlights.scm"), "(comment) @comment\n").unwrap();
        write_install_marker(&parent_dir).unwrap();
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_parent.join("child"),
            files_downloaded: vec!["highlights.scm".to_string()],
            requested_already_complete: false,
            entries: vec![stage(
                &queries_parent,
                "child",
                "; inherits: parent\n",
                false,
            )],
            dependencies: vec!["child".to_string(), "parent".to_string()],
            queries_parent: queries_parent.clone(),
        };

        assert_eq!(staged.unstable_dependency(), None);

        // Someone force-reinstalls the parent, and its new queries inherit a
        // language this install never saw.
        fs::write(
            parent_dir.join("highlights.scm"),
            "; inherits: grandparent\n(comment) @comment\n",
        )
        .unwrap();

        assert_eq!(
            staged.unstable_dependency(),
            Some("parent"),
            "a base language that gained a parent must stop the publish"
        );
    }

    /// A base language the requested one inherits counts too: staging skipped
    /// it because it was complete, and losing it leaves a dangling
    /// `; inherits:` behind an install that reported success.
    #[test]
    fn a_skipped_inherited_parent_is_rechecked() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_parent.join("child"),
            files_downloaded: vec!["highlights.scm".to_string()],
            requested_already_complete: false,
            entries: vec![stage(
                &queries_parent,
                "child",
                "; inherits: parent\n",
                false,
            )],
            dependencies: vec!["child".to_string(), "parent".to_string()],
            queries_parent: queries_parent.clone(),
        };

        assert_eq!(
            staged.unstable_dependency(),
            Some("parent"),
            "a base language that is neither staged nor on disk must be caught"
        );
    }

    /// A staged language is checked from its prepared copy, not a missing live directory.
    #[test]
    fn a_staged_requested_language_is_checked_from_its_prepared_copy() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_parent.join("child"),
            files_downloaded: vec!["highlights.scm".to_string()],
            requested_already_complete: false,
            entries: vec![stage(&queries_parent, "child", "staged", false)],
            dependencies: vec!["child".to_string()],
            queries_parent: queries_parent.clone(),
        };

        assert_eq!(staged.unstable_dependency(), None);
    }

    /// Yielding to a copy that appeared while this install was busy is right
    /// only when that copy needs the same base languages. One that inherits
    /// something this install never discovered leaves that language unlocked
    /// and unchecked — the dangling chain the dependency set exists to prevent.
    #[test]
    fn yielding_to_a_winner_that_changed_the_chain_fails_the_publish() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_parent.join("child"),
            files_downloaded: vec!["highlights.scm".to_string()],
            requested_already_complete: false,
            entries: vec![
                stage(&queries_parent, "child", "; inherits: parent\n", false),
                stage(&queries_parent, "parent", "(comment) @comment\n", false),
            ],
            dependencies: vec!["child".to_string(), "parent".to_string()],
            queries_parent: queries_parent.clone(),
        };
        // Someone else finishes `parent` first, with queries that inherit a
        // language this install never staged or locked.
        let parent_dir = queries_parent.join("parent");
        fs::create_dir_all(&parent_dir).unwrap();
        fs::write(
            parent_dir.join("highlights.scm"),
            "; inherits: grandparent\n(comment) @comment\n",
        )
        .unwrap();
        write_install_marker(&parent_dir).unwrap();

        let Err(failure) = staged.publish() else {
            panic!("a winner that changed the chain must fail the publish");
        };
        assert!(
            matches!(&failure.error, QueryInstallError::DependencyChanged(language) if language == "parent")
        );
        assert!(
            !queries_parent.join("child").exists(),
            "and the requested language must not be left published"
        );
    }

    /// `--force` replaces the requested language, not the base languages it
    /// inherits: staging decided a parent was missing, and by publish time a
    /// concurrent install may have filled it in. Forcing over that would
    /// destroy a copy this install never intended to touch.
    #[test]
    fn forcing_the_requested_language_leaves_an_inherited_parent_alone() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let parent_dir = queries_parent.join("parent");
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_parent.join("child"),
            files_downloaded: vec!["highlights.scm".to_string()],
            requested_already_complete: false,
            entries: vec![
                stage(&queries_parent, "child", "; inherits: parent\n", true),
                stage(&queries_parent, "parent", "ours", false),
            ],
            dependencies: vec!["child".to_string(), "parent".to_string()],
            queries_parent: queries_parent.clone(),
        };
        // The parent appears while this install is busy with the parser.
        fs::create_dir_all(&parent_dir).unwrap();
        fs::write(parent_dir.join("highlights.scm"), "theirs").unwrap();
        write_install_marker(&parent_dir).unwrap();

        staged.publish().expect("publish should succeed").commit();

        assert_eq!(
            fs::read_to_string(parent_dir.join("highlights.scm")).unwrap(),
            "theirs",
            "forcing the requested language must not overwrite an inherited parent"
        );
        assert_eq!(
            fs::read_to_string(queries_parent.join("child").join("highlights.scm")).unwrap(),
            "; inherits: parent\n",
            "the requested language is still published"
        );
        assert_eq!(
            residue(&queries_parent),
            vec!["child".to_string(), "parent".to_string()],
            "yielding to the parent must not leave a backup behind"
        );
    }

    /// Publishing stops at the first entry it cannot publish and undoes the
    /// requested language it had already made visible.
    #[test]
    fn publishing_stops_at_an_uninstalled_entry_and_restores_the_earlier_ones() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let queries_dir = queries_parent.join("child");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "previous").unwrap();
        write_install_marker(&queries_dir).unwrap();
        let staged = StagedQueryInstall {
            search_paths: Vec::new(),
            external: Vec::new(),
            language: "child".to_string(),
            install_path: queries_dir.clone(),
            files_downloaded: vec!["highlights.scm".to_string()],
            requested_already_complete: false,
            entries: vec![
                stage(&queries_parent, "child", "replacement", true),
                stage(&queries_parent, "parent", "(comment) @comment\n", false),
            ],
            dependencies: Vec::new(),
            queries_parent: queries_parent.clone(),
        };
        write_uninstall_tombstone(&queries_parent, "parent").unwrap();

        let result = staged.publish();

        assert!(
            matches!(&result, Err(failure) if matches!(&failure.error, QueryInstallError::DependencyChanged(language) if language == "parent")),
            "a tombstoned entry must abort the publish"
        );
        assert_eq!(
            fs::read_to_string(queries_dir.join("highlights.scm")).unwrap(),
            "previous",
            "the already-published requested language must be restored"
        );
        assert_eq!(
            residue(&queries_parent),
            vec![".parent.uninstalled".to_string(), "child".to_string()],
            "no backup or sidecar may be stranded"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A publish moves an existing query-slot entry aside, so a regular file
    /// there becomes a regular-file backup. Discarding it after a successful
    /// publish must take it and its sidecar; `remove_dir_all` alone cannot,
    /// which stranded both with a warning on every such install (#1006).
    #[test]
    fn discarding_a_regular_file_backup_takes_it_and_its_sidecar() {
        let temp = TempDir::new().unwrap();
        let backup = temp.path().join(".lua.1.2.backup");
        fs::write(&backup, "a file that sat in the query slot").unwrap();
        write_backup_ownership_marker(&backup).unwrap();

        discard_backup_entry(&backup);

        assert!(
            fs::symlink_metadata(&backup).is_err(),
            "the displaced file must be removed"
        );
        assert!(
            fs::symlink_metadata(backup_ownership_sidecar(&backup)).is_err(),
            "its ownership sidecar must go with it"
        );
    }

    /// The same backup stranded by an interrupted install is uninstall's to
    /// collect: it is owned (sidecar present) and named for the language.
    #[test]
    fn uninstall_collects_an_owned_regular_file_backup() {
        let temp = TempDir::new().unwrap();
        let data_dir = temp.path().join("data");
        let queries_parent = data_dir.join("queries");
        fs::create_dir_all(&queries_parent).unwrap();
        let backup = queries_parent.join(".lua.1.2.backup");
        fs::write(&backup, "a file that sat in the query slot").unwrap();
        write_backup_ownership_marker(&backup).unwrap();
        let LanguageLockProbe::Idle(lock) = try_lock_language(&data_dir, "lua") else {
            panic!("test language should be unlocked");
        };

        let removal = remove_query_install_and_backups(&lock).unwrap();

        assert!(removal.removed_backups, "the backup was there to remove");
        assert!(fs::symlink_metadata(&backup).is_err());
        assert!(fs::symlink_metadata(backup_ownership_sidecar(&backup)).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn uninstall_refuses_a_tombstone_symlink_without_removing_queries() {
        let temp = TempDir::new().unwrap();
        let data_dir = temp.path().join("data");
        let queries_parent = data_dir.join("queries");
        let queries_dir = queries_parent.join("lua");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "original queries").unwrap();
        let victim = temp.path().join("victim");
        fs::write(&victim, "original victim").unwrap();
        std::os::unix::fs::symlink(&victim, uninstall_tombstone_path(&queries_parent, "lua"))
            .unwrap();
        let LanguageLockProbe::Idle(lock) = try_lock_language(&data_dir, "lua") else {
            panic!("test language should be unlocked");
        };

        let result = remove_query_install_and_backups(&lock);
        assert_eq!(fs::read_to_string(victim).unwrap(), "original victim");
        assert!(result.is_err(), "a symlink leaf must be refused");
        assert_eq!(
            fs::read_to_string(queries_dir.join("highlights.scm")).unwrap(),
            "original queries"
        );
    }

    #[test]
    fn uninstall_tombstone_creation_is_idempotent_without_rewriting_existing_files() {
        let temp = TempDir::new().unwrap();
        let marker = uninstall_tombstone_path(temp.path(), "lua");
        write_uninstall_tombstone(temp.path(), "lua").unwrap();
        assert_eq!(fs::read(&marker).unwrap(), b"ok\n");
        fs::write(&marker, b"existing intent").unwrap();
        write_uninstall_tombstone(temp.path(), "lua").unwrap();
        assert_eq!(fs::read(&marker).unwrap(), b"existing intent");
    }

    #[test]
    fn uninstall_tombstone_refuses_a_directory_leaf() {
        let temp = TempDir::new().unwrap();
        let marker = uninstall_tombstone_path(temp.path(), "lua");
        fs::create_dir(&marker).unwrap();
        fs::write(marker.join("keep"), b"original").unwrap();
        assert!(write_uninstall_tombstone(temp.path(), "lua").is_err());
        assert_eq!(fs::read(marker.join("keep")).unwrap(), b"original");
    }

    #[test]
    #[cfg(unix)]
    fn uninstall_tombstone_refuses_a_dangling_symlink() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("absent-target");
        let marker = uninstall_tombstone_path(temp.path(), "lua");
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        assert!(write_uninstall_tombstone(temp.path(), "lua").is_err());
        assert!(
            fs::symlink_metadata(&marker)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!target.exists());
    }

    #[test]
    #[cfg(unix)]
    fn uninstall_tombstone_allows_a_symlinked_parent_directory() {
        let temp = TempDir::new().unwrap();
        let real_parent = temp.path().join("real-queries");
        let linked_parent = temp.path().join("queries");
        fs::create_dir(&real_parent).unwrap();
        std::os::unix::fs::symlink(&real_parent, &linked_parent).unwrap();
        write_uninstall_tombstone(&linked_parent, "lua").unwrap();
        assert_eq!(
            fs::read(uninstall_tombstone_path(&real_parent, "lua")).unwrap(),
            b"ok\n"
        );
        assert!(
            fs::symlink_metadata(linked_parent)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn remove_dir_all_tolerates_a_confirmed_vanished_dir() {
        // The dir disappearing between the caller's observation and the
        // removal (external cleanup) must read as already-removed, not fail
        // the uninstall.
        let temp = TempDir::new().unwrap();
        let gone = temp.path().join("never-created");

        assert!(
            matches!(remove_dir_all_tolerating_vanished(&gone), Ok(false)),
            "a confirmed-absent dir is the desired end state (nothing removed)"
        );
    }

    #[test]
    fn remove_dir_all_removes_a_dir_with_contents() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path().join("queries-lang");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("highlights.scm"), "(x) @y").unwrap();

        assert!(
            remove_dir_all_tolerating_vanished(&dir).expect("normal removal succeeds"),
            "an actual removal reports true"
        );
        assert!(!dir.exists(), "the dir and its contents are removed");
    }

    /// Serve canned query files over HTTP from an OS-assigned local port.
    fn spawn_query_file_server(routes: Vec<(&str, &str)>) -> String {
        spawn_http_response_server(
            routes
                .into_iter()
                .map(|(path, body)| (path, ok_response(body)))
                .collect(),
        )
    }

    fn ok_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    /// Serve complete HTTP responses, status line included, so a test can also
    /// make a download fail. A path without a route gets a 404.
    fn spawn_http_response_server(routes: Vec<(&str, String)>) -> String {
        use std::io::{BufRead, BufReader, Write};

        let routes: Vec<(String, String)> = routes
            .into_iter()
            .map(|(path, response)| (path.to_string(), response))
            .collect();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind local server");
        let base_url = format!("http://{}", listener.local_addr().unwrap());

        std::thread::spawn(move || {
            // Bounded so the thread (and its socket) terminates instead of
            // living until process exit: no test downloads anywhere near this
            // many files (2 query files per language, short inherits chains).
            for stream in listener.incoming().take(64) {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(&mut stream);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let mut header = String::new();
                loop {
                    header.clear();
                    match reader.read_line(&mut header) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if header == "\r\n" || header == "\n" => break,
                        Ok(_) => {}
                    }
                }
                let path = request_line.split_whitespace().nth(1).unwrap_or("");
                let response = match routes.iter().find(|(p, _)| p == path) {
                    Some((_, response)) => response.clone(),
                    None => {
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_string()
                    }
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });

        base_url
    }

    #[cfg(unix)]
    fn dead_test_pid() -> u32 {
        let mut pid = std::process::id().saturating_add(100_000);
        while process_is_running(&pid.to_string()) {
            pid = pid.saturating_add(1);
        }
        pid
    }

    /// The rejected name flows into the error's `Display` (printed raw by
    /// the CLI), so control characters in an untrusted name must be escaped
    /// before they reach terminal output.
    #[test]
    fn unsafe_language_name_error_escapes_control_characters() {
        let temp = TempDir::new().unwrap();
        let result = install_queries_with_dependencies_from(
            "http://127.0.0.1:1",
            "evil\u{1b}[31m",
            temp.path(),
            false,
        );
        match result {
            Err(QueryInstallError::InvalidLanguageName(name)) => {
                assert!(
                    !name.contains('\u{1b}'),
                    "stored name must not carry raw escape bytes: {:?}",
                    name
                );
            }
            other => panic!("expected InvalidLanguageName, got {:?}", other.err()),
        }
    }

    #[test]
    fn production_query_install_rejects_plain_http_base_url() {
        let temp = TempDir::new().unwrap();
        let result =
            install_queries_with_dependencies_from("http://127.0.0.1:1", "lua", temp.path(), false);

        assert!(
            matches!(result, Err(QueryInstallError::HttpsOnly { url }) if url == "http://127.0.0.1:1/lua/highlights.scm"),
            "plain HTTP downloads should fail before being reported as missing queries"
        );
    }

    #[test]
    fn clear_uninstall_tombstone_rejects_unsafe_language_before_path_use() {
        let temp = TempDir::new().unwrap();
        let data_dir = temp.path();
        fs::create_dir_all(data_dir.join("queries/.a")).unwrap();
        fs::write(data_dir.join("victim.uninstalled"), "keep").unwrap();

        let result = clear_uninstall_tombstone_for_install(data_dir, "a/../../victim");

        assert!(
            matches!(result, Err(QueryInstallError::InvalidLanguageName(_))),
            "unsafe language must be rejected before tombstone path construction"
        );
        assert_eq!(
            fs::read_to_string(data_dir.join("victim.uninstalled")).unwrap(),
            "keep",
            "unsafe tombstone cleanup must not escape queries/"
        );
    }

    #[test]
    fn installed_queries_skip_plain_http_sentinel_base_url() {
        let temp = TempDir::new().unwrap();
        let queries_dir = temp.path().join("queries").join("lua");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "(comment) @comment\n").unwrap();

        let result =
            install_queries_with_dependencies_from("http://127.0.0.1:1", "lua", temp.path(), false);

        assert!(
            matches!(result, Err(QueryInstallError::AlreadyExists(path)) if path == queries_dir),
            "already-installed queries must not validate an unused HTTP sentinel URL"
        );
    }

    #[test]
    fn missing_required_highlights_remains_language_not_supported() {
        let temp = TempDir::new().unwrap();
        let base_url = spawn_query_file_server(vec![]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "missing_lang",
            temp.path(),
            false,
        );

        assert!(
            matches!(result, Err(QueryInstallError::LanguageNotSupported(lang)) if lang == "missing_lang"),
            "404 for required highlights.scm still means the language has no query support"
        );
    }

    #[test]
    fn download_file_preserves_http_status_code() {
        let base_url = spawn_query_file_server(vec![]);
        let result = download_file(
            &format!("{base_url}/missing_lang/highlights.scm"),
            QueryHttpPolicy::AllowHttpForTests,
        );

        assert!(
            matches!(result, Err(QueryInstallError::HttpStatus { code: 404, .. })),
            "download errors should preserve structured status codes"
        );
    }

    #[test]
    fn remove_query_install_rejects_unsafe_language_before_creating_queries_parent() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");

        // The lock itself refuses the name, so removal is never reached.
        let locked = lock_language(temp.path(), "a/../../victim");

        assert!(
            matches!(locked, Err(QueryInstallError::InvalidLanguageName(_))),
            "unsafe language must be rejected before cleanup paths are derived"
        );
        assert!(
            !queries_parent.exists(),
            "unsafe cleanup must not even create the queries directory"
        );
    }

    /// An install killed between publishing a query directory and committing
    /// leaves the directory it displaced behind, and the restore path skips it
    /// because the live directory is present again. Something has to collect it.
    #[test]
    #[cfg(unix)]
    fn recover_interrupted_query_installs_collects_superseded_backups() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let live = queries_parent.join("lua");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("highlights.scm"), "published").unwrap();
        write_install_marker(&live).unwrap();
        let backup = queries_parent.join(format!(".lua.{}.0.backup", dead_test_pid()));
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("highlights.scm"), "displaced").unwrap();
        write_install_marker(&backup).unwrap();
        write_backup_ownership_marker(&backup).unwrap();

        recover_interrupted_query_installs(&queries_parent).unwrap();

        assert!(!backup.exists(), "a superseded backup must be collected");
        assert!(
            !backup_ownership_sidecar(&backup).exists(),
            "its ownership sidecar must go with it"
        );
        assert_eq!(
            fs::read_to_string(live.join("highlights.scm")).unwrap(),
            "published",
            "collecting a backup must not disturb the live queries"
        );
    }

    /// A backup of a regular file that sat in the slot is a regular file. When
    /// it is the only thing an interrupted install stranded, recovery must still
    /// find it and collect it once complete queries have taken its place.
    #[test]
    #[cfg(unix)]
    fn recover_interrupted_query_installs_collects_a_lone_regular_file_backup() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let live = queries_parent.join("lua");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("highlights.scm"), "published").unwrap();
        write_install_marker(&live).unwrap();
        let backup = queries_parent.join(format!(".lua.{}.0.backup", dead_test_pid()));
        fs::write(&backup, "a file that sat in the query slot").unwrap();
        write_backup_ownership_marker(&backup).unwrap();

        recover_interrupted_query_installs(&queries_parent).unwrap();

        assert!(
            fs::symlink_metadata(&backup).is_err(),
            "a superseded file backup must be collected"
        );
        assert!(
            fs::symlink_metadata(backup_ownership_sidecar(&backup)).is_err(),
            "its ownership sidecar must go with it"
        );
        assert_eq!(
            fs::read_to_string(live.join("highlights.scm")).unwrap(),
            "published"
        );
    }

    /// The language lock is what keeps an install from publishing over a
    /// language the user removed while it was compiling.
    #[test]
    fn a_locked_language_reports_a_concurrent_uninstall() {
        let temp = TempDir::new().unwrap();
        let data_dir = temp.path();

        let lock = lock_language(data_dir, "lua").unwrap();
        assert!(
            !lock.language_was_uninstalled(),
            "an untouched language is not uninstalled"
        );
        drop(lock);

        write_uninstall_tombstone(&data_dir.join("queries"), "lua").unwrap();
        // Re-taking the lock also proves the previous guard released it; a
        // guard that outlived its scope would hang here instead.
        assert!(
            lock_language(data_dir, "lua")
                .unwrap()
                .language_was_uninstalled()
        );
    }

    /// A live directory that is merely present is not proof the backup is
    /// superseded: an interrupted uninstall leaves a partially emptied one, and
    /// then the backup is the only intact copy.
    #[test]
    #[cfg(unix)]
    fn recover_interrupted_query_installs_keeps_a_backup_over_an_incomplete_dir() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let live = queries_parent.join("lua");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("bindings.scm"), "user managed query").unwrap();
        let backup = queries_parent.join(format!(".lua.{}.0.backup", dead_test_pid()));
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("highlights.scm"), "(comment) @comment\n").unwrap();
        write_install_marker(&backup).unwrap();
        write_backup_ownership_marker(&backup).unwrap();

        recover_interrupted_query_installs(&queries_parent).unwrap();

        assert!(
            backup.join("highlights.scm").exists(),
            "the only complete copy must survive an incomplete live directory"
        );
        assert!(
            backup_ownership_sidecar(&backup).is_file(),
            "and stay owned, so it is still a restore candidate"
        );
    }

    /// A backup whose install is still running is that install's rollback
    /// target, not garbage.
    #[test]
    fn recover_interrupted_query_installs_keeps_a_live_installs_backup() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        let live = queries_parent.join("lua");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("highlights.scm"), "published").unwrap();
        write_install_marker(&live).unwrap();
        let backup = queries_parent.join(format!(".lua.{}.0.backup", std::process::id()));
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("highlights.scm"), "displaced").unwrap();
        write_install_marker(&backup).unwrap();
        write_backup_ownership_marker(&backup).unwrap();

        recover_interrupted_query_installs(&queries_parent).unwrap();

        assert!(
            backup.exists(),
            "a running install's backup must not be collected"
        );
    }

    #[test]
    #[cfg(unix)]
    fn recover_interrupted_query_installs_removes_stranded_tmp_dirs() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        fs::create_dir_all(&queries_parent).unwrap();
        let tmp = queries_parent.join(format!(".lua.{}.0.tmp", dead_test_pid()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("highlights.scm"), "(comment) @comment\n").unwrap();

        recover_interrupted_query_installs(&queries_parent).unwrap();

        assert!(
            !tmp.exists(),
            "generated staging dirs from crashed installs should be collected"
        );
    }

    #[test]
    fn recover_interrupted_query_installs_preserves_live_tmp_dirs() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        fs::create_dir_all(&queries_parent).unwrap();
        let tmp = queries_parent.join(format!(".lua.{}.0.tmp", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("highlights.scm"), "(comment) @comment\n").unwrap();

        recover_interrupted_query_installs(&queries_parent).unwrap();

        assert!(
            tmp.exists(),
            "generated staging dirs from live installers must not be collected"
        );
    }

    #[test]
    #[cfg(unix)]
    fn remove_interrupted_temp_query_install_treats_missing_tmp_as_clean() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        fs::create_dir_all(&queries_parent).unwrap();
        let tmp = queries_parent.join(format!(".lua.{}.0.tmp", dead_test_pid()));

        remove_interrupted_temp_query_install(&queries_parent, "lua", &tmp).unwrap();
    }

    #[test]
    fn recover_interrupted_query_installs_ignores_unsafe_tmp_language_names() {
        let temp = TempDir::new().unwrap();
        let queries_parent = temp.path().join("queries");
        fs::create_dir_all(&queries_parent).unwrap();
        let tmp = queries_parent.join(".bad-name.123.0.tmp");
        fs::create_dir_all(&tmp).unwrap();

        recover_interrupted_query_installs(&queries_parent).unwrap();

        assert!(
            tmp.exists(),
            "tmp cleanup must only derive paths from safe generated language names"
        );
    }

    /// Inherited language names become path segments (`queries/<name>/`) and
    /// URL segments. The modeline grammar itself admits only `[a-z0-9_]+`
    /// names — a line naming `../../x` is a comment, not a parent — and that
    /// grammar is the one the query loader reads, so what the installer walks
    /// is exactly what the loader will look for, in every form Neovim
    /// accepts: repeated `;`, no colon, a directive on the second line of
    /// the block, and parenthesized names read as bare ones.
    /// The loader counts a dangling symlink as a present, broken file and
    /// fails the load; the chain must not be called complete over one.
    #[cfg(unix)]
    #[test]
    fn a_dangling_query_symlink_leaves_the_chain_undetermined() {
        use std::os::unix::fs::symlink;

        let temp_dir = TempDir::new().unwrap();
        let queries_dir = temp_dir.path().join("queries").join("child");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "(comment) @comment\n").unwrap();
        symlink("missing-target.scm", queries_dir.join("injections.scm")).unwrap();

        assert!(
            inherited_languages_on_disk(&queries_dir).is_none(),
            "a present-but-broken kind must not read as absent"
        );
    }

    #[test]
    fn on_disk_parents_follow_the_shared_modeline_grammar() {
        let temp_dir = TempDir::new().unwrap();
        let queries_dir = temp_dir.path().join("queries").join("child");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(
            queries_dir.join("highlights.scm"),
            ";; extends\n;; inherits c,(cpp)\n(comment) @comment\n",
        )
        .unwrap();
        fs::write(
            queries_dir.join("injections.scm"),
            "; inherits: ../../evil, html_tags\n; inherits: c3\n(comment) @injection.content\n",
        )
        .unwrap();

        let parents = inherited_languages_on_disk(&queries_dir).unwrap();
        assert_eq!(
            parents
                .iter()
                .map(|parent| (parent.name.as_str(), parent.optional))
                .collect::<Vec<_>>(),
            vec![("c", false), ("cpp", true), ("c3", false)],
            "a line whose operand is not a name list is a comment, the rest are parents"
        );
        assert_eq!(
            required_parents(parents, true).collect::<Vec<_>>(),
            vec!["c".to_string(), "c3".to_string()],
            "reached as a parent, the language does not need its optional parent"
        );
    }

    /// The loader inherits `(cpp)` only when `c` is loaded for itself, so a
    /// `cuda` that inherits `c` never looks for `cpp`. The installer must ask
    /// the same question: installing or checking `cuda` must not require —
    /// or try to fetch — a `cpp` that only a direct load of `c` needs.
    #[test]
    fn an_optional_grandparent_is_not_required_through_an_inherited_parent() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();
        let c_dir = data_dir.join("queries").join("c");
        let cuda_dir = data_dir.join("queries").join("cuda");
        fs::create_dir_all(&c_dir).unwrap();
        fs::create_dir_all(&cuda_dir).unwrap();
        fs::write(c_dir.join("highlights.scm"), "; inherits: (cpp)\n").unwrap();
        fs::write(cuda_dir.join("highlights.scm"), "; inherits: c\n").unwrap();
        write_install_marker_for_tests(&c_dir).unwrap();
        write_install_marker_for_tests(&cuda_dir).unwrap();
        // No `cpp` on disk, and no network: reaching for it would fail.

        assert!(
            lock_complete_chain(&data_dir, "cuda", &[]).is_some(),
            "cuda's chain stops at c, whose optional parent it never loads"
        );
        assert!(
            lock_complete_chain(&data_dir, "c", &[]).is_none(),
            "c loaded for itself does need cpp"
        );
        let result = install_queries_with_dependencies("cuda", &data_dir, false);
        assert!(
            matches!(result, Err(QueryInstallError::AlreadyExists(_))),
            "installing cuda must not reach for cpp: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_install_queries_creates_directory_structure() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();

        // This test requires network access - skip in CI if needed
        let result = install_queries_with_dependencies("lua", &data_dir, false);

        // The test may fail due to network issues, but structure should be correct
        if let Ok(result) = result {
            assert_eq!(result.language, "lua");
            assert!(result.install_path.exists());
            assert!(
                result
                    .files_downloaded
                    .contains(&"highlights.scm".to_string())
            );
        }
    }

    #[test]
    fn install_with_dependencies_survives_inheritance_cycles_on_disk() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();

        // Self-cycle: a query file inheriting its own language (read as
        // `extends`). No network: both branches hit the already-exists path.
        let a_dir = data_dir.join("queries").join("cyclic_a");
        fs::create_dir_all(&a_dir).unwrap();
        std::fs::write(a_dir.join("highlights.scm"), "; inherits: cyclic_a\n").unwrap();
        write_install_marker_for_tests(&a_dir).unwrap();

        let result = install_queries_with_dependencies("cyclic_a", &data_dir, false);
        assert!(
            matches!(result, Err(QueryInstallError::AlreadyExists(_))),
            "self-inheriting installed queries must terminate with AlreadyExists"
        );

        // Mutual cycle between two installed languages.
        let b_dir = data_dir.join("queries").join("cyclic_b");
        let c_dir = data_dir.join("queries").join("cyclic_c");
        fs::create_dir_all(&b_dir).unwrap();
        fs::create_dir_all(&c_dir).unwrap();
        std::fs::write(b_dir.join("highlights.scm"), "; inherits: cyclic_c\n").unwrap();
        std::fs::write(c_dir.join("highlights.scm"), "; inherits: cyclic_b\n").unwrap();
        write_install_marker_for_tests(&b_dir).unwrap();
        write_install_marker_for_tests(&c_dir).unwrap();

        let result = install_queries_with_dependencies("cyclic_b", &data_dir, false);
        assert!(
            matches!(result, Err(QueryInstallError::AlreadyExists(_))),
            "mutually-inheriting installed queries must terminate with AlreadyExists"
        );
    }

    #[test]
    fn test_install_queries_returns_error_for_nonexistent_language() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();

        let result =
            install_queries_with_dependencies("nonexistent_language_xyz_123", &data_dir, false);

        assert!(result.is_err());
        if let Err(QueryInstallError::LanguageNotSupported(lang)) = result {
            assert_eq!(lang, "nonexistent_language_xyz_123");
        }
    }

    #[test]
    fn test_install_queries_respects_force_flag() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();
        let queries_dir = data_dir.join("queries").join("lua");

        // Create existing directory
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "existing content").unwrap();
        write_install_marker_for_tests(&queries_dir).unwrap();

        // Without force, should error
        let result = install_queries_with_dependencies("lua", &data_dir, false);
        assert!(matches!(result, Err(QueryInstallError::AlreadyExists(_))));

        // With force, should succeed (requires network)
        // Skip actual download test to avoid flaky CI
    }

    #[test]
    fn install_repairs_partial_query_dir_without_force() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();
        let queries_dir = data_dir.join("queries").join("partial_lang");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "").unwrap();
        fs::write(queries_dir.join("injections.scm"), "stale optional query").unwrap();

        let base_url = spawn_query_file_server(vec![(
            "/partial_lang/highlights.scm",
            "(identifier) @variable\n",
        )]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "partial_lang",
            &data_dir,
            false,
        )
        .expect("partial install should be repaired");

        assert_eq!(result.install_path, queries_dir);
        assert_eq!(result.files_downloaded, vec!["highlights.scm"]);
        assert_eq!(
            fs::read_to_string(queries_dir.join("highlights.scm")).unwrap(),
            "(identifier) @variable\n"
        );
        assert!(
            !queries_dir.join("injections.scm").exists(),
            "repair should replace stale partial contents with the successful download"
        );
    }

    #[test]
    fn runtime_dependency_paths_use_the_loaders_lexical_normalization() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let child = data.join("queries/child");
        let overlay = runtime.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&overlay).unwrap();
        fs::write(child.join("highlights.scm"), "existing child").unwrap();
        fs::write(
            overlay.join("highlights.scm"),
            ";; extends\n;; inherits: parent\n",
        )
        .unwrap();
        // The loader folds this lexically, even though the intermediate path
        // does not exist and the OS cannot traverse it.
        let search_paths = [runtime.join("absent/..")];
        assert!(lock_complete_chain(&data, "child", &search_paths).is_none());
        let base_url = spawn_query_file_server(vec![("/parent/highlights.scm", "parent")]);
        let staged = stage_queries_with_dependencies(
            &base_url,
            "child",
            &data,
            false,
            QueryHttpPolicy::AllowHttpForTests,
            &search_paths,
        )
        .unwrap();
        assert_eq!(staged.dependencies(), &["child", "parent"]);
    }

    #[test]
    fn external_overlay_changes_are_rechecked_before_publication() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let overlay_dir = runtime.join("queries/child");
        fs::create_dir_all(&overlay_dir).unwrap();
        let overlay = overlay_dir.join("highlights.scm");
        fs::write(&overlay, ";; extends\n").unwrap();
        let base_url =
            spawn_query_file_server(vec![("/child/highlights.scm", "(comment) @comment\n")]);
        let staged = stage_queries_with_dependencies(
            &base_url,
            "child",
            &data,
            false,
            QueryHttpPolicy::AllowHttpForTests,
            &[runtime],
        )
        .unwrap();
        assert_eq!(staged.unstable_dependency(), None);
        fs::write(&overlay, ";; extends\n;; inherits: new_parent\n").unwrap();
        assert_eq!(staged.unstable_dependency(), Some("child"));
    }

    #[test]
    fn existing_queries_follow_transitive_overlays_but_skip_included_optional_parents() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        for (language, kind, content) in [
            (
                "child",
                "injections.scm",
                ";; extends\n;; inherits: (parent)\n",
            ),
            (
                "parent",
                "highlights.scm",
                ";; extends\n;; inherits: grandparent,(unneeded)\n",
            ),
        ] {
            let dir = runtime.join("queries").join(language);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(kind), content).unwrap();
        }
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), "existing child").unwrap();
        let base_url = spawn_query_file_server(vec![
            ("/parent/highlights.scm", "parent"),
            ("/grandparent/highlights.scm", "grandparent"),
        ]);
        let staged = stage_queries_with_dependencies(
            &base_url,
            "child",
            &data,
            false,
            QueryHttpPolicy::AllowHttpForTests,
            std::slice::from_ref(&runtime),
        )
        .unwrap();
        assert_eq!(staged.dependencies(), &["child", "grandparent", "parent"]);
        staged
            .publish()
            .unwrap_or_else(|_| panic!("publish failed"))
            .commit();
        assert_eq!(
            fs::read_to_string(child.join("highlights.scm")).unwrap(),
            "existing child"
        );
        assert!(lock_complete_chain(&data, "child", &[runtime]).is_some());
        assert!(!data.join("queries/unneeded").exists());
    }

    #[test]
    fn a_missing_overlay_parent_leaves_existing_queries_untouched() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let child = data.join("queries/child");
        let overlay = runtime.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&overlay).unwrap();
        fs::write(child.join("highlights.scm"), "existing child").unwrap();
        fs::write(
            overlay.join("highlights.scm"),
            ";; extends\n;; inherits: missing\n",
        )
        .unwrap();
        let base_url = spawn_query_file_server(vec![]);
        let result = stage_queries_with_dependencies(
            &base_url,
            "child",
            &data,
            false,
            QueryHttpPolicy::AllowHttpForTests,
            &[runtime],
        );
        assert!(
            matches!(result, Err(QueryInstallError::LanguageNotSupported(name)) if name == "missing")
        );
        assert_eq!(
            fs::read_to_string(child.join("highlights.scm")).unwrap(),
            "existing child"
        );
        assert!(!data.join("queries/missing").exists());
    }

    #[test]
    fn forced_replacement_does_not_read_old_data_directory_modelines() {
        let temp = TempDir::new().unwrap();
        let data = temp.path();
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), ";; inherits: obsolete\n").unwrap();
        let base_url = spawn_query_file_server(vec![("/child/highlights.scm", "replacement")]);
        let staged = stage_queries_with_dependencies(
            &base_url,
            "child",
            data,
            true,
            QueryHttpPolicy::AllowHttpForTests,
            &[data.to_path_buf()],
        )
        .unwrap();
        assert_eq!(staged.dependencies(), &["child"]);
        staged
            .publish()
            .unwrap_or_else(|_| panic!("publish failed"))
            .commit();
        assert_eq!(
            fs::read_to_string(child.join("highlights.scm")).unwrap(),
            "replacement"
        );
    }

    #[cfg(unix)]
    #[test]
    fn forced_replacement_ignores_a_link_to_the_managed_language() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), ";; inherits: obsolete\n").unwrap();
        fs::create_dir_all(runtime.join("queries")).unwrap();
        std::os::unix::fs::symlink(&child, runtime.join("queries/child")).unwrap();
        let base_url = spawn_query_file_server(vec![("/child/highlights.scm", "replacement")]);
        let staged = stage_queries_with_dependencies(
            &base_url,
            "child",
            &data,
            true,
            QueryHttpPolicy::AllowHttpForTests,
            &[runtime],
        )
        .unwrap_or_else(|e| panic!("the old copy's parents leaked into staging: {e}"));
        assert_eq!(staged.dependencies(), &["child"]);
        assert_eq!(staged.unstable_dependency(), None);
    }

    #[cfg(unix)]
    #[test]
    fn linked_managed_query_files_are_not_runtime_sources() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        // An incomplete managed parent, its file linked from a runtime path.
        let parent = data.join("queries/parent");
        fs::create_dir_all(&parent).unwrap();
        fs::write(parent.join("highlights.scm"), "").unwrap();
        fs::create_dir_all(runtime.join("queries/parent")).unwrap();
        std::os::unix::fs::symlink(
            parent.join("highlights.scm"),
            runtime.join("queries/parent/highlights.scm"),
        )
        .unwrap();
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), "; inherits: parent\n").unwrap();
        write_install_marker(&child).unwrap();
        assert!(
            lock_complete_chain(&data, "child", std::slice::from_ref(&runtime)).is_none(),
            "a link to the managed file does not provide the parent"
        );
        // Replacing the child must not read its old declarations through a
        // file link either.
        fs::write(child.join("injections.scm"), "; inherits: obsolete\n").unwrap();
        fs::create_dir_all(runtime.join("queries/child")).unwrap();
        std::os::unix::fs::symlink(
            child.join("injections.scm"),
            runtime.join("queries/child/injections.scm"),
        )
        .unwrap();
        let base_url = spawn_query_file_server(vec![
            ("/child/highlights.scm", "replacement"),
            ("/parent/highlights.scm", "(comment) @comment\n"),
        ]);
        stage_queries_with_dependencies(
            &base_url,
            "child",
            &data,
            true,
            QueryHttpPolicy::AllowHttpForTests,
            &[runtime],
        )
        .unwrap_or_else(|e| panic!("the old copy's parents leaked into staging: {e}"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_another_languages_query_still_declares_its_parents() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), "existing child").unwrap();
        let other = data.join("queries/other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("injections.scm"), "; inherits: parent\n").unwrap();
        // The loader reads this as child's injections, parent and all.
        fs::create_dir_all(runtime.join("queries/child")).unwrap();
        std::os::unix::fs::symlink(
            other.join("injections.scm"),
            runtime.join("queries/child/injections.scm"),
        )
        .unwrap();
        assert!(lock_complete_chain(&data, "child", &[runtime]).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_broken_runtime_file_neither_blocks_nor_hides_the_chain() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let child = data.join("queries/child");
        let overlay = runtime.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&overlay).unwrap();
        fs::write(child.join("highlights.scm"), "existing child").unwrap();
        // The loader fails only this kind; nothing an install fetches fixes it.
        std::os::unix::fs::symlink("missing", overlay.join("injections.scm")).unwrap();
        assert!(lock_complete_chain(&data, "child", std::slice::from_ref(&runtime)).is_some());
        let staged = stage_queries_with_dependencies(
            "https://unused.invalid",
            "child",
            &data,
            false,
            QueryHttpPolicy::HttpsOnly,
            std::slice::from_ref(&runtime),
        )
        .unwrap_or_else(|e| panic!("staging failed: {e}"));
        assert_eq!(staged.unstable_dependency(), None);
        // A readable sibling in the same directory still declares its parents.
        fs::write(
            overlay.join("highlights.scm"),
            ";; extends\n;; inherits: missing_parent\n",
        )
        .unwrap();
        assert!(lock_complete_chain(&data, "child", std::slice::from_ref(&runtime)).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_broken_managed_file_still_leaves_the_chain_incomplete() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), "existing child").unwrap();
        std::os::unix::fs::symlink("missing", child.join("injections.scm")).unwrap();
        assert!(lock_complete_chain(&data, "child", &[]).is_none());
    }

    fn write_runtime_query(runtime: &Path, language: &str, content: &str) {
        let dir = runtime.join("queries").join(language);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("highlights.scm"), content).unwrap();
    }

    #[test]
    fn a_base_query_on_a_search_path_completes_the_chain_without_a_managed_copy() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), "existing child").unwrap();
        write_runtime_query(&runtime, "child", ";; extends\n;; inherits: custom\n");
        write_runtime_query(&runtime, "custom", "(comment) @comment\n");
        assert!(
            lock_complete_chain(&data, "child", std::slice::from_ref(&runtime)).is_some(),
            "the loader resolves custom from the search path"
        );
        // The provided parent's own declarations still count.
        write_runtime_query(
            &runtime,
            "custom",
            ";; inherits: grand\n(comment) @comment\n",
        );
        assert!(lock_complete_chain(&data, "child", std::slice::from_ref(&runtime)).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn an_alias_of_the_data_directory_does_not_provide_a_parent() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let alias = temp.path().join("alias");
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), "; inherits: parent\n").unwrap();
        write_install_marker(&child).unwrap();
        // An interrupted install left the parent incomplete in the data
        // directory; seen through the alias it must not count as provided.
        let parent = data.join("queries/parent");
        fs::create_dir_all(&parent).unwrap();
        fs::write(parent.join("highlights.scm"), "").unwrap();
        std::os::unix::fs::symlink(&data, &alias).unwrap();
        assert!(lock_complete_chain(&data, "child", &[alias]).is_none());
    }

    #[test]
    fn a_provided_parent_being_replaced_is_busy_not_complete() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), "; inherits: custom\n").unwrap();
        write_install_marker(&child).unwrap();
        write_runtime_query(&runtime, "custom", "(comment) @comment\n");
        // A forced install of the parent holds its lock while its managed
        // copy is between renames, so the copy looks absent.
        let publishing = lock_language(&data, "custom").unwrap();
        assert!(matches!(
            probe_chain(&data, "child", std::slice::from_ref(&runtime)),
            ChainProbe::Busy
        ));
        drop(publishing);
        assert!(matches!(
            probe_chain(&data, "child", std::slice::from_ref(&runtime)),
            ChainProbe::Complete(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn an_alias_of_the_managed_queries_does_not_provide_a_parent() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), "; inherits: parent\n").unwrap();
        write_install_marker(&child).unwrap();
        let parent = data.join("queries/parent");
        fs::create_dir_all(&parent).unwrap();
        fs::write(parent.join("highlights.scm"), "").unwrap();
        // The runtime root is its own directory; only its queries alias the
        // managed ones.
        fs::create_dir_all(&runtime).unwrap();
        std::os::unix::fs::symlink(data.join("queries"), runtime.join("queries")).unwrap();
        assert!(lock_complete_chain(&data, "child", &[runtime]).is_none());
    }

    #[test]
    fn a_leftover_managed_base_shadows_a_provided_parent() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), "; inherits: custom\n").unwrap();
        write_install_marker(&child).unwrap();
        write_runtime_query(&runtime, "custom", "(comment) @comment\n");
        // An interrupted install left an empty, unmarked managed base, which
        // the loader picks when the data directory is searched first.
        let leftover = data.join("queries/custom");
        fs::create_dir_all(&leftover).unwrap();
        fs::write(leftover.join("highlights.scm"), "").unwrap();
        let search_paths = [data.clone(), runtime.clone()];
        assert!(lock_complete_chain(&data, "child", &search_paths).is_none());
        // Staging cannot fall back to the runtime copy either: it would leave
        // the shadowing leftover in place and the chain still incomplete.
        let result = stage_queries_with_dependencies(
            &spawn_query_file_server(vec![("/child/highlights.scm", "; inherits: custom\n")]),
            "child",
            &data,
            true,
            QueryHttpPolicy::AllowHttpForTests,
            &search_paths,
        );
        assert!(
            matches!(result, Err(QueryInstallError::LanguageNotSupported(ref name)) if name == "custom")
        );
    }

    #[test]
    fn an_overlay_alone_does_not_provide_a_parent() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let child = data.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("highlights.scm"), "existing child").unwrap();
        write_runtime_query(&runtime, "child", ";; extends\n;; inherits: parent\n");
        write_runtime_query(&runtime, "parent", ";; extends\n(comment) @spell\n");
        assert!(lock_complete_chain(&data, "child", std::slice::from_ref(&runtime)).is_none());
        let base_url =
            spawn_query_file_server(vec![("/parent/highlights.scm", "(comment) @comment\n")]);
        let staged = stage_queries_with_dependencies(
            &base_url,
            "child",
            &data,
            false,
            QueryHttpPolicy::AllowHttpForTests,
            &[runtime],
        )
        .unwrap();
        staged
            .publish()
            .unwrap_or_else(|_| panic!("publish failed"))
            .commit();
        assert!(
            data.join("queries/parent/highlights.scm").is_file(),
            "an overlay-only parent still needs the upstream base"
        );
    }

    #[test]
    fn an_upstream_parent_is_installed_even_when_a_search_path_overrides_it() {
        // A Neovim-style plain override of the parent's highlights does not
        // give the loader the parent's injections, which the child's
        // upstream injections.scm inherits.
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        write_runtime_query(&runtime, "parent", "(comment) @comment\n");
        let base_url = spawn_query_file_server(vec![
            ("/child/highlights.scm", "(identifier) @variable\n"),
            ("/child/injections.scm", "; inherits: parent\n"),
            ("/parent/highlights.scm", "(comment) @comment\n"),
            ("/parent/injections.scm", "(comment) @injection.content\n"),
        ]);
        let staged = stage_queries_with_dependencies(
            &base_url,
            "child",
            &data,
            false,
            QueryHttpPolicy::AllowHttpForTests,
            &[runtime],
        )
        .unwrap();
        staged
            .publish()
            .unwrap_or_else(|_| panic!("publish failed"))
            .commit();
        assert!(data.join("queries/parent/injections.scm").is_file());
    }

    #[test]
    fn a_search_path_parent_is_rechecked_before_publication() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        write_runtime_query(&runtime, "child", ";; extends\n;; inherits: custom\n");
        write_runtime_query(&runtime, "custom", "(comment) @comment\n");
        let base_url =
            spawn_query_file_server(vec![("/child/highlights.scm", "(identifier) @variable\n")]);
        let staged = stage_queries_with_dependencies(
            &base_url,
            "child",
            &data,
            false,
            QueryHttpPolicy::AllowHttpForTests,
            std::slice::from_ref(&runtime),
        )
        .unwrap();
        assert_eq!(staged.unstable_dependency(), None);
        write_runtime_query(
            &runtime,
            "custom",
            ";; inherits: grand\n(comment) @comment\n",
        );
        assert_eq!(staged.unstable_dependency(), Some("custom"));
        fs::remove_file(runtime.join("queries/custom/highlights.scm")).unwrap();
        assert_eq!(staged.unstable_dependency(), Some("custom"));
    }

    #[test]
    fn a_concurrent_winner_may_inherit_a_search_path_parent() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        write_runtime_query(&runtime, "child", ";; extends\n;; inherits: custom\n");
        write_runtime_query(&runtime, "custom", "(comment) @comment\n");
        let base_url =
            spawn_query_file_server(vec![("/child/highlights.scm", "(identifier) @variable\n")]);
        let staged = stage_queries_with_dependencies(
            &base_url,
            "child",
            &data,
            false,
            QueryHttpPolicy::AllowHttpForTests,
            std::slice::from_ref(&runtime),
        )
        .unwrap();
        // Another install completes the child while this one was staging.
        let winner = data.join("queries/child");
        fs::create_dir_all(&winner).unwrap();
        fs::write(winner.join("highlights.scm"), "(identifier) @variable\n").unwrap();
        write_install_marker(&winner).unwrap();
        let published = staged
            .publish()
            .unwrap_or_else(|failure| panic!("publish failed: {}", failure.error));
        published.commit();
    }

    #[test]
    fn staging_installs_parents_declared_by_external_overlays() {
        let temp = TempDir::new().unwrap();
        let data_dir = temp.path().join("data");
        let overlay = temp.path().join("overlay");
        let child = overlay.join("queries/child");
        fs::create_dir_all(&child).unwrap();
        fs::write(
            child.join("highlights.scm"),
            ";; extends\n;; inherits: parent\n",
        )
        .unwrap();
        let base_url = spawn_query_file_server(vec![
            ("/child/highlights.scm", "(identifier) @variable\n"),
            ("/parent/highlights.scm", "(comment) @comment\n"),
        ]);
        let staged = stage_queries_with_dependencies(
            &base_url,
            "child",
            &data_dir,
            false,
            QueryHttpPolicy::AllowHttpForTests,
            &[overlay],
        )
        .unwrap();
        assert!(staged.dependencies().iter().any(|name| name == "parent"));
        staged
            .publish()
            .unwrap_or_else(|_| panic!("publish failed"))
            .commit();
        assert!(data_dir.join("queries/parent/highlights.scm").is_file());
    }

    /// Queries a language inherits are part of what makes it usable, so a
    /// parent that cannot be downloaded fails the whole install — and, because
    /// nothing is published until every dependency is staged, the data dir is
    /// left untouched rather than holding a language whose `; inherits:` chain
    /// is broken.
    #[test]
    fn a_failing_inherited_parent_publishes_nothing() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();
        let base_url = spawn_query_file_server(vec![(
            "/orphan_child/highlights.scm",
            "; inherits: missing_parent\n(identifier) @variable\n",
        )]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "orphan_child",
            &data_dir,
            false,
        );

        assert!(
            matches!(result, Err(QueryInstallError::LanguageNotSupported(lang)) if lang == "missing_parent"),
            "an unavailable inherited parent must fail the install"
        );
        let leftovers: Vec<_> = fs::read_dir(data_dir.join("queries"))
            .expect("read queries parent")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            // The per-language replace locks are reused infrastructure, not
            // install residue.
            .filter(|name| !name.ends_with(".lock"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a failed dependency must leave no queries behind, found {:?}",
            leftovers
        );
    }

    /// Every query kind resolves its own inheritance, so a parent named only by
    /// injections.scm must be staged like one named by highlights.scm.
    #[test]
    fn injections_inheritance_is_followed_too() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();
        let base_url = spawn_query_file_server(vec![
            ("/inj_child/highlights.scm", "(identifier) @variable\n"),
            (
                "/inj_child/injections.scm",
                "; inherits: inj_parent\n(comment) @injection.content\n",
            ),
            ("/inj_parent/highlights.scm", "(comment) @comment\n"),
            // The kind that inherited it, too: loading the child's injections
            // resolves the parent's injections, not its highlights.
            (
                "/inj_parent/injections.scm",
                "(string) @injection.content\n",
            ),
        ]);

        install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "inj_child",
            &data_dir,
            false,
        )
        .expect("install should succeed");

        assert!(
            data_dir
                .join("queries")
                .join("inj_parent")
                .join("injections.scm")
                .exists(),
            "a parent named by injections.scm must be installed, with the kind that named it"
        );
    }

    /// Re-running an install is how a user repairs a language whose inherited
    /// queries went missing (the documented fix for TypeScript/JavaScript), so
    /// an already-complete language must still pull in the parents it is
    /// missing — without `--force`, and without touching its own files.
    #[test]
    fn installing_a_complete_language_still_repairs_a_missing_parent() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();
        let child_dir = data_dir.join("queries").join("complete_child");
        fs::create_dir_all(&child_dir).unwrap();
        fs::write(
            child_dir.join("highlights.scm"),
            "; inherits: absent_parent\n(identifier) @variable\n",
        )
        .unwrap();
        write_install_marker(&child_dir).unwrap();
        let base_url = spawn_query_file_server(vec![(
            "/absent_parent/highlights.scm",
            "(comment) @comment\n",
        )]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "complete_child",
            &data_dir,
            false,
        );

        assert!(
            matches!(result, Err(QueryInstallError::AlreadyExists(path)) if path == child_dir),
            "the requested language was already installed"
        );
        assert!(
            data_dir
                .join("queries")
                .join("absent_parent")
                .join("highlights.scm")
                .exists(),
            "the missing parent must be installed by the re-run"
        );
        assert_eq!(
            fs::read_to_string(child_dir.join("highlights.scm")).unwrap(),
            "; inherits: absent_parent\n(identifier) @variable\n",
            "repairing a parent must not rewrite the language's own queries"
        );
    }

    #[test]
    fn install_preserves_legacy_non_marker_query_dir_without_force() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();
        let queries_dir = data_dir.join("queries").join("legacy_lang");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "legacy highlights").unwrap();
        fs::write(queries_dir.join("bindings.scm"), "user managed query").unwrap();

        let base_url = spawn_query_file_server(vec![(
            "/legacy_lang/highlights.scm",
            "replacement highlights\n",
        )]);

        let result =
            install_queries_with_dependencies_from(&base_url, "legacy_lang", &data_dir, false);

        assert!(
            matches!(result, Err(QueryInstallError::AlreadyExists(path)) if path == queries_dir),
            "legacy query dir should be treated as already installed"
        );
        assert_eq!(
            fs::read_to_string(queries_dir.join("highlights.scm")).unwrap(),
            "legacy highlights",
            "non-force install must not overwrite legacy highlights"
        );
        assert_eq!(
            fs::read_to_string(queries_dir.join("bindings.scm")).unwrap(),
            "user managed query",
            "non-force install must preserve user-managed query files"
        );
    }

    #[test]
    fn install_treats_marker_with_empty_highlights_as_complete() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();
        let base_url = spawn_query_file_server(vec![("/empty_lang/highlights.scm", "")]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "empty_lang",
            &data_dir,
            false,
        )
        .expect("empty staged highlights should install");
        assert_eq!(result.files_downloaded, vec!["highlights.scm"]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "empty_lang",
            &data_dir,
            false,
        );
        assert!(
            matches!(result, Err(QueryInstallError::AlreadyExists(_))),
            "marker should make an empty staged highlights.scm count as complete"
        );
    }

    #[test]
    fn publish_query_dir_aborts_when_uninstall_tombstone_exists() {
        let temp_dir = TempDir::new().unwrap();
        let queries_parent = temp_dir.path().join("queries");
        fs::create_dir_all(&queries_parent).unwrap();
        let tmp_queries_dir = create_unique_temp_query_dir(&queries_parent, "raced_lang").unwrap();
        fs::write(
            tmp_queries_dir.join("highlights.scm"),
            "(comment) @comment\n",
        )
        .unwrap();
        write_install_marker_for_tests(&tmp_queries_dir).unwrap();
        write_uninstall_tombstone(&queries_parent, "raced_lang").unwrap();

        let result = publish_query_dir(
            &tmp_queries_dir,
            &queries_parent.join("raced_lang"),
            "raced_lang",
            false,
        );

        assert!(
            matches!(result, Ok(PublishQueryDirOutcome::Uninstalled)),
            "replacement should observe uninstall tombstone under the lock"
        );
        assert!(
            !queries_parent.join("raced_lang").exists(),
            "uninstall tombstone must prevent restoring canonical queries"
        );
    }

    const UNAVAILABLE_RESPONSE: &str =
        "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

    /// What is under `queries/` apart from the lock files, which are reused
    /// infrastructure and not install residue.
    fn published_or_staged(data_dir: &Path) -> Vec<String> {
        fs::read_dir(data_dir.join("queries"))
            .expect("read queries parent")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| !name.ends_with(".lock"))
            .collect()
    }

    /// Published without the file, the language would count as complete and
    /// nothing would fetch it later.
    #[test]
    fn an_unavailable_optional_query_publishes_nothing() {
        let temp = TempDir::new().unwrap();
        let base_url = spawn_http_response_server(vec![
            (
                "/busy_lang/highlights.scm",
                ok_response("(identifier) @variable\n"),
            ),
            (
                "/busy_lang/injections.scm",
                UNAVAILABLE_RESPONSE.to_string(),
            ),
        ]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "busy_lang",
            temp.path(),
            false,
        );

        assert!(
            matches!(
                &result,
                Err(QueryInstallError::HttpStatus { code: 503, url })
                    if url.ends_with("/busy_lang/injections.scm")
            ),
            "the install must fail with the real error, got {:?}",
            result.err()
        );
        assert_eq!(published_or_staged(temp.path()), Vec::<String>::new());
    }

    /// Not every temporary failure has a status code.
    #[test]
    fn an_interrupted_optional_query_publishes_nothing() {
        let temp = TempDir::new().unwrap();
        let base_url = spawn_http_response_server(vec![
            (
                "/cut_lang/highlights.scm",
                ok_response("(identifier) @variable\n"),
            ),
            (
                "/cut_lang/injections.scm",
                "HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\n(comm"
                    .to_string(),
            ),
        ]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "cut_lang",
            temp.path(),
            false,
        );

        assert!(
            matches!(
                &result,
                Err(QueryInstallError::HttpError(message))
                    if message.contains(&format!("{base_url}/cut_lang/injections.scm"))
            ),
            "a cut connection must fail the install and name the file, got {:?}",
            result.err()
        );
        assert_eq!(published_or_staged(temp.path()), Vec::<String>::new());
    }

    #[test]
    fn an_optional_query_upstream_lacks_does_not_fail_the_install() {
        let temp = TempDir::new().unwrap();
        let base_url = spawn_query_file_server(vec![(
            "/plain_lang/highlights.scm",
            "(identifier) @variable\n",
        )]);

        let installed = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "plain_lang",
            temp.path(),
            false,
        )
        .expect("a 404 for an optional file means upstream does not have it");

        assert_eq!(installed.files_downloaded, ["highlights.scm"]);
        let queries_dir = temp.path().join("queries").join("plain_lang");
        assert!(queries_dir.join(QUERY_INSTALL_COMPLETE_MARKER).is_file());
        assert!(!queries_dir.join("injections.scm").exists());
    }

    /// The parent's files are as load-bearing as the language's own.
    #[test]
    fn an_unavailable_optional_query_of_a_parent_publishes_nothing() {
        let temp = TempDir::new().unwrap();
        let base_url = spawn_http_response_server(vec![
            (
                "/calm_child/highlights.scm",
                ok_response("; inherits: busy_parent\n(identifier) @variable\n"),
            ),
            (
                "/calm_child/injections.scm",
                ok_response("; inherits: busy_parent\n"),
            ),
            (
                "/busy_parent/highlights.scm",
                ok_response("(comment) @comment\n"),
            ),
            (
                "/busy_parent/injections.scm",
                UNAVAILABLE_RESPONSE.to_string(),
            ),
        ]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "calm_child",
            temp.path(),
            false,
        );

        assert!(
            matches!(
                &result,
                Err(QueryInstallError::HttpStatus { code: 503, url })
                    if url.ends_with("/busy_parent/injections.scm")
            ),
            "the parent's error must fail the install, got {:?}",
            result.err()
        );
        assert_eq!(published_or_staged(temp.path()), Vec::<String>::new());
    }

    #[test]
    fn force_reinstall_preserves_existing_queries_on_optional_download_failure() {
        let temp = TempDir::new().unwrap();
        let queries_dir = temp.path().join("queries").join("stable_lang");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "working highlights").unwrap();
        fs::write(queries_dir.join("injections.scm"), "working injections").unwrap();
        write_install_marker(&queries_dir).unwrap();
        let base_url = spawn_http_response_server(vec![
            (
                "/stable_lang/highlights.scm",
                ok_response("newer highlights"),
            ),
            (
                "/stable_lang/injections.scm",
                UNAVAILABLE_RESPONSE.to_string(),
            ),
        ]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "stable_lang",
            temp.path(),
            true,
        );

        assert!(
            matches!(
                &result,
                Err(QueryInstallError::HttpStatus { code: 503, .. })
            ),
            "the install must fail with the real error, got {:?}",
            result.err()
        );
        assert_eq!(
            fs::read_to_string(queries_dir.join("highlights.scm")).unwrap(),
            "working highlights"
        );
        assert_eq!(
            fs::read_to_string(queries_dir.join("injections.scm")).unwrap(),
            "working injections"
        );
        assert!(queries_dir.join(QUERY_INSTALL_COMPLETE_MARKER).is_file());
        assert_eq!(published_or_staged(temp.path()), ["stable_lang"]);
    }

    #[test]
    fn force_reinstall_preserves_existing_queries_on_required_download_failure() {
        let temp_dir = TempDir::new().unwrap();
        let data_dir = temp_dir.path().to_path_buf();
        let queries_dir = data_dir.join("queries").join("stable_lang");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(queries_dir.join("highlights.scm"), "working highlights").unwrap();
        fs::write(queries_dir.join("injections.scm"), "working injections").unwrap();
        write_install_marker_for_tests(&queries_dir).unwrap();

        let base_url = spawn_query_file_server(vec![]);

        let result = install_queries_with_dependencies_from_allowing_http_for_tests(
            &base_url,
            "stable_lang",
            &data_dir,
            true,
        );

        assert!(
            matches!(result, Err(QueryInstallError::LanguageNotSupported(lang)) if lang == "stable_lang"),
            "required highlights download failure should be reported"
        );
        assert_eq!(
            fs::read_to_string(queries_dir.join("highlights.scm")).unwrap(),
            "working highlights",
            "force reinstall must not destroy previously working highlights"
        );
        assert_eq!(
            fs::read_to_string(queries_dir.join("injections.scm")).unwrap(),
            "working injections",
            "force reinstall must not destroy previously working optional queries"
        );
    }
}
