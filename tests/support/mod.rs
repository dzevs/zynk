// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
#![allow(dead_code)]

pub mod pane_authority;

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, Once, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

static PID_REGISTRY: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
static RUNTIME_DIR_REGISTRY: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
static INIT: Once = Once::new();
static CLEANUP_GUARD: OnceLock<CleanupGuard> = OnceLock::new();
const WATCHDOG_SCAN_INTERVAL: Duration = Duration::from_secs(1);
const RUNTIME_OWNER_MARKER: &str = ".zynk-test-owner-pid";
pub const CURRENT_PROTOCOL: u32 = 20;

const PANE_INJECTED_ENV_VARS: [&str; 7] = [
    "ZYNK_WORKSPACE_ID",
    "ZYNK_TAB_ID",
    "ZYNK_PANE_ID",
    "ZYNK_ENV",
    "ZYNK_BIN_PATH",
    "CODEX_THREAD_ID",
    "CODEX_SESSION_ID",
];

/// Remove the environment injected when an integration test itself runs inside zynk.
/// Tests that exercise pane context must set the intended values after this scrub.
pub fn scrub_pane_injected_env(command: &mut Command) -> &mut Command {
    for name in PANE_INJECTED_ENV_VARS {
        command.env_remove(name);
    }
    command
}

/// Clear ambient pane launch context before applying a fixture's explicit session.
pub fn isolate_zynk_test_process(command: &mut portable_pty::CommandBuilder) {
    command.env_remove("ZYNK_STARTUP_CWD");
    command.env_remove("ZYNK_SESSION");
}

pub fn register_spawned_zynk_pid(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };

    ensure_cleanup_hooks();
    let mut registry = pid_registry_lock();
    registry.insert(pid);
}

pub fn unregister_spawned_zynk_pid(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };

    if let Some(registry) = PID_REGISTRY.get() {
        let mut guard = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&pid);
    }
}

pub fn register_runtime_dir(path: &Path) {
    ensure_cleanup_hooks();

    let _ = fs::create_dir_all(path);
    let _ = fs::write(
        path.join(RUNTIME_OWNER_MARKER),
        std::process::id().to_string(),
    );

    let mut runtime_dirs = runtime_dir_registry_lock();
    runtime_dirs.insert(path.to_path_buf());
}

pub fn unregister_runtime_dir(path: &Path) {
    if let Some(registry) = RUNTIME_DIR_REGISTRY.get() {
        let mut guard = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(path);
    }
}

pub fn zynk_server_pids_for_runtime_dir(runtime_dir: &Path) -> std::io::Result<Vec<u32>> {
    let mut pids = Vec::new();
    for pid in iter_worktree_server_pids()? {
        let Some(process_runtime_dir) = process_runtime_dir(pid)? else {
            continue;
        };
        if process_runtime_dir == runtime_dir {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    Ok(pids)
}

/// The directory every integration harness builds its sandbox under.
///
/// Returns `$ZYNK_TEST_ROOT` when that variable is set and non-blank, otherwise `/tmp`
/// (the historical default). The directory is created if it does not exist.
///
/// Keep any override SHORT. Each sandbox holds Unix sockets
/// (`<root>/<harness>-<pid>-<nanos>/runtime/zynk-client.sock`). `sun_path` holds 104 bytes
/// on Darwin and 108 on Linux, including the trailing NUL. A long root makes servers
/// fail to bind instead of failing an assertion. `/tmp` was chosen for that budget.
///
/// The override exists so a machine whose `/tmp` is a quota-limited tmpfs can point the
/// whole suite at disk, e.g. `ZYNK_TEST_ROOT=/home/user/.zt`. It must name a REAL
/// directory, never a symlink: several tests compare a pane's reported cwd — which the
/// kernel reports resolved — against the sandbox path built from this root, and a
/// symlink makes those two spellings differ.
pub fn test_root() -> PathBuf {
    let root = test_root_from(std::env::var("ZYNK_TEST_ROOT").ok().as_deref());
    let _ = fs::create_dir_all(&root);
    root
}

/// Pure core of [`test_root`], split out so the guard test can exercise both branches
/// without mutating the process environment (under `cargo test` the harnesses run their
/// tests as threads in one process, where an env write would race live sandbox setup).
fn test_root_from(override_value: Option<&str>) -> PathBuf {
    match override_value.map(str::trim) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from("/tmp"),
    }
}

pub fn cleanup_test_base(base: &Path) {
    let runtime_dir = base.join("runtime");
    let runtime_dirs = HashSet::from([runtime_dir.clone()]);

    terminate_servers_for_runtime_dirs(&runtime_dirs);
    unregister_runtime_dir(&runtime_dir);
    let _ = fs::remove_dir_all(base);
}

pub fn wait_for_socket(path: &Path, timeout: Duration) {
    // M6 flake-hardening: under the full-parallel `just check` run (~32-wide nextest) a freshly
    // spawned server can take longer than a few seconds to bind its socket on a saturated host.
    // Floor the wait generously so default `just check` is deterministic — the happy path still
    // returns in <1s when the socket appears; the larger ceiling only delays a genuine failure.
    let timeout = timeout.max(Duration::from_secs(30));
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() && UnixStream::connect(path).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("socket did not appear at {}", path.display());
}

pub fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("file did not appear at {}", path.display());
}

