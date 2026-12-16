use super::*;

mod presentation;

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
async fn remote_submit_counts(holder_origin: bool, endpoints: usize, check_reply_label: bool) {
    use crate::{
        bridge::channel::{Context, OriginExchange},
        store::writer::{OriginAdmission, OriginDraft},
    };
    let origin = Fixture::configured(endpoints, "origin-host", true).await;
    let destination = Fixture::configured(endpoints, "destination-host", true).await;
    if check_reply_label {
        let mut model = destination.model.lock().unwrap();
        let session = model["sessions"]["sessions"][0]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        model["pages"][&session]["blocks"][0]["label"] = "owned-peer::000010".into();
    }
    for (fixture, host) in [(&origin, "destination-host"), (&destination, "origin-host")] {
        fixture.model.lock().unwrap()["peer"]["host_id"] = host.into();
        fixture.model.lock().unwrap()["peer"]["instance_id"] = "instance".into();
        fixture.publish_model();
    }
    let (origin_engine, origin_task, origin_id) = real_engine(&origin, "origin-store").await;
    let (destination_engine, destination_task, destination_id) =
        real_engine(&destination, "destination-store").await;
    let destination_engine =
        destination_engine.with_peer_label(check_reply_label.then(|| "owned-peer".into()));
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
    let expected_source = source.party().clone();
    let expected_source_label = source.rex_pin().unwrap().terminal.route.label.clone();
    let index = if endpoints == 1 { 10 } else { 11 };
    let target_block = format!("block:00000000-0000-0000-0000-{index:012}");
    let target_session = format!("session:00000000-0000-0000-0000-{index:012}");
    let expected_resolved = destination
        .adapter
        .resolve_local(&target_block)
        .await
        .unwrap();
    let expected_target = expected_resolved.party().clone();
    let expected_target_label = expected_resolved
        .rex_pin()
        .map(|pin| pin.route.label.clone());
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
    let selector = format!("destination-host/rex/{target_block}");
    let input = submission(&origin_engine.writer);
    let request_id = input.request_id.clone();
    let body = input.body.clone();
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
    assert_eq!(outcome["request_id"], request_id.as_str());
    let message_id = outcome["message_id"].as_str().unwrap();
    assert!(origin_engine
        .writer
        .recorded_request(request_id.clone())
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
    let events: Vec<Value> = destination
        .frames
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f["method"] == "block.event")
        .map(|f| f["payload"].clone())
        .collect();
    assert_eq!(events.len(), 3, "one paste and two ordered Enter edges");
    for event in &events {
        assert_eq!(event["session_id"], target_session);
        assert_eq!(event["block_id"], target_block);
    }
    assert_eq!(events[0]["event"]["type"], "paste");
    let pasted = events[0]["event"]["payload"]["text"].as_str().unwrap();
    assert!(pasted.ends_with(&body), "wrong paste body: {pasted:?}");
    assert_eq!(pasted.matches(&body).count(), 1);
    // Reconstruct the destination's header from durable metadata and the
    // independently resolved parties, never from the captured paste.
    let mut conn =
        crate::store::db::open_query_readonly_at(&destination.temp.path().join("messages.db"))
            .await
            .unwrap();
    use sqlx::Row;
    let row=sqlx::query("SELECT id,conversation_id,conversation_seq,body_hash,runtime_session_id,socket_namespace,json_extract(meta_json,'$.trace_id') AS trace_id FROM messages WHERE id=?")
        .bind(message_id).fetch_one(&mut conn).await.unwrap();
    let record = crate::store::persistence::PersistedSend {
        message_id: row.get("id"),
        conversation_id: row.get("conversation_id"),
        conversation_seq: row.get("conversation_seq"),
        body_hash: row.get("body_hash"),
        runtime_session_id: row.get("runtime_session_id"),
        socket_namespace: row.get("socket_namespace"),
        trace_id: row.get("trace_id"),
    };
    let header = crate::core::header::render_message_header_with_labels(
        &expected_source,
        &expected_target,
        &record,
        None,
        &crate::core::header_config::HeaderConfig::default(),
        crate::core::header::display_home().as_deref(),
        crate::core::header::HeaderLabels {
            hosts: check_reply_label.then_some(("owned-peer", "destination-store")),
            from: Some(&expected_source_label),
            to: expected_target_label.as_deref(),
            ..Default::default()
        },
    );
    assert_eq!(
        pasted,
        crate::core::header::prepend_header(&header, &body),
        "full destination paste differs"
    );
    use sqlx::Connection;
    conn.close().await.unwrap();

    for (event, action) in events[1..].iter().zip(["press", "release"]) {
        assert_eq!(
            event["event"],
            json!({"type":"key","payload":{"key":"enter","mods":"","consumed_mods":"","text":"","unshifted_codepoint":0,"composing":false,"action":action}})
        );
    }
    for (fixture, role) in [(&origin, "origin"), (&destination, "destination")] {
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
        let attempt: (String, String, String, String, String) = sqlx::query_as(
            "SELECT request_id,message_id,role,source_anchor_id,target_anchor_id FROM v4_attempts",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            attempt,
            (
                request_id.as_str().into(),
                message_id.into(),
                role.into(),
                expected_source.terminal_id.clone().unwrap(),
                expected_target.terminal_id.clone().unwrap()
            )
        );
        let row:(String,String,String,String,String)=sqlx::query_as("SELECT m.id,m.body,m.body_hash,json_array(p.agent_label,p.pane_id,p.terminal_id,p.agent_session_source,p.agent_session_kind,p.agent_session_value),json_array(q.agent_label,q.pane_id,q.terminal_id,q.agent_session_source,q.agent_session_kind,q.agent_session_value) FROM messages m JOIN conversation_participants p ON p.id=m.from_participant_id JOIN conversation_participants q ON q.id=m.to_participant_id")
            .fetch_one(&mut conn).await.unwrap();
        assert_eq!(row.0, message_id);
        assert_eq!(row.1, body);
        assert_eq!(row.2, outcome["body_hash"].as_str().unwrap());
        for (party, joined) in [(&expected_source, row.3), (&expected_target, row.4)] {
            assert_eq!(
                serde_json::from_str::<Value>(&joined).unwrap(),
                json!([party.agent, party.pane, party.terminal_id, null, null, null])
            );
        }
        use sqlx::Connection;
        conn.close().await.unwrap();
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
    for endpoints in [1, 6, 15] {
        remote_submit_counts(true, endpoints, false).await;
    }
}
#[tokio::test]
async fn rrc_02_remote_submit_attached_to_holder_has_no_local_api_spawns() {
    for endpoints in [1, 6, 15] {
        remote_submit_counts(false, endpoints, false).await;
    }
}

#[tokio::test]
async fn crosshost_header_uses_canonical_sender_when_local_label_collides() {
    remote_submit_counts(true, 2, true).await;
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

mod rrc3;
