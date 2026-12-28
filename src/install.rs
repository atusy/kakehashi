//! Installation module for Tree-sitter parsers and queries.
//!
//! This module provides functionality to download and install Tree-sitter
//! query files and compile parser shared libraries.

pub(crate) mod cache;
pub(crate) mod http;
pub mod metadata;
pub mod parser;
pub mod queries;
pub(crate) mod support_check;

/// Test helper module for setting up mock metadata cache.
#[cfg(test)]
pub mod test_helpers {
    use super::cache::MetadataCache;
    use std::path::Path;

    /// Set up a mock metadata cache with the given content.
    ///
    /// This writes the provided content to the cache file in the given directory,
    /// allowing tests to use a controlled set of parsers.lua data without HTTP requests.
    pub fn setup_mock_metadata_cache(data_dir: &Path, content: &str) {
        let cache = MetadataCache::with_default_ttl(data_dir);
        cache.write(content).expect("Failed to write mock cache");
    }
}

pub(crate) use parser::parser_file_exists;

use std::path::PathBuf;

/// Get the default data directory for kakehashi.
///
/// Platform-specific paths:
/// - Linux: ~/.local/share/kakehashi/
/// - macOS: ~/Library/Application Support/kakehashi/
/// - Windows: %APPDATA%/kakehashi/
pub fn default_data_dir() -> Option<PathBuf> {
    // In `cfg(test)`, redirect every caller (search-path defaulting, etc.)
    // to a project-local persistent dir under `deps/` so the developer's
    // real `~/.local/share/kakehashi/` is never read or written. The dir is
    // shared across the test process to keep parser/query installs cached
    // between runs.
    #[cfg(test)]
    {
        return Some(test_data_dir());
    }

    #[cfg_attr(test, allow(unreachable_code))]
    {
        // --data-dir CLI flag override (highest priority)
        if let Some(dir) = crate::config::expand::data_dir_override() {
            return Some(dir.to_path_buf());
        }
        resolve_data_dir(|var| std::env::var(var).ok())
    }
}

/// Project-local persistent data directory used by unit tests.
///
/// Lives under `deps/` (already gitignored). Parser/query installs persist
/// across runs to avoid re-downloading. Returns the same path every call
/// within a process via `OnceLock`.
#[cfg(test)]
pub(crate) fn test_data_dir() -> PathBuf {
    use std::sync::OnceLock;
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = test_support::test_data_dir_path();
        let _ = std::fs::create_dir_all(&dir);
        // Auto-install required parsers + queries on first call per
        // process. Cached on disk via the `.installed` marker so
        // subsequent test processes are fast.
        if let Err(error) = test_support::ensure_test_languages_installed(&dir) {
            // Not fatal: a build without network, such as the Nix package, runs
            // the tests that need no grammar. Written to stderr itself, because
            // the harness hides what `eprintln!` prints in a passing test.
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "test setup failed: {error}");
        }
        dir
    })
    .clone()
}

/// The parser library of a test language, or `None` where there is none and a
/// test has to skip: a build without network, such as the Nix package, neither
/// has the grammars nor can download them.
#[cfg(test)]
pub(crate) fn test_parser(language: &str) -> Option<PathBuf> {
    let library = format!("parser/{language}.{}", std::env::consts::DLL_EXTENSION);
    let grammars = std::env::var_os("TREE_SITTER_GRAMMARS")
        .map_or_else(|| PathBuf::from("deps/tree-sitter"), PathBuf::from)
        .join(&library);
    let parser = if grammars.exists() {
        grammars
    } else {
        test_data_dir().join(&library)
    };
    if !parser.exists() {
        eprintln!("skipping: {language} parser not built");
        return None;
    }
    Some(parser)
}

/// Test-support helpers exposed to integration tests under `tests/`.
///
/// Gated to test-only builds: lib unit tests reach it via `cfg(test)`, and
/// the E2E integration crate reaches it via `feature = "e2e"`. Plain
/// `cfg(test)` alone would not work — integration tests link against the
/// non-test lib build and can't see `cfg(test)`-gated items — so the gate
/// also opts in the `e2e` feature. The production library/binary build (no
/// `cfg(test)`, no `e2e`) compiles without this module.
///
/// Not part of the public LSP-server API — intended only for the
/// in-tree test harness.
#[cfg(any(test, feature = "e2e"))]
pub mod test_support {
    use super::{InstallResult, LanguageInstallOptions, install_language, parser};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::time::Duration;

    /// Languages whose parsers and queries every kakehashi test relies on.
    ///
    /// Tests that open documents in these languages expect
    /// parsers and highlight queries to already be present; without
    /// them, semantic-tokens and similar end-to-end tests come back
    /// empty.
    pub const TEST_LANGUAGES: &[&str] = &[
        "javascript",
        "lua",
        "markdown",
        "markdown_inline",
        "nix",
        "python",
        "rust",
        "yaml",
    ];

