use super::*;
use crate::{
    authority::{fixture_sender, CallerHints},
    core::{
        endpoint::fixture_target,
        message::SendCommand,
        submission::{BoundSend, Submission},
    },
    store::{
        writer::{Admission, Writer, WriterTask},
        StoreIdentity,
    },
};
use sqlx::Connection;
use std::{os::unix::fs::PermissionsExt, sync::Arc};

async fn fixture(model: EmbeddingModel) -> (tempfile::TempDir, Writer, WriterTask) {
    let temp = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let (writer, task) = reopen(&temp, model).await;
    (temp, writer, task)
}

async fn reopen(temp: &tempfile::TempDir, model: EmbeddingModel) -> (Writer, WriterTask) {
    Writer::start_with_model(
        &temp.path().join("messages.db"),
        StoreIdentity {
            backend_host_id: "host".into(),
            zynk_instance_id: "instance".into(),
        },
        "ns".into(),
        model,
    )
    .await
    .unwrap()
}

async fn seed(writer: &Writer, body: &str) -> String {
    let send = BoundSend {
        source: fixture_sender("a", Some("pi"), Some("S")),
        target: fixture_target("b"),
        input: Submission {
            command: SendCommand::ZynkSend,
            request_id: writer.epoch().issue().unwrap(),
            body: body.into(),
            message_type: None,
            trace: None,
            force: false,
            retry_only: false,
            hints: CallerHints::default(),
        },
    };
    let Admission::New(record) = writer.fixture_admit(Arc::new(send)).await.unwrap() else {
        panic!("seed")
    };
    record.persisted.message_id
}

async fn reader(temp: &tempfile::TempDir) -> SqliteConnection {
    crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap()
}

