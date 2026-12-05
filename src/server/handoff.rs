// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

/// The handoff protocol version. 2 (zynk 3.1.0) adds the ordered DB-worker handover contract: the
/// sender pauses/joins its DB workers before "committed" and the replacement starts its own only
/// after. A version-1 peer (zynk 3.0.x) sends "committed" with its workers still running, so mixing
/// the two would run jobs twice — both directions are refused before "validated" (the sender rolls
/// back and keeps serving; cross that line with a normal restart).
const HANDOFF_VERSION: u32 = crate::platform::authority_handoff_version();

/// Test hook: the version a SENDER puts in its manifest (models a legacy peer).
fn sender_handoff_version() -> u32 {
    std::env::var("ZYNK_TEST_HANDOFF_MANIFEST_VERSION")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(HANDOFF_VERSION)
}

/// The replacement's answer when it refuses the manifest: the sender surfaces the reason.
const REJECTED_PREFIX: &str = "rejected: ";
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const OWNED_ACK_TIMEOUT: Duration = Duration::from_millis(500);
pub(crate) const MAX_FDS_PER_HANDOFF: usize = 64;
pub(crate) const MAX_REPLAY_BYTES_PER_PANE: usize = 8 * 1024;
pub(crate) const COMMIT_TIMEOUT: Duration = READY_TIMEOUT;

#[derive(Serialize, Deserialize)]
pub(crate) struct HandoffManifest {
    pub version: u32,
    pub source_version: String,
    pub source_protocol: u32,
    pub expected_version: Option<String>,
    pub expected_protocol: Option<u32>,
    pub snapshot: crate::persist::SessionSnapshot,
    pub panes: Vec<crate::handoff_runtime::HandoffRuntimeState>,
    #[serde(default)]
    pub api_window_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_authority: Option<serde_json::Value>,
}

pub(crate) struct ReceivedHandoff {
    pub manifest: HandoffManifest,
    pub fds: Vec<RawFd>,
    pub stream: UnixStream,
    pub authority: Option<crate::platform::AuthorityServer>,
}

pub(crate) fn handoff_socket_path() -> PathBuf {
    crate::session::data_dir().join(format!("zynk-handoff-{}.sock", std::process::id()))
}

pub(crate) fn spawn_handoff_import(
    import_exe: Option<&Path>,
    socket_path: &Path,
    token: &str,
) -> io::Result<Child> {
    let fallback_exe;
    let exe = if let Some(import_exe) = import_exe {
        import_exe
    } else {
        fallback_exe = std::env::current_exe().map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("failed to determine zynk executable path: {err}"),
            )
        })?;
        &fallback_exe
    };
    let mut command = Command::new(exe);
    command
        .arg("server")
        .arg("--handoff-import")
        .arg(socket_path)
        .arg(token)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::platform::detach_server_daemon_command(&mut command);
    if crate::session::explicit_session_requested() {
        // The import child no longer has the original `--session` argument, so
        // stale socket overrides must not mask the inherited ZYNK_SESSION.
        command
            .env_remove(crate::api::SOCKET_PATH_ENV_VAR)
            .env_remove(crate::server::socket_paths::CLIENT_SOCKET_PATH_ENV_VAR);
    }
    command.spawn().map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "failed to spawn handoff import server at {}: {err}",
                exe.display()
            ),
        )
    })
}

pub(crate) fn cleanup_failed_import_child(child: &mut Child) {
    let pid = child.id();
    match child.try_wait() {
        Ok(Some(status)) => {
            info!(pid, status = %status, "handoff import server exited during rollback");
            return;
        }
        Ok(None) => {}
        Err(err) => {
            warn!(pid, err = %err, "failed to inspect handoff import server before rollback");
        }
    }

    if let Err(err) = child.kill() {
        warn!(pid, err = %err, "failed to kill handoff import server during rollback");
    }
    match child.wait() {
        Ok(status) => {
            info!(pid, status = %status, "handoff import server reaped during rollback");
        }
        Err(err) => {
            warn!(pid, err = %err, "failed to reap handoff import server during rollback");
        }
    }
}

