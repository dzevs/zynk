//! Carried zynk persistence; all mutators run on the daemon writer.
use crate::core::message::{
    body_hash, lowercase_hex_sha256, new_prefixed_id, Party, SendCommand, SendOutcome, TraceSpec,
};
use crate::store::db::DbError;
#[cfg(test)]
use sqlx::{Connection, Executor};
use sqlx::{Row, SqliteConnection};

#[derive(Clone, Debug)]
pub struct PersistedSend {
    pub message_id: String,
    pub conversation_id: String,
    pub conversation_seq: i64,
    pub body_hash: String,
    pub runtime_session_id: String,
    pub socket_namespace: String,
    /// Feature #107 (IM1): the per-message `trace_id` carried on the record. `None` when
    /// this send had no `--trace`. Stored in `messages.meta_json` ONLY — never in
    /// `body`/`body_hash`/`protocol_json`. Read by the IM3 header v2 renderer
    /// (`render_header`) to emit the wire-only `trace:` line.
    pub trace_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SendAttempt<'a> {
    pub command: SendCommand,
    pub message_id: &'a str,
    pub target_arg: &'a str,
    pub from: &'a Party,
    pub to: &'a Party,
    pub message_type: Option<&'a str>,
    pub body: &'a str,
    pub created_at: &'a str,
    pub trace: Option<&'a TraceSpec>,
    pub model_id: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryEventType {
    Submitted,
    Failed,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct DeliveryEventInput<'a> {
    pub message_id: &'a str,
    pub event_type: DeliveryEventType,
    pub proof_source: &'a str,
    pub timestamp: &'a str,
    pub payload: serde_json::Value,
}

#[derive(Clone, Debug)]
struct ParticipantFields {
    agent_label: String,
    pane_id: Option<String>,
    terminal_id: Option<String>,
    terminal_instance_id: Option<String>,
    agent_session_source: Option<String>,
    agent_session_kind: Option<String>,
    agent_session_value: Option<String>,
    participant_key: String,
}

pub fn attach_to_outcome(outcome: SendOutcome, record: &PersistedSend) -> SendOutcome {
    outcome.with_persistence(
        record.conversation_id.clone(),
        record.conversation_seq,
        record.body_hash.clone(),
        record.runtime_session_id.clone(),
        record.socket_namespace.clone(),
    )
}

pub(crate) async fn parent_trace_id_async(
    conn: &mut SqliteConnection,
    parent_id: &str,
) -> Result<Option<String>, DbError> {
    let row = sqlx::query(
        "SELECT json_extract(meta_json, '$.trace_id') AS trace_id FROM messages WHERE id = ?",
    )
    .bind(parent_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|r| r.try_get::<Option<String>, _>("trace_id"))
        .transpose()
        .map(Option::flatten)
        .map_err(DbError::from)
}

pub(crate) async fn begin_send_attempt_in_transaction(
    conn: &mut SqliteConnection,
    input: SendAttempt<'_>,
    runtime_session_id: String,
    socket_namespace: String,
) -> Result<PersistedSend, DbError> {
    begin_with_parent(
        conn,
        input,
        runtime_session_id,
        socket_namespace,
        ParentSelection::Derive,
    )
    .await
}

pub(crate) enum ParentSelection<'a> {
    Derive,
    Copy(Option<&'a str>),
}

pub(crate) async fn begin_with_parent(
    conn: &mut SqliteConnection,
    input: SendAttempt<'_>,
    runtime_session_id: String,
    socket_namespace: String,
    parent: ParentSelection<'_>,
) -> Result<PersistedSend, DbError> {
    let from_anchor = input.from.terminal_id.as_deref().ok_or_else(|| {
        DbError::new(
            "sender_identity_unverified",
            "source endpoint anchor is missing",
        )
    })?;
    let to_anchor = input.to.terminal_id.as_deref().ok_or_else(|| {
        DbError::new(
            "target_identity_unverified",
            "target endpoint anchor is missing",
        )
    })?;
    // Baseline columns retain their DDL, but the v4 scope is an unordered pair
    // of generation-bound endpoints, not a reconstructed multiplexer tab.
    let (workspace_id, tab_id) = if from_anchor <= to_anchor {
        (from_anchor, to_anchor)
    } else {
        (to_anchor, from_anchor)
    };
    let conversation_id = ensure_active_conversation(
        conn,
        &runtime_session_id,
        &socket_namespace,
        workspace_id,
        tab_id,
        input.created_at,
    )
    .await?;

    let from_fields = participant_fields(input.from);
    let to_fields = participant_fields(input.to);
    let from_participant_id =
        ensure_participant(conn, &conversation_id, &from_fields, input.created_at).await?;
    let to_participant_id =
        ensure_participant(conn, &conversation_id, &to_fields, input.created_at).await?;

    let (derived_parent_id, external_parent) = match parent {
        ParentSelection::Derive => (
            latest_message_from_endpoint(conn, &conversation_id, to_anchor, from_anchor).await?,
            None,
        ),
        ParentSelection::Copy(Some(id)) => {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages WHERE id=?)")
                    .bind(id)
                    .fetch_one(&mut *conn)
                    .await?;
            if exists {
                (Some(id.to_owned()), None)
            } else {
                (None, Some(id.to_owned()))
            }
        }
        ParentSelection::Copy(None) => (None, None),
    };
    let trace_id = match input.trace {
        Some(TraceSpec::Explicit(id)) => Some(
            crate::core::message::validate_trace_id(id)
                .map_err(|(code, message)| DbError::new(code, message))?,
        ),
        Some(TraceSpec::Inherit) => match derived_parent_id.as_deref() {
            Some(parent) => parent_trace_id_async(conn, parent).await?,
            None => None,
        },
        None => None,
    };
    let seq = increment_conversation_seq(conn, &conversation_id, input.created_at).await?;
    let hash = body_hash(input.body);
    // zynk (ADR 0005): the `protocol_json` DB column carries the persisted protocol IDs
    // UNIFORMLY for every send command (incl. `pane send-text` drafts); only these
    // structured IDs are stored. `body`/`body_hash`/FTS below stay PURE. The
    // agent-VISIBLE wire HEADER (for agent targets) is PREPENDED to the transmitted text
    // at the CLI, never persisted here — body purity is preserved.
    let mut protocol_obj = crate::core::header::protocol_id_fields(
        input.message_id,
        &conversation_id,
        seq,
        &runtime_session_id,
        &socket_namespace,
        &hash,
        input.message_type,
    );
    if let Some(map) = protocol_obj.as_object_mut() {
        map.insert(
            "command".to_string(),
            serde_json::Value::String(input.command.as_str().to_string()),
        );
    }
    let protocol_json = serde_json::to_string(&protocol_obj)
        .map_err(|err| DbError::new("json_encode_failed", err.to_string()))?;

