//! Cross-computer encrypted file transfer (`files.transfer`) and Git state
//! sync (`git.sync`) over Gateway's paired `PeerClient` E2EE transport.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::connectivity::authority::DeviceKind;
use crate::fleet::peer_client::{PeerClient, PeerError};
use crate::fleet::peers::Peer;
use crate::{api_error, ApiResult, AppState};

pub(crate) const TRANSFER_CAPABILITY: &str = "mcp_file_transfer_v1";
pub(crate) const GIT_SYNC_CAPABILITY: &str = "mcp_git_sync_v1";

/// 2 MiB raw binary chunk (~2.67 MiB base64 JSON), sized to stay within
/// [`MAX_TRANSFER_REQUEST_BYTES`] and `PeerClient`'s sealed response ceiling.
pub(crate) const TRANSFER_CHUNK_BYTES: usize = 2 * 1024 * 1024;
/// Plaintext HTTP JSON body ceiling for chunk upload and git apply routes.
pub(crate) const MAX_TRANSFER_REQUEST_BYTES: usize = 4 * 1024 * 1024;

pub(crate) const PUSH_INIT_PATH: &str = "/api/mcp/files/transfer/push/init";
pub(crate) const PUSH_CHUNK_PATH: &str = "/api/mcp/files/transfer/push/chunk";
pub(crate) const PUSH_COMPLETE_PATH: &str = "/api/mcp/files/transfer/push/complete";
pub(crate) const PULL_STAT_PATH: &str = "/api/mcp/files/transfer/pull/stat";
pub(crate) const PULL_CHUNK_PATH: &str = "/api/mcp/files/transfer/pull/chunk";

pub(crate) const GIT_INSPECT_PATH: &str = "/api/mcp/git/inspect";
pub(crate) const GIT_PREPARE_PATH: &str = "/api/mcp/git/prepare";
pub(crate) const GIT_APPLY_PATH: &str = "/api/mcp/git/apply";
pub(crate) const GIT_CLEANUP_PATH: &str = "/api/mcp/git/cleanup";

const HASH_BUFFER_BYTES: usize = 64 * 1024;
const GIT_SYNC_TEMP_PREFIX: &str = "muqun-git-sync-";
const PART_FILE_PREFIX: &str = ".muqun-part-";

const SENSITIVE_DOT_SEGMENTS: &[&str] = &[
    ".ssh", ".gnupg", ".aws", ".kube", ".docker", ".netrc", ".npmrc", ".pypirc",
];

pub(crate) fn is_large_transfer_path(path: &str) -> bool {
    path == PUSH_CHUNK_PATH || path == GIT_APPLY_PATH
}

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    router
        .route(PUSH_INIT_PATH, post(push_init_route))
        .route(
            PUSH_CHUNK_PATH,
            post(push_chunk_route).layer(DefaultBodyLimit::max(MAX_TRANSFER_REQUEST_BYTES)),
        )
        .route(PUSH_COMPLETE_PATH, post(push_complete_route))
        .route(PULL_STAT_PATH, post(pull_stat_route))
        .route(PULL_CHUNK_PATH, post(pull_chunk_route))
        .route(GIT_INSPECT_PATH, post(git_inspect_route))
        .route(GIT_PREPARE_PATH, post(git_prepare_route))
        .route(
            GIT_APPLY_PATH,
            post(git_apply_route).layer(DefaultBodyLimit::max(MAX_TRANSFER_REQUEST_BYTES)),
        )
        .route(GIT_CLEANUP_PATH, post(git_cleanup_route))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransferError {
    pub code: String,
    pub message: String,
    pub status: StatusCode,
}

impl TransferError {
    fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            status,
        }
    }

    fn invalid(code: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn forbidden(code: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    fn not_found(code: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }

    fn conflict(code: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    fn unprocessable(code: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
    }

    fn internal(code: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, code, message)
    }

    fn into_api_error(self) -> (StatusCode, Json<Value>) {
        api_error(self.status, &self.code, &self.message)
    }

    fn from_peer(peer_name: &str, error: PeerError) -> Self {
        match error {
            PeerError::Unauthorized => Self::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                format!("{peer_name} no longer accepts this computer; link again from your phone."),
            ),
            PeerError::Unreachable(reason) => Self::new(
                StatusCode::BAD_GATEWAY,
                "machine_unreachable",
                format!("{peer_name} cannot be reached right now ({reason})."),
            ),
            PeerError::NoAnswer(reason) => Self::new(
                StatusCode::GATEWAY_TIMEOUT,
                "peer_no_answer",
                format!("{peer_name} did not answer in time ({reason})."),
            ),
            PeerError::Refused { status, code } => {
                let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
                let message = match code.as_str() {
                    "already_exists" => format!(
                        "Destination file already exists on {peer_name}; pass overwrite=true to replace it."
                    ),
                    "transfer_busy" => format!(
                        "Another transfer is already writing to that destination on {peer_name}."
                    ),
                    "integrity_mismatch" | "chunk_integrity_mismatch" => format!(
                        "File integrity check (SHA-256) failed while transferring with {peer_name}."
                    ),
                    "target_dirty" => format!(
                        "Destination Git working tree on {peer_name} has uncommitted changes; pass allow_dirty_target=true to discard and overwrite them."
                    ),
                    "peer_forbidden" => format!(
                        "{peer_name} does not accept remote requests from linked computers."
                    ),
                    "path_not_allowed" => {
                        format!("Path is not permitted by {peer_name}'s file transfer policy.")
                    }
                    "file_not_found" => format!("File or directory was not found on {peer_name}."),
                    "not_git_repo" => {
                        format!("Directory on {peer_name} is not a valid Git working tree.")
                    }
                    _ => format!("{peer_name} refused the request ({code}, HTTP {status})."),
                };
                Self::new(status_code, code, message)
            }
        }
    }
}

/// Active destination lock set preventing concurrent writes to the same target
/// or staging `.muqun-part-*` file.
static ACTIVE_TRANSFERS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn active_transfers() -> &'static Mutex<HashSet<PathBuf>> {
    ACTIVE_TRANSFERS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) struct TransferLockGuard {
    key: PathBuf,
}

impl Drop for TransferLockGuard {
    fn drop(&mut self) {
        active_transfers()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
    }
}

pub(crate) fn acquire_transfer_lock(target: &Path) -> Result<TransferLockGuard, TransferError> {
    let key = target.to_path_buf();
    let inserted = active_transfers()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key.clone());
    if !inserted {
        return Err(TransferError::conflict(
            "transfer_busy",
            "Another transfer is already writing to this destination",
        ));
    }
    Ok(TransferLockGuard { key })
}

#[derive(Debug, Clone)]
struct RootEntry {
    raw: PathBuf,
    canonical: PathBuf,
}

fn default_allowed_roots() -> Vec<RootEntry> {
    let mut candidates = Vec::new();
    if let Some(home) = dirs::home_dir() {
        candidates.push(home);
    }
    candidates.push(std::env::temp_dir());
    candidates.push(PathBuf::from("/tmp"));

    let mut out: Vec<RootEntry> = Vec::new();
    for raw in candidates {
        let Ok(canonical) = std::fs::canonicalize(&raw) else {
            continue;
        };
        if out
            .iter()
            .any(|entry| entry.raw == raw && entry.canonical == canonical)
        {
            continue;
        }
        out.push(RootEntry { raw, canonical });
    }
    out
}

fn canonical_temp_dir() -> Result<PathBuf, TransferError> {
    std::fs::canonicalize(std::env::temp_dir()).map_err(|e| {
        TransferError::internal("temp_dir_unavailable", format!("temp dir error: {e}"))
    })
}

fn expand_raw_path(raw: &str, home_override: Option<&Path>) -> Result<PathBuf, TransferError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(TransferError::forbidden(
            "path_not_allowed",
            "Path is empty or contains invalid characters",
        ));
    }
    let path = if trimmed == "~" || trimmed.starts_with("~/") {
        let home = home_override
            .map(Path::to_path_buf)
            .or_else(dirs::home_dir)
            .ok_or_else(|| {
                TransferError::forbidden("path_not_allowed", "Home directory is unavailable")
            })?;
        if trimmed == "~" {
            home
        } else {
            home.join(&trimmed[2..])
        }
    } else {
        PathBuf::from(trimmed)
    };
    if !path.is_absolute() {
        return Err(TransferError::forbidden(
            "path_not_allowed",
            "Path must be absolute or start with ~/",
        ));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(TransferError::forbidden(
                "path_not_allowed",
                "Path traversal (..) is not allowed",
            ));
        }
    }
    Ok(path)
}

fn is_sensitive_segment(name: &str, prev: Option<&str>, forbid_git_internals: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    if SENSITIVE_DOT_SEGMENTS.contains(&lower.as_str()) {
        return true;
    }
    if lower == ".env" || lower.starts_with(".env.") {
        return true;
    }
    if forbid_git_internals
        && prev.is_some_and(|p| p.eq_ignore_ascii_case(".git"))
        && matches!(lower.as_str(), "hooks" | "config")
    {
        return true;
    }
    false
}

fn strip_allowed_root(
    expanded: &Path,
    roots: &[RootEntry],
) -> Result<(PathBuf, PathBuf), TransferError> {
    // Prefer the longest matching root prefix so e.g. a temp dir inside $HOME
    // or a canonical path matches cleanly.
    let mut best: Option<(usize, PathBuf, PathBuf)> = None;
    for entry in roots {
        if let Ok(rel) = expanded.strip_prefix(&entry.canonical) {
            let depth = entry.canonical.components().count();
            if best.as_ref().is_none_or(|(d, _, _)| depth > *d) {
                best = Some((depth, entry.canonical.clone(), rel.to_path_buf()));
            }
        } else if let Ok(rel) = expanded.strip_prefix(&entry.raw) {
            let depth = entry.raw.components().count();
            if best.as_ref().is_none_or(|(d, _, _)| depth > *d) {
                best = Some((depth, entry.canonical.clone(), rel.to_path_buf()));
            }
        }
    }
    best.map(|(_, root, rel)| (root, rel)).ok_or_else(|| {
        TransferError::forbidden(
            "path_not_allowed",
            "Path must be inside $HOME or the system temporary directory",
        )
    })
}

fn normal_segments(rel: &Path) -> Result<Vec<String>, TransferError> {
    let mut segments = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    TransferError::forbidden(
                        "path_not_allowed",
                        "Path contains non-UTF-8 characters",
                    )
                })?;
                if s.is_empty() || s.contains('\0') {
                    return Err(TransferError::forbidden(
                        "path_not_allowed",
                        "Path contains invalid segment",
                    ));
                }
                segments.push(s.to_owned());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(TransferError::forbidden(
                    "path_not_allowed",
                    "Path traversal is not allowed",
                ));
            }
        }
    }
    Ok(segments)
}

fn check_segments_policy(
    segments: &[String],
    forbid_git_internals: bool,
) -> Result<(), TransferError> {
    let mut prev: Option<&str> = None;
    for seg in segments {
        if is_sensitive_segment(seg, prev, forbid_git_internals) {
            return Err(TransferError::forbidden(
                "path_not_allowed",
                format!("Access to sensitive path segment '{seg}' is not allowed"),
            ));
        }
        prev = Some(seg.as_str());
    }
    Ok(())
}

/// Validate a source regular file path for `files.transfer`.
pub(crate) fn validate_source_path(raw: &str) -> Result<PathBuf, TransferError> {
    validate_source_path_with_roots(raw, &default_allowed_roots(), None)
}