pub(crate) fn bind_listener(socket_path: &Path) -> io::Result<UnixListener> {
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)?;
    listener.set_nonblocking(true)?;
    restrict_socket_permissions(socket_path)?;
    Ok(listener)
}

pub(crate) fn accept_and_validate_on(
    listener: UnixListener,
    socket_path: &Path,
    token: &str,
    manifest: &HandoffManifest,
) -> io::Result<UnixStream> {
    let (mut stream, _) = accept_with_timeout(&listener, READY_TIMEOUT)?;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    stream.set_write_timeout(Some(READY_TIMEOUT))?;
    let token_line = read_line_unbuffered(&mut stream)?;
    if token_line.trim_end() != token {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "handoff import token mismatch",
        ));
    }

    serde_json::to_writer(&mut stream, manifest).map_err(io::Error::other)?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    let validated = match read_line_unbuffered(&mut stream) {
        Ok(line) => line,
        Err(err) => {
            // Failure while waiting for the verdict. An EOF/reset is what a zynk older than the
            // handoff-version fence produces (it closes on a manifest it does not understand
            // without answering, and cannot log anything useful) — keep the transport cause, add the
            // possible cause and the remedy, and log it durably on this side. Other failures
            // (timeout, invalid data) keep a neutral context.
            let closed = matches!(
                err.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            );
            let context = if closed {
                "the replacement closed before validating the manifest — possibly a zynk older \
                 than 3.1.0, which cannot be a live-update peer: restart zynk normally"
            } else {
                "the replacement failed before validating the manifest"
            };
            let err = io::Error::new(err.kind(), format!("{err} ({context})"));
            error!(err = %err, "handoff replacement did not validate the manifest");
            return Err(err);
        }
    };
    let validated = validated.trim_end();
    if let Some(reason) = validated.strip_prefix(REJECTED_PREFIX) {
        let err = io::Error::other(format!(
            "handoff replacement server rejected the manifest: {reason}"
        ));
        error!(err = %err, "handoff replacement did not validate the manifest");
        return Err(err);
    }
    if validated != "validated" {
        let err = io::Error::other(
            "handoff import did not validate manifest (an unintelligible answer — possibly a zynk \
             older than 3.1.0, which cannot be a live-update peer: restart zynk normally)",
        );
        error!(err = %err, "handoff replacement did not validate the manifest");
        return Err(err);
    }
    let _ = std::fs::remove_file(socket_path);
    Ok(stream)
}

pub(crate) fn send_fds_and_wait_restored(stream: &mut UnixStream, fds: &[RawFd]) -> io::Result<()> {
    if fds.len() > MAX_FDS_PER_HANDOFF {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("handoff supports at most {MAX_FDS_PER_HANDOFF} pane file descriptors at once"),
        ));
    }
    send_fds(stream, fds)?;

    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    let restored = read_line_unbuffered(&mut *stream)?;
    if restored.trim_end() != "restored" {
        return Err(io::Error::other(
            "handoff import did not report restored runtimes",
        ));
    }
    Ok(())
}

pub(crate) fn wait_ready(stream: &mut UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    let ready = read_line_unbuffered(&mut *stream)?;
    if ready.trim_end() != "ready" {
        return Err(io::Error::other("handoff import did not report ready"));
    }
    Ok(())
}

pub(crate) fn report_committed(stream: &mut UnixStream) -> io::Result<()> {
    stream.write_all(b"committed\n")?;
    stream.flush()
}

pub(crate) fn wait_owned_ack(stream: &mut UnixStream) {
    if let Err(err) = stream.set_read_timeout(Some(OWNED_ACK_TIMEOUT)) {
        warn!(err = %err, "failed to set handoff ownership ack timeout");
        return;
    }
    match read_line_unbuffered(&mut *stream) {
        Ok(owned) if owned.trim_end() == "owned" => {}
        Ok(other) => {
            warn!(
                response = %other.trim_end(),
                "handoff import sent unexpected ownership ack after commit"
            );
        }
        Err(err) => {
            warn!(err = %err, "handoff import ownership ack was not received after commit");
        }
    }
}

