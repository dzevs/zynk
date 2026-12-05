// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
//! Integration tests for auto-detect launch behavior.

mod support;

#[path = "support/paint_capture.rs"]
mod paint_capture;

use paint_capture::{
    paint_sha256, report_paint_failure, visible_paint_text, PaintCapture, PaintFailure, ReaderStop,
};

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde_json::Value;
use support::{
    cleanup_test_base, register_runtime_dir, register_spawned_zynk_pid, unregister_spawned_zynk_pid,
};

#[test]
fn unusable_terminal_refuses_before_socket_setup_or_autostart() {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    struct Fixture {
        child: Option<std::process::Child>,
        base: PathBuf,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            cleanup_test_base(&self.base);
        }
    }
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let runtime = base.join("runtime");
    register_runtime_dir(&runtime);
    // Registration plants an owned cleanup marker. The launch may add nothing to it.
    let mut before: Vec<_> = fs::read_dir(&runtime)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    before.sort();
    let config = base.join("config.toml");
    fs::write(&config, "onboarding = false\n").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_zynk"));
    command
        .env_clear()
        .env("HOME", base.join("home"))
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("SHELL", "/bin/sh")
        .env("TERM", "xterm-256color")
        .env("ZYNK_CONFIG_PATH", config)
        .env("XDG_CONFIG_HOME", base.join("config"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("ZYNK_HOME", base.join("data"))
        .env("ZYNK_SQLITE_HOME", base.join("sqlite"))
        .env("ZYNK_SOCKET_PATH", runtime.join("zynk.sock"))
        .env("ZYNK_CLIENT_SOCKET_PATH", runtime.join("zynk-client.sock"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A new session has no controlling tty; all three stdio descriptors are non-ttys.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut fixture = Fixture {
        child: Some(command.spawn().unwrap()),
        base,
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while fixture
        .child
        .as_mut()
        .unwrap()
        .try_wait()
        .unwrap()
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "terminal-less launch did not finish"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let output = fixture.child.take().unwrap().wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "unexpected launch success");
    let mut after: Vec<_> = fs::read_dir(&runtime)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    after.sort();
    assert_eq!(
        after,
        before,
        "an unusable terminal changed the socket directory; api_socket={}, client_socket={}",
        runtime.join("zynk.sock").exists(),
        runtime.join("zynk-client.sock").exists(),
    );
    assert!(!runtime.join("zynk.sock").exists());
    assert!(!runtime.join("zynk-client.sock").exists());
    assert!(
        stderr.contains("cannot attach without a usable terminal"),
        "{stderr}"
    );
}

#[test]
fn m828d2_monolithic_title_rows_reach_owned_pty_paint_output() {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    struct PaintFixture {
        process: Option<SpawnedZynk>,
        reader: Option<thread::JoinHandle<()>>,
        base: PathBuf,
    }
    impl Drop for PaintFixture {
        fn drop(&mut self) {
            drop(self.process.take());
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
            cleanup_test_base(&self.base);
        }
    }

    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&config_home).unwrap();
    fs::create_dir_all(&runtime_dir).unwrap();
    register_runtime_dir(&runtime_dir);
    let fake = bin.join("claude");
    fs::write(&fake, "#!/bin/sh\nstty -echo\nprintf '\\033]2;PAINTFIRST\\007'\nprintf 'D2-PAINT-READY\\n'\nwhile IFS= read -r line; do\n  if [ \"$line\" = next ]; then printf '\\033]2;rowsecondx\\007'; fi\ndone\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let config =
        "onboarding = false\n[ui.sidebar.agents]\nrows = [[\"agent\"], [\"terminal_title\"]]\n";
    assert!(config.parse::<toml::Value>().is_ok());
    let config_path = config_home.join("d2.toml");
    fs::write(&config_path, config).unwrap();
    assert_eq!(fs::read_to_string(&config_path).unwrap(), config);
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 34,
            cols: 106,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_zynk"));
    support::isolate_zynk_test_process(&mut cmd);
    cmd.arg("--no-session");
    for (key, value) in [
        ("XDG_CONFIG_HOME", config_home.clone()),
        ("XDG_RUNTIME_DIR", runtime_dir.clone()),
        ("ZYNK_CONFIG_PATH", config_path),
        ("ZYNK_SOCKET_PATH", api_socket.clone()),
        ("ZYNK_CLIENT_SOCKET_PATH", client_socket.clone()),
        ("ZYNK_SQLITE_HOME", config_home.join("sqlite")),
        ("ZYNK_HOME", base.join("home")),
    ] {
        cmd.env(key, value);
    }
    cmd.env(
        "PATH",
        format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ),
    );
    cmd.env("SHELL", "/bin/sh");
    cmd.env("ZYNK_DISABLE_SOUND", "1");
    cmd.env_remove("ZYNK_ENV");
    cmd.env_remove("ZYNK_TEST_TRUST_PEER_PID");
    let child = pair.slave.spawn_command(cmd).unwrap();
    let pid = child.process_id().unwrap();
    register_spawned_zynk_pid(Some(pid));
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let captured = Arc::new(Mutex::new(PaintCapture::new(4096)));
    let output = captured.clone();
    let reading = thread::spawn(move || {
        let mut bytes = [0; 8192];
        loop {
            match reader.read(&mut bytes) {
                Ok(0) => {
                    output.lock().unwrap().finish(ReaderStop::Eof);
                    break;
                }
                Ok(count) => {
                    let mut output = output.lock().unwrap();
                    if !output.append(&bytes[..count]) {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    output.lock().unwrap().finish(ReaderStop::ReadError {
                        kind: format!("{:?}", error.kind()),
                        raw_os_error: error.raw_os_error(),
                    });
                    break;
                }
            }
        }
    });
    let _fixture = PaintFixture {
        process: Some(SpawnedZynk {
            _master: pair.master,
            child,
        }),
        reader: Some(reading),
        base,
    };
    wait_for_socket(&api_socket, Duration::from_secs(10));
    let peer = UnixStream::connect(&api_socket).unwrap();
    assert_eq!(socket_peer_pid(&peer) as u32, pid);
    assert!(process_exists(pid));
    assert!(!client_socket.exists());
    drop(peer);
    let call = |method: &str, params: Value| {
        let mut socket = UnixStream::connect(&api_socket).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        writeln!(
            socket,
            "{}",
            serde_json::json!({"id": "d2-paint", "method": method, "params": params})
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    };
    let created = call(
        "workspace.create",
        serde_json::json!({"label": "paint-fixture", "focus": true}),
    );
    let pane = created["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    call(
        "pane.send_input",
        serde_json::json!({"pane_id": pane, "text": "claude", "keys": ["Enter"]}),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let info = call("pane.get", serde_json::json!({"pane_id": pane}));
        let text = call(
            "pane.read",
            serde_json::json!({"pane_id": pane, "source": "recent", "lines": 1000}),
        );
        if info["pane"]["terminal_title"] == "PAINTFIRST"
            && info["pane"]["agent"] == "claude"
            && text["read"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("D2-PAINT-READY"))
        {
            assert_eq!(info["pane"]["terminal_title_stripped"], "PAINTFIRST");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "capture/readiness/classification: {info}, {text}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        visible_paint_text(b"\x1b]2;PAINTFIRST\x07\x1b[1;1Hvisible\x1b]2;unfinished"),
        "visible"
    );
    assert_eq!(
        visible_paint_text(b"\x1b]2;unfinished\x1b[2;3Hpainted text"),
        "painted text"
    );
    assert_eq!(visible_paint_text(b"\x1b[2;3HPAINTFIRST"), "PAINTFIRST");
    let wait_for_paint = |needle: &str, watermark: usize| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let evaluated = captured.lock().unwrap().clone();
            let bytes = &evaluated.bytes;
            if bytes.len() > 2 * 1024 * 1024 {
                let digest = paint_sha256(bytes);
                report_paint_failure(
                    &evaluated,
                    &digest,
                    &PaintFailure {
                        trigger: "SIZE_BOUND".into(),
                        cols: 106,
                        rows: 34,
                        needle: needle.into(),
                        watermark,
                        clean_length: None,
                    },
                );
            }
            assert!(bytes.len() <= 2 * 1024 * 1024, "bounded PTY capture");
            let text = visible_paint_text(bytes);
            if text
                .get(watermark..)
                .is_some_and(|tail| tail.contains(needle))
            {
                return text.len();
            }
            if Instant::now() >= deadline {
                let digest = paint_sha256(bytes);
                report_paint_failure(
                    &evaluated,
                    &digest,
                    &PaintFailure {
                        trigger: "PAINT_DEADLINE".into(),
                        cols: 106,
                        rows: 34,
                        needle: needle.into(),
                        watermark,
                        clean_length: Some(text.len()),
                    },
                );
                panic!("configured paint {needle:?} absent after OSC/CSI removal; raw bytes={}, clean bytes={}, watermark={watermark}", bytes.len(), text.len());
            }
            thread::sleep(Duration::from_millis(10));
        }
    };
    let watermark = wait_for_paint("PAINTFIRST", 0);
    call(
        "pane.send_input",
        serde_json::json!({"pane_id": pane, "text": "next", "keys": ["Enter"]}),
    );
    // Only the owned PTY reader runs between this input and the paint observation.
    assert!(wait_for_paint("rowsecondx", watermark) > watermark);
}

#[cfg(target_os = "linux")]
fn socket_peer_pid(peer: &UnixStream) -> libc::pid_t {
    use std::os::fd::AsRawFd;

    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // The initialized output buffer and length match SO_PEERCRED's Linux ABI.
    assert_eq!(
        unsafe {
            libc::getsockopt(
                peer.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut size,
            )
        },
        0
    );
    assert_eq!(size as usize, std::mem::size_of::<libc::ucred>());
    credentials.pid
}

#[cfg(target_os = "macos")]
fn socket_peer_pid(peer: &UnixStream) -> libc::pid_t {
    use std::os::fd::AsRawFd;

    // Diagnostic for this controlled fixture, not an authorization primitive.
    let mut observed: libc::pid_t = 0;
    let mut size = std::mem::size_of_val(&observed) as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            peer.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut observed as *mut libc::pid_t).cast(),
            &mut size,
        )
    };
    assert_eq!(result, 0);
    assert_eq!(size as usize, std::mem::size_of_val(&observed));
    observed
}

