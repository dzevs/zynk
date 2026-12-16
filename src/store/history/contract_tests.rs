use super::*;
use crate::{
    authority::fixture_sender,
    core::{
        endpoint::{fixture_target, ResolvedTarget},
        message::{SendCommand, TraceSpec},
        submission::{BoundSend, Submission},
    },
    store::{
        writer::{Admission, Writer, WriterTask},
        StoreIdentity,
    },
    test_support::TestTempDir,
};
use sqlx::Connection;
use std::sync::Arc;

async fn fixture() -> (TestTempDir, Writer, WriterTask, SqliteConnection) {
    let temp = TestTempDir::new();
    let path = temp.path().join("messages.db");
    let (writer, task) = Writer::start(
        &path,
        StoreIdentity {
            backend_host_id: "host".into(),
            zynk_instance_id: "instance".into(),
        },
        "ns".into(),
    )
    .await
    .unwrap();
    let reader = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    (temp, writer, task, reader)
}
async fn seed(writer: &Writer, target: ResolvedTarget, body: &str) -> String {
    let Admission::New(record) = writer
        .fixture_admit(Arc::new(BoundSend {
            source: fixture_sender("a", Some("pi")),
            target,
            input: Submission {
                command: SendCommand::ZynkSend,
                request_id: writer.epoch().issue().unwrap(),
                body: body.into(),
                message_type: Some("review".into()),
                trace: Some(TraceSpec::Explicit("trace-H".into())),
                force: false,
                retry_only: false,
            },
        }))
        .await
        .unwrap()
    else {
        panic!("seed")
    };
    record.persisted.message_id
}
fn ids(response: &InboxResponse) -> Vec<&str> {
    response
        .messages
        .as_ref()
        .unwrap()
        .iter()
        .map(|m| m.message_id.as_str())
        .collect()
}