pub fn encode_varint_u32(v: u32) -> Vec<u8> {
    if v < 251 {
        vec![v as u8]
    } else if v < 65536 {
        let mut buf = vec![251u8];
        buf.extend_from_slice(&(v as u16).to_le_bytes());
        buf
    } else {
        let mut buf = vec![252u8];
        buf.extend_from_slice(&v.to_le_bytes());
        buf
    }
}

pub fn encode_varint_u16(v: u16) -> Vec<u8> {
    if v < 251 {
        vec![v as u8]
    } else {
        let mut buf = vec![251u8];
        buf.extend_from_slice(&v.to_le_bytes());
        buf
    }
}

pub fn frame_message(payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u32;
    let mut framed = len.to_le_bytes().to_vec();
    framed.extend_from_slice(payload);
    framed
}

pub fn decode_varint_u32(payload: &[u8], offset: usize) -> Result<(u32, usize), String> {
    if offset >= payload.len() {
        return Err("payload too short for varint".into());
    }
    let first_byte = payload[offset];
    match first_byte {
        0..=250 => Ok((first_byte as u32, 1)),
        251 => {
            if offset + 3 > payload.len() {
                return Err("payload too short for u16 varint".into());
            }
            let v = u16::from_le_bytes(
                payload[offset + 1..offset + 3]
                    .try_into()
                    .map_err(|e: std::array::TryFromSliceError| e.to_string())?,
            );
            Ok((v as u32, 3))
        }
        252 => {
            if offset + 5 > payload.len() {
                return Err("payload too short for u32 varint".into());
            }
            let v = u32::from_le_bytes(
                payload[offset + 1..offset + 5]
                    .try_into()
                    .map_err(|e: std::array::TryFromSliceError| e.to_string())?,
            );
            Ok((v, 5))
        }
        _ => Err(format!("unsupported varint tag: {first_byte}")),
    }
}

fn encode_varint_enum(variant_idx: u32, fields: &[&[u8]]) -> Vec<u8> {
    let mut buf = encode_varint_u32(variant_idx);
    for field in fields {
        buf.extend_from_slice(field);
    }
    buf
}

