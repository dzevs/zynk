use super::*;
use crate::{
    authority::fixture_sender_from_key,
    bridge::PeerMessage,
    core::{
        endpoint::{fixture_key, fixture_target},
        message::{body_hash, now_rfc3339, SendCommand},
    },
};

pub(crate) fn message() -> PeerMessage {
    let mut key = fixture_key("origin-a");
    key.backend_host_id = "origin-host".into();
    let source = fixture_sender_from_key(key, Some("pi"), Some("origin-session"));
    let target = fixture_target("b");
    PeerMessage {
        origin_backend_host_id: "origin-host".into(),
        origin_zynk_instance_id: "origin-instance".into(),
        destination_zynk_instance_id: None,
        request_id: Epoch::random().unwrap().issue().unwrap().as_str().into(),
        message_id: new_message_id(),
        command: SendCommand::ZynkSend,
        source: source.endpoint().clone(),
        from: source.party().clone(),
        source_identity: source.identity().clone(),
        target: target.key().clone(),
        to: target.party().clone(),
        body: "alpha pure destination body".into(),
        body_hash: body_hash("alpha pure destination body"),
        parent_id: None,
        trace_id: Some("peer-trace".into()),
        message_type: Some("review".into()),
        force: false,
        created_at: now_rfc3339(),
    }
}

pub(crate) fn m3_identity_profiles() -> Vec<PeerMessage> {
    let mut copies = Vec::new();
    for (agent, session) in [
        (Some("codex"), Some("codex-id")),
        (Some("claude"), Some("claude-id")),
        (Some("pi"), Some("pi-id")),
        (Some("pi"), Some("/owned/pi-session")),
        (None, None),
    ] {
        let mut copy = message();
        copy.from = fixture_sender_from_key(copy.source.clone(), agent, session)
            .party()
            .clone();
        if session == Some("/owned/pi-session") {
            copy.from.agent_session.as_mut().unwrap()["kind"] = "path".into();
        }
        mirror_source(&mut copy);
        copies.push(copy);
    }
    copies
}

fn mirror_source(copy: &mut PeerMessage) {
    copy.source_identity = serde_json::json!({
        "endpoint":copy.source, "agent":copy.from.agent, "session":copy.from.agent_session,
        "tier":copy.from.identity_tier, "provenance":copy.from.session_provenance,
    });
}

pub(crate) fn m3_conflicting_profiles() -> Vec<(&'static str, PeerMessage)> {
    let mut cases = Vec::new();
    for (case, index, new_kind, new_source, tier) in [
        ("Codex kind", 0, Some("path"), None, None),
        ("Claude kind", 1, Some("path"), None, None),
        ("Claude source", 1, None, Some("zynk:codex"), None),
        ("Pi relative path", 2, Some("path"), None, None),
        ("Pi tier", 2, None, None, Some("hook_session_verified")),
        ("Pi source", 3, None, Some("operator"), None),
    ] {
        let mut copy = m3_identity_profiles().remove(index);
        let session = copy.from.agent_session.as_mut().unwrap();
        if let Some(kind) = new_kind {
            session["kind"] = kind.into();
        }
        if let Some(source) = new_source {
            session["source"] = source.into();
        }
        if let Some(tier) = tier {
            copy.from.identity_tier = Some(tier.into());
        }
        mirror_source(&mut copy);
        cases.push((case, copy));
    }
    let mut copy = message();
    copy.to.identity_tier = Some("endpoint_verified".into());
    cases.push(("destination endpoint with an agent", copy));
    let mut copy = message();
    copy.to = fixture_sender_from_key(copy.target.clone(), Some("pi"), Some("pi-id"))
        .party()
        .clone();
    copy.to.agent_session.as_mut().unwrap()["source"] = "zynk:codex".into();
    cases.push(("destination Pi source", copy));
    cases
}

