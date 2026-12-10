use super::{
    admission_cancelled, anchor, commit_admission, encode_outcome, json_error, peer,
    publish_message, queue_error, AttemptRecord, Completion, CompletionSlot, DbError, Outbound,
    RecordedRequest, StoreIdentity, WriterContext,
};
use crate::bridge::PeerDestination;
use crate::core::{
    message::{
        new_prefixed_id, now_rfc3339, Party, SendCommand, SendError, SendOutcome, TargetResolution,
        TraceSpec,
    },
    request_id::RequestId,
};
use serde_json::{json, Value};
use sqlx::{Connection, SqliteConnection};
use tokio::sync::mpsc;

const INTENT_LIMIT: i64 = 32;

#[derive(Clone, Debug)]
pub struct OriginDraft {
    pub source: crate::authority::VerifiedSender,
    pub selector: String,
    pub input: crate::core::submission::Submission,
}

#[derive(Debug)]
pub struct PreparedOrigin {
    id: String,
    draft: Box<OriginDraft>,
    completion: Option<CompletionSlot>,
    failure: Option<SendError>,
}

impl PreparedOrigin {
    pub fn attempt_id(&self) -> &str {
        &self.id
    }

    pub fn source(&self) -> &crate::authority::VerifiedSender {
        &self.draft.source
    }

    pub fn selector(&self) -> &str {
        &self.draft.selector
    }

    pub(crate) fn input(&self) -> &crate::core::submission::Submission {
        &self.draft.input
    }

    pub async fn refuse(
        mut self,
        resolution: TargetResolution,
        error: SendError,
    ) -> Result<Value, DbError> {
        if error.code == "delivery_unknown" {
            return Err(DbError::new(
                "invalid_params",
                "pre-contact refusal cannot claim possible input",
            ));
        }
        let slot = self.take_slot().ok_or_else(no_custody)?;
        slot.enqueue_origin(std::mem::take(&mut self.id), resolution, error)
            .await
            .map_err(|_| DbError::new("writer_unavailable", "origin refusal was not confirmed"))?
    }

    pub(super) fn take_slot(&mut self) -> Option<CompletionSlot> {
        self.completion.take()
    }

    pub(super) fn publication_failed(&mut self, error: &DbError) {
        self.failure = Some(SendError {
            code: error.code.into(),
            message: if error.message.len() <= 4096 {
                error.message.clone()
            } else {
                "origin publication failed before input".into()
            },
            context: None,
        });
    }
}

impl Drop for PreparedOrigin {
    fn drop(&mut self) {
        if let Some(slot) = self.take_slot() {
            let cancelled = admission_cancelled();
            drop(slot.enqueue_origin(
                std::mem::take(&mut self.id),
                TargetResolution::Unknown,
                self.failure.take().unwrap_or_else(|| SendError {
                    code: cancelled.code.into(),
                    message: cancelled.message,
                    context: None,
                }),
            ));
        }
    }
}

impl OriginDraft {
    fn fingerprint(&self) -> Result<String, DbError> {
        self.input
            .fingerprint(&self.source, json!({"origin_selector":self.selector}))
            .map_err(json_error)
    }

    fn validate(&self, identity: &StoreIdentity) -> Result<(), DbError> {
        self.source
            .validate_policy()
            .map_err(|e| DbError::new("sender_identity_unverified", e.message))?;
        if self.source.endpoint().backend_host_id != identity.backend_host_id {
            return Err(DbError::new(
                "sender_identity_unverified",
                "origin sender does not belong to this host",
            ));
        }
        validate_input(&self.selector, &self.input)
    }
}

#[derive(Debug)]
pub enum OriginAdmission {
    New(PreparedOrigin),
    Existing(Value),
}

pub(super) struct OfflineDraft {
    pub account: crate::authority::RefusalAccount,
    pub selector: String,
    pub input: crate::core::submission::Submission,
}

#[cfg(test)]
mod tests;

#[derive(serde::Deserialize, serde::Serialize)]
struct IntentMetadata {
    selector: String,
    command: SendCommand,
    message_type: Option<String>,
    socket_namespace: Option<String>,
}

#[derive(sqlx::FromRow)]
struct StoredIntent {
    origin_backend_host_id: String,
    origin_zynk_instance_id: String,
    request_id: String,
    request_epoch: String,
    attempt_id: String,
    intent_fingerprint: String,
    source_anchor_id: Option<String>,
    source_json: String,
    target_intent_json: String,
    force: bool,
    created_at: String,
}

fn no_custody() -> DbError {
    DbError::new(
        "writer_unavailable",
        "origin reservation has no completion custody",
    )
}

