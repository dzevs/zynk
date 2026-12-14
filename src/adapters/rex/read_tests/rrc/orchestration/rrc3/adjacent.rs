use super::*;
use crate::core::message::TargetResolution;

async fn refusal(late: bool) {
    let pair = Pair::new().await;
    let (prepared, id) = pair.prepared().await;
    let (dial, mut relay) = Relay::new(&pair, Hold::Refused).await;
    let deadline = RexAdapter::deadline();
    let mut exchange = pair
        .open(dial, deadline)
        .await
        .resolve(pair.selector(), deadline)
        .await
        .unwrap();
    let exchange_end = exchange.fixture_deadline();
    let readable = exchange.fixture_read_wakes();

    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(100)).await;
    tokio::time::resume();
    let polls = pair.engine.fixture_effect_polls();
    let mut call = Box::pin(pair.engine.submit_prepared_exchange(prepared, exchange));
    tokio::select! {
        signal = &mut relay.held => signal.unwrap(),
        result = &mut call => panic!("origin completed before Refused arrived: {result:?}"),
    }
    let engine_end = polls.deadline.borrow().unwrap();
    assert_eq!(polls.active.lock().unwrap().len(), 1);
    if late {
        polls.held.send_replace(true);
        let previous = *readable.borrow();
        tokio::time::pause();
        let delivery = exchange_end + Duration::from_millis(1);
        tokio::time::advance(delivery.saturating_duration_since(Instant::now())).await;
        relay.release.send(()).unwrap();
        wait_for_readable(&readable, previous).await;
        assert_eq!(Instant::now(), delivery);
        assert!(delivery < engine_end);
        polls.held.send_replace(false);
    } else {
        assert!(Instant::now() < exchange_end);
        relay.release.send(()).unwrap();
    }
    let result = call.as_mut().await.unwrap();
    drop(call);
    if late {
        tokio::time::resume();
    }
    assert_eq!(relay.traffic.await.unwrap(), 1);
    // The fixture refused before destination admission. Retire its checked
    // connection so the destination is not waiting for a Submit.
    let _ = relay.server.await.unwrap();
    pair.engine.writer.ready().await.unwrap();
    let (state, _) = Pair::state(&pair.origin, &id).await;
    if late {
        assert_unknown(&result);
        assert_eq!(state, "unknown");
    } else {
        assert_eq!(state, "failed");
        assert_eq!(
            result["error"]["code"], "backend_host_unreachable",
            "{result}"
        );
        assert_eq!(
            result["error"]["context"],
            json!({
                "effect":"not_submitted",
                "peer_code":"backend_unavailable",
                "rex_operation":"block.method",
                "rex_scope":"local"
            }),
            "{result}"
        );
    }
    assert!(
        polls.active.lock().unwrap().is_empty(),
        "origin slot retained"
    );
    assert_eq!(pair.query.queries.load(Ordering::SeqCst), 0);
    assert!(effects(&pair.origin).is_empty() && effects(&pair.destination).is_empty());
    pair.close().await;
}

#[tokio::test]
async fn rrc3_late_refused_is_unknown_after_dispatch() {
    refusal(true).await;
}

#[tokio::test]
async fn rrc3_timely_refused_keeps_definite_effect_and_context() {
    refusal(false).await;
}

#[tokio::test]
async fn rrc3_late_resolved_does_not_seal_or_dispatch() {
    let pair = Pair::new().await;
    let (prepared, id) = pair.prepared().await;
    let (dial, mut relay) = Relay::new(&pair, Hold::Resolve).await;
    let mut exchange = pair.open(dial, RexAdapter::deadline()).await;
    let readable = exchange.fixture_read_wakes();
    let deadline = RexAdapter::deadline();
    let mut resolving = Box::pin(tokio::task::unconstrained(
        exchange.resolve(pair.selector(), deadline),
    ));
    tokio::select! {
        signal = &mut relay.held => signal.unwrap(),
        result = &mut resolving => panic!("Resolve completed before response: {}", result.is_ok()),
    }
    let previous = *readable.borrow();
    tokio::time::pause();
    tokio::time::advance(deadline.saturating_duration_since(Instant::now())).await;
    relay.release.send(()).unwrap();
    wait_for_readable(&readable, previous).await;
    assert_eq!(Instant::now(), deadline);
    let route = resolving.await;
    tokio::time::resume();

    // The same gate as remote Submit: only successful preflight may seal.
    let outcome = match route {
        Ok(exchange) => pair
            .engine
            .submit_prepared_exchange(prepared, exchange)
            .await
            .unwrap(),
        Err(error) => prepared
            .refuse(TargetResolution::Unknown, error)
            .await
            .unwrap(),
    };
    assert_eq!(
        outcome["error"]["code"], "peer_zynk_unavailable",
        "{outcome}"
    );
    assert_eq!(outcome["error"]["context"]["effect"], "not_submitted");
    assert_eq!(outcome["target_resolution"], "unknown");
    assert_eq!(
        Pair::state(&pair.origin, &id).await,
        ("failed".into(), None)
    );
    assert_eq!(relay.traffic.await.unwrap(), 0);
    let _ = relay.server.await.unwrap();
    assert!(effects(&pair.origin).is_empty() && effects(&pair.destination).is_empty());
    assert_eq!(pair.query.queries.load(Ordering::SeqCst), 0);
    pair.close().await;
}
