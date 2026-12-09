use super::*;

#[test]
fn writer_fault_surface_reconciliation_failure_never_claims_no_original_effect() {
    let request = crate::core::request_id::Epoch::random()
        .unwrap()
        .issue()
        .unwrap();
    let method = Method::Reconcile {
        command: crate::core::message::SendCommand::ZynkSend,
        request_id: request.as_str().into(),
    };
    for code in [
        "writer_unavailable",
        "store_unavailable",
        "request_conflict",
        "deadline_exceeded",
    ] {
        let result = failure(
            &method,
            DbError::new(code, "cannot establish the original outcome").into(),
        );
        assert_eq!(result["result"], "failed");
        assert_eq!(result["error"]["code"], code);
        assert_eq!(result["error"]["context"]["effect"], "unknown");
        assert_eq!(result["request_id"], request.as_str());
        assert!(result.get("delivery_status").is_none());
        assert!(result.get("proof").is_none());
    }
}
use crate::core::{
    frame::{encode_json, read_frame_async, write_frame_async},
    message::SendCommand,
    protocol::{Request, Response, SubmitParams, MAJOR, PROTOCOL},
    request_id::Epoch,
    MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
};
use tokio::{io::AsyncWriteExt, net::UnixStream};

fn request(options: &ServiceOptions, method: Method) -> Request {
    Request {
        protocol: PROTOCOL.into(),
        major: MAJOR,
        instance: options.config.instance.clone(),
        namespace: options.socket.to_string_lossy().into_owned(),
        method,
    }
}
async fn exchange(stream: &mut UnixStream, request: &impl serde::Serialize) -> serde_json::Value {
    write_frame_async(
        stream,
        &encode_json(request, MAX_REQUEST_BYTES).unwrap(),
        MAX_REQUEST_BYTES,
    )
    .await
    .unwrap();
    serde_json::from_slice::<Response>(&read_frame_async(stream, MAX_REPLY_BYTES).await.unwrap())
        .unwrap()
        .data
}
fn submit() -> Method {
    Method::Submit(SubmitParams {
        command: SendCommand::ZynkSend,
        target: "host/rex/b".into(),
        body: "body".into(),
        message_type: None,
        trace: None,
        request_id: Some(Epoch::random().unwrap().issue().unwrap().as_str().into()),
        force: false,
        hints: crate::authority::CallerHints::default(),
    })
}

#[tokio::test]
async fn daemon_wire_invalid_namespace_version_proof_fields_and_oversize_never_dispatch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            for wrong_version in [false, true] {
                let mut stream = UnixStream::connect(&options.socket).await.unwrap();
                let mut bad = request(&options, submit());
                if wrong_version {
                    bad.major = 3;
                } else {
                    bad.namespace = "foreign/v3.sock".into();
                }
                let response = exchange(&mut stream, &bad).await;
                assert_eq!(response["error"]["code"], "protocol_mismatch");
                assert!(response.get("proof").is_none());
            }
            let mut stream = UnixStream::connect(&options.socket).await.unwrap();
            assert_eq!(
                exchange(&mut stream, &request(&options, Method::Hello)).await["result"],
                "ok"
            );
            let mut forged = serde_json::to_value(request(&options, submit())).unwrap();
            forged["method"]["params"]["from"] =
                serde_json::json!({"agent":"claude","identity_tier":"backend_session_verified"});
            assert_eq!(
                exchange(&mut stream, &forged).await["code"],
                "invalid_request"
            );
            for magic in [*b"ZYN3", *b"ZYN4"] {
                let mut stream = UnixStream::connect(&options.socket).await.unwrap();
                let mut header = magic.to_vec();
                header.extend_from_slice(&((MAX_REQUEST_BYTES + 1) as u32).to_be_bytes());
                stream.write_all(&header).await.unwrap();
                let response: Response = serde_json::from_slice(
                    &read_frame_async(&mut stream, MAX_REPLY_BYTES)
                        .await
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(
                    response.data["code"],
                    if &magic == b"ZYN4" {
                        "request_too_large"
                    } else {
                        "protocol_mismatch"
                    }
                );
            }
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
            let mut reader = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_attempts")
                    .fetch_one(&mut reader)
                    .await
                    .unwrap(),
                0
            );
            reader.close().await.unwrap();
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;
}

#[tokio::test]
async fn daemon_wire_reply_preflight_refuses_oversized_backend_metadata_before_persistence_or_input(
) {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            *ingress.source.lock().unwrap() = Ok(crate::authority::fixture_large_display_sender());
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let output = cli(&locations, &["send", "host/rex/b", "body"]).await;
            assert_eq!(output.code, 1);
            assert_eq!(value(&output)["error"]["code"], "reply_too_large");
            assert_eq!(
                value(&output)["error"]["context"]["effect"],
                "not_submitted"
            );
            assert!(backend.writes.lock().unwrap().is_empty());
            let mut reader = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_attempts")
                    .fetch_one(&mut reader)
                    .await
                    .unwrap(),
                0
            );
            reader.close().await.unwrap();
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;
}

#[tokio::test]
async fn daemon_wire_hint_conflict_and_unreported_agent_refuse_before_target_lookup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            *ingress.source.lock().unwrap() =
                Ok(fixture_sender("a", Some("codex"), Some("real-S")));
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress.clone())
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let mut stream = UnixStream::connect(&options.socket).await.unwrap();
            assert_eq!(
                exchange(&mut stream, &request(&options, Method::Hello)).await["result"],
                "ok"
            );
            let mut method = submit();
            if let Method::Submit(params) = &mut method {
                params.hints.codex_session_hint = Some("wrong-S".into());
            }
            assert_eq!(
                exchange(&mut stream, &request(&options, method)).await["error"]["code"],
                "caller_identity_conflict"
            );
            *ingress.source.lock().unwrap() = Ok(fixture_sender("a", Some("pi"), None));
            assert_eq!(
                exchange(&mut stream, &request(&options, submit())).await["error"]["code"],
                "sender_identity_unverified"
            );
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
            drop(stream);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;
}