fn wrong_store() -> DbError {
    DbError::new(
        "db_identity_mismatch",
        "origin reservation does not belong to the bound store",
    )
}

fn conflict() -> DbError {
    DbError::new(
        "request_conflict",
        "request ID is already bound to different immutable intent",
    )
}

fn validate_input(
    selector: &str,
    input: &crate::core::submission::Submission,
) -> Result<(), DbError> {
    if selector.is_empty()
        || selector.len() > 4096
        || selector.chars().any(char::is_control)
        || input.body.is_empty()
        || input.body.len() > crate::core::MAX_REQUEST_BYTES
    {
        return Err(DbError::new(
            "invalid_params",
            "origin selector or body is outside its bounds",
        ));
    }
    if let Some(TraceSpec::Explicit(trace)) = &input.trace {
        crate::core::message::validate_trace_id(trace)
            .map_err(|(code, message)| DbError::new(code, message))?;
    }
    Ok(())
}

async fn require_capacity(tx: &mut SqliteConnection) -> Result<(), DbError> {
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_origin_intents")
        .fetch_one(tx)
        .await?;
    if count >= INTENT_LIMIT {
        return Err(DbError::new(
            "overloaded",
            "origin reservation limit reached; no remote contact was made",
        ));
    }
    Ok(())
}

pub(super) fn key_insert_error(error: sqlx::Error) -> DbError {
    if error.as_database_error().is_some_and(|db| {
        matches!(
            db.message(),
            "v4 origin key already has an attempt" | "v4 origin intent has not been consumed"
        )
    }) {
        return conflict();
    }
    error.into()
}

pub(super) async fn ensure_free(
    conn: &mut SqliteConnection,
    host: &str,
    instance: &str,
    request: &str,
) -> Result<(), DbError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM v4_origin_intents WHERE origin_backend_host_id=? AND origin_zynk_instance_id=? AND request_id=?)",
    ).bind(host).bind(instance).bind(request).fetch_one(conn).await?;
    if exists {
        return Err(conflict());
    }
    Ok(())
}

async fn load_intent(conn: &mut SqliteConnection, id: &str) -> Result<StoredIntent, DbError> {
    sqlx::query_as("SELECT * FROM v4_origin_intents WHERE attempt_id=?")
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| {
            DbError::new(
                "request_conflict",
                "origin reservation no longer owns this attempt",
            )
        })
}

pub(super) async fn recorded(
    conn: &mut SqliteConnection,
    identity: &StoreIdentity,
    request: &RequestId,
) -> Result<Option<RecordedRequest>, DbError> {
    let row: Option<StoredIntent> = sqlx::query_as(
        "SELECT * FROM v4_origin_intents WHERE origin_backend_host_id=? AND origin_zynk_instance_id=? AND request_id=?",
    ).bind(&identity.backend_host_id).bind(&identity.zynk_instance_id).bind(request.as_str()).fetch_optional(conn).await?;
    let Some(row) = row else { return Ok(None) };
    let value = row.failed_value(
        TargetResolution::Unknown,
        SendError {
            code: "delivery_unknown".into(),
            message: "the origin request is still resolving; input is never replayed".into(),
            context: Some(json!({"reason":"origin_resolution_pending"})),
        },
        "unknown",
    )?;
    Ok(Some(RecordedRequest {
        id: row.attempt_id,
        message_id: None,
        fingerprint: row.intent_fingerprint.clone(),
        value,
        unresolved: false,
        intent_fingerprint: Some(row.intent_fingerprint),
        origin_target: None,
        state: "in_flight".into(),
        source: serde_json::from_str(&row.source_json).map_err(json_error)?,
        query: None,
    }))
}

