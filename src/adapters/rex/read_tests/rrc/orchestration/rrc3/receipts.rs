use super::*;

enum ReceiptSchedule {
    Late,
    Tie,
    LatePersistence,
}

async fn outcome(schedule: ReceiptSchedule) {
    let pair = Pair::new().await;
    let (prepared, id) = pair.prepared().await;
    let (dial, mut relay) = Relay::new(&pair, Hold::Outcome).await;
    let deadline = RexAdapter::deadline();
    let mut exchange = pair
        .open(dial, deadline)
        .await
        .resolve(pair.selector(), deadline)
        .await
        .unwrap();
    let exchange_end = exchange.fixture_deadline();
    let readable = exchange.fixture_read_wakes();

    // Engine admission starts later than Resolve. Leave its outer timer
    // live when the actual carrier response becomes readable.
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(100)).await;
    tokio::time::resume();

    let mut polls = pair.engine.fixture_effect_polls();
    let mut call = Box::pin(pair.engine.submit_prepared_exchange(prepared, exchange));
    tokio::select! {
        signal = &mut relay.held => signal.unwrap(),
        result = &mut call => panic!("origin completed before the receipt arrived: {result:?}"),
    }
    let engine_end = polls.deadline.borrow().unwrap();
    assert!(exchange_end < engine_end);
    assert_eq!(polls.active.lock().unwrap().len(), 1);
    relay.server.await.unwrap().unwrap();
    let (state, message) = Pair::state(&pair.destination, &id).await;
    assert_eq!(state, "submitted");
    assert!(message.is_some());
    let events = effects(&pair.destination);
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["payload"]["event"]["type"], "paste");
    assert_eq!(events[1]["payload"]["event"]["payload"]["action"], "press");
    assert_eq!(
        events[2]["payload"]["event"]["payload"]["action"],
        "release"
    );

    let late_db = matches!(schedule, ReceiptSchedule::LatePersistence);
    let previous = *readable.borrow();
    let db_release = if late_db {
        let (held, release) = pair.engine.writer.fixture_hold_writes();
        held.await.unwrap();
        relay.release.send(()).unwrap();
        assert_eq!(
            *polls.completed.wait_for(Option::is_some).await.unwrap(),
            Some("submitted")
        );
        assert!(
            Instant::now() < exchange_end,
            "the origin receipt must be accepted before expiry"
        );
        tokio::time::pause();
        // The timer wheel rounds its wakeup to a millisecond tick.
        tokio::time::advance(
            engine_end.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
        )
        .await;
        Some(release)
    } else {
        polls.held.send_replace(true);
        tokio::time::pause();
        let received_at = match schedule {
            ReceiptSchedule::Late => exchange_end + Duration::from_millis(1),
            ReceiptSchedule::Tie => exchange_end,
            ReceiptSchedule::LatePersistence => unreachable!(),
        };
        tokio::time::advance(received_at.saturating_duration_since(Instant::now())).await;
        relay.release.send(()).unwrap();
        wait_for_readable(&readable, previous).await;
        assert_eq!(Instant::now(), received_at);
        assert!(received_at < engine_end);
        polls.held.send_replace(false);
        None
    };

    let initial = call.as_mut().await.unwrap();
    drop(call);
    tokio::time::resume();
    assert_eq!(relay.traffic.await.unwrap(), 1, "exactly one Submit frame");
    if let Some(release) = db_release {
        release.send(()).unwrap();
    }
    pair.engine.writer.ready().await.unwrap();
    assert_unknown(&initial);
    assert!(
        polls.active.lock().unwrap().is_empty(),
        "origin slot retained"
    );
    let (state, origin_id) = Pair::state(&pair.origin, &id).await;
    assert_eq!(state, if late_db { "submitted" } else { "unknown" });
    assert_eq!(origin_id, message);
    assert_eq!(initial["request_id"], id.as_str());
    assert_eq!(initial["message_id"].as_str(), origin_id.as_deref());
    assert_eq!(
        pair.query.queries.load(Ordering::SeqCst),
        0,
        "automatic reconciliation"
    );

    let settled = pair
        .engine
        .reconcile(pair.source.clone(), id.clone())
        .await
        .unwrap();
    assert_eq!(settled["delivery_status"], "submitted", "{settled}");
    assert_eq!(settled["request_id"], initial["request_id"]);
    assert_eq!(settled["message_id"], initial["message_id"]);
    assert_eq!(
        pair.query.queries.load(Ordering::SeqCst),
        usize::from(!late_db)
    );
    assert_eq!(effects(&pair.destination), events, "Query retyped");
    assert!(effects(&pair.origin).is_empty());
    assert_eq!(Pair::state(&pair.origin, &id).await.0, "submitted");
    assert_eq!(Pair::state(&pair.destination, &id).await.0, "submitted");
    pair.close().await;
}

#[tokio::test]
async fn rrc3_late_outcome_is_unknown_until_explicit_query() {
    outcome(ReceiptSchedule::Late).await;
}

#[tokio::test]
async fn rrc3_tied_outcome_is_unknown_until_explicit_query() {
    outcome(ReceiptSchedule::Tie).await;
}

#[tokio::test]
async fn rrc3_timely_origin_receipt_survives_late_db() {
    outcome(ReceiptSchedule::LatePersistence).await;
}
