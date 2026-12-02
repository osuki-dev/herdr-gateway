//! Gateway-owned helper process groups that must not outlive the gateway.
//!
//! ACP adapters, Pi and the private Codex app-server each run in their own
//! process group, and the gateway's shutdown kills those groups. A gateway that
//! crashes or is SIGKILLed cannot. Under the systemd user unit the unit's
//! cgroup is killed instead; launchd (macOS) and Linux without systemd have no
//! such net, so each group is recorded in `<state>/helper-groups` while it
//! runs, and the next gateway kills what a previous run left behind before it
//! starts anything ([`reap_recorded`]).
//!
//! A record is the group id and the leader's start time, so a recycled pid is
//! never mistaken for a helper: a group is killed only while its leader is the
//! very process that was recorded, or, once the leader is gone, only members
//! started after it that are still in that group.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

const FILE: &str = "helper-groups";

static RECORDS: Mutex<Vec<(i32, u64)>> = Mutex::new(Vec::new());

/// Keeps one helper group recorded until dropped, which the owner does once
/// it has killed and reaped the group.
pub(crate) struct Recorded(Option<(i32, u64)>);

impl Recorded {
    /// Record the group led by `pid` (a child spawned with `process_group(0)`).
    pub(crate) fn new(pid: Option<u32>) -> Self {
        let record = pid
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(|pid| process(pid).map(|info| (pid, info.start)));
        if let Some(record) = record {
            let mut records = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
            records.push(record);
            persist(&records);
        }
        Self(record)
    }
}

impl Drop for Recorded {
    fn drop(&mut self) {
        if let Some(record) = self.0.take() {
            let mut records = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
            records.retain(|entry| *entry != record);
            persist(&records);
        }
    }
}

fn path() -> Option<PathBuf> {
    crate::state_dir().ok().map(|dir| dir.join(FILE))
}

fn persist(records: &[(i32, u64)]) {
    let Some(path) = path() else { return };
    let text: String = records
        .iter()
        .map(|(pgid, start)| format!("{pgid} {start}\n"))
        .collect();
    let _ = crate::write_secret_file(&path, text.as_bytes());
}

/// Kill the helper groups a previous gateway run recorded and did not reap,
/// then clear the record. Call once at startup, before any helper starts.
pub(crate) fn reap_recorded() {
    let Some(path) = path() else { return };
    let killed = reap_from(&path);
    if killed > 0 {
        tracing::info!("stopped {killed} helper process(es) a previous gateway run left behind");
    }
}

/// [`reap_recorded`] for the record at `path`; returns how many processes it
/// signalled.
pub(crate) fn reap_from(path: &Path) -> usize {
    let Ok(text) = std::fs::read_to_string(path) else {
        return 0;
    };
    let records: Vec<(i32, u64)> = text
        .lines()
        .filter_map(|line| {
            let (pgid, start) = line.split_once(' ')?;
            Some((pgid.parse().ok()?, start.parse().ok()?))
        })
        .filter(|(pgid, _)| *pgid > 1)
        .collect();
    let _ = std::fs::remove_file(path);
    if records.is_empty() {
        return 0;
    }
    let all = processes();
    let mut killed = 0;
    for (pgid, start) in records {
        let members: Vec<&Info> = all.iter().filter(|info| info.pgid == pgid).collect();
        match members.iter().find(|info| info.pid == pgid) {
            Some(leader) if leader.start == start => {
                // SAFETY: signalling a process group; no memory is shared.
                if unsafe { libc::killpg(pgid, libc::SIGKILL) } == 0 {
                    killed += members.len();
                }
            }
            Some(_) => {} // The id was recycled for another group.
            None => {
                for member in members.iter().filter(|info| info.start >= start) {
                    // SAFETY: signalling one process; no memory is shared.
                    if unsafe { libc::kill(member.pid, libc::SIGKILL) } == 0 {
                        killed += 1;
                    }
                }
            }
        }
    }
    killed
}

#[derive(Debug, Clone, Copy)]
struct Info {
    pid: i32,
    pgid: i32,
    /// Start time in the platform's own unit (clock ticks since boot on
    /// Linux, microseconds since the epoch on macOS); only compared.
    start: u64,
}

#[cfg(target_os = "linux")]
fn process(pid: i32) -> Option<Info> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `comm` is parenthesised and may contain spaces; fields follow the last ')'.
    let fields: Vec<&str> = stat.get(stat.rfind(')')? + 2..)?.split(' ').collect();
    Some(Info {
        pid,
        pgid: fields.get(2)?.parse().ok()?,
        start: fields.get(19)?.parse().ok()?,
    })
}

#[cfg(target_os = "linux")]
fn processes() -> Vec<Info> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(process)
        .collect()
}

#[cfg(target_os = "macos")]
fn process(pid: i32) -> Option<Info> {
    // SAFETY: an all-zero proc_bsdinfo is valid; proc_pidinfo fills it and
    // reports how many bytes it wrote.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (written == size).then(|| Info {
        pid,
        pgid: info.pbi_pgid as i32,
        start: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
    })
}

#[cfg(target_os = "macos")]
fn processes() -> Vec<Info> {
    let mut pids = vec![0 as libc::pid_t; 8192];
    // SAFETY: the buffer is writable for the advertised byte size.
    let count = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr().cast(),
            (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    pids.truncate(usize::try_from(count).unwrap_or(0));
    pids.into_iter()
        .filter(|pid| *pid > 0)
        .filter_map(process)
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process(_pid: i32) -> Option<Info> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn processes() -> Vec<Info> {
    Vec::new()
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    fn group() -> std::process::Child {
        // A leader and a member that outlives it, like an ACP adapter and the
        // agent CLI it started.
        std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 60 & sleep 60"])
            .process_group(0)
            .spawn()
            .unwrap()
    }

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn a_left_behind_helper_group_is_killed_and_a_recycled_id_is_not() {
        let dir = crate::test_state_dir().join(format!("helpers-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join(FILE);

        let mut left = group();
        let mut other = group();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let left_pid = left.id() as i32;
        let other_pid = other.id() as i32;
        let left_start = process(left_pid).unwrap().start;
        let other_start = process(other_pid).unwrap().start;
        let members = |pgid| {
            processes()
                .into_iter()
                .filter(|info| info.pgid == pgid)
                .count()
        };
        let left_members = members(left_pid);
        assert!(left_members >= 2, "{left_members}");
        // `other` stands for a recycled id: recorded with another start time.
        std::fs::write(
            &record,
            format!("{left_pid} {left_start}\n{other_pid} {}\n", other_start + 1),
        )
        .unwrap();

        assert_eq!(reap_from(&record), left_members);
        left.wait().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(members(left_pid), 0, "the whole group is gone");
        assert!(
            alive(other_pid),
            "a group that is not the recorded one is kept"
        );
        assert!(!record.exists());

        // SAFETY: the test's own group.
        unsafe { libc::killpg(other_pid, libc::SIGKILL) };
        other.wait().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
