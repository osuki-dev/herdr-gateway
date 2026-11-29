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
        super::server::ensure_with(
            &core.socket,
            &core.dir.join("bin"),
            &[
                ("XDG_STATE_HOME", state.as_path()),
                ("XDG_CONFIG_HOME", config.as_path()),
            ],
        )
        .expect("the embedded herdr-core starts on a scratch socket");
        core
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
        // A shell's last writes (its login hooks) can land just after it ends.
        std::thread::sleep(Duration::from_millis(200));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
