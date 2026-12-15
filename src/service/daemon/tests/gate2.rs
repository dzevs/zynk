use super::{
    wire::{exchange, request, submit},
    *,
};
use crate::core::{
    frame::{encode_json, read_frame_async},
    MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
};
use serde_json::{json, Value};
use tokio::net::UnixStream;

async fn recorded_request(unknown: bool, rotated: bool) {
    let (_temp, options, locations, backend, ingress) = fixture();
    backend.lose_ack.store(unknown, Ordering::SeqCst);
    let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let task = tokio::task::spawn_local(daemon.run());
    let first = value(&cli(&locations, &["send", "host/rex/b", "body"]).await);
    let request = first["request_id"].as_str().unwrap();
    let key = if rotated {
        let mut key = crate::core::endpoint::fixture_key("b");
        key.generation = "replacement-generation".into();
        Ok(ResolvedTarget::from_backend(key.clone(), key.party(Some("pi".into()))).unwrap())
    } else {
        Err(error("backend_unavailable"))
    };
    *backend.resolve_override.lock().unwrap() = Some(key);
    let second = value(
        &cli(
            &locations,
            &["send", "host/rex/b", "--request-id", request, "body"],
        )
        .await,
    );
    assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
    task.await.unwrap().unwrap();
    assert_eq!(first["result"], if unknown { "failed" } else { "ok" });
    assert_eq!(
        second["error"]["code"],
        if rotated {
            "request_conflict"
        } else {
            "backend_unavailable"
        }
    );
    assert_eq!(
        second["error"]["context"]["effect"],
        if unknown { "unknown" } else { "submitted" }
    );
    assert_eq!(second["message_id"], first["message_id"]);
    assert!(first["attempt_id"].is_string());
    assert_eq!(second["attempt_id"], first["attempt_id"]);
    assert_eq!(second["request_id"], first["request_id"]);
    assert!(second.get("proof").is_none());
    assert_eq!(backend.writes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gate2_m1_submitted_resolution_error_keeps_original_effect() {
    tokio::task::LocalSet::new()
        .run_until(recorded_request(false, false))
        .await;
}
#[tokio::test]
async fn gate2_m1_unknown_resolution_error_keeps_original_effect() {
    tokio::task::LocalSet::new()
        .run_until(recorded_request(true, false))
        .await;
}
#[tokio::test]
async fn gate2_m1_submitted_generation_conflict_keeps_original_effect() {
    tokio::task::LocalSet::new()
        .run_until(recorded_request(false, true))
        .await;
}
#[tokio::test]
async fn gate2_m1_unknown_generation_conflict_keeps_original_effect() {
    tokio::task::LocalSet::new()
        .run_until(recorded_request(true, true))
        .await;
}

#[tokio::test]
async fn gate2_m1_recorded_key_never_discloses_ids_without_same_live_source() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress.clone())
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let sent = value(&cli(&locations, &["send", "host/rex/b", "body"]).await);
            let id = sent["request_id"].as_str().unwrap();
            for source in [
                Ok(fixture_sender("different", Some("pi"))),
                Err(error("backend_unavailable")),
            ] {
                *ingress.source.lock().unwrap() = source;
                let result = value(
                    &cli(
                        &locations,
                        &["send", "host/rex/b", "--request-id", id, "body"],
                    )
                    .await,
                );
                assert_eq!(result["error"]["context"]["effect"], "unknown");
                assert!(result.get("message_id").is_none());
                assert!(result.get("attempt_id").is_none());
            }
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 1);
            assert_eq!(backend.writes.lock().unwrap().len(), 1);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test]
async fn gate2_m2_oversized_fts_query_returns_limit_frame_without_truncation() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend, ingress).await.unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            // FTS snippets include the separator between these two indexed words.
            let body = format!("needle {} omega", "+".repeat(950_000));
            for _ in 0..9 {
                let sent = cli(&locations, &["send", "host/rex/b", "--", &body]).await;
                assert_eq!(sent.code, 0, "{sent:?}");
            }
            let limit = value(&cli(&locations, &["query", "needle", "--json"]).await);
            let narrow =
                value(&cli(&locations, &["query", "needle", "--limit", "1", "--json"]).await);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert!(narrow["results"][0]["snippet"].as_str().unwrap().len() >= 950_000);
            assert_eq!(limit["code"], "reply_too_large");
            assert_eq!(limit["context"]["max_reply_bytes"], MAX_REPLY_BYTES);
            assert!(!limit["next"].as_str().unwrap().is_empty());
            assert!(limit.get("results").is_none());
        })
        .await;
}

