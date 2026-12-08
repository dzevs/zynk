// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use support::{
    cleanup_test_base, client_handshake, register_runtime_dir, register_spawned_zynk_pid,
    send_input, unregister_spawned_zynk_pid, wait_for_disconnect, wait_for_socket,
};

struct SpawnedZynk {
    _master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

struct RequestError {
    retryable: bool,
    message: String,
}

impl Drop for SpawnedZynk {
    fn drop(&mut self) {
        let pid = self.child.process_id();
        let _ = self.child.kill();
        unregister_spawned_zynk_pid(pid);
    }
}

fn test_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn unique_test_dir() -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    support::test_root().join(format!("hlh-{}-{n}", std::process::id()))
}

fn spawn_server(config_home: &Path, runtime_dir: &Path, api_socket: &Path) -> SpawnedZynk {
    spawn_server_with_env(config_home, runtime_dir, api_socket, &[])
}

/// A server that enforces the real ADR 0014 pane-tree binding: `extra_env` is
/// applied after the debug seam, so setting the variable to anything but the
/// literal `pane-child` turns the seam off.
fn spawn_server_without_peer_trust(
    config_home: &Path,
    runtime_dir: &Path,
    api_socket: &Path,
) -> SpawnedZynk {
    spawn_server_with_env(
        config_home,
        runtime_dir,
        api_socket,
        &[("ZYNK_TEST_TRUST_PEER_PID", "disabled")],
    )
}

fn spawn_server_with_env(
    config_home: &Path,
    runtime_dir: &Path,
    api_socket: &Path,
    extra_env: &[(&str, &str)],
) -> SpawnedZynk {
    fs::create_dir_all(config_home.join("zynk-dev")).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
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
    // #117 DB isolation: pin the global DB to a per-test sqlite home + scrub ZYNK_HOME.
    cmd.env("ZYNK_SQLITE_HOME", config_home.join("sqlite"));
    cmd.env_remove("ZYNK_HOME");
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("ZYNK_SOCKET_PATH", api_socket);
    cmd.env(
        "ZYNK_CLIENT_SOCKET_PATH",
        runtime_dir.join("zynk-client.sock"),
    );
    cmd.env("SHELL", "/bin/sh");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_zynk_pid(child.process_id());
    SpawnedZynk {
        _master: pair.master,
        child,
    }
}

fn spawn_named_session_server(
    config_home: &Path,
    runtime_dir: &Path,
    session_name: &str,
) -> SpawnedZynk {
    fs::create_dir_all(config_home.join("zynk-dev")).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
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
    // #117 DB isolation: pin the global DB to a per-test sqlite home + scrub ZYNK_HOME.
    cmd.env("ZYNK_SQLITE_HOME", config_home.join("sqlite"));
    cmd.env_remove("ZYNK_HOME");
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("ZYNK_SESSION", session_name);
    cmd.env_remove("ZYNK_SOCKET_PATH");
    cmd.env_remove("ZYNK_CLIENT_SOCKET_PATH");
    cmd.env("SHELL", "/bin/sh");

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_zynk_pid(child.process_id());
    SpawnedZynk {
        _master: pair.master,
        child,
    }
}

fn spawn_default_session_server(config_home: &Path, runtime_dir: &Path) -> SpawnedZynk {
    fs::create_dir_all(config_home.join("zynk-dev")).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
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
    // #117 DB isolation: pin the global DB to a per-test sqlite home + scrub ZYNK_HOME.
    cmd.env("ZYNK_SQLITE_HOME", config_home.join("sqlite"));
    cmd.env_remove("ZYNK_HOME");
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("XDG_STATE_HOME", runtime_dir.join("state"));
    cmd.env_remove("ZYNK_SESSION");
    cmd.env_remove("ZYNK_SOCKET_PATH");
    cmd.env_remove("ZYNK_CLIENT_SOCKET_PATH");
    cmd.env("SHELL", "/bin/sh");

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_zynk_pid(child.process_id());
    SpawnedZynk {
        _master: pair.master,
        child,
    }
}

fn spawn_server_with_args_and_socket_env(
    config_home: &Path,
    runtime_dir: &Path,
    session_name: Option<&str>,
    api_socket_env: Option<&Path>,
    client_socket_env: Option<&Path>,
) -> SpawnedZynk {
    fs::create_dir_all(config_home.join("zynk-dev")).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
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
    if let Some(session_name) = session_name {
        cmd.arg("--session");
        cmd.arg(session_name);
    }
    cmd.arg("server");
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("XDG_STATE_HOME", runtime_dir.join("state"));
    cmd.env("ZYNK_SQLITE_HOME", config_home.join("sqlite"));
    cmd.env_remove("ZYNK_HOME");
    cmd.env_remove("ZYNK_SESSION");
    if let Some(api_socket_env) = api_socket_env {
        cmd.env("ZYNK_SOCKET_PATH", api_socket_env);
    } else {
        cmd.env_remove("ZYNK_SOCKET_PATH");
    }
    if let Some(client_socket_env) = client_socket_env {
        cmd.env("ZYNK_CLIENT_SOCKET_PATH", client_socket_env);
    } else {
        cmd.env_remove("ZYNK_CLIENT_SOCKET_PATH");
    }
    cmd.env("SHELL", "/bin/sh");

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_zynk_pid(child.process_id());
    SpawnedZynk {
        _master: pair.master,
        child,
    }
}

fn try_request(
    socket_path: &Path,
    request: serde_json::Value,
) -> Result<serde_json::Value, RequestError> {
    let mut stream = UnixStream::connect(socket_path).map_err(|err| RequestError {
        retryable: true,
        message: format!("connect {}: {err}", socket_path.display()),
    })?;
    let request_text = request.to_string();
    stream
        .write_all(request_text.as_bytes())
        .map_err(|err| RequestError {
            retryable: true,
            message: format!("write request to {}: {err}", socket_path.display()),
        })?;
    stream.write_all(b"\n").map_err(|err| RequestError {
        retryable: true,
        message: format!("write newline to {}: {err}", socket_path.display()),
    })?;
    stream.flush().map_err(|err| RequestError {
        retryable: true,
        message: format!("flush request to {}: {err}", socket_path.display()),
    })?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|err| RequestError {
            retryable: true,
            message: format!("read response from {}: {err}", socket_path.display()),
        })?;
    if line.is_empty() {
        return Err(RequestError {
            retryable: true,
            message: format!(
                "empty response from {} for request {request_text}",
                socket_path.display()
            ),
        });
    }
    serde_json::from_str(&line).map_err(|err| RequestError {
        retryable: false,
        message: format!(
            "parse response from {} for request {request_text}: {err}; response was {line:?}",
            socket_path.display()
        ),
    })
}

fn request(socket_path: &Path, request: serde_json::Value) -> serde_json::Value {
    try_request(socket_path, request).unwrap_or_else(|err| panic!("{}", err.message))
}

fn assert_ok(response: serde_json::Value) {
    assert!(
        response.get("result").is_some(),
        "api request failed: {response}"
    );
}