    /// Project-local persistent test data directory under `deps/test/`.
    ///
    /// `/deps` is already gitignored, so this dir doesn't pollute git.
    /// Leaf is `kakehashi` so search-path defaulting (which asserts the
    /// dir name) still matches production semantics.
    pub(super) fn test_data_dir_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("deps")
            .join("test")
            .join("kakehashi")
    }

    /// The shared test data directory with every test language installed, which
    /// happens once per process.
    ///
    /// # Panics
    ///
    /// Every call panics when the setup failed. The outcome is kept because
    /// `OnceLock` runs a closure again that panicked, and each test would then
    /// repeat the installs.
    pub fn installed_test_data_dir() -> &'static Path {
        static DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();
        DIR.get_or_init(|| {
            let dir = test_data_dir_path();
            std::fs::create_dir_all(&dir)
                .and_then(|()| ensure_test_languages_installed(&dir))
                .map(|()| dir)
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .unwrap_or_else(|error| panic!("test setup failed: {error}"))
    }

    /// Install every language in [`TEST_LANGUAGES`] into `data_dir` if
    /// the `.installed` marker does not list exactly these languages, writing
    /// the marker only when every required install succeeded. Listing them
    /// lets a data dir from before a language was added pick it up.
    ///
    /// Serves the same purpose as `make deps/tree-sitter/.installed` for the
    /// in-process test suite, over an overlapping but not identical language
    /// set. The install short-circuits when a language is up-to-date. The error
    /// names every language that is missing and the reason: without it, a test
    /// fails later for something that has nothing to do with the grammar.
    ///
    /// A failure must not leave the marker behind: a marker over a
    /// half-populated data dir would make every later test process skip setup,
    /// turning a one-off failure into a persistent one until the marker is
    /// deleted by hand.
    pub(super) fn ensure_test_languages_installed(data_dir: &Path) -> std::io::Result<()> {
        let marker = data_dir.join(".installed");
        let languages = TEST_LANGUAGES.join("\n");
        if std::fs::read_to_string(&marker).is_ok_and(|installed| installed == languages) {
            return Ok(());
        }
        let options = LanguageInstallOptions {
            search_paths: Vec::new(),
            data_dir: data_dir.to_path_buf(),
            force: false,
            verbose: false,
            no_cache: false,
            // Test setup runs from a test-harness binary, whose `current_exe()` has
            // no `__compile-parser` subcommand — compile in-process.
            compile: parser::ParserCompile::InProcess,
        };
        install_test_languages(
            |language| install_language(language, &options),
            &[Duration::from_secs(1), Duration::from_secs(3)],
        )?;
        std::fs::write(&marker, languages)
    }

    /// Run `install` for every test language, again after each of `pauses` for
    /// as long as a server answers that it cannot serve the download right now.
    pub(super) fn install_test_languages(
        mut install: impl FnMut(&str) -> InstallResult,
        pauses: &[Duration],
    ) -> std::io::Result<()> {
        let mut failures = Vec::new();
        for language in TEST_LANGUAGES {
            let mut pauses = pauses.iter();
            let errors = loop {
                let result = install(language);
                let errors: Vec<String> = [result.queries_error, result.parser_error]
                    .into_iter()
                    .flatten()
                    .collect();
                if !errors.iter().any(|error| is_server_error(error)) {
                    break errors;
                }
                let Some(pause) = pauses.next() else {
                    break errors;
                };
                std::thread::sleep(*pause);
            };
            if !errors.is_empty() {
                failures.push(format!("{language}: {}", errors.join("; ")));
            }
        }
        if failures.is_empty() {
            return Ok(());
        }
        Err(std::io::Error::other(format!(
            "cannot install the test grammars\n  {}",
            failures.join("\n  ")
        )))
    }

    /// Whether an install error reports an HTTP status 5xx.
    fn is_server_error(error: &str) -> bool {
        error.split("HTTP ").skip(1).any(|rest| {
            let status = rest.split(|c: char| !c.is_ascii_digit()).next();
            status.is_some_and(|status| status.len() == 3 && status.starts_with('5'))
        })
    }
}

/// Resolve the data directory from an env lookup and platform default.
///
/// Separated from `default_data_dir()` so tests can inject a mock env
/// without `unsafe` env var mutation.
fn resolve_data_dir(env_fn: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(val) = env_fn("KAKEHASHI_DATA_DIR")
        && !val.is_empty()
    {
        return Some(PathBuf::from(val));
    }
    dirs::data_dir().map(|p| p.join("kakehashi"))
}

/// Result of installing a language (both parser and queries).
///
/// `#[non_exhaustive]`: what an install has to report about itself has grown
/// twice already in review, and a downstream match or literal should not break
/// the next time it does.
///
/// A language is installed as a unit: every failure path returns before
/// publishing either half, or undoes the one it published.
///
/// The paths describe what this run *settled on*, not what is on disk. They are
/// populated together on success — including when a half was already installed
/// and left alone — and a `None` path with no matching error means this run
/// neither published that half nor left one it had published, which says
/// nothing about a copy an earlier install put there. Read the disk for that.
#[derive(Debug)]
#[non_exhaustive]
pub struct InstallResult {
    /// Path where the parser was installed, if successful.
    pub parser_path: Option<PathBuf>,
    /// Path where queries were installed, if successful.
    pub queries_path: Option<PathBuf>,
    /// Error message if parser install failed.
    pub parser_error: Option<String>,
    /// Error message if queries install failed.
    pub queries_error: Option<String>,
    /// What a failed install left of the queries it had already published, when
    /// undoing them did not fully succeed. `None` on every other outcome.
    pub rollback_residue: Option<RollbackResidue>,
    /// Query files this install downloaded, for the requested language.
    /// Empty when its queries were already present.
    pub files_downloaded: Vec<String>,
}

