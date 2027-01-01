//! Fan-out infrastructure for concurrent bridge requests.
//!
//! [`fan_out()`] spawns one task per matching server and returns a `JoinSet`
//! for the caller to pass to a collection strategy.

use std::future::Future;
use std::io;
use std::sync::Arc;

use tokio::task::JoinSet;

use crate::config::settings::BridgeServerConfig;
use crate::lsp::bridge::LanguageServerPool;
use crate::lsp::bridge::Prepared;
use crate::lsp::bridge::RegionOffset;
use crate::lsp::bridge::RequestText;
use crate::lsp::bridge::ResolvedServerConfig;
use crate::lsp::bridge::UpstreamId;
use crate::lsp::lsp_impl::bridge_context::DocumentRequestContext;

use super::priority::PriorityEntry;

/// Per-server arguments produced by [`fan_out()`].
///
/// Each spawned task receives its own clone of the shared context fields
/// plus the server-specific name and config. Handlers pass this struct
/// into their pool `send_*_request` call.
pub(crate) struct FanOutTask {
    pub(crate) pool: Arc<LanguageServerPool>,
    pub(crate) server_name: String,
    pub(crate) server_config: Arc<BridgeServerConfig>,
    pub(crate) uri: url::Url,
    pub(crate) injection_language: String,
    pub(crate) region_id: String,
    pub(crate) offset: RegionOffset,
    pub(crate) virtual_content: RequestText,
    /// The region's own text, which `virtual_content` is unless a peer changed it.
    region_text: Arc<str>,
    /// Lazily derived end-of-content position, shared across every arm of one
    /// request (see [`FanOutTask::region_end`]).
    region_end_cell: std::sync::Arc<std::sync::OnceLock<tower_lsp_server::ls_types::Position>>,
    pub(crate) upstream_id: Option<UpstreamId>,
    /// Bridge-minted `workDoneToken` to hand this downstream so its `$/progress`
    /// routes to the request's aggregator (ls-bridge-client-progress); `None`
    /// when the request carries no client `workDoneToken`.
    pub(crate) client_progress_token: Option<tower_lsp_server::ls_types::NumberOrString>,
}

impl FanOutTask {
    /// The region's end-of-content in host coordinates
    /// (`region_host_end(region_text, offset)`), derived at most ONCE per
    /// request no matter how many arms read it — deriving it is
    /// O(virtual_content), and only position-shaped senders need it, so
    /// non-position fan-outs (diagnostics, symbols, formatting, …) never pay
    /// for it.
    pub(crate) fn region_end(&self) -> tower_lsp_server::ls_types::Position {
        *self.region_end_cell.get_or_init(|| {
            let offset = self.offset.clone().with_answer(None);
            crate::lsp::bridge::region_host_end(&self.region_text, &offset)
        })
    }
}

/// Result tagged with the originating server name.
///
/// Enables priority-aware fan-in strategies by preserving which server
/// produced each result. The `io::Result` is inside the tag so that
/// `JoinError` (panic) is the only outer error from the JoinSet.
pub(crate) struct TaggedResult<T> {
    pub(crate) server_name: String,
    pub(crate) value: io::Result<T>,
}

/// Select which servers to fan out to: the expanded priority entries are the
/// membership allowlist and spawn order (aggregation-priorities-wildcard).
///
/// Expansion ([`super::priority::expand_priorities`]) already filtered to
/// configured names, deduplicated, and applied `max_fan_out`
/// ([`super::priority::truncate_entries`]); this is a pure name → config
/// lookup in walk order.
pub(crate) fn select_servers(
    configs: &[ResolvedServerConfig],
    entries: &[PriorityEntry],
) -> Vec<ResolvedServerConfig> {
    // Build a map for O(1) lookup of configs by server name
    let config_map: std::collections::HashMap<&str, &ResolvedServerConfig> = configs
        .iter()
        .map(|c| (c.server_name.as_str(), c))
        .collect();

    entries
        .iter()
        .flat_map(|entry| match entry {
            PriorityEntry::Server(name) => std::slice::from_ref(name),
            PriorityEntry::Rest(names) => names.as_slice(),
        })
        .filter_map(|name| config_map.get(name.as_str()).map(|cfg| (*cfg).clone()))
        .collect()
}

