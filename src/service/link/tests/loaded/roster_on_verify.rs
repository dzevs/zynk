use super::*;
use crate::{
    bridge::wire,
    core::{
        frame::{read_frame_async, write_frame_async, FrameError},
        header_config::HeaderConfig,
        presentation::{PanePresentation, RosterPane},
    },
    service::Engine,
};
use std::{
    future::{poll_fn, Future},
    task::Poll,
};

async fn receive(stream: &mut UnixStream) -> Result<Request, FrameError> {
    let frame = read_frame_async(stream, wire::REQUEST_LIMIT).await?;
    Ok(wire::decode(&frame, wire::REQUEST_LIMIT).unwrap())
}

async fn respond(stream: &mut UnixStream, response: Response, limit: usize) {
    write_frame_async(stream, &wire::encode(&response, limit).unwrap(), limit)
        .await
        .unwrap();
}

async fn serve_roster(socket: &BoundSocket, role: Role, owner: &str, label: &str) -> bool {
    let (mut stream, _) = socket.listener.accept().await.unwrap();
    let Request::Hello(hello) = receive(&mut stream).await.unwrap() else {
        panic!("the background roster needs a checked Hello");
    };
    assert_eq!(hello.role, other(role));
    assert_eq!(hello.carrier.owner, owner);
    respond(
        &mut stream,
        Response::Hello(Hello {
            from: hello.to,
            to: hello.from,
            role,
            carrier: hello.carrier,
        }),
        wire::REPLY_LIMIT,
    )
    .await;
    match receive(&mut stream).await {
        Ok(Request::Roster { blocks: None }) => {
            respond(
                &mut stream,
                Response::Roster(Roster {
                    panes: vec![RosterPane {
                        kind: "pi".into(),
                        pane: PanePresentation {
                            block: OTHER_DIAL.into(),
                            label: Some(label.into()),
                            suffix: Some("000003".into()),
                        },
                    }],
                    unavailable: vec![],
                }),
                wire::ROSTER_REPLY_LIMIT,
            )
            .await;
            true
        }
        Err(FrameError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => false,
        other => panic!("unexpected request after checked Hello: {other:?}"),
    }
}

fn label_is(runtime: &Runtime, host: &str, label: &str) -> bool {
    runtime.presentation(host, |view| {
        view.hint(OTHER_DIAL).and_then(|pane| pane.label.as_deref()) == Some(label)
    }) == Some(true)
}

#[tokio::test]
async fn v9_g1_holder_first_verified_hello_warms_once_without_demand() {
    if let Some(root) = std::env::var_os("ZYNK_TEST_ROSTER_FORWARD") {
        return run_holder_fixture_forward(Path::new(&root)).await;
    }
    let fixture = Fixture::new().await;
    fs::write(
        fixture.temp.path().join("roster-forward-exe"),
        std::env::current_exe()
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    fixture.boot().await;
    let runtime = &fixture.runtime;
    assert!(runtime.last_presentation_peer().is_none());
    let started = fixture
        .wait_file("fixture-hello-listening", Duration::from_secs(3))
        .await;
    let mut results = Vec::new();
    if started {
        for marker in ["first-hello", "second-hello"] {
            runtime.probe_presentation(true).await;
            if fixture.wait_file(marker, Duration::from_secs(2)).await {
                results.push(fs::read_to_string(fixture.temp.path().join(marker)).unwrap());
            }
        }
    }
    let warmed = label_is(runtime, "fixture-peer", "attached reviewer");
    fixture.close().await;
    assert!(
        started,
        "the pinned Rex child must own the fixture Unix listener"
    );
    assert_eq!(results.len(), 2, "both checked holder Hellos must complete");
    assert_eq!(
        results[0], "true",
        "the holder's first checked Hello must fetch a roster without demand"
    );
    assert_eq!(
        results[1], "false",
        "duplicate holder Hello must not fetch another roster"
    );
    assert!(warmed);
}

async fn run_holder_fixture_forward(root: &Path) {
    // The launched child owns the listener so native peer checks still use
    // the pinned child PID. On TERM it drops the exact socket before exit.
    use tokio::signal::unix::{signal, SignalKind};
    let mut stop = signal(SignalKind::terminate()).unwrap();
    let outbound = BoundSocket::bind(&root.join("hold").join(RexLinkConfig::OUTBOUND))
        .await
        .unwrap();
    fs::write(root.join("fixture-hello-listening"), b"").unwrap();
    tokio::select! {
        _ = stop.recv() => {}
        _ = async {
            for (marker, label) in [
                ("first-hello", "attached reviewer"),
                ("second-hello", "unexpected second roster"),
            ] {
                let roster = serve_roster(&outbound, Role::Attached, OWNER, label).await;
                let pending = root.join("hello-result.tmp");
                fs::write(&pending, roster.to_string()).unwrap();
                fs::rename(pending, root.join(marker)).unwrap();
            }
            std::future::pending::<()>().await;
        } => {}
    }
}

async fn announce(
    topology: &Topology,
    runtime: &Runtime,
    engine: &Engine<RexAdapter>,
    destination: &Context,
) -> Announcement {
    let deadline = RexAdapter::deadline();
    let (announcement, ()) = tokio::join!(
        async {
            let (stream, _) = runtime.accept().await.unwrap();
            let observation = runtime.observe_presentation();
            let (context, socket) = runtime.ingress(stream, deadline).await.unwrap();
            Box::pin(engine.serve_peer_observed(socket, context, deadline, Some(observation)))
                .await
                .unwrap()
        },
        async {
            let mut stream = UnixStream::connect(&topology.paths.dial_target)
                .await
                .unwrap();
            let hello = Request::Hello(Hello {
                from: scope(Role::Holder),
                to: destination.local.clone(),
                role: Role::Holder,
                carrier: destination.carrier.clone(),
            });
            let data = wire::encode(&hello, wire::REQUEST_LIMIT).unwrap();
            write_frame_async(&mut stream, &data, wire::REQUEST_LIMIT)
                .await
                .unwrap();
            let reply = read_frame_async(&mut stream, wire::REPLY_LIMIT)
                .await
                .unwrap();
            assert!(matches!(
                wire::decode(&reply, wire::REPLY_LIMIT).unwrap(),
                Response::Hello(reply) if reply.carrier == destination.carrier
            ));
        },
    );
    announcement
}

#[tokio::test]
async fn v9_g1_attached_verified_announcement_wakes_warmup_on_start_and_reconnect() {
    let topology = Topology::new();
    let holder = scope(Role::Holder);
    let (runtime, mut context) = topology.bind_attached(&holder.zynk_instance_id).await;
    let outbound = BoundSocket::bind(&topology.paths.reverse_listen)
        .await
        .unwrap();
    let (writer, actor) = Writer::start(
        &topology.root.path().join("store.db"),
        runtime.store.clone(),
        "roster-on-verify".into(),
    )
    .await
    .unwrap();
    let engine = Engine::new(writer.clone(), runtime.rex.clone(), HeaderConfig::default());
    let (stop, receiver) = watch::channel(false);
    let mut worker = Box::pin(runtime.maintain(writer.clone(), receiver));
    assert!(poll_fn(|cx| Poll::Ready(worker.as_mut().poll(cx)))
        .await
        .is_pending());
    // Writer readiness is FIFO. Poll again with its reply ready so the attached
    // worker is already waiting on its ordinary readiness cadence.
    writer.ready().await.unwrap();
    assert!(poll_fn(|cx| Poll::Ready(worker.as_mut().poll(cx)))
        .await
        .is_pending());
    assert!(runtime.last_presentation_peer().is_none());

    tokio::join!(worker.as_mut(), async {
        for (owner, label) in [
            (OWNER, "holder reviewer"),
            (NEW_OWNER, "reconnected reviewer"),
        ] {
            context.carrier.owner = owner.into();
            *topology.carrier.lock().unwrap() = Some(context.carrier.clone());
            let announcements = runtime.inspections.load(Ordering::Relaxed);
            let seen = announce(&topology, &runtime, &engine, &context).await;
            runtime.probe_presentation(false).await;
            // On reconnect, the previous announcement names the old carrier.
            assert_eq!(
                runtime.inspections.load(Ordering::Relaxed),
                announcements + 1,
                "a checked inbound Hello needs its matching announcement before reverse dial"
            );
            runtime.remember(seen);
            timeout(Duration::from_secs(2), async {
                assert!(serve_roster(&outbound, Role::Holder, owner, label).await);
                while !label_is(&runtime, &holder.host_id, label) {
                    sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect(
                "a verified announcement must wake a no-demand roster before the readiness tick",
            );
            assert_eq!(
                runtime.inspections.load(Ordering::Relaxed),
                announcements + 2
            );
        }
        runtime.remember(announce(&topology, &runtime, &engine, &context).await);
        assert!(!runtime.attached_refresh_due());
        let inspections = runtime.inspections.load(Ordering::Relaxed);
        runtime.probe_presentation(false).await;
        assert_eq!(runtime.inspections.load(Ordering::Relaxed), inspections);
        assert!(poll_fn(|cx| Poll::Ready(outbound.listener.poll_accept(cx)))
            .await
            .is_pending());
        stop.send_replace(true);
    });
    drop((worker, engine, writer));
    actor.join().await.unwrap();
}
