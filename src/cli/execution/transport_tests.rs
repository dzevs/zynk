use super::*;
use crate::core::{
    frame::{encode_json, read_frame, write_frame},
    message::{Proof, SendCommand, SendOutcome, TargetResolution},
    protocol::{Request, Response, MAJOR, PROTOCOL},
    request_id::Epoch,
    MAX_REPLY_BYTES,
};
use crate::test_support::TestTempDir;
use std::{
    io::Read,
    os::unix::{
        fs::{symlink, PermissionsExt},
        net::UnixListener,
    },
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

fn set_mode(path: &std::path::Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn g3_r4_untrusted_socket_paths_receive_zero_request_bytes() {
    for scenario in ["parent-mode", "symlink", "middle-symlink", "socket-mode"] {
        let dir = TestTempDir::new();
        let real = dir.path().join("level/real");
        std::fs::create_dir_all(&real).unwrap();
        set_mode(
            &real,
            if scenario == "parent-mode" {
                0o755
            } else {
                0o700
            },
        );
        let listener = UnixListener::bind(real.join("api.sock")).unwrap();
        set_mode(
            &real.join("api.sock"),
            if scenario == "socket-mode" {
                0o666
            } else {
                0o600
            },
        );
        listener.set_nonblocking(true).unwrap();
        let path = match scenario {
            "symlink" => {
                let alias = dir.path().join("link");
                symlink(&real, &alias).unwrap();
                alias.join("api.sock")
            }
            "middle-symlink" => {
                let alias = dir.path().join("level-link");
                symlink(real.parent().unwrap(), &alias).unwrap();
                alias.join("real/api.sock")
            }
            _ => real.join("api.sock"),
        };
        let locations = Locations {
            config: dir.path().join("unused.toml"),
            state: real,
            socket: Ok(path),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let server = std::thread::spawn(move || loop {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    break socket.read(&mut [0]).unwrap();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if stopped.load(Ordering::Acquire) {
                        break 0;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("owned accept: {error}"),
            }
        });
        let output = run_with(
            &["send", "host/rex/block:owned", "--", "body"].map(str::to_owned),
            &locations,
        );
        #[cfg(target_os = "linux")]
        crate::cli::client::codex_session_start(locations.socket.as_ref().unwrap(), "default");
        stop.store(true, Ordering::Release);
        assert_eq!(
            server.join().unwrap(),
            0,
            "untrusted {scenario} socket received a request byte"
        );
        let result: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(output.code, 1);
        assert_eq!(result["error"]["code"], "local_zynk_unavailable");
        let reason = result["error"]["message"].as_str().unwrap();
        assert!(reason.contains("socket custody"), "{scenario}: {reason}");
        assert!(
            reason.contains("no request bytes sent"),
            "{scenario}: {reason}"
        );
        if let Some(mode) = match scenario {
            "parent-mode" => Some("0700"),
            "symlink" => Some("symlinked directory"),
            "middle-symlink" => Some("symlink or non-directory"),
            "socket-mode" => Some("0600"),
            _ => None,
        } {
            assert!(reason.contains(mode), "{scenario}: {reason}");
        }
        assert_eq!(result["error"]["context"]["effect"], "not_submitted");
        assert!(result.get("proof").is_none());
    }
}

#[test]
fn g3d_d7_stale_socket_means_no_listener_not_unknown() {
    let dir = TestTempDir::new();
    let path = dir.path().join("stale.sock");
    let listener = UnixListener::bind(&path).unwrap();
    set_mode(&path, 0o600);
    drop(listener);
    let locations = Locations {
        config: dir.path().join("unused.toml"),
        state: dir.path().into(),
        socket: Ok(path.clone()),
    };
    let output = run_with(&["status", "--json"].map(str::to_owned), &locations);
    let result: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(output.code, 1);
    assert_eq!(result["code"], "local_zynk_unavailable");
    assert_eq!(result["running"], false);
    assert!(path.exists(), "status must not remove stale sockets");
}

#[test]
fn g3_r7_unverified_hello_does_not_claim_running() {
    for scenario in ["EOF", "refused", "wrong protocol"] {
        let dir = TestTempDir::new();
        let path = dir.path().join("owned.sock");
        let listener = UnixListener::bind(&path).unwrap();
        set_mode(&path, 0o600);
        let locations = Locations {
            config: dir.path().join("unused.toml"),
            state: dir.path().into(),
            socket: Ok(path),
        };
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let bytes = read_frame(&mut stream, MAX_REQUEST_BYTES).unwrap();
            let request: Request = serde_json::from_slice(&bytes).unwrap();
            assert!(matches!(request.method, Method::Hello));
            if scenario == "EOF" {
                return;
            }
            let mut reply = Response::for_exchange(
                &request.instance,
                &request.namespace,
                if scenario == "refused" {
                    serde_json::json!({"command":"zynk protocol","result":"failed","code":"overloaded"})
                } else {
                    serde_json::json!({"command":"zynk protocol","result":"ok"})
                },
            );
            if scenario == "wrong protocol" {
                reply.protocol = "unverified.fixture".into();
            }
            write_frame(
                &mut stream,
                &serde_json::to_vec(&reply).unwrap(),
                MAX_REPLY_BYTES,
            )
            .unwrap();
        });
        let output = run_with(&["status", "--json"].map(str::to_owned), &locations);
        server.join().unwrap();
        let result: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(output.code, 1);
        assert!(
            result.get("running").is_none(),
            "unverified Hello reported running ({scenario}): {result}"
        );
    }
}

struct Socket {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    calls: Arc<Mutex<Vec<Method>>>,
}

#[test]
fn g2_m5_unix_pre_dispatch_refusal_keeps_its_code_and_no_effect() {
    let dir = TestTempDir::new();
    let path = dir.path().join("owned-api.sock");
    let locations = Locations {
        config: dir.path().join("missing-config.toml"),
        state: dir.path().join("state"),
        socket: Ok(path.clone()),
    };
    let listener = UnixListener::bind(&path).unwrap();
    set_mode(&path, 0o600);
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let data = read_frame(&mut socket, MAX_REQUEST_BYTES).unwrap();
        let request: Request = serde_json::from_slice(&data).unwrap();
        assert!(matches!(request.method, Method::Hello));
        let reply = Response::for_exchange(
            "default",
            path.to_str().unwrap(),
            serde_json::json!({
                "command":"zynk protocol","result":"failed","code":"overloaded","message":"no dispatch"
            }),
        );
        let bytes = encode_json(&reply, MAX_REPLY_BYTES).unwrap();
        write_frame(&mut socket, &bytes, MAX_REPLY_BYTES).unwrap();
    });
    let id = Epoch::random().unwrap().issue().unwrap();
    let args = [
        "send",
        "host/rex/block:test",
        "--request-id",
        id.as_str(),
        "--",
        "owned body",
    ]
    .map(str::to_owned);
    let out = run_with(&args, &locations);
    server.join().unwrap();
    let f4: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(f4["request_id"], id.as_str());
    assert_eq!(f4["error"]["code"], "overloaded");
    assert_eq!(
        f4["error"]["context"]["effect"], "not_submitted",
        "pre-dispatch refusal was treated as unknown"
    );
}
impl Drop for Socket {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}
fn socket(locations: &Locations, wrong_instance: bool, lost_ack: bool) -> Socket {
    socket_with_success_change(locations, wrong_instance, lost_ack, None)
}
type SuccessChange = (&'static str, Option<serde_json::Value>);

fn submit_success(
    command: SendCommand,
    request_id: Option<String>,
    change: Option<&SuccessChange>,
) -> serde_json::Value {
    let mut outcome = SendOutcome::ok(
        command,
        crate::core::message::new_message_id(),
        crate::core::endpoint::fixture_key("a").party(Some("pi".into())),
        crate::core::endpoint::fixture_key("b").party(Some("codex".into())),
        TargetResolution::Resolved,
        None,
        Proof {
            proof_source: crate::adapters::InputProof::fake().operation(),
        },
        "2026-12-09T10:00:00Z".into(),
    );
    outcome.request_id = request_id;
    let mut value = serde_json::to_value(outcome).unwrap();
    if let Some((key, replacement)) = change {
        let object = value.as_object_mut().unwrap();
        match replacement {
            Some(other) => {
                object.insert((*key).into(), other.clone());
            }
            None => {
                object.remove(*key);
            }
        }
    }
    value
}

fn socket_with_success_change(
    locations: &Locations,
    wrong_instance: bool,
    lost_ack: bool,
    change: Option<SuccessChange>,
) -> Socket {
    let listener = UnixListener::bind(locations.socket.as_ref().unwrap()).unwrap();
    set_mode(locations.socket.as_ref().unwrap(), 0o600);
    listener.set_nonblocking(true).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let namespace = locations
        .socket
        .as_ref()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let id = Epoch::random().unwrap().issue().unwrap();
    let thread = std::thread::spawn(move || {
        while !stopped.load(Ordering::SeqCst) {
            let (mut stream, _) = match listener.accept() {
                Ok(value) => value,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("fixture accept: {e}"),
            };
            // Darwin inherits the listener's O_NONBLOCK flag on accept.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            while let Ok(bytes) = read_frame(&mut stream, MAX_REQUEST_BYTES) {
                let request: Request = serde_json::from_slice(&bytes).unwrap();
                let data = match &request.method {
                    Method::Hello => serde_json::json!({"result":"ok","command":"zynk protocol"}),
                    Method::IssueId => {
                        serde_json::json!({"result":"ok","command":"zynk request-id","request_id":id.as_str(),"request_epoch":id.epoch_hex()})
                    }
                    Method::Status => {
                        serde_json::json!({"result":"ok","command":"zynk status","running":true,"model":{"stalled":true},"instance":"default"})
                    }
                    Method::Submit(params) => {
                        submit_success(params.command, params.request_id.clone(), change.as_ref())
                    }
                    Method::Reconcile {
                        command,
                        request_id,
                    } => {
                        let original = match command {
                            SendCommand::ZynkSend => SendCommand::ZynkReply,
                            SendCommand::ZynkReply => SendCommand::ZynkSend,
                        };
                        submit_success(original, Some(request_id.clone()), change.as_ref())
                    }
                    method => serde_json::json!({"result":"ok","command":method.command()}),
                };
                let drop_ack = lost_ack && matches!(request.method, Method::Submit(_));
                seen.lock().unwrap().push(request.method);
                if drop_ack {
                    break;
                }
                let response = Response {
                    protocol: PROTOCOL.into(),
                    major: MAJOR,
                    instance: if wrong_instance { "other" } else { "default" }.into(),
                    namespace: namespace.clone(),
                    data,
                };
                write_frame(
                    &mut stream,
                    &encode_json(&response, MAX_REPLY_BYTES).unwrap(),
                    MAX_REPLY_BYTES,
                )
                .unwrap();
            }
        }
    });
    Socket {
        stop,
        thread: Some(thread),
        calls,
    }
}
fn fixture() -> (TestTempDir, Locations) {
    let temp = TestTempDir::new();
    let locations = Locations {
        config: temp.path().join("config.toml"),
        state: temp.path().join("state"),
        socket: Ok(temp.path().join("api.sock")),
    };
    (temp, locations)
}
fn args(input: &[&str]) -> Vec<String> {
    input.iter().map(|v| (*v).into()).collect()
}

