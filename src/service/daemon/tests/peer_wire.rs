use super::*;
use crate::{
    adapters::rex::link::fixture_pair,
    bridge::{
        channel::Context,
        wire::{CarrierIds, Hello, Request, Response, Role, Scope},
        PeerMessage,
    },
};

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
