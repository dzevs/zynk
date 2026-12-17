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
    io::Write,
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

pub(super) async fn serve_roster(
    socket: &BoundSocket,
    role: Role,
    owner: &str,
    label: &str,
) -> bool {
    let (stream, _) = socket.listener.accept().await.unwrap();
    serve_roster_stream(stream, role, owner, label).await
}

async fn serve_roster_stream(mut stream: UnixStream, role: Role, owner: &str, label: &str) -> bool {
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

pub(super) fn label_is(runtime: &Runtime, host: &str, label: &str) -> bool {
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
            runtime.probe_presentation(true, false).await;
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
                ("third-hello", "restored peer"),
            ] {
                let mut socket = loop {
                    let (mut socket, _) = outbound.listener.accept().await.unwrap();
                    if !root.join("refuse-hello").exists() {
                        break socket;
                    }
                    assert!(matches!(receive(&mut socket).await.unwrap(), Request::Hello(_)));
                    respond(
                        &mut socket,
                        Response::Refused(unreachable_link("fixture peer refused Hello")),
                        wire::REPLY_LIMIT,
                    )
                    .await;
                    let mut log = fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(root.join("hello-refusals"))
                        .unwrap();
                    writeln!(log, "refused").unwrap();
                };
                let changed = root.join("restarted-rex").exists();
                if marker == "second-hello" && changed {
                    let Request::Hello(old) = receive(&mut socket).await.unwrap() else {
                        panic!("the old binding must open with Hello");
                    };
                    assert_eq!(old.carrier.owner, OWNER);
                    assert_eq!(old.to.rex_instance_id, "peer-run");
                    let refusal = SendError {
                        code: "protocol_mismatch".into(),
                        message: "fixture peer scope changed".into(),
                        context: None,
                    };
                    respond(&mut socket, Response::Refused(refusal), wire::REPLY_LIMIT).await;
                    fs::write(root.join(marker), "refused").unwrap();
                    continue;
                }
                let owner = if changed { NEW_OWNER } else { OWNER };
                let roster = serve_roster_stream(socket, Role::Attached, owner, label).await;
                let pending = root.join("hello-result.tmp");
                fs::write(&pending, roster.to_string()).unwrap();
                fs::rename(pending, root.join(marker)).unwrap();
            }
            std::future::pending::<()>().await;
        } => {}
    }
}

#[tokio::test]
async fn idle_link_does_not_read_rex_on_child_ticks() {
    let fixture = Fixture::new().await;
    let (worker, stop, actor) = start_idle_holder(&fixture).await;
    fs::remove_file(fixture.temp.path().join("registry-seen")).unwrap();
    let readback = fixture
        .wait_file(
            "registry-seen",
            READINESS_INTERVAL + Duration::from_millis(750),
        )
        .await;
    stop.send_replace(true);
    worker.await.unwrap();
    fixture.close().await;
    actor.join().await.unwrap();
    assert!(!readback, "the idle child tick ran a full Rex readback");
}

async fn elapse_idle(seconds: u64) {
    // Keep native fixture I/O on real time. Only jump the idle scheduling clock.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn idle_link_minute_pulse_uses_only_the_pinned_forward() {
    let fixture = Fixture::new().await;
    let (worker, stop, actor) = start_idle_holder(&fixture).await;
    let marker = fixture.temp.path().join("registry-seen");
    fs::remove_file(&marker).unwrap();
    elapse_idle(61).await;
    let hello = fixture
        .wait_file("second-hello", Duration::from_secs(2))
        .await;
    let reopened = marker.exists();
    let roster = fs::read_to_string(fixture.temp.path().join("second-hello")).ok();
    stop.send_replace(true);
    worker.await.unwrap();
    fixture.close().await;
    actor.join().await.unwrap();
    assert!(hello);
    assert!(!reopened, "the pulse ran a fresh Rex readback");
    assert_eq!(
        roster.as_deref(),
        Some("false"),
        "the pulse requested a roster"
    );
}

