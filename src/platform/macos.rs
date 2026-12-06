// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::{
    ffi::{CStr, OsStr},
    fs::File,
    io,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    ptr,
};

mod authority;
mod config_file;
pub(crate) use config_file::{copy_config_access, create_config_temporary};
mod input;
pub(crate) use input::PtyInputGuard;
#[cfg(test)]
mod input_tests;
mod mach;
pub(crate) use authority::{
    authority_handoff_version, request_authority, run_authority_mode, validate_authority_handoff,
    AuthorityProof, AuthorityServer,
};

pub(crate) const fn native_plugin_platform() -> crate::api::schema::PluginPlatform {
    crate::api::schema::PluginPlatform::Macos
}

#[cfg(not(test))]
pub(crate) fn query_local_linux_custody(_: &Path, _: &File) -> io::Result<(String, Output)> {
    Err(io::Error::other(
        "a macOS client cannot execute a Linux binary for custody (ADR 0013)",
    ))
}

#[cfg(test)]
pub(crate) fn query_local_linux_custody(
    path: &Path,
    mut source: &File,
) -> io::Result<(String, Output)> {
    use std::os::unix::fs::PermissionsExt as _;

    // These compatibility fixtures supply native shell scripts, not Linux ELF.
    let private = tempfile::tempdir()?;
    let executable = private.path().join("held");
    let mut copy = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&executable)?;
    io::copy(&mut source, &mut copy)?;
    let mut perms = copy.metadata()?.permissions();
    perms.set_mode(0o500);
    copy.set_permissions(perms)?;
    drop(copy);
    super::unix::query_held_executable_version(path, &executable)
}

use super::unix::{
    bytes_match_image_signature, read_clipboard_image_with_command,
    read_clipboard_text_with_command_until, run_clipboard_command_until, run_notification_command,
    CLIPBOARD_TIMEOUT,
};
use super::{
    available_pane_shell_from_job, c_path, read_limited_reader, ClipboardCommand, ClipboardImage,
    ForegroundJob, ForegroundProcess, LimitedRead, ProcessInspection, ProcessPrincipal,
};

// libproc process-list selectors from <sys/proc_info.h>.
const PROC_ALL_PIDS: u32 = 1;
const PROC_PGRP_ONLY: u32 = 2;
const MAX_PROCARGS_BYTES: usize = 1024 * 1024;

pub(crate) const fn pane_authority_unavailable_reason() -> Option<&'static str> {
    Some("macOS cannot yet prove the socket caller's pane-tree identity (ADR 0014)")
}

pub(crate) fn socket_recv_timeout_rejected_after_close(error: &io::Error) -> bool {
    // XNU rejects SO_RCVTIMEO on a disconnected Unix stream, even while it
    // still has buffered bytes. The caller supplies a known-valid timeval.
    error.raw_os_error() == Some(libc::EINVAL)
}

pub(super) const BOUNDED_CLEANUP_REPORT_STAGE: bool = true;

pub(super) fn retry_bounded_cleanup_group_probe(error: &io::Error) -> bool {
    // After a successful signal and reap, XNU can return EPERM for the
    // terminating group before it becomes provably empty or zombie-only.
    error.raw_os_error() == Some(libc::EPERM)
}

pub(super) fn process_group_only_has_zombies(group: u32) -> bool {
    fn snapshot(group: u32) -> Option<Vec<u32>> {
        // A full buffer is ambiguous, and proc_listpids reports both an
        // empty list and an error as zero. Check this thread's errno.
        let mut pids = [0i32; 128];
        let size = std::mem::size_of_val(&pids) as libc::c_int;
        let errno = unsafe { libc::__error() };
        let previous = unsafe { errno.read() };
        unsafe { errno.write(0) };
        let len =
            unsafe { libc::proc_listpids(PROC_PGRP_ONLY, group, pids.as_mut_ptr().cast(), size) };
        let failed = unsafe { errno.replace(previous) } != 0;
        if failed || !(0..size).contains(&len) || len % size_of::<i32>() as i32 != 0 {
            return None;
        }
        pids[..len as usize / size_of::<i32>()]
            .iter()
            .map(|&pid| u32::try_from(pid).ok().filter(|&pid| pid > 0))
            .collect()
    }

    let Some(before) = snapshot(group) else {
        return false;
    };
    let zombies: Vec<_> = before
        .into_iter()
        .filter(|&pid| {
            process_bsdinfo_with_zombies(pid, true)
                .is_some_and(|info| info.pbi_pgid == group && info.pbi_status == libc::SZOMB)
        })
        .collect();
    // Recheck membership after the observations. A listed zombie cannot
    // fork or join another group, but init may have reaped it by now.
    snapshot(group).is_some_and(|after| after.iter().all(|pid| zombies.contains(pid)))
}

