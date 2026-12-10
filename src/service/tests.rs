use super::*;
use crate::test_support::TestTempDir;
use crate::{
    adapters::{InputProof, InputResult, ProgramStatus},
    authority::{fixture_sender, VerifiedSender},
    core::{
        endpoint::{fixture_target, ResolvedTarget},
        header_config::HeaderStyle,
        message::{SendCommand, SendError},
        submission::Submission,
    },
    store::{writer::WriterTask, StoreIdentity},
};
use sqlx::Connection;
use std::{path::PathBuf, sync::Mutex};
use tokio::sync::Semaphore;
mod gate2;
mod gate3;
mod observations;
mod peers;

#[derive(Clone, Copy)]
enum Behavior {
    Accepted,
    LostAck,
    Refused,
    Panic,
}

struct FakeAdapter {
    path: PathBuf,
    state: Mutex<Result<Option<ProgramStatus>, SendError>>,
    behavior: Mutex<Behavior>,
    valid: Mutex<bool>,
    writes: Mutex<Vec<String>>,
    started: Semaphore,
    invalidate_on_status: Mutex<bool>,
    observations: Mutex<Option<observations::Snapshot>>,
    replace_on_status: Mutex<Option<observations::Snapshot>>,
    forward: Mutex<Option<FakeForward>>,
    hang_status: std::sync::atomic::AtomicBool,
    hang_validate: std::sync::atomic::AtomicBool,
    hung: Semaphore,
}

struct FakeForward {
    present: bool,
    live: bool,
}

fn refusal(code: &str) -> SendError {
    SendError {
        code: code.into(),
        message: code.into(),
        context: None,
    }
}

impl DeliveryBackend for FakeAdapter {
    async fn revalidate_source(&self, source: &VerifiedSender) -> Result<(), SendError> {
        self.hang(&self.hang_validate).await;
        if *self.valid.lock().unwrap()
            && self
                .observations
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|snapshot| snapshot.accepts_source(source))
        {
            Ok(())
        } else {
            Err(refusal("sender_identity_unverified"))
        }
    }
    async fn revalidate_target(&self, target: &ResolvedTarget) -> Result<(), SendError> {
        self.hang(&self.hang_validate).await;
        if *self.valid.lock().unwrap()
            && self
                .observations
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|snapshot| snapshot.accepts_target(target))
        {
            Ok(())
        } else {
            Err(refusal("target_identity_unverified"))
        }
    }
    async fn revalidate(
        &self,
        source: &VerifiedSender,
        target: &ResolvedTarget,
    ) -> Result<(), SendError> {
        self.hang(&self.hang_validate).await;
        if !(*self.valid.lock().unwrap()
            && self
                .observations
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|snapshot| snapshot.accepts(source, target)))
        {
            return Err(refusal("sender_identity_unverified"));
        }
        // M0 G09: the tunnel block may exist while its carrier is orphaned.
        if self
            .forward
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|forward| !forward.present || !forward.live)
        {
            return Err(refusal("backend_host_unreachable"));
        }
        Ok(())
    }
    async fn status(&self, _: &ResolvedTarget) -> Result<Option<ProgramStatus>, SendError> {
        self.hang(&self.hang_status).await;
        if *self.invalidate_on_status.lock().unwrap() {
            *self.valid.lock().unwrap() = false;
        }
        if let Some(snapshot) = self.replace_on_status.lock().unwrap().take() {
            *self.observations.lock().unwrap() = Some(snapshot);
        }
        self.state.lock().unwrap().clone()
    }
    async fn input(&self, _: &ResolvedTarget, text: String) -> InputResult {
        // The fake accepts only after the real store has committed admission.
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&self.path)
            .read_only(true)
            .pragma("query_only", "ON");
        let mut reader = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM v4_attempts WHERE state='in_flight'")
                .fetch_one(&mut reader)
                .await
                .unwrap();
        reader.close().await.unwrap();
        assert!(count > 0, "backend contacted before durable admission");
        let behavior = *self.behavior.lock().unwrap();
        if matches!(behavior, Behavior::Refused) {
            return InputResult::Refused(refusal("backend_unavailable"));
        }
        self.writes.lock().unwrap().push(text);
        self.started.add_permits(1);
        match behavior {
            Behavior::Accepted => InputResult::Accepted(InputProof::fake()),
            Behavior::LostAck => {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                InputResult::Accepted(InputProof::fake())
            }
            Behavior::Panic => panic!("owned fake adapter panic"),
            Behavior::Refused => unreachable!(),
        }
    }
}