pub(super) async fn reserve(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    mut draft: OriginDraft,
    slots: mpsc::Sender<Completion>,
    cancelled: impl Fn() -> bool,
) -> Result<OriginAdmission, DbError> {
    draft.validate(&context.identity)?;
    draft.source = draft
        .source
        .constrain_hints(&draft.input.hints)
        .map_err(|e| DbError::new("caller_identity_conflict", e.message))?;
    let digest = draft.fingerprint()?;
    let request = &draft.input.request_id;
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(record) = peer::recorded_request(&mut tx, context, request).await? {
        let canonical = if let Some(key) = &record.origin_target {
            draft.selector == key.address()
                && draft
                    .input
                    .fingerprint(&draft.source, json!(key))
                    .map_err(json_error)?
                    == record.fingerprint
        } else {
            false
        };
        if !record.is_from(&draft.source)
            || record.intent_fingerprint.as_deref() != Some(&digest) && !canonical
        {
            return Err(conflict());
        }
        return Ok(OriginAdmission::Existing(record.value));
    }
    if draft.input.retry_only || !request.belongs_to(&context.epoch) {
        return Err(DbError::new(
            "delivery_unknown",
            "the prior origin request is absent; no input was replayed",
        ));
    }
    require_capacity(&mut tx).await?;
    let completion = CompletionSlot(slots.try_reserve_owned().map_err(queue_error)?);
    let id = new_prefixed_id("attempt");
    let at = now_rfc3339();
    let source_anchor = anchor(&mut tx, draft.source.endpoint(), &at).await?;
    let source = json!({"party":draft.source.party(),"identity":draft.source.identity()});
    let target = serde_json::to_string(&IntentMetadata {
        selector: draft.selector.clone(),
        command: draft.input.command,
        message_type: draft.input.message_type.clone(),
        socket_namespace: Some(context.namespace.clone()),
    })
    .map_err(json_error)?;
    StoredIntent {
        origin_backend_host_id: context.identity.backend_host_id.clone(),
        origin_zynk_instance_id: context.identity.zynk_instance_id.clone(),
        request_id: request.as_str().into(),
        request_epoch: request.epoch_hex().into(),
        attempt_id: id.clone(),
        intent_fingerprint: digest,
        source_anchor_id: Some(source_anchor),
        source_json: source.to_string(),
        target_intent_json: target,
        force: draft.input.force,
        created_at: at,
    }
    .insert(&mut tx)
    .await?;
    #[cfg(test)]
    context.fixture_before_commit().await;
    commit_admission(tx, cancelled).await?;
    Ok(OriginAdmission::New(PreparedOrigin {
        id,
        draft: Box::new(draft),
        completion: Some(completion),
        failure: None,
    }))
}

pub(super) async fn record_offline(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    draft: OfflineDraft,
    cancelled: impl Fn() -> bool,
) -> Result<Value, DbError> {
    let uid = draft.account.uid();
    if uid == 0 || uid != unsafe { libc::geteuid() } {
        return Err(DbError::new(
            "sender_identity_unverified",
            "refusal requires native local account custody",
        ));
    }
    let request = &draft.input.request_id;
    validate_input(&draft.selector, &draft.input)?;
    let digest = crate::core::message::lowercase_hex_sha256(
        &serde_json::to_vec(&json!({
            "offline_origin_selector":draft.selector,
            "execution_uid":uid,
            "command":draft.input.command,
            "body_hash":crate::core::message::body_hash(&draft.input.body),
            "type":draft.input.message_type,
            "trace":draft.input.trace,
            "force":draft.input.force
        }))
        .map_err(json_error)?,
    );
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(record) = peer::recorded_request(&mut tx, context, request).await? {
        if record.is_offline_refusal() && record.intent_fingerprint.as_deref() == Some(&digest) {
            return Ok(record.value);
        }
        return Err(conflict());
    }
    if draft.input.retry_only || !request.belongs_to(&context.epoch) {
        return Err(DbError::new(
            "delivery_unknown",
            "the prior origin request is absent; no input was replayed",
        ));
    }
    // Insert and consume atomically: this is not a durable reservation
    // held across writer calls and cannot add to that bound.
    let row = StoredIntent {
        origin_backend_host_id: context.identity.backend_host_id.clone(),
        origin_zynk_instance_id: context.identity.zynk_instance_id.clone(),
        request_id: request.as_str().into(),
        request_epoch: request.epoch_hex().into(),
        attempt_id: new_prefixed_id("attempt"),
        intent_fingerprint: digest,
        source_anchor_id: None,
        source_json: json!({"party":{},"refusal_only":"backend_unavailable"}).to_string(),
        target_intent_json: serde_json::to_string(&IntentMetadata {
            selector: draft.selector,
            command: draft.input.command,
            message_type: draft.input.message_type,
            socket_namespace: Some(context.namespace.clone()),
        })
        .map_err(json_error)?,
        force: draft.input.force,
        created_at: now_rfc3339(),
    };
    row.insert(&mut tx).await?;
    let value = row
        .consume_failed(
            &mut tx,
            TargetResolution::Unknown,
            SendError {
                code: "backend_unavailable".into(),
                message: "local Rex is unavailable; no peer was contacted and nothing was typed"
                    .into(),
                context: None,
            },
        )
        .await?;
    commit_admission(tx, cancelled).await?;
    Ok(value)
}

