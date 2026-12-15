use super::principal::ProcessPrincipal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub principal: ProcessPrincipal,
    pub parent: u32,
    pub uid: u32,
}

#[cfg(target_os = "linux")]
pub(crate) fn snapshot(pid: u32) -> Option<Snapshot> {
    fn stat(pid: u32) -> Option<(u32, u64)> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (id, _) = text.split_once(' ')?;
        if id.parse::<u32>().ok()? != pid || pid == 0 {
            return None;
        }
        let mut words = text.get(text.rfind(')')? + 2..)?.split_whitespace();
        let state = words.next()?;
        let parent = words.next()?.parse().ok()?;
        let start = words.nth(17)?.parse().ok()?;
        (!matches!(state, "Z" | "X" | "x") && parent != 0 && start != 0).then_some((parent, start))
    }

    let (parent, start) = stat(pid)?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let mut uids = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace();
    let uid = uids.next()?.parse().ok()?;
    let effective_uid = uids.next()?.parse::<u32>().ok()?;
    if effective_uid != uid || stat(pid)? != (parent, start) {
        return None;
    }
    Some(Snapshot {
        principal: ProcessPrincipal {
            pid,
            start_time: start,
        },
        parent,
        uid,
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn snapshot(pid: u32) -> Option<Snapshot> {
    let mut value = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let length = std::mem::size_of::<libc::proc_bsdinfo>();
    // proc_pidinfo writes a fixed SDK record; inspect it only after a full read.
    let filled = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            i32::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            value.as_mut_ptr().cast(),
            i32::try_from(length).ok()?,
        )
    };
    if filled != i32::try_from(length).ok()? {
        let error = std::io::Error::last_os_error().raw_os_error();
        return if filled <= 0 && matches!(error, Some(libc::EPERM | libc::EACCES)) {
            sysctl_snapshot(pid)
        } else {
            None
        };
    }
    bsd_snapshot(pid, unsafe { value.assume_init() })
}

#[cfg(target_os = "macos")]
fn bsd_snapshot(pid: u32, value: libc::proc_bsdinfo) -> Option<Snapshot> {
    if value.pbi_pid != pid
        || pid == 0
        // UID 0 may be a separately proven Rex system root, never a caller
        // or agent owner. A normal process must not borrow an effective UID.
        || (value.pbi_uid != 0 && value.pbi_uid != value.pbi_ruid)
        || value.pbi_ppid == 0
        || value.pbi_status == 5
        || value.pbi_start_tvsec == 0
        || value.pbi_start_tvusec >= 1_000_000
    {
        return None;
    }
    let birth = value
        .pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(value.pbi_start_tvusec)?;
    Some(Snapshot {
        principal: ProcessPrincipal {
            pid,
            start_time: birth,
        },
        parent: value.pbi_ppid,
        uid: value.pbi_uid,
    })
}

#[cfg(target_os = "macos")]
fn sysctl_snapshot(pid: u32) -> Option<Snapshot> {
    #[repr(C)]
    #[derive(Default)]
    struct Facts {
        birth: u64,
        pid: u32,
        parent: u32,
        uid: u32,
        status: i32,
    }
    unsafe extern "C" {
        fn zynk_m0_sysctl_snapshot(pid: libc::c_int, out: *mut Facts) -> libc::c_int;
    }
    let mut facts = Facts::default();
    // Only the SDK-typed shim reads kinfo_proc; this is our own plain record.
    let result = unsafe { zynk_m0_sysctl_snapshot(i32::try_from(pid).ok()?, &mut facts) };
    if result != 0
        || facts.pid != pid
        || pid == 0
        || facts.parent == 0
        || facts.status == 5
        || facts.birth == 0
    {
        return None;
    }
    Some(Snapshot {
        principal: ProcessPrincipal {
            pid,
            start_time: facts.birth,
        },
        parent: facts.parent,
        uid: facts.uid,
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn image(pid: u32) -> Option<String> {
    let before = snapshot(pid)?;
    let mut bytes = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length = unsafe {
        libc::proc_pidpath(
            i32::try_from(pid).ok()?,
            bytes.as_mut_ptr().cast(),
            bytes.len() as u32,
        )
    };
    if length <= 0 || snapshot(pid)? != before {
        return None;
    }
    let end = bytes.iter().position(|byte| *byte == 0)?;
    String::from_utf8(bytes[..end].to_vec()).ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn own_native_snapshot_has_a_live_birth_pin() {
        let pid = std::process::id();
        let value = super::snapshot(pid).unwrap();
        assert_eq!(value.principal.pid, pid);
        assert!(value.principal.start_time > 0);
        assert!(value.parent > 0);
        assert_eq!(value.uid, unsafe { libc::geteuid() });
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn typed_sysctl_and_proc_pidinfo_agree_where_both_can_read() {
        let pid = std::process::id();
        assert_eq!(super::snapshot(pid), super::sysctl_snapshot(pid));
        assert!(super::sysctl_snapshot(0).is_none());
        assert!(super::sysctl_snapshot(u32::MAX).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn g2_m3_darwin_rejects_a_process_with_different_real_and_effective_uid() {
        let mut status = unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
        status.pbi_pid = 19;
        status.pbi_ppid = 10;
        status.pbi_start_tvsec = 100;
        status.pbi_uid = 501;
        status.pbi_ruid = 502;
        assert!(
            super::bsd_snapshot(19, status).is_none(),
            "mismatched real UID still established native authority"
        );
    }
}
