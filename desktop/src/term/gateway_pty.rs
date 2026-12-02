//! A terminal that runs in a Muqun Gateway: `GET /api/pty/ws` plus the
//! `/api/pty/terminals*` routes (CONTEXT.md, "Kept terminals").
//!
//! The driver owns the WebSocket on its own thread. It asks for a kept
//! terminal only when the gateway advertises [`KEPT_CAPABILITIES`]; it learns
//! the kept terminal's id from `opened`, and when the socket drops it reads
//! the credential again (the local token is minted per gateway process),
//! backs off and reattaches by id with history, so the same shell and its
//! scrollback come back. A gateway's `error` frame ends the terminal with its
//! code; a lost socket is never a clean exit.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use futures::{SinkExt as _, StreamExt as _};
use reqwest::Method;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::Message;

use super::engine::Size;
use super::session::{Ended, InFlight, Msg};
use crate::hub::{LocalGateway, RemoteHub};
use crate::platform::pty::Exit;

/// The `origin` label of every terminal the desktop creates.
pub const ORIGIN: &str = "desktop";
/// What a gateway must advertise before the desktop asks it for a kept
/// terminal: `persistent: true` on the socket, and `origin` with the
/// per-terminal routes.
pub const KEPT_CAPABILITIES: [&str; 2] = ["persistent_pty_v1", "pty_terminals_v2"];
/// Code of the refusal when there is no gateway to ask at all.
pub const NO_GATEWAY: &str = "gateway_not_running";
/// Code of the refusal when a gateway answered a reattach with another shell.
pub const GATEWAY_TOO_OLD: &str = "gateway_too_old";
/// Scrollback lines repainted on a reattach.
const REATTACH_HISTORY: u32 = 2000;
const BACKOFF_START: Duration = Duration::from_millis(500);
const BACKOFF_MAX: Duration = Duration::from_secs(15);
/// Tries at a terminal that does not exist yet before giving up on it.
const NEW_TERMINAL_TRIES: u32 = 4;
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// Where a terminal's gateway is and how to sign in to it, read again on
/// every connect.
pub type Credentials = Arc<dyn Fn() -> Option<LocalGateway> + Send + Sync>;

/// This computer's gateway: `local-client.json`, as it is now.
pub fn this_computer() -> Credentials {
    Arc::new(crate::hub::local_gateway_credential)
}

/// A paired computer's saved login.
pub fn fixed(gateway: LocalGateway) -> Credentials {
    Arc::new(move || Some(gateway.clone()))
}

/// No gateway at all (tests, and anything that must never reach one).
pub fn nowhere() -> Credentials {
    Arc::new(|| None)
}

/// What to open.
pub struct Spec {
    pub credentials: Credentials,
    /// Reattach to this kept terminal instead of creating one.
    pub terminal_id: Option<String>,
    pub cwd: PathBuf,
    pub size: Size,
    pub label: Option<String>,
}

/// What the emulator side asks the driver to do.
pub(super) enum Out {
    Input(Vec<u8>),
    Resize(Size),
    Close { kill: bool },
}

/// What the driver learned that the UI reads.
#[derive(Default)]
pub struct Shared {
    /// The kept terminal's id, once the gateway named it.
    pub terminal_id: Mutex<Option<String>>,
}

/// The driver's line to the emulator thread.
pub(super) struct ToEmulator {
    pub tx: mpsc::Sender<Msg>,
    pub in_flight: Arc<InFlight>,
}

impl ToEmulator {
    fn bytes(&self, bytes: Vec<u8>) -> bool {
        if bytes.is_empty() {
            return true;
        }
        *self.in_flight.bytes.lock().unwrap() += bytes.len();
        self.tx.send(Msg::Bytes(bytes)).is_ok()
    }

    fn notice(&self, text: &str) {
        self.bytes(format!("\r\n[{text}]\r\n").into_bytes());
    }
}

/// One terminal on a gateway, as the HTTP listing names it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Listed {
    pub terminal_id: String,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

fn http(gateway: &LocalGateway) -> Result<Arc<RemoteHub>, String> {
    RemoteHub::for_gateway(gateway.clone()).map_err(|e| e.to_string())
}

fn error_code(body: &Value) -> String {
    body.pointer("/error/code")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned()
}

