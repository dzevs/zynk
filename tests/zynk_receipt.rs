// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
//! zynk fork (ADR 0002) M3a integration tests: the native receipt feature
//! (`zynk.message_received`) records an authoritative "received" delivery event
//! against a previously-submitted message, both over the raw socket and via the
//! `zynk zynk message-received` CLI shim, with HONEST receipt semantics.
//!
//! These run against an ISOLATED dev server spawned under `/tmp` with an
//! isolated `XDG_CONFIG_HOME`/`XDG_RUNTIME_DIR`/`ZYNK_SOCKET_PATH`; they never
//! touch the live zynk runtime. The CLI binary (still named `zynk`) is driven
//! as a subprocess so the assertions observe the real stdout + exit code.

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde_json::Value;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, Row, SqliteConnection};
use support::{
    cleanup_test_base, register_runtime_dir, register_spawned_zynk_pid,
    unregister_spawned_zynk_pid, wait_for_socket,
};

// Serialize the whole suite: each test spawns its own server, but they share the
// global PID/runtime registries and process-wide env scrubbing.
fn test_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn unique_base() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    support::test_root().join(format!("zynk-receipt-test-{}-{nanos}", std::process::id()))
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
                if self.child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            unregister_spawned_zynk_pid(Some(pid));
        }
    }
}

/// A fully-isolated server + its runtime paths. Dropping it (via `cleanup`)
/// kills the server and removes the base dir.
struct Fixture {
    base: PathBuf,
    config_home: PathBuf,
    runtime_dir: PathBuf,
    socket_path: PathBuf,
    sqlite_home: PathBuf,
    server: Option<SpawnedZynk>,
}

impl Fixture {
    fn cleanup(mut self) {
        if let Some(server) = self.server.take() {
            drop(server);
        }
        cleanup_test_base(&self.base);
    }
}

fn app_dir() -> &'static str {
    if cfg!(debug_assertions) {
        "zynk-dev"
    } else {
        "zynk"
    }
}

/// Whether the spawned server enables the ADR 0014 debug seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerTrust {
    /// Treat every accepted connection as the target pane's own child. The test
    /// harness process is outside every pane, so the many tests here that report
    /// identity directly over the socket need this to reach the behaviour they
    /// are actually about.
    PaneChild,
    /// No seam: the pane-tree binding is enforced exactly as it is in a release
    /// build. The ADR 0014 tests use this, and only this.
    Real,
}

/// A fixture whose server trusts the harness as the pane's own child (see
/// `PeerTrust::PaneChild`). Every pre-ADR-0014 test in this file uses it.
fn spawn_fixture() -> Fixture {
    spawn_fixture_with_peer_trust(PeerTrust::PaneChild)
}

/// A fixture whose server enforces the real ADR 0014 pane-tree binding.
fn spawn_untrusted_fixture() -> Fixture {
    spawn_fixture_with_peer_trust(PeerTrust::Real)
}

fn spawn_fixture_with_peer_trust(trust: PeerTrust) -> Fixture {
    spawn_fixture_with_session(trust, None)
}

fn spawn_fixture_with_session(trust: PeerTrust, session: Option<&Value>) -> Fixture {
    spawn_fixture_with_session_and_env(trust, session, &[])
}

fn spawn_fixture_with_session_and_env(
    trust: PeerTrust,
    session: Option<&Value>,
    extra_env: &[(&str, &str)],
) -> Fixture {
    let base = unique_base();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = base.join("api.sock");
    let sqlite_home = base.join("sqlite");

    fs::create_dir_all(config_home.join(app_dir())).unwrap();
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&sqlite_home).unwrap();
    register_runtime_dir(&runtime_dir);
    fs::write(
        config_home.join(app_dir()).join("config.toml"),
        "onboarding = false\n",
    )
    .unwrap();
    if let Some(session) = session {
        fs::write(
            config_home.join(app_dir()).join("session.json"),
            serde_json::to_vec(session).unwrap(),
        )
        .unwrap();
    }

    let server = if extra_env.is_empty() {
        spawn_server_process(
            &config_home,
            &runtime_dir,
            &socket_path,
            &sqlite_home,
            trust,
        )
    } else {
        spawn_server_process_with_env(
            &config_home,
            &runtime_dir,
            &socket_path,
            &sqlite_home,
            trust,
            extra_env,
        )
    };

    Fixture {
        base,
        config_home,
        runtime_dir,
        socket_path,
        sqlite_home,
        server: Some(server),
    }
}

fn spawn_server_process(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
    sqlite_home: &Path,
    trust: PeerTrust,
) -> SpawnedZynk {
    spawn_server_process_with_env(
        config_home,
        runtime_dir,
        socket_path,
        sqlite_home,
        trust,
        &[],
    )
}

fn spawn_server_process_with_env(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
    sqlite_home: &Path,
    trust: PeerTrust,
    extra_env: &[(&str, &str)],
) -> SpawnedZynk {
    spawn_server_process_image(
        config_home,
        runtime_dir,
        socket_path,
        sqlite_home,
        trust,
        extra_env,
        Path::new(env!("CARGO_BIN_EXE_zynk")),
    )
}

fn spawn_server_process_image(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
    sqlite_home: &Path,
    trust: PeerTrust,
    extra_env: &[(&str, &str)],
    image: &Path,
) -> SpawnedZynk {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new(image);
    cmd.arg("server");
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("ZYNK_SOCKET_PATH", socket_path);
    cmd.env("ZYNK_SQLITE_HOME", sqlite_home);
    cmd.env_remove("ZYNK_HOME");
    cmd.env_remove("ZYNK_CLIENT_SOCKET_PATH");
    cmd.env("SHELL", "/bin/sh");
    cmd.env_remove("ZYNK_ENV");
    cmd.env_remove("ZYNK_PANE_ID");
    match trust {
        // ADR 0014 debug seam, compiled only under `#[cfg(debug_assertions)]`.
        PeerTrust::PaneChild => cmd.env("ZYNK_TEST_TRUST_PEER_PID", "pane-child"),
        PeerTrust::Real => cmd.env_remove("ZYNK_TEST_TRUST_PEER_PID"),
    }

    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_zynk_pid(child.process_id());
    drop(pair.slave);

    let server = SpawnedZynk {
        _master: pair.master,
        child,
    };

    wait_for_socket(socket_path, Duration::from_secs(10));
    // Binding the Unix socket precedes bounded Mach setup. Ping observes the
    // published API readiness (including an explicitly degraded authority).
    let ping = send_json(
        socket_path,
        r#"{"id":"fixture-ready","method":"ping","params":{}}"#,
    );
    assert!(ping.get("error").is_none(), "{ping}");
    server
}

fn send_json(socket_path: &Path, request: &str) -> Value {
    let mut stream = UnixStream::connect(socket_path).expect("connect API socket");
    writeln!(stream, "{request}").unwrap();
    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    reader.read_line(&mut response).unwrap();
    serde_json::from_str(&response).expect("response is valid JSON")
}

/// Create a workspace + focused root pane, returning the root pane id.
fn create_root_pane(socket_path: &Path, label: &str) -> String {
    let response = send_json(
        socket_path,
        &format!(
            "{{\"id\":\"ws\",\"method\":\"workspace.create\",\"params\":{{\"label\":\"{label}\",\"focus\":true}}}}"
        ),
    );
    assert!(
        response.get("error").is_none(),
        "workspace.create: {response}"
    );
    let pane = response
        .pointer("/result/root_pane/pane_id")
        .and_then(Value::as_str)
        .expect("root pane id")
        .to_string();
    support::pane_authority::prepare_for_agent(socket_path, env!("CARGO_BIN_EXE_zynk"), &pane);
    pane
}

/// Register a pane as an agent terminal under `label` so `agent.get`/`AgentGet`
/// resolves it (sets the hook authority → `is_agent_terminal()` is true).
fn report_agent(socket_path: &Path, pane_id: &str, label: &str) {
    let response = bound_request(
        socket_path,
        pane_id,
        &format!(
            "{{\"id\":\"report\",\"method\":\"pane.report_agent\",\"params\":{{\"pane_id\":\"{pane_id}\",\"source\":\"hook\",\"agent\":\"{label}\",\"state\":\"idle\"}}}}"
        ),
    );
    assert!(
        response.get("error").is_none(),
        "pane.report_agent: {response}"
    );
}

/// State-only report (hook authority for `agent`, no session).
fn report_state(socket_path: &Path, pane_id: &str, source: &str, agent: &str) {
    let response = bound_request(
        socket_path,
        pane_id,
        &format!(
            "{{\"id\":\"state\",\"method\":\"pane.report_agent\",\"params\":{{\"pane_id\":\"{pane_id}\",\"source\":\"{source}\",\"agent\":\"{agent}\",\"state\":\"idle\"}}}}"
        ),
    );
    assert!(
        response.get("error").is_none(),
        "pane.report_agent: {response}"
    );
}

/// Session-only report (`pane.report_agent_session`): persists a session for `agent`.
fn report_session(socket_path: &Path, pane_id: &str, source: &str, agent: &str, session: &str) {
    let response = bound_request(
        socket_path,
        pane_id,
        &format!(
            "{{\"id\":\"sess\",\"method\":\"pane.report_agent_session\",\"params\":{{\"pane_id\":\"{pane_id}\",\"source\":\"{source}\",\"agent\":\"{agent}\",\"agent_session_id\":\"{session}\"}}}}"
        ),
    );
    assert!(
        response.get("error").is_none(),
        "pane.report_agent_session: {response}"
    );
}

/// Report a `pi` agent via `pane.report_agent` WITH a session ref (the production
/// path: the pi asset reports state + `agent_session_id`). Because `pi` is NOT
/// reserved-native, a stateful report routes to `set_hook_authority_with_session_ref`,
/// so the pane BOTH surfaces `agent_session.agent == "pi"` (the send-side header gate)
/// AND has hook authority (the receipt-side identity gate). (`pane.report_agent_session`
/// alone would set a persisted session only — no hook authority — so its receipt would
/// be rejected.) Verified via `pane.get`.
fn report_pi_agent_session(socket_path: &Path, pane_id: &str, session_id: &str) {
    let response = bound_request(
        socket_path,
        pane_id,
        &format!(
            "{{\"id\":\"sess\",\"method\":\"pane.report_agent\",\"params\":{{\"pane_id\":\"{pane_id}\",\"source\":\"zynk:pi\",\"agent\":\"pi\",\"state\":\"idle\",\"agent_session_id\":\"{session_id}\"}}}}"
        ),
    );
    assert!(
        response.get("error").is_none(),
        "pane.report_agent_session: {response}"
    );
    let got = send_json(
        socket_path,
        &format!(
            "{{\"id\":\"get\",\"method\":\"pane.get\",\"params\":{{\"pane_id\":\"{pane_id}\"}}}}"
        ),
    );
    assert_eq!(
        got.pointer("/result/pane/agent_session/agent")
            .and_then(Value::as_str),
        Some("pi"),
        "pane.get must surface agent_session.agent == pi (got {got})"
    );
}

fn pane_recent_text(socket_path: &Path, pane_id: &str) -> String {
    let response = send_json(
        socket_path,
        &format!(
            "{{\"id\":\"read\",\"method\":\"pane.read\",\"params\":{{\"pane_id\":\"{pane_id}\",\"source\":\"recent\",\"lines\":50}}}}"
        ),
    );
    response
        .pointer("/result/read/text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Turn a freshly-created shell pane into a PASSIVE reader (`cat`) before it is reported as an agent
/// target. A plain shell EXECUTES the injected multi-line message: its `command not found` errors are
/// written while the tty is still echoing the paste, and the two streams interleave at byte level, so an
/// asserted substring (the body, a header line) may never be contiguous in the rendered pane — hosted
/// Ubuntu CI rendered the body as `h` / `ello there`. With echo off, `cat` writes each delivered line
/// verbatim and in order, which still exercises real dispatch into an agent-target PTY.
fn start_passive_cat(fixture: &Fixture, pane: &str) {
    support::pane_authority::prepare_for_agent(
        &fixture.socket_path,
        env!("CARGO_BIN_EXE_zynk"),
        pane,
    );
    // The ready marker is shell-quote-split so the ECHOED command line does not contain it verbatim —
    // only the `printf` output (emitted just before `exec cat`) does.
    run_in_pane_until_ready(
        fixture,
        pane,
        "passive cat",
        "stty -echo 2>/dev/null; printf '__zynk''_cat_ready__\\n'; exec cat",
        "__zynk_cat_ready__",
    );
}

/// Send `command` into a freshly created shell pane and wait until the shell has actually RUN it,
/// proven by `marker` appearing in the pane text.
///
/// WHY a marker rather than the `pane run` exit code: `pane run` reports success as soon as the bytes
/// are written to the pane PTY, which can be before that pane's shell has finished starting. A shell
/// still initializing its line editor discards whatever is already queued on the tty (the editor's
/// `tcsetattr` flushes pending input), so an early `pane run` can vanish leaving an `ok` result and a
/// `submitted` delivery event behind while the command never runs at all. Every command passed here
/// therefore `printf`s `marker` immediately before it starts its long-running process: the marker in the
/// pane text is proof the shell both consumed and ran the line. A window without it means the input was
/// dropped, and the only cure is to send it again — no later wait recovers a command the tty threw away.
///
/// The resend is safe. `marker` stays in the pane text, so a first send that merely landed late is
/// picked up by the next wait; and a resend into an already-started reader costs one echoed line,
/// which cannot fake readiness because the command spells the marker quote-split.
fn run_in_pane_until_ready(fixture: &Fixture, pane: &str, what: &str, command: &str, marker: &str) {
    const ATTEMPTS: usize = 3;
    for attempt in 1..=ATTEMPTS {
        // Resends lead with a newline so a partial line left behind by a half-delivered send is
        // submitted on its own instead of being glued to the front of this command.
        let text = if attempt == 1 {
            command.to_string()
        } else {
            format!("\n{command}")
        };
        let out = run_cli(fixture, None, &["pane", "run", pane, "--", text.as_str()]);
        assert_eq!(
            out.code, 0,
            "{what}: `pane run` failed on attempt {attempt}: stderr={}",
            out.stderr
        );
        if wait_for_pane_text(&fixture.socket_path, pane, marker, Duration::from_secs(10)) {
            return;
        }
    }
    panic!(
        "{what}: the pane shell never ran the command — ready marker {marker} absent after {ATTEMPTS} sends; pane text: {:?}",
        pane_recent_text(&fixture.socket_path, pane)
    );
}

fn wait_for_pane_text(socket_path: &Path, pane_id: &str, needle: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pane_recent_text(socket_path, pane_id).contains(needle) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    false
}

struct CliOutput {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Drive the `zynk` CLI binary against this fixture's isolated socket. When
/// `zynk_pane_id` is `Some`, set `ZYNK_PANE_ID`; when `None`, remove it.
fn run_cli(fixture: &Fixture, zynk_pane_id: Option<&str>, args: &[&str]) -> CliOutput {
    if cfg!(target_os = "macos") && args.get(1) == Some(&"message-received") {
        let pane = args
            .windows(2)
            .find(|pair| pair[0] == "--pane-id")
            .expect("receipt caller")[1];
        let output = support::pane_authority::cli_from_pane(
            &fixture.socket_path,
            env!("CARGO_BIN_EXE_zynk"),
            pane,
            args,
        );
        return CliOutput {
            code: output.code,
            stdout: output.stdout,
            stderr: output.stderr,
        };
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_zynk"));
    support::scrub_pane_injected_env(&mut command);
    command.args(args);
    command.env("XDG_CONFIG_HOME", &fixture.config_home);
    command.env("XDG_RUNTIME_DIR", &fixture.runtime_dir);
    command.env("ZYNK_SOCKET_PATH", &fixture.socket_path);
    command.env("ZYNK_SQLITE_HOME", &fixture.sqlite_home);
    command.env_remove("ZYNK_HOME");
    command.env_remove("ZYNK_CLIENT_SOCKET_PATH");
    command.env_remove("ZYNK_ENV");
    match zynk_pane_id {
        Some(id) => {
            command.env("ZYNK_PANE_ID", id);
        }
        None => {
            command.env_remove("ZYNK_PANE_ID");
        }
    }
    let output = command.output().expect("run zynk CLI");
    CliOutput {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    }
}

#[cfg(target_os = "macos")]
fn stop_darwin_fixture_server(fixture: &mut Fixture) {
    let directory = darwin_authority_directory(fixture);
    let output = run_cli(fixture, None, &["server", "stop"]);
    assert_eq!(output.code, 0, "{}", output.stderr);
    let server = fixture.server.as_mut().unwrap();
    // Darwin can wait for pending outer-PTY output while exiting.
    let fd = server._master.as_raw_fd().unwrap();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(flags >= 0);
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0
    );
    let mut reader = server._master.try_clone_reader().unwrap();
    let mut drained = 0;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let child_exited = server.child.try_wait().unwrap().is_some();
        if child_exited && darwin_namespace_is_released(&directory) {
            break;
        }
        let mut bytes = [0; 4096];
        loop {
            match std::io::Read::read(&mut reader, &mut bytes) {
                Ok(0) => break,
                Ok(count) => drained += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fixture PTY drain failed: {error}"),
            }
        }
        if Instant::now() >= deadline {
            let pid = server.child.process_id().unwrap().to_string();
            let stack = fixture.base.join("stop-stack.txt");
            let sampled = Command::new("/usr/bin/sample")
                .args([pid.as_str(), "1", "1", "-file"])
                .arg(&stack)
                .output()
                .unwrap();
            let state = Command::new("/bin/ps")
                .args(["-p", &pid, "-o", "pid,ppid,stat,etime,command"])
                .output()
                .unwrap();
            panic!(
                "owned Darwin server did not stop; drained={drained} stack={} sample_status={} state={}\n{}",
                stack.display(),
                sampled.status,
                String::from_utf8_lossy(&state.stdout),
                fs::read_to_string(&stack).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    fixture.server.take();
}

#[cfg(target_os = "macos")]
fn darwin_namespace_is_released(directory: &Path) -> bool {
    use std::os::{fd::AsRawFd as _, unix::fs::OpenOptionsExt as _};
    if directory.join("owner.json").try_exists().unwrap() {
        return false;
    }
    // A new open description must acquire the lock, not inherit the old OFD.
    let probe = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("lock"))
        .unwrap();
    if unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        assert_eq!(unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_UN) }, 0);
        true
    } else {
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );
        false
    }
}