pub(crate) fn atomic_rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (c_path(from)?, c_path(to)?);
    // SAFETY: both pointers name valid NUL-terminated paths for this call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn raise_server_nofile_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // Darwin's launchd default soft limit can be too low for many panes.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0 {
        let wanted = limit.rlim_max.min(4096);
        if wanted > limit.rlim_cur {
            limit.rlim_cur = wanted;
            let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
        }
    }
}

pub(crate) fn should_draw_host_cursor_by_default() -> bool {
    false
}

pub(crate) fn should_query_host_terminal_palette() -> bool {
    true
}

pub fn current_uid() -> u32 {
    // Compare effective UID with socket credentials, as on Linux.
    unsafe { libc::geteuid() }
}

fn process_bsdinfo(pid: u32) -> Option<libc::proc_bsdinfo> {
    process_bsdinfo_with_zombies(pid, false)
}

fn process_bsdinfo_with_zombies(pid: u32, include_zombies: bool) -> Option<libc::proc_bsdinfo> {
    let raw_pid = i32::try_from(pid).ok().filter(|&pid| pid > 0)?;
    // SAFETY: the record is integer/char fields and a full record is required.
    let mut info = unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
    let len = std::mem::size_of_val(&info) as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDTBSDINFO,
            u64::from(include_zombies),
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            len,
        )
    };
    (read == len && info.pbi_pid == pid).then_some(info)
}

fn started_at(info: &libc::proc_bsdinfo) -> Option<u64> {
    if info.pbi_start_tvsec == 0 || info.pbi_start_tvusec >= 1_000_000 {
        return None;
    }
    info.pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(info.pbi_start_tvusec)
}

pub fn process_start_time(pid: u32) -> Option<u64> {
    started_at(&process_bsdinfo(pid)?)
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
}

pub(crate) fn process_evidence_time() -> Option<super::ProcessEvidenceTime> {
    // SAFETY: mach_absolute_time has no pointer arguments.
    let time = unsafe { mach_absolute_time() };
    (time > 0).then_some(super::ProcessEvidenceTime(time))
}

pub(crate) fn process_evidence_start(
    principal: super::ProcessPrincipal,
) -> Option<super::ProcessEvidenceTime> {
    if process_start_time(principal.pid)? != principal.start_time {
        return None;
    }
    let pid = i32::try_from(principal.pid).ok().filter(|pid| *pid > 0)?;
    let mut usage: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // SAFETY: RUSAGE_INFO_V2 writes exactly this structure. Its start is mach absolute time.
    if unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V2,
            (&mut usage as *mut libc::rusage_info_v2).cast(),
        )
    } != 0
    {
        return None;
    }
    (usage.ri_proc_start_abstime > 0
        && usage.ri_proc_exit_abstime == 0
        && process_start_time(principal.pid)? == principal.start_time)
        .then_some(super::ProcessEvidenceTime(usage.ri_proc_start_abstime))
}

pub fn process_parent_and_start_time(pid: u32) -> Option<(u32, u64)> {
    let info = process_bsdinfo(pid)?;
    let start = started_at(&info)?;
    (info.pbi_ppid != 0).then_some((info.pbi_ppid, start))
}

