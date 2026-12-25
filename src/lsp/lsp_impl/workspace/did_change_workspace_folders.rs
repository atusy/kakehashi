//! Upstream `workspace/didChangeWorkspaceFolders` lifecycle handling.

use tower_lsp_server::ls_types::DidChangeWorkspaceFoldersParams;

use crate::error::LockResultExt;
use crate::lsp::settings::SettingsLoadOutcome;

use super::super::{
    Kakehashi, ReloadTrigger, lifecycle::config_root_after_folder_change, lock_settings_reload,
};

impl Kakehashi {
    pub(crate) async fn did_change_workspace_folders_impl(
        &self,
        params: DidChangeWorkspaceFoldersParams,
    ) {
        let added = params.event.added;
        let removed = params.event.removed;

        // Reading the settings in effect, merging the reloaded root onto them,
        // and publishing the result share the one reload transaction
        // `workspace/didChangeConfiguration` uses. Without it a configuration
        // push racing this notification can publish a merge derived from the
        // snapshot the other has already replaced.
        //
        // The pool's folder set moves inside that transaction too: it is what
        // the configuration root is derived from, so committing it first would
        // let a push anchor against the old root after the workspace has
        // already moved. The lock order is reload-then-connections on every
        // path that takes both, since the settings reload also reaches the
        // bridge. Taken even for an event that may turn out to name no
        // folder: the pool's own emptiness check below returns before it
        // ever reaches `connections`, so nothing is held across that check.
        let reload = lock_settings_reload().await;

        // The pool owns the definition of "this event changed something" and
        // reports it, so this reload cannot drift from that definition by
        // duplicating its own emptiness check. An event that named no folder
        // moved no project: re-deriving the settings root from it would drop
        // the project config layer for a session whose folder list is empty,
        // and reparsing every open document plus a semantic-tokens refresh is
        // a high price for a notification that said nothing.
        if !self
            .bridge
            .pool()
            .apply_workspace_folder_change(added, &removed)
            .await
        {
            drop(reload);
            return;
        }

        // The change above recycles client-fallback connections, which is
        // exactly where a `forceStart` warm-up lives — it has no document, so
        // no marker root, so no other key. Re-assert it here rather than
        // relying on the settings application below: a rejected reload returns
        // before reaching it, and a warm-up that nothing re-acquires (a policy server
        // with `languages = []` has no document to trigger one) would
        // otherwise stay dead for the session. Idempotent per key, so the
        // later application re-asserting it costs nothing.
        self.bridge
            .force_start_servers(&self.settings_manager.load_settings());

        // An emptied folder list does not leave the session rootless when the
        // client named another root: the rungs below `workspaceFolders` answer,
        // as they did at initialize. A client that named none gets no project
        // layer rather than the launch directory.
        let first_folder = self
            .bridge
            .pool()
            .client_workspace()
            .folders
            .and_then(|folders| folders.first().cloned());
        let config_root = config_root_after_folder_change(
            first_folder.as_ref().map(|folder| &folder.uri),
            self.settings_manager.folderless_root(),
        );

        // The root stays local until the settings derived from it are the ones
        // in effect. Publishing it earlier would leave a rejected reload with
        // the new root over the old snapshot, so the next pushed layer would
        // anchor to a workspace the settings in effect know nothing about.
        let root_changed = *self.settings_manager.config_root() != config_root;
        let mut layers = self
            .client_layers
            .read()
            .recover_poison("client_layers replay")
            .clone();
        let mut recomposed = self
            .recompose_settings(config_root.path.as_deref(), layers.to_fold_order())
            .await;
        // The previous root's answer is only a stand-in until the new root's
        // arrives (see below). When the new root's files are not valid under
        // it, it goes now: rejecting the switch instead would also skip the
        // pull that replaces it, and keep the session in the project it left.
        if root_changed && recomposed.settings.is_err() && layers.replace_pulled(None) {
            recomposed = self
                .recompose_client_layers(
                    recomposed.base,
                    config_root.path.as_deref(),
                    layers.to_fold_order(),
                )
                .await;
        }
        let SettingsLoadOutcome {
            raw_settings,
            settings,
            base,
            ..
        } = recomposed;
        match settings {
            Ok(settings) => {
                // The files were just read again: the prefix a later
                // client-layer rebuild resumes from is theirs now.
                *self
                    .settings_base
                    .write()
                    .recover_poison("settings_base root change") = base;
                *self
                    .client_layers
                    .write()
                    .recover_poison("client_layers root change") = layers;
                let warnings = Self::misconfigured_settings_warnings(&settings);
                self.settings_manager.set_config_root(config_root);
                self.apply_raw_settings_locked(
                    &reload,
                    ReloadTrigger::WorkspaceFolders,
                    raw_settings,
                    settings,
                )
                .await;
                drop(reload);
                self.warn_on_misconfigured_settings(&warnings).await;
                // Only now that the new root is in effect, so the request names
                // it and the answer anchors to it. Until that arrives the old
                // answer stays: without it, this reload would respawn every
                // bridge server configured only through the editor.
                if root_changed {
                    self.pull_client_configuration().await;
                }
            }
            Err(error) => {
                drop(reload);
                let event = crate::lsp::SettingsEvent::error(format!(
                    "The workspace folders changed, but the configuration is invalid: {error}. \
                     Previous settings remain in effect. \
                     Please correct the invalid settings or remove them from your config.",
                ));
                self.notifier().log_settings_events(&[event]).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serial_test::serial;
    use std::sync::Arc;
    use std::time::Duration;
    use tower_lsp_server::LspService;
    use tower_lsp_server::ls_types::{WorkspaceFolder, WorkspaceFoldersChangeEvent};

    /// Restores `XDG_CONFIG_HOME` when dropped, even if the test body panics —
    /// matching the convention in `src/config/user.rs` / `src/lsp/settings.rs`.
    /// Callers must carry `#[serial(xdg_env)]`, since the variable is
    /// process-wide.
    struct XdgConfigHomeGuard(Option<std::ffi::OsString>);

    impl XdgConfigHomeGuard {
        fn set(path: &std::path::Path) -> Self {
            let original = std::env::var_os("XDG_CONFIG_HOME");
            // SAFETY: #[serial(xdg_env)] prevents concurrent modification of
            // XDG_CONFIG_HOME.
            unsafe { std::env::set_var("XDG_CONFIG_HOME", path) };
            Self(original)
        }
    }

    impl Drop for XdgConfigHomeGuard {
        fn drop(&mut self) {
            // SAFETY: #[serial(xdg_env)] prevents concurrent modification of
            // XDG_CONFIG_HOME.
            unsafe {
                match self.0.take() {
                    Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                    None => std::env::remove_var("XDG_CONFIG_HOME"),
                }
            }
        }
    }

    /// An event naming neither an addition nor a removal describes no change
    /// of project: `apply_workspace_folder_change` already reports as much
    /// (see `pool.rs`), and this handler owns the expensive half of reacting
    /// to a folder change — the settings reload, which invalidates every open
    /// document's parse tree and pushes a workspace-wide
    /// `semanticTokens/refresh`. Paying that cost for a notification that
    /// changed nothing is wasteful.
    ///
    /// Asserted via the settings snapshot's own identity rather than a new
    /// counter: `apply_raw_settings_locked` always publishes a fresh `Arc`
    /// through `SettingsManager::apply_settings_with_raw`, regardless of
    /// whether the content actually differs (see `apply_shared_settings_locked`
    /// in `lsp_impl.rs`), so an unmoved pointer is proof the whole reload
    /// transaction — `load_settings`, `WorkspaceSettings::try_from_settings`,
    /// `apply_raw_settings_locked` — never ran.
    ///
    /// `XDG_CONFIG_HOME` is isolated even though the *current* early return
    /// never reaches `load_settings`: this test exists to catch a regression
    /// that removes that early return, and a false pass is exactly what a
    /// developer machine's real `~/.config/kakehashi/kakehashi.toml` could
    /// produce in that case — e.g. an invalid real config makes
    /// `WorkspaceSettings::try_from_settings` fail before publishing a new
    /// snapshot, leaving `Arc::ptr_eq` true for the wrong reason and hiding
    /// the very regression this test is meant to catch.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn an_empty_folder_event_does_not_reload_settings() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());

        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let before = server.settings_manager.load_settings_pair();

        tokio::time::timeout(
            Duration::from_secs(5),
            server.did_change_workspace_folders_impl(DidChangeWorkspaceFoldersParams {
                event: WorkspaceFoldersChangeEvent {
                    added: Vec::new(),
                    removed: Vec::new(),
                },
            }),
        )
        .await
        .expect("an event that names no folder must return without a reload");

        let after = server.settings_manager.load_settings_pair();
        assert!(
            Arc::ptr_eq(&before, &after),
            "an event that names no folder must not run the settings-reload \
             transaction at all"
        );
    }

    /// Regression guard for the branch above: a real folder change must still
    /// reach the reload. `WorkspaceSettings::try_from_settings` succeeds for
    /// the default settings this session starts with, so the `Ok` arm runs
    /// `apply_raw_settings_locked`, which republishes a fresh snapshot even
    /// though its *content* is unchanged from the default.
    ///
    /// `XDG_CONFIG_HOME` is pointed at an empty scratch directory for the
    /// duration of the call. Unlike the sibling test above, this path DOES
    /// reach `load_settings`, which reads `$XDG_CONFIG_HOME` (falling back to
    /// `~/.config`) for a real user config file — left unisolated, a
    /// developer machine's own `~/.config/kakehashi/kakehashi.toml` loads
    /// instead of empty defaults, and its real search paths / language
    /// configuration can turn this call into actual disk work whose outcome
    /// (and duration, past the 5s bound below) depends on whoever's machine
    /// runs it, rather than on the code under test.
    ///
    /// The added folder is a real scratch directory rather than a bare
    /// `file:///added`, for the same reason: `load_settings` also reads
    /// `<root>/kakehashi.toml` from the folder it derives as the project
    /// root, and a literal `/added` risks resolving to a real top-level
    /// directory (and a real config file inside it) on some host.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn a_non_empty_folder_event_still_reloads_settings() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let workspace_dir = tempfile::tempdir().expect("failed to create scratch workspace dir");
        // `Url::from_directory_path` percent-encodes reserved characters and
        // handles platform path quirks (e.g. Windows drive letters) that a
        // bare `format!("file://{}", ...)` would mangle if the scratch path
        // ever contained one — `$TMPDIR` is not guaranteed plain-ASCII.
        let folder_uri = url::Url::from_directory_path(workspace_dir.path())
            .expect("scratch workspace dir must convert to a file:// URL");

        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        let before = server.settings_manager.load_settings_pair();

        tokio::time::timeout(
            Duration::from_secs(5),
            server.did_change_workspace_folders_impl(DidChangeWorkspaceFoldersParams {
                event: WorkspaceFoldersChangeEvent {
                    added: vec![WorkspaceFolder {
                        uri: folder_uri.as_str().parse().unwrap(),
                        name: "added".to_string(),
                    }],
                    removed: Vec::new(),
                },
            }),
        )
        .await
        .expect("a real folder change must not hang the reload");

        let after = server.settings_manager.load_settings_pair();
        assert!(
            !Arc::ptr_eq(&before, &after),
            "a real folder change must still run the settings-reload transaction"
        );
    }

    fn folder(dir: &std::path::Path, name: &str) -> WorkspaceFolder {
        let uri = url::Url::from_directory_path(dir)
            .expect("scratch workspace dir must convert to a file:// URL");
        WorkspaceFolder {
            uri: uri.as_str().parse().unwrap(),
            name: name.to_string(),
        }
    }

    /// Drive `initialize` through the real service — a client may only be
    /// sent requests once it is initialized — for a client that can answer
    /// `workspace/configuration`. Every server→client request is answered, a
    /// configuration pull with the next of `answers` (the last one repeating
    /// once they run out), and the `workspace/configuration` params are
    /// recorded.
    async fn initialized_server_answering(
        workspace_folders: serde_json::Value,
        answers: Vec<serde_json::Value>,
    ) -> (
        LspService<Kakehashi>,
        Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        let answers = answers.into_iter().map(section).collect();
        initialized_server_holding_answers(workspace_folders, None, answers, None).await
    }

    /// What the client sends back for a pull: the whole `result`, or an error
    /// response.
    type PullResponse = Result<serde_json::Value, tower_lsp_server::jsonrpc::Error>;

    /// A client answering its `kakehashi` section with `answer`.
    fn section(answer: serde_json::Value) -> PullResponse {
        Ok(serde_json::json!([answer]))
    }

    /// A client that fails to read its configuration.
    fn failure() -> PullResponse {
        Err(tower_lsp_server::jsonrpc::Error::internal_error())
    }

    /// [`initialized_server_answering`], with the `initializationOptions` and
    /// each whole response spelled out, and the first pull answered only once
    /// `release_first` is notified — so a test can move the session while
    /// that answer is in flight.
    async fn initialized_server_holding_answers(
        workspace_folders: serde_json::Value,
        initialization_options: Option<serde_json::Value>,
        answers: Vec<PullResponse>,
        release_first: Option<Arc<tokio::sync::Notify>>,
    ) -> (
        LspService<Kakehashi>,
        Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use futures::{SinkExt, StreamExt};
        use tower::{Service, ServiceExt};
        use tower_lsp_server::jsonrpc::{Request, Response};

        let (mut service, socket) = LspService::new(Kakehashi::new);
        let pulls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&pulls);
        let (mut requests, mut responses) = socket.split();
        tokio::spawn(async move {
            while let Some(request) = requests.next().await {
                let Some(id) = request.id().cloned() else {
                    continue;
                };
                let result = if request.method() == "workspace/configuration" {
                    let count = {
                        let mut recorded = recorded.lock().unwrap();
                        recorded.push(request.params().cloned().unwrap_or_default());
                        recorded.len()
                    };
                    if count == 1
                        && let Some(release) = release_first.as_ref()
                    {
                        release.notified().await;
                    }
                    answers
                        .get(count - 1)
                        .or(answers.last())
                        .cloned()
                        .expect("a pull needs an answer")
                } else {
                    Ok(serde_json::Value::Null)
                };
                let response = Response::from_parts(id, result);
                if responses.send(response).await.is_err() {
                    return;
                }
            }
        });

        // After the responder is running: `initialize` logs to the client,
        // and nothing would drain those messages otherwise.
        let initialize = Request::build("initialize")
            .params(serde_json::json!({
                "capabilities": { "workspace": {
                    "configuration": true,
                    "workspaceFolders": true,
                } },
                "workspaceFolders": workspace_folders,
                "initializationOptions": initialization_options,
            }))
            .id(1)
            .finish();
        let initialized = service
            .ready()
            .await
            .unwrap()
            .call(initialize)
            .await
            .expect("initialize must be handled");
        assert!(initialized.is_some_and(|response| response.is_ok()));
        (service, pulls)
    }

