use crate::config::deprecation::DeprecatedKeysSeen;
use crate::config::paths::anchor_settings_paths;
use crate::config::{
    ConfigFileSettings, MAX_BASE_CONFIG_FILES_PER_ENTRY, RawWorkspaceSettings, WorkspaceSettings,
    defaults::default_settings, load_user_config, merge_workspace_settings,
};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsEventKind {
    Info,
    Warning,
    /// Actionable non-fatal issue surfaced via `window/showMessage`.
    ShowWarning,
    /// Hard error normally surfaced via `window/showMessage`.
    ///
    /// Fatal explicit-config errors instead reject initialization before
    /// settings events are sent, so the initialize response is their sole
    /// client-facing report.
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsEvent {
    pub kind: SettingsEventKind,
    pub message: String,
}

impl SettingsEvent {
    pub fn info(message: impl Into<String>) -> Self {
        Self {
            kind: SettingsEventKind::Info,
            message: message.into(),
        }
    }

    pub fn warning(message: impl Into<String>) -> Self {
        Self {
            kind: SettingsEventKind::Warning,
            message: message.into(),
        }
    }

    pub fn show_warning(message: impl Into<String>) -> Self {
        Self {
            kind: SettingsEventKind::ShowWarning,
            message: message.into(),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            kind: SettingsEventKind::Error,
            message: message.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsSource {
    InitializationOptions,
}

impl SettingsSource {
    fn description(self) -> &'static str {
        match self {
            SettingsSource::InitializationOptions => "initialization options",
        }
    }
}

#[derive(Default, Debug)]
pub struct SettingsLoadOutcome {
    pub settings: Option<WorkspaceSettings>,
    pub raw_settings: Option<RawWorkspaceSettings>,
    /// Why `settings` is `None`. [`load_settings`] also puts it in `events`;
    /// a replay leaves the report to its caller, who knows what happens next.
    pub(crate) rejection: Option<String>,
    pub events: Vec<SettingsEvent>,
    /// Which deprecated keys the loaded layers spelled — see
    /// [`DeprecatedKeysSeen`] for why this is not an `events` entry.
    pub(crate) deprecated_keys: DeprecatedKeysSeen,
    /// First migration notice produced by an authored layer before merge-time
    /// normalization erases its legacy spelling.
    pub(crate) empty_container_notice: Option<String>,
    /// The fold of the programmed defaults and the configuration files alone,
    /// before any client layer — a prefix checkpoint (see [`fold_layers`]) a
    /// later rebuild of the client layers can resume from without reading the
    /// files again.
    pub(crate) base: Option<RawWorkspaceSettings>,
}

/// Fold configuration layers into the settings they describe, lowest
/// precedence first.
///
/// Extracted rather than inlined because the order is load-bearing beyond
/// "later wins": [`merge_workspace_settings`] is **not associative** once an
/// empty container clears the layer below — `merge(merge({x}, {}), {y})` is
/// `{y}`, while `merge({x}, merge({}, {y}))` is `{x, y}`.
///
/// Precisely: because this is a left fold, any *prefix* may be collapsed into
/// one value and resumed from — that is what a checkpoint is — but no proper
/// *suffix* may be folded on its own and replayed over a rebuilt base, since
/// the clear it carried would be lost.
///
/// The sibling hazard for anything retaining layers: a layer whose only
/// content is an empty container looks contentless and is not. It must not be
/// pruned or deduplicated away.
fn fold_layers(
    layers: impl IntoIterator<Item = Option<RawWorkspaceSettings>>,
) -> Option<RawWorkspaceSettings> {
    layers
        .into_iter()
        .reduce(merge_workspace_settings)
        .flatten()
}

/// Ceiling on a single config file read.
///
/// A kakehashi configuration is a hand-written TOML file; megabytes of one is a
/// mistake, not a use case. Without a bound, a `--config-file` naming an
/// endless source — `/dev/zero`, most obviously — would allocate until the
/// process died rather than reporting a bad path.
const MAX_CONFIG_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Startup file layers, read and judged exactly once.
///
/// Read *once* is a contract, not an optimisation. A file replaced between two
/// reads would have its second verdict either ignored or discovered too late to
/// matter, and a path that happens to name a stream would be found empty the
/// second time. (Naming a stream is not a supported workflow — one with no
/// writer will simply block initialization — but reading once is what keeps the
/// failure mode that of the path the user chose.)
#[derive(Clone)]
pub(crate) struct ConfigFileLayers {
    layers: Vec<Option<RawWorkspaceSettings>>,
    events: Vec<SettingsEvent>,
    deprecated_keys: DeprecatedKeysSeen,
    /// Why this configuration cannot be used, if it cannot. `initialize` must
    /// reject the session when this is set. Only [`StartupFilePolicy::Strict`]
    /// sets it; a tolerant read reports failures as error events instead.
    pub(crate) fatal_error: Option<String>,
}

impl ConfigFileLayers {
    /// Retain the already-read layers for workspace-root replay without
    /// pretending the files were read again or re-emitting their load events.
    pub(crate) fn for_replay(&self) -> Self {
        Self {
            layers: self.layers.clone(),
            events: Vec::new(),
            deprecated_keys: self.deprecated_keys,
            fatal_error: None,
        }
    }
}

/// Read and judge the `--config-file` inputs, or `None` if there are none.
///
/// `initialize` calls this *before* it latches any once-only state from the
/// request. `tower-lsp-server` resets to `Uninitialized` after an error
/// response, so a client may fix the file and retry — and a retry carrying
/// different capabilities or workspace folders would otherwise be served with
/// the failed attempt's values, since those are first-write-wins. The result is
/// then handed to [`load_settings`], so the files are not read again.
pub(crate) fn load_explicit_config(
    policy: StartupFilePolicy,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
) -> Option<ConfigFileLayers> {
    let files = crate::config::expand::config_file_override()?;
    Some(read_startup_file_layers(
        files,
        ConfigFileSelection::Explicit,
        policy,
        home,
        env_fn,
    ))
}

/// Preload discovered startup files with the same validation as explicit files.
/// Missing default locations remain optional; a present file that cannot be
/// used is handled by `policy`.
pub(crate) fn load_discovered_startup_config(
    root_path: Option<&Path>,
    policy: StartupFilePolicy,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
) -> ConfigFileLayers {
    let mut files = Vec::new();
    if let Some(path) = crate::config::user::user_config_path() {
        files.push(path);
    }
    if let Some(root) = root_path {
        files.push(root.join("kakehashi.toml"));
    }
    read_startup_file_layers(
        &files,
        ConfigFileSelection::Discovered,
        policy,
        home,
        env_fn,
    )
}

/// What startup does with a config file it cannot use.
///
/// The frontend decides, not the file: the same broken file is fatal to an
/// unattended `format`/`diagnose` run, whose clean result on defaults would be
/// believed, and merely reported to an editor, whose user is better served by a
/// server running on the layers that do work than by none at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StartupFilePolicy {
    /// Stop at the first failure and reject the session.
    Strict,
    /// Report each failure as an error, skip that entry, and keep the rest.
    Tolerant,
}

#[derive(Clone, Copy)]
enum ConfigFileSelection {
    Explicit,
    Discovered,
}

fn append_unknown_config_key_warnings(
    contents: &str,
    config_path: &Path,
    events: &mut Vec<SettingsEvent>,
) {
    let keys = crate::config::unknown_keys::unknown_toml_config_file_keys(contents);
    append_unknown_key_warnings(&keys, config_path, events);
}

fn append_unknown_key_warnings(
    unknown_keys: &[String],
    config_path: &Path,
    events: &mut Vec<SettingsEvent>,
) {
    for key in unknown_keys {
        events.push(SettingsEvent::warning(format!(
            "Unknown configuration key in {}: {key}",
            config_path.display()
        )));
    }
}

/// The explicit layers merged with nothing beneath them — the subject of the
/// strict gate.
///
/// Programmed defaults are deliberately absent. They carry
/// `${KAKEHASHI_DATA_DIR}`, which cannot expand on a host with no discoverable
/// data directory, and blaming the user's file for that would reject a session
/// over a valid — even empty — config. Their absence costs the gate nothing:
/// `FeatureSettings::resolve` already fills an unset half of a timing pair from
/// the same defaults, so a lone `debounceMs` is still judged against the
/// default `maxWaitMs`.
fn merge_explicit_layers(layers: &[Option<RawWorkspaceSettings>]) -> Option<RawWorkspaceSettings> {
    fold_layers(layers.iter().cloned())
}

/// The directory a config file lives in, as an absolute path.
///
/// A relative `--config-file` argument is resolved against the working
/// directory first: its *parent* would otherwise be relative too, and anchoring
/// a layer to a relative base leaves the layer relative to the working
/// directory — the dependence anchoring is meant to remove.
///
/// A path with no parent at all is reported as an error rather than as "no base
/// to anchor to". Only a filesystem root lacks one, which cannot be read as a
/// config file — so the caller never sees this — but answering `None` would make
/// the one unanchored outcome indistinguishable from success.
///
/// A Windows drive-relative argument (`--config-file D:config.toml`) is refused
/// for the same reason. Joining does not absolutize it — a prefixed argument
/// replaces the base — so its parent would be the bare `D:`, and every path
/// anchored to that would still resolve against drive D's own current
/// directory. Answering that would be indistinguishable from success while
/// preserving exactly the launch-directory dependence anchoring removes.
fn config_file_base(path: &Path) -> std::io::Result<PathBuf> {
    if crate::config::paths::is_drive_relative(&path.to_string_lossy()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path names a drive but no root, so it resolves against that drive's current \
             directory; give the path in full",
        ));
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    absolute.parent().map(Path::to_path_buf).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path has no parent directory",
        )
    })
}

fn resolve_base_config_path(
    entry_path: &Path,
    entry_base: &Path,
    configured: &str,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    let expanded =
        crate::config::expand::expand_path(configured, home, env_fn).map_err(|error| {
            format!(
                "Failed to expand baseConfigFiles entry in {}: {error}",
                entry_path.display()
            )
        })?;
    if crate::config::paths::is_drive_relative(&expanded) {
        return Err(format!(
            "Failed to resolve baseConfigFiles entry {configured:?} in {}: path names a drive \
             but no root; give the path in full",
            entry_path.display()
        ));
    }
    if expanded.starts_with('~') {
        return Err(format!(
            "Failed to resolve baseConfigFiles entry {configured:?} in {}: ~username is not \
             supported; use ~ for the current user or an absolute path",
            entry_path.display()
        ));
    }
    let path = PathBuf::from(expanded);
    Ok(if path.has_root() || path.is_absolute() {
        path
    } else {
        entry_base.join(path)
    })
}

fn validate_and_anchor_explicit_layer(
    layer: &mut Option<RawWorkspaceSettings>,
    path: &Path,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    let Some(raw_settings) = layer.as_mut() else {
        return Ok(());
    };

    if let Err(errs) = WorkspaceSettings::try_from_settings(raw_settings, home, &env_fn)
        && let Some(details) = errs.path_error_summary()
    {
        return Err(format!(
            "Path expansion failed in {}: {details}",
            path.display()
        ));
    }

    let base = config_file_base(path).map_err(|error| {
        format!(
            "Failed to resolve the directory of {}: {error}",
            path.display()
        )
    })?;
    let unanchored = anchor_settings_paths(raw_settings, Some(&base));
    if unanchored.is_empty() {
        return Ok(());
    }

    Err(format!(
        "Cannot resolve {} in {} against that file's directory, so {} would silently resolve \
         against the working directory instead. Either the directory's name is not valid UTF-8, \
         or the path names a drive without a root (`C:lib`); write the path in full to fix it.",
        if unanchored.len() == 1 {
            "a path".to_string()
        } else {
            format!("{} paths", unanchored.len())
        },
        path.display(),
        unanchored.join(", ")
    ))
}

fn missing_base_config_warning(base_path: &Path, entry_path: &Path) -> SettingsEvent {
    SettingsEvent::show_warning(format!(
        "Base config file not found; skipping {} (referenced from {})",
        base_path.display(),
        entry_path.display()
    ))
}

fn read_startup_file_layers(
    files: &[std::path::PathBuf],
    selection: ConfigFileSelection,
    policy: StartupFilePolicy,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
) -> ConfigFileLayers {
    let env_fn = crate::config::expand::with_kakehashi_defaults(env_fn);
    let mut events = match selection {
        ConfigFileSelection::Explicit => vec![SettingsEvent::info(format!(
            "Using {} explicit config file(s); default config locations skipped",
            files.len()
        ))],
        ConfigFileSelection::Discovered => Vec::new(),
    };
    let mut deprecated_keys = DeprecatedKeysSeen::default();
    let mut fatal_error = None;
    let mut layers = Vec::with_capacity(files.len());

    for entry_path in files {
        match read_entry_layers(
            entry_path,
            selection,
            policy,
            home,
            &env_fn,
            &mut events,
            &mut deprecated_keys,
        ) {
            Ok(entry_layers) => layers.extend(entry_layers),
            Err(message) => {
                events.push(SettingsEvent::error(message.clone()));
                match policy {
                    // The verdict cannot change once a layer has failed, and
                    // reading on is not free: a later path could be a FIFO that
                    // blocks forever, so an already-doomed run would hang
                    // instead of reporting the failure it already knows about.
                    StartupFilePolicy::Strict => {
                        fatal_error = Some(message);
                        break;
                    }
                    StartupFilePolicy::Tolerant => continue,
                }
            }
        }
    }

    // A strict file configuration also has to be valid *as a whole*, or the run
    // would silently continue on programmed defaults. This is the only place a
    // cross-layer invariant can be judged: one file supplying `debounceMs` and
    // another `maxWaitMs` is valid in neither file alone. It is judged without
    // `initializationOptions`, which keep a non-fatal policy of their own — a
    // client sending a bad override must not be reported as a mistake in the
    // user's file.
    //
    // A tolerant read leaves this to `load_settings`, which discards an invalid
    // merge and reports it once; judging it here too would report it twice.
    // Skipped once a layer has already failed: the verdict cannot change, and
    // every `try_from_settings` re-resolves language `base` chains, whose cycle
    // detector logs as it goes.
    if policy == StartupFilePolicy::Strict && fatal_error.is_none() {
        let merged = merge_explicit_layers(&layers);
        if let Some(raw_settings) = merged.as_ref()
            && let Err(errs) = WorkspaceSettings::try_from_settings(raw_settings, home, &env_fn)
        {
            let source = match selection {
                ConfigFileSelection::Explicit => "--config-file",
                ConfigFileSelection::Discovered => "discovered config files",
            };
            let paths = files
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let message = format!("Invalid configuration from {source}: {errs} (files: {paths})");
            events.push(SettingsEvent::error(message.clone()));
            fatal_error = Some(message);
        }
    }

    ConfigFileLayers {
        layers,
        events,
        deprecated_keys,
        fatal_error,
    }
}