impl InstallResult {
    /// Check if the installation was fully successful.
    pub fn is_success(&self) -> bool {
        self.parser_error.is_none() && self.queries_error.is_none()
    }
}

/// What a failed install left behind when it could not fully undo itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RollbackResidue {
    /// The queries this install published are still live.
    NewQueriesLive,
    /// Its queries are gone, and so are the ones they displaced — those are in
    /// a backup directory named by the warnings on stderr.
    PreviousQueriesStranded,
}

fn rollback_residue(outcome: queries::RollbackOutcome) -> Option<RollbackResidue> {
    match outcome {
        queries::RollbackOutcome::Undone => None,
        queries::RollbackOutcome::NewQueriesRemain => Some(RollbackResidue::NewQueriesLive),
        queries::RollbackOutcome::PreviousQueriesStranded => {
            Some(RollbackResidue::PreviousQueriesStranded)
        }
    }
}

/// Options for installing one language's parser and queries.
pub struct LanguageInstallOptions {
    /// Base data directory the parser and queries are installed into.
    pub data_dir: PathBuf,
    /// Trusted runtime paths whose query modelines may request dependencies.
    pub search_paths: Vec<PathBuf>,
    /// Reinstall artifacts that are already present.
    pub force: bool,
    /// Print progress details to stderr.
    pub verbose: bool,
    /// Bypass the parser metadata cache.
    pub no_cache: bool,
    /// How to compile the parser source (see [`parser::ParserCompile`]).
    pub compile: parser::ParserCompile,
}

/// Install a language's parser and queries as a unit.
///
/// Both halves are prepared before either is published, so a failure leaves the
/// requested language neither half-installed nor reported as half-failed.
///
/// Two things a failure can still leave behind: queries for a base language the
/// install had to fetch, which are shared with every language that inherits them
/// and inert on their own, and bookkeeping — the parser metadata cache, the
/// `parser/` and `queries/` directories, the per-language lock files, and the
/// removal of an uninstall tombstone for the language.
pub fn install_language(language: &str, options: &LanguageInstallOptions) -> InstallResult {
    install_language_with_query_stager(
        language,
        options,
        queries::NVIM_TREESITTER_QUERIES_URL,
        queries::stage_queries_with_dependencies_from,
    )
}

/// Install a language synchronously, downloading queries from `queries_base_url`.
///
/// Production goes through [`install_language`]; tests use this to point at a
/// fixture server. Local HTTP fixtures need the test-only wrapper below so
/// production downloads stay HTTPS-only.
#[cfg(test)]
fn install_language_blocking(
    language: &str,
    data_dir: &std::path::Path,
    force: bool,
    queries_base_url: &str,
    compile: parser::ParserCompile,
) -> InstallResult {
    install_language_with_query_stager(
        language,
        &LanguageInstallOptions {
            search_paths: Vec::new(),
            data_dir: data_dir.to_path_buf(),
            force,
            verbose: false,
            no_cache: false,
            compile,
        },
        queries_base_url,
        queries::stage_queries_with_dependencies_from,
    )
}

