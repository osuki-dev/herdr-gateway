//! Kept terminals: herdr-core terminals a device keeps across disconnects,
//! and the gateway's supervision of the herdr-core server they live in.
//!
//! A kept terminal is made only on request (`/api/pty/ws` with
//! `persistent: true`, or `POST /api/pty/terminals`) and only when the
//! configuration has a herdr-core session; a socket that merely exists is no
//! reason to route anything through it. Each carries its owner's device id
//! (`muqun.owner`) and how it was made (`muqun.origin`): a device lists,
//! reattaches and counts only its own, at most [`MAX_KEPT_PER_DEVICE`] at a
//! time, and the terminals of a device whose pairing is revoked are ended by
//! the supervisor's next pass.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use axum::{
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{delete, get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::backend::herdr_core::{
    is_terminal_address, server, HcDisplay, HcTerminal, HerdrCoreBackend, NewTerminal,
    LABEL_ORIGIN, LABEL_OWNER, LABEL_PANE_TITLE,
};
use crate::backend::{BackendError, BackendKind};
use crate::{api_error, require_device, ApiResult, AppState, Config, SessionConfig};

pub(crate) const MAX_KEPT_PER_DEVICE: usize = 16;
/// Most scrollback lines a client may ask an attach to repaint.
pub(crate) const MAX_ATTACH_HISTORY: usize = 10_000;
pub(crate) const PATH: &str = "/api/pty/terminals";
const MAX_LABEL_CHARS: usize = 128;
const HEALTHY_INTERVAL: Duration = Duration::from_secs(15);
/// The longest wait between attempts while the server is down: the healthy
/// pass's own interval, so terminals come back within it.
const MAX_RETRY: Duration = HEALTHY_INTERVAL;
/// How often a failure that did not change is logged again.
const REPEAT_LOG: Duration = Duration::from_secs(60);

/// The origin of a kept terminal made without one: `/api/pty/ws` or
/// `POST /api/pty/terminals`.
pub(crate) const ORIGIN_PTY: &str = "pty";
pub(crate) const ORIGIN_API: &str = "api";
/// Default and most lines `GET .../output` reads above the screen.
const DEFAULT_OUTPUT_LINES: usize = 200;
const MAX_OUTPUT_LINES: usize = 5_000;

/// A creator's `origin` (`desktop`, `task`, ...), else `default`: 1-32 of
/// `a-z 0-9 _ . -`, starting with a letter or digit. Every local desktop
/// window shares the device id `local-desktop`; the origin is what tells
/// their terminals apart.
pub(crate) fn origin_or(requested: Option<&str>, default: &str) -> Result<String, KeptError> {
    match requested {
        None => Ok(default.to_owned()),
        Some(origin)
            if (1..=32).contains(&origin.len())
                && origin.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                && origin.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
                }) =>
        {
            Ok(origin.to_owned())
        }
        Some(_) => Err(KeptError::Invalid(
            "invalid_origin",
            "origin must be 1-32 of a-z 0-9 _ . - starting with a letter or digit",
        )),
    }
}

/// A trimmed, non-empty label of at most 128 characters without controls.
pub(crate) fn label_checked(label: Option<&str>) -> Result<Option<&str>, KeptError> {
    match label.map(str::trim).filter(|l| !l.is_empty()) {
        Some(l) if l.chars().count() > MAX_LABEL_CHARS || l.chars().any(char::is_control) => {
            Err(KeptError::Invalid(
                "invalid_label",
                "label must be at most 128 characters without control characters",
            ))
        }
        label => Ok(label),
    }
}

#[derive(Debug)]
pub(crate) enum KeptError {
    NotConfigured,
    Unavailable(String),
    /// A terminal server that is not this gateway's own holds the socket.
    Foreign(String),
    TooMany,
    NotFound,
    Invalid(&'static str, &'static str),
    Backend(BackendError),
}

