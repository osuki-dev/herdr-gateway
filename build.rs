//! Embeds the pinned herdr-core executable for the build target.
//!
//! herdr-core ships no library crate, so the gateway carries the released
//! executable itself (`include_bytes!` behind `cfg(herdr_core_embedded)`) and
//! materialises it at runtime. The release and its per-target sha256 are
//! pinned in `herdr-core.pin`; nothing here follows `latest.json`.
//!
//! The archive is looked for, in order:
//! 1. `MUQUN_HERDR_CORE_BINARY`: an executable to embed as is. A development
//!    override: it is NOT checksum-verified and the build says so.
//! 2. `MUQUN_HERDR_CORE_ARCHIVE`: a local `herdr-core-<target>.tar.gz`,
//!    verified against the pin (the offline path).
//! 3. `vendor/herdr-core/<version>/herdr-core-<target>.tar.gz`, verified. CI
//!    fills it on the host with `scripts/fetch-herdr-core.sh` before a `cross`
//!    build, so nothing inside that container needs network or curl.
//! 4. Otherwise it is downloaded with `curl` into that same cache, verified.
//!
//! Targets without an upstream build (and every non-Unix target, where the
//! backend cannot run) compile without it; the gateway then neither offers nor
//! defaults to the backend.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

const RELEASES: &str = "https://releases.herdr.dev/core";

struct Pin {
    version: String,
    targets: Vec<(String, String)>,
}

fn main() {
    println!("cargo::rustc-check-cfg=cfg(herdr_core_embedded)");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=herdr-core.pin");
    println!("cargo::rerun-if-env-changed=MUQUN_HERDR_CORE_ARCHIVE");
    println!("cargo::rerun-if-env-changed=MUQUN_HERDR_CORE_BINARY");

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let pin = read_pin(&manifest.join("herdr-core.pin"));
    println!("cargo::rustc-env=MUQUN_HERDR_CORE_VERSION={}", pin.version);

    let Some(target) = target_key() else {
        return;
    };
    let Some(sha256) = pin
        .targets
        .iter()
        .find(|(key, _)| key == target)
        .map(|(_, sha)| sha.clone())
    else {
        return;
    };

    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let embedded = out.join("herdr-core");
    if let Some(binary) = env::var_os("MUQUN_HERDR_CORE_BINARY").filter(|v| !v.is_empty()) {
        let binary = PathBuf::from(binary);
        println!("cargo::rerun-if-changed={}", binary.display());
        println!(
            "cargo::warning=embedding UNVERIFIED herdr-core from MUQUN_HERDR_CORE_BINARY={} (development override)",
            binary.display()
        );
        fs::copy(&binary, &embedded).unwrap_or_else(|error| {
            fail(&format!(
                "MUQUN_HERDR_CORE_BINARY={} could not be read: {error}",
                binary.display()
            ))
        });
    } else {
        let asset = format!("herdr-core-{target}.tar.gz");
        let url = format!("{RELEASES}/{}/{asset}", pin.version);
        let archive = match env::var_os("MUQUN_HERDR_CORE_ARCHIVE").filter(|v| !v.is_empty()) {
            Some(path) => {
                let path = PathBuf::from(path);
                println!("cargo::rerun-if-changed={}", path.display());
                if !path.is_file() {
                    fail(&format!(
                        "MUQUN_HERDR_CORE_ARCHIVE={} does not exist; download {url} there",
                        path.display()
                    ));
                }
                path
            }
            None => {
                let cache = manifest
                    .join("vendor/herdr-core")
                    .join(&pin.version)
                    .join(&asset);
                if !cache.is_file() || sha256_file(&cache) != sha256 {
                    download(&url, &cache, &sha256, target);
                }
                cache
            }
        };
        let actual = sha256_file(&archive);
        if actual != sha256 {
            fail(&format!(
                "{} has sha256 {actual}, but herdr-core.pin requires {sha256} for herdr-core {} \
                 {target}. Replace it with {url}.",
                archive.display(),
                pin.version
            ));
        }
        extract(&archive, &out, &embedded);
    }

    let digest = sha256_file(&embedded);
    println!("cargo::rustc-env=MUQUN_HERDR_CORE_SHA256={digest}");
    println!(
        "cargo::rustc-env=MUQUN_HERDR_CORE_PATH={}",
        embedded.display()
    );
    println!("cargo::rustc-cfg=herdr_core_embedded");
}

/// The upstream asset name for the target being built (never the host).
fn target_key() -> Option<&'static str> {
    let os = env::var("CARGO_CFG_TARGET_OS").ok()?;
    let arch = env::var("CARGO_CFG_TARGET_ARCH").ok()?;
    match (os.as_str(), arch.as_str()) {
        ("linux", "x86_64") => Some("linux-x86_64"),
        ("linux", "aarch64") => Some("linux-aarch64"),
        ("macos", "x86_64") => Some("macos-x86_64"),
        ("macos", "aarch64") => Some("macos-aarch64"),
        _ => None,
    }
}

fn read_pin(path: &Path) -> Pin {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|error| fail(&format!("cannot read {}: {error}", path.display())));
    let mut version = None;
    let mut targets = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        let (Some(key), Some(value), None) = (words.next(), words.next(), words.next()) else {
            fail(&format!("malformed line in {}: {line}", path.display()));
        };
        match key {
            "version" => version = Some(value.to_owned()),
            "generation" => {}
            target => targets.push((target.to_owned(), value.to_ascii_lowercase())),
        }
    }
    Pin {
        version: version.unwrap_or_else(|| fail("herdr-core.pin has no version")),
        targets,
    }
}

fn download(url: &str, cache: &Path, sha256: &str, target: &str) {
    let dir = cache.parent().unwrap();
    fs::create_dir_all(dir)
        .unwrap_or_else(|error| fail(&format!("cannot create {}: {error}", dir.display())));
    let partial = dir.join(format!(".download-{}", std::process::id()));
    let status = Command::new("curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--connect-timeout",
            "20",
            "--max-time",
            "300",
            "--output",
        ])
        .arg(&partial)
        .arg(url)
        .status();
    let ok = matches!(status, Ok(status) if status.success());
    if !ok || sha256_file(&partial) != sha256 {
        let _ = fs::remove_file(&partial);
        fail(&format!(
            "could not download {url} (sha256 {sha256}). Offline? Fetch it with \
             `scripts/fetch-herdr-core.sh {target}` or point MUQUN_HERDR_CORE_ARCHIVE at a copy."
        ));
    }
    fs::rename(&partial, cache).unwrap_or_else(|error| {
        fail(&format!("cannot store {}: {error}", cache.display()));
    });
}

fn extract(archive: &Path, out: &Path, embedded: &Path) {
    let staging = out.join("herdr-core-archive");
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).unwrap();
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(&staging)
        .arg("herdr-core")
        .status();
    if !matches!(status, Ok(status) if status.success()) {
        fail(&format!(
            "could not extract herdr-core from {} (is `tar` installed?)",
            archive.display()
        ));
    }
    fs::rename(staging.join("herdr-core"), embedded).unwrap();
    let _ = fs::remove_dir_all(&staging);
}

fn sha256_file(path: &Path) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn fail(message: &str) -> ! {
    panic!("herdr-core embedding: {message}");
}
