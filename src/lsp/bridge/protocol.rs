//! LSP protocol types and transformations for bridge communication.
//!
//! This module provides types for virtual document URIs and message
//! transformation between host and virtual document coordinates.
//!
//! ## Module Structure
//!
//! - `client_capabilities` - Baseline client capabilities advertised downstream
//! - `command_routing` - Encode/decode the origin server in a bridged command name
//! - `jsonrpc` - JSON-RPC message types and error inspection
//! - `lifecycle` - Initialize/shutdown message builders
//! - `prepare` - `kakehashi/virtualDocument/prepare`: present a virtual document through a peer
//! - `request_id` - RequestId type for type-safe request ID handling
//! - `virtual_uri` - VirtualDocumentUri type for encoding injection region references
//! - `request` - Request builders for downstream language servers
//! - `response` - Response transformers for coordinate translation
//! - `translation` - Position/range translation between host and virtual coordinates
//! - `workspace_edit` - WorkspaceEdit virtual→host transformation

mod client_capabilities;
mod command_routing;
mod jsonrpc;
mod lifecycle;
mod line_prefixes;
#[cfg(test)]
mod nested_fence;
mod prepare;
mod region_replacement;
mod request;
mod request_id;
mod response;
mod routing;
mod translation;
mod virtual_uri;
mod workspace_edit;

// Re-export all public items for external use
pub(crate) use command_routing::{decode_command, encode_command};
pub(crate) use jsonrpc::{
    JsonRpcNotification, JsonRpcRequest, jsonrpc_error_summary, response_has_jsonrpc_error,
};
pub(crate) use lifecycle::*;
pub(crate) use line_prefixes::region_line_prefixes;
#[cfg(test)]
pub(crate) use prepare::AnswerOrigin;
pub(crate) use prepare::{
    Bias, EditMode, FormattingRefusal, PREPARE_METHOD, PREPARE_TIMEOUT, PrepareHostTextDocument,
    PrepareParams, PrepareResult, PrepareTextDocument, PreparedDocument, PreparedMap, Revocation,
    VirtualLayout, apply_prepare_result_at, next_presentation, parse_prepare_response,
};
#[cfg(test)]
pub(crate) use prepare::{CONVERSIONS, SegmentKind, apply_prepare_result, exact_reference};
pub(crate) use region_replacement::region_replacement;
pub(crate) use request::*;
pub(crate) use request_id::RequestId;
pub(crate) use response::*;
pub(crate) use routing::*;
pub(crate) use translation::*;
pub(crate) use virtual_uri::VirtualDocumentUri;
pub(crate) use workspace_edit::{
    RegionEditRefusal, place_text_edits_in_region, range_safe_in_region, region_host_end,
    rewritten_text_edits, strip_bridge_local_versions, text_edit_safe_in_region,
    text_edits_as_written, transform_workspace_edit_into_region, workspace_edit_has_effect,
};