#[tokio::test]
async fn pane_identity_null_participants_and_legacy_history_stay_readable() {
    let (_temp, writer, task, mut reader) = fixture().await;
    let id = seed(&writer, fixture_target("b"), "preserved body").await;
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(agent_session_source) + count(agent_session_kind) + count(agent_session_value) FROM conversation_participants"
    ).fetch_one(&mut reader).await.unwrap();
    assert_eq!(counts, (2, 0));
    writer.fixture_sql("UPDATE conversation_participants SET agent_session_source='rex:program_resume', agent_session_kind='id', agent_session_value='historical'").await.unwrap();
    let history = thread(&mut reader, "ns", &id).await.unwrap();
    let row = &history.messages.as_ref().unwrap()[0];
    assert_eq!(row.message_id, id);
    assert_eq!(row.body, "preserved body");
    let legacy = serde_json::json!({"agent":"pi", "agent_session":{"agent":"pi","source":"rex:program_resume","kind":"id","value":"historical"}, "identity_tier":"backend_session_verified", "session_provenance":"reported_live"});
    let party: crate::core::message::Party = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(serde_json::to_value(party).unwrap(), legacy);
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn gate3_n02_equal_second_history_uses_ledger_order_not_cross_conversation_sequence() {
    let (_temp, writer, task, mut reader) = fixture().await;
    let first = seed(&writer, fixture_target("b"), "first").await;
    let second = seed(&writer, fixture_target("b"), "second").await;
    let third = seed(&writer, fixture_target("c"), "third").await;
    writer
        .fixture_sql("UPDATE messages SET created_at='2026-12-09T00:00:00Z'")
        .await
        .unwrap();
    let recent = inbox(&mut reader, "ns", Some("pi"), None, 1).await.unwrap();
    let trace = trace(&mut reader, "ns", "trace-H").await.unwrap();
    assert_eq!(ids(&recent), [third.as_str()]);
    let ordered: Vec<String> = trace
        .messages
        .unwrap()
        .into_iter()
        .map(|m| m.message_id)
        .collect();
    assert_eq!(ordered, [first, second, third]);
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn gate3_n02_peer_clock_does_not_control_local_inbox_or_trace_order() {
    let (_temp, writer, task, mut reader) = fixture().await;
    let first = seed(&writer, fixture_target("b"), "local").await;
    let mut copy = crate::store::writer::peer::tests::message();
    copy.created_at = "2000-01-01T00:00:00Z".into();
    copy.trace_id = Some("trace-H".into());
    let later = copy.message_id.clone();
    assert!(matches!(
        writer
            .fixture_import(Arc::new(crate::bridge::AdmittedPeer::fixture(copy)))
            .await
            .unwrap(),
        Admission::New(_)
    ));
    let recent = inbox(&mut reader, "ns", Some("pi"), None, 1).await.unwrap();
    let traced = trace(&mut reader, "ns", "trace-H").await.unwrap();
    assert_eq!(ids(&recent), [later.as_str()]);
    assert_eq!(
        traced
            .messages
            .unwrap()
            .into_iter()
            .map(|m| m.message_id)
            .collect::<Vec<_>>(),
        [first, later]
    );
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn history_default_inbox_is_endpoint_only_and_explicit_agent_is_visibly_wider() {
    let (_temp, writer, task, mut reader) = fixture().await;
    let own = seed(&writer, fixture_target("b"), "own pure body").await;
    let peer = seed(&writer, fixture_target("c"), "peer pure body").await;
    let legacy = seed(&writer, fixture_target("legacy"), "legacy").await;
    writer
        .fixture_sql(
            "UPDATE conversation_participants SET terminal_id=NULL WHERE pane_id='host/rex/legacy'",
        )
        .await
        .unwrap();
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_events")
        .fetch_one(&mut reader)
        .await
        .unwrap();
    for caller in [fixture_sender("b", Some("pi")), fixture_sender("b", None)] {
        let response = inbox(&mut reader, "ns", None, Some(&caller), 50)
            .await
            .unwrap();
        assert_eq!(ids(&response), [own.as_str()]);
        assert!(!ids(&response).contains(&peer.as_str()));
        assert!(!ids(&response).contains(&legacy.as_str()));
        assert!(response.agent.is_none());
        assert_eq!(response.scope.as_deref(), Some("endpoint"));
        assert_eq!(response.endpoint.as_deref(), Some("host/rex/b"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response.to_json()).unwrap()["endpoint"],
            "host/rex/b"
        );
    }
    let response = inbox(&mut reader, "ns", Some("pi"), None, 50)
        .await
        .unwrap();
    for id in [&own, &peer, &legacy] {
        assert!(
            ids(&response).contains(&id.as_str()),
            "missing named id {id}"
        );
    }
    assert_eq!(response.scope.as_deref(), Some("agent_label"));
    assert!(response.to_human().contains("label-wide"));
    assert_eq!(
        inbox(&mut reader, "ns", None, None, 50)
            .await
            .unwrap_err()
            .code,
        "caller_outside_backend"
    );
    for change in ["root-generation", "backend-instance"] {
        let mut key = crate::core::endpoint::fixture_key("b");
        if change == "root-generation" {
            key.generation = "root-b-birth-2".into();
        } else {
            key.backend_instance_id = "new-backend-instance".into();
        }
        let new_root = crate::authority::fixture_sender_from_key(key, Some("pi"));
        assert_eq!(new_root.endpoint().address(), "host/rex/b");
        let response = inbox(&mut reader, "ns", None, Some(&new_root), 50)
            .await
            .unwrap();
        for probe in [&own, &peer, &legacy] {
            assert!(
                !ids(&response).contains(&probe.as_str()),
                "{change} leaked named probe {probe}"
            );
        }
        assert!(ids(&response).is_empty());
    }
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_events")
        .fetch_one(&mut reader)
        .await
        .unwrap();
    assert_eq!(events, after, "read projections must create zero events");
    assert!(sqlx::query("DELETE FROM delivery_events")
        .execute(&mut reader)
        .await
        .is_err());
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn history_thread_trace_keep_order_pure_body_namespace_and_legacy_envelopes() {
    let (_temp, writer, task, mut reader) = fixture().await;
    let first = seed(&writer, fixture_target("b"), "alpha café\nbody").await;
    let second = seed(&writer, fixture_target("b"), "beta body").await;
    let response = thread(&mut reader, "ns", &first).await.unwrap();
    let messages = response.messages.as_ref().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].message_id, first);
    assert_eq!(messages[1].message_id, second);
    assert_eq!(messages[0].body, "alpha café\nbody");
    assert_eq!(messages[0].trace_id.as_deref(), Some("trace-H"));
    assert!(!messages[0].body.contains("Zynk message"));
    assert!(response.to_human().contains("#1"));
    let value = serde_json::to_value(&response).unwrap();
    assert_eq!(value["result"], "ok");
    assert_eq!(value["command"], "zynk thread");
    assert_eq!(value["count"], 2);
    assert!(value["next"].is_string());
    let relocated = thread(&mut reader, "moved-socket", &first).await.unwrap();
    assert_eq!(relocated.socket_namespace.as_deref(), Some("moved-socket"));
    assert_eq!(relocated.count, Some(2));
    assert!(thread(&mut reader, "ns", " ").await.unwrap().is_failed());
    let response = trace(&mut reader, "ns", "trace-H").await.unwrap();
    assert_eq!(
        response
            .messages
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| &m.message_id)
            .collect::<Vec<_>>(),
        [&first, &second]
    );
    assert_eq!(
        trace(&mut reader, "moved-socket", "trace-H")
            .await
            .unwrap()
            .count,
        Some(2)
    );
    assert!(trace(&mut reader, "ns", "bad\ntrace")
        .await
        .unwrap()
        .is_failed());
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn history_oversize_is_explicit_never_truncated_or_returned_as_partial_success() {
    let (_temp, writer, task, mut reader) = fixture().await;
    let body = "x".repeat(300_000);
    let mut first = None;
    for _ in 0..29 {
        first.get_or_insert(seed(&writer, fixture_target("b"), &body).await);
    }
    assert_eq!(
        thread(&mut reader, "ns", first.as_ref().unwrap())
            .await
            .unwrap_err()
            .code,
        "reply_too_large"
    );
    assert_eq!(
        trace(&mut reader, "ns", "trace-H").await.unwrap_err().code,
        "reply_too_large"
    );
    assert_eq!(
        inbox(&mut reader, "ns", Some("pi"), None, 500)
            .await
            .unwrap_err()
            .code,
        "reply_too_large"
    );
    let limited = inbox(&mut reader, "ns", Some("pi"), None, 1).await.unwrap();
    assert_eq!(limited.count, Some(1));
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}