impl FakeAdapter {
    async fn hang(&self, flag: &std::sync::atomic::AtomicBool) {
        if flag.load(std::sync::atomic::Ordering::SeqCst) {
            self.hung.add_permits(1);
            std::future::pending::<()>().await;
        }
    }
}

async fn fixture() -> (
    TestTempDir,
    Arc<Engine<FakeAdapter>>,
    Arc<FakeAdapter>,
    WriterTask,
) {
    fixture_for("host").await
}

async fn fixture_for(
    host: &str,
) -> (
    TestTempDir,
    Arc<Engine<FakeAdapter>>,
    Arc<FakeAdapter>,
    WriterTask,
) {
    let temp = TestTempDir::new();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(
        &path,
        StoreIdentity {
            backend_host_id: host.into(),
            zynk_instance_id: "instance".into(),
        },
        "ns".into(),
    )
    .await
    .unwrap();
    let adapter = Arc::new(FakeAdapter {
        path,
        state: Mutex::new(Ok(None)),
        behavior: Mutex::new(Behavior::Accepted),
        valid: Mutex::new(true),
        writes: Mutex::new(Vec::new()),
        started: Semaphore::new(0),
        invalidate_on_status: Mutex::new(false),
        observations: Mutex::new(None),
        replace_on_status: Mutex::new(None),
        forward: Mutex::new(None),
        hang_status: false.into(),
        hang_validate: false.into(),
        hung: Semaphore::new(0),
    });
    let header = HeaderConfig {
        style: HeaderStyle::Compact,
        fields: Vec::new(),
    };
    let engine = Arc::new(Engine::new(writer, adapter.clone(), header));
    (temp, engine, adapter, task)
}

fn send(engine: &Engine<FakeAdapter>) -> BoundSend {
    BoundSend {
        source: fixture_sender("a", Some("pi"), Some("S")),
        target: fixture_target("b"),
        input: Submission {
            command: SendCommand::ZynkSend,
            request_id: engine.writer.epoch().issue().unwrap(),
            body: "pure body café\nline two".into(),
            message_type: Some("review".into()),
            trace: None,
            force: false,
            retry_only: false,
            hints: crate::authority::CallerHints::default(),
        },
    }
}

