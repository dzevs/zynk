use super::*;
use crate::{
    authority::VerifiedSender,
    core::{
        frame::encode_json, message::Party, protocol::Response, submission::Submission,
        MAX_REPLY_BYTES,
    },
};

pub(crate) struct UnresolvedAttempt {
    pub source: VerifiedSender,
    pub input: Submission,
    pub selector: String,
    pub resolution: TargetResolution,
    pub error: SendError,
}

pub(super) async fn record(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    attempt: Box<UnresolvedAttempt>,
    cancelled: impl Fn() -> bool,
) -> Result<Option<serde_json::Value>, DbError> {
    let UnresolvedAttempt {
        source,
        input,
        selector,
        resolution,
        mut error,
    } = *attempt;
    source
        .validate_policy()
        .map_err(|error| DbError::new("sender_identity_unverified", error.message))?;
    if source.endpoint().backend_host_id != context.identity.backend_host_id {
        return Err(DbError::new(
            "sender_identity_unverified",
            "resolution attempt does not belong to this host",
        ));
    }
    let code = match (resolution, error.code.as_str()) {
        (TargetResolution::NotFound, "target_not_found") => "target_not_found",
        (TargetResolution::Ambiguous, "target_ambiguous") => "target_ambiguous",
        _ => {
            return Err(DbError::new(
                "invalid_params",
                "not an admitted resolution refusal",
            ))
        }
    };
    let fingerprint = input
        .unresolved_fingerprint(&source, &selector)
        .map_err(json_error)?;
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(recorded) = peer::recorded_request(&mut tx, context, &input.request_id).await? {
        tx.rollback().await?;
        if recorded.intent_fingerprint.is_some()
            || !recorded.is_from(&source)
            || (recorded.unresolved && fingerprint != recorded.fingerprint)
        {
            return Err(DbError::new(
                "request_conflict",
                "request ID is already bound to different immutable intent",
            ));
        }
        // An earlier resolved winner is handled by the caller's recorded-effect rule.
        return Ok(recorded.unresolved.then_some(recorded.value));
    }
    if !input.request_id.belongs_to(&context.epoch) {
        tx.rollback().await?;
        return Err(DbError::new(
            "delivery_unknown",
            "an old issued request is absent; no input was replayed",
        ));
    }

    let id = new_prefixed_id("attempt");
    let at = now_rfc3339();
    if encode_json(&error, 4096).is_err() {
        error.message = "target resolution refused; detail exceeds its reply budget".into();
        error.context = None;
    }
    let mut detail = error
        .context
        .take()
        .and_then(|value| match value {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    detail.insert("effect".into(), "not_submitted".into());
    error.context = Some(serde_json::Value::Object(detail));
    let mut result = SendOutcome::failed(
        input.command,
        None,
        source.party().clone(),
        Party::default(),
        resolution,
        input.message_type,
        error,
    );
    result.request_id = Some(input.request_id.as_str().into());
    result.attempt_id = Some(id.clone());
    result.socket_namespace = Some(context.namespace.clone());
    result.force = Some(input.force);
    let result = serde_json::to_value(result).map_err(json_error)?;
    let response = Response::for_exchange(
        &context.identity.zynk_instance_id,
        &context.namespace,
        result,
    );
    encode_json(&response, MAX_REPLY_BYTES)
        .map_err(|error| DbError::new("reply_too_large", error.to_string()))?;
    let source_anchor = anchor(&mut tx, source.endpoint(), &at).await?;
    let source = serde_json::json!({"party":source.party(),"identity":source.identity()});
    let target = serde_json::json!({"unresolved_selector":selector,"resolution":resolution});
    sqlx::query("INSERT INTO v4_attempts (id,origin_backend_host_id,origin_zynk_instance_id,request_id,request_epoch,fingerprint,role,source_anchor_id,source_json,target_json,force,state,error_code,result_json,created_epoch,created_at,updated_at) VALUES (?,?,?,?,?,?,'local',?,?,?,?,'failed',?,?,?,?,?)")
        .bind(id).bind(&context.identity.backend_host_id).bind(&context.identity.zynk_instance_id)
        .bind(input.request_id.as_str()).bind(input.request_id.epoch_hex()).bind(fingerprint)
        .bind(source_anchor).bind(source.to_string()).bind(target.to_string()).bind(input.force)
        .bind(code).bind(response.data.to_string()).bind(context.epoch.hex()).bind(&at).bind(&at)
        .execute(&mut *tx).await.map_err(origin::key_insert_error)?;
    commit_admission(tx, cancelled).await?;
    Ok(Some(response.data))
}
