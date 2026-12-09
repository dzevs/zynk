use super::*;
use crate::bridge::AdmittedPeer;

pub(super) async fn admit(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    copy: &AdmittedPeer,
) -> Result<Admission, DbError> {
    let fingerprint = copy.validate(&context.identity)?;
    if let Some(value) = lookup(conn, copy, &fingerprint).await? {
        return Ok(Admission::Existing(value));
    }
    let m = &copy.message;
    let request = crate::core::request_id::RequestId::parse(&m.request_id)
        .map_err(|error| DbError::new("peer_record_invalid", error))?;
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM messages WHERE id=?)")
        .bind(&m.message_id)
        .fetch_one(&mut *tx)
        .await?
    {
        return Err(DbError::new(
            "request_conflict",
            "message ID already belongs to another request",
        ));
    }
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
    let recovery = m.recovery(&record, &context.namespace, external)?;
    let source = anchor(&mut tx, &m.source, &m.created_at).await?;
    let target = anchor(&mut tx, &m.target, &m.created_at).await?;
    let id = new_prefixed_id("attempt");
    let at = now_rfc3339();
    sqlx::query("INSERT INTO v4_attempts (id,origin_backend_host_id,origin_zynk_instance_id,request_id,request_epoch,fingerprint,message_id,role,source_anchor_id,target_anchor_id,source_json,target_json,force,state,created_epoch,created_at,updated_at) VALUES (?,?,?,?,?,?,?,'destination',?,?,?,?,?,'in_flight',?,?,?)")
        .bind(&id).bind(&m.origin_backend_host_id).bind(&m.origin_zynk_instance_id).bind(&m.request_id).bind(request.epoch_hex()).bind(fingerprint).bind(&m.message_id)
        .bind(source).bind(target).bind(serde_json::json!({"party":m.from,"identity":m.source_identity,"assertion":"origin_host_not_remote_kernel"}).to_string())
        .bind(serde_json::json!({"party":m.to,"endpoint":m.target,"recovery":recovery}).to_string()).bind(m.force).bind(context.epoch.hex()).bind(&at).bind(&at).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Admission::New(AttemptRecord {
        attempt_id: id,
        persisted: record,
        recovery,
    }))
}

pub(super) async fn lookup(
    conn: &mut SqliteConnection,
    copy: &AdmittedPeer,
    fingerprint: &str,
) -> Result<Option<serde_json::Value>, DbError> {
    let m = &copy.message;
    let row=sqlx::query("SELECT fingerprint,result_json,target_json FROM v4_attempts WHERE origin_backend_host_id=? AND origin_zynk_instance_id=? AND request_id=?")
        .bind(&m.origin_backend_host_id).bind(&m.origin_zynk_instance_id).bind(&m.request_id).fetch_optional(&mut *conn).await?;
    let Some(row) = row else { return Ok(None) };
    if row.try_get::<String, _>("fingerprint")? != fingerprint {
        return Err(DbError::new(
            "request_conflict",
            "origin request is bound to different immutable data",
        ));
    }
    if let Some(value) = row.try_get::<Option<String>, _>("result_json")? {
        return Ok(Some(serde_json::from_str(&value).map_err(json_error)?));
    }
    let target: serde_json::Value =
        serde_json::from_str(&row.try_get::<String, _>("target_json")?).map_err(json_error)?;
    Ok(Some(target.get("recovery").cloned().ok_or_else(|| {
        DbError::new("db_error", "destination attempt has no recovery outcome")
    })?))
}

#[cfg(test)]
mod tests;