pub(crate) fn receive(socket_path: &Path, token: &str) -> io::Result<ReceivedHandoff> {
    #[cfg(debug_assertions)]
    hold_import_for_test()?;
    let mut stream = UnixStream::connect(socket_path)?;
    stream.write_all(token.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let manifest_line = read_line_unbuffered(&mut stream)?;
    let manifest: HandoffManifest =
        serde_json::from_str(&manifest_line).map_err(io::Error::other)?;
    if std::env::var("ZYNK_TEST_HANDOFF_IMPORT_FAIL").as_deref() == Ok("close_before_validate") {
        // Models a zynk older than the handoff-version fence: it closes on a manifest it does not
        // understand without answering.
        return Err(io::Error::other(
            "test: legacy destination closes without validating",
        ));
    }
    if let Err(reason) = validate_manifest(&manifest) {
        // Log FIRST (this process has no stderr and the sender kills it as soon as it reads the
        // refusal), then tell the sender why — it rolls back and keeps serving.
        error!(reason = %reason, "handoff import rejected before restore");
        let _ = stream.write_all(format!("{REJECTED_PREFIX}{reason}\n").as_bytes());
        let _ = stream.flush();
        return Err(io::Error::other(reason));
    }
    stream.write_all(b"validated\n")?;
    stream.flush()?;
    let authority = crate::platform::AuthorityServer::import_handoff(
        manifest.pane_authority.as_ref(),
        &stream,
    )?;
    let fds = recv_fds(&stream, manifest.panes.len())?;
    Ok(ReceivedHandoff {
        manifest,
        fds,
        stream,
        authority,
    })
}

#[cfg(debug_assertions)]
fn hold_import_for_test() -> io::Result<()> {
    let Some(root) = std::env::var_os("ZYNK_TEST_HANDOFF_IMPORT_HOLD") else {
        return Ok(());
    };
    let root = PathBuf::from(root);
    let deadline = std::time::Instant::now() + READY_TIMEOUT;
    std::fs::write(root.join("snapshot-taken"), b"")?;
    while !root.join("import-now").try_exists()? {
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "test handoff importer hold expired",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn validate_manifest(manifest: &HandoffManifest) -> Result<(), String> {
    if manifest.version != HANDOFF_VERSION {
        return Err(format!(
            "unsupported handoff version {} (this zynk speaks handoff version {HANDOFF_VERSION}: a \
             live update requires both servers to hand the DB workers over in order); restart zynk \
             normally instead",
            manifest.version
        ));
    }
    crate::platform::validate_authority_handoff(manifest.pane_authority.as_ref())
        .map_err(|error| error.to_string())?;
    if manifest
        .expected_protocol
        .is_some_and(|protocol| protocol != crate::protocol::PROTOCOL_VERSION)
    {
        return Err(format!(
            "handoff expected protocol {}, but this server speaks protocol {}",
            manifest.expected_protocol.unwrap_or_default(),
            crate::protocol::PROTOCOL_VERSION
        ));
    }
    if manifest
        .expected_version
        .as_deref()
        .is_some_and(|version| version != crate::build_info::version())
    {
        return Err(format!(
            "handoff expected zynk v{}, but this server is v{}",
            manifest.expected_version.as_deref().unwrap_or("unknown"),
            crate::build_info::version()
        ));
    }
    Ok(())
}

pub(crate) fn report_restored(stream: &mut UnixStream) -> io::Result<()> {
    stream.write_all(b"restored\n")?;
    stream.flush()
}

pub(crate) fn report_ready(stream: &mut UnixStream) -> io::Result<()> {
    stream.write_all(b"ready\n")?;
    stream.flush()
}

pub(crate) fn wait_committed(stream: &mut UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    let committed = read_line_unbuffered(&mut *stream)?;
    if committed.trim_end() != "committed" {
        return Err(io::Error::other("handoff source did not commit"));
    }
    Ok(())
}

pub(crate) fn report_owned(stream: &mut UnixStream) -> io::Result<()> {
    stream.write_all(b"owned\n")?;
    stream.flush()
}

pub(crate) fn manifest_for(
    snapshot: crate::persist::SessionSnapshot,
    panes: Vec<crate::handoff_runtime::HandoffRuntimeState>,
    expected_protocol: Option<u32>,
    expected_version: Option<String>,
    api_window_title: Option<String>,
) -> HandoffManifest {
    HandoffManifest {
        version: sender_handoff_version(),
        source_version: crate::build_info::version(),
        source_protocol: crate::protocol::PROTOCOL_VERSION,
        expected_version,
        expected_protocol,
        snapshot,
        panes,
        api_window_title,
        pane_authority: None,
    }
}

fn restrict_socket_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

fn accept_with_timeout(
    listener: &UnixListener,
    timeout: Duration,
) -> io::Result<(UnixStream, std::os::unix::net::SocketAddr)> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok(accepted) => return Ok(accepted),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for handoff import connection",
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

fn read_line_unbuffered(stream: &mut UnixStream) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let read = stream.read(&mut byte)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "handoff stream closed while reading line",
            ));
        }
        bytes.push(byte[0]);
        if byte[0] == b'\n' {
            return String::from_utf8(bytes)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err));
        }
        if bytes.len() > 16 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "handoff line exceeded maximum size",
            ));
        }
    }
}

