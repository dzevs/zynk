use super::*;
use crate::bridge::{
    PeerClient, PeerFailure, PeerFuture, PeerMessage, PeerReconciliation, PeerReply,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub(super) struct FakePeer {
    destination: Arc<Engine<FakeAdapter>>,
    pub(super) delivered: AtomicUsize,
    queries: AtomicUsize,
    lose_reply: AtomicBool,
    refusal: Mutex<Option<&'static str>>,
    query_behavior: Mutex<Option<&'static str>>,
}
impl FakePeer {
    pub(super) fn new(destination: Arc<Engine<FakeAdapter>>) -> Self {
        Self {
            destination,
            delivered: AtomicUsize::new(0),
            queries: AtomicUsize::new(0),
            lose_reply: AtomicBool::new(false),
            refusal: Mutex::new(None),
            query_behavior: Mutex::new(None),
        }
    }
}
impl PeerClient for FakePeer {
    fn deliver(&self, copy: PeerMessage, deadline: Instant, effect: InputEffect) -> PeerFuture<'_> {
        Box::pin(async move {
            if let Some(code) = *self.refusal.lock().unwrap() {
                return Err(PeerFailure::Refused(refusal(code)));
            }
            if Instant::now() >= deadline {
                return Err(PeerFailure::Refused(deadline_error()));
            }
            effect.mark_written();
            self.delivered.fetch_add(1, Ordering::SeqCst);
            let query = copy.query().unwrap();
            let result = self
                .destination
                .receive_peer(crate::bridge::AdmittedPeer::fixture(copy))
                .await
                .map_err(|_| PeerFailure::Unknown)?;
            if self.lose_reply.load(Ordering::SeqCst) {
                return Err(PeerFailure::Unknown);
            }
            Ok(PeerReply::fixture(query, &result))
        })
    }
    fn query(&self, recorded: PeerReconciliation) -> PeerFuture<'_> {
        Box::pin(async move {
            self.queries.fetch_add(1, Ordering::SeqCst);
            let behavior = *self.query_behavior.lock().unwrap();
            if behavior == Some("absent") {
                return Err(PeerFailure::Unknown);
            }
            if behavior == Some("unreachable") {
                return Err(PeerFailure::Refused(refusal("peer_zynk_unavailable")));
            }
            let PeerReconciliation {
                key: query,
                binding,
            } = recorded;
            match self.destination.writer.peer_result(query.clone()).await {
                Ok(Some(result)) => {
                    assert_eq!(result["from"]["terminal_id"], binding.source.anchor_id());
                    assert_eq!(result["to"]["terminal_id"], binding.target.anchor_id());
                    let mut reply = PeerReply::fixture(query, &result);
                    if behavior == Some("misrouted") {
                        reply.query.fingerprint = "0".repeat(64);
                    }
                    Ok(reply)
                }
                _ => Err(PeerFailure::Unknown),
            }
        })
    }
}

