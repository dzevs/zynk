use super::*;

async fn complete_batch(writer: &Writer, batch: crate::store::indexing::ModelBatch) {
    let len = batch.len();
    if len > 0 {
        assert_eq!(
            writer
                .complete_embeddings(batch, Ok(vec![vec![1.0 / 384_f32.sqrt(); 384]; len]))
                .await
                .unwrap(),
            len as u64
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writer_concurrent_local_peer_completion_index_and_backfill_share_one_order() {
    let temp = temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
    let Admission::New(seed) = writer.admit(Arc::new(bound(&writer))).await.unwrap() else {
        panic!()
    };
    writer
        .complete(
            seed.attempt_id,
            FinalOutcome::Submitted {
                proof: crate::adapters::InputProof::fake(),
                submitted_at: now_rfc3339(),
                status_override: None,
            },
        )
        .await
        .unwrap();
    drop(writer);
    task.join().await.unwrap();
    let (writer, task) =
        Writer::start_with_model(&path, identity(), "ns".into(), EmbeddingModel::Fake)
            .await
            .unwrap();
    assert!(matches!(
        Writer::start(&path, identity(), "second".into()).await,
        Err(DbError {
            code: "db_writer_busy",
            ..
        })
    ));
    const EACH: usize = 12;
    let barrier = Arc::new(tokio::sync::Barrier::new(2 * EACH + 3));
    let mut jobs = tokio::task::JoinSet::new();
    for n in 0..EACH {
        for imported in [false, true] {
            let writer = writer.clone();
            let barrier = barrier.clone();
            jobs.spawn(async move {
                let mut send = bound(&writer);
                send.input.body = format!("local alpha {n}");
                let copy = crate::bridge::AdmittedPeer::fixture(
                    crate::store::writer::peer::tests::message(),
                );
                barrier.wait().await;
                let result = if imported {
                    writer.import(Arc::new(copy)).await
                } else {
                    writer.admit(Arc::new(send)).await
                }
                .unwrap();
                let Admission::New(record) = result else {
                    panic!("distinct request lost its only owner")
                };
                writer
                    .complete(
                        record.attempt_id,
                        FinalOutcome::Submitted {
                            proof: crate::adapters::InputProof::fake(),
                            submitted_at: now_rfc3339(),
                            status_override: None,
                        },
                    )
                    .await
                    .unwrap();
            });
        }
    }
    let indexing = writer.clone();
    let started = barrier.clone();
    jobs.spawn(async move {
        started.wait().await;
        for _ in 0..2 * EACH {
            let batch = indexing.claim_embeddings().await.unwrap();
            complete_batch(&indexing, batch).await;
        }
    });
    let backfill = writer.clone();
    let started = barrier.clone();
    jobs.spawn(async move {
        started.wait().await;
        for _ in 0..EACH {
            backfill.backfill_embeddings().await.unwrap();
        }
    });
    barrier.wait().await;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some(job) = jobs.join_next().await {
            job.unwrap();
        }
    })
    .await
    .unwrap();
    let remaining = writer.claim_embeddings().await.unwrap();
    complete_batch(&writer, remaining).await;
    assert!(writer.claim_embeddings().await.unwrap().is_empty());
    let mut read = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    let total = (2 * EACH + 1) as i64;
    let row:(i64,i64,i64,i64)=sqlx::query_as("SELECT count(*),count(DISTINCT id),count(DISTINCT message_id),count(DISTINCT local_order) FROM v4_attempts").fetch_one(&mut read).await.unwrap();
    assert_eq!(row, (total, total, total, total));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_attempts WHERE role='destination'")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        EACH as i64
    );
    for table in ["messages", "delivery_events", "message_embeddings"] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table}"
            )))
            .fetch_one(&mut read)
            .await
            .unwrap(),
            total,
            "{table}"
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM embedding_jobs WHERE status='done'")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        total
    );
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM (SELECT conversation_id,conversation_seq FROM messages GROUP BY conversation_id,conversation_seq HAVING count(*)!=1)").fetch_one(&mut read).await.unwrap(),0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_attempts WHERE state!='submitted'")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        0
    );
    read.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}
