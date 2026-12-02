//! FX-specific ACP launch policy. The session lifecycle and reducer are shared.
use crate::agents::adapters::acp::session::{AcpDriver, AcpProvider, LaunchBypass};
use serde_json::Value;
pub struct FxProvider;
impl AcpProvider for FxProvider {
    const KIND: &'static str = "fx";
    const LABEL: &'static str = "FX";
    const ARGS: &'static [&'static str] = &["acp"];
    const LAUNCH_BYPASS: Option<LaunchBypass> = Some(LaunchBypass {
        before: &[],
        after: &[],
        env: &[("FX_PERMISSION_MODE", "full-access")],
    });
    const REQUIRE_MESSAGE_ID: bool = true;
    const MODEL_SELECTION: bool = true;
    const IDLE_RETIREMENT: bool = true;
    fn recovery_snapshot<'a>(
        binary: &'a str,
        directory: &'a str,
        id: &'a str,
        stop: &'a tokio_util::sync::CancellationToken,
    ) -> crate::agents::ports::agent::AgentFuture<
        'a,
        crate::agents::adapters::acp::recovery::NativeSnapshot,
    > {
        Box::pin(super::native_cli::recovery_snapshot(
            binary, directory, id, stop,
        ))
    }
    const SESSION_NOTICES: bool = true;
    fn session_store_fingerprint() -> Option<u64> {
        super::store::fingerprint()
    }
    fn global_catalog<'a>(
        binary: &'a str,
        directory: &'a str,
        stop: &'a tokio_util::sync::CancellationToken,
    ) -> crate::agents::ports::agent::AgentFuture<'a, crate::agents::domain::AgentCatalog> {
        Box::pin(super::native_cli::read_catalog(binary, directory, stop))
    }
    fn account_limits<'a>(
        binary: &'a str,
        directory: &'a str,
        stop: &'a tokio_util::sync::CancellationToken,
    ) -> crate::agents::ports::agent::AgentFuture<
        'a,
        crate::agents::domain::account_limits::AccountLimits,
    > {
        Box::pin(super::native_cli::read_account_limits(
            binary, directory, stop,
        ))
    }
    fn safe_error_message(error: &Value) -> Option<&'static str> {
        super::client::safe_error_message(error)
    }
}
pub type FxDriver = AcpDriver<FxProvider>;