#[cfg(target_os = "macos")]
fn darwin_authority_directory(fixture: &Fixture) -> PathBuf {
    let paths: Vec<_> = fs::read_dir(&fixture.base)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".zynk-authority-")
        })
        .map(|entry| entry.path())
        .collect();
    assert_eq!(paths.len(), 1);
    paths[0].clone()
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_pane_input_current_updates_only_its_canonical_pane() {
    use std::io::Read as _;
    let _lock = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "current-input");
    let split = send_json(
        &fixture.socket_path,
        &serde_json::json!({
            "id":"input-other", "method":"pane.split", "params":{
                "target_pane_id":pane, "direction":"right", "focus":false
            }
        })
        .to_string(),
    );
    let other = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (workspace, number) = pane.rsplit_once(":p").unwrap();
    let alias = format!("{workspace}-{number}");
    assert_ne!(alias, pane);
    let binary = env!("CARGO_BIN_EXE_zynk").replace('\'', "'\\''");
    let status = run_in_pane_for_status(
        &fixture,
        &pane,
        "authenticated current input",
        &format!("ZYNK_PANE_ID='{alias}' '{binary}' pane input --current --right-click pane"),
    );
    assert_eq!(status, 0);

    // Observe the input policy through existing pane.read, not a new API field.
    let release = fixture.base.join("release-mouse");
    struct Release(PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, b"release");
        }
    }
    let release_on_drop = Release(release.clone());
    let capture = fixture.base.join("capture-mouse.py");
    fs::write(
        &capture,
        r#"import os, select, sys, termios, tty
from pathlib import Path
release = Path(sys.argv[1])
original = termios.tcgetattr(0)
try:
    tty.setraw(0)
    print('\x1b[?1002h\x1b[?1006hM0B_MOUSE_READY\r', flush=True)
    while not release.exists() and release.parent.exists():
        if select.select([0], [], [], 0.02)[0]:
            data = os.read(0, 1024)
            if not data: break
            print('M0B_MOUSE_' + data.hex() + '\r', flush=True)
finally:
    termios.tcsetattr(0, termios.TCSANOW, original)
"#,
    )
    .unwrap();
    for target in [&pane, &other] {
        run_in_pane_until_ready(
            &fixture,
            target,
            "mouse observer",
            &format!("python3 '{}' '{}'", capture.display(), release.display()),
            "M0B_MOUSE_READY",
        );
    }
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_zynk"));
    command.arg("client");
    command.env("TERM", "xterm-256color");
    command.env("ZYNK_DISABLE_SOUND", "1");
    command.env("XDG_CONFIG_HOME", &fixture.config_home);
    command.env("XDG_RUNTIME_DIR", &fixture.runtime_dir);
    command.env("ZYNK_SOCKET_PATH", &fixture.socket_path);
    command.env("ZYNK_SQLITE_HOME", &fixture.sqlite_home);
    command.env_remove("ZYNK_CLIENT_SOCKET_PATH");
    command.env_remove("ZYNK_HOME");
    command.env_remove("ZYNK_ENV");
    command.env_remove("ZYNK_PANE_ID");
    let child = pair.slave.spawn_command(command).unwrap();
    register_spawned_zynk_pid(child.process_id());
    drop(pair.slave);
    let client = SpawnedZynk {
        _master: pair.master,
        child,
    };
    let fd = client._master.as_raw_fd().unwrap();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(flags >= 0);
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0
    );
    let mut reader = client._master.try_clone_reader().unwrap();
    let mut writer = client._master.take_writer().unwrap();
    let mut drain = || {
        let mut bytes = [0; 8192];
        loop {
            match reader.read(&mut bytes) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => panic!("client PTY drain: {error}"),
            }
        }
    };
    let log = fixture.config_home.join(app_dir()).join("zynk-server.log");
    let deadline = Instant::now() + Duration::from_secs(8);
    while !fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("client connected")
    {
        drain();
        assert!(Instant::now() < deadline, "client did not attach");
        std::thread::sleep(Duration::from_millis(20));
    }
    let layout = send_json(
        &fixture.socket_path,
        &serde_json::json!({
            "id":"input-layout", "method":"pane.layout", "params":{"pane_id":pane}
        })
        .to_string(),
    );
    let position = |target: &str| {
        let entry = layout["result"]["layout"]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["pane_id"] == target)
            .unwrap();
        (
            entry["rect"]["x"].as_u64().unwrap() + 4,
            entry["rect"]["y"].as_u64().unwrap() + 4,
        )
    };
    let (x, y) = position(&pane);
    write!(writer, "\x1b[<2;{x};{y}M\x1b[<2;{x};{y}m").unwrap();
    writer.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        drain();
        let text = pane_recent_text(&fixture.socket_path, &pane);
        if text.contains("M0B_MOUSE_1b5b3c32") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "right-click did not reach canonical pane: {text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let (x, y) = position(&other);
    write!(writer, "\x1b[<2;{x};{y}M\x1b[<2;{x};{y}m").unwrap();
    writer.flush().unwrap();
    drain();
    // Escape dismisses that pane's menu; a left-click provides a positive
    // input-processing barrier before checking the right-click negative.
    write!(writer, "\x1b\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").unwrap();
    writer.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        drain();
        let text = pane_recent_text(&fixture.socket_path, &other);
        assert!(
            !text.contains("M0B_MOUSE_1b5b3c32"),
            "other pane was changed: {text}"
        );
        if text.contains("M0B_MOUSE_1b5b3c30") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "other pane input barrier not reached: {text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(release_on_drop);
    drop(writer);
    drop(reader);
    drop(client);
    stop_darwin_fixture_server(&mut fixture);
    fixture.cleanup();
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_mach_authority_is_ready_after_immediate_orderly_restart() {
    let _lock = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "predecessor-teardown");
    // Exercise the current owner after the original Child has handed off,
    // matching the lease lifetime that caused the native stop.
    let handoff = send_json(
        &fixture.socket_path,
        r#"{"id":"restart-handoff","method":"server.live_handoff","params":{}}"#,
    );
    assert!(handoff.get("error").is_none(), "{handoff}");
    // Keep the real pane in orderly teardown after its server releases the sockets.
    run_in_pane_until_ready(
        &fixture,
        &pane,
        "predecessor ignores graceful signals",
        "trap '' HUP TERM; printf 'M0B_RESTART_%s\\n' ARMED; /bin/sleep 30",
        "M0B_RESTART_ARMED",
    );
    let stopped = run_cli(&fixture, None, &["server", "stop"]);
    assert_eq!(stopped.code, 0, "{}", stopped.stderr);
    let predecessor = fixture.server.take().unwrap();
    // Deliberately no descriptor/lease/process wait before this fresh start.
    fixture.server = Some(spawn_server_process(
        &fixture.config_home,
        &fixture.runtime_dir,
        &fixture.socket_path,
        &fixture.sqlite_home,
        PeerTrust::Real,
    ));
    let ping = send_json(
        &fixture.socket_path,
        r#"{"id":"immediate-restart","method":"ping","params":{}}"#,
    );
    let ready = ping["result"]["capabilities"]["pane_authority"]["state"] == "ready";
    let pane = create_root_pane(&fixture.socket_path, "fresh-authority");
    let status = run_in_pane_for_status(
        &fixture,
        &pane,
        "fresh owner report-agent",
        &in_pane_report_command(&pane, "zynk:custom", "restart-agent", None),
    );
    let info = pane_get(&fixture.socket_path, &pane);
    stop_darwin_fixture_server(&mut fixture);
    drop(predecessor);
    fixture.cleanup();
    assert!(
        ready,
        "fresh authority unavailable after orderly stop: {ping}"
    );
    assert_eq!(status, 0, "{info}");
    assert_eq!(info["result"]["pane"]["agent"], "restart-agent", "{info}");
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_mach_authority_registers_existing_owner_and_keeps_unix_refused() {
    let _lock = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    let ping = send_json(
        &fixture.socket_path,
        r#"{"id":"m0b-ping","method":"ping","params":{}}"#,
    );
    assert_eq!(
        ping["result"]["capabilities"]["pane_authority"]["state"], "ready",
        "{ping}"
    );
    let pane = create_root_pane(&fixture.socket_path, "m0b-authority");
    let refusal = send_json(
        &fixture.socket_path,
        &serde_json::json!({
            "id":"unix-refusal", "method":"pane.report_agent", "params":{
                "pane_id":pane, "source":"zynk:custom", "agent":"custom-agent", "state":"working"
            }
        })
        .to_string(),
    );
    assert_eq!(refusal["error"]["code"], "caller_outside_pane");
    let binary = env!("CARGO_BIN_EXE_zynk").replace('\'', "'\\''");
    let command = format!(
        "'{binary}' pane report-agent '{pane}' --source zynk:custom --agent custom-agent --state working && printf 'M0B_MACH_%s\\n' READY"
    );
    run_in_pane_until_ready(&fixture, &pane, "Mach report", &command, "M0B_MACH_READY");
    let info = send_json(
        &fixture.socket_path,
        &serde_json::json!({
            "id":"m0b-info", "method":"pane.get", "params":{"pane_id":pane}
        })
        .to_string(),
    );
    assert_eq!(info["result"]["pane"]["agent"], "custom-agent", "{info}");
    let directory = darwin_authority_directory(&fixture);
    let record: Value =
        serde_json::from_slice(&fs::read(directory.join("owner.json")).unwrap()).unwrap();
    assert_eq!(
        record["owner"][5].as_u64(),
        fixture
            .server
            .as_ref()
            .unwrap()
            .child
            .process_id()
            .map(u64::from)
    );
    stop_darwin_fixture_server(&mut fixture);
    assert!(
        !directory.join("owner.json").exists(),
        "normal stop left an ownership record"
    );
    fixture.cleanup();
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_mach_authority_helper_preserves_large_current_response() {
    let _lock = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "m0b-large");
    let label = "l".repeat(600 * 1024);
    let agent = "a".repeat(600 * 1024);
    let renamed = send_json(
        &fixture.socket_path,
        &serde_json::json!({
            "id":"rename", "method":"pane.rename", "params":{"pane_id":pane,"label":label}
        })
        .to_string(),
    );
    assert!(renamed.get("error").is_none());
    let report = serde_json::json!({"id":"large-report","method":"pane.report_agent","params":{
        "pane_id":pane,"source":"zynk:custom","agent":agent,"state":"working"
    }})
    .to_string();
    assert!(report.len() < 1024 * 1024);
    fs::write(fixture.base.join("report.json"), report).unwrap();
    fs::write(
        fixture.base.join("current.json"),
        serde_json::json!({
            "id":"large-current","method":"pane.current","params":{"caller_pane_id":pane}
        })
        .to_string(),
    )
    .unwrap();
    let binary = env!("CARGO_BIN_EXE_zynk").replace('\'', "'\\''");
    let base = fixture.base.to_str().unwrap().replace('\'', "'\\''");
    let command = format!(
        "'{binary}' __authority-call < '{base}/report.json' > '{base}/report.out'; printf '%s\\n' $? > '{base}/report.exit'; '{binary}' __authority-call < '{base}/current.json' > '{base}/current.out'; printf '%s\\n' $? > '{base}/current.exit'; printf 'M0B_LARGE_%s\\n' READY"
    );
    run_in_pane_until_ready(
        &fixture,
        &pane,
        "large Mach reply",
        &command,
        "M0B_LARGE_READY",
    );
    for name in ["report", "current"] {
        assert_eq!(
            fs::read_to_string(fixture.base.join(format!("{name}.exit")))
                .unwrap()
                .trim(),
            "0",
            "{name}"
        );
    }
    let reported: Value =
        serde_json::from_slice(&fs::read(fixture.base.join("report.out")).unwrap()).unwrap();
    assert_eq!(reported["result"]["type"], "ok");
    let bytes = fs::read(fixture.base.join("current.out")).unwrap();
    assert!(bytes.len() > 1024 * 1024 && bytes.len() < 8 * 1024 * 1024);
    let current: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        current["result"]["pane"]["label"].as_str(),
        Some(label.as_str())
    );
    assert_eq!(
        current["result"]["pane"]["agent"].as_str(),
        Some(agent.as_str())
    );
    stop_darwin_fixture_server(&mut fixture);
    fixture.cleanup();
}

#[test]
fn current_reply_budget_is_mach_only_without_truncation_or_fallback() {
    let _lock = test_lock();
    // A valid, owned persisted label need not fit an individual API request.
    let label = "x".repeat(8 * 1024 * 1024 + 1);
    let session = serde_json::json!({
        "version":2, "workspaces":[{"custom_name":"reply-budget", "layout":{"Pane":0},
            "panes":{"0":{"cwd":support::test_root(), "label":label}}, "zoomed":false, "focused":0, "root_pane":0}],
        "active":0, "selected":0
    });
    let fixture = spawn_fixture_with_session(PeerTrust::PaneChild, Some(&session));
    let ordinary = send_json(
        &fixture.socket_path,
        r#"{"id":"current","method":"pane.current","params":{}}"#,
    );
    let pane = ordinary["result"]["pane"]["pane_id"].as_str().unwrap();
    assert_eq!(
        ordinary["result"]["pane"]["label"].as_str().map(str::len),
        Some(label.len())
    );
    assert!(ordinary["result"]["pane"]["label"].as_str() == Some(label.as_str()));
    support::pane_authority::prepare_for_agent(
        &fixture.socket_path,
        env!("CARGO_BIN_EXE_zynk"),
        pane,
    );
    let request = serde_json::json!({"id":"current", "method":"pane.current", "params":{"caller_pane_id":pane}}).to_string();
    let response = bound_request(&fixture.socket_path, pane, &request);
    if cfg!(target_os = "macos") {
        assert_eq!(response["error"]["code"], "response_too_large");
        assert!(response.get("result").is_none());
        assert_eq!(response["error"]["context"]["limit_bytes"], 8 * 1024 * 1024);
        assert!(
            response["error"]["context"]["actual_bytes"]
                .as_u64()
                .unwrap()
                > 8 * 1024 * 1024
        );
        // Raw Unix cannot be an authority fallback, even for this oversized view.
        let raw = send_json(&fixture.socket_path, &request);
        assert_eq!(raw["error"]["code"], "caller_outside_pane");
    } else {
        assert!(response.get("error").is_none());
        assert!(response["result"]["pane"]["label"].as_str() == Some(label.as_str()));
        assert!(serde_json::to_vec(&response).unwrap().len() > 8 * 1024 * 1024);
    }
    let after = send_json(
        &fixture.socket_path,
        r#"{"id":"current","method":"pane.current","params":{}}"#,
    );
    assert!(after["result"]["pane"]["label"].as_str() == Some(label.as_str()));
    fixture.cleanup();
}

#[test]
fn caller_bound_mutation_replies_fit_valid_large_request_ids() {
    let _lock = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "mutation-budgets");
    let id = "\0".repeat(128 * 1024);
    let requests = [
        serde_json::json!({"id":id, "method":"pane.report_agent", "params":{"pane_id":pane,"source":"zynk:pi","agent":"pi","state":"idle","agent_session_id":"budget-session"}}),
        serde_json::json!({"id":id, "method":"pane.report_agent_session", "params":{"pane_id":pane,"source":"zynk:pi","agent":"pi","agent_session_id":"budget-session"}}),
        serde_json::json!({"id":id, "method":"pane.input.set", "params":{"pane_id":pane,"right_click":"pane"}}),
    ];
    for request in requests {
        let bytes = serde_json::to_string(&request).unwrap();
        assert!(bytes.len() < 1024 * 1024);
        let response = bound_request(&fixture.socket_path, &pane, &bytes);
        assert!(
            response.get("error").is_none(),
            "{} failed",
            request["method"]
        );
        assert!(response["id"].as_str() == Some(id.as_str()));
        assert_eq!(response["result"]["type"], "ok");
        assert!(serde_json::to_vec(&response).unwrap().len() < 8 * 1024 * 1024);
    }
    let out = run_cli(&fixture, None, &["send", &pane, "--", "budget receipt"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let sent = parse_outcome(&out);
    let message_id = sent["message_id"].as_str().unwrap();
    let mut request: Value = serde_json::from_str(&receipt_request(&sent, &pane)).unwrap();
    request["id"] = Value::String(id.clone());
    let bytes = serde_json::to_string(&request).unwrap();
    assert!(bytes.len() < 1024 * 1024);
    let response = bound_request(&fixture.socket_path, &pane, &bytes);
    assert!(response.get("error").is_none());
    assert!(response["id"].as_str() == Some(id.as_str()));
    assert_eq!(response["result"]["receipt_status"], "received");
    assert!(serde_json::to_vec(&response).unwrap().len() < 8 * 1024 * 1024);
    assert_eq!(latest_event(&fixture, message_id).0, "received");
    fixture.cleanup();
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_assets_find_path_helper_after_image_path_is_removed() {
    use std::os::unix::fs::PermissionsExt as _;
    let _guard = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    let bin = fixture.base.join("path-bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_zynk"), bin.join("zynk")).unwrap();
    let removed = fixture.base.join("removed-zynk");
    fs::write(&removed, b"not the helper").unwrap();
    fs::set_permissions(&removed, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&removed).unwrap();
    let mut failures = Vec::new();
    for agent in ["claude", "pi"] {
        let pane = create_root_pane(&fixture.socket_path, agent);
        support::pane_authority::prepare_integration_driver(
            &fixture.socket_path,
            env!("CARGO_BIN_EXE_zynk"),
            &pane,
        );
        let session = format!("fallback-{agent}");
        let asset = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/integration/assets")
            .join(agent)
            .join(if agent == "pi" {
                "zynk-agent-state.ts"
            } else {
                "zynk-agent-state.sh"
            });
        let output = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            &pane,
            "python3",
            r#"import json, os, subprocess, sys
asset, agent, session, removed, bin = sys.argv[1:]
env = dict(os.environ, ZYNK_BIN_PATH=removed, PATH=bin + os.pathsep + os.environ['PATH'])
if agent == 'claude':
    args = ['/bin/sh', asset, 'session']
    data = json.dumps({'hook_event_name':'SessionStart', 'session_id':session}).encode()
else:
    host = '''const [asset, session] = process.argv.slice(1);
const mod = await import(asset);
const handlers = new Map();
mod.default({on(name, handler) {handlers.set(name, handler);}, events:{on(){}}});
const ctx = {hasUI:true, mode:'tui', isIdle:()=>false,
  sessionManager:{getSessionId:()=>session, getSessionFile:()=>undefined}};
await handlers.get('session_start')({reason:'new'}, ctx);
await handlers.get('agent_start')({}, ctx);
'''
    args, data = ['bun', '-e', host, asset, session], b''
result = subprocess.run(args, input=data, capture_output=True, env=env, timeout=5)
sys.stdout.buffer.write(result.stdout)
sys.stderr.buffer.write(result.stderr)
raise SystemExit(result.returncode)
"#,
            &[
                asset.to_str().unwrap(),
                agent,
                &session,
                removed.to_str().unwrap(),
                bin.to_str().unwrap(),
            ],
        );
        let state = pane_get(&fixture.socket_path, &pane);
        if output.code != 0 || state["result"]["pane"]["agent_session"]["value"] != session {
            failures.push(format!(
                "{agent}: exit={} stdout={} stderr={} state={state}",
                output.code, output.stdout, output.stderr
            ));
        }
    }
    stop_darwin_fixture_server(&mut fixture);
    fixture.cleanup();
    assert!(
        failures.is_empty(),
        "removed helper path:\n{}",
        failures.join("\n")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_shipped_assets_use_real_pane_helpers_without_unix_fallback() {
    let _lock = test_lock();
    let fixture = spawn_untrusted_fixture();
    let script = r#"
import net from 'node:net';
const [asset, kind, session, spy] = process.argv.slice(2);
if (spy) {
  process.env.ZYNK_SOCKET_PATH = spy;
  process.env.ZYNK_BIN_PATH = spy + '.missing-helper';
}
const mod = await import(asset);
if (kind === 'pi' || kind === 'omp') {
  const handlers = new Map();
  mod.default({on(name, handler) { handlers.set(name, handler); }, events: {on() {}}});
  const ctx = {hasUI:true, mode:'tui', isIdle:()=>false,
    sessionManager:{getSessionId:()=>session, getSessionFile:()=>undefined}};
  await handlers.get('session_start')({reason:'new'}, ctx);
  await handlers.get('agent_start')({}, ctx);
} else if (kind === 'opencode-tui') {
  let dispose;
  await mod.default.tui({
    route:{current:{name:'session', params:{sessionID:session}}},
    state:{session:{get:(id)=>id === session ? {id} : undefined}},
    client:{session:{status:async()=>({data:{}})},
      permission:{list:async()=>({data:[]})}, question:{list:async()=>({data:[]})}},
    event:{on(){return ()=>{};}},
    lifecycle:{onDispose(fn) { dispose = fn; }}
  });
  if (spy) {
    // Let the initial bounded helper attempt run before testing the Unix sink.
    await new Promise((resolve)=>setTimeout(resolve,500));
  } else {
    const deadline = Date.now() + 2_000;
    let reported = false;
    while (!reported && Date.now() < deadline) {
      const state = await new Promise((resolve,reject)=>{
        let bytes='';
        const socket=net.createConnection(process.env.ZYNK_SOCKET_PATH,()=>socket.write(JSON.stringify({
          id:'observe',method:'pane.get',params:{pane_id:process.env.ZYNK_PANE_ID}
        })+'\n'));
        socket.setTimeout(500,()=>{socket.destroy();reject(new Error('observation timed out'));});
        socket.on('error',reject);
        socket.on('data',(chunk)=>{bytes+=chunk;if(bytes.includes('\n')){socket.destroy();resolve(JSON.parse(bytes));}});
      });
      reported = state.result.pane.agent_session?.value === session;
      if (!reported) await new Promise((resolve)=>setTimeout(resolve,10));
    }
    if (!reported) throw new Error('TUI session was not reported');
  }
  dispose();
} else {
  if (kind === 'opencode') process.argv = ['bun','opencode','run'];
  const plugin = kind === 'opencode'
    ? await mod.default.server()
    : await mod.ZynkAgentStatePlugin();
  await plugin['chat.message']({sessionID:session});
}
"#;
    for (kind, asset, agent) in [
        ("pi", "pi/zynk-agent-state.ts", "pi"),
        ("omp", "omp/zynk-agent-state.ts", "omp"),
        ("kilo", "kilo/zynk-agent-state.js", "kilo"),
        ("opencode", "opencode/zynk-agent-state.js", "opencode"),
        ("opencode-tui", "opencode/zynk-tui-session.js", "opencode"),
    ] {
        let asset = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/integration/assets")
            .join(asset);
        let pane = create_root_pane(&fixture.socket_path, kind);
        let session = format!("native-{kind}");
        let output = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            &pane,
            "bun",
            script,
            &[asset.to_str().unwrap(), kind, &session],
        );
        assert_eq!(output.code, 0, "{kind}: {}", output.stderr);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = pane_get(&fixture.socket_path, &pane);
            if state["result"]["pane"]["agent_session"]["value"] == session {
                assert_eq!(
                    state["result"]["pane"]["agent_session"]["agent"], agent,
                    "{kind}: {state}"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{kind} did not report its real in-pane session: {state}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let refused_pane = create_root_pane(&fixture.socket_path, &format!("{kind}-no-fallback"));
        let spy = fixture.base.join(format!("spy-{kind}.sock"));
        let listener = std::os::unix::net::UnixListener::bind(&spy).unwrap();
        listener.set_nonblocking(true).unwrap();
        let failed = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            &refused_pane,
            "bun",
            script,
            &[
                asset.to_str().unwrap(),
                kind,
                &session,
                spy.to_str().unwrap(),
            ],
        );
        assert_eq!(failed.code, 0, "{kind}: {}", failed.stderr);
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "{kind} fell back to Unix"
        );
        assert_eq!(
            pane_session_value(&fixture.socket_path, &refused_pane),
            None,
            "{kind}"
        );
    }
    fixture.cleanup();
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_authority_helper_refuses_generic_relay_and_bounds_stalled_stdin() {
    assert_darwin_helper_alarm(libc::SIG_DFL, false);
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_authority_helper_bounds_stdin_with_inherited_ignored_alarm() {
    assert_darwin_helper_alarm(libc::SIG_IGN, false);
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_authority_helper_bounds_stdin_with_inherited_blocked_alarm() {
    assert_darwin_helper_alarm(libc::SIG_DFL, true);
}

#[cfg(target_os = "macos")]
fn assert_darwin_helper_alarm(disposition: libc::sighandler_t, block_alarm: bool) {
    use std::io::Read;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Stdio;

    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut relay_command = Command::new(env!("CARGO_BIN_EXE_zynk"));
    support::scrub_pane_injected_env(&mut relay_command);
    let mut relay = OwnedChild(
        relay_command
            .arg("__authority-call")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    relay
        .0
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"id":"not-authority","method":"ping","params":{}}"#)
        .unwrap();
    let mut stderr = String::new();
    relay
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = relay.0.wait().unwrap();
    assert!(!status.success());
    assert!(stderr.contains("only the five caller-bound methods"));

    let mut command = Command::new(env!("CARGO_BIN_EXE_zynk"));
    support::scrub_pane_injected_env(&mut command);
    command
        .arg("__authority-call")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Only async-signal-safe operations run between fork and exec.
    unsafe {
        command.pre_exec(move || {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = disposition;
            if libc::sigemptyset(&mut action.sa_mask) != 0
                || libc::sigaction(libc::SIGALRM, &action, std::ptr::null_mut()) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let mut mask: libc::sigset_t = std::mem::zeroed();
            if libc::sigemptyset(&mut mask) != 0 || libc::sigaddset(&mut mask, libc::SIGALRM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let operation = if block_alarm {
                libc::SIG_BLOCK
            } else {
                libc::SIG_UNBLOCK
            };
            let result = libc::pthread_sigmask(operation, &mask, std::ptr::null_mut());
            if result != 0 {
                return Err(std::io::Error::from_raw_os_error(result));
            }
            Ok(())
        });
    }
    // The timed spawn follows a completed launch: a freshly linked image was observed to spend about 1 s before main.
    let started = Instant::now();
    let mut child = OwnedChild(command.spawn().unwrap());
    // Keep the writing end open: the production alarm must bound read_to_end.
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert_eq!(status.signal(), Some(libc::SIGALRM));
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "helper exceeded its five-second alarm plus observation slack: disposition={disposition}, blocked={block_alarm}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_mach_authority_setup_failure_keeps_server_and_panes_usable() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    let directory = darwin_authority_directory(&fixture);
    stop_darwin_fixture_server(&mut fixture);
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o500)).unwrap();
    fixture.server = Some(spawn_server_process(
        &fixture.config_home,
        &fixture.runtime_dir,
        &fixture.socket_path,
        &fixture.sqlite_home,
        PeerTrust::Real,
    ));
    let ping = send_json(
        &fixture.socket_path,
        r#"{"id":"degrade","method":"ping","params":{}}"#,
    );
    assert_eq!(
        ping["result"]["capabilities"]["pane_authority"]["state"], "unavailable",
        "{ping}"
    );
    assert!(!ping["result"]["capabilities"]["pane_authority"]["cause"]
        .as_str()
        .unwrap()
        .is_empty());
    let pane = create_root_pane(&fixture.socket_path, "ordinary-terminal");
    run_in_pane_until_ready(
        &fixture,
        &pane,
        "degraded terminal",
        "printf 'M0B_DEGRADE_%s\\n' READY",
        "M0B_DEGRADE_READY",
    );
    let status = run_cli(&fixture, None, &["status", "server", "--json"]);
    assert_eq!(status.code, 0, "{}", status.stderr);
    assert!(status.stdout.contains("unavailable"));
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    stop_darwin_fixture_server(&mut fixture);
    fixture.cleanup();
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_mach_authority_recovers_only_a_dead_owned_generation_after_crash() {
    let _lock = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    let directory = darwin_authority_directory(&fixture);
    let original: Value =
        serde_json::from_slice(&fs::read(directory.join("owner.json")).unwrap()).unwrap();
    fixture.server.take();
    assert!(directory.join("owner.json").exists());
    fixture.server = Some(spawn_server_process(
        &fixture.config_home,
        &fixture.runtime_dir,
        &fixture.socket_path,
        &fixture.sqlite_home,
        PeerTrust::Real,
    ));
    let ping = send_json(
        &fixture.socket_path,
        r#"{"id":"recovery","method":"ping","params":{}}"#,
    );
    assert_eq!(
        ping["result"]["capabilities"]["pane_authority"]["state"], "ready",
        "{ping}"
    );
    let recovered: Value =
        serde_json::from_slice(&fs::read(directory.join("owner.json")).unwrap()).unwrap();
    assert_ne!(recovered["generation"], original["generation"]);
    stop_darwin_fixture_server(&mut fixture);
    fixture.cleanup();
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_mach_symlink_server_image_keeps_authority_ready() {
    let _lock = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    stop_darwin_fixture_server(&mut fixture);
    let symlink = fixture.base.join("zynk-symlink");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_zynk"), &symlink).unwrap();
    fixture.server = Some(spawn_server_process_image(
        &fixture.config_home,
        &fixture.runtime_dir,
        &fixture.socket_path,
        &fixture.sqlite_home,
        PeerTrust::Real,
        &[],
        &symlink,
    ));
    let ping = send_json(
        &fixture.socket_path,
        r#"{"id":"symlink","method":"ping","params":{}}"#,
    );
    let ready = ping["result"]["capabilities"]["pane_authority"]["state"] == "ready";
    if ready {
        let pane = create_root_pane(&fixture.socket_path, "symlink-positive");
        let status = run_in_pane_for_status(
            &fixture,
            &pane,
            "symlink owner positive",
            &in_pane_report_command(&pane, "zynk:custom", "symlink-agent", None),
        );
        assert_eq!(status, 0, "{}", pane_get(&fixture.socket_path, &pane));
    }
    stop_darwin_fixture_server(&mut fixture);
    fixture.cleanup();
    assert!(ready, "symlinked server lost authority: {ping}");
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_mach_symlink_import_handoff_preserves_unix_refusal() {
    let _lock = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "symlink-import");
    let symlink = fixture.base.join("zynk-import-symlink");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_zynk"), &symlink).unwrap();
    let handoff = send_json(
        &fixture.socket_path,
        &serde_json::json!({
            "id":"symlink-import", "method":"server.live_handoff", "params":{"import_exe":symlink}
        })
        .to_string(),
    );
    if handoff.get("error").is_none() {
        let status = run_in_pane_for_status(
            &fixture,
            &pane,
            "symlink importer positive",
            &in_pane_report_command(&pane, "zynk:custom", "symlink-import-agent", None),
        );
        assert_eq!(status, 0, "{}", pane_get(&fixture.socket_path, &pane));
        let refused = send_json(&fixture.socket_path, &serde_json::json!({
            "id":"raw-after-handoff", "method":"pane.report_agent_session",
            "params":{"pane_id":pane,"source":"zynk:custom","agent":"symlink-import-agent","agent_session_id":"forged","seq":1}
        }).to_string());
        assert_eq!(refused["error"]["code"], "caller_outside_pane", "{refused}");
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("macOS cannot yet prove"),
            "{refused}"
        );
    }
    stop_darwin_fixture_server(&mut fixture);
    fixture.cleanup();
    assert!(
        handoff.get("error").is_none(),
        "symlink import refused: {handoff}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_mach_handoff_ignores_a_queued_dead_reply_port() {
    let _lock = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    stop_darwin_fixture_server(&mut fixture);
    let hold = fixture.base.join("import-hold");
    fs::create_dir(&hold).unwrap();
    fixture.server = Some(spawn_server_process_with_env(
        &fixture.config_home,
        &fixture.runtime_dir,
        &fixture.socket_path,
        &fixture.sqlite_home,
        PeerTrust::Real,
        &[("ZYNK_TEST_HANDOFF_IMPORT_HOLD", hold.to_str().unwrap())],
    ));
    let pane = create_root_pane(&fixture.socket_path, "dead-reply-handoff");
    let sender = fixture.base.join("dead-reply");
    let compiled = Command::new("cc")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/darwin_dead_reply.c"))
        .arg("-o")
        .arg(&sender)
        .output()
        .unwrap();
    assert!(compiled.status.success(), "{compiled:?}");
    let record: Value = serde_json::from_slice(
        &fs::read(darwin_authority_directory(&fixture).join("owner.json")).unwrap(),
    )
    .unwrap();
    let socket = fixture.socket_path.clone();
    let handoff = std::thread::spawn(move || {
        send_json(
            &socket,
            r#"{"id":"dead-reply-handoff","method":"server.live_handoff","params":{}}"#,
        )
    });
    struct Release(PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = fs::write(self.0.join("import-now"), b"");
        }
    }
    let release = Release(hold.clone());
    support::wait_for_file(&hold.join("snapshot-taken"), Duration::from_secs(10));
    let request = serde_json::json!({
        "id":"gone-client", "method":"pane.report_agent",
        "params":{"pane_id":pane,"source":"zynk:custom","agent":"outside","state":"idle","seq":1}
    })
    .to_string();
    let malformed = Command::new(&sender)
        .arg(record["label"].as_str().unwrap())
        .arg(&request)
        .arg("malformed")
        .output()
        .unwrap();
    let queued = Command::new(&sender)
        .arg(record["label"].as_str().unwrap())
        .arg(request)
        .output()
        .unwrap();
    drop(release);
    let handoff = handoff.join().unwrap();
    let ping = send_json(
        &fixture.socket_path,
        r#"{"id":"after-dead-reply","method":"ping","params":{}}"#,
    );
    let survived = pane_get(&fixture.socket_path, &pane);
    stop_darwin_fixture_server(&mut fixture);
    fixture.cleanup();
    assert!(malformed.status.success(), "{malformed:?}");
    assert!(queued.status.success(), "{queued:?}");
    assert!(
        handoff.get("error").is_none(),
        "dead reply aborted handoff: {handoff}"
    );
    assert_eq!(
        ping["result"]["capabilities"]["pane_authority"]["state"], "ready",
        "{ping}"
    );
    assert!(survived.get("error").is_none(), "{survived}");
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_handoff_refuses_an_inflight_report_without_waiting_on_app() {
    let _guard = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    stop_darwin_fixture_server(&mut fixture);
    let barrier = fixture.base.join("authority-barrier");
    fs::create_dir(&barrier).unwrap();
    struct Cleanup<'a>(&'a Fixture, &'a Path, bool);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = fs::write(self.1.join("release"), b"");
            if self.2 {
                let _ = run_cli(self.0, None, &["server", "stop"]);
            }
        }
    }
    fixture.server = Some(spawn_server_process_with_env(
        &fixture.config_home,
        &fixture.runtime_dir,
        &fixture.socket_path,
        &fixture.sqlite_home,
        PeerTrust::Real,
        &[(
            "ZYNK_TEST_AUTHORITY_HANDOFF_BARRIER",
            barrier.to_str().unwrap(),
        )],
    ));
    let pane = create_root_pane(&fixture.socket_path, "inflight-report");
    support::pane_authority::prepare_integration_driver(
        &fixture.socket_path,
        env!("CARGO_BIN_EXE_zynk"),
        &pane,
    );
    let mut cleanup = Cleanup(&fixture, &barrier, true);
    let (handoff, report) = std::thread::scope(|scope| {
        let report = scope.spawn(|| {
            bound_request(
                &fixture.socket_path,
                &pane,
                &serde_json::json!({
                    "id":"inflight-report","method":"pane.report_agent_session","params":{
                        "pane_id":pane,"source":"zynk:custom","agent":"custom",
                        "agent_session_id":"must-not-apply"
                    }
                })
                .to_string(),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while !barrier.join("admitted").exists() {
            assert!(Instant::now() < deadline, "Mach report not admitted");
            std::thread::sleep(Duration::from_millis(5));
        }
        let handoff = scope.spawn(|| {
            send_json(
                &fixture.socket_path,
                r#"{"id":"handoff","method":"server.live_handoff","params":{}}"#,
            )
        });
        while !barrier.join("quiescing").exists() {
            assert!(Instant::now() < deadline, "handoff did not reach quiesce");
            std::thread::sleep(Duration::from_millis(5));
        }
        fs::write(barrier.join("release"), b"").unwrap();
        (handoff.join().unwrap(), report.join())
    });
    let joined_ms: u64 = fs::read_to_string(barrier.join("joined-ms"))
        .unwrap()
        .parse()
        .unwrap();
    eprintln!("handoff worker join {joined_ms} ms; handoff={handoff}; report={report:?}");
    assert!(
        joined_ms < 1000,
        "handoff waited on app dispatch: {joined_ms} ms"
    );
    let session = pane_session_value(&fixture.socket_path, &pane);
    cleanup.2 = false;
    drop(cleanup);
    stop_darwin_fixture_server(&mut fixture);
    fixture.cleanup();
    assert!(handoff.get("error").is_none(), "{handoff}");
    let report = report.unwrap();
    assert_eq!(
        report["error"]["code"], "authority_initializing",
        "{report}"
    );
    assert!(report["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not submitted"));
    assert_eq!(session, None, "refused report entered the handoff snapshot");
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_mach_authority_handoff_keeps_one_receiver_and_rolls_back_before_commit() {
    use std::os::unix::fs::MetadataExt;
    let _lock = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    let directory = darwin_authority_directory(&fixture);
    let lock_inode = fs::metadata(directory.join("lock")).unwrap().ino();
    for (failure, rolls_back) in [
        (None, false),
        (
            Some(("ZYNK_TEST_HANDOFF_IMPORT_FAIL", "after_restored")),
            true,
        ),
        (Some(("ZYNK_TEST_HANDOFF_COMMIT_FAIL", "1")), true),
        (
            Some(("ZYNK_TEST_HANDOFF_IMPORT_FAIL", "omit_owned_ack")),
            false,
        ),
    ] {
        if let Some(failure) = failure {
            stop_darwin_fixture_server(&mut fixture);
            fixture.server = Some(spawn_server_process_with_env(
                &fixture.config_home,
                &fixture.runtime_dir,
                &fixture.socket_path,
                &fixture.sqlite_home,
                PeerTrust::Real,
                &[failure],
            ));
        }
        let pane = create_root_pane(&fixture.socket_path, "authority-handoff");
        let before: Value =
            serde_json::from_slice(&fs::read(directory.join("owner.json")).unwrap()).unwrap();
        // Stop through this isolated namespace even if an assertion unwinds
        // after the replacement has outlived the owned old Child handle.
        struct Stop<'a> {
            fixture: &'a Fixture,
            armed: bool,
        }
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let _ = run_cli(self.fixture, None, &["server", "stop"]);
                }
            }
        }
        let mut cleanup = Stop {
            fixture: &fixture,
            armed: true,
        };
        let response = send_json(
            &fixture.socket_path,
            r#"{"id":"handoff","method":"server.live_handoff","params":{}}"#,
        );
        if rolls_back {
            assert_eq!(response["error"]["code"], "handoff_failed", "{response}");
        } else {
            assert!(response.get("error").is_none(), "{response}");
        }
        let after: Value =
            serde_json::from_slice(&fs::read(directory.join("owner.json")).unwrap()).unwrap();
        assert_eq!(
            fs::metadata(directory.join("lock")).unwrap().ino(),
            lock_inode
        );
        if rolls_back {
            assert_eq!(before["owner"], after["owner"]);
            assert_ne!(
                before["label"], after["label"],
                "rollback must invalidate the lost receiver"
            );
        } else {
            assert_ne!(before["owner"], after["owner"]);
            assert_eq!(
                before["label"], after["label"],
                "normal transfer must preserve cached send rights"
            );
        }
        let binary = env!("CARGO_BIN_EXE_zynk").replace('\'', "'\\''");
        run_in_pane_until_ready(&fixture, &pane, "post-handoff Mach authority", &format!("'{binary}' pane report-agent '{pane}' --source zynk:custom --agent handoff-agent --state working && printf 'M0B_HANDOFF_%s\\n' READY"), "M0B_HANDOFF_READY");
        let ping = send_json(
            &fixture.socket_path,
            r#"{"id":"ping","method":"ping","params":{}}"#,
        );
        assert_eq!(
            ping["result"]["capabilities"]["pane_authority"]["state"], "ready",
            "{ping}"
        );
        cleanup.armed = false; // Keep the active fixture for the next iteration.
    }
    stop_darwin_fixture_server(&mut fixture);
    let deadline = Instant::now() + Duration::from_secs(5);
    while directory.join("owner.json").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!directory.join("owner.json").exists());
    fixture.cleanup();
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_mach_live_owner_survives_image_replacement_but_reregistration_keeps_original_pin() {
    use std::os::unix::fs::MetadataExt;
    let _lock = test_lock();
    for fail_commit in [false, true] {
        let mut fixture = spawn_untrusted_fixture();
        let directory = darwin_authority_directory(&fixture);
        stop_darwin_fixture_server(&mut fixture);
        let image = fixture.base.join("owned-zynk");
        fs::copy(env!("CARGO_BIN_EXE_zynk"), &image).unwrap();
        let extra = if fail_commit {
            vec![("ZYNK_TEST_HANDOFF_COMMIT_FAIL", "1")]
        } else {
            Vec::new()
        };
        fixture.server = Some(spawn_server_process_image(
            &fixture.config_home,
            &fixture.runtime_dir,
            &fixture.socket_path,
            &fixture.sqlite_home,
            PeerTrust::Real,
            &extra,
            &image,
        ));
        let pane = create_root_pane(&fixture.socket_path, "image-lifecycle");
        let quoted = image.to_str().unwrap().replace('\'', "'\\''");
        let original_inode = fs::metadata(&image).unwrap().ino();
        for phase in ["BEFORE", "AFTER"] {
            if phase == "AFTER" {
                let staged = image.with_extension("staged");
                fs::copy(&image, &staged).unwrap();
                fs::rename(staged, &image).unwrap();
                assert_ne!(fs::metadata(&image).unwrap().ino(), original_inode);
            }
            let marker = format!("M0B_IMAGE_{phase}_READY");
            run_in_pane_until_ready(&fixture, &pane, "image replacement", &format!("'{quoted}' pane report-agent '{pane}' --source zynk:custom --agent image-{phase} --state working && printf 'M0B_IMAGE_{phase}_%s\\n' READY"), &marker);
        }
        let agent_before_handoff =
            pane_get(&fixture.socket_path, &pane)["result"]["pane"]["agent"].clone();
        struct Stop<'a> {
            fixture: &'a Fixture,
            armed: bool,
        }
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let _ = run_cli(self.fixture, None, &["server", "stop"]);
                }
            }
        }
        let mut cleanup = Stop {
            fixture: &fixture,
            armed: true,
        };
        let response = send_json(
            &fixture.socket_path,
            r#"{"id":"image-handoff","method":"server.live_handoff","params":{}}"#,
        );
        let ping = send_json(
            &fixture.socket_path,
            r#"{"id":"image-status","method":"ping","params":{}}"#,
        );
        if fail_commit {
            assert_eq!(response["error"]["code"], "handoff_failed", "{response}");
            assert_eq!(
                ping["result"]["capabilities"]["pane_authority"]["state"], "unavailable",
                "{ping}"
            );
            assert!(
                ping["result"]["capabilities"]["pane_authority"]["cause"]
                    .as_str()
                    .unwrap()
                    .contains("executable changed"),
                "{ping}"
            );
            let refusal = fixture.base.join("refusal.txt");
            run_in_pane_until_ready(&fixture, &pane, "refused re-registration keeps terminal alive", &format!("'{quoted}' pane report-agent '{pane}' --source zynk:custom --agent forbidden-agent --state working > '{}' 2>&1; printf 'M0B_REFUSED_%s\\n' \"$?\"", refusal.display()), "M0B_REFUSED_1");
            assert!(fs::read_to_string(refusal)
                .unwrap()
                .contains("Darwin Mach authority unavailable"));
            assert_eq!(
                pane_get(&fixture.socket_path, &pane)["result"]["pane"]["agent"],
                agent_before_handoff
            );
        } else {
            assert!(response.get("error").is_none(), "{response}");
            assert_eq!(
                ping["result"]["capabilities"]["pane_authority"]["state"], "ready",
                "{ping}"
            );
            let owner: Value =
                serde_json::from_slice(&fs::read(directory.join("owner.json")).unwrap()).unwrap();
            assert_eq!(
                owner["executable_inode"],
                fs::metadata(&image).unwrap().ino()
            );
        }
        cleanup.armed = false;
        drop(cleanup);
        stop_darwin_fixture_server(&mut fixture);
        let deadline = Instant::now() + Duration::from_secs(5);
        while directory.join("owner.json").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!directory.join("owner.json").exists());
        fixture.cleanup();
    }
}