#[test]
fn gate3_01_send_and_reply_reject_incomplete_or_mismatched_success_after_one_dispatch() {
    let mut changes: Vec<_> = [
        "delivery_status",
        "proof",
        "message_id",
        "submitted_at",
        "request_id",
        "command",
    ]
    .into_iter()
    .map(|key| (key, None))
    .collect();
    use serde_json::json;
    changes.extend([
        ("proof", Some(json!({"proof_source":"operator"}))),
        ("message_id", Some(json!(""))),
        ("submitted_at", Some(json!("not-a-time"))),
        (
            "request_id",
            Some(json!(Epoch::random().unwrap().issue().unwrap().as_str())),
        ),
        ("command", Some(json!("zynk who"))),
    ]);
    check_bad_submit_successes(&changes);
}

fn check_bad_submit_successes(changes: &[SuccessChange]) {
    let mut false_successes = Vec::new();
    for command in ["send", "reply"] {
        for (key, mutation) in changes {
            let (_temp, locations) = fixture();
            let server = socket_with_success_change(
                &locations,
                false,
                false,
                Some((*key, mutation.clone())),
            );
            let output = run_with(&args(&[command, "host/rex/block", "body"]), &locations);
            let calls = server.calls.clone();
            drop(server);
            let calls = calls.lock().unwrap();
            let [Method::Hello, Method::IssueId, Method::Submit(sent)] = calls.as_slice() else {
                panic!("expected one dispatch; got {calls:?}");
            };
            let value: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
            if output.code != 1 || value["error"]["code"] != "delivery_unknown" {
                false_successes.push((command, key, value.clone()));
            } else {
                assert_eq!(value["error"]["context"]["effect"], "unknown");
                assert_eq!(value["request_id"].as_str(), sent.request_id.as_deref());
                assert!(value.get("proof").is_none());
            }
        }
    }
    assert!(false_successes.is_empty(), "{false_successes:?}");
}