fn decode_welcome(payload: &[u8]) -> Result<(u32, Option<String>), String> {
    let mut offset = 0;
    let (variant, consumed) = decode_varint_u32(payload, offset)?;
    offset += consumed;
    if variant != 0 {
        return Err(format!(
            "expected Welcome (variant 0), got variant {variant}"
        ));
    }

    let (version, consumed) = decode_varint_u32(payload, offset)?;
    offset += consumed;

    let (_encoding, consumed) = decode_varint_u32(payload, offset)?;
    offset += consumed;

    if offset >= payload.len() {
        return Err("payload too short for Option tag".into());
    }
    let option_tag = payload[offset];
    offset += 1;

    let error = if option_tag == 1 {
        let (str_len, consumed) = decode_varint_u32(payload, offset)?;
        offset += consumed;
        let str_len = str_len as usize;
        if offset + str_len > payload.len() {
            return Err("payload too short for string content".into());
        }
        Some(
            String::from_utf8(payload[offset..offset + str_len].to_vec())
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };

    Ok((version, error))
}

pub fn client_handshake(
    stream: &mut UnixStream,
    version: u32,
    cols: u16,
    rows: u16,
) -> Result<(u32, Option<String>), String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;

    let hello_payload = encode_varint_enum(
        0,
        &[
            &encode_varint_u32(version),
            &encode_varint_u16(cols),
            &encode_varint_u16(rows),
            &encode_varint_u32(8),  // cell_width_px
            &encode_varint_u32(16), // cell_height_px
            &encode_varint_u32(0),  // RenderEncoding::SemanticFrame
            &encode_varint_u32(0),  // ClientKeybindings::Server
            &encode_varint_u32(0),  // ClientLaunchMode::App
        ],
    );
    let framed = frame_message(&hello_payload);
    stream.write_all(&framed).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).map_err(|e| e.to_string())?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 2 * 1024 * 1024 {
        return Err(format!("oversized response: {len}"));
    }

    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).map_err(|e| e.to_string())?;
    decode_welcome(&payload)
}

pub fn read_server_message(stream: &mut UnixStream) -> Result<(u32, Vec<u8>), String> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .map_err(|e| format!("read length prefix: {e}"))?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 2 * 1024 * 1024 {
        return Err(format!("oversized frame: {len} bytes"));
    }
    if len == 0 {
        return Err("zero-length frame".into());
    }

    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .map_err(|e| format!("read payload: {e}"))?;

    let (variant, consumed) = decode_varint_u32(&payload, 0)?;
    Ok((variant, payload[consumed..].to_vec()))
}

pub fn send_input(stream: &mut UnixStream, data: &[u8]) -> Result<(), String> {
    let mut buf = encode_varint_u32(1);
    buf.extend_from_slice(&encode_varint_u32(data.len() as u32));
    buf.extend_from_slice(data);
    let framed = frame_message(&buf);
    stream
        .write_all(&framed)
        .map_err(|e| format!("write input: {e}"))?;
    stream.flush().map_err(|e| format!("flush input: {e}"))?;
    Ok(())
}

pub fn send_detach(stream: &mut UnixStream) -> Result<(), String> {
    let detach_payload = encode_varint_u32(4);
    let framed = frame_message(&detach_payload);
    stream
        .write_all(&framed)
        .map_err(|e| format!("write detach: {e}"))?;
    stream.flush().map_err(|e| format!("flush detach: {e}"))?;
    Ok(())
}

pub fn drain_messages(stream: &mut UnixStream) {
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    while read_server_message(stream).is_ok() {}
    stream.set_read_timeout(None).unwrap();
}

pub fn wait_until<F>(timeout: Duration, interval: Duration, mut predicate: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(interval);
    }
    predicate()
}

pub fn wait_for_message_variant(
    stream: &mut UnixStream,
    timeout: Duration,
    variant: u32,
) -> Result<bool, String> {
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match read_server_message(stream) {
            Ok((got, _)) if got == variant => return Ok(true),
            Ok(_) => continue,
            Err(_) => continue,
        }
    }
    Ok(false)
}