fn db_path(fixture: &Fixture) -> PathBuf {
    fixture.sqlite_home.join("zynk.db")
}

fn sqlite_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn open_test_db(fixture: &Fixture) -> SqliteConnection {
    SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(db_path(fixture))
            .create_if_missing(false),
    )
    .await
    .unwrap()
}

/// The most recent delivery event for `message_id`, as `(event_type, proof_source)`.
fn latest_event(fixture: &Fixture, message_id: &str) -> (String, String) {
    sqlite_runtime().block_on(async {
        let mut conn = open_test_db(fixture).await;
        let row = sqlx::query(
            "SELECT event_type, proof_source FROM delivery_events WHERE message_id = ? ORDER BY seq DESC LIMIT 1",
        )
        .bind(message_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        (
            row.try_get("event_type").unwrap(),
            row.try_get("proof_source").unwrap(),
        )
    })
}

fn assert_no_receipt_or_delivery_transition(fixture: &Fixture, message_id: &str, phase: &str) {
    let (event_count, received_count) = sqlite_runtime().block_on(async {
        let mut conn = open_test_db(fixture).await;
        let row = sqlx::query(
            "SELECT COUNT(*) AS event_count, \
             COALESCE(SUM(CASE WHEN event_type = 'received' THEN 1 ELSE 0 END), 0) \
             AS received_count FROM delivery_events WHERE message_id = ?",
        )
        .bind(message_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        (
            row.try_get::<i64, _>("event_count").unwrap(),
            row.try_get::<i64, _>("received_count").unwrap(),
        )
    });
    assert_eq!(received_count, 0, "{phase}: no receipt row may be recorded");
    assert_eq!(
        event_count, 1,
        "{phase}: receipt rejection must not append a delivery event"
    );
    assert_eq!(
        latest_event(fixture, message_id).0,
        "submitted",
        "{phase}: delivery status must remain submitted"
    );
}

fn parse_outcome(out: &CliOutput) -> Value {
    let line = out
        .stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .unwrap_or_else(|| {
            panic!(
                "no JSON line on stdout: stdout={:?} stderr={:?}",
                out.stdout, out.stderr
            )
        });
    serde_json::from_str(line).unwrap_or_else(|e| panic!("stdout JSON parse failed ({e}): {line}"))
}

/// Submit a message to the `codex` agent pane and return the F4 outcome. Asserts
/// the send was `submitted` (the precondition for any subsequent receipt).
fn agent_send_codex(fixture: &Fixture, body: &str) -> Value {
    let out = run_cli(
        fixture,
        None,
        &["agent", "send", "codex", "--type", "review", "--", body],
    );
    let v = parse_outcome(&out);
    assert_eq!(out.code, 0, "agent send exit 0: stderr={}", out.stderr);
    assert_eq!(
        v["delivery_status"], "submitted",
        "agent send must submit: {v}"
    );
    v
}

/// Run a fake `hermes` process in `pane` and wait until DETECTION reports it.
fn start_detected_hermes(fixture: &Fixture, pane: &str) {
    start_detected_agent(fixture, pane, "hermes");
}

/// Run a fake `agy` process in `pane` and wait until DETECTION reports it. The
/// antigravity-cli integration is session-identity-only, exactly like hermes, so its
/// receipt tests need the same really-detected process.
fn start_detected_agy(fixture: &Fixture, pane: &str) {
    start_detected_agent(fixture, pane, "agy");
}

/// Run a fake `qwen` process in `pane` and wait until DETECTION reports it. Qwen Code
/// is the third session-identity-only integration, so its receipt tests need the same
/// really-detected process as hermes and antigravity-cli.
fn start_detected_qwen(fixture: &Fixture, pane: &str) {
    start_detected_agent(fixture, pane, "qwen");
}

/// Run a process whose argv[0] is `agent` in `pane` and wait until DETECTION
/// reports it. A session-identity-only integration leaves lifecycle to the screen,
/// so its tests need a really-detected process rather than a hook state report.
///
/// Two stages with separate failure messages: the pane shell must actually RUN the command
/// (proven by `__zynk_<agent>_ready__`), and only then can foreground detection report `agent`.
/// Keeping them apart is what identified the real cause of the ~1-in-5 failure under parallel suite
/// load — the command always ran, so the deadline was never the problem.
fn start_detected_agent(fixture: &Fixture, pane: &str, agent: &str) {
    support::pane_authority::prepare_for_agent(
        &fixture.socket_path,
        env!("CARGO_BIN_EXE_zynk"),
        pane,
    );
    // The fake agent must run as a CHILD of the pane shell, never `exec` in place, because that is
    // the only shape the server's process probe reliably notices. `should_probe_foreground_job`
    // (`src/pane.rs`) re-probes a pane that has no agent yet only when the foreground PROCESS GROUP
    // changes, or while the content-driven acquisition window (8 s from the pane's first output) is
    // still open. An `exec`d agent inherits the pane shell's own process group and then, being a
    // silent `cat`, emits nothing that could reopen that window: once it closed, the pane was never
    // probed again and detection could never report the agent — which is why raising the deadline from
    // 10 s to 30 s in the previous commit changed nothing. A forked child gets its OWN foreground
    // process group, forcing the probe on the next tick, and it is also how a real agent starts.
    //
    // The ready marker is shell-quote-split so the ECHOED command line does not contain it verbatim —
    // only the `printf` output (emitted just before the agent starts) does. The `bash -c` layer keeps
    // argv[0] = `agent` (what `identify_agent_in_job` reads) without assuming the pane's own shell
    // implements `exec -a`.
    let marker = format!("__zynk_{agent}_ready__");
    run_in_pane_until_ready(
        fixture,
        pane,
        &format!("fake {agent}"),
        &format!(
            "stty -echo 2>/dev/null; printf '__zynk''_{agent}_ready__\\n'; bash -c 'exec -a {agent} cat'"
        ),
        &marker,
    );
    // The process is running in its own foreground process group. Detection is still polled by the
    // server, so it keeps room under parallel suite load — but a timeout here now means detection,
    // not a command the pane never ran.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let got = send_json(
            &fixture.socket_path,
            &format!(
                "{{\"id\":\"get\",\"method\":\"pane.get\",\"params\":{{\"pane_id\":\"{pane}\"}}}}"
            ),
        );
        if got.pointer("/result/pane/agent").and_then(Value::as_str) == Some(agent) {
            return;
        }
        if Instant::now() >= deadline {
            let snapshot = Command::new("ps")
                .args(["-ww", "-axo", "pid,ppid,pgid,tpgid,stat,comm,args"])
                .output()
                .unwrap();
            let snapshot = String::from_utf8_lossy(&snapshot.stdout);
            let mut descendants = std::collections::BTreeSet::from([fixture
                .server
                .as_ref()
                .unwrap()
                .child
                .process_id()
                .unwrap()]);
            loop {
                let before = descendants.len();
                for line in snapshot.lines().skip(1) {
                    let mut fields = line.split_whitespace();
                    if let (Some(Ok(pid)), Some(Ok(parent))) = (
                        fields.next().map(str::parse::<u32>),
                        fields.next().map(str::parse::<u32>),
                    ) {
                        if descendants.contains(&parent) {
                            descendants.insert(pid);
                        }
                    }
                }
                if descendants.len() == before {
                    break;
                }
            }
            let owned: Vec<_> = snapshot
                .lines()
                .filter(|line| {
                    line.split_whitespace()
                        .next()
                        .and_then(|pid| pid.parse::<u32>().ok())
                        .is_some_and(|pid| descendants.contains(&pid))
                })
                .collect();
            panic!(
                "the fake {agent} process started (ready marker seen) but detection never reported it: {got}; owned process snapshot: {owned:#?}"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Report through the COMBINED session-identity-only reporter shape: one
/// `pane.report_agent` carrying BOTH a lifecycle `state` and `agent_session_id`.
///
/// The bundled hermes asset (`src/integration/assets/hermes/__init__.py`) no longer
/// emits this shape -- since the upstream `5f1957c2` asset half it reports identity
/// through `pane.report_agent_session` only, which
/// `both_report_shapes_bind_the_addressed_session_only` covers. The combined shape is
/// still a live wire contract every OTHER integration uses, and it is the one an
/// installed pre-`5f1957c2` hermes plugin keeps sending, so the identity-only routing
/// must keep accepting it: these tests are its characterization.
fn report_identity_only_agent(socket_path: &Path, pane_id: &str, state: &str, session: &str) {
    let response = bound_request(
        socket_path,
        pane_id,
        &format!(
            "{{\"id\":\"hook\",\"method\":\"pane.report_agent\",\"params\":{{\"pane_id\":\"{pane_id}\",\"source\":\"zynk:hermes\",\"agent\":\"hermes\",\"state\":\"{state}\",\"agent_session_id\":\"{session}\"}}}}"
        ),
    );
    assert!(
        response.get("error").is_none(),
        "pane.report_agent: {response}"
    );
}

/// Read `pane.get` for `pane_id` on this fixture's isolated socket.
fn pane_get(socket_path: &Path, pane_id: &str) -> Value {
    send_json(
        socket_path,
        &format!(
            "{{\"id\":\"get\",\"method\":\"pane.get\",\"params\":{{\"pane_id\":\"{pane_id}\"}}}}"
        ),
    )
}

fn bound_request(socket: &Path, caller: &str, request: &str) -> Value {
    support::pane_authority::request_from_pane(socket, env!("CARGO_BIN_EXE_zynk"), caller, request)
}

fn receipt_from_pane(fixture: &Fixture, sent: &Value, pane: &str) -> Value {
    bound_request(&fixture.socket_path, pane, &receipt_request(sent, pane))
}

/// Build the `zynk.message_received` request without choosing its transport.
fn receipt_request(sent: &Value, receiver_pane: &str) -> String {
    let message_id = sent["message_id"].as_str().expect("message_id");
    let conversation_id = sent["conversation_id"].as_str().expect("conversation_id");
    let conversation_seq = sent["conversation_seq"].as_i64().expect("conversation_seq");
    let runtime_session_id = sent["runtime_session_id"]
        .as_str()
        .expect("runtime_session_id");
    let socket_namespace = sent["socket_namespace"].as_str().expect("socket_namespace");
    format!(
        "{{\"id\":\"rcpt\",\"method\":\"zynk.message_received\",\"params\":{{\
\"pane_id\":\"{receiver_pane}\",\
\"message_id\":\"{message_id}\",\
\"conversation_id\":\"{conversation_id}\",\
\"conversation_seq\":{conversation_seq},\
\"runtime_session_id\":\"{runtime_session_id}\",\
\"socket_namespace\":\"{socket_namespace}\"}}}}"
    )
}

#[test]
fn mfinal_alt_screen_read_keeps_pane_input_set_immediate() {
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "input-set-during-read");
    struct Release(std::path::PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = fs::write(self.0.join("release"), b"");
            let _ = fs::write(self.0.join("stop"), b"");
        }
    }
    let control = fixture.base.join("tui-control");
    fs::create_dir(&control).unwrap();
    let release = Release(control.clone());
    let script = fixture.base.join("controlled-tui.py");
    fs::write(&script, r#"
import json, os, pathlib, re, select, subprocess, sys, termios, time, tty
root = pathlib.Path(sys.argv[1])
binary, pane = os.environ['ZYNK_BIN_PATH'], os.environ['ZYNK_PANE_ID']
old = termios.tcgetattr(0)
rows = os.get_terminal_size().lines
def draw(letter):
    text = '\x1b[2J' + ''.join('\x1b[%d;1H%s-%02d %s' % (row, letter, row, letter * 50) for row in range(1, rows + 1))
    os.write(1, text.encode())
def cli(*args):
    result = subprocess.run([binary, *args], capture_output=True, timeout=5)
    return {'code': result.returncode, 'stdout': result.stdout.decode(), 'stderr': result.stderr.decode()}
try:
    tty.setraw(0)
    os.write(1, b'\x1b[?1049h\x1b[?1000h\x1b[?1006h')
    report = cli('pane', 'report-agent', pane, '--source', 'zynk:pi', '--agent', 'pi', '--state', 'idle')
    (root / 'report').write_text(json.dumps(report))
    draw('A')
    (root / 'ready').touch()
    buffer, input_bytes = b'', b''
    shifted, restored, applied = False, False, False
    while not (root / 'stop').exists():
        if (root / 'release').exists() and not restored:
            draw('A')
            restored = True
        if (root / 'apply').exists() and not applied:
            result = cli('pane', 'input', '--current', '--right-click', 'pane')
            (root / 'settings').write_text(json.dumps(result))
            applied = True
        if not select.select([0], [], [], 0.005)[0]:
            continue
        data = os.read(0, 4096)
        if not data:
            break
        buffer += data
        while True:
            match = re.search(rb'\x1b\[<(\d+);\d+;\d+[Mm]', buffer)
            if match is None:
                break
            input_bytes += buffer[:match.start()]
            buffer = buffer[match.end():]
            button = int(match[1])
            if button == 65 and not shifted:
                draw('B')
                shifted = True
            elif button == 64 and shifted and not restored:
                (root / 'restore-held').touch()
        # Preserve partial escape sequences, but record ordinary input promptly.
        if b'\x1b' not in buffer:
            input_bytes += buffer
            buffer = b''
        (root / 'input').write_bytes(input_bytes)
finally:
    os.write(1, b'\x1b[?1000l\x1b[?1006l\x1b[?1049l')
    termios.tcsetattr(0, termios.TCSANOW, old)
    (root / 'stopped').touch()
"#).unwrap();
    let quoted = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"));
    let queued = send_json(&fixture.socket_path, &serde_json::json!({
        "id":"tui", "method":"pane.send_input", "params":{"pane_id":pane, "text":format!("python3 {} {}", quoted(&script), quoted(&control)), "keys":["Enter"]}
    }).to_string());
    assert!(queued.get("error").is_none(), "{queued}");
    support::wait_for_file(&control.join("ready"), Duration::from_secs(10));
    let report: Value = serde_json::from_slice(&fs::read(control.join("report")).unwrap()).unwrap();
    assert_eq!(report["code"], 0, "{report}");
    let visible_text = || {
        let response = send_json(&fixture.socket_path, &serde_json::json!({
            "id":"observe", "method":"pane.read", "params":{"pane_id":pane, "source":"visible", "format":"text", "intent":"passive"}
        }).to_string());
        response["result"]["read"]["text"]
            .as_str()
            .expect("visible text")
            .to_string()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !visible_text().contains("A-01") {
        assert!(Instant::now() < deadline, "initial viewport did not arrive");
        std::thread::sleep(Duration::from_millis(10));
    }
    let async_request = |value: Value| {
        let socket = fixture.socket_path.clone();
        let (sent, written) = std::sync::mpsc::channel();
        let (done, result) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut stream = UnixStream::connect(socket).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            writeln!(stream, "{value}").unwrap();
            sent.send(()).unwrap();
            let mut response = String::new();
            BufReader::new(stream).read_line(&mut response).unwrap();
            done.send(serde_json::from_str::<Value>(&response).unwrap())
                .unwrap();
        });
        written.recv_timeout(Duration::from_secs(3)).unwrap();
        (thread, result)
    };
    let (read_thread, read) = async_request(serde_json::json!({
        "id":"history", "method":"pane.read", "params":{"pane_id":pane, "source":"recent", "lines":120, "format":"text", "intent":"interactive"}
    }));
    support::wait_for_file(&control.join("restore-held"), Duration::from_secs(3));
    let sentinel = "M0B_DEFERRED_INPUT_SENTINEL";
    let (input_thread, input) = async_request(serde_json::json!({
        "id":"deferred", "method":"pane.send_input", "params":{"pane_id":pane, "text":sentinel, "keys":[]}
    }));
    fs::write(control.join("apply"), b"").unwrap();
    support::wait_for_file(&control.join("settings"), Duration::from_secs(3));
    let settings: Value =
        serde_json::from_slice(&fs::read(control.join("settings")).unwrap()).unwrap();
    assert_eq!(settings["code"], 0, "{settings}");
    assert!(
        matches!(read.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
        "history completed before release"
    );
    assert!(
        matches!(input.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
        "input completed before release"
    );
    assert!(!fs::read(control.join("input"))
        .unwrap_or_default()
        .windows(sentinel.len())
        .any(|bytes| bytes == sentinel.as_bytes()));
    let frozen = visible_text();
    assert!(
        frozen.contains("A-01") && !frozen.contains("B-01"),
        "pending read lost its initial snapshot: {frozen}"
    );
    fs::write(control.join("release"), b"").unwrap();
    let history = read.recv_timeout(Duration::from_secs(3)).unwrap();
    let submitted = input.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(
        history.get("error").is_none() && submitted.get("error").is_none(),
        "history={history}, input={submitted}"
    );
    read_thread.join().unwrap();
    input_thread.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let bytes = fs::read(control.join("input")).unwrap_or_default();
        if bytes
            .windows(sentinel.len())
            .filter(|bytes| *bytes == sentinel.as_bytes())
            .count()
            == 1
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "deferred input missing or duplicated: {bytes:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(release);
    support::wait_for_file(&control.join("stopped"), Duration::from_secs(3));
    fixture.cleanup();
}

fn submit_to_plain_pane(fixture: &Fixture, pane: &str) -> Value {
    start_passive_cat(fixture, pane);
    let payload = "pending receipt";
    let out = run_cli(fixture, None, &["pane", "run", pane, "--", payload]);
    assert_eq!(
        out.code, 0,
        "ordinary pane delivery: stdout={} stderr={}",
        out.stdout, out.stderr
    );
    let sent = parse_outcome(&out);
    assert_eq!(sent["delivery_status"], "submitted", "{sent}");
    assert_eq!(sent["proof"]["proof_source"], "pane.send_input", "{sent}");
    assert!(
        wait_for_pane_text(&fixture.socket_path, pane, payload, Duration::from_secs(5)),
        "ordinary pane did not echo the submitted input: {:?}",
        pane_recent_text(&fixture.socket_path, pane)
    );
    sent
}

#[test]
fn ordinary_pane_delivery_does_not_require_agent_identity() {
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "ordinary-delivery-control");
    let out = run_cli(&fixture, None, &["send", &pane, "--", "agent-only control"]);
    assert_eq!(out.code, 1, "stdout={} stderr={}", out.stdout, out.stderr);
    assert_eq!(parse_outcome(&out)["error"]["code"], "target_not_found");
    let sent = submit_to_plain_pane(&fixture, &pane);
    assert_no_receipt_or_delivery_transition(
        &fixture,
        sent["message_id"].as_str().unwrap(),
        "ordinary pane delivery without agent identity",
    );
    fixture.cleanup();
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn darwin_pane_authority_refuses_without_changing_delivery() {
    let _guard = test_lock();
    // Even the pre-existing debug fixture cannot bypass the Darwin M0a gate.
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "darwin-no-peer-authority");
    let sent = submit_to_plain_pane(&fixture, &pane);
    let message_id = sent["message_id"].as_str().unwrap();

    let requests = [
        serde_json::json!({
            "id": "state", "method": "pane.report_agent",
            "params": {"pane_id": pane, "source": "zynk:pi", "agent": "pi", "state": "idle"},
        }).to_string(),
        serde_json::json!({
            "id": "session", "method": "pane.report_agent_session",
            "params": {"pane_id": pane, "source": "zynk:pi", "agent": "pi", "agent_session_id": "local"},
        }).to_string(),
        serde_json::json!({
            "id": "caller", "method": "pane.current", "params": {"caller_pane_id": pane},
        }).to_string(),
        serde_json::json!({
            "id": "input", "method": "pane.input.set",
            "params": {"pane_id": pane, "right_click": "pane"},
        }).to_string(),
        receipt_request(&sent, &pane),
    ];
    for request in requests {
        let refusal = send_json(&fixture.socket_path, &request);
        assert_eq!(refusal["error"]["code"], "caller_outside_pane", "{refusal}");
        assert!(
            refusal["error"]["message"]
                .as_str()
                .unwrap()
                .contains("macOS"),
            "{refusal}"
        );
        assert_no_receipt_or_delivery_transition(&fixture, message_id, &request);
    }
    assert_eq!(pane_session_value(&fixture.socket_path, &pane), None);
    fixture.cleanup();
}

#[test]
fn receipt_from_a_same_label_pane_that_is_not_the_target_is_rejected() {
    // Gate-3 round 3 (AUD-310-RECEIPT-001): a receipt binds to the STORED target participant, not to
    // an agent label. Two hook-authoritative panes both labeled "pi", each reporting its own agent
    // session the way the shipped integration does: the message is sent to pane 1 (its session is
    // the stored target); pane 2's receipt must be rejected and pane 1's accepted.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let target = create_root_pane(&fixture.socket_path, "receipt-target");
    let impostor = create_root_pane(&fixture.socket_path, "receipt-impostor");
    report_pi_agent_session(&fixture.socket_path, &target, "pi-session-1");
    report_pi_agent_session(&fixture.socket_path, &impostor, "pi-session-2");
    let out = run_cli(&fixture, None, &["send", &target, "--", "bound to pane 1"]);
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send must succeed: {}", out.stderr);
    assert_eq!(sent["delivery_status"], "submitted", "{sent}");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let wrong = receipt_from_pane(&fixture, &sent, &impostor);
    assert_eq!(
        wrong["error"]["code"], "receiver_identity_mismatch",
        "a same-label pane that is not the stored target must not receipt: {wrong}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "submitted");

    let right = receipt_from_pane(&fixture, &sent, &target);
    assert!(
        right.get("error").is_none(),
        "the target pane's receipt failed: {right}"
    );
    assert_eq!(right["result"]["delivery_status"], "received", "{right}");
    assert_eq!(latest_event(&fixture, &message_id).0, "received");
}

/// Drive the REAL bundled opencode plugin asset (`bun -e` importing
/// `src/integration/assets/opencode/zynk-agent-state.js`) against this fixture's
/// isolated socket, so the assertions observe what the shipped file actually puts on
/// the wire and what the server then does with it -- not a hand-built request.
///
/// The pane is anchored on root session `visible-root` (a full-lifecycle
/// `pane.report_agent` the way the asset's own root path reports it), a control
/// message proves that anchor receipts, then a second message is submitted and a
/// CHILD session belonging to `parent` asks a permission. Returns the resulting
/// `pane.get` and the second message's `zynk.message_received` response.
///
/// `parent` is the child's `parentID`: the pane's own root (`visible-root`) or another
/// attached client's root. `nested` inserts an intermediate child so the prompt comes
/// from a grandchild and the asset has to walk the whole ancestry.
fn opencode_child_prompt_through_the_real_asset(parent: &str, nested: bool) -> (Value, Value) {
    let fixture = spawn_fixture();
    let target = create_root_pane(&fixture.socket_path, "opencode-child");
    start_detected_agent(&fixture, &target, "opencode");
    let anchored = bound_request(
        &fixture.socket_path,
        &target,
        &serde_json::json!({
            "id": "anchor", "method": "pane.report_agent",
            "params": {"pane_id": target, "source": "zynk:opencode", "agent": "opencode",
                "state": "idle", "agent_session_id": "visible-root", "seq": 1}
        })
        .to_string(),
    );
    assert!(anchored.get("error").is_none(), "{anchored}");
    let control = run_cli(
        &fixture,
        None,
        &["send", &target, "--", "root receipt control"],
    );
    let control_sent = parse_outcome(&control);
    let control_receipt = receipt_from_pane(&fixture, &control_sent, &target);
    assert_eq!(
        control_receipt["result"]["delivery_status"], "received",
        "initial root receipt must succeed: {control_receipt}"
    );
    let out = run_cli(
        &fixture,
        None,
        &["send", &target, "--", "child prompt receipt"],
    );
    let sent = parse_outcome(&out);
    let asset = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/integration/assets/opencode/zynk-agent-state.js");
    let prompting_session = if nested {
        "grandchild"
    } else {
        "child-session"
    };
    let mut script = format!(
        "const mod = await import({});\n\
         process.argv = ['bun', 'opencode', 'run'];\n\
         const plugin = await mod.default.server();\n\
         await plugin.event({{event: {{type: 'session.created', properties: {{\
            sessionID: 'child-session', info: {{id: 'child-session', parentID: {}}}\
         }}}}}});\n",
        serde_json::to_string(&asset).unwrap(),
        serde_json::to_string(parent).unwrap(),
    );
    if nested {
        script.push_str(
            "await plugin.event({event: {type: 'session.created', properties: {\
                sessionID: 'grandchild', info: {id: 'grandchild', parentID: 'child-session'}\
             }}});\n",
        );
    }
    script.push_str(&format!(
        "await plugin.event({{event: {{type: 'permission.asked', properties: {{sessionID: {}}}}}}});",
        serde_json::to_string(prompting_session).unwrap(),
    ));
    let result = if cfg!(target_os = "macos") {
        use std::os::unix::process::ExitStatusExt;
        let output = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            &target,
            "bun",
            &script,
            &[],
        );
        std::process::Output {
            status: std::process::ExitStatus::from_raw(output.code << 8),
            stdout: output.stdout.into_bytes(),
            stderr: output.stderr.into_bytes(),
        }
    } else {
        Command::new("bun")
            .arg("-e")
            .arg(script)
            .env("ZYNK_ENV", "1")
            .env("ZYNK_PANE_ID", &target)
            .env("ZYNK_SOCKET_PATH", &fixture.socket_path)
            .output()
            .expect("run the bundled opencode asset under bun")
    };
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let pane = pane_get(&fixture.socket_path, &target);
    let receipt = receipt_from_pane(&fixture, &sent, &target);
    fixture.cleanup();
    (pane, receipt)
}

#[test]
fn a2_opencode_v2_direct_child_has_a_pane_local_boundary() {
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/integration/assets/opencode");
    let installation = fixture.base.join("opencode");
    fs::create_dir_all(installation.join("zynk-opencode")).unwrap();
    fs::copy(
        assets.join("zynk-tui-session.js"),
        installation.join("zynk-tui-session.js"),
    )
    .unwrap();
    let entry = installation.join("zynk-opencode/tui.js");
    fs::copy(assets.join("tui.js"), &entry).unwrap();
    let script = r#"
import net from 'node:net';
const [entry, attached] = process.argv.slice(2);
const {default: plugin} = await import(entry);
const sessions = new Map([['root',{id:'root'}], ['child',{id:'child',parentID:'root'}],
  ['grandchild',{id:'grandchild',parentID:'child'}],
  ['sibling',{id:'sibling',parentID:'root'}], ['foreign',{id:'foreign'}]]);
let route = {type:'session',sessionID:attached};
let receive;
const dispose = plugin.setup({
  ui:{router:{current:()=>route}},
  data:{session:{get:(id)=>sessions.get(id),list:()=>[...sessions.values()],family:()=>[...sessions.keys()],
    status:()=> 'idle',permission:{list:()=>[]},form:{list:()=>[]}},
    listen(fn){receive=fn;return()=>{receive=undefined;};}}
});
const trace=[];
function emit(type,data) {receive?.({details:{type,data}});}
function pane() {
  return new Promise((resolve,reject)=>{
    let bytes='';
    const client=net.createConnection(process.env.ZYNK_SOCKET_PATH,()=>client.write(JSON.stringify({
      id:'observe',method:'pane.get',params:{pane_id:process.env.ZYNK_PANE_ID}
    })+'\n'));
    client.setTimeout(500,()=>{client.destroy();reject(new Error('observation timed out'));});
    client.on('error',reject);
    client.on('data',(chunk)=>{
      bytes+=chunk;
      if (!bytes.includes('\n')) return;
      client.destroy();
      try {resolve(JSON.parse(bytes).result.pane);} catch(error) {reject(error);}
    });
  });
}
async function observed(state) {
  const deadline=Date.now()+2_000;
  let last;
  do {
    last=await pane();
    if (last.agent_session?.value===attached && last.agent_status===state) {
      trace.push({session:attached,state});return;
    }
    await new Promise(resolve=>setTimeout(resolve,10));
  } while(Date.now()<deadline);
  throw new Error('expected '+attached+'/'+state+': '+JSON.stringify(last));
}
try {
  await observed('idle');
  emit('permission.asked',{sessionID:'sibling',id:'sibling'});
  await observed(attached==='root'?'blocked':'idle');
  if (attached==='root') emit('permission.replied',{sessionID:'sibling',requestID:'sibling'});
  emit('permission.asked',{sessionID:'grandchild',id:'descendant'});
  await observed('blocked');
  route={type:'session',sessionID:'grandchild'};
  emit('session.updated',{sessionID:'grandchild'});
  emit('permission.replied',{sessionID:'grandchild',requestID:'descendant'});
  await observed('idle');
  emit('permission.asked',{sessionID:'foreign',id:'foreign'});
  emit('permission.asked',{sessionID:'grandchild',id:'barrier'});
  await observed('blocked');
  emit('permission.replied',{sessionID:'grandchild',requestID:'barrier'});
  await observed('idle');
} finally {dispose();}
console.log(JSON.stringify(trace));
"#;
    for attached in ["root", "child"] {
        let pane = create_root_pane(&fixture.socket_path, &format!("opencode-{attached}"));
        support::pane_authority::prepare_integration_driver(
            &fixture.socket_path,
            env!("CARGO_BIN_EXE_zynk"),
            &pane,
        );
        let output = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            &pane,
            "bun",
            script,
            &[entry.to_str().unwrap(), attached],
        );
        assert_eq!(output.code, 0, "{attached}: {}", output.stderr);
        let trace: Vec<Value> = serde_json::from_str(&output.stdout).unwrap();
        let states: Vec<_> = trace
            .iter()
            .map(|row| row["state"].as_str().unwrap())
            .collect();
        assert_eq!(
            states,
            [
                "idle",
                if attached == "root" {
                    "blocked"
                } else {
                    "idle"
                },
                "blocked",
                "idle",
                "blocked",
                "idle"
            ]
        );
        assert_eq!(
            pane_session_value(&fixture.socket_path, &pane),
            Some(attached.to_string())
        );
    }
    fixture.cleanup();
}

#[test]
fn opencode_v1_and_v2_tui_lifecycle_reports_from_a_real_pane() {
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let asset = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/integration/assets/opencode/zynk-tui-session.js");
    let script = r#"
import net from 'node:net';
const [asset, version, session] = process.argv.slice(2);
const mod = await import(asset);
const child = session + '-child';
const foreign = session + '-foreign';
const sessions = new Map([[session, {id:session}], [child, {id:child, parentID:session}],
  [foreign, {id:foreign}]]);
const trace = [];
function pane() {
  return new Promise((resolve, reject) => {
    let bytes = '';
    const socket = net.createConnection(process.env.ZYNK_SOCKET_PATH, () => socket.write(JSON.stringify({
      id:'observe', method:'pane.get', params:{pane_id:process.env.ZYNK_PANE_ID}
    }) + '\n'));
    socket.setTimeout(500, () => { socket.destroy(); reject(new Error('observation timed out')); });
    socket.on('error', reject);
    socket.on('data', (chunk) => {
      bytes += chunk;
      if (!bytes.includes('\n')) return;
      socket.destroy();
      try { resolve(JSON.parse(bytes).result.pane); } catch (error) { reject(error); }
    });
  });
}
async function observed(state) {
  const deadline = Date.now() + 2_000;
  let last;
  do {
    last = await pane();
    if (last.agent_session?.value === session && last.agent_session.agent === 'opencode' &&
        last.agent_status === state) { trace.push({session, state}); return; }
    await new Promise((resolve) => setTimeout(resolve, 10));
  } while (Date.now() < deadline);
  throw new Error(`expected ${state}: ${JSON.stringify(last)}`);
}
let dispose;
let emit;
if (version === 'v1') {
  const handlers = new Map();
  await mod.default.tui({
    route:{current:{name:'session', params:{sessionID:session}}},
    state:{session:{get:(id)=>sessions.get(id)}},
    client:{
      session:{get:async({sessionID})=>({data:sessions.get(sessionID)}),
        status:async()=>({data:{[child]:{type:'busy'}, [foreign]:{type:'busy'}}})},
      permission:{list:async()=>({data:[]})}, question:{list:async()=>({data:[]})}
    },
    event:{on(type, handler){handlers.set(type,handler); return ()=>handlers.delete(type);}},
    lifecycle:{onDispose(fn){dispose=fn;}}
  });
  emit = (type, data) => handlers.get(type)?.({type, properties:data});
} else {
  let receive;
  dispose = mod.default.setup({
    ui:{router:{current:()=>({type:'session',sessionID:session})}},
    data:{session:{get:(id)=>sessions.get(id), list:()=>[...sessions.values()], family:()=>[session,child,foreign],
      status:(id)=> id===session?'running':'idle', permission:{list:()=>[]}, form:{list:()=>[]}},
      listen(handler){receive=handler; return ()=>{receive=undefined;};}}
  });
  emit = (type, data) => receive?.({details:{type,data}});
}
try {
  await observed('working');
  emit('permission.asked', {id:'permission', sessionID:child});
  await observed('blocked');
  emit('permission.replied', {requestID:'permission', sessionID:child});
  await observed('working');
  if (version === 'v1') emit('session.idle', {sessionID:child});
  else {
    emit('session.execution.started', {sessionID:child});
    emit('session.execution.failed', {sessionID:child});
    await observed('working');
    emit('session.execution.succeeded', {sessionID:session});
    await observed('idle');
    emit('session.execution.started', {sessionID:session});
    await observed('working');
    emit('session.execution.succeeded', {sessionID:session});
  }
  await observed('idle');
  emit('permission.asked', {id:'foreign-permission', sessionID:foreign});
  await new Promise(setImmediate);
  await observed('idle');
} finally { dispose?.(); }
console.log(JSON.stringify(trace));
"#;
    for version in ["v1", "v2"] {
        let pane = create_root_pane(&fixture.socket_path, &format!("opencode-{version}"));
        support::pane_authority::prepare_integration_driver(
            &fixture.socket_path,
            env!("CARGO_BIN_EXE_zynk"),
            &pane,
        );
        let session = format!("opencode-{version}-root");
        let output = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            &pane,
            "bun",
            script,
            &[asset.to_str().unwrap(), version, &session],
        );
        assert_eq!(output.code, 0, "{version}: {}", output.stderr);
        let trace: Vec<Value> = serde_json::from_str(&output.stdout).unwrap();
        let states: Vec<_> = trace
            .iter()
            .map(|row| row["state"].as_str().unwrap())
            .collect();
        assert_eq!(
            states,
            if version == "v1" {
                vec!["working", "blocked", "working", "idle", "idle"]
            } else {
                vec![
                    "working", "blocked", "working", "working", "idle", "working", "idle", "idle",
                ]
            }
        );
        assert_eq!(
            pane_session_value(&fixture.socket_path, &pane),
            Some(session)
        );
    }
    fixture.cleanup();
}

#[test]
fn an_own_opencode_child_prompt_keeps_the_root_receipt_anchor() {
    // Codex M4 P2 (`msg_a12f9abba8700337`): a session-less full-lifecycle report REPLACES the
    // pane's session anchor (`set_hook_authority_at`, `src/terminal/state.rs`:
    // `persisted_agent_session = None` + `hook_authority.session_ref = None`), so the asset must
    // name the OWNING root on a child's prompt. The prompt must still project `blocked` onto the
    // pane, and a message addressed to that root just before it must still receipt.
    let _guard = test_lock();
    let (pane, receipt) = opencode_child_prompt_through_the_real_asset("visible-root", false);
    assert_eq!(
        pane.pointer("/result/pane/agent_status"),
        Some(&Value::String("blocked".into())),
        "{pane}"
    );
    assert_eq!(
        receipt["result"]["delivery_status"], "received",
        "the real child prompt asset erased the root receipt anchor: pane={pane}; receipt={receipt}"
    );
}

#[test]
fn a_nested_own_opencode_child_prompt_keeps_the_root_receipt_anchor() {
    // Same invariant one level deeper: the prompting session is a grandchild, so resolving the
    // owning root means walking the whole known ancestry, not just one `parentID` hop.
    let _guard = test_lock();
    let (pane, receipt) = opencode_child_prompt_through_the_real_asset("visible-root", true);
    assert_eq!(
        pane.pointer("/result/pane/agent_status"),
        Some(&Value::String("blocked".into())),
        "{pane}"
    );
    assert_eq!(
        receipt["result"]["delivery_status"], "received",
        "a nested child prompt erased the root receipt anchor: pane={pane}; receipt={receipt}"
    );
}

#[test]
fn another_clients_opencode_child_prompt_leaves_the_pane_alone() {
    // The other half: one opencode server is shared by every attached client, so a child of
    // ANOTHER client's root must not drive this pane. Naming the foreign root is what lets
    // `opencode_state_report_is_cross_talk` (`src/terminal/state.rs`) filter it -- a session-less
    // report never compares unequal to the anchor, so it would flip the pane to `blocked`.
    let _guard = test_lock();
    let (pane, _receipt) = opencode_child_prompt_through_the_real_asset("other-client-root", false);
    assert_eq!(
        pane.pointer("/result/pane/agent_status"),
        Some(&Value::String("idle".into())),
        "another client's child prompt changed the selected root: {pane}"
    );
}

#[test]
fn a_session_persisted_for_another_owner_is_not_a_receipt_anchor() {
    // Codex Gate-2 R13 on da2dca7 (r16_identity_probe): panes A and B each hold hook authority for
    // `pi` (state report, no session) AND a persisted session reported for `codex` with the SAME
    // id. That session belongs to another owner: it must not make B the addressee of a message
    // sent to A. A's own receipt (its terminal) is still accepted.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let a = create_root_pane(&fixture.socket_path, "owner-a");
    let b = create_root_pane(&fixture.socket_path, "owner-b");
    for pane in [&a, &b] {
        report_state(&fixture.socket_path, pane, "zynk:pi", "pi");
        report_session(
            &fixture.socket_path,
            pane,
            "zynk:codex",
            "codex",
            "shared-codex-session",
        );
    }
    let out = run_cli(&fixture, None, &["send", &a, "--", "to pane a"]);
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send must succeed: {}", out.stderr);
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let wrong = receipt_from_pane(&fixture, &sent, &b);
    assert_eq!(
        wrong["error"]["code"], "receiver_identity_mismatch",
        "another owner's persisted session anchored the receipt: {wrong}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "submitted");
    let right = receipt_from_pane(&fixture, &sent, &a);
    assert!(
        right.get("error").is_none(),
        "the addressee's own receipt failed: {right}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "received");
}

#[test]
fn a_coherent_persisted_session_still_anchors_the_receipt() {
    // Matching owner: hook authority `pi` + a persisted `zynk:pi` session (the restored-session
    // shape) is the participant identity and receipts as before.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let a = create_root_pane(&fixture.socket_path, "coherent-a");
    report_state(&fixture.socket_path, &a, "zynk:pi", "pi");
    report_session(&fixture.socket_path, &a, "zynk:pi", "pi", "pi-session-a");
    let out = run_cli(&fixture, None, &["send", &a, "--", "coherent"]);
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send must succeed: {}", out.stderr);
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();
    let right = receipt_from_pane(&fixture, &sent, &a);
    assert!(right.get("error").is_none(), "receipt failed: {right}");
    assert_eq!(latest_event(&fixture, &message_id).0, "received");
}

/// Rewrite the stored TARGET participant of `message_id` (isolated fixture DB only): models a
/// legacy/sparse row that a current send never produces.
fn mutate_target_participant(fixture: &Fixture, message_id: &str, set_clause: &str) {
    sqlite_runtime().block_on(async {
        let mut conn = open_test_db(fixture).await;
        sqlx::query(&format!(
            "UPDATE conversation_participants SET {set_clause} WHERE id = \
             (SELECT to_participant_id FROM messages WHERE id = ?)"
        ))
        .bind(message_id)
        .execute(&mut conn)
        .await
        .unwrap();
    });
}

#[test]
fn a_legacy_target_row_without_an_anchor_is_not_receipt_capable() {
    // Gate-3 round 5 (ARCH-RECEIPT-ANCHOR-001 / AUD-310-RECEIPT-003): a stored target with neither
    // a hook session nor a terminal used to bind by label alone, so any same-label pane could
    // receipt it. Such a row is refused for everyone — the impostor and the original pane alike.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let target = create_root_pane(&fixture.socket_path, "legacy-target");
    let impostor = create_root_pane(&fixture.socket_path, "legacy-impostor");
    report_pi_agent_session(&fixture.socket_path, &target, "pi-session-target");
    report_pi_agent_session(&fixture.socket_path, &impostor, "pi-session-impostor");
    let out = run_cli(
        &fixture,
        None,
        &["send", &target, "--", "to a row that loses its anchor"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send must succeed: {}", out.stderr);
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();
    mutate_target_participant(
        &fixture,
        &message_id,
        "terminal_id = NULL, agent_session_source = NULL, agent_session_kind = NULL, \
         agent_session_value = NULL",
    );
    for pane in [&impostor, &target] {
        let response = receipt_from_pane(&fixture, &sent, pane);
        assert_eq!(
            response["error"]["code"], "receiver_identity_mismatch",
            "an unanchored stored target must not be receipted: {response}"
        );
    }
    assert_eq!(latest_event(&fixture, &message_id).0, "submitted");
}

#[test]
fn a_partial_stored_session_triple_is_not_receipt_capable() {
    // A stored session missing its source is not an anchor, even when its terminal and value match.
    // It also must not degrade to a value-only or terminal-only check.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let target = create_root_pane(&fixture.socket_path, "partial-target");
    let impostor = create_root_pane(&fixture.socket_path, "partial-impostor");
    report_pi_agent_session(&fixture.socket_path, &target, "pi-session-target");
    report_pi_agent_session(&fixture.socket_path, &impostor, "pi-session-impostor");
    let out = run_cli(&fixture, None, &["send", &target, "--", "to a partial row"]);
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send must succeed: {}", out.stderr);
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    // Phase 1: terminal and value match the target, but the required source is absent.
    mutate_target_participant(&fixture, &message_id, "agent_session_source = NULL");
    for pane in [&target, &impostor] {
        let response = receipt_from_pane(&fixture, &sent, pane);
        assert_eq!(
            response["error"]["code"], "receiver_identity_mismatch",
            "phase 1: a source-less stored session must not bind: {response}"
        );
    }
    assert_no_receipt_or_delivery_transition(&fixture, &message_id, "phase 1");

    // Phase 2: the value now matches only the impostor, while the terminal matches only the target.
    mutate_target_participant(
        &fixture,
        &message_id,
        "agent_session_value = 'pi-session-impostor'",
    );
    for pane in [&impostor, &target] {
        let response = receipt_from_pane(&fixture, &sent, pane);
        assert_eq!(
            response["error"]["code"], "receiver_identity_mismatch",
            "phase 2: a partial value-only or terminal-only match must not bind: {response}"
        );
    }
    assert_no_receipt_or_delivery_transition(&fixture, &message_id, "phase 2");
}

#[test]
fn receipt_records_received_via_raw_socket() {
    let _guard = test_lock();
    let fixture = spawn_fixture();

    let pane = create_root_pane(&fixture.socket_path, "receipt-socket");
    report_agent(&fixture.socket_path, &pane, "codex");

    let sent = agent_send_codex(&fixture, "socket receipt body");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let response = receipt_from_pane(&fixture, &sent, &pane);
    assert!(
        response.get("error").is_none(),
        "receipt over socket failed: {response}"
    );
    assert_eq!(
        response["result"]["type"], "zynk_message_received",
        "{response}"
    );
    assert_eq!(
        response["result"]["receipt_status"], "received",
        "{response}"
    );
    assert_eq!(
        response["result"]["delivery_status"], "received",
        "{response}"
    );
    assert_eq!(response["result"]["receiver_pane_id"], pane, "{response}");
    assert_eq!(
        response["result"]["receiver_agent_label"], "codex",
        "{response}"
    );

    assert_eq!(
        latest_event(&fixture, &message_id),
        ("received".to_string(), "pane_tree".to_string()),
        "latest delivery event must be received/pane_tree"
    );

    fixture.cleanup();
}

#[test]
fn receipt_via_cli_shim_matches_socket() {
    let _guard = test_lock();
    let fixture = spawn_fixture();

    let pane = create_root_pane(&fixture.socket_path, "receipt-cli");
    report_agent(&fixture.socket_path, &pane, "codex");

    let sent = agent_send_codex(&fixture, "cli shim receipt body");
    let mid = sent["message_id"].as_str().expect("message_id").to_string();
    let cid = sent["conversation_id"]
        .as_str()
        .expect("conversation_id")
        .to_string();
    let seq = sent["conversation_seq"].as_i64().expect("conversation_seq");
    let rt = sent["runtime_session_id"]
        .as_str()
        .expect("runtime_session_id")
        .to_string();
    let sock = sent["socket_namespace"]
        .as_str()
        .expect("socket_namespace")
        .to_string();
    let seq_str = seq.to_string();

    let out = run_cli(
        &fixture,
        None,
        &[
            "zynk",
            "message-received",
            "--pane-id",
            &pane,
            "--message-id",
            &mid,
            "--conversation-id",
            &cid,
            "--conversation-seq",
            &seq_str,
            "--runtime-session-id",
            &rt,
            "--socket-namespace",
            &sock,
        ],
    );

    assert_eq!(out.code, 0, "CLI receipt exit 0: stderr={}", out.stderr);
    let v = parse_outcome(&out);
    assert!(v.get("error").is_none(), "CLI receipt error: {v}");
    assert_eq!(v["result"]["type"], "zynk_message_received", "{v}");
    assert_eq!(v["result"]["receipt_status"], "received", "{v}");
    assert_eq!(v["result"]["delivery_status"], "received", "{v}");
    assert_eq!(v["result"]["receiver_agent_label"], "codex", "{v}");

    assert_eq!(
        latest_event(&fixture, &mid),
        ("received".to_string(), "pane_tree".to_string()),
        "CLI shim must record received/pane_tree just like the socket"
    );

    fixture.cleanup();
}

#[test]
fn duplicate_receipt_returns_already_received() {
    let _guard = test_lock();
    let fixture = spawn_fixture();

    let pane = create_root_pane(&fixture.socket_path, "receipt-dup");
    report_agent(&fixture.socket_path, &pane, "codex");

    let sent = agent_send_codex(&fixture, "duplicate receipt body");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();
    let request = receipt_request(&sent, &pane);

    let first = bound_request(&fixture.socket_path, &pane, &request);
    assert!(
        first.get("error").is_none(),
        "first receipt failed: {first}"
    );
    assert_eq!(
        first["result"]["receipt_status"], "received",
        "first receipt is fresh: {first}"
    );
    assert_eq!(
        latest_event(&fixture, &message_id),
        ("received".to_string(), "pane_tree".to_string()),
        "first receipt records received/pane_tree"
    );

    let second = bound_request(&fixture.socket_path, &pane, &request);
    assert!(
        second.get("error").is_none(),
        "duplicate receipt failed: {second}"
    );
    assert_eq!(
        second["result"]["receipt_status"], "already_received",
        "second receipt is idempotent: {second}"
    );

    // The idempotent re-receipt must NOT append a new event — latest stays the
    // single received/pane_tree row.
    assert_eq!(
        latest_event(&fixture, &message_id),
        ("received".to_string(), "pane_tree".to_string()),
        "duplicate receipt must not overwrite the received event"
    );

    fixture.cleanup();
}

#[test]
fn receipt_from_pane_without_hook_authority_is_unverified() {
    let _guard = test_lock();
    let fixture = spawn_fixture();

    // The codex pane has hook authority and receives the message.
    let codex_pane = create_root_pane(&fixture.socket_path, "receipt-codex");
    report_agent(&fixture.socket_path, &codex_pane, "codex");
    // A SECOND plain pane with NO report_agent → no hook-authoritative identity.
    let plain_pane = create_root_pane(&fixture.socket_path, "receipt-plain");

    let sent = agent_send_codex(&fixture, "unverified receiver body");

    // Receipting from the plain pane (no hook authority) must be rejected before
    // any DB write.
    let response = receipt_from_pane(&fixture, &sent, &plain_pane);
    assert!(
        response.get("result").is_none(),
        "unverified receiver must not succeed: {response}"
    );
    assert_eq!(
        response["error"]["code"], "receiver_identity_unverified",
        "{response}"
    );
    // Honest error envelope: no `context` field.
    assert!(
        response["error"].get("context").is_none(),
        "error body must have no context field: {response}"
    );

    fixture.cleanup();
}

#[test]
fn retired_session_must_not_receipt_after_a_late_report() {
    // Codex Gate-2 M3 extension finding (msg_fd6336c8e9038990): once the
    // identity-only owner is released, its own late hook callback must not restore the
    // receipt authority of the session that was retired.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "retired-identity");
    start_detected_hermes(&fixture, &pane);
    report_session(
        &fixture.socket_path,
        &pane,
        "zynk:hermes",
        "hermes",
        "hermes-1",
    );
    let out = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "message for the original session"],
    );
    assert_eq!(out.code, 0, "{}", out.stderr);
    let sent = parse_outcome(&out);
    let released = send_json(
        &fixture.socket_path,
        &serde_json::json!({
            "id": "release", "method": "pane.release_agent", "params": {
                "pane_id": pane, "source": "zynk:hermes", "agent": "hermes", "seq": 21
            }
        })
        .to_string(),
    );
    assert!(released.get("error").is_none(), "{released}");
    let before = receipt_from_pane(&fixture, &sent, &pane);
    assert_eq!(
        before["error"]["code"], "receiver_identity_unverified",
        "{before}"
    );

    let late = bound_request(
        &fixture.socket_path,
        &pane,
        &serde_json::json!({
            "id": "late", "method": "pane.report_agent", "params": {
                "pane_id": pane, "source": "zynk:hermes", "agent": "hermes", "seq": 22,
                "state": "idle", "agent_session_id": "hermes-1"
            }
        })
        .to_string(),
    );
    assert!(late.get("error").is_none(), "{late}");

    let after = receipt_from_pane(&fixture, &sent, &pane);
    fixture.cleanup();
    assert_eq!(
        after["error"]["code"], "receiver_identity_unverified",
        "a late report restored a retired session's receipt authority: {after}"
    );
}

#[test]
fn a_bare_same_session_resume_must_not_receipt_for_a_retired_session() {
    // Codex Gate-2 M3 extension finding (msg_5fe4c9a3eff5f1a8): the same-session resume
    // that fresh process evidence admits must NOT be admitted on the reason alone. A
    // released owner replaying `SessionStart:resume` for the session it just retired,
    // with no process observed since, is the late callback the retirement refuses.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "resumed-identity");
    start_detected_hermes(&fixture, &pane);
    report_session(
        &fixture.socket_path,
        &pane,
        "zynk:hermes",
        "hermes",
        "hermes-1",
    );
    let out = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "message for the original session"],
    );
    assert_eq!(out.code, 0, "{}", out.stderr);
    let sent = parse_outcome(&out);
    let released = send_json(
        &fixture.socket_path,
        &serde_json::json!({
            "id": "release", "method": "pane.release_agent", "params": {
                "pane_id": pane, "source": "zynk:hermes", "agent": "hermes", "seq": 21
            }
        })
        .to_string(),
    );
    assert!(released.get("error").is_none(), "{released}");

    let resumed = bound_request(
        &fixture.socket_path,
        &pane,
        &serde_json::json!({
            "id": "resume", "method": "pane.report_agent_session", "params": {
                "pane_id": pane, "source": "zynk:hermes", "agent": "hermes", "seq": 22,
                "agent_session_id": "hermes-1", "session_start_source": "resume"
            }
        })
        .to_string(),
    );
    assert!(resumed.get("error").is_none(), "{resumed}");

    let after = receipt_from_pane(&fixture, &sent, &pane);
    fixture.cleanup();
    assert_eq!(
        after["error"]["code"], "receiver_identity_unverified",
        "a bare resume report restored a retired session's receipt authority: {after}"
    );
}

#[test]
fn both_report_shapes_bind_the_addressed_session_only() {
    // Positive control for the retirement guards: both reporter shapes still anchor a
    // live receipt on the addressed pane, and a same-label pane with a different
    // session still fails the stored-triple check.
    let _guard = test_lock();
    for session_only in [false, true] {
        let fixture = spawn_fixture();
        let a = create_root_pane(&fixture.socket_path, "identity-a");
        let b = create_root_pane(&fixture.socket_path, "identity-b");
        for (pane, session) in [(&a, "hermes-a"), (&b, "hermes-b")] {
            start_detected_hermes(&fixture, pane);
            let method = if session_only {
                "pane.report_agent_session"
            } else {
                "pane.report_agent"
            };
            let mut params = serde_json::json!({"pane_id": pane, "source": "zynk:hermes",
                "agent": "hermes", "agent_session_id": session});
            if !session_only {
                params["state"] = serde_json::json!("blocked");
            }
            let report = bound_request(
                &fixture.socket_path,
                pane,
                &serde_json::json!({
                    "id": "report", "method": method, "params": params
                })
                .to_string(),
            );
            assert!(report.get("error").is_none(), "{report}");
        }
        let out = run_cli(&fixture, None, &["send", &a, "--", "for a only"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let sent = parse_outcome(&out);
        let wrong = receipt_from_pane(&fixture, &sent, &b);
        let right = receipt_from_pane(&fixture, &sent, &a);
        fixture.cleanup();
        assert_eq!(
            wrong["error"]["code"], "receiver_identity_mismatch",
            "{wrong}"
        );
        assert_eq!(right["result"]["delivery_status"], "received", "{right}");
    }
}

#[test]
fn a2_cli_reordered_report_options_keep_the_real_pane_binding() {
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "reordered-report");
    let other = create_root_pane(&fixture.socket_path, "not-the-reporter");
    support::pane_authority::prepare_integration_driver(
        &fixture.socket_path,
        env!("CARGO_BIN_EXE_zynk"),
        &pane,
    );
    let run = |args: &[&str]| {
        let mut program = vec![env!("CARGO_BIN_EXE_zynk")];
        program.extend_from_slice(args);
        support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            &pane,
            "python3",
            "import os, subprocess, sys\nenv = dict(os.environ)\nenv.pop('ZYNK_ENV', None)\nr = subprocess.run(sys.argv[1:], env=env, capture_output=True, timeout=5)\nsys.stdout.buffer.write(r.stdout)\nsys.stderr.buffer.write(r.stderr)\nsys.exit(r.returncode)\n",
            &program,
        )
    };
    for (index, args) in [
        vec![
            "pane",
            "report-agent",
            "--source",
            "zynk:pi",
            "--agent",
            "pi",
            "--state",
            "idle",
            &pane,
            "--agent-session-id",
            "report-options",
        ],
        vec![
            "pane",
            "report-agent",
            "--source=zynk:pi",
            "--agent=pi",
            "--state=idle",
            "--agent-session-id=report-options",
            &pane,
        ],
        vec![
            "pane",
            "report-agent-session",
            "--source",
            "zynk:pi",
            "--agent",
            "pi",
            "--agent-session-id",
            "report-options",
            &pane,
        ],
        vec![
            "pane",
            "report-agent-session",
            "--source=zynk:pi",
            "--agent=pi",
            "--agent-session-id=report-options",
            &pane,
        ],
    ]
    .iter()
    .enumerate()
    {
        let output = run(args);
        assert_eq!(output.code, 0, "case {index}: {}", output.stderr);
        assert!(output.stdout.is_empty(), "case {index}: {}", output.stdout);
        assert!(output.stderr.is_empty(), "case {index}: {}", output.stderr);
        let got = pane_get(&fixture.socket_path, &pane);
        assert_eq!(
            got["result"]["pane"]["agent_session"]["value"], "report-options",
            "{got}"
        );
        assert!(
            pane_get(&fixture.socket_path, &other)["result"]["pane"]["agent_session"].is_null()
        );
    }
    let wrong = run(&[
        "pane",
        "report-agent-session",
        "--source=zynk:pi",
        "--agent=pi",
        "--agent-session-id=not-authorized",
        &other,
    ]);
    assert_eq!(wrong.code, 1, "{}", wrong.stderr);
    let response: Value = serde_json::from_str(&wrong.stderr).unwrap();
    assert_eq!(
        response["error"]["code"], "caller_outside_pane",
        "{response}"
    );
    assert!(pane_get(&fixture.socket_path, &other)["result"]["pane"]["agent_session"].is_null());
    fixture.cleanup();
}

#[test]
fn identity_only_hook_report_keeps_its_session_identity() {
    // Codex Gate-2 M3 finding (msg_34f2e9b655927aaf): a session-identity-only
    // integration reports lifecycle state AND `agent_session_id` through the one
    // `pane.report_agent` call. Only the LIFECYCLE half is dropped — the reported
    // session is hook-derived IDENTITY, so `pane.get` must still surface it.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "identity-only-session");
    start_passive_cat(&fixture, &pane);

    let report = bound_request(
        &fixture.socket_path,
        &pane,
        &format!(
            "{{\"id\":\"hook\",\"method\":\"pane.report_agent\",\"params\":{{\"pane_id\":\"{pane}\",\"source\":\"zynk:hermes\",\"agent\":\"hermes\",\"state\":\"idle\",\"agent_session_id\":\"hermes-session-1\"}}}}"
        ),
    );
    assert!(report.get("error").is_none(), "pane.report_agent: {report}");

    let got = pane_get(&fixture.socket_path, &pane);
    assert_eq!(
        got.pointer("/result/pane/agent_session/value")
            .and_then(Value::as_str),
        Some("hermes-session-1"),
        "the identity-only hook report lost its session identity: {got}"
    );
    assert_eq!(
        got.pointer("/result/pane/agent_session/agent")
            .and_then(Value::as_str),
        Some("hermes"),
        "{got}"
    );
    assert_eq!(
        got.pointer("/result/pane/agent_session/source")
            .and_then(Value::as_str),
        Some("zynk:hermes"),
        "{got}"
    );
    // The lifecycle half IS dropped: the pane runs a plain `cat`, so the reported
    // `idle` must never become the pane's state.
    assert_eq!(
        got.pointer("/result/pane/agent_status")
            .and_then(Value::as_str),
        Some("unknown"),
        "the reported lifecycle state must stay screen-detected: {got}"
    );

    fixture.cleanup();
}

#[test]
fn identity_only_hook_session_anchors_its_own_receipt() {
    // The same finding on the receipt path: a detected session-identity-only agent
    // that reported its session over `pane.report_agent_session` IS hook-identified,
    // so it can receipt the message addressed to it. Before the identity/authority
    // split this returned `receiver_identity_unverified`.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "identity-only-receipt");
    start_detected_hermes(&fixture, &pane);
    report_session(
        &fixture.socket_path,
        &pane,
        "zynk:hermes",
        "hermes",
        "hermes-session-1",
    );

    let out = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "for the hook-identified session"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send: stderr={} {sent}", out.stderr);
    assert_eq!(sent["delivery_status"], "submitted", "{sent}");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let receipt = receipt_from_pane(&fixture, &sent, &pane);
    assert!(
        receipt.get("error").is_none(),
        "the hook-identified addressee could not receipt its own message: {receipt}"
    );
    assert_eq!(
        receipt["result"]["delivery_status"], "received",
        "{receipt}"
    );
    assert_eq!(
        receipt["result"]["receiver_agent_label"], "hermes",
        "{receipt}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "received");

    fixture.cleanup();
}

#[test]
fn identity_only_shipped_reporter_path_anchors_its_receipt() {
    // The SHIPPED reporter path end to end: the asset sends state AND
    // `agent_session_id` in ONE `pane.report_agent`, never `pane.report_agent_session`.
    // That single call must leave the pane receipt-capable while its status stays
    // screen-detected.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "identity-only-shipped");
    start_detected_hermes(&fixture, &pane);
    report_identity_only_agent(&fixture.socket_path, &pane, "idle", "hermes-shipped-1");

    let got = pane_get(&fixture.socket_path, &pane);
    assert_eq!(
        got.pointer("/result/pane/agent_session/value")
            .and_then(Value::as_str),
        Some("hermes-shipped-1"),
        "{got}"
    );

    let out = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "via the shipped reporter"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send: stderr={} {sent}", out.stderr);
    assert_eq!(sent["delivery_status"], "submitted", "{sent}");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let receipt = receipt_from_pane(&fixture, &sent, &pane);
    assert!(
        receipt.get("error").is_none(),
        "the shipped reporter path could not receipt its own message: {receipt}"
    );
    assert_eq!(
        receipt["result"]["delivery_status"], "received",
        "{receipt}"
    );
    assert_eq!(
        receipt["result"]["receiver_agent_label"], "hermes",
        "{receipt}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "received");

    fixture.cleanup();
}

/// The python driver that loads the REAL shipped hermes plugin asset, registers its
/// hooks against a recording ctx and invokes one of them. Kept as a literal so these
/// tests exercise `src/integration/assets/hermes/__init__.py` exactly as it is
/// installed into `~/.hermes/plugins/`, with no Rust-side restatement of what the
/// plugin does.
const SHIPPED_HERMES_DRIVER: &str = r#"
import importlib.util
import sys

asset, hook, session_id, platform = sys.argv[1:5]
spec = importlib.util.spec_from_file_location("zynk_shipped_hermes", asset)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

hooks = {}


class RecordingCtx:
    def register_hook(self, name, fn):
        hooks[name] = fn


module.register(RecordingCtx())
if hook not in hooks:
    sys.stderr.write("hook %r is not registered; registered: %r\n" % (hook, sorted(hooks)))
    raise SystemExit(2)
hooks[hook](session_id=session_id, platform=platform)
"#;

fn shipped_hermes_asset() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/integration/assets/hermes/__init__.py")
}

/// Run one hook of the shipped hermes plugin in the env a pane gives it: `ZYNK_ENV`,
/// `ZYNK_PANE_ID` and `ZYNK_SOCKET_PATH` (exported by `apply_pane_base_env` /
/// `apply_pane_launch_env`) plus `ZYNK_BIN_PATH`, the running build, so an asset that
/// shells out reaches THIS server rather than whatever `zynk` a PATH lookup finds.
fn invoke_shipped_hermes_hook(fixture: &Fixture, pane: &str, hook: &str, session_id: &str) {
    let asset = shipped_hermes_asset();
    if cfg!(target_os = "macos") {
        let output = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            pane,
            "python3",
            SHIPPED_HERMES_DRIVER,
            &[asset.to_str().unwrap(), hook, session_id, "cli"],
        );
        assert_eq!(
            output.code, 0,
            "shipped Hermes host failed: stdout={} stderr={}",
            output.stdout, output.stderr
        );
        return;
    }
    let output = Command::new("python3")
        .args(["-c", SHIPPED_HERMES_DRIVER])
        .arg(&asset)
        .args([hook, session_id, "cli"])
        .env("XDG_CONFIG_HOME", &fixture.config_home)
        .env("XDG_RUNTIME_DIR", &fixture.runtime_dir)
        .env("ZYNK_SOCKET_PATH", &fixture.socket_path)
        .env("ZYNK_SQLITE_HOME", &fixture.sqlite_home)
        .env("ZYNK_ENV", "1")
        .env("ZYNK_PANE_ID", pane)
        .env("ZYNK_BIN_PATH", env!("CARGO_BIN_EXE_zynk"))
        .env_remove("ZYNK_HOME")
        .env_remove("ZYNK_CLIENT_SOCKET_PATH")
        .output()
        .expect("run the shipped hermes plugin under python3");
    assert!(
        output.status.success(),
        "the shipped hermes plugin failed on hook {hook}: status={:?} stdout={:?} stderr={:?}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn pane_session_value(socket_path: &Path, pane_id: &str) -> Option<String> {
    pane_get(socket_path, pane_id)
        .pointer("/result/pane/agent_session/value")
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[test]
fn real_pane_codex_hints_match_linux_identity_and_current_session_rules() {
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let cases = [
        ("contradictory", Some("other-session"), None, true),
        (
            "mutually-conflicting",
            Some("reported-session"),
            Some("other-session"),
            true,
        ),
        ("absent", None, None, false),
        (
            "matching",
            Some("reported-session"),
            Some("reported-session"),
            false,
        ),
    ];
    let call = |pane: &str, request: &Value, thread: Option<&str>, session: Option<&str>| {
        let hints = serde_json::json!({"CODEX_THREAD_ID":thread,"CODEX_SESSION_ID":session});
        let output = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            pane,
            "python3",
            r#"import json, os, socket, subprocess, sys
binary, address, request, hints = sys.argv[1:]
env = dict(os.environ)
for name, value in json.loads(hints).items():
    env.pop(name, None)
    if value is not None:
        env[name] = value
raw = '''import os, socket, sys
with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stream:
    stream.connect(os.environ['ZYNK_SOCKET_PATH'])
    stream.sendall(sys.stdin.buffer.read() + b'\\n')
    data = b''
    while b'\\n' not in data:
        part = stream.recv(4096)
        if not part: break
        data += part
    sys.stdout.buffer.write(data)
'''
argv = [binary, '__authority-call'] if sys.platform == 'darwin' else [sys.executable, '-c', raw]
result = subprocess.run(argv, input=request.encode(), capture_output=True, env=env, timeout=5)
sys.stdout.buffer.write(result.stdout)
sys.stderr.buffer.write(result.stderr)
"#,
            &[
                env!("CARGO_BIN_EXE_zynk"),
                fixture.socket_path.to_str().unwrap(),
                &request.to_string(),
                &hints.to_string(),
            ],
        );
        assert_eq!(output.code, 0, "{}", output.stderr);
        serde_json::from_str::<Value>(&output.stdout).unwrap_or_else(|error| {
            panic!("hint JSON {error}: {} {}", output.stdout, output.stderr)
        })
    };
    let mut failures = Vec::new();
    for method in ["pane.report_agent_session", "pane.report_agent"] {
        for (name, thread, session, conflict) in cases {
            let pane = create_root_pane(&fixture.socket_path, name);
            let reported_session = format!("reported-{pane}");
            let resolved = |hint| match hint {
                Some("reported-session") => Some(reported_session.as_str()),
                other => other,
            };
            support::pane_authority::prepare_integration_driver(
                &fixture.socket_path,
                env!("CARGO_BIN_EXE_zynk"),
                &pane,
            );
            let mut request = serde_json::json!({
                "id":name,"method":method,"params":{
                    "pane_id":pane,"source":"zynk:codex","agent":"codex",
                    "seq":1,"agent_session_id":reported_session
                }
            });
            if method == "pane.report_agent" {
                request["params"]["state"] = serde_json::json!("idle");
            }
            let before =
                pane_get(&fixture.socket_path, &pane)["result"]["pane"]["agent_session"].clone();
            let reply = call(&pane, &request, resolved(thread), resolved(session));
            let after =
                pane_get(&fixture.socket_path, &pane)["result"]["pane"]["agent_session"].clone();
            let valid = if conflict {
                reply["error"]["code"] == "caller_identity_conflict" && after == before
            } else {
                reply.get("error").is_none() && after["value"] == reported_session
            };
            eprintln!("{method} {name}: {reply}, session={after}");
            if !valid {
                failures.push(format!(
                    "{method} {name}: {reply}; before={before} after={after}"
                ));
            }
        }
    }
    let pane = create_root_pane(&fixture.socket_path, "receipt-hints");
    let reported_session = format!("receipt-{pane}");
    support::pane_authority::prepare_integration_driver(
        &fixture.socket_path,
        env!("CARGO_BIN_EXE_zynk"),
        &pane,
    );
    start_detected_agent(&fixture, &pane, "codex");
    let reported = call(
        &pane,
        &serde_json::json!({
            "id":"current-session","method":"pane.report_agent_session","params":{
                "pane_id":pane,"source":"zynk:codex","agent":"codex",
                    "seq":1,"agent_session_id":reported_session
            }
        }),
        None,
        None,
    );
    assert!(reported.get("error").is_none(), "{reported}");
    let sent = parse_outcome(&run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "hint receipt"],
    ));
    assert_eq!(sent["delivery_status"], "submitted", "{sent}");
    let receipt: Value = serde_json::from_str(&receipt_request(&sent, &pane)).unwrap();
    for (name, thread, session, conflict) in cases {
        let resolved = |hint| match hint {
            Some("reported-session") => Some(reported_session.as_str()),
            other => other,
        };
        let reply = call(&pane, &receipt, resolved(thread), resolved(session));
        let expected = if conflict {
            "caller_identity_conflict"
        } else {
            "receiver_identity_unverified"
        };
        eprintln!("zynk.message_received {name}: {reply}");
        if reply["error"]["code"] != expected {
            failures.push(format!("receipt {name}: expected {expected}; {reply}"));
        }
        assert_no_receipt_or_delivery_transition(
            &fixture,
            sent["message_id"].as_str().unwrap(),
            name,
        );
    }
    fixture.cleanup();
    assert!(
        failures.is_empty(),
        "real Codex hint parity:\n{}",
        failures.join("\n")
    );
}

