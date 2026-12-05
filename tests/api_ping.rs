// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
mod support;

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use support::{
    cleanup_test_base, register_runtime_dir, register_spawned_zynk_pid, unregister_spawned_zynk_pid,
};

fn unique_test_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    support::test_root().join(format!("hapi-{}-{nanos}", std::process::id()))
}

struct SpawnedZynk {
    _master: Option<Box<dyn MasterPty + Send>>,
    child: Box<dyn Child + Send + Sync>,
}

impl SpawnedZynk {
    fn close_master(&mut self) {
        drop(self._master.take());
    }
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

fn test_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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

fn wait_for_path(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("path did not appear at {}", path.display());
}

fn spawn_zynk(config_home: &Path, runtime_dir: &Path, socket_path: &Path) -> SpawnedZynk {
    spawn_zynk_with_options(config_home, runtime_dir, socket_path, None, "/bin/sh")
}

fn spawn_zynk_with_path(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
    path_override: Option<&Path>,
) -> SpawnedZynk {
    spawn_zynk_with_options(
        config_home,
        runtime_dir,
        socket_path,
        path_override,
        "/bin/sh",
    )
}

fn spawn_zynk_with_shell(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
    shell: &str,
) -> SpawnedZynk {
    spawn_zynk_with_options(config_home, runtime_dir, socket_path, None, shell)
}

fn a2_session_after_owned_pane_exit(interrupted: bool) -> Option<serde_json::Value> {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket = runtime_dir.join("zynk.sock");
    let mut server = spawn_zynk_with_shell(&config_home, &runtime_dir, &socket, "/bin/sh");
    wait_for_socket(&socket, Duration::from_secs(5));
    let created = send_request(
        &socket,
        &serde_json::json!({"id":"create", "method":"workspace.create", "params":{"cwd":base,"focus":true}}).to_string(),
    );
    let pane = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    let submitted = send_request(
        &socket,
        &serde_json::json!({"id":"owned-exit", "method":"pane.send_input", "params":{
            "pane_id":pane,
            "text":if interrupted { "trap - HUP; kill -HUP \"$$\"" } else { "exit 0" },
            "keys":["Enter"],
        }})
        .to_string(),
    );
    assert_eq!(submitted["result"]["type"], "ok", "{submitted}");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let panes = send_request(
            &socket,
            r#"{"id":"panes","method":"pane.list","params":{}}"#,
        );
        if panes["result"]["panes"]
            .as_array()
            .is_some_and(Vec::is_empty)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "owned pane was not removed: {panes}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let stopped = send_request(
        &socket,
        r#"{"id":"stop","method":"server.stop","params":{}}"#,
    );
    assert_eq!(stopped["result"]["type"], "ok");
    server.close_master();
    server.child.wait().unwrap();
    let bytes = fs::read(config_home.join("zynk-dev/session.json"));
    cleanup_spawned_zynk(server, base);
    match bytes {
        Ok(bytes) => Some(serde_json::from_slice(&bytes).unwrap()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("cannot read the owned session snapshot: {error}"),
    }
}

#[test]
fn a2_interrupted_pane_exit_keeps_the_confirmed_layout_on_shutdown() {
    let snapshot = a2_session_after_owned_pane_exit(true).expect("interrupted layout was erased");
    assert_eq!(snapshot["workspaces"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        snapshot["workspaces"][0]["tabs"][0]["panes"]
            .as_object()
            .map(serde_json::Map::len),
        Some(1)
    );
}

#[test]
fn a2_normal_pane_exit_does_not_restore_the_closed_layout() {
    assert!(a2_session_after_owned_pane_exit(false).is_none());
}

fn spawn_zynk_with_options(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
    path_override: Option<&Path>,
    shell: &str,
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
    // ADR 0014 debug seam: identity reports and receipts are accepted only from the
    // TARGET pane's process tree, and this harness process is outside every pane. The
    // seam makes this server treat each accepted connection as the pane's own child.
    // It is compiled only under `#[cfg(debug_assertions)]`, so it cannot exist in a
    // release binary, and the tests that must exercise the REAL binding spawn a
    // server without it.
    cmd.env("ZYNK_TEST_TRUST_PEER_PID", "pane-child");
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("ZYNK_SOCKET_PATH", socket_path);
    cmd.env_remove("ZYNK_CLIENT_SOCKET_PATH");
    // #117 DB isolation: the server migrates the global DB at startup. Pin it to an
    // isolated per-test sqlite home AND scrub any inherited live ZYNK_HOME so a live
    // value can never leak in — the server can never touch ~/.zynk.
    cmd.env("ZYNK_SQLITE_HOME", config_home.join("sqlite"));
    cmd.env_remove("ZYNK_HOME");
    cmd.env("SHELL", shell);
    cmd.env_remove("ZYNK_ENV");
    cmd.env_remove("ZYNK_STARTUP_CWD");
    if let Some(path) = path_override {
        cmd.env("PATH", path);
    }

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_zynk_pid(child.process_id());

    SpawnedZynk {
        _master: Some(pair.master),
        child,
    }
}

struct JsonLineReader {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl JsonLineReader {
    fn connect(socket_path: &Path) -> Self {
        Self {
            stream: UnixStream::connect(socket_path).unwrap(),
            buf: Vec::new(),
        }
    }

    fn send_line(&mut self, json: &str) {
        self.stream.write_all(json.as_bytes()).unwrap();
        self.stream.write_all(b"\n").unwrap();
        self.stream.flush().unwrap();
    }

    fn read_json_line(&mut self, timeout: Duration) -> serde_json::Value {
        self.try_read_json_line(timeout)
            .unwrap_or_else(|| panic!("timed out waiting for json line"))
    }

    fn try_read_json_line(&mut self, timeout: Duration) -> Option<serde_json::Value> {
        let deadline = Instant::now() + timeout;
        self.stream.set_nonblocking(true).unwrap();

        loop {
            if Instant::now() >= deadline {
                self.stream.set_nonblocking(false).unwrap();
                return None;
            }

            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line = String::from_utf8(self.buf.drain(..=pos).collect()).unwrap();
                self.stream.set_nonblocking(false).unwrap();
                return Some(serde_json::from_str(&line).unwrap());
            }

            let mut bytes = [0u8; 256];
            match self.stream.read(&mut bytes) {
                Ok(0) => panic!("stream closed while waiting for json line"),
                Ok(n) => self.buf.extend_from_slice(&bytes[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("failed to read json line: {err}"),
            }
        }
    }
}

fn send_request(socket_path: &Path, json: &str) -> serde_json::Value {
    let mut reader = JsonLineReader::connect(socket_path);
    reader.send_line(json);
    reader.read_json_line(Duration::from_secs(5))
}

fn pane_request(socket_path: &Path, caller: &str, request: &str) -> serde_json::Value {
    support::pane_authority::request_from_pane(
        socket_path,
        env!("CARGO_BIN_EXE_zynk"),
        caller,
        request,
    )
}

fn open_subscription(socket_path: &Path, json: &str) -> JsonLineReader {
    let mut reader = JsonLineReader::connect(socket_path);
    reader.send_line(json);
    reader
}

fn wait_for_event(
    reader: &mut JsonLineReader,
    expected: &str,
    timeout: Duration,
) -> serde_json::Value {
    wait_for_event_matching(reader, expected, timeout, |_| true)
}

fn wait_for_event_matching<F>(
    reader: &mut JsonLineReader,
    expected: &str,
    timeout: Duration,
    mut matches: F,
) -> serde_json::Value
where
    F: FnMut(&serde_json::Value) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let value = reader.read_json_line(remaining.max(Duration::from_millis(1)));
        if value["event"] == expected && matches(&value) {
            return value;
        }
    }
}

fn wait_for_events(
    reader: &mut JsonLineReader,
    expected: &[&str],
    timeout: Duration,
) -> Vec<serde_json::Value> {
    let deadline = Instant::now() + timeout;
    let mut remaining = expected.to_vec();
    let mut events = Vec::new();
    while !remaining.is_empty() {
        let remaining_timeout = deadline.saturating_duration_since(Instant::now());
        let value = reader.read_json_line(remaining_timeout.max(Duration::from_millis(1)));
        let Some(event) = value["event"].as_str() else {
            continue;
        };
        if let Some(index) = remaining.iter().position(|expected| *expected == event) {
            remaining.remove(index);
            events.push(value);
        }
    }
    events
}

fn event_by_kind<'a>(events: &'a [serde_json::Value], kind: &str) -> &'a serde_json::Value {
    events
        .iter()
        .find(|event| event["event"] == kind)
        .unwrap_or_else(|| panic!("missing event {kind}"))
}

#[test]
fn ping_over_socket_returns_version() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");

    let child = spawn_zynk(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let value = send_request(
        &socket_path,
        r#"{"id":"req_1","method":"ping","params":{}}"#,
    );
    assert_eq!(value["id"], "req_1");
    assert_eq!(value["result"]["type"], "pong");
    assert_eq!(value["result"]["version"], env!("CARGO_PKG_VERSION"));
    // Intentionally hardcoded so wire protocol bumps require updating this test.
    // Changing this value means old clients/servers are no longer compatible.
    assert_eq!(value["result"]["protocol"], 20);

    cleanup_spawned_zynk(child, base);
}

#[test]
fn server_reload_agent_manifests_reports_runtime_override() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");

    let child = spawn_zynk(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    // zynk fork: app_dir_name() is "zynk-dev" in debug (upstream used "zynk-dev"); the override
    // dir must match what the server reads. See docs/zynk/fork-patch-ledger.md.
    let override_dir = config_home.join("zynk-dev").join("agent-detection");
    fs::create_dir_all(&override_dir).unwrap();
    let override_path = override_dir.join("codex.toml");
    fs::write(
        &override_path,
        r#"
id = "codex"

[[rules]]
id = "reload_marker"
state = "blocked"
contains = ["server-reload-marker"]
"#,
    )
    .unwrap();

    let response = send_request(
        &socket_path,
        r#"{"id":"reload_manifests","method":"server.reload_agent_manifests","params":{}}"#,
    );
    assert_eq!(response["id"], "reload_manifests");
    assert_eq!(response["result"]["type"], "agent_manifest_reload");
    let manifests = response["result"]["manifests"].as_array().unwrap();
    let codex = manifests
        .iter()
        .find(|manifest| manifest["agent"] == "codex")
        .expect("codex manifest summary");
    assert_eq!(codex["source_kind"], "local override");
    assert_eq!(codex["source"], override_path.display().to_string());
    assert!(codex.get("warning").is_none());

    cleanup_spawned_zynk(child, base);
}