fn wait_for_api(socket_path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut last_error = String::new();
    while Instant::now() < deadline {
        match try_request(
            socket_path,
            serde_json::json!({"id":"test:ping","method":"ping","params":{}}),
        ) {
            Ok(response) if response.get("result").is_some() => return,
            Ok(response) => panic!("api ping returned non-success response: {response}"),
            Err(err) if !err.retryable => panic!("{}", err.message),
            Err(err) => {
                last_error = err.message;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "api did not become ready at {}; last error: {last_error}",
        socket_path.display()
    );
}

fn write_plugin_manifest(root: &Path, plugin_id: &str) {
    fs::create_dir_all(root).unwrap();
    fs::write(
        root.join("zynk-plugin.toml"),
        format!(
            r#"id = "{plugin_id}"
name = "Live handoff test"
version = "0.1.0"
min_zynk_version = "3.1.0"
platforms = ["linux"]
"#
        ),
    )
    .unwrap();
}

fn link_plugin(socket_path: &Path, root: &Path) {
    assert_ok(request(
        socket_path,
        serde_json::json!({
            "id": "test:plugin:link",
            "method": "plugin.link",
            "params": {"path": root, "enabled": true}
        }),
    ));
}

fn listed_plugin_ids(socket_path: &Path) -> Vec<String> {
    let response = request(
        socket_path,
        serde_json::json!({"id":"test:plugin:list","method":"plugin.list","params":{}}),
    );
    assert_ok(response.clone());
    response["result"]["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|plugin| plugin["plugin_id"].as_str().unwrap().to_string())
        .collect()
}

fn saved_plugin_ids(registry_path: &Path) -> Vec<String> {
    let mut ids =
        serde_json::from_str::<Vec<serde_json::Value>>(&fs::read_to_string(registry_path).unwrap())
            .unwrap()
            .into_iter()
            .map(|plugin| plugin["plugin_id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
    ids.sort();
    ids
}

fn wait_for_output(socket_path: &Path, pane_id: &str, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_text = String::new();
    let mut last_response = serde_json::Value::Null;
    while Instant::now() < deadline {
        let response = request(
            socket_path,
            serde_json::json!({
                "id": "test:pane:read",
                "method": "pane.read",
                "params": {
                    "pane_id": pane_id,
                    "source": "visible",
                    "lines": 20,
                    "format": "text",
                    "strip_ansi": true
                }
            }),
        );
        last_response = response.clone();
        let text = response["result"]["read"]["text"]
            .as_str()
            .unwrap_or_default();
        last_text = text.to_string();
        if text.contains(needle) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "pane output did not contain {needle:?}; last text was {last_text:?}; last response was {last_response}"
    );
}

fn wait_for_file_contains(path: &Path, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut last_text = String::new();
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path) {
            last_text = text;
            if last_text.contains(needle) {
                return last_text;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "{} did not contain {needle:?}; last text was {last_text:?}",
        path.display()
    );
}

fn is_ptmx_master_path(path: &Path) -> bool {
    path == Path::new("/dev/ptmx") || path == Path::new("/dev/pts/ptmx")
}

#[cfg(target_os = "linux")]
fn server_ptmx_fd_count(pid: u32) -> usize {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| fs::read_link(entry.path()).ok())
        .filter(|target| is_ptmx_master_path(target))
        .count()
}

#[cfg(target_os = "macos")]
fn server_ptmx_fd_count(pid: u32) -> usize {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    // <sys/proc_info.h>: PROC_PIDFDVNODEPATHINFO result.
    #[repr(C)]
    struct VnodeFdWithPath {
        open_flags: u32,
        status: u32,
        offset: libc::off_t,
        fd_type: i32,
        guard_flags: u32,
        vnode: libc::vnode_info_path,
    }
    const PROC_PIDFDVNODEPATHINFO: i32 = 2;
    support::darwin_process::list_fds(pid)
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
        .filter(|entry| {
            let mut info = unsafe { std::mem::zeroed::<VnodeFdWithPath>() };
            let size = std::mem::size_of_val(&info) as i32;
            let read = unsafe {
                libc::proc_pidfdinfo(
                    pid as i32,
                    entry.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    (&mut info as *mut VnodeFdWithPath).cast(),
                    size,
                )
            };
            if read != size {
                return false;
            }
            let path = &info.vnode.vip_path;
            let bytes = unsafe {
                std::slice::from_raw_parts(path.as_ptr().cast(), std::mem::size_of_val(path))
            };
            CStr::from_bytes_until_nul(bytes).is_ok_and(|path| {
                is_ptmx_master_path(Path::new(OsStr::from_bytes(path.to_bytes())))
            })
        })
        .count()
}

#[test]
fn ptmx_master_path_matches_common_layouts_without_matching_slaves() {
    assert!(is_ptmx_master_path(Path::new("/dev/ptmx")));
    assert!(is_ptmx_master_path(Path::new("/dev/pts/ptmx")));
    assert!(!is_ptmx_master_path(Path::new("/dev/pts/0")));
    assert!(!is_ptmx_master_path(Path::new("/dev/pts/42")));
    assert!(!is_ptmx_master_path(Path::new("/dev/tty")));
}

fn wait_for_server_ptmx_fd_count(pid: u32, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut last_count = 0;
    while Instant::now() < deadline {
        last_count = server_ptmx_fd_count(pid);
        if last_count == expected {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("server pid {pid} had {last_count} ptmx master fds; expected {expected}");
}

fn wait_for_replacement_server_pid(runtime_dir: &Path, old_pid: u32, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    let mut last_pids = Vec::new();
    while Instant::now() < deadline {
        last_pids = support::zynk_server_pids_for_runtime_dir(runtime_dir).unwrap_or_default();
        if let Some(pid) = last_pids.iter().copied().find(|pid| *pid != old_pid) {
            return pid;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "replacement server for {} did not appear; last pids: {:?}",
        runtime_dir.display(),
        last_pids
    );
}

fn unused_local_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn python_http_server_command(port: u16) -> String {
    let python = if Path::new("/usr/bin/python3").is_file() {
        "/usr/bin/python3"
    } else {
        "python3"
    };
    format!("{python} -m http.server {port} --bind 127.0.0.1")
}

fn wait_for_http_contains(port: u16, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut last_response = String::new();
    while Instant::now() < deadline {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ =
                stream.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            last_response = response;
            if last_response.contains(needle) {
                return last_response;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "http server on port {port} did not return {needle:?}; last response was {last_response:?}"
    );
}

#[test]
fn live_server_holds_one_pty_master_fd_per_pane() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let server_pid = spawned
        .child
        .process_id()
        .expect("test server should expose pid");
    wait_for_server_ptmx_fd_count(server_pid, 0, Duration::from_secs(5));

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_for_server_ptmx_fd_count(server_pid, 1, Duration::from_secs(5));

    let second = request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:split-second",
            "method": "pane.split",
            "params": {
                "target_pane_id": pane_id,
                "direction": "right",
                "focus": true
            }
        }),
    );
    assert_ok(second.clone());
    let second_pane_id = second["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_for_server_ptmx_fd_count(server_pid, 2, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:split-third",
            "method": "pane.split",
            "params": {
                "target_pane_id": second_pane_id,
                "direction": "down",
                "focus": true
            }
        }),
    ));
    wait_for_server_ptmx_fd_count(server_pid, 3, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    let replacement_pid =
        wait_for_replacement_server_pid(&runtime_dir, server_pid, Duration::from_secs(10));
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_server_ptmx_fd_count(replacement_pid, 3, Duration::from_secs(5));

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    drop(spawned);
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_named_session_socket_paths() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let session_dir = config_home.join("zynk-dev/sessions/work");
    let api_socket = session_dir.join("zynk.sock");
    let client_socket = session_dir.join("zynk-client.sock");

    let spawned = spawn_named_session_server(&config_home, &runtime_dir, "work");
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));
    assert!(
        !config_home.join("zynk-dev/zynk.sock").exists(),
        "named handoff unexpectedly bound the default session API socket"
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn a2_live_handoff_unknown_pane_exit_keeps_the_confirmed_layout() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket = runtime_dir.join("zynk.sock");
    let spawned = spawn_server(&config_home, &runtime_dir, &socket);
    register_runtime_dir(&runtime_dir);
    wait_for_socket(&socket, Duration::from_secs(10));
    let created = request(
        &socket,
        serde_json::json!({"id":"create", "method":"workspace.create", "params":{"cwd":base,"focus":true}}),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ok(request(
        &socket,
        serde_json::json!({"id":"handoff", "method":"server.live_handoff", "params":{}}),
    ));
    register_replacement(&runtime_dir, spawned.child.process_id());
    drop(spawned);
    wait_for_api(&socket, Duration::from_secs(10));
    assert_ok(request(
        &socket,
        serde_json::json!({"id":"owned-exit", "method":"pane.send_input", "params":{
            "pane_id":pane_id, "text":"trap - HUP; kill -HUP \"$$\"", "keys":["Enter"]
        }}),
    ));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let panes = request(
            &socket,
            serde_json::json!({"id":"panes", "method":"pane.list", "params":{}}),
        );
        if panes["result"]["panes"]
            .as_array()
            .is_some_and(Vec::is_empty)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "imported pane did not exit: {panes}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let bytes = fs::read(config_home.join("zynk-dev/session.json"));
    assert_ok(request(
        &socket,
        serde_json::json!({"id":"stop", "method":"server.stop", "params":{}}),
    ));
    cleanup_test_base(&base);
    let snapshot: serde_json::Value = serde_json::from_slice(
        &bytes.expect("an imported PTY exit must preserve the preceding layout"),
    )
    .unwrap();
    assert_eq!(snapshot["workspaces"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        snapshot["workspaces"][0]["tabs"][0]["panes"]
            .as_object()
            .map(serde_json::Map::len),
        Some(1)
    );
}

#[test]
fn live_handoff_ignores_leaked_default_socket_env_for_named_session() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let default_session_dir = config_home.join("zynk-dev");
    let default_api_socket = default_session_dir.join("zynk.sock");
    let default_client_socket = default_session_dir.join("zynk-client.sock");
    let work_session_dir = config_home.join("zynk-dev/sessions/work");
    let work_api_socket = work_session_dir.join("zynk.sock");
    let work_client_socket = work_session_dir.join("zynk-client.sock");

    let default_spawned = spawn_default_session_server(&config_home, &runtime_dir);
    wait_for_socket(&default_api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let work_spawned = spawn_server_with_args_and_socket_env(
        &config_home,
        &runtime_dir,
        Some("work"),
        Some(&default_api_socket),
        Some(&default_client_socket),
    );
    wait_for_socket(&work_api_socket, Duration::from_secs(10));

    assert_ok(request(
        &work_api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(work_spawned);
    wait_for_api(&default_api_socket, Duration::from_secs(10));
    wait_for_api(&work_api_socket, Duration::from_secs(10));
    wait_for_socket(&work_client_socket, Duration::from_secs(5));

    let _ = request(
        &work_api_socket,
        serde_json::json!({"id":"test:stop-work","method":"server.stop","params":{}}),
    );
    let _ = request(
        &default_api_socket,
        serde_json::json!({"id":"test:stop-default","method":"server.stop","params":{}}),
    );
    drop(default_spawned);
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_client_socket_env_without_api_socket_env() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = config_home.join("zynk-dev/zynk.sock");
    let client_socket = runtime_dir.join("custom-client.sock");

    let spawned = spawn_server_with_args_and_socket_env(
        &config_home,
        &runtime_dir,
        None,
        None,
        Some(&client_socket),
    );
    wait_for_socket(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_installed_plugins() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = config_home.join("zynk-dev/zynk.sock");
    let registry_path = config_home.join("zynk-dev/plugins.json");
    let existing_plugin = base.join("plugins/existing");
    let added_plugin = base.join("plugins/added");
    write_plugin_manifest(&existing_plugin, "test.live-handoff-existing");
    write_plugin_manifest(&added_plugin, "test.live-handoff-added");

    let spawned = spawn_default_session_server(&config_home, &runtime_dir);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    link_plugin(&api_socket, &existing_plugin);
    assert_eq!(
        listed_plugin_ids(&api_socket),
        ["test.live-handoff-existing"]
    );

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    assert_eq!(
        listed_plugin_ids(&api_socket),
        ["test.live-handoff-existing"]
    );
    link_plugin(&api_socket, &added_plugin);
    assert_eq!(
        saved_plugin_ids(&registry_path),
        ["test.live-handoff-added", "test.live-handoff-existing"]
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_pane_process_io() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");
    let marker = base.join("child.pid");
    let second_marker = base.join("second-child.pid");
    let hup_marker = base.join("hup");
    let second_hup_marker = base.join("second-hup");
    let received_marker = base.join("received");
    let second_received_marker = base.join("second-received");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let split = request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:split",
            "method": "pane.split",
            "params": {
                "target_pane_id": pane_id,
                "direction": "right",
                "focus": false
            }
        }),
    );
    assert_ok(split.clone());
    let second_pane_id = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let command = format!(
        "sh -c 'echo READY $$ > {}; trap \"echo HUP >> {}\" HUP; while read line; do echo got:$line; echo got:$line >> {}; done'",
        marker.display(),
        hup_marker.display(),
        received_marker.display()
    );
    let second_command = format!(
        "sh -c 'echo SECOND_READY $$ > {}; trap \"echo HUP >> {}\" HUP; while read line; do echo second:$line; echo second:$line >> {}; done'",
        second_marker.display(),
        second_hup_marker.display(),
        second_received_marker.display()
    );
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": command, "keys": ["Enter"]}
        }),
    ));
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:second-pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": second_pane_id, "text": second_command, "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&marker, Duration::from_secs(5));
    support::wait_for_file(&second_marker, Duration::from_secs(5));
    let pid_text = fs::read_to_string(&marker).unwrap();
    let child_pid: u32 = pid_text.split_whitespace().last().unwrap().parse().unwrap();
    let second_pid_text = fs::read_to_string(&second_marker).unwrap();
    let second_child_pid: u32 = second_pid_text
        .split_whitespace()
        .last()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(child_pid as libc::pid_t, 0) }, 0);
    assert_eq!(unsafe { libc::kill(second_child_pid as libc::pid_t, 0) }, 0);

    let protocol = request(
        &api_socket,
        serde_json::json!({"id":"test:protocol","method":"ping","params":{}}),
    )["result"]["protocol"]
        .as_u64()
        .unwrap() as u32;
    let mut client_stream = UnixStream::connect(&client_socket).unwrap();
    let (server_protocol, error) = client_handshake(&mut client_stream, protocol, 80, 24).unwrap();
    assert_eq!(server_protocol, protocol);
    assert!(error.is_none(), "client handshake failed: {error:?}");

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:before-log",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": "before_replay", "keys": ["Enter"]}
        }),
    ));
    wait_for_output(&api_socket, &pane_id, "got:before_replay");

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    assert!(
        wait_for_disconnect(&mut client_stream, Duration::from_secs(5)).unwrap(),
        "connected clients should disconnect during live handoff"
    );
    thread::sleep(Duration::from_millis(300));
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));
    assert_eq!(unsafe { libc::kill(child_pid as libc::pid_t, 0) }, 0);
    assert_eq!(unsafe { libc::kill(second_child_pid as libc::pid_t, 0) }, 0);
    assert!(
        !hup_marker.exists(),
        "pane process received HUP during handoff"
    );
    assert!(
        !second_hup_marker.exists(),
        "second pane process received HUP during handoff"
    );
    wait_for_output(&api_socket, &pane_id, "got:before_replay");

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:send",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": "after-handoff", "keys": ["Enter"]}
        }),
    ));
    wait_for_file_contains(
        &received_marker,
        "got:after-handoff",
        Duration::from_secs(5),
    );
    wait_for_output(&api_socket, &pane_id, "got:after-handoff");
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:second-pane:send",
            "method": "pane.send_input",
            "params": {"pane_id": second_pane_id, "text": "after-handoff-second", "keys": ["Enter"]}
        }),
    ));
    wait_for_file_contains(
        &second_received_marker,
        "second:after-handoff-second",
        Duration::from_secs(5),
    );
    wait_for_output(&api_socket, &second_pane_id, "second:after-handoff-sec");

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    let _ = client_socket;
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_keyboard_protocol_for_client_input() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");
    let script = base.join("read-raw.py");
    let ready_marker = base.join("keyboard-ready");
    let received_marker = base.join("keyboard-received");

    fs::create_dir_all(&base).unwrap();
    fs::write(
        &script,
        format!(
            r#"import os
import pathlib
import select
import sys
import tty

sys.stdout.buffer.write(b"\x1b[>5u")
sys.stdout.flush()
pathlib.Path({ready:?}).write_text("ready")
tty.setraw(sys.stdin.fileno())
ready_fds, _, _ = select.select([sys.stdin.fileno()], [], [], 5)
data = os.read(sys.stdin.fileno(), 32) if ready_fds else b""
pathlib.Path({received:?}).write_text(data.hex())
"#,
            ready = ready_marker.display().to_string(),
            received = received_marker.display().to_string()
        ),
    )
    .unwrap();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("python3 {}", script.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&ready_marker, Duration::from_secs(5));

    let protocol = request(
        &api_socket,
        serde_json::json!({"id":"test:protocol","method":"ping","params":{}}),
    )["result"]["protocol"]
        .as_u64()
        .unwrap() as u32;
    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));

    let mut client_stream = UnixStream::connect(&client_socket).unwrap();
    let (server_protocol, error) = client_handshake(&mut client_stream, protocol, 80, 24).unwrap();
    assert_eq!(server_protocol, protocol);
    assert!(error.is_none(), "client handshake failed: {error:?}");
    send_input(&mut client_stream, b"\x1b[13;2u").unwrap();

    wait_for_file_contains(&received_marker, "1b5b31333b3275", Duration::from_secs(5));

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_modify_other_keys_for_client_input() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");
    let script = base.join("read-raw.py");
    let ready_marker = base.join("modify-ready");
    let received_marker = base.join("modify-received");

    fs::create_dir_all(&base).unwrap();
    fs::write(
        &script,
        format!(
            r#"import os
import pathlib
import select
import sys
import tty

sys.stdout.buffer.write(b"\x1b[>4;2m")
sys.stdout.flush()
pathlib.Path({ready:?}).write_text("ready")
tty.setraw(sys.stdin.fileno())
ready_fds, _, _ = select.select([sys.stdin.fileno()], [], [], 5)
data = os.read(sys.stdin.fileno(), 32) if ready_fds else b""
pathlib.Path({received:?}).write_text(data.hex())
"#,
            ready = ready_marker.display().to_string(),
            received = received_marker.display().to_string()
        ),
    )
    .unwrap();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("python3 {}", script.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&ready_marker, Duration::from_secs(5));

    let protocol = request(
        &api_socket,
        serde_json::json!({"id":"test:protocol","method":"ping","params":{}}),
    )["result"]["protocol"]
        .as_u64()
        .unwrap() as u32;
    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));

    let mut client_stream = UnixStream::connect(&client_socket).unwrap();
    let (server_protocol, error) = client_handshake(&mut client_stream, protocol, 80, 24).unwrap();
    assert_eq!(server_protocol, protocol);
    assert!(error.is_none(), "client handshake failed: {error:?}");
    send_input(&mut client_stream, b"\x1b[13;2u").unwrap();

    wait_for_file_contains(
        &received_marker,
        "1b5b32373b323b31337e",
        Duration::from_secs(5),
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_accepts_canonical_pane_id_from_child_env() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let pane_id_marker = base.join("pane-id");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:print-id",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("printf '%s' \"$ZYNK_PANE_ID\" > {}", pane_id_marker.display()), "keys": ["Enter"]}
        }),
    ));
    let old_pane_id = wait_for_file_contains(&pane_id_marker, &pane_id, Duration::from_secs(5));
    assert!(
        old_pane_id == pane_id,
        "unexpected pane id from env: {old_pane_id:?}"
    );

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    assert_ok(pane_request(
        &api_socket,
        &old_pane_id,
        serde_json::json!({
            "id": "test:old-pane-report",
            "method": "pane.report_agent",
            "params": {
                "pane_id": old_pane_id,
                "source": "handoff-test",
                "agent": "pi",
                "state": "working"
            }
        }),
    ));
    let agents = request(
        &api_socket,
        serde_json::json!({"id":"test:agent-list","method":"agent.list","params":{}}),
    );
    let found = agents["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|agent| {
            agent["agent"].as_str() == Some("pi")
                && agent["agent_status"].as_str() == Some("working")
        });
    assert!(
        found,
        "old pane id report did not update restored pane: {agents}"
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn m839a_live_handoff_keeps_imported_launch_pane_after_command_exits() {
    let _lock = test_lock();
    let mut fixture = M828bHandoffFixture {
        base: unique_test_dir(),
        server: None,
    };
    let runtime = fixture.base.join("runtime");
    let socket = runtime.join("zynk.sock");
    fixture.server = Some(spawn_server_with_env(
        &fixture.base.join("config"),
        &runtime,
        &socket,
        &[
            ("ZYNK_AGENT", ""),
            ("ENV", "/dev/null"),
            ("BASH_ENV", "/dev/null"),
        ],
    ));
    register_runtime_dir(&runtime);
    wait_for_socket(&socket, Duration::from_secs(10));
    let old_pid = fixture.server.as_ref().unwrap().child.process_id().unwrap();
    let started_marker = fixture.base.join("agent-started");
    let exited_marker = fixture.base.join("agent-exited");
    let release_marker = fixture.base.join("release-command");
    let shell_marker = fixture.base.join("shell-after-agent");
    let script = fixture.base.join("launch-command.sh");
    fs::write(&script, "printf started > \"$1\"; while [ ! -e \"$2\" ]; do sleep 0.02; done; printf exited > \"$3\"\n").unwrap();
    let plugin = fixture.base.join("plugin");
    fs::create_dir_all(&plugin).unwrap();
    let manifest = serde_json::json!({
        "id":"m839-launch", "name":"M839 launch preservation", "version":"0.1.0",
        "min_zynk_version":"3.1.0", "platforms":["linux", "macos"],
        "panes":[{"id":"command", "title":"launch witness", "placement":"split",
            "command":["/bin/sh",script,started_marker,release_marker,exited_marker]}],
    });
    fs::write(
        plugin.join("zynk-plugin.toml"),
        toml::to_string(&manifest).unwrap(),
    )
    .unwrap();
    link_plugin(&socket, &plugin);
    let created = fixture.request(
        "workspace.create",
        serde_json::json!({"cwd":fixture.base, "focus":true}),
    );
    assert_eq!(created["result"]["type"], "workspace_created", "{created}");
    let seed = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let launched = fixture.request("plugin.pane.open", serde_json::json!({
        "plugin_id":"m839-launch", "entrypoint":"command", "placement":"split", "target_pane_id":seed,
        "cwd":fixture.base, "focus":true,
    }));
    assert_eq!(
        launched["result"]["type"], "plugin_pane_opened",
        "{launched}"
    );
    let pane_id = launched["result"]["plugin_pane"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let named = fixture.request(
        "agent.rename",
        serde_json::json!({"target":pane_id, "name":"handoff-agent"}),
    );
    assert_eq!(named["result"]["type"], "agent_info", "{named}");
    assert!(named["result"]["agent"].get("agent_session").is_none());
    assert_ok(fixture.request("pane.close", serde_json::json!({"pane_id":seed})));
    support::wait_for_file(&started_marker, Duration::from_secs(5));
    let process = fixture.request("pane.process_info", serde_json::json!({"pane_id":pane_id}));
    assert_eq!(process["result"]["type"], "pane_process_info", "{process}");
    let original_pid = process["result"]["process_info"]["shell_pid"]
        .as_u64()
        .unwrap();
    assert!(!exited_marker.exists());
    assert_ok(fixture.request("server.live_handoff", serde_json::json!({})));
    register_replacement(&runtime, Some(old_pid));
    drop(fixture.server.take());
    wait_for_api(&socket, Duration::from_secs(10));
    assert!(!exited_marker.exists());
    fs::write(&release_marker, b"release").unwrap();
    support::wait_for_file(&exited_marker, Duration::from_secs(5));
    let quote = |value: &Path| format!("'{}'", value.to_str().unwrap().replace('\'', "'\\''"));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let pane = fixture.request("pane.process_info", serde_json::json!({"pane_id":pane_id}));
        assert_eq!(pane["result"]["type"], "pane_process_info", "{pane}");
        let info = &pane["result"]["process_info"];
        if info["shell_pid"]
            .as_u64()
            .is_some_and(|pid| pid != original_pid)
            && info["foreground_processes"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["pid"] == info["shell_pid"]
                        && matches!(row["name"].as_str(), Some("sh" | "bash"))
                })
            })
        {
            break;
        }
        assert!(Instant::now() < deadline, "post-exit shell: {pane}");
        thread::sleep(Duration::from_millis(20));
    }
    assert_ok(fixture.request(
        "pane.send_input",
        serde_json::json!({"pane_id":pane_id,
        "text":format!("printf alive > {}", quote(&shell_marker)), "keys":["Enter"]}),
    ));
    support::wait_for_file(&shell_marker, Duration::from_secs(5));
}

