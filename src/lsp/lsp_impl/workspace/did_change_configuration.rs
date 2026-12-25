//! didChangeConfiguration notification handler for Kakehashi.

use crate::config::unknown_keys::{
    is_feature_setting_key_or_typo, is_workspace_setting_key_or_typo, sort_and_dedup_unknown_keys,
    unknown_workspace_setting_keys,
};
use serde_json::Value;
use tower_lsp_server::ls_types::{ConfigurationItem, DidChangeConfigurationParams, Uri};

use crate::config::{RawWorkspaceSettings, WorkspaceSettings, merge_workspace_settings};
use crate::error::LockResultExt;
use crate::lsp::settings::SettingsLoadOutcome;
use crate::lsp::settings_manager::ConfigRoot;

use super::super::client_layers::ClientLayers;
use super::super::{Kakehashi, ReloadTrigger, lock_settings_reload};

fn settings_payload(settings: Value) -> (Value, Vec<String>) {
    let Value::Object(mut object) = settings else {
        return (settings, Vec::new());
    };

    if object.contains_key("kakehashi") {
        let kakehashi = object
            .remove("kakehashi")
            .expect("kakehashi key should exist after object lookup");
        if !kakehashi.is_object() && !carries_no_payload(&kakehashi) {
            return (kakehashi, Vec::new());
        }

        let mut unknown_keys = object
            .into_iter()
            .filter_map(|(key, value)| is_kakehashi_workspace_entry(&key, &value).then_some(key))
            .collect::<Vec<_>>();
        unknown_keys.extend(unknown_workspace_setting_keys(&kakehashi));
        sort_and_dedup_unknown_keys(&mut unknown_keys);
        return (kakehashi, unknown_keys);
    }

    let settings = kakehashi_targeted_payload(object);
    let mut unknown_keys = unknown_workspace_setting_keys(&settings);
    sort_and_dedup_unknown_keys(&mut unknown_keys);
    (settings, unknown_keys)
}

fn uses_deprecated_unwrapped_didchange_shape(settings: &Value) -> bool {
    let Some(object) = settings.as_object() else {
        return false;
    };
    if object.contains_key("kakehashi") {
        return false;
    }

    kakehashi_targeted_payload(object.clone())
        .as_object()
        .is_some_and(|object| !object.is_empty())
}

fn kakehashi_targeted_payload(object: serde_json::Map<String, Value>) -> serde_json::Value {
    let object = object
        .into_iter()
        .filter_map(|(key, mut value)| {
            if !is_kakehashi_workspace_entry(&key, &value) {
                return None;
            }
            if key == "features"
                && let Some(features) = value.as_object_mut()
            {
                features.retain(|feature, _| is_feature_setting_key_or_typo(feature));
            }
            Some((key, value))
        })
        .collect();
    Value::Object(object)
}

/// Whether client settings say nothing at all — `null`, or an object with no
/// keys, which Neovim writes as `[]` when it comes from an empty Lua table.
/// Distinct from a payload that mentions only settings kakehashi does
/// not own, which is a statement about other servers and still says nothing
/// about this one, but which the unknown-key path reports on.
fn carries_no_payload(settings: &Value) -> bool {
    match settings {
        Value::Null => true,
        Value::Object(object) => object.is_empty(),
        Value::Array(array) => array.is_empty(),
        _ => false,
    }
}

