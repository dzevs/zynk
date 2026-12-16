use super::*;
use crate::{
    authority::{fixture_sender_from_key, LocalIngress, UnixCaller, VerifiedSender},
    bridge::wire::{self, CarrierIds},
    core::{
        config::{BackendConfig, Config, RexConfig},
        frame::{read_frame_async, write_frame_async, FrameError},
        message::SendCommand,
        protocol::{self, Method, SubmitParams},
        MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
    },
    service::daemon::{Daemon, ServiceOptions},
};

pub(super) struct Ingress;

impl LocalIngress for Ingress {
    async fn caller(&self, _: &UnixCaller, _: &Method) -> Result<VerifiedSender, SendError> {
        let attached = scope(Role::Attached);
        Ok(fixture_sender_from_key(
            EndpointKey {
                backend_host_id: attached.host_id,
                backend_instance_id: attached.rex_instance_id,
                backend: "rex".into(),
                endpoint_id: DIAL.into(),
                generation: "7:32".into(),
            },
            Some("pi"),
        ))
    }
}

async fn call(options: &ServiceOptions, method: Method) -> serde_json::Value {
    let mut client = UnixStream::connect(&options.socket).await.unwrap();
    for method in [Method::Hello, method] {
        let request = protocol::Request {
            protocol: protocol::PROTOCOL.into(),
            major: protocol::MAJOR,
            instance: options.config.instance.clone(),
            namespace: options.socket.to_string_lossy().into_owned(),
            method,
        };
        let encoded = serde_json::to_vec(&request).unwrap();
        write_frame_async(&mut client, &encoded, MAX_REQUEST_BYTES)
            .await
            .unwrap();
        let body = read_frame_async(&mut client, MAX_REPLY_BYTES)
            .await
            .unwrap();
        let response: protocol::Response = serde_json::from_slice(&body).unwrap();
        if !matches!(request.method, Method::Hello) {
            return response.data;
        }
        assert_eq!(response.data["result"], "ok");
    }
    unreachable!()
}

