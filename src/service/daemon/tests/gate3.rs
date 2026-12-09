use super::{
    wire::{exchange, request, submit},
    *,
};
use crate::core::{
    frame::{encode_json, read_frame_async, write_frame_async},
    protocol::Response,
    MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
};
use serde_json::json;

#[tokio::test]
async fn gate3_09_history_and_reply_parent_survive_socket_relocation_not_identity_change() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (temp, mut options, mut locations, backend, ingress) = fixture();
            let old_namespace = options.socket.clone();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress.clone())
                .await
                .unwrap();
            let first_task = tokio::task::spawn_local(daemon.run());
            let sent = value(
                &cli(
                    &locations,
                    &[
                        "send",
                        "host/rex/b",
                        "--trace",
                        "coherent-thread",
                        "original",
                    ],
                )
                .await,
            );
            let message_id = sent["message_id"].as_str().unwrap();
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            first_task.await.unwrap().unwrap();
            options.socket = temp.path().join("run/moved.sock");
            locations.socket = Ok(options.socket.clone());
            *ingress.source.lock().unwrap() = Ok(fixture_sender("b", Some("pi"), Some("B-S")));
            *backend.resolve_override.lock().unwrap() = Some(Ok(fixture_target("a")));
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress.clone())
                .await
                .unwrap();
            let second_task = tokio::task::spawn_local(daemon.run());
            let inbox = value(&cli(&locations, &["inbox", "--json"]).await);
            let thread = value(&cli(&locations, &["thread", message_id, "--json"]).await);
            let trace = value(&cli(&locations, &["trace", "coherent-thread", "--json"]).await);
            let replied = value(
                &cli(
                    &locations,
                    &["reply", "host/rex/a", "--trace", "inherit", "response"],
                )
                .await,
            );
            let fresh = "rotated-root";
            let mut key = crate::core::endpoint::fixture_key("b");
            key.generation = fresh.into();
            *ingress.source.lock().unwrap() = Ok(crate::authority::fixture_sender_from_key(
                key,
                Some("pi"),
                Some("B-S"),
            ));
            let other_root = value(&cli(&locations, &["inbox", "--json"]).await);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            second_task.await.unwrap().unwrap();
            let mut read = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            let parent: Option<String> =
                sqlx::query_scalar("SELECT derived_parent_id FROM messages WHERE id=?")
                    .bind(replied["message_id"].as_str().unwrap())
                    .fetch_one(&mut read)
                    .await
                    .unwrap();
            let original_provenance: String =
                sqlx::query_scalar("SELECT socket_namespace FROM messages WHERE id=?")
                    .bind(message_id)
                    .fetch_one(&mut read)
                    .await
                    .unwrap();
            read.close().await.unwrap();
            assert_eq!(inbox["count"], 1);
            assert_eq!(thread["count"], 1);
            assert_eq!(trace["count"], 1);
            assert_eq!(
                other_root["count"], 0,
                "a new root must not inherit endpoint history"
            );
            assert_eq!(parent.as_deref(), Some(message_id));
            assert_eq!(replied["conversation_id"], sent["conversation_id"]);
            assert_eq!(
                std::path::Path::new(&original_provenance),
                old_namespace.as_path()
            );
            options.config.instance = "separate".into();
            options.identity.zynk_instance_id = "separate".into();
            match Daemon::open(options, backend, ingress).await {
                Err(error) => assert_eq!(error.code, "db_identity_mismatch"),
                Ok(_) => panic!("a distinct instance must not claim the store"),
            }
        })
        .await;
}

#[tokio::test]
async fn gate3_04_nonreading_admitted_clients_release_all_permits_after_reply_deadline() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            backend
                .topology_bytes
                .store(2 * 1024 * 1024, Ordering::SeqCst);
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let capacity = daemon.service.connections.clone();
            let stopper = daemon.service.stop.clone();
            let task = tokio::task::spawn_local(daemon.run());
            let mut stalled = Vec::new();
            for _ in 0..MAX_CONNECTIONS {
                let mut stream = UnixStream::connect(&options.socket).await.unwrap();
                assert_eq!(
                    exchange(&mut stream, &request(&options, Method::Hello)).await["result"],
                    "ok"
                );
                stalled.push(stream);
            }
            let read = encode_json(&request(&options, Method::Who), MAX_REQUEST_BYTES).unwrap();
            for stream in &mut stalled {
                write_frame_async(stream, &read, MAX_REQUEST_BYTES)
                    .await
                    .unwrap();
            }
            tokio::time::timeout(
                CALL_LIMIT,
                backend.topology_calls.acquire_many(MAX_CONNECTIONS as u32),
            )
            .await
            .unwrap()
            .unwrap()
            .forget();
            assert_eq!(capacity.available_permits(), 0);
            tokio::time::pause();
            tokio::time::advance(CALL_LIMIT).await;
            tokio::time::resume();
            let drained = tokio::time::timeout(
                TARGET_SLOT_LIMIT,
                capacity.clone().acquire_many_owned(MAX_CONNECTIONS as u32),
            )
            .await;
            let all_released = drained.is_ok();
            drop(drained);
            let while_stalled = cli(&locations, &["status", "--json"]).await;
            drop(stalled);
            stopper.send_replace(true);
            task.await.unwrap().unwrap();
            assert!(
                all_released,
                "listeners must reclaim every reply permit without client cooperation"
            );
            assert_eq!(while_stalled.code, 0, "{while_stalled:?}");
            assert_eq!(value(&while_stalled)["ready"], true);
        })
        .await;
}

