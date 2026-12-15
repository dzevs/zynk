use super::*;
use crate::bridge::AdmittedPeer;

pub(crate) fn deadline_elapsed() -> DbError {
    DbError::new(
        "deadline_exceeded",
        "peer deadline elapsed before destination admission; nothing was typed",
    )
}

pub(super) async fn admit(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    copy: &AdmittedPeer,
    cancelled: impl Fn() -> bool,
) -> Result<Admission, DbError> {
    let fingerprint = copy.validate(&context.identity)?;
    let m = &copy.message;
    if let Some(value) = query_result(conn, &m.query_with_fingerprint(fingerprint.clone())).await? {
        return Ok(Admission::Existing(value));
    }
    let request = crate::core::request_id::RequestId::parse(&m.request_id)
        .map_err(|error| DbError::new("peer_record_invalid", error))?;
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    origin::ensure_free(
        &mut tx,
        &m.origin_backend_host_id,
        &m.origin_zynk_instance_id,
        &m.request_id,
    )
    .await?;
    require_free_message(&mut tx, &m.message_id).await?;
    let trace = m
        .trace_id
        .clone()
        .map(crate::core::message::TraceSpec::Explicit);
    let record = super::super::persistence::begin_with_parent(
        &mut tx,
        SendAttempt {
            command: m.command,
            message_id: &m.message_id,
            target_arg: &m.target.address(),
            from: &m.from,
            to: &m.to,
            message_type: m.message_type.as_deref(),
            body: &m.body,
            created_at: &m.created_at,
            trace: trace.as_ref(),
            model_id: context.model.id(),
        },
        context.identity.zynk_instance_id.clone(),
        context.namespace.clone(),
        super::super::persistence::ParentSelection::Copy(m.parent_id.as_deref()),
    )
    .await?;
    let external: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v4_external_parents WHERE message_id=?)")
            .bind(&m.message_id)
            .fetch_one(&mut *tx)
            .await?;
    let mut recovery = m.recovery(&record, &context.namespace, external)?;
    let source = anchor(&mut tx, &m.source, &m.created_at).await?;
    let target = anchor(&mut tx, &m.target, &m.created_at).await?;
    let id = new_prefixed_id("attempt");
    recovery["attempt_id"] = id.clone().into();
    let at = now_rfc3339();
    let mut source_json = serde_json::json!({
        "party":m.from,"identity":m.source_identity,"assertion":"origin_host_not_remote_kernel"
    });
    if let Some(audit) = copy.channel_audit() {
        source_json["peer_channel"] = audit.clone();
    }
    sqlx::query("INSERT INTO v4_attempts (id,origin_backend_host_id,origin_zynk_instance_id,request_id,request_epoch,fingerprint,message_id,role,source_anchor_id,target_anchor_id,source_json,target_json,force,state,created_epoch,created_at,updated_at) VALUES (?,?,?,?,?,?,?,'destination',?,?,?,?,?,'in_flight',?,?,?)")
        .bind(&id).bind(&m.origin_backend_host_id).bind(&m.origin_zynk_instance_id).bind(&m.request_id).bind(request.epoch_hex()).bind(fingerprint).bind(&m.message_id)
        .bind(source).bind(target).bind(source_json.to_string())
        .bind(serde_json::json!({"party":m.to,"endpoint":m.target,"recovery":recovery}).to_string()).bind(m.force).bind(context.epoch.hex()).bind(&at).bind(&at).execute(&mut *tx).await.map_err(origin::key_insert_error)?;
    #[cfg(test)]
    context.fixture_before_commit().await;
    super::commit_admission(tx, cancelled).await?;
    Ok(Admission::New(AttemptRecord {
        attempt_id: id,
        persisted: record,
        recovery,
        peer: None,
        custody: None,
    }))
}

pub(super) async fn prepare_origin(
    conn: &mut SqliteConnection,
    identity: &StoreIdentity,
    send: &Outbound<'_>,
    record: &PersistedSend,
    at: &str,
) -> Result<Option<Arc<crate::bridge::PeerMessage>>, DbError> {
    if send.key.backend_host_id == identity.backend_host_id {
        return Ok(None);
    }
    let parent_id: Option<String> =
        sqlx::query_scalar("SELECT derived_parent_id FROM messages WHERE id=?")
            .bind(&record.message_id)
            .fetch_one(conn)
            .await?;
    let copy = crate::bridge::PeerMessage {
        origin_backend_host_id: identity.backend_host_id.clone(),
        origin_zynk_instance_id: identity.zynk_instance_id.clone(),
        destination_zynk_instance_id: send.peer_store.map(str::to_owned),
        request_id: send.input.request_id.as_str().into(),
        message_id: record.message_id.clone(),
        command: send.input.command,
        source: send.source.endpoint().clone(),
        from: send.source.party().clone(),
        source_identity: send.source.identity().clone(),
        target: send.key.clone(),
        to: send.party.clone(),
        body: send.input.body.clone(),
        body_hash: record.body_hash.clone(),
        parent_id,
        trace_id: record.trace_id.clone(),
        message_type: send.input.message_type.clone(),
        force: send.input.force,
        created_at: at.into(),
    };
    copy.fingerprint()?;
    Ok(Some(Arc::new(copy)))
}

pub(super) async fn submit_result(
    conn: &mut SqliteConnection,
    key: &crate::bridge::PeerQuery,
) -> Result<Option<serde_json::Value>, DbError> {
    let stored = query_result(conn, key).await?;
    if stored.is_none() {
        origin::ensure_free(
            conn,
            &key.origin_backend_host_id,
            &key.origin_zynk_instance_id,
            &key.request_id,
        )
        .await?;
        require_free_message(conn, &key.message_id).await?;
    }
    Ok(stored)
}