async fn wrapper_boundary(command: &str) {
    let (_temp, options, _, backend, ingress) = fixture();
    let daemon = Daemon::open(options.clone(), backend, ingress)
        .await
        .unwrap();
    let minimal = json!({"result":"ok","command":command,"rows":[{"body":""}]});
    let wrapper = crate::core::protocol::Response {
        protocol: PROTOCOL.into(),
        major: MAJOR,
        instance: options.config.instance,
        namespace: options.socket.to_string_lossy().into_owned(),
        data: minimal.clone(),
    };
    let fixed = serde_json::to_vec(&wrapper).unwrap().len();
    for excess in [0, 1] {
        let mut data = minimal.clone();
        data["rows"][0]["body"] = "x".repeat(MAX_REPLY_BYTES - fixed + excess).into();
        assert!(serde_json::to_vec(&data).unwrap().len() < MAX_REPLY_BYTES);
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let (_, received) = tokio::join!(
            async {
                let result = daemon.service.respond(&mut server, data).await;
                drop(server);
                result
            },
            read_frame_async(&mut client, MAX_REPLY_BYTES),
        );
        let received = received.expect("wrapper overflow must return a complete limit frame");
        if excess == 0 {
            assert_eq!(received.len(), MAX_REPLY_BYTES);
        } else {
            let reply: crate::core::protocol::Response = serde_json::from_slice(&received).unwrap();
            assert_eq!(reply.data["command"], command);
            assert_eq!(reply.data["code"], "reply_too_large");
            assert_eq!(reply.data["context"]["max_reply_bytes"], MAX_REPLY_BYTES);
        }
    }
    let Daemon {
        writer_task,
        service,
        ..
    } = daemon;
    drop(service);
    writer_task.join().await.unwrap();
}

#[tokio::test]
async fn gate2_m2_thread_wrapper_boundary() {
    wrapper_boundary("zynk thread").await;
}
#[tokio::test]
async fn gate2_m2_inbox_wrapper_boundary() {
    wrapper_boundary("zynk inbox").await;
}
#[tokio::test]
async fn gate2_m2_trace_wrapper_boundary() {
    wrapper_boundary("zynk trace").await;
}

struct BrokenModel;
impl crate::store::embed::Embedder for BrokenModel {
    fn dim(&self) -> usize {
        1
    }
    fn model_id(&self) -> &str {
        "fixture-broken"
    }
    fn embed(&mut self, _: &[&str]) -> Result<Vec<Vec<f32>>, crate::store::embed::EmbedError> {
        Err(crate::store::embed::EmbedError::Provider(
            "owned fixture failure".into(),
        ))
    }
}

async fn failed_model(mode: &str) -> Value {
    let (_temp, mut options, locations, backend, ingress) = fixture();
    options.config.retrieval.embedding = crate::core::embedding::EmbeddingProvider::Fastembed;
    let mut daemon = Daemon::open(options, backend, ingress).await.unwrap();
    Arc::get_mut(&mut daemon.service).unwrap().model =
        ModelExecutor::fixture(Box::new(BrokenModel), TARGET_SLOT_LIMIT);
    let task = tokio::task::spawn_local(daemon.run());
    let sent = cli(&locations, &["send", "host/rex/b", "needle"]).await;
    assert_eq!(sent.code, 0, "{sent:?}");
    let query = value(&cli(&locations, &["query", "needle", "--mode", mode, "--json"]).await);
    assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
    task.await.unwrap().unwrap();
    query
}
#[tokio::test]
async fn gate2_m3_auto_has_lexical_results_when_the_model_fails() {
    let q = tokio::task::LocalSet::new()
        .run_until(failed_model("auto"))
        .await;
    assert_eq!(q["ranking"], "bm25");
    assert_eq!(q["count"], 1);
    assert_eq!(q["vector_index"]["ready"], false);
}
#[tokio::test]
async fn gate2_m3_hybrid_has_lexical_results_when_the_model_fails() {
    let q = tokio::task::LocalSet::new()
        .run_until(failed_model("hybrid"))
        .await;
    assert_eq!(q["ranking"], "bm25");
    assert_eq!(q["count"], 1);
    assert_eq!(q["vector_index"]["ready"], false);
}
#[tokio::test]
async fn gate2_m3_vector_names_unavailability_when_the_model_fails() {
    let q = tokio::task::LocalSet::new()
        .run_until(failed_model("vector"))
        .await;
    assert_eq!(q["code"], "vector_unavailable");
}