#[tokio::test]
async fn idle_link_missed_event_failed_pulse_checks_the_new_binding() {
    let fixture = Fixture::new().await;
    let (worker, stop, actor) = start_idle_holder(&fixture).await;
    fs::remove_file(fixture.temp.path().join("registry-seen")).unwrap();
    fixture.mark("restarted-rex");
    elapse_idle(61).await;
    let fresh = fixture
        .wait_file("third-hello", Duration::from_secs(4))
        .await;
    let reopened = fixture.temp.path().join("registry-seen").exists();
    let old_result = fs::read_to_string(fixture.temp.path().join("second-hello")).ok();
    let roster = fs::read_to_string(fixture.temp.path().join("third-hello")).ok();
    stop.send_replace(true);
    worker.await.unwrap();
    fixture.close().await;
    actor.join().await.unwrap();
    assert_eq!(old_result.as_deref(), Some("refused"));
    assert!(
        fresh && reopened,
        "the failed pulse did not check the new scope"
    );
    assert_eq!(roster.as_deref(), Some("true"));
}

#[tokio::test]
async fn idle_link_five_minute_audit_runs_a_full_readback() {
    let fixture = Fixture::new().await;
    let (worker, stop, actor) = start_idle_holder(&fixture).await;
    fs::remove_file(fixture.temp.path().join("registry-seen")).unwrap();
    elapse_idle(301).await;
    let readback = fixture
        .wait_file("registry-seen", Duration::from_secs(2))
        .await;
    let verified = fixture
        .wait_file("second-hello", Duration::from_secs(4))
        .await;
    stop.send_replace(true);
    worker.await.unwrap();
    fixture.close().await;
    actor.join().await.unwrap();
    assert!(
        readback && verified,
        "the audit needs Rex reads and a checked Hello"
    );
}

#[tokio::test]
async fn idle_link_rechecks_on_exact_carrier_event_before_child_tick() {
    let fixture = Fixture::new().await;
    let mut pipe = event_pipe(&fixture);
    let (worker, stop, actor) = start_idle_holder(&fixture).await;
    let event = |block| {
        json!({
            "type":"session_event",
            "payload":{
                "session_id": SESSION,
                "event":{"type":"block_owner_changed","payload":{"block_id":block}}
            }
        })
    };
    fs::remove_file(fixture.temp.path().join("registry-seen")).unwrap();
    writeln!(pipe, "{}", event(OTHER_DIAL)).unwrap();
    let unrelated = fixture
        .wait_file("registry-seen", Duration::from_millis(150))
        .await;
    writeln!(pipe, "{}", event(DIAL)).unwrap();
    let exact = fixture
        .wait_file("registry-seen", Duration::from_secs(1))
        .await;
    stop.send_replace(true);
    worker.await.unwrap();
    fixture.close().await;
    actor.join().await.unwrap();
    assert!(!unrelated, "an unrelated block woke the Rex readback");
    assert!(exact, "the exact carrier event did not wake a Rex readback");
}

