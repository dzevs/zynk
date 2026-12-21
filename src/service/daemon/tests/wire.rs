use super::*;
use serde_json::json;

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

pub(super) fn request(options: &ServiceOptions, method: Method) -> Request {
    Request {
        protocol: PROTOCOL.into(),
        major: MAJOR,
        instance: options.config.instance.clone(),
        namespace: options.socket.to_string_lossy().into_owned(),
        method,
    }
}
pub(super) async fn exchange(
    stream: &mut UnixStream,
    request: &impl serde::Serialize,
) -> serde_json::Value {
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
pub(super) fn submit() -> Method {
    Method::Submit(SubmitParams {
        command: SendCommand::ZynkSend,
        target: "host/rex/b".into(),
        body: "body".into(),
        message_type: None,
        trace: None,
        request_id: Some(Epoch::random().unwrap().issue().unwrap().as_str().into()),
        force: false,
    })
}

#[tokio::test]
async fn next_hint_daemon_rpc_returns_lexical_filter_guidance() {
    use crate::store::retrieval::{QueryFilters, QueryMode};

    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend, ingress).await.unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let cases = [
                (
                    QueryMode::Hybrid,
                    true,
                    false,
                    "--exact cannot be combined with --mode hybrid",
                    json!({"mode":"hybrid","exact":true}),
                    "use --mode auto or --mode fts with --exact, or drop --exact for hybrid ranking",
                ),
                (
                    QueryMode::Hybrid,
                    false,
                    true,
                    "--fts-syntax cannot be combined with --mode hybrid",
                    json!({"mode":"hybrid","fts_syntax":true}),
                    "use --mode auto or --mode fts with --fts-syntax, or drop --fts-syntax for hybrid ranking",
                ),
                (
                    QueryMode::Vector,
                    true,
                    false,
                    "--exact cannot be combined with --mode vector",
                    json!({"mode":"vector","exact":true}),
                    "use --mode auto or --mode fts with --exact, or drop --exact for vector ranking",
                ),
                (
                    QueryMode::Vector,
                    true,
                    true,
                    "--fts-syntax cannot be combined with --exact",
                    json!({"exact":true,"fts_syntax":true}),
                    "use --mode auto or --mode fts with either --exact or --fts-syntax, or drop both flags for vector ranking",
                ),
                (
                    QueryMode::Hybrid,
                    true,
                    true,
                    "--fts-syntax cannot be combined with --exact",
                    json!({"exact":true,"fts_syntax":true}),
                    "use --mode auto or --mode fts with either --exact or --fts-syntax, or drop both flags for hybrid ranking",
                ),
                (
                    QueryMode::Auto,
                    true,
                    true,
                    "--fts-syntax cannot be combined with --exact",
                    json!({"exact":true,"fts_syntax":true}),
                    "use either --exact or --fts-syntax, not both",
                ),
            ];
            let mut observed = Vec::new();
            let mut expected = Vec::new();
            let mut stream = UnixStream::connect(&options.socket).await.unwrap();
            assert_eq!(
                exchange(&mut stream, &request(&options, Method::Hello)).await["result"],
                "ok"
            );
            for (mode, exact, fts_syntax, message, context, next) in cases {
                let method = Method::Query {
                    text: "alpha".into(),
                    filters: Box::new(QueryFilters {
                        exact,
                        fts_syntax,
                        ..QueryFilters::default()
                    }),
                    mode,
                };
                let value = exchange(&mut stream, &request(&options, method)).await;
                assert_eq!(value["result"], "failed", "{value}");
                assert_eq!(value["code"], "invalid_filter", "{value}");
                assert_eq!(value["message"], message);
                observed.push((value["context"].clone(), value["next"].clone()));
                expected.push((context, json!(next)));
            }
            drop(stream);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(observed, expected);
        })
        .await;
}

#[tokio::test]
async fn h3_unknown_send_options_leave_messages_and_attempts_empty() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let ids = [
                value(&cli(&locations, &["request-id", "--json"]).await),
                value(&cli(&locations, &["request-id", "--json"]).await),
            ];
            let first = ids[0]["request_id"].as_str().unwrap();
            let second = ids[1]["request_id"].as_str().unwrap();
            assert_ne!(first, second);
            let cases = [
                ("--json", &["--request-id", first, "--json", "--", "A"][..]),
                ("--json", &["--json", "--request-id", second, "--", "B"][..]),
                ("--json", &["--trace", "T", "--json", "--", "x"][..]),
                ("--json", &["--type", "note", "--json", "--", "x"][..]),
                ("--request_id", &["--request_id", "R", "--", "A"][..]),
                ("--trace_id", &["--trace_id", "T", "--", "A"][..]),
                ("--dry_run", &["--dry_run", "A"][..]),
            ];
            let mut observed = Vec::new();
            let mut expected = Vec::new();
            for (token, leading) in cases {
                let mut args = vec!["send", "host/rex/b"];
                args.extend(leading);
                let output = cli(&locations, &args).await;
                observed.push((
                    output.code,
                    output.stdout.is_empty(),
                    output.stderr.lines().next().unwrap_or_default().to_owned(),
                ));
                expected.push((
                    2,
                    true,
                    format!("unknown send option {token}. Put -- before text that starts with -."),
                ));
            }
            let mut reader = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            let bodies: Vec<String> =
                sqlx::query_scalar("SELECT body FROM messages ORDER BY rowid")
                    .fetch_all(&mut reader)
                    .await
                    .unwrap();
            let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_attempts")
                .fetch_one(&mut reader)
                .await
                .unwrap();
            reader.close().await.unwrap();
            let resolves = backend.resolves.load(Ordering::SeqCst);
            let writes = backend.writes.lock().unwrap().len();
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();

            assert_eq!(
                (observed, bodies, attempts, resolves, writes),
                (expected, Vec::<String>::new(), 0, 0, 0)
            );
        })
        .await;
}