async fn unverified_status(overload: bool) {
    let (_temp, mut options, locations, backend, ingress) = fixture();
    if !overload {
        options.config.instance = "other".into();
        options.identity.zynk_instance_id = "other".into();
    }
    let daemon = Daemon::open(options, backend, ingress).await.unwrap();
    let held = if overload {
        Some(
            daemon
                .service
                .connections
                .clone()
                .acquire_many_owned(MAX_CONNECTIONS as u32)
                .await
                .unwrap(),
        )
    } else {
        None
    };
    let stop = daemon.service.stop.clone();
    let task = tokio::task::spawn_local(daemon.run());
    let output = cli(&locations, &["status", "--json"]).await;
    let human = cli(&locations, &["status"]).await;
    drop(held);
    stop.send_replace(true);
    task.await.unwrap().unwrap();
    let diagnostic = || {
        format!(
            "human code={} stdout={:?} stderr={:?}; JSON code={} stdout={:?} stderr={:?}",
            human.code, human.stdout, human.stderr, output.code, output.stdout, output.stderr
        )
    };
    assert_eq!(output.code, 1, "{}", diagnostic());
    let expected = if overload {
        "overloaded"
    } else {
        "protocol_mismatch"
    };
    let status = value(&output);
    assert_eq!(status["code"], expected, "{}", diagnostic());
    assert!(status.get("running").is_none(), "{}", diagnostic());
    assert_eq!(status["ready"], false, "{}", diagnostic());
    assert!(human.stdout.contains("daemon: unknown"), "{}", diagnostic());
    assert!(human.stdout.contains(expected), "{}", diagnostic());
}
#[tokio::test]
async fn gate2_m4_overload_does_not_claim_daemon_absent() {
    tokio::task::LocalSet::new()
        .run_until(unverified_status(true))
        .await;
}
#[tokio::test]
async fn gate2_m4_instance_mismatch_does_not_claim_daemon_absent() {
    tokio::task::LocalSet::new()
        .run_until(unverified_status(false))
        .await;
}

#[tokio::test]
async fn gate2_minor1_unrecorded_ipc_failure_omits_message_id() {
    let failure = failure(
        &submit(),
        DbError::new("target_not_found", "not resolved").into(),
    );
    assert_eq!(failure["error"]["context"]["effect"], "not_submitted");
    assert!(failure.get("message_id").is_none());
}