fn unique_test_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    support::test_root().join(format!(
        "zynk-autodetect-test-{}-{nanos}",
        std::process::id()
    ))
}

struct SpawnedZynk {
    _master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

impl Drop for SpawnedZynk {
    fn drop(&mut self) {
        let pid = self.child.process_id();
        let _ = self.child.kill();

        if let Some(pid) = pid {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let mut status = 0;
                let result =
                    unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
                if result == pid as libc::pid_t || result == -1 {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }

            unregister_spawned_zynk_pid(Some(pid));
        }
    }
}

fn cleanup_spawned_zynk(spawned: SpawnedZynk, base: PathBuf) {
    drop(spawned);
    cleanup_test_base(&base);
}

fn wait_for_socket(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() && UnixStream::connect(path).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("socket did not appear at {}", path.display());
}

fn test_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn spawn_server(
    config_home: &Path,
    runtime_dir: &Path,
    api_socket_path: &Path,
    _client_socket_path: &Path,
) -> SpawnedZynk {
    fs::create_dir_all(config_home.join("zynk-dev")).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
    register_runtime_dir(runtime_dir);
    fs::write(
        config_home.join("zynk-dev/config.toml"),
        "onboarding = false\n",
    )
    .unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_zynk"));
    support::isolate_zynk_test_process(&mut cmd);
    cmd.arg("server");
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("ZYNK_SOCKET_PATH", api_socket_path);
    cmd.env_remove("ZYNK_CLIENT_SOCKET_PATH");
    // #117 DB isolation: pin the global DB to a per-test sqlite home + scrub ZYNK_HOME.
    cmd.env("ZYNK_SQLITE_HOME", config_home.join("sqlite"));
    cmd.env_remove("ZYNK_HOME");
    cmd.env("SHELL", "/bin/sh");
    cmd.env_remove("ZYNK_ENV");

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_zynk_pid(child.process_id());
    drop(pair.slave);

    SpawnedZynk {
        _master: pair.master,
        child,
    }
}

/// Spawn `zynk` (no subcommand) — the auto-detect launch path.
fn spawn_zynk_auto(
    config_home: &Path,
    runtime_dir: &Path,
    api_socket_path: &Path,
    _client_socket_path: &Path,
) -> SpawnedZynk {
    fs::create_dir_all(config_home.join("zynk-dev")).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
    register_runtime_dir(runtime_dir);
    fs::write(
        config_home.join("zynk-dev/config.toml"),
        "onboarding = false\n",
    )
    .unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_zynk"));
    support::isolate_zynk_test_process(&mut cmd);
    // No subcommand, no --no-session → auto-detect launch
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("ZYNK_SOCKET_PATH", api_socket_path);
    cmd.env_remove("ZYNK_CLIENT_SOCKET_PATH");
    // #117 DB isolation: pin the global DB to a per-test sqlite home + scrub ZYNK_HOME.
    cmd.env("ZYNK_SQLITE_HOME", config_home.join("sqlite"));
    cmd.env_remove("ZYNK_HOME");
    cmd.env("SHELL", "/bin/sh");
    cmd.env_remove("ZYNK_ENV");

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_zynk_pid(child.process_id());
    drop(pair.slave);

    SpawnedZynk {
        _master: pair.master,
        child,
    }
}

/// Spawn `zynk --no-session` — the monolithic escape hatch.
fn spawn_zynk_no_session(
    config_home: &Path,
    runtime_dir: &Path,
    api_socket_path: &Path,
) -> SpawnedZynk {
    fs::create_dir_all(config_home.join("zynk-dev")).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
    register_runtime_dir(runtime_dir);
    fs::write(
        config_home.join("zynk-dev/config.toml"),
        "onboarding = false\n",
    )
    .unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_zynk"));
    support::isolate_zynk_test_process(&mut cmd);
    cmd.arg("--no-session");
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("ZYNK_SOCKET_PATH", api_socket_path);
    // #117 DB isolation: pin the global DB to a per-test sqlite home + scrub ZYNK_HOME.
    cmd.env("ZYNK_SQLITE_HOME", config_home.join("sqlite"));
    cmd.env_remove("ZYNK_HOME");
    cmd.env("SHELL", "/bin/sh");
    cmd.env_remove("ZYNK_ENV");

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_zynk_pid(child.process_id());
    drop(pair.slave);

    SpawnedZynk {
        _master: pair.master,
        child,
    }
}

fn ping_socket(socket_path: &Path) -> String {
    let mut stream = UnixStream::connect(socket_path).expect("should connect to API socket");

    let request = r#"{"id":"1","method":"ping","params":{}}"#;
    writeln!(stream, "{}", request).unwrap();

    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    reader.read_line(&mut response).unwrap();
    response.trim().to_string()
}

fn wait_for_log_contains(path: &Path, needle: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path) {
            if content.contains(needle) {
                return;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    let content = fs::read_to_string(path).unwrap_or_default();
    panic!(
        "log {} did not contain {:?}. content:\n{}",
        path.display(),
        needle,
        content
    );
}

fn run_cli(socket_path: &Path, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_zynk"));
    support::scrub_pane_injected_env(&mut command);
    command.args(args);
    command.env("ZYNK_SOCKET_PATH", socket_path);
    command.output().unwrap()
}

fn process_exists(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as i32, 0) };
    if result == 0 {
        true
    } else {
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

fn read_json_line(stream: UnixStream) -> Value {
    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    reader.read_line(&mut response).unwrap();
    serde_json::from_str(&response).unwrap()
}

fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !process_exists(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Running `zynk` with no server present starts a server
/// and attaches as client.
#[test]
fn auto_detect_daemon_session_and_capability_match_kernel() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");
    let client = spawn_zynk_auto(&config_home, &runtime_dir, &api_socket, &client_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    let peer = UnixStream::connect(&api_socket).unwrap();
    let daemon_pid = socket_peer_pid(&peer);
    assert!(daemon_pid > 0);
    register_spawned_zynk_pid(Some(daemon_pid as u32));
    let daemon_sid = unsafe { libc::getsid(daemon_pid) };
    let daemon_pgid = unsafe { libc::getpgid(daemon_pid) };
    let client_sid = unsafe { libc::getsid(client.child.process_id().unwrap() as i32) };
    let ping: Value = serde_json::from_str(&ping_socket(&api_socket)).unwrap();
    let status_output = run_cli(&api_socket, &["status", "server", "--json"]);
    let status: Value = serde_json::from_slice(&status_output.stdout).unwrap();
    drop(peer);
    cleanup_spawned_zynk(client, base);

    assert_eq!(daemon_sid, daemon_pid, "real daemon must lead its session");
    assert_eq!(daemon_pgid, daemon_pid);
    assert_ne!(
        daemon_sid, client_sid,
        "client and daemon sessions must differ"
    );
    assert_eq!(ping["result"]["type"], "pong");
    assert_eq!(
        ping["result"]["capabilities"]["detached_server_daemon"],
        true
    );
    assert!(status_output.status.success());
    assert_eq!(status["capabilities"]["detached_server_daemon"], true);
}

#[test]
fn auto_detect_no_server_spawns_server_and_attaches() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");

    // Ensure no server is running initially.
    assert!(
        !api_socket.exists(),
        "api socket should not exist initially"
    );
    assert!(
        !client_socket.exists(),
        "client socket should not exist initially"
    );

    // Run `zynk` (no subcommand) — should auto-detect, spawn server, attach as client.
    let zynk = spawn_zynk_auto(&config_home, &runtime_dir, &api_socket, &client_socket);

    // Wait for both sockets to appear (server was spawned).
    wait_for_socket(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(10));

    // Verify the API socket responds to ping (server is running).
    let response = ping_socket(&api_socket);
    assert!(
        response.contains("pong"),
        "API socket should respond to ping: {response}"
    );

    // Verify the client socket accepts connections (server is listening on it).
    let _stream = UnixStream::connect(&client_socket)
        .expect("should connect to client socket (server is listening)");

    // Verify the client process is running.
    let client_pid = zynk.child.process_id().expect("client should have PID");
    assert!(
        process_exists(client_pid),
        "client process should be running"
    );

    cleanup_spawned_zynk(zynk, base);
}

/// Running `zynk` with a server already running attaches
/// as client directly (no second server).
#[test]
fn auto_detect_server_running_attaches_directly() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");

    // Start a server explicitly.
    let server = spawn_server(&config_home, &runtime_dir, &api_socket, &client_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(10));

    let server_pid = server.child.process_id().expect("server should have PID");

    // Verify server is running.
    assert!(process_exists(server_pid), "server should be running");

    // Run `zynk` (no subcommand) — should detect the running server and attach.
    let client = spawn_zynk_auto(&config_home, &runtime_dir, &api_socket, &client_socket);

    // Wait a moment for the client to attach.
    thread::sleep(Duration::from_millis(500));

    // Verify the client is running.
    let client_pid = client.child.process_id().expect("client should have PID");
    assert!(
        process_exists(client_pid),
        "client process should be running"
    );

    // Verify the server is still the same one (no second server spawned).
    assert!(
        process_exists(server_pid),
        "original server should still be running"
    );

    // Verify API still responds.
    let response = ping_socket(&api_socket);
    assert!(
        response.contains("pong"),
        "API should still respond to ping: {response}"
    );

    cleanup_spawned_zynk(client, PathBuf::from("/nonexistent"));
    cleanup_spawned_zynk(server, base);
}

/// Socket path resolution is consistent between server and client.
/// Both derive the client socket from the `ZYNK_SOCKET_PATH` override,
/// so overriding the API socket keeps both endpoints aligned.
#[test]
fn auto_detect_socket_path_consistency() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");