pub fn wait_for_disconnect(stream: &mut UnixStream, timeout: Duration) -> Result<bool, String> {
    stream.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    let mut idle_since = None;
    let result = loop {
        match read_server_message(stream) {
            Ok(_) => idle_since = None,
            Err(err)
                if err.to_ascii_lowercase().contains("would block")
                    || err.contains("Resource temporarily unavailable") =>
            {
                let idle_started = *idle_since.get_or_insert_with(Instant::now);
                if idle_started.elapsed() >= Duration::from_millis(200) {
                    break Ok(true);
                }
            }
            Err(_) => break Ok(true),
        }
        if Instant::now() >= deadline {
            break Ok(false);
        }
        thread::sleep(Duration::from_millis(25));
    };
    let _ = stream.set_nonblocking(false);
    result
}

pub fn cleanup_registered_zynk_pids() {
    let pids: Vec<u32> = {
        let mut registry = pid_registry_lock();
        registry.drain().collect()
    };

    for pid in pids {
        terminate_pid(pid);
    }

    let runtime_dirs: HashSet<PathBuf> = {
        let mut runtime_dirs = runtime_dir_registry_lock();
        runtime_dirs.drain().collect()
    };

    terminate_servers_for_runtime_dirs(&runtime_dirs);
    let _ = cleanup_servers_with_missing_runtime_dir();
}

fn ensure_cleanup_hooks() {
    INIT.call_once(|| {
        let _ = cleanup_servers_with_missing_runtime_dir();
        start_global_watchdog();

        let _ = CLEANUP_GUARD.set(CleanupGuard);

        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            cleanup_registered_zynk_pids();
            previous_hook(panic_info);
        }));

        let _ = ctrlc::set_handler(|| {
            cleanup_registered_zynk_pids();
            std::process::exit(130);
        });

        unsafe {
            libc::atexit(run_atexit_cleanup);
        }
    });
}

fn pid_registry_lock() -> std::sync::MutexGuard<'static, HashSet<u32>> {
    PID_REGISTRY
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn runtime_dir_registry_lock() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    RUNTIME_DIR_REGISTRY
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn registered_runtime_dirs_snapshot() -> HashSet<PathBuf> {
    if let Some(runtime_dirs) = RUNTIME_DIR_REGISTRY.get() {
        runtime_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    } else {
        HashSet::new()
    }
}

fn should_terminate_runtime_dir(
    runtime_dir: &Path,
    registered_runtime_dirs: &HashSet<PathBuf>,
) -> bool {
    if !registered_runtime_dirs.contains(runtime_dir) {
        return false;
    }

    if !runtime_dir.exists() {
        return true;
    }

    !runtime_dir_owner_alive(runtime_dir)
}

fn start_global_watchdog() {
    thread::spawn(|| loop {
        thread::sleep(WATCHDOG_SCAN_INTERVAL);

        if let Err(err) = cleanup_servers_with_missing_runtime_dir() {
            eprintln!("zynk test cleanup watchdog error: {err}");
        }
    });
}

fn cleanup_servers_with_missing_runtime_dir() -> std::io::Result<()> {
    let registered_runtime_dirs = registered_runtime_dirs_snapshot();
    if registered_runtime_dirs.is_empty() {
        return Ok(());
    }

    for pid in iter_worktree_server_pids()? {
        let Some(runtime_dir) = process_runtime_dir(pid)? else {
            continue;
        };

        if should_terminate_runtime_dir(&runtime_dir, &registered_runtime_dirs) {
            terminate_pid(pid);
        }
    }

    Ok(())
}

fn terminate_servers_for_runtime_dirs(runtime_dirs: &HashSet<PathBuf>) {
    if runtime_dirs.is_empty() {
        return;
    }

    let Ok(pids) = iter_worktree_server_pids() else {
        return;
    };

    for pid in pids {
        let Ok(runtime_dir) = process_runtime_dir(pid) else {
            continue;
        };

        let Some(runtime_dir) = runtime_dir else {
            continue;
        };

        if runtime_dirs.contains(&runtime_dir) {
            terminate_pid(pid);
        }
    }
}

