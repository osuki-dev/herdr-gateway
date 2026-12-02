//! One live terminal: a shell in a Muqun Gateway ([`super::gateway_pty`]),
//! and the emulator thread that owns the [`Engine`] (libghostty types never
//! leave it).
//!
//! The UI talks to it with [`Msg`]s and takes frames from a latest-wins slot;
//! the emulator wakes the window when it publishes one, at most every
//! [`FRAME_GAP`], so a flood (`yes`, `cat` of a big file) costs the UI one
//! frame per display refresh however fast the shell writes.

#[cfg(all(test, unix))]
use std::io::Read as _;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::engine::{Colors, Engine, MouseInput, Size};
use super::gateway_pty::{self, Out, Shared, Spec, ToEmulator};
use super::grid::Frame;
use super::input::{KeyInput, Mods};
use crate::platform::pty::{Exit, WinSize};

/// The shortest time between two published frames.
const FRAME_GAP: Duration = Duration::from_millis(8);
/// Bytes read from the shell but not yet parsed, at most: past this the
/// reader stops reading and the shell blocks on its writes.
#[cfg(all(test, unix))]
const MAX_IN_FLIGHT: usize = 4 << 20;
/// Once the shell has ended, how long its last words may take to arrive
/// (a job it left behind may hold the terminal open for good).
#[cfg(all(test, unix))]
const LAST_WORDS: Duration = Duration::from_millis(150);

/// How a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// The shell exited, or a signal killed it.
    Shell(Exit),
    /// The emulator could not start, or the shell stopped taking input.
    Broken,
    /// Gateway refused the terminal or ended it: its `error` code and words.
    Refused { code: String, message: String },
    /// The connection to Gateway went and the terminal cannot come back.
    Lost(String),
}

pub enum Msg {
    Key(KeyInput),
    Text(String),
    Paste(String),
    Mouse(MouseInput),
    Wheel {
        lines: i32,
        x: f32,
        y: f32,
        mods: Mods,
    },
    Resize(Size),
    Colors(Colors),
    Bytes(Vec<u8>),
    /// Drop the history and have the shell redraw its prompt (Ctrl+L).
    Clear,
    /// Scroll the viewport to row `row` in the full buffer.
    ScrollToRow(usize),
    /// Scroll the viewport back to the bottom.
    ScrollToBottom,
    /// Request full plain text dump of terminal buffer (including scrollback).
    DumpText(std::sync::mpsc::Sender<String>),
    #[cfg(all(test, unix))]
    Eof,
    /// The shell ended.
    Exited(Exit),
    /// A fresh screen at the exact `Size` sent in `open_frame`: a reattach
    /// repaints the terminal from Gateway at those dimensions.
    Reset(Size),
    /// Marks the end of early reattach bytes so the emulator can resize to
    /// any newer `target_size` received while `await_opened` was in flight.
    FinishReattach,
    /// The terminal ended otherwise than by its shell's exit.
    End(Ended),
    /// The panel closed: detach (the terminal keeps running) and stop.
    Shutdown,
    /// The owner closed the tab: end the terminal, then stop.
    KillRemote,
}

/// Bytes between the reader and the emulator, for back-pressure.
#[derive(Default)]
pub(super) struct InFlight {
    pub(super) bytes: Mutex<usize>,
    drained: Condvar,
}

/// Lets the reader go, however full the pipe, when the emulator stops: it
/// then finds its pty gone and ends too.
struct Release(Arc<InFlight>);

impl Drop for Release {
    fn drop(&mut self) {
        *self.0.bytes.lock().unwrap_or_else(|e| e.into_inner()) = 0;
        self.0.drained.notify_all();
    }
}

struct SessionInner {
    tx: mpsc::Sender<Msg>,
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Shutdown);
    }
}

#[derive(Clone)]
pub struct Session {
    inner: Arc<SessionInner>,
    latest: Arc<Mutex<Option<Frame>>>,
    ended: Arc<Mutex<Option<Ended>>>,
    pub cwd: PathBuf,
    /// Remote computer ID when the terminal runs on a paired computer's
    /// Gateway, else `None` (this computer's).
    pub remote_computer: Option<String>,
    /// What the gateway driver learned (`None` for a test's direct pty).
    gateway: Option<Arc<Shared>>,
    /// When the shell started.
    pub started: Instant,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("cwd", &self.cwd)
            .field("terminal_id", &self.terminal_id())
            .field("remote_computer", &self.remote_computer)
            .field("started", &self.started)
            .finish()
    }
}