pub(crate) async fn m3_copy_counts(conn: &mut SqliteConnection) -> (i64, i64, i64) {
    sqlx::query_as("SELECT (SELECT count(*) FROM conversation_participants), (SELECT count(*) FROM messages), (SELECT count(*) FROM v4_attempts)")
        .fetch_one(conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn m3_g3_01_writer_requires_rex_profiles_even_for_mirrored_assertions() {
    let temp = super::super::tests::temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, super::super::tests::identity(), "ns".into())
        .await
        .unwrap();
    let mut read = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    let mut failures = Vec::new();
    for (case, copy) in m3_conflicting_profiles() {
        let result = writer
            .fixture_import(Arc::new(AdmittedPeer::fixture(copy)))
            .await;
        if !matches!(result, Err(error) if error.code == "peer_record_invalid") {
            failures.push(case);
        }
    }
    let counts = m3_copy_counts(&mut read).await;
    assert_eq!((failures, counts), (vec![], (0, 0, 0)));
    read.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn peer_copy_commits_original_identity_origin_epoch_and_external_parent_before_input() {
    let temp = super::super::tests::temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, super::super::tests::identity(), "ns".into())
        .await
        .unwrap();
    let mut frame = message();
    frame.parent_id = Some("origin-parent-not-local".into());
    let copy = Arc::new(AdmittedPeer::fixture(frame.clone()));
    let Admission::New(record) = writer
        .fixture_import(copy.clone())
        .await
        .expect("destination must accept an origin-scoped copy with an absent parent")
    else {
        panic!("new copy has no attempt owner")
    };
    assert_eq!(record.persisted.message_id, frame.message_id);
    assert_eq!(record.persisted.body_hash, frame.body_hash);
    assert_eq!(
        record.recovery["derived_parent_id"],
        "origin-parent-not-local"
    );
    assert_eq!(record.recovery["parent_location"], "origin_only");
    let mut read = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    let row: (String,String,String,String,String) = sqlx::query_as("SELECT role,request_epoch,created_epoch,state,(SELECT parent_id FROM v4_external_parents WHERE message_id=v4_attempts.message_id) FROM v4_attempts").fetch_one(&mut read).await.unwrap();
    assert_eq!(row.0, "destination");
    assert_eq!(
        row.1,
        crate::core::request_id::RequestId::parse(&frame.request_id)
            .unwrap()
            .epoch_hex()
    );
    assert_eq!(row.2, writer.epoch().hex());
    assert_ne!(row.1, row.2);
    assert_eq!(row.3, "in_flight");
    assert_eq!(row.4, frame.parent_id.clone().unwrap());
    let stored: (String, String, Option<String>, String) = sqlx::query_as(
        "SELECT body,body_hash,derived_parent_id,meta_json FROM messages WHERE id=?",
    )
    .bind(&frame.message_id)
    .fetch_one(&mut read)
    .await
    .unwrap();
    assert_eq!(
        stored,
        (
            frame.body.clone(),
            frame.body_hash.clone(),
            None,
            serde_json::json!({"trace_id":"peer-trace"}).to_string()
        )
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM delivery_events")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        0
    );
    assert!(matches!(
        writer.fixture_import(copy).await.unwrap(),
        Admission::Existing(_)
    ));
    let mut conflict = frame.clone();
    conflict.body.push('!');
    conflict.body_hash = body_hash(&conflict.body);
    assert_eq!(
        writer
            .fixture_import(Arc::new(AdmittedPeer::fixture(conflict)))
            .await
            .unwrap_err()
            .code,
        "request_conflict"
    );
    read.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn peer_copy_parent_reads_distinguish_origin_only_and_local_without_fetching() {
    let temp = super::super::tests::temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, super::super::tests::identity(), "ns".into())
        .await
        .unwrap();
    let mut m = message();
    m.parent_id = Some("missing-original-parent".into());
    let Admission::New(first) = writer
        .fixture_import(Arc::new(AdmittedPeer::fixture(m.clone())))
        .await
        .unwrap()
    else {
        panic!()
    };
    let mut read = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    let thread = crate::store::history::thread(&mut read, "ns", &m.message_id)
        .await
        .unwrap();
    let json = serde_json::to_value(&thread).unwrap();
    assert_eq!(
        json["messages"][0]["derived_parent_id"],
        "missing-original-parent"
    );
    assert_eq!(json["messages"][0]["parent_location"], "origin_only");
    assert!(thread
        .to_human()
        .contains("parent missing-original-parent (origin ledger; not local)"));
    let mut child = message();
    child.parent_id = Some(m.message_id.clone());
    let Admission::New(second) = writer
        .fixture_import(Arc::new(AdmittedPeer::fixture(child.clone())))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(second.recovery.get("parent_location").is_none());
    let local:(Option<String>,i64)=sqlx::query_as("SELECT derived_parent_id,(SELECT count(*) FROM v4_external_parents WHERE message_id=messages.id) FROM messages WHERE id=?").bind(&child.message_id).fetch_one(&mut read).await.unwrap();
    assert_eq!(local, (Some(m.message_id), 0));
    assert_eq!(
        first.persisted.body_hash,
        body_hash("alpha pure destination body")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM delivery_events")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        0
    );
    read.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn peer_copy_invalid_hash_scope_bounds_and_collision_never_partially_write() {
    let temp = super::super::tests::temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, super::super::tests::identity(), "ns".into())
        .await
        .unwrap();
    for change in ["hash", "origin", "target", "session", "oversize", "parent"] {
        let mut copy = AdmittedPeer::fixture(message());
        match change {
            "hash" => copy.message.body.push('!'),
            "origin" => copy.peer_host_id = "other-host".into(),
            "target" => copy.message.target.generation = "different-birth".into(),
            "session" => copy.message.from.session_provenance = Some("restored_intent".into()),
            "oversize" => {
                copy.message.body = "x".repeat(crate::core::MAX_REQUEST_BYTES);
                copy.message.body_hash = body_hash(&copy.message.body);
            }
            "parent" => copy.message.parent_id = Some(copy.message.message_id.clone()),
            _ => unreachable!(),
        }
        assert_eq!(
            writer
                .fixture_import(Arc::new(copy))
                .await
                .unwrap_err()
                .code,
            "peer_record_invalid",
            "{change}"
        );
    }
    let mut read = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        0
    );
    let m = message();
    writer
        .fixture_import(Arc::new(AdmittedPeer::fixture(m.clone())))
        .await
        .unwrap();
    let mut collision = message();
    collision.message_id = m.message_id;
    assert_eq!(
        writer
            .fixture_import(Arc::new(AdmittedPeer::fixture(collision)))
            .await
            .unwrap_err()
            .code,
        "request_conflict"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_attempts")
            .fetch_one(&mut read)
            .await
            .unwrap(),
        1
    );
    read.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn peer_copy_transaction_failure_rolls_back_parent_fts_and_dedup_mapping() {
    let temp = super::super::tests::temp();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(&path, super::super::tests::identity(), "ns".into())
        .await
        .unwrap();
    let mut read = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    writer.fixture_sql("CREATE TRIGGER fixture_peer_attempt_failure BEFORE INSERT ON v4_attempts BEGIN SELECT RAISE(ABORT,'owned destination fault'); END").await.unwrap();
    let mut m = message();
    m.parent_id = Some("missing-parent".into());
    assert!(writer
        .fixture_import(Arc::new(AdmittedPeer::fixture(m)))
        .await
        .is_err());
    for table in [
        "messages",
        "conversation_participants",
        "v4_attempts",
        "v4_external_parents",
        "v4_endpoint_anchors",
        "embedding_jobs",
    ] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table}"
            )))
            .fetch_one(&mut read)
            .await
            .unwrap(),
            0,
            "{table}"
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'alpha'"
        )
        .fetch_one(&mut read)
        .await
        .unwrap(),
        0
    );
    read.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}