#[test]
fn workspace_list_and_create_round_trip() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");

    let child = spawn_zynk(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let empty = send_request(
        &socket_path,
        r#"{"id":"req_2","method":"workspace.list","params":{}}"#,
    );
    assert_eq!(empty["id"], "req_2");
    assert_eq!(empty["result"]["type"], "workspace_list");
    assert_eq!(empty["result"]["workspaces"].as_array().unwrap().len(), 0);

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_3","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    assert_eq!(created["id"], "req_3");
    assert_eq!(created["result"]["type"], "workspace_created");
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let active_tab_id = created["result"]["workspace"]["active_tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    let root_pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let root_terminal_id = created["result"]["root_pane"]["terminal_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(root_terminal_id.starts_with("term_"));
    assert_ne!(root_terminal_id, root_pane_id);
    assert_eq!(created["result"]["workspace"]["number"], 1);
    assert_eq!(created["result"]["workspace"]["focused"], true);
    assert_eq!(created["result"]["workspace"]["tab_count"], 1);
    assert_eq!(created["result"]["tab"]["tab_id"], active_tab_id);
    assert_eq!(created["result"]["root_pane"]["tab_id"], active_tab_id);
    assert_eq!(active_tab_id, format!("{workspace_id}:t1"));

    let listed = send_request(
        &socket_path,
        r#"{"id":"req_4","method":"workspace.list","params":{}}"#,
    );
    let workspaces = listed["result"]["workspaces"].as_array().unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["workspace_id"], workspace_id);

    let fetched = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_5","method":"workspace.get","params":{{"workspace_id":"{}"}}}}"#,
            workspace_id
        ),
    );
    assert_eq!(fetched["result"]["workspace"]["workspace_id"], workspace_id);

    let panes = send_request(
        &socket_path,
        r#"{"id":"req_6","method":"pane.list","params":{}}"#,
    );
    let panes = panes["result"]["panes"].as_array().unwrap();
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0]["workspace_id"], workspace_id);
    assert_eq!(panes[0]["tab_id"], active_tab_id);
    let pane_id = panes[0]["pane_id"].as_str().unwrap().to_string();
    assert_eq!(pane_id, root_pane_id);
    assert_eq!(panes[0]["terminal_id"], root_terminal_id);
    let legacy_pane_id = format!("{workspace_id}-1");

    let pane = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_7","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(pane["result"]["pane"]["pane_id"], pane_id);
    assert_eq!(pane["result"]["pane"]["terminal_id"], root_terminal_id);

    let read = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_8","method":"pane.read","params":{{"pane_id":"{}","source":"visible"}}}}"#,
            legacy_pane_id
        ),
    );
    assert_eq!(read["result"]["read"]["pane_id"], pane_id);
    assert_eq!(read["result"]["read"]["tab_id"], active_tab_id);
    assert!(read["result"]["read"]["text"].is_string());

    let send_text = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_9","method":"pane.send_text","params":{{"pane_id":"{}","text":"echo alpha; echo beta; echo gamma"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_text["result"]["type"], "ok");

    let send_enter = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_10","method":"pane.send_keys","params":{{"pane_id":"{}","keys":["Enter"]}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_enter["result"]["type"], "ok");

    let waited = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_11","method":"pane.wait_for_output","params":{{"pane_id":"{}","source":"recent","lines":40,"match":{{"type":"substring","value":"gamma"}},"timeout_ms":2000}}}}"#,
            legacy_pane_id
        ),
    );
    assert_eq!(waited["result"]["type"], "output_matched");
    assert_eq!(waited["result"]["pane_id"], pane_id);
    assert_eq!(waited["result"]["read"]["pane_id"], pane_id);
    assert!(waited["result"]["matched_line"]
        .as_str()
        .unwrap()
        .contains("gamma"));

    let recent = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_12","method":"pane.read","params":{{"pane_id":"{}","source":"recent","lines":50}}}}"#,
            pane_id
        ),
    );
    let recent_text = recent["result"]["read"]["text"].as_str().unwrap();
    assert!(recent_text.contains("beta") || recent_text.contains("gamma"));
    assert!(waited["result"]["read"]["text"]
        .as_str()
        .unwrap()
        .contains("gamma"));

    let send_input = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_12b","method":"pane.send_input","params":{{"pane_id":"{}","text":"echo delta","keys":["Enter"]}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_input["result"]["type"], "ok");

    let waited_delta = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_12c","method":"pane.wait_for_output","params":{{"pane_id":"{}","source":"recent","lines":40,"match":{{"type":"substring","value":"delta"}},"timeout_ms":2000}}}}"#,
            pane_id
        ),
    );
    assert_eq!(waited_delta["result"]["type"], "output_matched");
    assert_eq!(waited_delta["result"]["pane_id"], pane_id);
    assert_eq!(waited_delta["result"]["read"]["pane_id"], pane_id);
    assert!(waited_delta["result"]["matched_line"]
        .as_str()
        .unwrap()
        .contains("delta"));

    let waited_regex = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_13","method":"pane.wait_for_output","params":{{"pane_id":"{}","source":"recent","lines":40,"match":{{"type":"regex","value":"alp.*gamma"}},"timeout_ms":2000}}}}"#,
            pane_id
        ),
    );
    assert_eq!(waited_regex["result"]["type"], "output_matched");
    assert_eq!(waited_regex["result"]["pane_id"], pane_id);
    assert_eq!(waited_regex["result"]["read"]["pane_id"], pane_id);
    assert!(waited_regex["result"]["matched_line"]
        .as_str()
        .unwrap()
        .contains("alpha"));

    let timeout = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_14","method":"pane.wait_for_output","params":{{"pane_id":"{}","source":"recent","lines":10,"match":{{"type":"substring","value":"definitely-not-there"}},"timeout_ms":200}}}}"#,
            pane_id
        ),
    );
    assert_eq!(timeout["error"]["code"], "timeout");

    cleanup_spawned_zynk(child, base);
}

#[test]
fn tab_methods_round_trip_over_socket() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");

    let child = spawn_zynk(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_t1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let first_tab_id = created["result"]["workspace"]["active_tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(first_tab_id, format!("{workspace_id}:t1"));

    let tab_created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_t2","method":"tab.create","params":{{"workspace_id":"{}","focus":true}}}}"#,
            workspace_id
        ),
    );
    assert_eq!(tab_created["result"]["type"], "tab_created");
    let second_tab_id = tab_created["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    let second_root_pane_id = tab_created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let second_root_terminal_id = tab_created["result"]["root_pane"]["terminal_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(second_root_terminal_id.starts_with("term_"));
    assert_ne!(second_root_terminal_id, second_root_pane_id);
    assert_eq!(second_tab_id, format!("{workspace_id}:t2"));
    assert_eq!(tab_created["result"]["tab"]["focused"], true);
    assert_eq!(tab_created["result"]["root_pane"]["tab_id"], second_tab_id);

    let tab_list = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_t3","method":"tab.list","params":{{"workspace_id":"{}"}}}}"#,
            workspace_id
        ),
    );
    let tabs = tab_list["result"]["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0]["tab_id"], first_tab_id);

    let panes = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_t3b","method":"pane.list","params":{{"workspace_id":"{}"}}}}"#,
            workspace_id
        ),
    );
    let panes = panes["result"]["panes"].as_array().unwrap();
    assert!(panes.iter().any(|pane| {
        pane["pane_id"] == second_root_pane_id && pane["terminal_id"] == second_root_terminal_id
    }));
    assert_eq!(tabs[1]["tab_id"], second_tab_id);

    let tab_get = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_t4","method":"tab.get","params":{{"tab_id":"{}"}}}}"#,
            second_tab_id
        ),
    );
    assert_eq!(tab_get["result"]["tab"]["tab_id"], second_tab_id);

    let renamed = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_t5","method":"tab.rename","params":{{"tab_id":"{}","label":"logs"}}}}"#,
            second_tab_id
        ),
    );
    assert_eq!(renamed["result"]["tab"]["label"], "logs");

    let focused = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_t6","method":"tab.focus","params":{{"tab_id":"{}"}}}}"#,
            first_tab_id
        ),
    );
    assert_eq!(focused["result"]["tab"]["tab_id"], first_tab_id);
    assert_eq!(focused["result"]["tab"]["focused"], true);

    let closed = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_t7","method":"tab.close","params":{{"tab_id":"{}"}}}}"#,
            second_tab_id
        ),
    );
    assert_eq!(closed["result"]["type"], "ok");

    cleanup_spawned_zynk(child, base);
}

