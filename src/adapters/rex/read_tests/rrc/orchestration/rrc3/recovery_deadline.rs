use super::*;
use crate::bridge::wire::{Request, Response};

#[derive(Debug)]
struct QueryReady {
    deadline: Instant,
    readable: tokio::sync::watch::Receiver<usize>,
    release: oneshot::Sender<()>,
}

struct HeldQuery {
    peer: Arc<QueryOnly>,
    ready: tokio::sync::mpsc::UnboundedSender<QueryReady>,
}

impl PeerClient for HeldQuery {
    fn deliver(&self, _: PeerMessage, _: Instant, _: InputEffect) -> PeerFuture<'_> {
        Box::pin(async { panic!("a recovery client must never deliver") })
    }

    fn query(&self, recorded: PeerReconciliation) -> PeerFuture<'_> {
        Box::pin(async move {
            self.peer.queries.fetch_add(1, Ordering::SeqCst);
            let deadline = RexAdapter::deadline();
            let carrier = self.peer.carrier.clone();
            let (_outbound_path, dial, mut client) = link::fixture_pair(carrier.clone()).await;
            let (_inbound_path, mut upstream, socket) = link::fixture_pair(carrier).await;
            let server_limit = Instant::now() + Duration::from_secs(20);
            let engine = self.peer.destination.clone();
            let context = self.peer.other.clone();
            let server =
                tokio::spawn(async move { engine.serve_peer(socket, context, server_limit).await });
            let ready = self.ready.clone();
            let exchange_context = self.peer.context.clone();
            let opening = OriginExchange::open(dial, exchange_context, None, deadline);
            tokio::pin!(opening);
            let handshake = async {
                let hello = client.read_request(server_limit).await.unwrap();
                assert!(matches!(&hello, Request::Hello(_)));
                upstream.write_request(&hello, server_limit).await.unwrap();
                let welcome = upstream.read_response(server_limit).await.unwrap();
                assert!(matches!(&welcome, Response::Hello(_)));
                client.write_response(&welcome, server_limit).await.unwrap();
            };
            let (exchange, ()) = tokio::join!(opening, handshake);
            let mut exchange = exchange.map_err(PeerFailure::BeforeDispatch)?;
            let readable = exchange.fixture_read_wakes();
            let relay = tokio::spawn(async move {
                let request = client.read_request(server_limit).await.unwrap();
                assert!(matches!(&request, Request::Query { .. }), "{request:?}");
                upstream
                    .write_request(&request, server_limit)
                    .await
                    .unwrap();
                let result = upstream.read_response(server_limit).await.unwrap();
                assert!(matches!(&result, Response::Outcome(receipt)
                    if receipt.result["delivery_status"] == "submitted"));
                let (release, held) = oneshot::channel();
                ready
                    .send(QueryReady {
                        deadline,
                        readable,
                        release,
                    })
                    .unwrap();
                held.await.unwrap();
                client.write_response(&result, server_limit).await.unwrap();
            });
            let result = exchange.query(recorded, deadline).await;
            relay.await.unwrap();
            server.await.unwrap().unwrap();
            let (query, outcome) = result?;
            Ok(PeerReply {
                query,
                outcome: crate::store::writer::FinalOutcome::peer_receipt(outcome),
            })
        })
    }
}

async fn recovery_after_lookup(late: bool) {
    let mut pair = Pair::new().await;
    let (ready, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let recovery = Arc::new(HeldQuery {
        peer: pair.query.clone(),
        ready,
    });
    pair.engine = Arc::new(
        Arc::try_unwrap(pair.engine)
            .ok()
            .unwrap()
            .with_peer(recovery),
    );

    // Lose one real, committed destination receipt. The only later network
    // request must be the explicit same-ID Query below.
    let (prepared, id) = pair.prepared().await;
    let (dial, mut relay) = Relay::new(&pair, Hold::LostOutcome).await;
    let exchange = pair
        .open(dial, RexAdapter::deadline())
        .await
        .resolve(pair.selector(), RexAdapter::deadline())
        .await
        .unwrap();
    let mut send = Box::pin(pair.engine.submit_prepared_exchange(prepared, exchange));
    tokio::select! {
        signal = &mut relay.held => signal.unwrap(),
        result = &mut send => panic!("did not lose the original receipt: {result:?}"),
    }
    relay.server.await.unwrap().unwrap();
    relay.release.send(()).unwrap();
    let unknown = send.as_mut().await.unwrap();
    drop(send);
    assert_eq!(relay.traffic.await.unwrap(), 1);
    assert_unknown(&unknown);
    pair.engine.writer.ready().await.unwrap();
    assert_eq!(Pair::state(&pair.origin, &id).await.0, "unknown");
    assert_eq!(Pair::state(&pair.destination, &id).await.0, "submitted");
    let events = effects(&pair.destination);
    assert_eq!(events.len(), 3);

    let (lookup_held, lookup_release) = pair.engine.writer.fixture_hold_writes();
    lookup_held.await.unwrap();
    tokio::time::pause();
    let start = Instant::now();
    let outer = start + crate::core::TARGET_SLOT_LIMIT;
    let mut query = Box::pin(tokio::task::unconstrained(
        pair.engine.reconcile(pair.source.clone(), id.clone()),
    ));
    poll_fn(|cx| {
        assert!(query.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert_eq!(
        pair.engine.writer.fixture_queued_writes(),
        1,
        "real lookup was not held"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    lookup_release.send(()).unwrap();
    let held = tokio::select! {
        signal = arrivals.recv() => signal.unwrap(),
        value = &mut query => panic!("Query did not reach its held reply: {value:?}"),
    };
    assert_eq!(held.deadline, start + Duration::from_secs(6));
    assert!(
        held.deadline > outer,
        "inner deadline must expose the outer budget defect"
    );
    let previous = *held.readable.borrow();
    if late {
        tokio::time::advance(
            (outer + Duration::from_millis(1)).saturating_duration_since(Instant::now()),
        )
        .await;
    }
    held.release.send(()).unwrap();
    wait_for_readable(&held.readable, previous).await;
    assert!(Instant::now() < held.deadline);
    if late {
        assert!(Instant::now() > outer);
    } else {
        assert!(Instant::now() < outer);
    }
    let result = query.await.unwrap();
    tokio::time::resume();
    pair.engine.writer.ready().await.unwrap();
    if late {
        assert_eq!(
            result, unknown,
            "late Query changed the original recovery result"
        );
        assert_eq!(
            Pair::state(&pair.origin, &id).await.0,
            "unknown",
            "late Query settled the original attempt"
        );
    } else {
        assert_eq!(result["delivery_status"], "submitted", "{result}");
        assert_eq!(Pair::state(&pair.origin, &id).await.0, "submitted");
    }
    assert_eq!(result["request_id"], id.as_str());
    assert_eq!(result["message_id"], unknown["message_id"]);
    assert_eq!(pair.query.queries.load(Ordering::SeqCst), 1);
    assert_eq!(Pair::state(&pair.destination, &id).await.0, "submitted");
    assert_eq!(
        effects(&pair.destination),
        events,
        "Query emitted more input"
    );
    assert!(effects(&pair.origin).is_empty());
    pair.close().await;
}

#[tokio::test]
async fn rrc4_query_reply_after_outer_deadline_keeps_unknown() {
    Box::pin(recovery_after_lookup(true)).await;
}

#[tokio::test]
async fn rrc4_timely_query_after_lookup_settles_original_result() {
    Box::pin(recovery_after_lookup(false)).await;
}