#[tokio::test]
async fn m3_origin_ledger_is_committed_before_submit_and_records_only_the_peer_proof() {
    use crate::{
        adapters::rex::link::fixture_pair,
        bridge::{
            channel::{Context, OriginExchange},
            wire::{CarrierIds, Hello, Receipt, Request, Response, Role, Scope},
        },
        store::writer::{OriginAdmission, OriginDraft},
    };
    let (_temp, engine, adapter, task) = fixture().await;
    let send = send(&engine);
    let id = send.input.request_id.clone();
    let reconciler = send.source.clone();
    let source = send.source.endpoint();
    let mut target = crate::core::endpoint::fixture_key("dest");
    target.backend_host_id = "remote-host".into();
    let party = target.party(Some("pi".into()));
    let local = Scope {
        host_id: source.backend_host_id.clone(),
        rex_instance_id: source.backend_instance_id.clone(),
        zynk_instance_id: "instance".into(),
    };
    let remote = Scope {
        host_id: target.backend_host_id.clone(),
        rex_instance_id: target.backend_instance_id.clone(),
        zynk_instance_id: "remote-instance".into(),
    };
    let carrier = CarrierIds {
        session: "session:00000000-0000-0000-0000-000000000001".into(),
        dial: "block:00000000-0000-0000-0000-000000000001".into(),
        listen: "block:00000000-0000-0000-0000-000000000002".into(),
        owner: "client:00000000-0000-0000-0000-000000000001".into(),
    };
    let config = Context {
        local,
        role: Role::Holder,
        carrier: carrier.clone(),
        peer_instance: remote.zynk_instance_id.clone(),
        independently_observed_rex: Some((remote.host_id.clone(), remote.rex_instance_id.clone())),
    };
    let selector = target.address();
    let OriginAdmission::New(prepared) = engine
        .writer
        .prepare_origin(OriginDraft {
            source: send.source,
            selector: selector.clone(),
            input: send.input,
        })
        .await
        .unwrap()
    else {
        panic!("new origin request did not get a reservation")
    };
    let (_socket_dir, dial, mut peer) = fixture_pair(carrier).await;
    let deadline = Instant::now() + TARGET_SLOT_LIMIT;
    let (outcome, ()) = tokio::join!(
        async {
            let resolved = OriginExchange::open(dial, config, None, deadline)
                .await
                .unwrap()
                .resolve(selector, deadline)
                .await
                .unwrap();
            engine.submit_prepared_exchange(prepared, resolved).await
        },
        async {
            let Request::Hello(hello) = peer.read_request(deadline).await.unwrap() else {
                panic!()
            };
            assert!(engine
                .writer
                .recorded_request(id.clone())
                .await
                .unwrap()
                .unwrap()
                .message_id
                .is_none());
            peer.write_response(
                &Response::Hello(Hello {
                    from: hello.to.clone(),
                    to: hello.from.clone(),
                    role: Role::Attached,
                    carrier: hello.carrier,
                }),
                deadline,
            )
            .await
            .unwrap();
            assert!(matches!(
                peer.read_request(deadline).await.unwrap(),
                Request::Resolve { .. }
            ));
            peer.write_response(
                &Response::Resolved {
                    key: target,
                    party: Box::new(party),
                },
                deadline,
            )
            .await
            .unwrap();
            let Request::Submit {
                fingerprint, copy, ..
            } = peer.read_request(deadline).await.unwrap()
            else {
                panic!("expected one prepared Submit")
            };
            let key =
                crate::bridge::wire::check_submit(&copy, &fingerprint, &hello.from, &hello.to)
                    .unwrap();
            let committed = engine
                .writer
                .recorded_request(id.clone())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                committed.message_id.as_deref(),
                Some(copy.message_id.as_str())
            );
            let reconciliation = engine
                .writer
                .reconciliation(reconciler, id.clone())
                .await
                .unwrap();
            let recorded = reconciliation.peer.expect("sealed reconciliation binding");
            assert_eq!(recorded.key, key);
            assert_eq!(recorded.binding.source, copy.source);
            assert_eq!(recorded.binding.target, copy.target);
            assert!(adapter.writes.lock().unwrap().is_empty());
            let result = serde_json::json!({
                "result":"ok", "command":copy.command.as_str(), "message_id":copy.message_id,
                "request_id":copy.request_id,"body_hash":copy.body_hash,"from":copy.from,"to":copy.to,
                "delivery_status":"submitted","target_resolution":"resolved",
                "proof":{"proof_source":"rex.block.event+send-key"},
                "submitted_at":"2026-12-11T00:00:00Z","next":"the destination accepted"
            });
            peer.write_response(&Response::Outcome(Receipt { key, result }), deadline)
                .await
                .unwrap();
        }
    );
    let outcome = outcome.unwrap();
    assert_eq!(outcome["delivery_status"], "submitted");
    assert_eq!(outcome["proof"]["proof_source"], "rex.block.event+send-key");
    assert_eq!(outcome["proof"]["destination_attested"], true);
    assert!(adapter.writes.lock().unwrap().is_empty());
    let record = engine.writer.recorded_request(id).await.unwrap().unwrap();
    assert_eq!(record.value, outcome);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_peer_slot_expired_before_destination_admission_writes_no_row() {
    let (_temp, engine, adapter, task) = fixture().await;
    let message = crate::store::writer::peer::tests::message();
    let copy = crate::bridge::AdmittedPeer::fixture(message.clone());
    let outcome = engine.receive_peer_until(copy, Instant::now()).await;
    let mut conn = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_attempts")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    assert_eq!(outcome.unwrap_err().code, "deadline_exceeded");
    assert_eq!(count, 0);
    assert!(adapter.writes.lock().unwrap().is_empty());
    let next = engine
        .receive_peer(crate::bridge::AdmittedPeer::fixture(message))
        .await
        .unwrap();
    assert_eq!(next["delivery_status"], "submitted");
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_peer_slot_destination_releases_at_the_earlier_deadline_before_input() {
    use std::time::Duration;
    let (_temp, engine, adapter, task) = fixture().await;
    let new_copy =
        || crate::bridge::AdmittedPeer::fixture(crate::store::writer::peer::tests::message());
    adapter.hang_validate.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(2);
    let job = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.receive_peer_until(new_copy(), deadline).await })
    };
    tokio::time::timeout(Duration::from_secs(1), adapter.hung.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(2100)).await;
    tokio::time::resume();
    let stopped = tokio::time::timeout(Duration::from_secs(1), job)
        .await
        .expect("the receiver must not reset its received deadline to five seconds")
        .unwrap()
        .unwrap();
    assert_eq!(stopped["error"]["code"], "deadline_exceeded");
    assert_eq!(stopped["error"]["context"]["effect"], "not_submitted");
    assert!(adapter.writes.lock().unwrap().is_empty());
    adapter.hang_validate.store(false, Ordering::SeqCst);
    let next = engine.receive_peer(new_copy()).await.unwrap();
    assert_eq!(next["delivery_status"], "submitted");
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_last_slice_origin_slot_releases_on_missing_ack_and_retry_only_queries() {
    struct HoldFirstAck {
        inner: FakePeer,
        observed: Semaphore,
        first: AtomicBool,
    }
    impl PeerClient for HoldFirstAck {
        fn deliver(
            &self,
            copy: PeerMessage,
            deadline: Instant,
            effect: InputEffect,
        ) -> PeerFuture<'_> {
            Box::pin(async move {
                let outcome = self.inner.deliver(copy, deadline, effect).await?;
                if self.first.swap(false, Ordering::SeqCst) {
                    self.observed.add_permits(1);
                    std::future::pending().await
                } else {
                    Ok(outcome)
                }
            })
        }
        fn query(&self, recorded: PeerReconciliation) -> PeerFuture<'_> {
            self.inner.query(recorded)
        }
    }
    let (_ot, origin, ob, ow) = fixture().await;
    let (_dt, destination, db, dw) = fixture_for("remote-host").await;
    let peer = Arc::new(HoldFirstAck {
        inner: FakePeer::new(destination.clone()),
        observed: Semaphore::new(0),
        first: AtomicBool::new(true),
    });
    let origin = Arc::new(
        Arc::try_unwrap(origin)
            .ok()
            .unwrap()
            .with_peer(peer.clone()),
    );
    let remote_send = || {
        let mut input = send(&origin);
        let mut key = crate::core::endpoint::fixture_key("b");
        key.backend_host_id = "remote-host".into();
        input.target =
            ResolvedTarget::from_backend(key.clone(), key.party(Some("pi".into()))).unwrap();
        input
    };
    let first = remote_send();
    let (sender, id) = (first.source.clone(), first.input.request_id.clone());
    let job = {
        let origin = origin.clone();
        tokio::spawn(async move { origin.submit(first).await })
    };
    let wait = std::time::Duration::from_secs(1);
    tokio::time::timeout(wait, peer.observed.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let queued_send = remote_send();
    let e = origin.clone();
    let mut queued = tokio::spawn(async move { e.submit(queued_send).await });
    assert!(
        super::waiting::waiting_or_result(&origin, &mut queued, 1)
            .await
            .is_none(),
        "a concurrent send must wait instead of refusing immediately"
    );
    assert_eq!(peer.inner.delivered.load(Ordering::SeqCst), 1);
    tokio::time::pause();
    tokio::time::advance(TARGET_SLOT_LIMIT + std::time::Duration::from_millis(1)).await;
    tokio::time::resume();
    let unknown = tokio::time::timeout(wait, job)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(unknown["error"]["code"], "delivery_unknown");
    assert_eq!(unknown["error"]["context"]["effect"], "unknown");
    assert!(unknown.get("proof").is_none());
    let queued = tokio::time::timeout(wait, queued)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(queued["delivery_status"], "submitted");
    assert_ne!(queued["message_id"], unknown["message_id"]);
    let next = origin.submit(remote_send()).await.unwrap();
    assert_eq!(next["delivery_status"], "submitted");
    assert_ne!(next["message_id"], unknown["message_id"]);
    let observed = origin.reconcile(sender, id).await.unwrap();
    assert_eq!(observed["delivery_status"], "submitted");
    assert_eq!(observed["message_id"], unknown["message_id"]);
    assert_eq!(peer.inner.delivered.load(Ordering::SeqCst), 3);
    assert_eq!(peer.inner.queries.load(Ordering::SeqCst), 1);
    assert!(ob.writes.lock().unwrap().is_empty());
    assert_eq!(db.writes.lock().unwrap().len(), 3);
    drop(origin);
    drop(peer);
    drop(destination);
    ow.join().await.unwrap();
    dw.join().await.unwrap();
}