/// `GET /api/meta`, read now: its capabilities change while herdr-core comes
/// and goes, so no cached answer is used.
async fn meta(gateway: &LocalGateway) -> Result<Value, String> {
    let (status, body) = http(gateway)?
        .status_json(Method::GET, &["api", "meta"], &[], None)
        .await
        .map_err(|e| e.to_string())?;
    if status != 200 {
        return Err(format!("GET /api/meta answered {status}"));
    }
    Ok(body)
}

/// The gateway's `capabilities` (`GET /api/meta`).
pub async fn capabilities(gateway: &LocalGateway) -> Result<Vec<String>, String> {
    Ok(capability_list(&meta(gateway).await?))
}

fn capability_list(body: &Value) -> Vec<String> {
    body["capabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Why a gateway's `/api/meta` offers no kept terminals, in words: a gateway
/// without `kept_terminals` predates it and needs updating; a newer one says
/// whether its terminal server is down, not set up, or another program.
pub fn unkept_notice(meta: &Value) -> &'static str {
    let kept = &meta["kept_terminals"];
    if !kept.is_object() {
        return "This Gateway is too old for kept terminals: update Muqun Gateway. This shell \
                ends when its tab closes or the connection drops";
    }
    if kept["supported"] == false {
        return "This build of Muqun Gateway has no terminal server, so terminals are not kept. \
                This shell ends when its tab closes or the connection drops";
    }
    match kept["reason"].as_str() {
        Some("server_foreign") => {
            "Gateway's terminal server socket is held by another program, so terminals are \
             not kept until it is stopped (see Gateway's log). This shell ends when its tab \
             closes or the connection drops"
        }
        Some("not_configured") => {
            "Gateway has no terminal server configured, so terminals are not kept. This shell \
             ends when its tab closes or the connection drops"
        }
        _ => {
            "Gateway's terminal server is not running right now (Gateway restarts it), so this \
             shell is not kept: it ends when its tab closes or the connection drops"
        }
    }
}

pub fn offers_kept(capabilities: &[String]) -> bool {
    KEPT_CAPABILITIES
        .iter()
        .all(|want| capabilities.iter().any(|c| c == want))
}

/// This device's live kept terminals the desktop created
/// (`GET /api/pty/terminals?origin=desktop`). `Ok(None)`: the gateway does
/// not offer kept terminals, so there is nothing to restore from it.
pub async fn list_desktop_terminals(gateway: &LocalGateway) -> Result<Option<Vec<Listed>>, String> {
    if !offers_kept(&capabilities(gateway).await?) {
        return Ok(None);
    }
    let (status, body) = http(gateway)?
        .status_json(
            Method::GET,
            &["api", "pty", "terminals"],
            &[("origin", ORIGIN)],
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
    if status != 200 {
        return Err(format!(
            "GET /api/pty/terminals answered {status} ({})",
            error_code(&body)
        ));
    }
    let terminals: Vec<Listed> = serde_json::from_value(body["terminals"].clone())
        .map_err(|e| format!("unreadable terminal list: {e}"))?;
    // The filter is the gateway's; an older one may ignore `?origin=`.
    Ok(Some(
        terminals
            .into_iter()
            .filter(|t| t.origin.as_deref() == Some(ORIGIN))
            .collect(),
    ))
}

/// End a kept terminal and remove it (`DELETE /api/pty/terminals/{id}`).
/// An id the gateway no longer knows is already gone.
pub async fn kill(gateway: &LocalGateway, terminal_id: &str) -> Result<(), String> {
    let (status, body) = http(gateway)?
        .status_json(
            Method::DELETE,
            &["api", "pty", "terminals", terminal_id],
            &[],
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
    match status {
        200..=299 => Ok(()),
        404 if error_code(&body) == "terminal_not_found" => Ok(()),
        _ => Err(format!(
            "DELETE /api/pty/terminals/{terminal_id} answered {status} ({})",
            error_code(&body)
        )),
    }
}

/// Start the driver for `spec` on its own thread.
pub(super) fn spawn(
    spec: Spec,
    to: ToEmulator,
    out: UnboundedReceiver<Out>,
    shared: Arc<Shared>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("muqun-term-gateway".into())
        .spawn(move || {
            let end = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(Driver::new(spec, &to, shared).run(out)),
                Err(err) => Some(Ended::Lost(format!("terminal runtime: {err}"))),
            };
            if let Some(end) = end {
                let _ = to.tx.send(Msg::End(end));
            }
        })?;
    Ok(())
}

/// How one connection ended.
enum Attempt {
    /// The owner closed the tab (or the session was dropped).
    Closed,
    Exited(Exit),
    Refused {
        code: String,
        message: String,
    },
    /// The socket went away after the terminal opened.
    Lost(String),
    /// No terminal was reached (no credential, no answer, refused sign-in).
    Unreachable(String),
    /// Lost while a new kept terminal was being created: it may exist
    /// under an id never learned, so it is not asked for again.
    Ambiguous,
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Driver<'a> {
    spec: Spec,
    to: &'a ToEmulator,
    shared: Arc<Shared>,
    id: Option<String>,
    size: Size,
    /// Input bytes received before `opened` completes, flushed right after
    /// any pending resize once `pump` begins.
    pending_inputs: VecDeque<Vec<u8>>,
    /// Whether the terminal is (to be) a kept one; decided once per new
    /// terminal from the capabilities.
    kept: Option<bool>,
    opened: bool,
    /// The last connection reached `opened`.
    reached: bool,
}

impl<'a> Driver<'a> {
    fn new(spec: Spec, to: &'a ToEmulator, shared: Arc<Shared>) -> Self {
        let id = spec.terminal_id.clone();
        *shared.terminal_id.lock().unwrap() = id.clone();
        Self {
            size: spec.size,
            pending_inputs: VecDeque::new(),
            kept: id.is_some().then_some(true),
            id,
            spec,
            to,
            shared,
            opened: false,
            reached: false,
        }
    }

    async fn run(mut self, mut out: UnboundedReceiver<Out>) -> Option<Ended> {
        let mut backoff = BACKOFF_START;
        let mut tries = 0;
        loop {
            self.reached = false;
            let attempt = self.connect(&mut out).await;
            match attempt {
                Attempt::Closed => return None,
                Attempt::Exited(exit) => return Some(Ended::Shell(exit)),
                Attempt::Refused { code, message } => {
                    return Some(Ended::Refused { code, message })
                }
                Attempt::Ambiguous => {
                    return Some(Ended::Lost(
                        "The connection to Gateway dropped while the terminal was being created."
                            .into(),
                    ))
                }
                Attempt::Lost(why) => {
                    if self.id.is_none() {
                        // Not kept: the shell went with the socket.
                        return Some(Ended::Lost(format!(
                            "{why}. This terminal was not kept by Gateway, so its shell has ended."
                        )));
                    }
                    // Told once per working connection that went, then
                    // retried quietly, slower each time.
                    if self.reached {
                        backoff = BACKOFF_START;
                        self.to.notice(&format!("{why}; reconnecting to Gateway"));
                    }
                }
                Attempt::Unreachable(why) => {
                    if self.id.is_none() {
                        tries += 1;
                        if tries >= NEW_TERMINAL_TRIES {
                            return Some(Ended::Lost(why));
                        }
                    }
                }
            }
            // Wait, while still taking the owner's close (and size).
            let wait = tokio::time::sleep(backoff);
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    _ = &mut wait => break,
                    cmd = out.recv() => match cmd {
                        Some(Out::Resize(size)) => self.size = size,
                        Some(Out::Input(_)) => {}
                        Some(Out::Close { kill }) => {
                            if kill {
                                self.kill_over_http().await;
                            }
                            return None;
                        }
                        None => return None,
                    },
                }
            }
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }

    /// The socket is down when the owner closes the tab: end the kept
    /// terminal over HTTP instead.
    async fn kill_over_http(&self) {
        let Some(id) = self.id.as_deref() else {
            return;
        };
        for _ in 0..3 {
            match (self.spec.credentials)() {
                Some(gateway) => match kill(&gateway, id).await {
                    Ok(()) => return,
                    Err(err) => tracing::warn!(terminal = id, "terminal kill failed: {err}"),
                },
                None => tracing::warn!(terminal = id, "no Gateway to end the terminal on"),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn connect(&mut self, out: &mut UnboundedReceiver<Out>) -> Attempt {
        let Some(gateway) = (self.spec.credentials)() else {
            return if self.id.is_none() && !self.opened {
                Attempt::Refused {
                    code: NO_GATEWAY.into(),
                    message: "Muqun Gateway is not running on this computer. Terminals run in \
                              Gateway: install or start it."
                        .into(),
                }
            } else {
                Attempt::Unreachable("Gateway is not running".into())
            };
        };
        if self.kept.is_none() {
            match meta(&gateway).await {
                Ok(body) => {
                    let kept = offers_kept(&capability_list(&body));
                    if !kept {
                        self.to.notice(unkept_notice(&body));
                    }
                    self.kept = Some(kept);
                }
                Err(err) => return Attempt::Unreachable(format!("Could not reach Gateway: {err}")),
            }
        }
        let crate::hub::WsUpgradeRequest {
            request,
            material,
            nonce,
        } = match crate::hub::build_ws_request(&gateway, &["api", "pty", "ws"], "GET /api/pty/ws") {
            Ok(built) => built,
            Err(err) => {
                return Attempt::Refused {
                    code: "invalid_credentials".into(),
                    message: format!("Gateway credentials are unusable: {err}"),
                }
            }
        };
        let mut socket =
            match tokio::time::timeout(STEP_TIMEOUT, tokio_tungstenite::connect_async(request))
                .await
            {
                Ok(Ok((socket, _))) => socket,
                Ok(Err(tokio_tungstenite::tungstenite::Error::Http(response)))
                    if matches!(response.status().as_u16(), 404 | 501) =>
                {
                    return Attempt::Refused {
                        code: "remote_pty_unsupported".into(),
                        message: "This Gateway has no terminal socket (remote_pty_v1); update \
                                  Muqun Gateway."
                            .into(),
                    }
                }
                Ok(Err(err)) => return Attempt::Unreachable(format!("Gateway refused: {err}")),
                Err(_) => return Attempt::Unreachable("Gateway did not answer".into()),
            };
        let hello = match tokio::time::timeout(STEP_TIMEOUT, socket.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => t.to_string(),
            _ => return Attempt::Unreachable("Gateway closed the terminal handshake".into()),
        };
        let mut codec = None;
        if let (Some(material), Some(nonce)) = (material.as_deref(), nonce) {
            let first: Value = serde_json::from_str(&hello).unwrap_or(Value::Null);
            match crate::hub::WsClientCodec::open_first(&first, material, "GET /api/pty/ws", &nonce)
            {
                Ok((c, _)) => codec = Some(c),
                Err(err) => {
                    return Attempt::Unreachable(format!("terminal encryption handshake: {err}"))
                }
            }
        }
        let mut link = Link { socket, codec };
        // Drain any resize/input/close queued while `/api/meta` and the WS
        // handshake ran so `open` carries the latest grid size immediately.
        while let Ok(cmd) = out.try_recv() {
            match cmd {
                Out::Resize(size) => self.size = size,
                Out::Input(bytes) => self.pending_inputs.push_back(bytes),
                Out::Close { kill } => {
                    if kill {
                        self.kill_over_http().await;
                    }
                    return Attempt::Closed;
                }
            }
        }
        let open_size = self.size;
        let open = open_frame(
            self.id.as_deref(),
            self.kept == Some(true),
            &self.spec.cwd,
            open_size,
            self.spec.label.as_deref(),
        );
        if link.send(&open).await.is_err() {
            return Attempt::Unreachable("Gateway closed the terminal socket".into());
        }
        let creating = self.id.is_none() && self.kept == Some(true);
        match self.await_opened(&mut link, creating, open_size).await {
            Ok(()) => {}
            Err(attempt) => return attempt,
        }
        self.opened = true;
        self.reached = true;
        self.pump(&mut link, out).await
    }

    /// Up to and including `opened`. Output before it is held so a
    /// reattach repaints into a fresh screen.
    async fn await_opened(
        &mut self,
        link: &mut Link,
        creating: bool,
        open_size: Size,
    ) -> Result<(), Attempt> {
        let lost = |why: &str| {
            if creating {
                Attempt::Ambiguous
            } else if self.id.is_some() {
                Attempt::Lost(why.into())
            } else {
                Attempt::Unreachable(why.into())
            }
        };
        let mut early = Vec::new();
        loop {
            let frame = match tokio::time::timeout(STEP_TIMEOUT, link.recv()).await {
                Ok(Some(frame)) => frame,
                Ok(None) => return Err(lost("Gateway closed the terminal socket")),
                Err(_) => return Err(lost("Gateway did not open the terminal")),
            };
            match frame["t"].as_str() {
                Some("opened") => {
                    let named = frame["terminal_id"].as_str().map(str::to_owned);
                    let mut reattached = false;
                    if let Some(want) = self.id.as_deref() {
                        if named.as_deref() != Some(want) {
                            // An older gateway ignores `terminal_id` and
                            // starts a fresh shell: never show that as this one.
                            link.close(false).await;
                            return Err(Attempt::Refused {
                                code: GATEWAY_TOO_OLD.into(),
                                message: format!(
                                    "Gateway did not reattach terminal {want}; it needs updating."
                                ),
                            });
                        }
                        let _ = self.to.tx.send(Msg::Reset(open_size));
                        reattached = true;
                    } else if creating {
                        match named {
                            Some(id) => {
                                *self.shared.terminal_id.lock().unwrap() = Some(id.clone());
                                self.id = Some(id);
                            }
                            None => {
                                self.kept = Some(false);
                                self.to.notice(
                                    "Gateway opened a terminal without keeping it; this shell \
                                     ends when its tab closes",
                                );
                            }
                        }
                    }
                    for bytes in early {
                        self.to.bytes(bytes);
                    }
                    if reattached {
                        let _ = self.to.tx.send(Msg::FinishReattach);
                    }
                    return Ok(());
                }
                Some("output") => early.push(decode_output(&frame)),
                Some("exit") => return Err(Attempt::Exited(exit_of(&frame))),
                Some("error") => return Err(self.refusal(&frame)),
                _ => {}
            }
        }
    }

    /// An `error` frame: retried while a kept terminal may still be there.
    fn refusal(&self, frame: &Value) -> Attempt {
        let code = frame["code"].as_str().unwrap_or("error").to_owned();
        let message = frame["message"]
            .as_str()
            .unwrap_or("Gateway ended the terminal")
            .to_owned();
        if self.id.is_some()
            && matches!(
                code.as_str(),
                "persistent_unavailable" | "herdr_core_disconnected"
            )
        {
            Attempt::Lost(format!("{message} ({code})"))
        } else {
            Attempt::Refused { code, message }
        }
    }

    async fn flush_outbound(
        &mut self,
        link: &mut Link,
        out: &mut UnboundedReceiver<Out>,
        first: Option<Out>,
    ) -> Option<Attempt> {
        let mut latest_resize: Option<Size> = None;
        let handle = |cmd: Out,
                      size_slot: &mut Option<Size>,
                      pending_inputs: &mut VecDeque<Vec<u8>>,
                      cur_size: &mut Size|
         -> Option<bool> {
            match cmd {
                Out::Resize(size) => {
                    *cur_size = size;
                    *size_slot = Some(size);
                    None
                }
                Out::Input(bytes) => {
                    pending_inputs.push_back(bytes);
                    None
                }
                Out::Close { kill } => Some(kill),
            }
        };
        if let Some(cmd) = first {
            if let Some(kill) = handle(
                cmd,
                &mut latest_resize,
                &mut self.pending_inputs,
                &mut self.size,
            ) {
                link.close(kill).await;
                return Some(Attempt::Closed);
            }
        }
        while let Ok(cmd) = out.try_recv() {
            if let Some(kill) = handle(
                cmd,
                &mut latest_resize,
                &mut self.pending_inputs,
                &mut self.size,
            ) {
                link.close(kill).await;
                return Some(Attempt::Closed);
            }
        }
        // Always send coalesced resize BEFORE any queued input so programs
        // launched by input (e.g. nvim) inherit the latest PTY dimensions.
        if let Some(size) = latest_resize {
            let ws = super::session::winsize(size);
            let frame = json!({
                "t": "resize",
                "cols": ws.cols,
                "rows": ws.rows,
                "px_w": ws.px_w,
                "px_h": ws.px_h,
            });
            if link.send(&frame).await.is_err() {
                return Some(Attempt::Lost("The connection to Gateway was lost".into()));
            }
        }
        while let Some(bytes) = self.pending_inputs.pop_front() {
            let frame = json!({
                "t": "input",
                "data": base64::engine::general_purpose::STANDARD.encode(bytes),
            });
            if link.send(&frame).await.is_err() {
                return Some(Attempt::Lost("The connection to Gateway was lost".into()));
            }
        }
        None
    }

    async fn pump(&mut self, link: &mut Link, out: &mut UnboundedReceiver<Out>) -> Attempt {
        if let Some(ended) = self.flush_outbound(link, out, None).await {
            return ended;
        }
        loop {
            tokio::select! {
                biased;
                cmd = out.recv() => {
                    let Some(cmd) = cmd else {
                        link.close(false).await;
                        return Attempt::Closed;
                    };
                    if let Some(ended) = self.flush_outbound(link, out, Some(cmd)).await {
                        return ended;
                    }
                }
                frame = link.recv() => {
                    let Some(frame) = frame else {
                        return Attempt::Lost("The connection to Gateway was lost".into());
                    };
                    match frame["t"].as_str() {
                        Some("output") => {
                            if !self.to.bytes(decode_output(&frame)) {
                                return Attempt::Closed;
                            }
                        }
                        Some("exit") => return Attempt::Exited(exit_of(&frame)),
                        Some("error") => return self.refusal(&frame),
                        _ => {}
                    }
                }
            }
        }
    }
}

/// The first client frame.
pub(super) fn open_frame(
    terminal_id: Option<&str>,
    kept: bool,
    cwd: &std::path::Path,
    size: Size,
    label: Option<&str>,
) -> Value {
    let ws = super::session::winsize(size);
    let mut open = json!({
        "t": "open",
        "cwd": cwd.to_string_lossy(),
        "cols": ws.cols,
        "rows": ws.rows,
        "px_w": ws.px_w,
        "px_h": ws.px_h,
    });
    if let Some(id) = terminal_id {
        open["terminal_id"] = json!(id);
        open["history"] = json!(REATTACH_HISTORY);
    } else if kept {
        open["persistent"] = json!(true);
        open["origin"] = json!(ORIGIN);
        if let Some(label) = label {
            open["label"] = json!(label);
        }
    }
    open
}

fn decode_output(frame: &Value) -> Vec<u8> {
    frame["data"]
        .as_str()
        .and_then(|d| base64::engine::general_purpose::STANDARD.decode(d).ok())
        .unwrap_or_default()
}

fn exit_of(frame: &Value) -> Exit {
    match frame["signal"].as_i64() {
        Some(sig) => Exit::Signal(sig as i32),
        None => Exit::Code(frame["code"].as_i64().unwrap_or(0) as i32),
    }
}

/// One open socket, sealed when the login carries a transport key.
struct Link {
    socket: Socket,
    codec: Option<crate::hub::WsClientCodec>,
}

impl Link {
    async fn send(&mut self, frame: &Value) -> Result<(), ()> {
        let plain = frame.to_string();
        let wire = match self.codec.as_mut() {
            Some(codec) => codec.seal(&plain).map_err(|_| ())?,
            None => plain,
        };
        self.socket.send(Message::text(wire)).await.map_err(|_| ())
    }

    /// The next JSON frame; `None` once the socket is gone.
    async fn recv(&mut self) -> Option<Value> {
        loop {
            match self.socket.next().await? {
                Ok(Message::Text(text)) => {
                    let plain = match self.codec.as_mut() {
                        Some(codec) => {
                            let sealed: Value = serde_json::from_str(&text).ok()?;
                            codec.open(&sealed).ok()?
                        }
                        None => text.to_string(),
                    };
                    if let Ok(frame) = serde_json::from_str(&plain) {
                        return Some(frame);
                    }
                }
                Ok(Message::Ping(p)) => {
                    self.socket.send(Message::Pong(p)).await.ok()?;
                }
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    async fn close(&mut self, kill: bool) {
        let _ = self.send(&json!({"t": "close", "kill": kill})).await;
        let _ = self.socket.close(None).await;
    }
}
