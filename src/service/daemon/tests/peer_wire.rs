use super::*;
use crate::{
    adapters::rex::link::fixture_pair,
    bridge::{
        channel::Context,
        wire::{CarrierIds, Hello, Request, Response, Role, Scope},
        PeerMessage,
    },
};
use serde_json::Value;

fn frame() -> (Context, Hello, PeerMessage) {
    let mut copy = crate::store::writer::peer::tests::message();
    copy.destination_zynk_instance_id = Some("default".into());
    let from = Scope {
        host_id: copy.source.backend_host_id.clone(),
        rex_instance_id: copy.source.backend_instance_id.clone(),
        zynk_instance_id: copy.origin_zynk_instance_id.clone(),
    };
    let to = Scope {
        host_id: copy.target.backend_host_id.clone(),
        rex_instance_id: copy.target.backend_instance_id.clone(),
        zynk_instance_id: "default".into(),
    };
    let carrier = CarrierIds {
        session: "session:00000000-0000-0000-0000-000000000001".into(),
        dial: "block:00000000-0000-0000-0000-000000000001".into(),
        listen: "block:00000000-0000-0000-0000-000000000002".into(),
        owner: "client:00000000-0000-0000-0000-000000000001".into(),
    };
    let hello = Hello {
        from: from.clone(),
        to: to.clone(),
        role: Role::Holder,
        carrier: carrier.clone(),
    };
    (Context::fixture(to, &from, carrier), hello, copy)
}

fn submit(copy: PeerMessage) -> Request {
    Request::Submit {
        remaining_ms: 2500,
        fingerprint: copy.fingerprint().unwrap(),
        copy: Box::new(copy),
        presentation: None,
    }
}

#[tokio::test]
async fn presentation_d1_carried_label_reaches_the_destination_header() {
    use crate::{
        authority::fixture_sender_from_key,
        bridge::wire::{self, REQUEST_LIMIT},
        core::{frame::write_frame_async, header_config::HeaderField},
    };
    const SOURCE: &str = "block:00000000-0000-0000-0000-000000afe7cc";
    let (_temp, mut options, _, backend, ingress) = fixture();
    options.config.header.fields.push(HeaderField::Reply);
    let mut daemon = Daemon::open(options, backend.clone(), ingress)
        .await
        .unwrap();
    Arc::get_mut(&mut daemon.service).unwrap().engine.peer_label = Some("macmini".into());
    let (context, hello, mut copy) = frame();
    copy.source.endpoint_id = SOURCE.into();
    let source = fixture_sender_from_key(copy.source.clone(), Some("claude"));
    copy.from = source.party().clone();
    copy.source_identity = source.identity().clone();
    let resolved = ResolvedTarget::from_backend(copy.target.clone(), copy.to.clone())
        .unwrap()
        .with_catalog_address_labels(vec![]);
    *backend.resolve_override.lock().unwrap() = Some(Ok(resolved));
    let action = submit(copy);
    let mut envelope: Value =
        serde_json::from_slice(&wire::encode(&action, REQUEST_LIMIT).unwrap()).unwrap();
    envelope["data"]["params"]["presentation"] =
        serde_json::json!({"block": SOURCE, "label": "reviewer", "suffix": "afe7cc"});
    let (_streams, mut send, receive) = fixture_pair(context.carrier.clone()).await;
    let deadline = Instant::now() + TARGET_SLOT_LIMIT;
    let (served, result) = tokio::join!(
        daemon.service.engine.serve_peer(receive, context, deadline),
        async {
            send.write_request(&Request::Hello(hello), deadline)
                .await
                .unwrap();
            assert!(matches!(
                send.read_response(deadline).await.unwrap(),
                Response::Hello(_)
            ));
            write_frame_async(
                send.fixture_stream(),
                &serde_json::to_vec(&envelope).unwrap(),
                REQUEST_LIMIT,
            )
            .await
            .unwrap();
            send.read_response(deadline).await.unwrap()
        }
    );
    assert!(served.is_ok(), "{served:?}");
    assert!(
        matches!(result, Response::Outcome(ref receipt) if receipt.result["delivery_status"] == "submitted"),
        "{result:?}"
    );
    let calls = backend.writes.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].contains("from:  claude reviewer (macmini::afe7cc)"),
        "{}",
        calls[0]
    );
    assert!(
        calls[0]
            .lines()
            .next()
            .unwrap()
            .contains(" · macmini → default ─"),
        "{}",
        calls[0]
    );
    assert!(
        calls[0].contains("reply: zynk reply macmini::afe7cc"),
        "{}",
        calls[0]
    );
    assert!(calls[0].ends_with("alpha pure destination body"));
}