pub(crate) fn send_fds(stream: &UnixStream, fds: &[RawFd]) -> io::Result<()> {
    if fds.is_empty() {
        return Ok(());
    }
    let byte = *b"F";
    let iov = [libc::iovec {
        iov_base: byte.as_ptr() as *mut libc::c_void,
        iov_len: byte.len(),
    }];
    let fd_bytes = std::mem::size_of_val(fds);
    let mut control = vec![0u8; unsafe { libc::CMSG_SPACE(fd_bytes as u32) as usize }];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_ptr() as *mut libc::iovec;
    msg.msg_iovlen = iov.len() as _;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = control.len() as _;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(io::Error::other("failed to allocate fd control message"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, libc::CMSG_DATA(cmsg), fd_bytes);
        if libc::sendmsg(stream.as_raw_fd(), &msg, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(crate) fn recv_fds(stream: &UnixStream, expected: usize) -> io::Result<Vec<RawFd>> {
    if expected == 0 {
        return Ok(Vec::new());
    }
    let mut byte = [0u8; 1];
    let mut iov = [libc::iovec {
        iov_base: byte.as_mut_ptr() as *mut libc::c_void,
        iov_len: byte.len(),
    }];
    let fd_bytes = expected * std::mem::size_of::<RawFd>();
    let mut control = vec![0u8; unsafe { libc::CMSG_SPACE(fd_bytes as u32) as usize }];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = iov.len() as _;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = control.len() as _;

    let read = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, 0) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::other("handoff fd control message was truncated"));
    }

    let mut out = Vec::new();
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null()
            || (*cmsg).cmsg_level != libc::SOL_SOCKET
            || (*cmsg).cmsg_type != libc::SCM_RIGHTS
        {
            return Err(io::Error::other("handoff fd message missing SCM_RIGHTS"));
        }
        let data_len = ((*cmsg).cmsg_len as usize).saturating_sub(libc::CMSG_LEN(0) as usize);
        let count = data_len / std::mem::size_of::<RawFd>();
        let data = libc::CMSG_DATA(cmsg) as *const RawFd;
        for idx in 0..count {
            out.push(*data.add(idx));
        }
    }
    if out.len() != expected {
        for fd in out {
            let _ = unsafe { libc::close(fd) };
        }
        return Err(io::Error::other(format!(
            "expected {expected} handoff fds, received fewer"
        )));
    }
    Ok(out)
}

pub(crate) fn log_import_result(panes: usize) {
    info!(panes, "handoff import ready");
}

#[cfg(test)]
mod daemon_tests {
    use super::*;

    fn empty_snapshot() -> crate::persist::SessionSnapshot {
        crate::persist::SessionSnapshot {
            version: 0,
            workspaces: Vec::new(),
            active: None,
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        }
    }

    #[test]
    fn handoff_import_launcher_creates_new_session() {
        super::super::test_support::assert_detached_launch(|exe| {
            super::spawn_handoff_import(Some(exe), &exe.with_extension("sock"), "probe-token")
        });
    }

    #[test]
    fn handoff_carries_an_api_window_title_override() {
        let manifest = manifest_for(
            empty_snapshot(),
            Vec::new(),
            None,
            None,
            Some("deploying".to_string()),
        );

        assert_eq!(manifest.api_window_title.as_deref(), Some("deploying"));
    }