fn format_rejected_keys(keys: &[String]) -> String {
    keys.iter()
        .map(|key| format!("`{key}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn is_kakehashi_workspace_entry(key: &str, value: &Value) -> bool {
    if key == "features" {
        return value.as_object().is_some_and(|features| {
            features
                .keys()
                .any(|feature| is_feature_setting_key_or_typo(feature))
        });
    }
    is_workspace_setting_key_or_typo(key)
}

/// Holds the single-flight claim for the duration of one pull, releasing it on
/// every exit path including the timeout and shutdown arms.
struct SingleFlightPull<'a>(&'a std::sync::atomic::AtomicBool);

impl<'a> SingleFlightPull<'a> {
    fn claim(flag: &'a std::sync::atomic::AtomicBool) -> Option<Self> {
        // `then`, not `then_some`: the latter builds its argument eagerly, so a
        // failed claim would construct a guard, drop it, and release the flag
        // it never held — leaving no single-flight at all.
        (!flag.swap(true, std::sync::atomic::Ordering::AcqRel)).then(|| Self(flag))
    }
}

impl Drop for SingleFlightPull<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// `uri` with a slash at the end of its path, otherwise as it is spelled.
///
/// A root's URI often comes without one, and does not say then that it is a
/// directory. A client may take such a scope for a file and answer for the
/// directory around it: eglot 1.12 (Emacs 29) reads the parent's settings.
fn as_directory(uri: &Uri) -> Uri {
    if uri.path().as_str().ends_with('/') {
        return uri.clone();
    }
    let text = uri.as_str();
    let (path, rest) = text.split_at(text.find(['?', '#']).unwrap_or(text.len()));
    format!("{path}/{rest}")
        .parse()
        .unwrap_or_else(|_| uri.clone())
}

/// How long to wait for the client to answer `workspace/configuration`.
///
/// The await lives in a service future the server joins on, so an answer that
/// never comes must not be waited for indefinitely. Generous, because the cost
/// of giving up early is a session running on outdated settings.
const CONFIGURATION_PULL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How a client-supplied configuration reached kakehashi.
///
/// The two arrive by different routes, and a message naming the wrong one
/// sends people looking for a notification they never sent. They also retain
/// differently: a push accumulates, while a pull answer replaces the previous
/// answer. And a pull remembers the root it was asked at, since its answer
/// describes that workspace.
pub(crate) enum ConfigurationIngress {
    /// The client pushed `workspace/didChangeConfiguration`.
    Push,
    /// kakehashi asked, via `workspace/configuration`, while `asked_at` was
    /// the selected configuration root.
    Pull {
        asked_at: std::sync::Arc<ConfigRoot>,
    },
}

impl Kakehashi {
    /// Ask the client for its `kakehashi` section and apply what comes back.
    ///
    /// Editors that send `didChangeConfiguration` with no usable `settings`
    /// (VS Code most prominently) expect the server to pull instead. The
    /// answer is not a delta and not a snapshot of kakehashi's own state — it
    /// is the client's whole configuration for the scope asked. So it replaces
    /// the previous answer, where a push accumulates (#734), and lands at its
    /// own arrival.
    ///
    /// The scope is the root the one settings snapshot is resolved for, and
    /// none when that root is not the client's to answer for (see
    /// downstream-settings-propagation).
    ///
    /// The answer is trusted as authored: a field written as an empty container
    /// clears the layer below, exactly as the same spelling would in a config
    /// file. An editor that materializes `{}` as the default for a setting it
    /// registers would therefore clear it for a user who configured nothing —
    /// worth knowing before registering such a default, and the reason a pull
    /// answer is not merged more leniently than a push.
    ///
    /// The answer is anchored against the root it was asked for, as a push is
    /// against the root in effect. For an unscoped answer that is the launch
    /// directory, or nothing when there is no root, in which case its relative
    /// paths stay as written.
    pub(crate) async fn pull_client_configuration(&self) {
        if !self.settings_manager.supports_configuration_pull() {
            return;
        }

        // One pull at a time, with a burst collapsed into at most one trailing
        // pull. Startup pulls, and so do every no-payload notification and
        // every folder change that moves the root, so two can be in flight at
        // once — and since the reload lock is only
        // taken once an answer arrives, the older answer could apply last and
        // merge its snapshot over the newer one.
        //
        // Standing down is not enough on its own: the running pull may already
        // have its answer when the user changes something, and dropping that
        // trigger would lose the change until the next one. A rejected trigger
        // is recorded instead, and whoever holds the claim runs one more pull
        // before letting go.
        //
        // The handoff is two separate atomics, not one compare-and-swap, and
        // that is sound only because neither side awaits in its window: a
        // failed claim marks `pending` before yielding, and the owner releases
        // the claim and reads `pending` before yielding. Every caller runs
        // inside a service future (`initialized`, `didChangeConfiguration`,
        // `didChangeWorkspaceFolders`), and tower-lsp polls all of those from
        // one task, so the two windows cannot interleave. Calling this from a
        // spawned task would break that, and needs a real handoff first.
        loop {
            {
                let Some(_in_flight) = SingleFlightPull::claim(&self.configuration_pull_in_flight)
                else {
                    self.configuration_pull_pending
                        .store(true, std::sync::atomic::Ordering::Release);
                    return;
                };
                // Cleared inside the claim, so a trigger arriving during the
                // request below is still seen by the trailing check.
                self.configuration_pull_pending
                    .store(false, std::sync::atomic::Ordering::Release);
                self.pull_client_configuration_once().await;
            }
            if !self
                .configuration_pull_pending
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                return;
            }
        }
    }

    /// One round trip: ask, and apply whatever comes back.
    async fn pull_client_configuration_once(&self) {
        let asked_at = self.settings_manager.config_root();
        let items = vec![ConfigurationItem {
            scope_uri: asked_at.scope.as_ref().map(as_directory),
            section: Some("kakehashi".to_string()),
        }];
        // Bounded by shutdown: this await lives in a service future —
        // `initialized`, or the notification that triggered the pull — which
        // the server joins on, so a client that never answers
        // would keep `serve` from returning after `exit`. The SIGTERM handler
        // rescues that on Unix and nothing does on Windows.
        let answered = match tokio::select! {
            // Biased, response first: `select!` is unbiased by default, so an
            // answer that arrives in the same poll as the deadline could be
            // thrown away. An answer that came is an answer.
            biased;
            result = self.client.configuration(items) => result,
            () = self.shutdown_token.cancelled() => return,
            () = tokio::time::sleep(CONFIGURATION_PULL_TIMEOUT) => {
                self.notifier()
                    .log_warning(
                        "The client did not answer workspace/configuration in time; \
                         keeping the settings already in effect"
                            .to_string(),
                    )
                    .await;
                return;
            }
        } {
            Ok(values) => values,
            Err(error) => {
                // Leave the settings in effect alone: a failed pull is no
                // answer, not an empty one.
                self.notifier()
                    .log_warning(format!(
                        "Could not read configuration from the client: {error}"
                    ))
                    .await;
                return;
            }
        };

        // `null` or a missing element holds nothing for kakehashi. LSP words
        // `null` as "can't provide", but Neovim and vscode-languageclient send
        // it whenever the section is not set, so it is what removing the last
        // setting looks like. Anything else is a section, including a
        // malformed one: routing it through says so, where swallowing it would
        // leave the user with a client that is answering wrongly and a server
        // that looks like it never asked.
        let section = match answered.into_iter().next() {
            None | Some(Value::Null) => {
                self.apply_pulled_layer(None, asked_at).await;
                return;
            }
            Some(section) => section,
        };

        self.apply_client_configuration(
            serde_json::json!({ "kakehashi": section }),
            ConfigurationIngress::Pull { asked_at },
        )
        .await;
    }

    /// Handle workspace/didChangeConfiguration notification.
    ///
    /// A client that carries no usable payload is telling kakehashi that
    /// something changed, not what — vscode-languageclient's canonical push is
    /// `{"settings": null}`. When it can answer a pull, the notification is a
    /// trigger and the answer is the content; when it cannot, there is nothing
    /// to apply and nothing worth warning about.
    ///
    /// The trigger lives here rather than in `apply_client_configuration`, so
    /// that applying a pulled answer cannot pull again.
    pub(crate) async fn did_change_configuration_impl(&self, params: DidChangeConfigurationParams) {
        if carries_no_payload(&params.settings) {
            if self.settings_manager.supports_configuration_pull() {
                self.pull_client_configuration().await;
            }
            return;
        }
        self.apply_client_configuration(params.settings, ConfigurationIngress::Push)
            .await;
    }

    /// Apply a client-supplied configuration layer, however it arrived.
    async fn apply_client_configuration(&self, settings: Value, ingress: ConfigurationIngress) {
        let params = DidChangeConfigurationParams { settings };
        let uses_deprecated_unwrapped_shape =
            uses_deprecated_unwrapped_didchange_shape(&params.settings);
        let (settings_value, unknown_keys) = settings_payload(params.settings);

        // Nudge users off any deprecated key this push carries. Detected from
        // the raw value before parsing collapses the deprecated and canonical
        // spellings; each claim guard shares its once-per-session slot with the
        // initialize path. Not held back for an answer that turns out to be for
        // a root the session has left: the editor's settings do hold the key.
        let pushed_deprecated_keys =
            crate::config::deprecation::json_deprecated_keys(&settings_value);
        if pushed_deprecated_keys.root_markers
            && self
                .settings_manager
                .claim_root_markers_deprecation_warning()
        {
            self.notifier()
                .show_warning(crate::config::deprecation::ROOT_MARKERS_DEPRECATION_NOTICE)
                .await;
        }
        if pushed_deprecated_keys.auto_install
            && self
                .settings_manager
                .claim_auto_install_deprecation_warning()
        {
            self.notifier()
                .show_warning(crate::config::deprecation::AUTO_INSTALL_DEPRECATION_NOTICE)
                .await;
        }
        if pushed_deprecated_keys.capture_mappings
            && self
                .settings_manager
                .claim_capture_mappings_deprecation_warning()
        {
            self.notifier()
                .show_warning(crate::config::deprecation::CAPTURE_MAPPINGS_DEPRECATION_NOTICE)
                .await;
        }

        if uses_deprecated_unwrapped_shape
            && self
                .settings_manager
                .claim_unwrapped_didchange_deprecation_warning()
        {
            self.notifier()
                .show_warning(crate::config::deprecation::UNWRAPPED_DIDCHANGE_CONFIGURATION_NOTICE)
                .await;
        }

        if !unknown_keys.is_empty() {
            match ingress {
                ConfigurationIngress::Push => {
                    self.notifier()
                        .log_warning(format!(
                            "workspace/didChangeConfiguration rejected configuration update \
                             containing unknown or mixed-format key(s): {}",
                            format_rejected_keys(&unknown_keys)
                        ))
                        .await;
                    return;
                }
                // kakehashi asked for the whole section, so it also gets the
                // keys the editor keeps there — `trace.server` is
                // vscode-languageclient's near-universal convention, inside
                // the very section being pulled. Rejecting the layer over one
                // of those would make the pull useless for the editors it
                // exists for; parsing skips the keys instead.
                ConfigurationIngress::Pull { .. } => {
                    self.notifier()
                        .log_info(format!(
                            "Ignoring {} in the configuration read from the client",
                            format_rejected_keys(&unknown_keys)
                        ))
                        .await;
                }
            }
        }

        // Nothing for kakehashi: a push that says nothing changes nothing, but
        // an answer that says nothing withdraws the previous answer.
        let parsed = if carries_no_payload(&settings_value) {
            None
        } else {
            // Parsing skips the keys just reported as ignored. An answer
            // holding only those is an empty layer, not nothing: it replaces
            // the previous answer all the same, and it is what an editor keeps
            // repeating, so it is when changed parser and query files are
            // looked for.
            match serde_json::from_value::<RawWorkspaceSettings>(settings_value) {
                Ok(settings) => Some(settings),
                Err(err) => {
                    self.notifier()
                        .log_warning(format!("Failed to parse client configuration: {}", err))
                        .await;
                    return;
                }
            }
        };
        match ingress {
            ConfigurationIngress::Push => {
                if let Some(parsed) = parsed {
                    self.apply_pushed_layer(parsed).await;
                }
            }
            ConfigurationIngress::Pull { asked_at } => {
                self.apply_pulled_layer(parsed, asked_at).await;
            }
        }
    }

    /// Accumulate a pushed layer over the settings in effect.
    async fn apply_pushed_layer(&self, mut parsed: RawWorkspaceSettings) {
        // Retain the authored relative paths for a future workspace-root
        // reload; the copy applied below is anchored to the root current now.
        let replay_layer = parsed.clone();

        // Snapshot read, derivation, and publication must share the same reload
        // transaction as the search-path update of an install, or either path can
        // overwrite a concurrent update derived from a stale snapshot. The root
        // read below is part of that: `didChangeWorkspaceFolders` stores a new
        // root inside this same transaction, and anchoring against a root read
        // outside it pins this push to a workspace the session may already have
        // left, until something rebuilds the settings from the layers.
        let reload = lock_settings_reload().await;

        // A pushed path is workspace-local, matching `initializationOptions`:
        // the client knows the workspace it opened, not the directory the server
        // was launched from. Anchored here, while this push is still a layer of
        // its own — after the merge below it is indistinguishable from a value
        // that arrived from a config file and was already anchored to that
        // file's directory.
        let config_root = self.settings_manager.config_root();
        // A base that cannot be represented leaves the pushed values as written,
        // which is the pre-#732 meaning; `anchor_settings_paths` warns about it.
        // Not fatal, matching this handler's existing posture of keeping the
        // previous settings in effect rather than taking the session down.
        let _ =
            crate::config::paths::anchor_settings_paths(&mut parsed, config_root.path.as_deref());

        // Checked on the pushed layer, not the merge below: an empty container
        // inherited from a file layer would otherwise be re-announced on every
        // push. Latched session-wide, like the deprecated-key notices.
        if let Some(notice) = crate::lsp::settings::emptied_container_notice(Some(&parsed))
            && self
                .settings_manager
                .claim_empty_container_migration_warning()
        {
            self.notifier().show_warning(notice).await;
        }

        // Merge onto current effective settings (not from scratch).
        // The current settings already reflect defaults < user < project < initializationOptions,
        // so merging preserves languages and other fields set during initialize.
        let current_ts = self.settings_manager.load_raw_settings();
        // SAFETY: merge_workspace_settings(Some, Some) always returns Some, so unwrap_or_return is
        // defensive only — the None branch is unreachable under the current implementation.
        let Some(merged_ts) =
            merge_workspace_settings(Some((*current_ts).clone()), Some(parsed.clone()))
        else {
            log::warn!(
                "merge_workspace_settings returned None despite two Some inputs; skipping configuration update"
            );
            return;
        };

        let settings = WorkspaceSettings::try_from_settings(
            &merged_ts,
            self.home_dir.as_deref(),
            crate::config::expand::with_kakehashi_defaults(|var| std::env::var(var).ok()),
        )
        .map_err(|errs| errs.to_string());
        self.commit_client_layers(
            reload,
            |layers| layers.append_pushed(replay_layer),
            merged_ts,
            settings,
            ConfigurationIngress::Push,
        )
        .await;
    }

    /// Put a pull answer in place of the previous one and rebuild the
    /// settings: `parsed` is the client's configuration for the root
    /// `asked_at`, or `None` for an empty answer.
    ///
    /// Rebuilt from the retained layers rather than merged onto the snapshot
    /// in effect, because the snapshot still holds the previous answer and the
    /// fold is not associative — no later layer can take its values, or its
    /// clears, back out.
    async fn apply_pulled_layer(
        &self,
        parsed: Option<RawWorkspaceSettings>,
        asked_at: std::sync::Arc<ConfigRoot>,
    ) {
        // Anchoring, the root it reads, and publication share the reload
        // transaction, as for a push.
        let reload = lock_settings_reload().await;

        // Asked for one root and answered after the session moved to another:
        // the answer describes a workspace no longer selected. The root change
        // that moved it pulls again for the new scope, so this one is dropped
        // rather than applied over settings it was never asked for. The
        // comparison covers the path as well as the scope, since an unscoped
        // session has no scope to tell its roots apart by. An answer asked for
        // before the session left this root and came back is not dropped: pulls
        // run one at a time, so it is newer than any applied for this root.
        if self.settings_manager.config_root() != asked_at {
            drop(reload);
            log::debug!(
                target: "kakehashi::config",
                "Discarding a configuration answer read at a root no longer selected: \
                 {asked_at:?}"
            );
            return;
        }

        let mut layers = self
            .client_layers
            .read()
            .recover_poison("client_layers pull")
            .clone();
        if !layers.replace_pulled(parsed) {
            return;
        }
        let base = self
            .settings_base
            .read()
            .recover_poison("settings_base pull")
            .clone();
        let SettingsLoadOutcome {
            raw_settings,
            settings,
            ..
        } = self
            .recompose_client_layers(base, asked_at.path.as_deref(), layers.to_fold_order())
            .await;
        self.commit_client_layers(
            reload,
            |current| *current = layers,
            raw_settings,
            settings,
            ConfigurationIngress::Pull { asked_at },
        )
        .await;
    }

    /// Update the retained layers with `retain` and put the settings made from
    /// them in effect, both under the one `reload` transaction, so the layers
    /// never describe a snapshot other than the one in effect. Settings that
    /// are not valid leave both as they were.
    async fn commit_client_layers(
        &self,
        reload: tokio::sync::MutexGuard<'static, ()>,
        retain: impl FnOnce(&mut ClientLayers),
        raw_settings: RawWorkspaceSettings,
        settings: Result<WorkspaceSettings, String>,
        ingress: ConfigurationIngress,
    ) {
        let settings = match settings {
            Ok(settings) => settings,
            Err(errs) => {
                drop(reload);
                let event = crate::lsp::SettingsEvent::error(format!(
                    "Invalid configuration: {errs}. \
                     This change of the client's settings has been discarded; previous settings \
                     remain in effect. Please correct the invalid settings there, or in a \
                     configuration file and restart.",
                ));
                self.notifier().log_settings_events(&[event]).await;
                return;
            }
        };
        retain(
            &mut self
                .client_layers
                .write()
                .recover_poison("client_layers commit"),
        );
        let warnings = Self::misconfigured_settings_warnings(&settings);
        let outcome = self
            .apply_raw_settings_locked(
                &reload,
                ReloadTrigger::Configuration,
                raw_settings,
                settings,
            )
            .await;
        drop(reload);
        let applied = match ingress {
            ConfigurationIngress::Push => "Configuration updated!",
            // Pull-model editors notify on every settings change, most of
            // them not kakehashi's, so most answers repeat the one in effect.
            // Whether such an answer still needs a reload was decided above,
            // where changed parser and query files count too; one that needed
            // none is not worth repeating the warnings and the message for.
            ConfigurationIngress::Pull { .. } if !outcome.languages_reloaded => return,
            // Also runs at startup for every capable client, where
            // "Configuration updated!" would describe an event the user did
            // not cause.
            ConfigurationIngress::Pull { .. } => "Applied the configuration read from the client",
        };
        self.warn_on_misconfigured_settings(&warnings).await;
        self.notifier().log_info(applied).await;
    }
}

