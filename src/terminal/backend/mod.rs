//! Backend-neutral terminal workspace boundary.
//!
//! HTTP handlers and application workflows speak the types in this module.
//! Herdr JSON-RPC and tmux format strings are outbound adapter details and must
//! not leak through this boundary.

mod herdr;
pub mod herdr_core;
mod keys;
mod model;
pub mod muqun_term;
mod process_identity;
mod registry;
mod tmux;
mod tmux_wire;

pub mod compat;

pub use herdr::HerdrBackend;
pub use herdr_core::HerdrCoreBackend;
pub use keys::KeyboardVocabulary;
#[cfg(test)]
pub use keys::NamedKey;
pub use model::version_at_least;
pub use model::{
    Agent, AgentStatus, BackendActivity, BackendActivityStream, BackendError, BackendFuture,
    BackendKind, BackendMetadata, CreateTab, CreateWorkspace, OutputFormat, OutputSource, Pane,
    PaneEnvVia, PaneId, PaneOutput, PaneRange, ReadPane, SendTextMode, SplitDirection, SplitPane,
    StartAgent, StartedAgent, Tab, TabId, TerminalBackend, Workspace, WorkspaceId, Worktree,
    WorktreePlacement, WorktreeRequest,
};
pub use muqun_term::MuqunTermBackend;
pub(crate) use process_identity::SUPPORTED as PROCESS_IDENTITY_SUPPORTED;
pub(crate) use process_identity::{descends_from, parent_of as process_parent};
pub use registry::BackendRegistry;
pub use tmux::{TmuxBackend, TMUX_PROGRAM};
pub use tmux_wire::TmuxWireIds;
