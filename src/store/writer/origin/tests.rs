use super::*;
use crate::{
    authority::fixture_sender,
    bridge::{AdmittedPeer, PeerDestination},
    core::{
        endpoint::{fixture_key, fixture_target},
        message::{body_hash, TraceSpec},
        submission::{BoundSend, Submission},
    },
    store::{
        db,
        writer::{Admission, Writer},
    },
    test_support::TestTempDir,
};
use sqlx::Row;
use std::sync::Arc;

fn scope(host: &str) -> StoreIdentity {
    StoreIdentity {
        backend_host_id: host.into(),
        zynk_instance_id: format!("{host}-instance"),
    }
}

fn draft(writer: &Writer) -> OriginDraft {
    OriginDraft {
        source: fixture_sender("a", None, None),
        selector: "peer::pi".into(),
        input: Submission {
            command: SendCommand::ZynkSend,
            request_id: writer.epoch().issue().unwrap(),
            body: "unadorned payload from the origin".into(),
            message_type: Some("review".into()),
            trace: Some(TraceSpec::Explicit("m3-two-ledgers".into())),
            force: false,
            retry_only: false,
            hints: Default::default(),
        },
    }
}

fn target() -> PeerDestination {
    let mut key = fixture_key("b");
    key.backend_host_id = "peer-host".into();
    let party = key.party(Some("pi".into()));
    PeerDestination::checked(key, party).unwrap()
}

async fn prepare(writer: &Writer, draft: OriginDraft) -> PreparedOrigin {
    let OriginAdmission::New(token) = writer.prepare_origin(draft).await.unwrap() else {
        panic!("new request has no origin owner")
    };
    token
}