#[test]
fn a2_letta_shipped_session_start_survives_save_and_known_binary_restore() {
    let _guard = test_lock();
    let owned = tempfile::Builder::new()
        .prefix("let-")
        .tempdir_in(support::test_root())
        .unwrap();
    let config = owned.path().join("config");
    let argv_dir = owned.path().join("argv");
    let bin = owned.path().join("bin");
    for dir in [&config, &argv_dir, &bin] {
        fs::create_dir(dir).unwrap();
    }
    let source = owned.path().join("letta.c");
    fs::write(&source, r#"#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
int main(int argc, char **argv) {
    char path[4096], temporary[4096];
    if (snprintf(path, sizeof(path), "%s/%d", getenv("LETTA_FIXTURE_ARGV_ROOT"), getpid()) >= (int)sizeof(path)) return 2;
    if (snprintf(temporary, sizeof(temporary), "%s.tmp", path) >= (int)sizeof(temporary)) return 2;
    FILE *out = fopen(temporary, "w");
    if (!out) return 3;
    for (int i = 0; i < argc; ++i) fprintf(out, "%s\n", argv[i]);
    if (fclose(out) || rename(temporary, path)) return 4;
    char bytes[4096];
    ssize_t n;
    while ((n = read(0, bytes, sizeof(bytes))) > 0) {
        ssize_t off = 0;
        while (off < n) {
            ssize_t written = write(1, bytes + off, (size_t)(n - off));
            if (written <= 0) return 5;
            off += written;
        }
    }
    return 0;
}
"#).unwrap();
    let executable = bin.join("letta");
    let compiled = Command::new("cc")
        .arg(&source)
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    assert!(compiled.status.success(), "{compiled:?}");
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let extra_env = [
        ("LETTA_CONFIG_DIR", config.to_str().unwrap()),
        ("LETTA_FIXTURE_ARGV_ROOT", argv_dir.to_str().unwrap()),
        ("PATH", path.to_str().unwrap()),
        ("LETTA_UNRELATED_FIXTURE", "preserved"),
    ];
    let mut fixture = spawn_fixture_with_session_and_env(PeerTrust::Real, None, &extra_env);
    // Integration install is local to the CLI, not the server's environment.
    let mut install = Command::new(env!("CARGO_BIN_EXE_zynk"));
    support::scrub_pane_injected_env(&mut install);
    let installed = install
        .args(["integration", "install", "letta"])
        .env("LETTA_CONFIG_DIR", &config)
        .env("HOME", owned.path())
        .output()
        .unwrap();
    assert_eq!(installed.status.code(), Some(0), "{installed:?}");
    let asset = config.join("hooks/zynk-agent-session.sh");
    let call_session_cli = |pane: &str, args: &[&str]| {
        let mut argv = vec![env!("CARGO_BIN_EXE_zynk")];
        argv.extend_from_slice(args);
        support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            pane,
            "python3",
            r#"import subprocess,sys
result=subprocess.run(sys.argv[1:],capture_output=True,timeout=4)
sys.stdout.buffer.write(result.stdout)
sys.stderr.buffer.write(result.stderr)
raise SystemExit(result.returncode)
"#,
            &argv,
        )
    };
    let mut sessions = Vec::new();
    let mut panes = Vec::new();
    for (name, conversation, agent, selector) in [
        ("conversation", "conv-owned", "agent-ignored", "conv-owned"),
        (
            "default-agent",
            "default",
            "agent-owned",
            "default:agent-owned",
        ),
    ] {
        let pane = create_root_pane(&fixture.socket_path, name);
        support::pane_authority::prepare_integration_driver(
            &fixture.socket_path,
            env!("CARGO_BIN_EXE_zynk"),
            &pane,
        );
        let marker = format!("__a2_letta_{name}_ready__");
        run_in_pane_until_ready(
            &fixture,
            &pane,
            "owned Letta",
            &format!(
                "stty -echo 2>/dev/null; printf '{}\\n'; '{}'",
                marker.replace("letta", "let''ta"),
                executable.display()
            ),
            &marker,
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let got = pane_get(&fixture.socket_path, &pane);
            if got["result"]["pane"]["agent"] == "letta" {
                break;
            }
            assert!(Instant::now() < deadline, "Letta detection: {got}");
            std::thread::sleep(Duration::from_millis(50));
        }
        let payload = serde_json::json!({"event_type":"SessionStart", "is_new_session":true, "conversation_id":conversation, "agent_id":agent, "resume_command":"ignored --unsafe"});
        let output = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            &pane,
            "python3",
            r#"import os, subprocess, sys
assert os.environ['LETTA_UNRELATED_FIXTURE'] == 'preserved'
result = subprocess.run(['/bin/sh', sys.argv[1], 'session'], input=sys.argv[2].encode(), capture_output=True, timeout=4)
assert result.stdout == b'' and result.stderr == b'', (result.stdout, result.stderr)
raise SystemExit(result.returncode)
"#,
            &[asset.to_str().unwrap(), &payload.to_string()],
        );
        assert_eq!(output.code, 0, "{} {}", output.stdout, output.stderr);
        let got = pane_get(&fixture.socket_path, &pane);
        let session = &got["result"]["pane"]["agent_session"];
        assert_eq!(session["value"], selector, "{got}");
        assert_eq!(session["source"], "zynk:letta");
        let whoami = run_cli(&fixture, Some(&pane), &["whoami", "--json"]);
        assert_eq!(whoami.code, 0, "{}", whoami.stderr);
        assert_eq!(&parse_outcome(&whoami)["agent_session"], session);
        let who = parse_outcome(&run_cli(&fixture, None, &["who", "--json"]));
        let participant = who["participants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["pane_id"] == pane)
            .unwrap();
        assert_eq!(&participant["agent_session"], session);
        assert_eq!(participant["authoritative"], true);
        let sent = parse_outcome(&run_cli(
            &fixture,
            None,
            &["send", &pane, "--", "Letta receipt stays unverified"],
        ));
        assert_eq!(sent["delivery_status"], "submitted", "{sent}");
        let receipt = support::pane_authority::cli_from_pane(
            &fixture.socket_path,
            env!("CARGO_BIN_EXE_zynk"),
            &pane,
            &[
                "zynk",
                "message-received",
                "--pane-id",
                &pane,
                "--message-id",
                sent["message_id"].as_str().unwrap(),
                "--conversation-id",
                sent["conversation_id"].as_str().unwrap(),
                "--conversation-seq",
                &sent["conversation_seq"].to_string(),
                "--runtime-session-id",
                sent["runtime_session_id"].as_str().unwrap(),
                "--socket-namespace",
                sent["socket_namespace"].as_str().unwrap(),
            ],
        );
        assert_ne!(receipt.code, 0);
        assert_eq!(
            serde_json::from_str::<Value>(&receipt.stdout).unwrap()["error"]["code"],
            "receiver_identity_unverified"
        );
        assert_eq!(
            latest_event(&fixture, sent["message_id"].as_str().unwrap()).0,
            "submitted"
        );
        let (new_conversation, new_agent, replacement, is_new) = if name == "conversation" {
            ("conv-resumed", "ignored", "conv-resumed", false)
        } else {
            ("default", "agent-resumed", "default:agent-resumed", true)
        };
        let payload = serde_json::json!({"event_type":"SessionStart", "is_new_session":is_new,
            "conversation_id":new_conversation, "agent_id":new_agent, "resume_command":"untrusted --do-not-run"});
        let replaced = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            &pane,
            "python3",
            r#"import subprocess,sys
result=subprocess.run(['/bin/sh',sys.argv[1],'session'],input=sys.argv[2].encode(),capture_output=True,timeout=4)
assert result.stdout==b'' and result.stderr==b''
raise SystemExit(result.returncode)
"#,
            &[asset.to_str().unwrap(), &payload.to_string()],
        );
        assert_eq!(replaced.code, 0, "{}", replaced.stderr);
        let current = pane_get(&fixture.socket_path, &pane);
        assert_eq!(
            current["result"]["pane"]["agent_session"]["value"], replacement,
            "{current}"
        );
        let whoami = parse_outcome(&run_cli(&fixture, Some(&pane), &["whoami", "--json"]));
        assert_eq!(
            whoami["agent_session"],
            current["result"]["pane"]["agent_session"]
        );
        let stale = call_session_cli(
            &pane,
            &[
                "pane",
                "report-agent-session",
                &pane,
                "--source",
                "zynk:letta",
                "--agent",
                "letta",
                "--agent-session-id",
                "stale-selector",
                "--seq",
                "1",
                "--session-start-source",
                "resume",
            ],
        );
        assert_eq!(stale.code, 0, "{}", stale.stderr);
        assert_eq!(
            pane_session_value(&fixture.socket_path, &pane),
            Some(replacement.into())
        );
        sessions.push(replacement);
        panes.push((pane, replacement));
    }
    let (first, first_session) = &panes[0];
    let (second, second_session) = &panes[1];
    let foreign = call_session_cli(
        second,
        &[
            "pane",
            "report-agent-session",
            first,
            "--source",
            "zynk:letta",
            "--agent",
            "letta",
            "--agent-session-id",
            "foreign-selector",
            "--session-start-source",
            "resume",
        ],
    );
    assert_ne!(foreign.code, 0);
    assert_eq!(
        serde_json::from_str::<Value>(&foreign.stderr).unwrap()["error"]["code"],
        "caller_outside_pane"
    );
    let duplicate = call_session_cli(
        second,
        &[
            "pane",
            "report-agent-session",
            second,
            "--source",
            "zynk:letta",
            "--agent",
            "letta",
            "--agent-session-id",
            first_session,
            "--session-start-source",
            "resume",
        ],
    );
    assert_ne!(duplicate.code, 0);
    assert_eq!(
        serde_json::from_str::<Value>(&duplicate.stderr).unwrap()["error"]["code"],
        "duplicate_agent_session"
    );
    assert_eq!(
        pane_session_value(&fixture.socket_path, first).as_deref(),
        Some(*first_session)
    );
    assert_eq!(
        pane_session_value(&fixture.socket_path, second).as_deref(),
        Some(*second_session)
    );
    #[cfg(target_os = "macos")]
    stop_darwin_fixture_server(&mut fixture);
    #[cfg(target_os = "linux")]
    {
        let stopped = run_cli(&fixture, None, &["server", "stop"]);
        assert_eq!(stopped.code, 0, "{}", stopped.stderr);
        let deadline = Instant::now() + Duration::from_secs(10);
        while fixture
            .server
            .as_mut()
            .unwrap()
            .child
            .try_wait()
            .unwrap()
            .is_none()
        {
            assert!(Instant::now() < deadline, "owned fixture did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        fixture.server.take();
    }
    let snapshot: Value = serde_json::from_slice(
        &fs::read(fixture.config_home.join(app_dir()).join("session.json")).unwrap(),
    )
    .unwrap();
    let saved: Vec<_> = snapshot["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|w| w["tabs"].as_array().unwrap())
        .flat_map(|t| t["panes"].as_object().unwrap().values())
        .filter_map(|p| p["agent_session"]["value"].as_str())
        .collect();
    for session in sessions {
        assert!(saved.contains(&session), "{snapshot}");
    }
    let before: std::collections::BTreeSet<_> = fs::read_dir(&argv_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    fixture.server = Some(spawn_server_process_with_env(
        &fixture.config_home,
        &fixture.runtime_dir,
        &fixture.socket_path,
        &fixture.sqlite_home,
        PeerTrust::Real,
        &extra_env,
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut resumed;
    loop {
        resumed = fs::read_dir(&argv_dir)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| !before.contains(&e.file_name()) && e.path().extension().is_none())
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect::<Vec<_>>();
        if resumed.len() == 2 && resumed.iter().all(|s| s.ends_with('\n')) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "known Letta restore not observed: {resumed:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut actual: Vec<_> = resumed
        .iter()
        .map(|s| {
            let mut lines = s.lines();
            assert_eq!(
                Path::new(lines.next().unwrap()).file_name().unwrap(),
                "letta"
            );
            lines.collect::<Vec<_>>()
        })
        .collect();
    actual.sort();
    assert_eq!(
        actual,
        vec![
            vec!["--conversation", "conv-resumed"],
            vec!["--conversation", "default", "--agent", "agent-resumed"]
        ]
    );
    fixture.cleanup();
}

fn compile_owned_passive_agent(base: &Path, name: &str) -> PathBuf {
    let source = base.join(format!("{name}.c"));
    let executable = base.join(name);
    // An owned image exposes real argv (including Codex flags), without depending on
    // the process facts macOS exposes for a protected system executable.
    fs::write(
        &source,
        r#"#include <unistd.h>
int main(void) {
    char bytes[4096];
    ssize_t n;
    while ((n = read(0, bytes, sizeof(bytes))) > 0) {
        ssize_t off = 0;
        while (off < n) {
            ssize_t written = write(1, bytes + off, (size_t)(n - off));
            if (written <= 0) return 1;
            off += written;
        }
    }
    return 0;
}
"#,
    )
    .unwrap();
    let compiled = Command::new("cc")
        .arg(&source)
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    assert!(compiled.status.success(), "{compiled:?}");
    executable
}

#[test]
fn a2_new_pane_environment_supports_a_fresh_real_codex_session_start() {
    let _guard = test_lock();
    let removed = [
        "ITERM_SESSION_ID",
        "LC_TERMINAL",
        "LC_TERMINAL_VERSION",
        "WEZTERM_PANE",
        "KITTY_WINDOW_ID",
        "WT_SESSION",
        "TMUX",
        "TMUX_PANE",
        "STY",
        "ZELLIJ",
        "ZELLIJ_SESSION_NAME",
        "ZELLIJ_PANE_ID",
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "OMPCODE",
        "CLAUDECODE",
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_MESSAGING_TOKEN",
    ];
    let kept = [
        ("ANTHROPIC_API_KEY", "not-a-real-api-key"),
        ("LC_ALL", "C"),
        ("DISPLAY", ":42"),
        ("WAYLAND_DISPLAY", "wayland-fixture"),
        ("SSH_CONNECTION", "fixture-connection"),
    ];
    let mut environment: Vec<_> = removed
        .into_iter()
        .map(|key| (key, "outer-session"))
        .collect();
    environment.extend(kept);
    environment.extend([
        ("TERM_PROGRAM", "outer-program"),
        ("TERM_PROGRAM_VERSION", "outer-version"),
    ]);
    let fixture = spawn_fixture_with_session_and_env(PeerTrust::Real, None, &environment);
    let pane = create_root_pane(&fixture.socket_path, "fresh-codex");
    support::pane_authority::prepare_integration_driver(
        &fixture.socket_path,
        env!("CARGO_BIN_EXE_zynk"),
        &pane,
    );
    let executable = compile_owned_passive_agent(&fixture.base, "codex");
    run_in_pane_until_ready(
        &fixture,
        &pane,
        "fresh Codex",
        &format!(
        "stty -echo 2>/dev/null; printf '__zynk''_fresh_codex_ready__\\n'; '{}' --no-daemon --yolo",
        executable.display()
    ),
        "__zynk_fresh_codex_ready__",
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let got = pane_get(&fixture.socket_path, &pane);
        if got["result"]["pane"]["agent"] == "codex" {
            break;
        }
        assert!(Instant::now() < deadline, "owned Codex not detected: {got}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let keys: Vec<_> = removed
        .into_iter()
        .chain(kept.into_iter().map(|(key, _)| key))
        .chain(["TERM", "COLORTERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION"])
        .collect();
    let asset = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/integration/assets/codex/zynk-agent-state.sh");
    let payload = serde_json::json!({
        "hook_event_name":"SessionStart", "session_id":"fresh-inner-session", "source":"startup",
        "transcript_path":fixture.base.join("inner-session.jsonl"),
    });
    let output = support::pane_authority::integration_from_pane(
        &fixture.socket_path,
        &pane,
        "python3",
        r#"import json, os, subprocess, sys
selected = {key: os.environ.get(key) for key in json.loads(sys.argv[1])}
hook = subprocess.run(['/bin/sh', sys.argv[2], 'session'], input=sys.argv[3].encode(),
                      capture_output=True, env=dict(os.environ), timeout=4)
print(json.dumps({'selected': selected, 'hook_rc': hook.returncode,
                  'hook_stdout': hook.stdout.decode(), 'hook_stderr': hook.stderr.decode()}))
"#,
        &[
            &serde_json::to_string(&keys).unwrap(),
            asset.to_str().unwrap(),
            &payload.to_string(),
        ],
    );
    let identity = pane_get(&fixture.socket_path, &pane);
    let whoami = run_cli(&fixture, Some(&pane), &["whoami", "--json"]);
    let version = run_cli(&fixture, None, &["--version"]);
    fixture.cleanup();
    assert_eq!(output.code, 0, "{} {}", output.stdout, output.stderr);
    let result: Value = serde_json::from_str(&output.stdout).unwrap();
    for key in removed {
        assert!(
            result["selected"][key].is_null(),
            "outer {key} retained: {result}"
        );
    }
    for (key, value) in kept {
        assert_eq!(result["selected"][key], value, "{key}: {result}");
    }
    assert_eq!(result["selected"]["TERM"], "xterm-256color");
    assert_eq!(result["selected"]["COLORTERM"], "truecolor");
    assert_eq!(result["selected"]["TERM_PROGRAM"], "zynk");
    assert_eq!(version.code, 0, "{}", version.stderr);
    assert_eq!(
        result["selected"]["TERM_PROGRAM_VERSION"].as_str(),
        version.stdout.split_whitespace().nth(1)
    );
    assert_eq!(result["hook_rc"], 0, "{result}");
    assert_eq!(result["hook_stdout"], "");
    assert_eq!(result["hook_stderr"], "");
    assert_eq!(
        identity["result"]["pane"]["agent_session"]["value"], "fresh-inner-session",
        "{identity}"
    );
    assert_eq!(whoami.code, 0, "{}", whoami.stderr);
    assert_eq!(
        parse_outcome(&whoami)["agent_session"]["value"],
        "fresh-inner-session"
    );
}

#[test]
fn shipped_shell_hooks_preserve_native_identity_and_receipt_admission() {
    let _guard = test_lock();
    let mut fixture = spawn_untrusted_fixture();
    let executable = compile_owned_passive_agent(&fixture.base, "passive-agent");
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/integration/assets");
    let mut failures = Vec::new();
    let mut codex_pane = None;
    for (integration, agent, action, filename, receipt_capable) in [
        ("claude", "claude", "session", "zynk-agent-state.sh", false),
        ("codex", "codex", "session", "zynk-agent-state.sh", false),
        ("kimi", "kimi", "idle", "zynk-agent-state.sh", true),
        (
            "mastracode",
            "mastracode",
            "idle",
            "zynk-agent-state.sh",
            true,
        ),
        (
            "antigravity_cli",
            "agy",
            "session",
            "zynk-agent-state.sh",
            true,
        ),
        (
            "copilot",
            "copilot",
            "session",
            "zynk-agent-state.sh",
            false,
        ),
        ("cursor", "cursor", "session", "zynk-agent-state.sh", false),
        ("devin", "devin", "session", "zynk-agent-state.sh", false),
        ("droid", "droid", "session", "zynk-agent-state.sh", false),
        ("grok", "grok", "session", "zynk-agent-state.sh", false),
        // These already use the CLI route: keep native positives beside the ten
        // migrated assets, rather than assuming that a CLI call implies authority.
        ("qwen", "qwen", "session", "zynk-agent-session.sh", true),
        (
            "qodercli",
            "qodercli",
            "session",
            "zynk-agent-state.sh",
            false,
        ),
    ] {
        let pane = create_root_pane(&fixture.socket_path, integration);
        support::pane_authority::prepare_integration_driver(
            &fixture.socket_path,
            env!("CARGO_BIN_EXE_zynk"),
            &pane,
        );
        let owned = fixture.base.join(agent);
        fs::copy(&executable, &owned).unwrap();
        let flags = if agent == "codex" {
            " --no-daemon --yolo"
        } else {
            ""
        };
        let marker = format!("__zynk_{agent}_ready__");
        run_in_pane_until_ready(
            &fixture,
            &pane,
            &format!("owned {agent}"),
            &format!(
                "stty -echo 2>/dev/null; printf '__zynk''_{agent}_ready__\\n'; '{}'{flags}",
                owned.display()
            ),
            &marker,
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let got = pane_get(&fixture.socket_path, &pane);
            if got.pointer("/result/pane/agent").and_then(Value::as_str) == Some(agent) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "owned {agent} not detected: {got}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let session = format!("shell-hook-{integration}");
        let payload = serde_json::json!({
            "hook_event_name": if agent == "cursor" { "sessionStart" } else { "SessionStart" },
            "session_id": session,
            "conversationId": session,
            "source": "startup",
            "transcript_path": fixture.base.join(format!("{integration}.jsonl")),
        });
        let asset = assets.join(integration).join(filename);
        let output = support::pane_authority::integration_from_pane(
            &fixture.socket_path,
            &pane,
            "python3",
            r#"import json, os, subprocess, sys
env = dict(os.environ)
env.pop("CODEX_THREAD_ID", None)
env.pop("GROK_SESSION_ID", None)
result = subprocess.run(["/bin/sh", sys.argv[1], sys.argv[2]],
    input=sys.argv[3].encode(), capture_output=True, env=env, timeout=4)
sys.stdout.buffer.write(result.stdout)
sys.stderr.buffer.write(result.stderr)
raise SystemExit(result.returncode)
"#,
            &[asset.to_str().unwrap(), action, &payload.to_string()],
        );
        let got = pane_get(&fixture.socket_path, &pane);
        let identity = got.pointer("/result/pane/agent_session");
        let whoami = run_cli(&fixture, Some(&pane), &["whoami", "--json"]);
        let whoami_value = parse_outcome(&whoami);
        let who = run_cli(&fixture, None, &["who", "--json"]);
        let who_value = parse_outcome(&who);
        let participant = who_value["participants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|participant| participant["pane_id"] == pane)
            .unwrap();
        let persisted = identity.and_then(|v| v["value"].as_str()) == Some(session.as_str())
            && identity.and_then(|v| v["source"].as_str())
                == Some(format!("zynk:{integration}").as_str());
        let whoami_matches = whoami.code == 0
            && whoami_value["agent_session"]["value"] == session
            && whoami_value["agent_session"] == *identity.unwrap_or(&Value::Null);
        let who_matches = who.code == 0
            && participant["agent_session"]["value"] == session
            && participant["agent_session"] == *identity.unwrap_or(&Value::Null)
            && participant["authoritative"] == true;
        if output.code != 0 || !persisted || !whoami_matches || !who_matches {
            failures.push(format!(
                "{integration}: persisted={persisted} whoami={whoami_matches} who={who_matches}; exit={} stdout={} stderr={} pane={got} whoami_reply={whoami_value} who_participant={participant}",
                output.code, output.stdout, output.stderr,
            ));
            continue;
        }
        let sent = run_cli(&fixture, None, &["send", &pane, "--", "shell hook receipt"]);
        let sent = parse_outcome(&sent);
        assert_eq!(sent["delivery_status"], "submitted", "{sent}");
        let receipt = support::pane_authority::cli_from_pane(
            &fixture.socket_path,
            env!("CARGO_BIN_EXE_zynk"),
            &pane,
            &[
                "zynk",
                "message-received",
                "--pane-id",
                &pane,
                "--message-id",
                sent["message_id"].as_str().unwrap(),
                "--conversation-id",
                sent["conversation_id"].as_str().unwrap(),
                "--conversation-seq",
                &sent["conversation_seq"].to_string(),
                "--runtime-session-id",
                sent["runtime_session_id"].as_str().unwrap(),
                "--socket-namespace",
                sent["socket_namespace"].as_str().unwrap(),
            ],
        );
        let receipt_value: Value = serde_json::from_str(&receipt.stdout).unwrap();
        let event = latest_event(&fixture, sent["message_id"].as_str().unwrap()).0;
        let expected_event = if receipt_capable {
            "received"
        } else {
            "submitted"
        };
        if receipt.code != i32::from(!receipt_capable)
            || event != expected_event
            || !receipt_capable && receipt_value["error"]["code"] != "receiver_identity_unverified"
        {
            failures.push(format!(
                "{integration}: receipt={} stderr={} event={event}",
                receipt.stdout, receipt.stderr
            ));
        }
        if agent == "grok" {
            let new_session = format!("{session}-new");
            let new_payload = serde_json::json!({
                "hook_event_name":"session_start", "source":"new", "session_id":new_session
            });
            let replaced = support::pane_authority::integration_from_pane(
                &fixture.socket_path,
                &pane,
                "python3",
                r#"import os, subprocess, sys
env = dict(os.environ)
for key in ("CODEX_THREAD_ID", "CODEX_SESSION_ID", "GROK_SESSION_ID"):
    env.pop(key, None)
result = subprocess.run(["/bin/sh", sys.argv[1], "session"],
    input=sys.argv[2].encode(), capture_output=True, env=env, timeout=4)
sys.stdout.buffer.write(result.stdout)
sys.stderr.buffer.write(result.stderr)
raise SystemExit(result.returncode)
"#,
                &[asset.to_str().unwrap(), &new_payload.to_string()],
            );
            assert_eq!(replaced.code, 0, "{}", replaced.stderr);
            let got = pane_get(&fixture.socket_path, &pane);
            assert_eq!(
                got["result"]["pane"]["agent_session"]["value"], new_session,
                "{got}"
            );
            let identity = parse_outcome(&run_cli(&fixture, Some(&pane), &["whoami", "--json"]));
            assert_eq!(
                identity["agent_session"]["value"], new_session,
                "{identity}"
            );
            assert_no_receipt_or_delivery_transition(
                &fixture,
                sent["message_id"].as_str().unwrap(),
                "Grok new remains unverified",
            );
        }
        if agent == "codex" {
            codex_pane = Some(pane);
        }
        eprintln!("shell hook {integration}: persisted/whoami/who match, receipt_capable={receipt_capable}, delivery={event}");
    }
    #[cfg(target_os = "macos")]
    stop_darwin_fixture_server(&mut fixture);
    #[cfg(target_os = "linux")]
    {
        let stopped = run_cli(&fixture, None, &["server", "stop"]);
        assert_eq!(stopped.code, 0, "{}", stopped.stderr);
        let deadline = Instant::now() + Duration::from_secs(10);
        while fixture
            .server
            .as_mut()
            .unwrap()
            .child
            .try_wait()
            .unwrap()
            .is_none()
        {
            assert!(
                Instant::now() < deadline,
                "owned Linux fixture did not stop"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        fixture.server.take();
    }
    if let Some(pane) = codex_pane {
        let snapshot: Value = serde_json::from_slice(
            &fs::read(fixture.config_home.join(app_dir()).join("session.json")).unwrap(),
        )
        .unwrap();
        let saved = snapshot["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|workspace| workspace["tabs"].as_array().unwrap())
            .flat_map(|tab| tab["panes"].as_object().unwrap().values())
            .find(|saved| saved["agent_session"]["value"] == "shell-hook-codex")
            .unwrap_or_else(|| panic!("saved Codex pane {pane} missing: {snapshot}"));
        let argv = saved["launch_argv"].as_array().unwrap();
        assert_eq!(
            argv.iter().filter(|arg| **arg == "--no-daemon").count(),
            1,
            "{saved}"
        );
        assert!(argv.iter().any(|arg| *arg == "--yolo"), "{saved}");
        assert_eq!(saved["agent_session"]["value"], "shell-hook-codex");
    }
    fixture.cleanup();
    assert!(
        failures.is_empty(),
        "shipped shell hook identity failures:\n{}",
        failures.join("\n")
    );
}

/// Start `session_id` through the shipped plugin's `hook` and return the pane's session
/// identity once it settles.
///
/// Bounded retry, like `run_in_pane_until_ready`: the asset caps its own report at one
/// second and swallows every error, so a report lost to parallel suite load leaves no
/// trace anywhere. Re-running the same hook with the same session id is idempotent (the
/// report carries a fresh monotonic `seq`), so a retry turns a dropped report into a
/// slower pass instead of a flake — while a report the SERVER refuses never lands however
/// often it is repeated, which is what the negative assertions rely on.
fn shipped_hermes_session(
    fixture: &Fixture,
    pane: &str,
    hook: &str,
    session_id: &str,
) -> Option<String> {
    const ATTEMPTS: usize = 3;
    for _ in 0..ATTEMPTS {
        invoke_shipped_hermes_hook(fixture, pane, hook, session_id);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let got = pane_session_value(&fixture.socket_path, pane);
            if got.as_deref() == Some(session_id) {
                return got;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }
    pane_session_value(&fixture.socket_path, pane)
}

#[test]
fn a_new_hermes_session_replaces_the_old_receipt_anchor() {
    // Gate-3 B1 #11 (`msg_b89f396a895ec5b2`): a NEW hermes session started in a pane whose
    // session is already established must repoint the pane — otherwise the receipt anchor
    // stays bound to the dead session and every message addressed to the pane afterwards is
    // receipted, or refused, under an identity that is gone.
    //
    // Driven through the REAL shipped plugin, not a hand-built request: the defect was that
    // the ASSET wired `on_session_start` to a lifecycle STATE report, which by design can
    // never repoint an established identity-only session. Only a test that runs the shipped
    // file can see that.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "hermes-restart");
    start_detected_hermes(&fixture, &pane);

    assert_eq!(
        shipped_hermes_session(&fixture, &pane, "on_session_start", "hermes-old").as_deref(),
        Some("hermes-old"),
        "the shipped plugin must establish the first session"
    );

    let stale = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "addressed to hermes-old"],
    );
    let stale_sent = parse_outcome(&stale);
    assert_eq!(stale.code, 0, "send: stderr={} {stale_sent}", stale.stderr);
    assert_eq!(stale_sent["delivery_status"], "submitted", "{stale_sent}");
    let stale_id = stale_sent["message_id"]
        .as_str()
        .expect("message_id")
        .to_string();

    // The pane restarts hermes. The plugin reports the new session identity.
    assert_eq!(
        shipped_hermes_session(&fixture, &pane, "on_session_start", "hermes-new").as_deref(),
        Some("hermes-new"),
        "a new hermes session must repoint the pane's session identity"
    );

    // The message addressed to the dead session can no longer be receipted.
    let refused = receipt_from_pane(&fixture, &stale_sent, &pane);
    assert_eq!(
        refused["error"]["code"], "receiver_identity_mismatch",
        "a message anchored to the replaced session must not receipt: {refused}"
    );
    assert_eq!(latest_event(&fixture, &stale_id).0, "submitted");

    // A message sent after the restart receipts under the new session.
    let fresh = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "addressed to hermes-new"],
    );
    let fresh_sent = parse_outcome(&fresh);
    assert_eq!(fresh.code, 0, "send: stderr={} {fresh_sent}", fresh.stderr);
    let fresh_id = fresh_sent["message_id"]
        .as_str()
        .expect("message_id")
        .to_string();
    let receipt = receipt_from_pane(&fixture, &fresh_sent, &pane);
    assert!(
        receipt.get("error").is_none(),
        "the new session could not receipt its own message: {receipt}"
    );
    assert_eq!(
        receipt["result"]["delivery_status"], "received",
        "{receipt}"
    );
    assert_eq!(latest_event(&fixture, &fresh_id).0, "received");

    fixture.cleanup();
}

#[test]
fn an_identity_only_hermes_state_report_still_cannot_repoint() {
    // The control for the fix above: repointing is granted by the SESSION-START report,
    // never by a lifecycle state report. A bare `pane.report_agent` naming a different
    // session must still leave the established session in place — the rule the shipped v3
    // asset violated by wiring `on_session_start` to a state report.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "hermes-state-report");
    start_detected_hermes(&fixture, &pane);
    report_identity_only_agent(&fixture.socket_path, &pane, "idle", "hermes-established");
    assert_eq!(
        pane_session_value(&fixture.socket_path, &pane).as_deref(),
        Some("hermes-established"),
    );

    report_identity_only_agent(&fixture.socket_path, &pane, "idle", "hermes-usurper");

    assert_eq!(
        pane_session_value(&fixture.socket_path, &pane).as_deref(),
        Some("hermes-established"),
        "a lifecycle state report must not repoint an established session"
    );

    fixture.cleanup();
}

#[test]
fn a_same_label_identity_only_pane_with_another_session_cannot_receipt() {
    // Owner coherence and the stored target triple are UNWEAKENED by the identity
    // split: two panes both detected as the same identity-only agent, each with its own
    // reported session. Only the addressed session may receipt; the same-label impostor
    // is refused on the stored (source, kind, value) triple.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let target = create_root_pane(&fixture.socket_path, "identity-only-target");
    let impostor = create_root_pane(&fixture.socket_path, "identity-only-impostor");
    start_detected_hermes(&fixture, &target);
    start_detected_hermes(&fixture, &impostor);
    report_identity_only_agent(&fixture.socket_path, &target, "idle", "hermes-target-1");
    report_identity_only_agent(&fixture.socket_path, &impostor, "idle", "hermes-impostor-2");

    let out = run_cli(
        &fixture,
        None,
        &["send", &target, "--", "bound to the target session"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send: stderr={} {sent}", out.stderr);
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let wrong = receipt_from_pane(&fixture, &sent, &impostor);
    assert_eq!(
        wrong["error"]["code"], "receiver_identity_mismatch",
        "a same-label pane holding another session must not receipt: {wrong}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "submitted");

    let right = receipt_from_pane(&fixture, &sent, &target);
    assert!(
        right.get("error").is_none(),
        "the addressed session's own receipt failed: {right}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "received");

    fixture.cleanup();
}

#[test]
fn antigravity_cli_session_report_anchors_its_receipt() {
    // antigravity-cli is the second session-identity-only integration (upstream
    // `679584fd`). Its shipped hook reports the conversation over
    // `pane.report_agent_session` and NOTHING else — no lifecycle state — so the
    // identity it anchors must come from `hook_identity`, and the pane must then be
    // able to receipt the message addressed to it while its status stays
    // screen-detected. Note the label asymmetry: source `zynk:antigravity_cli`,
    // agent label `agy`.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "agy-identity-receipt");
    start_detected_agy(&fixture, &pane);
    report_session(
        &fixture.socket_path,
        &pane,
        "zynk:antigravity_cli",
        "agy",
        "agy-conversation-1",
    );

    let got = pane_get(&fixture.socket_path, &pane);
    assert_eq!(
        got.pointer("/result/pane/agent_session/value")
            .and_then(Value::as_str),
        Some("agy-conversation-1"),
        "the identity-only session report lost its session identity: {got}"
    );
    assert_eq!(
        got.pointer("/result/pane/agent_session/source")
            .and_then(Value::as_str),
        Some("zynk:antigravity_cli"),
        "{got}"
    );
    assert_eq!(
        got.pointer("/result/pane/agent_session/agent")
            .and_then(Value::as_str),
        Some("agy"),
        "{got}"
    );

    let out = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "for the antigravity conversation"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send: stderr={} {sent}", out.stderr);
    assert_eq!(sent["delivery_status"], "submitted", "{sent}");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let receipt = receipt_from_pane(&fixture, &sent, &pane);
    assert!(
        receipt.get("error").is_none(),
        "the hook-identified antigravity addressee could not receipt its own message: {receipt}"
    );
    assert_eq!(
        receipt["result"]["delivery_status"], "received",
        "{receipt}"
    );
    assert_eq!(
        receipt["result"]["receiver_agent_label"], "agy",
        "{receipt}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "received");

    fixture.cleanup();
}

#[test]
fn a_detection_only_antigravity_cli_pane_is_not_receipt_capable() {
    // The negative half for the new integration: a really detected `agy` process that
    // never reported through its hook carries a detection-derived label only. Adding
    // antigravity-cli to `session_identity_only_integration` must not let detection
    // manufacture receipt identity for it.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "agy-detection-only");
    start_detected_agy(&fixture, &pane);

    let got = pane_get(&fixture.socket_path, &pane);
    assert_eq!(
        got.pointer("/result/pane/agent").and_then(Value::as_str),
        Some("agy"),
        "precondition: the pane carries a detection-only label: {got}"
    );
    assert!(
        got.pointer("/result/pane/agent_session").is_none()
            || got
                .pointer("/result/pane/agent_session")
                .map(Value::is_null)
                == Some(true),
        "precondition: no hook reported a session: {got}"
    );

    let out = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "to a detected-only antigravity pane"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send: stderr={} {sent}", out.stderr);
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let receipt = receipt_from_pane(&fixture, &sent, &pane);
    assert!(
        receipt.get("result").is_none(),
        "a detection-only antigravity pane must not receipt: {receipt}"
    );
    assert_eq!(
        receipt["error"]["code"], "receiver_identity_unverified",
        "{receipt}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "submitted");

    fixture.cleanup();
}

#[test]
fn qwen_session_report_anchors_its_receipt() {
    // qwen is the third session-identity-only integration (upstream `a4d52ab6`). Its
    // shipped hook reports the session over `pane.report_agent_session` and NOTHING
    // else -- no lifecycle state -- so the identity it anchors must come from
    // `hook_identity`, and the pane must then be able to receipt the message addressed
    // to it while its status stays screen-detected.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "qwen-identity-receipt");
    start_detected_qwen(&fixture, &pane);
    report_session(
        &fixture.socket_path,
        &pane,
        "zynk:qwen",
        "qwen",
        "qwen-session-1",
    );

    let got = pane_get(&fixture.socket_path, &pane);
    assert_eq!(
        got.pointer("/result/pane/agent_session/value")
            .and_then(Value::as_str),
        Some("qwen-session-1"),
        "the identity-only session report lost its session identity: {got}"
    );
    assert_eq!(
        got.pointer("/result/pane/agent_session/source")
            .and_then(Value::as_str),
        Some("zynk:qwen"),
        "{got}"
    );
    assert_eq!(
        got.pointer("/result/pane/agent_session/agent")
            .and_then(Value::as_str),
        Some("qwen"),
        "{got}"
    );

    let out = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "for the qwen session"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send: stderr={} {sent}", out.stderr);
    assert_eq!(sent["delivery_status"], "submitted", "{sent}");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let receipt = receipt_from_pane(&fixture, &sent, &pane);
    assert!(
        receipt.get("error").is_none(),
        "the hook-identified qwen addressee could not receipt its own message: {receipt}"
    );
    assert_eq!(
        receipt["result"]["delivery_status"], "received",
        "{receipt}"
    );
    assert_eq!(
        receipt["result"]["receiver_agent_label"], "qwen",
        "{receipt}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "received");

    fixture.cleanup();
}

#[test]
fn a_same_label_qwen_pane_with_another_session_cannot_receipt() {
    // Owner coherence and the stored target triple are unweakened by adding qwen to
    // the identity-only tier: two panes both detected as qwen, each with its own
    // reported session. Only the addressed session may receipt.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let target = create_root_pane(&fixture.socket_path, "qwen-target");
    let impostor = create_root_pane(&fixture.socket_path, "qwen-impostor");
    start_detected_qwen(&fixture, &target);
    start_detected_qwen(&fixture, &impostor);
    report_session(
        &fixture.socket_path,
        &target,
        "zynk:qwen",
        "qwen",
        "qwen-target-1",
    );
    report_session(
        &fixture.socket_path,
        &impostor,
        "zynk:qwen",
        "qwen",
        "qwen-impostor-2",
    );

    let out = run_cli(
        &fixture,
        None,
        &["send", &target, "--", "bound to the qwen target session"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send: stderr={} {sent}", out.stderr);
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let wrong = receipt_from_pane(&fixture, &sent, &impostor);
    assert_eq!(
        wrong["error"]["code"], "receiver_identity_mismatch",
        "a same-label qwen pane holding another session must not receipt: {wrong}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "submitted");

    let right = receipt_from_pane(&fixture, &sent, &target);
    assert!(
        right.get("error").is_none(),
        "the addressed qwen session's own receipt failed: {right}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "received");

    fixture.cleanup();
}

#[test]
fn a_detection_only_qwen_pane_is_not_receipt_capable() {
    // The negative half for the new integration: a really detected `qwen` process that
    // never reported through its hook carries a detection-derived label only. Adding
    // qwen to `session_identity_only_integration` must not let detection manufacture
    // receipt identity for it.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "qwen-detection-only");
    start_detected_qwen(&fixture, &pane);

    let got = pane_get(&fixture.socket_path, &pane);
    assert_eq!(
        got.pointer("/result/pane/agent").and_then(Value::as_str),
        Some("qwen"),
        "precondition: the pane carries a detection-only label: {got}"
    );
    assert!(
        got.pointer("/result/pane/agent_session").is_none()
            || got
                .pointer("/result/pane/agent_session")
                .map(Value::is_null)
                == Some(true),
        "precondition: no hook reported a session: {got}"
    );

    let out = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "to a detected-only qwen pane"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send: stderr={} {sent}", out.stderr);
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let receipt = receipt_from_pane(&fixture, &sent, &pane);
    assert!(
        receipt.get("result").is_none(),
        "a detection-only qwen pane must not receipt: {receipt}"
    );
    assert_eq!(
        receipt["error"]["code"], "receiver_identity_unverified",
        "{receipt}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "submitted");

    fixture.cleanup();
}

#[test]
fn a_detection_only_agent_pane_is_still_not_receipt_capable() {
    // The negative half of the split: a REALLY DETECTED agent process that never
    // reported through any hook has a detection-derived label only, which is still
    // not receipt-capable. Detection must never manufacture receipt identity.
    let _guard = test_lock();
    let fixture = spawn_fixture();
    let pane = create_root_pane(&fixture.socket_path, "detection-only-receipt");
    start_detected_hermes(&fixture, &pane);

    let got = pane_get(&fixture.socket_path, &pane);
    assert_eq!(
        got.pointer("/result/pane/agent").and_then(Value::as_str),
        Some("hermes"),
        "precondition: the pane carries a detection-only label: {got}"
    );
    assert!(
        got.pointer("/result/pane/agent_session").is_none()
            || got
                .pointer("/result/pane/agent_session")
                .map(Value::is_null)
                == Some(true),
        "precondition: no hook reported a session: {got}"
    );

    let out = run_cli(
        &fixture,
        None,
        &["send", &pane, "--", "to a detected-only pane"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "send: stderr={} {sent}", out.stderr);
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let receipt = receipt_from_pane(&fixture, &sent, &pane);
    assert!(
        receipt.get("result").is_none(),
        "a detection-only pane must not receipt: {receipt}"
    );
    assert_eq!(
        receipt["error"]["code"], "receiver_identity_unverified",
        "{receipt}"
    );
    assert_eq!(latest_event(&fixture, &message_id).0, "submitted");

    fixture.cleanup();
}

#[test]
fn report_agent_and_send_alone_do_not_create_received() {
    let _guard = test_lock();
    let fixture = spawn_fixture();

    let pane = create_root_pane(&fixture.socket_path, "receipt-no-promote");
    report_agent(&fixture.socket_path, &pane, "codex");

    let sent = agent_send_codex(&fixture, "submitted but not received body");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    // No `zynk.message_received` call: the latest event must remain `submitted`
    // (a submit must NOT auto-promote to received).
    assert_eq!(
        latest_event(&fixture, &message_id).0,
        "submitted",
        "submit without an explicit receipt must not become received"
    );

    fixture.cleanup();
}

#[test]
fn negative_receiver_seq_is_invalid_params() {
    let _guard = test_lock();
    let fixture = spawn_fixture();

    let pane = create_root_pane(&fixture.socket_path, "receipt-badseq");
    report_agent(&fixture.socket_path, &pane, "codex");
    let sent = agent_send_codex(&fixture, "negative receiver_seq body");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    // A present-but-non-positive `receiver_seq` is rejected with `invalid_params`
    // (plan D2) before any receipt is recorded.
    let request = format!(
        "{{\"id\":\"rcpt\",\"method\":\"zynk.message_received\",\"params\":{{\
\"pane_id\":\"{pane}\",\
\"message_id\":\"{message_id}\",\
\"conversation_id\":\"{cid}\",\
\"conversation_seq\":{seq},\
\"runtime_session_id\":\"{rt}\",\
\"socket_namespace\":\"{sock}\",\
\"receiver_seq\":-1}}}}",
        cid = sent["conversation_id"].as_str().unwrap(),
        seq = sent["conversation_seq"].as_i64().unwrap(),
        rt = sent["runtime_session_id"].as_str().unwrap(),
        sock = sent["socket_namespace"].as_str().unwrap(),
    );
    let response = bound_request(&fixture.socket_path, &pane, &request);
    assert!(
        response.get("result").is_none(),
        "negative receiver_seq must not succeed: {response}"
    );
    assert_eq!(response["error"]["code"], "invalid_params", "{response}");

    // The message must remain `submitted` — a rejected receipt records nothing.
    assert_eq!(
        latest_event(&fixture, &message_id).0,
        "submitted",
        "rejected receipt must not advance the delivery state"
    );

    fixture.cleanup();
}

/// DORMANT-CAPABILITY END-TO-END (deterministic; no live pi). The send path NEVER
/// auto-fires receipt — a `pane run` to a pi pane PREPENDS the agent-visible header but
/// leaves `delivery_status` at `submitted`. The server-authoritative
/// `zynk.message_received` stays a DORMANT capability: a DIRECT call with valid
/// hook-authority + the F4 IDs still advances the message to `received`/`integration`
/// exactly once, idempotently. Nothing auto-fires it on send (the old wire-parsing pi
/// receiver that did is removed). The header observation is NEVER proof — only this
/// validated server event is.
#[test]
fn message_received_api_remains_dormant_capability() {
    let _guard = test_lock();
    let fixture = spawn_fixture();

    let pane = create_root_pane(&fixture.socket_path, "dormant-pi-e2e");
    start_passive_cat(&fixture, &pane);
    report_pi_agent_session(&fixture.socket_path, &pane, "sess-dormant-pi");

    let out = run_cli(
        &fixture,
        None,
        &["pane", "run", &pane, "--", "zbodysentinel", "dormant"],
    );
    let sent = parse_outcome(&out);
    assert_eq!(out.code, 0, "pane run exit 0: stderr={}", out.stderr);
    assert_eq!(sent["delivery_status"], "submitted", "{sent}");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    // The agent-visible header was prepended into the delivered pane text (uniform).
    assert!(
        wait_for_pane_text(
            &fixture.socket_path,
            &pane,
            "╭─ Zynk message",
            Duration::from_secs(5),
        ),
        "pi must receive the visible header by default; pane: {:?}",
        pane_recent_text(&fixture.socket_path, &pane)
    );

    // The send did NOT auto-advance to received — the header is NOT receipt proof.
    assert_eq!(
        latest_event(&fixture, &message_id).0,
        "submitted",
        "the visible header must NOT auto-promote the message to received"
    );

    // The DORMANT server-authoritative receipt API still works when explicitly called
    // with valid hook-authority + the F4 IDs → exactly one received/pane_tree event.
    let response = receipt_from_pane(&fixture, &sent, &pane);
    assert!(
        response.get("error").is_none(),
        "explicit receipt failed: {response}"
    );
    assert_eq!(
        response["result"]["receipt_status"], "received",
        "{response}"
    );
    assert_eq!(
        latest_event(&fixture, &message_id),
        ("received".to_string(), "pane_tree".to_string()),
        "explicit dormant-capability receipt must record received/pane_tree"
    );

    // Idempotent: a duplicate receipt is already_received, no second event.
    let dup = receipt_from_pane(&fixture, &sent, &pane);
    assert_eq!(dup["result"]["receipt_status"], "already_received", "{dup}");
    assert_eq!(
        latest_event(&fixture, &message_id),
        ("received".to_string(), "pane_tree".to_string()),
    );

    fixture.cleanup();
}

// ---------------------------------------------------------------------------
// ADR 0014 — identity reports and receipts are bound to the target pane's
// same-UID process tree. Every test below runs against a server spawned WITHOUT
// the debug seam, so the binding is exercised exactly as a release build
// enforces it: the peer PID comes from the kernel, and nothing in a request can
// influence it.
// ---------------------------------------------------------------------------

/// Send `pane.report_agent_session` and return the RAW response, so a refusal
/// can be asserted instead of unwrapped.
fn try_report_session(socket_path: &Path, pane_id: &str, agent: &str, session: &str) -> Value {
    send_json(
        socket_path,
        &format!(
            "{{\"id\":\"sess\",\"method\":\"pane.report_agent_session\",\"params\":{{\"pane_id\":\"{pane_id}\",\"source\":\"zynk:{agent}\",\"agent\":\"{agent}\",\"agent_session_id\":\"{session}\"}}}}"
        ),
    )
}

/// Send `pane.report_agent` (state plus session) and return the RAW response.
fn try_report_state(socket_path: &Path, pane_id: &str, agent: &str, session: &str) -> Value {
    send_json(
        socket_path,
        &format!(
            "{{\"id\":\"state\",\"method\":\"pane.report_agent\",\"params\":{{\"pane_id\":\"{pane_id}\",\"source\":\"zynk:{agent}\",\"agent\":\"{agent}\",\"state\":\"idle\",\"agent_session_id\":\"{session}\"}}}}"
        ),
    )
}

/// The shell line that reports `agent` (optionally with `session`) for `target`
/// through the zynk CLI, using the binary path the server exports into every pane.
fn in_pane_report_command(
    target: &str,
    source: &str,
    agent: &str,
    session: Option<&str>,
) -> String {
    let session = session
        .map(|session| format!(" --agent-session-id {session}"))
        .unwrap_or_default();
    format!(
        "\"$ZYNK_BIN_PATH\" pane report-agent {target} --source {source} --agent {agent} \
         --state idle{session}"
    )
}

/// Run `command` in `pane`'s own shell and return the exit status it reported.
///
/// The point of the detour through the PTY is the peer credentials: the process
/// that opens the API socket is a child of the pane's shell, so the kernel places
/// it inside the pane's tree. Nothing about the request itself differs from one
/// the harness could send.
fn run_in_pane_for_status(fixture: &Fixture, pane: &str, what: &str, command: &str) -> i32 {
    // Every call gets its own marker. A pane keeps the previous command's output,
    // so a shared marker would be satisfied by the PREVIOUS run and hand back its
    // status — which is exactly how a refusal can read as an acceptance.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let nonce = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let prefix = format!("__zynk_rc{nonce}_");
    // The marker is quote-split inside the printf FORMAT, so the shell's echo of
    // the command line cannot satisfy the wait — only the printf output can.
    let line = format!("{command}; printf '__zynk''_rc{nonce}_%s__\\n' \"$?\"");
    run_in_pane_until_ready(fixture, pane, what, &line, &prefix);
    let text = pane_recent_text(&fixture.socket_path, pane);
    let start = text
        .rfind(&prefix)
        .unwrap_or_else(|| panic!("{what}: no rc marker in pane text: {text:?}"))
        + prefix.len();
    let rest = &text[start..];
    let end = rest
        .find("__")
        .unwrap_or_else(|| panic!("{what}: unterminated rc marker in pane text: {text:?}"));
    rest[..end]
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("{what}: unparsable rc {:?} in {text:?}", &rest[..end]))
}

#[test]
fn an_identity_report_from_outside_the_pane_is_refused() {
    // Gate-3 B1 (SENT-R12-RECEIPT-001 / ARB-B70-RECEIPT-ORIGIN-001): before ADR 0014
    // any same-UID process could name any pane and be believed. The harness process
    // is outside every pane, which is exactly the shape the arbiter exploited.
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "outside-report");

    let refused = try_report_session(&fixture.socket_path, &pane, "pi", "outside-1");
    assert_eq!(
        refused["error"]["code"], "caller_outside_pane",
        "an out-of-pane identity report must be refused: {refused}"
    );
    let message = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&pane) && message.contains("ADR 0014"),
        "the refusal must name the pane and the decision: {message:?}"
    );
    // The principal is (pid, start time): the refusal must be about where the
    // caller IS, not about the pane failing to identify its own root, or a pane
    // that had quietly lost its principal would refuse everyone and read green
    // (ARCH-E8-ADR14-PID-REUSE-001).
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        assert!(message.contains("macOS cannot yet prove"), "{message:?}");
    } else {
        assert!(
            message.contains("is not inside pane"),
            "the refusal must be the caller's position, not a degraded pane root: {message:?}"
        );
    }

    // The state-report shape carries identity too, and is bound the same way.
    let refused_state = try_report_state(&fixture.socket_path, &pane, "pi", "outside-2");
    assert_eq!(
        refused_state["error"]["code"], "caller_outside_pane",
        "an out-of-pane state report must be refused: {refused_state}"
    );

    assert_eq!(
        pane_session_value(&fixture.socket_path, &pane),
        None,
        "a refused report must leave the pane with no session identity"
    );

    fixture.cleanup();
}

#[test]
fn an_identity_report_from_inside_the_pane_is_accepted() {
    // The other half of the rule: the binding refuses callers, not integrations.
    // A report made by a process the pane itself started is accepted, and the pane
    // becomes receipt-capable exactly as before.
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "inside-report");

    let status = run_in_pane_for_status(
        &fixture,
        &pane,
        "in-pane identity report",
        &in_pane_report_command(&pane, "zynk:pi", "pi", Some("inside-1")),
    );
    assert_eq!(status, 0, "the in-pane report must be accepted");
    assert_eq!(
        pane_session_value(&fixture.socket_path, &pane).as_deref(),
        Some("inside-1"),
    );

    fixture.cleanup();
}

#[test]
fn a_pane_process_may_claim_its_own_pane_but_not_another() {
    // The arbiter's shape, stated as the rule ADR 0014 actually makes: a plain,
    // passive process in a pane — no agent, nothing detected — IS a trusted
    // principal for ITS OWN pane, by design. What it may not do is speak for a
    // pane it is not inside, which is what made the finding a blocker.
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let own = create_root_pane(&fixture.socket_path, "own-pane");
    let other = create_root_pane(&fixture.socket_path, "other-pane");

    let mine = run_in_pane_for_status(
        &fixture,
        &own,
        "report for its own pane",
        &in_pane_report_command(&own, "zynk:pi", "pi", Some("own-1")),
    );
    assert_eq!(mine, 0, "a pane's own process may claim that pane");
    assert_eq!(
        pane_session_value(&fixture.socket_path, &own).as_deref(),
        Some("own-1"),
    );

    let theirs = run_in_pane_for_status(
        &fixture,
        &own,
        "report for another pane",
        &in_pane_report_command(&other, "zynk:pi", "pi", Some("other-1")),
    );
    assert_ne!(theirs, 0, "a pane's process must not claim another pane");
    assert_eq!(
        pane_session_value(&fixture.socket_path, &other),
        None,
        "the other pane must be untouched"
    );

    fixture.cleanup();
}

#[test]
fn a_reparented_reporter_is_refused() {
    // A hook that double-forks leaves the pane's tree: its parent dies, it is
    // reparented to init or to a subreaper, and its ancestry no longer reaches the
    // pane. ADR 0014 refuses that fail-closed, and says integrations must keep
    // their reporters in the tree.
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "reparented-report");
    let result_file = fixture.base.join("detached-report.txt");
    let command = in_pane_report_command(&pane, "zynk:pi", "pi", Some("detached-1"));

    // Exec a new shell so $$ identifies the reporter, not its enclosing shell.
    // The launcher exits only once the reporter has observed its original PPID.
    let launcher = fixture.base.join("launch-reporter.sh");
    fs::write(
        &launcher,
        r#"root=${0%/*}
(trap '' HUP; exec /bin/sh "$root/reporter.sh" "$$") </dev/null >/dev/null 2>&1 &
i=0
while [ ! -f "$root/reporter-armed" ]; do
    [ "$i" -lt 100 ] || exit 1
    /bin/sleep 0.02
    i=$((i+1))
done
"#,
    )
    .unwrap();
    fs::write(
        fixture.base.join("reporter.sh"),
        format!(
            r#"root=${{0%/*}}
exec >"$root/detached-report.txt" 2>&1
ppid() {{ /bin/ps -o ppid= -p "$$" | /usr/bin/tr -d '[:space:]'; }}
before=$(ppid)
[ "$before" = "$1" ] || {{ printf 'original PPID: expected %s, got %s\n' "$1" "$before"; exit 1; }}
: >"$root/reporter-armed"
i=0
while :; do
    after=$(ppid)
    [ -n "$after" ] || exit 1
    [ "$after" = "$before" ] || break
    [ "$i" -lt 100 ] || exit 1
    /bin/sleep 0.02
    i=$((i+1))
done
printf 'reparented from %s to %s\n' "$before" "$after"
{command}
printf 'rc=%s\n' "$?"
"#
        ),
    )
    .unwrap();
    let detach = format!(
        "/bin/sh '{}'",
        launcher.to_str().unwrap().replace('\'', "'\\''")
    );
    let spawned = run_in_pane_for_status(&fixture, &pane, "spawn a detached reporter", &detach);
    assert_eq!(spawned, 0, "the detaching shell itself must succeed");

    let deadline = Instant::now() + Duration::from_secs(20);
    let outcome = loop {
        if let Ok(text) = fs::read_to_string(&result_file) {
            if text.contains("rc=") {
                break text;
            }
        }
        assert!(
            Instant::now() < deadline,
            "the detached reporter never finished; file: {:?}",
            fs::read_to_string(&result_file).ok()
        );
        std::thread::sleep(Duration::from_millis(50));
    };

    assert!(outcome.contains("reparented from "), "{outcome:?}");
    assert!(
        outcome.contains("caller_outside_pane"),
        "a reparented reporter must be refused: {outcome:?}"
    );
    assert!(
        !outcome.contains("rc=0"),
        "a reparented reporter must not exit 0: {outcome:?}"
    );
    assert!(outcome.contains("is not inside pane"), "{outcome:?}");
    assert_eq!(
        pane_session_value(&fixture.socket_path, &pane),
        None,
        "a refused report must leave the pane with no session identity"
    );

    fixture.cleanup();
}

#[test]
fn a_receipt_from_outside_the_receiver_pane_is_refused() {
    // ADR 0002 Decision 4 gets a principal: the ids may all match and the receiver
    // may be the right pane, and a receipt is still refused when the caller is not
    // inside that pane. The message stays `submitted`, and NO delivery event is
    // written — a refused receipt records nothing at all.
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "receipt-outside");
    assert_eq!(
        run_in_pane_for_status(
            &fixture,
            &pane,
            "establish the receiver identity",
            &in_pane_report_command(&pane, "hook", "codex", None),
        ),
        0
    );

    let sent = agent_send_codex(&fixture, "addressed to a pane the caller is not inside");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();

    let refused = send_json(&fixture.socket_path, &receipt_request(&sent, &pane));
    assert_eq!(
        refused["error"]["code"], "caller_outside_pane",
        "a receipt from outside the receiver pane must be refused: {refused}"
    );
    assert_eq!(
        latest_event(&fixture, &message_id).0,
        "submitted",
        "a refused receipt must leave the message submitted"
    );

    fixture.cleanup();
}

#[test]
fn a_receipt_from_inside_the_receiver_pane_is_received() {
    // And the accepted half, end to end on the real socket: the receiver pane's own
    // process receipts its own message, and the delivery event records the truthful
    // provenance `pane_tree` (ADR 0014 Decision 2) rather than a claim that an
    // integration ran.
    let _guard = test_lock();
    let fixture = spawn_untrusted_fixture();
    let pane = create_root_pane(&fixture.socket_path, "receipt-inside");
    assert_eq!(
        run_in_pane_for_status(
            &fixture,
            &pane,
            "establish the receiver identity",
            &in_pane_report_command(&pane, "hook", "codex", None),
        ),
        0
    );

    let sent = agent_send_codex(&fixture, "receipted from inside the pane");
    let message_id = sent["message_id"].as_str().expect("message_id").to_string();
    let conversation_id = sent["conversation_id"].as_str().expect("conversation_id");
    let conversation_seq = sent["conversation_seq"]
        .as_i64()
        .expect("conversation_seq")
        .to_string();
    let runtime_session_id = sent["runtime_session_id"]
        .as_str()
        .expect("runtime_session_id");
    let socket_namespace = sent["socket_namespace"].as_str().expect("socket_namespace");

    let receipt = format!(
        "\"$ZYNK_BIN_PATH\" zynk message-received --pane-id {pane} --message-id {message_id} \
         --conversation-id {conversation_id} --conversation-seq {conversation_seq} \
         --runtime-session-id {runtime_session_id} --socket-namespace {socket_namespace}"
    );
    assert_eq!(
        run_in_pane_for_status(&fixture, &pane, "in-pane receipt", &receipt),
        0,
        "the receiver pane's own process must be able to receipt"
    );

    assert_eq!(
        latest_event(&fixture, &message_id),
        ("received".to_string(), "pane_tree".to_string()),
        "an accepted receipt records the pane-tree provenance"
    );

    fixture.cleanup();
}
