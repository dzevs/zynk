// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const MOCK: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, socket, sys, time
args = sys.argv[1:]
if args == ["__socket-fixture"]:
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.bind(os.environ["LETTA_FIXTURE_SOCKET"])
    listener.listen(1)
    pathlib.Path(os.environ["LETTA_FIXTURE_READY"]).touch()
    client, _ = listener.accept()
    request = json.loads(client.makefile("rb").readline(2 * 1024 * 1024))
    with open(os.environ["LETTA_FIXTURE_CAPTURE"], "a") as stream:
        stream.write(json.dumps({"args":[], "request":request, "platform":sys.platform}) + "\n")
    mode = os.environ.get("LETTA_FIXTURE_MODE", "ok")
    if mode == "timeout":
        time.sleep(20)
    client.sendall((json.dumps({"id":request["id"], "result":{}}) + "\n").encode())
    client.close()
    listener.close()
    sys.exit(0)
request = json.load(sys.stdin) if args == ["__authority-call"] else None
with open(os.environ["LETTA_FIXTURE_CAPTURE"], "a") as stream:
    stream.write(json.dumps({"args":args, "request":request, "platform":sys.platform}) + "\n")
mode = os.environ.get("LETTA_FIXTURE_MODE", "ok")
if mode == "timeout":
    time.sleep(20)
if request:
    print(json.dumps({"id": request["id"] if mode != "wrong-id" else "wrong", "result":{}}))
else:
    print("helper stdout must not become a prompt")
print("helper stderr must stay silent", file=sys.stderr)
sys.exit(1 if mode == "failure" else 0)
"#;

