use super::*;

#[tokio::test]
async fn gate2_m6_every_completion_survives_saturated_admissions() {
    let temp = temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
    let mut records = Vec::new();
    for _ in 0..32 {
        let Admission::New(record) = writer.admit(Arc::new(bound(&writer))).await.unwrap() else {
            panic!("fixture request must be new");
        };
        records.push((record, writer.reserve_completion().unwrap()));
    }
    let release = pause(&writer).await;
    for _ in 0..QUEUE_CAPACITY {
        let (reply, receive) = oneshot::channel();
        assert!(writer
            .tx
            .try_send(Write::Admit(Arc::new(bound(&writer)), reply))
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
            .try_send(Write::Admit(Arc::new(bound(&writer)), reply))
            .is_ok());
        drop(receive);
    }
    assert_eq!(
        writer
            .admit(Arc::new(bound(&writer)))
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
            .admit(Arc::new(bound(&writer)))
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
async fn writer_unknown_reconciliation_keeps_new_status_audit_without_another_delivery_event() {
    let temp = temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
    let mut input = bound(&writer);
    input.input.force = true;
    let Admission::New(record) = writer.admit(Arc::new(input)).await.unwrap() else {
        panic!()
    };
    let old = writer
        .complete(record.attempt_id.clone(), FinalOutcome::unknown())
        .await
        .unwrap();
    assert!(old.get("status_override").is_none());
    let status = crate::adapters::ProgramStatus {
        state: "blocked".into(),
        kind: Some("permission".into()),
        msg: Some("the receiver observed this before input".into()),
    };
    let known = writer
        .complete(
            record.attempt_id.clone(),
            FinalOutcome::unknown().with_audit(AttemptAudit {
                status_override: Some(status.clone()),
                ..AttemptAudit::default()
            }),
        )
        .await
        .unwrap();
    assert_eq!(known["error"]["code"], "delivery_unknown");
    assert!(known.get("proof").is_none());
    assert_eq!(known["status_override"]["state"], "blocked");
    assert_eq!(known["status_override"]["kind"], "permission");
    assert_eq!(
        writer
            .complete(
                record.attempt_id,
                FinalOutcome::unknown().with_audit(AttemptAudit {
                    status_override: Some(status),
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
