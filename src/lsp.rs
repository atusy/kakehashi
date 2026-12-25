pub mod auto_install;
mod bridge;
mod cache;
mod client;
mod debounced_diagnostics;
mod diagnostic_cache;
mod diagnostic_order;
pub(crate) mod in_progress_set;
mod settings_manager;
mod synthetic_diagnostics;
mod text_sync;
mod wire_repair;

mod aggregation;
mod ingress_order;
mod lsp_impl;
mod progress;
mod protocol_response_patch;
mod request_id;
mod semantic_request_tracker;
mod settings;

pub use bridge::LanguageServerPool;
pub use ingress_order::IngressOrderGate;
pub(crate) use ingress_order::{
    current_writer_ticket, mark_current_edit_applied, reclaim_current_writer_sequence,
};
pub use lsp_impl::Kakehashi;
pub use protocol_response_patch::ProtocolResponsePatch;
pub(crate) use request_id::current_upstream_id;
pub use request_id::{CancelForwarder, RequestIdCapture};
pub(crate) use settings::{
    SettingsEvent, SettingsEventKind, SettingsSource, load_settings,
    load_settings_with_client_layers,
};
pub use wire_repair::repair_inbound_frames;