impl KeptError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::NotConfigured => "herdr_core_not_configured",
            Self::Unavailable(_) | Self::Foreign(_) => "herdr_core_unavailable",
            Self::TooMany => "too_many_terminals",
            Self::NotFound => "terminal_not_found",
            Self::Invalid(code, _) => code,
            Self::Backend(_) => "backend_error",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::NotConfigured => "this gateway has no terminal service".to_owned(),
            Self::Unavailable(_) => "the terminal service is not running".to_owned(),
            Self::Foreign(_) => "another program is holding the terminal service".to_owned(),
            Self::TooMany => {
                format!("this device already keeps {MAX_KEPT_PER_DEVICE} terminals")
            }
            Self::NotFound => "no such terminal of this device".to_owned(),
            Self::Invalid(_, message) => (*message).to_owned(),
            Self::Backend(_) => "terminal request failed".to_owned(),
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::NotConfigured | Self::NotFound => StatusCode::NOT_FOUND,
            Self::Unavailable(_) | Self::Foreign(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::TooMany => StatusCode::TOO_MANY_REQUESTS,
            Self::Invalid(..) => StatusCode::BAD_REQUEST,
            Self::Backend(_) => StatusCode::BAD_GATEWAY,
        }
    }

    fn into_api(self) -> (StatusCode, Json<Value>) {
        if let Self::Backend(error) = &self {
            tracing::warn!("herdr-core: {error}");
        }
        api_error(self.status(), self.code(), &self.message())
    }
}

impl From<BackendError> for KeptError {
    fn from(error: BackendError) -> Self {
        match error {
            BackendError::InvalidTarget(_) => Self::NotFound,
            BackendError::Unavailable => Self::Unavailable("not reachable".to_owned()),
            other => Self::Backend(other),
        }
    }
}

/// The configured herdr-core session, if there is one.
pub(crate) fn session(config: &Config) -> Option<&SessionConfig> {
    config
        .sessions
        .iter()
        .find(|session| session.backend == BackendKind::HerdrCore)
}

// --- server health -----------------------------------------------------------

/// The supervisor's last verdict: the running version, or why it is down.
static HEALTH: Mutex<Option<Result<String, Down>>> = Mutex::new(None);

/// Why the terminal server is not usable.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Down {
    /// Another program's server holds the socket.
    Foreign,
    /// Down, failing to start or upgrade, of another protocol generation, or
    /// not checked yet.
    Other,
}

impl KeptError {
    fn down(&self) -> Down {
        match self {
            Self::Foreign(_) => Down::Foreign,
            _ => Down::Other,
        }
    }
}

/// Sort a start or upgrade failure into a [`KeptError`].
fn classify(error: anyhow::Error) -> KeptError {
    let detail = format!("{error:#}");
    if error.chain().any(|e| e.is::<server::ForeignServer>()) {
        KeptError::Foreign(detail)
    } else {
        KeptError::Unavailable(detail)
    }
}

fn set_health(health: Result<String, Down>) {
    *HEALTH.lock().unwrap_or_else(|e| e.into_inner()) = Some(health);
}

/// Whether kept terminals are usable: this build carries herdr-core, the
/// configuration has a herdr-core session, and its server is up.
pub(crate) fn ready(config: &Config) -> bool {
    server::EMBEDDED
        && session(config).is_some()
        && matches!(
            *HEALTH.lock().unwrap_or_else(|e| e.into_inner()),
            Some(Ok(_))
        )
}

/// `/api/meta`'s `kept_terminals`: whether this build carries herdr-core,
/// whether kept terminals work right now, and if not, why.
pub(crate) fn status(config: &Config) -> serde_json::Value {
    let health = HEALTH.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let reason = if !server::EMBEDDED || session(config).is_none() {
        Some("not_configured")
    } else {
        match &health {
            Some(Ok(_)) => None,
            Some(Err(Down::Foreign)) => Some("server_foreign"),
            _ => Some("server_down"),
        }
    };
    serde_json::json!({
        "supported": server::EMBEDDED,
        "available": reason.is_none(),
        "reason": reason,
    })
}