fn validate_source_path_with_roots(
    raw: &str,
    roots: &[RootEntry],
    home_override: Option<&Path>,
) -> Result<PathBuf, TransferError> {
    let expanded = expand_raw_path(raw, home_override)?;
    let (canon_root, rel) = strip_allowed_root(&expanded, roots)?;
    let segments = normal_segments(&rel)?;
    if segments.is_empty() {
        return Err(TransferError::forbidden(
            "path_not_allowed",
            "Source path must point to a regular file",
        ));
    }
    check_segments_policy(&segments, true)?;

    let mut cur = canon_root.clone();
    for seg in &segments {
        cur.push(seg);
        let meta = std::fs::symlink_metadata(&cur).map_err(|_| {
            TransferError::not_found("file_not_found", "Source file does not exist")
        })?;
        if meta.file_type().is_symlink() {
            return Err(TransferError::forbidden(
                "path_not_allowed",
                "Symlinks are not allowed in transfer paths",
            ));
        }
        if crate::platform::assets::is_gateway_private_path(&cur) {
            return Err(TransferError::forbidden(
                "path_not_allowed",
                "Gateway private directories are not allowed",
            ));
        }
    }

    let meta = std::fs::symlink_metadata(&cur)
        .map_err(|_| TransferError::not_found("file_not_found", "Source file does not exist"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(TransferError::invalid(
            "invalid_path",
            "Source path must be an existing regular file",
        ));
    }
    let canonical = std::fs::canonicalize(&cur)
        .map_err(|_| TransferError::not_found("file_not_found", "Source file does not exist"))?;
    if !canonical.starts_with(&canon_root)
        || crate::platform::assets::is_gateway_private_path(&canonical)
    {
        return Err(TransferError::forbidden(
            "path_not_allowed",
            "Source path escapes the allowed root",
        ));
    }
    Ok(canonical)
}

/// Validate a target file path for `files.transfer`.
///
/// Missing parent directories are permitted only when every missing parent
/// segment is a normal (non-dot, non-sensitive) directory name. When
/// `create_parents` is `true`, missing parent directories are created safely.
pub(crate) fn validate_target_path(
    raw: &str,
    create_parents: bool,
) -> Result<PathBuf, TransferError> {
    validate_target_path_with_roots(raw, &default_allowed_roots(), None, create_parents)
}

fn validate_target_path_with_roots(
    raw: &str,
    roots: &[RootEntry],
    home_override: Option<&Path>,
    create_parents: bool,
) -> Result<PathBuf, TransferError> {
    let expanded = expand_raw_path(raw, home_override)?;
    let (canon_root, rel) = strip_allowed_root(&expanded, roots)?;
    let segments = normal_segments(&rel)?;
    if segments.is_empty() {
        return Err(TransferError::forbidden(
            "path_not_allowed",
            "Target path must include a file name",
        ));
    }
    check_segments_policy(&segments, true)?;

    let (parent_segments, file_name) = (
        &segments[..segments.len() - 1],
        &segments[segments.len() - 1],
    );
    if file_name.starts_with(PART_FILE_PREFIX) {
        return Err(TransferError::forbidden(
            "path_not_allowed",
            "Target filename cannot use internal staging prefix",
        ));
    }

    let mut cur = canon_root.clone();
    let mut missing_started = false;
    for seg in parent_segments {
        cur.push(seg);
        if crate::platform::assets::is_gateway_private_path(&cur) {
            return Err(TransferError::forbidden(
                "path_not_allowed",
                "Gateway private directories are not allowed",
            ));
        }
        if !missing_started {
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(TransferError::forbidden(
                            "path_not_allowed",
                            "Symlinks are not allowed in transfer paths",
                        ));
                    }
                    if !meta.is_dir() {
                        return Err(TransferError::invalid(
                            "invalid_path",
                            "Target parent path is not a directory",
                        ));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    missing_started = true;
                }
                Err(err) => {
                    return Err(TransferError::forbidden(
                        "path_not_allowed",
                        format!("Cannot inspect target parent directory: {err}"),
                    ));
                }
            }
        }
        if missing_started {
            if seg.starts_with('.') {
                return Err(TransferError::forbidden(
                    "path_not_allowed",
                    format!("Cannot create hidden parent directory '{seg}'"),
                ));
            }
            if create_parents {
                std::fs::create_dir(&cur).map_err(|err| {
                    TransferError::internal(
                        "io_error",
                        format!("Failed to create parent directory: {err}"),
                    )
                })?;
            }
        }
    }

    let resolved_parent = if !missing_started || create_parents {
        let canon_parent = std::fs::canonicalize(&cur).map_err(|err| {
            TransferError::internal("io_error", format!("Failed to resolve parent dir: {err}"))
        })?;
        if !canon_parent.starts_with(&canon_root)
            || crate::platform::assets::is_gateway_private_path(&canon_parent)
        {
            return Err(TransferError::forbidden(
                "path_not_allowed",
                "Target parent directory escapes the allowed root",
            ));
        }
        canon_parent
    } else {
        cur
    };

    let target = resolved_parent.join(file_name);
    if crate::platform::assets::is_gateway_private_path(&target) {
        return Err(TransferError::forbidden(
            "path_not_allowed",
            "Gateway private directories are not allowed",
        ));
    }
    match std::fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(TransferError::forbidden(
                    "path_not_allowed",
                    "Symlinks are not allowed as transfer targets",
                ));
            }
            if !meta.is_file() {
                return Err(TransferError::invalid(
                    "invalid_path",
                    "Target path exists and is not a regular file",
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(TransferError::forbidden(
                "path_not_allowed",
                format!("Cannot inspect target path: {err}"),
            ));
        }
    }

    Ok(target)
}

/// Validate a Git repository working directory for `git.sync`.
pub(crate) fn validate_git_repo_dir(raw: &str) -> Result<PathBuf, TransferError> {
    validate_git_repo_dir_with_roots(raw, &default_allowed_roots(), None)
}

