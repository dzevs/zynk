use super::*;
use crate::adapters::rex::test_readiness::wait_for_readable;

#[tokio::test]
async fn rrc3_n1_prove_source_refuses_a_status_read_at_expiry() {
    let fixture = Fixture::new(1).await;
    let source = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    let live = fixture
        .adapter
        .observe_server(RexAdapter::deadline())
        .await
        .unwrap();
    let (wakes, readable) = tokio::sync::watch::channel(0);
    let cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .clone()
        .fixture_with_read_wakes(wakes);
    let mut held = fixture.entered.subscribe();
    *fixture.mode.lock().unwrap() = "source-status-held";
    let deadline = RexAdapter::deadline();
    let mut proving = Box::pin(tokio::task::unconstrained(control::Control::prove_source(
        &cli, live, &source, deadline,
    )));
    tokio::select! {
        signal = held.wait_for(|n| *n == 1) => { signal.unwrap(); },
        result = &mut proving => panic!("source did not wait for status: {result:?}"),
    }
    let previous = *readable.borrow();
    tokio::time::pause();
    tokio::time::advance(deadline.saturating_duration_since(Instant::now())).await;
    fixture.release.notify_one();
    wait_for_readable(&readable, previous).await;
    assert_eq!(Instant::now(), deadline);
    let observed = proving.await;
    tokio::time::resume();
    fixture.close().await;

    // No input phase, mint fence, write backstop, or outer attempt timeout
    // can reject the late status for this source proof.
    let error = observed.expect_err("late status authenticated the source");
    assert_eq!(error.code, "backend_unavailable");
    assert!(error.message.contains("deadline elapsed"), "{error:?}");
}
