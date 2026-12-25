use std::collections::HashMap;
use tree_sitter::Parser;

use super::registry::LanguageRegistry;

/// Factory for creating Tree-sitter parsers with proper language configuration
pub struct ParserFactory {
    language_registry: LanguageRegistry,
}

impl ParserFactory {
    /// Create a new ParserFactory with a reference to the language registry
    pub fn new(language_registry: LanguageRegistry) -> Self {
        Self { language_registry }
    }

    /// Create a new parser for the specified language
    pub fn create_parser(&self, language_id: &str) -> Option<Parser> {
        self.language_registry.get(language_id).and_then(|lang| {
            let mut parser = Parser::new();
            // set_language can fail if the language version is incompatible
            parser.set_language(&lang).ok()?;
            Some(parser)
        })
    }
}

/// Per-document parser pool for efficient parser reuse
pub struct DocumentParserPool {
    /// Available parsers by language ID
    available: HashMap<String, Vec<(u64, Parser)>>,
    /// Factory for creating new parsers
    factory: ParserFactory,
    generation: u64,
    reload_depth: usize,
}

pub(crate) enum ParserCheckout {
    Acquired(Parser, u64),
    Reloading,
    Unavailable,
}

impl DocumentParserPool {
    /// Create a new parser pool with the given factory
    pub fn new(factory: ParserFactory) -> Self {
        Self {
            available: HashMap::new(),
            factory,
            generation: 0,
            reload_depth: 0,
        }
    }

    pub(crate) fn begin_reload(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.available.clear();
        self.reload_depth = self.reload_depth.saturating_add(1);
    }

    pub(crate) fn finish_reload(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.available.clear();
        self.reload_depth = self.reload_depth.saturating_sub(1);
    }

    /// Whether a settings reload or an install is swapping parsers and queries
    /// right now.
    /// Readers that combine a parser check with a query read must not trust
    /// the pair while this holds: the two can come from different generations.
    pub(crate) fn reload_in_progress(&self) -> bool {
        self.reload_depth != 0
    }

    pub(crate) fn acquire_versioned(&mut self, language_id: &str) -> ParserCheckout {
        if self.reload_depth != 0 {
            return ParserCheckout::Reloading;
        }
        let generation = self.generation;
        match self.acquire(language_id) {
            Some(parser) => ParserCheckout::Acquired(parser, generation),
            None => ParserCheckout::Unavailable,
        }
    }

    pub(crate) fn release_versioned(
        &mut self,
        language_id: String,
        parser: Parser,
        generation: u64,
    ) -> Result<(), String> {
        if generation == self.generation {
            self.available
                .entry(language_id)
                .or_default()
                .push((generation, parser));
            Ok(())
        } else {
            Err(language_id)
        }
    }

    /// Acquire a parser for the specified language
    /// Returns from pool if available, otherwise creates new
    pub fn acquire(&mut self, language_id: &str) -> Option<Parser> {
        // Try to get from pool first
        if let Some(parsers) = self.available.get_mut(language_id) {
            while let Some((_, parser)) = parsers.pop() {
                if !self
                    .factory
                    .language_registry
                    .has_replaced(language_id, &parser)
                {
                    return Some(parser);
                }
            }
        }

        // Create new parser if not in pool
        self.factory.create_parser(language_id)
    }

    /// Release a parser back to the pool for reuse
    pub fn release(&mut self, language_id: String, parser: Parser) {
        self.available
            .entry(language_id)
            .or_default()
            .push((self.generation, parser));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl DocumentParserPool {
        fn pool_size(&self, language_id: &str) -> usize {
            self.available
                .get(language_id)
                .map(|v| v.len())
                .unwrap_or(0)
        }
    }

    fn create_test_language_registry() -> LanguageRegistry {
        let registry = LanguageRegistry::new();
        // Add test language (Rust) to the registry
        registry.register("rust".to_string(), tree_sitter_rust::LANGUAGE.into());
        registry
    }

    #[test]
    fn test_parser_factory_create_parser() {
        let language_registry = create_test_language_registry();
        let factory = ParserFactory::new(language_registry);

        // Should create parser for known language
        let parser = factory.create_parser("rust");
        assert!(parser.is_some());

        // Should return None for unknown language
        let parser = factory.create_parser("unknown");
        assert!(parser.is_none());
    }

    #[test]
    fn test_document_parser_pool_acquire_release() {
        let language_registry = create_test_language_registry();
        let factory = ParserFactory::new(language_registry);
        let mut pool = DocumentParserPool::new(factory);

        // First acquire should create new parser
        let parser1 = pool.acquire("rust");
        assert!(parser1.is_some());
        assert_eq!(pool.pool_size("rust"), 0);

        // Release parser to pool
        pool.release("rust".to_string(), parser1.unwrap());
        assert_eq!(pool.pool_size("rust"), 1);

        // Second acquire should get from pool
        let parser2 = pool.acquire("rust");
        assert!(parser2.is_some());
        assert_eq!(pool.pool_size("rust"), 0);
    }
}