#[tokio::test]
async fn idle_link_peer_outage_backs_off_but_events_and_foreground_check_immediately() {
    let fixture = Fixture::new().await;
    let mut pipe = event_pipe(&fixture);
    let (worker, stop, actor) = start_idle_holder(&fixture).await;
    let root = fixture.temp.path();
    let marker = root.join("registry-seen");
    let pid = fixture.pid();

    fixture.mark("refuse-hello");
    elapse_idle(61).await;
    wait_for_refusals(root, 2).await; // The pulse and its immediate full check.
    elapse_idle(4).await;
    wait_for_refusals(root, 3).await; // The first retry follows a three-second backoff.
    fs::remove_file(&marker).unwrap();
    elapse_idle(4).await;
    let early = fixture
        .wait_file("registry-seen", Duration::from_millis(500))
        .await;

    // The next backoff is six seconds. A carrier event still wakes a
    // fresh readback during that wait.
    let event = json!({
        "type":"session_event",
        "payload":{"session_id":SESSION,
            "event":{"type":"block_owner_changed","payload":{"block_id":DIAL}}}
    });
    writeln!(pipe, "{event}").unwrap();
    let event_readback = fixture
        .wait_file("registry-seen", Duration::from_millis(500))
        .await;
    wait_for_refusals(root, 4).await;
    fs::remove_file(&marker).unwrap();
    let status = fixture.runtime.status().await;
    let foreground_readback = marker.exists();

    // A verified exchange starts a later outage at three seconds again.
    wait_for_refusals(root, 5).await;
    fs::remove_file(root.join("refuse-hello")).unwrap();
    writeln!(pipe, "{event}").unwrap();
    timeout(Duration::from_secs(4), async {
        while !label_is(&fixture.runtime, "fixture-peer", "unexpected second roster") {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a full check must restore the live binding");
    fixture.mark("refuse-hello");
    elapse_idle(61).await;
    wait_for_refusals(root, 7).await;
    elapse_idle(4).await;
    wait_for_refusals(root, 8).await;

    let same_child = fixture.pid() == pid;
    stop.send_replace(true);
    worker.await.unwrap();
    fixture.close().await;
    actor.join().await.unwrap();

    assert!(
        !early,
        "a normal child tick ran a full readback during the peer outage backoff"
    );
    assert!(
        event_readback,
        "a carrier event must bypass the peer outage backoff"
    );
    assert!(foreground_readback && same_child);
    assert_eq!(status["message"], "fixture peer refused Hello");
}

async fn wait_for_refusals(root: &Path, count: usize) {
    timeout(Duration::from_secs(5), async {
        while !fs::read_to_string(root.join("hello-refusals"))
            .is_ok_and(|log| log.lines().count() >= count)
        {
            sleep(Duration::from_millis(10)).await;
        }
        // Let the origin consume the refusal and arm its next timer.
        sleep(Duration::from_millis(20)).await;
    })
    .await
    .expect("the expected peer refusal did not arrive");
}

#[tokio::test]
async fn idle_link_reader_exit_and_reconnect_both_recheck() {
    let fixture = Fixture::new().await;
    let pipe = event_pipe(&fixture);
    let (worker, stop, actor) = start_idle_holder(&fixture).await;
    assert!(
        fixture
            .wait_file("events-started", Duration::from_secs(2))
            .await
    );
    drop(pipe);
    let first = fixture
        .wait_file("second-hello", Duration::from_secs(4))
        .await;
    let reconnect = fixture
        .wait_file("third-hello", Duration::from_secs(5))
        .await;
    stop.send_replace(true);
    worker.await.unwrap();
    fixture.close().await;
    actor.join().await.unwrap();
    assert!(
        first && reconnect,
        "reader exit and reconnect each require a fresh check"
    );
}

fn event_pipe(fixture: &Fixture) -> fs::File {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let path = fixture.temp.path().join("events-input");
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

async fn start_idle_holder(
    fixture: &Fixture,
) -> (
    tokio::task::JoinHandle<()>,
    watch::Sender<bool>,
    crate::store::writer::WriterTask,
) {
    let root = fixture.temp.path();
    fs::write(
        root.join("roster-forward-exe"),
        std::env::current_exe()
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    fixture.boot().await;
    assert!(
        fixture
            .wait_file("fixture-hello-listening", Duration::from_secs(3))
            .await
    );
    let runtime = fixture.runtime.clone();
    let (writer, actor) = Writer::start(
        &root.join("idle.db"),
        runtime.store.clone(),
        "idle-link".into(),
    )
    .await
    .unwrap();
    let (stop, receiver) = watch::channel(false);
    let worker = tokio::spawn(async move { runtime.maintain(writer, receiver).await });
    assert!(
        fixture
            .wait_file("first-hello", Duration::from_secs(3))
            .await
    );
    timeout(Duration::from_secs(1), async {
        while !label_is(&fixture.runtime, "fixture-peer", "attached reviewer") {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    (worker, stop, actor)
}

async fn announce(
    topology: &Topology,
    runtime: &Runtime,
    engine: &Engine<RexAdapter>,
    destination: &Context,
) {
    let deadline = RexAdapter::deadline();
    tokio::join!(
        async {
            let (stream, _) = runtime.accept().await.unwrap();
            let observation = runtime.observe_presentation();
            let (context, socket) = runtime.ingress(stream, deadline).await.unwrap();
            Box::pin(
                engine.serve_peer_observed(socket, context, deadline, |announcement| {
                    runtime.publish_inbound(observation, announcement)
                }),
            )
            .await
            .unwrap();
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
            runtime.probe_presentation(false, false).await;
            assert_eq!(
                runtime.inspections.load(Ordering::Relaxed),
                announcements,
                "the attached worker needs a checked Hello before reverse dial"
            );
            announce(&topology, &runtime, &engine, &context).await;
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
        announce(&topology, &runtime, &engine, &context).await;
        assert!(!runtime.attached_refresh_due());
        let inspections = runtime.inspections.load(Ordering::Relaxed);
        runtime.probe_presentation(false, false).await;
        assert_eq!(runtime.inspections.load(Ordering::Relaxed), inspections);
        assert!(poll_fn(|cx| Poll::Ready(outbound.listener.poll_accept(cx)))
            .await
            .is_pending());
        stop.send_replace(true);
    });
    drop((worker, engine, writer));
    actor.join().await.unwrap();
}
