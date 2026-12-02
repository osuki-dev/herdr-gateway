pub(crate) mod account_limits;
pub mod auth;
pub(crate) mod catalog;
pub(crate) mod child_usage;
pub mod client;
pub mod driver;
pub mod endpoint;
pub(crate) mod inbox;
pub mod mapper;
pub(crate) mod mcp;
mod metrics;
pub mod stream;

/// The agent kind DeepSeek Harness sessions are routed under.
pub const KIND: &str = "deepseek";

pub use driver::DeepseekDriver;
pub use endpoint::DeepseekEndpoint;
pub use stream::DeepseekStreamListener;
