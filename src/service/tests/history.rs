use super::*;

pub(in crate::service) async fn retained_rows(
    conn: &mut sqlx::SqliteConnection,
) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT 'participant:'||id, json_array(conversation_id,agent_label,pane_id,terminal_id,terminal_instance_id,agent_session_source,agent_session_kind,agent_session_value,participant_key,joined_at,left_at) FROM conversation_participants
         UNION ALL SELECT 'attempt:'||id,json_array(origin_backend_host_id,origin_zynk_instance_id,request_id,request_epoch,fingerprint,message_id,role,source_anchor_id,target_anchor_id,source_json,target_json,force,state,error_code,result_json,created_epoch,created_at,updated_at,local_order) FROM v4_attempts
         UNION ALL SELECT 'message:'||id,json_array(conversation_id,conversation_seq,delivery_seq,derived_parent_id,runtime_session_id,socket_namespace,created_at,target_arg,from_participant_id,to_participant_id,type,body,body_hash,workspace_id,tab_id,cwd,foreground_cwd,branch,git_sha,protocol_json,meta_json) FROM messages
         UNION ALL SELECT 'event:'||id,json_array(message_id,event_type,proof_source,zynk_event_id,seq,timestamp,payload_json) FROM delivery_events
         UNION ALL SELECT 'conversation:'||id,json_array(runtime_session_id,socket_namespace,workspace_id,tab_id,topic,created_at,last_message_at,status,conversation_seq,meta_json) FROM conversations
         ORDER BY 1",
    ).fetch_all(conn).await.unwrap()
}

#[tokio::test]
async fn pane_identity_pi04_reopens_original_session_rows_and_never_replays_the_request() {
    let (_temp, engine, adapter, task) = fixture().await;
    engine.shutdown().await.unwrap();
    drop(engine);
    task.join().await.unwrap();

    // These are actual rows produced by 4ab6f5b's writer, not new rows with
    // session columns added later. Migrations are byte-identical across the change.
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&adapter.path);
    let mut old = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("fixtures/pre-pane-identity.sql"))
        .execute(&mut old)
        .await
        .unwrap();
    let original = retained_rows(&mut old).await;
    let (request, message, result): (String, String, String) =
        sqlx::query_as("SELECT request_id,message_id,result_json FROM v4_attempts")
            .fetch_one(&mut old)
            .await
            .unwrap();
    let result: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(
        result["from"]["agent_session"]["value"],
        "pre-upgrade-session"
    );
    type LegacyParticipant = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let participants: Vec<LegacyParticipant> = sqlx::query_as(
        "SELECT participant_key,agent_label,terminal_id,agent_session_source,agent_session_kind,agent_session_value FROM conversation_participants"
    ).fetch_all(&mut old).await.unwrap();
    assert_eq!(participants.len(), 2);
    for (key, agent, terminal, source, kind, session) in participants {
        let bytes = format!(
            "agent={agent}\0terminal={terminal}\0source={}\0kind={}\0session={}",
            source.unwrap_or_default(),
            kind.unwrap_or_default(),
            session.unwrap_or_default()
        );
        assert_eq!(
            key,
            crate::core::message::lowercase_hex_sha256(bytes.as_bytes())
        );
    }
    old.close().await.unwrap();

    // Open a distinct writer lifetime, as during a CLI/daemon upgrade.
    let (writer, task) = Writer::start(
        &adapter.path,
        StoreIdentity {
            backend_host_id: "host".into(),
            zynk_instance_id: "instance".into(),
        },
        "ns".into(),
    )
    .await
    .unwrap();
    let engine = Engine::new(writer, adapter.clone(), HeaderConfig::default());
    let mut reader = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    assert_eq!(retained_rows(&mut reader).await, original);
    let history = crate::store::history::thread(&mut reader, "ns", &message)
        .await
        .unwrap();
    let row = &history.messages.as_ref().unwrap()[0];
    assert_eq!(row.message_id, message);
    assert_eq!(row.body, "pre-upgrade original body");
    assert_eq!((&row.from, &row.to), (&"pi".to_owned(), &"pi".to_owned()));

    let mut retry = send(&engine);
    retry.input.request_id = crate::core::request_id::RequestId::parse(&request).unwrap();
    retry.input.body = "pre-upgrade original body".into();
    retry.input.trace = Some(crate::core::message::TraceSpec::Explicit(
        "pre-upgrade-trace".into(),
    ));
    retry.input.retry_only = true;
    match engine.submit(retry.clone()).await {
        Ok(outcome) => assert_eq!(outcome, result),
        Err(error) => assert_eq!(error.code, "request_conflict"),
    }
    match engine.reconcile(retry.source, retry.input.request_id).await {
        Ok(outcome) => assert_eq!(outcome, result),
        Err(error) => assert_eq!(error.code, "request_conflict"),
    }
    assert!(
        adapter.writes.lock().unwrap().is_empty(),
        "upgrade replayed historical input"
    );
    assert_eq!(retained_rows(&mut reader).await, original);
    reader.close().await.unwrap();
    engine.shutdown().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
}