#[test]
fn live_handoff_keeps_shell_pane_after_foreground_process_exits() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let started_marker = base.join("foreground-started");
    let exited_marker = base.join("foreground-exited");
    let shell_marker = base.join("shell-after-foreground");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let command = format!(
        "sh -c 'echo started > {}; sleep 1; echo exited > {}'",
        started_marker.display(),
        exited_marker.display()
    );
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run-foreground",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": command, "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&started_marker, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    support::wait_for_file(&exited_marker, Duration::from_secs(5));

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:shell-after-foreground",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": format!("echo alive > {}", shell_marker.display()), "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&shell_marker, Duration::from_secs(5));

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_python_http_server() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");
    let web_root = base.join("web");
    fs::create_dir_all(&web_root).unwrap();
    fs::write(
        web_root.join("index.html"),
        "hello-from-python-before-and-after",
    )
    .unwrap();
    let port = unused_local_port();

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": web_root, "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run-python",
            "method": "pane.send_input",
            "params": {
                "pane_id": pane_id,
                "text": python_http_server_command(port),
                "keys": ["Enter"]
            }
        }),
    ));
    wait_for_http_contains(
        port,
        "hello-from-python-before-and-after",
        Duration::from_secs(10),
    );

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_http_contains(
        port,
        "hello-from-python-before-and-after",
        Duration::from_secs(10),
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    let _ = client_socket;
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_preserves_http_servers_across_multiple_sessions() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let sessions = [
        (None, config_home.join("zynk-dev/zynk.sock")),
        (
            Some("work"),
            config_home.join("zynk-dev/sessions/work/zynk.sock"),
        ),
    ];
    let mut spawned = Vec::new();
    let mut ports = Vec::new();

    for (session_name, api_socket) in &sessions {
        let web_root = base.join(format!("web-{}", session_name.unwrap_or("default")));
        fs::create_dir_all(&web_root).unwrap();
        fs::write(
            web_root.join("index.html"),
            format!("hello-from-{}", session_name.unwrap_or("default")),
        )
        .unwrap();
        let port = unused_local_port();
        let server = if let Some(session_name) = session_name {
            spawn_named_session_server(&config_home, &runtime_dir, session_name)
        } else {
            spawn_default_session_server(&config_home, &runtime_dir)
        };
        wait_for_socket(api_socket, Duration::from_secs(10));
        let created = request(
            api_socket,
            serde_json::json!({
                "id": "test:workspace:create",
                "method": "workspace.create",
                "params": {"cwd": web_root, "focus": true}
            }),
        );
        let pane_id = created["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ok(request(
            api_socket,
            serde_json::json!({
                "id": "test:pane:run-python",
                "method": "pane.send_input",
                "params": {
                    "pane_id": pane_id,
                    "text": python_http_server_command(port),
                    "keys": ["Enter"]
                }
            }),
        ));
        wait_for_http_contains(
            port,
            &format!("hello-from-{}", session_name.unwrap_or("default")),
            Duration::from_secs(10),
        );
        spawned.push(server);
        ports.push((port, session_name.unwrap_or("default").to_string()));
    }
    register_runtime_dir(&runtime_dir);

    for (_session_name, api_socket) in &sessions {
        assert_ok(request(
            api_socket,
            serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
        ));
    }
    drop(spawned);

    for (_session_name, api_socket) in &sessions {
        wait_for_api(api_socket, Duration::from_secs(10));
    }
    for (port, label) in ports {
        wait_for_http_contains(
            port,
            &format!("hello-from-{label}"),
            Duration::from_secs(10),
        );
    }

    for (_session_name, api_socket) in &sessions {
        let _ = request(
            api_socket,
            serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
        );
    }
    cleanup_test_base(&base);
}

/// Gate-3 round 2 fixture: a WAL-mode foreign SQLite database (main file + nonempty `-wal`,
/// no `-shm`) planted with sqlx, the driver the product uses.
fn plant_foreign_wal_db(path: &Path, sql: &str) {
    use sqlx::{Connection, Executor};
    let src = path.with_file_name("foreign-source.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let holder = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut conn = sqlx::SqliteConnection::connect_with(
                &sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&src)
                    .create_if_missing(true)
                    .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
            conn.execute(sql).await.unwrap();
            conn
        });
    fs::copy(&src, path).unwrap();
    fs::copy(
        src.with_file_name("foreign-source.db-wal"),
        wal_sidecar(path),
    )
    .unwrap();
    drop(holder);
}

fn wal_sidecar(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap().to_os_string();
    name.push("-wal");
    path.with_file_name(name)
}

fn count_in_file(path: &Path, needle: &str) -> usize {
    fs::read_to_string(path)
        .unwrap_or_default()
        .matches(needle)
        .count()
}

#[test]
fn live_handoff_fails_closed_on_a_foreign_db_and_rolls_back_old_server() {
    // Gate-3 round 2 (G3-R2-SRV-001): the replacement runs the same fail-closed DB pre-flight as a
    // primary start. A foreign WAL database renamed over the live `zynk.db` (the old server keeps
    // its own open inode) makes the replacement exit before any public service; the old server
    // rolls back and keeps serving, and the foreign main/-wal bytes stay identical.
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let marker = base.join("child.pid");
    let received_marker = base.join("received");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let command = format!(
        "sh -c 'echo READY $$ > {}; while read line; do echo got:$line; echo got:$line >> {}; done'",
        marker.display(),
        received_marker.display()
    );
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": command, "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&marker, Duration::from_secs(5));
    let pid_text = fs::read_to_string(&marker).unwrap();
    let child_pid: u32 = pid_text.split_whitespace().last().unwrap().parse().unwrap();

    // The DB home is swapped as a whole: the old server keeps its open inodes (and its own
    // `-wal`/`-shm`) under the moved-aside directory, and the replacement resolves the same
    // `ZYNK_SQLITE_HOME` to a directory that now holds only the foreign pair.
    let sqlite_home = config_home.join("sqlite");
    let live_db = sqlite_home.join("zynk.db");
    assert!(
        live_db.exists(),
        "the running server must have initialized its DB"
    );
    fs::rename(&sqlite_home, base.join("sqlite.old")).unwrap();
    plant_foreign_wal_db(
        &live_db,
        "CREATE TABLE secrets (v TEXT); INSERT INTO secrets VALUES ('FOREIGN-HANDOFF-SECRET')",
    );
    let foreign_before = (
        fs::read(&live_db).unwrap(),
        fs::read(wal_sidecar(&live_db)).unwrap(),
    );
    let server_log = config_home.join("zynk-dev").join("zynk-server.log");
    let aborted_before = count_in_file(&server_log, "server startup aborted");

    let failed = request(
        &api_socket,
        serde_json::json!({"id":"test:handoff-foreign","method":"server.live_handoff","params":{}}),
    );
    assert!(
        failed.get("error").is_some(),
        "handoff onto a foreign DB must fail: {failed}"
    );
    wait_for_api(&api_socket, Duration::from_secs(10));
    assert_eq!(unsafe { libc::kill(child_pid as libc::pid_t, 0) }, 0);
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:send-after-foreign-handoff",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": "after-foreign-handoff", "keys": ["Enter"]}
        }),
    ));
    wait_for_file_contains(
        &received_marker,
        "got:after-foreign-handoff",
        Duration::from_secs(5),
    );
    assert_eq!(
        (
            fs::read(&live_db).unwrap(),
            fs::read(wal_sidecar(&live_db)).unwrap()
        ),
        foreign_before,
        "the foreign main/-wal bytes changed"
    );
    let log = wait_for_file_contains(&server_log, "db_foreign_conflict", Duration::from_secs(5));
    assert!(
        count_in_file(&server_log, "server startup aborted") > aborted_before,
        "the replacement must log the fail-closed cause durably:\n{log}"
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    drop(spawned);
    cleanup_test_base(&base);
}

// ---- Codex Gate-2 round 8: DB workers and in-flight sends across a live handoff ----

/// Run the `zynk` CLI against the spawned server (same isolation as the server env).
fn run_zynk_cli(
    config_home: &Path,
    runtime_dir: &Path,
    api_socket: &Path,
    args: &[&str],
) -> String {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_zynk"));
    support::scrub_pane_injected_env(&mut command);
    let output = command
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("ZYNK_SOCKET_PATH", api_socket)
        .env("ZYNK_SQLITE_HOME", config_home.join("sqlite"))
        .env_remove("ZYNK_HOME")
        .env_remove("ZYNK_CLIENT_SOCKET_PATH")
        .env_remove("ZYNK_ENV")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "zynk {} failed ({:?}): {}
{}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// `zynk send <pane> -- <body>` → the F4 outcome JSON (message_id, conversation_id, ...).
fn zynk_send(
    config_home: &Path,
    runtime_dir: &Path,
    api_socket: &Path,
    pane_id: &str,
    body: &str,
) -> serde_json::Value {
    let stdout = run_zynk_cli(
        config_home,
        runtime_dir,
        api_socket,
        &["send", pane_id, "--", body],
    );
    let line = stdout
        .lines()
        .find(|line| line.trim_start().starts_with('{'))
        .unwrap_or_else(|| panic!("no JSON outcome in: {stdout}"));
    let outcome: serde_json::Value = serde_json::from_str(line).unwrap();
    assert!(outcome.get("error").is_none(), "send failed: {outcome}");
    outcome
}

/// Hook-authoritative agent identity for `pane_id` the way a shipped (non-native) integration
/// reports it: the official `zynk:<agent>` source WITH the agent's session id, which grants hook
/// authority and the session ref in one report. The session is the durable receipt anchor — it
/// survives the live handoff (terminal ids do not: the replacement allocates new ones). A generic
/// `hook` source cannot carry a session id, and a reserved-native label (claude/codex) gets its
/// authority from the server's native path, so the tests report as `pi`.
fn report_agent(api_socket: &Path, pane_id: &str, label: &str) {
    assert_ok(pane_request(
        api_socket,
        pane_id,
        serde_json::json!({
            "id": "test:report-agent",
            "method": "pane.report_agent",
            "params": {
                "pane_id": pane_id,
                "source": format!("zynk:{label}"),
                "agent": label,
                "state": "idle",
                "agent_session_id": format!("sess-{pane_id}")
            }
        }),
    ));
}

fn pane_request(api_socket: &Path, pane_id: &str, value: serde_json::Value) -> serde_json::Value {
    support::pane_authority::request_from_pane(
        api_socket,
        env!("CARGO_BIN_EXE_zynk"),
        pane_id,
        &value.to_string(),
    )
}

/// The receipt request an agent hook sends for a delivered message.
fn receipt_request(sent: &serde_json::Value, receiver_pane: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "test:receipt",
        "method": "zynk.message_received",
        "params": {
            "pane_id": receiver_pane,
            "message_id": sent["message_id"],
            "conversation_id": sent["conversation_id"],
            "conversation_seq": sent["conversation_seq"],
            "runtime_session_id": sent["runtime_session_id"],
            "socket_namespace": sent["socket_namespace"]
        }
    })
}

fn db_block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

async fn open_db(db: &Path) -> sqlx::SqliteConnection {
    use sqlx::Connection;
    sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(db)
            .create_if_missing(false),
    )
    .await
    .unwrap()
}

fn delivery_event_types(db: &Path, message_id: &str) -> Vec<String> {
    use sqlx::Row;
    db_block_on(async {
        let mut conn = open_db(db).await;
        sqlx::query("SELECT event_type FROM delivery_events WHERE message_id = ? ORDER BY seq")
            .bind(message_id)
            .fetch_all(&mut conn)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.get::<String, _>("event_type"))
            .collect()
    })
}

/// Model the sender's legitimate in-flight window: its message row is committed, but its first
/// transport event is not recorded yet (`pane send` persists, then dispatches, then records).
fn erase_delivery_events(db: &Path, message_id: &str) {
    db_block_on(async {
        let mut conn = open_db(db).await;
        sqlx::query("DELETE FROM delivery_events WHERE message_id = ?")
            .bind(message_id)
            .execute(&mut conn)
            .await
            .unwrap();
    });
}

fn embedding_job(db: &Path, message_id: &str) -> Option<(String, i64)> {
    use sqlx::Row;
    db_block_on(async {
        let mut conn = open_db(db).await;
        sqlx::query("SELECT status, attempts FROM embedding_jobs WHERE message_id = ?")
            .bind(message_id)
            .fetch_optional(&mut conn)
            .await
            .unwrap()
            .map(|row| {
                (
                    row.get::<String, _>("status"),
                    row.get::<i64, _>("attempts"),
                )
            })
    })
}

fn embedding_rows(db: &Path, message_id: &str) -> i64 {
    use sqlx::Row;
    db_block_on(async {
        let mut conn = open_db(db).await;
        sqlx::query("SELECT count(*) AS c FROM message_embeddings WHERE message_id = ?")
            .bind(message_id)
            .fetch_one(&mut conn)
            .await
            .unwrap()
            .get::<i64, _>("c")
    })
}

fn wait_for_embedding_job(db: &Path, message_id: &str, wanted: (&str, i64), timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let state = embedding_job(db, message_id);
        if state.as_ref().map(|(s, a)| (s.as_str(), *a)) == Some(wanted) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "embedding job for {message_id} never reached {wanted:?} (now {state:?})"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn socket_ino(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|meta| meta.ino())
}

/// Send `server.live_handoff` on its own thread (the old server blocks inside it while it waits
/// for its workers / the replacement); the response arrives on the returned channel.
fn spawn_handoff_request(api_socket: &Path) -> std::sync::mpsc::Receiver<serde_json::Value> {
    let (tx, rx) = std::sync::mpsc::channel();
    let api_socket = api_socket.to_path_buf();
    thread::spawn(move || {
        let _ = tx.send(request(
            &api_socket,
            serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
        ));
    });
    rx
}

/// After a successful handoff: the replacement's pid, registered for unconditional cleanup.
fn register_replacement(runtime_dir: &Path, old_pid: Option<u32>) {
    if let Some(old_pid) = old_pid {
        let pid = wait_for_replacement_server_pid(runtime_dir, old_pid, Duration::from_secs(10));
        register_spawned_zynk_pid(Some(pid));
    }
}

struct HandoffFixture {
    base: PathBuf,
    config_home: PathBuf,
    runtime_dir: PathBuf,
    api_socket: PathBuf,
    db: PathBuf,
    pane_id: String,
    spawned: SpawnedZynk,
}

/// A server with one root pane; `extra_env` customizes the server process (test hooks).
fn handoff_fixture(extra_env: &[(&str, &str)]) -> HandoffFixture {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let spawned = spawn_server_with_env(&config_home, &runtime_dir, &api_socket, extra_env);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    support::pane_authority::prepare_for_agent(&api_socket, env!("CARGO_BIN_EXE_zynk"), &pane_id);
    HandoffFixture {
        db: config_home.join("sqlite").join("zynk.db"),
        base,
        config_home,
        runtime_dir,
        api_socket,
        pane_id,
        spawned,
    }
}

fn in_flight_send_is_not_failed_by_a_handoff(rollback: bool) {
    // Codex Gate-2 round 8 (P1): the replacement's DB pre-flight must not run orphan-message
    // recovery — the old server is alive and a sender may be between persisting its message and its
    // first transport event. A synthesized `failed` would make the sender's later `submitted`
    // invalid (`invalid_delivery_transition`) and the message could never be receipted.
    let _lock = test_lock();
    let env: &[(&str, &str)] = if rollback {
        &[("ZYNK_TEST_HANDOFF_IMPORT_FAIL", "after_restored")]
    } else {
        &[]
    };
    let f = handoff_fixture(env);
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let sent = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "in flight",
    );
    let message_id = sent["message_id"].as_str().unwrap().to_string();
    assert_eq!(delivery_event_types(&f.db, &message_id), vec!["submitted"]);
    erase_delivery_events(&f.db, &message_id);

    let response = request(
        &f.api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    );
    if rollback {
        assert!(
            response.get("error").is_some(),
            "handoff should roll back: {response}"
        );
    } else {
        assert_ok(response);
        register_replacement(&f.runtime_dir, f.spawned.child.process_id());
        drop(f.spawned);
    }
    wait_for_api(&f.api_socket, Duration::from_secs(10));
    assert_eq!(
        delivery_event_types(&f.db, &message_id),
        Vec::<String>::new(),
        "the handoff synthesized a delivery event for an in-flight send"
    );
    // A later send on the same server still works end to end (the sender records `submitted`);
    // the receiver's hook re-reports its identity as agent hooks do on every event.
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let later = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "after handoff",
    );
    assert_eq!(
        delivery_event_types(&f.db, later["message_id"].as_str().unwrap()),
        vec!["submitted"]
    );
    let _ = request(
        &f.api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&f.base);
}

#[test]
fn live_handoff_does_not_fail_an_in_flight_send() {
    in_flight_send_is_not_failed_by_a_handoff(false);
}

#[test]
fn rolled_back_live_handoff_does_not_fail_an_in_flight_send() {
    in_flight_send_is_not_failed_by_a_handoff(true);
}