fn validate_git_repo_dir_with_roots(
    raw: &str,
    roots: &[RootEntry],
    home_override: Option<&Path>,
) -> Result<PathBuf, TransferError> {
    let expanded = expand_raw_path(raw, home_override)?;
    let (canon_root, rel) = strip_allowed_root(&expanded, roots)?;
    let segments = normal_segments(&rel)?;
    check_segments_policy(&segments, false)?;

    let mut cur = canon_root.clone();
    for seg in &segments {
        cur.push(seg);
        let meta = std::fs::symlink_metadata(&cur).map_err(|_| {
            TransferError::not_found("file_not_found", "Repository directory does not exist")
        })?;
        if meta.file_type().is_symlink() {
            return Err(TransferError::forbidden(
                "path_not_allowed",
                "Symlinks are not allowed in repository paths",
            ));
        }
        if crate::platform::assets::is_gateway_private_path(&cur) {
            return Err(TransferError::forbidden(
                "path_not_allowed",
                "Gateway private directories are not allowed",
            ));
        }
    }

    let meta = std::fs::symlink_metadata(&cur).map_err(|_| {
        TransferError::not_found("file_not_found", "Repository directory does not exist")
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(TransferError::invalid(
            "invalid_path",
            "Repository path must be an existing directory",
        ));
    }
    let canonical = std::fs::canonicalize(&cur).map_err(|_| {
        TransferError::not_found("file_not_found", "Repository directory does not exist")
    })?;
    if !canonical.starts_with(&canon_root)
        || crate::platform::assets::is_gateway_private_path(&canonical)
    {
        return Err(TransferError::forbidden(
            "path_not_allowed",
            "Repository path escapes the allowed root",
        ));
    }
    Ok(canonical)
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_git_sha(s: &str) -> bool {
    (40..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Compute `(size, sha256_hex)` by streaming 64 KiB chunks from disk.
fn stream_file_sha256_sync(path: &Path) -> Result<(u64, String), TransferError> {
    let mut file = std::fs::File::open(path).map_err(|err| {
        TransferError::internal("io_error", format!("Failed to open file: {err}"))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_BUFFER_BYTES];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            TransferError::internal("io_error", format!("Failed to read file: {err}"))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex::encode(hasher.finalize())))
}

async fn stream_file_sha256(path: PathBuf) -> Result<(u64, String), TransferError> {
    tokio::task::spawn_blocking(move || stream_file_sha256_sync(&path))
        .await
        .map_err(|err| TransferError::internal("io_error", format!("Hash task failed: {err}")))?
}

/// Deterministic staging partial file path in the target's parent directory.
pub(crate) fn part_file_path(
    peer_or_local_tag: &str,
    canonical_target: &Path,
    size: u64,
    expected_sha256: &str,
) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(peer_or_local_tag.as_bytes());
    hasher.update(b"\0");
    hasher.update(canonical_target.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(size.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(expected_sha256.as_bytes());
    let digest = hex::encode(hasher.finalize());
    let file_name = format!("{PART_FILE_PREFIX}{}", &digest[..24]);
    canonical_target
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .join(file_name)
}

fn ensure_part_not_symlink(part_path: &Path) -> Result<Option<std::fs::Metadata>, TransferError> {
    match std::fs::symlink_metadata(part_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(TransferError::forbidden(
                    "path_not_allowed",
                    "Staging partial file is not a regular file",
                ));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(TransferError::internal(
            "io_error",
            format!("Cannot inspect staging partial file: {err}"),
        )),
    }
}

fn init_staging_file_sync(
    tag: &str,
    target: &Path,
    size: u64,
    expected_sha256: &str,
    overwrite: bool,
    resume: bool,
) -> Result<(bool, u64), TransferError> {
    let part = part_file_path(tag, target, size, expected_sha256);

    if let Ok(meta) = std::fs::symlink_metadata(target) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(TransferError::forbidden(
                "path_not_allowed",
                "Destination exists and is not a regular file",
            ));
        }
        if !overwrite {
            return Err(TransferError::conflict(
                "already_exists",
                "Destination file already exists; pass overwrite=true to replace it",
            ));
        }
        if meta.len() == size {
            let (actual_len, actual_sha) = stream_file_sha256_sync(target)?;
            if actual_len == size && actual_sha == expected_sha256 {
                let _ = std::fs::remove_file(&part);
                return Ok((true, size));
            }
        }
    }

    let existing_part = ensure_part_not_symlink(&part)?;
    if resume {
        if let Some(meta) = existing_part {
            let part_len = meta.len();
            if part_len > 0 && part_len <= size {
                return Ok((false, part_len));
            }
        }
    }

    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&part)
        .map_err(|err| {
            TransferError::internal("io_error", format!("Failed to create staging file: {err}"))
        })?;
    Ok((false, 0))
}

fn write_staging_chunk_sync(
    part: &Path,
    size: u64,
    offset: u64,
    chunk: &[u8],
    chunk_sha256: &str,
) -> Result<u64, TransferError> {
    if chunk.len() > TRANSFER_CHUNK_BYTES {
        return Err(TransferError::invalid(
            "chunk_too_large",
            "Chunk exceeds maximum chunk size",
        ));
    }
    let end = offset.checked_add(chunk.len() as u64).ok_or_else(|| {
        TransferError::invalid("invalid_offset", "Chunk offset overflows total size")
    })?;
    if end > size {
        return Err(TransferError::invalid(
            "invalid_offset",
            "Chunk extends past declared file size",
        ));
    }
    let actual_chunk_sha = sha256_bytes_hex(chunk);
    if actual_chunk_sha != chunk_sha256 {
        return Err(TransferError::unprocessable(
            "chunk_integrity_mismatch",
            "Chunk SHA-256 verification failed",
        ));
    }

    let meta = ensure_part_not_symlink(part)?.ok_or_else(|| {
        TransferError::not_found(
            "staging_not_found",
            "Transfer staging file does not exist; call init first",
        )
    })?;
    let current_len = meta.len();
    if current_len == end && !chunk.is_empty() {
        // Idempotent retry: verify existing tail matches the chunk digest.
        let mut file = std::fs::File::open(part).map_err(|err| {
            TransferError::internal("io_error", format!("Failed to open staging file: {err}"))
        })?;
        file.seek(SeekFrom::Start(offset)).map_err(|err| {
            TransferError::internal("io_error", format!("Failed to seek staging file: {err}"))
        })?;
        let mut existing = vec![0u8; chunk.len()];
        file.read_exact(&mut existing).map_err(|err| {
            TransferError::internal("io_error", format!("Failed to read staging tail: {err}"))
        })?;
        if sha256_bytes_hex(&existing) == chunk_sha256 {
            return Ok(current_len);
        }
        return Err(TransferError::conflict(
            "offset_mismatch",
            "Staging file content at retry offset does not match chunk SHA-256",
        ));
    }
    if current_len != offset {
        return Err(TransferError::conflict(
            "offset_mismatch",
            format!("Expected chunk at offset {current_len}, got {offset}"),
        ));
    }

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(part)
        .map_err(|err| {
            TransferError::internal("io_error", format!("Failed to open staging file: {err}"))
        })?;
    file.seek(SeekFrom::Start(offset)).map_err(|err| {
        TransferError::internal("io_error", format!("Failed to seek staging file: {err}"))
    })?;
    file.write_all(chunk).map_err(|err| {
        TransferError::internal("io_error", format!("Failed to write staging chunk: {err}"))
    })?;
    file.flush().map_err(|err| {
        TransferError::internal("io_error", format!("Failed to flush staging chunk: {err}"))
    })?;
    Ok(end)
}

fn finalize_staging_file_sync(
    part: &Path,
    target: &Path,
    size: u64,
    expected_sha256: &str,
    overwrite: bool,
) -> Result<(), TransferError> {
    if !overwrite && std::fs::symlink_metadata(target).is_ok() {
        return Err(TransferError::conflict(
            "already_exists",
            "Destination file already exists; pass overwrite=true to replace it",
        ));
    }
    if ensure_part_not_symlink(part)?.is_none() {
        return Err(TransferError::not_found(
            "staging_not_found",
            "Transfer staging file does not exist",
        ));
    }

    let (actual_len, actual_sha) = stream_file_sha256_sync(part)?;
    if actual_len != size || actual_sha != expected_sha256 {
        let _ = std::fs::remove_file(part);
        return Err(TransferError::unprocessable(
            "integrity_mismatch",
            format!(
                "Transfer SHA-256 verification failed (expected {size} bytes / {expected_sha256}, got {actual_len} bytes / {actual_sha})"
            ),
        ));
    }

    let file = std::fs::OpenOptions::new()
        .read(true)
        .open(part)
        .map_err(|err| {
            TransferError::internal("io_error", format!("Failed to open staging file: {err}"))
        })?;
    file.sync_all().map_err(|err| {
        TransferError::internal("io_error", format!("Failed to sync staging file: {err}"))
    })?;
    drop(file);

    std::fs::rename(part, target).map_err(|err| {
        TransferError::internal(
            "io_error",
            format!("Failed to move completed file into place: {err}"),
        )
    })?;
    Ok(())
}

fn read_file_chunk_sync(
    path: &Path,
    offset: u64,
    length: usize,
) -> Result<(Vec<u8>, bool), TransferError> {
    let mut file = std::fs::File::open(path).map_err(|err| {
        TransferError::internal("io_error", format!("Failed to open source file: {err}"))
    })?;
    let total_len = file
        .metadata()
        .map_err(|err| {
            TransferError::internal("io_error", format!("Failed to stat source file: {err}"))
        })?
        .len();
    if offset > total_len {
        return Err(TransferError::invalid(
            "invalid_offset",
            "Read offset exceeds source file size",
        ));
    }
    let to_read = ((total_len - offset) as usize).min(length.min(TRANSFER_CHUNK_BYTES));
    file.seek(SeekFrom::Start(offset)).map_err(|err| {
        TransferError::internal("io_error", format!("Failed to seek source file: {err}"))
    })?;
    let mut buf = vec![0u8; to_read];
    let mut filled = 0;
    while filled < to_read {
        let n = file.read(&mut buf[filled..]).map_err(|err| {
            TransferError::internal("io_error", format!("Failed to read source file: {err}"))
        })?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    let eof = offset + filled as u64 >= total_len;
    Ok((buf, eof))
}

fn require_peer_access(state: &AppState, headers: &HeaderMap) -> ApiResult<crate::Caller> {
    let caller = crate::platform::http::require_device_or_peer(state, headers)?;
    if caller.kind == DeviceKind::Gateway && !state.peers.accepts_delegations() {
        return Err(crate::platform::http::peer_forbidden());
    }
    Ok(caller)
}

// ---------------------------------------------------------------------------
// HTTP Route Handlers (Peer Receiver Side)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PushInitRequest {
    path: String,
    size: u64,
    expected_sha256: String,
    #[serde(default)]
    overwrite: bool,
    #[serde(default = "default_true")]
    resume: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PushChunkRequest {
    path: String,
    size: u64,
    expected_sha256: String,
    offset: u64,
    data_b64: String,
    chunk_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PushCompleteRequest {
    path: String,
    size: u64,
    expected_sha256: String,
    #[serde(default)]
    overwrite: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PullStatRequest {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PullChunkRequest {
    path: String,
    offset: u64,
    #[serde(default)]
    length: Option<usize>,
}

fn default_true() -> bool {
    true
}

async fn push_init_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PushInitRequest>,
) -> ApiResult<Json<Value>> {
    let caller = require_peer_access(&state, &headers)?;
    if !is_valid_sha256_hex(&body.expected_sha256) {
        return Err(TransferError::invalid(
            "invalid_sha256",
            "expected_sha256 must be 64 lowercase hex",
        )
        .into_api_error());
    }
    let tag = format!("push:{}", caller.device_id);
    let server_id = state.config.server_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, TransferError> {
        let target = validate_target_path(&body.path, true)?;
        let _lock = acquire_transfer_lock(&target)?;
        let (already_up_to_date, resume_offset) = init_staging_file_sync(
            &tag,
            &target,
            body.size,
            &body.expected_sha256,
            body.overwrite,
            body.resume,
        )?;
        Ok(json!({
            "server_id": server_id,
            "already_up_to_date": already_up_to_date,
            "resume_offset": resume_offset,
            "chunk_bytes": TRANSFER_CHUNK_BYTES,
        }))
    })
    .await
    .map_err(|e| {
        TransferError::internal("io_error", format!("init task failed: {e}")).into_api_error()
    })?;

    result.map(Json).map_err(TransferError::into_api_error)
}

async fn push_chunk_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PushChunkRequest>,
) -> ApiResult<Json<Value>> {
    let caller = require_peer_access(&state, &headers)?;
    if !is_valid_sha256_hex(&body.expected_sha256) || !is_valid_sha256_hex(&body.chunk_sha256) {
        return Err(TransferError::invalid(
            "invalid_sha256",
            "expected_sha256 and chunk_sha256 must be 64 lowercase hex",
        )
        .into_api_error());
    }
    let tag = format!("push:{}", caller.device_id);
    let server_id = state.config.server_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, TransferError> {
        let target = validate_target_path(&body.path, false)?;
        let _lock = acquire_transfer_lock(&target)?;
        let chunk = URL_SAFE_NO_PAD
            .decode(body.data_b64.as_bytes())
            .map_err(|_| {
                TransferError::invalid("invalid_base64", "Chunk data_b64 is not valid base64url")
            })?;
        let part = part_file_path(&tag, &target, body.size, &body.expected_sha256);
        let written_end =
            write_staging_chunk_sync(&part, body.size, body.offset, &chunk, &body.chunk_sha256)?;
        Ok(json!({
            "server_id": server_id,
            "received_bytes": chunk.len(),
            "offset": written_end,
        }))
    })
    .await
    .map_err(|e| {
        TransferError::internal("io_error", format!("chunk task failed: {e}")).into_api_error()
    })?;

    result.map(Json).map_err(TransferError::into_api_error)
}

async fn push_complete_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PushCompleteRequest>,
) -> ApiResult<Json<Value>> {
    let caller = require_peer_access(&state, &headers)?;
    if !is_valid_sha256_hex(&body.expected_sha256) {
        return Err(TransferError::invalid(
            "invalid_sha256",
            "expected_sha256 must be 64 lowercase hex",
        )
        .into_api_error());
    }
    let tag = format!("push:{}", caller.device_id);
    let server_id = state.config.server_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, TransferError> {
        let target = validate_target_path(&body.path, false)?;
        let _lock = acquire_transfer_lock(&target)?;
        let part = part_file_path(&tag, &target, body.size, &body.expected_sha256);
        finalize_staging_file_sync(
            &part,
            &target,
            body.size,
            &body.expected_sha256,
            body.overwrite,
        )?;
        Ok(json!({
            "server_id": server_id,
            "state": "done",
            "size": body.size,
            "sha256": body.expected_sha256,
        }))
    })
    .await
    .map_err(|e| {
        TransferError::internal("io_error", format!("complete task failed: {e}")).into_api_error()
    })?;

    result.map(Json).map_err(TransferError::into_api_error)
}

async fn pull_stat_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PullStatRequest>,
) -> ApiResult<Json<Value>> {
    let _caller = require_peer_access(&state, &headers)?;
    let server_id = state.config.server_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, TransferError> {
        let source = validate_source_path(&body.path)?;
        let (size, sha256) = stream_file_sha256_sync(&source)?;
        Ok(json!({
            "server_id": server_id,
            "size": size,
            "sha256": sha256,
            "chunk_bytes": TRANSFER_CHUNK_BYTES,
        }))
    })
    .await
    .map_err(|e| {
        TransferError::internal("io_error", format!("stat task failed: {e}")).into_api_error()
    })?;

    result.map(Json).map_err(TransferError::into_api_error)
}

async fn pull_chunk_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PullChunkRequest>,
) -> ApiResult<Json<Value>> {
    let _caller = require_peer_access(&state, &headers)?;
    let server_id = state.config.server_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, TransferError> {
        let source = validate_source_path(&body.path)?;
        let wanted = body
            .length
            .unwrap_or(TRANSFER_CHUNK_BYTES)
            .clamp(1, TRANSFER_CHUNK_BYTES);
        let (bytes, eof) = read_file_chunk_sync(&source, body.offset, wanted)?;
        let chunk_sha256 = sha256_bytes_hex(&bytes);
        let data_b64 = URL_SAFE_NO_PAD.encode(&bytes);
        Ok(json!({
            "server_id": server_id,
            "offset": body.offset,
            "length": bytes.len(),
            "data_b64": data_b64,
            "chunk_sha256": chunk_sha256,
            "eof": eof,
        }))
    })
    .await
    .map_err(|e| {
        TransferError::internal("io_error", format!("pull chunk failed: {e}")).into_api_error()
    })?;

    result.map(Json).map_err(TransferError::into_api_error)
}

