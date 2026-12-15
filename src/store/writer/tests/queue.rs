use super::*;

async fn abandoned_admission(destination: bool, before_commit: bool) {
    let temp = temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
    let (entered, staged) = oneshot::channel();
    let (release, hold) = oneshot::channel();
    if before_commit {
        *writer.admission_barrier.lock().unwrap() = Some((entered, hold));
    }
    let (reply, receive) = oneshot::channel();
    let reply = AdmissionReply {
        reply,
        slot: Some(writer.reserve_completion().unwrap()),
    };
    let cmd = if destination {
        Write::Import(
            Arc::new(crate::bridge::AdmittedPeer::fixture(
                crate::store::writer::peer::tests::message(),
            )),
            None,
            reply,
        )
    } else {
        Write::Admit(Arc::new(bound(&writer)), reply)
    };
    assert!(writer.tx.try_send(cmd).is_ok());
    if before_commit {
        tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, staged)
            .await
            .unwrap()
            .unwrap();
        drop(receive);
        release.send(()).unwrap();
    } else {
        // The actor completed the transaction and put the result in the
        // channel. The receiver has never polled or taken that result.
        writer.ready().await.unwrap();
        let mut conn = crate::store::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT state FROM v4_attempts")
                .fetch_one(&mut conn)
                .await
                .unwrap(),
            "in_flight"
        );
        conn.close().await.unwrap();
        drop(receive);
    }
    drop(writer);
    task.join().await.unwrap();
    let mut conn = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT state,error_code FROM v4_attempts")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    let messages: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    if before_commit {
        assert!(
            rows.is_empty(),
            "known cancellation must roll back before commit: {rows:?}"
        );
        assert_eq!(messages, 0);
    } else {
        assert_eq!(rows, [("failed".into(), Some("request_cancelled".into()))]);
        assert_eq!(messages, 1);
        let event: (String, String) =
            sqlx::query_as("SELECT event_type,proof_source FROM delivery_events")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(event, ("failed".into(), "engine.refused".into()));
    }
    conn.close().await.unwrap();
}

#[tokio::test]
async fn gate3_07_local_cancel_known_before_commit_rolls_back() {
    abandoned_admission(false, true).await;
}
#[tokio::test]
async fn gate3_07_peer_cancel_known_before_commit_rolls_back() {
    abandoned_admission(true, true).await;
}
#[tokio::test]
async fn gate3_07_unconsumed_local_admission_finalizes_without_effect() {
    abandoned_admission(false, false).await;
}
#[tokio::test]
async fn gate3_07_unconsumed_destination_admission_finalizes_without_effect() {
    abandoned_admission(true, false).await;
}

#[tokio::test]
async fn gate3_08_embedding_completion_survives_a_full_ordinary_queue() {
    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };
    let temp = temp();
    let path = temp.path().join("messages.db");
    let (writer, task) =
        Writer::start_with_model(&path, identity(), "ns".into(), EmbeddingModel::Fake)
            .await
            .unwrap();
    assert!(matches!(
        writer
            .fixture_admit(Arc::new(bound(&writer)))
            .await
            .unwrap(),
        Admission::New(_)
    ));
    let batch = writer.claim_embeddings().await.unwrap();
    assert_eq!(batch.len(), 1);
    let release = pause(&writer).await;
    for _ in 0..QUEUE_CAPACITY {
        let (reply, receive) = oneshot::channel();
        assert!(writer.tx.try_send(Write::Ready(reply)).is_ok());
        drop(receive);
    }
    let result = {
        let future = writer.complete_embeddings(batch, Err("owned fixture model failure".into()));
        tokio::pin!(future);
        let initial = poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await;
        release.send(()).unwrap();
        match initial {
            Poll::Ready(result) => result,
            Poll::Pending => future.await,
        }
    };
    let mut conn = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    assert_eq!(result.unwrap(), 1);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM embedding_jobs")
            .fetch_one(&mut conn)
            .await
            .unwrap(),
        "failed"
    );
    conn.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn gate2_m6_every_completion_survives_saturated_admissions() {
    let temp = temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
    let mut records = Vec::new();
    for _ in 0..32 {
        let Admission::New(record) = writer
            .fixture_admit(Arc::new(bound(&writer)))
            .await
            .unwrap()
        else {
            panic!("fixture request must be new");
        };
        records.push((record, writer.reserve_completion().unwrap()));
    }
    let release = pause(&writer).await;
    for _ in 0..QUEUE_CAPACITY {
        let (reply, receive) = oneshot::channel();
        assert!(writer
            .tx
            .try_send(Write::Admit(
                Arc::new(bound(&writer)),
                AdmissionReply::fixture(reply)
            ))
            .is_ok());
        drop(receive);
    }
    let completed: Vec<_> = records
        .into_iter()
        .map(|(record, reserved)| {
            reserved.enqueue(
                record.attempt_id,
                FinalOutcome::engine_refused(crate::core::message::SendError {
                    code: "agent_blocked".into(),
                    message: "owned blocked fixture".into(),
                    context: None,
                }),
            )
        })
        .collect();
    release.send(()).unwrap();
    drop(writer);
    task.join().await.unwrap();
    for result in completed {
        let outcome = result
            .await
            .expect("admissions cannot consume a completion slot")
            .unwrap();
        assert_eq!(outcome["error"]["code"], "agent_blocked");
    }
    let mut reader = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    let failed = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM v4_attempts WHERE state='failed' AND error_code='agent_blocked'",
    )
    .fetch_one(&mut reader)
    .await
    .unwrap();
    assert_eq!(failed, 32);
}

