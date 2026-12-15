use super::super::delta2::HeldWork;
use super::*;
use std::io::Read;

#[test]
fn rrc2_02_unstarted_cancel_closes_socket_before_worker_dequeue() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (eof, available, calls) = runtime.block_on(async {
        let fixture = Fixture::new(1).await;
        let mut live = fixture
            .adapter
            .observe_server(RexAdapter::deadline())
            .await
            .unwrap();
        let listener = UnixListener::bind(fixture.temp.path().join("queued.sock")).unwrap();
        live.record.socket = fixture.temp.path().join("queued.sock");
        let held = HeldWork::new();
        let wait = held.blocker();
        let (started, mut entered) = tokio::sync::mpsc::unbounded_channel();
        let busy = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            wait();
        });
        entered.recv().await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let cli = fixture
            .adapter
            .cli(RexAdapter::deadline())
            .await
            .unwrap()
            .clone()
            .fixture_scan(Arc::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }));
        let mut opening = Box::pin(control::Control::dial(&cli, &live, RexAdapter::deadline()));
        let peer = tokio::select! {
            accepted=listener.accept()=>accepted.unwrap().0,
            result=&mut opening=>panic!("dial did not queue: {}",result.is_ok()),
        };
        assert!(poll_fn(|cx| Poll::Ready(opening.as_mut().poll(cx)))
            .await
            .is_pending());
        assert_eq!(cli.fixture_available_permits(), (15, 8));
        drop(opening);
        let available = cli.fixture_available_permits();
        let mut peer = peer.into_std().unwrap();
        let mut byte = [0];
        let eof = match peer.read(&mut byte) {
            Ok(0) => true,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
            other => panic!("unexpected queued socket data: {other:?}"),
        };
        held.release();
        busy.await.unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        let calls = calls.load(Ordering::SeqCst);
        fixture.close().await;
        (eof, available, calls)
    });
    runtime.shutdown_timeout(Duration::from_secs(10));
    assert_eq!(available, (16, 8));
    assert_eq!(calls, 0);
    assert!(
        eof,
        "cancelled queued job retained its socket until executor dequeue"
    );
}