#[test]
fn pane_info_reports_foreground_cwd_without_changing_pane_cwd() {
    let _lock = test_lock();
    let mut fixture = FollowCwdServer {
        base: unique_test_dir(),
        server: None,
    };
    let base = fixture.base.clone();
    let foreground = base.join("foreground-process");
    let marker = base.join("foreground-ready");
    let pid_file = base.join("foreground.pid");
    fs::create_dir_all(&foreground).unwrap();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");

    fixture.server = Some(spawn_zynk_with_shell(
        &config_home,
        &runtime_dir,
        &socket_path,
        "/bin/bash",
    ));
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"fg_ws","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    support::pane_authority::prepare_for_agent(&socket_path, env!("CARGO_BIN_EXE_zynk"), &pane_id);
    let command = format!(
        "/bin/sh -c 'cd {} && printf %s $$ > {} && pwd -P > {} && touch {} && sleep 30'",
        foreground.display(),
        pid_file.display(),
        base.join("foreground.cwd").display(),
        marker.display()
    );
    let send_text = send_request(
        &socket_path,
        &serde_json::json!({
            "id": "fg_send",
            "method": "pane.send_text",
            "params": {
                "pane_id": pane_id,
                "text": command,
            },
        })
        .to_string(),
    );
    assert_eq!(send_text["result"]["type"], "ok");
    let send_enter = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"fg_enter","method":"pane.send_keys","params":{{"pane_id":"{}","keys":["Enter"]}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_enter["result"]["type"], "ok");
    wait_for_path(&marker, Duration::from_secs(5));

    let foreground_pid: u32 = fs::read_to_string(&pid_file).unwrap().parse().unwrap();
    assert_eq!(
        fs::read_to_string(base.join("foreground.cwd"))
            .unwrap()
            .trim_end(),
        foreground.to_str().unwrap()
    );
    assert_eq!(unsafe { libc::kill(foreground_pid as i32, 0) }, 0);

    let pane = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"fg_pane","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(pane["result"]["pane"]["cwd"], base.display().to_string());
    assert_eq!(
        pane["result"]["pane"]["foreground_cwd"],
        foreground.display().to_string()
    );

    let panes = send_request(
        &socket_path,
        r#"{"id":"fg_panes","method":"pane.list","params":{}}"#,
    );
    assert_eq!(
        panes["result"]["panes"][0]["cwd"],
        base.display().to_string()
    );
    assert_eq!(
        panes["result"]["panes"][0]["foreground_cwd"],
        foreground.display().to_string()
    );

    let reported = pane_request(
        &socket_path,
        &pane_id,
        &format!(
            r#"{{"id":"fg_report","method":"pane.report_agent","params":{{"pane_id":"{}","source":"test","agent":"probe","state":"working"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(reported["result"]["type"], "ok");

    let agents = send_request(
        &socket_path,
        r#"{"id":"fg_agents","method":"agent.list","params":{}}"#,
    );
    assert_eq!(
        agents["result"]["agents"][0]["cwd"],
        base.display().to_string()
    );
    assert_eq!(
        agents["result"]["agents"][0]["foreground_cwd"],
        foreground.display().to_string()
    );

    let split = send_request(
        &socket_path,
        &serde_json::json!({
            "id": "fg_split",
            "method": "pane.split",
            "params": {
                "target_pane_id": pane_id,
                "direction": "right",
                "focus": false,
            },
        })
        .to_string(),
    );
    assert_eq!(
        split["result"]["pane"]["cwd"],
        foreground.display().to_string()
    );

    let tab = send_request(
        &socket_path,
        &serde_json::json!({
            "id": "fg_tab",
            "method": "tab.create",
            "params": {
                "workspace_id": workspace_id,
                "focus": false,
            },
        })
        .to_string(),
    );
    assert_eq!(
        tab["result"]["root_pane"]["cwd"],
        foreground.display().to_string()
    );

    let explicit = send_request(
        &socket_path,
        &serde_json::json!({
            "id": "fg_explicit_tab",
            "method": "tab.create",
            "params": {
                "workspace_id": workspace_id,
                "cwd": base,
                "focus": false,
            },
        })
        .to_string(),
    );
    assert_eq!(
        explicit["result"]["root_pane"]["cwd"],
        base.display().to_string()
    );

    drop(fixture);
}

#[test]
fn new_terminal_cwd_follow_prefers_distinct_foreground_leader() {
    assert_new_terminal_cwd_follow(false);
}

#[test]
fn new_terminal_cwd_follow_ignores_nonleader_group_member_cwd() {
    assert_new_terminal_cwd_follow(true);
}

struct FollowCwdServer {
    base: PathBuf,
    server: Option<SpawnedZynk>,
}

impl Drop for FollowCwdServer {
    fn drop(&mut self) {
        if thread::panicking() {
            if let Some(server) = self.server.as_mut() {
                eprintln!(
                    "follow fixture server status: {:?}",
                    server.child.try_wait()
                );
                if let Some(fd) = server._master.as_ref().unwrap().as_raw_fd() {
                    // SAFETY: only the fixture-owned PTY master is made nonblocking.
                    let nonblocking = unsafe {
                        let flags = libc::fcntl(fd, libc::F_GETFL);
                        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
                    };
                    if nonblocking {
                        if let Ok(reader) = server._master.as_ref().unwrap().try_clone_reader() {
                            let mut bytes = Vec::new();
                            let result = reader.take(64 * 1024).read_to_end(&mut bytes);
                            eprintln!(
                                "follow fixture server PTY read={result:?}: {}",
                                String::from_utf8_lossy(&bytes)
                            );
                        }
                    }
                }
            }
        }
        if let Ok(mut stream) = UnixStream::connect(self.base.join("runtime/zynk.sock")) {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = stream.write_all(
                b"{\"id\":\"follow_cleanup\",\"method\":\"server.stop\",\"params\":{}}\n",
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if self
                    .server
                    .as_mut()
                    .is_none_or(|server| !matches!(server.child.try_wait(), Ok(None)))
                {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        drop(self.server.take());
        cleanup_test_base(&self.base);
    }
}

fn assert_new_terminal_cwd_follow(leader_matches_shell: bool) {
    let _lock = test_lock();
    let mut fixture = FollowCwdServer {
        base: unique_test_dir(),
        server: None,
    };
    let base = &fixture.base;
    let shell_cwd = base.join("shell");
    let leader_cwd = if leader_matches_shell {
        shell_cwd.clone()
    } else {
        base.join("leader")
    };
    let helper_cwd = base.join("helper");
    let other_cwd = base.join("other");
    for dir in [&shell_cwd, &leader_cwd, &helper_cwd, &other_cwd] {
        fs::create_dir_all(dir).unwrap();
    }
    let script = base.join("leader.sh");
    fs::write(&script, format!(
        "cd '{}' || exit 1\nprintf %s $$ > '{base}/leader.pid'\npwd -P > '{base}/leader.cwd'\n(cd '{}' && pwd -P > '{base}/helper.cwd' && touch '{base}/helper.ready' && exec sleep 30) &\nprintf %s $! > '{base}/helper.pid'\nwhile [ ! -e '{base}/helper.ready' ]; do sleep 0.01; done\ntouch '{base}/leader.ready'\nwait\n",
        leader_cwd.display(), helper_cwd.display(), base = base.display()
    )).unwrap();
    let socket = base.join("runtime/zynk.sock");
    fixture.server = Some(spawn_zynk_with_shell(
        &base.join("config"),
        &base.join("runtime"),
        &socket,
        "/bin/bash",
    ));
    wait_for_socket(&socket, Duration::from_secs(5));
    let call = |method: &str, params: serde_json::Value| {
        let response = send_request(
            &socket,
            &serde_json::json!({
                "id": "follow", "method": method, "params": params,
            })
            .to_string(),
        );
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    };
    let source = call(
        "workspace.create",
        serde_json::json!({"cwd": shell_cwd, "focus": true}),
    );
    let pane_id = source["root_pane"]["pane_id"].as_str().unwrap();
    let workspace_id = source["workspace"]["workspace_id"].as_str().unwrap();
    call(
        "pane.send_text",
        serde_json::json!({"pane_id": pane_id, "text": format!(
            "printf %s $$ > '{base}/shell.pid'; pwd -P > '{base}/shell.cwd'; /bin/sh '{}'",
            script.display(), base = base.display()
        )}),
    );
    call(
        "pane.send_keys",
        serde_json::json!({"pane_id": pane_id, "keys": ["Enter"]}),
    );
    wait_for_path(&base.join("leader.ready"), Duration::from_secs(5));
    let pid = |name: &str| -> i32 {
        fs::read_to_string(base.join(format!("{name}.pid")))
            .unwrap()
            .parse()
            .unwrap()
    };
    let (shell, leader, helper) = (pid("shell"), pid("leader"), pid("helper"));
    let observed: Vec<_> = [("shell", shell), ("leader", leader), ("helper", helper)]
        .into_iter()
        .map(|(name, pid)| {
            let status = std::process::Command::new("/bin/ps")
                .args(["-p", &pid.to_string(), "-o", "pgid=", "-o", "tpgid="])
                .env("LC_ALL", "C")
                .output()
                .unwrap();
            assert!(status.status.success(), "ps for {pid}: {:?}", status);
            let fields: Vec<i32> = std::str::from_utf8(&status.stdout)
                .unwrap()
                .split_whitespace()
                .map(|value| value.parse().unwrap())
                .collect();
            let [group, foreground] = fields.as_slice() else {
                panic!("ps for {pid} returned unexpected columns: {fields:?}");
            };
            // Each fixture records its physical CWD before announcing readiness.
            let cwd = fs::read_to_string(base.join(format!("{name}.cwd"))).unwrap();
            (
                pid,
                *group,
                *foreground,
                PathBuf::from(cwd.trim_end_matches('\n')),
            )
        })
        .collect();
    assert_ne!(shell, leader, "{observed:?}");
    assert_ne!(leader, helper, "{observed:?}");
    assert_eq!(
        observed,
        vec![
            (shell, shell, leader, shell_cwd.clone()),
            (leader, leader, leader, leader_cwd.clone()),
            (helper, leader, leader, helper_cwd.clone()),
        ]
    );
    let expected_foreground = if leader_matches_shell {
        &helper_cwd
    } else {
        &leader_cwd
    };
    assert_ne!(expected_foreground, &shell_cwd, "{observed:?}");
    let expected_foreground = expected_foreground.to_str().unwrap();
    let request = serde_json::json!({
        "id": "follow", "method": "pane.get", "params": {"pane_id": pane_id},
    })
    .to_string();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut last_foreground = serde_json::Value::Null;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "expected foreground CWD {expected_foreground:?}; last={last_foreground}; {observed:?}"
        );
        let mut reader = JsonLineReader::connect(&socket);
        reader.send_line(&request);
        let response = reader.try_read_json_line(remaining).unwrap_or_else(|| {
            panic!("no pane.get response; expected {expected_foreground:?}; last={last_foreground}; {observed:?}")
        });
        assert!(response.get("error").is_none(), "{response}; {observed:?}");
        let pane = &response["result"]["pane"];
        assert_eq!(pane["cwd"], shell_cwd.to_str().unwrap(), "{observed:?}");
        last_foreground = pane["foreground_cwd"].clone();
        if last_foreground.as_str() == Some(expected_foreground) {
            break;
        }
        // Only the nonleader observation reads the warm membership cache.
        assert!(
            leader_matches_shell,
            "expected leader CWD {expected_foreground:?}; last={last_foreground}; {observed:?}"
        );
        thread::sleep(
            Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    let other = call(
        "workspace.create",
        serde_json::json!({"cwd": other_cwd, "focus": true}),
    );
    let focused = other["root_pane"]["pane_id"].clone();
    let mut actual = Vec::new();
    for explicit in [false, true] {
        let mut params =
            serde_json::json!({"target_pane_id": pane_id, "direction": "right", "focus": false});
        if explicit {
            params["cwd"] = serde_json::json!(other_cwd);
        }
        actual.push(call("pane.split", params)["pane"]["cwd"].clone());
        let mut params = serde_json::json!({"workspace_id": workspace_id, "focus": false});
        if explicit {
            params["cwd"] = serde_json::json!(other_cwd);
        }
        actual.push(call("tab.create", params)["root_pane"]["cwd"].clone());
    }
    let listed = call("pane.list", serde_json::json!({}));
    let focused_panes: Vec<_> = listed["panes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|pane| pane["focused"] == true)
        .map(|pane| pane["pane_id"].clone())
        .collect();
    assert_eq!(focused_panes, vec![focused]);
    assert_eq!(
        actual,
        vec![
            serde_json::json!(leader_cwd),
            serde_json::json!(leader_cwd),
            serde_json::json!(other_cwd),
            serde_json::json!(other_cwd),
        ],
        "{observed:?}"
    );
}

#[test]
fn m839a_agent_start_names_existing_terminal_over_socket() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = test_lock();
    let mut fixture = FollowCwdServer {
        base: unique_test_dir(),
        server: None,
    };
    let socket = fixture.base.join("runtime/zynk.sock");
    let shell = m839_ordinary_fixture_shell(&fixture.base);
    let bin = fixture.base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::copy("/bin/cat", bin.join("codex")).unwrap();
    fs::set_permissions(bin.join("codex"), fs::Permissions::from_mode(0o700)).unwrap();
    fixture.server = Some(spawn_zynk_with_shell(
        &fixture.base.join("config"),
        &fixture.base.join("runtime"),
        &socket,
        &shell,
    ));
    wait_for_socket(&socket, Duration::from_secs(5));
    let call = |method: &str, params: serde_json::Value| {
        send_request(
            &socket,
            &serde_json::json!({"id":"m839-existing", "method":method, "params":params})
                .to_string(),
        )
    };
    let created = call(
        "workspace.create",
        serde_json::json!({"cwd":fixture.base, "focus":true}),
    );
    assert_eq!(created["result"]["type"], "workspace_created", "{created}");
    let pane = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    let original_terminal = created["result"]["root_pane"]["terminal_id"]
        .as_str()
        .unwrap();
    let ready = fixture.base.join("m839-shell-ready");
    let quote = |value: &Path| format!("'{}'", value.to_str().unwrap().replace('\'', "'\\''"));
    let setup = call(
        "pane.send_input",
        serde_json::json!({"pane_id":pane,
        "text":format!("export PATH={}; printf ready > {}", quote(&bin), quote(&ready)), "keys":["Enter"]}),
    );
    assert_eq!(setup["result"]["type"], "ok");
    support::wait_for_file(&ready, Duration::from_secs(5));
    let before = call("pane.list", serde_json::json!({}));
    let started = call(
        "agent.start",
        serde_json::json!({"name":"main", "kind":"codex", "pane_id":pane, "timeout_ms":30000}),
    );
    assert_eq!(started["result"]["type"], "agent_started", "{started}");
    assert_eq!(started["result"]["agent"]["name"], "main");
    assert_eq!(
        started["result"]["agent"]["cwd"],
        fixture.base.display().to_string()
    );
    assert_eq!(
        started["result"]["argv"],
        serde_json::json!(["codex", "--no-daemon"])
    );
    assert_eq!(started["result"]["agent"]["terminal_id"], original_terminal);
    assert_eq!(started["result"]["agent"]["pane_id"], pane);
    assert!(started["result"]["agent"].get("agent_session").is_none());
    let after = call("pane.list", serde_json::json!({}));
    let topology = |value: &serde_json::Value| {
        value["result"]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pane| {
                (
                    pane["workspace_id"].clone(),
                    pane["tab_id"].clone(),
                    pane["pane_id"].clone(),
                    pane["terminal_id"].clone(),
                    pane["focused"].clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(topology(&after), topology(&before));
    let listed = call("agent.list", serde_json::json!({}));
    let agents = listed["result"]["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["terminal_id"], original_terminal);
    assert_eq!(agents[0]["name"], "main");
    let duplicate = call(
        "agent.start",
        serde_json::json!({"name":"main", "kind":"codex", "pane_id":pane}),
    );
    assert_eq!(duplicate["error"]["code"], "agent_name_taken");
    assert!(duplicate["error"]["message"]
        .as_str()
        .unwrap()
        .contains(original_terminal));
}

#[test]
fn agent_methods_round_trip_over_socket() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");

    let child = spawn_zynk(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"agent_ws","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let terminal_id = created["result"]["root_pane"]["terminal_id"]
        .as_str()
        .unwrap()
        .to_string();

    let renamed = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"agent_rename_pane","method":"pane.rename","params":{{"pane_id":"{}","label":"worker"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(renamed["result"]["pane"]["label"], "worker");

    let reported = pane_request(
        &socket_path,
        &pane_id,
        &format!(
            r#"{{"id":"agent_report","method":"pane.report_agent","params":{{"pane_id":"{}","source":"test","agent":"pi","state":"working"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(reported["result"]["type"], "ok");

    let listed = send_request(
        &socket_path,
        r#"{"id":"agent_list","method":"agent.list","params":{}}"#,
    );
    let agents = listed["result"]["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["terminal_id"], terminal_id);
    assert!(agents[0].get("name").is_none());
    assert_eq!(agents[0]["agent"], "pi");
    assert_eq!(agents[0]["agent_status"], "working");
    assert_eq!(agents[0]["pane_id"], pane_id);

    let fetched_by_detected_agent = send_request(
        &socket_path,
        r#"{"id":"agent_get_detected","method":"agent.get","params":{"target":"pi"}}"#,
    );
    assert_eq!(
        fetched_by_detected_agent["result"]["agent"]["terminal_id"],
        terminal_id
    );

    let renamed_first_agent = send_request(
        &socket_path,
        r#"{"id":"agent_rename_first","method":"agent.rename","params":{"target":"pi","name":"worker"}}"#,
    );
    assert_eq!(renamed_first_agent["result"]["agent"]["name"], "worker");

    let fetched_by_terminal = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"agent_get_terminal","method":"agent.get","params":{{"target":"{}"}}}}"#,
            terminal_id
        ),
    );
    assert_eq!(fetched_by_terminal["result"]["agent"]["name"], "worker");

    let read = send_request(
        &socket_path,
        r#"{"id":"agent_read","method":"agent.read","params":{"target":"worker","source":"visible"}}"#,
    );
    assert_eq!(read["result"]["type"], "pane_read");
    assert_eq!(read["result"]["read"]["pane_id"], pane_id);

    let sent = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"agent_send","method":"agent.send","params":{{"target":"{}","text":"echo agent-send-ok\n"}}}}"#,
            terminal_id
        ),
    );
    assert_eq!(sent["result"]["type"], "ok");

    let tab_created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"agent_tab","method":"tab.create","params":{{"workspace_id":"{}","focus":false}}}}"#,
            workspace_id
        ),
    );
    let second_tab_id = tab_created["result"]["tab"]["tab_id"].as_str().unwrap();
    let second_pane_id = tab_created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap();
    let second_terminal_id = tab_created["result"]["root_pane"]["terminal_id"]
        .as_str()
        .unwrap();

    let second_reported = pane_request(
        &socket_path,
        second_pane_id,
        &format!(
            r#"{{"id":"agent_second_report","method":"pane.report_agent","params":{{"pane_id":"{}","source":"test","agent":"codex","state":"idle"}}}}"#,
            second_pane_id
        ),
    );
    assert_eq!(second_reported["result"]["type"], "ok");

    let second_renamed = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"agent_second_rename","method":"agent.rename","params":{{"target":"{}","name":"reviewer"}}}}"#,
            second_terminal_id
        ),
    );
    assert_eq!(second_renamed["result"]["agent"]["name"], "reviewer");

    let duplicate = send_request(
        &socket_path,
        r#"{"id":"agent_duplicate","method":"agent.rename","params":{"target":"reviewer","name":"worker"}}"#,
    );
    assert_eq!(duplicate["error"]["code"], "agent_name_taken");
    assert!(duplicate["error"]["message"]
        .as_str()
        .unwrap()
        .contains(&terminal_id));

    let agent_renamed = send_request(
        &socket_path,
        r#"{"id":"agent_rename","method":"agent.rename","params":{"target":"reviewer","name":"qa"}}"#,
    );
    assert_eq!(agent_renamed["result"]["agent"]["name"], "qa");

    let focused = send_request(
        &socket_path,
        r#"{"id":"agent_focus","method":"agent.focus","params":{"target":"qa"}}"#,
    );
    assert_eq!(
        focused["result"]["agent"]["terminal_id"],
        second_terminal_id
    );
    assert_eq!(focused["result"]["agent"]["tab_id"], second_tab_id);
    assert_eq!(focused["result"]["agent"]["focused"], true);

    cleanup_spawned_zynk(child, base);
}

