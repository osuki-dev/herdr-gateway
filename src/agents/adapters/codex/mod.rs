//! Shared-daemon adapter. Codex 0.163.0 is the oldest accepted app-server.
mod account_limits;
mod async_questions;
mod budget;
pub(crate) mod child_usage;
pub mod client;
pub(crate) mod daemon;
mod driver;
pub(crate) use super::inbox;
#[cfg(test)]
pub(crate) use driver::local_runtime;
mod input;
mod items;
mod launch;
pub mod mapper;
mod mcp;
pub(crate) mod native_sessions;
mod presentation;
pub(crate) mod process_tree;
pub(crate) mod rollout;
pub(crate) mod rollout_projection;
pub(crate) mod rollout_tail;
pub(crate) mod usage;

pub use client::{CodexClient, CodexEvent, CodexEvents};
pub use driver::CodexDriver;

pub const KIND: &str = "codex";
/// Oldest Codex app-server this Gateway will drive. Newer releases stay connected.
pub const VERSION: &str = "0.163.0";
const MINIMUM_VERSION: (u64, u64, u64) = (0, 163, 0);

/// Whether `user_agent` names Codex 0.163.0 or anything newer.
pub(crate) fn accepts_server_version(user_agent: &str) -> bool {
    user_agent
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .filter_map(numeric_version)
        .any(|version| version >= MINIMUM_VERSION)
}

fn numeric_version(token: &str) -> Option<(u64, u64, u64)> {
    let mut parts = token.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}
pub(crate) const MAX_REASONING_PARTS: usize = 512;

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
pub(crate) use driver::presentation_tests::title_fixture;
