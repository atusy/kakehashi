//! What the languages need after an install put files on disk.
//!
//! An install adds and replaces, but never takes away. What differs on disk is
//! worked out on a scratch copy, so every language keeps its parser and its
//! queries until the new ones are in place, and keeps them for good when
//! nothing about it changed.

use super::*;

/// What [`LanguageCoordinator::prepare_install_reload`] found on disk.
pub(crate) struct InstallReload {
    /// The load generation it was prepared under. A settings load since then
    /// read the disk itself.
    generation: u64,
    changed: Vec<ChangedLanguage>,
    /// What loading the changed languages and the installed one had to say.
    pub(crate) events: Vec<LanguageEvent>,
}

struct ChangedLanguage {
    language_id: String,
    loaded: LoadedLanguage,
    derived: bool,
}

impl InstallReload {
    pub(crate) fn changes_languages(&self) -> bool {
        !self.changed.is_empty()
    }
}

impl LoadedLanguage {
    /// Whether `self`, read from disk just now, has something for a document
    /// that uses `live`.
    ///
    /// A query of `live` that cannot be read now is no difference: another
    /// install may be replacing the file at this moment. Neither is another
    /// grammar: queries belong to one grammar, and so do the trees of the open
    /// documents, which an install does not parse again. A configuration
    /// reload does, and settles both.
    fn improves(&self, live: &Self) -> bool {
        self.language == live.language
            && self
                .queries
                .iter()
                .zip(&live.queries)
                .any(|(read, live)| match (read, live) {
                    (Some(read), Some(live)) => !Arc::ptr_eq(read, live),
                    (read, None) => read.is_some(),
                    (None, Some(_)) => false,
                })
    }
}

impl LanguageCoordinator {
    /// Read from disk what the install of `installed` means for the configured
    /// and the loaded languages, publishing none of it yet.
    ///
    /// Loads that began earlier may have read older files or search paths, so
    /// they are refused, and on-demand failures from before count no more. What
    /// is registered stays valid, and a configured parser that failed stays
    /// refused until it loads. Blocking: reads files, and compiles the queries
    /// whose text is new.
    ///
    /// Like every load, it reads without the lock of an install that may be
    /// replacing the files at this moment. If that install fails and puts the
    /// old files back, the next install or configuration reload corrects what
    /// was read; a query that had no file before goes with a configuration
    /// reload only. Waiting for the lock would hold this install up for as long as
    /// the other one downloads.
    pub(crate) fn prepare_install_reload(
        &self,
        settings: &WorkspaceSettings,
        installed: &str,
    ) -> InstallReload {
        let generation = {
            let _reload = self
                .settings_reload_lock
                .lock()
                .recover_poison("LanguageCoordinator::prepare_install_reload(reload)");
            self.prune_compiled_queries();
            // Before the generation: a load that captures the new one must
            // find the new search paths.
            self.config_store.update_from_settings(settings);
            let _registration = self
                .registration_lock
                .lock()
                .recover_poison("LanguageCoordinator::prepare_install_reload(generation)");
            1 + self
                .load_generation
                .fetch_add(1, std::sync::atomic::Ordering::Release)
        };

        let live = self.current_languages();
        let scratch = self.scratch_sharing_caches();
        let mut results = scratch.load_settings_by_language(settings);
        results.extend(scratch.load_on_demand(live.keys()));
        let derived = scratch
            .derived_languages
            .read()
            .recover_poison("LanguageCoordinator::prepare_install_reload(derived)")
            .clone();
        let on_disk = scratch.current_languages();
        // The grammar in use stays (see `improves`), so what loading the other
        // one had to say would only mislead.
        let kept_grammar = live
            .get(installed)
            .zip(on_disk.get(installed))
            .is_some_and(|(live, loaded)| live.language != loaded.language);
        let changed: Vec<_> = on_disk
            .into_iter()
            .filter(|(language_id, loaded)| {
                live.get(language_id)
                    .is_none_or(|live| loaded.improves(live))
            })
            .map(|(language_id, loaded)| ChangedLanguage {
                derived: derived.contains(&language_id),
                language_id,
                loaded,
            })
            .collect();
        // Not of the unchanged languages, also where a query still cannot be
        // loaded: it was reported before, every install would report it again,
        // and a configuration push reloads and reports for as long as files
        // have problems (`load_problems`).
        let mut events: Vec<_> = results
            .into_iter()
            .filter(|(language_id, _)| {
                language_id == installed && !kept_grammar
                    || changed
                        .iter()
                        .any(|changed| changed.language_id == *language_id)
            })
            .flat_map(|(_, result)| result.events)
            .collect();
        if kept_grammar {
            events.push(LanguageEvent::log(
                LanguageLogLevel::Warning,
                format!(
                    "Another parser for {} is in use, and it stays until the configuration \
                     is reloaded",
                    escape_terminal_controls(installed)
                ),
            ));
        }
        InstallReload {
            generation,
            changed,
            events,
        }
    }