#[tokio::test]
async fn peer_engine_origin_uses_two_ledgers_and_only_the_destination_types() {
    two_ledger_profiles(Some("pi"), Some("pi"), false).await;
}

#[tokio::test]
async fn pane_identity_pi05_agy_pi_and_plain_profiles_match_on_both_ledgers() {
    for (source, target) in [
        (Some("agy"), Some("pi")),
        (Some("pi"), Some("agy")),
        (None, Some("agy")),
        (Some("agy"), None),
        (None, None),
    ] {
        two_ledger_profiles(source, target, false).await;
    }
}

#[tokio::test]
async fn pane_identity_d2_05_cross_kind_lost_ack_only_queries_the_original_effect() {
    for (source, target) in [(Some("agy"), Some("pi")), (Some("pi"), Some("agy"))] {
        two_ledger_profiles(source, target, true).await;
    }
}

async fn two_ledger_profiles(source_kind: Option<&str>, target_kind: Option<&str>, lost_ack: bool) {
    let (_ot, origin, ob, ow) = fixture().await;
    let (_dt, destination, db, dw) = fixture_for("remote-host").await;
    let peer = Arc::new(FakePeer::new(destination.clone()));
    peer.lose_reply.store(lost_ack, Ordering::SeqCst);
    let origin = Arc::new(
        Arc::try_unwrap(origin)
            .ok()
            .unwrap()
            .with_peer(peer.clone()),
    );
    let mut input = send(&origin);
    input.source = fixture_sender("a", source_kind);
    let mut key = crate::core::endpoint::fixture_key("b");
    key.backend_host_id = "remote-host".into();
    input.target =
        ResolvedTarget::from_backend(key.clone(), key.party(target_kind.map(str::to_owned)))
            .unwrap();
    let expected_source = input.source.party().clone();
    let expected_target = input.target.party().clone();
    let expected_request = input.input.request_id.as_str().to_owned();
    let first = origin.submit(input.clone()).await.unwrap();
    let value = if lost_ack {
        assert_eq!(first["error"]["code"], "delivery_unknown");
        assert_eq!(first["error"]["context"]["effect"], "unknown");
        assert!(first.get("proof").is_none());
        assert_eq!(origin.submit(input.clone()).await.unwrap(), first);
        assert_eq!(peer.delivered.load(Ordering::SeqCst), 1);
        assert_eq!(peer.queries.load(Ordering::SeqCst), 0);
        peer.lose_reply.store(false, Ordering::SeqCst);
        let recovered = origin
            .reconcile(input.source.clone(), input.input.request_id.clone())
            .await
            .unwrap();
        assert_eq!(recovered["message_id"], first["message_id"]);
        assert_eq!(recovered["request_id"], first["request_id"]);
        assert_eq!(peer.queries.load(Ordering::SeqCst), 1);
        recovered
    } else {
        first
    };
    assert_eq!(value["request_id"], expected_request);
    let expected_message = value["message_id"].as_str().unwrap().to_owned();
    assert_eq!(value["delivery_status"], "submitted");
    assert_eq!(
        value["from"],
        serde_json::to_value(&expected_source).unwrap()
    );
    assert_eq!(value["to"], serde_json::to_value(&expected_target).unwrap());
    assert_eq!(
        peer.delivered.load(Ordering::SeqCst),
        1,
        "origin must contact the peer after recording its own attempt"
    );
    assert!(
        ob.writes.lock().unwrap().is_empty(),
        "an origin never types a remote message through its local adapter"
    );
    assert_eq!(db.writes.lock().unwrap().len(), 1);
    assert_eq!(origin.submit(input).await.unwrap(), value);
    assert_eq!(peer.delivered.load(Ordering::SeqCst), 1);
    let mut a = crate::store::db::open_query_readonly_at(&ob.path)
        .await
        .unwrap();
    let mut b = crate::store::db::open_query_readonly_at(&db.path)
        .await
        .unwrap();
    let sql = "SELECT id,body,body_hash,derived_parent_id,meta_json FROM messages ORDER BY id";
    type CopyRow = (String, String, String, Option<String>, String);
    assert_eq!(
        sqlx::query_as::<_, CopyRow>(sql)
            .fetch_all(&mut a)
            .await
            .unwrap(),
        sqlx::query_as::<_, CopyRow>(sql)
            .fetch_all(&mut b)
            .await
            .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT role FROM v4_attempts")
            .fetch_one(&mut a)
            .await
            .unwrap(),
        "origin"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT role FROM v4_attempts")
            .fetch_one(&mut b)
            .await
            .unwrap(),
        "destination"
    );
    type Participant = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let sql = "SELECT agent_label,pane_id,terminal_id,agent_session_source,agent_session_kind,agent_session_value FROM conversation_participants ORDER BY terminal_id";
    let origin_rows = sqlx::query_as::<_, Participant>(sql)
        .fetch_all(&mut a)
        .await
        .unwrap();
    let destination_rows = sqlx::query_as::<_, Participant>(sql)
        .fetch_all(&mut b)
        .await
        .unwrap();
    assert_eq!(origin_rows, destination_rows);
    assert_eq!(origin_rows.len(), 2);
    for party in [&expected_source, &expected_target] {
        let row = origin_rows
            .iter()
            .find(|row| Some(&row.2) == party.terminal_id.as_ref())
            .unwrap();
        assert_eq!(
            &row.0,
            &party
                .agent
                .clone()
                .unwrap_or_else(|| format!("pane:{}", party.pane.as_ref().unwrap()))
        );
        assert_eq!(Some(&row.1), party.pane.as_ref());
        assert_eq!((&row.3, &row.4, &row.5), (&None, &None, &None));
    }
    for reader in [&mut a, &mut b] {
        let (request, message): (String, String) =
            sqlx::query_as("SELECT request_id,message_id FROM v4_attempts")
                .fetch_one(&mut *reader)
                .await
                .unwrap();
        assert_eq!(request, expected_request);
        assert_eq!(message, expected_message);
        let (message, from, to): (String, String, String) = sqlx::query_as(
            "SELECT m.id, json_array(p.agent_label,p.pane_id,p.terminal_id,p.agent_session_source,p.agent_session_kind,p.agent_session_value), json_array(q.agent_label,q.pane_id,q.terminal_id,q.agent_session_source,q.agent_session_kind,q.agent_session_value) FROM messages m JOIN conversation_participants p ON p.id=m.from_participant_id JOIN conversation_participants q ON q.id=m.to_participant_id"
        ).fetch_one(&mut *reader).await.unwrap();
        assert_eq!(message, expected_message);
        for (party, actual) in [(&expected_source, from), (&expected_target, to)] {
            let label = party
                .agent
                .clone()
                .unwrap_or_else(|| format!("pane:{}", party.pane.as_ref().unwrap()));
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&actual).unwrap(),
                serde_json::json!([label, party.pane, party.terminal_id, null, null, null])
            );
        }
        let (source, target): (String, String) =
            sqlx::query_as("SELECT source_anchor_id,target_anchor_id FROM v4_attempts")
                .fetch_one(reader)
                .await
                .unwrap();
        assert_eq!(
            Some(source.as_str()),
            expected_source.terminal_id.as_deref()
        );
        assert_eq!(
            Some(target.as_str()),
            expected_target.terminal_id.as_deref()
        );
    }
    a.close().await.unwrap();
    b.close().await.unwrap();
    drop(origin);
    drop(peer);
    drop(destination);
    ow.join().await.unwrap();
    dw.join().await.unwrap();
}