impl Session {
    /// Open `spec` in its Gateway (`remote_computer` names a paired
    /// computer's); `wake` asks the window for a frame. Returns at once: the
    /// connection, and every reconnection, happens on the driver's thread.
    pub fn start_gateway(
        remote_computer: Option<String>,
        spec: Spec,
        colors: Colors,
        wake: rune::Waker,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel::<Out>();
        let latest = Arc::new(Mutex::new(None));
        let ended = Arc::new(Mutex::new(None));
        let in_flight = Arc::new(InFlight::default());
        let shared = Arc::new(Shared::default());
        let cwd = spec.cwd.clone();
        let size = spec.size;
        gateway_pty::spawn(
            spec,
            ToEmulator {
                tx: tx.clone(),
                in_flight: in_flight.clone(),
            },
            out_rx,
            shared.clone(),
        )?;
        {
            let latest = latest.clone();
            let ended = ended.clone();
            std::thread::Builder::new()
                .name("muqun-term".into())
                .spawn(move || {
                    emulate_gateway(rx, out_tx, latest, ended, in_flight, size, colors, wake)
                })?;
        }
        Ok(Self {
            inner: Arc::new(SessionInner { tx }),
            latest,
            ended,
            cwd,
            remote_computer,
            gateway: Some(shared),
            started: Instant::now(),
        })
    }

    /// The kept terminal's id in its Gateway, once it has one.
    pub fn terminal_id(&self) -> Option<String> {
        self.gateway
            .as_ref()
            .and_then(|g| g.terminal_id.lock().unwrap().clone())
    }

    /// `cmd` instead of the owner's shell, through a local pty.
    #[cfg(all(test, unix))]
    pub fn start_command(
        cmd: std::process::Command,
        size: Size,
        colors: Colors,
        wake: rune::Waker,
    ) -> std::io::Result<Self> {
        Self::start_on(PathBuf::from("/"), size, colors, wake, |_, ws, on_exit| {
            crate::platform::pty::spawn_command(cmd, ws, on_exit)
        })
    }