/// Read one entry file and the base files it names, as the layers they
/// contribute in merge order.
///
/// An `Err` means the entry itself is unusable; the caller reports it. A base
/// that fails is `policy`'s call: strict fails the entry, tolerant reports the
/// base as an error and skips only it — how discovered entries have always
/// treated their bases, so an editor keeps the entry the user actually wrote.
/// Warnings and notices are pushed to `events` as they are found.
fn read_entry_layers(
    entry_path: &Path,
    selection: ConfigFileSelection,
    policy: StartupFilePolicy,
    home: Option<&str>,
    env_fn: &impl Fn(&str) -> Option<String>,
    events: &mut Vec<SettingsEvent>,
    deprecated_keys: &mut DeprecatedKeysSeen,
) -> Result<Vec<Option<RawWorkspaceSettings>>, String> {
    let events_before_read = events.len();
    let Some(entry) = load_toml_file(entry_path, events, deprecated_keys)? else {
        return match selection {
            ConfigFileSelection::Explicit => Err(format!(
                "Explicit config file not found: {}",
                entry_path.display()
            )),
            // User discovery has always distinguished an unusable ancestor
            // from a genuinely absent default location. Preserve that
            // classification when sharing the single-read startup loader.
            ConfigFileSelection::Discovered
                if crate::config::user::contains_broken_symlink(entry_path) =>
            {
                Err(format!(
                    "Failed to read {}: broken symbolic link in configuration path",
                    entry_path.display()
                ))
            }
            // Absent implicit locations are the ordinary zero-config case.
            ConfigFileSelection::Discovered => {
                events.truncate(events_before_read);
                Ok(vec![None])
            }
        };
    };
    // A base-level failure: fatal to a strict read, reported and skipped by a
    // tolerant one.
    let base_failure = |message: String, events: &mut Vec<SettingsEvent>| match policy {
        StartupFilePolicy::Strict => Err(message),
        StartupFilePolicy::Tolerant => {
            events.push(SettingsEvent::error(message));
            Ok(())
        }
    };
    let mut configured_bases = entry.base_config_files.as_deref().unwrap_or_default();
    if configured_bases.len() > MAX_BASE_CONFIG_FILES_PER_ENTRY {
        base_failure(
            format!(
                "{} lists {} baseConfigFiles entries; at most {} are allowed per entry",
                entry_path.display(),
                configured_bases.len(),
                MAX_BASE_CONFIG_FILES_PER_ENTRY
            ),
            events,
        )?;
        configured_bases = &configured_bases[..MAX_BASE_CONFIG_FILES_PER_ENTRY];
    }
    let mut layers = Vec::with_capacity(configured_bases.len() + 1);
    let entry_base = if configured_bases.is_empty() {
        None
    } else {
        match config_file_base(entry_path) {
            Ok(base) => Some(base),
            Err(error) => {
                base_failure(
                    format!(
                        "Failed to resolve the directory of {}: {error}",
                        entry_path.display()
                    ),
                    events,
                )?;
                None
            }
        }
    };
    if let Some(entry_base) = entry_base.as_deref() {
        for configured in configured_bases {
            match read_base_layer(
                entry_path,
                entry_base,
                configured,
                home,
                env_fn,
                events,
                deprecated_keys,
            ) {
                Ok(layer) => layers.push(layer),
                Err(message) => base_failure(message, events)?,
            }
        }
    }

    let mut layer = Some(entry.settings);
    validate_and_anchor_explicit_layer(&mut layer, entry_path, home, env_fn)?;
    layers.push(layer);
    Ok(layers)
}

/// Read one base file named by `entry_path`. `Ok(None)` is a missing base,
/// already warned about: absence is optional, unlike being unusable.
fn read_base_layer(
    entry_path: &Path,
    entry_base: &Path,
    configured: &str,
    home: Option<&str>,
    env_fn: &impl Fn(&str) -> Option<String>,
    events: &mut Vec<SettingsEvent>,
    deprecated_keys: &mut DeprecatedKeysSeen,
) -> Result<Option<RawWorkspaceSettings>, String> {
    let base_path = resolve_base_config_path(entry_path, entry_base, configured, home, env_fn)?;
    let mut base_events = Vec::new();
    let mut base_deprecated_keys = DeprecatedKeysSeen::default();
    let base = match load_toml_file(&base_path, &mut base_events, &mut base_deprecated_keys) {
        Ok(base) => base,
        Err(message) => {
            events.extend(base_events);
            return Err(message);
        }
    };
    let Some(base) = base else {
        events.push(missing_base_config_warning(&base_path, entry_path));
        return Ok(None);
    };
    if base.base_config_files.is_some() {
        return Err(format!(
            "baseConfigFiles is only allowed in an entry config file; {} was included from {}",
            base_path.display(),
            entry_path.display()
        ));
    }
    let mut layer = Some(base.settings);
    validate_and_anchor_explicit_layer(&mut layer, &base_path, home, env_fn)?;
    events.extend(base_events);
    deprecated_keys.merge(base_deprecated_keys);
    Ok(layer)
}

/// Merge every configuration layer into the settings the session will use.
///
/// `explicit` carries already-read startup file layers, from explicit paths or
/// discovered locations. When it is `Some`, files are not read again. Callers
/// must preload and check their fatal verdict before applying settings using
/// [`load_explicit_config`] or [`load_discovered_startup_config`]
/// rather than reading the files themselves — passing `None` while
/// `--config-file` is set would silently fall back to implicit discovery.
pub fn load_settings(
    root_path: Option<&Path>,
    override_settings: Option<(SettingsSource, Value)>,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
    explicit: Option<ConfigFileLayers>,
) -> SettingsLoadOutcome {
    let mut outcome = load_settings_impl(
        root_path,
        ClientSettingsLayers::Serialized(override_settings),
        home,
        env_fn,
        explicit,
    );
    if let Some(rejection) = &outcome.rejection {
        outcome.events.push(SettingsEvent::error(format!(
            "Invalid configuration: {rejection}. \
             This configuration has been discarded. \
             Please correct the invalid settings or remove them from your config.",
        )));
    }
    outcome
}

/// Reload settings while replaying already parsed client layers in their
/// original order. Keeping the layers distinct preserves non-associative clear
/// operations across workspace-root changes.
pub(crate) fn load_settings_with_client_layers(
    root_path: Option<&Path>,
    client_layers: Vec<RawWorkspaceSettings>,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
    explicit: Option<ConfigFileLayers>,
) -> SettingsLoadOutcome {
    load_settings_impl(
        root_path,
        ClientSettingsLayers::Parsed(client_layers),
        home,
        env_fn,
        explicit,
    )
}

enum ClientSettingsLayers {
    Serialized(Option<(SettingsSource, Value)>),
    Parsed(Vec<RawWorkspaceSettings>),
}

fn load_settings_impl(
    root_path: Option<&Path>,
    client_layers: ClientSettingsLayers,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
    explicit: Option<ConfigFileLayers>,
) -> SettingsLoadOutcome {
    let env_fn = crate::config::expand::with_kakehashi_defaults(env_fn);
    let mut events = Vec::new();
    let mut deprecated_keys = DeprecatedKeysSeen::default();

    // Layer 1: Programmed defaults (configuration-merging-strategy: lowest precedence)
    //
    // No source directory, so nothing to anchor against: the defaults carry
    // `${KAKEHASHI_DATA_DIR}`, which is meant to reach expansion as written.
    let defaults = Some(default_settings());

    // Layers 2+3: config files (either explicit --config-file or default locations)
    //
    // Each layer's relative paths are anchored to the directory that layer came
    // from, while that is still known. Preloaded layers were already anchored by
    // `read_startup_file_layers`, which is the only place their per-file parents
    // are in scope.
    let config_layers: Vec<Option<RawWorkspaceSettings>> = if let Some(explicit) = explicit {
        events.extend(explicit.events);
        deprecated_keys.merge(explicit.deprecated_keys);
        explicit.layers
    } else {
        let mut layers =
            load_user_config_with_events(home, &env_fn, &mut events, &mut deprecated_keys);
        // Layer 3: Project config from root_path/kakehashi.toml
        if let Some(project) = load_toml_settings(root_path, &mut events, &mut deprecated_keys) {
            let entry_path = root_path
                .expect("a loaded project config has a root")
                .join("kakehashi.toml");
            layers.extend(expand_implicit_file_entry(
                project,
                &entry_path,
                home,
                &env_fn,
                &mut events,
                &mut deprecated_keys,
            ));
        }
        layers
    };

    // Layers 4+: Override settings from initialization options or client configuration.
    //
    // Client-supplied paths are workspace-local: the client knows the workspace
    // it opened, not the directory the server was launched from.
    let mut client_layers = match client_layers {
        ClientSettingsLayers::Serialized(settings) => settings
            .and_then(|(source, value)| {
                parse_override_settings(source, value, &mut events, &mut deprecated_keys)
            })
            .into_iter()
            .collect(),
        ClientSettingsLayers::Parsed(settings) => settings,
    };
    for settings in &mut client_layers {
        let _ = anchor_settings_paths(settings, root_path);
    }

    let empty_container_notice = empty_container_notice_for_layers(
        config_layers
            .iter()
            .filter_map(Option::as_ref)
            .chain(client_layers.iter()),
    );

    // Merge all layers: defaults < config layers < client layers. The first
    // two are folded on their own first — a prefix, so the result is the
    // same — and kept, so the client layers can be rebuilt over them later.
    let base = fold_layers(std::iter::once(defaults).chain(config_layers));
    let (raw_settings, settings, rejection) =
        fold_client_layers(base.clone(), client_layers, home, &env_fn);

    SettingsLoadOutcome {
        settings,
        raw_settings,
        rejection,
        events,
        deprecated_keys,
        empty_container_notice,
        base,
    }
}

/// Rebuild the settings from a `base` a previous load produced and the client
/// layers, without reading any configuration file: the client layers are
/// anchored to `root_path` and folded over `base` in order.
///
/// For when only the client layers changed. The files keep the reading they
/// had when `base` was taken — a file edited since is not seen, exactly as it
/// would not have been had the client layer been merged onto the settings in
/// effect.
pub(crate) fn load_settings_over_base(
    base: RawWorkspaceSettings,
    mut client_layers: Vec<RawWorkspaceSettings>,
    root_path: Option<&Path>,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
) -> SettingsLoadOutcome {
    let env_fn = crate::config::expand::with_kakehashi_defaults(env_fn);
    for settings in &mut client_layers {
        let _ = anchor_settings_paths(settings, root_path);
    }
    let empty_container_notice = empty_container_notice_for_layers(client_layers.iter());
    let base = Some(base);
    let (raw_settings, settings, rejection) =
        fold_client_layers(base.clone(), client_layers, home, &env_fn);
    SettingsLoadOutcome {
        settings,
        raw_settings,
        rejection,
        events: Vec::new(),
        deprecated_keys: DeprecatedKeysSeen::default(),
        empty_container_notice,
        base,
    }
}

/// Fold already-anchored client layers over `base`, and expand the result.
/// Returns the merged settings, their expansion, and why there is none.
///
/// Failure here is never fatal on its own: it is the last, most permissive
/// gate, and the layers that *are* strict have already been judged by the
/// caller. Discarding the merge leaves `initialize` to start on programmed
/// defaults, which is the documented policy for a client-supplied override.
fn fold_client_layers(
    base: Option<RawWorkspaceSettings>,
    client_layers: Vec<RawWorkspaceSettings>,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
) -> (
    Option<RawWorkspaceSettings>,
    Option<WorkspaceSettings>,
    Option<String>,
) {
    let merged = fold_layers(std::iter::once(base).chain(client_layers.into_iter().map(Some)));
    let expanded = merged
        .as_ref()
        .map(|settings| WorkspaceSettings::try_from_settings(settings, home, env_fn))
        .transpose();
    match expanded {
        Ok(settings) => (merged, settings, None),
        Err(errors) => (merged, None, Some(errors.to_string())),
    }
}

/// Report settings written as an explicitly empty container, where that used to
/// mean something else.
///
/// Two spellings changed meaning at once:
///
/// - an empty `cmd` or `languages` used to defer to the `_` wildcard's list;
///   it now says the entry has none, and omitting the key is what inherits;
/// - an empty `captureMappings` or `highlights` used to be a no-op —
///   the merge only extended — and now clears the layer below, which for a
///   top-level `captureMappings = {}` means every built-in mapping.
///
/// A configuration written against either old rule still parses and silently
/// changes behavior, so name what is affected rather than leaving the user to
/// discover it through missing highlights or an unused server.
///
/// The `_` entry is reported like any other: an empty list there clears a lower
/// layer's wildcard, which is exactly the kind of change worth naming.
///
/// Callers pass the layer the user just wrote, not the merged result — an
/// inherited `[]` would otherwise be re-announced on every configuration push.
/// The notice is shown once per session (see
/// `SettingsManager::claim_empty_container_migration_warning`), because the
/// spelling it names is also the one the documentation now recommends for
/// "this entry has none": worth explaining once, not worth nagging about.
pub(crate) fn emptied_container_notice(settings: Option<&RawWorkspaceSettings>) -> Option<String> {
    empty_container_notice_for_layers(settings)
}

fn empty_container_notice_for_layers<'a>(
    layers: impl IntoIterator<Item = &'a RawWorkspaceSettings>,
) -> Option<String> {
    let mut named = layers
        .into_iter()
        .flat_map(emptied_container_names)
        .collect::<Vec<_>>();
    if named.is_empty() {
        return None;
    }
    named.sort_unstable();
    named.dedup();
    Some(format!(
        "kakehashi: an empty list or map now clears the layer below rather than \
         deferring to it — omit the key to inherit. Affected: {}",
        named.join(", ")
    ))
}

fn emptied_container_names(settings: &RawWorkspaceSettings) -> Vec<String> {
    let mut named: Vec<String> = Vec::new();

    if let Some(servers) = settings.language_servers.as_ref() {
        named.extend(
            servers
                .iter()
                .filter(|(_, config)| {
                    config.cmd.as_ref().is_some_and(Vec::is_empty)
                        || config.languages.as_ref().is_some_and(Vec::is_empty)
                })
                .map(|(name, _)| format!("languageServers.{name}")),
        );
    }

    match settings.capture_mappings.as_ref() {
        Some(mappings) if mappings.is_empty() => named.push("captureMappings".to_string()),
        Some(mappings) => named.extend(mappings.iter().filter_map(|(lang, entry)| {
            let cleared = entry.highlights.as_ref().is_some_and(|m| m.is_empty());
            cleared.then(|| format!("captureMappings.{lang}"))
        })),
        None => {}
    }

    let canonical = settings
        .features
        .as_ref()
        .and_then(|features| features.text_document_semantic_tokens.as_ref())
        .and_then(|semantic_tokens| semantic_tokens.capture_mappings.as_ref());
    match canonical {
        Some(mappings) if mappings.is_empty() => {
            named.push("features.\"textDocument/semanticTokens\".captureMappings".to_string())
        }
        Some(mappings) => named.extend(
            mappings
                .iter()
                .filter(|(_, mappings)| mappings.is_empty())
                .map(|(lang, _)| {
                    format!("features.\"textDocument/semanticTokens\".captureMappings.{lang}")
                }),
        ),
        None => {}
    }

    named
}

