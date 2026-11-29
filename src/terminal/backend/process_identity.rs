//! Native process identity, not PID identity. Unknown platforms fail closed.

/// Whether this platform can verify a process incarnation at all. Without it no
/// pane is ever verified, so checkpoints could never be recovered.
pub(crate) const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));

#[cfg(target_os = "linux")]
fn process(pid: u32) -> Option<(u32, String)> {
    use std::os::unix::fs::MetadataExt;
    let path = format!("/proc/{pid}/stat");
    let metadata = std::fs::metadata(&path).ok()?;
    // SAFETY: geteuid has no arguments or memory requirements.
    if metadata.uid() != unsafe { libc::geteuid() } {
        return None;
    }
    let stat = std::fs::read_to_string(path).ok()?;
    let fields: Vec<_> = stat
        .get(stat.rfind(')')? + 2..)?
        .split_whitespace()
        .collect();
    if matches!(*fields.first()?, "Z" | "X") {
        return None;
    }
    let parent = fields.get(1)?.parse().ok()?;
    let start = fields.get(19)?.parse::<u64>().ok()?;
    Some((parent, format!("{pid}:{start}")))
}

#[cfg(target_os = "macos")]
fn process(pid: u32) -> Option<(u32, String)> {
    let pid = i32::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: the kernel receives an exactly sized output buffer; it is read
    // only after proc_pidinfo reports that it initialized the complete struct.
    if unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    } != size
    {
        return None;
    }
    // SAFETY: successful full-sized proc_pidinfo initialized this struct.
    let info = unsafe { info.assume_init() };
    // SAFETY: geteuid has no arguments or memory requirements.
    if info.pbi_uid != unsafe { libc::geteuid() } || info.pbi_status == libc::SZOMB {
        return None;
    }
    Some((
        info.pbi_ppid,
        format!("{pid}:{}:{}", info.pbi_start_tvsec, info.pbi_start_tvusec),
    ))
}

/// The live parent of `pid` (same user, not a zombie), where the platform says.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn parent_of(pid: u32) -> Option<u32> {
    process(pid).map(|(parent, _)| parent)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn parent_of(_pid: u32) -> Option<u32> {
    None
}

/// Whether `ancestor` is `pid` or one of its live ancestors.
pub(crate) fn descends_from(pid: u32, ancestor: u32) -> bool {
    let mut current = pid;
    for _ in 0..64 {
        if current == ancestor {
            return true;
        }
        match parent_of(current) {
            Some(parent) if current > 1 => current = parent,
            _ => return false,
        }
    }
    false
}