async fn require_free_message(
    conn: &mut SqliteConnection,
    message_id: &str,
) -> Result<(), DbError> {
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM messages WHERE id=?)")
        .bind(message_id)
        .fetch_one(conn)
        .await?
    {
        return Err(DbError::new(
            "request_conflict",
            "message ID already belongs to another request",
        ));
    }
    Ok(())
}

pub(super) async fn query_result(
    conn: &mut SqliteConnection,
    query: &crate::bridge::PeerQuery,
) -> Result<Option<serde_json::Value>, DbError> {
    crate::core::request_id::RequestId::parse(&query.request_id)
        .map_err(|error| DbError::new("peer_record_invalid", error))?;
    let row=sqlx::query("SELECT role,fingerprint,message_id,result_json,target_json,(SELECT json_extract(meta_json,'$.v4_force_status') FROM messages WHERE id=message_id) AS force_status FROM v4_attempts WHERE origin_backend_host_id=? AND origin_zynk_instance_id=? AND request_id=?")
        .bind(&query.origin_backend_host_id).bind(&query.origin_zynk_instance_id).bind(&query.request_id).fetch_optional(&mut *conn).await?;
    let Some(row) = row else { return Ok(None) };
    if row.try_get::<String, _>("role")? != "destination"
        || row.try_get::<String, _>("fingerprint")? != query.fingerprint
        || row.try_get::<Option<String>, _>("message_id")?.as_deref() != Some(&query.message_id)
    {
        return Err(DbError::new(
            "request_conflict",
            "origin request is bound to different immutable data",
        ));
    }
    if let Some(value) = row.try_get::<Option<String>, _>("result_json")? {
        return Ok(Some(super::super::force_audit::project(
            &row,
            serde_json::from_str(&value).map_err(json_error)?,
        )?));
    }
    let target: serde_json::Value =
        serde_json::from_str(&row.try_get::<String, _>("target_json")?).map_err(json_error)?;
    let recovery = target
        .get("recovery")
        .cloned()
        .ok_or_else(|| DbError::new("db_error", "destination attempt has no recovery outcome"))?;
    Ok(Some(super::super::force_audit::project(&row, recovery)?))
}

pub(super) async fn reconciliation(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    source: &crate::authority::VerifiedSender,
    request_id: &crate::core::request_id::RequestId,
) -> Result<Reconciliation, DbError> {
    use crate::bridge::{PeerReconciliation, ReceiptBinding};
    source
        .validate_policy()
        .map_err(|error| DbError::new("sender_identity_unverified", error.message))?;
    let record = recorded_request(conn, context, request_id)
        .await?
        .ok_or_else(|| {
            DbError::new(
                "delivery_unknown",
                "the original request is absent; input was not replayed",
            )
        })?;
    let account_only = record.is_offline_refusal()
        && source.endpoint().backend_host_id == context.identity.backend_host_id;
    if !account_only && !record.is_from(source) {
        return Err(DbError::new(
            "request_conflict",
            "request belongs to a different original identity; input was not replayed",
        ));
    }
    let terminal = record.effect() != "unknown";
    // Do not use the live caller or current peer epoch to fill missing
    // historical fields. Without both recorded endpoints, leave it unknown.
    let peer = record
        .query
        .zip(record.origin_target)
        .and_then(|(key, target)| {
            let endpoint = record.source.pointer("/identity/endpoint")?;
            let source = serde_json::from_value(endpoint.clone()).ok()?;
            Some(PeerReconciliation {
                key,
                binding: ReceiptBinding { source, target },
            })
        });
    Ok(Reconciliation {
        terminal,
        id: record.id,
        value: record.value,
        peer,
    })
}

pub(super) async fn recorded_request(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    request_id: &crate::core::request_id::RequestId,
) -> Result<Option<RecordedRequest>, DbError> {
    let row = sqlx::query("SELECT id,message_id,state,fingerprint,source_json,result_json,target_json,(SELECT json_extract(meta_json,'$.v4_force_status') FROM messages WHERE id=message_id) AS force_status FROM v4_attempts WHERE origin_backend_host_id=? AND origin_zynk_instance_id=? AND request_id=? AND role IN ('local','origin')")
        .bind(&context.identity.backend_host_id).bind(&context.identity.zynk_instance_id).bind(request_id.as_str()).fetch_optional(&mut *conn).await?;
    let Some(row) = row else {
        return origin::recorded(conn, &context.identity, request_id).await;
    };
    let source =
        serde_json::from_str(&row.try_get::<String, _>("source_json")?).map_err(json_error)?;
    let target: serde_json::Value =
        serde_json::from_str(&row.try_get::<String, _>("target_json")?).map_err(json_error)?;
    let value = match row.try_get::<Option<String>, _>("result_json")? {
        Some(result) => serde_json::from_str(&result).map_err(json_error)?,
        None => target
            .get("recovery")
            .cloned()
            .ok_or_else(|| DbError::new("db_error", "missing request recovery envelope"))?,
    };
    let query = target
        .get("peer_query")
        .filter(|value| !value.is_null())
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(json_error)?;
    let origin_target = if target.get("origin_intent_fingerprint").is_some() {
        target
            .get("endpoint")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(json_error)?
    } else {
        None
    };
    Ok(Some(RecordedRequest {
        id: row.try_get("id")?,
        message_id: row.try_get("message_id")?,
        fingerprint: row.try_get("fingerprint")?,
        state: row.try_get("state")?,
        source,
        value: super::super::force_audit::project(&row, value)?,
        unresolved: target
            .get("unresolved_selector")
            .is_some_and(serde_json::Value::is_string),
        intent_fingerprint: target
            .get("origin_intent_fingerprint")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        origin_target,
        query,
    }))
}

#[cfg(test)]
pub(crate) mod tests;
