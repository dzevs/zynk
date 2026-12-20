use super::*;

async fn bootstrap_mismatch(rediscovery: bool) {
    let fixture = Fixture::new(1).await;
    if rediscovery {
        fixture
            .adapter
            .locator
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .record
            .socket = fixture.temp.path().join("missing.sock");
    } else {
        *fixture.adapter.locator.lock().unwrap() = None;
    }
    let model = fixture.model.lock().unwrap().clone();
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .clone()
        .fixture_with_timed_reads(Arc::new(move |args, _| {
            let mut value = match args[2] {
                "server.status" => model["status"].clone(),
                "server.whoami" => model["who"].clone(),
                "server.version" => model["version"].clone(),
                other => panic!("unexpected bootstrap read: {other}"),
            };
            if count.fetch_add(1, Ordering::SeqCst) == 3 {
                value["session_count"] = 99.into();
            }
            (Duration::ZERO, value)
        }));
    let error = fixture
        .adapter
        .read_scope_with(cli, RexAdapter::deadline())
        .await
        .err()
        .unwrap();
    fixture.close().await;
    assert_eq!(reads.load(Ordering::SeqCst), 4, "bootstrap must not retry");
    assert!(
        error
            .message
            .contains("changed during local authentication"),
        "{error:?}"
    );
    assert_eq!(
        error.context.as_ref().map(|c| &c["rex_operation"]),
        Some(&json!("control.open")),
        "{error:?}"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
}
#[tokio::test]
async fn rrc2_03_cold_bootstrap_mismatch_has_open_context() {
    bootstrap_mismatch(false).await;
}
#[tokio::test]
async fn rrc2_03_rediscovery_mismatch_has_open_context() {
    bootstrap_mismatch(true).await;
}

async fn stalled_attachment(input: bool) {
    let fixture = Fixture::new(1).await;
    let source = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    let target = fixture.adapter.resolve_local("block:b0").await.unwrap();
    let live = fixture
        .adapter
        .observe_server(RexAdapter::deadline())
        .await
        .unwrap();
    let cli = fixture.adapter.cli(RexAdapter::deadline()).await.unwrap();
    let deadline = RexAdapter::deadline();
    let mut entered = fixture.entered.subscribe();
    *fixture.mode.lock().unwrap() = "attach-held";
    let mut opening = Box::pin(async {
        if input {
            control::Attempt::prepare(&cli, live, &source, &target, deadline, &Allowed)
                .await
                .map(|_| ())
        } else {
            control::Control::prove_source(&cli, live, &source, deadline).await
        }
    });
    tokio::select! {
        signal=entered.wait_for(|n|*n==1)=>{signal.unwrap();},
        result=&mut opening=>panic!("attachment did not hold: {result:?}"),
    }
    tokio::time::pause();
    tokio::time::advance(deadline.saturating_duration_since(Instant::now())).await;
    let error = opening.await.unwrap_err();
    tokio::time::resume();
    let frames = fixture.frames.lock().unwrap().clone();
    fixture.close().await;
    assert_eq!(
        error.context.as_ref().map(|c| &c["rex_operation"]),
        Some(&json!("session.attach_all")),
        "{error:?}"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
    let attach = frames
        .iter()
        .rposition(|f| f["method"] == "session.attach_all")
        .unwrap();
    assert_eq!(
        attach + 1,
        frames.len(),
        "an RPC followed the stalled prerequisite"
    );
}
#[tokio::test]
async fn rrc2_03_source_stalled_attachment_has_prerequisite_context() {
    stalled_attachment(false).await;
}
#[tokio::test]
async fn rrc2_03_input_stalled_attachment_has_prerequisite_context() {
    stalled_attachment(true).await;
}