async fn hello(
    topology: &Topology,
    carrier: CarrierIds,
    options: &ServiceOptions,
) -> serde_json::Value {
    let mut inbound = UnixStream::connect(&topology.paths.dial_target)
        .await
        .unwrap();
    let request = Request::Hello(Hello {
        from: scope(Role::Holder),
        to: scope(Role::Attached),
        role: Role::Holder,
        carrier: carrier.clone(),
    });
    write_frame_async(
        &mut inbound,
        &wire::encode(&request, wire::REQUEST_LIMIT).unwrap(),
        wire::REQUEST_LIMIT,
    )
    .await
    .unwrap();
    let body = read_frame_async(&mut inbound, wire::REPLY_LIMIT)
        .await
        .unwrap();
    let Response::Hello(reply) = wire::decode(&body, wire::REPLY_LIMIT).unwrap() else {
        panic!("attached daemon must answer a fresh checked Hello");
    };
    assert_eq!(reply.carrier, carrier);
    drop(inbound);
    timeout(Duration::from_secs(4), async {
        loop {
            let status = call(options, Method::Status).await;
            if status["rex_links"][0]["available"] == true {
                return status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

async fn attached_recovery() {
    let topology = Topology::new();
    let (rex, _) = topology.adapter(Role::Attached, (Duration::ZERO, Duration::ZERO));
    let rex = Arc::new(rex);
    let attached = scope(Role::Attached);
    let options = ServiceOptions {
        socket: topology.root.path().join("service.sock"),
        db: topology.root.path().join("service.db"),
        config: Config {
            instance: attached.zynk_instance_id.clone(),
            backend: BackendConfig {
                rex: Some(RexConfig {
                    link: Some(RexLinkConfig {
                        role: RexLinkRole::Attached,
                        label: None,
                        peer_instance: scope(Role::Holder).zynk_instance_id,
                        holder_dir: topology.paths.reverse_target.parent().unwrap().into(),
                        attached_dir: topology.paths.dial_target.parent().unwrap().into(),
                    }),
                }),
                ..BackendConfig::default()
            },
            ..Config::default()
        },
        identity: StoreIdentity {
            backend_host_id: attached.host_id,
            zynk_instance_id: attached.zynk_instance_id,
        },
    };
    let mut daemon = Daemon::open(options.clone(), rex.clone(), Arc::new(Ingress))
        .await
        .unwrap();
    daemon
        .fixture_display_peer(rex, &scope(Role::Holder).host_id)
        .await;
    let writer = daemon.fixture_writer();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let service = tokio::task::spawn_local(daemon.run_until(async { stopped.await.unwrap() }));

    // A checked native stream from the owned in-process forwarder. The
    // fixture holder answers checked Hello and full roster, and records
    // remain forbidden on this readiness stream.
    let outbound = BoundSocket::bind(&topology.paths.reverse_listen)
        .await
        .unwrap();
    let peer = tokio::task::spawn_local(async move {
        loop {
            let (mut stream, _) = outbound.listener.accept().await.unwrap();
            let body = match read_frame_async(&mut stream, wire::REQUEST_LIMIT).await {
                Ok(body) => body,
                Err(FrameError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                    continue;
                }
                Err(error) => panic!("unexpected frame error: {error:?}"),
            };
            let Request::Hello(hello) = wire::decode(&body, wire::REQUEST_LIMIT).unwrap() else {
                panic!("a probe cannot dispatch a record");
            };
            let reply = Response::Hello(Hello {
                from: hello.to,
                to: hello.from,
                role: Role::Holder,
                carrier: hello.carrier,
            });
            write_frame_async(
                &mut stream,
                &wire::encode(&reply, wire::REPLY_LIMIT).unwrap(),
                wire::REPLY_LIMIT,
            )
            .await
            .unwrap();
            match read_frame_async(&mut stream, wire::REQUEST_LIMIT).await {
                Ok(body) => {
                    assert!(
                        matches!(
                            wire::decode(&body, wire::REQUEST_LIMIT).unwrap(),
                            Request::Roster { blocks: None }
                        ),
                        "refused sends cannot be replayed after Hello"
                    );
                    let reply = Response::Roster(Roster::default());
                    write_frame_async(
                        &mut stream,
                        &wire::encode(&reply, wire::ROSTER_REPLY_LIMIT).unwrap(),
                        wire::ROSTER_REPLY_LIMIT,
                    )
                    .await
                    .unwrap();
                    assert!(matches!(
                        read_frame_async(&mut stream, wire::REQUEST_LIMIT).await,
                        Err(FrameError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof
                    ));
                }
                Err(FrameError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                }
                Err(error) => panic!("unexpected frame error: {error:?}"),
            }
        }
    });

    let old = topology.carrier.lock().unwrap().clone().unwrap();
    let before = hello(&topology, old, &options).await;
    assert_eq!(before["rex_links"][0]["session_id"], SESSION);
    let new = CarrierIds {
        session: NEW_SESSION.into(),
        dial: OTHER_DIAL.into(),
        listen: "block:00000000-0000-0000-0000-000000000004".into(),
        owner: NEW_OWNER.into(),
    };
    for (carrier, code) in [
        (None, "backend_host_unregistered"),
        (Some(new.clone()), "backend_host_unreachable"),
    ] {
        *topology.carrier.lock().unwrap() = carrier;
        let status = call(&options, Method::Status).await;
        assert_eq!(status["request_epoch"], before["request_epoch"]);
        assert_eq!(status["rex_links"][0]["available"], false);
        let refused = call(
            &options,
            Method::Submit(SubmitParams {
                command: SendCommand::ZynkSend,
                target: format!("{}/rex/{DIAL}", scope(Role::Holder).host_id),
                body: "owned carrier-loss refusal".into(),
                request_id: Some(writer.epoch().issue().unwrap().as_str().into()),
                message_type: None,
                trace: None,
                force: false,
            }),
        )
        .await;
        assert_eq!(refused["error"]["code"], code, "{refused}");
        assert_eq!(
            refused["error"]["context"]["effect"], "not_submitted",
            "{refused}"
        );
        assert!(refused.get("delivery_status").is_none(), "{refused}");
    }
    let after = hello(&topology, new, &options).await;
    assert_eq!(after["request_epoch"], before["request_epoch"]);
    assert_eq!(after["rex_links"][0]["session_id"], NEW_SESSION);
    let mut db = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM messages), (SELECT count(*) FROM v4_origin_intents),
                (SELECT count(*) FROM v4_attempts), (SELECT count(*) FROM v4_attempts WHERE state = 'failed')",
    )
    .fetch_one(&mut db)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 2, 2));
    drop(db);
    drop(writer);
    stop.send(()).unwrap();
    service.await.unwrap().unwrap();
    peer.abort();
    assert!(peer.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn carrier_loss_same_attached_service_recovers_only_after_new_hello() {
    tokio::task::LocalSet::new()
        .run_until(attached_recovery())
        .await;
}
