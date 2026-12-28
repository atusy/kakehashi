mod block_grammar;
pub(crate) mod config_store;
pub(crate) mod coordinator;
pub(crate) mod events;
pub(crate) mod heuristic;
pub mod injection;
pub(crate) mod loader;
pub(crate) mod node_tracker;
pub(crate) mod parser_pool;
pub(crate) mod predicate_accessor;
#[cfg(test)]
pub(crate) mod query_assets;
pub(crate) mod query_directives;
pub(crate) mod query_exec;
pub(crate) mod query_loader;
pub(crate) mod query_modeline;
pub(crate) mod query_pattern_splitter;
pub(crate) mod query_predicates;
pub(crate) mod query_store;
pub(crate) mod registry;

pub(crate) use block_grammar::BlockGrammar;
pub(crate) use coordinator::LanguageCoordinator;
pub(crate) use events::{LanguageEvent, LanguageLogLevel};
pub(crate) use parser_pool::DocumentParserPool;
pub(crate) use query_predicates::filter_captures;

// Re-export injection types for semantic tokens
pub(crate) use injection::InjectionResolver;

// Re-export node identity tracker
pub(crate) use node_tracker::NodeTracker;