#[test]
fn tab_create_with_no_focus_preserves_active_tab() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");

    let child = spawn_zynk(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_nf_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let first_tab_id = created["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();

    let tab_created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_nf_2","method":"tab.create","params":{{"workspace_id":"{}","focus":false}}}}"#,
            workspace_id
        ),
    );
    assert_eq!(tab_created["result"]["type"], "tab_created");
    let second_tab_id = tab_created["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(second_tab_id, format!("{workspace_id}:t2"));
    assert_eq!(tab_created["result"]["tab"]["focused"], false);

    let tab_list = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_nf_3","method":"tab.list","params":{{"workspace_id":"{}"}}}}"#,
            workspace_id
        ),
    );
    let tabs = tab_list["result"]["tabs"].as_array().unwrap();
    assert_eq!(tabs[0]["tab_id"], first_tab_id);
    assert_eq!(tabs[0]["focused"], true);
    assert_eq!(tabs[1]["tab_id"], second_tab_id);
    assert_eq!(tabs[1]["focused"], false);

    cleanup_spawned_zynk(child, base);
}

#[test]
fn events_subscribe_streams_workspace_tab_and_agent_events() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");
    let bin_dir = base.join("bin");

    fs::create_dir_all(&bin_dir).unwrap();
    let fake_pi = bin_dir.join("pi");
    fs::write(
        &fake_pi,
        "#!/bin/sh\nprintf 'Working...\\n'\nsleep 1\nprintf '\\033[2J\\033[Hdone\\n'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_pi).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_pi, perms).unwrap();
    }

    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let path_override = format!("{}:{}", bin_dir.display(), inherited_path);
    let child = spawn_zynk_with_path(
        &config_home,
        &runtime_dir,
        &socket_path,
        Some(Path::new(&path_override)),
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let mut reader = open_subscription(
        &socket_path,
        r#"{"id":"sub_life_a","method":"events.subscribe","params":{"subscriptions":[{"type":"workspace.created"},{"type":"workspace.focused"},{"type":"tab.created"},{"type":"tab.focused"},{"type":"tab.renamed"},{"type":"pane.created"},{"type":"pane.focused"},{"type":"pane.agent_detected"}]}}"#,
    );

    let ack = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["id"], "sub_life_a");
    assert_eq!(ack["result"]["type"], "subscription_started");

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_l1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();

    let initial_events = wait_for_events(
        &mut reader,
        &[
            "workspace_created",
            "workspace_focused",
            "tab_created",
            "tab_focused",
            "pane_created",
            "pane_focused",
        ],
        Duration::from_secs(2),
    );

    let workspace_created = event_by_kind(&initial_events, "workspace_created");
    assert_eq!(
        workspace_created["data"]["workspace"]["workspace_id"],
        workspace_id
    );
    let workspace_focused = event_by_kind(&initial_events, "workspace_focused");
    assert_eq!(workspace_focused["data"]["workspace_id"], workspace_id);

    let first_tab_id = format!("{workspace_id}:t1");
    let tab_created = event_by_kind(&initial_events, "tab_created");
    assert_eq!(tab_created["data"]["tab"]["tab_id"], first_tab_id);
    let tab_focused = event_by_kind(&initial_events, "tab_focused");
    assert_eq!(tab_focused["data"]["tab_id"], first_tab_id);

    let pane_created = event_by_kind(&initial_events, "pane_created");
    let pane_id = pane_created["data"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let pane_focused = event_by_kind(&initial_events, "pane_focused");
    assert_eq!(pane_focused["data"]["pane_id"], pane_id);

    let send_pi = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_l2","method":"pane.send_text","params":{{"pane_id":"{}","text":"pi"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_pi["result"]["type"], "ok");
    let send_enter = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_l3","method":"pane.send_keys","params":{{"pane_id":"{}","keys":["Enter"]}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_enter["result"]["type"], "ok");

    let agent_detected = wait_for_event(&mut reader, "pane_agent_detected", Duration::from_secs(3));
    assert_eq!(agent_detected["data"]["pane_id"], pane_id);
    assert_eq!(agent_detected["data"]["agent"], "pi");

    let new_tab = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_l4","method":"tab.create","params":{{"workspace_id":"{}","focus":true}}}}"#,
            workspace_id
        ),
    );
    let second_tab_id = new_tab["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(second_tab_id, format!("{workspace_id}:t2"));

    let created_tab_event = wait_for_event(&mut reader, "tab_created", Duration::from_secs(2));
    assert_eq!(created_tab_event["data"]["tab"]["tab_id"], second_tab_id);
    let focused_tab_event = wait_for_event(&mut reader, "tab_focused", Duration::from_secs(2));
    assert_eq!(focused_tab_event["data"]["tab_id"], second_tab_id);

    let renamed_tab = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_l5","method":"tab.rename","params":{{"tab_id":"{}","label":"logs"}}}}"#,
            second_tab_id
        ),
    );
    assert_eq!(renamed_tab["result"]["tab"]["label"], "logs");
    let renamed_event = wait_for_event(&mut reader, "tab_renamed", Duration::from_secs(2));
    assert_eq!(renamed_event["data"]["tab_id"], second_tab_id);
    assert_eq!(renamed_event["data"]["label"], "logs");

    cleanup_spawned_zynk(child, base);
}