    #[cfg(all(test, unix))]
    fn start_on(
        cwd: PathBuf,
        size: Size,
        colors: Colors,
        wake: rune::Waker,
        spawn: impl FnOnce(
            &std::path::Path,
            WinSize,
            crate::platform::pty::OnExit,
        )
            -> std::io::Result<(crate::platform::pty::Pty, crate::platform::pty::Child)>,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let on_exit: crate::platform::pty::OnExit = {
            let tx = tx.clone();
            Box::new(move |exit| {
                let _ = tx.send(Msg::Exited(exit));
            })
        };
        let (mut pty, child) = spawn(&cwd, winsize(size), on_exit)?;
        let mut reader = pty.reader()?;
        let latest = Arc::new(Mutex::new(None));
        let ended = Arc::new(Mutex::new(None));
        let in_flight = Arc::new(InFlight::default());

        {
            let tx = tx.clone();
            let in_flight = in_flight.clone();
            std::thread::Builder::new()
                .name("muqun-term-read".into())
                .spawn(move || {
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        {
                            let mut n = in_flight.bytes.lock().unwrap();
                            while *n > MAX_IN_FLIGHT {
                                n = in_flight.drained.wait(n).unwrap();
                            }
                        }
                        match reader.read(&mut buf) {
                            Ok(0) | Err(_) => {
                                let _ = tx.send(Msg::Eof);
                                return;
                            }
                            Ok(n) => {
                                *in_flight.bytes.lock().unwrap() += n;
                                if tx.send(Msg::Bytes(buf[..n].to_vec())).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                })?;
        }

        {
            let latest = latest.clone();
            let ended = ended.clone();
            std::thread::Builder::new()
                .name("muqun-term".into())
                .spawn(move || {
                    // Dropped with the thread: hangs up a shell still
                    // running, and stops the reader.
                    let _child = child;
                    let _release = Release(in_flight.clone());
                    let end = |how: Ended| {
                        *ended.lock().unwrap() = Some(how);
                        wake();
                    };
                    let mut engine = match Engine::new(size, colors) {
                        Ok(e) => e,
                        Err(err) => {
                            tracing::warn!("terminal: could not start the emulator: {err}");
                            end(Ended::Broken);
                            return;
                        }
                    };
                    let mut last = Instant::now() - FRAME_GAP;
                    let mut pending = false;
                    // How it ended, once it has; and whether all its output
                    // is in, or until when it may still come.
                    let mut how: Option<Ended> = None;
                    let mut eof = false;
                    let mut until = Instant::now();
                    loop {
                        if let Some(how) = how.clone().filter(|_| eof || Instant::now() >= until) {
                            // The last frame, then the news.
                            if pending {
                                if let Ok(Some(frame)) = engine.frame() {
                                    *latest.lock().unwrap() = Some(frame);
                                }
                            }
                            end(how);
                            return;
                        }
                        let msg = if pending || how.is_some() {
                            let mut wait =
                                (last + FRAME_GAP).saturating_duration_since(Instant::now());
                            if how.is_some() {
                                wait = until.saturating_duration_since(Instant::now());
                                if pending {
                                    wait = wait.min(
                                        (last + FRAME_GAP)
                                            .saturating_duration_since(Instant::now()),
                                    );
                                }
                            }
                            match rx.recv_timeout(wait) {
                                Ok(m) => Some(m),
                                Err(RecvTimeoutError::Timeout) => None,
                                Err(RecvTimeoutError::Disconnected) => return,
                            }
                        } else {
                            match rx.recv() {
                                Ok(m) => Some(m),
                                Err(_) => return,
                            }
                        };
                        // Fold everything already queued into this frame.
                        let mut batch: Vec<Msg> = msg.into_iter().collect();
                        let started = Instant::now();
                        while started.elapsed() < FRAME_GAP {
                            match rx.try_recv() {
                                Ok(m) => batch.push(m),
                                Err(mpsc::TryRecvError::Empty) => break,
                                Err(mpsc::TryRecvError::Disconnected) => return,
                            }
                        }
                        for m in batch {
                            match m {
                                Msg::Bytes(b) => {
                                    engine.feed(&b);
                                    let mut n = in_flight.bytes.lock().unwrap();
                                    *n = n.saturating_sub(b.len());
                                    in_flight.drained.notify_one();
                                }
                                Msg::Key(k) => log(engine.key(&k)),
                                Msg::Text(t) => engine.text(&t),
                                Msg::Paste(t) => log(engine.paste(&t)),
                                Msg::Mouse(m) => log(engine.mouse(m)),
                                Msg::Wheel { lines, x, y, mods } => {
                                    log(engine.wheel(lines, x, y, mods))
                                }
                                Msg::Resize(s) => {
                                    if engine.size() != s {
                                        log(engine.resize(s));
                                        pty.resize(winsize(s));
                                    }
                                }
                                Msg::Colors(c) => log(engine.set_colors(c)),
                                Msg::Clear => log(engine.clear()),
                                Msg::ScrollToRow(row) => {
                                    engine.scroll_to_row(row);
                                }
                                Msg::ScrollToBottom => {
                                    engine.scroll_to_bottom();
                                }
                                Msg::DumpText(resp) => {
                                    let _ = resp.send(engine.dump_plain_text().unwrap_or_default());
                                }
                                Msg::Eof => eof = true,
                                Msg::Exited(exit) => {
                                    how = Some(Ended::Shell(exit));
                                    until = Instant::now() + LAST_WORDS;
                                }
                                Msg::Reset(_) | Msg::FinishReattach => {}
                                Msg::End(end) => {
                                    how = Some(end);
                                    until = Instant::now() + LAST_WORDS;
                                }
                                Msg::Shutdown | Msg::KillRemote => return,
                            }
                            pending = true;
                        }
                        let out = engine.take_output();
                        if !out.is_empty() && how.is_none() && pty.write_all(&out).is_err() {
                            how = Some(Ended::Broken);
                        }
                        if pending && last.elapsed() >= FRAME_GAP {
                            last = Instant::now();
                            pending = false;
                            match engine.frame() {
                                Ok(Some(frame)) => {
                                    *latest.lock().unwrap() = Some(frame);
                                    wake();
                                }
                                Ok(None) => {}
                                Err(err) => tracing::warn!("terminal frame: {err}"),
                            }
                        }
                    }
                })?;
        }
        Ok(Self {
            inner: Arc::new(SessionInner { tx }),
            latest,
            ended,
            cwd,
            remote_computer: None,
            gateway: None,
            started: Instant::now(),
        })
    }

    pub fn send(&self, msg: Msg) {
        let _ = self.inner.tx.send(msg);
    }

    /// Scroll the emulator viewport to row `row`.
    pub fn scroll_to_row(&self, row: usize) {
        self.send(Msg::ScrollToRow(row));
    }

    /// Scroll the emulator viewport to the bottom.
    pub fn scroll_to_bottom(&self) {
        self.send(Msg::ScrollToBottom);
    }

    /// Request a dump of the plain text buffer across scrollback and screen.
    pub fn dump_plain_text(&self) -> Option<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.send(Msg::DumpText(tx));
        rx.recv_timeout(Duration::from_millis(200)).ok()
    }

    /// The owner closed the tab: end the terminal in its Gateway (over HTTP
    /// when the socket is down), not just detach from it.
    pub fn close_remote(&self) {
        self.send(Msg::KillRemote);
    }

    /// The newest frame since the last call.
    pub fn take_frame(&self) -> Option<Frame> {
        self.latest.lock().unwrap().take()
    }

    /// How the session ended, once it has (its last frame is published
    /// before).
    pub fn ended(&self) -> Option<Ended> {
        self.ended.lock().unwrap().clone()
    }
}

/// The emulator side of a gateway terminal: keys out to the driver, the
/// shell's bytes in, frames to the window.
#[allow(clippy::too_many_arguments)]
fn emulate_gateway(
    rx: mpsc::Receiver<Msg>,
    out: tokio::sync::mpsc::UnboundedSender<Out>,
    latest: Arc<Mutex<Option<Frame>>>,
    ended: Arc<Mutex<Option<Ended>>>,
    in_flight: Arc<InFlight>,
    size: Size,
    colors: Colors,
    wake: rune::Waker,
) {
    let _release = Release(in_flight.clone());
    let end = |how: Ended| {
        *ended.lock().unwrap() = Some(how);
        wake();
    };
    let mut engine = match Engine::new(size, colors) {
        Ok(e) => e,
        Err(err) => {
            tracing::warn!("terminal: could not start the emulator: {err}");
            let _ = out.send(Out::Close { kill: false });
            end(Ended::Broken);
            return;
        }
    };
    let mut target_size = size;
    let mut colors = colors;
    let mut last = Instant::now() - FRAME_GAP;
    let mut pending = false;
    loop {
        let msg = if pending {
            match rx.recv_timeout((last + FRAME_GAP).saturating_duration_since(Instant::now())) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => return,
            }
        };
        let mut batch: Vec<Msg> = msg.into_iter().collect();
        let started = Instant::now();
        while started.elapsed() < FRAME_GAP {
            match rx.try_recv() {
                Ok(m) => batch.push(m),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        let mut finished: Option<Ended> = None;
        for m in batch {
            match m {
                Msg::Bytes(b) => {
                    engine.feed(&b);
                    let mut n = in_flight.bytes.lock().unwrap();
                    *n = n.saturating_sub(b.len());
                    in_flight.drained.notify_one();
                }
                Msg::Key(k) => log(engine.key(&k)),
                Msg::Text(t) => engine.text(&t),
                Msg::Paste(t) => log(engine.paste(&t)),
                Msg::Mouse(m) => log(engine.mouse(m)),
                Msg::Wheel { lines, x, y, mods } => log(engine.wheel(lines, x, y, mods)),
                Msg::Resize(s) => {
                    target_size = s;
                    if engine.size() != s {
                        log(engine.resize(s));
                        let _ = out.send(Out::Resize(s));
                    }
                }
                Msg::Colors(c) => {
                    colors = c;
                    log(engine.set_colors(c));
                }
                Msg::Clear => log(engine.clear()),
                Msg::ScrollToRow(row) => engine.scroll_to_row(row),
                Msg::ScrollToBottom => engine.scroll_to_bottom(),
                Msg::DumpText(resp) => {
                    let _ = resp.send(engine.dump_plain_text().unwrap_or_default());
                }
                Msg::Reset(open_size) => match Engine::new(open_size, colors) {
                    // Whatever the screen showed is repainted by the reattach
                    // at the exact dimensions Gateway formatted it for.
                    Ok(fresh) => engine = fresh,
                    Err(err) => {
                        tracing::warn!("terminal: could not reset the emulator: {err}");
                        finished = Some(Ended::Broken);
                    }
                },
                Msg::FinishReattach => {
                    if engine.size() != target_size {
                        log(engine.resize(target_size));
                    }
                }
                #[cfg(all(test, unix))]
                Msg::Eof => {}
                Msg::Exited(exit) => finished = Some(Ended::Shell(exit)),
                Msg::End(how) => finished = Some(how),
                Msg::Shutdown => {
                    let _ = out.send(Out::Close { kill: false });
                    return;
                }
                Msg::KillRemote => {
                    let _ = out.send(Out::Close { kill: true });
                    return;
                }
            }
            pending = true;
        }
        let reply = engine.take_output();
        if !reply.is_empty() && finished.is_none() {
            let _ = out.send(Out::Input(reply));
        }
        if let Some(how) = finished {
            if let Ok(Some(frame)) = engine.frame() {
                *latest.lock().unwrap() = Some(frame);
            }
            end(how);
            return;
        }
        if pending && last.elapsed() >= FRAME_GAP {
            last = Instant::now();
            pending = false;
            match engine.frame() {
                Ok(Some(frame)) => {
                    *latest.lock().unwrap() = Some(frame);
                    wake();
                }
                Ok(None) => {}
                Err(err) => tracing::warn!("terminal frame: {err}"),
            }
        }
    }
}

pub(super) fn winsize(s: Size) -> WinSize {
    WinSize {
        cols: s.cols,
        rows: s.rows,
        px_w: (u32::from(s.cols) * s.cell_w).min(u32::from(u16::MAX)) as u16,
        px_h: (u32::from(s.rows) * s.cell_h).min(u32::from(u16::MAX)) as u16,
    }
}

fn log(r: Result<(), libghostty_vt::Error>) {
    if let Err(err) = r {
        tracing::debug!("terminal: {err}");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::result_large_err)]
    fn gateway_terminal_e2ee_v2_reattach_drives_emulator_and_resize() {
        use base64::Engine as _;
        use futures::{SinkExt as _, StreamExt as _};
        use muqun_gateway::connectivity::transport;
        use serde_json::{json, Value};
        use tokio_tungstenite::tungstenite::Message;

        let material = [0x5au8; 32];
        let transport_key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(material);
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (seen_resize_tx, seen_resize_rx) = std::sync::mpsc::channel();

        // Spawn an E2EE v2 /api/pty/ws peer verifying Desktop's exact upgrade headers,
        // per-frame AAD, open/input/resize frames, and exit handling.
        let server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let (tcp, _) = listener.accept().await.unwrap();

                let mut captured_nonce = None;
                let mut socket = tokio_tungstenite::accept_hdr_async(
                    tcp,
                    |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                     mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                        assert_eq!(req.uri().path(), "/api/pty/ws");
                        assert_eq!(
                            req.headers().get("x-muqun-transport").and_then(|v| v.to_str().ok()),
                            Some("1")
                        );
                        assert_eq!(
                            req.headers().get("x-muqun-device").and_then(|v| v.to_str().ok()),
                            Some("dev-desktop-test")
                        );
                        let env_b64 = req
                            .headers()
                            .get("x-muqun-envelope")
                            .and_then(|v| v.to_str().ok())
                            .unwrap();
                        let env_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .decode(env_b64)
                            .unwrap();
                        let env: transport::Envelope = serde_json::from_slice(&env_bytes).unwrap();
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_millis();
                        let pt = transport::open(
                            &material,
                            transport::Direction::Request,
                            b"GET /api/pty/ws",
                            &env,
                            now_ms,
                        )
                        .unwrap();
                        let payload: Value = serde_json::from_slice(&pt).unwrap();
                        assert_eq!(payload["token"], "remote-secret-token");
                        captured_nonce = Some(env.nonce);
                        resp.headers_mut()
                            .insert("x-muqun-transport", "1".parse().unwrap());
                        Ok(resp)
                    },
                )
                .await
                .unwrap();

                let nonce = captured_nonce.unwrap();
                let cid = "conn-desktop-pty-1";
                let server_key = transport::derive_ws_server_key(&material, cid, &nonce).unwrap();
                let client_key = transport::derive_ws_client_key(&material, cid, &nonce).unwrap();
                let mut send_seq = 0u64;
                let mut recv_seq = 0u64;

                let seal = |plain: &str, send_seq: &mut u64| -> String {
                    let s = *send_seq;
                    let aad = format!("GET /api/pty/ws\n{cid}\n{s}");
                    let c = transport::seal_stream_event(
                        &server_key,
                        s,
                        aad.as_bytes(),
                        plain.as_bytes(),
                    )
                    .unwrap();
                    *send_seq += 1;
                    if s == 0 {
                        json!({"cid": cid, "seq": s, "c": c}).to_string()
                    } else {
                        json!({"seq": s, "c": c}).to_string()
                    }
                };
                let open = |wire: &str, recv_seq: &mut u64| -> Value {
                    let v: Value = serde_json::from_str(wire).unwrap();
                    let s = *recv_seq;
                    assert_eq!(v["seq"].as_u64(), Some(s));
                    let aad = format!("GET /api/pty/ws\n{cid}\n{s}");
                    let pt = transport::open_stream_event(
                        &client_key,
                        s,
                        aad.as_bytes(),
                        v["c"].as_str().unwrap(),
                    )
                    .unwrap();
                    *recv_seq += 1;
                    serde_json::from_slice(&pt).unwrap()
                };

                // 1. Send hello
                socket
                    .send(Message::text(seal(
                        &json!({"t": "hello", "connection_id": cid, "protocol": 1}).to_string(),
                        &mut send_seq,
                    )))
                    .await
                    .unwrap();

                // 2. Receive open
                let open_msg = socket.next().await.unwrap().unwrap();
                let open_val = open(open_msg.to_text().unwrap(), &mut recv_seq);
                assert_eq!(open_val["t"], "open");
                assert_eq!(open_val["terminal_id"], "t7");
                assert!(open_val["history"].as_u64().is_some_and(|h| h > 0));
                assert!(open_val.get("persistent").is_none());

                // 3. Send opened + prompt output
                socket
                    .send(Message::text(seal(
                        &json!({"t": "opened", "cwd": "/srv/project", "terminal_id": "t7", "persistent": true})
                            .to_string(),
                        &mut send_seq,
                    )))
                    .await
                    .unwrap();
                socket
                    .send(Message::text(seal(
                        &json!({
                            "t": "output",
                            "data": base64::engine::general_purpose::STANDARD.encode(b"REMOTE_READY$ "),
                        })
                        .to_string(),
                        &mut send_seq,
                    )))
                    .await
                    .unwrap();

                // 4. Read resize + input, echo back, then exit 0
                let mut saw_input = false;
                let mut saw_resize = false;
                while let Some(Ok(Message::Text(wire))) = socket.next().await {
                    let msg = open(&wire, &mut recv_seq);
                    match msg["t"].as_str() {
                        Some("resize") => {
                            saw_resize = msg["cols"] == 100 && msg["rows"] == 32;
                            let _ = seen_resize_tx.send(saw_resize);
                        }
                        Some("input") => {
                            let raw = base64::engine::general_purpose::STANDARD
                                .decode(msg["data"].as_str().unwrap())
                                .unwrap();
                            let text = String::from_utf8_lossy(&raw);
                            if text.contains("nvim '/srv/project/main.rs'") {
                                saw_input = true;
                                socket
                                    .send(Message::text(seal(
                                        &json!({
                                            "t": "output",
                                            "data": base64::engine::general_purpose::STANDARD
                                                .encode(b"NVIM_OPENED_OK\r\n"),
                                        })
                                        .to_string(),
                                        &mut send_seq,
                                    )))
                                    .await
                                    .unwrap();
                            }
                        }
                        _ => {}
                    }
                    if saw_input && saw_resize {
                        socket
                            .send(Message::text(seal(
                                &json!({"t": "exit", "code": 0}).to_string(),
                                &mut send_seq,
                            )))
                            .await
                            .unwrap();
                        break;
                    }
                }
            });
        });

        let addr = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let gateway = crate::hub::LocalGateway {
            url: format!("http://{addr}"),
            token: "remote-secret-token".into(),
            device_id: Some("dev-desktop-test".into()),
            transport_key: Some(transport_key),
        };
        let session = Session::start_gateway(
            Some("studio-mac".into()),
            Spec {
                credentials: gateway_pty::fixed(gateway),
                terminal_id: Some("t7".into()),
                cwd: PathBuf::from("/srv/project"),
                size: Size {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 17,
                },
                label: None,
            },
            Colors {
                fg: crate::term::grid::Rgb(255, 255, 255),
                bg: crate::term::grid::Rgb(0, 0, 0),
                cursor: crate::term::grid::Rgb(255, 255, 255),
                selection: crate::term::grid::Rgb(64, 64, 64),
                ansi: [crate::term::grid::Rgb(128, 128, 128); 16],
            },
            Arc::new(|| {}),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if session
                .dump_plain_text()
                .is_some_and(|t| t.contains("REMOTE_READY$"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            session
                .dump_plain_text()
                .unwrap_or_default()
                .contains("REMOTE_READY$"),
            "remote prompt never reached libghostty-vt emulator"
        );

        session.send(Msg::Resize(Size {
            cols: 100,
            rows: 32,
            cell_w: 8,
            cell_h: 17,
        }));
        session.send(Msg::Text("nvim '/srv/project/main.rs'\n".into()));

        assert!(
            seen_resize_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or(false),
            "remote server did not receive resized dimensions"
        );
        while Instant::now() < deadline {
            if session.ended().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(session.ended(), Some(Ended::Shell(Exit::Code(0))));
        let frame = session.take_frame().expect("final remote frame published");
        let rendered: String = frame
            .grid
            .iter()
            .map(|row| row.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("NVIM_OPENED_OK"),
            "expected NVIM_OPENED_OK in final rendered frame, got: {rendered:?}"
        );
        server.join().unwrap();
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn gateway_reattach_applies_resize_during_handshake_without_80x24_wrapping() {
        use base64::Engine as _;
        use futures::{SinkExt as _, StreamExt as _};
        use muqun_gateway::connectivity::transport;
        use serde_json::{json, Value};
        use tokio_tungstenite::tungstenite::Message;

        let material = [0x6bu8; 32];
        let transport_key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(material);
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (ws_connected_tx, ws_connected_rx) = std::sync::mpsc::channel();
        let (release_hello_tx, release_hello_rx) = std::sync::mpsc::channel();
        let (open_dims_tx, open_dims_rx) = std::sync::mpsc::channel();
        let wide_line = format!("WIDE_{}_TAIL", "A".repeat(110));
        let wide_line_server = wide_line.clone();

        let server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let (tcp, _) = listener.accept().await.unwrap();

                let mut captured_nonce = None;
                let mut socket = tokio_tungstenite::accept_hdr_async(
                    tcp,
                    |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                     mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                        let env_b64 = req
                            .headers()
                            .get("x-muqun-envelope")
                            .and_then(|v| v.to_str().ok())
                            .unwrap();
                        let env_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .decode(env_b64)
                            .unwrap();
                        let env: transport::Envelope = serde_json::from_slice(&env_bytes).unwrap();
                        captured_nonce = Some(env.nonce);
                        resp.headers_mut()
                            .insert("x-muqun-transport", "1".parse().unwrap());
                        Ok(resp)
                    },
                )
                .await
                .unwrap();

                let nonce = captured_nonce.unwrap();
                let cid = "conn-reattach-resize-1";
                let server_key = transport::derive_ws_server_key(&material, cid, &nonce).unwrap();
                let client_key = transport::derive_ws_client_key(&material, cid, &nonce).unwrap();
                let mut send_seq = 0u64;
                let mut recv_seq = 0u64;
                let seal = |plain: &str, send_seq: &mut u64| -> String {
                    let s = *send_seq;
                    let aad = format!("GET /api/pty/ws\n{cid}\n{s}");
                    let c = transport::seal_stream_event(
                        &server_key,
                        s,
                        aad.as_bytes(),
                        plain.as_bytes(),
                    )
                    .unwrap();
                    *send_seq += 1;
                    if s == 0 {
                        json!({"cid": cid, "seq": s, "c": c}).to_string()
                    } else {
                        json!({"seq": s, "c": c}).to_string()
                    }
                };
                let open = |wire: &str, recv_seq: &mut u64| -> Value {
                    let v: Value = serde_json::from_str(wire).unwrap();
                    let s = *recv_seq;
                    let aad = format!("GET /api/pty/ws\n{cid}\n{s}");
                    let pt = transport::open_stream_event(
                        &client_key,
                        s,
                        aad.as_bytes(),
                        v["c"].as_str().unwrap(),
                    )
                    .unwrap();
                    *recv_seq += 1;
                    serde_json::from_slice(&pt).unwrap()
                };

                // Pause handshake before hello so the client's Msg::Resize(145x35)
                // arrives while Driver::connect is in flight.
                ws_connected_tx.send(()).unwrap();
                release_hello_rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();

                socket
                    .send(Message::text(seal(
                        &json!({"t": "hello", "connection_id": cid, "protocol": 1}).to_string(),
                        &mut send_seq,
                    )))
                    .await
                    .unwrap();

                let open_msg = socket.next().await.unwrap().unwrap();
                let open_val = open(open_msg.to_text().unwrap(), &mut recv_seq);
                assert_eq!(open_val["t"], "open");
                assert_eq!(open_val["terminal_id"], "t-reattach");
                open_dims_tx
                    .send((
                        open_val["cols"].as_u64().unwrap(),
                        open_val["rows"].as_u64().unwrap(),
                    ))
                    .unwrap();

                socket
                    .send(Message::text(seal(
                        &json!({
                            "t": "opened",
                            "cwd": "/srv/project",
                            "terminal_id": "t-reattach",
                            "persistent": true,
                        })
                        .to_string(),
                        &mut send_seq,
                    )))
                    .await
                    .unwrap();
                socket
                    .send(Message::text(seal(
                        &json!({
                            "t": "output",
                            "data": base64::engine::general_purpose::STANDARD
                                .encode(format!("{wide_line_server}\r\n")),
                        })
                        .to_string(),
                        &mut send_seq,
                    )))
                    .await
                    .unwrap();
                socket
                    .send(Message::text(seal(
                        &json!({"t": "exit", "code": 0}).to_string(),
                        &mut send_seq,
                    )))
                    .await
                    .unwrap();
            });
        });

        let addr = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let gateway = crate::hub::LocalGateway {
            url: format!("http://{addr}"),
            token: "remote-secret-token".into(),
            device_id: Some("dev-desktop-test".into()),
            transport_key: Some(transport_key),
        };
        let session = Session::start_gateway(
            None,
            Spec {
                credentials: gateway_pty::fixed(gateway),
                terminal_id: Some("t-reattach".into()),
                cwd: PathBuf::from("/srv/project"),
                size: Size {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 17,
                },
                label: None,
            },
            Colors {
                fg: crate::term::grid::Rgb(255, 255, 255),
                bg: crate::term::grid::Rgb(0, 0, 0),
                cursor: crate::term::grid::Rgb(255, 255, 255),
                selection: crate::term::grid::Rgb(64, 64, 64),
                ansi: [crate::term::grid::Rgb(128, 128, 128); 16],
            },
            Arc::new(|| {}),
        )
        .unwrap();

        ws_connected_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        session.send(Msg::Resize(Size {
            cols: 145,
            rows: 35,
            cell_w: 8,
            cell_h: 17,
        }));
        // Synchronize with emulate_gateway so Out::Resize(145x35) is queued
        // before releasing the handshake.
        let _ = session.dump_plain_text();
        release_hello_tx.send(()).unwrap();

        let (cols, rows) = open_dims_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            (cols, rows),
            (145, 35),
            "open frame must carry drained resize dimensions instead of stale 80x24"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if session.ended().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(session.ended(), Some(Ended::Shell(Exit::Code(0))));
        let frame = session.take_frame().expect("final frame published");
        assert_eq!((frame.cols, frame.rows), (145, 35));
        assert!(
            frame
                .grid
                .iter()
                .any(|row| row.plain_text().contains(&wide_line)),
            "120-column line must sit unbroken on a single row at 145x35, got: {:?}",
            frame
                .grid
                .iter()
                .map(|r| r.plain_text())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        );
        server.join().unwrap();
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn gateway_reattach_applies_resize_before_opened_and_sends_resize_before_input() {
        use base64::Engine as _;
        use futures::{SinkExt as _, StreamExt as _};
        use muqun_gateway::connectivity::transport;
        use serde_json::{json, Value};
        use tokio_tungstenite::tungstenite::Message;

        let material = [0x7cu8; 32];
        let transport_key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(material);
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (open_seen_tx, open_seen_rx) = std::sync::mpsc::channel();
        let (release_opened_tx, release_opened_rx) = std::sync::mpsc::channel();
        let (wire_order_tx, wire_order_rx) = std::sync::mpsc::channel();
        let wide_line = format!("POST_{}_DONE", "B".repeat(110));
        let wide_line_server = wide_line.clone();

        let server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let (tcp, _) = listener.accept().await.unwrap();

                let mut captured_nonce = None;
                let mut socket = tokio_tungstenite::accept_hdr_async(
                    tcp,
                    |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                     mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                        let env_b64 = req
                            .headers()
                            .get("x-muqun-envelope")
                            .and_then(|v| v.to_str().ok())
                            .unwrap();
                        let env_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .decode(env_b64)
                            .unwrap();
                        let env: transport::Envelope = serde_json::from_slice(&env_bytes).unwrap();
                        captured_nonce = Some(env.nonce);
                        resp.headers_mut()
                            .insert("x-muqun-transport", "1".parse().unwrap());
                        Ok(resp)
                    },
                )
                .await
                .unwrap();

                let nonce = captured_nonce.unwrap();
                let cid = "conn-reattach-mid-opened";
                let server_key = transport::derive_ws_server_key(&material, cid, &nonce).unwrap();
                let client_key = transport::derive_ws_client_key(&material, cid, &nonce).unwrap();
                let mut send_seq = 0u64;
                let mut recv_seq = 0u64;
                let seal = |plain: &str, send_seq: &mut u64| -> String {
                    let s = *send_seq;
                    let aad = format!("GET /api/pty/ws\n{cid}\n{s}");
                    let c = transport::seal_stream_event(
                        &server_key,
                        s,
                        aad.as_bytes(),
                        plain.as_bytes(),
                    )
                    .unwrap();
                    *send_seq += 1;
                    if s == 0 {
                        json!({"cid": cid, "seq": s, "c": c}).to_string()
                    } else {
                        json!({"seq": s, "c": c}).to_string()
                    }
                };
                let open = |wire: &str, recv_seq: &mut u64| -> Value {
                    let v: Value = serde_json::from_str(wire).unwrap();
                    let s = *recv_seq;
                    let aad = format!("GET /api/pty/ws\n{cid}\n{s}");
                    let pt = transport::open_stream_event(
                        &client_key,
                        s,
                        aad.as_bytes(),
                        v["c"].as_str().unwrap(),
                    )
                    .unwrap();
                    *recv_seq += 1;
                    serde_json::from_slice(&pt).unwrap()
                };

                socket
                    .send(Message::text(seal(
                        &json!({"t": "hello", "connection_id": cid, "protocol": 1}).to_string(),
                        &mut send_seq,
                    )))
                    .await
                    .unwrap();

                let open_msg = socket.next().await.unwrap().unwrap();
                let open_val = open(open_msg.to_text().unwrap(), &mut recv_seq);
                assert_eq!(open_val["t"], "open");
                assert_eq!(
                    (open_val["cols"].as_u64(), open_val["rows"].as_u64()),
                    (Some(80), Some(24))
                );

                // Pause before sending `opened`: client queues Resize(145x35) and Input while awaiting opened.
                open_seen_tx.send(()).unwrap();
                release_opened_rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();

                socket
                    .send(Message::text(seal(
                        &json!({
                            "t": "opened",
                            "cwd": "/srv/project",
                            "terminal_id": "t-mid",
                            "persistent": true,
                        })
                        .to_string(),
                        &mut send_seq,
                    )))
                    .await
                    .unwrap();

                let mut seen = Vec::new();
                while let Some(Ok(Message::Text(wire))) = socket.next().await {
                    let msg = open(&wire, &mut recv_seq);
                    seen.push(msg.clone());
                    if msg["t"] == "input" {
                        socket
                            .send(Message::text(seal(
                                &json!({
                                    "t": "output",
                                    "data": base64::engine::general_purpose::STANDARD
                                        .encode(format!("{wide_line_server}\r\n")),
                                })
                                .to_string(),
                                &mut send_seq,
                            )))
                            .await
                            .unwrap();
                        socket
                            .send(Message::text(seal(
                                &json!({"t": "exit", "code": 0}).to_string(),
                                &mut send_seq,
                            )))
                            .await
                            .unwrap();
                        break;
                    }
                }
                wire_order_tx.send(seen).unwrap();
            });
        });

        let addr = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let gateway = crate::hub::LocalGateway {
            url: format!("http://{addr}"),
            token: "remote-secret-token".into(),
            device_id: Some("dev-desktop-test".into()),
            transport_key: Some(transport_key),
        };
        let session = Session::start_gateway(
            None,
            Spec {
                credentials: gateway_pty::fixed(gateway),
                terminal_id: Some("t-mid".into()),
                cwd: PathBuf::from("/srv/project"),
                size: Size {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 17,
                },
                label: None,
            },
            Colors {
                fg: crate::term::grid::Rgb(255, 255, 255),
                bg: crate::term::grid::Rgb(0, 0, 0),
                cursor: crate::term::grid::Rgb(255, 255, 255),
                selection: crate::term::grid::Rgb(64, 64, 64),
                ansi: [crate::term::grid::Rgb(128, 128, 128); 16],
            },
            Arc::new(|| {}),
        )
        .unwrap();

        open_seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        session.send(Msg::Text("nvim file.rs\n".into()));
        session.send(Msg::Resize(Size {
            cols: 145,
            rows: 35,
            cell_w: 8,
            cell_h: 17,
        }));
        let _ = session.dump_plain_text();
        release_opened_tx.send(()).unwrap();

        let seen = wire_order_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            seen.len() >= 2,
            "expected resize + input after opened, got: {seen:?}"
        );
        assert_eq!(seen[0]["t"], "resize");
        assert_eq!(
            (seen[0]["cols"].as_u64(), seen[0]["rows"].as_u64()),
            (Some(145), Some(35))
        );
        assert_eq!(seen[1]["t"], "input");

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if session.ended().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(session.ended(), Some(Ended::Shell(Exit::Code(0))));
        let frame = session.take_frame().expect("final frame published");
        assert_eq!((frame.cols, frame.rows), (145, 35));
        assert!(
            frame
                .grid
                .iter()
                .any(|row| row.plain_text().contains(&wide_line)),
            "120-column output after FinishReattach must render at 145x35 without 80-col wrapping"
        );
        server.join().unwrap();
    }
}