fn kern_procargs2(pid: u32) -> Option<Vec<u8>> {
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROCARGS2,
        i32::try_from(pid).ok()?,
    ];
    let mut argmax_mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let mut argmax: libc::c_int = 0;
    let mut argmax_len = size_of::<libc::c_int>();
    // SAFETY: KERN_ARGMAX writes one native int into the buffer.
    if unsafe {
        libc::sysctl(
            argmax_mib.as_mut_ptr(),
            2,
            (&mut argmax as *mut libc::c_int).cast(),
            &mut argmax_len,
            ptr::null_mut(),
            0,
        )
    } != 0
        || argmax_len != size_of::<libc::c_int>()
    {
        return None;
    }
    let argmax = usize::try_from(argmax).ok()?;
    if !(1..=MAX_PROCARGS_BYTES).contains(&argmax) {
        return None;
    }
    // XNU subtracts the argc prefix before applying ARG_MAX. A per-PID
    // length query cannot bound the data if the process execs before the read.
    let capacity = argmax + size_of::<libc::c_int>();
    let mut len = capacity;
    let mut bytes = Vec::<u8>::with_capacity(capacity);
    // SAFETY: the buffer has capacity for len bytes; its length is set only
    // after a successful bounded write by sysctl.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            bytes.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    } != 0
        || !(size_of::<libc::c_int>()..=capacity).contains(&len)
    {
        return None;
    }
    unsafe { bytes.set_len(len) };
    Some(bytes)
}

fn parse_procargs2(bytes: &[u8]) -> Option<(Vec<String>, &[u8])> {
    let count = usize::try_from(i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?)).ok()?;
    // XNU aligns the end of the terminated executable path to the target's
    // pointer size before argv. Supported Darwin processes have 64-bit argv.
    let rest = bytes.get(4..)?;
    let exec_end = rest.iter().position(|&byte| byte == 0)?;
    let argv_at = (exec_end + 1).next_multiple_of(size_of::<u64>());
    if rest.get(exec_end..argv_at)?.iter().any(|&byte| byte != 0) {
        return None;
    }
    let mut rest = rest.get(argv_at..)?;
    if count == 0 || count > rest.len() || exec_end == 0 {
        return None;
    }
    let mut argv = Vec::new();
    for _ in 0..count {
        let end = rest.iter().position(|&byte| byte == 0)?;
        argv.push(String::from_utf8(rest[..end].to_vec()).ok()?);
        rest = &rest[end + 1..];
    }
    Some((argv, rest))
}

pub(crate) fn process_inspection(pid: u32) -> Option<ProcessInspection> {
    let before = process_parent_and_start_time(pid)?;
    let bytes = kern_procargs2(pid)?;
    let (argv, _) = parse_procargs2(&bytes)?;
    (process_parent_and_start_time(pid)? == before).then_some(ProcessInspection {
        principal: ProcessPrincipal {
            pid,
            start_time: before.1,
        },
        parent_pid: before.0,
        argv,
    })
}

pub(crate) fn process_codex_session_hints(
    principal: ProcessPrincipal,
) -> Option<(Option<String>, Option<String>)> {
    let before = process_parent_and_start_time(principal.pid)?;
    if before.1 != principal.start_time {
        return None;
    }
    let bytes = kern_procargs2(principal.pid)?;
    let (_, environment) = parse_procargs2(&bytes)?;
    if process_parent_and_start_time(principal.pid)? != before {
        return None;
    }
    let mut thread_id = None;
    let mut session_id = None;
    for entry in environment.split(|&byte| byte == 0) {
        let Some(separator) = entry.iter().position(|&byte| byte == b'=') else {
            continue;
        };
        let destination = match &entry[..separator] {
            b"CODEX_THREAD_ID" => &mut thread_id,
            b"CODEX_SESSION_ID" => &mut session_id,
            _ => continue,
        };
        if let Ok(value) = std::str::from_utf8(&entry[separator + 1..]) {
            *destination = Some(value.to_owned());
        }
    }
    Some((thread_id, session_id))
}

pub fn process_agent_hint(pid: u32) -> Option<crate::detect::Agent> {
    let before = process_start_time(pid)?;
    let bytes = kern_procargs2(pid)?;
    let (_, env) = parse_procargs2(&bytes)?;
    if process_start_time(pid)? != before {
        return None;
    }
    let value = env
        .split(|&byte| byte == 0)
        .find_map(|entry| entry.strip_prefix(b"ZYNK_AGENT="))?;
    crate::detect::parse_agent_label(std::str::from_utf8(value).ok()?)
}

pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    let raw_pid = i32::try_from(pid).ok().filter(|&pid| pid > 0)?;
    let start = process_start_time(pid)?;
    let mut info = unsafe { std::mem::zeroed::<libc::proc_vnodepathinfo>() };
    let len = std::mem::size_of_val(&info) as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut info as *mut libc::proc_vnodepathinfo).cast(),
            len,
        )
    };
    if read != len || process_start_time(pid)? != start {
        return None;
    }
    // SAFETY: the array of char arrays is contiguous and the byte view cannot outlive it.
    let path = &info.pvi_cdir.vip_path;
    let bytes =
        unsafe { std::slice::from_raw_parts(path.as_ptr().cast(), std::mem::size_of_val(path)) };
    let value = CStr::from_bytes_until_nul(bytes).ok()?.to_bytes();
    (!value.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(value)))
}