#[test]
fn g3d_d_n02_submission_requires_parties_resolution_and_guidance() {
    use serde_json::json;

    check_bad_submit_successes(&[
        ("from", None),
        ("to", None),
        ("target_resolution", None),
        ("next", None),
        ("from", Some(json!("host/rex/a"))),
        ("to", Some(json!([]))),
        ("target_resolution", Some(json!(true))),
        ("target_resolution", Some(json!("not_found"))),
        ("next", Some(json!(false))),
    ]);
}

#[test]
fn m2_optional_f4_members_require_their_known_types_without_closing_the_schema() {
    use serde_json::json;
    let invalid = [
        ("from", Some(json!({"agent":7}))),
        ("to", Some(json!({"endpoint":false}))),
        ("from", Some(json!({"identity_verification":["verified"]}))),
        ("from", Some(json!({"agent_session":"unwrapped"}))),
        ("to", Some(json!({"agent_session":{"source":{}}}))),
        (
            "from",
            Some(json!({"agent_session":{"value":null,"future":true}})),
        ),
        ("status_override", Some(json!([]))),
        ("status_override", Some(json!({"kind":true}))),
    ];
    check_bad_submit_successes(&invalid);

    let id = Epoch::random().unwrap().issue().unwrap();
    for change in invalid {
        let (_temp, locations) = fixture();
        let server = socket_with_success_change(&locations, false, false, Some(change));
        let output = run_with(
            &args(&["reply", "--retry-request", id.as_str()]),
            &locations,
        );
        let calls = server.calls.clone();
        drop(server);
        assert!(matches!(
            calls.lock().unwrap().as_slice(),
            [Method::Hello, Method::Reconcile { .. }]
        ));
        let value: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(output.code, 1, "{value}");
        assert_eq!(value["error"]["context"]["effect"], "unknown");
        assert_eq!(value["request_id"], id.as_str());
    }

    for (key, optional) in [
        (
            "from",
            json!({"agent_session":{"source":"zynk:codex","future":false},"later":["field"]}),
        ),
        (
            "status_override",
            json!({"state":"blocked","kind":"permission","new_metadata":{}}),
        ),
    ] {
        let (_temp, locations) = fixture();
        let _server =
            socket_with_success_change(&locations, false, false, Some((key, Some(optional))));
        let output = run_with(&args(&["send", "host/rex/block", "body"]), &locations);
        assert_eq!(output.code, 0, "{}", output.stdout);
    }
}