fn install_language_with_query_stager(
    language: &str,
    options: &LanguageInstallOptions,
    queries_base_url: &str,
    stage_queries: impl Fn(
        &str,
        &str,
        &std::path::Path,
        bool,
        &[PathBuf],
    ) -> Result<queries::StagedQueryInstall, queries::QueryInstallError>,
) -> InstallResult {
    let data_dir = options.data_dir.as_path();
    let force = options.force;
    let mut result = InstallResult {
        parser_path: None,
        queries_path: None,
        parser_error: None,
        queries_error: None,
        rollback_residue: None,
        files_downloaded: Vec::new(),
    };

    // The queries installer re-checks names itself, but the parser
    // installer also builds paths from the name (`parser/<name>.<ext>`),
    // so reject traversal-capable names before touching either. Report the
    // queries installer's wording, which names the allowed characters — the
    // user's next move is to correct the name.
    if !queries::is_safe_language_name(language) {
        let reason =
            queries::QueryInstallError::InvalidLanguageName(language.escape_default().to_string())
                .to_string();
        result.parser_error = Some(reason.clone());
        result.queries_error = Some(reason);
        return result;
    }

    // No tombstone clear here. Staging does it, once per language and under
    // that language's lock — including the requested one, which is a dependency
    // of itself. A second clear is exactly what erases a tombstone an uninstall
    // wrote in between, which is the race clearing it once was written to close.

    // Stage both halves before publishing either, so a language is never left
    // half-installed: whichever half fails, every staging artifact is dropped
    // and the requested language's parser and queries stay unpublished.
    //
    // Queries first because they are the cheap half — a language whose queries
    // cannot be fetched is rejected in seconds instead of after a parser
    // compile that would then be thrown away. Following `; inherits:` here is
    // what makes languages like html (which keeps its @comment capture in
    // html_tags) highlight correctly.
    let mut staged_queries = match stage_queries(
        queries_base_url,
        language,
        data_dir,
        force,
        &options.search_paths,
    ) {
        Ok(staged) => staged,
        Err(e) => {
            result.queries_error = Some(e.to_string());
            return result;
        }
    };

    let parser_options = parser::InstallOptions {
        data_dir: data_dir.to_path_buf(),
        force,
        verbose: options.verbose,
        no_cache: options.no_cache,
        // Caller-chosen: the killable subprocess re-execs this binary's
        // `__compile-parser`, so it is valid only when `current_exe()` is the
        // kakehashi binary. The production caller (LSP auto-install) is, and asks
        // for it; test/embedder callers pass InProcess.
        compile: options.compile,
    };
    let staged_parser = match parser::stage_parser(language, &parser_options) {
        Ok(staged) => staged,
        Err(e) => {
            result.parser_error = Some(e.to_string());
            return result;
        }
    };

    // From here on every artifact moves together, so take the locks that order
    // this install against another install or an uninstall — one per language
    // it depends on, since a base language it inherits is as load-bearing as
    // its own queries. Taken after staging, so a compile never blocks anyone.
    let transaction = match queries::lock_languages(data_dir, staged_queries.dependencies()) {
        Ok(locks) => locks,
        Err(e) => {
            result.queries_error = Some(e.to_string());
            return result;
        }
    };
    if transaction
        .iter()
        .any(queries::LanguageLock::language_was_uninstalled)
    {
        result.queries_error = Some(format!(
            "'{}' or a language it inherits was uninstalled while it was being installed",
            language
        ));
        return result;
    }

    // Recheck live queries skipped during staging and runtime declarations for
    // staged copies. Managed files stay settled under the locks; user edits to
    // external files are only observed, not serialized by those locks.
    if let Some(unstable) = staged_queries.unstable_dependency() {
        result.queries_error =
            Some(queries::QueryInstallError::DependencyChanged(unstable.to_string()).to_string());
        return result;
    }

    // A parser that appeared since staging belongs to a concurrent install of
    // the same language. Without `force`, the query side already yields to such
    // a winner (`PublishQueryDirOutcome::AlreadyComplete`); yield the parser the
    // same way, or the two halves can end up published by different installs —
    // one's queries beside the other's grammar. Dropping the staged parser here
    // reclaims the compiled file.
    let staged_parser =
        staged_parser.yield_to_existing(force, parser_file_exists(language, data_dir));
    if matches!(staged_parser, parser::StagedParserOutcome::Staged(_)) {
        // This install is the one establishing the pair, so its queries publish
        // with its parser instead of yielding to a copy that appeared since
        // staging — an install of a language that *inherits* this one can
        // publish these queries without holding this language's lock.
        staged_queries.claim_requested_language();
    }

    let published_queries = match staged_queries.publish() {
        Ok(published) => published,
        Err(failure) => {
            // Publishing can fail *after* it has published something, and its
            // own rollback can fail in turn. Either way this is not a
            // residue-free failure: the error says what went wrong, the residue
            // says what is still on disk because of it.
            result.rollback_residue = rollback_residue(failure.residue).or_else(|| {
                matches!(
                    failure.error,
                    queries::QueryInstallError::PreviousQueriesStranded { .. }
                )
                .then_some(RollbackResidue::PreviousQueriesStranded)
            });
            result.queries_error = Some(failure.error.to_string());
            return result;
        }
    };

    // The parser is published last: requests are routed to a language only once
    // its parser is registered, so an install cut short here leaves inert
    // queries rather than a parser whose queries are missing.
    //
    // AlreadyInstalled means the artifact is present and usable — success, not
    // failure; treating it as an error made the auto-install manager degrade a
    // fully-installed language to a warning about its own success.
    match staged_parser {
        parser::StagedParserOutcome::Staged(staged) => match staged.publish() {
            Ok(parser_result) => result.parser_path = Some(parser_result.install_path),
            Err(e) => {
                result.rollback_residue = rollback_residue(published_queries.rollback());
                result.parser_error = Some(e.to_string());
                return result;
            }
        },
        parser::StagedParserOutcome::AlreadyInstalled(_) => {
            // Staging saw this parser before the transaction lock was taken, so
            // re-check it rather than trusting what it found: publishing queries
            // against a parser an uninstall has since removed is the
            // queries-only state this lock exists to prevent, and nothing was
            // staged that could replace it.
            let Some(path) = parser_file_exists(language, data_dir) else {
                result.rollback_residue = rollback_residue(published_queries.rollback());
                result.parser_error = Some(format!(
                    "the installed parser for '{}' was removed while it was being installed",
                    language
                ));
                return result;
            };
            result.parser_path = Some(path);
        }
    }

    let committed = published_queries.commit();
    drop(transaction);
    match committed {
        queries::CommittedQueryInstall::Installed(query_result) => {
            result.queries_path = Some(query_result.install_path);
            result.files_downloaded = query_result.files_downloaded;
        }
        queries::CommittedQueryInstall::AlreadyInstalled(path) => {
            result.queries_path = Some(path);
        }
    }

    result
}