fn expand_implicit_file_entry(
    entry: ConfigFileSettings,
    entry_path: &Path,
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
    events: &mut Vec<SettingsEvent>,
    deprecated_keys: &mut DeprecatedKeysSeen,
) -> Vec<Option<RawWorkspaceSettings>> {
    let configured_bases = entry.base_config_files.as_deref().unwrap_or_default();
    let configured_bases = if configured_bases.len() > MAX_BASE_CONFIG_FILES_PER_ENTRY {
        events.push(SettingsEvent::show_warning(format!(
            "{} lists {} baseConfigFiles entries; at most {} are loaded per entry; skipping the \
             remainder",
            entry_path.display(),
            configured_bases.len(),
            MAX_BASE_CONFIG_FILES_PER_ENTRY
        )));
        &configured_bases[..MAX_BASE_CONFIG_FILES_PER_ENTRY]
    } else {
        configured_bases
    };
    let entry_base = match config_file_base(entry_path) {
        Ok(base) => Some(base),
        Err(message) => {
            if !configured_bases.is_empty() {
                events.push(SettingsEvent::show_warning(format!(
                    "Failed to resolve the directory of {}: {message}",
                    entry_path.display()
                )));
            }
            None
        }
    };
    let mut layers = Vec::with_capacity(configured_bases.len() + 1);
    for configured in configured_bases {
        let Some(entry_base) = entry_base.as_deref() else {
            break;
        };
        let base_path =
            match resolve_base_config_path(entry_path, entry_base, configured, home, &env_fn) {
                Ok(path) => path,
                Err(message) => {
                    events.push(SettingsEvent::show_warning(message));
                    continue;
                }
            };
        let mut base_events = Vec::new();
        let mut base_deprecated_keys = DeprecatedKeysSeen::default();
        let base = match load_toml_file(&base_path, &mut base_events, &mut base_deprecated_keys) {
            Ok(base) => base,
            Err(message) => {
                events.push(SettingsEvent::show_warning(message));
                continue;
            }
        };
        let Some(base) = base else {
            events.push(missing_base_config_warning(&base_path, entry_path));
            layers.push(None);
            continue;
        };
        if base.base_config_files.is_some() {
            events.push(SettingsEvent::show_warning(format!(
                "baseConfigFiles is only allowed in an entry config file; {} was included from {}",
                base_path.display(),
                entry_path.display()
            )));
            continue;
        }
        let mut settings = base.settings;
        let unanchored = anchor_settings_paths(&mut settings, base_path.parent());
        if !unanchored.is_empty() {
            events.push(SettingsEvent::show_warning(format!(
                "Cannot resolve paths in {} against that file's directory: {}; skipping base file",
                base_path.display(),
                unanchored.join(", ")
            )));
            continue;
        }
        if let Err(errs) = WorkspaceSettings::try_from_settings(&settings, home, &env_fn)
            && let Some(details) = errs.path_error_summary()
        {
            events.push(SettingsEvent::show_warning(format!(
                "Path expansion failed in {}: {details}; skipping base file",
                base_path.display()
            )));
            continue;
        }
        events.extend(base_events);
        deprecated_keys.merge(base_deprecated_keys);
        layers.push(Some(settings));
    }

    let mut settings = entry.settings;
    let _ = anchor_settings_paths(&mut settings, entry_path.parent());
    layers.push(Some(settings));
    layers
}

/// Load the user entry and expand its file-local base layers.
fn load_user_config_with_events(
    home: Option<&str>,
    env_fn: impl Fn(&str) -> Option<String>,
    events: &mut Vec<SettingsEvent>,
    deprecated_keys: &mut DeprecatedKeysSeen,
) -> Vec<Option<RawWorkspaceSettings>> {
    match load_user_config() {
        Ok(Some(config)) => {
            events.push(SettingsEvent::info(
                "Loaded user config from XDG_CONFIG_HOME",
            ));
            append_unknown_key_warnings(&config.unknown_keys, &config.path, events);
            deprecated_keys.merge(config.deprecated_keys);
            expand_implicit_file_entry(
                ConfigFileSettings {
                    base_config_files: config.base_config_files,
                    settings: config.settings,
                },
                &config.path,
                home,
                env_fn,
                events,
                deprecated_keys,
            )
        }
        Ok(None) => {
            // No user config file exists - this is fine (zero-config experience)
            Vec::new()
        }
        Err(err) => {
            events.push(SettingsEvent::warning(format!(
                "Failed to load user config: {}",
                err
            )));
            Vec::new()
        }
    }
}

/// Read one TOML file and distinguish absence from unusable content.
///
/// Startup callers reject errors for both explicit and discovered files.
/// `Ok(None)` lets the caller distinguish a required explicit entry from an
/// optional discovered location or base file. Absence emits a warning here;
/// discovered startup locations suppress it to keep zero-config startup quiet.
fn load_toml_file(
    path: &Path,
    events: &mut Vec<SettingsEvent>,
    deprecated_keys: &mut DeprecatedKeysSeen,
) -> Result<Option<ConfigFileSettings>, String> {
    // Classify by opening, not by probing first: a separate `exists` check
    // would answer for a different moment than the open, and would have to
    // decide what "no" means without the kernel's reason for it. `NotFound` is
    // the only answer that can mean the optional-overlay case; everything else
    // — a denied ancestor directory, a path that is a directory — is a file the
    // user named and cannot use.
    let file = match open_config_file(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Opening follows symlinks, so a link whose target is gone also
            // reports `NotFound`. That is not the optional-overlay case: the
            // path the user named does exist, it just does not lead to a
            // config. `symlink_metadata` does not follow, so it still sees the
            // link itself.
            //
            // Only the final component is inspected. A path whose *ancestor*
            // is a dangling link resolves to nothing at all, so nothing is
            // there to call unusable — that is the absent case, the same as a
            // missing directory. The line is "does the path the user named
            // exist?", and a link does while a path beneath a broken one does
            // not.
            //
            // This describes the path as of the probe, which is a moment after
            // the failed open. Something appearing there in between is
            // misreported — a config loader does not serialize against the
            // filesystem, and the alternative (probe first) only moves the
            // window.
            match path.symlink_metadata() {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(format!(
                        "Failed to read {}: broken symbolic link",
                        path.display()
                    ));
                }
                // Something appeared between the failed open and this probe.
                // Nothing was read, so report the absence the open saw rather
                // than guessing at what is there now.
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                // The probe itself failed — a denied parent, an I/O error.
                // That is a path the user named and cannot use, not an absent
                // one, and falling through would skip it silently.
                Err(err) => {
                    return Err(format!("Failed to read {}: {}", path.display(), err));
                }
            }
            events.push(SettingsEvent::warning(format!(
                "Config file not found, skipping: {}",
                path.display()
            )));
            return Ok(None);
        }
        Err(err) => {
            return Err(format!("Failed to read {}: {}", path.display(), err));
        }
    };

    let metadata = file
        .metadata()
        .map_err(|err| format!("Failed to inspect {}: {}", path.display(), err))?;
    if !metadata.is_file() {
        return Err(format!(
            "Failed to read {}: not a regular file",
            path.display()
        ));
    }

    events.push(SettingsEvent::info(format!(
        "Loading config file: {}",
        path.display()
    )));

    // Read one byte past the ceiling so hitting it is distinguishable from a
    // file that merely ends there. Bytes, then length, then decoding: the
    // cutoff can land mid-character, and an oversized file should be reported
    // as oversized rather than as invalid UTF-8 the truncation invented.
    let mut bytes = Vec::new();
    use std::io::Read as _;
    file.take(MAX_CONFIG_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Failed to read {}: {}", path.display(), err))?;
    if bytes.len() as u64 > MAX_CONFIG_FILE_BYTES {
        return Err(format!(
            "Failed to read {}: larger than the {} MiB configuration limit",
            path.display(),
            MAX_CONFIG_FILE_BYTES / (1024 * 1024)
        ));
    }
    let contents = String::from_utf8(bytes)
        .map_err(|err| format!("Failed to read {}: {}", path.display(), err))?;
    deprecated_keys.merge(crate::config::deprecation::toml_deprecated_keys(&contents));
    let settings = toml::from_str::<ConfigFileSettings>(&contents)
        .map_err(|err| format!("Failed to parse {}: {}", path.display(), err))?;

    // Serde drops an unrecognised field silently, so `autoInstal = false` reads
    // as "not specified" and the user gets defaults without being told why.
    // Warn rather than reject: a key kakehashi does not recognise may be a
    // typo, but it may equally be one this version has not learned yet, and
    // refusing to start over it would make the file version-locked.
    append_unknown_config_key_warnings(&contents, path, events);

    events.push(SettingsEvent::info(format!(
        "Successfully loaded {}",
        path.display()
    )));
    Ok(Some(settings))
}

fn open_config_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        // Opening a FIFO for reading normally waits for a writer before the
        // file type can be inspected. O_NONBLOCK makes that open immediate;
        // regular files retain their ordinary read semantics.
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    options.open(path)
}

fn read_workspace_toml_contents(
    config_path: &Path,
    events: &mut Vec<SettingsEvent>,
) -> Option<String> {
    match fs::read_to_string(config_path) {
        Ok(contents) => Some(contents),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(config_path) {
                Err(metadata_error) if metadata_error.kind() == std::io::ErrorKind::NotFound => {
                    None
                }
                Err(metadata_error) => {
                    events.push(SettingsEvent::warning(format!(
                        "Failed to read {}: {metadata_error}",
                        config_path.display()
                    )));
                    None
                }
                // The path may have appeared after the first read. Retry once;
                // a dangling symlink remains a read error on the retry.
                Ok(_) => match fs::read_to_string(config_path) {
                    Ok(contents) => Some(contents),
                    Err(retry_error) => {
                        events.push(SettingsEvent::warning(format!(
                            "Failed to read {}: {retry_error}",
                            config_path.display()
                        )));
                        None
                    }
                },
            }
        }
        Err(err) => {
            events.push(SettingsEvent::warning(format!(
                "Failed to read {}: {}",
                config_path.display(),
                err
            )));
            None
        }
    }
}

fn load_toml_settings(
    root_path: Option<&Path>,
    events: &mut Vec<SettingsEvent>,
    deprecated_keys: &mut DeprecatedKeysSeen,
) -> Option<ConfigFileSettings> {
    let root = root_path?;
    let config_path = root.join("kakehashi.toml");
    let contents = read_workspace_toml_contents(&config_path, events)?;
    events.push(SettingsEvent::info(format!(
        "Found config file: {}",
        config_path.display()
    )));

    match toml::from_str::<ConfigFileSettings>(&contents) {
        Ok(settings) => {
            deprecated_keys.merge(crate::config::deprecation::toml_deprecated_keys(&contents));
            append_unknown_config_key_warnings(&contents, &config_path, events);
            events.push(SettingsEvent::info("Successfully loaded kakehashi.toml"));
            Some(settings)
        }
        Err(err) => {
            events.push(SettingsEvent::warning(format!(
                "Failed to parse kakehashi.toml: {}",
                err
            )));
            None
        }
    }
}