    /// A pull-capable client is asked again once the selected configuration
    /// root moves: the settings in effect were read for the old workspace. Each
    /// pull names the root selected when it was asked, and the answer is
    /// anchored to that root and lands above that project's own file.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn a_root_change_pulls_the_client_configuration_again() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let first = tempfile::tempdir().expect("failed to create first workspace dir");
        let second = tempfile::tempdir().expect("failed to create second workspace dir");
        let (first_folder, second_folder) = (
            folder(first.path(), "first"),
            folder(second.path(), "second"),
        );

        for (dir, server) in [(&first, "from-first"), (&second, "from-second")] {
            let config =
                format!("[languageServers.{server}]\ncmd = [\"x\"]\nlanguages = [\"zz\"]\n");
            std::fs::write(dir.path().join("kakehashi.toml"), config)
                .expect("failed to write a project config");
        }

        let (service, pulls) = initialized_server_answering(
            serde_json::json!([first_folder]),
            vec![serde_json::json!({ "searchPaths": ["./pulled"] })],
        )
        .await;
        let server = service.inner();

        pull_now(server).await;
        change_folders(
            server,
            vec![second_folder.clone()],
            vec![first_folder.clone()],
        )
        .await;

        let request = |folder: &WorkspaceFolder| {
            serde_json::json!({
                "items": [{ "scopeUri": folder.uri, "section": "kakehashi" }]
            })
        };
        assert_eq!(
            *pulls.lock().unwrap(),
            [request(&first_folder), request(&second_folder)],
        );
        let pulled = second.path().join("pulled");
        assert!(
            server
                .settings_manager
                .load_settings()
                .search_paths
                .iter()
                .any(|path| std::path::Path::new(path) == pulled),
            "the answer must be applied, anchored to the new root"
        );
        assert!(
            has_language_server(server, "from-second")
                && !has_language_server(server, "from-first"),
            "the answer must be applied over the new project's file"
        );
    }

    /// The scope names the root as a directory: its path ends in a slash, also
    /// when the client sent the folder without one. The rest stays as the
    /// client spelled it.
    #[rstest::rstest]
    #[case::no_slash("", "/")]
    #[case::slash("/", "/")]
    #[case::percent_encoded("/a%20b%3Fc", "/a%20b%3Fc/")]
    #[case::query_and_fragment("?q=x/#f/", "/?q=x/#f/")]
    #[tokio::test]
    #[serial(xdg_env)]
    async fn a_pull_names_the_root_as_a_directory(#[case] sent: &str, #[case] asked: &str) {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let uri = |dir: &tempfile::TempDir, rest: &str| {
            let root = url::Url::from_file_path(dir.path()).unwrap();
            format!("{root}{rest}")
        };
        let spelled = |dir: &tempfile::TempDir| WorkspaceFolder {
            uri: uri(dir, sent).parse().unwrap(),
            name: "project".to_string(),
        };

        let (service, pulls) = initialized_server_answering(
            serde_json::json!([spelled(&first)]),
            vec![serde_json::Value::Null],
        )
        .await;
        pull_now(service.inner()).await;
        change_folders(
            service.inner(),
            vec![spelled(&second)],
            vec![spelled(&first)],
        )
        .await;

        assert_eq!(
            pulls
                .lock()
                .unwrap()
                .iter()
                .map(scope_of)
                .collect::<Vec<_>>(),
            [
                Some(uri(&first, asked).as_str()),
                Some(uri(&second, asked).as_str())
            ],
        );
    }

    /// Settings holding nothing are a trigger, also when they are the empty
    /// Lua table that Neovim writes as `[]`.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn an_empty_lua_table_pushed_as_settings_pulls() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let (service, pulls) =
            initialized_server_answering(serde_json::Value::Null, vec![serde_json::json!({})])
                .await;

        service
            .inner()
            .did_change_configuration_impl(
                tower_lsp_server::ls_types::DidChangeConfigurationParams {
                    settings: serde_json::json!([]),
                },
            )
            .await;

        assert_eq!(pulls.lock().unwrap().len(), 1);
    }

    /// Adding a folder behind the first one leaves the selected root where it
    /// was, so the configuration already read still describes it.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn a_folder_change_that_keeps_the_root_does_not_pull() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let first = tempfile::tempdir().expect("failed to create first workspace dir");
        let second = tempfile::tempdir().expect("failed to create second workspace dir");

        let (service, pulls) = initialized_server_answering(
            serde_json::json!([folder(first.path(), "first")]),
            vec![serde_json::Value::Null],
        )
        .await;
        let server = service.inner();

        change_folders(server, vec![folder(second.path(), "second")], Vec::new()).await;

        assert!(
            pulls.lock().unwrap().is_empty(),
            "a folder change that keeps the selected root must not pull"
        );
    }

    async fn change_folders(
        server: &Kakehashi,
        added: Vec<WorkspaceFolder>,
        removed: Vec<WorkspaceFolder>,
    ) {
        tokio::time::timeout(
            Duration::from_secs(5),
            server.did_change_workspace_folders_impl(DidChangeWorkspaceFoldersParams {
                event: WorkspaceFoldersChangeEvent { added, removed },
            }),
        )
        .await
        .expect("a folder change must not hang");
    }

    /// Trigger a pull the way a pull-model editor does: a
    /// `didChangeConfiguration` carrying no payload.
    async fn pull_now(server: &Kakehashi) {
        tokio::time::timeout(
            Duration::from_secs(5),
            server.did_change_configuration_impl(
                tower_lsp_server::ls_types::DidChangeConfigurationParams {
                    settings: serde_json::Value::Null,
                },
            ),
        )
        .await
        .expect("a pull must not hang");
    }

    fn scope_of(pull: &serde_json::Value) -> Option<&str> {
        pull["items"][0]["scopeUri"].as_str()
    }

    fn language_server(name: &str) -> serde_json::Value {
        serde_json::json!({ "languageServers": { name: { "cmd": [name], "languages": ["zz"] } } })
    }

    fn has_language_server(server: &Kakehashi, name: &str) -> bool {
        server
            .settings_manager
            .load_settings()
            .language_servers
            .contains_key(name)
    }

    /// An answer that holds nothing for kakehashi — only keys the editor keeps
    /// in the same section, or the empty Lua table that Neovim writes as `[]` —
    /// says the client configures nothing here now, so it withdraws what the
    /// previous answer configured.
    #[rstest::rstest]
    #[case::editor_keys_only(serde_json::json!({ "trace": { "server": "off" } }))]
    #[case::empty_lua_table(serde_json::json!([]))]
    #[tokio::test]
    #[serial(xdg_env)]
    async fn an_answer_with_nothing_for_kakehashi_withdraws_the_previous_one(
        #[case] nothing: serde_json::Value,
    ) {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let first = tempfile::tempdir().expect("failed to create workspace dir");

        let (service, _pulls) = initialized_server_answering(
            serde_json::json!([folder(first.path(), "first")]),
            vec![language_server("old-server"), nothing],
        )
        .await;
        let server = service.inner();

        pull_now(server).await;
        assert!(has_language_server(server, "old-server"), "precondition");
        pull_now(server).await;

        assert!(!has_language_server(server, "old-server"));
    }

    /// Editors answer `null` for a section that is not set, so it withdraws
    /// the previous answer as an empty section does, and so does an answer
    /// that leaves the section out.
    #[rstest::rstest]
    #[case::null(serde_json::json!([null]))]
    #[case::missing(serde_json::json!([]))]
    #[tokio::test]
    #[serial(xdg_env)]
    async fn an_answer_without_a_section_withdraws_the_previous_one(
        #[case] response: serde_json::Value,
    ) {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let first = tempfile::tempdir().expect("failed to create workspace dir");

        let (service, _pulls) = initialized_server_holding_answers(
            serde_json::json!([folder(first.path(), "first")]),
            None,
            vec![section(language_server("old-server")), Ok(response)],
            None,
        )
        .await;
        let server = service.inner();

        pull_now(server).await;
        assert!(has_language_server(server, "old-server"), "precondition");
        pull_now(server).await;

        assert!(!has_language_server(server, "old-server"));
    }

    /// `null` withdraws only what an earlier answer configured. A client that
    /// configures kakehashi through `initializationOptions` or pushes, and
    /// answers `null` from the start-up pull on, keeps all of it.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn a_null_answer_keeps_initialization_options_and_pushes() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let first = tempfile::tempdir().expect("failed to create workspace dir");

        let null = || section(serde_json::Value::Null);
        let (service, _pulls) = initialized_server_holding_answers(
            serde_json::json!([folder(first.path(), "first")]),
            Some(language_server("from-options")),
            vec![null(), null(), section(language_server("pulled")), null()],
            None,
        )
        .await;
        let server = service.inner();
        let configured = |server: &Kakehashi| {
            ["from-options", "pushed", "pulled"].map(|name| has_language_server(server, name))
        };

        // The first pull stands in for the one `initialized` makes.
        pull_now(server).await;
        assert_eq!(configured(server), [true, false, false], "at start-up");
        server
            .did_change_configuration_impl(
                tower_lsp_server::ls_types::DidChangeConfigurationParams {
                    settings: serde_json::json!({ "kakehashi": language_server("pushed") }),
                },
            )
            .await;
        pull_now(server).await;
        assert_eq!(configured(server), [true, true, false], "after a push");
        pull_now(server).await;
        assert_eq!(configured(server), [true, true, true], "after an answer");
        pull_now(server).await;
        assert_eq!(configured(server), [true, true, false], "after withdrawing");
    }

    /// An error response says nothing about the client's configuration, so
    /// the last known answer stays in effect.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn a_failed_pull_keeps_the_previous_answer() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let first = tempfile::tempdir().expect("failed to create workspace dir");

        let (service, pulls) = initialized_server_holding_answers(
            serde_json::json!([folder(first.path(), "first")]),
            None,
            vec![section(language_server("old-server")), failure()],
            None,
        )
        .await;
        let server = service.inner();

        pull_now(server).await;
        pull_now(server).await;

        assert_eq!(pulls.lock().unwrap().len(), 2, "precondition: asked twice");
        assert!(has_language_server(server, "old-server"));

        // Nor does moving to another project take it out: that would restart
        // every server the editor configures on each switch.
        let second = tempfile::tempdir().expect("failed to create second workspace dir");
        change_folders(
            server,
            vec![folder(second.path(), "second")],
            vec![folder(first.path(), "first")],
        )
        .await;
        assert_eq!(pulls.lock().unwrap().len(), 3, "precondition: asked again");
        assert!(has_language_server(server, "old-server"));
    }

    /// Settings no answer, project file or push may put in effect.
    fn invalid_settings() -> serde_json::Value {
        serde_json::json!({ "features": { "textDocument/publishDiagnostics": { "maxWaitMs": 0 } } })
    }

    /// An answer that is not valid leaves the previous one in effect, and is
    /// not kept to spoil whatever is rebuilt later.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn an_invalid_answer_leaves_no_trace() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let first = tempfile::tempdir().expect("failed to create workspace dir");
        let second = tempfile::tempdir().expect("failed to create second workspace dir");

        let (service, _pulls) = initialized_server_answering(
            serde_json::json!([folder(first.path(), "first")]),
            vec![language_server("old-server"), invalid_settings()],
        )
        .await;
        let server = service.inner();

        pull_now(server).await;
        let before = generations(server);
        pull_now(server).await;
        assert_eq!(generations(server), before);

        change_folders(server, vec![folder(second.path(), "second")], Vec::new()).await;
        assert_ne!(generations(server), before, "the rebuild must be valid");
        assert!(has_language_server(server, "old-server"));
    }

    /// A project whose file is not valid cannot be switched to, so the session
    /// stays where it was: asking for the project it did not enter would
    /// anchor the answer to a root the settings know nothing about.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn a_rejected_root_change_does_not_pull() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let first = tempfile::tempdir().expect("failed to create workspace dir");
        let broken = tempfile::tempdir().expect("failed to create second workspace dir");
        let config = toml::to_string(&invalid_settings()).expect("settings serialize to TOML");
        std::fs::write(broken.path().join("kakehashi.toml"), config)
            .expect("failed to write the project config");

        let (service, pulls) = initialized_server_answering(
            serde_json::json!([folder(first.path(), "first")]),
            vec![language_server("old-server")],
        )
        .await;
        let server = service.inner();

        pull_now(server).await;
        let before = generations(server);
        change_folders(
            server,
            vec![folder(broken.path(), "broken")],
            vec![folder(first.path(), "first")],
        )
        .await;

        assert_eq!(generations(server), before);
        assert_eq!(
            server.settings_manager.config_root().path.as_deref(),
            Some(first.path())
        );
        assert_eq!(pulls.lock().unwrap().len(), 1);
    }

    /// A pull rebuilds the settings to take the previous answer out, but the
    /// configuration files are not read again for it: a project file saved
    /// half-edited since the last load must not silently drop out of effect
    /// because the editor's settings changed.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn a_pull_does_not_reread_the_configuration_files() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let workspace = tempfile::tempdir().expect("failed to create workspace dir");
        let project_file = workspace.path().join("kakehashi.toml");
        std::fs::write(&project_file, "searchPaths = [\"/from-project\"]\n")
            .expect("failed to write the project config");

        let (service, _pulls) = initialized_server_answering(
            serde_json::json!([folder(workspace.path(), "workspace")]),
            vec![language_server("old-server"), language_server("new-server")],
        )
        .await;
        let server = service.inner();
        let from_project = |server: &Kakehashi| {
            server
                .settings_manager
                .load_settings()
                .search_paths
                .iter()
                .any(|path| path == "/from-project")
        };

        pull_now(server).await;
        assert!(has_language_server(server, "old-server"), "precondition");
        assert!(
            from_project(server),
            "precondition: the project file applies"
        );

        std::fs::write(&project_file, "searchPaths = [\n").expect("failed to break the config");
        pull_now(server).await;

        assert!(
            has_language_server(server, "new-server"),
            "the answer applies"
        );
        assert!(
            !has_language_server(server, "old-server"),
            "it replaces the previous answer rather than accumulating over it"
        );
        assert!(
            from_project(server),
            "the project file as read at initialize must stay in effect"
        );
    }

    /// An empty answer with no earlier one to withdraw changes nothing, so
    /// nothing is rebuilt or republished.
    #[rstest::rstest]
    #[case::null(serde_json::Value::Null)]
    #[case::empty_section(serde_json::json!({}))]
    #[tokio::test]
    #[serial(xdg_env)]
    async fn an_answer_with_nothing_to_withdraw_changes_nothing(#[case] answer: serde_json::Value) {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let first = tempfile::tempdir().expect("failed to create workspace dir");

        let (service, _pulls) = initialized_server_answering(
            serde_json::json!([folder(first.path(), "first")]),
            vec![answer],
        )
        .await;
        let server = service.inner();
        let before = server.settings_manager.load_settings_pair();

        pull_now(server).await;

        assert!(Arc::ptr_eq(
            &before,
            &server.settings_manager.load_settings_pair()
        ));
    }

    /// An answer asked for one root and arriving after the session moved to
    /// another describes a workspace no longer selected: it is dropped, and
    /// the root change's own pull asks for the new one.
    ///
    /// The two roots here share a path, the launch directory: first as
    /// kakehashi's own fallback, which is not the client's to scope by and is
    /// asked for unscoped, then as a folder the client named. Only the scope
    /// tells them apart.
    #[tokio::test]
    #[serial(xdg_env)]
    async fn an_answer_for_a_scope_the_session_left_is_discarded() {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let release_first = Arc::new(tokio::sync::Notify::new());

        let (service, pulls) = initialized_server_holding_answers(
            serde_json::Value::Null,
            None,
            vec![
                section(serde_json::json!({ "searchPaths": ["/stale"] })),
                failure(),
            ],
            Some(Arc::clone(&release_first)),
        )
        .await;
        let server = service.inner();
        let launch_directory = server
            .settings_manager
            .config_root()
            .path
            .clone()
            .expect("precondition: the launch directory stands in as the root");
        let launch_folder = folder(&launch_directory, "launch");

        let add_the_same_path_while_answering = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while pulls.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the first pull must be asked");
            change_folders(server, vec![launch_folder.clone()], Vec::new()).await;
            release_first.notify_one();
        };
        tokio::join!(pull_now(server), add_the_same_path_while_answering);

        assert_eq!(
            pulls
                .lock()
                .unwrap()
                .iter()
                .map(scope_of)
                .collect::<Vec<_>>(),
            [None, Some(launch_folder.uri.as_str())],
        );
        assert!(
            !server
                .settings_manager
                .load_settings()
                .search_paths
                .iter()
                .any(|path| path == "/stale"),
            "an unscoped answer must not stand in for the folder's"
        );
    }

    /// The generations a settings reload advances: what was computed under an
    /// earlier one is computed again.
    fn generations(server: &Kakehashi) -> (u64, u64) {
        (
            server.settings_manager.settings_generation(),
            server.cache.semantic_token_generation(),
        )
    }

    /// Pull-model editors notify on every settings change, most of which are
    /// not kakehashi's: an answer identical to the previous one must not reload
    /// anything, which would reparse every open document. It is still the
    /// moment kakehashi looks at its parser and query files again, as an
    /// identical push is: a parser that appeared since is loaded, or its
    /// problem reported. So is an answer of editor keys only, which is what an
    /// editor repeats for a user who configures kakehashi elsewhere.
    #[rstest::rstest]
    #[case::same_settings(language_server("same-server"))]
    #[case::editor_keys_only(serde_json::json!({ "trace": { "server": "off" } }))]
    #[tokio::test]
    #[serial(xdg_env)]
    async fn an_unchanged_answer_reloads_only_once_a_parser_file_changed(
        #[case] answer: serde_json::Value,
    ) {
        let xdg_scratch = tempfile::tempdir().expect("failed to create scratch XDG_CONFIG_HOME");
        let _xdg_guard = XdgConfigHomeGuard::set(xdg_scratch.path());
        let first = tempfile::tempdir().expect("failed to create workspace dir");
        let parser = first.path().join("zz.so");

        let (service, _pulls) = initialized_server_holding_answers(
            serde_json::json!([folder(first.path(), "first")]),
            Some(serde_json::json!({ "languages": { "zz": { "parser": parser } } })),
            vec![section(answer)],
            None,
        )
        .await;
        let server = service.inner();

        pull_now(server).await;
        let before = generations(server);
        pull_now(server).await;
        assert_eq!(generations(server), before, "nothing changed");
        std::fs::write(&parser, b"not a library").expect("failed to write the parser");
        pull_now(server).await;

        assert_ne!(generations(server), before);
    }
}
