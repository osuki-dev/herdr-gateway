//! Terminal backend construction: the built-in herdr-core for a session, its
//! endpoint rendering, and the adapter-facing error translation.

use axum::http::StatusCode;
use axum::response::Json;
use serde_json::Value;

use crate::backend::{BackendError, HerdrCoreBackend, TerminalBackend};
use crate::{api_error, SessionConfig};

/// The label a new herdr-core session is given.
pub(crate) const DEFAULT_BACKEND_LABEL: &str = "Herdr Core";

/// How a session's endpoint reads in `backend list`-style output: the
/// configured socket, or the gateway-managed one when none is.
pub(crate) fn backend_endpoint(session: &SessionConfig) -> String {
    if session.socket_path.is_empty() {
        String::from("built-in herdr-core")
    } else {
        session.socket_path.clone()
    }
}

/// The only call site that turns a session into a live backend.
///
/// On a build without an embedded herdr-core (a target herdr-core has no
/// release for), the backend has no socket and every call answers
/// [`BackendError::Unavailable`]; the reason is logged once at startup
/// (`kept::supervise`).
pub(crate) fn terminal_backend(session: &SessionConfig) -> Box<dyn TerminalBackend> {
    #[cfg(test)]
    if let Some(fake) = crate::test_support::fake_terminal(&session.socket_path) {
        return fake;
    }
    if !crate::backend::herdr_core::server::EMBEDDED {
        return Box::new(HerdrCoreBackend::new(None));
    }
    Box::new(HerdrCoreBackend::for_session(&session.socket_path))
}

/// The status, wire code and caller-safe message a backend error answers
/// with. Every message but [`BackendError::KeyUnsupported`]'s is fixed text:
/// adapter diagnostics may name a local socket, and those stay
/// in the host log (see [`backend_api_error`]).
pub(crate) fn backend_api_parts(error: &BackendError) -> (StatusCode, &'static str, &str) {
    match error {
        // The one backend error whose message is written for the caller: it
        // names the key the caller sent. Nothing in it is local to this host.
        BackendError::KeyUnsupported(message) => {
            (StatusCode::BAD_REQUEST, "key_unsupported", message)
        }
        BackendError::InvalidTarget(_) => (
            StatusCode::NOT_FOUND,
            "backend_target_not_found",
            "terminal target not found",
        ),
        // A build without herdr-core has no terminals at all: not an outage.
        BackendError::Unavailable if !crate::backend::herdr_core::server::EMBEDDED => (
            StatusCode::NOT_IMPLEMENTED,
            "terminals_unavailable",
            "terminals are not available on this build of Muqun Gateway",
        ),
        BackendError::Unavailable => (
            StatusCode::BAD_GATEWAY,
            "backend_unavailable",
            "terminal backend is unavailable",
        ),
        BackendError::Unsupported(_) => (
            StatusCode::NOT_IMPLEMENTED,
            "backend_unsupported",
            "this terminal backend does not support that operation",
        ),
        BackendError::InvalidResponse(_) | BackendError::Refused { .. } => (
            StatusCode::BAD_GATEWAY,
            "backend_error",
            "terminal backend request failed",
        ),
    }
}

pub(crate) fn backend_api_error(error: BackendError) -> (StatusCode, Json<Value>) {
    let (status, code, message) = backend_api_parts(&error);
    if !matches!(error, BackendError::KeyUnsupported(_)) {
        // Adapter diagnostics may name a local socket. Keep them
        // in the host log and return only a stable, non-sensitive API error.
        tracing::warn!("terminal backend request failed: {error}");
    }
    api_error(status, code, message)
}