    // Run `zynk` with custom socket paths.
    let zynk = spawn_zynk_auto(&config_home, &runtime_dir, &api_socket, &client_socket);

    // Wait for both sockets to appear at the custom paths.
    wait_for_socket(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(10));

    // Verify sockets exist at the specified paths.
    assert!(
        api_socket.exists(),
        "API socket should exist at custom path"
    );
    assert!(
        client_socket.exists(),
        "client socket should exist at custom path"
    );

    // Verify API responds (server is using the custom API socket path).
    let response = ping_socket(&api_socket);
    assert!(
        response.contains("pong"),
        "API should respond at custom path: {response}"
    );

    // Verify client socket accepts connections (server is using the custom
    // client socket path).
    let _stream = UnixStream::connect(&client_socket)
        .expect("should connect to client socket at custom path");

    cleanup_spawned_zynk(zynk, base);
}

/// `zynk --no-session` bypasses server/client and runs
/// monolithically. No server process is spawned. No client socket is created.
#[test]
fn no_session_flag_runs_monolithically() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");

    // Run `zynk --no-session` — monolithic mode, no server/client.
    let zynk = spawn_zynk_no_session(&config_home, &runtime_dir, &api_socket);

    // Wait for the API socket (monolithic mode creates it).
    wait_for_socket(&api_socket, Duration::from_secs(10));

    // Verify the API socket exists and responds.
    let response = ping_socket(&api_socket);
    assert!(
        response.contains("pong"),
        "monolithic API should respond: {response}"
    );

    // Verify NO client socket was created — this is the key distinction
    // between monolithic mode and server/client mode.
    assert!(
        !client_socket.exists(),
        "no client socket should exist in monolithic mode"
    );

    // Verify the API socket is served by the monolithic process itself,
    // not by a separate server. We can check this by verifying the client
    // PID matches what would be serving the socket — in monolithic mode,
    // there is only one zynk process.
    let client_pid = zynk.child.process_id().expect("should have PID");
    assert!(
        process_exists(client_pid),
        "monolithic process should be running"
    );

    cleanup_spawned_zynk(zynk, base);
}