#[tokio::test]
async fn pane_identity_pi03_major_four_cli_is_refused_by_major_five_daemon() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            for method in [Method::Hello, submit()] {
                let mut stream = UnixStream::connect(&options.socket).await.unwrap();
                let mut old = request(&options, method);
                assert_eq!(old.major, 5);
                old.major = 4;
                let response = exchange(&mut stream, &old).await;
                let code = if matches!(old.method, Method::Hello) {
                    &response["code"]
                } else {
                    &response["error"]["code"]
                };
                assert_eq!(code, "protocol_mismatch");
                assert!(response.get("proof").is_none());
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
            task.await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test]
async fn pane_identity_pi03_major_five_cli_refuses_major_four_daemon_before_submit() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::{io::AsyncReadExt, net::UnixListener};
    let (_temp, options, locations, backend, _) = fixture();
    std::fs::create_dir_all(options.socket.parent().unwrap()).unwrap();
    std::fs::set_permissions(
        options.socket.parent().unwrap(),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let listener = UnixListener::bind(&options.socket).unwrap();
    std::fs::set_permissions(&options.socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (output, ()) = tokio::join!(
        cli(&locations, &["send", "host/rex/b", "--", "never input"]),
        async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let bytes = read_frame_async(&mut stream, MAX_REQUEST_BYTES)
                .await
                .unwrap();
            let hello: Request = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(hello.major, 5);
            assert!(matches!(hello.method, Method::Hello));
            let mut old = Response::for_exchange(
                &hello.instance,
                &hello.namespace,
                json!({"result":"ok", "command":"zynk protocol"}),
            );
            old.major = 4;
            write_frame_async(
                &mut stream,
                &encode_json(&old, MAX_REPLY_BYTES).unwrap(),
                MAX_REPLY_BYTES,
            )
            .await
            .unwrap();
            assert_eq!(
                stream.read(&mut [0; 1]).await.unwrap(),
                0,
                "incompatible daemon received a method after Hello"
            );
        }
    );
    assert_ne!(output.code, 0);
    assert_eq!(
        value(&output)["error"]["code"],
        "protocol_mismatch",
        "{output:?}"
    );
    assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
    assert!(backend.writes.lock().unwrap().is_empty());
    assert!(!options.db.exists());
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
async fn daemon_two_worlds_and_non_agent_shell_script_contracts_never_downgrade_a_failed_agent() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (temp, options, locations, backend, ingress) = fixture();
            let sentinels = [
                temp.path().join("preserved-v3-config"),
                temp.path().join("preserved-v3-db"),
                temp.path().join("preserved-v3-binary"),
            ];
            for path in &sentinels {
                std::fs::write(path, b"unchanged owned v3 byte sentinel\n").unwrap();
            }
            let hashes = || {
                sentinels
                    .iter()
                    .map(|path| {
                        crate::core::message::lowercase_hex_sha256(&std::fs::read(path).unwrap())
                    })
                    .collect::<Vec<_>>()
            };
            let before = hashes();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress.clone())
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            for code in ["caller_outside_backend", "sender_identity_unverified"] {
                *ingress.source.lock().unwrap() = Err(error(code));
                let refused = cli(&locations, &["send", "host/rex/b", "no fallback"]).await;
                assert_eq!(refused.code, 1);
                assert_eq!(value(&refused)["error"]["code"], code);
                assert!(value(&refused).get("delivery_status").is_none());
            }
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
            *ingress.source.lock().unwrap() = Ok(fixture_sender("shell", None));
            let to_v3 = cli(&locations, &["send", "wA:p1", "no cross-runtime route"]).await;
            assert_eq!(to_v3.code, 1);
            assert_eq!(value(&to_v3)["error"]["code"], "target_not_found");
            assert!(backend.writes.lock().unwrap().is_empty());
            for endpoint in ["shell", "human-script"] {
                *ingress.source.lock().unwrap() = Ok(fixture_sender(endpoint, None));
                for command in ["send", "reply"] {
                    let sent = cli(
                        &locations,
                        &[command, "host/rex/b", "sparse but proven endpoint"],
                    )
                    .await;
                    assert_eq!(sent.code, 0, "{sent:?}");
                    let sent = value(&sent);
                    assert_eq!(sent["from"]["pane"], format!("host/rex/{endpoint}"));
                    assert!(sent["from"].get("identity_tier").is_none());
                    assert!(sent["from"].get("agent").is_none());
                    assert!(sent["from"].get("agent_session").is_none());
                }
            }
            let written = backend.writes.lock().unwrap().clone();
            assert_eq!(written.len(), 4);
            for (text, endpoint) in
                written
                    .iter()
                    .zip(["shell", "shell", "human-script", "human-script"])
            {
                assert!(text.contains(&format!("from:  non-agent {endpoint}")));
            }
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(!options.socket.exists());
            assert_eq!(hashes(), before);
        })
        .await;
}

