use super::*;

#[tokio::test]
async fn rrc_d04_expired_link_admission_never_writes_rpc() {
    let fixture = Fixture::new(1).await;
    let cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .clone()
        .for_link(None);
    let deadline = RexAdapter::deadline();
    let mut scope = fixture
        .adapter
        .read_scope_with(cli.clone(), deadline)
        .await
        .unwrap();
    let before = fixture.requests.lock().unwrap().len();
    let full = cli.fixture_full_links();
    let mut read = Box::pin(scope.read(Read::Sessions));
    assert!(poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx)))
        .await
        .is_pending());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    drop(full); // Both capacity and the timer are now ready; the deadline wins.
    let error = read.as_mut().await.unwrap_err();
    drop(read);
    drop(scope);
    tokio::time::resume();
    fixture.drain().await;
    let written = fixture.requests.lock().unwrap()[before..].to_vec();
    fixture.close().await;
    assert_eq!(error.code, "backend_unavailable");
    assert!(
        written.is_empty(),
        "expired admission wrote RPCs: {written:?}"
    );
}

#[tokio::test]
async fn rrc_d04_expired_control_after_attach_never_writes_next_rpc() {
    let fixture = Fixture::new(1).await;
    let cli = fixture.adapter.cli(RexAdapter::deadline()).await.unwrap();
    let live = fixture
        .adapter
        .observe_server(RexAdapter::deadline())
        .await
        .unwrap();
    let deadline = RexAdapter::deadline();
    let mut control = control::Control::open(cli, live, deadline).await.unwrap();
    control.read(Read::Blocks("session:s0")).await.unwrap();
    let before = fixture.requests.lock().unwrap().len();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    let error = control.read(Read::Blocks("session:s0")).await.unwrap_err();
    drop(control);
    tokio::time::resume();
    fixture.drain().await;
    let written = fixture.requests.lock().unwrap()[before..].to_vec();
    fixture.close().await;
    assert_eq!(error.code, "backend_unavailable");
    assert!(
        written.is_empty(),
        "expired attached Control wrote RPCs: {written:?}"
    );
}
