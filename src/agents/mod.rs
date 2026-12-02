#![allow(dead_code)] // the port and adapter surface for capabilities not yet routed

pub mod adapters;
pub mod approvals;
pub(crate) mod attachment_images;
pub(crate) mod auto_approve;
pub(crate) mod child_usage;
pub mod compose;
pub(crate) mod computer_context;
pub(crate) mod config_routes;
pub mod directories;
pub mod domain;
pub mod manager;
pub mod message_images;
pub mod ports;
pub(crate) mod preview_cache;
pub(crate) mod routes;
pub mod runtime;
pub(crate) mod session_defaults;
pub(crate) mod session_routes;
pub mod tasks;
pub mod use_cases;
pub(crate) mod ws_routes;

pub use domain::*;
pub use runtime::{
    AgentRuntime, AntigravityConfig, ClaudeConfig, CodexConfig, CopilotConfig, CursorConfig,
    DeepseekConfig, FxConfig, OpencodeConfig, PiConfig, QoderConfig, SessionOwnerMiss, T3Config,
};
