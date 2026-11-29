//! Terminal business domain: workspaces, panes, multiplexers, and terminal I/O.

pub mod backend;
pub mod backend_startup;
pub(crate) mod codex_images;
pub mod command_catalog;
pub mod composer;
pub(crate) mod exit_marker;
pub mod factory;
pub(crate) mod history;
pub(crate) mod history_memory;
pub(crate) mod history_routes;
pub(crate) mod history_segments;
pub(crate) mod history_sqlite;
#[cfg(unix)]
pub(crate) mod kept;
pub(crate) mod lazygit;
pub mod login_env;
pub mod native;
pub(crate) mod pty_ws;
pub mod routes;
pub mod scrollback;
#[cfg(test)]
mod scrollback_replay;
pub(crate) mod shell_word;
pub mod shortcuts;
pub mod supervision;