#[cfg(target_os = "linux")]
fn iter_worktree_server_pids() -> std::io::Result<Vec<u32>> {
    let own_pid = std::process::id();
    let mut pids = Vec::new();

    let proc_entries = match fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    for entry in proc_entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(pid) = file_name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };

        if pid == own_pid {
            continue;
        }

        if is_test_zynk_server_process(pid) {
            pids.push(pid);
        }
    }

    Ok(pids)
}

#[cfg(target_os = "macos")]
fn iter_worktree_server_pids() -> std::io::Result<Vec<u32>> {
    Ok(darwin_process::list_pids()?
        .into_iter()
        .filter(|&pid| pid != std::process::id() && is_test_zynk_server_process(pid))
        .collect())
}

fn is_test_zynk_server_process(pid: u32) -> bool {
    let Some(exe_path) = proc_link_target(pid, "exe") else {
        return false;
    };

    if !is_test_zynk_binary(&exe_path) {
        return false;
    }

    let Ok(cmdline) = read_cmdline(pid) else {
        return false;
    };

    cmdline.iter().any(|arg| arg == "server")
}

#[cfg(target_os = "linux")]
fn proc_link_target(pid: u32, link: &str) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/{link}")).ok()
}

#[cfg(target_os = "macos")]
fn proc_link_target(pid: u32, link: &str) -> Option<PathBuf> {
    (link == "exe")
        .then(|| darwin_process::exe_path(pid))
        .flatten()
}

#[cfg(target_os = "linux")]
fn read_cmdline(pid: u32) -> std::io::Result<Vec<String>> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline"))?;
    Ok(cmdline
        .split(|byte| *byte == 0)
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| String::from_utf8_lossy(chunk).to_string())
        .collect())
}

#[cfg(target_os = "macos")]
fn read_cmdline(pid: u32) -> std::io::Result<Vec<String>> {
    let bytes = darwin_process::args_and_environment(pid)?;
    let (args, _) = darwin_process::split_args_environment(&bytes)?;
    Ok(args)
}

#[cfg(target_os = "linux")]
fn read_process_environment(pid: u32) -> std::io::Result<Vec<u8>> {
    fs::read(format!("/proc/{pid}/environ"))
}

#[cfg(target_os = "macos")]
fn read_process_environment(pid: u32) -> std::io::Result<Vec<u8>> {
    let bytes = darwin_process::args_and_environment(pid)?;
    let (_, env) = darwin_process::split_args_environment(&bytes)?;
    Ok(env.to_vec())
}

fn process_runtime_dir(pid: u32) -> std::io::Result<Option<PathBuf>> {
    let environ = read_process_environment(pid)?;

    let mut socket_path: Option<PathBuf> = None;

    for entry in environ.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }

        let kv = String::from_utf8_lossy(entry);
        if let Some(value) = kv.strip_prefix("XDG_RUNTIME_DIR=") {
            return Ok(Some(PathBuf::from(value)));
        }

        if let Some(value) = kv.strip_prefix("ZYNK_SOCKET_PATH=") {
            socket_path = Some(PathBuf::from(value));
        }
    }

    Ok(socket_path.and_then(|path| path.parent().map(Path::to_path_buf)))
}

#[cfg(target_os = "macos")]
pub(crate) mod darwin_process {
    use std::{
        ffi::{CStr, OsStr},
        io,
        os::unix::ffi::OsStrExt,
        path::PathBuf,
        ptr,
    };

    pub(crate) fn list_pids() -> io::Result<Vec<u32>> {
        const PROC_ALL_PIDS: u32 = 1;
        for count in [128, 512, 2048, 8192, 32768] {
            let mut pids = vec![0 as libc::pid_t; count];
            let capacity = std::mem::size_of_val(pids.as_slice()) as i32;
            let bytes = unsafe {
                libc::proc_listpids(PROC_ALL_PIDS, 0, pids.as_mut_ptr().cast(), capacity)
            };
            if bytes <= 0 {
                return Err(io::Error::last_os_error());
            }
            if bytes < capacity {
                pids.truncate(bytes as usize / std::mem::size_of::<libc::pid_t>());
                return Ok(pids
                    .into_iter()
                    .filter(|&pid| pid > 0)
                    .map(|pid| pid as u32)
                    .collect());
            }
        }
        Err(io::Error::other("test process list exceeded its limit"))
    }