// ---------------------------------------------------------------------------
// Git Sync Route Handlers & Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GitInspect {
    head_sha: String,
    branch: Option<String>,
    is_dirty: bool,
    staging_dir: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitInspectRequest {
    cwd: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitPrepareRequest {
    cwd: String,
    #[serde(default)]
    target_head: Option<String>,
    #[serde(default = "default_true")]
    include_uncommitted: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitApplyRequest {
    cwd: String,
    #[serde(default)]
    allow_dirty_target: bool,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    bundle_path: Option<String>,
    #[serde(default)]
    patch_path: Option<String>,
    #[serde(default)]
    inline_patch_b64: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitCleanupRequest {
    paths: Vec<String>,
}

/// RAII guard that removes temporary staging files even on early return/error.
struct TempFilesGuard {
    paths: Vec<PathBuf>,
}

impl TempFilesGuard {
    fn new() -> Self {
        Self { paths: Vec::new() }
    }

    fn push(&mut self, path: PathBuf) {
        self.paths.push(path);
    }
}

impl Drop for TempFilesGuard {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn run_git(repo_dir: &Path, args: &[&str]) -> Result<std::process::Output, TransferError> {
    tokio::process::Command::new("git")
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .current_dir(repo_dir)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|err| TransferError::internal("git_error", format!("Failed to spawn git: {err}")))
}

async fn run_git_checked(repo_dir: &Path, args: &[&str]) -> Result<String, TransferError> {
    let output = run_git(repo_dir, args).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(TransferError::unprocessable(
            "git_error",
            format!(
                "git {} failed: {detail}",
                args.first().copied().unwrap_or("")
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

async fn git_inspect_local(cwd: &str) -> Result<GitInspect, TransferError> {
    let repo_dir = validate_git_repo_dir(cwd)?;
    let inside = run_git(&repo_dir, &["rev-parse", "--is-inside-work-tree"]).await?;
    if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        return Err(TransferError::invalid(
            "not_git_repo",
            "Directory is not a Git working tree",
        ));
    }
    let head_sha = run_git_checked(&repo_dir, &["rev-parse", "HEAD"])
        .await?
        .trim()
        .to_owned();
    if !is_valid_git_sha(&head_sha) {
        return Err(TransferError::unprocessable(
            "git_error",
            "Repository HEAD could not be resolved",
        ));
    }
    let branch_out = run_git(&repo_dir, &["symbolic-ref", "--short", "-q", "HEAD"]).await?;
    let branch = if branch_out.status.success() {
        let name = String::from_utf8_lossy(&branch_out.stdout)
            .trim()
            .to_owned();
        (!name.is_empty()).then_some(name)
    } else {
        None
    };
    let status_out = run_git_checked(&repo_dir, &["status", "--porcelain"]).await?;
    let is_dirty = !status_out.trim().is_empty();
    let staging_dir = canonical_temp_dir()?.to_string_lossy().into_owned();
    Ok(GitInspect {
        head_sha,
        branch,
        is_dirty,
        staging_dir,
    })
}

struct PreparedGitArtifacts {
    head_sha: String,
    branch: Option<String>,
    incremental_bundle: bool,
    bundle_path: Option<PathBuf>,
    patch_path: Option<PathBuf>,
}

async fn git_prepare_local(
    cwd: &str,
    target_head: Option<&str>,
    include_uncommitted: bool,
) -> Result<PreparedGitArtifacts, TransferError> {
    let inspect = git_inspect_local(cwd).await?;
    let repo_dir = validate_git_repo_dir(cwd)?;
    let staging_dir = canonical_temp_dir()?;
    let id = uuid::Uuid::new_v4();

    let mut cleanup_on_err = TempFilesGuard::new();
    let mut incremental_bundle = false;
    let mut bundle_path: Option<PathBuf> = None;

    let heads_differ = target_head.is_none_or(|th| th != inspect.head_sha);
    if heads_differ {
        let candidate_bundle = staging_dir.join(format!("{GIT_SYNC_TEMP_PREFIX}{id}.bundle"));
        let bundle_str = candidate_bundle.to_string_lossy().into_owned();
        cleanup_on_err.push(candidate_bundle.clone());

        let can_incremental = if let Some(th) = target_head.filter(|th| is_valid_git_sha(th)) {
            run_git(&repo_dir, &["merge-base", "--is-ancestor", th, "HEAD"])
                .await
                .is_ok_and(|o| o.status.success())
        } else {
            false
        };

        if can_incremental {
            let range = format!("{}..HEAD", target_head.unwrap_or_default());
            run_git_checked(&repo_dir, &["bundle", "create", &bundle_str, &range]).await?;
            incremental_bundle = true;
        } else {
            run_git_checked(&repo_dir, &["bundle", "create", &bundle_str, "HEAD"]).await?;
        }
        bundle_path = Some(candidate_bundle);
    }

    let mut patch_path: Option<PathBuf> = None;
    if include_uncommitted {
        let candidate_patch = staging_dir.join(format!("{GIT_SYNC_TEMP_PREFIX}{id}.patch"));
        cleanup_on_err.push(candidate_patch.clone());

        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&candidate_patch)
            .map_err(|err| {
                TransferError::internal("io_error", format!("Failed to create patch file: {err}"))
            })?;

        let child = tokio::process::Command::new("git")
            .args(["diff", "HEAD", "--binary"])
            .current_dir(&repo_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(file))
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                TransferError::internal("git_error", format!("Failed to spawn git diff: {err}"))
            })?;
        let output = child.wait_with_output().await.map_err(|err| {
            TransferError::internal("git_error", format!("Failed to wait on git diff: {err}"))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(TransferError::unprocessable(
                "git_error",
                format!("git diff failed: {stderr}"),
            ));
        }
        let len = std::fs::metadata(&candidate_patch)
            .map(|m| m.len())
            .unwrap_or(0);
        if len > 0 {
            patch_path = Some(candidate_patch);
        } else {
            let _ = std::fs::remove_file(&candidate_patch);
        }
    }

    // Success: caller owns the produced temp files and is responsible for cleanup.
    cleanup_on_err.paths.clear();

    Ok(PreparedGitArtifacts {
        head_sha: inspect.head_sha,
        branch: inspect.branch,
        incremental_bundle,
        bundle_path,
        patch_path,
    })
}

fn validate_git_temp_staging_file(raw: &str) -> Result<PathBuf, TransferError> {
    let path = validate_source_path(raw)?;
    let temp_root = canonical_temp_dir()?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if path.parent() != Some(temp_root.as_path()) || !name.starts_with(GIT_SYNC_TEMP_PREFIX) {
        return Err(TransferError::forbidden(
            "path_not_allowed",
            "Git sync staging file must be a muqun-git-sync temporary file",
        ));
    }
    Ok(path)
}

fn cleanup_temp_staging_paths(paths: &[String]) {
    let Ok(temp_root) = canonical_temp_dir() else {
        return;
    };
    for raw in paths {
        let p = Path::new(raw);
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !(name.starts_with(GIT_SYNC_TEMP_PREFIX) || name.starts_with(PART_FILE_PREFIX)) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if let Ok(canon) = std::fs::canonicalize(p) {
            if canon.parent() == Some(temp_root.as_path()) {
                let _ = std::fs::remove_file(&canon);
            }
        }
    }
}

struct GitApplyOutcome {
    head_sha: String,
    branch: Option<String>,
    commits_updated: bool,
    applied_uncommitted_diff: bool,
}

async fn git_apply_local(
    cwd: &str,
    allow_dirty_target: bool,
    branch: Option<&str>,
    bundle_path: Option<&str>,
    patch_path: Option<&str>,
    inline_patch_b64: Option<&str>,
) -> Result<GitApplyOutcome, TransferError> {
    let mut cleanup = TempFilesGuard::new();
    let validated_bundle = match bundle_path {
        Some(raw) => {
            let p = validate_git_temp_staging_file(raw)?;
            cleanup.push(p.clone());
            Some(p)
        }
        None => None,
    };
    let mut validated_patch = match patch_path {
        Some(raw) => {
            let p = validate_git_temp_staging_file(raw)?;
            cleanup.push(p.clone());
            Some(p)
        }
        None => None,
    };
    if validated_patch.is_none() {
        if let Some(b64) = inline_patch_b64.filter(|s| !s.is_empty()) {
            let bytes = URL_SAFE_NO_PAD.decode(b64.as_bytes()).map_err(|_| {
                TransferError::invalid("invalid_base64", "inline_patch_b64 is not valid base64url")
            })?;
            if !bytes.is_empty() {
                let p = canonical_temp_dir()?.join(format!(
                    "{GIT_SYNC_TEMP_PREFIX}{}.patch",
                    uuid::Uuid::new_v4()
                ));
                std::fs::write(&p, &bytes).map_err(|err| {
                    TransferError::internal(
                        "io_error",
                        format!("Failed to write inline patch file: {err}"),
                    )
                })?;
                cleanup.push(p.clone());
                validated_patch = Some(p);
            }
        }
    }

    let inspect = git_inspect_local(cwd).await?;
    let repo_dir = validate_git_repo_dir(cwd)?;

    if inspect.is_dirty && !allow_dirty_target {
        return Err(TransferError::conflict(
            "target_dirty",
            "Destination Git working tree has uncommitted changes; pass allow_dirty_target=true to overwrite them",
        ));
    }

    if let Some(branch_name) = branch {
        if branch_name.is_empty() || branch_name.starts_with('-') {
            return Err(TransferError::invalid(
                "invalid_branch",
                "Invalid Git branch name",
            ));
        }
        run_git_checked(&repo_dir, &["check-ref-format", "--branch", branch_name]).await?;
    }

    if allow_dirty_target && inspect.is_dirty {
        run_git_checked(&repo_dir, &["reset", "--hard", "HEAD"]).await?;
        run_git_checked(&repo_dir, &["clean", "-fd"]).await?;
    }

    let mut commits_updated = false;
    if let Some(bundle) = &validated_bundle {
        let bundle_str = bundle.to_string_lossy().into_owned();
        run_git_checked(&repo_dir, &["bundle", "verify", &bundle_str]).await?;
        run_git_checked(&repo_dir, &["fetch", &bundle_str, "HEAD"]).await?;
        if let Some(branch_name) = branch {
            run_git_checked(&repo_dir, &["checkout", "-B", branch_name, "FETCH_HEAD"]).await?;
        } else {
            run_git_checked(&repo_dir, &["checkout", "--detach", "FETCH_HEAD"]).await?;
        }
        commits_updated = true;
    } else if let Some(branch_name) = branch {
        if inspect.branch.as_deref() != Some(branch_name) {
            run_git_checked(&repo_dir, &["checkout", "-B", branch_name, "HEAD"]).await?;
        }
    }

    let mut applied_uncommitted_diff = false;
    if let Some(patch) = &validated_patch {
        let len = std::fs::metadata(patch).map(|m| m.len()).unwrap_or(0);
        if len > 0 {
            let patch_str = patch.to_string_lossy().into_owned();
            run_git_checked(
                &repo_dir,
                &["apply", "--binary", "--whitespace=nowarn", "--", &patch_str],
            )
            .await?;
            applied_uncommitted_diff = true;
        }
    }

    let after = git_inspect_local(cwd).await?;
    Ok(GitApplyOutcome {
        head_sha: after.head_sha,
        branch: after.branch,
        commits_updated,
        applied_uncommitted_diff,
    })
}

async fn git_inspect_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<GitInspectRequest>,
) -> ApiResult<Json<Value>> {
    let _caller = require_peer_access(&state, &headers)?;
    let inspect = git_inspect_local(&body.cwd)
        .await
        .map_err(TransferError::into_api_error)?;
    Ok(Json(json!({
        "server_id": state.config.server_id,
        "head_sha": inspect.head_sha,
        "branch": inspect.branch,
        "is_dirty": inspect.is_dirty,
        "staging_dir": inspect.staging_dir,
    })))
}

async fn git_prepare_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<GitPrepareRequest>,
) -> ApiResult<Json<Value>> {
    let _caller = require_peer_access(&state, &headers)?;
    let prepared = git_prepare_local(
        &body.cwd,
        body.target_head.as_deref(),
        body.include_uncommitted,
    )
    .await
    .map_err(TransferError::into_api_error)?;
    Ok(Json(json!({
        "server_id": state.config.server_id,
        "head_sha": prepared.head_sha,
        "branch": prepared.branch,
        "incremental_bundle": prepared.incremental_bundle,
        "bundle_path": prepared.bundle_path.map(|p| p.to_string_lossy().into_owned()),
        "patch_path": prepared.patch_path.map(|p| p.to_string_lossy().into_owned()),
    })))
}

async fn git_apply_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<GitApplyRequest>,
) -> ApiResult<Json<Value>> {
    let _caller = require_peer_access(&state, &headers)?;
    let outcome = git_apply_local(
        &body.cwd,
        body.allow_dirty_target,
        body.branch.as_deref(),
        body.bundle_path.as_deref(),
        body.patch_path.as_deref(),
        body.inline_patch_b64.as_deref(),
    )
    .await
    .map_err(TransferError::into_api_error)?;
    Ok(Json(json!({
        "server_id": state.config.server_id,
        "state": "done",
        "head_sha": outcome.head_sha,
        "branch": outcome.branch,
        "commits_updated": outcome.commits_updated,
        "applied_uncommitted_diff": outcome.applied_uncommitted_diff,
    })))
}

async fn git_cleanup_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<GitCleanupRequest>,
) -> ApiResult<Json<Value>> {
    let _caller = require_peer_access(&state, &headers)?;
    let paths = body.paths;
    let _ = tokio::task::spawn_blocking(move || cleanup_temp_staging_paths(&paths)).await;
    Ok(Json(json!({
        "server_id": state.config.server_id,
        "cleaned": true,
    })))
}