#[test]
fn events_subscribe_streams_pane_split_and_close_events() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");

    let child = spawn_zynk(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_pc_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut reader = open_subscription(
        &socket_path,
        r#"{"id":"sub_life_b","method":"events.subscribe","params":{"subscriptions":[{"type":"pane.created"},{"type":"pane.closed"}]}}"#,
    );

    let ack = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["id"], "sub_life_b");
    assert_eq!(ack["result"]["type"], "subscription_started");

    let split = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_pc_2","method":"pane.split","params":{{"target_pane_id":"{}","direction":"right","focus":true}}}}"#,
            pane_id
        ),
    );
    let split_pane_id = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let split_created = wait_for_event_matching(
        &mut reader,
        "pane_created",
        Duration::from_secs(2),
        |value| value["data"]["pane"]["pane_id"] == split_pane_id,
    );
    assert_eq!(split_created["data"]["pane"]["pane_id"], split_pane_id);

    let closed = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_pc_3","method":"pane.close","params":{{"pane_id":"{}-2"}}}}"#,
            workspace_id
        ),
    );
    assert_eq!(closed["result"]["type"], "ok");

    let pane_closed = wait_for_event_matching(
        &mut reader,
        "pane_closed",
        Duration::from_secs(2),
        |value| value["data"]["pane_id"] == split_pane_id,
    );
    assert_eq!(pane_closed["data"]["pane_id"], split_pane_id);

    cleanup_spawned_zynk(child, base);
}

#[test]
fn events_subscribe_streams_tab_and_workspace_close_events() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");

    let child = spawn_zynk(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_tc_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();

    let new_tab = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_tc_2","method":"tab.create","params":{{"workspace_id":"{}","focus":true}}}}"#,
            workspace_id
        ),
    );
    let second_tab_id = new_tab["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut reader = open_subscription(
        &socket_path,
        r#"{"id":"sub_life_c","method":"events.subscribe","params":{"subscriptions":[{"type":"workspace.renamed"},{"type":"tab.closed"},{"type":"workspace.closed"}]}}"#,
    );

    let ack = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["id"], "sub_life_c");
    assert_eq!(ack["result"]["type"], "subscription_started");

    let closed_tab = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_tc_3","method":"tab.close","params":{{"tab_id":"{}:2"}}}}"#,
            workspace_id
        ),
    );
    assert_eq!(closed_tab["result"]["type"], "ok");

    let tab_closed = wait_for_event(&mut reader, "tab_closed", Duration::from_secs(2));
    assert_eq!(tab_closed["data"]["tab_id"], second_tab_id);

    let renamed_ws = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_tc_4","method":"workspace.rename","params":{{"workspace_id":"{}","label":"renamed"}}}}"#,
            workspace_id
        ),
    );
    assert_eq!(renamed_ws["result"]["workspace"]["label"], "renamed");

    let workspace_renamed =
        wait_for_event(&mut reader, "workspace_renamed", Duration::from_secs(2));
    assert_eq!(workspace_renamed["data"]["workspace_id"], workspace_id);
    assert_eq!(workspace_renamed["data"]["label"], "renamed");

    let closed_ws = send_request(
        &socket_path,
        r#"{"id":"req_tc_5","method":"workspace.close","params":{"workspace_id":"1"}}"#,
    );
    assert_eq!(closed_ws["result"]["type"], "ok");

    let workspace_closed = wait_for_event(&mut reader, "workspace_closed", Duration::from_secs(2));
    assert_eq!(workspace_closed["data"]["workspace_id"], workspace_id);

    cleanup_spawned_zynk(child, base);
}

#[test]
fn pane_report_agent_updates_effective_state() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");
    let bin_dir = base.join("bin");

    fs::create_dir_all(&bin_dir).unwrap();
    let fake_pi = bin_dir.join("pi");
    fs::write(&fake_pi, "#!/bin/sh\nprintf 'Working...\\n'\nsleep 3\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_pi).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_pi, perms).unwrap();
    }

    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let path_override = format!("{}:{}", bin_dir.display(), inherited_path);
    let child = spawn_zynk_with_path(
        &config_home,
        &runtime_dir,
        &socket_path,
        Some(Path::new(&path_override)),
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    support::pane_authority::prepare_for_agent(&socket_path, env!("CARGO_BIN_EXE_zynk"), &pane_id);
    let send_pi = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_2","method":"pane.send_text","params":{{"pane_id":"{}","text":"pi"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_pi["result"]["type"], "ok");
    let send_enter = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_3","method":"pane.send_keys","params":{{"pane_id":"{}","keys":["Enter"]}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_enter["result"]["type"], "ok");

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let pane = send_request(
            &socket_path,
            &format!(
                r#"{{"id":"req_hook_detect","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
                pane_id
            ),
        );
        if pane["result"]["pane"]["agent"] == "pi" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pi agent was never detected: {pane}"
        );
        thread::sleep(Duration::from_millis(100));
    }

    let session_path = base.join("pi-session.jsonl");
    let hook = pane_request(
        &socket_path,
        &pane_id,
        &format!(
            r#"{{"id":"req_hook_5","method":"pane.report_agent","params":{{"pane_id":"{}","source":"zynk:pi","agent":"pi","state":"working","message":"thinking","agent_session_path":"{}"}}}}"#,
            pane_id,
            session_path.display()
        ),
    );
    assert_eq!(hook["result"]["type"], "ok");

    let pane = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_6","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(pane["result"]["pane"]["agent"], "pi");
    assert_eq!(pane["result"]["pane"]["agent_status"], "working");
    assert_eq!(pane["result"]["pane"]["agent_session"]["source"], "zynk:pi");
    assert_eq!(pane["result"]["pane"]["agent_session"]["agent"], "pi");
    assert_eq!(pane["result"]["pane"]["agent_session"]["kind"], "path");
    assert_eq!(
        pane["result"]["pane"]["agent_session"]["value"],
        session_path.display().to_string()
    );

    let metadata = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_metadata","method":"pane.report_metadata","params":{{"pane_id":"{}","source":"user:pi-display","agent":"pi","applies_to_source":"zynk:pi","title":"Refactor auth","display_agent":"Pi auth","state_labels":{{"working":"deep in the mines"}}}}}}"#,
            pane_id
        ),
    );
    assert_eq!(metadata["result"]["type"], "ok");

    let pane = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_metadata_get","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(pane["result"]["pane"]["agent"], "pi");
    assert_eq!(pane["result"]["pane"]["agent_status"], "working");
    assert_eq!(pane["result"]["pane"]["title"], "Refactor auth");
    assert_eq!(pane["result"]["pane"]["display_agent"], "Pi auth");
    assert_eq!(
        pane["result"]["pane"]["state_labels"]["working"],
        "deep in the mines"
    );

    let agent = send_request(
        &socket_path,
        r#"{"id":"req_hook_metadata_agent","method":"agent.get","params":{"target":"pi"}}"#,
    );
    assert_eq!(agent["result"]["agent"]["agent"], "pi");
    assert_eq!(
        agent["result"]["agent"]["agent_session"]["source"],
        "zynk:pi"
    );
    assert_eq!(agent["result"]["agent"]["agent_session"]["agent"], "pi");
    assert_eq!(agent["result"]["agent"]["agent_session"]["kind"], "path");
    assert_eq!(
        agent["result"]["agent"]["agent_session"]["value"],
        session_path.display().to_string()
    );
    assert_eq!(agent["result"]["agent"]["title"], "Refactor auth");
    assert_eq!(agent["result"]["agent"]["display_agent"], "Pi auth");
    assert_eq!(
        agent["result"]["agent"]["state_labels"]["working"],
        "deep in the mines"
    );

    let invalid_metadata = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_metadata_invalid","method":"pane.report_metadata","params":{{"pane_id":"{}","source":"user:pi-display","title":"x","clear_title":true}}}}"#,
            pane_id
        ),
    );
    assert_eq!(
        invalid_metadata["error"]["code"],
        "invalid_metadata_request"
    );

    let blank_source_metadata = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_metadata_blank_source","method":"pane.report_metadata","params":{{"pane_id":"{}","source":"   ","title":"x"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(
        blank_source_metadata["error"]["code"],
        "invalid_metadata_request"
    );

    let blank_title_clear_metadata = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_metadata_blank_title_clear","method":"pane.report_metadata","params":{{"pane_id":"{}","source":"user:pi-display","title":"   ","clear_title":true}}}}"#,
            pane_id
        ),
    );
    assert_eq!(
        blank_title_clear_metadata["error"]["code"],
        "invalid_metadata_request"
    );

    let blank_authority_source_metadata = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_metadata_blank_authority_source","method":"pane.report_metadata","params":{{"pane_id":"{}","source":"user:pi-display","applies_to_source":"   ","title":"x"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(
        blank_authority_source_metadata["error"]["code"],
        "invalid_metadata_request"
    );

    cleanup_spawned_zynk(child, base);
}

