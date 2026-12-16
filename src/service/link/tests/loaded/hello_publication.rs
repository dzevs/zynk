use super::{
    roster_on_verify::{label_is, serve_roster},
    *,
};
use crate::{
    bridge::wire::{self, CarrierIds},
    core::{
        config::{BackendConfig, RexConfig},
        frame::{read_frame_async, write_frame, write_frame_async},
    },
    service::daemon::{Daemon, ServiceOptions},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::oneshot,
    task::{JoinHandle, LocalSet},
};

struct Attached {
    topology: Topology,
    runtime: Arc<Runtime>,
    outbound: BoundSocket,
    stop: oneshot::Sender<()>,
    service: JoinHandle<Result<(), DbError>>,
}

impl Attached {
    async fn start() -> Self {
        let topology = Topology::new();
        let local = scope(Role::Attached);
        let (rex, _) = topology.adapter(Role::Attached, (Duration::ZERO, Duration::ZERO));
        let rex = Arc::new(rex);
        let options = ServiceOptions {
            socket: topology.root.path().join("service.sock"),
            db: topology.root.path().join("service.db"),
            config: Config {
                instance: local.zynk_instance_id.clone(),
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
                backend_host_id: local.host_id,
                zynk_instance_id: local.zynk_instance_id,
            },
        };
        let mut daemon = Daemon::open(options, rex.clone(), Arc::new(carrier_loss::Ingress))
            .await
            .unwrap();
        let runtime = daemon.fixture_rex_link(rex).await;
        let outbound = BoundSocket::bind(&topology.paths.reverse_listen)
            .await
            .unwrap();
        let (stop, stopped) = oneshot::channel();
        let service = tokio::task::spawn_local(daemon.run_until(async { stopped.await.unwrap() }));
        Self {
            topology,
            runtime,
            outbound,
            stop,
            service,
        }
    }

    fn carrier(&self) -> CarrierIds {
        self.topology.carrier.lock().unwrap().clone().unwrap()
    }

    async fn hello(&self, from: &Scope, carrier: &CarrierIds) -> UnixStream {
        let mut stream = UnixStream::connect(&self.topology.paths.dial_target)
            .await
            .unwrap();
        let hello = Request::Hello(Hello {
            from: from.clone(),
            to: scope(Role::Attached),
            role: Role::Holder,
            carrier: carrier.clone(),
        });
        let body = wire::encode(&hello, wire::REQUEST_LIMIT).unwrap();
        write_frame_async(&mut stream, &body, wire::REQUEST_LIMIT)
            .await
            .unwrap();
        assert!(matches!(
            response(&mut stream).await,
            Response::Hello(hello) if hello.carrier == *carrier && hello.to == *from
        ));
        stream
    }