#[tokio::test]
async fn m3_g2_e2_oversized_details_cannot_strand_a_refusal_intent() {
    let temp = TestTempDir::new();
    let (writer, task) = Writer::start(
        &temp.path().join("origin.db"),
        scope("host"),
        "scope".into(),
    )
    .await
    .unwrap();
    let input = draft(&writer);
    let pending = prepare(&writer, input.clone()).await;
    let failed = pending.refuse(TargetResolution::Unknown, SendError {
        code: "backend_host_unreachable".into(), message: "validated peer refusal".into(),
        context: Some(json!({"peer_code":"backend_unavailable", "large":"x".repeat(crate::core::MAX_REPLY_BYTES)})),
    }).await.unwrap();
    assert_eq!(
        failed["error"]["context"],
        json!({"peer_code":"backend_unavailable","effect":"not_submitted","details_omitted":true})
    );
    assert_eq!(
        writer
            .recorded_request(input.input.request_id)
            .await
            .unwrap()
            .unwrap()
            .value,
        failed
    );
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_g2_s1_full_writer_records_overloaded_not_cancelled() {
    let temp = TestTempDir::new();
    let path = temp.path().join("origin.db");
    let (writer, task) = Writer::start(&path, scope("host"), "scope".into())
        .await
        .unwrap();
    let input = draft(&writer);
    let prepared = prepare(&writer, input.clone()).await;
    let (paused, release) = writer.fixture_hold_writes();
    paused.await.unwrap();
    for _ in 0..super::super::QUEUE_CAPACITY {
        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(writer
            .tx
            .try_send(super::super::Write::Ready(reply))
            .is_ok());
    }
    let refused = writer.seal_origin(prepared, target()).await.unwrap_err();
    assert_eq!(refused.code, "overloaded");
    release.send(()).unwrap();
    drop(writer);
    task.join().await.unwrap();
    let (writer, task) = Writer::start(&path, scope("host"), "scope".into())
        .await
        .unwrap();
    let OriginAdmission::Existing(result) = writer.prepare_origin(input).await.unwrap() else {
        panic!("a rejected seal must not acquire another submission handle");
    };
    assert_eq!(result["error"]["code"], refused.code);
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    assert!(result.get("message_id").is_none());
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_g2_s2_destination_key_collision_is_typed_at_the_writer() {
    let temp = TestTempDir::new();
    let path = temp.path().join("origin.db");
    let (writer, task) = Writer::start(&path, scope("host"), "scope".into())
        .await
        .unwrap();
    let input = draft(&writer);
    let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(&path);
    let mut setup = SqliteConnection::connect_with(&opts).await.unwrap();
    sqlx::query("INSERT INTO v4_attempts (id,origin_backend_host_id,origin_zynk_instance_id,request_id,request_epoch,fingerprint,role,source_json,target_json,force,state,created_epoch,created_at,updated_at) VALUES ('fixture-destination','host','host-instance',?,?,?,'destination','{}','{}',0,'in_flight',?,?,?)")
        .bind(input.input.request_id.as_str()).bind(writer.epoch().hex()).bind("0".repeat(64))
        .bind(writer.epoch().hex()).bind(now_rfc3339()).bind(now_rfc3339()).execute(&mut setup).await.unwrap();
    assert!(writer
        .recorded_request(input.input.request_id.clone())
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        writer.prepare_origin(input).await.unwrap_err().code,
        "request_conflict"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_origin_intents")
            .fetch_one(&mut setup)
            .await
            .unwrap(),
        0
    );
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_g2_s3_offline_failure_does_not_occupy_a_persistent_intent() {
    let temp = TestTempDir::new();
    let (writer, task) = Writer::start(
        &temp.path().join("origin.db"),
        scope("host"),
        "scope".into(),
    )
    .await
    .unwrap();
    let mut held = Vec::new();
    for _ in 0..INTENT_LIMIT {
        held.push(prepare(&writer, draft(&writer)).await);
    }
    let input = draft(&writer);
    let result = writer
        .refuse_offline_origin(
            crate::authority::RefusalAccount::fixture(),
            input.selector,
            input.input,
        )
        .await
        .unwrap();
    assert_eq!(result["error"]["code"], "backend_unavailable");
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    assert_eq!(
        writer
            .prepare_origin(draft(&writer))
            .await
            .unwrap_err()
            .code,
        "overloaded"
    );
    drop((held, writer));
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_g2_s4_seal_transaction_uses_full_and_restores_normal() {
    let temp = TestTempDir::new();
    let (writer, task) = Writer::start(
        &temp.path().join("origin.db"),
        scope("host"),
        "scope".into(),
    )
    .await
    .unwrap();
    let prepared = prepare(&writer, draft(&writer)).await;
    writer.fixture_sql("CREATE TEMP TRIGGER require_durable_origin BEFORE INSERT ON v4_attempts WHEN NEW.role='origin' AND NEW.state='in_flight' AND (SELECT synchronous FROM pragma_synchronous)<>2 BEGIN SELECT RAISE(ABORT,'seal did not use FULL'); END").await.unwrap();
    let record = writer.seal_origin(prepared, target()).await.unwrap();
    assert!(record.peer.is_some());
    assert_eq!(writer.status().await.unwrap()["synchronous"], "NORMAL");
    writer.fixture_sql("CREATE TEMP TRIGGER fail_durable_seal BEFORE INSERT ON v4_attempts WHEN NEW.role='origin' AND NEW.state='in_flight' AND (SELECT synchronous FROM pragma_synchronous)=2 BEGIN SELECT RAISE(ABORT,'seal fixture'); END").await.unwrap();
    let failed = prepare(&writer, draft(&writer)).await;
    let error = writer.seal_origin(failed, target()).await.unwrap_err();
    assert!(error.message.contains("seal fixture"), "{}", error.message);
    assert_eq!(writer.status().await.unwrap()["synchronous"], "NORMAL");
    drop((record, writer));
    task.join().await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn m3_a1_native_origin_seal_enables_fullfsync() {
    let temp = TestTempDir::new();
    let (writer, task) = Writer::start(
        &temp.path().join("origin.db"),
        scope("host"),
        "scope".into(),
    )
    .await
    .unwrap();
    writer.fixture_sql("CREATE TEMP TRIGGER require_fullfsync BEFORE INSERT ON v4_attempts WHEN NEW.role='origin' AND NEW.state='in_flight' AND (SELECT fullfsync FROM pragma_fullfsync)<>1 BEGIN SELECT RAISE(ABORT,'seal did not enable fullfsync'); END").await.unwrap();
    let prepared = prepare(&writer, draft(&writer)).await;
    let result = writer.seal_origin(prepared, target()).await;
    let status = writer.status().await.unwrap();
    drop(writer);
    let record = result.unwrap();
    assert!(record.peer.is_some());
    assert_eq!(status["synchronous"], "NORMAL");
    assert!(status["durability"]
        .as_str()
        .unwrap()
        .contains("fullfsync=ON"));
    drop(record);
    task.join().await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn m3_n1_n6_seal_restores_fullfsync_without_lowering_checkpoint_sync() {
    let temp = TestTempDir::new();
    let (writer, task) = Writer::start(
        &temp.path().join("origin.db"),
        scope("host"),
        "scope".into(),
    )
    .await
    .unwrap();
    writer.fixture_sql("CREATE TEMP TRIGGER require_checkpoint_sync BEFORE INSERT ON v4_attempts WHEN NEW.role='origin' AND NEW.state='in_flight' AND (SELECT checkpoint_fullfsync FROM pragma_checkpoint_fullfsync)<>1 BEGIN SELECT RAISE(ABORT,'seal did not retain checkpoint_fullfsync'); END").await.unwrap();
    writer.fixture_sql("CREATE TEMP TABLE after_seal (fullfsync INTEGER CHECK(fullfsync=0), checkpoint INTEGER CHECK(checkpoint=1))").await.unwrap();
    let check_restoration = "INSERT INTO after_seal SELECT fullfsync,checkpoint_fullfsync FROM pragma_fullfsync CROSS JOIN pragma_checkpoint_fullfsync";
    let record = writer
        .seal_origin(prepare(&writer, draft(&writer)).await, target())
        .await
        .unwrap();
    writer.fixture_sql(check_restoration).await.unwrap();
    let status = writer.status().await.unwrap();
    assert!(status["durability"]
        .as_str()
        .unwrap()
        .contains("checkpoint_fullfsync=ON"));

    writer.fixture_sql("CREATE TEMP TRIGGER reject_full_seal BEFORE INSERT ON v4_attempts WHEN NEW.role='origin' AND NEW.state='in_flight' AND (SELECT fullfsync FROM pragma_fullfsync)=1 AND (SELECT checkpoint_fullfsync FROM pragma_checkpoint_fullfsync)=1 BEGIN SELECT RAISE(ABORT,'full seal fixture'); END").await.unwrap();
    let error = writer
        .seal_origin(prepare(&writer, draft(&writer)).await, target())
        .await
        .unwrap_err();
    assert!(
        error.message.contains("full seal fixture"),
        "{}",
        error.message
    );
    writer.fixture_sql(check_restoration).await.unwrap();
    drop((record, writer));
    task.join().await.unwrap();
}

#[test]
fn m3_a3_oversize_outcome_retains_bounded_peer_code() {
    let mut value = json!({});
    super::super::FinalOutcome::engine_refused(SendError {
        code: "backend_host_unreachable".into(),
        message: "x".repeat(16 * 1024),
        context: Some(json!({"peer_code":"backend_unavailable"})),
    })
    .render(&mut value);
    assert_eq!(value["error"]["code"], "backend_host_unreachable");
    assert_eq!(
        value["error"]["context"],
        json!({
            "effect":"not_submitted", "details_omitted":true, "peer_code":"backend_unavailable"
        })
    );
}

#[tokio::test]
async fn m3_g2_s5_delivery_event_alone_records_destination_attestation() {
    use crate::{
        bridge::{channel::ReceivedEffect, wire::PeerEffect},
        store::writer::FinalOutcome,
    };
    let temp = TestTempDir::new();
    let path = temp.path().join("origin.db");
    let (writer, task) = Writer::start(&path, scope("host"), "scope".into())
        .await
        .unwrap();
    let prepared = prepare(&writer, draft(&writer)).await;
    let mut record = writer.seal_origin(prepared, target()).await.unwrap();
    let receipt = ReceivedEffect {
        disposition: PeerEffect::Submitted { at: now_rfc3339() },
        status_override: None,
        status_unavailable: false,
        enter_withheld: false,
    };
    let result = record
        .take_completion()
        .unwrap()
        .enqueue(
            record.attempt_id.clone(),
            FinalOutcome::peer_receipt(receipt),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["proof"]["destination_attested"], true);
    let mut read = db::open_query_readonly_at(&path).await.unwrap();
    let row: (String, Option<i64>) = sqlx::query_as("SELECT proof_source,json_extract(payload_json,'$.proof.destination_attested') FROM delivery_events WHERE event_type='submitted'")
        .fetch_one(&mut read).await.unwrap();
    assert_eq!(
        row,
        (crate::adapters::InputProof::REX_SUBMISSION.into(), Some(1))
    );
    let local = draft(&writer);
    let Admission::New(mut admitted) = writer
        .admit(Arc::new(BoundSend {
            source: local.source,
            target: fixture_target("b"),
            input: local.input,
        }))
        .await
        .unwrap()
    else {
        panic!("new local attempt was not admitted")
    };
    let proof = crate::adapters::InputProof::fake();
    let local = admitted
        .take_completion()
        .unwrap()
        .enqueue(
            admitted.attempt_id.clone(),
            FinalOutcome::submitted(proof.clone(), now_rfc3339()),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(local["proof"]["proof_source"], proof.operation());
    assert!(local["proof"].get("destination_attested").is_none());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_events WHERE event_type='submitted' AND proof_source=? AND json_type(payload_json,'$.proof.destination_attested') IS NULL")
        .bind(proof.operation()).fetch_one(&mut read).await.unwrap();
    assert_eq!(count, 1);
    drop((record, writer));
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_g2_w6_only_the_recorded_canonical_address_can_repeat_the_intent() {
    let temp = TestTempDir::new();
    let (writer, task) = Writer::start(
        &temp.path().join("origin.db"),
        scope("host"),
        "scope".into(),
    )
    .await
    .unwrap();
    let input = draft(&writer);
    let prepared = prepare(&writer, input.clone()).await;
    let destination = target();
    let record = writer
        .seal_origin(prepared, destination.clone())
        .await
        .unwrap();
    let mut canonical = input.clone();
    canonical.selector = destination.key().address();
    let OriginAdmission::Existing(value) = writer.prepare_origin(canonical.clone()).await.unwrap()
    else {
        panic!("an alias must not allocate a second admission");
    };
    assert_eq!(value, record.recovery);
    let mut conflict = canonical.clone();
    conflict.selector.push('x');
    assert_eq!(
        writer.prepare_origin(conflict).await.unwrap_err().code,
        "request_conflict"
    );
    canonical.input.body.push('!');
    assert_eq!(
        writer.prepare_origin(canonical).await.unwrap_err().code,
        "request_conflict"
    );
    drop((record, writer));
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_origin_write_reserves_before_contact_and_publishes_same_id_to_two_ledgers() {
    let temp = TestTempDir::new();
    let ap = temp.path().join("origin.db");
    let bp = temp.path().join("destination.db");
    let (origin, ot) = Writer::start(&ap, scope("host"), "origin-socket".into())
        .await
        .unwrap();
    let (peer, pt) = Writer::start(&bp, scope("peer-host"), "dest-socket".into())
        .await
        .unwrap();
    let draft = draft(&origin);
    let reservation = prepare(&origin, draft.clone()).await;
    let id = reservation.attempt_id().to_owned();
    let mut read = db::open_query_readonly_at(&ap).await.unwrap();
    let row = sqlx::query("SELECT * FROM v4_origin_intents")
        .fetch_one(&mut read)
        .await
        .unwrap();
    let when: String = row.get("created_at");
    assert_eq!(row.get::<String, _>("attempt_id"), id);
    assert_eq!(
        row.get::<String, _>("request_id"),
        draft.input.request_id.as_str()
    );
    assert!(!row
        .get::<String, _>("target_intent_json")
        .contains(&draft.input.body));
    assert!(!row
        .get::<String, _>("source_json")
        .contains(&draft.input.body));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        0
    );
    let record = origin.seal_origin(reservation, target()).await.unwrap();
    let frame = record.peer.as_ref().unwrap();
    assert_eq!(record.attempt_id, id);
    assert_eq!(frame.body, draft.input.body);
    assert_eq!(frame.created_at, when);
    assert_eq!(frame.body_hash, body_hash(&draft.input.body));
    assert_eq!(frame.trace_id.as_deref(), Some("m3-two-ledgers"));
    let committed: (String, String, String, Option<String>) = sqlx::query_as(
        "SELECT id,role,created_at,json_extract(target_json,'$.origin_intent_fingerprint') FROM v4_attempts"
    ).fetch_one(&mut read).await.unwrap();
    assert_eq!(
        (committed.0, committed.1, committed.2),
        (id, "origin".into(), when)
    );
    assert!(committed.3.is_some());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_origin_intents")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        0
    );

    let copy = Arc::new(AdmittedPeer::fixture((**frame).clone()));
    let Admission::New(dest) = peer.import(copy.clone()).await.unwrap() else {
        panic!("first destination copy not admitted")
    };
    let mut read_peer = db::open_query_readonly_at(&bp).await.unwrap();
    let stored: (String, String, String, String) = sqlx::query_as(
        "SELECT role, request_epoch, body_hash, body FROM v4_attempts JOIN messages ON v4_attempts.message_id=messages.id"
    ).fetch_one(&mut read_peer).await.unwrap();
    assert_eq!(
        stored,
        (
            "destination".into(),
            draft.input.request_id.epoch_hex().into(),
            frame.body_hash.clone(),
            frame.body.clone()
        )
    );
    assert_eq!(dest.persisted.message_id, record.persisted.message_id);
    assert!(matches!(
        peer.import(copy).await.unwrap(),
        Admission::Existing(_)
    ));
    drop((record, dest, origin, peer));
    ot.join().await.unwrap();
    pt.join().await.unwrap();
}

#[tokio::test]
async fn m3_origin_write_pending_match_never_acquires_a_second_handle_and_local_race_conflicts() {
    let temp = TestTempDir::new();
    let (writer, job) = Writer::start(
        &temp.path().join("origin.db"),
        scope("host"),
        "scope".into(),
    )
    .await
    .unwrap();
    let draft = draft(&writer);
    let held = prepare(&writer, draft.clone()).await;
    let OriginAdmission::Existing(value) = writer.prepare_origin(draft.clone()).await.unwrap()
    else {
        panic!("duplicate origin got a second owner")
    };
    assert_eq!(
        value["error"]["context"]["reason"],
        "origin_resolution_pending"
    );
    assert_eq!(value["attempt_id"], held.attempt_id());
    let mut changed = draft.clone();
    changed.input.body.push('!');
    assert_eq!(
        writer.prepare_origin(changed).await.unwrap_err().code,
        "request_conflict"
    );
    let colliding = BoundSend {
        source: draft.source.clone(),
        input: draft.input.clone(),
        target: fixture_target("local-b"),
    };
    assert_eq!(
        writer.admit(Arc::new(colliding)).await.unwrap_err().code,
        "request_conflict"
    );
    drop(held);
    let OriginAdmission::Existing(result) = writer.prepare_origin(draft).await.unwrap() else {
        panic!("abandoned committed intent may not dispatch")
    };
    assert_eq!(result["error"]["code"], "request_cancelled");
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    drop(writer);
    job.join().await.unwrap();
}

#[tokio::test]
async fn m3_origin_write_bound_of_32_refuses_before_dispatch_and_releases_on_consumption() {
    let temp = TestTempDir::new();
    let path = temp.path().join("origin.db");
    let (writer, job) = Writer::start(&path, scope("host"), "scope".into())
        .await
        .unwrap();
    let mut owners = Vec::new();
    for _ in 0..32 {
        owners.push(prepare(&writer, draft(&writer)).await);
    }
    let extra = draft(&writer);
    assert_eq!(
        writer.prepare_origin(extra.clone()).await.unwrap_err().code,
        "overloaded"
    );
    let mut read = db::open_query_readonly_at(&path).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_origin_intents")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        32
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_attempts")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        0
    );
    drop(owners.pop());
    drop(prepare(&writer, extra).await);
    drop(owners);
    drop(writer);
    job.join().await.unwrap();
}

#[tokio::test]
async fn m3_origin_terminal_publication_failure_rolls_back_body_and_records_actual_code() {
    let temp = TestTempDir::new();
    let path = temp.path().join("origin.db");
    let (writer, task) = Writer::start(&path, scope("host"), "scope".into())
        .await
        .unwrap();
    let draft = draft(&writer);
    let held = prepare(&writer, draft.clone()).await;
    let id = held.attempt_id().to_owned();
    writer.fixture_sql("CREATE TEMP TRIGGER refuse_publication BEFORE INSERT ON v4_attempts WHEN NEW.role='origin' AND NEW.state='in_flight' BEGIN SELECT RAISE(ABORT,'owned publication fault'); END")
        .await.unwrap();
    let err = writer.seal_origin(held, target()).await.unwrap_err();
    let mut read = db::open_query_readonly_at(&path).await.unwrap();
    let saved = writer
        .recorded_request(draft.input.request_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.id, id);
    assert_eq!(saved.effect(), "not_submitted");
    assert_eq!(
        saved.value["error"]["code"], err.code,
        "store failure must not be recorded as caller cancellation"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&mut read)
        .await
        .unwrap();
    assert_eq!(count, 0, "message append must roll back");
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_origin_terminal_offline_refusal_has_no_authority_and_cannot_upgrade_on_recovery() {
    let temp = TestTempDir::new();
    let path = temp.path().join("origin.db");
    let (writer, task) = Writer::start(&path, scope("host"), "scope".into())
        .await
        .unwrap();
    let draft = draft(&writer);
    let value = writer
        .refuse_offline_origin(
            crate::authority::RefusalAccount::fixture(),
            draft.selector.clone(),
            draft.input.clone(),
        )
        .await
        .unwrap();
    assert_eq!(value["error"]["code"], "backend_unavailable");
    assert_eq!(value["error"]["context"]["effect"], "not_submitted");
    assert_eq!(value["from"], json!({}));
    assert!(value.get("message_id").is_none());
    let mut read = db::open_query_readonly_at(&path).await.unwrap();
    let row = sqlx::query(
        "SELECT source_anchor_id, target_anchor_id, message_id, source_json FROM v4_attempts",
    )
    .fetch_one(&mut read)
    .await
    .unwrap();
    for column in ["source_anchor_id", "target_anchor_id", "message_id"] {
        assert!(row.get::<Option<String>, _>(column).is_none());
    }
    let source: Value = serde_json::from_str(&row.get::<String, _>("source_json")).unwrap();
    assert!(source.get("identity").is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM conversation_participants")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        0
    );
    drop(read);
    drop(writer);
    task.join().await.unwrap();
    let (writer, task) = Writer::start(&path, scope("host"), "scope".into())
        .await
        .unwrap();
    let retry = writer
        .reconciliation(draft.source.clone(), draft.input.request_id.clone())
        .await
        .unwrap();
    assert!(retry.terminal && retry.query.is_none());
    assert_eq!(retry.value, value);
    assert!(
        writer.prepare_origin(draft).await.is_err(),
        "the refusal-only row cannot become send authority"
    );
    drop(writer);
    task.join().await.unwrap();
}