fn db_workers_hand_over_a_blocked_job(commit_fails: bool) {
    // Codex Gate-2 rounds 8/9: a job blocked inside the old server's embedding worker keeps the
    // handoff from moving service at all until the worker is idle (bounded pause BEFORE any socket
    // is withdrawn); once released within the deadline the old worker finishes it, the replacement
    // starts its workers only after "committed", and a failed commit restores the old server's
    // workers. The job is attempted exactly once with exactly one embedding row either way.
    let _lock = test_lock();
    let base_hint = unique_test_dir();
    let release = base_hint.join("release-embedding");
    let release_str = release.to_string_lossy().to_string();
    let mut env: Vec<(&str, &str)> = vec![
        ("ZYNK_EMBED_PROVIDER", "fake-blocking"),
        ("ZYNK_TEST_EMBED_RELEASE_FILE", &release_str),
        ("ZYNK_EMBED_POLL_MS", "50"),
    ];
    if commit_fails {
        env.push(("ZYNK_TEST_HANDOFF_COMMIT_FAIL", "1"));
    }
    let f = handoff_fixture(&env);
    fs::create_dir_all(&base_hint).unwrap();
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let sent = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "before handoff",
    );
    let message_id = sent["message_id"].as_str().unwrap().to_string();
    wait_for_embedding_job(&f.db, &message_id, ("running", 1), Duration::from_secs(10));

    let before_ino = socket_ino(&f.api_socket).expect("old API socket");
    let old_pid = f.spawned.child.process_id();
    let handoff = spawn_handoff_request(&f.api_socket);
    // Phase acknowledgement: the request has entered the worker pause (durable log line), and the
    // job is still held — the handoff must neither complete nor withdraw service.
    let server_log = f.config_home.join("zynk-dev").join("zynk-server.log");
    wait_for_file_contains(
        &server_log,
        "pausing DB workers before withdrawing service",
        Duration::from_secs(10),
    );
    thread::sleep(Duration::from_millis(150));
    assert!(
        matches!(
            handoff.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ),
        "the handoff completed while the old worker still owned a running job"
    );
    assert_eq!(
        embedding_job(&f.db, &message_id),
        Some(("running".to_string(), 1))
    );
    assert_eq!(
        socket_ino(&f.api_socket),
        Some(before_ino),
        "service was withdrawn while blocked"
    );
    fs::write(&release, b"go").unwrap();
    let response = handoff
        .recv_timeout(Duration::from_secs(30))
        .expect("handoff response within the bounded wait");
    if commit_fails {
        assert_eq!(response["error"]["code"], "handoff_failed", "{response}");
        assert_eq!(
            response["error"]["message"], "test handoff commit failure",
            "only the injected commit failure counts: {response}"
        );
    } else {
        assert_ok(response);
        register_replacement(&f.runtime_dir, old_pid);
        drop(f.spawned);
    }
    wait_for_api(&f.api_socket, Duration::from_secs(10));

    wait_for_embedding_job(&f.db, &message_id, ("done", 1), Duration::from_secs(10));
    assert_eq!(
        embedding_rows(&f.db, &message_id),
        1,
        "exactly one embedding row"
    );

    // The serving server (replacement, or the restored old one) owns a working receipt worker ...
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let receipt = pane_request(
        &f.api_socket,
        &f.pane_id,
        receipt_request(&sent, &f.pane_id),
    );
    assert!(receipt.get("error").is_none(), "receipt failed: {receipt}");
    assert_eq!(
        receipt["result"]["delivery_status"], "received",
        "{receipt}"
    );
    // ... and a working embedding worker.
    let later = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "after handoff",
    );
    let later_id = later["message_id"].as_str().unwrap().to_string();
    wait_for_embedding_job(&f.db, &later_id, ("done", 1), Duration::from_secs(10));
    assert_eq!(
        embedding_job(&f.db, &message_id),
        Some(("done".to_string(), 1)),
        "no stale overwrite"
    );

    let _ = request(
        &f.api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&f.base);
    let _ = fs::remove_dir_all(&base_hint);
}

#[test]
fn busy_db_workers_reject_a_live_handoff_within_the_deadline() {
    // Codex Gate-2 round 9 (P2): the worker quiescence is decided BEFORE service is withdrawn and
    // is bounded — a job held past ZYNK_HANDOFF_WORKER_IDLE_MS fails the handoff quickly, the old
    // server never removes a socket, keeps its workers (single owner), and a later handoff succeeds.
    let _lock = test_lock();
    let base_hint = unique_test_dir();
    let release = base_hint.join("release-embedding");
    let release_str = release.to_string_lossy().to_string();
    let f = handoff_fixture(&[
        ("ZYNK_EMBED_PROVIDER", "fake-blocking"),
        ("ZYNK_TEST_EMBED_RELEASE_FILE", &release_str),
        ("ZYNK_EMBED_POLL_MS", "50"),
        ("ZYNK_HANDOFF_WORKER_IDLE_MS", "500"),
    ]);
    fs::create_dir_all(&base_hint).unwrap();
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let sent = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "held job",
    );
    let message_id = sent["message_id"].as_str().unwrap().to_string();
    wait_for_embedding_job(&f.db, &message_id, ("running", 1), Duration::from_secs(10));

    let before_ino = socket_ino(&f.api_socket).expect("old API socket");
    let started = Instant::now();
    let response = spawn_handoff_request(&f.api_socket)
        .recv_timeout(Duration::from_secs(5))
        .expect("a busy handoff must fail within the bounded deadline");
    // ZYNK_HANDOFF_WORKER_IDLE_MS=500: the refusal must land well inside the deadline's order of
    // magnitude, with scheduling margin for saturated hosted runners (Gate-3 round 4).
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a 500 ms worker deadline took {:?}",
        started.elapsed()
    );
    assert_eq!(response["error"]["code"], "handoff_failed", "{response}");
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("busy"),
        "{response}"
    );
    assert_eq!(
        socket_ino(&f.api_socket),
        Some(before_ino),
        "service was withdrawn"
    );
    assert_eq!(
        embedding_job(&f.db, &message_id),
        Some(("running".to_string(), 1))
    );
    wait_for_api(&f.api_socket, Duration::from_secs(5));

    fs::write(&release, b"go").unwrap();
    wait_for_embedding_job(&f.db, &message_id, ("done", 1), Duration::from_secs(10));
    assert_eq!(embedding_rows(&f.db, &message_id), 1);
    // Idle now: the same server hands off successfully and the replacement serves receipts.
    let old_pid = f.spawned.child.process_id();
    let response = spawn_handoff_request(&f.api_socket)
        .recv_timeout(Duration::from_secs(30))
        .expect("handoff response");
    assert_ok(response);
    register_replacement(&f.runtime_dir, old_pid);
    drop(f.spawned);
    wait_for_api(&f.api_socket, Duration::from_secs(10));
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let receipt = pane_request(
        &f.api_socket,
        &f.pane_id,
        receipt_request(&sent, &f.pane_id),
    );
    assert!(receipt.get("error").is_none(), "receipt failed: {receipt}");
    assert_eq!(
        embedding_job(&f.db, &message_id),
        Some(("done".to_string(), 1))
    );

    let _ = request(
        &f.api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&f.base);
    let _ = fs::remove_dir_all(&base_hint);
}

#[test]
fn receipt_backlog_rejects_a_live_handoff_then_drains_and_hands_over() {
    // Codex Gate-2 round 11 (P2): receipts whose API callers already timed out still sit in the
    // worker queue. Quiescence must account for them: while the backlog cannot drain within the
    // idle deadline the handoff is refused with service untouched; once it drained (each receipt
    // committed exactly once) the handoff succeeds. Deterministic via the receipt block-file hook
    // (the worker blocks before each job until the file exists) and a short API receipt timeout.
    let _lock = test_lock();
    let base_hint = unique_test_dir();
    let block = base_hint.join("release-receipts");
    let block_str = block.to_string_lossy().to_string();
    let f = handoff_fixture(&[
        ("ZYNK_TEST_RECEIPT_BLOCK_FILE", &block_str),
        ("ZYNK_RECEIPT_TIMEOUT_MS", "300"),
        ("ZYNK_HANDOFF_WORKER_IDLE_MS", "500"),
        ("ZYNK_EMBED_POLL_MS", "50"),
    ]);
    fs::create_dir_all(&base_hint).unwrap();
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let sent: Vec<serde_json::Value> = (0..3)
        .map(|i| {
            zynk_send(
                &f.config_home,
                &f.runtime_dir,
                &f.api_socket,
                &f.pane_id,
                &format!("receipt {i}"),
            )
        })
        .collect();
    // Three real receipts: each API call times out (the worker is blocked), each job stays queued.
    for message in &sent {
        let response = pane_request(
            &f.api_socket,
            &f.pane_id,
            receipt_request(message, &f.pane_id),
        );
        assert_eq!(
            response["error"]["code"], "receipt_result_unknown",
            "{response}"
        );
    }
    let before_ino = socket_ino(&f.api_socket).expect("old API socket");
    let started = Instant::now();
    let response = spawn_handoff_request(&f.api_socket)
        .recv_timeout(Duration::from_secs(5))
        .expect("a handoff with a receipt backlog must fail within the bounded deadline");
    // ZYNK_HANDOFF_WORKER_IDLE_MS=500: the refusal must land well inside the deadline's order of
    // magnitude, with scheduling margin for saturated hosted runners (Gate-3 round 4).
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a 500 ms worker deadline took {:?}",
        started.elapsed()
    );
    assert_eq!(response["error"]["code"], "handoff_failed", "{response}");
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("busy"),
        "{response}"
    );
    assert_eq!(
        socket_ino(&f.api_socket),
        Some(before_ino),
        "service was withdrawn"
    );
    for message in &sent {
        let id = message["message_id"].as_str().unwrap();
        assert_eq!(
            delivery_event_types(&f.db, id),
            vec!["submitted"],
            "no receipt may commit while blocked"
        );
    }
    // Release: the backlog drains — every receipt commits exactly once — and the handoff succeeds.
    fs::write(&block, b"go").unwrap();
    for message in &sent {
        let id = message["message_id"].as_str().unwrap().to_string();
        let deadline = Instant::now() + Duration::from_secs(10);
        while delivery_event_types(&f.db, &id) != vec!["submitted", "received"] {
            assert!(Instant::now() < deadline, "receipt {id} never committed");
            thread::sleep(Duration::from_millis(25));
        }
    }
    let old_pid = f.spawned.child.process_id();
    let response = spawn_handoff_request(&f.api_socket)
        .recv_timeout(Duration::from_secs(30))
        .expect("handoff response");
    assert_ok(response);
    register_replacement(&f.runtime_dir, old_pid);
    drop(f.spawned);
    wait_for_api(&f.api_socket, Duration::from_secs(10));
    for message in &sent {
        let id = message["message_id"].as_str().unwrap();
        assert_eq!(
            delivery_event_types(&f.db, id),
            vec!["submitted", "received"],
            "exactly once"
        );
    }
    // The replacement serves a fresh receipt.
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let later = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "after handoff",
    );
    let receipt = pane_request(
        &f.api_socket,
        &f.pane_id,
        receipt_request(&later, &f.pane_id),
    );
    assert!(receipt.get("error").is_none(), "receipt failed: {receipt}");

    let _ = request(
        &f.api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&f.base);
    let _ = fs::remove_dir_all(&base_hint);
}

#[test]
fn legacy_handoff_destination_eof_is_reported_with_the_restart_hint() {
    // Codex Gate-2 round 10 (P2): a replacement older than the handoff-version fence (zynk 3.0.x)
    // closes on a manifest it does not understand without answering. The sender must keep serving,
    // and its requester + durable log must carry the transport cause AND the possible-incompatible-
    // peer / restart hint (the old child cannot log anything useful).
    let _lock = test_lock();
    let f = handoff_fixture(&[("ZYNK_TEST_HANDOFF_IMPORT_FAIL", "close_before_validate")]);
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let sent = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "before",
    );
    let message_id = sent["message_id"].as_str().unwrap().to_string();
    wait_for_embedding_job(&f.db, &message_id, ("done", 1), Duration::from_secs(10));
    let before_ino = socket_ino(&f.api_socket).expect("old API socket");

    let response = spawn_handoff_request(&f.api_socket)
        .recv_timeout(Duration::from_secs(30))
        .expect("handoff response");
    assert_eq!(response["error"]["code"], "handoff_failed", "{response}");
    let message = response["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("handoff stream closed while reading line")
            && message.contains("restart zynk normally"),
        "the original EOF cause and the restart hint must both reach the requester: {response}"
    );
    assert_eq!(
        socket_ino(&f.api_socket),
        Some(before_ino),
        "service was withdrawn"
    );
    wait_for_api(&f.api_socket, Duration::from_secs(5));
    let server_log = f.config_home.join("zynk-dev").join("zynk-server.log");
    let log = wait_for_file_contains(&server_log, "restart zynk normally", Duration::from_secs(5));
    assert!(
        log.contains("did not validate the manifest"),
        "the sender must log the failed validation durably:\n{log}"
    );
    let later = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "after",
    );
    let later_id = later["message_id"].as_str().unwrap().to_string();
    wait_for_embedding_job(&f.db, &later_id, ("done", 1), Duration::from_secs(10));
    let receipt = pane_request(
        &f.api_socket,
        &f.pane_id,
        receipt_request(&sent, &f.pane_id),
    );
    assert!(receipt.get("error").is_none(), "receipt failed: {receipt}");

    let _ = request(
        &f.api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&f.base);
}

#[test]
fn legacy_handoff_sender_is_rejected_before_service_moves() {
    // Codex Gate-2 round 9 (P2): the ordered DB-worker handover is a protocol contract. A sender
    // speaking handoff version 1 (zynk 3.0.x, which sends "committed" without quiescing its
    // workers) is rejected by the replacement before "validated": the old server rolls back with
    // its sockets and workers untouched, and the reason is in the durable server log.
    let _lock = test_lock();
    let f = handoff_fixture(&[("ZYNK_TEST_HANDOFF_MANIFEST_VERSION", "1")]);
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let sent = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "before",
    );
    let message_id = sent["message_id"].as_str().unwrap().to_string();
    wait_for_embedding_job(&f.db, &message_id, ("done", 1), Duration::from_secs(10));
    let before_ino = socket_ino(&f.api_socket).expect("old API socket");

    let response = spawn_handoff_request(&f.api_socket)
        .recv_timeout(Duration::from_secs(30))
        .expect("handoff response");
    assert_eq!(response["error"]["code"], "handoff_failed", "{response}");
    let message = response["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("unsupported handoff version 1")
            && message.contains("restart zynk normally"),
        "the version mismatch and its remedy must reach the requester: {response}"
    );
    assert_eq!(
        socket_ino(&f.api_socket),
        Some(before_ino),
        "service was withdrawn"
    );
    wait_for_api(&f.api_socket, Duration::from_secs(5));
    let server_log = f.config_home.join("zynk-dev").join("zynk-server.log");
    wait_for_file_contains(
        &server_log,
        "unsupported handoff version 1",
        Duration::from_secs(5),
    );
    // Still serving with its own workers.
    let later = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "after",
    );
    let later_id = later["message_id"].as_str().unwrap().to_string();
    wait_for_embedding_job(&f.db, &later_id, ("done", 1), Duration::from_secs(10));
    let receipt = pane_request(
        &f.api_socket,
        &f.pane_id,
        receipt_request(&sent, &f.pane_id),
    );
    assert!(receipt.get("error").is_none(), "receipt failed: {receipt}");

    let _ = request(
        &f.api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&f.base);
}

#[test]
fn live_handoff_hands_the_db_workers_over_without_duplicate_processing() {
    db_workers_hand_over_a_blocked_job(false);
}

#[test]
fn failed_live_handoff_commit_restores_the_db_workers() {
    db_workers_hand_over_a_blocked_job(true);
}

#[test]
fn live_handoff_bad_expected_protocol_rolls_back_old_server() {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let marker = base.join("child.pid");
    let received_marker = base.join("received");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let command = format!(
        "sh -c 'echo READY $$ > {}; while read line; do echo got:$line; echo got:$line >> {}; done'",
        marker.display(),
        received_marker.display()
    );
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": command, "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&marker, Duration::from_secs(5));
    let pid_text = fs::read_to_string(&marker).unwrap();
    let child_pid: u32 = pid_text.split_whitespace().last().unwrap().parse().unwrap();

    let failed = request(
        &api_socket,
        serde_json::json!({
            "id": "test:bad-handoff",
            "method": "server.live_handoff",
            "params": {"expected_protocol": 999999}
        }),
    );
    assert!(
        failed.get("error").is_some(),
        "bad protocol handoff should fail: {failed}"
    );
    wait_for_api(&api_socket, Duration::from_secs(5));
    assert_eq!(unsafe { libc::kill(child_pid as libc::pid_t, 0) }, 0);

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:send-after-failed-handoff",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": "after-failed-handoff", "keys": ["Enter"]}
        }),
    ));
    wait_for_file_contains(
        &received_marker,
        "got:after-failed-handoff",
        Duration::from_secs(5),
    );
    wait_for_output(&api_socket, &pane_id, "got:after-failed-handoff");

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    drop(spawned);
    cleanup_test_base(&base);
}

fn live_handoff_import_failure_rolls_back_old_server_at(failure_point: &str) {
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let client_socket = runtime_dir.join("zynk-client.sock");
    let marker = base.join("child.pid");
    let received_marker = base.join("received");

    let spawned = spawn_server_with_env(
        &config_home,
        &runtime_dir,
        &api_socket,
        &[("ZYNK_TEST_HANDOFF_IMPORT_FAIL", failure_point)],
    );
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let command = format!(
        "sh -c 'echo READY $$ > {}; while read line; do echo got:$line; echo got:$line >> {}; done'",
        marker.display(),
        received_marker.display()
    );
    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": command, "keys": ["Enter"]}
        }),
    ));
    support::wait_for_file(&marker, Duration::from_secs(5));
    let pid_text = fs::read_to_string(&marker).unwrap();
    let child_pid: u32 = pid_text.split_whitespace().last().unwrap().parse().unwrap();

    let failed = request(
        &api_socket,
        serde_json::json!({"id":"test:handoff-fail","method":"server.live_handoff","params":{}}),
    );
    assert!(
        failed.get("error").is_some(),
        "{failure_point} handoff should fail: {failed}"
    );
    wait_for_api(&api_socket, Duration::from_secs(10));
    wait_for_socket(&client_socket, Duration::from_secs(5));
    assert_eq!(unsafe { libc::kill(child_pid as libc::pid_t, 0) }, 0);

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:pane:send-after-import-failure",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": failure_point, "keys": ["Enter"]}
        }),
    ));
    wait_for_file_contains(
        &received_marker,
        &format!("got:{failure_point}"),
        Duration::from_secs(5),
    );

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    drop(spawned);
    cleanup_test_base(&base);
}

