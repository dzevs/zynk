use super::*;
use crate::{
    bridge::{
        channel::{Context, OriginExchange},
        PeerClient, PeerFailure, PeerFuture, PeerMessage, PeerReconciliation, PeerReply,
    },
    service::Engine,
    store::writer::{OriginAdmission, OriginDraft, PreparedOrigin},
};
mod adjacent;
mod receipts;
mod recovery_deadline;
mod relay;
use relay::{Hold, Relay};

struct Pair {
    origin: Fixture,
    destination: Fixture,
    engine: Arc<Engine<RexAdapter>>,
    other: Arc<Engine<RexAdapter>>,
    origin_task: crate::store::writer::WriterTask,
    other_task: crate::store::writer::WriterTask,
    context: Context,
    other_context: Context,
    source: crate::authority::VerifiedSender,
    query: Arc<QueryOnly>,
}
struct QueryOnly {
    destination: Arc<Engine<RexAdapter>>,
    context: Context,
    other: Context,
    carrier: crate::bridge::wire::CarrierIds,
    queries: AtomicUsize,
}
impl PeerClient for QueryOnly {
    fn deliver(&self, _: PeerMessage, _: Instant, _: InputEffect) -> PeerFuture<'_> {
        Box::pin(async { panic!("automatic redelivery is forbidden") })
    }
    fn query(&self, recorded: PeerReconciliation) -> PeerFuture<'_> {
        Box::pin(async move {
            self.queries.fetch_add(1, Ordering::SeqCst);
            let (_owned, dial, socket) = link::fixture_pair(self.carrier.clone()).await;
            let deadline = Instant::now() + crate::core::TARGET_SLOT_LIMIT;
            let (answer, served) = tokio::join!(
                async {
                    OriginExchange::open(dial, self.context.clone(), None, deadline)
                        .await
                        .map_err(|_| PeerFailure::Unknown)?
                        .query(recorded, deadline)
                        .await
                },
                self.destination
                    .serve_peer(socket, self.other.clone(), deadline)
            );
            assert!(served.is_ok(), "{served:?}");
            let (query, outcome) = answer?;
            Ok(PeerReply {
                query,
                outcome: crate::store::writer::FinalOutcome::peer_receipt(outcome),
            })
        })
    }
}
impl Pair {
    async fn new() -> Self {
        let origin = Fixture::configured(2, "origin-host", true).await;
        let destination = Fixture::configured(2, "destination-host", true).await;
        for (f, host) in [(&origin, "destination-host"), (&destination, "origin-host")] {
            {
                let mut model = f.model.lock().unwrap();
                model["peer"]["host_id"] = host.into();
                model["peer"]["instance_id"] = "instance".into();
            }
            f.publish_model();
        }
        let (engine, origin_task, id) = real_engine(&origin, "origin-store").await;
        let (other, other_task, other_id) = real_engine(&destination, "destination-store").await;
        let facts = origin
            .adapter
            .inspect_link(
                link::LinkSide::Holder {
                    label: "owned-peer",
                    owned_session: "session:00000000-0000-0000-0000-000000000001",
                },
                &origin.paths,
                RexAdapter::deadline(),
                None,
            )
            .await
            .unwrap();
        let other_facts = destination
            .adapter
            .inspect_link(
                link::LinkSide::Attached,
                &destination.paths,
                RexAdapter::deadline(),
                None,
            )
            .await
            .unwrap();
        let context = Context::checked(&facts, &id, &other_id.zynk_instance_id).unwrap();
        let other_context =
            Context::checked(&other_facts, &other_id, &id.zynk_instance_id).unwrap();
        let source = fixture_read_sender(origin.adapter.clone(), origin.roots[0])
            .await
            .unwrap();
        let other = Arc::new(other);
        let query = Arc::new(QueryOnly {
            destination: other.clone(),
            context: context.clone(),
            other: other_context.clone(),
            carrier: facts.carrier().clone(),
            queries: AtomicUsize::new(0),
        });
        let engine = Arc::new(engine.with_peer(query.clone()));
        Self {
            origin,
            destination,
            engine,
            other,
            origin_task,
            other_task,
            context,
            other_context,
            source,
            query,
        }
    }
    fn selector(&self) -> String {
        "destination-host/rex/block:00000000-0000-0000-0000-000000000011".into()
    }
    async fn prepared(&self) -> (PreparedOrigin, crate::core::request_id::RequestId) {
        let input = submission(&self.engine.writer);
        let id = input.request_id.clone();
        let OriginAdmission::New(prepared) = self
            .engine
            .writer
            .prepare_origin(OriginDraft {
                source: self.source.clone(),
                input,
                selector: self.selector(),
            })
            .await
            .unwrap()
        else {
            panic!("new request")
        };
        (prepared, id)
    }
    async fn sockets(&self) -> (TestTempDir, link::CarrierSocket, link::CarrierSocket) {
        link::fixture_pair(self.query.carrier.clone()).await
    }
    async fn state(
        fixture: &Fixture,
        id: &crate::core::request_id::RequestId,
    ) -> (String, Option<String>) {
        let mut conn =
            crate::store::db::open_query_readonly_at(&fixture.temp.path().join("messages.db"))
                .await
                .unwrap();
        let result = sqlx::query_as("SELECT state,message_id FROM v4_attempts WHERE request_id=?")
            .bind(id.as_str())
            .fetch_one(&mut conn)
            .await
            .unwrap();
        use sqlx::Connection;
        conn.close().await.unwrap();
        result
    }

    async fn open(&self, dial: link::CarrierSocket, deadline: Instant) -> OriginExchange {
        OriginExchange::open(dial, self.context.clone(), None, deadline)
            .await
            .unwrap()
    }
    async fn close(self) {
        self.engine.shutdown().await.unwrap();
        self.other.shutdown().await.unwrap();
        drop(self.engine);
        drop(self.query);
        drop(self.other);
        self.origin_task.join().await.unwrap();
        self.other_task.join().await.unwrap();
        self.origin.close().await;
        self.destination.close().await;
    }
}
fn effects(f: &Fixture) -> Vec<Value> {
    f.frames
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f["method"] == "block.event")
        .cloned()
        .collect()
}

use super::super::super::super::test_readiness::wait_for_readable;

fn assert_unknown(result: &Value) {
    assert_eq!(result["error"]["code"], "delivery_unknown", "{result}");
    assert_eq!(result["error"]["context"]["effect"], "unknown", "{result}");
    assert!(
        result.get("proof").is_none() && result.get("delivery_status").is_none(),
        "{result}"
    );
}