#[tokio::test]
async fn g3d_d_n03_stop_releases_an_admitted_stalled_write_before_call_deadline() {
    use tokio::io::AsyncReadExt;

    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, _, backend, ingress) = fixture();
            const PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
            backend
                .topology_bytes
                .store(PAYLOAD_BYTES, Ordering::SeqCst);
            let daemon = Daemon::open(options.clone(), backend, ingress)
                .await
                .unwrap();
            let capacity = daemon.service.connections.clone();
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let mut task = tokio::task::spawn_local(daemon.run_until(async {
                let _ = stopped.await;
            }));
            let mut stream = UnixStream::connect(&options.socket).await.unwrap();
            assert_eq!(
                exchange(&mut stream, &request(&options, Method::Hello)).await["result"],
                "ok"
            );
            let sent = Instant::now();
            let read = encode_json(&request(&options, Method::Who), MAX_REQUEST_BYTES).unwrap();
            write_frame_async(&mut stream, &read, MAX_REQUEST_BYTES)
                .await
                .unwrap();
            // Synchronize on the reply prefix, not a sleep or arrival at the handler.
            // Leave the large body unread until after stop and permit return.
            let mut header = [0u8; 8];
            tokio::time::timeout(TARGET_SLOT_LIMIT, stream.read_exact(&mut header))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&header[..4], b"ZYN4");
            assert!(u32::from_be_bytes(header[4..].try_into().unwrap()) as usize > PAYLOAD_BYTES);
            assert_eq!(capacity.available_permits(), MAX_CONNECTIONS - 1);

            let signalled = Instant::now();
            assert!(signalled + TARGET_SLOT_LIMIT < sent + CALL_LIMIT);
            stop.send(()).unwrap();
            // The fallback connection abort runs at TARGET_SLOT_LIMIT, so it cannot
            // satisfy this earlier permit check when the reply ignores shutdown.
            let permits = timeout_at(
                signalled + std::time::Duration::from_secs(2),
                capacity.clone().acquire_many_owned(MAX_CONNECTIONS as u32),
            )
            .await;
            let prompt = permits.is_ok();
            drop(permits);
            let exit = if prompt {
                timeout_at(signalled + TARGET_SLOT_LIMIT, &mut task)
                    .await
                    .ok()
            } else {
                None
            };
            drop(stream);
            let bounded = exit.is_some();
            if let Some(exit) = exit {
                exit.unwrap().unwrap();
            } else {
                tokio::time::timeout(TARGET_SLOT_LIMIT, task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            }
            assert!(
                prompt,
                "stop must cancel an admitted reply before the fallback abort"
            );
            assert!(
                bounded,
                "daemon must exit within the shutdown bound with the client still open"
            );
            assert!(!options.socket.exists());
        })
        .await;
}

#[tokio::test]
async fn gate3_05_full_wrapper_overflow_preserves_known_no_input_and_original_code() {
    let (_temp, options, _, backend, ingress) = fixture();
    let daemon = Daemon::open(options.clone(), backend, ingress)
        .await
        .unwrap();
    let request_id = daemon.service.engine.writer.epoch().issue().unwrap();
    let mut data = json!({"result":"failed","command":"zynk send","request_id":request_id.as_str(),
        "attempt_id":"attempt_fixture","message_id":"msg_fixture","from":{},"to":{},"target_resolution":"resolved",
        "error":{"code":"agent_blocked","message":"","context":{"effect":"not_submitted"}},
        "next":"retry after the dialog closes"});
    let fixed = serde_json::to_vec(&Response {
        protocol: PROTOCOL.into(),
        major: MAJOR,
        instance: options.config.instance,
        namespace: options.socket.to_string_lossy().into_owned(),
        data: data.clone(),
    })
    .unwrap()
    .len();
    for extra in [0, 1] {
        data["error"]["message"] = "x".repeat(MAX_REPLY_BYTES - fixed + extra).into();
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let (write, recv) = tokio::join!(
            daemon.service.respond(&mut server, data.clone()),
            read_frame_async(&mut client, MAX_REPLY_BYTES)
        );
        write.unwrap();
        let bytes = recv.unwrap();
        let response = serde_json::from_slice::<Response>(&bytes).unwrap().data;
        if extra == 0 {
            assert_eq!(bytes.len(), MAX_REPLY_BYTES);
        } else {
            assert!(bytes.len() < 4096, "limit reply should be a small frame");
        }
        assert_eq!(response["error"]["code"], "agent_blocked");
        assert_eq!(response["error"]["context"]["effect"], "not_submitted");
        assert_eq!(response["request_id"], request_id.as_str());
        assert_eq!(response["message_id"], "msg_fixture");
        assert_eq!(response["attempt_id"], "attempt_fixture");
    }
    let Daemon {
        writer_task,
        service,
        ..
    } = daemon;
    drop(service);
    writer_task.join().await.unwrap();
}