struct SocketFixture(std::process::Child);
impl Drop for SocketFixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_asset(root: &Path, payload: &str, mode: &str, missing_image: bool) -> Vec<Value> {
    let asset = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/integration/assets/letta/zynk-agent-session.sh");
    let contents = fs::read_to_string(&asset).expect("shipped Letta SessionStart asset");
    assert!(contents.contains("ZYNK_INTEGRATION_ID=letta"));
    assert!(contents.contains("ZYNK_INTEGRATION_VERSION=1"));
    assert!(!contents.contains("zynk.message_received"));
    let binary = root.join("zynk");
    fs::write(&binary, MOCK).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let capture = root.join("calls.jsonl");
    let ready = root.join("socket-ready");
    let mut sink = SocketFixture(
        Command::new(&binary)
            .arg("__socket-fixture")
            .env("LETTA_FIXTURE_SOCKET", root.join("unused.sock"))
            .env("LETTA_FIXTURE_READY", &ready)
            .env("LETTA_FIXTURE_CAPTURE", &capture)
            .env("LETTA_FIXTURE_MODE", mode)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let startup = Instant::now() + Duration::from_secs(2);
    while !ready.exists() {
        assert!(
            sink.0.try_wait().unwrap().is_none(),
            "socket sink exited before readiness"
        );
        assert!(Instant::now() < startup, "socket sink did not bind");
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut paths = vec![root.to_path_buf()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let started = Instant::now();
    let mut child = Command::new("/bin/sh")
        .arg(asset)
        .arg("session")
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("ZYNK_ENV", "1")
        .env("ZYNK_PANE_ID", "w1:p2")
        .env("ZYNK_SOCKET_PATH", root.join("unused.sock"))
        .env(
            "ZYNK_BIN_PATH",
            if missing_image {
                root.join("removed-image")
            } else {
                binary
            },
        )
        .env("LETTA_FIXTURE_CAPTURE", &capture)
        .env("LETTA_FIXTURE_MODE", mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    drop(sink);
    assert!(output.status.success(), "{output:?}");
    assert!(
        output.stdout.is_empty(),
        "stdout leaked: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "stderr leaked: {:?}",
        output.stderr
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "hook did not respect its helper bound"
    );
    fs::read_to_string(capture)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn assert_session(rows: &[Value], expected: &str, source: &str) {
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    let request = &row["request"];
    assert_eq!(request["method"], "pane.report_agent_session");
    let params = &request["params"];
    assert_eq!(params["pane_id"], "w1:p2");
    assert_eq!(params["source"], "zynk:letta");
    assert_eq!(params["agent"], "letta");
    assert_eq!(params["agent_session_id"], expected);
    assert_eq!(params["session_start_source"], source);
    assert!(params.get("resume_command").is_none());
    if row["platform"] == "darwin" {
        assert_eq!(row["args"], json!(["__authority-call"]));
    } else {
        assert_eq!(
            row["args"],
            json!([]),
            "Linux must use Unix without invoking any zynk executable"
        );
    }
}

#[test]
fn a2_letta_session_start_asset_is_silent_and_validates_selectors() {
    for (payload, expected, source) in [
        (
            json!({"event_type":"SessionStart", "conversation_id":"conv-123", "is_new_session":true,
            "resume_command":"injected-command"}),
            "conv-123",
            "new",
        ),
        (
            json!({"conversation_id":"default", "agent_id":"agent-123", "is_new_session":false}),
            "default:agent-123",
            "resume",
        ),
    ] {
        for missing_image in [false, true] {
            let root = tempfile::tempdir().unwrap();
            assert_session(
                &run_asset(root.path(), &payload.to_string(), "ok", missing_image),
                expected,
                source,
            );
        }
    }
    for payload in [
        "{",
        "[]",
        "null",
        r#"{"conversation_id":""}"#,
        r#"{"conversation_id":"default"}"#,
        r#"{"conversation_id":"default","agent_id":"--unsafe"}"#,
        r#"{"conversation_id":"--unsafe"}"#,
        r#"{"conversation_id":"conv a"}"#,
        r#"{"event_type":"Stop","conversation_id":"conv-123"}"#,
        r#"{"conversation_id":"conv-123","is_new_session":"yes"}"#,
    ] {
        let root = tempfile::tempdir().unwrap();
        assert!(
            run_asset(root.path(), payload, "ok", false).is_empty(),
            "{payload}"
        );
    }
}

#[test]
fn a2_letta_session_start_asset_bounds_helper_failure_and_timeout() {
    for mode in ["failure", "timeout", "wrong-id"] {
        let root = tempfile::tempdir().unwrap();
        let rows = run_asset(
            root.path(),
            r#"{"conversation_id":"conv-123"}"#,
            mode,
            false,
        );
        assert!(!rows.is_empty(), "helper never ran: {mode}");
        let expected = if rows[0]["platform"] == "darwin" {
            2
        } else {
            1
        };
        assert_eq!(rows.len(), expected, "{mode}: {rows:?}");
    }
}

#[test]
fn a2_letta_session_start_asset_keeps_exact_input_and_selector_budgets() {
    let limit = 1024 * 1024;
    for extra in [0, 1] {
        let mut payload = json!({"conversation_id":"conv-budget", "padding":""});
        let overhead = payload.to_string().len();
        payload["padding"] = json!("x".repeat(limit + extra - overhead));
        let bytes = payload.to_string();
        assert_eq!(bytes.len(), limit + extra);
        let root = tempfile::tempdir().unwrap();
        let rows = run_asset(root.path(), &bytes, "ok", false);
        if extra == 0 {
            assert_session(&rows, "conv-budget", "resume");
        } else {
            assert!(
                rows.is_empty(),
                "oversized input was truncated and reported"
            );
        }
    }
    for (conversation, agent, expected) in [
        ("c".repeat(512), None, true),
        ("c".repeat(513), None, false),
        ("default".into(), Some("a".repeat(504)), true),
        ("default".into(), Some("a".repeat(505)), false),
    ] {
        let root = tempfile::tempdir().unwrap();
        let rows = run_asset(
            root.path(),
            &json!({"conversation_id":conversation,"agent_id":agent}).to_string(),
            "ok",
            false,
        );
        assert_eq!(!rows.is_empty(), expected, "selector budget");
    }
}