/// Install a language asynchronously (both parser and queries).
///
/// Wraps the blocking install functions in `spawn_blocking` so it is safe to
/// call from async contexts like the LSP server.
pub(crate) async fn install_language_async(
    language: String,
    search_paths: Vec<PathBuf>,
    data_dir: PathBuf,
    force: bool,
    compile: parser::ParserCompile,
) -> InstallResult {
    // Run blocking install operations in a separate thread pool
    tokio::task::spawn_blocking(move || {
        install_language(
            &language,
            &LanguageInstallOptions {
                search_paths,
                data_dir,
                force,
                // Auto-install runs in the background: no progress chatter on
                // the server's stderr, and always use the metadata cache.
                verbose: false,
                no_cache: false,
                compile,
            },
        )
    })
    .await
    .unwrap_or_else(|e| InstallResult {
        parser_path: None,
        queries_path: None,
        parser_error: Some(format!("Task panicked: {}", e)),
        queries_error: None,
        rollback_residue: None,
        files_downloaded: Vec::new(),
    })
}

#[cfg(test)]
fn install_language_blocking_allowing_http_queries_for_tests(
    language: &str,
    data_dir: &std::path::Path,
    force: bool,
    queries_base_url: &str,
    compile: parser::ParserCompile,
) -> InstallResult {
    install_language_with_search_paths_allowing_http_queries_for_tests(
        language,
        data_dir,
        Vec::new(),
        force,
        queries_base_url,
        compile,
    )
}