#[test]
fn g3d_d_n02_reconciliation_validates_original_id_command_and_success_shape_without_submit() {
    use serde_json::json;

    let id = Epoch::random().unwrap().issue().unwrap();
    let other = Epoch::random().unwrap().issue().unwrap();
    let mut false_successes = Vec::new();
    for change in [
        None,
        Some(("request_id", Some(json!(other.as_str())))),
        Some(("command", Some(json!("zynk status")))),
        Some(("from", None)),
        Some(("next", Some(json!({})))),
    ] {
        let (_temp, locations) = fixture();
        let server = socket_with_success_change(&locations, false, false, change.clone());
        let output = run_with(&args(&["send", "--retry-request", id.as_str()]), &locations);
        let calls = server.calls.clone();
        drop(server);
        let calls = calls.lock().unwrap();
        let [Method::Hello, Method::Reconcile {
            command,
            request_id,
        }] = calls.as_slice()
        else {
            panic!("expected a reconciliation only; got {calls:?}");
        };
        assert_eq!(*command, SendCommand::ZynkSend);
        assert_eq!(request_id, id.as_str());
        let value: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(value["request_id"], id.as_str(), "{value}");
        if change.is_none() {
            assert_eq!(output.code, 0, "{value}");
            assert_eq!(value["command"], "zynk reply");
            assert_eq!(value["delivery_status"], "submitted");
        } else if output.code != 1 || value["error"]["code"] != "invalid_response" {
            false_successes.push((change, value));
        } else {
            assert_eq!(value["error"]["context"]["effect"], "unknown");
            assert!(value.get("proof").is_none());
        }
    }
    assert!(false_successes.is_empty(), "{false_successes:?}");
}