async fn pause(writer: &Writer) -> oneshot::Sender<()> {
    let (entered, receive) = oneshot::channel();
    let (release, held) = oneshot::channel();
    assert!(writer
        .tx
        .try_send(Write::FixturePause(entered, held))
        .is_ok());
    tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, receive)
        .await
        .unwrap()
        .unwrap();
    release
}

#[tokio::test]
async fn writer_fault_surface_queue_cancellation_and_overload_never_mutate() {
    let temp = temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
    let release = pause(&writer).await;
    for _ in 0..64 {
        let (reply, receive) = oneshot::channel();
        assert!(writer
            .tx
            .try_send(Write::Admit(
                Arc::new(bound(&writer)),
                AdmissionReply::fixture(reply)
            ))
            .is_ok());
        drop(receive);
    }
    assert_eq!(
        writer
            .fixture_admit(Arc::new(bound(&writer)))
            .await
            .unwrap_err()
            .code,
        "overloaded"
    );
    release.send(()).unwrap();
    let (reply, receive) = oneshot::channel();
    // Queue one fixture barrier with backpressure, then observe its completion;
    // releasing the pause alone does not mean the bounded queue drained yet.
    tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, async {
        assert!(writer.tx.send(Write::Ready(reply)).await.is_ok());
        receive.await.unwrap().unwrap();
    })
    .await
    .unwrap();
    writer.ready().await.unwrap();
    let mut reader = super::super::super::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    for table in [
        "messages",
        "v4_attempts",
        "delivery_events",
        "embedding_jobs",
    ] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&mut reader)
                .await
                .unwrap();
        assert_eq!(count, 0, "cancelled/overloaded command mutated {table}");
    }
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn writer_fault_surface_panic_completes_waiters_and_closed_is_not_queue_overload() {
    let temp = temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
    let release = pause(&writer).await;
    assert!(writer.tx.try_send(Write::FixturePanic).is_ok());
    let (reply, receive) = oneshot::channel();
    assert!(writer.tx.try_send(Write::Status(reply)).is_ok());
    release.send(()).unwrap();
    assert!(
        tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, receive)
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(task.join().await.unwrap_err().code, "writer_panicked");
    assert_eq!(
        writer
            .fixture_admit(Arc::new(bound(&writer)))
            .await
            .unwrap_err()
            .code,
        "writer_unavailable"
    );
    assert_eq!(
        writer.status().await.unwrap_err().code,
        "writer_unavailable"
    );
    assert_eq!(writer.ready().await.unwrap_err().code, "writer_unavailable");
    drop(writer);
    let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
    writer.ready().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn writer_unknown_reconciliation_keeps_the_pre_input_audit_without_another_event() {
    let temp = temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
    let mut input = bound(&writer);
    input.input.force = true;
    let Admission::New(record) = writer.fixture_admit(Arc::new(input)).await.unwrap() else {
        panic!()
    };
    let status = crate::adapters::ProgramStatus {
        state: "blocked".into(),
        kind: Some("permission".into()),
        msg: Some("the receiver observed this before input".into()),
    };
    writer
        .persist_force_status(&record.attempt_id, status.clone(), Default::default())
        .await
        .unwrap();
    assert!(writer
        .persist_force_status(&record.attempt_id, status.clone(), Default::default())
        .await
        .is_err());
    let known = writer
        .complete(record.attempt_id.clone(), FinalOutcome::unknown())
        .await
        .unwrap();
    assert_eq!(known["error"]["code"], "delivery_unknown");
    assert!(known.get("proof").is_none());
    assert_eq!(known["status_override"]["state"], "blocked");
    assert_eq!(known["status_override"]["kind"], "permission");
    assert!(writer
        .persist_force_status(&record.attempt_id, status.clone(), Default::default())
        .await
        .is_err());
    assert_eq!(
        writer
            .complete(
                record.attempt_id,
                FinalOutcome::unknown().with_audit(AttemptAudit {
                    status_override: Some(crate::adapters::ProgramStatus {
                        kind: Some("other".into()),
                        ..status
                    }),
                    ..AttemptAudit::default()
                })
            )
            .await
            .unwrap(),
        known
    );
    let mut read = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM delivery_events")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        1,
        "audit enrichment is not another delivery event"
    );
    read.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}