    // Feature #107 (IM1): the per-message `trace_id` lives in `meta_json` ONLY. Build it
    // with serde_json (escape-safe — NEVER string-concatenate user input into JSON). When
    // there is no trace, `meta_json` stays the canonical empty object `'{}'`. `body`/
    // `body_hash`/`protocol_json`/FTS are UNCHANGED by the trace — body purity is preserved.
    let meta_json = match trace_id.as_deref() {
        Some(id) => serde_json::json!({ "trace_id": id }).to_string(),
        None => "{}".to_string(),
    };

    sqlx::query(
        "INSERT INTO messages (id, conversation_id, conversation_seq, derived_parent_id, runtime_session_id, socket_namespace, created_at, target_arg, from_participant_id, to_participant_id, type, body, body_hash, workspace_id, tab_id, cwd, foreground_cwd, branch, git_sha, protocol_json, meta_json) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(input.message_id)
    .bind(&conversation_id)
    .bind(seq)
    .bind(derived_parent_id)
    .bind(&runtime_session_id)
    .bind(&socket_namespace)
    .bind(input.created_at)
    .bind(input.target_arg)
    .bind(&from_participant_id)
    .bind(&to_participant_id)
    .bind(input.message_type)
    .bind(input.body)
    .bind(&hash)
    .bind(workspace_id)
    .bind(tab_id)
    .bind(input.from.cwd.as_deref())
    .bind(input.to.cwd.as_deref())
    .bind(input.from.branch.as_deref())
    .bind(input.from.git_sha.as_deref())
    .bind(protocol_json)
    .bind(&meta_json)
    .execute(&mut *conn)
    .await?;

    if let Some(parent) = external_parent {
        sqlx::query("INSERT INTO v4_external_parents (message_id,parent_id) VALUES (?,?)")
            .bind(input.message_id)
            .bind(parent)
            .execute(&mut *conn)
            .await?;
    }

    let row = sqlx::query("SELECT rowid FROM messages WHERE id = ?")
        .bind(input.message_id)
        .fetch_one(&mut *conn)
        .await?;
    let rowid = row.try_get::<i64, _>("rowid")?;
    sqlx::query(
        "INSERT INTO messages_fts (rowid, body, type, branch, cwd, target_arg) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(rowid)
    .bind(input.body)
    .bind(input.message_type)
    .bind(input.from.branch.as_deref())
    .bind(input.from.cwd.as_deref())
    .bind(input.target_arg)
    .execute(&mut *conn)
    .await?;

    // zynk M5b (ADR 0006): enqueue a PENDING embedding job in the SAME transaction as the
    // message + FTS rows, so it commits/rolls back atomically (never an orphan job, never a
    // message without a job). This is a LOCAL INSERT ONLY — the embedding compute is out-of-band
    // in the embedding worker (B4); the send NEVER blocks on it. body/body_hash/FTS stay pure.
    if let Some(model_id) = input.model_id {
        sqlx::query(
        "INSERT INTO embedding_jobs (id, message_id, model_id, status, attempts, enqueued_at) VALUES (?, ?, ?, 'pending', 0, ?)",
    )
    .bind(new_prefixed_id("ejob"))
    .bind(input.message_id)
    .bind(model_id)
    .bind(input.created_at)
    .execute(&mut *conn)
    .await?;
    }

    Ok(PersistedSend {
        message_id: input.message_id.to_string(),
        conversation_id,
        conversation_seq: seq,
        body_hash: hash,
        runtime_session_id,
        socket_namespace,
        // Carry the trace forward (IM3 header v2 reads this). `meta_json` is the storage
        // of record; this field mirrors it so callers need not re-query the row.
        trace_id,
    })
}

pub(crate) async fn append_delivery_event_in_transaction(
    conn: &mut SqliteConnection,
    input: DeliveryEventInput<'_>,
) -> Result<(), DbError> {
    let valid_proof = match input.event_type {
        DeliveryEventType::Submitted => {
            cfg!(test) && input.proof_source == "fake.block.event+write"
        }
        DeliveryEventType::Failed => {
            matches!(input.proof_source, "adapter.refused" | "engine.refused")
        }
        DeliveryEventType::Unknown => matches!(
            input.proof_source,
            "adapter.unknown" | "engine.unknown" | "system.recovery"
        ),
    };
    if !valid_proof {
        return Err(DbError::new(
            "invalid_proof_source",
            "proof does not name an admitted operation for this outcome",
        ));
    }
    validate_delivery_transition(conn, input.message_id, input.event_type).await?;
    let seq_row = sqlx::query(
        "UPDATE messages SET delivery_seq = delivery_seq + 1 WHERE id = ? RETURNING delivery_seq",
    )
    .bind(input.message_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(seq_row) = seq_row else {
        return Err(DbError::new(
            "message_not_found",
            format!("message {} not found for delivery event", input.message_id),
        ));
    };
    let seq = seq_row.try_get::<i64, _>("delivery_seq")?;
    let payload = serde_json::to_string(&input.payload)
        .map_err(|err| DbError::new("json_encode_failed", err.to_string()))?;
    sqlx::query(
        "INSERT INTO delivery_events (id, message_id, event_type, proof_source, seq, timestamp, payload_json) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_prefixed_id("evt"))
    .bind(input.message_id)
    .bind(input.event_type.as_str())
    .bind(input.proof_source)
    .bind(seq)
    .bind(input.timestamp)
    .bind(payload)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn validate_delivery_transition(
    conn: &mut SqliteConnection,
    message_id: &str,
    next: DeliveryEventType,
) -> Result<(), DbError> {
    let latest = sqlx::query(
        "SELECT event_type FROM delivery_events WHERE message_id = ? ORDER BY seq DESC LIMIT 1",
    )
    .bind(message_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = latest else {
        return Ok(());
    };
    let current = row.try_get::<String, _>("event_type")?;
    let allowed = matches!(
        (current.as_str(), next),
        (
            "unknown",
            DeliveryEventType::Failed | DeliveryEventType::Submitted
        )
    );
    if allowed {
        Ok(())
    } else {
        Err(DbError::new(
            "invalid_delivery_transition",
            format!("cannot append {} after {current}", next.as_str()),
        ))
    }
}

async fn ensure_active_conversation(
    conn: &mut SqliteConnection,
    runtime_session_id: &str,
    socket_namespace: &str,
    workspace_id: &str,
    tab_id: &str,
    at: &str,
) -> Result<String, DbError> {
    sqlx::query(
        "UPDATE conversations SET status = 'closed', last_message_at = ? WHERE status = 'active' AND socket_namespace = ? AND workspace_id = ? AND tab_id = ? AND runtime_session_id <> ?",
    )
    .bind(at)
    .bind(socket_namespace)
    .bind(workspace_id)
    .bind(tab_id)
    .bind(runtime_session_id)
    .execute(&mut *conn)
    .await?;

    if let Some(row) = sqlx::query(
        "SELECT id FROM conversations WHERE status = 'active' AND runtime_session_id = ? AND socket_namespace = ? AND workspace_id = ? AND tab_id = ? LIMIT 1",
    )
    .bind(runtime_session_id)
    .bind(socket_namespace)
    .bind(workspace_id)
    .bind(tab_id)
    .fetch_optional(&mut *conn)
    .await? {
        return row.try_get::<String, _>("id").map_err(DbError::from);
    }

    let id = new_prefixed_id("conv");
    sqlx::query(
        "INSERT INTO conversations (id, runtime_session_id, socket_namespace, workspace_id, tab_id, created_at, last_message_at, status, meta_json) VALUES (?, ?, ?, ?, ?, ?, ?, 'active', '{}')",
    )
    .bind(&id)
    .bind(runtime_session_id)
    .bind(socket_namespace)
    .bind(workspace_id)
    .bind(tab_id)
    .bind(at)
    .bind(at)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

async fn ensure_participant(
    conn: &mut SqliteConnection,
    conversation_id: &str,
    fields: &ParticipantFields,
    joined_at: &str,
) -> Result<String, DbError> {
    let id = new_prefixed_id("part");
    sqlx::query(
        "INSERT OR IGNORE INTO conversation_participants (id, conversation_id, agent_label, pane_id, terminal_id, terminal_instance_id, agent_session_source, agent_session_kind, agent_session_value, participant_key, joined_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(conversation_id)
    .bind(&fields.agent_label)
    .bind(fields.pane_id.as_deref())
    .bind(fields.terminal_id.as_deref())
    .bind(fields.terminal_instance_id.as_deref())
    .bind(fields.agent_session_source.as_deref())
    .bind(fields.agent_session_kind.as_deref())
    .bind(fields.agent_session_value.as_deref())
    .bind(&fields.participant_key)
    .bind(joined_at)
    .execute(&mut *conn)
    .await?;

    let row = sqlx::query(
        "SELECT id FROM conversation_participants WHERE conversation_id = ? AND participant_key = ?",
    )
    .bind(conversation_id)
    .bind(&fields.participant_key)
    .fetch_one(&mut *conn)
    .await?;
    row.try_get::<String, _>("id").map_err(DbError::from)
}

async fn latest_message_from_endpoint(
    conn: &mut SqliteConnection,
    conversation_id: &str,
    sender_anchor: &str,
    receiver_anchor: &str,
) -> Result<Option<String>, DbError> {
    let row = sqlx::query(
        "SELECT m.id FROM messages m JOIN conversation_participants p ON p.id = m.from_participant_id JOIN conversation_participants q ON q.id = m.to_participant_id WHERE m.conversation_id = ? AND p.terminal_id = ? AND q.terminal_id = ? ORDER BY m.conversation_seq DESC LIMIT 1",
    )
    .bind(conversation_id)
    .bind(sender_anchor)
    .bind(receiver_anchor)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|r| r.try_get::<String, _>("id"))
        .transpose()
        .map_err(DbError::from)
}

async fn increment_conversation_seq(
    conn: &mut SqliteConnection,
    conversation_id: &str,
    at: &str,
) -> Result<i64, DbError> {
    let row = sqlx::query(
        "UPDATE conversations SET conversation_seq = conversation_seq + 1, last_message_at = ? WHERE id = ? RETURNING conversation_seq",
    )
    .bind(at)
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    row.try_get::<i64, _>("conversation_seq")
        .map_err(DbError::from)
}

fn participant_fields(party: &Party) -> ParticipantFields {
    let (agent_session_source, agent_session_kind, agent_session_value) = session_fields(party);
    let agent_label = party
        .agent
        .as_ref()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .or_else(|| party.pane.as_ref().map(|pane| format!("pane:{pane}")))
        .unwrap_or_else(|| "unknown".to_string());
    let terminal = party.terminal_id.clone().unwrap_or_default();
    let session_source = agent_session_source.clone().unwrap_or_default();
    let session_kind = agent_session_kind.clone().unwrap_or_default();
    let session = agent_session_value.clone().unwrap_or_default();
    let participant_key = lowercase_hex_sha256(
        format!("agent={agent_label}\0terminal={terminal}\0source={session_source}\0kind={session_kind}\0session={session}").as_bytes(),
    );
    ParticipantFields {
        agent_label,
        pane_id: party.pane.clone(),
        terminal_id: party.terminal_id.clone(),
        terminal_instance_id: None,
        agent_session_source,
        agent_session_kind,
        agent_session_value,
        participant_key,
    }
}

fn session_fields(party: &Party) -> (Option<String>, Option<String>, Option<String>) {
    let Some(value) = party.agent_session.as_ref() else {
        return (None, None, None);
    };
    // Owner coherence (Codex Gate-2 R13): a terminal can carry a persisted session reported for a
    // DIFFERENT agent than the one it is labeled as (hook authority `pi`, session `zynk:codex`).
    // That session is not this party's identity — it must never become the portable anchor a
    // receipt binds to — so it is treated as absent. A session without an owner field (older
    // reports) is kept as before.
    let owner = value.get("agent").and_then(|v| v.as_str());
    if let (Some(owner), Some(label)) = (owner, party.agent.as_deref()) {
        if owner != label {
            return (None, None, None);
        }
    }
    let source = value
        .get("source")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let kind = value
        .get("kind")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let session_value = value
        .get("value")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    // Canonical at persist time as well as at receipt time (Gate-3 round 5): a session is identity
    // only as a complete (source, kind, value) triple; a partial one is stored as no session at all,
    // so the participant binds by its terminal instead of by a value fragment.
    let complete = [&source, &kind, &session_value]
        .iter()
        .all(|field| field.as_deref().is_some_and(|s| !s.trim().is_empty()));
    if !complete {
        return (None, None, None);
    }
    (source, kind, session_value)
}

pub fn failed_event_payload(message: impl Into<String>) -> serde_json::Value {
    serde_json::json!({ "error": message.into() })
}

pub fn empty_event_payload() -> serde_json::Value {
    serde_json::json!({})
}

pub fn transport_effect_context(effect: &'static str, detail: String) -> serde_json::Value {
    serde_json::json!({
        "transport_effect": effect,
        "detail": detail,
    })
}

impl DeliveryEventType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

#[cfg(test)]
mod v4_contract_tests {
    use super::*;

    #[tokio::test]
    async fn v4_delivery_state_matrix_excludes_received() {
        let mut connection = SqliteConnection::connect(":memory:").await.unwrap();
        connection
            .execute("CREATE TABLE delivery_events (message_id TEXT,event_type TEXT,seq INTEGER)")
            .await
            .unwrap();
        for current in [
            None,
            Some("unknown"),
            Some("submitted"),
            Some("failed"),
            Some("received"),
            Some("drafted"),
        ] {
            connection
                .execute("DELETE FROM delivery_events")
                .await
                .unwrap();
            if let Some(current) = current {
                sqlx::query("INSERT INTO delivery_events VALUES ('m',?,1)")
                    .bind(current)
                    .execute(&mut connection)
                    .await
                    .unwrap();
            }
            for next in [
                DeliveryEventType::Submitted,
                DeliveryEventType::Failed,
                DeliveryEventType::Unknown,
            ] {
                let expected = current.is_none()
                    || (current == Some("unknown") && next != DeliveryEventType::Unknown);
                assert_eq!(
                    validate_delivery_transition(&mut connection, "m", next)
                        .await
                        .is_ok(),
                    expected,
                    "{current:?} -> {next:?}"
                );
            }
        }
    }
}
