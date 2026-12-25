use dashmap::DashMap;
use std::sync::Arc;
use tree_sitter::Language;

/// Registry for managing loaded Tree-sitter languages
#[derive(Clone)]
pub(crate) struct LanguageRegistry {
    languages: Arc<DashMap<String, Language>>,
}

impl Default for LanguageRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageRegistry {
    pub(crate) fn new() -> Self {
        Self {
            languages: Arc::new(DashMap::new()),
        }
    }

    /// Register a language with the given ID
    pub(crate) fn register(&self, language_id: String, language: Language) {
        self.languages.insert(language_id, language);
    }

    /// Remove a language registration by ID.
    pub(crate) fn unregister(&self, language_id: &str) {
        self.languages.remove(language_id);
    }

    /// Get a language by ID
    pub(crate) fn get(&self, language_id: &str) -> Option<Language> {
        self.languages
            .get(language_id)
            .map(|entry| entry.value().clone())
    }

    /// Whether `parser` was made for a grammar that another one has replaced
    /// under `language_id` since. Caches keep parsers by that name.
    pub(crate) fn has_replaced(&self, language_id: &str, parser: &tree_sitter::Parser) -> bool {
        self.languages.get(language_id).is_some_and(|registered| {
            parser
                .language()
                .is_none_or(|language| *language != *registered)
        })
    }

    /// The IDs of every registered language.
    pub(crate) fn language_ids(&self) -> Vec<String> {
        self.languages
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Check if a language is registered
    pub(crate) fn contains(&self, language_id: &str) -> bool {
        self.languages.contains_key(language_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Helper to create a dummy language for testing
    fn dummy_language() -> Language {
        // Use tree-sitter-rust as a test language since it's commonly available
        tree_sitter_rust::LANGUAGE.into()
    }

    #[test]
    fn test_contains_when_loaded() {
        let registry = LanguageRegistry::new();
        registry.register("rust".to_string(), dummy_language());

        assert!(registry.contains("rust"));
    }

    #[test]
    fn test_contains_when_not_loaded() {
        let registry = LanguageRegistry::new();
        // Don't register anything

        assert!(!registry.contains("nonexistent"));
    }
}