#[test]
fn live_handoff_after_restored_failure_rolls_back_old_server() {
    live_handoff_import_failure_rolls_back_old_server_at("after_restored");
}

/// Probe the receipt identity gate on `pane_id`.
///
/// `zynk.message_received` resolves the hook-AUTHORITATIVE receiver before it looks at
/// the message at all (`src/app/api/zynk.rs`), so a request naming ids no conversation
/// has answers `receiver_identity_unverified` exactly when the pane holds no usable
/// hook identity, and something else the moment it does. That is the whole question
/// these cases ask, and it needs no conversation to ask it.
fn receipt_identity_error(api_socket: &Path, pane_id: &str) -> String {
    let response = pane_request(
        api_socket,
        pane_id,
        serde_json::json!({
            "id": "test:receipt",
            "method": "zynk.message_received",
            "params": {
                "pane_id": pane_id,
                "message_id": "msg_handoff_probe",
                "conversation_id": "conv_handoff_probe",
                "conversation_seq": 1,
                "runtime_session_id": "rt_handoff_probe",
                "socket_namespace": "ns_handoff_probe"
            }
        }),
    );
    response["error"]["code"].as_str().unwrap_or("").to_string()
}

fn report_pi_agent(api_socket: &Path, pane_id: &str, seq: u64, session: &str) -> serde_json::Value {
    if cfg!(target_os = "macos") {
        return support::pane_authority::outside_request(
            api_socket,
            env!("CARGO_BIN_EXE_zynk"),
            &pi_report_request(pane_id, seq, session).to_string(),
        );
    }
    request(api_socket, pi_report_request(pane_id, seq, session))
}

fn report_pi_from_pane(
    api_socket: &Path,
    pane_id: &str,
    seq: u64,
    session: &str,
) -> serde_json::Value {
    pane_request(
        api_socket,
        pane_id,
        pi_report_request(pane_id, seq, session),
    )
}

#[test]
fn a2_inbox_two_helpers_keep_their_anchors_through_live_handoff() {
    let _lock = test_lock();
    a2_inbox_survives_server_replacement(true, InboxReplacementProbe::None);
}

#[test]
fn a2_r5_hookless_helpers_keep_terminal_only_inboxes_through_live_handoff() {
    let _lock = test_lock();
    a2_inbox_survives_server_replacement(true, InboxReplacementProbe::Hookless);
}

#[test]
fn a2_inbox_two_helpers_recover_their_own_sessions_after_cold_restore() {
    let _lock = test_lock();
    a2_inbox_survives_server_replacement(false, InboxReplacementProbe::None);
}

#[test]
fn a2_r5_inbox_cold_restore_joins_only_a_current_live_hook_session() {
    let _lock = test_lock();
    a2_inbox_survives_server_replacement(false, InboxReplacementProbe::NewPi);
}

#[test]
fn a2_r5_reserved_native_inbox_is_terminal_only_after_fresh_start_and_resume() {
    let _lock = test_lock();
    a2_inbox_survives_server_replacement(false, InboxReplacementProbe::NewClaude);
}