fn list_pids(selector: u32, value: u32) -> Vec<u32> {
    for count in [32, 128, 512, 2_048, 8_192, 32_768, 131_072] {
        let mut pids = vec![0 as libc::pid_t; count];
        let size = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
        let len = unsafe { libc::proc_listpids(selector, value, pids.as_mut_ptr().cast(), size) };
        if len <= 0 {
            return Vec::new();
        }
        if len < size {
            pids.truncate(len as usize / std::mem::size_of::<libc::pid_t>());
            return pids
                .into_iter()
                .filter(|&pid| pid > 0)
                .map(|pid| pid as u32)
                .collect();
        }
    }
    Vec::new()
}

fn process_in_job(pid: u32, group: u32) -> Option<ForegroundProcess> {
    let info = process_bsdinfo(pid)?;
    if info.pbi_pgid != group || info.pbi_status == libc::SZOMB {
        return None;
    }
    let start = started_at(&info)?;
    let argv = kern_procargs2(pid).and_then(|bytes| parse_procargs2(&bytes).map(|parsed| parsed.0));
    let after = process_bsdinfo(pid)?;
    if started_at(&after)? != start || after.pbi_pgid != group || after.pbi_comm != info.pbi_comm {
        return None;
    }
    let name = CStr::from_bytes_until_nul(&info.pbi_comm.map(|byte| byte as u8))
        .ok()?
        .to_str()
        .ok()?
        .to_owned();
    let argv0 = argv
        .as_ref()
        .and_then(|v| v.first())
        .and_then(|v| Path::new(v).file_name())
        .and_then(OsStr::to_str)
        .map(str::to_owned);
    Some(ForegroundProcess {
        pid,
        name,
        argv0,
        cmdline: argv.as_ref().map(|parts| parts.join(" ")),
        argv,
    })
}

pub fn foreground_process_group_id(pid: u32) -> Option<u32> {
    let pgid = process_bsdinfo(pid)?.e_tpgid;
    i32::try_from(pgid).ok().filter(|&pgid| pgid > 0)?;
    Some(pgid)
}

pub fn foreground_job(child_pid: u32) -> Option<ForegroundJob> {
    let before = process_start_time(child_pid)?;
    let group = foreground_process_group_id(child_pid)?;
    let processes: Vec<_> = list_pids(PROC_PGRP_ONLY, group)
        .into_iter()
        .filter_map(|pid| process_in_job(pid, group))
        .collect();
    (!processes.is_empty()
        && process_start_time(child_pid)? == before
        && foreground_process_group_id(child_pid)? == group)
        .then_some(ForegroundJob {
            process_group_id: group,
            processes,
        })
}

pub fn foreground_group_leader_job(process_group_id: u32) -> Option<ForegroundJob> {
    Some(ForegroundJob {
        process_group_id,
        processes: vec![process_in_job(process_group_id, process_group_id)?],
    })
}

pub(crate) fn available_pane_shell(child_pid: u32) -> Result<String, String> {
    let job = foreground_job(child_pid)
        .ok_or_else(|| format!("foreground job unavailable for child pid {child_pid}"))?;
    available_pane_shell_from_job(child_pid, job)
}

pub fn session_processes(child_pid: u32) -> Vec<u32> {
    let Ok(child_pid) = i32::try_from(child_pid) else {
        return Vec::new();
    };
    if child_pid <= 0 {
        return Vec::new();
    }
    let sid = match unsafe { libc::getsid(child_pid) } {
        sid if sid > 0 => sid,
        _ if process_bsdinfo_with_zombies(child_pid as u32, true).is_some_and(|info| {
            info.pbi_status == libc::SZOMB && info.pbi_pgid == child_pid as u32
        }) =>
        {
            // The PTY child creates its own session and group. Unlike Linux,
            // Darwin's getsid stops finding the leader while it is a zombie.
            child_pid
        }
        _ => return Vec::new(),
    };
    list_pids(PROC_ALL_PIDS, 0)
        .into_iter()
        .filter(|&pid| unsafe { libc::getsid(pid as i32) } == sid)
        .collect()
}

