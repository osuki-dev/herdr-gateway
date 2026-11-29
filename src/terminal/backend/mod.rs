//! Backend-neutral terminal workspace boundary.
//!
//! HTTP handlers and application workflows speak the types in this module.
//! herdr-core's JSON-RPC is an outbound adapter detail and must not leak
//! through this boundary.

pub mod herdr_core;
mod keys;
mod model;
mod process_identity;

pub mod compat;

pub use herdr_core::HerdrCoreBackend;
pub use keys::KeyboardVocabulary;
#[cfg(test)]
pub use keys::NamedKey;
pub use model::{
    Agent, AgentStatus, BackendActivity, BackendActivityStream, BackendError, BackendFuture,
    BackendKind, BackendMetadata, CreateTab, CreateWorkspace, OutputFormat, OutputSource, Pane,
    PaneId, PaneOutput, ReadPane, SendTextMode, SplitDirection, SplitPane, Tab, TabId,
    TerminalBackend, Workspace, WorkspaceId,
};
pub(crate) use process_identity::SUPPORTED as PROCESS_IDENTITY_SUPPORTED;
pub(crate) use process_identity::{descends_from, parent_of as process_parent};