/// The herdr-core backend for the configured session, its server started (or
/// upgraded) first if it has to be.
pub(crate) async fn backend(config: &Config) -> Result<(HerdrCoreBackend, String), KeptError> {
    let session = session(config).ok_or(KeptError::NotConfigured)?;
    let socket = server::session_socket(&session.socket_path)
        .map_err(|error| KeptError::Unavailable(format!("{error:#}")))?;
    let root = server::binary_root().map_err(|error| KeptError::Unavailable(error.to_string()))?;
    server::ensure(socket.clone(), root)
        .await
        .map_err(classify)?;
    Ok((HerdrCoreBackend::new(Some(socket)), session.id.clone()))
}

/// Keep the configured herdr-core server running for as long as the gateway
/// runs: started, upgraded and checked every 15 s, retried with backoff when
/// it fails (and reported each time the reason changes), and each healthy
/// pass ends the terminals of revoked devices.
pub(crate) fn supervise(state: AppState) {
    if session(&state.config).is_none() {
        return;
    }
    if !server::EMBEDDED {
        tracing::error!(
            "the configuration has a herdr-core backend, but this build does not include herdr-core"
        );
        set_health(Err(Down::Other));
        return;
    }
    tokio::spawn(async move {
        let mut retry = Duration::from_secs(2);
        let mut last_error: Option<String> = None;
        let mut logged_at = tokio::time::Instant::now();
        loop {
            match backend(&state.config).await {
                Ok((backend, _)) => {
                    let version = backend
                        .hello()
                        .await
                        .map(|hello| hello.version)
                        .unwrap_or_default();
                    if last_error.take().is_some() {
                        tracing::info!("herdr-core {version} is running again");
                    }
                    set_health(Ok(version));
                    sweep_revoked(&state, &backend).await;
                    retry = Duration::from_secs(2);
                    tokio::time::sleep(HEALTHY_INTERVAL).await;
                }
                Err(error) => {
                    let message = error.message();
                    let logged = match &error {
                        KeptError::Unavailable(detail) | KeptError::Foreign(detail) => {
                            format!("herdr-core is unavailable: {detail}")
                        }
                        _ => message.clone(),
                    };
                    if last_error.as_deref() != Some(logged.as_str()) {
                        tracing::error!(
                            "{logged}; kept terminals and the herdr-core backend are \
                             unavailable until it recovers"
                        );
                        logged_at = tokio::time::Instant::now();
                    } else if logged_at.elapsed() >= REPEAT_LOG {
                        tracing::warn!("{logged}; still retrying every {}s", retry.as_secs());
                        logged_at = tokio::time::Instant::now();
                    }
                    set_health(Err(error.down()));
                    last_error = Some(logged);
                    tokio::time::sleep(retry).await;
                    retry = (retry * 2).min(MAX_RETRY);
                }
            }
        }
    });
}

/// End the kept terminals of devices no longer paired. The local desktop is
/// never revoked; terminals without an owner are not kept terminals.
pub(crate) async fn sweep_revoked(state: &AppState, backend: &HerdrCoreBackend) {
    let Ok(terminals) = backend.list_live_terminals(BTreeMap::new()).await else {
        return;
    };
    let revoked: Vec<HcTerminal> = {
        let Ok(devices) = state.devices.lock() else {
            return;
        };
        terminals
            .into_iter()
            .filter(|term| {
                term.owner().is_some_and(|owner| {
                    owner != crate::platform::local_client::DEVICE_ID
                        && !devices.iter().any(|device| device.id == owner)
                })
            })
            .collect()
    };
    for term in revoked {
        tracing::info!(
            "ending kept terminal {} of revoked device {}",
            term.address,
            term.owner().unwrap_or_default()
        );
        if let Err(error) = backend.kill_and_remove(&term.address).await {
            tracing::warn!("could not end kept terminal {}: {error}", term.address);
        }
    }
}

