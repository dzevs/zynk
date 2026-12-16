use super::*;
use crate::{
    adapters::rex::link::fixture_pair,
    authority::{fixture_sender_from_key, unix_path::inspect},
    bridge::wire::{Request, Response},
    core::{
        endpoint::EndpointKey,
        message::{SendCommand, TargetResolution},
        submission::Submission,
    },
    service::Engine,
    store::writer::{OriginAdmission, OriginDraft},
};

#[derive(Clone, Copy)]
enum Schedule {
    Timely,
    LockTie,
    VerifyCrosses,
}

async fn holder_hello(schedule: Schedule) {
    let fixture = Fixture::new().await;
    Box::pin(fixture.boot()).await;
    let runtime = &fixture.runtime;
    let route =
        Box::pin(runtime.inspect_route(None, RexAdapter::deadline(), Inspection::Outbound, false))
            .await
            .unwrap();
    let path = PairPaths::from(&runtime.config).dial_listen;
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let mut path_pin = inspect(&path, unsafe { libc::geteuid() }).unwrap();
    if matches!(schedule, Schedule::VerifyCrosses) {
        path_pin.fixture_verify_cost(Duration::from_millis(2));
    }

    let (_wire_path, dial, mut peer) = fixture_pair(route.context.carrier.clone()).await;
    let target = EndpointKey {
        backend: "rex".into(),
        backend_host_id: "fixture-peer".into(),
        backend_instance_id: "peer-run".into(),
        endpoint_id: DIAL.into(),
        generation: "7:32".into(),
    };
    let selector = target.address();
    let db = fixture.temp.path().join("hello-deadline.db");
    let (writer, writer_task) = Writer::start(&db, runtime.store.clone(), "hello-deadline".into())
        .await
        .unwrap();
    let engine = Engine::new(writer, runtime.rex.clone(), Default::default());
    let source = fixture_sender_from_key(
        EndpointKey {
            backend: "rex".into(),
            backend_host_id: "fixture-local".into(),
            backend_instance_id: "local-run".into(),
            endpoint_id: LISTEN.into(),
            generation: "10:32".into(),
        },
        Some("pi"),
    );
    let id = engine.writer.epoch().issue().unwrap();
    let OriginAdmission::New(prepared) = engine
        .writer
        .prepare_origin(OriginDraft {
            source,
            input: Submission {
                command: SendCommand::ZynkSend,
                request_id: id.clone(),
                body: "owned Hello boundary".into(),
                message_type: None,
                trace: None,
                force: false,
                retry_only: false,
            },
            selector: selector.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("expected a new origin intent")
    };

    let peer_limit = Instant::now() + Duration::from_secs(20);
    let serving = tokio::spawn(async move {
        let Request::Hello(hello) = peer.read_request(peer_limit).await.unwrap() else {
            panic!("expected Hello")
        };
        peer.write_response(
            &Response::Hello(crate::bridge::wire::Hello {
                from: hello.to,
                to: hello.from,
                role: crate::bridge::wire::Role::Attached,
                carrier: hello.carrier,
            }),
            peer_limit,
        )
        .await
        .unwrap();
        let Ok(next) = peer.read_request(peer_limit).await else {
            return (0, 0);
        };
        assert!(matches!(next, Request::Resolve { .. }), "{next:?}");
        peer.write_response(
            &Response::Resolved {
                party: Box::new(target.party(None)),
                key: target,
            },
            peer_limit,
        )
        .await
        .unwrap();
        let submit = peer.read_request(peer_limit).await;
        assert!(submit.is_err() || matches!(submit, Ok(Request::Submit { .. })));
        (1, usize::from(submit.is_ok()))
    });

    let (opened, waiting) = tokio::sync::oneshot::channel();
    let held = runtime.holder.lock().await;
    let mut preparing = Box::pin(tokio::task::unconstrained(preflight(
        Instant::now() + Duration::from_secs(16),
        async |_| Ok((route, selector)),
        async |route, deadline| {
            // The native carrier is owned by this fixture. Use the full
            // Hello exchange, then the same holder lock and path verification
            // that production uses after dialing its owned forwarder.
            let exchange = OriginExchange::open(dial, route.context, None, deadline).await?;
            opened.send(deadline).unwrap();
            runtime
                .remember_hello(&route.custody, path_pin, deadline)
                .await?;
            Ok(exchange)
        },
    )));
    let hello_end = tokio::select! {
        ready = waiting => ready.unwrap(),
        result = &mut preparing => panic!("Hello did not reach the held holder: {}", result.is_ok()),
    };
    assert!(
        Instant::now() < hello_end,
        "Hello itself must finish in time"
    );
    let late = !matches!(schedule, Schedule::Timely);
    if late {
        tokio::time::pause();
        let release_at = hello_end
            - Duration::from_millis(u64::from(matches!(schedule, Schedule::VerifyCrosses)));
        tokio::time::advance(release_at.saturating_duration_since(Instant::now())).await;
        assert_eq!(Instant::now(), release_at);
    }
    drop(held);
    let route = preparing.await;
    if late {
        assert!(
            Instant::now() >= hello_end,
            "verification must reach the cutoff"
        );
        tokio::time::resume();
        let result = match route {
            Err(error) => prepared
                .refuse(TargetResolution::Unknown, error)
                .await
                .unwrap(),
            Ok(exchange) => engine
                .submit_prepared_exchange(prepared, exchange)
                .await
                .unwrap(),
        };
        let frames = serving.await.unwrap();
        assert_eq!(
            frames,
            (0, 0),
            "expired Hello sent Resolve or Submit: {result}"
        );
        assert_eq!(
            result["error"]["code"], "backend_host_unreachable",
            "{result}"
        );
        assert_eq!(result["error"]["context"]["effect"], "not_submitted");
        let mut conn = crate::store::db::open_query_readonly_at(&db).await.unwrap();
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT state, message_id FROM v4_attempts WHERE request_id=?")
                .bind(id.as_str())
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(
            row,
            ("failed".into(), None),
            "expiry sealed an origin attempt"
        );
        let effects: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(effects, 0);
        use sqlx::Connection;
        conn.close().await.unwrap();
    } else {
        drop(route.expect("timely Hello and Resolve"));
        drop(prepared);
        assert_eq!(serving.await.unwrap(), (1, 0));
    }
    drop(engine);
    writer_task.join().await.unwrap();
    drop(listener);
    fs::remove_file(path).unwrap();
    Box::pin(fixture.close()).await;
}

#[tokio::test]
async fn rrc4_holder_lock_tie_never_authorizes_resolve() {
    Box::pin(holder_hello(Schedule::LockTie)).await;
}

#[tokio::test]
async fn rrc4_holder_path_verification_crosses_hello_deadline() {
    Box::pin(holder_hello(Schedule::VerifyCrosses)).await;
}

#[tokio::test]
async fn rrc4_timely_holder_hello_allows_resolve() {
    Box::pin(holder_hello(Schedule::Timely)).await;
}
