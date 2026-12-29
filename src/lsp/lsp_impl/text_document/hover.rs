//! Hover method for Kakehashi.
//!
//! Walks the resolved layer order (cross-layer-aggregation): the virt layer
//! bridges the injection region under the cursor, the host layer
//! (host-document-bridge) bridges the host document itself with the real URI
//! and the response verbatim. The first layer producing a non-empty result
//! wins (`preferred`).

use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::{Hover, HoverParams, Position, Uri};

use super::super::Kakehashi;
use crate::lsp::aggregation::server::dispatch_preferred;
use crate::lsp::bridge::WireHover;
use crate::lsp::lsp_impl::bridge_context::parse_host_verbatim;

const METHOD: &str = "textDocument/hover";

impl Kakehashi {
    pub(crate) async fn hover_impl(&self, params: HoverParams) -> Result<Option<Hover>> {
        let raw_params = serde_json::to_value(&params).unwrap_or(serde_json::Value::Null);
        let lsp_uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let virt = self.hover_virt_layer(&lsp_uri, position);
        self.walk_layers(
            &lsp_uri,
            METHOD,
            METHOD,
            raw_params,
            virt,
            parse_host_hover,
            |_| true,
        )
        .await
    }

    /// Virt layer: bridge the injection region under the cursor.
    async fn hover_virt_layer(&self, lsp_uri: &Uri, position: Position) -> Result<Option<Hover>> {
        let Some(ctx) = self
            .resolve_bridge_contexts(lsp_uri, position, METHOD)
            .await
        else {
            return Ok(None);
        };

        let (cancel_rx, _cancel_guard) =
            self.subscribe_cancel(ctx.document.upstream_request_id.as_ref());

        let pool = self.bridge.pool_arc();
        let position = ctx.position;
        let result = dispatch_preferred(
            &ctx.document,
            pool.clone(),
            |t| async move {
                t.pool
                    .send_hover_request(
                        &t.server_name,
                        &t.server_config,
                        &t.uri,
                        position,
                        t.region_end(),
                        &t.injection_language,
                        &t.region_id,
                        t.offset,
                        &t.virtual_content,
                        t.upstream_id,
                    )
                    .await
            },
            |opt| opt.is_some(),
            cancel_rx,
        )
        .await;
        result.handle(&self.notifier(), "hover", None, Ok).await
    }
}

/// Host layer: the response keeps its coordinates, but its `contents` must
/// be decoded the way [`WireHover`] does, or a two-string array becomes one
/// `LanguageString`.
fn parse_host_hover(value: serde_json::Value) -> Option<Hover> {
    parse_host_verbatim::<WireHover>(value).map(|WireHover(hover)| hover)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::ls_types::{HoverContents, MarkedString};

    #[test]
    fn host_hover_keeps_two_string_array_and_range() {
        let hover = parse_host_hover(serde_json::json!({
            "contents": ["first", "second"],
            "range": {
                "start": { "line": 2, "character": 1 },
                "end": { "line": 2, "character": 4 }
            }
        }))
        .unwrap();

        assert_eq!(
            hover.contents,
            HoverContents::Array(vec![
                MarkedString::String("first".to_string()),
                MarkedString::String("second".to_string()),
            ])
        );
        let range = hover.range.unwrap();
        assert_eq!((range.start.line, range.start.character), (2, 1));
        assert_eq!((range.end.line, range.end.character), (2, 4));
    }
}
