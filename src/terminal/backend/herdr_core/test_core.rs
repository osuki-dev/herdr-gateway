//! A real herdr-core server, started from the embedded executable on a scratch
//! socket and state directory, stopped (with every terminal it holds) when
//! dropped. Never the gateway's or the user's server.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) struct TestCore {
    dir: PathBuf,
    pub(crate) socket: PathBuf,
}

impl TestCore {
    pub(crate) fn start() -> Self {
        Self::start_from(None)
    }

    /// With `older`, that executable's server is started instead of the
    /// embedded one (as an install from before a gateway upgrade would have).
    pub(crate) fn start_from(older: Option<&Path>) -> Self {
        Self::start_with(older, false)
    }

    /// `foreign`: start `older` from where it is, as a herdr-core this gateway
    /// did not install.
    pub(crate) fn start_with(older: Option<&Path>, foreign: bool) -> Self {
        // Short and under /tmp: a Unix socket path must fit in `sun_path`.
        let dir = PathBuf::from(format!(
            "/tmp/mq-hc-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        ));
        std::fs::create_dir(&dir).unwrap();
        let run = dir.join("run");
        super::server::private_dir(&run).unwrap();
        let socket = run.join("hc.sock");
        let state = dir.join("state");
        let config = dir.join("config");
        std::fs::create_dir(&state).unwrap();
        std::fs::create_dir(&config).unwrap();
        let core = Self { dir, socket };
        match older {
            None => {
                core.ensure()
                    .expect("the embedded herdr-core starts on a scratch socket");
            }
            Some(older) => {
                // Where an earlier gateway would have written its copy.
                let binary = if foreign {
                    older.to_path_buf()
                } else {
                    let binary = super::server::binary_root()
                        .unwrap()
                        .join("0.0.0-older/herdr-core");
                    std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
                    std::fs::copy(older, &binary).unwrap();
                    binary
                };
                let status = std::process::Command::new(&binary)
                    .args(["--json", "server", "start"])
                    .env("HC_SESSION", super::server::SESSION)
                    .env("HC_SOCKET", &core.socket)
                    .env("XDG_STATE_HOME", core.dir.join("state"))
                    .env("XDG_CONFIG_HOME", core.dir.join("config"))
                    .stdout(std::process::Stdio::null())
                    .status()
                    .unwrap();
                assert!(status.success(), "the older herdr-core did not start");
            }
        }
        core
    }

    /// What the gateway does on each supervisor pass, against this server.
    pub(crate) fn ensure(&self) -> anyhow::Result<super::server::Running> {
        super::server::ensure_with(
            &self.socket,
            &super::server::binary_root().unwrap(),
            &[
                ("XDG_STATE_HOME", self.dir.join("state").as_path()),
                ("XDG_CONFIG_HOME", self.dir.join("config").as_path()),
            ],
        )
    }

    pub(crate) fn socket(&self) -> &Path {
        &self.socket
    }
}

impl Drop for TestCore {
    fn drop(&mut self) {
        use std::io::{BufRead as _, Write as _};
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&self.socket) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server.stop\",\"params\":{}}\n",
            );
            let mut line = String::new();
            let _ = std::io::BufReader::new(stream).read_line(&mut line);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.socket.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        // A shell's login hooks can still write into the scratch state just
        // after the server stops; remove until it stays gone.
        for _ in 0..10 {
            let _ = std::fs::remove_dir_all(&self.dir);
            std::thread::sleep(Duration::from_millis(300));
            if !self.dir.exists() {
                break;
            }
        }
    }
}