#[cfg(test)]
fn install_language_with_search_paths_allowing_http_queries_for_tests(
    language: &str,
    data_dir: &std::path::Path,
    search_paths: Vec<PathBuf>,
    force: bool,
    queries_base_url: &str,
    compile: parser::ParserCompile,
) -> InstallResult {
    install_language_with_query_stager(
        language,
        &LanguageInstallOptions {
            search_paths,
            data_dir: data_dir.to_path_buf(),
            force,
            verbose: false,
            no_cache: false,
            compile,
        },
        queries_base_url,
        queries::stage_queries_with_dependencies_from_allowing_http_for_tests,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the test setup with an installer that answers `lua` with each of
    /// `lua_errors` in turn, then installs it. Returns the outcome and how often
    /// `lua` was tried.
    fn set_up_with_lua_errors(lua_errors: &[&str]) -> (std::io::Result<()>, usize) {
        let mut errors = lua_errors.iter();
        let mut tried = 0;
        let outcome = test_support::install_test_languages(
            |language| {
                let mut error = None;
                if language == "lua" {
                    tried += 1;
                    error = errors.next().map(|error| error.to_string());
                }
                InstallResult {
                    parser_path: None,
                    queries_path: None,
                    parser_error: None,
                    queries_error: error,
                    rollback_residue: None,
                    files_downloaded: Vec::new(),
                }
            },
            &[std::time::Duration::ZERO; 2],
        );
        (outcome, tried)
    }

    #[test]
    fn a_failed_test_setup_names_the_grammar_and_the_reason() {
        let (outcome, tried) =
            set_up_with_lua_errors(&["HTTP 404 for https://example.invalid/lua"]);
        let error = outcome.expect_err("a missing grammar must fail the setup");
        assert_eq!(
            error.to_string(),
            "cannot install the test grammars\n  lua: HTTP 404 for https://example.invalid/lua"
        );
        assert_eq!(tried, 1, "only a server error may pass by itself");
    }

    #[test]
    fn the_test_setup_tries_again_after_a_server_error() {
        let unavailable = "HTTP error: HTTP 503 fetching parsers.lua";
        let (outcome, tried) = set_up_with_lua_errors(&[unavailable; 2]);
        outcome.expect("the third answer has the grammar");
        assert_eq!(tried, 3);
    }

    #[test]
    fn the_test_setup_gives_up_on_a_lasting_server_error() {
        let (outcome, tried) = set_up_with_lua_errors(&["HTTP 503 for lua"; 9]);
        let error = outcome.expect_err("the grammar never came");
        assert!(error.to_string().contains("lua: HTTP 503"), "{error}");
        assert_eq!(tried, 3);
    }

    #[test]
    fn test_default_data_dir_returns_some() {
        let dir = default_data_dir();
        assert!(dir.is_some());
        let path = dir.unwrap();
        assert!(path.to_string_lossy().contains("kakehashi"));
    }

    #[test]
    fn test_resolve_data_dir_uses_env_var_when_set() {
        let env = |var: &str| match var {
            "KAKEHASHI_DATA_DIR" => Some("/custom/data/dir".to_string()),
            _ => None,
        };
        assert_eq!(
            resolve_data_dir(env),
            Some(PathBuf::from("/custom/data/dir"))
        );
    }

    #[test]
    fn test_resolve_data_dir_ignores_empty_env_var() {
        let env = |var: &str| match var {
            "KAKEHASHI_DATA_DIR" => Some(String::new()),
            _ => None,
        };
        let dir = resolve_data_dir(env);
        // Should fall back to platform default, not return empty path
        assert!(dir.is_some());
        assert!(dir.unwrap().to_string_lossy().contains("kakehashi"));
    }

    #[test]
    fn test_resolve_data_dir_falls_back_when_env_unset() {
        let env = |_: &str| None;
        let dir = resolve_data_dir(env);
        // Should use platform default (dirs::data_dir() + "kakehashi")
        assert!(dir.is_some());
        assert!(dir.unwrap().to_string_lossy().contains("kakehashi"));
    }

    /// Serve canned query files over HTTP from an OS-assigned local port.
    ///
    /// `routes` maps request paths (e.g. "/lang/highlights.scm") to bodies;
    /// unknown paths get a 404, mirroring how raw.githubusercontent.com
    /// responds for query files a language doesn't provide. Returns the
    /// base URL. The serving thread lives until the test process exits.
    fn spawn_query_file_server(routes: Vec<(&str, &str)>) -> String {
        use std::io::{BufRead, BufReader, Write};

        let routes: Vec<(String, String)> = routes
            .into_iter()
            .map(|(p, b)| (p.to_string(), b.to_string()))
            .collect();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind local server");
        let base_url = format!("http://{}", listener.local_addr().unwrap());

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(&mut stream);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                // Drain headers so the client sees a clean request/response
                // cycle; bail on EOF (Ok(0)) so a half-sent request can't
                // spin this loop forever.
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
                    Some((_, body)) => format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    ),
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

    /// Auto-install must follow `; inherits:` in downloaded highlights.scm.
    ///
    /// Regression test: the LSP auto-install path installed only the
    /// requested language's queries, so `html` arrived without `html_tags`
    /// and its highlights query failed to load at runtime (the `@comment`
    /// capture for `<!-- -->` lives in the inherited file).
    #[test]
    fn auto_install_installs_inherited_query_dependencies() {
        let temp = tempfile::TempDir::new().unwrap();
        let data_dir = temp.path();

        // Pre-create the parser artifact so install_parser short-circuits
        // with AlreadyExists and the test never touches the network for it.
        let parser_dir = data_dir.join("parser");
        std::fs::create_dir_all(&parser_dir).unwrap();
        std::fs::write(
            parser_dir.join(format!("child_lang.{}", std::env::consts::DLL_EXTENSION)),
            "",
        )
        .unwrap();

        let base_url = spawn_query_file_server(vec![
            (
                "/child_lang/highlights.scm",
                "; inherits: parent_lang\n(identifier) @variable\n",
            ),
            ("/parent_lang/highlights.scm", "(comment) @comment\n"),
        ]);

        let result = install_language_blocking_allowing_http_queries_for_tests(
            "child_lang",
            data_dir,
            false,
            &base_url,
            parser::ParserCompile::InProcess,
        );

        assert!(
            result.queries_error.is_none(),
            "queries install should succeed: {:?}",
            result.queries_error
        );
        assert!(
            data_dir
                .join("queries")
                .join("child_lang")
                .join("highlights.scm")
                .exists(),
            "requested language queries should be installed"
        );
        assert!(
            data_dir
                .join("queries")
                .join("parent_lang")
                .join("highlights.scm")
                .exists(),
            "inherited parent queries should be installed alongside the child"
        );
    }

    /// The top-level language name becomes a path segment
    /// (`queries/<name>/`) and a URL segment, exactly like inherited names —
    /// it must obey the same `[a-z0-9_]+` rule or installing `../../evil`
    /// writes outside the data dir.
    #[test]
    fn install_rejects_unsafe_top_level_language_name() {
        let temp = tempfile::TempDir::new().unwrap();
        // Nest the data dir so an escape stays inside the TempDir.
        let data_dir = temp.path().join("nest").join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        // Serve highlights.scm under both the raw and the dot-segment-
        // normalized path, so the download succeeds (and the escape would
        // persist) no matter how the HTTP client treats `..` in URLs.
        let body = "(comment) @comment\n";
        let base_url = spawn_query_file_server(vec![
            ("/evil/highlights.scm", body),
            ("/../../evil/highlights.scm", body),
        ]);

        let result = queries::install_queries_with_dependencies_from(
            &base_url,
            "../../evil",
            &data_dir,
            false,
        );

        assert!(
            matches!(
                result,
                Err(queries::QueryInstallError::InvalidLanguageName(_))
            ),
            "unsafe top-level language name must be rejected"
        );
        assert!(
            !temp.path().join("nest").join("evil").exists(),
            "install must not write outside the queries dir"
        );
    }

    /// The queries installer validates names itself, but the parser
    /// installer also builds paths from the language name
    /// (`parser/<name>.<ext>`), so `install_language_blocking` must reject
    /// unsafe names before touching either installer.
    #[test]
    fn install_language_blocking_rejects_unsafe_language_name() {
        let temp = tempfile::TempDir::new().unwrap();
        let data_dir = temp.path().join("nest").join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let result = install_language_blocking(
            "../../evil",
            &data_dir,
            false,
            "http://127.0.0.1:1",
            parser::ParserCompile::InProcess,
        );

        assert!(!result.is_success(), "unsafe name must not install");
        assert!(
            result
                .parser_error
                .as_deref()
                .is_some_and(|e| e.contains("Invalid language name")),
            "parser side must be blocked by the name guard, got {:?}",
            result.parser_error
        );
        assert!(
            result
                .queries_error
                .as_deref()
                .is_some_and(|e| e.contains("Invalid language name")),
            "queries side must be blocked by the name guard, got {:?}",
            result.queries_error
        );
        assert!(
            !temp.path().join("nest").join("evil").exists(),
            "nothing may be written outside the data dir"
        );
    }

    /// A language whose parser and queries are already on disk is a
    /// successful install, not a failure: reporting AlreadyExists as an
    /// error made the auto-install manager degrade a fully-usable language
    /// to a warning about its own success.
    #[test]
    fn install_language_blocking_treats_already_installed_as_success() {
        let temp = tempfile::TempDir::new().unwrap();
        let data_dir = temp.path();

        let parser_dir = data_dir.join("parser");
        std::fs::create_dir_all(&parser_dir).unwrap();
        std::fs::write(
            parser_dir.join(format!("exists_lang.{}", std::env::consts::DLL_EXTENSION)),
            "",
        )
        .unwrap();
        let queries_dir = data_dir.join("queries").join("exists_lang");
        std::fs::create_dir_all(&queries_dir).unwrap();
        std::fs::write(queries_dir.join("highlights.scm"), "(comment) @comment\n").unwrap();
        queries::write_install_marker_for_tests(&queries_dir).unwrap();

        // Everything exists, so no download may happen — point the base URL
        // at a closed port to fail loudly if one is attempted anyway.
        let result = install_language_blocking(
            "exists_lang",
            data_dir,
            false,
            "http://127.0.0.1:1",
            parser::ParserCompile::InProcess,
        );

        assert!(
            result.is_success(),
            "already-installed language must count as success: parser_error={:?} queries_error={:?}",
            result.parser_error,
            result.queries_error
        );
        assert_eq!(
            result.parser_path,
            Some(parser_dir.join(format!("exists_lang.{}", std::env::consts::DLL_EXTENSION)))
        );
        assert_eq!(result.queries_path, Some(queries_dir));
    }

    #[test]
    fn test_install_result_success_check() {
        let success = InstallResult {
            parser_path: Some(PathBuf::from("/tmp/parser")),
            queries_path: Some(PathBuf::from("/tmp/queries")),
            parser_error: None,
            queries_error: None,
            rollback_residue: None,
            files_downloaded: Vec::new(),
        };
        assert!(success.is_success());

        let failure = InstallResult {
            parser_path: None,
            queries_path: None,
            parser_error: Some("Parser failed".to_string()),
            queries_error: Some("Queries failed".to_string()),
            rollback_residue: None,
            files_downloaded: Vec::new(),
        };
        assert!(!failure.is_success());
    }

    /// Preparing the query side — taking the language lock and clearing any
    /// uninstall tombstone — happens before either half is staged, so its
    /// failure is a query error and nothing else.
    #[test]
    fn install_language_reports_tombstone_cleanup_as_query_error_only() {
        let temp = tempfile::TempDir::new().unwrap();
        let data_dir = temp.path();

        // An already-installed parser, so "no parser was published" is a claim
        // about this run rather than about an empty data dir.
        let parser_dir = data_dir.join("parser");
        std::fs::create_dir_all(&parser_dir).unwrap();
        let parser_file = parser_dir.join(format!("lua.{}", std::env::consts::DLL_EXTENSION));
        std::fs::write(&parser_file, "").unwrap();
        // A file where the queries directory belongs makes tombstone cleanup
        // fail; the base URL points nowhere so a download would fail loudly.
        std::fs::write(data_dir.join("queries"), "not a directory").unwrap();
        // Derived the same way the installer does, so the assertion follows the
        // code rather than a copy of its message.
        let expected_queries_error = queries::lock_language(data_dir, "lua")
            .and_then(|_lock| queries::clear_uninstall_tombstone_for_install(data_dir, "lua"))
            .unwrap_err()
            .to_string();

        let result = install_language_blocking(
            "lua",
            data_dir,
            false,
            "https://example.invalid",
            parser::ParserCompile::InProcess,
        );

        assert!(
            result.parser_error.is_none(),
            "tombstone cleanup must not be reported as a parser error"
        );
        assert_eq!(
            result.queries_error.as_deref(),
            Some(expected_queries_error.as_str())
        );
        assert!(
            result.parser_path.is_none(),
            "a failure before staging must not report the already-installed parser as this \
             run's work"
        );
        assert!(
            parser_file.exists(),
            "a failed install must not disturb an already-installed parser"
        );
    }

    /// All-or-nothing: a language whose queries cannot be fetched must not
    /// leave a compiled parser behind. The parser here is pre-installed, so
    /// the assertion is about what the failed run publishes, not about
    /// compiling one.
    #[test]
    fn failed_queries_publish_no_parser() {
        let temp = tempfile::TempDir::new().unwrap();
        let data_dir = temp.path();
        // A parser is already on disk: the old installer reported it as this
        // run's `parser_path`, which is exactly what must not happen when the
        // queries half fails.
        let parser_dir = data_dir.join("parser");
        std::fs::create_dir_all(&parser_dir).unwrap();
        let parser_file = parser_dir.join(format!(
            "unsupported_lang.{}",
            std::env::consts::DLL_EXTENSION
        ));
        std::fs::write(&parser_file, "").unwrap();
        // No routes: highlights.scm 404s, so the language is unsupported.
        let base_url = spawn_query_file_server(vec![]);

        let result = install_language_blocking_allowing_http_queries_for_tests(
            "unsupported_lang",
            data_dir,
            false,
            &base_url,
            parser::ParserCompile::InProcess,
        );

        assert!(!result.is_success(), "the install must fail");
        assert!(
            result.parser_path.is_none(),
            "a failed install must not report an installed parser"
        );
        assert!(
            parser_file.exists(),
            "a failed install must leave the parser that was already there alone"
        );
        assert!(
            !data_dir.join("queries").join("unsupported_lang").exists(),
            "a failed install must not leave queries on disk"
        );
    }

    /// The inherited-parent chain is staged before anything is published, so a
    /// parent that 404s takes the whole install down with it — including the
    /// child's queries, which would otherwise be published with a dangling
    /// `; inherits:`.
    #[test]
    fn a_failing_inherited_parent_publishes_neither_half() {
        let temp = tempfile::TempDir::new().unwrap();
        let data_dir = temp.path();
        let parser_dir = data_dir.join("parser");
        std::fs::create_dir_all(&parser_dir).unwrap();
        std::fs::write(
            parser_dir.join(format!("orphan_child.{}", std::env::consts::DLL_EXTENSION)),
            "",
        )
        .unwrap();
        let base_url = spawn_query_file_server(vec![(
            "/orphan_child/highlights.scm",
            "; inherits: missing_parent\n(identifier) @variable\n",
        )]);

        let result = install_language_blocking_allowing_http_queries_for_tests(
            "orphan_child",
            data_dir,
            false,
            &base_url,
            parser::ParserCompile::InProcess,
        );

        assert!(
            !result.is_success(),
            "a missing parent must fail the install"
        );
        assert!(
            result.parser_path.is_none(),
            "a failed install must not report the pre-existing parser as installed"
        );
        assert!(
            !data_dir.join("queries").join("orphan_child").exists(),
            "the child's queries must not be published without the parent it inherits"
        );
    }

    /// A parent that a search path outside the data directory already
    /// provides as a base query is what the loader resolves; it must not
    /// block the requested language's install because upstream lacks it.
    #[test]
    fn a_parent_provided_only_by_a_search_path_does_not_block_the_install() {
        let temp = tempfile::TempDir::new().unwrap();
        let data_dir = temp.path().join("data");
        let runtime = temp.path().join("runtime");
        let parser_dir = data_dir.join("parser");
        std::fs::create_dir_all(&parser_dir).unwrap();
        std::fs::write(
            parser_dir.join(format!("child_lang.{}", std::env::consts::DLL_EXTENSION)),
            "",
        )
        .unwrap();
        std::fs::create_dir_all(runtime.join("queries/child_lang")).unwrap();
        std::fs::create_dir_all(runtime.join("queries/custom_lang")).unwrap();
        std::fs::write(
            runtime.join("queries/child_lang/highlights.scm"),
            ";; extends\n;; inherits: custom_lang\n",
        )
        .unwrap();
        std::fs::write(
            runtime.join("queries/custom_lang/highlights.scm"),
            "(comment) @comment\n",
        )
        .unwrap();
        // Upstream has the child only: fetching custom_lang would 404.
        let base_url = spawn_query_file_server(vec![(
            "/child_lang/highlights.scm",
            "(identifier) @variable\n",
        )]);

        let result = install_language_with_search_paths_allowing_http_queries_for_tests(
            "child_lang",
            &data_dir,
            vec![runtime],
            false,
            &base_url,
            parser::ParserCompile::InProcess,
        );

        assert!(
            result.is_success(),
            "a search-path parent must not fail the install: {:?} / {:?}",
            result.parser_error,
            result.queries_error
        );
        assert!(data_dir.join("queries/child_lang/highlights.scm").is_file());
        assert!(
            !data_dir.join("queries/custom_lang").exists(),
            "a parent provided outside the data directory is not copied into it"
        );
    }
}