// ---------------------------------------------------------------------------
// Peer Client Orchestrators (Caller Side for MCP Tools)
// ---------------------------------------------------------------------------

fn verify_peer_server_id(peer: &Peer, value: &Value) -> Result<(), TransferError> {
    if value["server_id"].as_str() == Some(peer.server_id.as_str()) {
        Ok(())
    } else {
        Err(TransferError::new(
            StatusCode::BAD_GATEWAY,
            "identity_mismatch",
            "Computer identity did not match",
        ))
    }
}

async fn peer_post(
    client: &PeerClient,
    peer: &Peer,
    path: &str,
    body: &Value,
) -> Result<Value, TransferError> {
    let value = client
        .json(Method::POST, path, Some(body))
        .await
        .map_err(|err| TransferError::from_peer(&peer.name, err))?;
    verify_peer_server_id(peer, &value)?;
    Ok(value)
}

async fn require_peer_capability(
    client: &PeerClient,
    peer: &Peer,
    capability: &str,
    tool_name: &str,
) -> Result<(), TransferError> {
    let caps = client
        .capabilities()
        .await
        .map_err(|err| TransferError::from_peer(&peer.name, err))?;
    if caps.names.iter().any(|name| name == capability) {
        Ok(())
    } else {
        Err(TransferError::new(
            StatusCode::NOT_IMPLEMENTED,
            "feature_unsupported",
            format!(
                "{}'s Muqun Gateway does not support {tool_name} (missing capability {capability}); upgrade the Muqun Gateway on {} and try again.",
                peer.name, peer.name
            ),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Push,
    Pull,
}

impl Direction {
    pub(crate) fn parse(raw: &str) -> Result<Self, TransferError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "push" => Ok(Self::Push),
            "pull" => Ok(Self::Pull),
            _ => Err(TransferError::invalid(
                "invalid_direction",
                "direction must be \"push\" or \"pull\"",
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Pull => "pull",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TransferRequest {
    pub direction: Direction,
    pub local_path: String,
    pub remote_path: String,
    pub overwrite: bool,
    pub resume: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TransferOutcome {
    pub state: String,
    pub direction: String,
    pub machine: String,
    pub local_path: String,
    pub remote_path: String,
    pub size: u64,
    pub sha256: String,
    pub resumed_from_bytes: u64,
    pub transferred_bytes: u64,
    pub chunks: u64,
    pub already_up_to_date: bool,
}

pub(crate) async fn transfer_file(
    peer: &Peer,
    request: TransferRequest,
) -> Result<TransferOutcome, TransferError> {
    let client = PeerClient::for_peer(peer).map_err(|err| {
        TransferError::new(StatusCode::BAD_GATEWAY, "unavailable", err.to_string())
    })?;
    require_peer_capability(&client, peer, TRANSFER_CAPABILITY, "files.transfer").await?;
    match request.direction {
        Direction::Push => push_file_with_client(&client, peer, &request).await,
        Direction::Pull => pull_file_with_client(&client, peer, &request).await,
    }
}

async fn push_file_with_client(
    client: &PeerClient,
    peer: &Peer,
    request: &TransferRequest,
) -> Result<TransferOutcome, TransferError> {
    let local_source = validate_source_path(&request.local_path)?;
    let (size, sha256) = stream_file_sha256(local_source.clone()).await?;

    let init = peer_post(
        client,
        peer,
        PUSH_INIT_PATH,
        &json!({
            "path": request.remote_path,
            "size": size,
            "expected_sha256": sha256,
            "overwrite": request.overwrite,
            "resume": request.resume,
        }),
    )
    .await?;

    let already_up_to_date = init["already_up_to_date"].as_bool().unwrap_or(false);
    if already_up_to_date {
        return Ok(TransferOutcome {
            state: "done".into(),
            direction: Direction::Push.as_str().into(),
            machine: peer.name.clone(),
            local_path: local_source.to_string_lossy().into_owned(),
            remote_path: request.remote_path.clone(),
            size,
            sha256,
            resumed_from_bytes: size,
            transferred_bytes: 0,
            chunks: 0,
            already_up_to_date: true,
        });
    }

    let resume_offset = init["resume_offset"].as_u64().unwrap_or(0).min(size);
    let chunk_bytes = init["chunk_bytes"]
        .as_u64()
        .map(|n| (n as usize).clamp(1, TRANSFER_CHUNK_BYTES))
        .unwrap_or(TRANSFER_CHUNK_BYTES);

    let mut offset = resume_offset;
    let mut transferred_bytes: u64 = 0;
    let mut chunks: u64 = 0;

    while offset < size {
        let src = local_source.clone();
        let wanted = ((size - offset) as usize).min(chunk_bytes);
        let (bytes, _) =
            tokio::task::spawn_blocking(move || read_file_chunk_sync(&src, offset, wanted))
                .await
                .map_err(|e| {
                    TransferError::internal("io_error", format!("read chunk failed: {e}"))
                })??;
        if bytes.is_empty() {
            return Err(TransferError::internal(
                "io_error",
                "Source file shrank while reading chunk",
            ));
        }
        let chunk_sha256 = sha256_bytes_hex(&bytes);
        let data_b64 = URL_SAFE_NO_PAD.encode(&bytes);
        let chunk_len = bytes.len() as u64;

        peer_post(
            client,
            peer,
            PUSH_CHUNK_PATH,
            &json!({
                "path": request.remote_path,
                "size": size,
                "expected_sha256": sha256,
                "offset": offset,
                "data_b64": data_b64,
                "chunk_sha256": chunk_sha256,
            }),
        )
        .await?;

        offset += chunk_len;
        transferred_bytes += chunk_len;
        chunks += 1;
    }

    peer_post(
        client,
        peer,
        PUSH_COMPLETE_PATH,
        &json!({
            "path": request.remote_path,
            "size": size,
            "expected_sha256": sha256,
            "overwrite": request.overwrite,
        }),
    )
    .await?;

    Ok(TransferOutcome {
        state: "done".into(),
        direction: Direction::Push.as_str().into(),
        machine: peer.name.clone(),
        local_path: local_source.to_string_lossy().into_owned(),
        remote_path: request.remote_path.clone(),
        size,
        sha256,
        resumed_from_bytes: resume_offset,
        transferred_bytes,
        chunks,
        already_up_to_date: false,
    })
}

async fn pull_file_with_client(
    client: &PeerClient,
    peer: &Peer,
    request: &TransferRequest,
) -> Result<TransferOutcome, TransferError> {
    let stat = peer_post(
        client,
        peer,
        PULL_STAT_PATH,
        &json!({
            "path": request.remote_path,
        }),
    )
    .await?;

    let size = stat["size"]
        .as_u64()
        .ok_or_else(|| TransferError::internal("protocol_error", "Peer stat omitted file size"))?;
    let expected_sha256 = stat["sha256"]
        .as_str()
        .filter(|s| is_valid_sha256_hex(s))
        .ok_or_else(|| TransferError::internal("protocol_error", "Peer stat omitted valid sha256"))?
        .to_owned();
    let chunk_bytes = stat["chunk_bytes"]
        .as_u64()
        .map(|n| (n as usize).clamp(1, TRANSFER_CHUNK_BYTES))
        .unwrap_or(TRANSFER_CHUNK_BYTES);

    let local_path_raw = request.local_path.clone();
    let overwrite = request.overwrite;
    let resume = request.resume;
    let tag = format!("pull:{}", peer.server_id);
    let expected_for_init = expected_sha256.clone();

    let (target, _lock, already_up_to_date, resume_offset) =
        tokio::task::spawn_blocking(move || {
            let target = validate_target_path(&local_path_raw, true)?;
            let lock = acquire_transfer_lock(&target)?;
            let (already_up_to_date, resume_offset) =
                init_staging_file_sync(&tag, &target, size, &expected_for_init, overwrite, resume)?;
            Ok::<_, TransferError>((target, lock, already_up_to_date, resume_offset))
        })
        .await
        .map_err(|e| TransferError::internal("io_error", format!("pull init failed: {e}")))??;

    if already_up_to_date {
        return Ok(TransferOutcome {
            state: "done".into(),
            direction: Direction::Pull.as_str().into(),
            machine: peer.name.clone(),
            local_path: target.to_string_lossy().into_owned(),
            remote_path: request.remote_path.clone(),
            size,
            sha256: expected_sha256,
            resumed_from_bytes: size,
            transferred_bytes: 0,
            chunks: 0,
            already_up_to_date: true,
        });
    }

    let part = part_file_path(
        &format!("pull:{}", peer.server_id),
        &target,
        size,
        &expected_sha256,
    );
    let mut offset = resume_offset;
    let mut transferred_bytes: u64 = 0;
    let mut chunks: u64 = 0;

    while offset < size {
        let wanted = ((size - offset) as usize).min(chunk_bytes);
        let resp = peer_post(
            client,
            peer,
            PULL_CHUNK_PATH,
            &json!({
                "path": request.remote_path,
                "offset": offset,
                "length": wanted,
            }),
        )
        .await?;

        let data_b64 = resp["data_b64"].as_str().ok_or_else(|| {
            TransferError::internal("protocol_error", "Peer pull chunk omitted data_b64")
        })?;
        let chunk_sha256 = resp["chunk_sha256"]
            .as_str()
            .filter(|s| is_valid_sha256_hex(s))
            .ok_or_else(|| {
                TransferError::internal(
                    "protocol_error",
                    "Peer pull chunk omitted valid chunk_sha256",
                )
            })?
            .to_owned();
        let bytes = URL_SAFE_NO_PAD.decode(data_b64.as_bytes()).map_err(|_| {
            TransferError::internal("protocol_error", "Peer pull chunk returned invalid base64")
        })?;
        if bytes.is_empty() {
            return Err(TransferError::internal(
                "protocol_error",
                "Peer pull chunk returned empty data before EOF",
            ));
        }

        let chunk_len = bytes.len() as u64;
        let part_clone = part.clone();
        tokio::task::spawn_blocking(move || {
            write_staging_chunk_sync(&part_clone, size, offset, &bytes, &chunk_sha256)
        })
        .await
        .map_err(|e| TransferError::internal("io_error", format!("write chunk failed: {e}")))??;

        offset += chunk_len;
        transferred_bytes += chunk_len;
        chunks += 1;
    }

    let part_clone = part.clone();
    let target_clone = target.clone();
    let expected_for_fin = expected_sha256.clone();
    tokio::task::spawn_blocking(move || {
        finalize_staging_file_sync(
            &part_clone,
            &target_clone,
            size,
            &expected_for_fin,
            overwrite,
        )
    })
    .await
    .map_err(|e| TransferError::internal("io_error", format!("finalize failed: {e}")))??;

    Ok(TransferOutcome {
        state: "done".into(),
        direction: Direction::Pull.as_str().into(),
        machine: peer.name.clone(),
        local_path: target.to_string_lossy().into_owned(),
        remote_path: request.remote_path.clone(),
        size,
        sha256: expected_sha256,
        resumed_from_bytes: resume_offset,
        transferred_bytes,
        chunks,
        already_up_to_date: false,
    })
}

#[derive(Debug, Clone)]
pub(crate) struct GitSyncRequest {
    pub direction: Direction,
    pub local_cwd: String,
    pub remote_cwd: String,
    pub include_uncommitted: bool,
    pub allow_dirty_target: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GitSyncOutcome {
    pub state: String,
    pub direction: String,
    pub machine: String,
    pub head_sha: String,
    pub branch: Option<String>,
    pub incremental_bundle: bool,
    pub commits_updated: bool,
    pub applied_uncommitted_diff: bool,
}

async fn peer_git_cleanup_best_effort(client: &PeerClient, peer: &Peer, paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let _ = peer_post(client, peer, GIT_CLEANUP_PATH, &json!({ "paths": paths })).await;
}

pub(crate) async fn git_sync(
    peer: &Peer,
    request: GitSyncRequest,
) -> Result<GitSyncOutcome, TransferError> {
    let client = PeerClient::for_peer(peer).map_err(|err| {
        TransferError::new(StatusCode::BAD_GATEWAY, "unavailable", err.to_string())
    })?;
    require_peer_capability(&client, peer, GIT_SYNC_CAPABILITY, "git.sync").await?;
    require_peer_capability(&client, peer, TRANSFER_CAPABILITY, "git.sync").await?;

    let local_inspect = git_inspect_local(&request.local_cwd).await?;
    let remote_val = peer_post(
        &client,
        peer,
        GIT_INSPECT_PATH,
        &json!({ "cwd": request.remote_cwd }),
    )
    .await?;
    let remote_inspect = GitInspect {
        head_sha: remote_val["head_sha"]
            .as_str()
            .filter(|s| is_valid_git_sha(s))
            .ok_or_else(|| {
                TransferError::internal("protocol_error", "Peer git inspect omitted valid head_sha")
            })?
            .to_owned(),
        branch: remote_val["branch"].as_str().map(str::to_owned),
        is_dirty: remote_val["is_dirty"].as_bool().unwrap_or(false),
        staging_dir: remote_val["staging_dir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                TransferError::internal("protocol_error", "Peer git inspect omitted staging_dir")
            })?
            .to_owned(),
    };

    match request.direction {
        Direction::Push => {
            if remote_inspect.is_dirty && !request.allow_dirty_target {
                return Err(TransferError::conflict(
                    "target_dirty",
                    format!(
                        "Destination Git working tree on {} has uncommitted changes; pass allow_dirty_target=true to overwrite them",
                        peer.name
                    ),
                ));
            }
            let prepared = git_prepare_local(
                &request.local_cwd,
                Some(&remote_inspect.head_sha),
                request.include_uncommitted,
            )
            .await?;

            let mut local_cleanup = TempFilesGuard::new();
            if let Some(p) = &prepared.bundle_path {
                local_cleanup.push(p.clone());
            }
            if let Some(p) = &prepared.patch_path {
                local_cleanup.push(p.clone());
            }

            let id = uuid::Uuid::new_v4();
            let remote_staging = remote_inspect.staging_dir.trim_end_matches('/');
            let mut remote_temp_files: Vec<String> = Vec::new();
            let mut remote_bundle: Option<String> = None;
            let mut remote_patch: Option<String> = None;

            let transfer_res: Result<(), TransferError> = async {
                if let Some(local_bundle) = &prepared.bundle_path {
                    let target_path = format!("{remote_staging}/{GIT_SYNC_TEMP_PREFIX}{id}.bundle");
                    remote_temp_files.push(target_path.clone());
                    push_file_with_client(
                        &client,
                        peer,
                        &TransferRequest {
                            direction: Direction::Push,
                            local_path: local_bundle.to_string_lossy().into_owned(),
                            remote_path: target_path.clone(),
                            overwrite: true,
                            resume: true,
                        },
                    )
                    .await?;
                    remote_bundle = Some(target_path);
                }
                if let Some(local_patch) = &prepared.patch_path {
                    let target_path = format!("{remote_staging}/{GIT_SYNC_TEMP_PREFIX}{id}.patch");
                    remote_temp_files.push(target_path.clone());
                    push_file_with_client(
                        &client,
                        peer,
                        &TransferRequest {
                            direction: Direction::Push,
                            local_path: local_patch.to_string_lossy().into_owned(),
                            remote_path: target_path.clone(),
                            overwrite: true,
                            resume: true,
                        },
                    )
                    .await?;
                    remote_patch = Some(target_path);
                }
                Ok(())
            }
            .await;

            if let Err(err) = transfer_res {
                peer_git_cleanup_best_effort(&client, peer, &remote_temp_files).await;
                return Err(err);
            }

            let applied = peer_post(
                &client,
                peer,
                GIT_APPLY_PATH,
                &json!({
                    "cwd": request.remote_cwd,
                    "allow_dirty_target": request.allow_dirty_target,
                    "branch": prepared.branch,
                    "bundle_path": remote_bundle,
                    "patch_path": remote_patch,
                }),
            )
            .await;

            let applied = match applied {
                Ok(val) => val,
                Err(err) => {
                    peer_git_cleanup_best_effort(&client, peer, &remote_temp_files).await;
                    return Err(err);
                }
            };

            Ok(GitSyncOutcome {
                state: "done".into(),
                direction: Direction::Push.as_str().into(),
                machine: peer.name.clone(),
                head_sha: applied["head_sha"]
                    .as_str()
                    .unwrap_or(&prepared.head_sha)
                    .to_owned(),
                branch: applied["branch"].as_str().map(str::to_owned),
                incremental_bundle: prepared.incremental_bundle,
                commits_updated: applied["commits_updated"].as_bool().unwrap_or(false),
                applied_uncommitted_diff: applied["applied_uncommitted_diff"]
                    .as_bool()
                    .unwrap_or(false),
            })
        }
        Direction::Pull => {
            if local_inspect.is_dirty && !request.allow_dirty_target {
                return Err(TransferError::conflict(
                    "target_dirty",
                    "Local Git working tree has uncommitted changes; pass allow_dirty_target=true to overwrite them",
                ));
            }
            let prepared = peer_post(
                &client,
                peer,
                GIT_PREPARE_PATH,
                &json!({
                    "cwd": request.remote_cwd,
                    "target_head": local_inspect.head_sha,
                    "include_uncommitted": request.include_uncommitted,
                }),
            )
            .await?;

            let remote_bundle = prepared["bundle_path"].as_str().map(str::to_owned);
            let remote_patch = prepared["patch_path"].as_str().map(str::to_owned);
            let remote_branch = prepared["branch"].as_str().map(str::to_owned);
            let incremental_bundle = prepared["incremental_bundle"].as_bool().unwrap_or(false);

            let mut remote_temp_files = Vec::new();
            if let Some(p) = &remote_bundle {
                remote_temp_files.push(p.clone());
            }
            if let Some(p) = &remote_patch {
                remote_temp_files.push(p.clone());
            }

            let pull_and_apply: Result<GitApplyOutcome, TransferError> = async {
                let local_staging = canonical_temp_dir()?;
                let id = uuid::Uuid::new_v4();
                let mut local_cleanup = TempFilesGuard::new();

                let local_bundle = if let Some(rb) = &remote_bundle {
                    let lb = local_staging.join(format!("{GIT_SYNC_TEMP_PREFIX}{id}.bundle"));
                    local_cleanup.push(lb.clone());
                    let lb_str = lb.to_string_lossy().into_owned();
                    pull_file_with_client(
                        &client,
                        peer,
                        &TransferRequest {
                            direction: Direction::Pull,
                            local_path: lb_str.clone(),
                            remote_path: rb.clone(),
                            overwrite: true,
                            resume: true,
                        },
                    )
                    .await?;
                    Some(lb_str)
                } else {
                    None
                };

                let local_patch = if let Some(rp) = &remote_patch {
                    let lp = local_staging.join(format!("{GIT_SYNC_TEMP_PREFIX}{id}.patch"));
                    local_cleanup.push(lp.clone());
                    let lp_str = lp.to_string_lossy().into_owned();
                    pull_file_with_client(
                        &client,
                        peer,
                        &TransferRequest {
                            direction: Direction::Pull,
                            local_path: lp_str.clone(),
                            remote_path: rp.clone(),
                            overwrite: true,
                            resume: true,
                        },
                    )
                    .await?;
                    Some(lp_str)
                } else {
                    None
                };

                git_apply_local(
                    &request.local_cwd,
                    request.allow_dirty_target,
                    remote_branch.as_deref(),
                    local_bundle.as_deref(),
                    local_patch.as_deref(),
                    None,
                )
                .await
            }
            .await;

            peer_git_cleanup_best_effort(&client, peer, &remote_temp_files).await;
            let outcome = pull_and_apply?;

            Ok(GitSyncOutcome {
                state: "done".into(),
                direction: Direction::Pull.as_str().into(),
                machine: peer.name.clone(),
                head_sha: outcome.head_sha,
                branch: outcome.branch,
                incremental_bundle,
                commits_updated: outcome.commits_updated,
                applied_uncommitted_diff: outcome.applied_uncommitted_diff,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        named, peer_router, required_test_state, sealed, serve, test_peer_device,
    };

    async fn spawn_e2ee_peer(
        server_id: &str,
        label: &str,
        device_id: &str,
        token: &str,
        accept_delegations: bool,
    ) -> (AppState, Peer) {
        let device = sealed(test_peer_device(device_id, token));
        let transport_key = device.transport_key.clone();
        let state = named(
            required_test_state("admin-tok", vec![device]),
            server_id,
            label,
        );
        state
            .peers
            .set_accepts_delegations(accept_delegations)
            .unwrap();
        let url = serve(peer_router(state.clone())).await;
        let peer = Peer {
            peer_id: format!("peer-{server_id}"),
            server_id: server_id.into(),
            name: label.into(),
            url,
            token: token.into(),
            device_id: device_id.into(),
            transport_key,
            transport_min_version: crate::transport::VERSION_V2,
            added_ms: 0,
            last_seen_ms: None,
            capabilities: vec![],
            manifest: None,
            unauthorized: false,
        };
        (state, peer)
    }

    fn make_deterministic_payload(len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for chunk in out.chunks_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let bytes = x.to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        out
    }

    fn git_sync_cmd(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git command should spawn");
        assert!(
            output.status.success(),
            "git {:?} failed: stdout={}, stderr={}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn init_git_repo(dir: &Path, branch: &str) {
        git_sync_cmd(dir, &["init", "-b", branch]);
        git_sync_cmd(dir, &["config", "user.name", "Muqun Test"]);
        git_sync_cmd(dir, &["config", "user.email", "test@muqun.local"]);
    }

    #[tokio::test]
    async fn e2ee_v2_multichunk_push_and_pull_roundtrip_and_zero_byte() {
        let (_peer_state, peer) =
            spawn_e2ee_peer("srv-mini", "mini", "dev-osk", "tok-e2ee", true).await;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("payload-5m.bin");
        let pushed = dir.path().join("nested/dir/pushed-5m.bin");
        let pulled = dir.path().join("pulled/out-5m.bin");

        // 5 MiB (> 4.5 MiB -> 3 chunks: 2 MiB + 2 MiB + 1 MiB)
        let payload = make_deterministic_payload(5 * 1024 * 1024 + 137);
        let expected_sha = sha256_bytes_hex(&payload);
        std::fs::write(&src, &payload).unwrap();

        let push_out = transfer_file(
            &peer,
            TransferRequest {
                direction: Direction::Push,
                local_path: src.to_string_lossy().into_owned(),
                remote_path: pushed.to_string_lossy().into_owned(),
                overwrite: false,
                resume: true,
            },
        )
        .await
        .expect("E2EE push should succeed");

        assert_eq!(push_out.state, "done");
        assert_eq!(push_out.direction, "push");
        assert_eq!(push_out.size, payload.len() as u64);
        assert_eq!(push_out.sha256, expected_sha);
        assert_eq!(push_out.resumed_from_bytes, 0);
        assert_eq!(push_out.transferred_bytes, payload.len() as u64);
        assert_eq!(push_out.chunks, 3);
        assert!(!push_out.already_up_to_date);
        assert_eq!(std::fs::read(&pushed).unwrap(), payload);

        let pull_out = transfer_file(
            &peer,
            TransferRequest {
                direction: Direction::Pull,
                local_path: pulled.to_string_lossy().into_owned(),
                remote_path: pushed.to_string_lossy().into_owned(),
                overwrite: false,
                resume: true,
            },
        )
        .await
        .expect("E2EE pull should succeed");

        assert_eq!(pull_out.state, "done");
        assert_eq!(pull_out.direction, "pull");
        assert_eq!(pull_out.size, payload.len() as u64);
        assert_eq!(pull_out.sha256, expected_sha);
        assert_eq!(pull_out.resumed_from_bytes, 0);
        assert_eq!(pull_out.transferred_bytes, payload.len() as u64);
        assert_eq!(pull_out.chunks, 3);
        assert!(!pull_out.already_up_to_date);
        assert_eq!(std::fs::read(&pulled).unwrap(), payload);

        // 0-byte file push + pull
        let empty_src = dir.path().join("empty.bin");
        let empty_dst = dir.path().join("empty-pushed.bin");
        let empty_pulled = dir.path().join("empty-pulled.bin");
        std::fs::write(&empty_src, b"").unwrap();

        let empty_push = transfer_file(
            &peer,
            TransferRequest {
                direction: Direction::Push,
                local_path: empty_src.to_string_lossy().into_owned(),
                remote_path: empty_dst.to_string_lossy().into_owned(),
                overwrite: false,
                resume: true,
            },
        )
        .await
        .expect("0-byte push should succeed");
        assert_eq!(empty_push.size, 0);
        assert_eq!(empty_push.chunks, 0);
        assert_eq!(empty_push.transferred_bytes, 0);
        assert_eq!(std::fs::read(&empty_dst).unwrap(), b"");

        let empty_pull = transfer_file(
            &peer,
            TransferRequest {
                direction: Direction::Pull,
                local_path: empty_pulled.to_string_lossy().into_owned(),
                remote_path: empty_dst.to_string_lossy().into_owned(),
                overwrite: false,
                resume: true,
            },
        )
        .await
        .expect("0-byte pull should succeed");
        assert_eq!(empty_pull.size, 0);
        assert_eq!(empty_pull.chunks, 0);
        assert_eq!(std::fs::read(&empty_pulled).unwrap(), b"");
    }

    #[tokio::test]
    async fn e2ee_v2_breakpoint_resume_and_fast_skip() {
        let (_peer_state, peer) =
            spawn_e2ee_peer("srv-mini", "mini", "dev-osk", "tok-resume", true).await;
        let client = PeerClient::for_peer(&peer).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("big-5m.bin");
        let dst = dir.path().join("resumed-5m.bin");

        let total_size = 5 * 1024 * 1024;
        let payload = make_deterministic_payload(total_size);
        let expected_sha = sha256_bytes_hex(&payload);
        std::fs::write(&src, &payload).unwrap();

        // Simulate an interrupted push after chunk 1 (2 MiB of 5 MiB) via real E2EE calls.
        let init = peer_post(
            &client,
            &peer,
            PUSH_INIT_PATH,
            &json!({
                "path": dst.to_string_lossy(),
                "size": total_size as u64,
                "expected_sha256": expected_sha,
                "overwrite": false,
                "resume": true,
            }),
        )
        .await
        .unwrap();
        assert_eq!(init["resume_offset"].as_u64(), Some(0));

        let first_chunk = &payload[..TRANSFER_CHUNK_BYTES];
        let first_sha = sha256_bytes_hex(first_chunk);
        peer_post(
            &client,
            &peer,
            PUSH_CHUNK_PATH,
            &json!({
                "path": dst.to_string_lossy(),
                "size": total_size as u64,
                "expected_sha256": expected_sha,
                "offset": 0u64,
                "data_b64": URL_SAFE_NO_PAD.encode(first_chunk),
                "chunk_sha256": first_sha,
            }),
        )
        .await
        .unwrap();

        // Idempotent retry of the same chunk succeeds without corrupting .part.
        peer_post(
            &client,
            &peer,
            PUSH_CHUNK_PATH,
            &json!({
                "path": dst.to_string_lossy(),
                "size": total_size as u64,
                "expected_sha256": expected_sha,
                "offset": 0u64,
                "data_b64": URL_SAFE_NO_PAD.encode(first_chunk),
                "chunk_sha256": first_sha,
            }),
        )
        .await
        .unwrap();

        let canonical_dst = validate_target_path(&dst.to_string_lossy(), false).unwrap();
        let part = part_file_path(
            "push:dev-osk",
            &canonical_dst,
            total_size as u64,
            &expected_sha,
        );
        assert_eq!(
            std::fs::metadata(&part).unwrap().len(),
            TRANSFER_CHUNK_BYTES as u64
        );
        assert!(!dst.exists());

        // Now resume with files.transfer (resume: true) -> only remaining 3 MiB transferred!
        let resumed = transfer_file(
            &peer,
            TransferRequest {
                direction: Direction::Push,
                local_path: src.to_string_lossy().into_owned(),
                remote_path: dst.to_string_lossy().into_owned(),
                overwrite: false,
                resume: true,
            },
        )
        .await
        .expect("resume push should complete");

        assert_eq!(resumed.resumed_from_bytes, 2 * 1024 * 1024);
        assert_eq!(resumed.transferred_bytes, 3 * 1024 * 1024);
        assert_eq!(resumed.chunks, 2);
        assert!(!resumed.already_up_to_date);
        assert_eq!(resumed.sha256, expected_sha);
        assert!(
            !part.exists(),
            "staging partial file should be renamed away"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), payload);

        // Re-run with overwrite: true -> fast skip!
        let skipped = transfer_file(
            &peer,
            TransferRequest {
                direction: Direction::Push,
                local_path: src.to_string_lossy().into_owned(),
                remote_path: dst.to_string_lossy().into_owned(),
                overwrite: true,
                resume: true,
            },
        )
        .await
        .expect("fast skip should succeed");

        assert!(skipped.already_up_to_date);
        assert_eq!(skipped.resumed_from_bytes, total_size as u64);
        assert_eq!(skipped.transferred_bytes, 0);
        assert_eq!(skipped.chunks, 0);

        // Also test pull breakpoint resume by pre-populating first 2 MiB in local .muqun-part-*.
        let pull_dst = dir.path().join("pulled-resumed-5m.bin");
        let canonical_pull_dst = validate_target_path(&pull_dst.to_string_lossy(), false).unwrap();
        let pull_part = part_file_path(
            &format!("pull:{}", peer.server_id),
            &canonical_pull_dst,
            total_size as u64,
            &expected_sha,
        );
        std::fs::write(&pull_part, &payload[..TRANSFER_CHUNK_BYTES]).unwrap();

        let pull_resumed = transfer_file(
            &peer,
            TransferRequest {
                direction: Direction::Pull,
                local_path: pull_dst.to_string_lossy().into_owned(),
                remote_path: dst.to_string_lossy().into_owned(),
                overwrite: false,
                resume: true,
            },
        )
        .await
        .expect("pull resume should complete");

        assert_eq!(pull_resumed.resumed_from_bytes, 2 * 1024 * 1024);
        assert_eq!(pull_resumed.transferred_bytes, 3 * 1024 * 1024);
        assert_eq!(pull_resumed.chunks, 2);
        assert!(!pull_part.exists());
        assert_eq!(std::fs::read(&pull_dst).unwrap(), payload);
    }

    #[tokio::test]
    async fn integrity_tampering_and_security_refusals() {
        let (_peer_state, peer) =
            spawn_e2ee_peer("srv-mini", "mini", "dev-osk", "tok-sec", true).await;
        let client = PeerClient::for_peer(&peer).unwrap();
        let dir = tempfile::tempdir().unwrap();

        // Existing target with sentinel bytes that must never be overwritten on errors.
        let target = dir.path().join("existing.bin");
        std::fs::write(&target, b"ORIGINAL-CONTENT").unwrap();
        let src = dir.path().join("source.bin");
        let data = b"replacement-bytes-123456";
        let data_sha = sha256_bytes_hex(data);
        std::fs::write(&src, data).unwrap();

        // 1. overwrite: false on existing file -> already_exists
        let err = transfer_file(
            &peer,
            TransferRequest {
                direction: Direction::Push,
                local_path: src.to_string_lossy().into_owned(),
                remote_path: target.to_string_lossy().into_owned(),
                overwrite: false,
                resume: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "already_exists");
        assert_eq!(std::fs::read(&target).unwrap(), b"ORIGINAL-CONTENT");

        // 2. Tampered chunk SHA-256 -> chunk_integrity_mismatch
        peer_post(
            &client,
            &peer,
            PUSH_INIT_PATH,
            &json!({
                "path": target.to_string_lossy(),
                "size": data.len() as u64,
                "expected_sha256": data_sha,
                "overwrite": true,
                "resume": false,
            }),
        )
        .await
        .unwrap();

        let bad_chunk_err = peer_post(
            &client,
            &peer,
            PUSH_CHUNK_PATH,
            &json!({
                "path": target.to_string_lossy(),
                "size": data.len() as u64,
                "expected_sha256": data_sha,
                "offset": 0u64,
                "data_b64": URL_SAFE_NO_PAD.encode(b"TAMPERED-PAYLOAD-1234567"),
                "chunk_sha256": data_sha,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(bad_chunk_err.code, "chunk_integrity_mismatch");
        assert_eq!(std::fs::read(&target).unwrap(), b"ORIGINAL-CONTENT");

        // 3. Mismatched final SHA-256 (chunk digest matches bogus bytes, but final digest does not)
        let bogus = b"bogus-bytes-same-length!";
        let bogus_sha = sha256_bytes_hex(bogus);
        assert_ne!(bogus_sha, data_sha);
        peer_post(
            &client,
            &peer,
            PUSH_CHUNK_PATH,
            &json!({
                "path": target.to_string_lossy(),
                "size": data.len() as u64,
                "expected_sha256": data_sha,
                "offset": 0u64,
                "data_b64": URL_SAFE_NO_PAD.encode(bogus),
                "chunk_sha256": bogus_sha,
            }),
        )
        .await
        .unwrap();

        let fin_err = peer_post(
            &client,
            &peer,
            PUSH_COMPLETE_PATH,
            &json!({
                "path": target.to_string_lossy(),
                "size": data.len() as u64,
                "expected_sha256": data_sha,
                "overwrite": true,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(fin_err.code, "integrity_mismatch");
        assert_eq!(std::fs::read(&target).unwrap(), b"ORIGINAL-CONTENT");
        let canonical_target = validate_target_path(&target.to_string_lossy(), false).unwrap();
        let part = part_file_path(
            "push:dev-osk",
            &canonical_target,
            data.len() as u64,
            &data_sha,
        );
        assert!(
            !part.exists(),
            "corrupted staging partial file must be removed on integrity_mismatch"
        );

        // 4. Active transfer lock -> 409 transfer_busy
        {
            let _guard = acquire_transfer_lock(&canonical_target).unwrap();
            let busy_err = transfer_file(
                &peer,
                TransferRequest {
                    direction: Direction::Push,
                    local_path: src.to_string_lossy().into_owned(),
                    remote_path: target.to_string_lossy().into_owned(),
                    overwrite: true,
                    resume: true,
                },
            )
            .await
            .unwrap_err();
            assert_eq!(busy_err.code, "transfer_busy");
        }

        // 5. Symlink escape, .. traversal, sensitive dot segments, and Gateway private paths
        #[cfg(unix)]
        {
            let sym_src = dir.path().join("sym-src");
            std::os::unix::fs::symlink(&src, &sym_src).unwrap();
            assert_eq!(
                validate_source_path(&sym_src.to_string_lossy())
                    .unwrap_err()
                    .code,
                "path_not_allowed"
            );

            let sym_dir = dir.path().join("sym-dir");
            std::os::unix::fs::symlink(dir.path(), &sym_dir).unwrap();
            assert_eq!(
                validate_target_path(&sym_dir.join("out.bin").to_string_lossy(), false)
                    .unwrap_err()
                    .code,
                "path_not_allowed"
            );
            assert_eq!(
                validate_git_repo_dir(&sym_dir.to_string_lossy())
                    .unwrap_err()
                    .code,
                "path_not_allowed"
            );
        }

        let traversal = format!("{}/../etc/passwd", dir.path().display());
        assert_eq!(
            validate_source_path(&traversal).unwrap_err().code,
            "path_not_allowed"
        );
        assert_eq!(
            validate_target_path(&traversal, false).unwrap_err().code,
            "path_not_allowed"
        );

        for sensitive in [
            ".ssh/id_rsa",
            ".gnupg/secring.gpg",
            ".aws/credentials",
            ".kube/config",
            ".docker/config.json",
            ".netrc",
            ".npmrc",
            ".pypirc",
            "project/.env",
            "project/.env.production",
            "project/.git/hooks/pre-commit",
            "project/.git/config",
        ] {
            let p = dir.path().join(sensitive);
            assert_eq!(
                validate_target_path(&p.to_string_lossy(), false)
                    .unwrap_err()
                    .code,
                "path_not_allowed",
                "expected refusal for {sensitive}"
            );
        }

        if let Ok(cfg_dir) = crate::platform::store::config_dir() {
            let priv_path = cfg_dir.join("config.json");
            assert_eq!(
                validate_target_path(&priv_path.to_string_lossy(), false)
                    .unwrap_err()
                    .code,
                "path_not_allowed"
            );
        }

        // 6. accept_delegations == false -> peer_forbidden
        let (_no_del_state, no_del_peer) =
            spawn_e2ee_peer("srv-nodel", "nodel", "dev-osk", "tok-nodel", false).await;
        let nodel_err = transfer_file(
            &no_del_peer,
            TransferRequest {
                direction: Direction::Push,
                local_path: src.to_string_lossy().into_owned(),
                remote_path: dir
                    .path()
                    .join("blocked.bin")
                    .to_string_lossy()
                    .into_owned(),
                overwrite: false,
                resume: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(nodel_err.code, "peer_forbidden");

        // 7. Unpaired token -> unauthorized
        let mut bad_token_peer = peer.clone();
        bad_token_peer.token = "wrong-token".into();
        let unauth_err = transfer_file(
            &bad_token_peer,
            TransferRequest {
                direction: Direction::Push,
                local_path: src.to_string_lossy().into_owned(),
                remote_path: dir.path().join("unauth.bin").to_string_lossy().into_owned(),
                overwrite: false,
                resume: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(unauth_err.code, "unauthorized");

        // 8. Missing peer capability -> feature_unsupported
        let legacy_router = axum::Router::new().route(
            "/api/capabilities",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "capabilities": ["mcp_file_present_v1"],
                    "transport_versions": [1, 2],
                }))
            }),
        );
        let legacy_peer = Peer {
            peer_id: "peer-legacy".into(),
            server_id: "srv-legacy".into(),
            name: "legacy".into(),
            url: serve(legacy_router).await,
            token: "tok-legacy".into(),
            device_id: "dev-osk".into(),
            transport_key: None,
            transport_min_version: 1,
            added_ms: 0,
            last_seen_ms: None,
            capabilities: vec![],
            manifest: None,
            unauthorized: false,
        };
        let cap_err = transfer_file(
            &legacy_peer,
            TransferRequest {
                direction: Direction::Push,
                local_path: src.to_string_lossy().into_owned(),
                remote_path: dir.path().join("legacy.bin").to_string_lossy().into_owned(),
                overwrite: false,
                resume: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(cap_err.code, "feature_unsupported");
        assert!(cap_err.message.contains("upgrade"));
        assert!(cap_err.message.contains(TRANSFER_CAPABILITY));
    }

    #[tokio::test]
    async fn e2ee_v2_git_sync_push_incremental_pull_and_dirty_guard() {
        let (_peer_state, peer) =
            spawn_e2ee_peer("srv-mini", "mini", "dev-osk", "tok-git", true).await;
        let dir = tempfile::tempdir().unwrap();
        let repo_a = dir.path().join("repo-a");
        let repo_b = dir.path().join("repo-b");
        std::fs::create_dir_all(&repo_a).unwrap();

        // Initialize repo A with a base commit and clone into repo B so both share history.
        init_git_repo(&repo_a, "main");
        std::fs::write(repo_a.join("README.md"), "base line\n").unwrap();
        git_sync_cmd(&repo_a, &["add", "README.md"]);
        git_sync_cmd(&repo_a, &["commit", "-m", "base"]);

        git_sync_cmd(
            dir.path(),
            &[
                "clone",
                &repo_a.to_string_lossy(),
                &repo_b.to_string_lossy(),
            ],
        );
        git_sync_cmd(&repo_b, &["config", "user.name", "Muqun Test"]);
        git_sync_cmd(&repo_b, &["config", "user.email", "test@muqun.local"]);

        // On repo A: create a feature branch, add a new commit + an uncommitted modification.
        git_sync_cmd(&repo_a, &["checkout", "-b", "feat/sync-test"]);
        std::fs::write(repo_a.join("README.md"), "base line\ncommitted on A\n").unwrap();
        git_sync_cmd(&repo_a, &["add", "README.md"]);
        git_sync_cmd(&repo_a, &["commit", "-m", "commit from A"]);
        let head_a = git_sync_cmd(&repo_a, &["rev-parse", "HEAD"]);
        std::fs::write(
            repo_a.join("README.md"),
            "base line\ncommitted on A\nuncommitted edit on A\n",
        )
        .unwrap();

        // 1. E2EE push A -> clean B
        let pushed = git_sync(
            &peer,
            GitSyncRequest {
                direction: Direction::Push,
                local_cwd: repo_a.to_string_lossy().into_owned(),
                remote_cwd: repo_b.to_string_lossy().into_owned(),
                include_uncommitted: true,
                allow_dirty_target: false,
            },
        )
        .await
        .expect("git.sync push should succeed");

        assert_eq!(pushed.state, "done");
        assert_eq!(pushed.direction, "push");
        assert_eq!(pushed.head_sha, head_a);
        assert_eq!(pushed.branch.as_deref(), Some("feat/sync-test"));
        assert!(pushed.incremental_bundle);
        assert!(pushed.commits_updated);
        assert!(pushed.applied_uncommitted_diff);
        assert_eq!(git_sync_cmd(&repo_b, &["rev-parse", "HEAD"]), head_a);
        assert_eq!(
            git_sync_cmd(&repo_b, &["symbolic-ref", "--short", "HEAD"]),
            "feat/sync-test"
        );
        assert_eq!(
            std::fs::read_to_string(repo_b.join("README.md")).unwrap(),
            "base line\ncommitted on A\nuncommitted edit on A\n"
        );

        // 2. Pushing again to now-dirty B with allow_dirty_target=false -> refused with target_dirty
        let dirty_err = git_sync(
            &peer,
            GitSyncRequest {
                direction: Direction::Push,
                local_cwd: repo_a.to_string_lossy().into_owned(),
                remote_cwd: repo_b.to_string_lossy().into_owned(),
                include_uncommitted: true,
                allow_dirty_target: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(dirty_err.code, "target_dirty");

        // 3. Commit on B, add another commit + uncommitted edit on B, clean A, then incremental pull B -> A
        git_sync_cmd(&repo_b, &["add", "README.md"]);
        git_sync_cmd(&repo_b, &["commit", "-m", "commit from B"]);
        let head_b = git_sync_cmd(&repo_b, &["rev-parse", "HEAD"]);
        std::fs::write(
            repo_b.join("README.md"),
            "base line\ncommitted on A\nuncommitted edit on A\nuncommitted edit on B\n",
        )
        .unwrap();

        // First verify pull refuses while A is dirty with allow_dirty_target=false.
        let local_dirty_err = git_sync(
            &peer,
            GitSyncRequest {
                direction: Direction::Pull,
                local_cwd: repo_a.to_string_lossy().into_owned(),
                remote_cwd: repo_b.to_string_lossy().into_owned(),
                include_uncommitted: true,
                allow_dirty_target: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(local_dirty_err.code, "target_dirty");

        // Clean repo A and pull incrementally from B.
        git_sync_cmd(&repo_a, &["reset", "--hard", "HEAD"]);
        let pulled = git_sync(
            &peer,
            GitSyncRequest {
                direction: Direction::Pull,
                local_cwd: repo_a.to_string_lossy().into_owned(),
                remote_cwd: repo_b.to_string_lossy().into_owned(),
                include_uncommitted: true,
                allow_dirty_target: false,
            },
        )
        .await
        .expect("git.sync pull should succeed");

        assert_eq!(pulled.state, "done");
        assert_eq!(pulled.direction, "pull");
        assert_eq!(pulled.head_sha, head_b);
        assert_eq!(pulled.branch.as_deref(), Some("feat/sync-test"));
        assert!(pulled.incremental_bundle);
        assert!(pulled.commits_updated);
        assert!(pulled.applied_uncommitted_diff);
        assert_eq!(git_sync_cmd(&repo_a, &["rev-parse", "HEAD"]), head_b);
        assert_eq!(
            std::fs::read_to_string(repo_a.join("README.md")).unwrap(),
            "base line\ncommitted on A\nuncommitted edit on A\nuncommitted edit on B\n"
        );
    }
}