pub(super) async fn publish(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    prepared: &PreparedOrigin,
    target: &PeerDestination,
    cancelled: impl Fn() -> bool,
) -> Result<AttemptRecord, DbError> {
    if prepared.completion.is_none() {
        return Err(no_custody());
    }
    // A power loss must not restore the pre-contact intent after the peer has
    // taken input. Only publication of a dispatchable origin pays the WAL sync.
    sqlx::query("PRAGMA synchronous=FULL")
        .execute(&mut *conn)
        .await?;
    let result = async {
        #[cfg(target_os = "macos")]
        sqlx::query("PRAGMA fullfsync=ON")
            .execute(&mut *conn)
            .await?;
        publish_durable(conn, context, prepared, target, cancelled).await
    }
    .await;
    let restored = sqlx::query("PRAGMA synchronous=NORMAL")
        .execute(&mut *conn)
        .await;
    #[cfg(target_os = "macos")]
    let restored = {
        let fullfsync = sqlx::query("PRAGMA fullfsync=OFF")
            .execute(&mut *conn)
            .await;
        restored.and(fullfsync)
    };
    if restored.is_err() {
        let reason = DbError::new(
            "db_settings_mismatch",
            "could not restore WAL/NORMAL after origin seal",
        );
        if let Ok(record) = result {
            // The intent is already consumed. Record no effect on its sealed
            // attempt; do not return a dispatchable record to the engine.
            super::complete_attempt(
                conn,
                &record.attempt_id,
                super::FinalOutcome::engine_refused(SendError {
                    code: reason.code.into(),
                    message: reason.message.clone(),
                    context: None,
                }),
            )
            .await?;
        }
        return Err(reason);
    }
    result
}

async fn publish_durable(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    prepared: &PreparedOrigin,
    target: &PeerDestination,
    cancelled: impl Fn() -> bool,
) -> Result<AttemptRecord, DbError> {
    let draft = &prepared.draft;
    let digest = draft.fingerprint()?;
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let stored = load_intent(&mut tx, &prepared.id).await?;
    stored.check_scope(&context.identity)?;
    if stored.request_id != draft.input.request_id.as_str()
        || !draft.input.request_id.belongs_to(&context.epoch)
        || stored.intent_fingerprint != digest
    {
        return Err(conflict());
    }
    let send = Outbound {
        source: &draft.source,
        key: target.key(),
        party: target.party(),
        input: &draft.input,
        peer_store: target.peer_store(),
        peer_channel: target.channel_audit(),
    };
    stored.delete(&mut tx).await?;
    let record = publish_message(
        &mut tx,
        context,
        &send,
        &stored.created_at,
        Some((&prepared.id, &digest)),
    )
    .await?;
    #[cfg(test)]
    context.fixture_before_commit().await;
    commit_admission(tx, cancelled).await?;
    Ok(record)
}

pub(super) async fn refuse(
    conn: &mut SqliteConnection,
    identity: &StoreIdentity,
    id: &str,
    target: TargetResolution,
    error: SendError,
) -> Result<Value, DbError> {
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let stored = load_intent(&mut tx, id).await?;
    stored.check_scope(identity)?;
    let value = stored.consume_failed(&mut tx, target, error).await?;
    tx.commit().await?;
    Ok(value)
}

impl StoredIntent {
    async fn insert(&self, tx: &mut SqliteConnection) -> Result<(), DbError> {
        sqlx::query("INSERT INTO v4_origin_intents (origin_backend_host_id,origin_zynk_instance_id,request_id,request_epoch,attempt_id,intent_fingerprint,source_anchor_id,source_json,target_intent_json,force,created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)")
            .bind(&self.origin_backend_host_id)
            .bind(&self.origin_zynk_instance_id)
            .bind(&self.request_id)
            .bind(&self.request_epoch)
            .bind(&self.attempt_id)
            .bind(&self.intent_fingerprint)
            .bind(&self.source_anchor_id)
            .bind(&self.source_json)
            .bind(&self.target_intent_json)
            .bind(self.force)
            .bind(&self.created_at)
            .execute(tx).await.map_err(key_insert_error)?;
        Ok(())
    }

    fn check_scope(&self, identity: &StoreIdentity) -> Result<(), DbError> {
        if self.origin_backend_host_id != identity.backend_host_id
            || self.origin_zynk_instance_id != identity.zynk_instance_id
        {
            return Err(wrong_store());
        }
        let id = RequestId::parse(&self.request_id)
            .map_err(|reason| DbError::new("db_error", reason))?;
        if id.epoch_hex() != self.request_epoch {
            return Err(DbError::new(
                "db_error",
                "origin reservation epoch differs from its request",
            ));
        }
        Ok(())
    }