/// Spawn one task per selected server, returning a `JoinSet` for collection.
///
/// `entries` is the expanded priority walk (see
/// [`super::priority::expand_priorities`]) — its flattened names are both the
/// membership allowlist and the spawn order. The caller supplies a closure
/// that receives a [`FanOutTask`] and returns the handler-specific future.
/// `prepared` is what the peer of the region made of it, if it has one.
/// Each task result is wrapped in [`TaggedResult`] so fan-in strategies can
/// identify which server produced it.
#[must_use = "the JoinSet must be passed to a collection strategy"]
pub(crate) fn fan_out<T, F, Fut>(
    ctx: &DocumentRequestContext,
    prepared: Option<Prepared>,
    pool: Arc<LanguageServerPool>,
    f: F,
    selected: &[ResolvedServerConfig],
    client_progress_tokens: Option<
        &std::collections::HashMap<String, tower_lsp_server::ls_types::NumberOrString>,
    >,
) -> JoinSet<TaggedResult<T>>
where
    T: Send + 'static,
    F: Fn(FanOutTask) -> Fut,
    Fut: Future<Output = io::Result<T>> + Send + 'static,
{
    let mut join_set = JoinSet::new();
    if selected.is_empty() {
        return join_set;
    }
    // One shared cell per request, seeded from the preamble's precheck
    // derivation when the producing path carried it — then no arm ever
    // re-derives; the lazy init remains for contexts built without one.
    let region_end_cell =
        std::sync::Arc::new(std::sync::OnceLock::<tower_lsp_server::ls_types::Position>::new());
    if let Some(region_end) = ctx.region_end {
        let _ = region_end_cell.set(region_end);
    }
    let region_text: Arc<str> = ctx.resolved.virtual_content.as_str().into();
    let virtual_content =
        RequestText::prepared(Arc::clone(&region_text), ctx.superseded.clone(), prepared);
    for config in selected {
        let server_name = config.server_name.clone();
        let task = FanOutTask {
            pool: Arc::clone(&pool),
            server_name: server_name.clone(),
            server_config: Arc::clone(&config.config),
            uri: ctx.uri.clone(),
            injection_language: ctx.resolved.injection_language.clone(),
            region_id: ctx.resolved.region.region_id.clone(),
            offset: RegionOffset::with_per_line_offsets(
                ctx.resolved.region.line_range.start,
                ctx.resolved.line_column_offsets.clone(),
            )
            .with_host_text(
                &ctx.host_text,
                ctx.resolved.region.byte_range.clone(),
                Arc::clone(&region_text),
            )
            .with_answer(virtual_content.answer().cloned()),
            region_text: Arc::clone(&region_text),
            virtual_content: virtual_content.clone(),
            region_end_cell: std::sync::Arc::clone(&region_end_cell),
            upstream_id: ctx.upstream_request_id.clone(),
            client_progress_token: client_progress_tokens
                .and_then(|m| m.get(&server_name).cloned()),
        };
        let fut = f(task);
        join_set.spawn(async move {
            TaggedResult {
                server_name,
                value: fut.await,
            }
        });
    }
    join_set
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_config(name: &str) -> ResolvedServerConfig {
        ResolvedServerConfig {
            server_name: name.to_string(),
            config: Arc::new(BridgeServerConfig {
                cmd: Some(vec![name.to_string()]),
                languages: None,
                initialization_options: None,
                workspace_markers: None,
                on_type_formatting_triggers: None,
                prefer_shared_instance: None,
                force_start: None,
                enabled: None,
                settings: None,
            }),
        }
    }

    fn names(configs: &[ResolvedServerConfig]) -> Vec<&str> {
        configs.iter().map(|c| c.server_name.as_str()).collect()
    }

    fn server(name: &str) -> PriorityEntry {
        PriorityEntry::Server(name.to_string())
    }

    fn rest(group: &[&str]) -> PriorityEntry {
        PriorityEntry::Rest(group.iter().map(|n| n.to_string()).collect())
    }

    #[test]
    fn select_servers_follows_entry_walk_order() {
        let configs = vec![
            make_config("alpha"),
            make_config("beta"),
            make_config("gamma"),
        ];
        let entries = vec![server("gamma"), rest(&["alpha", "beta"])];
        let result = select_servers(&configs, &entries);
        assert_eq!(names(&result), &["gamma", "alpha", "beta"]);
    }

    #[test]
    fn select_servers_is_an_allowlist() {
        // Entries without beta: beta must not be selected.
        let configs = vec![make_config("alpha"), make_config("beta")];
        let entries = vec![server("alpha")];
        let result = select_servers(&configs, &entries);
        assert_eq!(names(&result), &["alpha"]);
    }

    #[test]
    fn select_servers_empty_entries_selects_nothing() {
        // priorities = [] (kill switch) expands to no entries.
        let configs = vec![make_config("alpha")];
        let result = select_servers(&configs, &[]);
        assert!(result.is_empty());
    }

    #[test]
    fn select_servers_skips_names_without_config() {
        // Defensive: expansion guarantees configured names, but a stale name
        // must not panic the lookup.
        let configs = vec![make_config("alpha")];
        let entries = vec![server("ghost"), server("alpha")];
        let result = select_servers(&configs, &entries);
        assert_eq!(names(&result), &["alpha"]);
    }
}