#[test]
fn pane_report_agent_accepts_unknown_agent_labels() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");
    let child = spawn_zynk(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_generic_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let hook = pane_request(
        &socket_path,
        &pane_id,
        &format!(
            r#"{{"id":"req_hook_generic_2","method":"pane.report_agent","params":{{"pane_id":"{}","source":"custom:hermes","agent":"hermes","state":"working"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(hook["result"]["type"], "ok");

    let pane = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_hook_generic_3","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(pane["result"]["pane"]["agent"], "hermes");
    assert_eq!(pane["result"]["pane"]["agent_status"], "working");

    cleanup_spawned_zynk(child, base);
}

#[test]
fn pane_release_agent_suppresses_reacquire_during_graceful_exit() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");
    let bin_dir = base.join("bin");

    fs::create_dir_all(&bin_dir).unwrap();
    let fake_pi = bin_dir.join("pi");
    let stop_file = base.join("pi-stop");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nprintf 'Working...\\n'\nwhile [ ! -f '{}' ]; do sleep 0.05; done\n",
            stop_file.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_pi).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_pi, perms).unwrap();
    }

    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let path_override = format!("{}:{}", bin_dir.display(), inherited_path);
    let child = spawn_zynk_with_path(
        &config_home,
        &runtime_dir,
        &socket_path,
        Some(Path::new(&path_override)),
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_release_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    support::pane_authority::prepare_for_agent(&socket_path, env!("CARGO_BIN_EXE_zynk"), &pane_id);
    let send_pi = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_release_2","method":"pane.send_text","params":{{"pane_id":"{}","text":"pi"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_pi["result"]["type"], "ok");
    let send_enter = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_release_3","method":"pane.send_keys","params":{{"pane_id":"{}","keys":["Enter"]}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_enter["result"]["type"], "ok");

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let pane = send_request(
            &socket_path,
            &format!(
                r#"{{"id":"req_release_detect","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
                pane_id
            ),
        );
        if pane["result"]["pane"]["agent"] == "pi" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pi agent was never detected: {pane}"
        );
        thread::sleep(Duration::from_millis(100));
    }

    let hook = pane_request(
        &socket_path,
        &pane_id,
        &format!(
            r#"{{"id":"req_release_4","method":"pane.report_agent","params":{{"pane_id":"{}","source":"zynk:pi","agent":"pi","state":"working"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(hook["result"]["type"], "ok");

    let released = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_release_5","method":"pane.release_agent","params":{{"pane_id":"{}","source":"zynk:pi","agent":"pi"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(released["result"]["type"], "ok");

    let suppression_deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < suppression_deadline {
        let pane = send_request(
            &socket_path,
            &format!(
                r#"{{"id":"req_release_6","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
                pane_id
            ),
        );
        assert!(
            pane["result"]["pane"]["agent"].is_null(),
            "pane reacquired pi during graceful release: {pane}"
        );
        assert_eq!(pane["result"]["pane"]["agent_status"], "unknown");
        thread::sleep(Duration::from_millis(50));
    }

    fs::write(&stop_file, "stop").unwrap();

    let cleared_deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let pane = send_request(
            &socket_path,
            &format!(
                r#"{{"id":"req_release_7","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
                pane_id
            ),
        );
        if pane["result"]["pane"]["agent"].is_null()
            && pane["result"]["pane"]["agent_status"] == "unknown"
        {
            break;
        }
        assert!(
            Instant::now() < cleared_deadline,
            "pi agent was not cleared promptly after release: {pane}"
        );
        thread::sleep(Duration::from_millis(50));
    }

    cleanup_spawned_zynk(child, base);
}

#[test]
fn pane_clear_agent_authority_restores_fallback_state() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");
    let bin_dir = base.join("bin");

    fs::create_dir_all(&bin_dir).unwrap();
    let fake_pi = bin_dir.join("pi");
    fs::write(&fake_pi, "#!/bin/sh\nprintf 'Working...\\n'\nsleep 3\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_pi).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_pi, perms).unwrap();
    }

    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let path_override = format!("{}:{}", bin_dir.display(), inherited_path);
    let child = spawn_zynk_with_path(
        &config_home,
        &runtime_dir,
        &socket_path,
        Some(Path::new(&path_override)),
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_clear_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    support::pane_authority::prepare_for_agent(&socket_path, env!("CARGO_BIN_EXE_zynk"), &pane_id);
    let send_pi = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_clear_2","method":"pane.send_text","params":{{"pane_id":"{}","text":"pi"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_pi["result"]["type"], "ok");
    let send_enter = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_clear_3","method":"pane.send_keys","params":{{"pane_id":"{}","keys":["Enter"]}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_enter["result"]["type"], "ok");

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let pane = send_request(
            &socket_path,
            &format!(
                r#"{{"id":"req_clear_detect","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
                pane_id
            ),
        );
        if pane["result"]["pane"]["agent"] == "pi" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pi agent was never detected: {pane}"
        );
        thread::sleep(Duration::from_millis(100));
    }

    let fallback_before_hook = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_clear_fallback","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
            pane_id
        ),
    );
    let fallback_status = fallback_before_hook["result"]["pane"]["agent_status"]
        .as_str()
        .unwrap()
        .to_string();

    let hook = pane_request(
        &socket_path,
        &pane_id,
        &format!(
            r#"{{"id":"req_clear_4","method":"pane.report_agent","params":{{"pane_id":"{}","source":"zynk:pi","agent":"pi","state":"idle"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(hook["result"]["type"], "ok");

    let cleared = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_clear_5","method":"pane.clear_agent_authority","params":{{"pane_id":"{}","source":"zynk:pi"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(cleared["result"]["type"], "ok");

    let pane = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_clear_6","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(pane["result"]["pane"]["agent"], "pi");
    assert_eq!(pane["result"]["pane"]["agent_status"], fallback_status);

    cleanup_spawned_zynk(child, base);
}

#[test]
fn events_subscribe_streams_output_and_agent_status_events() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");
    let bin_dir = base.join("bin");

    fs::create_dir_all(&bin_dir).unwrap();
    let fake_pi = bin_dir.join("pi");
    fs::write(
        &fake_pi,
        "#!/bin/sh\nprintf 'Working...\\n'\nsleep 1\nprintf '\\033[2J\\033[Hdone\\n'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_pi).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_pi, perms).unwrap();
    }

    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let path_override = format!("{}:{}", bin_dir.display(), inherited_path);
    let child = spawn_zynk_with_path(
        &config_home,
        &runtime_dir,
        &socket_path,
        Some(Path::new(&path_override)),
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_20","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();

    let panes = send_request(
        &socket_path,
        r#"{"id":"req_21","method":"pane.list","params":{}}"#,
    );
    let pane_id = panes["result"]["panes"][0]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let legacy_pane_id = format!("{workspace_id}-1");

    let mut reader = open_subscription(
        &socket_path,
        &format!(
            r#"{{"id":"sub_1","method":"events.subscribe","params":{{"subscriptions":[{{"type":"pane.output_matched","pane_id":"{}","source":"recent","lines":40,"match":{{"type":"substring","value":"hello from socket"}}}},{{"type":"pane.agent_status_changed","pane_id":"{}","agent_status":"idle"}}]}}}}"#,
            legacy_pane_id, legacy_pane_id,
        ),
    );

    let ack = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["id"], "sub_1");
    assert_eq!(ack["result"]["type"], "subscription_started");

    let send_text = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_22","method":"pane.send_text","params":{{"pane_id":"{}","text":"echo hello from socket"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_text["result"]["type"], "ok");
    let send_enter = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_23","method":"pane.send_keys","params":{{"pane_id":"{}","keys":["Enter"]}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_enter["result"]["type"], "ok");

    let output_event = reader.read_json_line(Duration::from_secs(3));
    assert_eq!(output_event["event"], "pane.output_matched");
    assert_eq!(output_event["data"]["pane_id"], pane_id);
    assert_eq!(output_event["data"]["read"]["pane_id"], pane_id);
    assert!(output_event["data"]["matched_line"]
        .as_str()
        .unwrap()
        .contains("hello from socket"));
    assert!(output_event["data"]["read"]["text"]
        .as_str()
        .unwrap()
        .contains("hello from socket"));

    let send_pi = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_24","method":"pane.send_text","params":{{"pane_id":"{}","text":"pi"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_pi["result"]["type"], "ok");
    let send_enter = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_25","method":"pane.send_keys","params":{{"pane_id":"{}","keys":["Enter"]}}}}"#,
            pane_id
        ),
    );
    assert_eq!(send_enter["result"]["type"], "ok");

    let agent_idle = reader.read_json_line(Duration::from_secs(8));
    assert_eq!(agent_idle["event"], "pane.agent_status_changed");
    assert_eq!(agent_idle["data"]["pane_id"], pane_id);
    assert_eq!(agent_idle["data"]["agent_status"], "idle");
    assert_eq!(agent_idle["data"]["agent"], "pi");

    cleanup_spawned_zynk(child, base);
}

