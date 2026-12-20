use super::*;

#[tokio::test]
async fn rrc_n1_ready_expired_admission_never_dials_or_writes_hello() {
    use std::io::Read as _;
    let temp = TestTempDir::new();
    let path = temp.path().join("expired.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let current = native::snapshot(std::process::id()).unwrap();
    let live = LiveServer {
        record: wire::Server {
            epoch: wire::Epoch {
                host_id: "host".into(),
                instance_id: "instance".into(),
            },
            pid: current.principal.pid,
            socket: path,
            session_count: 0,
        },
        native: current,
    };
    let cli = Cli::fixture_at(temp.path().join("unused-cli")).for_link(None);
    let occupied = cli.fixture_full_links();
    let deadline = RexAdapter::deadline();
    let mut opening = Box::pin(tokio::task::unconstrained(control::Control::open(
        &cli, live, deadline,
    )));
    assert!(poll_fn(|cx| Poll::Ready(opening.as_mut().poll(cx)))
        .await
        .is_pending());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    drop(occupied);
    // Tokio Timeout polls its inner future first. Unconstrained polling
    // prevents cooperative-budget exhaustion from letting the timer win.
    let error = opening.await.err().unwrap();
    tokio::time::resume();
    let (dialed, bytes) = match listener.accept() {
        Ok((mut socket, _)) => {
            socket.set_nonblocking(true).unwrap();
            let mut bytes = Vec::new();
            match socket.read_to_end(&mut bytes) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("{error}"),
            }
            (true, bytes)
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (false, Vec::new()),
        Err(error) => panic!("{error}"),
    };
    assert_eq!(error.code, "backend_unavailable");
    assert_eq!(
        cli.fixture_available_permits(),
        (16, 8),
        "opening leaked admission"
    );
    assert!(bytes.is_empty(), "late HTTP/hello/RPC bytes: {bytes:?}");
    assert!(!dialed, "expired admission reached the native listener");
    assert!(
        error.message.contains("deadline elapsed during admission"),
        "permit did not win its poll: {error:?}"
    );
}

#[tokio::test]
async fn rrc_n1_ready_expired_admission_refuses_direct_link_read() {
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
    let before = fixture.requests.lock().unwrap().clone();
    let occupied = cli.fixture_full_links();
    let mut request = Box::pin(tokio::task::unconstrained(
        scope.link_read::<Value>(LinkRead::Status),
    ));
    assert!(poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
        .await
        .is_pending());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    drop(occupied);
    let error = request.await.unwrap_err();
    drop(scope);
    tokio::time::resume();
    fixture.drain().await;
    let after = fixture.requests.lock().unwrap().clone();
    let available = cli.fixture_available_permits();
    fixture.close().await;
    assert_eq!(error.code, "backend_unavailable");
    assert_eq!(
        error.context.as_ref().unwrap()["rex_operation"],
        "server.status"
    );
    assert_eq!(available, (16, 8));
    assert_eq!(after, before, "an expired direct link read wrote an RPC");
    assert!(
        error.message.contains("deadline elapsed during admission"),
        "permit did not win its poll: {error:?}"
    );
}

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
    let mut control = control::Control::open(&cli, live, deadline).await.unwrap();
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
