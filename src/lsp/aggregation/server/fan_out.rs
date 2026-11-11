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
    /// (`region_host_end(virtual_content, offset)`), derived at most ONCE per
    /// request no matter how many arms read it — deriving it is
    /// O(virtual_content), and only position-shaped senders need it, so
    /// non-position fan-outs (diagnostics, symbols, formatting, …) never pay
    /// for it.
    pub(crate) fn region_end(&self) -> tower_lsp_server::ls_types::Position {
        *self.region_end_cell.get_or_init(|| {
            crate::lsp::bridge::region_host_end(&self.virtual_content, &self.offset)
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
/// Each task result is wrapped in [`TaggedResult`] so fan-in strategies can
/// identify which server produced it.
#[must_use = "the JoinSet must be passed to a collection strategy"]
pub(crate) fn fan_out<T, F, Fut>(
    ctx: &DocumentRequestContext,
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
    let virtual_content = RequestText::new(
        ctx.resolved.virtual_content.as_str(),
        ctx.superseded.clone(),
    );
    // Line prefixes are read where the host's lines hold the region's text:
    // in the virtual document, not in the prepared one sent downstream, whose
    // lines the peer may have rewritten (a dedented block matches no host
    // line, and every prefix would go unknown).
    let region_text: Arc<str> = match &ctx.prepared {
        Some(map) => map.virtual_text().into(),
        None => virtual_content.text_arc(),
    };
    for config in selected {
        let server_name = config.server_name.clone();
        let task = FanOutTask {
            pool: Arc::clone(&pool),
            server_name: server_name.clone(),
            server_config: Arc::clone(&config.config),
            uri: ctx.uri.clone(),
            injection_language: ctx.resolved.injection_language.clone(),
            region_id: ctx.resolved.region.region_id.clone(),
            offset: {
                let offset = RegionOffset::with_per_line_offsets(
                    ctx.resolved.region.line_range.start,
                    ctx.resolved.line_column_offsets.clone(),
                )
                .with_host_text(
                    &ctx.host_text,
                    ctx.resolved.region.byte_range.clone(),
                    Arc::clone(&region_text),
                )
                .read_at(ctx.host_revision);
                match &ctx.prepared {
                    Some(map) => offset.with_prepared(std::sync::Arc::clone(map)),
                    None => offset,
                }
            },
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

    /// The offset a task gets for the region of `host_text` behind `> `
    /// whose content is sent downstream as `sent`.
    async fn task_offset(
        host_text: &str,
        sent: &str,
        prepared: Option<Arc<crate::lsp::bridge::PreparedMap>>,
    ) -> RegionOffset {
        let start = host_text.find("  a").unwrap();
        let end = host_text.rfind("> ```").unwrap() + "> ".len();
        let ctx = DocumentRequestContext {
            superseded: crate::cancel::CancelToken::default(),
            prepared,
            host_revision: None,
            uri: url::Url::parse("file:///test.md").unwrap(),
            resolved: crate::language::injection::ResolvedInjection {
                region: crate::language::injection::CacheableInjectionRegion {
                    language: "lua".to_string(),
                    byte_range: start..end,
                    line_range: 1..3,
                    start_column: 2,
                    region_id: "region-0".to_string(),
                    content_hash: 0,
                },
                injection_language: "lua".to_string(),
                virtual_content: sent.to_string(),
                line_column_offsets: vec![2, 2, 0],
                contiguous: true,
                gaps: Default::default(),
            },
            host_text: host_text.into(),
            region_end: None,
            configs: Vec::new(),
            upstream_request_id: None,
            priorities: vec!["*".to_string()],
            strategy: crate::config::settings::AggregationStrategy::Preferred,
            max_fan_out: None,
            client_progress_token: None,
        };
        let mut join_set = fan_out(
            &ctx,
            Arc::new(LanguageServerPool::new()),
            |task| async move { Ok(task.offset) },
            &[make_config("alpha")],
            None,
        );
        let tagged = join_set.join_next().await.unwrap().unwrap();
        tagged.value.unwrap()
    }

    /// An edit adding a line at `position` of the document the server holds,
    /// placed in `host_text` through `offset`: the host text it leaves.
    fn place_an_added_line(
        host_text: &str,
        offset: &RegionOffset,
        virtual_content: &str,
        position: (u32, u32),
    ) -> Result<String, crate::lsp::bridge::RegionEditRefusal> {
        let host_uri =
            crate::lsp::lsp_impl::url_to_uri(&url::Url::parse("file:///test.md").unwrap()).unwrap();
        let virtual_uri = crate::lsp::bridge::VirtualDocumentUri::new(&host_uri, "lua", "region-0")
            .to_uri_string();
        let at = serde_json::json!({"line": position.0, "character": position.1});
        let mut edit: tower_lsp_server::ls_types::WorkspaceEdit =
            serde_json::from_value(serde_json::json!({ "changes": {
                virtual_uri.clone(): [{ "range": {"start": at, "end": at}, "newText": "\nc" }]
            } }))
            .unwrap();
        crate::lsp::bridge::transform_workspace_edit_into_region(
            &mut edit,
            &virtual_uri,
            &host_uri,
            offset,
            crate::lsp::bridge::region_host_end(virtual_content, offset),
        )?;
        Ok(crate::text::edit::apply_text_edits(
            host_text,
            &edit.changes.unwrap()[&host_uri],
        ))
    }

    /// A dedented block behind `> ` is sent as text no host line holds; its
    /// tasks still know the prefixes the host gives the region's lines, as
    /// those of a block sent as it is do, so a line added to it gets `> `
    /// (and, added to the dedented block, the indentation it had removed).
    #[tokio::test]
    async fn a_prepared_documents_tasks_know_the_hosts_line_prefixes() {
        use crate::lsp::bridge::{VirtualLayout, apply_prepare_result};
        let host_text = "> ```lua\n>   a\n>   b\n> ```\n";
        let virtual_content = "  a\n  b\n";
        let dedent = serde_json::from_value(serde_json::json!({"segments": [{
            "type": "content", "changes": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "newText": ""},
                {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}, "newText": ""}
            ]
        }]}))
        .unwrap();
        let prepared = apply_prepare_result(
            virtual_content,
            &VirtualLayout::single(virtual_content),
            Some(dedent),
        )
        .unwrap();
        assert_eq!(prepared.text, "a\nb\n");

        let as_is = task_offset(host_text, virtual_content, None).await;
        assert_eq!(
            place_an_added_line(host_text, &as_is, virtual_content, (1, 3)),
            Ok("> ```lua\n>   a\n>   b\n> c\n> ```\n".to_string())
        );
        let dedented =
            task_offset(host_text, &prepared.text, Some(Arc::clone(&prepared.map))).await;
        assert_eq!(
            place_an_added_line(host_text, &dedented, virtual_content, (1, 1)),
            Ok("> ```lua\n>   a\n>   b\n>   c\n> ```\n".to_string())
        );
    }
}