#[tokio::test]
async fn peer_engine_lost_reply_is_unknown_and_explicit_reconciliation_only_queries() {
    let (_ot, origin, ob, ow) = fixture().await;
    let (_dt, destination, db, dw) = fixture_for("remote-host").await;
    let peer = Arc::new(FakePeer::new(destination.clone()));
    peer.lose_reply.store(true, Ordering::SeqCst);
    let origin = Arc::new(
        Arc::try_unwrap(origin)
            .ok()
            .unwrap()
            .with_peer(peer.clone()),
    );
    let mut input = send(&origin);
    let mut key = crate::core::endpoint::fixture_key("b");
    key.backend_host_id = "remote-host".into();
    input.target = ResolvedTarget::from_backend(key.clone(), key.party(Some("pi".into()))).unwrap();
    let unknown = origin.submit(input.clone()).await.unwrap();
    assert_eq!(unknown["error"]["code"], "delivery_unknown");
    assert_eq!(unknown["error"]["context"]["effect"], "unknown");
    assert!(unknown.get("proof").is_none());
    assert_eq!(db.writes.lock().unwrap().len(), 1);
    peer.lose_reply.store(false, Ordering::SeqCst);
    assert_eq!(origin.submit(input.clone()).await.unwrap(), unknown);
    assert_eq!(peer.delivered.load(Ordering::SeqCst), 1);
    assert_eq!(
        origin
            .reconcile(
                fixture_sender("other", Some("pi")),
                input.input.request_id.clone()
            )
            .await
            .unwrap_err()
            .code,
        "request_conflict"
    );
    assert_eq!(peer.queries.load(Ordering::SeqCst), 0);
    for behavior in ["absent", "unreachable", "misrouted"] {
        *peer.query_behavior.lock().unwrap() = Some(behavior);
        assert_eq!(
            origin
                .reconcile(input.source.clone(), input.input.request_id.clone())
                .await
                .unwrap(),
            unknown,
            "{behavior} cannot establish the old effect"
        );
    }
    *peer.query_behavior.lock().unwrap() = None;
    let reconciled = origin
        .reconcile(input.source.clone(), input.input.request_id.clone())
        .await
        .expect("explicit reconciliation must query the peer stored result without dispatch");
    assert_eq!(reconciled["delivery_status"], "submitted");
    assert_eq!(reconciled["message_id"], unknown["message_id"]);
    assert_eq!(reconciled["socket_namespace"], unknown["socket_namespace"]);
    assert_eq!(peer.delivered.load(Ordering::SeqCst), 1);
    assert_eq!(peer.queries.load(Ordering::SeqCst), 4);
    assert_eq!(db.writes.lock().unwrap().len(), 1);
    assert!(ob.writes.lock().unwrap().is_empty());
    assert_eq!(
        origin
            .reconcile(input.source, input.input.request_id)
            .await
            .unwrap(),
        reconciled
    );
    assert_eq!(peer.queries.load(Ordering::SeqCst), 4);
    drop(origin);
    drop(peer);
    drop(destination);
    ow.join().await.unwrap();
    dw.join().await.unwrap();
}