    fn metadata(&self) -> Result<IntentMetadata, DbError> {
        serde_json::from_str(&self.target_intent_json).map_err(json_error)
    }

    fn failed_value(
        &self,
        resolution: TargetResolution,
        mut error: SendError,
        effect: &'static str,
    ) -> Result<Value, DbError> {
        let meta = self.metadata()?;
        let source: Value = serde_json::from_str(&self.source_json).map_err(json_error)?;
        let party = source
            .get("party")
            .filter(|value| value.is_object())
            .ok_or_else(|| {
                DbError::new("db_error", "origin reservation has no source projection")
            })?;
        let mut ctx = match error.context.take() {
            Some(Value::Object(ctx)) => ctx,
            _ => Default::default(),
        };
        ctx.insert("effect".into(), effect.into());
        error.context = Some(crate::core::peer_fields::bound_refusal_context(
            Value::Object(ctx),
        ));
        let mut outcome = SendOutcome::failed(
            meta.command,
            None,
            Party::default(),
            Party::default(),
            resolution,
            meta.message_type,
            error,
        );
        outcome.attempt_id = Some(self.attempt_id.clone());
        outcome.request_id = Some(self.request_id.clone());
        outcome.force = Some(self.force);
        outcome.socket_namespace = meta.socket_namespace;
        let mut value = serde_json::to_value(outcome).map_err(json_error)?;
        value["from"] = party.clone();
        Ok(value)
    }

    async fn delete(&self, tx: &mut SqliteConnection) -> Result<(), DbError> {
        let deleted = sqlx::query("DELETE FROM v4_origin_intents WHERE attempt_id=? AND origin_backend_host_id=? AND origin_zynk_instance_id=? AND request_id=?")
            .bind(&self.attempt_id)
            .bind(&self.origin_backend_host_id)
            .bind(&self.origin_zynk_instance_id)
            .bind(&self.request_id)
            .execute(tx).await?.rows_affected();
        if deleted != 1 {
            return Err(conflict());
        }
        Ok(())
    }

    async fn consume_failed(
        self,
        tx: &mut SqliteConnection,
        resolution: TargetResolution,
        error: SendError,
    ) -> Result<Value, DbError> {
        let code = error.code.clone();
        let target = json!({
            "origin_intent_fingerprint":self.intent_fingerprint,
            "unresolved_selector":self.metadata()?.selector,
            "resolution":resolution
        });
        let value = self.failed_value(resolution, error, "not_submitted")?;
        let encoded = encode_outcome(&value)?;
        self.delete(tx).await?;
        sqlx::query("INSERT INTO v4_attempts (id,origin_backend_host_id,origin_zynk_instance_id,request_id,request_epoch,fingerprint,role,source_anchor_id,source_json,target_json,force,state,error_code,result_json,created_epoch,created_at,updated_at) VALUES (?,?,?,?,?,?,'origin',?,?,?,?,'failed',?,?,?,?,?)")
            .bind(&self.attempt_id)
            .bind(&self.origin_backend_host_id)
            .bind(&self.origin_zynk_instance_id)
            .bind(&self.request_id)
            .bind(&self.request_epoch)
            .bind(&self.intent_fingerprint)
            .bind(&self.source_anchor_id)
            .bind(&self.source_json)
            .bind(target.to_string())
            .bind(self.force)
            .bind(code)
            .bind(encoded)
            .bind(&self.request_epoch)
            .bind(&self.created_at)
            .bind(now_rfc3339())
            .execute(tx).await.map_err(key_insert_error)?;
        Ok(value)
    }
}

pub(super) async fn recover(
    conn: &mut SqliteConnection,
    identity: &StoreIdentity,
) -> Result<(), DbError> {
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let intents = sqlx::query_as::<_, StoredIntent>(
        "SELECT * FROM v4_origin_intents ORDER BY created_at,attempt_id LIMIT ?",
    )
    .bind(INTENT_LIMIT + 1)
    .fetch_all(&mut *tx)
    .await?;
    if intents.len() as i64 > INTENT_LIMIT {
        return Err(DbError::new(
            "db_error",
            "origin reservation storage exceeds its bound",
        ));
    }
    for intent in intents {
        intent.check_scope(identity)?;
        intent.consume_failed(
            &mut tx,
            TargetResolution::Unknown,
            SendError {
                code: "shutting_down".into(),
                message: "origin was interrupted before the message was committed for peer submission; nothing was sent".into(),
                context: Some(json!({"reason":"origin_interrupted_before_submit"})),
            },
        ).await?;
    }
    tx.commit().await?;
    Ok(())
}