    async fn warm(&self, peer: &Scope, carrier: &CarrierIds, label: &str, limit: Duration) {
        timeout(limit, async {
            assert!(serve_roster(&self.outbound, Role::Holder, &carrier.owner, label).await);
            while !label_is(&self.runtime, &peer.host_id, label) {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the checked Hello must feed one background roster without history demand");
        assert!(
            !self.runtime.attached_refresh_due(),
            "the roster must consume the reservation"
        );
    }

    async fn close(self) {
        self.stop.send(()).unwrap();
        self.service.await.unwrap().unwrap();
    }
}

async fn response(stream: &mut UnixStream) -> Response {
    let bytes = timeout(
        Duration::from_secs(2),
        read_frame_async(stream, wire::REPLY_LIMIT),
    )
    .await
    .unwrap()
    .unwrap();
    wire::decode(&bytes, wire::REPLY_LIMIT).unwrap()
}

fn missing_resolve() -> Vec<u8> {
    wire::encode(
        &Request::Resolve {
            selector: "absent-fixture-pane".into(),
        },
        wire::REQUEST_LIMIT,
    )
    .unwrap()
}

async fn expect_refusal(stream: &mut UnixStream) {
    let Response::Refused(error) = response(stream).await else {
        panic!("the absent fixture pane must refuse");
    };
    assert_eq!(error.code, "target_not_found");
    assert_eq!(error.context.unwrap()["effect"], "not_submitted");
}

async fn finish_hello(mut stream: UnixStream) {
    stream.shutdown().await.unwrap();
    let mut byte = [0; 1];
    assert_eq!(
        timeout(Duration::from_secs(2), stream.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn v9_g3_refused_resolve_still_warms_from_first_checked_hello() {
    LocalSet::new()
        .run_until(async {
            let fixture = Attached::start().await;
            let runtime = &fixture.runtime;
            // Hold foreground priority through the refusal to make the missed
            // immediate probe and the next maintenance tick deterministic.
            runtime.foreground.send_replace(1);
            let peer = scope(Role::Holder);
            let carrier = fixture.carrier();
            let mut stream = fixture.hello(&peer, &carrier).await;
            write_frame_async(&mut stream, &missing_resolve(), wire::REQUEST_LIMIT)
                .await
                .unwrap();
            expect_refusal(&mut stream).await;
            assert!(
                runtime.attached_refresh_due(),
                "refused Resolve lost the pending warmup"
            );
            runtime.foreground.send_replace(0);
            fixture
                .warm(
                    &peer,
                    &carrier,
                    "after refusal",
                    READINESS_INTERVAL + Duration::from_secs(2),
                )
                .await;
            fixture.close().await;
        })
        .await;
}

#[tokio::test]
async fn v9_g3_held_action_does_not_delay_first_checked_hello_warmup() {
    LocalSet::new()
        .run_until(async {
            let fixture = Attached::start().await;
            let peer = scope(Role::Holder);
            let carrier = fixture.carrier();
            let mut stream = fixture.hello(&peer, &carrier).await;
            let mut frame = Vec::new();
            write_frame(&mut frame, &missing_resolve(), wire::REQUEST_LIMIT).unwrap();
            let (held, last) = frame.split_at(frame.len() - 1);
            stream.write_all(held).await.unwrap();
            fixture
                .warm(
                    &peer,
                    &carrier,
                    "while action is held",
                    Duration::from_secs(2),
                )
                .await;
            stream.write_all(last).await.unwrap();
            expect_refusal(&mut stream).await;
            assert!(!fixture.runtime.attached_refresh_due());
            fixture.close().await;
        })
        .await;
}

#[tokio::test]
async fn v9_g3_old_action_completion_cannot_replace_new_announcement() {
    LocalSet::new()
        .run_until(async {
            let fixture = Attached::start().await;
            let runtime = &fixture.runtime;
            runtime.foreground.send_replace(1);
            let mut peer = scope(Role::Holder);
            let mut carrier = fixture.carrier();
            let old = fixture.hello(&peer, &carrier).await;

            peer.rex_instance_id = "new-holder-run".into();
            carrier.owner = NEW_OWNER.into();
            *fixture.topology.carrier.lock().unwrap() = Some(carrier.clone());
            finish_hello(fixture.hello(&peer, &carrier).await).await;
            finish_hello(old).await;
            let announced = runtime.announced.lock().unwrap().clone().unwrap();
            assert_eq!(
                announced.scope(),
                &peer,
                "old completion replaced the newer checked scope"
            );
            assert_eq!(announced.carrier(), &carrier);
            runtime.foreground.send_replace(0);
            fixture
                .warm(
                    &peer,
                    &carrier,
                    "current generation",
                    Duration::from_secs(5),
                )
                .await;
            fixture.close().await;
        })
        .await;
}

#[tokio::test]
async fn v9_g3_local_qualifier_refusal_does_not_rearm_healthy_warmup() {
    LocalSet::new()
        .run_until(async {
            let fixture = Attached::start().await;
            let runtime = &fixture.runtime;
            let peer = scope(Role::Holder);
            let carrier = fixture.carrier();
            finish_hello(fixture.hello(&peer, &carrier).await).await;
            fixture
                .warm(&peer, &carrier, "initial warmup", Duration::from_secs(2))
                .await;

            let inspections = runtime.inspections.load(Ordering::Relaxed);
            let refusal = runtime
                .prepare_outbound(
                    Qualifier::Name("unknown-link"),
                    "some-pane".into(),
                    RexAdapter::deadline(),
                )
                .await
                .err()
                .unwrap();
            assert_eq!(refusal.code, "backend_host_unregistered");
            assert_eq!(runtime.inspections.load(Ordering::Relaxed), inspections);
            let stayed_live = runtime.history_peer().is_some();
            finish_hello(fixture.hello(&peer, &carrier).await).await;
            let second = timeout(
                Duration::from_millis(250),
                serve_roster(
                    &fixture.outbound,
                    Role::Holder,
                    &carrier.owner,
                    "extra roster",
                ),
            )
            .await;
            assert!(
                stayed_live && second.is_err(),
                "local refusal rearmed warmup: live={stayed_live}, second={second:?}"
            );
            assert!(label_is(runtime, &peer.host_id, "initial warmup"));
            fixture.close().await;
        })
        .await;
}
