//! Which privacy-protected places terminal commands can open on macOS
//! (`/api/system/terminal-access`).
//!
//! macOS attributes what a program in a terminal does to the terminal service
//! (`Muqun Terminal`), not to the Desktop or the Gateway, and asks the user once
//! per place: Documents, Desktop, Downloads, external disks. Nothing here reads
//! a protected place unless asked to `check`: a read of a place the user has
//! not answered for *is* the request, so the check raises the system prompts
//! (while the user is looking, from the Desktop's "Allow now"), and the last
//! result is kept for status without asking again.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::platform::http::{api_error, require_pairing_manager};
use crate::terminal::backend::herdr_core::server;
use crate::terminal::shell_word::shell_word;
use crate::{ApiResult, AppState};

pub(crate) const PATH: &str = "/api/system/terminal-access";
const RECORD: &str = "terminal-access.json";
/// A prompt nobody answers gives up after about 20 s; one waiting for the user
/// holds the read until they answer, within a client's 120 s request limit.
const CHECK_TIMEOUT: Duration = Duration::from_secs(100);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Location {
    pub id: String,
    pub path: String,
    /// `allowed`, `denied`, `missing` or `unknown` (no answer in time).
    pub state: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Record {
    checked_ms: Option<u64>,
    locations: Vec<Location>,
}

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    router
        .route(PATH, get(status))
        .route(&format!("{PATH}/check"), post(check))
}

fn record_file() -> anyhow::Result<PathBuf> {
    Ok(crate::platform::store::state_dir()?.join(RECORD))
}

fn view(record: &Record) -> Value {
    json!({
        "supported": cfg!(target_os = "macos"),
        "name": server::EXECUTABLE,
        "checked_ms": record.checked_ms,
        "locations": record.locations,
    })
}

async fn status(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    require_pairing_manager(&state, &headers)?;
    let record = record_file()
        .ok()
        .and_then(|file| std::fs::read(file).ok())
        .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
        .unwrap_or_default();
    Ok(Json(view(&record)))
}

async fn check(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    require_pairing_manager(&state, &headers)?;
    if !cfg!(target_os = "macos") {
        return Err(api_error(
            StatusCode::NOT_IMPLEMENTED,
            "feature_unsupported",
            "folder access is a macOS privacy setting",
        ));
    }
    let unavailable = |error: anyhow::Error| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "terminals_unavailable",
            &format!("{error:#}"),
        )
    };
    let places = places(&dirs::home_dir().unwrap_or_default());
    let locations = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Location>> {
        let socket = server::default_socket()?;
        let root = server::binary_root()?;
        let output = server::exec_in_server(&socket, &root, &probe_script(&places), CHECK_TIMEOUT)?;
        Ok(classify(&places, &output))
    })
    .await
    .map_err(|error| unavailable(error.into()))?
    .map_err(unavailable)?;
    let record = Record {
        checked_ms: Some(crate::now_unix_ms() as u64),
        locations,
    };
    if let Ok(file) = record_file() {
        let _ = crate::platform::store::write_secret_file(
            &file,
            serde_json::to_vec(&record).unwrap_or_default().as_slice(),
        );
    }
    Ok(Json(view(&record)))
}

/// The places to check: the three protected home folders, and every mounted
/// local volume under `/Volumes` other than the startup disk. Network volumes
/// are left out (a separate permission nobody needs to be asked for here).
fn places(home: &Path) -> Vec<(String, PathBuf)> {
    let mut places = vec![
        ("documents".to_owned(), home.join("Documents")),
        ("desktop".to_owned(), home.join("Desktop")),
        ("downloads".to_owned(), home.join("Downloads")),
    ];
    if let Ok(volumes) = std::fs::read_dir("/Volumes") {
        let mut found: Vec<PathBuf> = volumes
            .flatten()
            .map(|entry| entry.path())
            // The startup disk appears as a symlink to `/`.
            .filter(|path| path.symlink_metadata().is_ok_and(|m| m.is_dir()))
            .filter(|path| !is_network_volume(path))
            .collect();
        found.sort();
        places.extend(found.into_iter().map(|path| ("volume".to_owned(), path)));
    }
    places
}

#[cfg(target_os = "macos")]
fn is_network_volume(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `fs` is a valid out pointer.
    if unsafe { libc::statfs(c_path.as_ptr(), fs.as_mut_ptr()) } != 0 {
        return true;
    }
    // SAFETY: statfs succeeded and filled `fs`.
    let fs = unsafe { fs.assume_init() };
    let name: Vec<u8> = fs
        .f_fstypename
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    matches!(
        name.as_slice(),
        b"smbfs" | b"afpfs" | b"nfs" | b"webdav" | b"ftp"
    )
}

#[cfg(not(target_os = "macos"))]
fn is_network_volume(_path: &Path) -> bool {
    false
}

/// Lists every place at once (each in the background, so prompts come up
/// together) and prints `<index> allowed|denied|missing` per place.
fn probe_script(places: &[(String, PathBuf)]) -> String {
    let mut script = String::new();
    for (index, (_, path)) in places.iter().enumerate() {
        let path = shell_word(&path.to_string_lossy());
        script.push_str(&format!(
            "( if [ ! -e {path} ]; then echo '{index} missing'; \
             elif ls {path} >/dev/null 2>&1; then echo '{index} allowed'; \
             else echo '{index} denied'; fi ) &\n"
        ));
    }
    script.push_str("wait\n");
    script
}

/// Each place's state from the probe's output; one it printed nothing for
/// (the check ran out of time or could not run) is `unknown`.
fn classify(places: &[(String, PathBuf)], output: &str) -> Vec<Location> {
    places
        .iter()
        .enumerate()
        .map(|(index, (id, path))| {
            let state = output
                .lines()
                .filter_map(|line| line.trim().split_once(' '))
                .find(|(at, _)| at.parse() == Ok(index))
                .map(|(_, state)| state)
                .filter(|state| matches!(*state, "allowed" | "denied" | "missing"))
                .unwrap_or("unknown");
            Location {
                id: id.clone(),
                path: path.to_string_lossy().into_owned(),
                state: state.to_owned(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe really runs (with `sh`, here on scratch directories), and a
    /// place without an answer is never reported as allowed.
    #[test]
    fn the_probe_reports_each_place_and_never_guesses() {
        let scratch = tempfile::tempdir().unwrap();
        let open = scratch.path().join("open dir");
        std::fs::create_dir(&open).unwrap();
        let shut = scratch.path().join("shut");
        std::fs::create_dir(&shut).unwrap();
        std::fs::set_permissions(&shut, std::os::unix::fs::PermissionsExt::from_mode(0o000))
            .unwrap();
        let places = vec![
            ("documents".to_owned(), open.clone()),
            ("desktop".to_owned(), shut.clone()),
            ("downloads".to_owned(), scratch.path().join("absent")),
        ];
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(probe_script(&places))
            .output()
            .unwrap();
        let states: Vec<_> = classify(&places, &String::from_utf8_lossy(&out.stdout))
            .into_iter()
            .map(|l| l.state)
            .collect();
        std::fs::set_permissions(&shut, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        // Root can list a 000 directory; the denial is then not observable.
        let expected_shut = if nix_is_root() { "allowed" } else { "denied" };
        assert_eq!(states, ["allowed", expected_shut, "missing"]);

        let partial = classify(&places, "0 allowed\n7 allowed\n1 maybe\n");
        assert_eq!(
            partial.iter().map(|l| l.state.as_str()).collect::<Vec<_>>(),
            ["allowed", "unknown", "unknown"]
        );
    }

    fn nix_is_root() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
}
