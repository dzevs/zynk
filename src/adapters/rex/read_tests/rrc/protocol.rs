use super::*;

async fn probe_yields_at_boundary(fault: &'static str) {
    let fixture = Fixture::new(1).await;
    let cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .for_link(Some(fixture.adapter.foreground.subscribe()));
    let deadline = RexAdapter::deadline();
    let mut entered = fixture.entered.subscribe();
    *fixture.mode.lock().unwrap() = fault;
    let mut held = Box::pin(async {
        let mut scope = fixture
            .adapter
            .read_scope_with(cli.clone(), deadline)
            .await?;
        scope.read(Read::Blocks("session:s0")).await
    });
    tokio::select! {
        signal = entered.wait_for(|n| *n == 1) => { signal.unwrap(); },
        value = &mut held => panic!("probe did not reach held boundary: {value:?}"),
    }
    let foreground = read::ForegroundRead::enter(&fixture.adapter.foreground);
    let before = fixture.requests.lock().unwrap().clone();
    fixture.release.notify_one();
    let result = held.await;
    let after = fixture.requests.lock().unwrap().clone();
    drop(foreground);
    *fixture.mode.lock().unwrap() = "";
    let mut resumed = fixture
        .adapter
        .read_scope_with(cli, RexAdapter::deadline())
        .await
        .unwrap();
    assert!(resumed.read(Read::Blocks("session:s0")).await.is_ok());
    resumed.close().await;
    fixture.close().await;
    assert!(result
        .err()
        .is_some_and(|error| error.message.contains("yielded")));
    assert_eq!(
        before, after,
        "probe issued a new RPC after foreground arrival at {fault}"
    );
}
#[tokio::test]
async fn rrc_04_probe_yields_after_welcome_and_resumes() {
    probe_yields_at_boundary("welcome-held").await;
}
#[tokio::test]
async fn rrc_04_probe_yields_after_version_and_resumes() {
    probe_yields_at_boundary("version-held").await;
}
#[tokio::test]
async fn rrc_04_probe_yields_after_attach_and_resumes() {
    probe_yields_at_boundary("attach-held").await;
}

