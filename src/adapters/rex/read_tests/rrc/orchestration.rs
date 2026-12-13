use super::*;

async fn real_engine(
    fixture: &Fixture,
    instance: &str,
) -> (
    crate::service::Engine<RexAdapter>,
    crate::store::writer::WriterTask,
    crate::store::StoreIdentity,
) {
    let identity = crate::store::StoreIdentity {
        backend_host_id: fixture.model.lock().unwrap()["status"]["host_id"]
            .as_str()
            .unwrap()
            .into(),
        zynk_instance_id: instance.into(),
    };
    let (writer, task) = crate::store::writer::Writer::start(
        &fixture.temp.path().join("messages.db"),
        identity.clone(),
        "rrc".into(),
    )
    .await
    .unwrap();
    let engine = crate::service::Engine::new(
        writer,
        Arc::new(fixture.adapter.clone()),
        crate::core::header_config::HeaderConfig::default(),
    );
    (engine, task, identity)
}
fn submission(writer: &crate::store::writer::Writer) -> crate::core::submission::Submission {
    crate::core::submission::Submission {
        command: crate::core::message::SendCommand::ZynkSend,
        request_id: writer.epoch().issue().unwrap(),
        body: "owned orchestration count control".into(),
        message_type: None,
        trace: None,
        force: false,
        retry_only: false,
    }
}
async fn remote_submit_counts(holder_origin: bool) {
    use crate::{
        bridge::channel::{Context, OriginExchange},
        store::writer::{OriginAdmission, OriginDraft},
    };
    let origin = Fixture::configured(2, "origin-host", true).await;
    let destination = Fixture::configured(2, "destination-host", true).await;
    for (fixture, host) in [(&origin, "destination-host"), (&destination, "origin-host")] {
        fixture.model.lock().unwrap()["peer"]["host_id"] = host.into();
        fixture.model.lock().unwrap()["peer"]["instance_id"] = "instance".into();
        fixture.publish_model();
    }
    let (origin_engine, origin_task, origin_id) = real_engine(&origin, "origin-store").await;
    let (destination_engine, destination_task, destination_id) =
        real_engine(&destination, "destination-store").await;
    let side = |holder| {
        if holder {
            link::LinkSide::Holder {
                label: "owned-peer",
                owned_session: "session:00000000-0000-0000-0000-000000000001",
            }
        } else {
            link::LinkSide::Attached
        }
    };
    let source = fixture_read_sender(origin.adapter.clone(), origin.roots[0])
        .await
        .unwrap();
    let facts = origin
        .adapter
        .inspect_link(
            side(holder_origin),
            &origin.paths,
            RexAdapter::deadline(),
            None,
        )
        .await
        .unwrap();
    let other_facts = destination
        .adapter
        .inspect_link(
            side(!holder_origin),
            &destination.paths,
            RexAdapter::deadline(),
            None,
        )
        .await
        .unwrap();
    let context = Context::checked(&facts, &origin_id, &destination_id.zynk_instance_id).unwrap();
    let other_context =
        Context::checked(&other_facts, &destination_id, &origin_id.zynk_instance_id).unwrap();
    let selector = "destination-host/rex/block:00000000-0000-0000-0000-000000000011".to_owned();
    let input = submission(&origin_engine.writer);
    let request_id = input.request_id.clone();
    let OriginAdmission::New(prepared) = origin_engine
        .writer
        .prepare_origin(OriginDraft {
            source,
            selector: selector.clone(),
            input,
        })
        .await
        .unwrap()
    else {
        panic!("new request")
    };
    let (_owned_socket, dial, socket) = link::fixture_pair(facts.carrier().clone()).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    // Attached origins learn the holder scope through the real Hello-only
    // announcement path, before opening their outbound exchange.
    let announcement = if !holder_origin {
        let (_probe_dir, probe, accepted) = link::fixture_pair(facts.carrier().clone()).await;
        let ((), seen) = tokio::join!(
            async {
                let probe = OriginExchange::open(probe, other_context.clone(), None, deadline)
                    .await
                    .unwrap();
                drop(probe);
            },
            origin_engine.serve_peer(accepted, context.clone(), deadline)
        );
        Some(seen.unwrap())
    } else {
        None
    };
    let (outcome, served) = tokio::join!(
        async {
            let exchange = OriginExchange::open(dial, context, announcement.as_ref(), deadline)
                .await
                .unwrap()
                .resolve(selector, deadline)
                .await
                .unwrap();
            origin_engine
                .submit_prepared_exchange(prepared, exchange)
                .await
                .unwrap()
        },
        destination_engine.serve_peer(socket, other_context, deadline)
    );
    assert!(served.is_ok(), "{served:?}");
    assert_eq!(outcome["delivery_status"], "submitted", "{outcome}");
    assert!(origin_engine
        .writer
        .recorded_request(request_id)
        .await
        .unwrap()
        .unwrap()
        .message_id
        .is_some());
    assert_eq!(
        origin
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f["method"] == "block.event")
            .count(),
        0
    );
    assert_eq!(
        destination
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f["method"] == "block.event")
            .count(),
        3,
        "one paste and two Enter edges"
    );
    for fixture in [&origin, &destination] {
        assert!(
            !fixture
                .cli_reads()
                .lines()
                .any(|line| line.starts_with("local:api:")),
            "{}",
            fixture.cli_reads()
        );
        let mut conn =
            crate::store::db::open_query_readonly_at(&fixture.temp.path().join("messages.db"))
                .await
                .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }
    drop(origin_engine);
    drop(destination_engine);
    origin_task.join().await.unwrap();
    destination_task.join().await.unwrap();
    origin.close().await;
    destination.close().await;
}
#[tokio::test]
async fn rrc_02_remote_submit_holder_to_attached_has_no_local_api_spawns() {
    remote_submit_counts(true).await;
}
#[tokio::test]
async fn rrc_02_remote_submit_attached_to_holder_has_no_local_api_spawns() {
    remote_submit_counts(false).await;
}