#[test]
fn pane_info_and_subscriptions_expose_done_agent_status() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");
    let bin_dir = base.join("bin");

    fs::create_dir_all(&bin_dir).unwrap();
    let fake_pi = bin_dir.join("pi");
    let stop_file = base.join("pi-stop");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nprintf 'starting\\n'\nsleep 4\nprintf 'Working...\\n'\nsleep 1\nprintf '\\033[2J\\033[Hdone\\n'\nwhile [ ! -f '{}' ]; do sleep 0.05; done\n",
            stop_file.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_pi).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_pi, perms).unwrap();
    }

    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let path_override = format!("{}:{}", bin_dir.display(), inherited_path);
    let child = spawn_zynk_with_path(
        &config_home,
        &runtime_dir,
        &socket_path,
        Some(Path::new(&path_override)),
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_status_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let background_pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let tab_created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_status_2","method":"tab.create","params":{{"workspace_id":"{}","focus":true}}}}"#,
            workspace_id
        ),
    );
    assert_eq!(tab_created["result"]["type"], "tab_created");

    let mut reader = open_subscription(
        &socket_path,
        &format!(
            r#"{{"id":"sub_status","method":"events.subscribe","params":{{"subscriptions":[{{"type":"pane.agent_status_changed","pane_id":"{}","agent_status":"done"}}]}}}}"#,
            background_pane_id,
        ),
    );
    let ack = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["id"], "sub_status");
    assert_eq!(ack["result"]["type"], "subscription_started");

    let send_pi = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_status_3","method":"pane.send_text","params":{{"pane_id":"{}","text":"pi"}}}}"#,
            background_pane_id
        ),
    );
    assert_eq!(send_pi["result"]["type"], "ok");
    let send_enter = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_status_4","method":"pane.send_keys","params":{{"pane_id":"{}","keys":["Enter"]}}}}"#,
            background_pane_id
        ),
    );
    assert_eq!(send_enter["result"]["type"], "ok");

    let status_event = reader.read_json_line(Duration::from_secs(12));
    assert_eq!(status_event["event"], "pane.agent_status_changed");
    assert_eq!(status_event["data"]["pane_id"], background_pane_id);
    assert_eq!(status_event["data"]["agent_status"], "done");
    assert_eq!(status_event["data"]["agent"], "pi");

    let pane = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_status_5","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
            background_pane_id
        ),
    );
    assert_eq!(pane["result"]["pane"]["agent_status"], "done");

    let mut already_done_reader = open_subscription(
        &socket_path,
        &format!(
            r#"{{"id":"sub_status_already_done","method":"events.subscribe","params":{{"subscriptions":[{{"type":"pane.agent_status_changed","pane_id":"{}","agent_status":"done"}}]}}}}"#,
            background_pane_id,
        ),
    );
    let ack = already_done_reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["id"], "sub_status_already_done");
    assert_eq!(ack["result"]["type"], "subscription_started");

    let initial_status_event = already_done_reader.read_json_line(Duration::from_secs(2));
    assert_eq!(initial_status_event["event"], "pane.agent_status_changed");
    assert_eq!(initial_status_event["data"]["pane_id"], background_pane_id);
    assert_eq!(initial_status_event["data"]["agent_status"], "done");
    assert_eq!(initial_status_event["data"]["agent"], "pi");

    let focused_tab_id = created["result"]["workspace"]["active_tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    let tab_focus = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_status_6","method":"tab.focus","params":{{"tab_id":"{}"}}}}"#,
            focused_tab_id
        ),
    );
    assert_eq!(tab_focus["result"]["type"], "tab_info");

    let pane_after_focus = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_status_7","method":"pane.get","params":{{"pane_id":"{}"}}}}"#,
            background_pane_id
        ),
    );
    assert_eq!(pane_after_focus["result"]["pane"]["agent_status"], "idle");

    fs::write(&stop_file, "stop").unwrap();

    cleanup_spawned_zynk(child, base);
}

#[test]
fn metadata_status_subscription_filter_and_ttl_expiry_are_observable() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("zynk.sock");

    let child = spawn_zynk(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_meta_sub_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let report_agent = pane_request(
        &socket_path,
        &pane_id,
        &format!(
            r#"{{"id":"req_meta_sub_2","method":"pane.report_agent","params":{{"pane_id":"{}","source":"zynk:pi","agent":"pi","state":"working"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(report_agent["result"]["type"], "ok");

    let mut done_reader = open_subscription(
        &socket_path,
        &format!(
            r#"{{"id":"sub_meta_done","method":"events.subscribe","params":{{"subscriptions":[{{"type":"pane.agent_status_changed","pane_id":"{}","agent_status":"done"}}]}}}}"#,
            pane_id,
        ),
    );
    let ack = done_reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["id"], "sub_meta_done");
    assert_eq!(ack["result"]["type"], "subscription_started");

    let metadata = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_meta_sub_3","method":"pane.report_metadata","params":{{"pane_id":"{}","source":"user:pi-display","agent":"pi","applies_to_source":"zynk:pi","title":"filtered out"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(metadata["result"]["type"], "ok");
    assert!(
        done_reader
            .try_read_json_line(Duration::from_millis(500))
            .is_none(),
        "done-filtered subscription emitted for a working metadata-only change"
    );

    let mut reader = open_subscription(
        &socket_path,
        &format!(
            r#"{{"id":"sub_meta_ttl","method":"events.subscribe","params":{{"subscriptions":[{{"type":"pane.agent_status_changed","pane_id":"{}"}}]}}}}"#,
            pane_id,
        ),
    );
    let ack = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["id"], "sub_meta_ttl");
    assert_eq!(ack["result"]["type"], "subscription_started");

    let metadata = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_meta_sub_4","method":"pane.report_metadata","params":{{"pane_id":"{}","source":"user:pi-display","agent":"pi","applies_to_source":"zynk:pi","title":"short lived","ttl_ms":100}}}}"#,
            pane_id
        ),
    );
    assert_eq!(metadata["result"]["type"], "ok");

    let set_event = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(set_event["event"], "pane.agent_status_changed");
    assert_eq!(set_event["data"]["pane_id"], pane_id);
    assert_eq!(set_event["data"]["agent_status"], "working");
    assert_eq!(set_event["data"]["agent"], "pi");
    assert_eq!(set_event["data"]["title"], "short lived");

    let expiry_event = reader.read_json_line(Duration::from_secs(3));
    assert_eq!(expiry_event["event"], "pane.agent_status_changed");
    assert_eq!(expiry_event["data"]["pane_id"], pane_id);
    assert_eq!(expiry_event["data"]["agent_status"], "working");
    assert_eq!(expiry_event["data"]["agent"], "pi");
    assert!(expiry_event["data"]["title"].is_null());

    cleanup_spawned_zynk(child, base);
}

#[test]
fn m828c_socket_observes_title_updates_without_intervening_reads() {
    let _lock = test_lock();
    let mut fixture = FollowCwdServer {
        base: unique_test_dir(),
        server: None,
    };
    let socket = fixture.base.join("runtime/zynk.sock");
    let shell = m839_ordinary_fixture_shell(&fixture.base);
    fixture.server = Some(spawn_zynk_with_shell(
        &fixture.base.join("config"),
        &fixture.base.join("runtime"),
        &socket,
        &shell,
    ));
    wait_for_socket(&socket, Duration::from_secs(5));
    let call = |method: &str, params: serde_json::Value| {
        let response = send_request(
            &socket,
            &serde_json::json!({"id": "m828c-socket", "method": method, "params": params})
                .to_string(),
        );
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    };
    let raw = "\u{25d0} socket-first";
    let script = r#"printf '\033]2;%s\007\nC_TITLE_READY\n' "$1"; while IFS= read -r command; do case "$command" in next) printf '\033]2;socket-next\007\nC_TITLE_NEXT\n';; esac; done"#;
    let script_path = fixture.base.join("m839-title-script");
    fs::write(&script_path, script).unwrap();
    let started = m839_ordinary_named_pane(
        &socket,
        &fixture.base,
        "title-observer",
        &[
            "/bin/sh".into(),
            script_path.to_str().unwrap().into(),
            raw.into(),
        ],
    )["result"]
        .clone();
    assert_eq!(started["type"], "agent_info");
    let pane_id = started["agent"]["pane_id"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let read = call(
            "pane.read",
            serde_json::json!({"pane_id": pane_id, "source": "visible"}),
        );
        if read["read"]["text"]
            .as_str()
            .unwrap()
            .contains("C_TITLE_READY")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "title-producing child setup timed out: {read}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let before = call("pane.get", serde_json::json!({"pane_id": pane_id}));
    assert_eq!(before["pane"]["terminal_title"], raw);
    assert_eq!(before["pane"]["terminal_title_stripped"], "socket-first");
    assert_eq!(before["pane"]["revision"], 1);
    let mut reader = open_subscription(
        &socket,
        &serde_json::json!({"id": "m828c-sub", "method": "events.subscribe",
            "params": {"subscriptions": [{"type": "pane.updated"}]}})
        .to_string(),
    );
    let ack = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["id"], "m828c-sub");
    assert_eq!(ack["result"]["type"], "subscription_started", "{ack}");
    let initial = wait_for_event_matching(
        &mut reader,
        "pane_updated",
        Duration::from_secs(3),
        |event| event["data"]["pane"]["pane_id"] == pane_id,
    );
    assert_eq!(initial["data"]["pane"]["terminal_title"], raw);
    assert_eq!(initial["data"]["pane"]["revision"], 1);
    let sent = call(
        "pane.send_input",
        serde_json::json!({"pane_id": pane_id, "text": "next", "keys": ["Enter"]}),
    );
    assert_eq!(sent["type"], "ok");
    // No App request after the title-producing input can synchronize this observation.
    let updated = wait_for_event_matching(
        &mut reader,
        "pane_updated",
        Duration::from_secs(3),
        |event| event["data"]["pane"]["pane_id"] == pane_id,
    );
    assert_eq!(updated["data"]["type"], "pane_updated");
    assert_eq!(updated["data"]["pane"]["terminal_title"], "socket-next");
    assert_eq!(
        updated["data"]["pane"]["terminal_title_stripped"],
        "socket-next"
    );
    assert_eq!(updated["data"]["pane"]["revision"], 2);
}