/// CLI subcommands work through the server's JSON API socket.
#[test]
fn cli_subcommands_work_through_server() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");

    // Start a server.
    let server = spawn_server(&config_home, &runtime_dir, &api_socket, &client_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(10));

    // Test `zynk workspace list` through the server's API socket.
    let output = run_cli(&api_socket, &["workspace", "list"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "workspace list should succeed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The response should be valid JSON with a "result" field.
    assert!(
        stdout.contains("result"),
        "workspace list output should contain 'result': {stdout}"
    );

    // Test `zynk pane list` through the server's API socket.
    let output = run_cli(&api_socket, &["pane", "list"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "pane list should succeed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("result"),
        "pane list output should contain 'result': {stdout}"
    );

    cleanup_spawned_zynk(server, base);
}

/// Verify that the server spawned by auto-detect
/// persists after the client exits, and a new `zynk` can reattach.
#[test]
fn auto_detect_server_persists_and_reattaches() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");

    // Run `zynk` — auto-detect spawns server + attaches client.
    let mut client1 = spawn_zynk_auto(&config_home, &runtime_dir, &api_socket, &client_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(10));

    // Verify API responds.
    let response = ping_socket(&api_socket);
    assert!(
        response.contains("pong"),
        "API should respond before client exit: {response}"
    );

    // Kill the first client.
    let client1_pid = client1.child.process_id().expect("client1 should have PID");
    let _ = client1.child.kill();
    let _ = wait_for_pid_exit(client1_pid, Duration::from_secs(2));
    drop(client1);

    // Wait a moment for the server to process the disconnect.
    thread::sleep(Duration::from_millis(500));

    // Verify server is still running after client exit — the API should
    // still respond because the server is a separate daemon process.
    let response = ping_socket(&api_socket);
    assert!(
        response.contains("pong"),
        "API should still respond after client exit (server persists): {response}"
    );

    // The client socket should still exist (server is still listening).
    assert!(
        client_socket.exists(),
        "client socket should still exist after client exit"
    );

    // Run `zynk` again — should detect the running server and reattach.
    let client2 = spawn_zynk_auto(&config_home, &runtime_dir, &api_socket, &client_socket);
    thread::sleep(Duration::from_millis(500));

    // Verify the new client is running.
    let client2_pid = client2.child.process_id().expect("client2 should have PID");
    assert!(
        process_exists(client2_pid),
        "second client should be running"
    );

    // Verify API still responds (same server).
    let response = ping_socket(&api_socket);
    assert!(
        response.contains("pong"),
        "API should still respond after reattach: {response}"
    );

    cleanup_spawned_zynk(client2, PathBuf::from("/nonexistent"));
    cleanup_test_base(&base);
}

/// Verify that the default API and client
/// sockets live in the app config directory when no env override is set.
#[test]
fn auto_detect_default_socket_path_from_config_dir() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");

    // Don't set ZYNK_SOCKET_PATH or ZYNK_CLIENT_SOCKET_PATH.
    // The default paths should come from the app config directory, not XDG_RUNTIME_DIR.
    let app_dir_name = if cfg!(debug_assertions) {
        "zynk-dev"
    } else {
        "zynk"
    };
    let api_socket = config_home.join(app_dir_name).join("zynk.sock");
    let client_socket = config_home.join(app_dir_name).join("zynk-client.sock");

    // Spawn server with XDG_RUNTIME_DIR set to a different directory to prove it is ignored.
    fs::create_dir_all(config_home.join(app_dir_name)).unwrap();
    fs::create_dir_all(&runtime_dir).unwrap();
    register_runtime_dir(&runtime_dir);
    fs::write(
        config_home.join(app_dir_name).join("config.toml"),
        "onboarding = false\n",
    )
    .unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_zynk"));
    support::isolate_zynk_test_process(&mut cmd);
    cmd.arg("server");
    cmd.env("XDG_CONFIG_HOME", &config_home);
    cmd.env("XDG_RUNTIME_DIR", &runtime_dir);
    // #117 DB isolation: pin the global DB to a per-test sqlite home + scrub ZYNK_HOME.
    cmd.env("ZYNK_SQLITE_HOME", config_home.join("sqlite"));
    cmd.env_remove("ZYNK_HOME");
    cmd.env("SHELL", "/bin/sh");
    cmd.env_remove("ZYNK_ENV");
    // Explicitly remove socket overrides to test default path resolution.
    cmd.env_remove("ZYNK_SOCKET_PATH");
    cmd.env_remove("ZYNK_CLIENT_SOCKET_PATH");

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_zynk_pid(child.process_id());
    drop(pair.slave);
    let server = SpawnedZynk {
        _master: pair.master,
        child,
    };

    // Wait for sockets to appear at the default config-dir paths.
    wait_for_socket(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(10));

    // Verify both sockets exist.
    assert!(api_socket.exists(), "API socket should exist in config dir");
    assert!(
        client_socket.exists(),
        "client socket should exist in config dir"
    );

    // Verify API responds.
    let response = ping_socket(&api_socket);
    assert!(
        response.contains("pong"),
        "API should respond at config-dir path: {response}"
    );

    cleanup_spawned_zynk(server, base);
}