async fn assert_definite_submit_refusal(
    fixture: &Fixture,
    engine: &crate::service::Engine<RexAdapter>,
    result: &Value,
) {
    assert_eq!(result["error"]["code"], "backend_unavailable", "{result}");
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    assert!(result.get("proof").is_none());
    assert!(
        fixture
            .frames
            .lock()
            .unwrap()
            .iter()
            .all(|frame| frame["method"] != "block.event"),
        "paste or Enter escaped"
    );
    let mut conn =
        crate::store::db::open_query_readonly_at(&fixture.temp.path().join("messages.db"))
            .await
            .unwrap();
    let unfinished: i64 =
        sqlx::query_scalar("SELECT count(*) FROM v4_attempts WHERE state != 'failed'")
            .fetch_one(&mut conn)
            .await
            .unwrap();
    assert_eq!(unfinished, 0, "a queued continuation survived refusal");
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_attempts")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        attempts, 1,
        "the actual Submit must retain exactly one terminal refusal"
    );
    assert_eq!(engine.writer.fixture_queued_writes(), 0);
}
#[tokio::test]
async fn rrc_06_actual_submit_failed_control_read_has_no_input() {
    let fixture = Fixture::configured(2, "host", true).await;
    let (engine, task, _) = real_engine(&fixture, "local-store").await;
    let source = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    let target = fixture
        .adapter
        .resolve_local("block:00000000-0000-0000-0000-000000000011")
        .await
        .unwrap();
    *fixture.mode.lock().unwrap() = "program-closed";
    let result = engine
        .submit(crate::core::submission::BoundSend {
            source,
            target,
            input: submission(&engine.writer),
        })
        .await
        .unwrap();
    assert_definite_submit_refusal(&fixture, &engine, &result).await;
    drop(engine);
    task.join().await.unwrap();
    fixture.close().await;
}
#[tokio::test]
async fn rrc_06_actual_submit_epoch_change_after_status_persistence_has_no_input() {
    let fixture = Fixture::configured(2, "host", true).await;
    fixture.model.lock().unwrap()["statuses"]["block:00000000-0000-0000-0000-000000000011"]
        ["records"][0]["state"] = "blocked".into();
    fixture.model.lock().unwrap()["statuses"]["block:00000000-0000-0000-0000-000000000011"]
        ["records"][0]["kind"] = "permission".into();
    let (engine, task, _) = real_engine(&fixture, "local-store").await;
    let source = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    let target = fixture
        .adapter
        .resolve_local("block:00000000-0000-0000-0000-000000000011")
        .await
        .unwrap();
    let (committed, ack) = engine.writer.fixture_hold_force_ack();
    let mut input = submission(&engine.writer);
    input.force = true;
    let mut pending = Box::pin(engine.submit(crate::core::submission::BoundSend {
        source,
        target,
        input,
    }));
    tokio::select! {
        result=&mut pending => panic!("Submit never reached persisted status: {result:?}"),
        result=committed => result.unwrap(),
    }
    fixture.model.lock().unwrap()["status"]["instance_id"] = "changed-after-persist".into();
    ack.send(()).unwrap();
    let result = pending.await.unwrap();
    assert_definite_submit_refusal(&fixture, &engine, &result).await;
    assert_eq!(
        result["status_override"]["state"], "blocked",
        "post-persist audit retained: {result}"
    );
    drop(engine);
    task.join().await.unwrap();
    fixture.close().await;
}