#[test]
fn m828b_pane_subscription_observes_timer_expiry_without_read_requests() {
    let _lock = test_lock();
    let mut fixture = FollowCwdServer {
        base: unique_test_dir(),
        server: None,
    };
    let socket = fixture.base.join("runtime/zynk.sock");
    let shell = m839_ordinary_fixture_shell(&fixture.base);
    fixture.server = Some(spawn_zynk_with_shell(
        &fixture.base.join("config"),
        &fixture.base.join("runtime"),
        &socket,
        &shell,
    ));
    wait_for_socket(&socket, Duration::from_secs(5));
    let started =
        m839_ordinary_named_pane(&socket, &fixture.base, "token-timer", &["/bin/cat".into()]);
    assert_eq!(started["result"]["type"], "agent_info", "{started}");
    let pane_id = started["result"]["agent"]["pane_id"].as_str().unwrap();
    let mut reader = open_subscription(
        &socket,
        &serde_json::json!({"id": "m828b-sub", "method": "events.subscribe",
        "params": {"subscriptions": [{"type": "pane.updated"}]}})
        .to_string(),
    );
    let ack = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["result"]["type"], "subscription_started", "{ack}");
    assert_eq!(ack["id"], "m828b-sub");
    let reported = send_request(&socket, &serde_json::json!({"id": "m828b-report", "method": "pane.report_metadata",
        "params": {"pane_id": pane_id, "source": "user:timer", "seq": 0, "ttl_ms": 100, "tokens": {"build": "short lived"}}}).to_string());
    assert_eq!(
        reported,
        serde_json::json!({"id": "m828b-report", "result": {"type": "ok"}})
    );
    let set_event = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(set_event["event"], "pane_updated");
    assert_eq!(set_event["data"]["type"], "pane_updated");
    assert_eq!(set_event["data"]["pane"]["pane_id"], pane_id);
    assert_eq!(
        set_event["data"]["pane"]["tokens"],
        serde_json::json!({"build": "short lived"})
    );
    assert_eq!(set_event["data"]["pane"]["revision"], 1);
    let mut expected = set_event;
    expected["data"]["pane"]
        .as_object_mut()
        .unwrap()
        .remove("tokens");
    expected["data"]["pane"]["revision"] = serde_json::json!(2);
    let expired = reader.read_json_line(Duration::from_secs(3));
    assert_eq!(expired, expected);
    assert!(reader
        .try_read_json_line(Duration::from_millis(150))
        .is_none());
}

#[test]
fn m828b_pane_and_agent_tokens_are_visible_without_authority() {
    let _lock = test_lock();
    let mut fixture = FollowCwdServer {
        base: unique_test_dir(),
        server: None,
    };
    let socket = fixture.base.join("runtime/zynk.sock");
    let shell = m839_ordinary_fixture_shell(&fixture.base);
    fixture.server = Some(spawn_zynk_with_shell(
        &fixture.base.join("config"),
        &fixture.base.join("runtime"),
        &socket,
        &shell,
    ));
    wait_for_socket(&socket, Duration::from_secs(5));
    let started =
        m839_ordinary_named_pane(&socket, &fixture.base, "token-worker", &["/bin/cat".into()]);
    assert_eq!(started["result"]["type"], "agent_info", "{started}");
    let initial = &started["result"]["agent"];
    let pane_id = initial["pane_id"].as_str().unwrap();
    let terminal_id = initial["terminal_id"].as_str().unwrap();
    assert_eq!(initial["revision"], 0);
    assert!(initial.get("agent_session").is_none());
    let reported = send_request(&socket, &serde_json::json!({"id": "m828b-report", "method": "pane.report_metadata",
        "params": {"pane_id": pane_id, "source": "user:display", "seq": 1, "title": "Task", "display_agent": "Builder",
            "tokens": {"build": "ok"}}}).to_string());
    assert_eq!(reported["result"]["type"], "ok", "{reported}");
    let pane_response = send_request(&socket, &serde_json::json!({"id": "m828b-pane", "method": "pane.get", "params": {"pane_id": pane_id}}).to_string());
    let pane = &pane_response["result"]["pane"];
    assert_eq!(pane["tokens"], serde_json::json!({"build": "ok"}));
    let agent_response = send_request(&socket, &serde_json::json!({"id": "m828b-agent", "method": "agent.get", "params": {"target": terminal_id}}).to_string());
    let agent = &agent_response["result"]["agent"];
    assert_eq!(agent["tokens"], pane["tokens"]);
    assert_eq!(pane["revision"], 1);
    assert_eq!(agent["revision"], pane["revision"]);
    for info in [pane, agent] {
        assert_eq!(info["terminal_id"], terminal_id);
        assert_eq!(info["agent"], initial["agent"]);
        assert_eq!(info["title"], "Task");
        assert_eq!(info["display_agent"], "Builder");
        assert!(info.get("agent_session").is_none());
    }
    for (method, field) in [("pane.list", "panes"), ("agent.list", "agents")] {
        let response = send_request(
            &socket,
            &serde_json::json!({"id": "m828b-list", "method": method, "params": {}}).to_string(),
        );
        let listed = response["result"][field]
            .as_array()
            .unwrap()
            .iter()
            .find(|info| info["pane_id"] == pane_id)
            .unwrap();
        assert_eq!(listed["tokens"], pane["tokens"]);
        assert_eq!(listed["revision"], pane["revision"]);
        assert!(listed.get("agent_session").is_none());
    }
    for (method, params) in [
        (
            "pane.read",
            serde_json::json!({"pane_id": pane_id, "source": "visible"}),
        ),
        (
            "agent.read",
            serde_json::json!({"target": terminal_id, "source": "visible"}),
        ),
    ] {
        let response = send_request(
            &socket,
            &serde_json::json!({"id": "m828b-read", "method": method, "params": params})
                .to_string(),
        );
        assert_eq!(response["result"]["type"], "pane_read", "{response}");
        assert_eq!(response["result"]["read"]["pane_id"], pane_id);
        assert_eq!(response["result"]["read"]["revision"], 0);
    }
}

#[test]
fn m828a_workspace_token_subscription_observes_timer_expiry_without_read_requests() {
    let _lock = test_lock();
    let mut fixture = FollowCwdServer {
        base: unique_test_dir(),
        server: None,
    };
    let socket = fixture.base.join("runtime/zynk.sock");
    fixture.server = Some(spawn_zynk(
        &fixture.base.join("config"),
        &fixture.base.join("runtime"),
        &socket,
    ));
    wait_for_socket(&socket, Duration::from_secs(5));
    let created = send_request(
        &socket,
        &serde_json::json!({
            "id": "m828a-create", "method": "workspace.create",
            "params": {"cwd": fixture.base, "focus": true}
        })
        .to_string(),
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap();
    let mut reader = open_subscription(
        &socket,
        &serde_json::json!({
            "id": "m828a-sub", "method": "events.subscribe", "params": {
                "subscriptions": [{"type": "workspace.metadata_updated"}]
            }
        })
        .to_string(),
    );
    let ack = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(ack["result"]["type"], "subscription_started", "{ack}");
    assert_eq!(ack["id"], "m828a-sub");
    let reported = send_request(
        &socket,
        &serde_json::json!({
            "id": "m828a-report", "method": "workspace.report_metadata", "params": {
                "workspace_id": workspace_id, "source": "user:timer", "seq": 0,
                "ttl_ms": 100, "tokens": {"build": "short lived"}
            }
        })
        .to_string(),
    );
    assert_eq!(
        reported,
        serde_json::json!({"id": "m828a-report", "result": {"type": "ok"}})
    );
    let set_event = reader.read_json_line(Duration::from_secs(2));
    assert_eq!(set_event["event"], "workspace_metadata_updated");
    assert_eq!(set_event["data"]["type"], "workspace_metadata_updated");
    assert_eq!(set_event["data"]["workspace"]["workspace_id"], workspace_id);
    assert_eq!(
        set_event["data"]["workspace"]["tokens"],
        serde_json::json!({"build": "short lived"})
    );
    let mut expected = set_event;
    expected["data"]["workspace"]
        .as_object_mut()
        .unwrap()
        .remove("tokens");
    let expired = reader.read_json_line(Duration::from_secs(3));
    assert_eq!(expired, expected);
    assert!(reader
        .try_read_json_line(Duration::from_millis(150))
        .is_none());
}

fn m839_ordinary_fixture_shell(base: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(base).unwrap();
    let path = base.join("m839-ordinary-shell");
    fs::write(&path, b"#!/bin/sh\nroot=${0%/*}\nexport HOME=\"$root\" ZYNK_AGENT= ENV=/dev/null BASH_ENV=/dev/null INPUTRC=/dev/null PROMPT_COMMAND= PS1= PS2=\nexec /bin/bash --noprofile --norc --noediting -i\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path.to_str().unwrap().to_string()
}

fn m839_ordinary_named_pane(
    socket: &Path,
    base: &Path,
    name: &str,
    argv: &[String],
) -> serde_json::Value {
    let created = send_request(socket, &serde_json::json!({"id":"m839-ordinary-create", "method":"workspace.create", "params":{"cwd":base, "focus":true}}).to_string());
    assert_eq!(created["result"]["type"], "workspace_created", "{created}");
    let pane = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    let named = send_request(socket, &serde_json::json!({"id":"m839-ordinary-name", "method":"agent.rename", "params":{"target":pane, "name":name}}).to_string());
    assert_eq!(named["result"]["type"], "agent_info", "{named}");
    assert!(named["result"]["agent"].get("agent_session").is_none());
    assert!(named["result"]["agent"].get("launch_pending").is_none());
    let command = format!(
        "exec {}",
        argv.iter()
            .map(|arg| format!("'{}'", arg.replace('\'', "'\\''")))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let sent = send_request(socket, &serde_json::json!({"id":"m839-ordinary-input", "method":"pane.send_input", "params":{"pane_id":pane, "text":command, "keys":["Enter"]}}).to_string());
    assert_eq!(sent["result"]["type"], "ok", "{sent}");
    named
}
