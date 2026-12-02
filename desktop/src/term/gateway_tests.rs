//! Desktop terminals against a real Muqun Gateway: this workspace's
//! `muqun-gateway` executable, run with scratch config, state, home and
//! herdr-core socket (never the computer's own gateway or herdr-core), and
//! against a fake older gateway.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::engine::{Colors, Size};
use super::gateway_pty::{self, Credentials, Spec};
use super::grid::Rgb;
use super::session::{Ended, Msg, Session};
use crate::hub::LocalGateway;
use crate::platform::pty::Exit;

const SIZE: Size = Size {
    cols: 100,
    rows: 30,
    cell_w: 8,
    cell_h: 17,
};

fn colors() -> Colors {
    Colors {
        fg: Rgb(230, 230, 230),
        bg: Rgb(20, 20, 20),
        cursor: Rgb(255, 255, 255),
        selection: Rgb(60, 80, 120),
        ansi: [Rgb(128, 128, 128); 16],
    }
}

fn wait_for<T>(what: &str, within: Duration, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + within;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The workspace's gateway executable, built on demand when a
/// desktop-only test run did not build it.
fn gateway_executable() -> PathBuf {
    let profile_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent()?.parent().map(Path::to_path_buf))
        .expect("test executable lives under target/<profile>/deps");
    let exe = profile_dir.join("muqun-gateway");
    if !exe.is_file() {
        let status = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args(["build", "-p", "muqun-gateway", "--bin", "muqun-gateway"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .expect("cargo runs");
        assert!(status.success(), "could not build muqun-gateway");
    }
    exe
}

/// The `server_id` a [`TestGateway`] has.
pub(crate) const SERVER_ID: &str = "desktop-terminal-test";

/// A gateway with one herdr-core session on a scratch socket.
pub(crate) struct TestGateway {
    root: PathBuf,
    port: u16,
    child: Option<Child>,
}

impl TestGateway {
    pub(crate) fn start() -> Self {
        // Short and under /tmp: the socket path must fit in `sun_path`.
        let root = PathBuf::from(format!(
            "/tmp/mq-dg-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        ));
        for dir in ["config", "state", "home", "xdg", "bin", "run"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        use std::os::unix::fs::PermissionsExt as _;
        for dir in ["", "run"] {
            std::fs::set_permissions(root.join(dir), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        // Agents and other terminal servers are never probed for real.
        for name in [
            "tmux",
            "herdr",
            "tailscale",
            "claude",
            "codex",
            "opencode",
            "t3",
            "deepseek",
        ] {
            let stub = root.join("bin").join(name);
            std::fs::write(&stub, "#!/bin/sh\nexit 1\n").unwrap();
            std::fs::set_permissions(stub, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let config = serde_json::json!({
            "server_id": SERVER_ID, "label": "test",
            "listen": format!("127.0.0.1:{port}"), "public_url": format!("http://127.0.0.1:{port}"),
            "token_hash": admin_token_hash(),
            "sessions": [{"id": "hc", "label": "Terminal", "backend": "herdr-core"}],
            "autostart_backends": [], "opencode": {"enabled": false, "autostart": false},
            "deepseek": {"enabled": false}, "t3": {"enabled": false},
            "codex": {"enabled": false}, "agent_runtime": {"enabled": false}
        });
        std::fs::write(
            root.join("config/config.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        let pairing = serde_json::json!({"payload": {
            "kind": "muqun-gateway", "server_id": SERVER_ID, "label": "test",
            "url": format!("http://127.0.0.1:{port}"), "token": "unused",
            "transport_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE"
        }});
        std::fs::write(
            root.join("config/pairing.json"),
            serde_json::to_vec(&pairing).unwrap(),
        )
        .unwrap();
        let mut gateway = Self {
            root,
            port,
            child: None,
        };
        gateway.run();
        gateway
    }

    fn run(&mut self) {
        let root = &self.root;
        let path = format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let child = Command::new(gateway_executable())
            .arg("run")
            .current_dir(root)
            .env("HOME", root.join("home"))
            .env("CODEX_HOME", root.join("home/.codex"))
            .env("XDG_CONFIG_HOME", root.join("xdg/config"))
            .env("XDG_DATA_HOME", root.join("xdg/data"))
            .env("XDG_STATE_HOME", root.join("xdg/state"))
            .env("MUQUN_GATEWAY_CONFIG_DIR", root.join("config"))
            .env("MUQUN_GATEWAY_STATE_DIR", root.join("state"))
            // A debug gateway takes its terminal socket from here.
            .env(
                "MUQUN_GATEWAY_DEBUG_TERMINAL_SOCKET",
                root.join("run/hc.sock"),
            )
            .env("PATH", path)
            .env_remove("MUQUN_LOCAL_GATEWAY")
            .env_remove("INVOCATION_ID")
            .env_remove("JOURNAL_STREAM")
            .env_remove("NOTIFY_SOCKET")
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(root.join("gateway.out")).unwrap())
            .stderr(std::fs::File::create(root.join("gateway.err")).unwrap())
            .spawn()
            .expect("the gateway starts");
        let pid = child.id();
        self.child = Some(child);
        // Up when its own credential is published and kept terminals work.
        let gateway = wait_for(
            "the gateway's kept terminals",
            Duration::from_secs(60),
            || {
                let credential = self.credential()?;
                let published: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(self.root.join("state/local-client.json")).ok()?,
                )
                .ok()?;
                (published["pid"].as_u64() == Some(u64::from(pid))).then_some(())?;
                let caps = block_on(gateway_pty::capabilities(&credential)).ok()?;
                gateway_pty::offers_kept(&caps).then_some(credential)
            },
        );
        assert!(gateway.url.ends_with(&self.port.to_string()));
    }

    /// The gateway's own home directory.
    pub(crate) fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    pub(crate) fn credential(&self) -> Option<LocalGateway> {
        read_credential(&self.root.join("state/local-client.json"))
    }

    /// Read again on every connect, as the desktop does.
    fn credentials(&self) -> Credentials {
        let file = self.root.join("state/local-client.json");
        Arc::new(move || read_credential(&file))
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // SAFETY: plain signal to our own child.
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(10);
            while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn restart(&mut self) {
        self.stop();
        self.run();
    }
}

impl Drop for TestGateway {
    fn drop(&mut self) {
        self.stop();
        // herdr-core runs in its own unit: stop it (and every terminal it
        // holds) the way the gateway's own tests do.
        let socket = self.root.join("run/hc.sock");
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&socket) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server.stop\",\"params\":{}}\n",
            );
            let mut reply = [0u8; 256];
            let _ = stream.read(&mut reply);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while socket.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        for _ in 0..10 {
            let _ = std::fs::remove_dir_all(&self.root);
            if !self.root.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

/// The admin token is never used: only the local client's token is.
fn admin_token_hash() -> String {
    use base64::Engine as _;
    use sha2::Digest as _;
    let token = uuid::Uuid::new_v4().to_string();
    base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(token.as_bytes()))
}

fn read_credential(file: &Path) -> Option<LocalGateway> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn screen(session: &Session) -> String {
    session.dump_plain_text().unwrap_or_default()
}

/// The pid printed after `marker=` (not the echoed `marker=$$`).
fn pid_after(text: &str, marker: &str) -> Option<String> {
    let key = format!("{marker}=");
    text.match_indices(&key).find_map(|(at, _)| {
        let pid: String = text[at + key.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        (!pid.is_empty()).then_some(pid)
    })
}

/// The shell's pid as `marker` printed it.
fn printed_pid(session: &Session, marker: &str) -> String {
    wait_for(marker, Duration::from_secs(20), || {
        pid_after(&screen(session), marker)
    })
}

#[test]
fn a_kept_terminal_comes_back_with_its_shell_and_scrollback_after_a_gateway_restart() {
    let mut gateway = TestGateway::start();
    let session = Session::start_gateway(
        None,
        Spec {
            credentials: gateway.credentials(),
            terminal_id: None,
            cwd: PathBuf::from("/tmp"),
            size: SIZE,
            label: None,
        },
        colors(),
        Arc::new(|| {}),
    )
    .unwrap();
    let id = wait_for("the kept terminal's id", Duration::from_secs(20), || {
        session.terminal_id()
    });
    // Typed as keystrokes; `$$` is expanded by the shell, not echoed.
    session.send(Msg::Text("echo before=$$\r".into()));
    let pid = printed_pid(&session, "before");
    let token_before = gateway.credential().unwrap().token;

    gateway.restart();
    assert_ne!(
        gateway.credential().unwrap().token,
        token_before,
        "a new gateway process mints a new local token"
    );

    // The driver notices the lost socket, reads the new token and reattaches.
    session.send(Msg::Text("echo after=$$\r".into()));
    let resent = Instant::now();
    let pid_after = wait_for("the reattached shell", Duration::from_secs(40), || {
        let text = screen(&session);
        if !text.contains("after=") && resent.elapsed() > Duration::from_secs(2) {
            // Keystrokes typed while disconnected are dropped: type again.
            session.send(Msg::Text("echo after=$$\r".into()));
        }
        pid_after(&text, "after")
    });
    assert_eq!(pid_after, pid, "the same shell came back");
    assert!(
        screen(&session).contains(&format!("before={pid}")),
        "the scrollback came back with it"
    );
    assert_eq!(session.terminal_id().as_deref(), Some(id.as_str()));
    assert_eq!(session.ended(), None);

    // Closing the tab ends the terminal in the gateway.
    session.close_remote();
    let credential = gateway.credential().unwrap();
    wait_for(
        "the killed terminal to leave the list",
        Duration::from_secs(20),
        || {
            let listed = block_on(gateway_pty::list_desktop_terminals(&credential)).ok()??;
            (!listed.iter().any(|t| t.terminal_id == id)).then_some(())
        },
    );
}

/// A gateway from before kept terminals: `/api/meta` without their
/// capabilities, and a socket that drops without an `exit`.
struct OldGateway {
    url: String,
    opens: std::sync::mpsc::Receiver<serde_json::Value>,
}

impl OldGateway {
    fn start() -> Self {
        use futures::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;
        let (url_tx, url_rx) = std::sync::mpsc::channel();
        let (open_tx, opens) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                url_tx
                    .send(format!("http://{}", listener.local_addr().unwrap()))
                    .unwrap();
                loop {
                    let (mut tcp, _) = listener.accept().await.unwrap();
                    let mut head = [0u8; 64];
                    let n = tcp.peek(&mut head).await.unwrap();
                    if head[..n].starts_with(b"GET /api/meta") {
                        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                        let mut request = [0u8; 4096];
                        let _ = tcp.read(&mut request).await;
                        let body = r#"{"version":"0.9.0","capabilities":["remote_pty_v1"]}"#;
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = tcp.write_all(reply.as_bytes()).await;
                        continue;
                    }
                    let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    socket
                        .send(Message::text(r#"{"t":"hello","protocol":1}"#))
                        .await
                        .unwrap();
                    let Some(Ok(Message::Text(open))) = socket.next().await else {
                        continue;
                    };
                    open_tx.send(serde_json::from_str(&open).unwrap()).unwrap();
                    socket
                        .send(Message::text(r#"{"t":"opened","cwd":"/tmp"}"#))
                        .await
                        .unwrap();
                    // The connection goes; the shell with it. No `exit`.
                    drop(socket);
                }
            });
        });
        Self {
            url: url_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            opens,
        }
    }
}

#[test]
fn an_old_gateway_gets_an_ephemeral_open_and_a_lost_socket_is_not_a_clean_exit() {
    let old = OldGateway::start();
    let session = Session::start_gateway(
        None,
        Spec {
            credentials: gateway_pty::fixed(LocalGateway {
                url: old.url.clone(),
                token: "local".into(),
                device_id: None,
                transport_key: None,
            }),
            terminal_id: None,
            cwd: PathBuf::from("/tmp"),
            size: SIZE,
            label: Some("build".into()),
        },
        colors(),
        Arc::new(|| {}),
    )
    .unwrap();
    let open = old.opens.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(open["t"], "open");
    for kept_only in ["persistent", "origin", "label", "terminal_id"] {
        assert!(open.get(kept_only).is_none(), "{kept_only} sent: {open}");
    }
    let ended = wait_for("the session to end", Duration::from_secs(10), || {
        session.ended()
    });
    assert!(matches!(ended, Ended::Lost(_)), "{ended:?}");
    assert_ne!(ended, Ended::Shell(Exit::Code(0)));
    assert!(session.terminal_id().is_none());
}

/// `POST /api/pty/terminals` with `origin`, as another client would.
fn create(gateway: &TestGateway, origin: &str) -> String {
    let credential = gateway.credential().unwrap();
    let (status, body) = block_on(async {
        crate::hub::RemoteHub::for_gateway(credential)
            .unwrap()
            .status_json(
                reqwest::Method::POST,
                &["api", "pty", "terminals"],
                &[],
                Some(serde_json::json!({"cwd": "/tmp", "origin": origin})),
            )
            .await
            .unwrap()
    });
    assert_eq!(status, 201, "{body}");
    body["terminal_id"].as_str().unwrap().to_owned()
}

#[test]
fn a_launch_restores_only_saved_terminals_the_gateway_lists_as_the_desktops() {
    use super::kept_tabs::{restorable, KeptTab};
    let gateway = TestGateway::start();
    let saved_desktop = create(&gateway, gateway_pty::ORIGIN);
    let unsaved_desktop = create(&gateway, gateway_pty::ORIGIN);
    let saved_task = create(&gateway, "task");
    let tab = |id: &str| KeptTab {
        terminal_id: id.into(),
        computer: None,
        cwd: PathBuf::from("/tmp"),
        title: None,
        editor_workspace: None,
        editor_kind: None,
        editor_ipc: None,
    };
    // A saved id may since name another client's terminal, or none.
    let saved = vec![tab(&saved_desktop), tab(&saved_task), tab("t999")];

    let restored = block_on(restorable(&gateway.credentials(), saved.clone())).unwrap();
    assert_eq!(restored, vec![tab(&saved_desktop)]);
    assert!(!restored.iter().any(|t| t.terminal_id == unsaved_desktop));

    // No answer is not an empty answer: nothing is forgotten.
    assert!(block_on(restorable(&gateway_pty::nowhere(), saved)).is_err());
}

#[test]
fn the_local_hub_signs_in_again_after_a_gateway_restart() {
    use crate::hub::SessionHub as _;
    let mut gateway = TestGateway::start();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let hub = rt.block_on(async {
        crate::hub::RemoteHub::start_following(gateway.credential().unwrap(), gateway.credentials())
            .unwrap()
    });
    assert!(rt.block_on(hub.gateway_version()).unwrap().is_some());

    gateway.restart();
    assert!(
        rt.block_on(hub.gateway_version()).unwrap().is_some(),
        "the new process's token is read and used"
    );
}