pub fn write_clipboard(bytes: &[u8]) -> bool {
    run_clipboard_command_until(
        &ClipboardCommand {
            program: "/usr/bin/pbcopy",
            args: &[],
        },
        bytes,
        std::time::Instant::now() + CLIPBOARD_TIMEOUT,
    )
}

pub fn read_clipboard_text() -> Option<String> {
    read_clipboard_text_with_command_until(
        &ClipboardCommand {
            program: "/usr/bin/pbpaste",
            args: &[],
        },
        std::time::Instant::now() + CLIPBOARD_TIMEOUT,
    )
}

pub fn open_url(url: &str) -> io::Result<Option<Child>> {
    Command::new("/usr/bin/open")
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(Some)
}

pub fn read_clipboard_image() -> Option<ClipboardImage> {
    const SCRIPT: &str = r#"
        ObjC.import('AppKit');
        var image = $.NSPasteboard.generalPasteboard.dataForType($.NSPasteboardTypePNG);
        if (!image.isNil()) $.NSFileHandle.fileHandleWithStandardOutput.writeData(image);
    "#;
    let bytes = read_clipboard_image_with_command(
        "/usr/bin/osascript",
        &["-l", "JavaScript", "-e", SCRIPT],
        std::time::Instant::now() + CLIPBOARD_TIMEOUT,
    )?;
    bytes_match_image_signature("png", &bytes).then_some(ClipboardImage {
        bytes,
        extension: "png",
    })
}

pub(crate) fn read_image_file(path: &Path, extension: &'static str) -> Option<ClipboardImage> {
    use std::os::unix::fs::MetadataExt;

    let before = std::fs::symlink_metadata(path).ok()?;
    if !before.is_file() {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let actual = file.metadata().ok()?;
    if !actual.is_file() || (before.dev(), before.ino()) != (actual.dev(), actual.ino()) {
        return None;
    }
    let LimitedRead::Complete(bytes) =
        read_limited_reader(file, crate::protocol::MAX_CLIPBOARD_IMAGE_PAYLOAD).ok()?
    else {
        return None;
    };
    bytes_match_image_signature(extension, &bytes).then_some(ClipboardImage { bytes, extension })
}

pub fn show_desktop_notification(title: &str, body: Option<&str>) -> io::Result<bool> {
    let mut command = Command::new("/usr/bin/osascript");
    command.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        "--",
        title,
        body.unwrap_or_default(),
    ]);
    run_notification_command(command)
}

#[cfg(test)]
pub(crate) fn test_process_state(pid: u32) -> Option<char> {
    let info = process_bsdinfo_with_zombies(pid, true)?;
    Some(if info.pbi_status == libc::SZOMB {
        'Z'
    } else {
        'R'
    })
}

#[cfg(test)]
pub(crate) const TEST_SESSION_LAUNCHER: &str =
    "/usr/bin/perl -MPOSIX -e 'POSIX::setsid() != -1 or die \"setsid: $!\"; exec @ARGV;'";