async fn unresolved(code: &'static str, resolution: &str) {
    let (_temp, options, locations, backend, ingress) = fixture();
    *backend.resolve_override.lock().unwrap() = Some(Err(error(code)));
    let daemon = Daemon::open(options.clone(), backend.clone(), ingress.clone())
        .await
        .unwrap();
    let task = tokio::task::spawn_local(daemon.run());
    let first = value(&cli(&locations, &["send", "host/rex/b", "body"]).await);
    let id = first["request_id"].as_str().unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let row = sqlx::query_as::<_, (String, String, String, bool, bool)>("SELECT id,state,error_code,message_id IS NULL,target_anchor_id IS NULL FROM v4_attempts WHERE request_id=?")
        .bind(id).fetch_optional(&mut reader).await.unwrap();
    reader.close().await.unwrap();
    assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
    task.await.unwrap().unwrap();
    *backend.resolve_override.lock().unwrap() = None;
    let restarted = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let task = tokio::task::spawn_local(restarted.run());
    let replay = value(
        &cli(
            &locations,
            &["send", "host/rex/b", "--request-id", id, "body"],
        )
        .await,
    );
    let changed = value(
        &cli(
            &locations,
            &["send", "host/rex/b", "--request-id", id, "changed"],
        )
        .await,
    );
    let reconciled = value(&cli(&locations, &["send", "--retry-request", id]).await);
    assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
    task.await.unwrap().unwrap();
    let (attempt, state, stored_code, no_msg, no_target) =
        row.expect("resolution refusal must be committed as an attempt");
    assert_eq!(state, "failed");
    assert_eq!(stored_code, code);
    assert!(no_msg && no_target);
    assert_eq!(first["target_resolution"], resolution);
    assert_eq!(first["attempt_id"], attempt);
    assert!(first.get("message_id").is_none());
    assert_eq!(replay, first);
    assert_eq!(reconciled, first);
    assert_eq!(changed["error"]["code"], "request_conflict");
    assert_eq!(backend.resolves.load(Ordering::SeqCst), 1);
    assert!(backend.writes.lock().unwrap().is_empty());
    let mut reader = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_,i64>("SELECT (SELECT count(*) FROM messages)+(SELECT count(*) FROM conversation_participants)+(SELECT count(*) FROM delivery_events)")
            .fetch_one(&mut reader).await.unwrap(), 0,
    );
}

#[tokio::test]
async fn gate3_06_not_found_is_a_terminal_attempt_across_restart() {
    tokio::task::LocalSet::new()
        .run_until(unresolved("target_not_found", "not_found"))
        .await;
}
#[tokio::test]
async fn gate3_06_ambiguous_is_a_terminal_attempt_across_restart() {
    tokio::task::LocalSet::new()
        .run_until(unresolved("target_ambiguous", "ambiguous"))
        .await;
}
#[tokio::test]
async fn gate3_n01_wire_resolution_names_both_known_failures_and_unknown() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let mut stream = UnixStream::connect(&options.socket).await.unwrap();
            assert_eq!(
                exchange(&mut stream, &request(&options, Method::Hello)).await["result"],
                "ok"
            );
            let mut resolution = Vec::new();
            for code in [
                "target_not_found",
                "target_ambiguous",
                "backend_unavailable",
            ] {
                *backend.resolve_override.lock().unwrap() = Some(Err(error(code)));
                let id = exchange(&mut stream, &request(&options, Method::IssueId)).await
                    ["request_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let mut method = submit();
                if let Method::Submit(params) = &mut method {
                    params.request_id = Some(id);
                }
                let result = exchange(&mut stream, &request(&options, method)).await;
                assert_eq!(result["error"]["code"], code);
                resolution.push(result["target_resolution"].clone());
            }
            drop(stream);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(resolution, ["not_found", "ambiguous", "unknown"]);
            assert!(backend.writes.lock().unwrap().is_empty());
        })
        .await;
}
