use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::{fs::OpenOptionsExt, net::UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub fn outside_request(socket: &Path, binary: &str, request: &str) -> Value {
    use std::process::{Command, Stdio};
    let mut command = Command::new(binary);
    super::scrub_pane_injected_env(&mut command);
    let mut child = command
        .arg("__authority-call")
        .env("ZYNK_SOCKET_PATH", socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let response: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "outside helper JSON: {error}; stderr={:?}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(
        output.status.code(),
        Some(i32::from(response.get("error").is_some())),
        "{response}"
    );
    response
}

const DRIVER: &str = r#"
import json, os, pathlib, subprocess, sys, time
root, binary, socket, pane = sys.argv[1:]
root = pathlib.Path(root)
parent = os.getppid()
env = dict(os.environ, ZYNK_SOCKET_PATH=socket, ZYNK_PANE_ID=pane,
           ZYNK_ENV='1', ZYNK_BIN_PATH=binary)
(root / 'ready').touch()
while root.is_dir() and os.getppid() == parent:
    for call in root.glob('call-*'):
        request = call / 'request.json'
        program = call / 'program.json'
        cli = call / 'cli.json'
        done = call / 'done'
        if done.exists():
            continue
        try:
            if request.exists():
                data = request.read_bytes()
                method = json.loads(data)['method']
                if method not in ('pane.report_agent', 'pane.report_agent_session',
                                  'zynk.message_received', 'pane.input.set', 'pane.current'):
                    raise ValueError('not a caller-bound fixture method')
                output = subprocess.run([binary, '__authority-call'], input=data,
                                        capture_output=True, env=env, timeout=5)
            elif cli.exists():
                args = json.loads(cli.read_bytes())
                if args[:2] != ['zynk', 'message-received'] and args[:1] != ['whoami']:
                    raise ValueError('not a caller-bound fixture CLI')
                cli_env = dict(env)
                cli_env.pop('ZYNK_ENV', None)
                output = subprocess.run([binary, *args], capture_output=True,
                                        env=cli_env, timeout=5)
            elif program.exists():
                job = json.loads(program.read_bytes())
                if job['interpreter'] not in ('python3', 'bun'):
                    raise ValueError('not an integration-fixture interpreter')
                script = call / 'fixture'
                output = subprocess.run([job['interpreter'], str(script), *job['args']],
                                        capture_output=True, env=env, timeout=5)
            else:
                continue
            (call / 'response.json').write_bytes(output.stdout)
            (call / 'stderr').write_bytes(output.stderr)
            (call / 'done.tmp').write_text(str(output.returncode))
            (call / 'done.tmp').replace(done)
        except Exception as error:
            (call / 'stderr').write_text(repr(error))
            (call / 'done.tmp').write_text('fixture-error')
            (call / 'done.tmp').replace(done)
    time.sleep(0.01)
"#;

fn driver_root(socket: &Path, pane: &str) -> std::path::PathBuf {
    assert!(pane
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b":_-".contains(&c)));
    socket.parent().unwrap().join(format!("pane-caller-{pane}"))
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub struct PaneCliOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Execute the shipped asset through a test-owned mock host in the real pane,
/// rather than replacing the asset with a handcrafted successful API call.
pub fn integration_from_pane(
    socket: &Path,
    pane: &str,
    interpreter: &str,
    script: &str,
    args: &[&str],
) -> PaneCliOutput {
    assert!(matches!(interpreter, "python3" | "bun"));
    let driver = driver_root(socket, pane);
    assert!(
        driver.join("ready").exists(),
        "prepare the pane before starting its fake agent"
    );
    let root = tempfile::Builder::new()
        .prefix("call-")
        .tempdir_in(driver)
        .unwrap();
    fs::write(root.path().join("fixture"), script).unwrap();
    fs::write(
        root.path().join("program.tmp"),
        json!({"interpreter":interpreter, "args":args}).to_string(),
    )
    .unwrap();
    fs::rename(
        root.path().join("program.tmp"),
        root.path().join("program.json"),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.path().join("done").exists() {
        assert!(
            Instant::now() < deadline,
            "in-pane asset host did not finish: {:?}",
            fs::read_to_string(root.path().join("stderr"))
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    PaneCliOutput {
        code: fs::read_to_string(root.path().join("done"))
            .unwrap()
            .parse()
            .unwrap(),
        stdout: fs::read_to_string(root.path().join("response.json")).unwrap(),
        stderr: fs::read_to_string(root.path().join("stderr")).unwrap(),
    }
}

/// Run the actual CLI in an interactive fixture pane, preserving its real
/// process ancestry as well as the caller-pane environment variable.
pub fn cli_from_pane(socket: &Path, binary: &str, pane: &str, args: &[&str]) -> PaneCliOutput {
    let driver = driver_root(socket, pane);
    if driver.join("ready").exists() {
        let root = tempfile::Builder::new()
            .prefix("call-")
            .tempdir_in(driver)
            .unwrap();
        fs::write(
            root.path().join("cli.tmp"),
            serde_json::to_vec(args).unwrap(),
        )
        .unwrap();
        fs::rename(root.path().join("cli.tmp"), root.path().join("cli.json")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !root.path().join("done").exists() {
            assert!(
                Instant::now() < deadline,
                "in-pane CLI did not finish: {:?}",
                fs::read_to_string(root.path().join("stderr"))
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        return PaneCliOutput {
            code: fs::read_to_string(root.path().join("done"))
                .unwrap()
                .parse()
                .unwrap(),
            stdout: fs::read_to_string(root.path().join("response.json")).unwrap(),
            stderr: fs::read_to_string(root.path().join("stderr")).unwrap(),
        };
    }
    let root = tempfile::Builder::new()
        .prefix("cli-")
        .tempdir_in(socket.parent().unwrap())
        .unwrap();
    let output = root.path().join("stdout");
    let stderr = root.path().join("stderr");
    let done = root.path().join("done");
    let command = format!(
        "env -u ZYNK_ENV ZYNK_PANE_ID={} ZYNK_EMBED_PROVIDER=fastembed {} {} > {} 2> {}; printf '%s' $? > {}.tmp; mv {}.tmp {}",
        quote(pane), quote(binary), args.iter().map(|arg| quote(arg)).collect::<Vec<_>>().join(" "),
        quote(output.to_str().unwrap()), quote(stderr.to_str().unwrap()), quote(done.to_str().unwrap()), quote(done.to_str().unwrap()), quote(done.to_str().unwrap())
    );
    queue(socket, pane, command);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done.exists() {
        assert!(
            Instant::now() < deadline,
            "in-pane CLI did not finish: stdout={:?} stderr={:?}",
            fs::read_to_string(&output),
            fs::read_to_string(&stderr)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    PaneCliOutput {
        code: fs::read_to_string(done).unwrap().parse().unwrap(),
        stdout: fs::read_to_string(output).unwrap(),
        stderr: fs::read_to_string(stderr).unwrap(),
    }
}

/// Prepare while the pane shell is interactive, before a passive fake agent
/// takes its input. The driver remains a real descendant. It invokes the
/// five-method helper or a test-owned Python/Bun host for the actual asset;
/// neither path adds any production authority or changes a negative test.
pub fn prepare_for_agent(socket: &Path, binary: &str, pane: &str) {
    if !cfg!(target_os = "macos") {
        return;
    }
    prepare_integration_driver(socket, binary, pane);
}

/// Also usable on Linux when comparing the actual installed assets on both OSes.
pub fn prepare_integration_driver(socket: &Path, binary: &str, pane: &str) {
    let root = driver_root(socket, pane);
    if root.join("ready").exists() {
        return;
    }
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let script = root.join("driver.py");
    fs::write(&script, DRIVER).unwrap();
    let command = format!(
        "python3 {} {} {} {} {} </dev/null >/dev/null 2>{} &",
        quote(script.to_str().unwrap()),
        quote(root.to_str().unwrap()),
        quote(binary),
        quote(socket.to_str().unwrap()),
        quote(pane),
        quote(root.join("driver.stderr").to_str().unwrap())
    );
    queue(socket, pane, command);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.join("ready").exists() {
        assert!(
            Instant::now() < deadline,
            "in-pane driver not ready: {:?}",
            fs::read_to_string(root.join("driver.stderr"))
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn queue(socket: &Path, pane: &str, command: String) {
    let queued = raw_request(
        socket,
        &json!({
            "id":"fixture-mach-call", "method":"pane.send_input", "params":{
                "pane_id":pane, "text":command, "keys":["Enter"]
            }
        })
        .to_string(),
    );
    assert!(queued.get("error").is_none(), "helper input: {queued}");
}

pub fn raw_request(socket: &Path, request: &str) -> Value {
    let mut stream = UnixStream::connect(socket).expect("connect fixture API");
    writeln!(stream, "{request}").unwrap();
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response).unwrap();
    serde_json::from_str(&response).expect("fixture API JSON")
}

/// A positive fixture call, never a replacement for a raw-Unix negative.
/// Darwin's helper is executed by the real pane shell; Linux keeps its existing
/// fixture transport. Request bytes are files, never interpolated shell text.
pub fn request_from_pane(socket: &Path, binary: &str, caller_pane: &str, request: &str) -> Value {
    if !cfg!(target_os = "macos") {
        return raw_request(socket, request);
    }
    let value: Value = serde_json::from_str(request).unwrap();
    assert!(
        matches!(
            value["method"].as_str(),
            Some(
                "pane.report_agent"
                    | "pane.report_agent_session"
                    | "zynk.message_received"
                    | "pane.input.set"
                    | "pane.current"
            )
        ),
        "not a caller-bound fixture request: {value}"
    );
    let driver = driver_root(socket, caller_pane);
    let prepared = driver.join("ready").exists();
    let root = tempfile::Builder::new()
        .prefix("call-")
        .tempdir_in(if prepared {
            &driver
        } else {
            socket.parent().unwrap()
        })
        .unwrap();
    let input = root.path().join("request.json");
    let output = root.path().join("response.json");
    let stderr = root.path().join("stderr");
    let done = root.path().join("done");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.path().join("request.tmp"))
        .unwrap()
        .write_all(request.as_bytes())
        .unwrap();
    fs::rename(root.path().join("request.tmp"), &input).unwrap();
    if !prepared {
        let command = format!(
            "{} __authority-call < {} > {} 2> {}; printf '%s' $? > {}.tmp; mv {}.tmp {}",
            quote(binary),
            quote(input.to_str().unwrap()),
            quote(output.to_str().unwrap()),
            quote(stderr.to_str().unwrap()),
            quote(done.to_str().unwrap()),
            quote(done.to_str().unwrap()),
            quote(done.to_str().unwrap())
        );
        queue(socket, caller_pane, command);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done.exists() {
        assert!(
            Instant::now() < deadline,
            "in-pane helper did not finish: stdout={:?} stderr={:?}",
            fs::read_to_string(&output),
            fs::read_to_string(&stderr)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let bytes = fs::read(&output).unwrap();
    let response: Value = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!(
            "in-pane helper JSON: {error}; stdout={:?} stderr={:?}",
            String::from_utf8_lossy(&bytes),
            fs::read_to_string(&stderr)
        )
    });
    assert_eq!(response["id"], value["id"]);
    let status: i32 = fs::read_to_string(done).unwrap().parse().unwrap();
    assert_eq!(
        status,
        i32::from(response.get("error").is_some()),
        "helper status contradicts response: {response}; stderr={:?}",
        fs::read_to_string(stderr)
    );
    response
}