#[test]
fn a2_r5_inbox_rejects_intent_retention_but_keeps_reported_live_retention() {
    let _lock = test_lock();
    a2_inbox_survives_server_replacement(false, InboxReplacementProbe::RetainedPi);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InboxReplacementProbe {
    None,
    Hookless,
    NewPi,
    RetainedPi,
    NewClaude,
}

fn a2_inbox_survives_server_replacement(live: bool, probe: InboxReplacementProbe) {
    let label = if probe == InboxReplacementProbe::NewClaude {
        "claude"
    } else {
        "pi"
    };
    let config = tempfile::NamedTempFile::new_in(support::test_root()).unwrap();
    fs::write(
        config.path(),
        "onboarding = false\n[session]\nresume_agents_on_restore = false\n",
    )
    .unwrap();
    let env = [
        ("ZYNK_TEST_TRUST_PEER_PID", "disabled"),
        ("ZYNK_CONFIG_PATH", config.path().to_str().unwrap()),
    ];
    let mut f = handoff_fixture(&env);
    let split = request(
        &f.api_socket,
        serde_json::json!({
        "id":"split-helper", "method":"pane.split", "params":{
            "target_pane_id":f.pane_id, "direction":"right"}}),
    );
    assert!(split.get("error").is_none(), "{split}");
    let second = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let panes = [&f.pane_id, &second];
    let source = f.base.join(format!("{label}.c"));
    let agent = f.base.join(label);
    fs::write(
        &source,
        "#include <stdio.h>\nint main(void) { while (getchar() != EOF) {} return 0; }\n",
    )
    .unwrap();
    let compiled = std::process::Command::new("cc")
        .arg(&source)
        .arg("-o")
        .arg(&agent)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let pane_info = |pane: &str| {
        request(
            &f.api_socket,
            serde_json::json!({
        "id":"inbox-pane", "method":"pane.get", "params":{"pane_id":pane}}),
        )["result"]["pane"]
            .clone()
    };
    let report_start = |pane: &str, sequence: u64, session: &str, reason: &str| {
        let script = format!(
            "import os, subprocess, sys\np = subprocess.run([os.environ['ZYNK_BIN_PATH'], 'pane', 'report-agent-session', os.environ['ZYNK_PANE_ID'], '--source', 'zynk:{label}', '--agent', '{label}', '--agent-session-id', '{session}', '--session-start-source', '{reason}', '--seq', '{sequence}'], capture_output=True, timeout=5)\nprint(p.stdout.decode())\nprint(p.stderr.decode(), file=sys.stderr)\nsys.exit(p.returncode)\n");
        let output = support::pane_authority::integration_from_pane(
            &f.api_socket,
            pane,
            "python3",
            &script,
            &[],
        );
        assert_eq!(output.code, 0, "{} {}", output.stdout, output.stderr);
    };
    let report_session = |pane: &str, sequence: u64, session: &str| {
        if label == "claude" {
            report_start(
                pane,
                sequence,
                session,
                if sequence == 1 { "startup" } else { "resume" },
            );
            return;
        }
        let script = format!(
            "import os, subprocess, sys\np = subprocess.run([os.environ['ZYNK_BIN_PATH'], 'pane', 'report-agent', os.environ['ZYNK_PANE_ID'], '--source', 'zynk:pi', '--agent', 'pi', '--state', 'idle', '--agent-session-id', '{session}', '--seq', '{sequence}'], capture_output=True, timeout=5)\nprint(p.stdout.decode())\nprint(p.stderr.decode(), file=sys.stderr)\nsys.exit(p.returncode)\n");
        let output = support::pane_authority::integration_from_pane(
            &f.api_socket,
            pane,
            "python3",
            &script,
            &[],
        );
        assert_eq!(output.code, 0, "{} {}", output.stdout, output.stderr);
    };
    let wait_for_helper = |pane: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while pane_info(pane)["agent"] != label {
            assert!(
                Instant::now() < deadline,
                "owned {label} not detected: {}",
                pane_info(pane)
            );
            thread::sleep(Duration::from_millis(25));
        }
    };
    let start_helpers = |sequence: u64, report: bool| {
        for (index, pane) in panes.iter().enumerate() {
            support::pane_authority::prepare_integration_driver(
                &f.api_socket,
                env!("CARGO_BIN_EXE_zynk"),
                pane,
            );
            send_pane_line(&f.api_socket, pane, &format!("'{}'", agent.display()));
            wait_for_helper(pane);
            if report {
                report_session(pane, sequence, &format!("r3-helper-{index}"));
            }
        }
    };
    let inbox = |pane: &str| {
        let output = support::pane_authority::integration_from_pane(&f.api_socket, pane, "python3",
            "import os, subprocess, sys\np = subprocess.run([os.environ['ZYNK_BIN_PATH'], 'inbox', '--json'], capture_output=True, timeout=5)\nprint(p.stdout.decode())\nprint(p.stderr.decode(), file=sys.stderr)\nsys.exit(p.returncode)\n", &[]);
        assert_eq!(output.code, 0, "{} {}", output.stdout, output.stderr);
        let value = serde_json::from_str::<serde_json::Value>(output.stdout.trim()).unwrap();
        assert_eq!(
            value["result"], "ok",
            "inbox must resolve its caller: {value}"
        );
        value
    };
    let message_ids = |value: serde_json::Value| {
        value["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["message_id"].clone())
            .collect::<Vec<_>>()
    };
    start_helpers(1, probe != InboxReplacementProbe::Hookless);
    let anchors: Vec<_> = panes
        .iter()
        .map(|pane| pane_info(pane)["terminal_id"].clone())
        .collect();
    let mut expected = [Vec::new(), Vec::new()];
    for (index, pane) in panes.iter().enumerate() {
        let sent = zynk_send(
            &f.config_home,
            &f.runtime_dir,
            &f.api_socket,
            pane,
            &format!("helper {index} old verdict"),
        );
        expected[index].push(sent["message_id"].clone());
        assert_eq!(inbox(pane)["messages"][0]["message_id"], expected[index][0]);
        let recorded = db_block_on(async {
            let mut conn = open_db(&f.db).await;
            sqlx::query_as::<
                _,
                (
                    String,
                    String,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                ),
            >(
                "SELECT p.terminal_id, p.agent_label, p.agent_session_source, \
                 p.agent_session_kind, p.agent_session_value FROM messages m \
                 JOIN conversation_participants p ON p.id = m.to_participant_id WHERE m.id = ?",
            )
            .bind(sent["message_id"].as_str().unwrap())
            .fetch_one(&mut conn)
            .await
            .unwrap()
        });
        let has_hook = probe != InboxReplacementProbe::Hookless;
        assert_eq!(
            recorded,
            (
                anchors[index].as_str().unwrap().to_string(),
                label.to_string(),
                has_hook.then(|| format!("zynk:{label}")),
                has_hook.then(|| "id".to_string()),
                has_hook.then(|| format!("r3-helper-{index}")),
            ),
            "probe must retain its old terminal and optional session"
        );
    }
    let probe_ids: Vec<_> = expected.iter().flatten().cloned().collect();
    let mut restarted = None;
    let mut intent_checks = Vec::new();
    let mut source_observations = Vec::new();
    if live {
        assert_ok(request(
            &f.api_socket,
            serde_json::json!({
            "id":"inbox-handoff", "method":"server.live_handoff", "params":{}}),
        ));
        register_replacement(&f.runtime_dir, f.spawned.child.process_id());
        wait_for_api(&f.api_socket, Duration::from_secs(10));
    } else {
        assert_ok(request(
            &f.api_socket,
            serde_json::json!({
            "id":"inbox-stop", "method":"server.stop", "params":{}}),
        ));
        // Drain the owned outer PTY, as the Darwin receipt fixture does on stop.
        let fd = f.spawned._master.as_raw_fd().unwrap();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let mut reader = f.spawned._master.try_clone_reader().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while f.spawned.child.try_wait().unwrap().is_none() {
            let mut bytes = [0; 4096];
            loop {
                match std::io::Read::read(&mut reader, &mut bytes) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::WouldBlock
                            || err.raw_os_error() == Some(libc::EIO) =>
                    {
                        break
                    }
                    Err(err) => panic!("owned outer PTY drain failed: {err}"),
                }
            }
            assert!(Instant::now() < deadline, "owned old server did not stop");
            thread::sleep(Duration::from_millis(20));
        }
        for pane in panes {
            fs::remove_dir_all(f.runtime_dir.join(format!("pane-caller-{pane}"))).unwrap();
        }
        restarted = Some(spawn_server_with_env(
            &f.config_home,
            &f.runtime_dir,
            &f.api_socket,
            &env,
        ));
        wait_for_api(&f.api_socket, Duration::from_secs(10));
        if probe == InboxReplacementProbe::NewPi {
            let mut terminal_rows = [Vec::new(), Vec::new()];
            for (index, pane) in panes.iter().enumerate() {
                support::pane_authority::prepare_integration_driver(
                    &f.api_socket,
                    env!("CARGO_BIN_EXE_zynk"),
                    pane,
                );
                intent_checks.push((
                    "plain shell with saved intent",
                    index,
                    message_ids(inbox(pane)),
                    terminal_rows[index].clone(),
                ));
            }
            start_helpers(2, false);
            for (index, pane) in panes.iter().enumerate() {
                let sent = zynk_send(
                    &f.config_home,
                    &f.runtime_dir,
                    &f.api_socket,
                    pane,
                    &format!("helper {index} current terminal verdict"),
                );
                terminal_rows[index].push(sent["message_id"].clone());
                intent_checks.push((
                    "running helper before its hook",
                    index,
                    message_ids(inbox(pane)),
                    terminal_rows[index].clone(),
                ));
            }
            report_session(panes[0], 2, "r3-helper-0");
            report_start(panes[1], 2, "r5-different-session", "new");
            report_session(panes[1], 3, "r5-different-session");
            assert_eq!(pane_info(panes[0])["agent_session"]["value"], "r3-helper-0");
            assert_eq!(
                pane_info(panes[1])["agent_session"]["value"],
                "r5-different-session"
            );
            expected[1].clear();
            for (index, pane) in panes.iter().enumerate() {
                expected[index].extend(terminal_rows[index].clone());
                intent_checks.push((
                    "confirmed current hook session",
                    index,
                    message_ids(inbox(pane)),
                    expected[index].clone(),
                ));
            }
        } else if probe == InboxReplacementProbe::RetainedPi {
            start_helpers(2, false);
            report_session(panes[0], 2, "different-unreported-session");
            report_session(panes[1], 2, "r3-helper-1");
            report_session(panes[1], 3, "different-live-report");
            assert_eq!(pane_info(panes[0])["agent_session"]["value"], "r3-helper-0");
            assert_eq!(pane_info(panes[1])["agent_session"]["value"], "r3-helper-1");
            expected[0].clear();
            for (index, pane) in panes.iter().enumerate() {
                intent_checks.push((
                    if index == 0 {
                        "session retained from restored intent"
                    } else {
                        "session retained against reported live authority"
                    },
                    index,
                    message_ids(inbox(pane)),
                    expected[index].clone(),
                ));
            }
        } else if probe == InboxReplacementProbe::NewClaude {
            start_helpers(2, false);
            report_start(panes[0], 2, "r5-fresh-claude-session", "startup");
            report_start(panes[1], 2, "r3-helper-1", "resume");
            // These are the unchanged native-source retention/display contracts.
            assert_eq!(pane_info(panes[0])["agent_session"]["value"], "r3-helper-0");
            assert_eq!(pane_info(panes[1])["agent_session"]["value"], "r3-helper-1");
            expected[0].clear();
            expected[1].clear();
            for (index, pane) in panes.iter().enumerate() {
                let observed = request(
                    &f.api_socket,
                    serde_json::json!({
                        "id":"native-provenance", "method":"pane.get",
                        "params":{"pane_id":pane, "include_hook_agent_session":true}
                    }),
                );
                source_observations.push(serde_json::json!({
                    "helper":index,
                    "displayed_session":observed["result"]["pane"]["agent_session"],
                    "hook_agent_session":observed["result"]["hook_agent_session"]
                }));
                intent_checks.push((
                    if index == 0 {
                        "fresh Claude startup retains only intent"
                    } else {
                        "reserved-native resume stays terminal-only"
                    },
                    index,
                    message_ids(inbox(pane)),
                    expected[index].clone(),
                ));
            }
        } else {
            // Cold restore creates new PTYs; the same two sessions resume in them.
            start_helpers(2, true);
        }
    }
    let after: Vec<_> = panes
        .iter()
        .map(|pane| pane_info(pane)["terminal_id"].clone())
        .collect();
    if probe == InboxReplacementProbe::Hookless {
        for pane in panes {
            // Unlike a hook import, this path has no seeded agent presentation.
            wait_for_helper(pane);
            assert!(
                pane_info(pane)["agent_session"].is_null(),
                "hookless import gained a session"
            );
        }
    }
    let mut actual = Vec::new();
    let mut label_reads = Vec::new();
    for (index, pane) in panes.iter().enumerate() {
        let sent = zynk_send(
            &f.config_home,
            &f.runtime_dir,
            &f.api_socket,
            pane,
            &format!("helper {index} new verdict"),
        );
        expected[index].push(sent["message_id"].clone());
        let found = inbox(pane);
        actual.push(
            found["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["message_id"].clone())
                .collect::<Vec<_>>(),
        );
        if probe == InboxReplacementProbe::NewClaude {
            let output = support::pane_authority::integration_from_pane(
                &f.api_socket, pane, "python3",
                "import os, subprocess, sys\np = subprocess.run([os.environ['ZYNK_BIN_PATH'], 'inbox', '--agent', 'claude', '--json'], capture_output=True, timeout=5)\nprint(p.stdout.decode())\nprint(p.stderr.decode(), file=sys.stderr)\nsys.exit(p.returncode)\n", &[],
            );
            assert_eq!(output.code, 0, "{} {}", output.stdout, output.stderr);
            let value: serde_json::Value = serde_json::from_str(output.stdout.trim()).unwrap();
            assert_eq!(value["result"], "ok", "{value}");
            label_reads.push(message_ids(value));
        }
    }
    let _ = request(
        &f.api_socket,
        serde_json::json!({"id":"inbox-final-stop", "method":"server.stop", "params":{}}),
    );
    drop(restarted);
    drop(f.spawned);
    cleanup_test_base(&f.base);
    for observation in source_observations {
        eprintln!("native session provenance observation: {observation}");
    }
    for ids in label_reads {
        for probe in &probe_ids {
            assert!(
                ids.contains(probe),
                "explicit label-wide inbox omitted {probe}"
            );
        }
    }
    for (phase, index, mut actual, mut expected) in intent_checks {
        for probe in &probe_ids {
            assert_eq!(
                actual.contains(probe),
                expected.contains(probe),
                "helper {index}: {phase}: historical probe {probe} must be visible only with its current live hook session; actual={actual:?}"
            );
        }
        actual.sort_by_key(|id| id.to_string());
        expected.sort_by_key(|id| id.to_string());
        assert_eq!(actual, expected, "helper {index}: {phase}");
    }
    for index in 0..2 {
        if live {
            assert_eq!(
                after[index], anchors[index],
                "proven live terminal anchor changed"
            );
        } else {
            assert_ne!(
                after[index], anchors[index],
                "cold restore must not reuse a dead terminal anchor"
            );
        }
        expected[index].sort_by_key(|id| id.to_string());
        actual[index].sort_by_key(|id| id.to_string());
        assert_eq!(
            actual[index], expected[index],
            "helper {index} lost its own messages or exposed its peer"
        );
    }
}

#[test]
fn a2_live_handoff_preserves_owned_hook_status() {
    let _lock = test_lock();
    for (state, failure) in [
        ("working", None),
        ("blocked", None),
        (
            "blocked",
            Some(("ZYNK_TEST_HANDOFF_IMPORT_FAIL", "after_restored")),
        ),
        ("working", Some(("ZYNK_TEST_HANDOFF_COMMIT_FAIL", "1"))),
    ] {
        let mut env = vec![("ZYNK_TEST_TRUST_PEER_PID", "disabled")];
        env.extend(failure);
        let f = handoff_fixture(&env);
        support::pane_authority::prepare_integration_driver(
            &f.api_socket,
            env!("CARGO_BIN_EXE_zynk"),
            &f.pane_id,
        );
        let agent = f.base.join("pi");
        let source = f.base.join("pi.c");
        fs::write(
            &source,
            "#include <stdio.h>\nint main(void) { while (getchar() != EOF) {} return 0; }\n",
        )
        .unwrap();
        let compiled = std::process::Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(&agent)
            .output()
            .unwrap();
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        send_pane_line(&f.api_socket, &f.pane_id, &format!("'{}'", agent.display()));
        let pane = || {
            request(
                &f.api_socket,
                serde_json::json!({"id":"a2-hook-state", "method":"pane.get",
                    "params":{"pane_id":f.pane_id}}),
            )["result"]["pane"]
                .clone()
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while pane()["agent"] != "pi" {
            assert!(
                Instant::now() < deadline,
                "owned Pi not detected: {}",
                pane()
            );
            thread::sleep(Duration::from_millis(25));
        }
        // Both transports get a real pane-descendant CLI, without the peer seam.
        let script = format!(
            "import os, subprocess, sys\np = subprocess.run([os.environ['ZYNK_BIN_PATH'], 'pane', 'report-agent', os.environ['ZYNK_PANE_ID'], '--source', 'zynk:pi', '--agent', 'pi', '--state', {state:?}, '--agent-session-id', 'a2-live-owner', '--seq', '5', '--message', 'handoff hook message'], capture_output=True, timeout=5)\nprint(p.stderr.decode(), file=sys.stderr)\nsys.exit(p.returncode)\n"
        );
        let output = support::pane_authority::integration_from_pane(
            &f.api_socket,
            &f.pane_id,
            "python3",
            &script,
            &[],
        );
        assert_eq!(output.code, 0, "{}", output.stderr);
        assert_eq!(pane()["agent_status"], state);
        let handed_over = request(
            &f.api_socket,
            serde_json::json!({"id":"a2-handoff", "method":"server.live_handoff", "params":{}}),
        );
        if failure.is_some() {
            assert!(handed_over.get("error").is_some(), "{handed_over}");
        } else {
            assert_ok(handed_over);
            register_replacement(&f.runtime_dir, f.spawned.child.process_id());
        }
        wait_for_api(&f.api_socket, Duration::from_secs(10));
        let after = pane();
        let identity = support::pane_authority::cli_from_pane(
            &f.api_socket,
            env!("CARGO_BIN_EXE_zynk"),
            &f.pane_id,
            &["whoami", "--json"],
        );
        let _ = request(
            &f.api_socket,
            serde_json::json!({
            "id":"a2-stop", "method":"server.stop", "params":{}}),
        );
        drop(f.spawned);
        cleanup_test_base(&f.base);
        assert_eq!(
            after["agent_status"], state,
            "live hook status lost: {after}"
        );
        assert_eq!(identity.code, 0, "{}", identity.stderr);
        assert!(
            identity.stdout.contains("a2-live-owner"),
            "{}",
            identity.stdout
        );
    }
}

#[test]
fn a2_live_handoff_does_not_activate_a_hook_whose_owner_exited_after_capture() {
    use std::os::unix::fs::PermissionsExt;
    let root_principal = |socket: &Path, pane_id: &str| -> (u32, u64) {
        let info = request(
            socket,
            serde_json::json!({"id":"a2-root", "method":"pane.process_info",
                "params":{"pane_id":pane_id}}),
        );
        let pid = u32::try_from(
            info["result"]["process_info"]["shell_pid"]
                .as_u64()
                .unwrap(),
        )
        .unwrap();
        #[cfg(target_os = "linux")]
        let start = {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            let fields: Vec<_> = stat[stat.rfind(')').unwrap() + 2..]
                .split_whitespace()
                .collect();
            assert_ne!(fields[0], "Z", "pane root must still be live");
            fields[19].parse::<u64>().unwrap()
        };
        #[cfg(target_os = "macos")]
        let start = {
            let mut info = unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
            let len = std::mem::size_of_val(&info) as libc::c_int;
            let read = unsafe {
                libc::proc_pidinfo(
                    pid as libc::c_int,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    len,
                )
            };
            assert_eq!(read, len);
            assert_eq!(info.pbi_pid, pid);
            assert_ne!(info.pbi_status, libc::SZOMB, "pane root must still be live");
            assert!(info.pbi_start_tvusec < 1_000_000);
            info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec
        };
        assert!(pid > 1 && start > 0);
        (pid, start)
    };
    let _lock = test_lock();
    let hold = unique_test_dir();
    fs::create_dir_all(&hold).unwrap();
    let mut env = vec![("ZYNK_TEST_TRUST_PEER_PID", "disabled")];
    if cfg!(target_os = "macos") {
        env.push(("ZYNK_TEST_HANDOFF_IMPORT_HOLD", hold.to_str().unwrap()));
    }
    let f = handoff_fixture(&env);
    let root_before = root_principal(&f.api_socket, &f.pane_id);
    support::pane_authority::prepare_integration_driver(
        &f.api_socket,
        env!("CARGO_BIN_EXE_zynk"),
        &f.pane_id,
    );
    let source = f.base.join("pi.c");
    let agent = f.base.join("pi");
    fs::write(
        &source,
        r#"#include <stdio.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc != 3) return 2;
    char temporary[4096];
    int size = snprintf(temporary, sizeof temporary, "%s.tmp", argv[2]);
    if (size < 0 || size >= (int)sizeof temporary) return 3;
    FILE *f = fopen(temporary, "w"); if (!f) return 4;
    fprintf(f, "%d", getpid()); fclose(f);
    if (rename(temporary, argv[2])) return 5;
    int parent = getppid();
    while (access(argv[1], F_OK) && getppid() == parent) usleep(10000);
    return 0;
}
"#,
    )
    .unwrap();
    let compiled = std::process::Command::new("cc")
        .arg(source)
        .arg("-o")
        .arg(&agent)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let release = f.base.join("agent-release");
    let pid_file = f.base.join("agent-pid");
    send_pane_line(
        &f.api_socket,
        &f.pane_id,
        &format!(
            "'{}' '{}' '{}'",
            agent.display(),
            release.display(),
            pid_file.display()
        ),
    );
    support::wait_for_file(&pid_file, Duration::from_secs(10));
    let pid: u32 = fs::read_to_string(pid_file).unwrap().parse().unwrap();
    assert_ne!(root_before.0, pid, "the pane root is not the exiting agent");
    let report = "import os, subprocess\nsubprocess.run([os.environ['ZYNK_BIN_PATH'], 'pane', 'report-agent', os.environ['ZYNK_PANE_ID'], '--source', 'zynk:pi', '--agent', 'pi', '--state', 'blocked', '--agent-session-id', 'a2-live-exit', '--seq', '5'], check=True, timeout=5)\n";
    let output = support::pane_authority::integration_from_pane(
        &f.api_socket,
        &f.pane_id,
        "python3",
        report,
        &[],
    );
    assert_eq!(output.code, 0, "{}", output.stderr);
    let old_terminal = request(
        &f.api_socket,
        serde_json::json!({
        "id":"a2-old-anchor", "method":"pane.get", "params":{"pane_id":f.pane_id}}),
    )["result"]["pane"]["terminal_id"]
        .clone();
    let sent = zynk_send(
        &f.config_home,
        &f.runtime_dir,
        &f.api_socket,
        &f.pane_id,
        "true",
    );
    let params = if cfg!(target_os = "macos") {
        serde_json::json!({})
    } else {
        let wrapper = f.base.join("import.sh");
        fs::write(&wrapper, format!("#!/bin/sh\ntouch '{}/ready'\nwhile ! test -f '{}/release'; do sleep .01; done\nexec '{}' \"$@\"\n", hold.display(), hold.display(), env!("CARGO_BIN_EXE_zynk"))).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        serde_json::json!({"import_exe":wrapper})
    };
    let socket = f.api_socket.clone();
    let handoff = thread::spawn(move || {
        request(
            &socket,
            serde_json::json!({
        "id":"a2-held-handoff", "method":"server.live_handoff", "params":params}),
        )
    });
    let marker = hold.join(if cfg!(target_os = "macos") {
        "snapshot-taken"
    } else {
        "ready"
    });
    support::wait_for_file(&marker, Duration::from_secs(10));
    fs::write(release, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // Native ps is an independent exit oracle; never signal a stored PID.
        let state = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "stat="])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&state.stdout);
        if state.trim().is_empty() || state.trim_start().starts_with('Z') {
            break;
        }
        assert!(Instant::now() < deadline, "owned Pi did not exit: {state}");
        thread::sleep(Duration::from_millis(10));
    }
    fs::write(
        hold.join(if cfg!(target_os = "macos") {
            "import-now"
        } else {
            "release"
        }),
        "",
    )
    .unwrap();
    assert_ok(handoff.join().unwrap());
    register_replacement(&f.runtime_dir, f.spawned.child.process_id());
    wait_for_api(&f.api_socket, Duration::from_secs(10));
    let pane = request(
        &f.api_socket,
        serde_json::json!({
        "id":"a2-after-exit", "method":"pane.get",
        "params":{"pane_id":f.pane_id, "include_hook_agent_session":true}}),
    );
    let root_after = root_principal(&f.api_socket, &f.pane_id);
    assert_eq!(
        root_after, root_before,
        "pin the live root before the probe"
    );
    let receipt_request = serde_json::json!({
        "id":"test:receipt", "method":"zynk.message_received", "params":{
            "pane_id":f.pane_id, "message_id":"msg_handoff_probe",
            "conversation_id":"conv_handoff_probe", "conversation_seq":1,
            "runtime_session_id":"rt_handoff_probe", "socket_namespace":"ns_handoff_probe"
        }
    });
    let receipt = support::pane_authority::integration_from_pane(
        &f.api_socket,
        &f.pane_id,
        "python3",
        r#"import json, os, socket, subprocess, sys
def exchange(value):
    if sys.platform == 'darwin':
        output = subprocess.run([os.environ['ZYNK_BIN_PATH'], '__authority-call'],
            input=json.dumps(value).encode(), capture_output=True, timeout=5)
        reply = json.loads(output.stdout)
        assert output.returncode == int('error' in reply), (reply, output.stderr)
    else:
        with socket.socket(socket.AF_UNIX) as stream:
            stream.settimeout(5)
            stream.connect(os.environ['ZYNK_SOCKET_PATH'])
            stream.sendall(json.dumps(value).encode() + b'\n')
            with stream.makefile('rb') as reader:
                reply = json.loads(reader.readline())
    assert reply['id'] == value['id'], reply
    return reply
# This authenticated read proves the caller is in the already-pinned live root's tree.
current = exchange({'id':'probe:ancestry', 'method':'pane.current',
    'params':{'caller_pane_id':os.environ['ZYNK_PANE_ID']}})
assert 'error' not in current, current
assert current['result']['pane']['pane_id'] == os.environ['ZYNK_PANE_ID'], current
print(json.dumps(exchange(json.loads(sys.argv[1]))))
"#,
        &[&receipt_request.to_string()],
    );
    let inbox = support::pane_authority::integration_from_pane(
        &f.api_socket,
        &f.pane_id,
        "python3",
        "import os, subprocess, sys\np = subprocess.run([os.environ['ZYNK_BIN_PATH'], 'inbox', '--json'], capture_output=True, timeout=5)\nprint(p.stdout.decode())\nprint(p.stderr.decode(), file=sys.stderr)\nsys.exit(p.returncode)\n",
        &[],
    );
    let _ = request(
        &f.api_socket,
        serde_json::json!({"id":"a2-stop", "method":"server.stop", "params":{}}),
    );
    drop(f.spawned);
    cleanup_test_base(&f.base);
    fs::remove_dir_all(hold).unwrap();
    assert_ne!(
        pane["result"]["pane"]["agent_status"], "blocked",
        "dead hook activated: {pane}"
    );
    assert_eq!(
        root_after, root_before,
        "the same live PTY root must survive"
    );
    assert_eq!(
        pane["result"]["pane"]["terminal_id"], old_terminal,
        "the proven live pane root keeps its terminal anchor, not its dead hook"
    );
    assert!(pane["result"].get("hook_agent_session").is_none(), "{pane}");
    assert_eq!(receipt.code, 0, "{} {}", receipt.stdout, receipt.stderr);
    let receipt: serde_json::Value = serde_json::from_str(receipt.stdout.trim()).unwrap();
    assert_eq!(receipt["error"]["code"], "receiver_identity_unverified");
    assert_eq!(inbox.code, 0, "{} {}", inbox.stdout, inbox.stderr);
    let inbox: serde_json::Value = serde_json::from_str(inbox.stdout.trim()).unwrap();
    assert_eq!(inbox["result"], "ok", "{inbox}");
    let ids: Vec<_> = inbox["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["message_id"].clone())
        .collect();
    assert_eq!(ids, vec![sent["message_id"].clone()], "terminal-only inbox");
}

fn pi_report_request(pane_id: &str, seq: u64, session: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "test:report",
        "method": "pane.report_agent",
        "params": {
            "pane_id": pane_id,
            "source": "zynk:pi",
            "agent": "pi",
            "state": "working",
            "seq": seq,
            "agent_session_id": session
        }
    })
}

fn handoff_pane_with_pi_session(api_socket: &Path, seq: u64, session: &str) -> String {
    let created = request(
        api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ok(report_pi_from_pane(api_socket, &pane_id, seq, session));
    assert_ne!(
        receipt_identity_error(api_socket, &pane_id),
        "receiver_identity_unverified",
        "the established session was not receipt-capable before the handoff"
    );
    pane_id
}

fn m828b_handoff_exchange(
    socket: &Path,
    request: serde_json::Value,
    timeout: Duration,
) -> std::io::Result<serde_json::Value> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    writeln!(stream, "{request}")?;
    let mut line = String::new();
    BufReader::new(stream)
        .take(256 * 1024)
        .read_line(&mut line)?;
    serde_json::from_str(&line).map_err(std::io::Error::other)
}

