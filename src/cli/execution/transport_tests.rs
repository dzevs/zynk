use super::*;
use crate::core::{
    frame::{encode_json, read_frame, write_frame},
    protocol::{Request, Response, MAJOR, PROTOCOL},
    request_id::Epoch,
    MAX_REPLY_BYTES,
};
use std::{
    os::unix::net::UnixListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

struct Socket {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    calls: Arc<Mutex<Vec<Method>>>,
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

fn socket_with_success_change(
    locations: &Locations,
    wrong_instance: bool,
    lost_ack: bool,
    change: Option<SuccessChange>,
) -> Socket {
    let listener = UnixListener::bind(locations.socket.as_ref().unwrap()).unwrap();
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
                        let mut value = serde_json::json!({"result":"ok","command":params.command.as_str(),"message_id":crate::core::message::new_message_id(),"request_id":params.request_id,"delivery_status":"submitted","submitted_at":"2026-12-09T10:00:00Z","proof":{"proof_source":crate::adapters::InputProof::fake().operation()}});
                        if let Some((key, replacement)) = &change {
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
fn fixture() -> (tempfile::TempDir, Locations) {
    let temp = tempfile::tempdir().unwrap();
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
    let mut false_successes = Vec::new();
    for command in ["send", "reply"] {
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
        for (key, mutation) in changes {
            let (_temp, locations) = fixture();
            let server =
                socket_with_success_change(&locations, false, false, Some((key, mutation)));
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
