//! The CLI's admin requests (the readiness probe of start/restart/update rides
//! the same path) against a real gateway on scratch state, for every way a
//! gateway can be told to listen. The admin token is honoured from loopback
//! only, so a gateway on a LAN or tailnet address must still be reachable by
//! its own CLI.
#![cfg(unix)]

use std::fs;
use std::net::{IpAddr, TcpListener, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::json;
use sha2::{Digest as _, Sha256};

struct Scratch {
    root: PathBuf,
    gateway: Option<Child>,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(mut gateway) = self.gateway.take() {
            let _ = gateway.kill();
            let _ = gateway.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Scratch {
    fn new(listen: &str) -> Self {
        let root = std::env::temp_dir().join(format!("muqun-probe-{}", uuid::Uuid::new_v4()));
        for dir in ["config", "state", "home"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let token = "scratch-admin-token";
        let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(token));
        fs::write(
            root.join("config/config.json"),
            json!({
                "server_id": "probe", "label": "probe", "listen": listen,
                "public_url": format!("http://{listen}"), "token_hash": hash,
                "sessions": [],
                "opencode": {"enabled": false, "autostart": false},
                "deepseek": {"enabled": false}, "t3": {"enabled": false},
                "codex": {"enabled": false}, "agent_runtime": {"enabled": false}
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            root.join("config/pairing.json"),
            json!({"payload": {
                "kind": "muqun-gateway", "server_id": "probe", "label": "probe",
                "url": format!("http://{listen}"), "token": token,
                "transport_key": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([1_u8; 32])
            }})
            .to_string(),
        )
        .unwrap();
        Self {
            root,
            gateway: None,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_muqun-gateway"));
        command
            .args(args)
            .env_clear()
            .current_dir(&self.root)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config"))
            .env("XDG_DATA_HOME", self.root.join("xdg-data"))
            .env("XDG_STATE_HOME", self.root.join("xdg-state"))
            .env("MUQUN_GATEWAY_CONFIG_DIR", self.root.join("config"))
            .env("MUQUN_GATEWAY_STATE_DIR", self.root.join("state"))
            .env("PATH", "/usr/bin:/bin")
            .env("LC_CTYPE", "C.UTF-8")
            .env(
                "MUQUN_GATEWAY_DEBUG_TERMINAL_SOCKET",
                self.root.join("no-such-dir/hc.sock"),
            )
            .stdin(Stdio::null());
        command
    }

    fn start(&mut self) {
        let log = fs::File::create(self.root.join("run.log")).unwrap();
        self.gateway = Some(
            self.command(&["run"])
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
    }

    /// Ask the running gateway something through the CLI's admin request.
    fn admin_ok(&self) -> Result<(), String> {
        let output = self.command(&["peers", "list"]).output().unwrap();
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    fn wait_until_answered(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        // `peers list` waits up to a minute on a listener that never answers
        // (the squatter below), so ask only once the gateway has published
        // where it listens.
        while !self.root.join("state/local-client.json").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let mut last = String::new();
        while Instant::now() < deadline {
            match self.admin_ok() {
                Ok(()) => return,
                Err(error) => last = error,
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!(
            "the CLI never got an answer from the gateway: {last}\n{}\nlocal-client: {}",
            fs::read_to_string(self.root.join("run.log")).unwrap_or_default(),
            fs::read_to_string(self.root.join("state/local-client.json")).unwrap_or_default()
        );
    }
}

/// A listener on `address` that records every byte it is sent.
fn squat(address: (&str, u16)) -> std::sync::Arc<std::sync::Mutex<Vec<u8>>> {
    use std::io::Read as _;
    let listener = TcpListener::bind(address).unwrap();
    let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = received.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let sink = sink.clone();
            std::thread::spawn(move || {
                let mut stream = stream;
                stream
                    .set_read_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                let mut buffer = [0_u8; 4096];
                while let Ok(n) = stream.read(&mut buffer) {
                    if n == 0 {
                        break;
                    }
                    sink.lock().unwrap().extend_from_slice(&buffer[..n]);
                }
            });
        }
    });
    received
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// This computer's address on its default route (a LAN or tailnet address),
/// found without sending anything. `None` on a machine with only loopback.
fn own_address(target: &str) -> Option<IpAddr> {
    let socket = UdpSocket::bind(if target.contains(':') && target.starts_with('[') {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    })
    .ok()?;
    socket.connect(target).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

fn check(listen: &str) {
    let mut scratch = Scratch::new(listen);
    scratch.start();
    scratch.wait_until_answered();
}

#[test]
fn a_gateway_listening_on_every_address_answers_its_cli() {
    check(&format!("0.0.0.0:{}", free_port()));
}

#[test]
fn a_gateway_listening_on_loopback_answers_its_cli() {
    check(&format!("127.0.0.1:{}", free_port()));
}

#[test]
fn a_gateway_listening_on_a_lan_or_tailnet_address_answers_its_cli() {
    let Some(ip) = own_address("192.0.2.1:9") else {
        eprintln!("skipped: this machine has no non-loopback IPv4 address");
        return;
    };
    check(&format!("{ip}:{}", free_port()));
}

#[test]
fn a_gateway_on_a_non_loopback_address_whose_port_loopback_already_holds_answers_its_cli() {
    let Some(ip) = own_address("192.0.2.1:9") else {
        eprintln!("skipped: this machine has no non-loopback IPv4 address");
        return;
    };
    // Something else on 127.0.0.1 holds the configured port, so the gateway's
    // loopback listener takes another and records it.
    let port = free_port();
    let squatter = squat(("127.0.0.1", port));
    let mut scratch = Scratch::new(&format!("{ip}:{port}"));
    scratch.start();
    scratch.wait_until_answered();
    scratch.admin_ok().unwrap();
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        squatter.lock().unwrap().is_empty(),
        "a process squatting the configured port was sent {:?}",
        String::from_utf8_lossy(&squatter.lock().unwrap())
    );
}

/// A record left by a gateway that is gone must not point the admin token at
/// whatever took its port.
#[test]
fn a_stale_record_never_sends_the_admin_token_anywhere() {
    let Some(ip) = own_address("192.0.2.1:9") else {
        eprintln!("skipped: this machine has no non-loopback IPv4 address");
        return;
    };
    let port = free_port();
    let squatter = squat(("127.0.0.1", port));
    let scratch = Scratch::new(&format!("{ip}:{port}"));
    fs::write(
        scratch.root.join("state/local-client.json"),
        json!({"url": format!("http://127.0.0.1:{port}"), "token": "t", "pid": 999_999})
            .to_string(),
    )
    .unwrap();
    assert!(scratch.admin_ok().is_err());
    std::thread::sleep(Duration::from_millis(700));
    assert!(squatter.lock().unwrap().is_empty());
}

#[test]
fn a_gateway_listening_on_a_global_ipv6_address_answers_its_cli() {
    let Some(ip) = own_address("[2001:db8::1]:9") else {
        eprintln!("skipped: this machine has no non-loopback IPv6 address");
        return;
    };
    check(&format!("[{ip}]:{}", free_port()));
}