#[tokio::test]
async fn presentation_r3_revision_two_hello_is_refused_before_dispatch() {
    use crate::core::frame::write_frame_async;
    let (_temp, options, _, backend, ingress) = fixture();
    let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let (context, hello, _) = frame();
    let (_streams, mut old, receive) = fixture_pair(context.carrier.clone()).await;
    let deadline = Instant::now() + TARGET_SLOT_LIMIT;
    let mut envelope: Value = serde_json::from_slice(
        &crate::bridge::wire::encode(&Request::Hello(hello), crate::bridge::wire::REQUEST_LIMIT)
            .unwrap(),
    )
    .unwrap();
    envelope["revision"] = 2.into();
    let (server, response) = tokio::join!(
        daemon.service.engine.serve_peer(receive, context, deadline),
        async {
            write_frame_async(
                old.fixture_stream(),
                &serde_json::to_vec(&envelope).unwrap(),
                crate::bridge::wire::REQUEST_LIMIT,
            )
            .await
            .unwrap();
            old.read_response(deadline).await.unwrap()
        }
    );
    assert!(matches!(server, Err(error) if error.code == "protocol_mismatch"));
    assert!(
        matches!(response, Response::Refused(error) if error.code == "protocol_mismatch"
        && error.context.as_ref().unwrap()["effect"] == "not_submitted")
    );
    assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
    assert!(backend.writes.lock().unwrap().is_empty());
    let mut reader = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    assert_eq!(
        crate::store::writer::peer::tests::m3_copy_counts(&mut reader).await,
        (0, 0, 0)
    );
    reader.close().await.unwrap();
}

#[tokio::test]
async fn presentation_r3_revision_three_origin_refuses_revision_two_hello() {
    use crate::{
        bridge::channel::OriginExchange,
        core::frame::{read_frame_async, write_frame_async},
    };
    use tokio::io::AsyncReadExt;
    let (mut context, hello, _) = frame();
    context.local = hello.from.clone();
    context.peer_instance = hello.to.zynk_instance_id.clone();
    context.independently_observed_rex =
        Some((hello.to.host_id.clone(), hello.to.rex_instance_id.clone()));
    context.role = Role::Holder;
    let (_streams, dial, mut old) = fixture_pair(context.carrier.clone()).await;
    let deadline = Instant::now() + TARGET_SLOT_LIMIT;
    let (origin, ()) = tokio::join!(OriginExchange::open(dial, context, None, deadline), async {
        let bytes = read_frame_async(old.fixture_stream(), crate::bridge::wire::REQUEST_LIMIT)
            .await
            .unwrap();
        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["revision"], 3);
        assert!(matches!(
            crate::bridge::wire::decode::<Request>(&bytes, bytes.len()).unwrap(),
            Request::Hello(_)
        ));
        let reply = Response::Hello(Hello {
            from: hello.to,
            to: hello.from,
            role: Role::Attached,
            carrier: hello.carrier,
        });
        let mut envelope: Value = serde_json::from_slice(
            &crate::bridge::wire::encode(&reply, crate::bridge::wire::REPLY_LIMIT).unwrap(),
        )
        .unwrap();
        envelope["revision"] = 2.into();
        write_frame_async(
            old.fixture_stream(),
            &serde_json::to_vec(&envelope).unwrap(),
            crate::bridge::wire::REPLY_LIMIT,
        )
        .await
        .unwrap();
        // No Resolve or Submit can follow the incompatible Hello.
        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                old.fixture_stream().read(&mut [0; 1])
            )
            .await
            .expect("incompatible Hello did not close the origin socket")
            .unwrap(),
            0
        );
    });
    assert!(matches!(origin, Err(error) if error.code == "protocol_mismatch"));
}