    #[test]
    fn a2_hook_metadata_keeps_the_existing_handoff_line_budget() {
        use std::io::Write;
        const LIMIT: usize = 16 * 1024 * 1024;
        for extra in [0, 1] {
            let mut manifest =
                serde_json::to_value(manifest_for(empty_snapshot(), Vec::new(), None, None, None))
                    .unwrap();
            manifest["panes"] = serde_json::json!([{
                "pane_id":1, "child_pid":10, "child_start_time":1,
                "rows":24, "cols":80, "cell_width_px":8, "cell_height_px":16,
                "hook_state": {"owner_pid":20, "owner_start_time":2, "owner_parent_pid":10,
                    "owner_argv_sha256":"not-authority", "hook":{
                    "source":"zynk:pi", "agent_label":"pi", "state":"working",
                    "message":"", "session_ref":null, "sequence":null,
                    "reported_age_ms":0, "completion_work_started":false}}
            }]);
            let overhead = serde_json::to_vec(&manifest).unwrap().len();
            let message_bytes = LIMIT + extra - overhead;
            manifest["panes"][0]["hook_state"]["hook"]["message"] =
                serde_json::json!("x".repeat(message_bytes));
            let mut bytes = serde_json::to_vec(&manifest).unwrap();
            assert_eq!(bytes.len(), LIMIT + extra);
            bytes.push(b'\n');
            let (mut reader, mut writer) = UnixStream::pair().unwrap();
            let sending = std::thread::spawn(move || writer.write_all(&bytes));
            let result = read_line_unbuffered(&mut reader);
            drop(reader);
            let sent = sending.join().unwrap();
            if extra == 0 {
                sent.unwrap();
                let decoded: HandoffManifest = serde_json::from_str(&result.unwrap()).unwrap();
                let decoded = serde_json::to_value(decoded).unwrap();
                assert_eq!(
                    decoded["panes"][0]["hook_state"]["hook"]["message"]
                        .as_str()
                        .unwrap()
                        .len(),
                    message_bytes
                );
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            }
        }
    }

    #[test]
    fn absent_authority_extension_preserves_linux_handshake_bytes_and_darwin_fence() {
        #[derive(Serialize)]
        struct Legacy<'a> {
            version: u32,
            source_version: &'a str,
            source_protocol: u32,
            expected_version: &'a Option<String>,
            expected_protocol: Option<u32>,
            snapshot: &'a crate::persist::SessionSnapshot,
            panes: &'a Vec<crate::handoff_runtime::HandoffRuntimeState>,
            api_window_title: &'a Option<String>,
        }
        let manifest = manifest_for(empty_snapshot(), Vec::new(), None, None, None);
        let legacy = Legacy {
            version: manifest.version,
            source_version: &manifest.source_version,
            source_protocol: manifest.source_protocol,
            expected_version: &manifest.expected_version,
            expected_protocol: manifest.expected_protocol,
            snapshot: &manifest.snapshot,
            panes: &manifest.panes,
            api_window_title: &manifest.api_window_title,
        };
        assert_eq!(
            serde_json::to_vec(&manifest).unwrap(),
            serde_json::to_vec(&legacy).unwrap()
        );
        assert_eq!(validate_manifest(&manifest).is_ok(), HANDOFF_VERSION == 2);
        let mut mixed = manifest;
        mixed.version = if HANDOFF_VERSION == 2 { 3 } else { 2 };
        assert!(validate_manifest(&mixed).is_err());
    }

    #[test]
    fn handoff_manifest_without_window_title_override_remains_compatible() {
        let manifest = manifest_for(
            empty_snapshot(),
            Vec::new(),
            None,
            None,
            Some("deploying".to_string()),
        );
        let mut value = serde_json::to_value(&manifest).expect("manifest should serialize");
        value
            .as_object_mut()
            .expect("manifest should be a JSON object")
            .remove("api_window_title");

        let older: HandoffManifest =
            serde_json::from_value(value).expect("older manifest should still load");

        assert!(older.api_window_title.is_none());
    }
}
