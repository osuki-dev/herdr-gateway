//! The terminal panel's machinery: a pty running the owner's shell
//! (`platform/pty.rs`), libghostty-vt as the emulator (`engine.rs`) on its own
//! thread (`session.rs`), and the frame the UI draws (`grid.rs`).

pub mod daemon;
pub mod engine;
pub mod gateway_pty;
#[cfg(all(test, unix))]
mod gateway_tests;
pub mod grid;
pub mod input;
pub mod kept_tabs;
pub mod link;
pub mod session;