    pub(crate) fn list_fds(pid: u32) -> io::Result<Vec<libc::proc_fdinfo>> {
        for count in [32, 128, 512, 2048, 8192, 32768] {
            let mut fds = Vec::with_capacity(count);
            fds.resize_with(count, || libc::proc_fdinfo {
                proc_fd: -1,
                proc_fdtype: 0,
            });
            let capacity = std::mem::size_of_val(fds.as_slice()) as i32;
            let bytes = unsafe {
                libc::proc_pidinfo(
                    pid as i32,
                    libc::PROC_PIDLISTFDS,
                    0,
                    fds.as_mut_ptr().cast(),
                    capacity,
                )
            };
            if bytes <= 0 {
                return Err(io::Error::last_os_error());
            }
            if bytes < capacity {
                fds.truncate(bytes as usize / std::mem::size_of::<libc::proc_fdinfo>());
                return Ok(fds);
            }
        }
        Err(io::Error::other("test descriptor list exceeded its limit"))
    }

    pub(crate) fn exe_path(pid: u32) -> Option<PathBuf> {
        let mut path = [0u8; 4096];
        let bytes =
            unsafe { libc::proc_pidpath(pid as i32, path.as_mut_ptr().cast(), path.len() as u32) };
        if bytes <= 0 {
            return None;
        }
        let path = CStr::from_bytes_until_nul(&path).ok()?;
        Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
    }

    pub(crate) fn args_and_environment(pid: u32) -> io::Result<Vec<u8>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as i32];
        let mut size = 0;
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                ptr::null_mut(),
                &mut size,
                ptr::null_mut(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if !(1..=1024 * 1024).contains(&size) {
            return Err(io::Error::other("invalid test process argv size"));
        }
        let mut bytes = vec![0u8; size];
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                bytes.as_mut_ptr().cast(),
                &mut size,
                ptr::null_mut(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        bytes.truncate(size);
        Ok(bytes)
    }

    pub(crate) fn split_args_environment(bytes: &[u8]) -> io::Result<(Vec<String>, &[u8])> {
        fn parse(bytes: &[u8]) -> Option<(Vec<String>, &[u8])> {
            let argc =
                usize::try_from(i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?)).ok()?;
            let bytes = bytes.get(4..)?;
            let exec_end = bytes.iter().position(|&byte| byte == 0)?;
            let mut rest = &bytes[exec_end..];
            rest = &rest[rest.iter().position(|&byte| byte != 0)?..];
            let mut args = Vec::new();
            for _ in 0..argc {
                let end = rest.iter().position(|&byte| byte == 0)?;
                args.push(String::from_utf8_lossy(&rest[..end]).into_owned());
                rest = &rest[end + 1..];
            }
            Some((args, rest))
        }
        parse(bytes).ok_or_else(|| io::Error::other("invalid test process argv"))
    }
}

fn runtime_dir_owner_alive(runtime_dir: &Path) -> bool {
    let marker = runtime_dir.join(RUNTIME_OWNER_MARKER);
    let Ok(contents) = fs::read_to_string(marker) else {
        return false;
    };

    let Ok(owner_pid) = contents.trim().parse::<libc::pid_t>() else {
        return false;
    };

    process_exists(owner_pid)
}

fn current_checkout_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn is_test_zynk_binary(path: &Path) -> bool {
    // The replacement server runs the binary this integration test was built against
    // (CARGO_BIN_EXE_zynk), which lives under the active CARGO_TARGET_DIR. An isolated
    // dev/CI target sits OUTSIDE the checkout root (e.g. /tmp/.../debug/zynk), so the
    // checkout-root check alone wrongly rejects it and replacement-server discovery fails.
    let test_bin = Path::new(env!("CARGO_BIN_EXE_zynk"));
    if path == test_bin
        || matches!(
            (path.canonicalize(), test_bin.canonicalize()),
            (Ok(a), Ok(b)) if a == b
        )
    {
        return true;
    }
    path.ends_with("target/debug/zynk") && path.starts_with(current_checkout_root())
}