#[cfg(test)]
mod tests {
    /// The roots of a file system already end in the slash.
    #[rstest::rstest]
    #[case("file:///", "file:///")]
    #[case::empty_path("file://", "file:///")]
    #[case::empty_path_and_query("file://?q=x/#f/", "file:///?q=x/#f/")]
    #[case("file:///c:/", "file:///c:/")]
    #[case("file:///c:", "file:///c:/")]
    #[case("file:///c%3A/p", "file:///c%3A/p/")]
    #[case("file://server/share", "file://server/share/")]
    fn a_directory_uri_ends_its_path_in_one_slash(#[case] uri: &str, #[case] directory: &str) {
        assert_eq!(as_directory(&uri.parse().unwrap()).as_str(), directory);
    }

    #[test]
    fn single_flight_pull_admits_one_claim_at_a_time() {
        use std::sync::atomic::AtomicBool;

        let in_flight = AtomicBool::new(false);
        let first = SingleFlightPull::claim(&in_flight).expect("the first pull runs");
        assert!(
            SingleFlightPull::claim(&in_flight).is_none(),
            "a second pull must stand down: the one already running reads the \
             same client state it would have asked for"
        );

        drop(first);
        assert!(
            SingleFlightPull::claim(&in_flight).is_some(),
            "the claim is released on every exit path, including the timeout \
             and shutdown arms"
        );
    }

