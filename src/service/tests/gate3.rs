use super::*;

#[tokio::test]
async fn gate3_02_target_key_and_party_must_not_name_different_endpoints() {
    let (_temp, engine, adapter, task) = fixture().await;
    let key = crate::core::endpoint::fixture_key("b");
    let other = crate::core::endpoint::fixture_key("c").party(Some("pi".into()));
    let rejected = match ResolvedTarget::from_backend(key, other) {
        Err(_) => true,
        Ok(target) => {
            let mut input = send(&engine);
            input.target = target;
            engine.submit(input).await.is_err()
        }
    };
    assert_no_party_or_inbox(&adapter.path).await;
    assert!(adapter.writes.lock().unwrap().is_empty());
    assert!(rejected);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn gate3_02_peer_source_display_address_must_match_the_asserted_source_key() {
    let (_temp, engine, adapter, task) = fixture().await;
    let mut message = crate::store::writer::peer::tests::message();
    message.from.pane = Some("remote-host/rex/another-endpoint".into());
    let result = engine
        .receive_peer(crate::bridge::AdmittedPeer::fixture(message))
        .await;
    assert_no_party_or_inbox(&adapter.path).await;
    assert!(adapter.writes.lock().unwrap().is_empty());
    assert_eq!(result.unwrap_err().code, "peer_record_invalid");
    drop(engine);
    task.join().await.unwrap();
}

async fn assert_no_party_or_inbox(path: &std::path::Path) {
    use sqlx::Connection;
    let mut read = crate::store::db::open_query_readonly_at(path)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM messages)+(SELECT count(*) FROM conversation_participants)",
    )
    .fetch_one(&mut read)
    .await
    .unwrap();
    assert_eq!(count, 0, "contradictory party must not reach the ledger");
    for id in ["b", "c"] {
        let caller = fixture_sender(id, Some("pi"), Some("S"));
        let result = crate::store::history::inbox(&mut read, "ns", None, Some(&caller), 20)
            .await
            .unwrap();
        assert_eq!(result.count, Some(0));
    }
    read.close().await.unwrap();
}

#[tokio::test]
async fn gate3_10_shell_target_receives_body_only_local_and_fake_peer() {
    let (_temp, engine, adapter, task) = fixture().await;
    let key = crate::core::endpoint::fixture_key("shell");
    let mut send = send(&engine);
    send.source = fixture_sender("other-shell", None, None);
    send.target = ResolvedTarget::from_backend(key.clone(), key.party(None)).unwrap();
    let local_text = send.input.body.clone();
    assert_eq!(
        engine.submit(send).await.unwrap()["delivery_status"],
        "submitted"
    );
    let mut copy = crate::store::writer::peer::tests::message();
    copy.target = key.clone();
    copy.to = key.party(None);
    let peer_text = copy.body.clone();
    let result = engine
        .receive_peer(crate::bridge::AdmittedPeer::fixture(copy))
        .await
        .unwrap();
    assert_eq!(result["delivery_status"], "submitted");
    assert_eq!(&*adapter.writes.lock().unwrap(), &[local_text, peer_text]);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn gate3_10_agent_headers_keep_mandatory_identity_on_local_and_fake_peer_paths() {
    let (_temp, engine, adapter, task) = fixture().await;
    let mut input = send(&engine);
    input.source = fixture_sender("shell", None, None);
    let local = engine.submit(input).await.unwrap();
    let mut copy = crate::store::writer::peer::tests::message();
    let mut key = crate::core::endpoint::fixture_key("source-shell");
    key.backend_host_id.clone_from(&copy.origin_backend_host_id);
    let source = crate::authority::fixture_sender_from_key(key, None, None);
    copy.source = source.endpoint().clone();
    copy.from = source.party().clone();
    copy.source_identity = source.identity().clone();
    copy.message_type = Some("review".into());
    let remote_label = copy.origin_backend_host_id.clone();
    let peer = engine
        .receive_peer(crate::bridge::AdmittedPeer::fixture(copy))
        .await
        .unwrap();
    {
        let writes = adapter.writes.lock().unwrap();
        assert_eq!(writes.len(), 2);
        assert!(writes[0].contains("from: non-agent host/rex/shell"));
        assert!(writes[1].contains(&format!("from: non-agent {remote_label}/rex/source-shell")));
        assert!(writes[1].contains(&format!("hosts: {remote_label} -> host")));
        for (text, result) in writes.iter().zip([local, peer]) {
            assert!(text.contains("type: review"));
            assert!(text.contains(&format!("id: {}", result["message_id"].as_str().unwrap())));
        }
    }
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn gate3_05_force_refuses_over_limit_status_before_input_and_records_the_failure() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
        state: "blocked".into(),
        kind: Some("question".into()),
        msg: Some("x".repeat(crate::core::MAX_REPLY_BYTES + 1)),
    }));
    let mut input = send(&engine);
    input.input.force = true;
    let result = engine.submit(input.clone()).await.unwrap();
    let count = adapter.writes.lock().unwrap().len();
    let mut reader = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let (state, code, event): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT a.state,a.error_code,e.payload_json FROM v4_attempts a LEFT JOIN delivery_events e ON e.message_id=a.message_id WHERE a.request_id=?",
    ).bind(input.input.request_id.as_str()).fetch_one(&mut reader).await.unwrap();
    reader.close().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
    assert_eq!(count, 0, "cannot type if the forced audit cannot fit");
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    assert_eq!(result["error"]["code"], "reply_too_large");
    assert_eq!(state, "failed");
    assert_eq!(code.as_deref(), Some("reply_too_large"));
    assert!(
        result.get("status_override").is_none(),
        "force never actually bypassed a dialog"
    );
    let audit: serde_json::Value = serde_json::from_str(&event.unwrap()).unwrap();
    assert_eq!(audit["error"]["context"]["status_metadata_exceeded"], true);
}

#[tokio::test]
async fn g3d_d_n01_blocked_refusal_keeps_permission_kind_when_detail_is_too_large() {
    let (_temp, engine, adapter, task) = fixture().await;
    *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
        state: "blocked".into(),
        kind: Some("permission".into()),
        msg: Some("omitted-detail".repeat(4096)),
    }));
    let input = send(&engine);
    assert!(!input.input.force);
    let result = engine.submit(input.clone()).await.unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let (state, code, event): (String, String, String) = sqlx::query_as(
        "SELECT a.state,a.error_code,e.payload_json FROM v4_attempts a JOIN delivery_events e ON e.message_id=a.message_id WHERE a.request_id=?",
    ).bind(input.input.request_id.as_str()).fetch_one(&mut reader).await.unwrap();
    reader.close().await.unwrap();
    let writes = adapter.writes.lock().unwrap().len();
    drop(engine);
    task.join().await.unwrap();

    assert_eq!(writes, 0);
    assert_eq!((state.as_str(), code.as_str()), ("failed", "agent_blocked"));
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    assert_eq!(result["error"]["code"], "agent_blocked");
    assert_ne!(result["delivery_status"], "submitted");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("status detail exceeded its budget"));
    assert!(!message.contains("omitted-detail"));
    assert_eq!(result["error"]["context"]["kind"], "permission");
    assert!(message.contains("blocked (permission)"));
    let audit: serde_json::Value = serde_json::from_str(&event).unwrap();
    assert_eq!(audit["error"]["context"]["kind"], "permission");
}