// --- kept terminals ------------------------------------------------------------

/// Serialises count-then-create so a device cannot race past its cap.
static CREATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) struct NewKept<'a> {
    pub(crate) cwd: &'a Path,
    /// The viewer's size, for a terminal a viewer attaches to at once.
    pub(crate) size: Option<(u16, u16)>,
    pub(crate) label: Option<&'a str>,
    pub(crate) display: Option<HcDisplay>,
}

pub(crate) async fn create(
    backend: &HerdrCoreBackend,
    device_id: &str,
    origin: &str,
    new: NewKept<'_>,
) -> Result<HcTerminal, KeptError> {
    let _serial = CREATE.lock().await;
    let mut labels = BTreeMap::from([(LABEL_OWNER.to_owned(), device_id.to_owned())]);
    if backend.list_live_terminals(labels.clone()).await?.len() >= MAX_KEPT_PER_DEVICE {
        return Err(KeptError::TooMany);
    }
    labels.insert(LABEL_ORIGIN.to_owned(), origin.to_owned());
    if let Some(label) = new.label {
        labels.insert(LABEL_PANE_TITLE.to_owned(), label.to_owned());
    }
    Ok(backend
        .run_terminal(NewTerminal {
            cwd: Some(new.cwd),
            cols: new.size.map(|(cols, _)| cols),
            rows: new.size.map(|(_, rows)| rows),
            labels,
            display: new.display,
            env: None,
        })
        .await?)
}

/// `terminal_id`, if it is a live kept terminal of `device_id`. Anything else
/// -- another device's, an unowned pane, a name or a remote address -- is not
/// found, so nobody learns what exists.
pub(crate) async fn owned(
    backend: &HerdrCoreBackend,
    device_id: &str,
    terminal_id: &str,
) -> Result<HcTerminal, KeptError> {
    if !is_terminal_address(terminal_id) {
        return Err(KeptError::NotFound);
    }
    let term = backend.get_terminal(terminal_id).await?;
    if term.is_live() && term.owner() == Some(device_id) {
        Ok(term)
    } else {
        Err(KeptError::NotFound)
    }
}

// --- HTTP ----------------------------------------------------------------------

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    router
        .route(PATH, get(list).post(create_route))
        .route("/api/pty/terminals/{terminal_id}", delete(kill_route))
        .route("/api/pty/terminals/{terminal_id}/input", post(input_route))
        .route("/api/pty/terminals/{terminal_id}/output", get(output_route))
}

fn view(term: &HcTerminal, session_id: &str) -> Value {
    json!({
        "terminal_id": term.address,
        "session_id": session_id,
        "origin": term.origin(),
        "label": term.display_label(),
        "cwd": term.effective_cwd(),
        "title": (!term.title.is_empty()).then_some(&term.title),
        "cols": term.cols,
        "rows": term.rows,
        "created_ms": term.created_ms,
    })
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    origin: Option<String>,
}