#[tokio::test]
async fn peer_engine_destination_records_before_one_input_and_duplicate_never_retypes() {
    let (_temp, engine, adapter, task) = fixture().await;
    let copy = crate::bridge::AdmittedPeer::fixture(crate::store::writer::peer::tests::message());
    let frame = copy.message.clone();
    let sent = engine
        .receive_peer(copy.clone())
        .await
        .expect("destination copy must use the shared bounded engine");
    assert_eq!(sent["message_id"], frame.message_id);
    assert_eq!(sent["body_hash"], frame.body_hash);
    assert_eq!(sent["delivery_status"], "submitted");
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    assert!(adapter.writes.lock().unwrap()[0].ends_with(&frame.body));
    assert_eq!(engine.receive_peer(copy).await.unwrap(), sent);
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn peer_engine_prerequisites_fail_locally_without_contact_input_or_later_replay() {
    let (_ot, origin, ob, ow) = fixture().await;
    let (_dt, destination, db, dw) = fixture_for("remote-host").await;
    let peer = Arc::new(FakePeer::new(destination.clone()));
    let origin = Arc::new(
        Arc::try_unwrap(origin)
            .ok()
            .unwrap()
            .with_peer(peer.clone()),
    );
    let mut rejected = Vec::new();
    for code in [
        "backend_host_unregistered",
        "backend_host_unreachable",
        "peer_zynk_unavailable",
    ] {
        *peer.refusal.lock().unwrap() = Some(code);
        let mut input = send(&origin);
        let mut key = crate::core::endpoint::fixture_key("b");
        key.backend_host_id = "remote-host".into();
        input.target =
            ResolvedTarget::from_backend(key.clone(), key.party(Some("pi".into()))).unwrap();
        let value = origin.submit(input.clone()).await.unwrap();
        assert_eq!(value["error"]["code"], code);
        assert_eq!(value["error"]["context"]["effect"], "not_submitted");
        assert!(value.get("delivery_status").is_none());
        assert!(value.get("proof").is_none());
        rejected.push((input, value));
    }
    assert_eq!(peer.delivered.load(Ordering::SeqCst), 0);
    assert!(ob.writes.lock().unwrap().is_empty());
    assert!(db.writes.lock().unwrap().is_empty());
    *peer.refusal.lock().unwrap() = None;
    for (input, value) in rejected {
        assert_eq!(origin.submit(input).await.unwrap(), value);
    }
    assert_eq!(peer.delivered.load(Ordering::SeqCst), 0);
    let mut read = crate::store::db::open_query_readonly_at(&ob.path)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_attempts WHERE state='failed'")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        3
    );
    read.close().await.unwrap();
    drop(origin);
    drop(peer);
    drop(destination);
    ow.join().await.unwrap();
    dw.join().await.unwrap();
}