#[cfg(test)]
pub(crate) fn parent_pty_fd_targets() -> Vec<String> {
    // TIOCPTYGNAME is _IOC(IOC_OUT, 't', 83, 128) in Darwin's <sys/ttycom.h>.
    const TIOCPTYGNAME: libc::c_ulong = 0x4080_7453;
    for count in [32, 128, 512, 2048, 8192, 32768] {
        let mut fds: Vec<libc::proc_fdinfo> = (0..count)
            .map(|_| libc::proc_fdinfo {
                proc_fd: -1,
                proc_fdtype: 0,
            })
            .collect();
        let size = std::mem::size_of_val(fds.as_slice()) as libc::c_int;
        let len = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                size,
            )
        };
        assert!(len > 0, "proc_pidinfo(PROC_PIDLISTFDS) failed");
        if len >= size {
            continue;
        }
        fds.truncate(len as usize / std::mem::size_of::<libc::proc_fdinfo>());
        let mut names = Vec::new();
        for fd in fds {
            let mut name = [0_u8; 128];
            // The ioctl returns a slave path only for a PTY master.
            if unsafe { libc::ioctl(fd.proc_fd, TIOCPTYGNAME, name.as_mut_ptr()) } == 0 {
                if let Ok(path) = CStr::from_bytes_until_nul(&name) {
                    names.push(path.to_string_lossy().into_owned());
                }
            }
        }
        names.sort();
        return names;
    }
    panic!("could not enumerate test process descriptors within the buffer limit");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn darwin_bounded_cleanup_only_retries_inconclusive_group_probe_within_grace() {
        use super::super::unix::{bounded_cleanup_output_error, group_cleanup_outcome};
        use super::super::{BoundedChildOutputError as OutputError, ChildCleanupFailure};

        let permission = || Err(io::Error::from_raw_os_error(libc::EPERM));
        let original = OutputError::Validation;
        assert_eq!(group_cleanup_outcome(permission(), true, original), None);
        assert_eq!(
            group_cleanup_outcome(Ok(false), true, original),
            Some(original)
        );
        let failed_probe = Some(OutputError::Cleanup(ChildCleanupFailure::GroupProbe));
        assert_eq!(
            group_cleanup_outcome(permission(), false, original),
            failed_probe,
        );
        assert_eq!(
            group_cleanup_outcome(
                Err(io::Error::from_raw_os_error(libc::EINVAL)),
                true,
                original
            ),
            failed_probe,
        );
        for stage in [ChildCleanupFailure::Signal, ChildCleanupFailure::Reap] {
            assert_eq!(
                bounded_cleanup_output_error(stage),
                OutputError::Cleanup(stage)
            );
        }
    }

    #[tokio::test]
    async fn darwin_socket_refuses_adr_0014_authority_even_with_a_claimed_principal() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = crate::app::App::new(
            &crate::config::Config::default(),
            true,
            None,
            rx,
            crate::api::EventHub::default(),
        );
        let methods = [
            (
                "pane.report_agent",
                serde_json::json!({
                    "pane_id": "w1:p1", "source": "zynk:pi", "agent": "pi", "state": "idle",
                }),
            ),
            (
                "pane.report_agent_session",
                serde_json::json!({
                    "pane_id": "w1:p1", "source": "zynk:pi", "agent": "pi", "agent_session_id": "local",
                }),
            ),
            (
                "zynk.message_received",
                serde_json::json!({
                    "pane_id": "w1:p1", "message_id": "m", "conversation_id": "c",
                    "conversation_seq": 1, "runtime_session_id": "rt", "socket_namespace": "sock",
                }),
            ),
            (
                "pane.current",
                serde_json::json!({"caller_pane_id": "w1:p1"}),
            ),
            (
                "pane.input.set",
                serde_json::json!({"pane_id": "w1:p1", "right_click": "pane"}),
            ),
        ];
        let pid = std::process::id();
        let caller = crate::api::ApiCaller::from_socket(Some(super::super::PeerCredentials {
            pid,
            uid: current_uid(),
            start_time: process_start_time(pid),
        }));
        for (method, params) in methods {
            let request = serde_json::from_value(serde_json::json!({
                "id": method, "method": method, "params": params,
            }))
            .unwrap();
            let encoded = app.handle_api_request_from_socket(request, caller);
            let response: serde_json::Value = serde_json::from_str(&encoded).unwrap();
            assert_eq!(response["id"], method);
            assert_eq!(response["error"]["code"], "caller_outside_pane");
            assert!(response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("macOS"));
        }
    }

    #[test]
    fn procargs_preserves_argument_boundaries_without_reading_environment_as_argv() {
        let mut bytes = 3_i32.to_ne_bytes().to_vec();
        bytes.extend(b"/bin/codex\0");
        bytes.resize(4 + 16, 0);
        bytes.extend(b"codex\0\0two words\0ZYNK_AGENT=codex\0");
        let (args, env) = parse_procargs2(&bytes).unwrap();
        assert_eq!(args, ["codex", "", "two words"]);
        assert_eq!(env, b"ZYNK_AGENT=codex\0");
        bytes.truncate(19);
        assert!(parse_procargs2(&bytes).is_none());
    }

    #[test]
    fn procargs_keeps_empty_argv0_and_rejects_nonzero_alignment_padding() {
        let mut bytes = 2_i32.to_ne_bytes().to_vec();
        bytes.extend(b"/bin/codex\0");
        bytes.resize(4 + 16, 0);
        bytes.extend(b"\0second\0ZYNK_AGENT=codex\0");
        let (args, env) = parse_procargs2(&bytes).unwrap();
        assert_eq!(args, ["", "second"]);
        assert_eq!(env, b"ZYNK_AGENT=codex\0");
        bytes[19] = b'x';
        assert!(parse_procargs2(&bytes).is_none());
    }

    #[test]
    fn darwin_plugin_cleanup_reaps_a_group_leader_that_already_exited() {
        use std::os::unix::process::CommandExt as _;
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .process_group(0)
            .spawn()
            .unwrap();
        wait_for_zombie(child.id());
        assert!(super::super::terminate_and_reap_child(&mut child, true)
            .unwrap()
            .success());
    }

    #[test]
    fn darwin_session_processes_reaches_descendants_of_zombie_leader() {
        use std::io::{BufRead as _, BufReader};
        use std::os::unix::process::CommandExt as _;

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "/bin/sleep 5 </dev/null >/dev/null 2>&1 & echo $!"])
            .stdout(Stdio::piped());
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            })
        };
        let mut child = command.spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let descendant: u32 = line.trim().parse().unwrap();
        wait_for_zombie(child.id());
        let observed = session_processes(child.id());
        assert_eq!(unsafe { libc::kill(descendant as i32, libc::SIGKILL) }, 0);
        assert!(child.wait().unwrap().success());
        assert!(
            observed.contains(&descendant),
            "{observed:?} lacks {descendant}"
        );
    }

    fn wait_for_zombie(pid: u32) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if process_bsdinfo_with_zombies(pid, true)
                .is_some_and(|info| info.pbi_status == libc::SZOMB)
            {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "pid {pid} did not exit"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn codex_hint_reader_child() {
        use std::io::Read as _;
        let Some(marker) = std::env::var_os("ZYNK_TEST_CODEX_HINT_CHILD") else {
            return;
        };
        std::fs::write(marker, b"ready").unwrap();
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).unwrap();
    }

    #[test]
    fn codex_hints_read_only_the_pinned_real_child_environment() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("ready");
        struct Owned(Child);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "platform::macos::tests::codex_hint_reader_child"])
            .env("ZYNK_TEST_CODEX_HINT_CHILD", &marker)
            .env("CODEX_THREAD_ID", "thread-session")
            .env("CODEX_SESSION_ID", "thread-session")
            .env("SHOULD_NOT_BE_RETAINED", "private-value")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut child = Owned(child);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !marker.exists() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "child exited before ready"
            );
            assert!(std::time::Instant::now() < deadline, "child not ready");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let pid = child.0.id();
        let principal = ProcessPrincipal {
            pid,
            start_time: process_start_time(pid).unwrap(),
        };
        assert_eq!(
            process_codex_session_hints(principal),
            Some((Some("thread-session".into()), Some("thread-session".into())))
        );
        assert_eq!(
            process_codex_session_hints(ProcessPrincipal {
                start_time: principal.start_time.wrapping_add(1),
                ..principal
            }),
            None,
            "a stale principal must not inherit environment hints"
        );
        drop(child.0.stdin.take());
        assert!(child.0.wait().unwrap().success());
        assert_eq!(process_codex_session_hints(principal), None);
    }

    #[test]
    fn darwin_platform_binary_uses_only_visible_agent_hint() {
        use std::os::unix::process::CommandExt as _;

        let mut child = Command::new("/bin/cat")
            .env_clear()
            .env("ZYNK_AGENT", "codex")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("launch system cat");
        let pid = child.id();
        let observed = Command::new("/bin/ps")
            .args(["eww", "-p", &pid.to_string()])
            .output();
        let hint = process_agent_hint(pid);
        let known_name = foreground_group_leader_job(pid)
            .as_ref()
            .and_then(crate::detect::identify_agent_in_job);
        drop(child.stdin.take());
        let status = child.wait().expect("reap system cat after stdin closes");

        assert!(status.success());
        let observed = observed.expect("inspect the system process with ps");
        assert!(observed.status.success());
        let marker_visible = String::from_utf8_lossy(&observed.stdout)
            .split_ascii_whitespace()
            .any(|field| field == "ZYNK_AGENT=codex");
        assert_eq!(hint, marker_visible.then_some(crate::detect::Agent::Codex));
        assert_eq!(known_name, None, "cat must not be identified by its argv");
    }
}
