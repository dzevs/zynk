use super::*;
use crate::bridge::{PeerClient, PeerFuture, PeerMessage, PeerReconciliation};
use serde_json::Value;
use std::sync::atomic::Ordering;

struct DelayedPeer(Semaphore);
impl PeerClient for DelayedPeer {
    fn deliver(&self, _: PeerMessage, _deadline: Instant, effect: InputEffect) -> PeerFuture<'_> {
        Box::pin(async move {
            effect.mark_written();
            self.0.add_permits(1);
            std::future::pending().await
        })
    }
    fn query(&self, _: PeerReconciliation) -> PeerFuture<'_> {
        Box::pin(std::future::pending())
    }
}

async fn deadline(origin: bool, phase: &str) -> (Value, String, usize) {
    let (_temp, engine, adapter, task) = fixture().await;
    let peer = Arc::new(DelayedPeer(Semaphore::new(0)));
    let engine = if origin {
        Arc::new(
            Arc::try_unwrap(engine)
                .ok()
                .unwrap()
                .with_peer(peer.clone()),
        )
    } else {
        engine
    };
    let mut input = send(&engine);
    if origin {
        let mut key = crate::core::endpoint::fixture_key("b");
        key.backend_host_id = "remote-host".into();
        input.target =
            ResolvedTarget::from_backend(key.clone(), key.party(Some("pi".into()))).unwrap();
    }
    adapter
        .hang_status
        .store(phase == "status", Ordering::SeqCst);
    adapter
        .hang_validate
        .store(phase == "revalidate", Ordering::SeqCst);
    *adapter.behavior.lock().unwrap() = Behavior::LostAck;
    let copy = engine.clone();
    let call = tokio::spawn(async move { copy.submit(input).await });
    let signal = match (origin, phase) {
        (true, "input") => &peer.0,
        (false, "input") => &adapter.started,
        _ => &adapter.hung,
    };
    tokio::time::timeout(TARGET_SLOT_LIMIT, signal.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    tokio::time::pause();
    tokio::time::advance(TARGET_SLOT_LIMIT).await;
    tokio::time::resume();
    let result = call.await.unwrap().unwrap();
    assert!(engine.active.lock().unwrap().is_empty());
    engine.shutdown().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let state = sqlx::query_scalar("SELECT state FROM v4_attempts")
        .fetch_one(&mut reader)
        .await
        .unwrap();
    let count = adapter.writes.lock().unwrap().len();
    (result, state, count)
}

fn no_input((result, state, writes): (Value, String, usize)) {
    assert_eq!(writes, 0);
    assert_eq!(result["error"]["code"], "deadline_exceeded");
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    assert_eq!(state, "failed");
    assert!(result["message_id"].is_string());
}

#[tokio::test]
async fn gate2_m5_hanging_status_is_definite_no_effect() {
    no_input(deadline(false, "status").await);
}
#[tokio::test]
async fn gate2_m5_hanging_local_revalidation_is_definite_no_effect() {
    no_input(deadline(false, "revalidate").await);
}
#[tokio::test]
async fn gate2_m5_hanging_origin_revalidation_is_definite_no_effect() {
    no_input(deadline(true, "revalidate").await);
}
#[tokio::test]
async fn gate2_m5_hanging_local_input_is_unknown() {
    let (result, state, writes) = deadline(false, "input").await;
    assert_eq!(writes, 1);
    assert_eq!(result["error"]["context"]["effect"], "unknown");
    assert_eq!(state, "unknown");
}
#[tokio::test]
async fn gate2_m5_hanging_peer_delivery_is_unknown() {
    let (result, state, writes) = deadline(true, "input").await;
    assert_eq!(writes, 0);
    assert_eq!(result["error"]["context"]["effect"], "unknown");
    assert_eq!(state, "unknown");
}

async fn audited_fields(path: &std::path::Path) -> (Value, Value, String) {
    let mut reader = crate::store::db::open_query_readonly_at(path)
        .await
        .unwrap();
    let (result, payload, source): (String, String, String) = sqlx::query_as(
        "SELECT a.result_json, e.payload_json, e.proof_source FROM v4_attempts a JOIN delivery_events e ON e.message_id = a.message_id",
    ).fetch_one(&mut reader).await.unwrap();
    (
        serde_json::from_str(&result).unwrap(),
        serde_json::from_str(&payload).unwrap(),
        source,
    )
}

#[tokio::test]
async fn gate2_minor2_an_engine_refusal_names_the_engine() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.valid.lock().unwrap() = false;
    let result = engine.submit(send(&engine)).await.unwrap();
    assert_eq!(result["error"]["code"], "sender_identity_unverified");
    let (_, _, source) = audited_fields(&adapter.path).await;
    drop(engine);
    task.join().await.unwrap();
    assert_eq!(source, "engine.refused");
}