#[tokio::test]
async fn gate2_minor6_shutdown_refuses_buffered_submit_without_input() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, _, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let (mut client, server) = UnixStream::pair().unwrap();
            let service = daemon.service.clone();
            let connection = tokio::task::spawn_local(async move {
                let peer = crate::authority::UnixCaller::capture(&server);
                service.connection(server, peer).await
            });
            let issued = daemon.service.engine.writer.epoch().issue().unwrap();
            assert_eq!(
                exchange(&mut client, &request(&options, Method::Hello)).await["result"],
                "ok"
            );
            let mut method = submit();
            if let Method::Submit(params) = &mut method {
                params.request_id = Some(issued.as_str().into());
            }
            let bytes = encode_json(&request(&options, method), MAX_REQUEST_BYTES).unwrap();
            let mut frame = b"ZYN4".to_vec();
            frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            frame.extend(bytes);
            client.writable().await.unwrap();
            assert_eq!(client.try_write(&frame).unwrap(), frame.len());
            daemon.service.stop.send_replace(true);
            let reply = tokio::time::timeout(
                TARGET_SLOT_LIMIT,
                read_frame_async(&mut client, MAX_REPLY_BYTES),
            )
            .await
            .unwrap();
            connection.await.unwrap().unwrap();
            let mut reader = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            let attempts = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_attempts")
                .fetch_one(&mut reader)
                .await
                .unwrap();
            assert_eq!(attempts, 0);
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
            let Daemon {
                writer_task,
                service,
                ..
            } = daemon;
            drop(service);
            writer_task.join().await.unwrap();
            let data: crate::core::protocol::Response =
                serde_json::from_slice(&reply.expect("buffered Submit needs a refusal")).unwrap();
            assert_eq!(data.data["error"]["code"], "shutting_down");
            assert_eq!(data.data["error"]["context"]["effect"], "not_submitted");
            assert_eq!(data.data["request_id"], issued.as_str());
        })
        .await;
}

#[tokio::test]
async fn gate2_minor6_shutdown_does_not_wait_for_partial_or_idle_peer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, _, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let mut connections = Vec::new();
            for bytes in [
                b"".as_slice(),
                b"ZYN4\0".as_slice(),
                b"ZYN4\0\0\0\x20{".as_slice(),
            ] {
                let (mut client, server) = UnixStream::pair().unwrap();
                let service = daemon.service.clone();
                let task = tokio::task::spawn_local(async move {
                    let peer = crate::authority::UnixCaller::capture(&server);
                    service.connection(server, peer).await
                });
                assert_eq!(
                    exchange(&mut client, &request(&options, Method::Hello)).await["result"],
                    "ok"
                );
                client.writable().await.unwrap();
                assert_eq!(client.try_write(bytes).unwrap(), bytes.len());
                connections.push((client, task));
            }
            daemon.service.stop.send_replace(true);
            for (_client, task) in connections {
                tokio::time::timeout(TARGET_SLOT_LIMIT, task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            }
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            let Daemon {
                writer_task,
                service,
                ..
            } = daemon;
            drop(service);
            writer_task.join().await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn gate2_minor8_version_and_namespace_checks_precede_strict_methods() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let mut errors = Vec::new();
            for (major, namespace, unexpected) in [
                (65536, false, false),
                (3, false, true),
                (i64::from(crate::core::protocol::MAJOR), true, true),
                (i64::from(crate::core::protocol::MAJOR), false, true),
            ] {
                let mut client = UnixStream::connect(&options.socket).await.unwrap();
                let mut data = serde_json::to_value(request(&options, Method::Hello)).unwrap();
                data["major"] = major.into();
                if namespace {
                    data["namespace"] = "not-this-namespace".into();
                }
                data["method"] = json!({"method":"future"});
                if unexpected {
                    data["future_field"] = json!(true);
                }
                errors.push(exchange(&mut client, &data).await["code"].clone());
            }
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert_eq!(
                errors,
                [
                    "protocol_mismatch",
                    "protocol_mismatch",
                    "protocol_mismatch",
                    "invalid_request"
                ]
            );
        })
        .await;
}

async fn read_result(args: &[&str]) -> Value {
    let (_temp, options, locations, backend, ingress) = fixture();
    let daemon = Daemon::open(options, backend, ingress).await.unwrap();
    let task = tokio::task::spawn_local(daemon.run());
    let result = cli(&locations, args).await;
    assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
    task.await.unwrap().unwrap();
    assert_eq!(result.code, 0, "{result:?}");
    value(&result)
}
#[tokio::test]
async fn gate2_minor9_status_success_omits_failure_code() {
    let result = tokio::task::LocalSet::new()
        .run_until(read_result(&["status", "--json"]))
        .await;
    assert!(result.get("code").is_none());
}
#[tokio::test]
async fn gate2_minor10_request_id_json_has_its_declared_type() {
    let result = tokio::task::LocalSet::new()
        .run_until(read_result(&["request-id", "--json"]))
        .await;
    assert_eq!(result["type"], "zynk_request_id_result");
}
