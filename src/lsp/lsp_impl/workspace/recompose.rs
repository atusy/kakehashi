//! Rebuilding the effective settings from their retained layers.

use crate::config::RawWorkspaceSettings;
use crate::lsp::settings::SettingsLoadOutcome;
use crate::lsp::{load_settings_over_base, load_settings_with_client_layers};

use super::super::Kakehashi;

impl Kakehashi {
    /// Fold every layer again — defaults, the configuration files, and the
    /// client's `layers` in order — anchored to `root_path`, and validate the
    /// result. Reports what the fold found on the way. Reporting a result that
    /// is not valid is the caller's, and so is publishing a valid one, under
    /// the settings-reload transaction it already holds.
    ///
    /// The implicit user and project files are re-read, since a rebuilt fold
    /// must see what they say now. Explicit `--config-file` layers are not:
    /// they are read exactly once, and initialize retained their parsed,
    /// already-anchored layers for this replay.
    pub(super) async fn recompose_settings(
        &self,
        root_path: Option<&std::path::Path>,
        layers: Vec<RawWorkspaceSettings>,
    ) -> SettingsLoadOutcome {
        let outcome = load_settings_with_client_layers(
            root_path,
            layers,
            self.home_dir.as_deref(),
            |var| std::env::var(var).ok(),
            self.explicit_config.get().cloned().flatten(),
        );
        self.report_recomposition(&outcome).await;
        outcome
    }

    /// Fold the client's `layers` over `base`, the defaults-and-files prefix of
    /// an earlier load, without reading any file — for when only a client
    /// layer changed. The files keep the reading they had when the root was
    /// selected, so a file saved half-edited since cannot drop out of effect
    /// because the editor's settings changed.
    pub(super) async fn recompose_client_layers(
        &self,
        base: RawWorkspaceSettings,
        root_path: Option<&std::path::Path>,
        layers: Vec<RawWorkspaceSettings>,
    ) -> SettingsLoadOutcome {
        let outcome =
            load_settings_over_base(base, layers, root_path, self.home_dir.as_deref(), |var| {
                std::env::var(var).ok()
            });
        self.report_recomposition(&outcome).await;
        outcome
    }

    /// Report what a rebuild found on the way.
    async fn report_recomposition(&self, outcome: &SettingsLoadOutcome) {
        self.notifier().log_settings_events(&outcome.events).await;
        if outcome.deprecated_keys.capture_mappings
            && self
                .settings_manager
                .claim_capture_mappings_deprecation_warning()
        {
            self.notifier()
                .show_warning(crate::config::deprecation::CAPTURE_MAPPINGS_DEPRECATION_NOTICE)
                .await;
        }
        if let Some(notice) = outcome.empty_container_notice.as_deref()
            && self
                .settings_manager
                .claim_empty_container_migration_warning()
        {
            self.notifier().show_warning(notice).await;
        }
    }
}