#[tokio::test]
async fn peer_engine_destination_blocked_force_and_live_target_fences_use_the_same_attempt_path() {
    let (_temp, engine, adapter, task) = fixture().await;
    for kind in ["permission", "question", "auth"] {
        *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
            state: "blocked".into(),
            kind: Some(kind.into()),
            msg: Some("answer this dialog".into()),
        }));
        let mut copy =
            crate::bridge::AdmittedPeer::fixture(crate::store::writer::peer::tests::message());
        let result = engine.receive_peer(copy.clone()).await.unwrap();
        assert_eq!(result["error"]["code"], "agent_blocked");
        assert!(adapter.writes.lock().unwrap().is_empty());
        copy.message.force = true;
        assert_eq!(
            engine.receive_peer(copy).await.unwrap_err().code,
            "request_conflict"
        );
    }
    let mut forced =
        crate::bridge::AdmittedPeer::fixture(crate::store::writer::peer::tests::message());
    forced.message.force = true;
    let result = engine.receive_peer(forced).await.unwrap();
    assert_eq!(result["delivery_status"], "submitted");
    assert_eq!(result["force"], true);
    assert_eq!(result["status_override"]["kind"], "auth");
    *adapter.valid.lock().unwrap() = false;
    let mut invalid =
        crate::bridge::AdmittedPeer::fixture(crate::store::writer::peer::tests::message());
    invalid.message.force = true;
    assert_eq!(
        engine.receive_peer(invalid).await.unwrap()["error"]["code"],
        "target_identity_unverified"
    );
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn peer_engine_destination_unknown_releases_the_same_slot_for_local_and_new_peer_sends() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.behavior.lock().unwrap() = Behavior::LostAck;
    let old = crate::bridge::AdmittedPeer::fixture(crate::store::writer::peer::tests::message());
    let clone = engine.clone();
    let original = old.clone();
    let pending = tokio::spawn(async move { clone.receive_peer(original).await });
    adapter.started.acquire().await.unwrap().forget();
    let e = engine.clone();
    let queued_send = send(&engine);
    let mut queued = tokio::spawn(async move { e.submit(queued_send).await });
    assert!(
        super::waiting::waiting_or_result(&engine, &mut queued, 1)
            .await
            .is_none(),
        "the local caller must wait for the destination slot"
    );
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    *adapter.behavior.lock().unwrap() = Behavior::Accepted;
    tokio::time::pause();
    tokio::time::advance(TARGET_SLOT_LIMIT).await;
    tokio::time::resume();
    let unknown = pending.await.unwrap().unwrap();
    assert_eq!(unknown["error"]["code"], "delivery_unknown");
    let queued = queued.await.unwrap().unwrap();
    assert_eq!(queued["delivery_status"], "submitted");
    assert_eq!(adapter.writes.lock().unwrap().len(), 2);
    assert_eq!(engine.receive_peer(old).await.unwrap(), unknown);
    assert_eq!(
        adapter.writes.lock().unwrap().len(),
        2,
        "reconcile must not retype"
    );
    assert_eq!(
        engine.submit(send(&engine)).await.unwrap()["delivery_status"],
        "submitted"
    );
    assert_eq!(
        engine
            .receive_peer(crate::bridge::AdmittedPeer::fixture(
                crate::store::writer::peer::tests::message()
            ))
            .await
            .unwrap()["delivery_status"],
        "submitted"
    );
    assert_eq!(adapter.writes.lock().unwrap().len(), 4);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn peer_engine_fresh_destination_accepts_the_next_send_with_an_external_parent_and_own_order()
{
    let (_ot, origin, ob, ow) = fixture().await;
    // The origin retains the last peer message while the destination starts
    // with a fresh store, as after an explicit adopt or lost NORMAL commits.
    let mut earlier = crate::store::writer::peer::tests::message();
    let mut remote = crate::core::endpoint::fixture_key("b");
    remote.backend_host_id = "remote-host".into();
    let sender = crate::authority::fixture_sender_from_key(remote.clone(), Some("pi"));
    earlier.source = remote.clone();
    earlier.from = sender.party().clone();
    earlier.source_identity = sender.identity().clone();
    earlier.origin_backend_host_id = "remote-host".into();
    earlier.origin_zynk_instance_id = "remote-instance".into();
    let local = fixture_target("a");
    earlier.target = local.key().clone();
    earlier.to = local.party().clone();
    let old_id = earlier.message_id.clone();
    assert_eq!(
        origin
            .receive_peer(crate::bridge::AdmittedPeer::fixture(earlier))
            .await
            .unwrap()["delivery_status"],
        "submitted"
    );
    let (_dt, destination, db, dw) = fixture_for("remote-host").await;
    let peer = Arc::new(FakePeer::new(destination.clone()));
    let origin = Arc::new(
        Arc::try_unwrap(origin)
            .ok()
            .unwrap()
            .with_peer(peer.clone()),
    );
    let mut input = send(&origin);
    input.target =
        ResolvedTarget::from_backend(remote.clone(), remote.party(Some("pi".into()))).unwrap();
    input.input.command = SendCommand::ZynkReply;
    input.input.trace = Some(crate::core::message::TraceSpec::Inherit);
    let sent = origin.submit(input).await.unwrap();
    assert_eq!(sent["delivery_status"], "submitted");
    assert_eq!(sent["derived_parent_id"], old_id);
    assert!(sent.get("parent_location").is_none());
    let id = sent["message_id"].as_str().unwrap();
    let mut a = crate::store::db::open_query_readonly_at(&ob.path)
        .await
        .unwrap();
    let mut b = crate::store::db::open_query_readonly_at(&db.path)
        .await
        .unwrap();
    let external: String =
        sqlx::query_scalar("SELECT parent_id FROM v4_external_parents WHERE message_id=?")
            .bind(id)
            .fetch_one(&mut b)
            .await
            .unwrap();
    assert_eq!(external, old_id);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages")
            .fetch_one(&mut b)
            .await
            .unwrap(),
        1,
        "no placeholder ancestor"
    );
    let origin_order: i64 =
        sqlx::query_scalar("SELECT local_order FROM v4_attempts WHERE message_id=?")
            .bind(id)
            .fetch_one(&mut a)
            .await
            .unwrap();
    let dest_order: i64 =
        sqlx::query_scalar("SELECT local_order FROM v4_attempts WHERE message_id=?")
            .bind(id)
            .fetch_one(&mut b)
            .await
            .unwrap();
    assert_eq!(
        (origin_order, dest_order),
        (2, 1),
        "each ledger allocates its own order"
    );
    let destination_record: String =
        sqlx::query_scalar("SELECT result_json FROM v4_attempts WHERE message_id=?")
            .bind(id)
            .fetch_one(&mut b)
            .await
            .unwrap();
    let destination_record: serde_json::Value = serde_json::from_str(&destination_record).unwrap();
    assert_eq!(destination_record["derived_parent_id"], old_id);
    assert_eq!(destination_record["parent_location"], "origin_only");
    for read in [&mut a, &mut b] {
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT json_extract(meta_json,'$.trace_id') FROM messages WHERE id=?"
            )
            .bind(id)
            .fetch_one(read)
            .await
            .unwrap(),
            "peer-trace"
        );
    }
    assert_eq!(db.writes.lock().unwrap().len(), 1);
    assert_eq!(ob.writes.lock().unwrap().len(), 1);
    a.close().await.unwrap();
    b.close().await.unwrap();
    drop(origin);
    drop(peer);
    drop(destination);
    ow.join().await.unwrap();
    dw.join().await.unwrap();
}