#[tokio::test]
async fn gate3_08_failed_completion_recovers_same_run_without_accepting_a_late_vector() {
    let (temp, writer, task) = fixture(EmbeddingModel::Fake).await;
    seed(&writer, "pending until durable").await;
    let first = writer.claim_embeddings().await.unwrap();
    assert_eq!(first.len(), 1);
    writer.fixture_sql("CREATE TEMP TRIGGER fixture_terminal_failure BEFORE UPDATE OF status ON main.embedding_jobs WHEN NEW.status IN ('done','failed') BEGIN SELECT RAISE(ABORT,'fixture can reject both final transitions'); END").await.unwrap();
    let vectors = vec![vec![1.0 / 384_f32.sqrt(); 384]];
    let error = writer
        .complete_embeddings(first.clone(), Ok(vectors.clone()))
        .await
        .unwrap_err();
    assert!(error.message.contains("fixture"));
    writer
        .fixture_sql("DROP TRIGGER fixture_terminal_failure")
        .await
        .unwrap();
    let retried = writer.claim_embeddings().await.unwrap();
    assert_eq!(
        retried.len(),
        1,
        "removed SQL fault must not require a restart"
    );
    assert_eq!(
        writer
            .complete_embeddings(first, Ok(vectors.clone()))
            .await
            .unwrap(),
        0
    );
    let mut conn = reader(&temp).await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM message_embeddings")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(before, 0);
    assert_eq!(
        writer
            .complete_embeddings(retried, Ok(vectors))
            .await
            .unwrap(),
        1
    );
    let row: (String, i64) = sqlx::query_as("SELECT status,attempts FROM embedding_jobs")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(row, ("done".into(), 2));
    conn.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn index_claim_success_is_atomic_and_body_fts_stays_pure() {
    use crate::store::embed::{fake::FakeEmbedder, Embedder};
    let (temp, writer, task) = fixture(EmbeddingModel::Fake).await;
    seed(&writer, "alpha beta").await;
    let batch = writer.claim_embeddings().await.unwrap();
    assert_eq!(
        batch.len(),
        1,
        "a pending job must be claimed by the writer"
    );
    assert!(writer.claim_embeddings().await.unwrap().is_empty());
    let texts = batch.texts();
    let mut embedder = FakeEmbedder::new();
    let vectors = embedder
        .embed(&texts.iter().map(String::as_str).collect::<Vec<_>>())
        .unwrap();
    assert_eq!(
        writer
            .complete_embeddings(batch.clone(), Ok(vectors.clone()))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        writer
            .complete_embeddings(batch, Ok(vectors))
            .await
            .unwrap(),
        0
    );
    let mut read = reader(&temp).await;
    let row: (String, i64, i64, String) = sqlx::query_as("SELECT status,attempts,(SELECT count(*) FROM message_embeddings),(SELECT body FROM messages LIMIT 1) FROM embedding_jobs").fetch_one(&mut read).await.unwrap();
    assert_eq!(row, ("done".into(), 1, 1, "alpha beta".into()));
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_events")
        .fetch_one(&mut read)
        .await
        .unwrap();
    assert_eq!(events, 0);
    let hits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'alpha'")
            .fetch_one(&mut read)
            .await
            .unwrap();
    assert_eq!(hits, 1);
    read.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn index_backfill_is_explicit_off_refuses_and_requeue_never_reuses_a_claim_token() {
    let (temp, writer, task) = fixture(EmbeddingModel::Off).await;
    seed(&writer, "alpha").await;
    assert_eq!(
        writer.backfill_embeddings().await.unwrap_err().code,
        "embeddings_off"
    );
    drop(writer);
    task.join().await.unwrap();
    let (writer, task) = reopen(&temp, EmbeddingModel::Fake).await;
    assert!(
        writer.claim_embeddings().await.unwrap().is_empty(),
        "opt-in must not backfill silently"
    );
    assert_eq!(writer.backfill_embeddings().await.unwrap().queued, 1);
    assert_eq!(writer.backfill_embeddings().await.unwrap().queued, 0);
    let old = writer.claim_embeddings().await.unwrap();
    assert_eq!(old.len(), 1);
    writer
        .complete_embeddings(old.clone(), Err("model deadline exceeded".into()))
        .await
        .unwrap();
    writer
        .fixture_sql("UPDATE embedding_jobs SET attempts=9 WHERE status='failed'")
        .await
        .unwrap();
    assert_eq!(writer.backfill_embeddings().await.unwrap().requeued, 1);
    let new = writer.claim_embeddings().await.unwrap();
    assert_eq!(
        new.jobs[0].attempt, 10,
        "explicit retry preserves the monotonically increasing fence"
    );
    assert_eq!(
        writer
            .complete_embeddings(old, Ok(vec![vec![1.0; 384]]))
            .await
            .unwrap(),
        0
    );
    writer
        .complete_embeddings(new, Err("retryable".into()))
        .await
        .unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn index_restart_recovers_running_without_accepting_late_old_vectors() {
    let (temp, writer, task) = fixture(EmbeddingModel::Fake).await;
    seed(&writer, "alpha").await;
    let old = writer.claim_embeddings().await.unwrap();
    assert_eq!(old.len(), 1);
    drop(writer);
    task.join().await.unwrap();
    let (writer, task) = reopen(&temp, EmbeddingModel::Fake).await;
    let new = writer.claim_embeddings().await.unwrap();
    assert_eq!(new.len(), 1);
    assert!(new.jobs[0].attempt > old.jobs[0].attempt);
    assert_eq!(
        writer
            .complete_embeddings(old, Ok(vec![vec![1.0; 384]]))
            .await
            .unwrap(),
        0
    );
    let mut read = reader(&temp).await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM message_embeddings")
        .fetch_one(&mut read)
        .await
        .unwrap();
    assert_eq!(count, 0);
    read.close().await.unwrap();
    writer
        .complete_embeddings(new, Err("stopped".into()))
        .await
        .unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn index_model_deadline_is_failed_retryable_and_late_output_never_writes() {
    use crate::{service::embedding::ModelExecutor, store::embed::fake::BlockingFakeEmbedder};
    use std::time::Duration;
    struct Release(std::path::PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, b"release");
        }
    }
    let (temp, writer, task) = fixture(EmbeddingModel::Fake).await;
    seed(&writer, "alpha").await;
    let release = Release(temp.path().join("release-model"));
    let executor = ModelExecutor::fixture(
        Box::new(BlockingFakeEmbedder::new(release.0.clone())),
        Duration::from_millis(100),
    );
    assert_eq!(
        executor.index_once(&writer).await.unwrap_err().code,
        "embedding_timeout"
    );
    let mut read = reader(&temp).await;
    let row: (String,i64,i64,String) = sqlx::query_as("SELECT status,attempts,(SELECT count(*) FROM message_embeddings),last_error FROM embedding_jobs").fetch_one(&mut read).await.unwrap();
    assert_eq!((&*row.0, row.1, row.2), ("failed", 1, 0));
    assert!(row.3.contains("deadline"));
    assert_eq!(
        executor.index_once(&writer).await.unwrap_err().code,
        "embedding_stalled"
    );
    std::fs::write(&release.0, b"release").unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while executor.status().busy {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let vectors: i64 = sqlx::query_scalar("SELECT count(*) FROM message_embeddings")
        .fetch_one(&mut read)
        .await
        .unwrap();
    assert_eq!(vectors, 0, "late vectors cannot commit after the deadline");
    assert_eq!(executor.index_once(&writer).await.unwrap(), 1);
    let row: (String, i64, i64) = sqlx::query_as(
        "SELECT status,attempts,(SELECT count(*) FROM message_embeddings) FROM embedding_jobs",
    )
    .fetch_one(&mut read)
    .await
    .unwrap();
    assert_eq!(row, ("done".into(), 2, 1));
    read.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn index_claim_and_backfill_are_bounded_and_invalid_vectors_fail_without_partial_writes() {
    let (temp, writer, task) = fixture(EmbeddingModel::Fake).await;
    for n in 0..35 {
        seed(&writer, &format!("body-{n}")).await;
    }
    let batch = writer.claim_embeddings().await.unwrap();
    assert_eq!(batch.len(), 32);
    assert!(batch.texts().iter().map(String::len).sum::<usize>() <= MODEL_BATCH_BYTES);
    let second = writer.claim_embeddings().await.unwrap();
    assert_eq!(second.len(), 3);
    writer
        .complete_embeddings(batch, Ok(vec![vec![f32::NAN; 384]; 32]))
        .await
        .unwrap();
    writer
        .complete_embeddings(second, Err("fixture failure".into()))
        .await
        .unwrap();
    let mut read = reader(&temp).await;
    let counts: (i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM embedding_jobs WHERE status='failed'),(SELECT count(*) FROM message_embeddings)").fetch_one(&mut read).await.unwrap();
    assert_eq!(counts, (35, 0));
    assert_eq!(writer.backfill_embeddings().await.unwrap().requeued, 32);
    assert_eq!(writer.backfill_embeddings().await.unwrap().requeued, 3);
    assert_eq!(writer.backfill_embeddings().await.unwrap().requeued, 0);
    read.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn index_claim_respects_aggregate_bytes_before_fetching_all_bodies() {
    let (temp, writer, task) = fixture(EmbeddingModel::Fake).await;
    let body = "x".repeat(MODEL_BATCH_BYTES / 2);
    for _ in 0..3 {
        seed(&writer, &body).await;
    }
    let first = writer.claim_embeddings().await.unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(
        first.texts().iter().map(String::len).sum::<usize>(),
        MODEL_BATCH_BYTES
    );
    let second = writer.claim_embeddings().await.unwrap();
    assert_eq!(second.len(), 1);
    writer
        .complete_embeddings(first, Err("fixture teardown".into()))
        .await
        .unwrap();
    writer
        .complete_embeddings(second, Err("fixture teardown".into()))
        .await
        .unwrap();
    drop(writer);
    task.join().await.unwrap();
    drop(temp);
}

#[tokio::test]
async fn index_backfill_combined_new_and_failed_rows_share_one_batch_bound() {
    let (temp, writer, task) = fixture(EmbeddingModel::Off).await;
    for n in 0..35 {
        seed(&writer, &format!("body-{n}")).await;
    }
    drop(writer);
    task.join().await.unwrap();
    let (writer, task) = reopen(&temp, EmbeddingModel::Fake).await;
    assert_eq!(writer.backfill_embeddings().await.unwrap().queued, 32);
    let batch = writer.claim_embeddings().await.unwrap();
    writer
        .complete_embeddings(batch, Err("fixture failure".into()))
        .await
        .unwrap();
    let counts = writer.backfill_embeddings().await.unwrap();
    assert_eq!(counts.queued, 3);
    assert_eq!(
        counts.queued + counts.requeued,
        32,
        "new and failed rows share the same bounded writer batch"
    );
    assert_eq!(writer.backfill_embeddings().await.unwrap().requeued, 3);
    drop(writer);
    task.join().await.unwrap();
}