    /// The trailing-pull handshake: a trigger rejected while a pull is running
    /// is recorded, and the running pull sees it after releasing — so a burst
    /// collapses into one follow-up rather than being dropped.
    #[test]
    fn a_rejected_trigger_survives_as_one_trailing_pull() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let in_flight = AtomicBool::new(false);
        let pending = AtomicBool::new(false);

        let claim = SingleFlightPull::claim(&in_flight).expect("the first pull runs");
        pending.store(false, Ordering::Release);

        // Two triggers arrive while it is running; both stand down, both leave
        // the same mark.
        for _ in 0..2 {
            assert!(SingleFlightPull::claim(&in_flight).is_none());
            pending.store(true, Ordering::Release);
        }

        drop(claim);
        assert!(
            pending.swap(false, Ordering::AcqRel),
            "the burst must leave exactly one follow-up behind"
        );
        assert!(
            !pending.swap(false, Ordering::AcqRel),
            "and only one — the trailing pull is not run per trigger"
        );
        assert!(SingleFlightPull::claim(&in_flight).is_some());
    }

    use super::*;

    use std::future::Future;
    use std::task::Poll;
    use tower_lsp_server::LspService;

    #[test]
    fn settings_payload_ignores_unrelated_features_section_sibling() {
        let (payload, unknown_keys) = settings_payload(serde_json::json!({
            "kakehashi": {
                "autoInstall": true
            },
            "features": {
                "someOtherClientFeature": true
            }
        }));

        assert_eq!(payload, serde_json::json!({ "autoInstall": true }));
        assert!(unknown_keys.is_empty());
    }

    #[test]
    fn settings_payload_rejects_kakehashi_features_section_sibling() {
        let (_payload, unknown_keys) = settings_payload(serde_json::json!({
            "kakehashi": {
                "autoInstall": true
            },
            "features": {
                "workspace/diagnostic/refresh": {
                    "debounceMs": 20
                }
            }
        }));

        assert_eq!(unknown_keys, ["features"]);
    }

    #[test]
    fn settings_payload_ignores_unrelated_unwrapped_features() {
        let (payload, unknown_keys) = settings_payload(serde_json::json!({
            "autoInstall": true,
            "features": {
                "someOtherClientFeature": true
            }
        }));

        assert_eq!(payload, serde_json::json!({ "autoInstall": true }));
        assert!(unknown_keys.is_empty());
    }

    #[test]
    fn settings_payload_keeps_unwrapped_publish_diagnostics_features() {
        let features = serde_json::json!({
            "textDocument/publishDiagnostics": {
                "debounceMs": 30,
                "maxWaitMs": 300
            }
        });
        let (payload, unknown_keys) = settings_payload(serde_json::json!({
            "features": features
        }));

        assert_eq!(payload, serde_json::json!({ "features": features }));
        assert!(unknown_keys.is_empty());
    }

    #[test]
    fn settings_payload_rejects_unknown_semantic_tokens_feature_key() {
        let (payload, unknown_keys) = settings_payload(serde_json::json!({
            "features": {
                "textDocument/semanticTokens": {
                    "captureMapping": {}
                }
            }
        }));

        assert_eq!(
            payload,
            serde_json::json!({
                "features": {
                    "textDocument/semanticTokens": {
                        "captureMapping": {}
                    }
                }
            })
        );
        assert_eq!(
            unknown_keys,
            ["features.textDocument/semanticTokens.captureMapping"]
        );
    }

    #[test]
    fn settings_payload_rejects_semantic_tokens_feature_method_typo() {
        let (payload, unknown_keys) = settings_payload(serde_json::json!({
            "features": {
                "textDocument/semanticToken": {
                    "captureMappings": {}
                }
            }
        }));

        assert_eq!(
            payload,
            serde_json::json!({
                "features": {
                    "textDocument/semanticToken": {
                        "captureMappings": {}
                    }
                }
            })
        );
        assert_eq!(unknown_keys, ["features.textDocument/semanticToken"]);
    }

    #[test]
    fn settings_payload_keeps_unwrapped_log_message_feature() {
        let features = serde_json::json!({
            "window/logMessage": {
                "logLevel": "off"
            }
        });
        let (payload, unknown_keys) = settings_payload(serde_json::json!({
            "features": features
        }));

        assert_eq!(payload, serde_json::json!({ "features": features }));
        assert!(unknown_keys.is_empty());
    }

    #[test]
    fn settings_payload_projects_mixed_unwrapped_features() {
        let (payload, unknown_keys) = settings_payload(serde_json::json!({
            "features": {
                "textDocument/publishDiagnostics": {
                    "debounceMs": 30,
                    "maxWaitMs": 300
                },
                "someOtherClientFeature": true
            }
        }));

        assert_eq!(
            payload,
            serde_json::json!({
                "features": {
                    "textDocument/publishDiagnostics": {
                        "debounceMs": 30,
                        "maxWaitMs": 300
                    }
                }
            })
        );
        assert!(unknown_keys.is_empty());
    }

    #[test]
    fn non_object_kakehashi_wrapper_reaches_parse_error_path() {
        let (payload, unknown_keys) = settings_payload(serde_json::json!({
            "kakehashi": "a string",
            "autoInstall": false
        }));

        assert!(unknown_keys.is_empty());
        assert!(serde_json::from_value::<RawWorkspaceSettings>(payload).is_err());
    }

    /// A wrapper that says nothing must not hide the settings beside it, which
    /// have no effect there: the user is told, as next to `{}`.
    #[rstest::rstest]
    #[case::null(Value::Null)]
    #[case::empty_lua_table(serde_json::json!([]))]
    #[case::empty_object(serde_json::json!({}))]
    fn settings_beside_an_empty_kakehashi_wrapper_are_reported(#[case] wrapper: Value) {
        let (_payload, unknown_keys) = settings_payload(serde_json::json!({
            "kakehashi": wrapper,
            "autoInstall": false
        }));

        assert_eq!(unknown_keys, ["autoInstall"]);
    }

    #[test]
    fn settings_payload_deduplicates_unknown_keys() {
        let (_payload, unknown_keys) = settings_payload(serde_json::json!({
            "kakehashi": {
                "autoInstal": true
            },
            "autoInstal": false
        }));

        assert_eq!(unknown_keys, ["autoInstal"]);
    }

    /// A path pushed by the client is workspace-local. Without anchoring it
    /// would reach the filesystem relative to the server's working directory,
    /// which for an editor-spawned server is the editor's — the same
    /// launch-directory dependence issue #732 removed from the file layers.
    ///
    /// `searchPaths` stands in for every path field: which fields are anchored
    /// is settled by `anchor_settings_paths`' own tests. Pushing a `languages`
    /// entry here would additionally register a language and reach for its
    /// parser, which is not what this test is about.
    #[tokio::test]
    async fn pushed_relative_paths_anchor_to_the_workspace_root() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server.settings_manager.set_config_root(ConfigRoot {
            path: Some(std::path::PathBuf::from("/workspace")),
            scope: None,
        });

        server
            .did_change_configuration_impl(DidChangeConfigurationParams {
                settings: serde_json::json!({
                    "kakehashi": { "searchPaths": ["./runtime"] }
                }),
            })
            .await;

        let snapshot = server.settings_manager.load_settings_pair();
        // Anchoring cleans the joined path, which uses `\` on Windows.
        let anchored = "/workspace/runtime".replace('/', std::path::MAIN_SEPARATOR_STR);
        assert_eq!(snapshot.settings.search_paths, vec![anchored.clone()]);
        assert_eq!(
            snapshot.raw_settings.search_paths,
            Some(vec![anchored]),
            "the stored raw settings carry the anchored value, so a later push \
             merging onto them does not re-base it"
        );
    }

    /// A push arriving before `initialize` stored a root has no workspace to
    /// anchor to. The value is left as written rather than guessed at, so it
    /// keeps the pre-#732 meaning instead of being anchored to a wrong base.
    #[tokio::test]
    async fn pushed_relative_paths_survive_an_unknown_workspace_root() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server
            .settings_manager
            .set_config_root(ConfigRoot::default());

        server
            .did_change_configuration_impl(DidChangeConfigurationParams {
                settings: serde_json::json!({
                    "kakehashi": { "searchPaths": ["./runtime"] }
                }),
            })
            .await;

        assert_eq!(
            server.settings_manager.load_settings().search_paths,
            vec!["./runtime".to_string()]
        );
    }

    #[tokio::test]
    async fn did_change_configuration_merges_into_settings_published_while_waiting() {
        let (service, _socket) = LspService::new(Kakehashi::new);
        let server = service.inner();
        server.settings_manager.apply_settings_with_raw(
            RawWorkspaceSettings {
                auto_install: Some(true),
                search_paths: Some(vec!["/initial".to_string()]),
                ..Default::default()
            },
            WorkspaceSettings {
                auto_install: true,
                search_paths: vec!["/initial".to_string()],
                ..Default::default()
            },
        );

        // This payload uses the deprecated top-level `autoInstall` on purpose
        // (the merge behavior under test is about that key). Consume the notice
        // slot first: the warning would otherwise `show_warning` into a socket
        // this test never drains, parking the future for a reason unrelated to
        // the settings-reload lock it is meant to park on.
        server
            .settings_manager
            .claim_auto_install_deprecation_warning();

        let reload_guard = crate::lsp::lsp_impl::lock_settings_reload().await;
        let mut update = Box::pin(server.did_change_configuration_impl(
            DidChangeConfigurationParams {
                settings: serde_json::json!({
                    "kakehashi": { "autoInstall": false }
                }),
            },
        ));
        std::future::poll_fn(|cx| {
            assert!(update.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        server.settings_manager.apply_settings_with_raw(
            RawWorkspaceSettings {
                auto_install: Some(true),
                search_paths: Some(vec!["/newer".to_string()]),
                ..Default::default()
            },
            WorkspaceSettings {
                auto_install: true,
                search_paths: vec!["/newer".to_string()],
                ..Default::default()
            },
        );
        drop(reload_guard);
        update.await;

        let snapshot = server.settings_manager.load_settings_pair();
        assert_eq!(snapshot.raw_settings.auto_install, Some(false));
        assert_eq!(
            snapshot.raw_settings.search_paths,
            Some(vec!["/newer".to_string()])
        );
        assert!(!snapshot.settings.auto_install);
        assert_eq!(snapshot.settings.search_paths, vec!["/newer".to_string()]);
    }
}