#[tokio::test]
async fn gate2_minor2_interrupted_attempt_names_startup_recovery() {
    let (_temp, engine, adapter, task) = fixture().await;
    assert!(matches!(
        engine
            .writer
            .fixture_admit(Arc::new(send(&engine)))
            .await
            .unwrap(),
        Admission::New(_)
    ));
    drop(engine);
    task.join().await.unwrap();
    let (new, task) = Writer::start(
        &adapter.path,
        StoreIdentity {
            backend_host_id: "host".into(),
            zynk_instance_id: "instance".into(),
        },
        "ns".into(),
    )
    .await
    .unwrap();
    drop(new);
    task.join().await.unwrap();
    let (result, _, source) = audited_fields(&adapter.path).await;
    assert_eq!(result["error"]["code"], "delivery_unknown");
    assert_eq!(source, "system.recovery");
}

#[tokio::test]
async fn gate2_minor3_failed_status_is_audited_without_refusing() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.state.lock().unwrap() = Err(refusal("backend_unavailable"));
    let result = engine.submit(send(&engine)).await.unwrap();
    let (saved, payload, _) = audited_fields(&adapter.path).await;
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
    assert_eq!(result["delivery_status"], "submitted");
    for record in [&result, &saved, &payload] {
        assert_eq!(record["context"]["status_unavailable"], true);
    }
}

#[tokio::test]
async fn gate2_minor4_failed_force_preserves_the_actual_overridden_record() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
        state: "blocked".into(),
        kind: Some("auth".into()),
        msg: Some("owned auth dialog".into()),
    }));
    *adapter.behavior.lock().unwrap() = Behavior::Refused;
    let mut input = send(&engine);
    input.input.force = true;
    let result = engine.submit(input).await.unwrap();
    let (saved, payload, source) = audited_fields(&adapter.path).await;
    assert_eq!(adapter.writes.lock().unwrap().len(), 0);
    drop(engine);
    task.join().await.unwrap();
    assert_eq!(result["error"]["code"], "backend_unavailable");
    assert_eq!(source, "adapter.refused");
    for record in [&result, &saved, &payload] {
        assert_eq!(record["status_override"]["kind"], "auth");
        assert_eq!(record["status_override"]["msg"], "owned auth dialog");
    }
}

#[tokio::test]
async fn gate2_minor5_shutdown_after_admission_is_not_target_overload() {
    let (_temp, engine, adapter, task) = fixture().await;
    let input = Arc::new(send(&engine));
    let Admission::New(record) = engine.writer.admit(input.clone()).await.unwrap() else {
        panic!("fixture request must be newly admitted");
    };
    engine.shutdown().await.unwrap();
    let result = engine
        .execute(
            super::super::peers::Work::Local(input),
            record,
            super::super::admission::Budget::call(Instant::now() + crate::core::CALL_LIMIT),
        )
        .await
        .unwrap();
    assert!(adapter.writes.lock().unwrap().is_empty());
    drop(engine);
    task.join().await.unwrap();
    assert_eq!(result["error"]["code"], "shutting_down");
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
}

#[test]
fn gate2_minor11_no_fallible_json_conversion_after_possible_effect() {
    // ProgramStatus is entirely strings/options; a serde failure cannot be
    // injected without adding a different type. Pin the code boundary instead.
    let source = include_str!("../mod.rs");
    assert!(!source.contains("serde_json::to_value("));
}
