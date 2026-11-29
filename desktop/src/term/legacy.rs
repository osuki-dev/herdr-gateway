//! The terminal service older Desktops ran themselves
//! (`muqun-desktop --term-daemon`). Desktop no longer starts or attaches to
//! it, and its shells cannot move into Gateway; when one is still running,
//! the owner is told once.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::model::inbox::{Inbox, UiAction, Update};

/// Where that service listened (its `MUQUN_TERM_SOCKET_PATH` override, else
/// `<config>/muqun-desktop/term.sock`).
fn socket() -> PathBuf {
    if let Some(path) = std::env::var_os("MUQUN_TERM_SOCKET_PATH").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("muqun-desktop")
        .join("term.sock")
}

#[cfg(unix)]
fn running(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

#[cfg(not(unix))]
fn running(_socket: &Path) -> bool {
    false
}

/// Off the UI thread: if the old service answers and the owner was not told
/// yet, say that its terminals are no longer managed here.
pub fn notice_once(state_dir: PathBuf, inbox: Arc<Inbox>) {
    std::thread::spawn(move || {
        let marker = state_dir.join("legacy-terminals-notice.shown");
        let socket = socket();
        if marker.exists() || !running(&socket) {
            return;
        }
        inbox.push(Update::Ui(UiAction::Toast {
            title: "Old Muqun terminals are no longer managed".into(),
            detail: Some(format!(
                "Terminals now run in Muqun Gateway. The terminal service an older Desktop \
                 started ({}) is still running; its shells keep running until you exit them \
                 or stop it, but Desktop will not show them again.",
                socket.display()
            )),
        }));
        let _ = std::fs::create_dir_all(&state_dir);
        let _ = std::fs::write(marker, b"");
    });
}