async fn exchange(
    daemon: &Daemon<Backend, Ingress>,
    context: Context,
    hello: Hello,
    action: Request,
    resolve: bool,
) -> (
    Result<crate::bridge::channel::Announcement, SendError>,
    Response,
) {
    let (_streams, mut send, receive) = fixture_pair(context.carrier.clone()).await;
    let deadline = Instant::now() + TARGET_SLOT_LIMIT;
    tokio::join!(
        daemon.service.engine.serve_peer(receive, context, deadline),
        async {
            send.write_request(&Request::Hello(hello), deadline)
                .await
                .unwrap();
            assert!(matches!(
                send.read_response(deadline).await.unwrap(),
                Response::Hello(_)
            ));
            if resolve {
                send.write_request(
                    &Request::Resolve {
                        selector: "host/rex/b".into(),
                    },
                    deadline,
                )
                .await
                .unwrap();
                assert!(matches!(
                    send.read_response(deadline).await.unwrap(),
                    Response::Resolved { .. }
                ));
            }
            send.write_request(&action, deadline).await.unwrap();
            send.read_response(deadline).await.unwrap()
        }
    )
}

#[tokio::test]
async fn m3_g3_01_wire_refuses_contradictory_profiles_before_resolution_or_input() {
    use crate::store::writer::peer::tests::{m3_conflicting_profiles, m3_copy_counts};
    let (_temp, options, _, backend, ingress) = fixture();
    let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let (context, hello, _) = frame();
    let mut failures = Vec::new();
    for (case, mut copy) in m3_conflicting_profiles() {
        copy.destination_zynk_instance_id = Some(hello.to.zynk_instance_id.clone());
        *backend.resolve_override.lock().unwrap() = Some(Ok(ResolvedTarget::from_backend(
            copy.target.clone(),
            copy.to.clone(),
        )
        .unwrap()));
        let (server, response) =
            exchange(&daemon, context.clone(), hello.clone(), submit(copy), false).await;
        if !matches!(server, Err(error) if error.code == "peer_record_invalid")
            || !matches!(response, Response::Refused(ref error) if error.code == "peer_record_invalid"
                && error.context.as_ref().unwrap()["effect"] == "not_submitted")
        {
            failures.push(case);
        }
    }
    let mut read = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    assert_eq!(
        (
            failures,
            m3_copy_counts(&mut read).await,
            backend.resolves.load(Ordering::SeqCst),
            backend.writes.lock().unwrap().len()
        ),
        (vec![], (0, 0, 0), 0, 0),
    );
}