async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let device_id = require_device(&state, &headers)?;
    let mut labels = BTreeMap::from([(LABEL_OWNER.to_owned(), device_id)]);
    if let Some(origin) = query.origin.as_deref() {
        let origin = origin_or(Some(origin), ORIGIN_API).map_err(KeptError::into_api)?;
        labels.insert(LABEL_ORIGIN.to_owned(), origin);
    }
    let (backend, session_id) = backend(&state.config).await.map_err(KeptError::into_api)?;
    let mine = backend
        .list_live_terminals(labels)
        .await
        .map_err(|error| KeptError::from(error).into_api())?;
    Ok(Json(json!({
        "terminals": mine.iter().map(|term| view(term, &session_id)).collect::<Vec<_>>(),
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    origin: Option<String>,
    /// Typed into the new shell once it runs, e.g. `"make test\n"`.
    #[serde(default)]
    input: Option<String>,
}

async fn create_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let device_id = require_device(&state, &headers)?;
    let label = label_checked(body.label.as_deref()).map_err(KeptError::into_api)?;
    let origin = origin_or(body.origin.as_deref(), ORIGIN_API).map_err(KeptError::into_api)?;
    if let Some(input) = body.input.as_deref() {
        crate::validate_text(input)?;
    }
    let (backend, session_id) = backend(&state.config).await.map_err(KeptError::into_api)?;
    let cwd = super::pty_ws::resolve_cwd(body.cwd.as_deref());
    let term = create(
        &backend,
        &device_id,
        &origin,
        NewKept {
            cwd: &cwd,
            size: None,
            label,
            display: None,
        },
    )
    .await
    .map_err(KeptError::into_api)?;
    if let Some(input) = body.input.as_deref().filter(|i| !i.is_empty()) {
        if let Err(error) = backend.send_input(&term.address, input.as_bytes()).await {
            let _ = backend.kill_and_remove(&term.address).await;
            return Err(KeptError::from(error).into_api());
        }
    }
    Ok((StatusCode::CREATED, Json(view(&term, &session_id))))
}

/// One of the caller's kept terminals, for the per-terminal routes.
async fn owned_route(
    state: &AppState,
    headers: &HeaderMap,
    terminal_id: &str,
) -> ApiResult<(HerdrCoreBackend, HcTerminal)> {
    let device_id = require_device(state, headers)?;
    let (backend, _) = backend(&state.config).await.map_err(KeptError::into_api)?;
    let term = owned(&backend, &device_id, terminal_id)
        .await
        .map_err(KeptError::into_api)?;
    Ok((backend, term))
}

async fn kill_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(terminal_id): AxumPath<String>,
) -> ApiResult<StatusCode> {
    let (backend, term) = owned_route(&state, &headers, &terminal_id).await?;
    backend
        .kill_and_remove(&term.address)
        .await
        .map_err(|error| KeptError::from(error).into_api())?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputBody {
    /// Typed as is: `"\r"` is Enter, `"\u0003"` is ctrl+c.
    text: String,
}

async fn input_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(terminal_id): AxumPath<String>,
    Json(body): Json<InputBody>,
) -> ApiResult<StatusCode> {
    crate::validate_text(&body.text)?;
    let (backend, term) = owned_route(&state, &headers, &terminal_id).await?;
    if !body.text.is_empty() {
        backend
            .send_input(&term.address, body.text.as_bytes())
            .await
            .map_err(|error| KeptError::from(error).into_api())?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct OutputQuery {
    lines: Option<usize>,
}

async fn output_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(terminal_id): AxumPath<String>,
    Query(query): Query<OutputQuery>,
) -> ApiResult<Json<Value>> {
    let (backend, term) = owned_route(&state, &headers, &terminal_id).await?;
    let lines = query
        .lines
        .unwrap_or(DEFAULT_OUTPUT_LINES)
        .min(MAX_OUTPUT_LINES);
    let read = backend
        .call(
            "terminal.read",
            json!({ "terminal": term.address, "lines": lines }),
        )
        .await
        .map_err(|error| KeptError::from(error).into_api())?;
    Ok(Json(json!({
        "terminal_id": term.address,
        "text": read.get("text").and_then(Value::as_str).unwrap_or_default(),
    })))
}

#[cfg(all(test, herdr_core_embedded))]
mod tests {
    use super::*;
    use crate::backend::herdr_core::test_core::TestCore;
    use crate::test_support::{serve, test_state};

    #[test]
    fn a_foreign_server_is_reported_apart_from_an_outage() {
        let state = test_state("admin", vec![]);
        let reason = |health: Result<String, Down>| {
            set_health(health);
            status(&state.config)["reason"].clone()
        };
        let foreign = classify(
            anyhow::Error::new(server::ForeignServer("runs /usr/bin/other".into()))
                .context("starting the terminal service"),
        );
        let absent = classify(anyhow::anyhow!("herdr-core on the socket went away"));
        assert!(matches!(foreign, KeptError::Foreign(_)));
        assert!(matches!(absent, KeptError::Unavailable(_)));
        assert_eq!(reason(Err(foreign.down())), "server_foreign");
        assert_eq!(reason(Err(absent.down())), "server_down");
        assert_eq!(reason(Ok("0.1".into())), serde_json::Value::Null);
    }

    fn device(id: &str, token: &str) -> crate::DeviceRecord {
        crate::DeviceRecord {
            id: id.into(),
            name: "Desktop".into(),
            token_hash: crate::hash_token(token),
            paired_unix_ms: 1,
            last_seen_unix_ms: 1,
            install_id: None,
            server_id: None,
            transport_key: None,
            kind: crate::connectivity::authority::DeviceKind::App,
        }
    }

    fn state_on(core: &TestCore, devices: Vec<crate::DeviceRecord>) -> AppState {
        let mut state = test_state("admin", devices);
        state.config.sessions = vec![SessionConfig {
            id: "hc".into(),
            label: "Herdr Core".into(),
            socket_path: core.socket().to_string_lossy().into_owned(),
            backend: BackendKind::HerdrCore,
        }];
        state
    }

    #[tokio::test]
    async fn a_device_keeps_at_most_its_cap_and_sees_only_its_own() {
        let core = TestCore::start();
        let state = state_on(
            &core,
            vec![device("dev-a", "token-a"), device("dev-b", "token-b")],
        );
        let base = serve(mount(Router::new()).with_state(state)).await;
        let client = reqwest::Client::new();
        let create = |token: &'static str| {
            client
                .post(format!("{base}{PATH}"))
                .bearer_auth(token)
                .json(&json!({"cwd": "/tmp", "label": "build", "input": "echo hi\n"}))
                .send()
        };
        for _ in 0..MAX_KEPT_PER_DEVICE {
            assert_eq!(create("token-a").await.unwrap().status(), 201);
        }
        let refused = create("token-a").await.unwrap();
        assert_eq!(refused.status(), 429);
        assert_eq!(
            refused.json::<Value>().await.unwrap()["error"]["code"],
            "too_many_terminals"
        );
        assert_eq!(create("token-b").await.unwrap().status(), 201);

        let list = |token: &'static str| {
            client
                .get(format!("{base}{PATH}"))
                .bearer_auth(token)
                .send()
        };
        let mine: Value = list("token-a").await.unwrap().json().await.unwrap();
        let mine = mine["terminals"].as_array().unwrap();
        assert_eq!(mine.len(), MAX_KEPT_PER_DEVICE);
        assert!(mine
            .iter()
            .all(|t| t["origin"] == "api" && t["label"] == "build" && t["session_id"] == "hc"));
        let theirs: Value = list("token-b").await.unwrap().json().await.unwrap();
        assert_eq!(theirs["terminals"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_revoked_devices_terminals_are_ended_and_the_desktops_kept() {
        let core = TestCore::start();
        let state = state_on(&core, vec![device("dev-a", "token-a")]);
        let backend = HerdrCoreBackend::new(Some(core.socket().to_path_buf()));
        let new = || NewKept {
            cwd: Path::new("/tmp"),
            size: None,
            label: None,
            display: None,
        };
        let paired = create(&backend, "dev-a", ORIGIN_API, new()).await.unwrap();
        let revoked = create(&backend, "dev-gone", ORIGIN_PTY, new())
            .await
            .unwrap();
        let desktop = create(
            &backend,
            crate::platform::local_client::DEVICE_ID,
            ORIGIN_PTY,
            new(),
        )
        .await
        .unwrap();
        sweep_revoked(&state, &backend).await;
        let live: Vec<String> = backend
            .list_live_terminals(BTreeMap::new())
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.address)
            .collect();
        assert!(live.contains(&paired.address));
        assert!(live.contains(&desktop.address));
        assert!(!live.contains(&revoked.address));
    }

    #[tokio::test]
    async fn one_terminal_is_killed_typed_into_and_read_by_its_owner_only() {
        let core = TestCore::start();
        let state = state_on(
            &core,
            vec![device("dev-a", "token-a"), device("dev-b", "token-b")],
        );
        let base = serve(mount(Router::new()).with_state(state)).await;
        let client = reqwest::Client::new();
        let made: Value = client
            .post(format!("{base}{PATH}"))
            .bearer_auth("token-a")
            .json(&json!({"origin": "desktop", "label": "build"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(made["origin"], "desktop");
        let id = made["terminal_id"].as_str().unwrap().to_owned();
        let one = format!("{base}{PATH}/{id}");

        // Another device: every per-terminal route answers not found.
        let theirs = [
            client
                .delete(&one)
                .bearer_auth("token-b")
                .send()
                .await
                .unwrap(),
            client
                .post(format!("{one}/input"))
                .bearer_auth("token-b")
                .json(&json!({"text": "echo NOPE\r"}))
                .send()
                .await
                .unwrap(),
            client
                .get(format!("{one}/output"))
                .bearer_auth("token-b")
                .send()
                .await
                .unwrap(),
        ];
        for response in theirs {
            assert_eq!(response.status(), 404);
        }

        let typed = client
            .post(format!("{one}/input"))
            .bearer_auth("token-a")
            .json(&json!({"text": "echo OWN_$((6*7))\r"}))
            .send()
            .await
            .unwrap();
        assert_eq!(typed.status(), 204);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let read: Value = client
                .get(format!("{one}/output?lines=50"))
                .bearer_auth("token-a")
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let text = read["text"].as_str().unwrap();
            assert!(!text.contains("NOPE"), "another device typed: {text}");
            if text.contains("OWN_42") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "no output: {text}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        assert_eq!(
            client
                .delete(&one)
                .bearer_auth("token-a")
                .send()
                .await
                .unwrap()
                .status(),
            204
        );
        let backend = HerdrCoreBackend::new(Some(core.socket().to_path_buf()));
        let all = backend
            .call("terminal.list", json!({"all": true}))
            .await
            .unwrap();
        assert!(
            all["terminals"].as_array().unwrap().is_empty() && all["hidden_finished"] == 0,
            "the finished terminal was left behind: {all}"
        );
        assert_eq!(
            client
                .delete(&one)
                .bearer_auth("token-a")
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }

    #[tokio::test]
    async fn the_listing_filters_by_origin() {
        let core = TestCore::start();
        let state = state_on(&core, vec![device("dev-a", "token-a")]);
        let base = serve(mount(Router::new()).with_state(state)).await;
        let client = reqwest::Client::new();
        for origin in [Some("desktop"), Some("task"), None] {
            let body = origin.map_or_else(|| json!({}), |o| json!({"origin": o}));
            let made = client
                .post(format!("{base}{PATH}"))
                .bearer_auth("token-a")
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(made.status(), 201);
        }
        let listed = |query: &'static str| {
            let client = client.clone();
            let url = format!("{base}{PATH}{query}");
            async move {
                let list: Value = client
                    .get(url)
                    .bearer_auth("token-a")
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                list["terminals"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t["origin"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(listed("?origin=desktop").await, ["desktop"]);
        assert_eq!(listed("?origin=api").await, ["api"]);
        assert_eq!(listed("").await.len(), 3);
        let bad = client
            .post(format!("{base}{PATH}"))
            .bearer_auth("token-a")
            .json(&json!({"origin": "Desk Top"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), 400);
    }
}