#[tokio::test]
async fn rrc_04_probe_yields_between_scope_rpcs_and_resumes() {
    let fixture = Fixture::new(1).await;
    let cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .for_link(Some(fixture.adapter.foreground.subscribe()));
    let mut scope = fixture
        .adapter
        .read_scope_with(cli.clone(), RexAdapter::deadline())
        .await
        .unwrap();
    scope.read(Read::Sessions).await.unwrap();
    let before = fixture.requests.lock().unwrap().clone();

    // The scope must yield before admission, rather than waiting for the
    // lower Control guard. Capacity pressure makes those outcomes distinct.
    let occupied = cli.fixture_full_requests();
    let foreground = read::ForegroundRead::enter(&fixture.adapter.foreground);
    let error = scope.read(Read::Sessions).await.unwrap_err();
    let held = fixture.requests.lock().unwrap().clone();
    drop(foreground);
    drop(occupied);

    let resumed = scope.read(Read::Sessions).await;
    let after = fixture.requests.lock().unwrap().clone();
    scope.close().await;
    fixture.close().await;

    assert_eq!(error.code, "backend_unavailable");
    assert!(error.message.contains("probe yielded"), "{error:?}");
    assert_eq!(
        error.context.as_ref().unwrap()["rex_operation"],
        "session.list"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
    assert_eq!(held, before, "a foreground-held probe issued another RPC");
    assert!(
        resumed.is_ok(),
        "the later probe did not resume: {resumed:?}"
    );
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(after.last().map(String::as_str), Some("session.list"));
}

#[tokio::test]
async fn rrc_05_attach_failure_keeps_prerequisite_attribution() {
    let fixture = Fixture::new(1).await;
    let mut scope = fixture
        .adapter
        .read_scope(RexAdapter::deadline())
        .await
        .unwrap();
    *fixture.mode.lock().unwrap() = "attach-closed";
    let error = scope.read(Read::Blocks("session:s0")).await.unwrap_err();
    scope.close().await;
    fixture.close().await;
    assert_eq!(
        error.context.as_ref().unwrap()["rex_operation"],
        "session.attach_all"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
}
#[tokio::test]
async fn rrc_05_stalled_attach_is_not_attributed_to_later_rpc() {
    let fixture = Fixture::new(1).await;
    let deadline = RexAdapter::deadline();
    let mut scope = fixture.adapter.read_scope(deadline).await.unwrap();
    let mut entered = fixture.entered.subscribe();
    *fixture.mode.lock().unwrap() = "attach-held";
    let mut request = Box::pin(scope.read(Read::Blocks("session:s0")));
    tokio::select! {
        signal=entered.wait_for(|n| *n==1) => {signal.unwrap();},
        value=&mut request => panic!("unexpected completion {value:?}"),
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    let error = request.await.unwrap_err();
    tokio::time::resume();
    let sent = fixture.requests.lock().unwrap().clone();
    scope.close().await;
    fixture.close().await;
    assert_eq!(
        error.context.as_ref().unwrap()["rex_operation"],
        "session.attach_all"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
    assert!(!sent.iter().any(|method| method == "session.list_blocks"));
}

#[tokio::test]
async fn rrc_08_fake_rejects_wrong_attach_scope() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let fixture = Fixture::new(1).await;
    let stream = tokio::net::UnixStream::connect(fixture.temp.path().join("rex.sock"))
        .await
        .unwrap();
    let mut request = "ws://localhost/api/control".into_client_request().unwrap();
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "rex.control.v1".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .unwrap();
    ws.send(Message::Text(
        json!({"type":"hello","api_revision":wire::API,"api_min_revision":wire::API})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    ws.next().await.unwrap().unwrap();
    ws.send(Message::Text(json!({"type":"request","id":"1","method":"session.attach_all","payload":{"event_scope":"all"}}).to_string().into())).await.unwrap();
    let reply: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        reply["error"]["code"], "conflict",
        "fake accepted the wrong attach scope"
    );
    drop(ws);
    fixture.close().await;
}
#[tokio::test]
async fn rrc_08_both_direct_read_variants_attach_session_scope() {
    let fixture = Fixture::new(1).await;
    let mut read = fixture
        .adapter
        .read_scope(RexAdapter::deadline())
        .await
        .unwrap();
    read.read(Read::Blocks("session:s0")).await.unwrap();
    read.close().await;
    let cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .for_link(None);
    let mut link = fixture
        .adapter
        .read_scope_with(cli, RexAdapter::deadline())
        .await
        .unwrap();
    let _: Value = link.link_read(LinkRead::Clients).await.unwrap();
    link.close().await;
    let attachments: Vec<Value> = fixture
        .frames
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f["method"] == "session.attach_all")
        .map(|f| f["payload"].clone())
        .collect();
    assert_eq!(attachments, vec![json!({"event_scope":"session"}); 2]);
    fixture.close().await;
}

#[tokio::test]
async fn rrc_07_next_phase_rediscovers_relocated_new_instance_once() {
    let fixture = Fixture::new(1).await;
    let old = fixture.temp.path().join("rex.sock");
    let new = fixture.temp.path().join("next.sock");
    let next_listener = UnixListener::bind(&new).unwrap();
    let (installed, ready) = oneshot::channel();
    fixture.rebind.send((next_listener, installed)).unwrap();
    ready.await.unwrap();
    fs::remove_file(old).unwrap();
    {
        let mut model = fixture.model.lock().unwrap();
        model["status"]["instance_id"] = "next-instance".into();
        model["status"]["listeners"][0]["endpoint"] = format!("unix://{}", new.display()).into();
        model["status"]["listeners"][0]["addresses"] = json!([new]);
    }
    fixture.publish_model();
    let (live, _) = fixture
        .adapter
        .inventory(RexAdapter::deadline())
        .await
        .unwrap();
    assert_eq!(live.record.epoch.instance_id, "next-instance");
    assert_eq!(live.record.socket, new);
    assert_eq!(
        fixture.cli_reads().lines().count(),
        4,
        "one locator bootstrap"
    );
    fs::write(fixture.temp.path().join("cli-reads"), "").unwrap();
    fixture
        .adapter
        .inventory(RexAdapter::deadline())
        .await
        .unwrap();
    assert!(
        fixture.cli_reads().is_empty(),
        "next phase did not retain the new locator"
    );
    fixture.close().await;
}
#[tokio::test]
async fn rrc_07_failed_cached_dial_cannot_reset_bootstrap_budget() {
    let fixture = Fixture::new(1).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let value = fixture.model.lock().unwrap()["status"].clone();
    let (entered, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let (release, resumed) = std::sync::mpsc::channel();
    let resumed = Mutex::new(resumed);
    let cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .clone()
        .fixture_scan(Arc::new(move || {
            entered.send(()).unwrap();
            let _ = resumed.lock().unwrap().recv();
            Err(wire::unavailable("injected stale locator"))
        }))
        .fixture_with_timed_reads(Arc::new(move |args, _| {
            assert_eq!(args, ["api", "call", "server.status", "-"]);
            count.fetch_add(1, Ordering::SeqCst);
            (Duration::from_millis(20), value.clone())
        }));
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut opening = Box::pin(fixture.adapter.read_scope_with(cli, deadline));
    tokio::select! {signal=seen.recv()=>assert_eq!(signal,Some(())), value=&mut opening=>panic!("did not hold dial: {}",value.is_ok())}
    tokio::time::pause();
    tokio::time::advance(
        deadline.saturating_duration_since(Instant::now()) - Duration::from_millis(10),
    )
    .await;
    release.send(()).unwrap();
    poll_fn(|cx| {
        assert!(opening.as_mut().poll(cx).is_pending());
        if calls.load(Ordering::SeqCst) == 1 {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
    tokio::time::advance(Duration::from_millis(11)).await;
    let error = opening.await.err().unwrap();
    tokio::time::resume();
    assert_eq!(error.code, "backend_unavailable");
    assert_eq!(
        error.context.as_ref().unwrap()["rex_operation"],
        "server.status"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "bootstrap retried or reset its deadline"
    );
    fixture.close().await;
}
#[tokio::test]
async fn rrc_05_expired_dial_preserves_timeout_without_rediscovery() {
    let fixture = Fixture::new(1).await;
    let (entered, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let (release, resumed) = std::sync::mpsc::channel();
    let resumed = Mutex::new(resumed);
    let cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .clone()
        .fixture_scan(Arc::new(move || {
            entered.send(()).unwrap();
            let _ = resumed.lock().unwrap().recv();
            Ok(())
        }));
    let deadline = RexAdapter::deadline();
    let mut opening = Box::pin(fixture.adapter.read_scope_with(cli.clone(), deadline));
    tokio::select! {signal=seen.recv()=>assert_eq!(signal,Some(())),value=&mut opening=>panic!("did not hold dial: {}",value.is_ok())}
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    let error = opening.await.err().unwrap();
    tokio::time::resume();
    release.send(()).unwrap();
    while cli.fixture_available_permits() != (16, 8) {
        tokio::task::yield_now().await;
    }
    assert!(
        error.message.contains("connection exceeded"),
        "original timeout replaced: {error:?}"
    );
    assert_eq!(
        error.context.as_ref().unwrap()["rex_operation"],
        "control.open"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
    assert!(
        fixture.cli_reads().is_empty(),
        "expired dial began rediscovery"
    );
    fixture.close().await;
}