#[tokio::test]
async fn m3_g3_01_wire_accepts_native_rex_profiles_and_label_only_targets() {
    use crate::store::writer::peer::tests::m3_identity_profiles;
    let (_temp, options, _, backend, ingress) = fixture();
    let daemon = Daemon::open(options, backend.clone(), ingress)
        .await
        .unwrap();
    let (context, hello, _) = frame();
    for mut copy in m3_identity_profiles() {
        copy.destination_zynk_instance_id = Some(hello.to.zynk_instance_id.clone());
        let key = copy.query().unwrap();
        let from = serde_json::to_value(&copy.from).unwrap();
        let (server, response) =
            exchange(&daemon, context.clone(), hello.clone(), submit(copy), true).await;
        assert!(server.is_ok());
        assert!(
            matches!(response, Response::Outcome(receipt) if receipt.key == key
            && receipt.result["from"] == from && receipt.result["delivery_status"] == "submitted")
        );
    }
    assert_eq!(backend.writes.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn m3_g3_03_wire_reads_the_record_before_resolving_or_comparing_a_target() {
    use crate::store::writer::peer::tests::m3_copy_counts;
    let (_temp, options, _, backend, ingress) = fixture();
    let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let (context, hello, copy) = frame();
    let (server, first) = exchange(
        &daemon,
        context.clone(),
        hello.clone(),
        submit(copy.clone()),
        true,
    )
    .await;
    assert!(server.is_ok());
    let Response::Outcome(first) = first else {
        panic!("missing recorded outcome")
    };
    assert_eq!(first.result["delivery_status"], "submitted");

    *backend.resolve_override.lock().unwrap() = Some(Err(error("target_not_found")));
    let (exact_status, exact) = exchange(
        &daemon,
        context.clone(),
        hello.clone(),
        submit(copy.clone()),
        false,
    )
    .await;
    let mut changed = copy.clone();
    changed.target.generation = "other-birth".into();
    changed.to = changed.target.party(copy.to.agent.clone());
    let (_, conflict) = exchange(
        &daemon,
        context.clone(),
        hello.clone(),
        submit(changed.clone()),
        false,
    )
    .await;
    let mut collision = copy.clone();
    collision.request_id = frame().2.request_id;
    let (_, collision) = exchange(
        &daemon,
        context.clone(),
        hello.clone(),
        submit(collision),
        false,
    )
    .await;
    let mut absent = copy.clone();
    let (_, _, unrelated) = frame();
    absent.request_id = unrelated.request_id;
    absent.message_id = unrelated.message_id;
    let (_, absent) = exchange(
        &daemon,
        context.clone(),
        hello.clone(),
        submit(absent),
        false,
    )
    .await;

    // A newer successful Resolve on this stream is not a reference for the old result.
    *backend.resolve_override.lock().unwrap() =
        Some(Ok(
            ResolvedTarget::from_backend(changed.target, changed.to).unwrap()
        ));
    let (retained_status, retained) = exchange(&daemon, context, hello, submit(copy), true).await;

    let mut read = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let counts = m3_copy_counts(&mut read).await;
    assert_eq!(counts, (2, 1, 1));
    assert_eq!(backend.writes.lock().unwrap().len(), 1);
    for (status, response) in [(exact_status, exact), (retained_status, retained)] {
        assert!(status.is_ok(), "{status:?}");
        assert!(matches!(response, Response::Outcome(receipt) if
            receipt.key == first.key && receipt.result == first.result));
    }
    for response in [conflict, collision] {
        assert!(
            matches!(response, Response::Refused(ref error) if error.code == "request_conflict"
            && error.context.as_ref().unwrap() == &serde_json::json!({"effect":"not_submitted"})),
            "{response:?}"
        );
    }
    assert!(matches!(absent, Response::Refused(error) if error.code == "target_not_found"));
    assert_eq!(backend.resolves.load(Ordering::SeqCst), 3);
}

#[test]
fn m3_g2_w3_peer_import_requires_a_canonical_creation_time() {
    let (_, hello, mut copy) = frame();
    let identity = StoreIdentity {
        backend_host_id: hello.to.host_id,
        zynk_instance_id: hello.to.zynk_instance_id,
    };
    for timestamp in [
        "yesterday",
        "2026-02-31T00:00:00Z",
        "2026-12-11T00:00:00+00:00",
    ] {
        copy.created_at = timestamp.into();
        assert_eq!(
            crate::bridge::AdmittedPeer::fixture(copy.clone())
                .validate(&identity)
                .unwrap_err()
                .code,
            "peer_record_invalid"
        );
    }
    copy.created_at = "2026-12-11T00:00:00Z".into();
    assert!(crate::bridge::AdmittedPeer::fixture(copy)
        .validate(&identity)
        .is_ok());
}

#[tokio::test]
async fn m3_g2_e5_idle_resolved_stream_releases_at_the_effect_window() {
    let (_temp, options, _, backend, ingress) = fixture();
    let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let (context, hello, copy) = frame();
    let (_dir, mut send, receive) = fixture_pair(context.carrier.clone()).await;
    let deadline = Instant::now() + CALL_LIMIT;
    let service = daemon.service.clone();
    let job =
        tokio::spawn(async move { service.engine.serve_peer(receive, context, deadline).await });
    send.write_request(&Request::Hello(hello), deadline)
        .await
        .unwrap();
    assert!(matches!(
        send.read_response(deadline).await.unwrap(),
        Response::Hello(_)
    ));
    send.write_request(
        &Request::Resolve {
            selector: copy.target.address(),
        },
        deadline,
    )
    .await
    .unwrap();
    assert!(matches!(
        send.read_response(deadline).await.unwrap(),
        Response::Resolved { .. }
    ));
    tokio::time::pause();
    tokio::time::advance(TARGET_SLOT_LIMIT + std::time::Duration::from_millis(1)).await;
    tokio::time::resume();
    let closed = tokio::time::timeout(std::time::Duration::from_millis(500), job).await;
    let finished = closed.expect("idle peer still holds the stream").unwrap();
    let response = send.read_response(deadline).await;
    assert!(backend.writes.lock().unwrap().is_empty());
    let mut read = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_attempts")
        .fetch_one(&mut read)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    let Response::Refused(refusal) = response.expect("expired slot lost the definite refusal")
    else {
        panic!("expired slot returned a result other than refusal");
    };
    assert_eq!(refusal.code, "deadline_exceeded");
    assert_eq!(refusal.context.unwrap()["effect"], "not_submitted");
    assert_eq!(finished.unwrap_err().code, "deadline_exceeded");
}

#[tokio::test]
async fn m3_peer_ingress_wrong_hello_leaves_no_attempt_or_input() {
    let (_temp, options, _, backend, ingress) = fixture();
    let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let (context, mut hello, _) = frame();
    hello.to.rex_instance_id = "different-rex".into();
    let (_streams, mut send, receive) = fixture_pair(context.carrier.clone()).await;
    let deadline = Instant::now() + TARGET_SLOT_LIMIT;
    let (server, response) = tokio::join!(
        daemon.service.engine.serve_peer(receive, context, deadline),
        async {
            send.write_request(&Request::Hello(hello), deadline)
                .await
                .unwrap();
            send.read_response(deadline).await.unwrap()
        }
    );
    assert!(server.is_err());
    assert!(matches!(response, Response::Refused(e) if e.code=="protocol_mismatch"));
    assert!(backend.writes.lock().unwrap().is_empty());
    assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
    let mut conn = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_attempts")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(count, 0);
    conn.close().await.unwrap();
}

#[tokio::test]
async fn m3_last_slice_peer_refuses_bad_fingerprint_before_creating_a_copy() {
    let (_temp, options, _, backend, ingress) = fixture();
    let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let (context, hello, copy) = frame();
    let (_streams, mut send, receive) = fixture_pair(context.carrier.clone()).await;
    let deadline = Instant::now() + TARGET_SLOT_LIMIT;
    let (server, response) = tokio::join!(
        daemon.service.engine.serve_peer(receive, context, deadline),
        async {
            send.write_request(&Request::Hello(hello), deadline)
                .await
                .unwrap();
            assert!(matches!(
                send.read_response(deadline).await.unwrap(),
                Response::Hello(_)
            ));
            send.write_request(
                &Request::Resolve {
                    selector: copy.target.address(),
                },
                deadline,
            )
            .await
            .unwrap();
            assert!(matches!(
                send.read_response(deadline).await.unwrap(),
                Response::Resolved { .. }
            ));
            send.write_request(
                &Request::Submit {
                    remaining_ms: 2500,
                    fingerprint: "0".repeat(64),
                    copy: Box::new(copy),
                    presentation: None,
                },
                deadline,
            )
            .await
            .unwrap();
            send.read_response(deadline).await.unwrap()
        }
    );
    assert_eq!(server.unwrap_err().code, "peer_record_invalid");
    let Response::Refused(error) = response else {
        panic!("invalid copy did not get a refusal")
    };
    assert_eq!(error.code, "peer_record_invalid");
    assert_eq!(error.context.unwrap()["effect"], "not_submitted");
    assert!(backend.writes.lock().unwrap().is_empty());
    let mut conn = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_attempts")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(count, 0);
    conn.close().await.unwrap();
}

#[tokio::test]
async fn m3_peer_ingress_commits_one_copy_and_query_returns_the_record_without_retyping() {
    let (_temp, options, _, backend, ingress) = fixture();
    let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let (context, hello, copy) = frame();
    let key = copy.query().unwrap();

    async fn request(
        daemon: &Daemon<Backend, super::Ingress>,
        context: Context,
        hello: Hello,
        action: Request,
        resolve: bool,
    ) -> Response {
        let (_streams, mut send, receive) = fixture_pair(context.carrier.clone()).await;
        let deadline = Instant::now() + TARGET_SLOT_LIMIT;
        let (server, response) = tokio::join!(
            daemon.service.engine.serve_peer(receive, context, deadline),
            async {
                send.write_request(&Request::Hello(hello), deadline)
                    .await
                    .unwrap();
                assert!(matches!(
                    send.read_response(deadline).await.unwrap(),
                    Response::Hello(_)
                ));
                if resolve {
                    send.write_request(
                        &Request::Resolve {
                            selector: "host/rex/b".into(),
                        },
                        deadline,
                    )
                    .await
                    .unwrap();
                    assert!(matches!(
                        send.read_response(deadline).await.unwrap(),
                        Response::Resolved { .. }
                    ));
                }
                send.write_request(&action, deadline).await.unwrap();
                send.read_response(deadline).await.unwrap()
            }
        );
        server.unwrap();
        response
    }

    let first = request(
        &daemon,
        context.clone(),
        hello.clone(),
        Request::Submit {
            remaining_ms: 2500,
            fingerprint: key.fingerprint.clone(),
            copy: Box::new(copy),
            presentation: None,
        },
        true,
    )
    .await;
    let Response::Outcome(first) = first else {
        panic!("a committed copy must return an outcome")
    };
    assert_eq!(first.key, key);
    assert_eq!(
        first.result["delivery_status"], "submitted",
        "{}",
        first.result
    );
    assert_eq!(backend.writes.lock().unwrap().len(), 1);
    assert_eq!(backend.resolves.load(Ordering::SeqCst), 1);
    let explicit = request(&daemon, context, hello, Request::Query { key }, false).await;
    let Response::Outcome(explicit) = explicit else {
        panic!("stored result missing")
    };
    assert_eq!(first.key, explicit.key);
    assert_eq!(first.result, explicit.result);
    assert_eq!(backend.writes.lock().unwrap().len(), 1);
    assert_eq!(backend.resolves.load(Ordering::SeqCst), 1);
    let mut conn = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let audit: String = sqlx::query_scalar("SELECT source_json FROM v4_attempts")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    let audit: serde_json::Value = serde_json::from_str(&audit).unwrap();
    assert_eq!(audit["assertion"], "origin_host_not_remote_kernel");
    assert_eq!(
        audit["peer_channel"]["origin_rex_independently_observed"],
        false
    );
    assert_eq!(
        audit["peer_channel"]["origin_announced"]["host_id"],
        "origin-host"
    );
    assert_eq!(
        audit["peer_channel"]["local_forwarder"]["pid"],
        std::process::id()
    );
    conn.close().await.unwrap();
}
