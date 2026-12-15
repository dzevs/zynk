use super::*;

fn queued_scan(expire: bool, deferred: bool) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (immediate, calls) = runtime.block_on(async {
        let fixture = Fixture::new(1).await;
        let held = HeldWork::new();
        let wait = held.blocker();
        let (entered, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let busy = tokio::task::spawn_blocking(move || {
            entered.send(()).unwrap();
            wait();
        });
        seen.recv().await.unwrap();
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
        let before = fixture.connections.load(Ordering::SeqCst);
        let deadline = RexAdapter::deadline();
        let mut opening = Box::pin(fixture.adapter.read_scope_with(cli.clone(), deadline));
        while fixture.connections.load(Ordering::SeqCst) == before {
            assert!(poll_fn(|cx| Poll::Ready(opening.as_mut().poll(cx)))
                .await
                .is_pending());
            tokio::task::yield_now().await;
        }
        // Poll after connect readiness, so spawn_blocking is queued behind busy.
        assert!(poll_fn(|cx| Poll::Ready(opening.as_mut().poll(cx)))
            .await
            .is_pending());
        assert_eq!(cli.fixture_available_permits(), (15, 8));
        if expire {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(5)).await;
            if !deferred {
                let error = opening.as_mut().await.err().unwrap();
                assert_eq!(error.code, "backend_unavailable");
            }
            tokio::time::resume();
        }
        let immediate;
        if deferred {
            // Leave the expired waiter alive and unpolled. The worker's own
            // deadline check must skip native work even without abort-on-drop.
            held.release();
            busy.await.unwrap();
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            let error = opening.as_mut().await.err().unwrap();
            assert_eq!(error.code, "backend_unavailable");
            drop(opening);
            immediate = cli.fixture_available_permits();
        } else {
            drop(opening);
            immediate = cli.fixture_available_permits();
            held.release();
            busy.await.unwrap();
        }
        // FIFO blocking-pool barrier: an abandoned queued job has been processed.
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        let calls = calls.load(Ordering::SeqCst);
        fixture.close().await;
        (immediate, calls)
    });
    runtime.shutdown_timeout(Duration::from_secs(10));
    assert_eq!(
        immediate,
        (16, 8),
        "queued cancellation retained its capacity"
    );
    assert_eq!(calls, 0, "an abandoned queued native scan ran later");
}

#[test]
fn rrc_d03_cancelled_queued_scan_never_runs_or_holds_capacity() {
    queued_scan(false, false);
}
#[test]
fn rrc_d03_expired_queued_scan_never_runs_or_holds_capacity() {
    queued_scan(true, false);
}

#[test]
fn rrc_d03_expired_unpolled_waiter_cannot_start_native_work() {
    queued_scan(true, true);
}