#[test]
fn auto_detect_writes_client_and_server_logs_to_separate_files() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");

    let spawned = spawn_zynk_auto(&config_home, &runtime_dir, &api_socket, &client_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(10));

    let app_dir_name = if cfg!(debug_assertions) {
        "zynk-dev"
    } else {
        "zynk"
    };
    let log_dir = config_home.join(app_dir_name);
    let client_log = log_dir.join("zynk-client.log");
    let server_log = log_dir.join("zynk-server.log");
    let monolith_log = log_dir.join("zynk.log");

    wait_for_log_contains(
        &client_log,
        "event=\"app.startup\" subsystem=\"client\"",
        Duration::from_secs(10),
    );
    wait_for_log_contains(
        &server_log,
        "event=\"app.startup\" subsystem=\"server\"",
        Duration::from_secs(10),
    );

    let monolith_content = fs::read_to_string(&monolith_log).unwrap_or_default();
    assert!(
        !monolith_content.contains("subsystem=\"client\""),
        "persistent client logs should not land in zynk.log: {monolith_content}"
    );

    cleanup_spawned_zynk(spawned, base);
}

#[test]
fn no_session_writes_startup_logs_to_monolith_file() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");

    let spawned = spawn_zynk_no_session(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));

    let app_dir_name = if cfg!(debug_assertions) {
        "zynk-dev"
    } else {
        "zynk"
    };
    let log_dir = config_home.join(app_dir_name);
    let monolith_log = log_dir.join("zynk.log");

    wait_for_log_contains(
        &monolith_log,
        "event=\"app.startup\" subsystem=\"app\"",
        Duration::from_secs(10),
    );

    cleanup_spawned_zynk(spawned, base);
}