extern "C" fn run_atexit_cleanup() {
    cleanup_registered_zynk_pids();
}

struct CleanupGuard;

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        cleanup_registered_zynk_pids();
    }
}

fn terminate_pid(pid: u32) {
    let pid_t = pid as libc::pid_t;

    if process_exists(pid_t) {
        unsafe {
            libc::kill(pid_t, libc::SIGTERM);
        }
    }

    if wait_for_pid_exit(pid_t, Duration::from_millis(400)) {
        return;
    }

    if process_exists(pid_t) {
        unsafe {
            libc::kill(pid_t, libc::SIGKILL);
        }
    }

    let _ = wait_for_pid_exit(pid_t, Duration::from_secs(2));
}

fn wait_for_pid_exit(pid: libc::pid_t, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if !process_exists(pid) {
            return true;
        }

        let mut status = 0;
        let result = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if result == pid {
            return true;
        }

        if result == -1 {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ECHILD) => {
                    // Not our child (or already reaped elsewhere). Poll /proc existence
                    // until the process is truly gone.
                    if !process_exists(pid) {
                        return true;
                    }
                }
                Some(libc::ESRCH) => return true,
                _ => {
                    if !process_exists(pid) {
                        return true;
                    }
                }
            }
        }

        thread::sleep(Duration::from_millis(20));
    }

    !process_exists(pid)
}