fn parse_override_settings(
    source: SettingsSource,
    value: Value,
    events: &mut Vec<SettingsEvent>,
    deprecated_keys: &mut DeprecatedKeysSeen,
) -> Option<RawWorkspaceSettings> {
    deprecated_keys.merge(crate::config::deprecation::json_deprecated_keys(&value));
    match serde_json::from_value::<RawWorkspaceSettings>(value) {
        Ok(settings) => {
            events.push(SettingsEvent::info(format!(
                "Parsed {} as RawWorkspaceSettings",
                source.description()
            )));
            Some(settings)
        }
        Err(err) => {
            events.push(SettingsEvent::warning(format!(
                "Failed to parse {}: {}",
                source.description(),
                err
            )));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

    /// `--config-file` inputs as the CLI reads them, without the process-global
    /// override.
    fn read_explicit_layers(
        files: &[std::path::PathBuf],
        home: Option<&str>,
        env_fn: impl Fn(&str) -> Option<String>,
    ) -> ConfigFileLayers {
        read_startup_file_layers(
            files,
            ConfigFileSelection::Explicit,
            StartupFilePolicy::Strict,
            home,
            env_fn,
        )
    }

    /// load_settings() merges 4 layers via reduce(merge_workspace_settings):
    /// defaults < user (XDG_CONFIG_HOME) < project < InitializationOptions.
    #[test]
    #[serial(xdg_env)]
    fn test_load_settings_merges_user_config_with_project_and_override() {
        use std::env;
        use std::fs;

        // Save original XDG_CONFIG_HOME
        let original_xdg = env::var("XDG_CONFIG_HOME").ok();

        // Create temp directories for user config and project
        let user_config_dir = TempDir::new().expect("failed to create user config temp dir");
        let project_dir = TempDir::new().expect("failed to create project temp dir");

        // Set up user config with unique searchPath
        let kakehashi_config_dir = user_config_dir.path().join("kakehashi");
        fs::create_dir_all(&kakehashi_config_dir).expect("failed to create config dir");
        let user_config_content = r#"
            searchPaths = ["/user/search/path"]
            autoInstall = false
        "#;
        fs::write(
            kakehashi_config_dir.join("kakehashi.toml"),
            user_config_content,
        )
        .expect("failed to write user config");

        // Set up project config with different setting
        let project_config_content = r#"
            autoInstall = true
        "#;
        fs::write(
            project_dir.path().join("kakehashi.toml"),
            project_config_content,
        )
        .expect("failed to write project config");

        // Point XDG_CONFIG_HOME to our temp directory
        // SAFETY: #[serial(xdg_env)] prevents concurrent modification of XDG_CONFIG_HOME
        unsafe {
            env::set_var("XDG_CONFIG_HOME", user_config_dir.path());
        }

        // Load settings with project path
        let home = dirs::home_dir().map(|p| p.to_string_lossy().into_owned());
        let outcome = load_settings(
            Some(project_dir.path()),
            None,
            home.as_deref(),
            |var| std::env::var(var).ok(),
            None,
        );

        // Restore original XDG_CONFIG_HOME
        // SAFETY: #[serial(xdg_env)] prevents concurrent modification of XDG_CONFIG_HOME
        unsafe {
            match original_xdg {
                Some(val) => env::set_var("XDG_CONFIG_HOME", val),
                None => env::remove_var("XDG_CONFIG_HOME"),
            }
        }

        // Verify: settings should exist
        assert!(
            outcome.settings.is_some(),
            "load_settings should return settings when configs exist"
        );
        let settings = outcome.settings.unwrap();

        // Verify: user config's searchPath should be present (inherited from user layer)
        assert!(
            settings
                .search_paths
                .iter()
                .any(|p| p == "/user/search/path"),
            "User config searchPath should be inherited. Got: {:?}",
            settings.search_paths
        );

        // Verify: project config's autoInstall should override user config
        assert!(
            settings.auto_install,
            "Project config autoInstall=true should override user config autoInstall=false"
        );
    }

    /// Restores `XDG_CONFIG_HOME` when dropped, so a panic inside the test body
    /// cannot leave the variable pointing at a deleted `TempDir` and turn one
    /// failure into a cascade across the other `#[serial(xdg_env)]` tests.
    struct XdgConfigHome(Option<String>);

    impl Drop for XdgConfigHome {
        fn drop(&mut self) {
            // SAFETY: #[serial(xdg_env)] prevents concurrent modification.
            unsafe {
                match self.0.take() {
                    Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                    None => std::env::remove_var("XDG_CONFIG_HOME"),
                }
            }
        }
    }

    /// Run `f` with `XDG_CONFIG_HOME` pointed at `config_home`, restoring the
    /// original afterwards. Callers must carry `#[serial(xdg_env)]`.
    fn with_xdg_config_home<T>(config_home: &Path, f: impl FnOnce() -> T) -> T {
        let _restore = XdgConfigHome(std::env::var("XDG_CONFIG_HOME").ok());
        // SAFETY: #[serial(xdg_env)] prevents concurrent modification.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", config_home) };
        f()
    }

    #[test]
    #[serial(xdg_env)]
    fn replayed_client_layers_are_anchored_to_the_reloaded_root() {
        let config_home = TempDir::new().expect("config home");
        let root = TempDir::new().expect("workspace root");
        let client_layer = RawWorkspaceSettings {
            search_paths: Some(vec!["relative-parser".to_string()]),
            ..Default::default()
        };

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings_with_client_layers(
                Some(root.path()),
                vec![client_layer],
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        assert_eq!(
            outcome.raw_settings.expect("merged settings").search_paths,
            Some(vec![
                root.path()
                    .join("relative-parser")
                    .to_string_lossy()
                    .into_owned()
            ])
        );
    }

    #[test]
    #[serial(xdg_env)]
    fn replayed_client_layers_replace_invalid_lower_values_before_validation() {
        let config_home = TempDir::new().expect("config home");
        let root = TempDir::new().expect("workspace root");
        std::fs::write(
            root.path().join("kakehashi.toml"),
            "searchPaths = [\"$MISSING_PROJECT_PATH\"]\n",
        )
        .expect("project config");
        let client_layer = RawWorkspaceSettings {
            search_paths: Some(vec!["client-parser".to_string()]),
            ..Default::default()
        };

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings_with_client_layers(
                Some(root.path()),
                vec![client_layer],
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        assert!(
            outcome.settings.is_some(),
            "client layer should repair base"
        );
        assert!(
            outcome
                .events
                .iter()
                .all(|event| !event.message.contains("Invalid configuration")),
            "only the fully merged layers should be validated: {:?}",
            outcome.events
        );
    }

    /// A user config file at `<config_home>/kakehashi/kakehashi.toml`, returning
    /// the directory it was written to — the base its relative paths anchor to.
    fn write_user_config(config_home: &Path, contents: &str) -> PathBuf {
        let dir = config_home.join("kakehashi");
        std::fs::create_dir_all(&dir).expect("failed to create user config dir");
        std::fs::write(dir.join("kakehashi.toml"), contents).expect("failed to write user config");
        dir
    }

    #[test]
    #[serial(xdg_env)]
    fn user_entry_prepends_its_base_config_files() {
        let config_home = TempDir::new().expect("config home");
        let user_dir = write_user_config(
            config_home.path(),
            "baseConfigFiles = [\"base.toml\"]\nautoInstall = true\n",
        );
        std::fs::write(
            user_dir.join("base.toml"),
            "autoInstall = false\nsearchPaths = [\"./parsers\"]\n",
        )
        .unwrap();

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(None, None, None, crate::config::make_env(&[]), None)
        });

        let settings = outcome.settings.expect("valid composed user config");
        assert!(
            settings.auto_install,
            "the user entry must override its base"
        );
        assert_eq!(
            settings.search_paths,
            vec![user_dir.join("parsers").to_string_lossy().into_owned()]
        );
    }

    #[test]
    #[serial(xdg_env)]
    fn project_entry_prepends_its_base_config_files_after_user_config() {
        let config_home = TempDir::new().expect("config home");
        write_user_config(config_home.path(), "diagnosticsDebounceMs = 250\n");
        let project = TempDir::new().expect("project");
        std::fs::write(
            project.path().join("base.toml"),
            "autoInstall = false\nsearchPaths = [\"./parsers\"]\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("kakehashi.toml"),
            "baseConfigFiles = [\"base.toml\"]\nautoInstall = true\n",
        )
        .unwrap();

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                None,
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        let settings = outcome.settings.expect("valid composed project config");
        assert!(
            settings.auto_install,
            "the project entry must override its base"
        );
        assert_eq!(settings.diagnostics_debounce_ms, 250, "user layer survives");
        assert_eq!(
            settings.search_paths,
            vec![
                project
                    .path()
                    .join("parsers")
                    .to_string_lossy()
                    .into_owned()
            ]
        );
    }

    #[test]
    #[serial(xdg_env)]
    fn project_entry_skips_only_an_unexpandable_base_config_path() {
        let config_home = TempDir::new().expect("config home");
        let project = TempDir::new().expect("project");
        std::fs::write(
            project.path().join("valid.toml"),
            "searchPaths = [\"./parsers\"]\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("kakehashi.toml"),
            "baseConfigFiles = [\"valid.toml\", \"$MISSING_KAKEHASHI_TEST_VAR/base.toml\", \"~bob/base.toml\"]\ndiagnosticsDebounceMs = 777\n",
        )
        .unwrap();

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                None,
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        let settings = outcome.settings.expect("the entry remains valid");
        assert_eq!(settings.diagnostics_debounce_ms, 777);
        assert_eq!(
            settings.search_paths,
            vec![
                project
                    .path()
                    .join("parsers")
                    .to_string_lossy()
                    .into_owned()
            ],
            "an unusable base must not discard valid sibling bases"
        );
        assert!(
            outcome.events.iter().any(|event| {
                event.kind == SettingsEventKind::ShowWarning
                    && event.message.contains("Failed to expand baseConfigFiles")
                    && event.message.contains("MISSING_KAKEHASHI_TEST_VAR")
            }),
            "the skipped base must remain visible: {:?}",
            outcome.events
        );
        assert!(
            outcome.events.iter().any(|event| {
                event.kind == SettingsEventKind::ShowWarning
                    && event.message.contains("~username is not supported")
                    && event.message.contains("~bob/base.toml")
            }),
            "an unsupported named home must be skipped without literal rebasing: {:?}",
            outcome.events
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial(xdg_env)]
    fn project_entry_skips_base_under_non_unicode_directory() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let config_home = TempDir::new().expect("config home");
        let parent = TempDir::new().expect("project parent");
        let project = parent.path().join(OsStr::from_bytes(b"project-\xFF"));
        if std::fs::create_dir(&project).is_err() {
            eprintln!(
                "skipping: this filesystem rejects non-UTF-8 directory names, so the case under \
                 test cannot be constructed here"
            );
            return;
        }
        let base = project.join("base.toml");
        std::fs::write(&base, "searchPaths = [\"./parsers\"]\n").unwrap();
        std::fs::write(
            project.join("kakehashi.toml"),
            "baseConfigFiles = [\"base.toml\"]\ndiagnosticsDebounceMs = 777\n",
        )
        .unwrap();

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(&project),
                None,
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        let settings = outcome.settings.expect("the entry remains valid");
        assert_eq!(settings.diagnostics_debounce_ms, 777);
        assert!(
            !settings.search_paths.iter().any(|path| path == "./parsers"),
            "the unanchorable base must be skipped: {:?}",
            settings.search_paths
        );
        assert!(
            outcome.events.iter().any(|event| {
                event.kind == SettingsEventKind::ShowWarning
                    && event.message.contains(&base.display().to_string())
                    && event.message.contains("./parsers")
            }),
            "the skipped base must remain visible: {:?}",
            outcome.events
        );
    }

    #[test]
    #[serial(xdg_env)]
    fn project_entry_skips_a_base_with_an_unexpandable_setting_path() {
        let config_home = TempDir::new().expect("config home");
        let project = TempDir::new().expect("project");
        let base = project.path().join("base.toml");
        std::fs::write(
            &base,
            "searchPaths = [\"$MISSING_KAKEHASHI_TEST_VAR/parsers\"]\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("kakehashi.toml"),
            "baseConfigFiles = [\"base.toml\"]\ndiagnosticsDebounceMs = 777\n",
        )
        .unwrap();

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                None,
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        assert_eq!(
            outcome
                .settings
                .expect("an invalid base must not discard the owning entry")
                .diagnostics_debounce_ms,
            777
        );
        assert!(
            outcome.events.iter().any(|event| {
                event.kind == SettingsEventKind::ShowWarning
                    && event.message.contains(&base.display().to_string())
                    && event.message.contains("MISSING_KAKEHASHI_TEST_VAR")
            }),
            "the skipped base and its path error must be visible: {:?}",
            outcome.events
        );
    }

    fn assert_implicit_nested_base_is_skipped(nested_declaration: &str) {
        let config_home = TempDir::new().expect("config home");
        let project = TempDir::new().expect("project");
        std::fs::write(
            project.path().join("valid.toml"),
            "diagnosticsDebounceMs = 444\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("nested.toml"),
            format!("{nested_declaration}\nautoInstall = false\ndiagnosticsDebounceMs = 555\n"),
        )
        .unwrap();
        std::fs::write(
            project.path().join("kakehashi.toml"),
            "baseConfigFiles = [\"valid.toml\", \"nested.toml\"]\nsearchPaths = [\"./entry\"]\n",
        )
        .unwrap();

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                None,
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        let settings = outcome.settings.expect("valid sibling and entry survive");
        assert_eq!(
            settings.diagnostics_debounce_ms, 444,
            "the nested base must not override its valid sibling"
        );
        assert_eq!(
            settings.search_paths,
            vec![project.path().join("entry").to_string_lossy().into_owned()],
            "the owning entry must still apply"
        );
        let nested = project.path().join("nested.toml");
        let entry = project.path().join("kakehashi.toml");
        assert!(
            outcome.events.iter().any(|event| {
                event.kind == SettingsEventKind::ShowWarning
                    && event.message.contains("baseConfigFiles")
                    && event.message.contains(&nested.display().to_string())
                    && event.message.contains(&entry.display().to_string())
            }),
            "the skipped nested declaration must name both files: {:?}",
            outcome.events
        );
        assert!(
            !outcome.deprecated_keys.auto_install,
            "a skipped base must not trigger migration notices"
        );
        assert!(
            outcome.events.iter().all(|event| {
                event.kind != SettingsEventKind::Info
                    || !event.message.starts_with("Successfully loaded")
                    || !event.message.contains(&nested.display().to_string())
            }),
            "a skipped base must not be reported as successfully loaded: {:?}",
            outcome.events
        );
    }

    #[test]
    #[serial(xdg_env)]
    fn implicit_base_cannot_name_more_base_files() {
        assert_implicit_nested_base_is_skipped("baseConfigFiles = [\"deeper.toml\"]");
    }

    #[test]
    #[serial(xdg_env)]
    fn implicit_base_cannot_declare_an_empty_base_list() {
        assert_implicit_nested_base_is_skipped("baseConfigFiles = []");
    }

    #[test]
    #[serial(xdg_env)]
    fn invalid_implicit_base_does_not_leak_deprecation_state() {
        let config_home = TempDir::new().expect("config home");
        let project = TempDir::new().expect("project");
        let invalid = project.path().join("invalid.toml");
        std::fs::write(&invalid, "baseConfigFiles = 42\nautoInstall = false\n").unwrap();
        std::fs::write(
            project.path().join("kakehashi.toml"),
            "baseConfigFiles = [\"invalid.toml\"]\ndiagnosticsDebounceMs = 777\n",
        )
        .unwrap();

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                None,
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        assert_eq!(outcome.settings.unwrap().diagnostics_debounce_ms, 777);
        assert!(!outcome.deprecated_keys.auto_install);
        assert!(
            outcome.events.iter().any(|event| {
                event.kind == SettingsEventKind::ShowWarning
                    && event.message.contains("Failed to parse")
                    && event.message.contains(&invalid.display().to_string())
            }),
            "the actual parse failure remains visible: {:?}",
            outcome.events
        );
    }

    #[test]
    #[serial(xdg_env)]
    fn invalid_implicit_project_entry_does_not_leak_parse_side_effects() {
        let config_home = TempDir::new().expect("config home");
        let project = TempDir::new().expect("project");
        std::fs::write(
            project.path().join("kakehashi.toml"),
            "baseConfigFiles = 42\nautoInstall = false\nunknownTypo = true\n",
        )
        .unwrap();

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                None,
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        assert!(!outcome.deprecated_keys.auto_install);
        assert!(
            outcome.events.iter().all(|event| {
                !event.message.contains("Unknown configuration key")
                    && !event.message.contains("Successfully loaded")
            }),
            "a discarded entry must emit only its parse failure: {:?}",
            outcome.events
        );
        assert!(
            outcome.events.iter().any(|event| {
                event.kind == SettingsEventKind::Warning
                    && event.message.contains("Failed to parse kakehashi.toml")
            }),
            "the actual parse failure remains visible: {:?}",
            outcome.events
        );
    }

    #[test]
    #[serial(xdg_env)]
    fn implicit_entry_skips_base_files_beyond_the_limit() {
        let config_home = TempDir::new().expect("config home");
        let project = TempDir::new().expect("project");
        std::fs::write(
            project.path().join("base.toml"),
            "diagnosticsDebounceMs = 777\n",
        )
        .unwrap();
        let mut configured = vec!["\"base.toml\"".to_string()];
        configured.extend((1..=64).map(|index| format!("\"missing-{index}.toml\"")));
        std::fs::write(
            project.path().join("kakehashi.toml"),
            format!("baseConfigFiles = [{}]\n", configured.join(", ")),
        )
        .unwrap();

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                None,
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        assert_eq!(outcome.settings.unwrap().diagnostics_debounce_ms, 777);
        assert!(
            outcome.events.iter().any(|event| {
                event.kind == SettingsEventKind::ShowWarning
                    && event.message.contains("65")
                    && event.message.contains("at most 64")
            }),
            "overflow must produce one actionable warning: {:?}",
            outcome.events
        );
        assert!(
            outcome
                .events
                .iter()
                .any(|event| event.message.contains("missing-63.toml")),
            "the 64th base must still be attempted: {:?}",
            outcome.events
        );
        assert!(
            outcome
                .events
                .iter()
                .all(|event| !event.message.contains("missing-64.toml")),
            "the 65th base must not be touched: {:?}",
            outcome.events
        );
    }

    #[test]
    #[serial(xdg_env)]
    fn implicit_base_is_read_again_on_settings_reload() {
        let config_home = TempDir::new().expect("config home");
        let project = TempDir::new().expect("project");
        let base = project.path().join("base.toml");
        std::fs::write(&base, "diagnosticsDebounceMs = 111\n").unwrap();
        std::fs::write(
            project.path().join("kakehashi.toml"),
            "baseConfigFiles = [\"base.toml\"]\n",
        )
        .unwrap();

        let initial = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                None,
                None,
                crate::config::make_env(&[]),
                None,
            )
        });
        assert_eq!(initial.settings.unwrap().diagnostics_debounce_ms, 111);

        std::fs::write(&base, "diagnosticsDebounceMs = 222\n").unwrap();
        let reloaded = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                None,
                None,
                crate::config::make_env(&[]),
                None,
            )
        });
        assert_eq!(reloaded.settings.unwrap().diagnostics_debounce_ms, 222);
    }

    #[test]
    fn explicit_base_replay_keeps_the_initial_snapshot() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("base.toml");
        let entry = dir.path().join("entry.toml");
        std::fs::write(&base, "diagnosticsDebounceMs = 111\n").unwrap();
        std::fs::write(&entry, "baseConfigFiles = [\"base.toml\"]\n").unwrap();
        let explicit = read_explicit_layers(
            std::slice::from_ref(&entry),
            None,
            crate::config::make_env(&[]),
        );
        assert!(explicit.fatal_error.is_none());

        std::fs::write(&base, "diagnosticsDebounceMs = 222\n").unwrap();
        let replayed = load_settings(
            None,
            None,
            None,
            crate::config::make_env(&[]),
            Some(explicit.for_replay()),
        );

        assert_eq!(replayed.settings.unwrap().diagnostics_debounce_ms, 111);
        assert!(
            replayed.events.is_empty(),
            "replay must not pretend the retained files were loaded again"
        );
    }

    /// A `--config-file` given as a bare filename anchors to the working
    /// directory, and one with no parent at all is an error rather than a base
    /// of "nowhere" — otherwise an unanchored layer would be indistinguishable
    /// from a successfully anchored one.
    #[test]
    fn emptied_containers_are_named_in_the_migration_notice() {
        let settings: RawWorkspaceSettings = toml::from_str(
            r#"
            [languageServers.declines]
            cmd = []

            [languageServers.silent]
            languages = []

            [languageServers.fine]
            cmd = ["real-server"]
        "#,
        )
        .expect("should parse");

        let message = emptied_container_notice(Some(&settings)).expect("a notice");
        assert!(message.contains("declines"), "{message}");
        assert!(message.contains("silent"), "{message}");
        assert!(!message.contains("fine"), "{message}");

        let inheriting: RawWorkspaceSettings = toml::from_str(
            r#"
            [languageServers.inherits]
            enabled = true
        "#,
        )
        .expect("should parse");
        assert!(
            emptied_container_notice(Some(&inheriting)).is_none(),
            "omitting the keys is the inheriting spelling and must stay quiet"
        );

        let canonical_root: RawWorkspaceSettings = toml::from_str(
            r#"
            [features."textDocument/semanticTokens"]
            captureMappings = {}
            "#,
        )
        .expect("canonical root clear");
        let message = emptied_container_notice(Some(&canonical_root)).expect("root notice");
        assert!(
            message.contains("features.\"textDocument/semanticTokens\".captureMappings"),
            "{message}"
        );

        let canonical_language: RawWorkspaceSettings = toml::from_str(
            r#"
            [features."textDocument/semanticTokens".captureMappings.rust]
            "#,
        )
        .expect("canonical language clear");
        let message = emptied_container_notice(Some(&canonical_language)).expect("entry notice");
        assert!(message.contains("captureMappings.rust"), "{message}");
    }

    #[test]
    fn load_settings_aggregates_empty_notices_before_normalization() {
        let lower_layer: RawWorkspaceSettings = toml::from_str(
            r#"
            [languageServers.empty]
            cmd = []
            "#,
        )
        .expect("lower layer");
        let outcome = load_settings(
            None,
            Some((
                SettingsSource::InitializationOptions,
                serde_json::json!({ "captureMappings": {} }),
            )),
            None,
            |_| None,
            Some(ConfigFileLayers {
                layers: vec![Some(lower_layer)],
                events: Vec::new(),
                deprecated_keys: DeprecatedKeysSeen::default(),
                fatal_error: None,
            }),
        );

        let notice = outcome
            .empty_container_notice
            .expect("normalization must not erase the authored empty-container signal");
        assert!(notice.contains("captureMappings"), "{notice}");
        assert!(notice.contains("languageServers.empty"), "{notice}");
    }

    #[test]
    fn config_file_base_resolves_a_bare_filename_and_rejects_a_parentless_path() {
        let cwd = std::env::current_dir().expect("a working directory");
        assert_eq!(
            config_file_base(Path::new("kakehashi.toml")).expect("a bare filename has a parent"),
            cwd
        );
        assert_eq!(
            config_file_base(Path::new("/"))
                .expect_err("a filesystem root has no parent")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    /// Folding is left-to-right over the layers as received, and that is not a
    /// stylistic choice: an empty container clears the layer below, so folding
    /// a suffix on its own loses the clear and replaying it over a rebuilt base
    /// resurrects what it was meant to remove.
    #[test]
    fn fold_layers_is_left_to_right_because_a_clear_is_not_associative() {
        let with_server: RawWorkspaceSettings =
            toml::from_str("[languageServers.a]\ncmd = [\"a\"]\n").expect("parses");
        let cleared: RawWorkspaceSettings =
            toml::from_str("languageServers = {}\n").expect("parses");
        let other_server: RawWorkspaceSettings =
            toml::from_str("[languageServers.b]\ncmd = [\"b\"]\n").expect("parses");

        let sequential = fold_layers([
            Some(with_server.clone()),
            Some(cleared.clone()),
            Some(other_server.clone()),
        ])
        .expect("three layers fold");
        let names = |settings: &RawWorkspaceSettings| {
            let mut names: Vec<String> = settings
                .language_servers
                .as_ref()
                .expect("servers")
                .keys()
                .cloned()
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&sequential), ["b"], "the clear must survive the fold");

        let suffix = fold_layers([Some(cleared), Some(other_server)]).expect("two layers fold");
        let replayed = fold_layers([Some(with_server), Some(suffix)]).expect("two layers fold");
        assert_eq!(
            names(&replayed),
            ["a", "b"],
            "folding the suffix on its own loses the clear — this characterizes \
             today's hazard, and is why the order and the whole prefix have to \
             be kept"
        );
    }

    /// An absent layer and a layer that clears are not the same thing, and the
    /// fold has to keep them apart: `None` contributes nothing, while
    /// `Some({})` says "none of this". Every future caller that recomposes
    /// from retained layers depends on the distinction.
    #[test]
    fn fold_layers_keeps_an_absent_layer_distinct_from_a_clearing_one() {
        let with_server: RawWorkspaceSettings =
            toml::from_str("[languageServers.a]\ncmd = [\"a\"]\n").expect("parses");
        let cleared: RawWorkspaceSettings =
            toml::from_str("languageServers = {}\n").expect("parses");

        let absent = fold_layers([None, Some(with_server.clone()), None]).expect("one real layer");
        assert!(
            absent
                .language_servers
                .as_ref()
                .is_some_and(|servers| servers.contains_key("a")),
            "an absent layer must contribute nothing, not clear"
        );

        let clearing = fold_layers([Some(with_server), Some(cleared)]).expect("two layers fold");
        assert_eq!(
            clearing
                .language_servers
                .as_ref()
                .map(std::collections::HashMap::len),
            Some(0),
            "a clearing layer must empty what the layer below supplied"
        );
    }

    /// `--config-file D:config.toml` cannot be absolutized by joining — a
    /// prefixed argument replaces the base — so its parent would be the bare
    /// `D:`, and anchoring a layer to that leaves every path resolving against
    /// drive D's own current directory. Refused rather than answered.
    #[cfg(windows)]
    #[test]
    fn config_file_base_rejects_a_drive_relative_argument() {
        assert_eq!(
            config_file_base(Path::new(r"D:config.toml"))
                .expect_err("a drive-relative argument has no resolvable directory")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert!(
            config_file_base(Path::new(r"D:\configs\kakehashi.toml")).is_ok(),
            "a rooted drive path is fine"
        );
    }

    /// A project-local path resolves against the project config's directory, not
    /// the directory the server process happens to be running in (issue #732).
    #[test]
    #[serial(xdg_env)]
    fn project_relative_path_anchors_to_the_project_config() {
        let empty_config_home = TempDir::new().expect("failed to create user config temp dir");
        let project = TempDir::new().expect("failed to create project temp dir");
        std::fs::write(
            project.path().join("kakehashi.toml"),
            "searchPaths = [\"./runtime\"]\n",
        )
        .expect("failed to write project config");

        let outcome = with_xdg_config_home(empty_config_home.path(), || {
            load_settings(Some(project.path()), None, None, |_| None, None)
        });

        assert_eq!(
            outcome.settings.expect("settings should load").search_paths,
            [project.path().join("runtime").to_string_lossy()],
            "a project-relative searchPath belongs under the project config"
        );
    }

    /// The point of anchoring per layer rather than after the merge: each
    /// surviving field keeps the base of the file that wrote it, even when three
    /// layers each contribute one.
    #[test]
    #[serial(xdg_env)]
    fn merged_paths_keep_their_source_layer_base() {
        let config_home = TempDir::new().expect("failed to create user config temp dir");
        let user_dir = write_user_config(
            config_home.path(),
            "[languages.lua]\nparser = './parser/lua.so'\n",
        );
        let project = TempDir::new().expect("failed to create project temp dir");
        std::fs::write(
            project.path().join("kakehashi.toml"),
            "[languages.lua]\nqueries = [{ path = './queries/highlights.scm' }]\n",
        )
        .expect("failed to write project config");

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                Some((
                    SettingsSource::InitializationOptions,
                    serde_json::json!({ "searchPaths": ["./runtime"] }),
                )),
                None,
                |_| None,
                None,
            )
        });

        let settings = outcome.settings.expect("settings should load");
        assert_eq!(
            settings.search_paths,
            [project.path().join("runtime").to_string_lossy()],
            "a client-supplied path is workspace-local"
        );
        assert_eq!(
            settings.languages["lua"].parser.as_deref(),
            Some(
                user_dir
                    .join("parser")
                    .join("lua.so")
                    .to_string_lossy()
                    .as_ref()
            ),
            "the parser came from the user config, so it anchors there"
        );
        assert_eq!(
            settings.languages["lua"].queries.as_ref().unwrap()[0].path,
            project
                .path()
                .join("queries")
                .join("highlights.scm")
                .to_string_lossy(),
            "the query came from the project config, so it anchors there"
        );
    }

    /// Anchoring must not consume the expansion syntax it runs ahead of.
    /// `effectiveConfiguration` reports these raw settings verbatim, and the
    /// programmed defaults' `${KAKEHASHI_DATA_DIR}` has to reach the expansion
    /// pass to pick up its platform default at all.
    #[test]
    #[serial(xdg_env)]
    fn expansion_syntax_reaches_expansion_unconsumed() {
        let config_home = TempDir::new().expect("failed to create user config temp dir");
        let project = TempDir::new().expect("failed to create project temp dir");

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                Some(project.path()),
                Some((
                    SettingsSource::InitializationOptions,
                    serde_json::json!({
                        "languages": { "lua": { "parser": "$LUA_PARSER" } },
                    }),
                )),
                None,
                |var| (var == "LUA_PARSER").then(|| "/opt/lua.so".to_string()),
                None,
            )
        });

        let raw = outcome.raw_settings.expect("raw settings should load");
        assert!(
            raw.search_paths
                .as_ref()
                .is_some_and(|paths| paths.iter().any(|path| path == "${KAKEHASHI_DATA_DIR}")),
            "the defaults' data-dir template must survive into the raw settings: {:?}",
            raw.search_paths
        );
        assert_eq!(
            raw.languages["lua"].parser.as_deref(),
            Some("$LUA_PARSER"),
            "a variable-led value is reported as the client wrote it"
        );
        assert_eq!(
            outcome.settings.expect("settings should load").languages["lua"]
                .parser
                .as_deref(),
            Some("/opt/lua.so"),
            "and still expands to an absolute path, unanchored"
        );
    }

    /// A `base` chain crosses layers: the inherited value is anchored by the
    /// layer that *wrote* it, not the layer that inherits it. Anchoring runs on
    /// each raw layer, before `resolve_base_configs` folds the chain, so every
    /// value is already absolute by the time it is copied.
    #[test]
    #[serial(xdg_env)]
    fn inherited_paths_anchor_to_the_layer_that_wrote_them() {
        let config_home = TempDir::new().expect("failed to create user config temp dir");
        let user_dir = write_user_config(
            config_home.path(),
            "[languages.shared]\nparser = './parser/shared.so'\n",
        );
        let project = TempDir::new().expect("failed to create project temp dir");
        std::fs::write(
            project.path().join("kakehashi.toml"),
            "[languages.derived]\nbase = 'shared'\n",
        )
        .expect("failed to write project config");

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(Some(project.path()), None, None, |_| None, None)
        });

        assert_eq!(
            outcome.settings.expect("settings should load").languages["derived"]
                .parser
                .as_deref(),
            Some(
                user_dir
                    .join("parser")
                    .join("shared.so")
                    .to_string_lossy()
                    .as_ref()
            ),
            "inheriting a parser must not re-base it onto the inheriting layer"
        );
    }

    /// Each `--config-file` layer anchors to its own parent directory, so two
    /// files that both say `./queries` mean two different directories.
    #[test]
    fn explicit_layers_anchor_to_their_own_directories() {
        let first_dir = TempDir::new().expect("failed to create first temp dir");
        let second_dir = TempDir::new().expect("failed to create second temp dir");
        let first = first_dir.path().join("base.toml");
        let second = second_dir.path().join("overrides.toml");
        std::fs::write(&first, "searchPaths = ['./runtime']\n").expect("failed to write first");
        std::fs::write(&second, "[languages.lua]\nparser = './parser/lua.so'\n")
            .expect("failed to write second");

        let explicit = read_explicit_layers(&[first, second], None, |_| None);
        assert!(
            explicit.fatal_error.is_none(),
            "both layers are valid: {:?}",
            explicit.fatal_error
        );

        let merged = merge_explicit_layers(&explicit.layers).expect("layers should merge");
        assert_eq!(
            merged.search_paths,
            Some(vec![
                first_dir
                    .path()
                    .join("runtime")
                    .to_string_lossy()
                    .into_owned()
            ])
        );
        assert_eq!(
            merged.languages["lua"].parser.as_deref(),
            Some(
                second_dir
                    .path()
                    .join("parser")
                    .join("lua.so")
                    .to_string_lossy()
                    .as_ref()
            )
        );
    }

    /// override_settings (InitializationOptions) has highest precedence.
    #[test]
    #[serial(xdg_env)]
    fn test_load_settings_override_has_highest_precedence() {
        use std::env;
        use std::fs;

        // Save original XDG_CONFIG_HOME
        let original_xdg = env::var("XDG_CONFIG_HOME").ok();

        // Create temp directories
        let user_config_dir = TempDir::new().expect("failed to create user config temp dir");
        let project_dir = TempDir::new().expect("failed to create project temp dir");

        // Set up user config
        let kakehashi_config_dir = user_config_dir.path().join("kakehashi");
        fs::create_dir_all(&kakehashi_config_dir).expect("failed to create config dir");
        let user_config_content = r#"
            autoInstall = false
        "#;
        fs::write(
            kakehashi_config_dir.join("kakehashi.toml"),
            user_config_content,
        )
        .expect("failed to write user config");

        // Set up project config
        let project_config_content = r#"
            autoInstall = false
        "#;
        fs::write(
            project_dir.path().join("kakehashi.toml"),
            project_config_content,
        )
        .expect("failed to write project config");

        // Point XDG_CONFIG_HOME to our temp directory
        // SAFETY: #[serial(xdg_env)] prevents concurrent modification of XDG_CONFIG_HOME
        unsafe {
            env::set_var("XDG_CONFIG_HOME", user_config_dir.path());
        }

        // Create override settings via InitializationOptions with autoInstall = true
        let override_json = serde_json::json!({
            "autoInstall": true
        });

        // Load settings with override
        let home = dirs::home_dir().map(|p| p.to_string_lossy().into_owned());
        let outcome = load_settings(
            Some(project_dir.path()),
            Some((SettingsSource::InitializationOptions, override_json)),
            home.as_deref(),
            |var| std::env::var(var).ok(),
            None,
        );

        // Restore original XDG_CONFIG_HOME
        // SAFETY: #[serial(xdg_env)] prevents concurrent modification of XDG_CONFIG_HOME
        unsafe {
            match original_xdg {
                Some(val) => env::set_var("XDG_CONFIG_HOME", val),
                None => env::remove_var("XDG_CONFIG_HOME"),
            }
        }

        // Verify: settings should exist
        assert!(
            outcome.settings.is_some(),
            "load_settings should return settings"
        );
        let settings = outcome.settings.unwrap();

        // Verify: override's autoInstall=true should win over user and project's autoInstall=false
        assert!(
            settings.auto_install,
            "Override (InitializationOptions) autoInstall=true should have highest precedence"
        );
    }

    #[test]
    #[serial(xdg_env)]
    fn initialization_options_cannot_load_base_config_files() {
        let config_home = TempDir::new().expect("config home");
        let files = TempDir::new().expect("config files");
        let base = files.path().join("base.toml");
        std::fs::write(
            &base,
            "diagnosticsDebounceMs = 777\nsearchPaths = [\"/must-not-load\"]\n",
        )
        .unwrap();

        let outcome = with_xdg_config_home(config_home.path(), || {
            load_settings(
                None,
                Some((
                    SettingsSource::InitializationOptions,
                    serde_json::json!({
                        "baseConfigFiles": [base],
                        "diagnosticsDebounceMs": 333,
                    }),
                )),
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        let settings = outcome
            .settings
            .expect("ordinary initialization options remain valid");
        assert_eq!(
            settings.diagnostics_debounce_ms, 333,
            "ordinary live settings must still apply"
        );
        assert!(
            settings
                .search_paths
                .iter()
                .all(|path| path != "/must-not-load"),
            "live LSP settings must not initiate local file loading"
        );
    }

    /// User config loading logs appropriate events.
    #[test]
    #[serial(xdg_env)]
    fn test_load_settings_logs_user_config_events() {
        use std::env;
        use std::fs;

        // Save original XDG_CONFIG_HOME
        let original_xdg = env::var("XDG_CONFIG_HOME").ok();

        // Create temp directory for user config
        let user_config_dir = TempDir::new().expect("failed to create user config temp dir");

        // Set up user config
        let kakehashi_config_dir = user_config_dir.path().join("kakehashi");
        fs::create_dir_all(&kakehashi_config_dir).expect("failed to create config dir");
        let user_config_content = r#"
            autoInstall = false
        "#;
        fs::write(
            kakehashi_config_dir.join("kakehashi.toml"),
            user_config_content,
        )
        .expect("failed to write user config");

        // Point XDG_CONFIG_HOME to our temp directory
        // SAFETY: #[serial(xdg_env)] prevents concurrent modification of XDG_CONFIG_HOME
        unsafe {
            env::set_var("XDG_CONFIG_HOME", user_config_dir.path());
        }

        // Load settings (no project path, just user config)
        let home = dirs::home_dir().map(|p| p.to_string_lossy().into_owned());
        let outcome = load_settings(
            None,
            None,
            home.as_deref(),
            |var| std::env::var(var).ok(),
            None,
        );

        // Restore original XDG_CONFIG_HOME
        // SAFETY: #[serial(xdg_env)] prevents concurrent modification of XDG_CONFIG_HOME
        unsafe {
            match original_xdg {
                Some(val) => env::set_var("XDG_CONFIG_HOME", val),
                None => env::remove_var("XDG_CONFIG_HOME"),
            }
        }

        // Verify: should have logged info event about loading user config
        let has_user_config_event = outcome
            .events
            .iter()
            .any(|e| e.kind == SettingsEventKind::Info && e.message.contains("user config"));

        assert!(
            has_user_config_event,
            "Should log info event about loading user config. Events: {:?}",
            outcome
                .events
                .iter()
                .map(|e| &e.message)
                .collect::<Vec<_>>()
        );
    }

    /// Verify that undefined env vars in override settings produce an Error event
    /// and discard the settings (returning None).
    #[test]
    fn test_load_settings_expansion_error_discards_settings() {
        use crate::config::make_env;

        let override_json = serde_json::json!({
            "searchPaths": ["$UNDEFINED_VAR/parsers"]
        });

        // Use a deterministic empty env so the test does not depend on
        // any particular variable being absent from the real environment.
        let env = make_env(&[]);
        let outcome = load_settings(
            None,
            Some((SettingsSource::InitializationOptions, override_json)),
            None,
            env,
            None,
        );

        assert!(
            outcome.settings.is_none(),
            "Settings should be None when expansion fails"
        );

        let has_error_event = outcome.events.iter().any(|e| {
            e.kind == SettingsEventKind::Error
                && e.message.contains("Invalid configuration")
                && e.message.contains("UNDEFINED_VAR")
        });

        assert!(
            has_error_event,
            "Should have an Error event about expansion failure. Events: {:?}",
            outcome
                .events
                .iter()
                .map(|e| format!("{:?}: {}", e.kind, e.message))
                .collect::<Vec<_>>()
        );
        assert!(
            outcome
                .events
                .iter()
                .all(|event| !event.message.contains("previous settings")),
            "initialization-time errors must not claim that previous settings exist"
        );
    }

    /// The last expansion gate stays non-fatal: it also carries
    /// `initializationOptions`, whose failures must not abort startup.
    #[test]
    #[serial(xdg_env)]
    fn merged_expansion_failure_discards_settings_without_aborting() {
        let config_home = TempDir::new().expect("config home");
        let SettingsLoadOutcome {
            settings, events, ..
        } = with_xdg_config_home(config_home.path(), || {
            load_settings(
                None,
                Some((
                    SettingsSource::InitializationOptions,
                    serde_json::json!({ "searchPaths": ["$UNDEFINED_VAR/parsers"] }),
                )),
                None,
                crate::config::make_env(&[]),
                None,
            )
        });

        assert!(settings.is_none());
        assert!(
            events
                .iter()
                .any(|event| event.kind == SettingsEventKind::Error
                    && event.message.contains("UNDEFINED_VAR")),
            "the discarded configuration must still be reported: {events:?}"
        );
    }

    /// A config layer using the deprecated `rootMarkers` key sets the outcome
    /// flag (surfaced once per session by `initialize`), while the canonical
    /// `workspaceMarkers` key does not. XDG is pointed at an empty temp dir so
    /// the developer's real user config cannot pollute the result.
    #[test]
    #[serial(xdg_env)]
    fn load_settings_flags_deprecated_root_markers_in_override() {
        use crate::config::make_env;
        use std::env;

        let original_xdg = env::var("XDG_CONFIG_HOME").ok();
        let empty_config = TempDir::new().expect("failed to create temp dir");
        // SAFETY: #[serial(xdg_env)] prevents concurrent modification.
        unsafe {
            env::set_var("XDG_CONFIG_HOME", empty_config.path());
        }

        let deprecated = serde_json::json!({
            "languageServers": { "rust-analyzer": { "rootMarkers": [".git"] } }
        });
        let flagged = load_settings(
            None,
            Some((SettingsSource::InitializationOptions, deprecated)),
            None,
            make_env(&[]),
            None,
        )
        .deprecated_keys
        .root_markers;

        let canonical = serde_json::json!({
            "languageServers": { "rust-analyzer": { "workspaceMarkers": [".git"] } }
        });
        let unflagged = load_settings(
            None,
            Some((SettingsSource::InitializationOptions, canonical)),
            None,
            make_env(&[]),
            None,
        )
        .deprecated_keys
        .root_markers;

        // SAFETY: #[serial(xdg_env)] prevents concurrent modification.
        unsafe {
            match original_xdg {
                Some(val) => env::set_var("XDG_CONFIG_HOME", val),
                None => env::remove_var("XDG_CONFIG_HOME"),
            }
        }

        assert!(
            flagged,
            "rootMarkers in the override layer should set the deprecation flag"
        );
        assert!(
            !unflagged,
            "workspaceMarkers must not set the deprecation flag"
        );
    }

    /// load_toml_file: valid TOML parses correctly.
    #[test]
    fn test_load_toml_file_valid() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.toml");
        std::fs::write(&path, "autoInstall = false\n").unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        let result = load_toml_file(&path, &mut events, &mut ignored_deprecation);

        let settings = result.expect("valid TOML should parse");
        assert_eq!(
            settings
                .expect("present file should yield a layer")
                .settings
                .auto_install,
            Some(false)
        );
        assert!(
            events
                .iter()
                .any(|e| e.kind == SettingsEventKind::Info
                    && e.message.contains("Successfully loaded")),
            "should log success"
        );
    }

    #[test]
    fn startup_file_selection_distinguishes_required_and_optional_absence() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("missing.toml");
        let explicit = read_explicit_layers(std::slice::from_ref(&path), None, |_| None);
        assert!(
            explicit
                .fatal_error
                .unwrap()
                .contains(path.to_str().unwrap())
        );
        let discovered = read_startup_file_layers(
            &[path],
            ConfigFileSelection::Discovered,
            StartupFilePolicy::Strict,
            None,
            |_| None,
        );
        assert!(discovered.fatal_error.is_none());
        assert!(
            discovered.events.is_empty(),
            "missing default locations should be quiet"
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovered_startup_rejects_broken_ancestor_symlinks() {
        let dir = TempDir::new().unwrap();
        let parent = dir.path().join("xdg");
        std::os::unix::fs::symlink(dir.path().join("absent-target"), &parent).unwrap();
        let path = parent.join("kakehashi/kakehashi.toml");
        let loaded = read_startup_file_layers(
            std::slice::from_ref(&path),
            ConfigFileSelection::Discovered,
            StartupFilePolicy::Strict,
            None,
            |_| None,
        );
        assert!(
            loaded
                .fatal_error
                .as_ref()
                .is_some_and(|error| error.contains(path.to_str().unwrap())),
            "an unusable discovered ancestor is not an absent optional file: {:?}",
            loaded.fatal_error
        );
    }

    /// The primitive loader distinguishes absence from read failure. Its caller
    /// decides whether this was a required explicit entry or optional location.
    #[test]
    fn test_load_toml_file_missing() {
        // A child of a fresh temp dir, so "absent" cannot depend on what the
        // host happens to have at a fixed absolute path.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        let result = load_toml_file(&path, &mut events, &mut ignored_deprecation);

        assert!(
            matches!(result, Ok(None)),
            "missing file should be skipped, not fatal: {result:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e.kind == SettingsEventKind::Warning && e.message.contains("not found")),
            "the skip must still be visible as a warning"
        );
    }

    /// load_toml_file: a present file with invalid TOML is fatal.
    #[test]
    fn test_load_toml_file_invalid_toml() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bad.toml");
        std::fs::write(&path, "this is not [valid toml").unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        let result = load_toml_file(&path, &mut events, &mut ignored_deprecation);

        let message = result.expect_err("invalid TOML in an explicit file must be fatal");
        assert!(
            message.contains("Failed to parse") && message.contains(&path.display().to_string()),
            "the fatal message must name the offending file: {message}"
        );
    }

    /// load_toml_file: a path whose metadata cannot even be reached is fatal,
    /// not "absent". `Path::exists()` answers `false` for both, which would
    /// silently skip a file the user cannot traverse to.
    #[cfg(unix)]
    #[test]
    fn test_load_toml_file_unreachable_parent() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let locked_parent = dir.path().join("locked");
        std::fs::create_dir(&locked_parent).unwrap();
        let path = locked_parent.join("config.toml");
        std::fs::write(&path, "autoInstall = false\n").unwrap();
        std::fs::set_permissions(&locked_parent, std::fs::Permissions::from_mode(0o000)).unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        // root ignores the permission bits, so probe before deciding to assert.
        let permissions_enforced = std::fs::read_to_string(&path).is_err();
        let result = load_toml_file(&path, &mut events, &mut ignored_deprecation);

        // Restore before asserting so a failure cannot leave an unremovable dir.
        std::fs::set_permissions(&locked_parent, std::fs::Permissions::from_mode(0o755)).unwrap();

        if !permissions_enforced {
            // Running as root (common in container CI): the bits do not apply,
            // so there is no denial to observe. Still assert the path is not
            // misread as absent, which is the regression this guards.
            assert!(
                matches!(result, Ok(Some(_))),
                "a reachable file must load: {result:?}"
            );
            return;
        }
        let message = result.expect_err("an unreachable explicit file must be fatal");
        assert!(
            message.contains(&path.display().to_string()) && !message.contains("not found"),
            "an unreachable path must not be reported as merely absent: {message}"
        );
    }

    /// Every explicit layer is read, in order, while the configuration is
    /// still usable.
    #[test]
    fn read_explicit_layers_reads_each_file_in_order() {
        let dir = TempDir::new().unwrap();
        let first = dir.path().join("first.toml");
        let second = dir.path().join("second.toml");
        std::fs::write(&first, "autoInstall = false\n").unwrap();
        std::fs::write(&second, "autoInstall = true\n").unwrap();

        let explicit = read_explicit_layers(
            &[first.clone(), second.clone()],
            None,
            crate::config::make_env(&[]),
        );

        assert!(explicit.fatal_error.is_none());
        assert_eq!(explicit.layers.len(), 2);
        assert!(
            explicit
                .events
                .iter()
                .any(|event| event.message.contains(&second.display().to_string())),
            "the second file must be read: {:?}",
            explicit.events
        );
    }

    #[test]
    fn explicit_entry_prepends_its_base_config_files() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("base.toml");
        let entry = dir.path().join("kakehashi.toml");
        std::fs::write(&base, "autoInstall = false\n").unwrap();
        std::fs::write(
            &entry,
            "baseConfigFiles = [\"base.toml\"]\nautoInstall = true\n",
        )
        .unwrap();

        let explicit = read_explicit_layers(
            std::slice::from_ref(&entry),
            None,
            crate::config::make_env(&[]),
        );

        assert!(
            explicit.fatal_error.is_none(),
            "the entry and its base are valid: {:?}",
            explicit.fatal_error
        );
        assert_eq!(explicit.layers.len(), 2, "base then entry");
        assert_eq!(
            explicit.layers[0].as_ref().unwrap().auto_install,
            Some(false)
        );
        assert_eq!(
            explicit.layers[1].as_ref().unwrap().auto_install,
            Some(true)
        );
    }

    #[test]
    fn explicit_base_config_file_cannot_name_more_base_files() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("nested.toml");
        let base = dir.path().join("base.toml");
        let entry = dir.path().join("kakehashi.toml");
        std::fs::write(&nested, "autoInstall = false\n").unwrap();
        std::fs::write(
            &base,
            "baseConfigFiles = [\"nested.toml\"]\nautoInstall = false\nunknownTypo = true\n",
        )
        .unwrap();
        std::fs::write(&entry, "baseConfigFiles = [\"base.toml\"]\n").unwrap();

        let explicit = read_explicit_layers(
            std::slice::from_ref(&entry),
            None,
            crate::config::make_env(&[]),
        );

        let message = explicit
            .fatal_error
            .expect("baseConfigFiles in a base file must be rejected");
        assert!(message.contains("baseConfigFiles"), "{message}");
        assert!(message.contains(&base.display().to_string()), "{message}");
        assert!(message.contains(&entry.display().to_string()), "{message}");
        assert!(
            !explicit.deprecated_keys.auto_install,
            "a rejected base must not trigger migration notices"
        );
        assert!(
            explicit.events.iter().all(|event| {
                !event.message.contains("unknownTypo")
                    && (!event.message.starts_with("Successfully loaded")
                        || !event.message.contains(&base.display().to_string()))
            }),
            "a rejected base must not leak parse side effects: {:?}",
            explicit.events
        );
    }

    #[test]
    fn explicit_base_config_file_cannot_declare_an_empty_base_list() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("base.toml");
        let entry = dir.path().join("kakehashi.toml");
        std::fs::write(&base, "baseConfigFiles = []\n").unwrap();
        std::fs::write(&entry, "baseConfigFiles = [\"base.toml\"]\n").unwrap();

        let explicit = read_explicit_layers(
            std::slice::from_ref(&entry),
            None,
            crate::config::make_env(&[]),
        );

        assert!(
            explicit.fatal_error.is_some(),
            "declaring the field is forbidden in a base file, even when it is empty"
        );
    }

    #[test]
    fn explicit_base_config_files_expand_environment_paths() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("base.toml");
        let entry_dir = TempDir::new().unwrap();
        let entry = entry_dir.path().join("kakehashi.toml");
        std::fs::write(&base, "autoInstall = false\n").unwrap();
        std::fs::write(&entry, "baseConfigFiles = [\"$HOME/base.toml\"]\n").unwrap();
        let home = dir.path().to_string_lossy().into_owned();

        let explicit = read_explicit_layers(
            std::slice::from_ref(&entry),
            Some(&home),
            crate::config::make_env(&[("HOME", &home)]),
        );

        assert!(explicit.fatal_error.is_none(), "{:?}", explicit.fatal_error);
        assert_eq!(explicit.layers.len(), 2);
        assert_eq!(
            explicit.layers[0].as_ref().unwrap().auto_install,
            Some(false)
        );
    }

    #[test]
    fn explicit_base_config_files_reject_unsupported_named_tilde() {
        let dir = TempDir::new().unwrap();
        let entry = dir.path().join("kakehashi.toml");
        std::fs::write(&entry, "baseConfigFiles = [\"~bob/base.toml\"]\n").unwrap();

        let explicit = read_explicit_layers(
            std::slice::from_ref(&entry),
            None,
            crate::config::make_env(&[]),
        );

        let message = explicit
            .fatal_error
            .expect("named-home expansion is unsupported and must not be rebased literally");
        assert!(message.contains("~username is not supported"), "{message}");
        assert!(message.contains("~bob/base.toml"), "{message}");
    }

    #[test]
    fn explicit_entries_expand_bases_in_argument_order() {
        let dir = TempDir::new().unwrap();
        let base_a = dir.path().join("base-a.toml");
        let entry_a = dir.path().join("entry-a.toml");
        let base_b = dir.path().join("base-b.toml");
        let entry_b = dir.path().join("entry-b.toml");
        std::fs::write(&base_a, "diagnosticsDebounceMs = 101\n").unwrap();
        std::fs::write(
            &entry_a,
            "baseConfigFiles = [\"base-a.toml\"]\ndiagnosticsDebounceMs = 102\n",
        )
        .unwrap();
        std::fs::write(&base_b, "diagnosticsDebounceMs = 201\n").unwrap();
        std::fs::write(
            &entry_b,
            "baseConfigFiles = [\"base-b.toml\"]\ndiagnosticsDebounceMs = 202\n",
        )
        .unwrap();

        let explicit =
            read_explicit_layers(&[entry_a, entry_b], None, crate::config::make_env(&[]));

        let values = explicit
            .layers
            .iter()
            .map(|layer| {
                layer
                    .as_ref()
                    .and_then(|layer| layer.diagnostics_debounce_ms)
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec![Some(101), Some(102), Some(201), Some(202)]);
    }

    #[test]
    fn explicit_base_files_report_the_first_failure_in_listed_order() {
        let dir = TempDir::new().unwrap();
        let malformed = dir.path().join("malformed.toml");
        let entry = dir.path().join("entry.toml");
        std::fs::write(&malformed, "not valid TOML = [\n").unwrap();
        std::fs::write(
            &entry,
            "baseConfigFiles = [\"malformed.toml\", \"$MISSING_KAKEHASHI_TEST_VAR/later.toml\"]\n",
        )
        .unwrap();

        let explicit = read_explicit_layers(
            std::slice::from_ref(&entry),
            None,
            crate::config::make_env(&[]),
        );

        let message = explicit.fatal_error.expect("the first base is malformed");
        assert!(
            message.contains(&malformed.display().to_string()),
            "{message}"
        );
        assert!(message.contains("Failed to parse"), "{message}");
        assert!(
            !message.contains("MISSING_KAKEHASHI_TEST_VAR"),
            "a later path error must not mask the first base failure: {message}"
        );
    }

    #[test]
    fn explicit_entry_rejects_too_many_base_files() {
        let dir = TempDir::new().unwrap();
        let entry = dir.path().join("entry.toml");
        let configured = std::iter::repeat_n("\"missing.toml\"", 65)
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(&entry, format!("baseConfigFiles = [{configured}]\n")).unwrap();

        let explicit = read_explicit_layers(
            std::slice::from_ref(&entry),
            None,
            crate::config::make_env(&[]),
        );

        let message = explicit.fatal_error.expect("the list exceeds its bound");
        assert!(message.contains("65"), "{message}");
        assert!(message.contains("at most 64"), "{message}");
        assert!(
            explicit
                .events
                .iter()
                .all(|event| !event.message.contains("Config file not found")),
            "the invalid entry must fail before reading any base: {:?}",
            explicit.events
        );
    }

    #[test]
    fn explicit_entry_accepts_exactly_the_base_file_limit() {
        let dir = TempDir::new().unwrap();
        let entry = dir.path().join("entry.toml");
        let configured = std::iter::repeat_n("\"missing.toml\"", 64)
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            &entry,
            format!("baseConfigFiles = [{configured}]\ndiagnosticsDebounceMs = 777\n"),
        )
        .unwrap();

        let explicit = read_explicit_layers(
            std::slice::from_ref(&entry),
            None,
            crate::config::make_env(&[]),
        );

        assert!(explicit.fatal_error.is_none(), "{:?}", explicit.fatal_error);
        assert_eq!(explicit.layers.len(), 65, "64 bases followed by the entry");
        assert_eq!(
            explicit
                .layers
                .last()
                .unwrap()
                .as_ref()
                .unwrap()
                .diagnostics_debounce_ms,
            Some(777)
        );
    }

    /// A typo is reported rather than silently read as "not specified", which
    /// is what serde does with an unrecognised field. It stays a warning: an
    /// unrecognised key may be a mistake, or may be one a newer kakehashi
    /// understands, and rejecting the file would version-lock it.
    #[test]
    fn test_load_toml_file_warns_about_unknown_keys() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("typo.toml");
        std::fs::write(&path, "autoInstal = false\n").unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        let result = load_toml_file(&path, &mut events, &mut ignored_deprecation);

        assert!(
            matches!(result, Ok(Some(_))),
            "an unknown key must not reject the file: {result:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.kind == SettingsEventKind::Warning
                    && event.message.contains("autoInstal")
                    && event.message.contains(&path.display().to_string())),
            "the typo and its file must both be named: {events:?}"
        );
    }

    #[test]
    fn test_load_toml_file_warns_about_folds_without_discarding_highlights() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("legacy-folds.toml");
        std::fs::write(
            &path,
            r#"
            [captureMappings._.folds]
            comment = "comment"

            [captureMappings._.highlights]
            variable = "variable"
            "#,
        )
        .unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        let settings = load_toml_file(&path, &mut events, &mut ignored_deprecation)
            .expect("an unknown key should not reject an explicit config file")
            .expect("settings")
            .settings;

        assert!(
            events
                .iter()
                .any(|event| event.kind == SettingsEventKind::Warning
                    && event.message.contains("captureMappings._.folds")),
            "the removed key should use the common file warning policy: {events:?}"
        );
        assert_eq!(
            settings.capture_mappings.expect("legacy mappings")["_"]
                .highlights
                .as_ref()
                .expect("highlights")["variable"],
            "variable"
        );
    }

    #[test]
    fn test_load_toml_file_warns_about_unknown_feature_key_without_discarding_siblings() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("feature-typo.toml");
        std::fs::write(
            &path,
            "[features.\"textDocument/publishDiagnostics\"]\ndebounceMs = 12\nfutureOption = 1\n",
        )
        .unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        let settings = load_toml_file(&path, &mut events, &mut ignored_deprecation)
            .expect("an unknown feature key should use the common file policy")
            .expect("settings")
            .settings;

        assert!(
            events
                .iter()
                .any(|event| event.kind == SettingsEventKind::Warning
                    && event
                        .message
                        .contains("features.textDocument/publishDiagnostics.futureOption")),
            "the ignored key should be named in a warning: {events:?}"
        );
        assert_eq!(
            settings
                .features
                .expect("features")
                .text_document_publish_diagnostics
                .expect("publish diagnostics")
                .debounce_ms,
            Some(12)
        );
    }

    /// The recognised spelling must stay silent, or the warning is noise.
    #[test]
    fn test_load_toml_file_accepts_known_keys_without_warning() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("fine.toml");
        std::fs::write(
            &path,
            "autoInstall = false\n[languages.rust]\nparser = \"/p.so\"\n",
        )
        .unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        let result = load_toml_file(&path, &mut events, &mut ignored_deprecation);

        assert!(matches!(result, Ok(Some(_))), "{result:?}");
        assert!(
            events
                .iter()
                .all(|event| !event.message.contains("Unknown configuration key")),
            "a well-formed file must not warn: {events:?}"
        );
    }

    /// The strict gate judges the user's files, not the defaults beneath them.
    /// Programmed defaults carry `${KAKEHASHI_DATA_DIR}`, which has no value on
    /// a host with no discoverable data directory; merging them in would reject
    /// a session over a valid — even empty — `--config-file`.
    ///
    /// Asserted on the merge rather than on a verdict: whether the default
    /// expands depends on the host, so a test that ran the gate would pass on
    /// any developer machine even with the defaults merged back in.
    #[test]
    fn merge_explicit_layers_excludes_the_programmed_defaults() {
        let layers = vec![
            Some(RawWorkspaceSettings {
                auto_install: Some(false),
                ..Default::default()
            }),
            None,
        ];

        let merged = merge_explicit_layers(&layers).expect("the explicit layer should survive");

        assert_eq!(merged.auto_install, Some(false));
        assert!(
            merged.search_paths.is_none(),
            "the defaults' searchPaths must not join the subject of the gate: {:?}",
            merged.search_paths
        );
        assert!(
            default_settings().search_paths.is_some(),
            "this test is only meaningful while the defaults do carry searchPaths"
        );
    }

    /// Once a layer has failed the verdict is settled, so later paths are not
    /// touched at all. This is what keeps a `--config-file` naming a FIFO from
    /// hanging a session over a failure already known — a property no
    /// finite-file test can observe, hence the assertion on the events.
    #[test]
    fn read_explicit_layers_stops_at_the_first_failure() {
        let dir = TempDir::new().unwrap();
        let broken = dir.path().join("broken.toml");
        let later = dir.path().join("later.toml");
        std::fs::write(&broken, "this is not [valid toml").unwrap();
        std::fs::write(&later, "autoInstall = true\n").unwrap();

        let explicit = read_explicit_layers(
            &[broken.clone(), later.clone()],
            None,
            crate::config::make_env(&[]),
        );

        assert!(
            explicit
                .fatal_error
                .as_deref()
                .is_some_and(|message| message.contains(&broken.display().to_string())),
            "the first failure must be reported: {:?}",
            explicit.fatal_error
        );
        assert!(
            explicit
                .events
                .iter()
                .all(|event| !event.message.contains(&later.display().to_string())),
            "nothing after the failure may be read: {:?}",
            explicit.events
        );
    }

    /// The tolerant read an editor session uses reports every unusable entry
    /// and keeps the ones after it, never deciding the session is unusable.
    #[test]
    fn tolerant_startup_read_skips_each_unusable_entry() {
        let dir = TempDir::new().unwrap();
        let broken = dir.path().join("broken.toml");
        let missing = dir.path().join("missing.toml");
        let later = dir.path().join("later.toml");
        std::fs::write(&broken, "this is not [valid toml").unwrap();
        std::fs::write(&later, "autoInstall = false\n").unwrap();

        let loaded = read_startup_file_layers(
            &[broken.clone(), missing.clone(), later],
            ConfigFileSelection::Explicit,
            StartupFilePolicy::Tolerant,
            None,
            crate::config::make_env(&[]),
        );

        assert!(loaded.fatal_error.is_none(), "{:?}", loaded.fatal_error);
        let errors: Vec<_> = loaded
            .events
            .iter()
            .filter(|event| event.kind == SettingsEventKind::Error)
            .map(|event| event.message.as_str())
            .collect();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors[0].contains(&broken.display().to_string()),
            "{errors:?}"
        );
        assert!(
            errors[1].contains(&missing.display().to_string()),
            "{errors:?}"
        );
        let merged = fold_layers(loaded.layers).expect("the later layer survives");
        assert_eq!(merged.auto_install, Some(false));
    }

    /// Under the tolerant policy a failing base costs only itself: the entry
    /// and its other bases still load, as they always have for discovered
    /// entries at runtime, and the failure is reported as an error.
    #[test]
    fn tolerant_startup_read_skips_only_the_failing_base() {
        let dir = TempDir::new().unwrap();
        let entry = dir.path().join("entry.toml");
        let broken = dir.path().join("broken.toml");
        std::fs::write(&broken, "this is not [valid toml").unwrap();
        std::fs::write(dir.path().join("good.toml"), "searchPaths = [\"/good\"]\n").unwrap();
        std::fs::write(
            &entry,
            "baseConfigFiles = [\"broken.toml\", \"good.toml\"]\nautoInstall = false\n",
        )
        .unwrap();

        let loaded = read_startup_file_layers(
            &[entry],
            ConfigFileSelection::Explicit,
            StartupFilePolicy::Tolerant,
            None,
            crate::config::make_env(&[]),
        );

        assert!(loaded.fatal_error.is_none());
        let errors: Vec<_> = loaded
            .events
            .iter()
            .filter(|event| event.kind == SettingsEventKind::Error)
            .map(|event| event.message.as_str())
            .collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains(&broken.display().to_string()),
            "{errors:?}"
        );
        let merged = fold_layers(loaded.layers).expect("the entry survives");
        assert_eq!(merged.auto_install, Some(false));
        assert_eq!(
            merged.search_paths,
            Some(vec!["/good".to_string()]),
            "the healthy base still applies"
        );
    }

    /// A `--config-file` under a directory whose name is not valid UTF-8 cannot
    /// have its relative paths anchored, and the strict layer must not quietly
    /// accept that: the values would resolve against the working directory,
    /// which is precisely the dependence anchoring removes. A file with nothing
    /// to anchor is unaffected — it does not care where it lives.
    ///
    /// Runs where the filesystem allows such a name — Linux, and so CI. APFS
    /// rejects it outright, so on macOS the setup cannot be built and the test
    /// reports that rather than failing for an unrelated reason.
    #[cfg(unix)]
    #[test]
    fn read_explicit_layers_rejects_a_base_it_cannot_represent() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let parent = TempDir::new().unwrap();
        let dir = parent.path().join(OsStr::from_bytes(b"proj-\xFF"));
        if std::fs::create_dir(&dir).is_err() {
            eprintln!(
                "skipping: this filesystem rejects non-UTF-8 directory names, so the case \
                 under test cannot be constructed here"
            );
            return;
        }

        let relative = dir.join("relative.toml");
        std::fs::write(&relative, "searchPaths = ['./runtime']\n").unwrap();
        let rejected = read_explicit_layers(
            std::slice::from_ref(&relative),
            None,
            crate::config::make_env(&[]),
        );
        assert!(
            rejected
                .fatal_error
                .as_deref()
                .is_some_and(|message| message.contains("./runtime")),
            "a path needing this base must abort and name itself: {:?}",
            rejected.fatal_error
        );

        let absolute = dir.join("absolute.toml");
        std::fs::write(&absolute, "searchPaths = ['/opt/kakehashi']\n").unwrap();
        let accepted = read_explicit_layers(&[absolute], None, crate::config::make_env(&[]));
        assert_eq!(
            accepted.fatal_error, None,
            "a file with nothing to anchor does not care where it lives"
        );
    }

    /// load_toml_file: a file past the size ceiling fails instead of being read
    /// to exhaustion. The ceiling is what keeps `--config-file /dev/zero` from
    /// allocating until the process dies.
    #[test]
    fn test_load_toml_file_over_size_limit() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("huge.toml");
        // A comment body, so the file is only rejected for its size — a valid
        // parse would otherwise be indistinguishable from a missing check.
        let mut oversized = String::with_capacity(MAX_CONFIG_FILE_BYTES as usize + 16);
        oversized.push_str("# ");
        oversized.extend(std::iter::repeat_n('a', MAX_CONFIG_FILE_BYTES as usize));
        std::fs::write(&path, &oversized).unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        let result = load_toml_file(&path, &mut events, &mut ignored_deprecation);

        let message = result.expect_err("an oversized explicit file must be fatal");
        assert!(
            message.contains("configuration limit")
                && message.contains(&path.display().to_string()),
            "the limit must be named, and so must the file: {message}"
        );
    }

    /// The size check runs before decoding, so a file whose oversize happens to
    /// put a multi-byte character across the cutoff is still reported as
    /// oversized rather than as invalid UTF-8 the truncation itself created.
    #[test]
    fn test_load_toml_file_over_size_limit_reports_size_not_encoding() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("huge-utf8.toml");
        let mut oversized = String::from("# ");
        oversized.extend(std::iter::repeat_n('a', MAX_CONFIG_FILE_BYTES as usize - 2));
        oversized.push('é'); // straddles the ceiling
        std::fs::write(&path, &oversized).unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        let result = load_toml_file(&path, &mut events, &mut ignored_deprecation);

        let message = result.expect_err("an oversized explicit file must be fatal");
        assert!(
            message.contains("configuration limit"),
            "size must outrank the encoding error the cutoff invented: {message}"
        );
    }

    /// Device nodes, pipes, and sockets are not configuration files. Rejecting
    /// them also prevents a workspace-controlled FIFO from blocking an LSP
    /// settings reload indefinitely.
    #[cfg(unix)]
    #[test]
    fn test_load_toml_file_rejects_non_regular_files() {
        let path = Path::new("/dev/null");
        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();

        let result = load_toml_file(path, &mut events, &mut ignored_deprecation);

        let message = result.expect_err("a device node must not be parsed as a config file");
        assert!(
            message.contains("not a regular file") && message.contains("/dev/null"),
            "the path and reason must be reported: {message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_load_toml_file_rejects_fifo_without_waiting_for_a_writer() {
        use nix::sys::stat::Mode;
        use nix::unistd::mkfifo;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("blocking.toml");
        mkfifo(&path, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();

        let result = load_toml_file(&path, &mut events, &mut ignored_deprecation);

        let message = result.expect_err("a FIFO must not be read as a config file");
        assert!(
            message.contains("not a regular file") && message.contains(&path.display().to_string()),
            "the path and reason must be reported: {message}"
        );
    }

    /// load_toml_file: a symlink whose target is gone is present-but-unusable,
    /// not absent. `try_exists` follows the link and reports the *target*, so
    /// the two cases look identical without an explicit check.
    #[cfg(unix)]
    #[test]
    fn test_load_toml_file_broken_symlink() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("generated.toml");
        let link = dir.path().join("config.toml");
        std::fs::write(&target, "autoInstall = false\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        std::fs::remove_file(&target).unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        let result = load_toml_file(&link, &mut events, &mut ignored_deprecation);

        let message = result.expect_err("a dangling explicit symlink must be fatal");
        assert!(
            message.contains(&link.display().to_string()) && !message.contains("not found"),
            "a dangling symlink must not be reported as merely absent: {message}"
        );
    }

    /// load_toml_file: a file that exists but cannot be read is fatal, and is
    /// reported differently from a file that is simply absent.
    #[cfg(unix)]
    #[test]
    fn test_load_toml_file_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("locked.toml");
        std::fs::write(&path, "autoInstall = false\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();

        let mut events = Vec::new();
        let mut ignored_deprecation = DeprecatedKeysSeen::default();
        // root ignores the permission bits, so probe before deciding to assert.
        let permissions_enforced = std::fs::read_to_string(&path).is_err();
        let result = load_toml_file(&path, &mut events, &mut ignored_deprecation);

        // Restore before asserting so a failure cannot leave an unremovable dir.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        if !permissions_enforced {
            // Running as root: the bits do not apply. Assert the file still
            // loads rather than being misclassified as absent.
            assert!(
                matches!(result, Ok(Some(_))),
                "a readable file must load: {result:?}"
            );
            return;
        }
        let message = result.expect_err("an unreadable explicit file must be fatal");
        assert!(
            message.contains("Failed to read") && message.contains(&path.display().to_string()),
            "the fatal message must name the offending file: {message}"
        );
    }

    /// load_toml_file (the --config-file layer) sets the deprecation flag when
    /// the file uses `rootMarkers`; a regression dropping the detector `|=` in
    /// this layer would otherwise slip through.
    #[test]
    fn load_toml_file_flags_deprecated_root_markers() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("kakehashi.toml");
        std::fs::write(&path, "[languageServers.x]\nrootMarkers = [\".git\"]\n").unwrap();

        let mut events = Vec::new();
        let mut used_deprecated = DeprecatedKeysSeen::default();
        let result = load_toml_file(&path, &mut events, &mut used_deprecated);

        assert!(
            matches!(result, Ok(Some(_))),
            "valid TOML should parse: {result:?}"
        );
        assert!(
            used_deprecated.root_markers,
            "rootMarkers should set the flag"
        );
    }

    /// load_toml_settings (the project kakehashi.toml layer) sets the flag when
    /// the file uses `rootMarkers`.
    #[test]
    fn load_toml_settings_flags_deprecated_root_markers() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("kakehashi.toml"),
            "[languageServers.x]\nrootMarkers = [\".git\"]\n",
        )
        .unwrap();

        let mut events = Vec::new();
        let mut used_deprecated = DeprecatedKeysSeen::default();
        let result = load_toml_settings(Some(dir.path()), &mut events, &mut used_deprecated);

        assert!(result.is_some(), "valid project config should parse");
        assert!(
            used_deprecated.root_markers,
            "rootMarkers should set the flag"
        );
    }

    #[test]
    fn load_toml_settings_warns_about_unknown_feature_key_without_discarding_siblings() {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("kakehashi.toml");
        std::fs::write(
            &config_path,
            "[features.\"textDocument/publishDiagnostics\"]\ndebounceMs = 12\nfutureOption = 1\n",
        )
        .unwrap();

        let mut events = Vec::new();
        let mut deprecated_keys = DeprecatedKeysSeen::default();
        let settings = load_toml_settings(Some(dir.path()), &mut events, &mut deprecated_keys)
            .expect("an unknown feature key should not reject a workspace config")
            .settings;

        assert!(
            events
                .iter()
                .any(|event| event.kind == SettingsEventKind::Warning
                    && event.message.contains(&config_path.display().to_string())
                    && event
                        .message
                        .contains("features.textDocument/publishDiagnostics.futureOption")),
            "the ignored key and workspace file should be named: {events:?}"
        );
        assert_eq!(
            settings
                .features
                .expect("features")
                .text_document_publish_diagnostics
                .expect("publish diagnostics")
                .debounce_ms,
            Some(12)
        );
    }

    #[test]
    #[serial(xdg_env)]
    fn load_user_config_warns_about_unknown_feature_key_without_discarding_siblings() {
        let original_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let dir = TempDir::new().unwrap();
        let config_dir = dir.path().join("kakehashi");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("kakehashi.toml");
        std::fs::write(
            &config_path,
            "[features.\"textDocument/publishDiagnostics\"]\ndebounceMs = 12\nfutureOption = 1\n",
        )
        .unwrap();
        // SAFETY: serial(xdg_env) prevents concurrent mutation in this test module.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };

        let mut events = Vec::new();
        let mut deprecated_keys = DeprecatedKeysSeen::default();
        let loaded = load_user_config_with_events(
            None,
            crate::config::make_env(&[]),
            &mut events,
            &mut deprecated_keys,
        );

        // SAFETY: serial(xdg_env) prevents concurrent mutation in this test module.
        unsafe {
            match original_xdg {
                Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
        }

        let settings = loaded.into_iter().flatten().next().expect("user config");
        assert!(
            events
                .iter()
                .any(|event| event.kind == SettingsEventKind::Warning
                    && event.message.contains(&config_path.display().to_string())
                    && event
                        .message
                        .contains("features.textDocument/publishDiagnostics.futureOption")),
            "the ignored key and user config should be named: {events:?}"
        );
        assert_eq!(
            settings
                .features
                .expect("features")
                .text_document_publish_diagnostics
                .expect("publish diagnostics")
                .debounce_ms,
            Some(12)
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_toml_settings_reports_dangling_workspace_config() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("kakehashi.toml");
        symlink("missing.toml", &config_path).unwrap();

        let mut events = Vec::new();
        let mut deprecated_keys = DeprecatedKeysSeen::default();
        let result = load_toml_settings(Some(dir.path()), &mut events, &mut deprecated_keys);

        assert!(result.is_none());
        assert!(
            events.iter().any(|event| {
                event.kind == SettingsEventKind::Warning
                    && event.message.contains("Failed to read")
                    && event.message.contains(&config_path.display().to_string())
            }),
            "a configured but broken workspace path must emit a read warning: {events:?}"
        );
    }
}
