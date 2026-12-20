use super::*;

async fn saturated_open(input: bool) {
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
    let before = fixture.connections.load(Ordering::SeqCst);
    let full = cli.fixture_full_requests();
    let error = if input {
        control::Attempt::prepare(
            &cli,
            live,
            &source,
            &target,
            RexAdapter::deadline(),
            &Allowed,
        )
        .await
        .err()
    } else {
        control::Control::prove_source(&cli, live, &source, RexAdapter::deadline())
            .await
            .err()
    };
    let after = fixture.connections.load(Ordering::SeqCst);
    drop(full);
    fixture.close().await;
    assert_eq!(error.map(|error| error.code), Some("overloaded".into()));
    assert_eq!(
        after, before,
        "unadmitted Control dial reached the listener"
    );
}

#[tokio::test]
async fn rrc_d02_saturated_source_revalidation_never_dials() {
    saturated_open(false).await;
}
#[tokio::test]
async fn rrc_d02_saturated_input_preparation_never_dials() {
    saturated_open(true).await;
}

async fn cancelled_open(input: bool, scanning: bool) {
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
    let mut cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .clone();
    let held = HeldWork::new();
    if scanning {
        let entered = fixture.entered.clone();
        let wait = held.blocker();
        cli = cli.fixture_scan(Arc::new(move || {
            entered.send_modify(|n| *n += 1);
            wait();
            Ok(())
        }));
    } else {
        *fixture.mode.lock().unwrap() = "version-held";
    }
    let mut entered = fixture.entered.subscribe();
    let deadline = RexAdapter::deadline();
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
        result = &mut opening => panic!("opening completed before held handshake: {result:?}"),
        signal = entered.wait_for(|n| *n > 0) => { signal.unwrap(); },
    }
    let during = cli.fixture_available_permits();
    drop(opening);
    let after = cli.fixture_available_permits();
    held.release();
    while cli.fixture_available_permits() != (16, 8) {
        tokio::task::yield_now().await;
    }
    fixture.close().await;
    assert_eq!(during, (15, 8), "opening had no admission lease");
    assert_eq!(
        after,
        (if scanning { 15 } else { 16 }, 8),
        "running work must keep its lease; completed work must release it"
    );
}

#[tokio::test]
async fn rrc_d02_cancelled_source_revalidation_releases_admission() {
    cancelled_open(false, false).await;
}
#[tokio::test]
async fn rrc_d02_cancelled_input_preparation_releases_admission() {
    cancelled_open(true, false).await;
}

#[tokio::test]
async fn rrc_d02_cancelled_source_scan_keeps_running_admission() {
    cancelled_open(false, true).await;
}
#[tokio::test]
async fn rrc_d02_cancelled_input_scan_keeps_running_admission() {
    cancelled_open(true, true).await;
}