fn process_exists(pid: libc::pid_t) -> bool {
    let result = unsafe { libc::kill(pid, 0) };
    if result == 0 {
        true
    } else {
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_env_scrub_removes_every_injected_value_from_the_child() {
        let mut command = Command::new("/usr/bin/env");
        for name in PANE_INJECTED_ENV_VARS {
            command.env(name, "ambient");
        }

        scrub_pane_injected_env(&mut command);

        let output = command.output().unwrap();
        assert!(output.status.success());
        let child_env = String::from_utf8(output.stdout).unwrap();
        for name in PANE_INJECTED_ENV_VARS {
            assert!(
                !child_env
                    .lines()
                    .any(|line| line.starts_with(&format!("{name}="))),
                "{name} leaked into child environment: {child_env}"
            );
        }
    }

    #[test]
    fn pty_fixture_scrubs_ambient_session_but_keeps_its_explicit_overrides() {
        let mut command = portable_pty::CommandBuilder::new("/usr/bin/env");
        command.env("ZYNK_STARTUP_CWD", "/not-the-fixture");
        command.env("ZYNK_SESSION", "ambient-session");
        command.env("SHELL", "/bin/sh");
        command.env("LANG", "C");
        isolate_zynk_test_process(&mut command);
        assert_eq!(command.get_env("ZYNK_STARTUP_CWD"), None);
        assert_eq!(command.get_env("ZYNK_SESSION"), None);
        assert_eq!(
            command.get_env("SHELL"),
            Some(std::ffi::OsStr::new("/bin/sh"))
        );
        assert_eq!(command.get_env("LANG"), Some(std::ffi::OsStr::new("C")));
        command.env("ZYNK_SESSION", "fixture-session");
        command.env("ZYNK_STARTUP_CWD", "/fixture");
        assert_eq!(
            command.get_env("ZYNK_SESSION"),
            Some(std::ffi::OsStr::new("fixture-session"))
        );
        assert_eq!(
            command.get_env("ZYNK_STARTUP_CWD"),
            Some(std::ffi::OsStr::new("/fixture"))
        );
    }

    fn unique_missing_runtime_dir(label: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "zynk-watchdog-scoping-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn watchdog_scoping_does_not_terminate_missing_unregistered_runtime_dir() {
        let runtime_dir = unique_missing_runtime_dir("unregistered");
        let registered_runtime_dirs = HashSet::new();

        assert!(
            !should_terminate_runtime_dir(&runtime_dir, &registered_runtime_dirs),
            "missing runtime dirs must not be killable until they are proven session-owned"
        );
    }

    #[test]
    fn watchdog_scoping_terminates_missing_registered_runtime_dir() {
        let runtime_dir = unique_missing_runtime_dir("registered");
        let mut registered_runtime_dirs = HashSet::new();
        registered_runtime_dirs.insert(runtime_dir.clone());

        assert!(
            should_terminate_runtime_dir(&runtime_dir, &registered_runtime_dirs),
            "missing runtime dirs that are session-owned should be considered killable"
        );
    }

    #[test]
    fn test_binary_matcher_accepts_current_checkout_debug_binary() {
        let binary = current_checkout_root().join("target/debug/zynk");
        assert!(
            is_test_zynk_binary(&binary),
            "current checkout debug binary should be considered test-owned"
        );
    }

    #[test]
    fn test_binary_matcher_accepts_cargo_bin_exe_under_isolated_target() {
        // Under an isolated CARGO_TARGET_DIR the built binary lives OUTSIDE the checkout
        // root; the matcher must still recognise it as test-owned. Regression guard for the
        // replacement-server discovery failure under the repo's mandatory isolated-target rule.
        assert!(
            is_test_zynk_binary(Path::new(env!("CARGO_BIN_EXE_zynk"))),
            "the CARGO_BIN_EXE_zynk binary must be test-owned even outside the checkout root"
        );
    }

    #[test]
    fn test_binary_matcher_rejects_installed_binary() {
        assert!(
            !is_test_zynk_binary(Path::new("/home/user/.local/bin/zynk")),
            "installed binaries must not be considered test-owned"
        );
    }

    #[test]
    fn test_root_honours_the_override_and_stays_inside_the_socket_budget() {
        // Leave headroom under both platforms' sun_path limits.
        const SOCKET_BUDGET: usize = 100;

        // Model the long runtime-dir layout. Hosted CI also checks the longer autodetect
        // config-dir socket. Use 7 PID digits and 19 timestamp digits for both.
        fn runtime_socket_path(root: &Path) -> PathBuf {
            root.join(format!(
                "zynk-multi-client-test-{}-{}",
                "9".repeat(7),
                "9".repeat(19)
            ))
            .join("runtime")
            .join("zynk-client.sock")
        }

        fn assert_fits(root: &Path) {
            let socket = runtime_socket_path(root);
            let len = socket.as_os_str().len();
            assert!(
                len < SOCKET_BUDGET,
                "test root {} is too long: the runtime socket path is {len} bytes, over the \
                 {SOCKET_BUDGET}-byte budget; use a shorter \
                 ZYNK_TEST_ROOT, e.g. /home/user/.zt",
                root.display()
            );
        }

        // An override is taken verbatim.
        let override_root = Path::new("/home/user/.zt");
        assert_eq!(
            test_root_from(override_root.to_str()),
            override_root,
            "ZYNK_TEST_ROOT must be used verbatim when set"
        );

        // Absent or blank falls back to the historical default.
        assert_eq!(
            test_root_from(None),
            Path::new("/tmp"),
            "an unset ZYNK_TEST_ROOT must keep the historical /tmp default"
        );
        assert_eq!(
            test_root_from(Some("   ")),
            Path::new("/tmp"),
            "a blank ZYNK_TEST_ROOT must keep the historical /tmp default"
        );

        // Both roots must leave a bindable socket path.
        assert_fits(override_root);
        assert_fits(Path::new("/tmp"));

        // The public helper must read the environment through the same pure core, so the
        // two branches above are the branches the harnesses actually take.
        assert_eq!(
            test_root(),
            test_root_from(std::env::var("ZYNK_TEST_ROOT").ok().as_deref()),
            "test_root() must resolve ZYNK_TEST_ROOT through test_root_from()"
        );
    }
}