struct M828bHandoffFixture {
    base: PathBuf,
    server: Option<SpawnedZynk>,
}

impl M828bHandoffFixture {
    fn request(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
        m828b_handoff_exchange(
            &self.base.join("runtime/zynk.sock"),
            serde_json::json!({"id": "m828b-handoff", "method": method, "params": params}),
            Duration::from_secs(30),
        )
        .unwrap_or_else(|err| panic!("{method}: {err}"))
    }
}

impl Drop for M828bHandoffFixture {
    fn drop(&mut self) {
        if thread::panicking() {
            if let Some(server) = self.server.as_mut() {
                eprintln!(
                    "pane-token handoff status probe: {:?}",
                    server.child.try_wait()
                );
            }
        }
        let _ = m828b_handoff_exchange(
            &self.base.join("runtime/zynk.sock"),
            serde_json::json!({"id": "m828b-stop", "method": "server.stop", "params": {}}),
            Duration::from_secs(1),
        );
        if let Some(server) = self.server.as_mut() {
            let deadline = Instant::now() + Duration::from_secs(3);
            while matches!(server.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        }
        drop(self.server.take());
        cleanup_test_base(&self.base);
    }
}

#[test]
fn m828c_live_handoff_preserves_observation_without_persisting_metadata() {
    let _lock = test_lock();
    let mut fixture = M828bHandoffFixture {
        base: unique_test_dir(),
        server: None,
    };
    let runtime = fixture.base.join("runtime");
    let socket = runtime.join("zynk.sock");
    let shell = m839_handoff_shell(&fixture.base);
    fixture.server = Some(spawn_server_with_env(
        &fixture.base.join("config"),
        &runtime,
        &socket,
        &[
            ("ZYNK_TEST_TRUST_PEER_PID", "disabled"),
            ("SHELL", shell.to_str().unwrap()),
            ("ZYNK_AGENT", ""),
        ],
    ));
    register_runtime_dir(&runtime);
    wait_for_socket(&socket, Duration::from_secs(10));
    let old_pid = fixture.server.as_ref().unwrap().child.process_id().unwrap();
    let titles = [
        ("\u{25d0} handoff-first", Some("handoff-first")),
        ("\u{25d1} handoff-second", Some("handoff-second")),
        ("\u{280b}   ", None),
    ];
    let script = r#"printf '\033]2;%s\007\n%s\n' "$1" "$2"; while IFS= read -r command; do case "$command" in next) printf '\033]2;handoff-next\007\nC_HANDOFF_NEXT\n';; esac; done"#;
    let script_path = fixture.base.join("m839-handoff-title-script");
    fs::write(&script_path, script).unwrap();
    let mut old_panes: Vec<String> = Vec::new();
    for (index, (raw, _)) in titles.iter().enumerate() {
        let marker = format!("C_HANDOFF_READY_{index}");
        let pane_id = m839_handoff_ordinary_pane(
            &fixture,
            old_panes.last().map(String::as_str),
            &format!("title-{index}"),
            &[
                "/bin/sh".into(),
                script_path.to_str().unwrap().into(),
                (*raw).into(),
                marker.clone(),
            ],
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let read = fixture.request(
                "pane.read",
                serde_json::json!({"pane_id": pane_id, "source": "visible"}),
            );
            assert_eq!(read["result"]["type"], "pane_read", "{read}");
            if read["result"]["read"]["text"]
                .as_str()
                .unwrap()
                .contains(&marker)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "title child {index} setup timed out: {read}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let reported = fixture.request(
            "pane.report_metadata",
            serde_json::json!({"pane_id": pane_id, "source": "user:title-handoff", "seq": 1,
                "tokens": {"temporary": format!("ephemeral-{index}")}}),
        );
        assert_eq!(reported["result"]["type"], "ok", "{reported}");
        old_panes.push(pane_id);
    }
    let before: Vec<_> = old_panes
        .iter()
        .map(|pane| {
            let response = fixture.request("pane.get", serde_json::json!({"pane_id": pane}));
            assert_eq!(response["result"]["type"], "pane_info", "{response}");
            response["result"]["pane"].clone()
        })
        .collect();
    for (index, (raw, stripped)) in titles.iter().enumerate() {
        assert_eq!(before[index]["terminal_title"], *raw);
        assert_eq!(before[index]["terminal_title_stripped"].as_str(), *stripped);
        assert_eq!(
            before[index]["tokens"]["temporary"],
            format!("ephemeral-{index}")
        );
    }

    let handoff = fixture.request("server.live_handoff", serde_json::json!({}));
    assert_eq!(handoff["result"]["type"], "ok", "{handoff}");
    register_replacement(&runtime, Some(old_pid));
    drop(fixture.server.take());
    // Replacement discovery is process inspection; no App request precedes this subscription.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match UnixStream::connect(&socket) {
            Ok(stream) => break stream,
            Err(err) => {
                assert!(
                    Instant::now() < deadline,
                    "replacement subscription connect: {err}"
                );
                thread::sleep(Duration::from_millis(25));
            }
        }
    };
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    writeln!(
        stream,
        "{}",
        serde_json::json!({"id": "m828c-replacement-sub",
        "method": "events.subscribe", "params": {"subscriptions": [{"type": "pane.updated"}]}})
    )
    .unwrap();
    let mut reader = BufReader::new(stream);
    let ack = m828c_handoff_event(&mut reader, Duration::from_secs(5)).expect("subscription ack");
    assert_eq!(ack["id"], "m828c-replacement-sub");
    assert_eq!(ack["result"]["type"], "subscription_started", "{ack}");
    // Replay requires polling each envelope before 512 later events of all kinds evict it.
    let mut initial = [None, None];
    for _ in 0..2 {
        let event = m828c_handoff_event(&mut reader, Duration::from_secs(5))
            .expect("initial title envelope");
        assert_eq!(event["event"], "pane_updated");
        assert_eq!(event["data"]["type"], "pane_updated");
        let pane = &event["data"]["pane"];
        let index = titles[..2]
            .iter()
            .position(|(raw, _)| pane["terminal_title"] == *raw)
            .unwrap_or_else(|| panic!("unexpected initial title envelope: {event}"));
        assert!(
            initial[index].is_none(),
            "duplicate initialization: {event}"
        );
        assert_eq!(pane["terminal_title_stripped"].as_str(), titles[index].1);
        assert_eq!(pane["revision"], 1);
        assert!(pane.get("tokens").is_none());
        initial[index] = Some(pane.clone());
    }
    assert!(m828c_handoff_event(&mut reader, Duration::from_millis(200)).is_none());
    assert_ne!(
        initial[0].as_ref().unwrap()["pane_id"],
        initial[1].as_ref().unwrap()["pane_id"]
    );

    let mut current_panes = Vec::new();
    for (index, old_pane) in old_panes.iter().enumerate() {
        let response = fixture.request("pane.get", serde_json::json!({"pane_id": old_pane}));
        assert_eq!(response["result"]["type"], "pane_info", "{response}");
        let pane = &response["result"]["pane"];
        assert_eq!(pane["terminal_title"], titles[index].0);
        assert_eq!(pane["terminal_title_stripped"].as_str(), titles[index].1);
        assert_eq!(pane["revision"], if index < 2 { 1 } else { 0 });
        assert!(pane.get("tokens").is_none());
        if index < 2 {
            assert_eq!(pane["pane_id"], initial[index].as_ref().unwrap()["pane_id"]);
        } else {
            assert!(pane.get("terminal_title_stripped").is_none());
        }
        current_panes.push(pane["pane_id"].as_str().unwrap().to_owned());
    }
    let sent = fixture.request(
        "pane.send_input",
        serde_json::json!({"pane_id": current_panes[0], "text": "next", "keys": ["Enter"]}),
    );
    assert_eq!(sent["result"]["type"], "ok", "{sent}");
    let updated = m828c_handoff_event(&mut reader, Duration::from_secs(5))
        .expect("post-handoff semantic title update");
    assert_eq!(updated["event"], "pane_updated");
    assert_eq!(updated["data"]["type"], "pane_updated");
    assert_eq!(updated["data"]["pane"]["pane_id"], current_panes[0]);
    assert_eq!(updated["data"]["pane"]["terminal_title"], "handoff-next");
    assert_eq!(
        updated["data"]["pane"]["terminal_title_stripped"],
        "handoff-next"
    );
    assert_eq!(updated["data"]["pane"]["revision"], 2);
    assert!(updated["data"]["pane"].get("tokens").is_none());
    for (index, pane_id) in current_panes.iter().enumerate() {
        let response = fixture.request("pane.get", serde_json::json!({"pane_id": pane_id}));
        let pane = &response["result"]["pane"];
        let expected_raw = if index == 0 {
            "handoff-next"
        } else {
            titles[index].0
        };
        assert_eq!(pane["terminal_title"], expected_raw);
        assert_eq!(pane["revision"], [2, 1, 0][index]);
        assert!(pane.get("tokens").is_none());
    }
}

fn m828c_handoff_event(
    reader: &mut BufReader<UnixStream>,
    timeout: Duration,
) -> Option<serde_json::Value> {
    reader.get_mut().set_read_timeout(Some(timeout)).unwrap();
    let mut line = String::new();
    match reader.take(256 * 1024).read_line(&mut line) {
        Ok(0) => panic!("replacement subscription closed"),
        Ok(_) => {
            assert!(line.ends_with('\n'), "incomplete subscription envelope");
            Some(serde_json::from_str(&line).unwrap())
        }
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            assert!(
                line.is_empty(),
                "partial subscription envelope at timeout: {line:?}"
            );
            None
        }
        Err(err) => panic!("replacement subscription read: {err}"),
    }
}

#[test]
fn m828b_live_handoff_keeps_token_sequence_and_admission_limits() {
    let _lock = test_lock();
    let mut fixture = M828bHandoffFixture {
        base: unique_test_dir(),
        server: None,
    };
    let runtime = fixture.base.join("runtime");
    let socket = runtime.join("zynk.sock");
    fixture.server = Some(spawn_server_without_peer_trust(
        &fixture.base.join("config"),
        &runtime,
        &socket,
    ));
    register_runtime_dir(&runtime);
    wait_for_socket(&socket, Duration::from_secs(10));
    let old_pid = fixture
        .server
        .as_ref()
        .unwrap()
        .child
        .process_id()
        .expect("owned server pid");
    let created = fixture.request(
        "workspace.create",
        serde_json::json!({"cwd": fixture.base, "focus": true}),
    );
    assert_eq!(created["result"]["type"], "workspace_created", "{created}");
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    for producer in 0..32 {
        let response = fixture.request("pane.report_metadata", serde_json::json!({"pane_id": pane_id,
            "source": format!("user:producer-{producer}"), "seq": 1, "title": "ephemeral presentation",
            "tokens": {"summary": format!("producer-{producer}")}}));
        assert_eq!(
            response["result"]["type"], "ok",
            "producer {producer}: {response}"
        );
    }
    let before = fixture.request("pane.get", serde_json::json!({"pane_id": pane_id}));
    assert_eq!(
        before["result"]["pane"]["tokens"],
        serde_json::json!({"summary": "producer-31"})
    );
    assert_eq!(before["result"]["pane"]["revision"], 32);
    let handoff = fixture.request("server.live_handoff", serde_json::json!({}));
    assert_eq!(handoff["result"]["type"], "ok", "{handoff}");
    register_replacement(&runtime, Some(old_pid));
    drop(fixture.server.take());
    let limit = Instant::now() + Duration::from_secs(10);
    loop {
        let ping = m828b_handoff_exchange(
            &socket,
            serde_json::json!({"id": "m828b-ping", "method": "ping", "params": {}}),
            Duration::from_secs(1),
        );
        if ping
            .as_ref()
            .is_ok_and(|response| response.get("result").is_some())
        {
            break;
        }
        assert!(
            Instant::now() < limit,
            "replacement did not answer: {ping:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let restored = fixture.request("pane.get", serde_json::json!({"pane_id": pane_id}));
    assert!(
        restored["result"]["pane"].get("tokens").is_none(),
        "{restored}"
    );
    assert!(restored["result"]["pane"].get("title").is_none());
    assert_eq!(restored["result"]["pane"]["revision"], 0);
    let stale = fixture.request(
        "pane.report_metadata",
        serde_json::json!({"pane_id": pane_id,
        "source": "user:producer-0", "seq": 1, "tokens": {"summary": "replay"}}),
    );
    assert_eq!(stale["result"]["type"], "ok", "{stale}");
    let after_stale = fixture.request("pane.get", serde_json::json!({"pane_id": pane_id}));
    assert!(after_stale["result"]["pane"].get("tokens").is_none());
    assert_eq!(after_stale["result"]["pane"]["revision"], 0);
    let fresh = fixture.request(
        "pane.report_metadata",
        serde_json::json!({"pane_id": pane_id,
        "source": "user:producer-0", "seq": 2, "tokens": {"summary": "fresh"}}),
    );
    assert_eq!(fresh["result"]["type"], "ok", "{fresh}");
    let after_fresh = fixture.request("pane.get", serde_json::json!({"pane_id": pane_id}));
    assert_eq!(
        after_fresh["result"]["pane"]["tokens"],
        serde_json::json!({"summary": "fresh"})
    );
    assert_eq!(after_fresh["result"]["pane"]["revision"], 1);
    let full = fixture.request(
        "pane.report_metadata",
        serde_json::json!({"pane_id": pane_id,
        "source": "user:producer-32", "seq": 1, "tokens": {"summary": "must not apply"}}),
    );
    assert_eq!(
        full["error"]["code"], "metadata_sequence_source_limit",
        "{full}"
    );
    let after_full = fixture.request("pane.get", serde_json::json!({"pane_id": pane_id}));
    assert_eq!(
        after_full["result"]["pane"]["tokens"],
        after_fresh["result"]["pane"]["tokens"]
    );
    assert_eq!(
        after_full["result"]["pane"]["revision"],
        after_fresh["result"]["pane"]["revision"]
    );
}

#[test]
fn live_handoff_keeps_a_released_session_retired() {
    // Gate-3 arbiter finding (msg_24fa384d30dfa9af): the snapshot carried the pane's
    // agent SESSION and nothing of the identity machine, so every retirement guarantee
    // the fork makes was void across a live handoff. Here the session is released — the
    // receipt gate refuses it, as it must — and after the handoff an ORDINARY
    // same-session report with no session-start reason re-anchored it on the new
    // server, which made the message addressed to the released session `received`.
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let pane_id = handoff_pane_with_pi_session(&api_socket, 5, "pi-1");

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:release",
            "method": "pane.release_agent",
            "params": {"pane_id": pane_id, "source": "zynk:pi", "agent": "pi", "seq": 6}
        }),
    ));
    assert_eq!(
        receipt_identity_error(&api_socket, &pane_id),
        "receiver_identity_unverified",
        "the released session stayed receipt-capable before the handoff"
    );

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    // The late callback the retirement exists to refuse: same session, higher sequence,
    // no session-start reason.
    let late = report_pi_from_pane(&api_socket, &pane_id, 7, "pi-1");
    assert!(late.get("error").is_none(), "{late}");
    let after = receipt_identity_error(&api_socket, &pane_id);

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
    assert_eq!(
        after, "receiver_identity_unverified",
        "a live handoff let an ordinary report re-anchor a released session"
    );
}

#[test]
fn live_handoff_admits_a_genuinely_new_session() {
    // The other side of the same fence: a carried retirement must not ban the owner. A
    // genuinely NEW session id from the released owner is admitted after the handoff
    // exactly as it is before one, and receipts for it work.
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let pane_id = handoff_pane_with_pi_session(&api_socket, 5, "pi-1");

    assert_ok(request(
        &api_socket,
        serde_json::json!({
            "id": "test:release",
            "method": "pane.release_agent",
            "params": {"pane_id": pane_id, "source": "zynk:pi", "agent": "pi", "seq": 6}
        }),
    ));
    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    let restarted = report_pi_from_pane(&api_socket, &pane_id, 7, "pi-2");
    assert!(restarted.get("error").is_none(), "{restarted}");
    let after = receipt_identity_error(&api_socket, &pane_id);

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
    assert_ne!(
        after, "receiver_identity_unverified",
        "a carried retirement banned the owner instead of the session it retired"
    );
}