#[test]
fn cli_rpc_reads_real_status_after_the_v4_handshake_instead_of_synthesizing_absence() {
    let (_temp, locations) = fixture();
    let server = socket(&locations, false, false);
    let output = run_with(&args(&["status", "--json"]), &locations);
    let calls = server.calls.clone();
    drop(server);
    assert_eq!(output.code, 0, "CLI outcome: {output:?}");
    let value: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(value["running"], true);
    assert_eq!(value["model"]["stalled"], true);
    let calls = calls.lock().unwrap();
    assert!(matches!(calls.as_slice(), [Method::Hello, Method::Status]));
    assert!(!locations.state.exists());
}

#[test]
fn cli_rpc_issues_one_id_then_sends_the_literal_body_once_and_never_retries_a_lost_ack() {
    for lost_ack in [false, true] {
        let (_temp, locations) = fixture();
        let server = socket(&locations, false, lost_ack);
        let output = run_with(
            &args(&["send", "host/rex/block", "--", "alpha", "--force"]),
            &locations,
        );
        let calls = server.calls.clone();
        drop(server);
        assert_eq!(
            output.code,
            if lost_ack { 1 } else { 0 },
            "CLI outcome: {output:?}"
        );
        let value: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|m| matches!(m, Method::IssueId))
                .count(),
            1
        );
        let submits: Vec<_> = calls
            .iter()
            .filter_map(|m| {
                if let Method::Submit(p) = m {
                    Some(p)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(submits.len(), 1);
        assert_eq!(submits[0].body, "alpha --force");
        assert!(!submits[0].force);
        assert!(
            crate::core::request_id::RequestId::parse(value["request_id"].as_str().unwrap())
                .is_ok()
        );
        if lost_ack {
            assert_eq!(value["error"]["code"], "delivery_unknown");
            assert_eq!(value["error"]["context"]["effect"], "unknown");
            assert!(value.get("proof").is_none());
        } else {
            assert_eq!(value["delivery_status"], "submitted");
        }
    }
}

#[test]
fn cli_rpc_wrong_instance_and_encoded_oversize_refuse_before_any_method_effect() {
    let (_temp, locations) = fixture();
    let server = socket(&locations, true, false);
    let output = run_with(&args(&["send", "host/rex/block", "body"]), &locations);
    let calls = server.calls.clone();
    drop(server);
    assert_eq!(output.code, 1);
    let value: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(value["error"]["code"], "protocol_mismatch");
    assert!(matches!(calls.lock().unwrap().as_slice(), [Method::Hello]));
    let (_temp, locations) = fixture();
    let server = socket(&locations, false, false);
    let output = run_with(
        &[
            "send".into(),
            "host/rex/block".into(),
            "\n".repeat(MAX_REQUEST_BYTES / 2),
        ],
        &locations,
    );
    let calls = server.calls.clone();
    drop(server);
    assert_eq!(output.code, 1);
    let value: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(value["error"]["code"], "request_too_large");
    assert!(
        calls.lock().unwrap().is_empty(),
        "no connection or ID issuance for an oversized request"
    );
}