#[tokio::test]
async fn peer_engine_force_keeps_the_receiving_status_audit_and_header_configuration() {
    let (_ot, origin, ob, ow) = fixture().await;
    let (_dt, destination, db, dw) = fixture_for("remote-host").await;
    let mut destination = Arc::try_unwrap(destination).ok().unwrap();
    destination.header.style = HeaderStyle::Full;
    let destination = Arc::new(destination);
    *db.state.lock().unwrap() = Ok(Some(ProgramStatus {
        state: "blocked".into(),
        kind: Some("permission".into()),
        msg: Some("waiting for permission".into()),
    }));
    let peer = Arc::new(FakePeer::new(destination.clone()));
    let origin = Arc::new(
        Arc::try_unwrap(origin)
            .ok()
            .unwrap()
            .with_peer(peer.clone()),
    );
    let mut input = send(&origin);
    let mut key = crate::core::endpoint::fixture_key("b");
    key.backend_host_id = "remote-host".into();
    input.target = ResolvedTarget::from_backend(key.clone(), key.party(Some("pi".into()))).unwrap();
    assert_eq!(
        origin.submit(input.clone()).await.unwrap()["error"]["code"],
        "agent_blocked"
    );
    assert!(db.writes.lock().unwrap().is_empty());
    let mut conflict = input.clone();
    conflict.input.force = true;
    assert_eq!(
        origin.submit(conflict).await.unwrap_err().code,
        "request_conflict"
    );
    input.input.request_id = origin.writer.epoch().issue().unwrap();
    input.input.force = true;
    let sent = origin.submit(input).await.unwrap();
    assert_eq!(sent["delivery_status"], "submitted");
    assert_eq!(sent["force"], true);
    assert_eq!(sent["status_override"]["state"], "blocked");
    assert_eq!(sent["status_override"]["kind"], "permission");
    assert_eq!(sent["status_override"]["msg"], "waiting for permission");
    assert!(ob.writes.lock().unwrap().is_empty());
    let written = db.writes.lock().unwrap().clone();
    assert_eq!(written.len(), 1);
    assert!(
        written[0].starts_with("╭─ zynk "),
        "receiving host full header, not origin compact config"
    );
    drop(origin);
    drop(peer);
    drop(destination);
    ow.join().await.unwrap();
    dw.join().await.unwrap();
}