#[tokio::test]
async fn engine_source_policy_missing_session_cannot_downgrade_to_non_agent() {
    let (_temp, engine, adapter, task) = fixture().await;
    let mut input = send(&engine);
    input.source = fixture_sender("a", Some("pi"), None);
    let error = engine.submit(input).await.unwrap_err();
    assert_eq!(error.code, "sender_identity_unverified");
    assert!(adapter.writes.lock().unwrap().is_empty());
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_source_policy_restored_intent_never_becomes_live_session_authority() {
    let (_temp, engine, adapter, task) = fixture().await;
    let mut input = send(&engine);
    input.source = crate::authority::fixture_intent_sender("a");
    let error = engine.submit(input).await.unwrap_err();
    assert_eq!(error.code, "sender_identity_unverified");
    assert!(adapter.writes.lock().unwrap().is_empty());
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_proven_non_agent_sender_keeps_its_sparse_party_and_visible_marker() {
    let (_temp, engine, adapter, task) = fixture().await;
    let mut input = send(&engine);
    input.source = fixture_sender("shell", None, None);
    let result = engine.submit(input).await.unwrap();
    assert_eq!(result["from"]["identity_tier"], "endpoint_verified");
    assert!(result["from"].get("agent").is_none());
    assert!(result["from"].get("agent_session").is_none());
    assert!(adapter.writes.lock().unwrap()[0].contains("from: non-agent host/rex/shell"));
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_codex_hint_conflict_refuses_before_any_message_or_input() {
    let (_temp, engine, adapter, task) = fixture().await;
    let mut input = send(&engine);
    input.source = fixture_sender("a", Some("codex"), Some("real-session"));
    input.input.hints.codex_session_hint = Some("wrong-session".into());
    let error = engine.submit(input).await.unwrap_err();
    assert_eq!(error.code, "caller_identity_conflict");
    assert!(adapter.writes.lock().unwrap().is_empty());
    let mut reader = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&mut reader)
        .await
        .unwrap();
    assert_eq!(count, 0);
    reader.close().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_matching_codex_hint_is_additive_and_absent_hint_stays_absent() {
    let (_temp, engine, _adapter, task) = fixture().await;
    let mut input = send(&engine);
    input.source = fixture_sender("a", Some("codex"), Some("real-session"));
    input.input.hints.codex_session_hint = Some("real-session".into());
    let result = engine.submit(input).await.unwrap();
    assert_eq!(result["from"]["identity_verification"], "verified");
    let mut input = send(&engine);
    input.source = fixture_sender("a", Some("codex"), Some("real-session"));
    let result = engine.submit(input).await.unwrap();
    assert!(result["from"].get("identity_verification").is_none());
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_supervisor_loss_after_dispatch_returns_unknown_not_no_effect() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.behavior.lock().unwrap() = Behavior::LostAck;
    let clone = engine.clone();
    let input = send(&engine);
    let caller = tokio::spawn(async move { clone.submit(input).await });
    adapter.started.acquire().await.unwrap().forget();
    engine.supervisor.lock().unwrap().jobs.abort_all();
    let result = caller
        .await
        .unwrap()
        .expect("admitted caller must get a complete unknown outcome");
    assert_eq!(result["error"]["code"], "delivery_unknown");
    assert_eq!(result["error"]["context"]["effect"], "unknown");
    assert!(result.get("proof").is_none());
    engine.shutdown().await.unwrap();
    assert!(engine.active.lock().unwrap().is_empty());
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_persistence_failure_before_admission_never_contacts_input() {
    let (_temp, engine, adapter, task) = fixture().await;
    engine.writer.fixture_sql("CREATE TEMP TRIGGER owned_fail_admit BEFORE INSERT ON main.v4_attempts BEGIN SELECT RAISE(ABORT,'owned admission fault'); END").await.unwrap();
    assert!(engine.submit(send(&engine)).await.is_err());
    assert!(adapter.writes.lock().unwrap().is_empty());
    engine
        .writer
        .fixture_sql("DROP TRIGGER owned_fail_admit")
        .await
        .unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    for table in ["messages", "messages_fts", "v4_attempts", "embedding_jobs"] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&mut reader)
                .await
                .unwrap();
        assert_eq!(count, 0, "partial admission leaked into {table}");
    }
    reader.close().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_outcome_storage_failure_is_unknown_and_releases_the_target() {
    let (_temp, engine, adapter, task) = fixture().await;
    engine.writer.fixture_sql("CREATE TEMP TRIGGER owned_fail_complete BEFORE UPDATE OF state ON main.v4_attempts BEGIN SELECT RAISE(ABORT,'owned outcome fault'); END").await.unwrap();
    let original = send(&engine);
    let result = engine.submit(original.clone()).await.unwrap();
    assert_eq!(result["error"]["code"], "delivery_unknown");
    assert!(result.get("delivery_status").is_none());
    assert!(result.get("proof").is_none());
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    assert!(engine.active.lock().unwrap().is_empty());
    engine
        .writer
        .fixture_sql("DROP TRIGGER owned_fail_complete")
        .await
        .unwrap();
    assert_eq!(
        engine.submit(send(&engine)).await.unwrap()["delivery_status"],
        "submitted"
    );
    assert_eq!(
        engine.submit(original).await.unwrap()["error"]["code"],
        "delivery_unknown"
    );
    assert_eq!(adapter.writes.lock().unwrap().len(), 2);
    let mut reader = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_events")
        .fetch_one(&mut reader)
        .await
        .unwrap();
    assert_eq!(
        events, 1,
        "failed completion must roll back the entire outcome transaction"
    );
    reader.close().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_expired_unstarted_action_never_reaches_the_input_path() {
    let (_temp, engine, adapter, task) = fixture().await;
    let input = Arc::new(send(&engine));
    let Admission::New(record) = engine.writer.fixture_admit(input.clone()).await.unwrap() else {
        panic!("fixture request must be new");
    };
    let outcome = deliver(
        adapter.clone(),
        "not dispatched".into(),
        EffectGate {
            send: &super::peers::Work::Local(input),
            record: &record,
            observed: &Mutex::new(Observation::default()),
            deadline: Instant::now() - std::time::Duration::from_secs(1),
            writer: &engine.writer,
        },
        None,
    )
    .await;
    assert_eq!(outcome.error_code(), Some("deadline_exceeded"));
    assert!(adapter.writes.lock().unwrap().is_empty());
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_owner_change_during_status_read_refuses_before_input() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.invalidate_on_status.lock().unwrap() = true;
    let result = engine.submit(send(&engine)).await.unwrap();
    assert_eq!(result["error"]["code"], "sender_identity_unverified");
    assert!(adapter.writes.lock().unwrap().is_empty());
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_definite_refusal_and_adapter_panic_have_different_effects() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.behavior.lock().unwrap() = Behavior::Refused;
    let result = engine.submit(send(&engine)).await.unwrap();
    assert_eq!(result["error"]["code"], "backend_unavailable");
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    assert!(adapter.writes.lock().unwrap().is_empty());
    *adapter.behavior.lock().unwrap() = Behavior::Panic;
    let result = engine.submit(send(&engine)).await.unwrap();
    assert_eq!(result["error"]["code"], "delivery_unknown");
    assert_eq!(result["error"]["context"]["effect"], "unknown");
    assert!(result.get("proof").is_none());
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_busy_target_refuses_without_stalling_an_independent_target() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.behavior.lock().unwrap() = Behavior::LostAck;
    let input = send(&engine);
    let clone = engine.clone();
    let pending = tokio::spawn(async move { clone.submit(input).await });
    adapter.started.acquire().await.unwrap().forget();
    let busy = engine.submit(send(&engine)).await.unwrap();
    assert_eq!(busy["error"]["code"], "overloaded");
    *adapter.behavior.lock().unwrap() = Behavior::Accepted;
    let mut other = send(&engine);
    other.target = fixture_target("c");
    assert_eq!(
        engine.submit(other).await.unwrap()["delivery_status"],
        "submitted"
    );
    tokio::time::pause();
    tokio::time::advance(TARGET_SLOT_LIMIT).await;
    tokio::time::resume();
    assert_eq!(
        pending.await.unwrap().unwrap()["error"]["code"],
        "delivery_unknown"
    );
    assert_eq!(adapter.writes.lock().unwrap().len(), 2);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_caller_disconnect_does_not_cancel_the_original_outcome_or_replay() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.behavior.lock().unwrap() = Behavior::LostAck;
    let input = send(&engine);
    let original = input.clone();
    let clone = engine.clone();
    let caller = tokio::spawn(async move { clone.submit(input).await });
    adapter.started.acquire().await.unwrap().forget();
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    tokio::time::pause();
    tokio::time::advance(TARGET_SLOT_LIMIT).await;
    tokio::time::resume();
    engine.shutdown().await.unwrap();
    let Admission::Existing(result) = engine.writer.admit(Arc::new(original)).await.unwrap() else {
        panic!("disconnected request was re-admitted")
    };
    assert_eq!(result["error"]["code"], "delivery_unknown");
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_records_before_input_and_uses_the_receiving_header_config() {
    let (_temp, engine, adapter, task) = fixture().await;
    let input = send(&engine);
    let result = engine.submit(input.clone()).await.unwrap();
    assert_eq!(result["delivery_status"], "submitted");
    let writes = adapter.writes.lock().unwrap().clone();
    assert_eq!(writes.len(), 1);
    assert!(writes[0].starts_with("[Zynk message | from: pi host/rex/a"));
    assert!(writes[0].ends_with(&format!("\n\n{}", input.input.body)));
    let replay = engine.submit(input).await.unwrap();
    assert_eq!(replay, result);
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_blocked_refusal_is_a_failed_row_with_no_input_for_every_kind() {
    let (_temp, engine, adapter, task) = fixture().await;
    for kind in [
        Some("permission"),
        Some("question"),
        Some("auth"),
        Some("other"),
        None,
    ] {
        *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
            state: "blocked".into(),
            kind: kind.map(str::to_string),
            msg: Some("Answer this question".into()),
        }));
        let result = engine.submit(send(&engine)).await.unwrap();
        assert_eq!(result["error"]["code"], "agent_blocked");
        assert_eq!(result["error"]["context"]["effect"], "not_submitted");
        assert!(result.get("delivery_status").is_none());
        assert!(result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Answer this question"));
    }
    assert!(adapter.writes.lock().unwrap().is_empty());
    let mut reader = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let failed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM v4_attempts WHERE state='failed' AND error_code='agent_blocked'",
    )
    .fetch_one(&mut reader)
    .await
    .unwrap();
    assert_eq!(failed, 5);
    reader.close().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_nonblocked_absent_unknown_and_failed_status_reads_still_deliver() {
    let (_temp, engine, adapter, task) = fixture().await;
    for state in ["idle", "working", "done", "error", "unknown"] {
        *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
            state: state.into(),
            kind: None,
            msg: None,
        }));
        assert_eq!(
            engine.submit(send(&engine)).await.unwrap()["delivery_status"],
            "submitted"
        );
    }
    for state in [Ok(None), Err(refusal("status_unavailable"))] {
        *adapter.state.lock().unwrap() = state;
        assert_eq!(
            engine.submit(send(&engine)).await.unwrap()["delivery_status"],
            "submitted"
        );
    }
    assert_eq!(adapter.writes.lock().unwrap().len(), 7);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_explicit_force_overrides_only_blocked_and_is_audited() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
        state: "blocked".into(),
        kind: Some("question".into()),
        msg: None,
    }));
    let mut input = send(&engine);
    input.input.force = true;
    let result = engine.submit(input).await.unwrap();
    assert_eq!(result["delivery_status"], "submitted");
    assert_eq!(result["force"], true);
    assert_eq!(result["status_override"]["state"], "blocked");
    *adapter.valid.lock().unwrap() = false;
    let mut input = send(&engine);
    input.input.force = true;
    assert_eq!(
        engine.submit(input).await.unwrap()["error"]["code"],
        "sender_identity_unverified"
    );
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn g2_m7_forced_status_is_committed_before_input_and_reconciles_consistently() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
        state: "blocked".into(),
        kind: Some("question".into()),
        msg: Some("owned blocked dialog".into()),
    }));
    *adapter.behavior.lock().unwrap() = Behavior::LostAck;
    let mut bound = send(&engine);
    bound.input.force = true;
    let id = bound.input.request_id.clone();
    let source = bound.source.clone();
    let worker = engine.clone();
    let pending = tokio::spawn(async move { worker.submit(bound).await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(2), adapter.started.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let mut reader = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let committed: Option<String> = sqlx::query_scalar("SELECT json_extract(m.meta_json,'$.v4_force_status') FROM messages m JOIN v4_attempts a ON a.message_id=m.id WHERE a.request_id=? AND a.state='in_flight'")
        .bind(id.as_str()).fetch_one(&mut reader).await.unwrap();
    let status = committed
        .as_deref()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
    assert_eq!(
        status.as_ref().map(|s| &s["kind"]),
        Some(&serde_json::json!("question")),
        "forced input started without a committed status override"
    );
    let retry = engine.reconcile(source, id).await.unwrap();
    assert_eq!(retry["status_override"], status.unwrap());
    let outcome = pending.await.unwrap();
    assert_eq!(outcome["status_override"], retry["status_override"]);
    reader.close().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn g2_delta_n2_committed_force_audit_survives_deadline_before_ack() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
        state: "blocked".into(),
        kind: Some("permission".into()),
        msg: Some("owned dialog".into()),
    }));
    let mut bound = send(&engine);
    bound.input.force = true;
    let source = bound.source.clone();
    let id = bound.input.request_id.clone();
    let (committed, release) = engine.writer.fixture_hold_force_ack();
    let job = tokio::spawn({
        let engine = engine.clone();
        async move { engine.submit(bound).await.unwrap() }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), committed)
        .await
        .unwrap()
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(TARGET_SLOT_LIMIT).await;
    tokio::time::resume();
    let expired = tokio::time::timeout(std::time::Duration::from_secs(1), job)
        .await
        .unwrap()
        .unwrap();
    release.send(()).unwrap();

    assert!(adapter.writes.lock().unwrap().is_empty());
    assert_eq!(expired["error"]["code"], "deadline_exceeded");
    assert_eq!(expired["error"]["context"]["effect"], "not_submitted");
    assert_eq!(
        expired["status_override"]["kind"], "permission",
        "committed audit missing from deadline F4"
    );
    let known = engine.reconcile(source, id).await.unwrap();
    assert_eq!(known["status_override"], expired["status_override"]);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn engine_lost_ack_releases_the_target_slot_by_five_seconds_without_retyping() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.behavior.lock().unwrap() = Behavior::LostAck;
    let input = send(&engine);
    let original = input.clone();
    let clone = engine.clone();
    let pending = tokio::spawn(async move { clone.submit(input).await });
    tokio::select! {
        permit = adapter.started.acquire() => permit.unwrap().forget(),
        _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => panic!("input was never dispatched"),
    }
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    tokio::time::resume();
    let result = pending.await.unwrap().unwrap();
    assert_eq!(result["error"]["code"], "delivery_unknown");
    *adapter.behavior.lock().unwrap() = Behavior::Accepted;
    let later = engine.submit(send(&engine)).await.unwrap();
    assert_eq!(later["delivery_status"], "submitted");
    assert_eq!(
        engine.submit(original).await.unwrap()["error"]["code"],
        "delivery_unknown"
    );
    assert_eq!(adapter.writes.lock().unwrap().len(), 2);
    drop(engine);
    task.join().await.unwrap();
}
