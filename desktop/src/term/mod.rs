//! The terminal panel's machinery: the owner's shell in a Muqun Gateway
//! (`gateway_pty.rs`), libghostty-vt as the emulator (`engine.rs`) on its own
//! thread (`session.rs`), and the frame the UI draws (`grid.rs`).

pub mod engine;
pub mod gateway_pty;
#[cfg(all(test, unix))]
pub(crate) mod gateway_tests;
pub mod grid;
pub mod input;
pub mod kept_tabs;
pub mod legacy;
pub mod link;
pub mod session;