#[tokio::test]
async fn who_wire_keeps_participant_bytes_and_reports_an_empty_unavailable_list() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let expected = serde_json::to_value(vec![fixture_target("b").party().clone()]).unwrap();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let output = cli(&locations, &["who", "--json"]).await;
            let response = value(&output);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(output.code, 0);
            assert_eq!(response["participants"], expected);
            assert_eq!(response["unavailable"], json!([]));
            assert!(backend.writes.lock().unwrap().is_empty());
        })
        .await;
}

#[tokio::test]
async fn presentation_e2_who_linked_preserves_the_local_roster_with_an_explicit_unavailable_peer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let text = cli(&locations, &["who", "--linked"]).await;
            let json = cli(&locations, &["who", "--linked", "--json"]).await;
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(text.code, 0, "{text:?}");
            assert_eq!(json.code, 0, "{json:?}");
            assert!(
                text.stdout
                    .lines()
                    .any(|row| row.split_whitespace().eq(["Kind", "Pane", "Label"])),
                "{text:?}"
            );
            assert!(text.stdout.contains("Remote panes unavailable"), "{text:?}");
            let roster = value(&json);
            assert_eq!(roster["local"]["panes"][0]["host"], "host");
            assert_eq!(roster["local"]["panes"][0]["address"], "host/rex/b");
            assert_eq!(roster["remote"]["available"], false);
            assert!(backend.writes.lock().unwrap().is_empty());
        })
        .await;
}

#[tokio::test]
async fn send_wait_ipc_shutdown_returns_definite_refusal_to_a_queued_caller() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, _, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let held = daemon
                .service
                .engine
                .workers
                .clone()
                .acquire_many_owned(super::super::super::MAX_ACTIVE as u32)
                .await
                .unwrap();
            let mut waiting = daemon.service.engine.fixture_admission_waiting();
            let id = daemon.fixture_writer().epoch().issue().unwrap();
            let server = tokio::task::spawn_local(daemon.run());
            let mut client = UnixStream::connect(&options.socket).await.unwrap();
            assert_eq!(
                exchange(&mut client, &request(&options, Method::Hello)).await["result"],
                "ok"
            );
            let mut method = submit();
            if let Method::Submit(params) = &mut method {
                params.request_id = Some(id.as_str().into());
            }
            let frame = request(&options, method);
            write_frame_async(
                &mut client,
                &encode_json(&frame, MAX_REQUEST_BYTES).unwrap(),
                MAX_REQUEST_BYTES,
            )
            .await
            .unwrap();
            let mut response = Box::pin(async {
                let bytes = read_frame_async(&mut client, MAX_REPLY_BYTES).await?;
                Ok::<_, crate::core::frame::FrameError>(
                    serde_json::from_slice::<Response>(&bytes).unwrap().data,
                )
            });
            let early = tokio::select! {
                biased;
                value=&mut response=>Some(value),
                value=waiting.wait_for(|n|*n>0)=>{value.unwrap();None},
            };
            let mut stop = UnixStream::connect(&options.socket).await.unwrap();
            exchange(&mut stop, &request(&options, Method::Hello)).await;
            assert_eq!(
                exchange(&mut stop, &request(&options, Method::Stop)).await["result"],
                "ok"
            );
            let result = match early {
                Some(value) => value,
                None => tokio::time::timeout(TARGET_SLOT_LIMIT, &mut response)
                    .await
                    .unwrap(),
            };
            drop(response);
            drop(held);
            server.await.unwrap().unwrap();
            assert!(backend.writes.lock().unwrap().is_empty());
            let mut reader = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            let row: (String, Option<String>) =
                sqlx::query_as("SELECT state,error_code FROM v4_attempts WHERE request_id=?")
                    .bind(id.as_str())
                    .fetch_one(&mut reader)
                    .await
                    .unwrap();
            reader.close().await.unwrap();
            assert_eq!(row, ("failed".into(), Some("shutting_down".into())));
            let result = result.expect("an admitted unstarted caller must receive F4, not EOF");
            assert_eq!(result["error"]["code"], "shutting_down");
            assert_eq!(result["error"]["context"]["effect"], "not_submitted");
            assert_eq!(result["request_id"], id.as_str());
        })
        .await;
}