#[test]
fn live_handoff_keeps_the_sequence_fence() {
    // The replay fence travels too. A report behind the sequence this owner anchored
    // before the handoff is ignored on the new server, so it cannot re-establish an
    // identity, and the first report ahead of it is accepted as usual.
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");

    let spawned = spawn_server(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);
    let pane_id = handoff_pane_with_pi_session(&api_socket, 5, "pi-1");

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    // The live authority is never restored — only the fence is — so the pane starts the
    // new server with no receipt-capable identity either way.
    assert_eq!(
        receipt_identity_error(&api_socket, &pane_id),
        "receiver_identity_unverified"
    );
    let replayed = report_pi_from_pane(&api_socket, &pane_id, 3, "pi-1");
    assert!(replayed.get("error").is_none(), "{replayed}");
    let behind_the_fence = receipt_identity_error(&api_socket, &pane_id);

    let ahead = report_pi_from_pane(&api_socket, &pane_id, 6, "pi-1");
    assert!(ahead.get("error").is_none(), "{ahead}");
    let ahead_of_the_fence = receipt_identity_error(&api_socket, &pane_id);

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
    assert_eq!(
        behind_the_fence, "receiver_identity_unverified",
        "a report behind the pre-handoff sequence anchored an identity on the new server"
    );
    assert_ne!(
        ahead_of_the_fence, "receiver_identity_unverified",
        "the fence refused a report genuinely ahead of it"
    );
}

/// The shell line an in-pane reporter runs: report `session` for `pane_id` through
/// the zynk binary the server exports into every pane, recording the exit status in
/// `result_file` so the test observes the server's answer rather than pane text.
fn in_pane_report_line(pane_id: &str, session: &str, result_file: &Path) -> String {
    format!(
        "\"$ZYNK_BIN_PATH\" pane report-agent {pane_id} --source zynk:pi --agent pi \
         --state idle --agent-session-id {session} >{file} 2>&1; echo \"rc=$?\" >>{file}",
        file = result_file.display()
    )
}

fn send_pane_line(api_socket: &Path, pane_id: &str, line: &str) {
    assert_ok(request(
        api_socket,
        serde_json::json!({
            "id": "test:pane:run",
            "method": "pane.send_input",
            "params": {"pane_id": pane_id, "text": line, "keys": ["Enter"]}
        }),
    ));
}

fn read_report_outcome(result_file: &Path) -> String {
    support::wait_for_file(result_file, Duration::from_secs(20));
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let text = fs::read_to_string(result_file).unwrap_or_default();
        if text.contains("rc=") {
            return text;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the in-pane reporter never finished: {text:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn handoff_receipt_after_snapshot(agent_exits: bool) {
    use std::os::unix::fs::PermissionsExt;
    let _lock = test_lock();
    let hold = cfg!(target_os = "macos").then(unique_test_dir);
    let mut env = vec![("ZYNK_TEST_TRUST_PEER_PID", "disabled")];
    if let Some(root) = &hold {
        fs::create_dir_all(root).unwrap();
        env.push(("ZYNK_TEST_HANDOFF_IMPORT_HOLD", root.to_str().unwrap()));
    }
    let fixture = handoff_fixture(&env);
    let HandoffFixture {
        base,
        config_home,
        runtime_dir,
        api_socket,
        db,
        pane_id,
        spawned,
    } = fixture;
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    let path = |name: &str| quote(base.join(name).to_str().unwrap());
    // The foreground agent is a child of the pane shell, not an exec replacing that
    // shell. Its reporter remains a real descendant for SO_PEERCRED, with no seam.
    let receipt_waiter = if agent_exits {
        String::new()
    } else {
        format!(
            "while ! test -f {}; do sleep .05; done\nsh {}\n",
            path("receipt.sh"),
            path("receipt.sh")
        )
    };
    fs::write(
        base.join("agent.sh"),
        format!(
            "echo $$ > {}\n(\nwhile ! test -f {}; do sleep .05; done\n\
         \"$ZYNK_BIN_PATH\" pane report-agent {} --source zynk:hermes --agent hermes \
         --state idle --agent-session-id handoff-session > {} 2>&1\n\
         echo \"rc=$?\" >> {}\n{}\n) &\nexec -a hermes cat\n",
            path("agent.pid"),
            path("report-now"),
            quote(&pane_id),
            path("hook.txt"),
            path("hook.txt"),
            receipt_waiter,
        ),
    )
    .unwrap();
    send_pane_line(&api_socket, &pane_id, &format!("bash {}", path("agent.sh")));
    support::wait_for_file(&base.join("agent.pid"), Duration::from_secs(10));
    let agent_pid: u32 = fs::read_to_string(base.join("agent.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let pane = request(
            &api_socket,
            serde_json::json!({
                "id":"test:detected", "method":"pane.get", "params":{"pane_id":pane_id}
            }),
        );
        if pane["result"]["pane"]["agent"] == "hermes" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "foreground Hermes was not detected: {pane}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    fs::write(base.join("report-now"), "").unwrap();
    let hook = read_report_outcome(&base.join("hook.txt"));
    assert!(
        hook.contains("rc=0"),
        "real pane-tree hook report failed: {hook}"
    );
    let sent = zynk_send(
        &config_home,
        &runtime_dir,
        &api_socket,
        &pane_id,
        "post-snapshot receipt",
    );
    assert_eq!(sent["delivery_status"], "submitted");

    // This wrapper is spawned only AFTER capture and runtime export. Hold it before
    // importer startup, so a kill here is unambiguously outside both snapshots.
    let import_params = if cfg!(target_os = "macos") {
        serde_json::json!({})
    } else {
        let wrapper = base.join("import.sh");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ntouch {}\nwhile ! test -f {}; do sleep .05; done\nexec {} \"$@\"\n",
                path("snapshot-taken"),
                path("import-now"),
                quote(env!("CARGO_BIN_EXE_zynk")),
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        serde_json::json!({"import_exe":wrapper})
    };
    let import_gate = hold.as_deref().unwrap_or(&base);
    let (tx, rx) = std::sync::mpsc::channel();
    let handoff_socket = api_socket.clone();
    thread::spawn(move || {
        let _ = tx.send(request(
            &handoff_socket,
            serde_json::json!({
                "id":"test:delayed-import", "method":"server.live_handoff", "params":import_params
            }),
        ));
    });
    support::wait_for_file(&import_gate.join("snapshot-taken"), Duration::from_secs(10));
    if agent_exits {
        let killed = std::process::Command::new("kill")
            .args(["-TERM", &agent_pid.to_string()])
            .status()
            .unwrap();
        assert!(killed.success());
        let deadline = Instant::now() + Duration::from_secs(5);
        while if cfg!(target_os = "macos") {
            let result = unsafe { libc::kill(agent_pid as i32, 0) };
            assert!(
                result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            );
            result == 0
        } else {
            Path::new(&format!("/proc/{agent_pid}")).exists()
        } {
            assert!(Instant::now() < deadline, "the test agent did not exit");
            thread::sleep(Duration::from_millis(25));
        }
        thread::sleep(Duration::from_millis(200));
    }
    fs::write(import_gate.join("import-now"), "").unwrap();
    assert_ok(rx.recv_timeout(Duration::from_secs(15)).unwrap());
    register_replacement(&runtime_dir, spawned.child.process_id());
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    let receipt = format!(
        "\"$ZYNK_BIN_PATH\" zynk message-received --pane-id {} --message-id {} \
         --conversation-id {} --conversation-seq {} --runtime-session-id {} --socket-namespace {} --json",
        quote(&pane_id), quote(sent["message_id"].as_str().unwrap()),
        quote(sent["conversation_id"].as_str().unwrap()), sent["conversation_seq"],
        quote(sent["runtime_session_id"].as_str().unwrap()), quote(sent["socket_namespace"].as_str().unwrap()),
    );
    let script = if agent_exits {
        format!(
            "{receipt} > {} 2>&1\necho \"rc=$?\" >> {}\n",
            path("receipt.txt"),
            path("receipt.txt")
        )
    } else {
        // Only retry the receipt while the new detector acquires the live process.
        // No hook or session report after the handoff may confirm the identity.
        format!(
            "for attempt in $(seq 1 100); do\n{receipt} > {} 2>&1\nrc=$?\n\
                 if test $rc -eq 0; then break; fi\nsleep .05\ndone\necho \"rc=$rc\" >> {}\n",
            path("receipt.txt"),
            path("receipt.txt")
        )
    };
    fs::write(base.join("receipt-ready.sh"), script).unwrap();
    fs::rename(base.join("receipt-ready.sh"), base.join("receipt.sh")).unwrap();
    if agent_exits {
        send_pane_line(&api_socket, &pane_id, &format!("sh {}", path("receipt.sh")));
    }
    let result = read_report_outcome(&base.join("receipt.txt"));
    let events = delivery_event_types(&db, sent["message_id"].as_str().unwrap());
    let proof_source: Option<String> = db_block_on(async {
        sqlx::query_scalar("SELECT proof_source FROM delivery_events WHERE message_id = ? AND event_type = 'received'")
            .bind(sent["message_id"].as_str().unwrap())
            .fetch_optional(&mut open_db(&db).await).await.unwrap()
    });
    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);
    if let Some(root) = &hold {
        cleanup_test_base(root);
    }
    if agent_exits {
        assert!(
            result.contains("receiver_identity_unverified"),
            "a post-snapshot exit must not receipt: {result}"
        );
        assert_eq!(events, ["submitted"], "a dead session must stay submitted");
    } else {
        assert!(
            result.contains("rc=0"),
            "the detector must confirm the still-live session: {result}"
        );
        assert_eq!(events, ["submitted", "received"]);
        assert_eq!(proof_source.as_deref(), Some("pane_tree"));
    }
}

#[test]
fn live_handoff_refuses_a_receipt_after_an_exit_after_snapshot() {
    handoff_receipt_after_snapshot(true);
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_wrapper_handoff_refuses_before_authority_transfer() {
    use std::os::unix::fs::PermissionsExt;
    struct StopFixture(PathBuf);
    impl Drop for StopFixture {
        fn drop(&mut self) {
            if let Ok(mut socket) = UnixStream::connect(&self.0) {
                let _ = socket.set_write_timeout(Some(Duration::from_millis(250)));
                let _ = socket
                    .write_all(b"{\"id\":\"cleanup\",\"method\":\"server.stop\",\"params\":{}}\n");
            }
        }
    }
    let _lock = test_lock();
    let f = handoff_fixture(&[]);
    let _stop = StopFixture(f.api_socket.clone());
    report_agent(&f.api_socket, &f.pane_id, "pi");
    let before = socket_ino(&f.api_socket).unwrap();
    let wrapper = f.base.join("import-wrapper.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_zynk").replace('\'', "'\\''")
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let refusal = request(
        &f.api_socket,
        serde_json::json!({
            "id":"wrapper", "method":"server.live_handoff", "params":{"import_exe":wrapper}
        }),
    );
    assert_eq!(refusal["error"]["code"], "handoff_failed", "{refusal}");
    assert!(
        refusal["error"]["message"]
            .as_str()
            .unwrap()
            .contains("import executable must be the zynk binary itself on macOS"),
        "{refusal}"
    );
    assert_eq!(socket_ino(&f.api_socket), Some(before));
    let ping = request(
        &f.api_socket,
        serde_json::json!({"id":"after-wrapper", "method":"ping", "params":{}}),
    );
    assert_eq!(
        ping["result"]["capabilities"]["pane_authority"]["state"], "ready",
        "{ping}"
    );
    let pane = request(
        &f.api_socket,
        serde_json::json!({"id":"survivor", "method":"pane.get", "params":{"pane_id":f.pane_id}}),
    );
    assert_eq!(pane["result"]["pane"]["pane_id"], f.pane_id, "{pane}");
    report_agent(&f.api_socket, &f.pane_id, "pi");
    assert_ok(request(
        &f.api_socket,
        serde_json::json!({"id":"stop", "method":"server.stop", "params":{}}),
    ));
    cleanup_test_base(&f.base);
}

#[test]
fn live_handoff_reconfirms_the_same_live_session_from_the_detector() {
    handoff_receipt_after_snapshot(false);
}

#[test]
fn live_handoff_keeps_the_pane_tree_binding() {
    // ADR 0014 binds identity reports to the TARGET pane's process tree, and a live
    // handoff replaces the server without replacing the panes — the child PIDs it
    // hands over are the same ones. So the binding has to hold across it, in both
    // directions: a process the pane started is still accepted, and this harness,
    // which is outside every pane, is still refused. Run without the debug seam, so
    // the real check answers every call.
    //
    // The principal is (pid, start time), not a pid, so this is also the control on
    // the handoff carrying that start time: had it been lost, the pane's root would
    // be a bare pid, the in-pane report below would be refused as unidentified, and
    // the out-of-pane refusal would come from the pane rather than from the caller's
    // position. Both halves are asserted, so a degraded binding cannot read as a
    // pass (ARCH-E8-ADR14-PID-REUSE-001).
    let _lock = test_lock();
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let api_socket = runtime_dir.join("zynk.sock");
    let before_file = base.join("report-before.txt");
    let after_file = base.join("report-after.txt");

    let spawned = spawn_server_without_peer_trust(&config_home, &runtime_dir, &api_socket);
    wait_for_socket(&api_socket, Duration::from_secs(10));
    register_runtime_dir(&runtime_dir);

    let created = request(
        &api_socket,
        serde_json::json!({
            "id": "test:workspace:create",
            "method": "workspace.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Before the handoff: the harness is refused, the pane's own process is not.
    assert_eq!(
        report_pi_agent(&api_socket, &pane_id, 1, "handoff-outside-1")["error"]["code"],
        "caller_outside_pane",
        "the harness must be refused before the handoff"
    );
    send_pane_line(
        &api_socket,
        &pane_id,
        &in_pane_report_line(&pane_id, "handoff-inside-1", &before_file),
    );
    let before = read_report_outcome(&before_file);
    assert!(
        before.contains("rc=0"),
        "an in-pane report must be accepted before the handoff: {before:?}"
    );

    assert_ok(request(
        &api_socket,
        serde_json::json!({"id":"test:handoff","method":"server.live_handoff","params":{}}),
    ));
    drop(spawned);
    wait_for_api(&api_socket, Duration::from_secs(10));

    // After the handoff the new server walks the SAME pane child PIDs.
    let outside_after = report_pi_agent(&api_socket, &pane_id, 2, "handoff-outside-2");
    send_pane_line(
        &api_socket,
        &pane_id,
        &in_pane_report_line(&pane_id, "handoff-inside-2", &after_file),
    );
    let after = read_report_outcome(&after_file);

    let _ = request(
        &api_socket,
        serde_json::json!({"id":"test:stop","method":"server.stop","params":{}}),
    );
    cleanup_test_base(&base);

    assert_eq!(
        outside_after["error"]["code"], "caller_outside_pane",
        "a live handoff must not open the pane-tree binding to outside callers"
    );
    let outside_message = outside_after["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        outside_message.contains("is not inside pane"),
        "the harness must be refused for being outside the pane, not because the pane \
         lost its principal across the handoff: {outside_message:?}"
    );
    assert!(
        after.contains("rc=0"),
        "an in-pane report must still be accepted after the handoff: {after:?}"
    );
}

fn m839_handoff_shell(base: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(base).unwrap();
    let shell = base.join("m839-shell");
    fs::write(&shell, b"#!/bin/sh\nexport ZYNK_AGENT= ENV=/dev/null BASH_ENV=/dev/null INPUTRC=/dev/null PROMPT_COMMAND= PS1= PS2=\nexec /bin/bash --noprofile --norc --noediting -i\n").unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o700)).unwrap();
    shell
}

fn m839_handoff_ordinary_pane(
    fixture: &M828bHandoffFixture,
    previous: Option<&str>,
    name: &str,
    argv: &[String],
) -> String {
    let pane =
        if let Some(previous) = previous {
            let response = fixture.request("pane.split", serde_json::json!({
            "target_pane_id": previous, "direction":"right", "cwd":fixture.base, "focus":false,
        }));
            assert_eq!(response["result"]["type"], "pane_info", "{response}");
            response["result"]["pane"].clone()
        } else {
            let response = fixture.request(
                "workspace.create",
                serde_json::json!({"cwd":fixture.base, "focus":true}),
            );
            assert_eq!(
                response["result"]["type"], "workspace_created",
                "{response}"
            );
            response["result"]["root_pane"].clone()
        };
    let pane_id = pane["pane_id"].as_str().unwrap().to_string();
    let renamed = fixture.request(
        "agent.rename",
        serde_json::json!({"target":pane_id, "name":name}),
    );
    assert_eq!(renamed["result"]["type"], "agent_info", "{renamed}");
    assert!(renamed["result"]["agent"].get("agent_session").is_none());
    assert!(renamed["result"]["agent"].get("launch_pending").is_none());
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    let launch = fixture.base.join(format!("m839-title-launch-{name}"));
    fs::write(
        &launch,
        format!(
            "exec {}\n",
            argv.iter()
                .map(|value| quote(value))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    )
    .unwrap();
    let command = format!("exec /bin/sh {}", quote(launch.to_str().unwrap()));
    let sent = fixture.request(
        "pane.send_input",
        serde_json::json!({"pane_id":pane_id, "text":command, "keys":["Enter"]}),
    );
    assert_eq!(sent["result"]["type"], "ok", "{sent}");
    pane_id
}