    /// Put the changed languages in place, each query by a single replacement
    /// and before its parser, so that a reader finds the old or the new one.
    pub(crate) fn publish_install_reload(&self, reload: InstallReload) {
        let _registration = self
            .registration_lock
            .lock()
            .recover_poison("LanguageCoordinator::publish_install_reload");
        if self
            .load_generation
            .load(std::sync::atomic::Ordering::Acquire)
            != reload.generation
        {
            // The server does not get here, because one lock serializes its
            // settings loads and installs, but this type does not know that.
            return;
        }
        for ChangedLanguage {
            language_id,
            loaded,
            derived,
        } in reload.changed
        {
            // Read again: a document may have loaded it in the meantime.
            let live = self
                .has_current_parser_registration(&language_id)
                .then(|| self.registered_language(&language_id))
                .flatten();
            match &live {
                Some(live) if !loaded.improves(live) => continue,
                Some(_) => {}
                // Not in use, but a retired registration may have left some.
                None => self.query_store.remove_queries(&language_id),
            }
            for (kind, query) in QueryKind::ALL.into_iter().zip(loaded.queries) {
                if let Some(query) = query {
                    let old = self.query_store.get_query(kind, &language_id);
                    if live.is_some()
                        && kind == QueryKind::Injections
                        && old.is_none_or(|old| !Arc::ptr_eq(&old, &query))
                    {
                        self.injections_replaced_by_install
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                    self.query_store
                        .insert_query(kind, language_id.clone(), query);
                }
            }
            if live.is_some() {
                if let Some(mut registered) = self.reload_scoped_registrations.get_mut(&language_id)
                {
                    *registered = reload.generation;
                }
                continue;
            }
            if derived {
                self.derived_languages
                    .write()
                    .recover_poison("LanguageCoordinator::publish_install_reload(derived)")
                    .insert(language_id.clone());
            }
            self.register_configured_language(&language_id, loaded.language);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::{TempDir, tempdir};

    const LUA: &str = "lua";
    const MARKDOWN: &str = "markdown";

    /// A search path holding the parsers of `languages`, without any queries.
    /// Real libraries, because a grammar registered in memory never retires.
    /// `None` where these tests have to skip.
    fn search_path(languages: &[&str]) -> Option<TempDir> {
        for language in [LUA, MARKDOWN] {
            crate::install::test_parser(language)?;
        }
        let dir = tempdir().unwrap();
        for language in languages {
            add_parser(dir.path(), language);
        }
        Some(dir)
    }

    fn add_parser(base: &Path, language: &str) {
        let file = format!("parser/{language}.{}", std::env::consts::DLL_EXTENSION);
        fs::create_dir_all(base.join("parser")).unwrap();
        let parser = crate::install::test_parser(language).unwrap();
        fs::copy(parser, base.join(&file)).unwrap();
    }

    fn write_query(base: &Path, language: &str, kind: QueryKind, text: &str) {
        let dir = base.join("queries").join(language);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(kind.filename()), text).unwrap();
    }

    fn settings(bases: &[&TempDir]) -> WorkspaceSettings {
        WorkspaceSettings {
            search_paths: bases
                .iter()
                .map(|base| base.path().to_string_lossy().into_owned())
                .collect(),
            ..Default::default()
        }
    }

    fn started(settings: &WorkspaceSettings, languages: &[&str]) -> LanguageCoordinator {
        let coordinator = LanguageCoordinator::new();
        coordinator.load_settings(settings);
        for language in languages {
            assert!(coordinator.ensure_language_loaded(language).success);
        }
        coordinator
    }

    fn reload(coordinator: &LanguageCoordinator, settings: &WorkspaceSettings, installed: &str) {
        let reload = coordinator.prepare_install_reload(settings, installed);
        coordinator.publish_install_reload(reload);
    }

    fn same(a: &Option<Arc<tree_sitter::Query>>, b: &Option<Arc<tree_sitter::Query>>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    #[test]
    fn a_loaded_language_is_there_at_every_step_of_another_ones_install() {
        let Some(base) = search_path(&[MARKDOWN]) else {
            return;
        };
        write_query(
            base.path(),
            MARKDOWN,
            QueryKind::Injections,
            "(code_fence_content) @injection.content",
        );
        let settings = settings(&[&base]);
        let coordinator = started(&settings, &[MARKDOWN]);
        let query = coordinator.injection_query(MARKDOWN);
        assert!(query.is_some());

        add_parser(base.path(), LUA);
        let reload = coordinator.prepare_install_reload(&settings, LUA);
        assert!(!reload.changes_languages(), "nothing about it changed");
        assert!(reload.events.is_empty(), "nor is it reported again");
        assert!(coordinator.has_parser_available(MARKDOWN), "while reading");
        assert!(same(&coordinator.injection_query(MARKDOWN), &query));

        coordinator.publish_install_reload(reload);
        assert!(coordinator.has_parser_available(MARKDOWN), "afterwards");
        assert!(same(&coordinator.injection_query(MARKDOWN), &query));
    }

    #[test]
    fn a_language_that_was_missing_can_be_loaded() {
        let Some(base) = search_path(&[]) else { return };
        let settings = settings(&[&base]);
        let coordinator = started(&settings, &[]);
        assert!(!coordinator.ensure_language_loaded(LUA).success);

        add_parser(base.path(), LUA);
        reload(&coordinator, &settings, LUA);

        assert!(coordinator.ensure_language_loaded(LUA).success);
    }

    #[test]
    fn a_dependent_gets_the_new_queries_of_its_parent() {
        let Some(base) = search_path(&[LUA, MARKDOWN]) else {
            return;
        };
        let highlights = QueryKind::Highlights;
        write_query(base.path(), LUA, highlights, "; inherits: parent\n");
        write_query(base.path(), "parent", highlights, "(identifier) @old\n");
        write_query(base.path(), MARKDOWN, highlights, "(document) @doc\n");
        let settings = settings(&[&base]);
        let coordinator = started(&settings, &[LUA, MARKDOWN]);
        let unrelated = coordinator.highlight_query(MARKDOWN);

        write_query(base.path(), "parent", highlights, "(identifier) @new\n");
        let reload = coordinator.prepare_install_reload(&settings, "parent");
        assert!(coordinator.has_parser_available(LUA));
        assert_eq!(
            coordinator.highlight_query(LUA).unwrap().capture_names(),
            ["old"],
            "the old query answers until the new one is published"
        );
        coordinator.publish_install_reload(reload);

        assert_eq!(
            coordinator.highlight_query(LUA).unwrap().capture_names(),
            ["new"]
        );
        assert!(same(&coordinator.highlight_query(MARKDOWN), &unrelated));
    }

    /// An install does not parse the open documents again, so the reload that
    /// does must not be skipped because the disk has nothing new.
    #[test]
    fn replaced_injections_are_left_for_the_next_configuration_reload() {
        let Some(base) = search_path(&[LUA]) else {
            return;
        };
        let injections = QueryKind::Injections;
        write_query(base.path(), LUA, injections, "(comment) @injection.content");
        let settings = settings(&[&base]);
        let coordinator = started(&settings, &[LUA]);
        reload(&coordinator, &settings, MARKDOWN);
        assert!(!coordinator.reload_would_change_languages(&settings));

        // A refresh of the tokens is all that highlights need.
        let highlights = QueryKind::Highlights;
        write_query(base.path(), LUA, highlights, "(identifier) @new");
        reload(&coordinator, &settings, MARKDOWN);
        assert!(!coordinator.reload_would_change_languages(&settings));

        write_query(base.path(), LUA, injections, "(string) @injection.content");
        reload(&coordinator, &settings, MARKDOWN);
        assert!(coordinator.reload_would_change_languages(&settings));

        coordinator.load_settings(&settings);
        assert!(coordinator.ensure_language_loaded(LUA).success);
        assert!(!coordinator.reload_would_change_languages(&settings));
    }

    /// A parent that was missing made the whole query fail; its install
    /// repairs the language that is already loaded.
    #[test]
    fn an_installed_parent_repairs_a_loaded_language() {
        let Some(base) = search_path(&[LUA]) else {
            return;
        };
        let highlights = QueryKind::Highlights;
        write_query(base.path(), LUA, highlights, "; inherits: parent\n");
        let settings = settings(&[&base]);
        let coordinator = started(&settings, &[LUA]);
        assert!(coordinator.highlight_query(LUA).is_none());

        write_query(base.path(), "parent", highlights, "(identifier) @new\n");
        reload(&coordinator, &settings, "parent");

        assert!(coordinator.highlight_query(LUA).is_some());
    }

    /// Another install may be half way through replacing the files.
    #[test]
    fn a_query_that_cannot_be_read_now_keeps_answering() {
        let Some(base) = search_path(&[LUA]) else {
            return;
        };
        let highlights = QueryKind::Highlights;
        write_query(base.path(), LUA, highlights, "(identifier) @old\n");
        let settings = settings(&[&base]);
        let coordinator = started(&settings, &[LUA]);
        let query = coordinator.highlight_query(LUA);

        fs::remove_dir_all(base.path().join("queries/lua")).unwrap();
        write_query(
            base.path(),
            LUA,
            QueryKind::Injections,
            "(comment) @injection.content",
        );
        reload(&coordinator, &settings, "other");

        assert!(same(&coordinator.highlight_query(LUA), &query));
        assert!(coordinator.injection_query(LUA).is_some(), "added");
    }

    /// The trees of the open documents and the live queries belong to the
    /// grammar that is loaded; new queries must not meet it.
    #[test]
    fn a_loaded_grammar_and_its_queries_stay_together() {
        let Some(earlier) = search_path(&[]) else {
            return;
        };
        let Some(later) = search_path(&[LUA]) else {
            return;
        };
        let highlights = QueryKind::Highlights;
        write_query(later.path(), LUA, highlights, "(identifier) @old\n");
        let settings = settings(&[&earlier, &later]);
        let coordinator = started(&settings, &[LUA]);
        let grammar = coordinator.language_registry.get(LUA);
        let query = coordinator.highlight_query(LUA);

        add_parser(earlier.path(), LUA);
        write_query(earlier.path(), LUA, highlights, "(identifier) @new\n");
        let reload = coordinator.prepare_install_reload(&settings, LUA);
        let events = format!("{:?}", reload.events);
        assert!(events.contains("stays until"), "{events}");
        assert!(!events.contains("Dynamically loaded"), "{events}");
        coordinator.publish_install_reload(reload);

        assert_eq!(coordinator.language_registry.get(LUA), grammar);
        assert!(same(&coordinator.highlight_query(LUA), &query));
    }

    #[test]
    fn an_added_search_path_does_not_win_over_an_earlier_one() {
        let Some(own) = search_path(&[LUA]) else {
            return;
        };
        let Some(data) = search_path(&[LUA, MARKDOWN]) else {
            return;
        };
        let highlights = QueryKind::Highlights;
        write_query(own.path(), LUA, highlights, "(identifier) @own\n");
        write_query(data.path(), LUA, highlights, "(identifier) @data\n");
        let coordinator = started(&settings(&[&own]), &[LUA]);
        assert!(!coordinator.ensure_language_loaded(MARKDOWN).success);
        let grammar = coordinator.language_registry.get(LUA);

        reload(&coordinator, &settings(&[&own, &data]), MARKDOWN);

        assert_eq!(coordinator.language_registry.get(LUA), grammar);
        assert_eq!(
            coordinator.highlight_query(LUA).unwrap().capture_names(),
            ["own"]
        );
        assert!(coordinator.ensure_language_loaded(MARKDOWN).success);
    }

    #[test]
    fn a_broken_configured_parser_is_not_replaced_from_the_search_paths() {
        let Some(base) = search_path(&[LUA]) else {
            return;
        };
        let mut settings = settings(&[&base]);
        settings.languages.insert(
            LUA.into(),
            LanguageSettings {
                parser: Some("/definitely/missing/parser.so".into()),
                ..Default::default()
            },
        );
        let coordinator = started(&settings, &[]);
        assert!(!coordinator.ensure_language_loaded(LUA).success);

        let reload = coordinator.prepare_install_reload(&settings, MARKDOWN);
        assert!(reload.events.is_empty(), "the settings load reported it");
        assert!(!coordinator.ensure_language_loaded(LUA).success);
        coordinator.publish_install_reload(reload);
        assert!(!coordinator.ensure_language_loaded(LUA).success);
    }

    #[test]
    fn configured_and_derived_languages_that_waited_for_the_install_load() {
        let Some(base) = search_path(&[]) else { return };
        let mut settings = settings(&[&base]);
        settings
            .languages
            .insert(LUA.into(), LanguageSettings::default());
        settings.languages.insert(
            "dialect".into(),
            LanguageSettings {
                base: Some(LUA.into()),
                ..Default::default()
            },
        );
        let coordinator = started(&settings, &[]);
        assert!(!coordinator.has_parser_available(LUA));
        assert!(!coordinator.has_parser_available("dialect"));

        add_parser(base.path(), LUA);
        reload(&coordinator, &settings, LUA);

        assert!(coordinator.has_parser_available(LUA));
        assert!(coordinator.has_parser_available("dialect"));

        // A settings load without the derived language has to remove it.
        settings.languages.remove("dialect");
        coordinator.load_settings(&settings);
        assert!(!coordinator.language_registry.contains("dialect"));
    }

    /// Whoever finds the parser parses, and looks for injections then.
    #[test]
    fn an_installed_language_gets_its_queries_before_its_parser() {
        let Some(base) = search_path(&[]) else { return };
        let mut settings = settings(&[&base]);
        settings
            .languages
            .insert(LUA.into(), LanguageSettings::default());
        settings.languages.insert(
            "dialect".into(),
            LanguageSettings {
                base: Some(LUA.into()),
                ..Default::default()
            },
        );
        let coordinator = started(&settings, &[]);
        add_parser(base.path(), LUA);
        write_query(
            base.path(),
            LUA,
            QueryKind::Injections,
            "(comment) @injection.content",
        );
        let reload = coordinator.prepare_install_reload(&settings, LUA);

        std::thread::scope(|scope| {
            // Publishing the derived language stops here, short of its parser.
            let derived = coordinator.derived_languages.read().unwrap();
            let publishing = scope.spawn(|| coordinator.publish_install_reload(reload));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while coordinator.injection_query("dialect").is_none() {
                let late = std::time::Instant::now() > deadline;
                if late || publishing.is_finished() {
                    drop(derived);
                    panic!("the queries did not come first");
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert!(!coordinator.has_parser_available("dialect"));
        });

        assert!(coordinator.has_parser_available("dialect"));
    }

    /// A load that began before the install may have read the old files.
    #[test]
    fn a_load_from_before_the_install_is_refused() {
        let Some(base) = search_path(&[]) else { return };
        let settings = settings(&[&base]);
        let coordinator = started(&settings, &[]);
        let before = coordinator.load_generation();

        reload(&coordinator, &settings, MARKDOWN);

        assert!(!coordinator.publish_dynamic_language(
            LUA,
            tree_sitter_rust::LANGUAGE.into(),
            before,
            || {}
        ));
        assert!(!coordinator.has_parser_available(LUA));
    }

    /// Load `LUA`, and call `then` when it is published but not yet returned.
    async fn load_and_then(
        coordinator: LanguageCoordinator,
        then: impl FnOnce(&LanguageCoordinator),
    ) -> LanguageLoadResult {
        let coordinator = Arc::new(coordinator);
        let mut load = std::pin::pin!(coordinator.ensure_language_loaded_async(LUA));
        {
            // The load starts with this poll and cannot publish during it.
            let _publishing = coordinator.registration_lock.lock().unwrap();
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(load.as_mut().poll(&mut context).is_pending());
        }
        // It returns only when it is polled again.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !coordinator.has_parser_available(LUA) {
            assert!(std::time::Instant::now() < deadline, "the load never ended");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        then(&coordinator);
        load.await
    }

    /// A load's messages are reported once. A skipped pattern in a query file
    /// must not go unnoticed because an install came just after the load.
    #[tokio::test]
    async fn a_load_just_before_the_install_keeps_its_messages() {
        let Some(base) = search_path(&[LUA]) else {
            return;
        };
        let settings = settings(&[&base]);
        let result = load_and_then(started(&settings, &[]), |coordinator| {
            reload(coordinator, &settings, MARKDOWN);
        })
        .await;
        assert!(result.success);
        assert!(!result.events.is_empty());
    }

    /// Unless the install replaced the queries they are about.
    #[tokio::test]
    async fn a_load_just_before_the_install_repairs_it_loses_its_messages() {
        let Some(base) = search_path(&[LUA]) else {
            return;
        };
        let highlights = QueryKind::Highlights;
        write_query(base.path(), LUA, highlights, "; inherits: parent\n");
        let settings = settings(&[&base]);
        let result = load_and_then(started(&settings, &[]), |coordinator| {
            write_query(base.path(), "parent", highlights, "(identifier) @new\n");
            reload(coordinator, &settings, "parent");
        })
        .await;
        assert!(result.success);
        assert!(result.events.is_empty(), "{:?}", result.events);
    }

    /// They may be about files that a settings load has read again since.
    #[tokio::test]
    async fn a_load_just_before_a_settings_load_loses_its_messages() {
        let Some(base) = search_path(&[LUA]) else {
            return;
        };
        let mut settings = settings(&[&base]);
        let coordinator = started(&settings, &[]);
        settings
            .languages
            .insert(LUA.into(), LanguageSettings::default());
        let result = load_and_then(coordinator, |coordinator| {
            coordinator.load_settings(&settings);
        })
        .await;
        assert!(result.success);
        assert!(result.events.is_empty());
    }

    /// A settings load retires what was loaded on demand. An install must not
    /// bring that back with what the registration held before.
    #[test]
    fn a_retired_language_stays_retired() {
        let Some(base) = search_path(&[LUA]) else {
            return;
        };
        let highlights = QueryKind::Highlights;
        write_query(base.path(), LUA, highlights, "(identifier) @old\n");
        let settings = settings(&[&base]);
        let coordinator = started(&settings, &[LUA]);
        coordinator.load_settings(&settings);
        assert!(!coordinator.has_parser_available(LUA));

        write_query(base.path(), LUA, highlights, "(identifier) @new\n");
        reload(&coordinator, &settings, MARKDOWN);

        assert!(!coordinator.has_parser_available(LUA));
    }

    /// A settings load that ran after the reading knows better.
    #[test]
    fn a_reload_prepared_before_a_settings_load_publishes_nothing() {
        let Some(base) = search_path(&[LUA]) else {
            return;
        };
        let highlights = QueryKind::Highlights;
        write_query(base.path(), LUA, highlights, "(identifier) @old\n");
        let settings = settings(&[&base]);
        let coordinator = started(&settings, &[LUA]);
        write_query(base.path(), LUA, highlights, "(identifier) @new\n");
        let reload = coordinator.prepare_install_reload(&settings, LUA);
        assert!(reload.changes_languages());

        coordinator.load_settings(&settings);
        coordinator.publish_install_reload(reload);

        assert!(!coordinator.has_parser_available(LUA));
    }
}
