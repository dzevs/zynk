use super::*;

async fn mixed_link_work_keeps_local_reserve(holder: bool, active_direct: bool) {
    let mut fixture = Fixture::new(1).await;
    let cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .clone()
        .fixture_with_timed_reads(Arc::new(|args, _| {
            assert!(args.first() == Some(&"-S") || args.starts_with(&["forward", "ls"]));
            (Duration::from_secs(60), json!({}))
        }));
    fixture.adapter.cli = Arc::new(OnceCell::new_with(Some(cli.clone())));
    let deadline = Instant::now() + Duration::from_secs(20);
    let linked = cli.for_link(None);
    // Establish all eight scopes BEFORE scheduling their dependent CLI work.
    // This ordering remains discriminating when setup admission moves earlier.
    let mut scopes = Vec::new();
    for _ in 0..8 {
        scopes.push(
            fixture
                .adapter
                .read_scope_with(linked.clone(), deadline)
                .await
                .unwrap(),
        );
    }
    let mut direct = Vec::new();
    if active_direct {
        *fixture.mode.lock().unwrap() = "held";
        for scope in &mut scopes {
            direct.push(Box::pin(scope.read(Read::Sessions)));
        }
        poll_fn(|cx| {
            for request in &mut direct {
                assert!(request.as_mut().poll(cx).is_pending());
            }
            Poll::Ready(())
        })
        .await;
        let mut entered = fixture.entered.subscribe();
        timeout_at(deadline, entered.wait_for(|n| *n == 8))
            .await
            .unwrap()
            .unwrap();
        *fixture.mode.lock().unwrap() = "";
    }
    let registry: link::Registry = serde_json::from_value(
        json!({"warnings":[],"hosts":[{"host":{"label":"owned-peer"},"held":false}]}),
    )
    .unwrap();
    let label = registry.exact("owned-peer").unwrap();
    let mut pending = Vec::new();
    for _ in 0..8 {
        let read = if holder {
            LinkRead::Status
        } else {
            LinkRead::Forwards
        };
        pending.push(Box::pin(linked.read_link::<Value>(
            holder.then_some(&label),
            read,
            deadline,
        )));
    }
    poll_fn(|cx| {
        for request in &mut pending {
            assert!(request.as_mut().poll(cx).is_pending());
        }
        Poll::Ready(())
    })
    .await;
    let available = cli.fixture_available_permits();
    let local = fixture.adapter.inventory(deadline).await;
    drop(pending);
    drop(direct);
    drop(scopes);
    assert_eq!(cli.fixture_available_permits(), (16, 8));
    assert_eq!(*fixture.adapter.foreground.borrow(), 0);
    fixture.close().await;
    assert!(
        available.0 >= 8,
        "holder={holder}, active={active_direct}: local reserve={available:?}"
    );
    assert!(
        local.is_ok(),
        "holder={holder}, active={active_direct}: local work refused: {local:?}"
    );
}

#[tokio::test]
async fn rrc_01_holder_idle_scopes_and_cli_leave_local_capacity() {
    mixed_link_work_keeps_local_reserve(true, false).await;
}
#[tokio::test]
async fn rrc_01_attached_idle_scopes_and_cli_leave_local_capacity() {
    mixed_link_work_keeps_local_reserve(false, false).await;
}
#[tokio::test]
async fn rrc_01_holder_active_scopes_and_cli_leave_local_capacity() {
    mixed_link_work_keeps_local_reserve(true, true).await;
}
#[tokio::test]
async fn rrc_01_attached_active_scopes_and_cli_leave_local_capacity() {
    mixed_link_work_keeps_local_reserve(false, true).await;
}

#[tokio::test]
async fn rrc_03_saturated_capacity_precedes_native_scan() {
    let fixture = Fixture::new(1).await;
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
    let full = cli.fixture_full_requests();
    let failure = fixture
        .adapter
        .read_scope_with(cli.clone(), RexAdapter::deadline())
        .await
        .err()
        .unwrap();
    drop(full);
    fixture.close().await;
    assert_eq!(failure.code, "overloaded");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "native scan ran before capacity admission"
    );
}

#[tokio::test]
async fn rrc_03_delayed_scan_yields_io_and_keeps_admission_after_cancel() {
    let fixture = Fixture::new(1).await;
    let io_thread = std::thread::current().id();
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
            if std::thread::current().id() == io_thread {
                return Err(wire::unavailable(
                    "native scan blocked the daemon IO thread",
                ));
            }
            entered.send(()).unwrap();
            let _ = resumed.lock().unwrap().recv();
            Ok(())
        }));
    let mut opening = Box::pin(
        fixture
            .adapter
            .read_scope_with(cli.clone(), RexAdapter::deadline()),
    );
    let first = poll_fn(|cx| Poll::Ready(opening.as_mut().poll(cx))).await;
    assert!(first.is_pending());
    let done = tokio::select! {
        result = &mut opening => Some(result.err().expect("unexpected early scope")),
        signal = seen.recv() => { assert_eq!(signal, Some(())); None },
    };
    if let Some(error) = done {
        panic!("{error:?}");
    }
    assert_eq!(cli.fixture_available_permits(), (15, 8));
    tokio::task::yield_now().await;
    drop(opening);
    assert_eq!(
        cli.fixture_available_permits(),
        (15, 8),
        "cancel released a still-running native scan"
    );
    release.send(()).unwrap();
    // A barrier on the same blocking pool observes completion without a timer.
    while cli.fixture_available_permits() != (16, 8) {
        tokio::task::yield_now().await;
    }
    fixture.close().await;
}