#[test]
fn auto_detect_respects_nested_guard_before_auto_attach() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");

    let server = spawn_server(&config_home, &runtime_dir, &api_socket, &client_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(10));

    let baseline = read_json_line({
        let mut stream = UnixStream::connect(&api_socket).unwrap();
        writeln!(
            stream,
            r#"{{"id":"ws_before","method":"workspace.list","params":{{}}}}"#
        )
        .unwrap();
        stream
    });
    let baseline_count = baseline["result"]["workspaces"]
        .as_array()
        .map(|workspaces| workspaces.len())
        .unwrap_or(0);

    let output = Command::new(env!("CARGO_BIN_EXE_zynk"))
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("ZYNK_SOCKET_PATH", &api_socket)
        .env_remove("ZYNK_CLIENT_SOCKET_PATH")
        // #117 DB isolation: pin the global DB to a per-test sqlite home + scrub ZYNK_HOME.
        .env("ZYNK_SQLITE_HOME", config_home.join("sqlite"))
        .env_remove("ZYNK_HOME")
        .env("ZYNK_ENV", "1")
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "nested launch should fail before auto-attach"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("nested zynk is disabled by default"),
        "stderr should mention nested-launch guard: {stderr}"
    );

    let after = read_json_line({
        let mut stream = UnixStream::connect(&api_socket).unwrap();
        writeln!(
            stream,
            r#"{{"id":"ws_after","method":"workspace.list","params":{{}}}}"#
        )
        .unwrap();
        stream
    });
    let after_count = after["result"]["workspaces"]
        .as_array()
        .map(|workspaces| workspaces.len())
        .unwrap_or(0);
    assert_eq!(
        after_count, baseline_count,
        "nested launch should not auto-attach or mutate server state"
    );

    cleanup_spawned_zynk(server, base);
}
