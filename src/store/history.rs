//! Owner-authored transcript envelopes and projections, with daemon-owned scope.
use crate::{
    core::{
        endpoint::valid_peer_host_id,
        header::{escape_metadata, format_local_party},
        presentation::{canonical, human_peer_token, PanePresentation},
        selector::{is_uuid, short_id},
    },
    store::db::DbError,
};
use sqlx::{Row, SqliteConnection};
use std::borrow::Cow;

// These reads run on the v4 store validated for the service's stable host
// and instance. The live socket name is response provenance, not a row key.
const STORE_SCOPE: &str =
    "m.runtime_session_id=(SELECT zynk_instance_id FROM v4_store_identity WHERE singleton=1)";

pub async fn thread(
    conn: &mut SqliteConnection,
    namespace: &str,
    selector: &str,
) -> Result<ThreadResponse, DbError> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Ok(ThreadResponse::missing_selector());
    }
    let Some(conversation) = resolve_conversation_id(conn, selector).await? else {
        return Ok(ThreadResponse::not_found(selector));
    };
    let sql = format!("{MESSAGE_SELECT} WHERE m.conversation_id=? AND {STORE_SCOPE} ORDER BY m.conversation_seq ASC");
    let messages = collect(
        conn,
        sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&conversation),
        true,
    )
    .await?;
    checked(ThreadResponse::ok(conversation, namespace.into(), messages))
}

pub async fn inbox(
    conn: &mut SqliteConnection,
    namespace: &str,
    agent: Option<&str>,
    caller: Option<&crate::authority::VerifiedSender>,
    limit: usize,
) -> Result<InboxResponse, DbError> {
    let agent = agent.map(str::trim);
    if agent.is_some_and(str::is_empty) {
        return Ok(InboxResponse::failed(
            "invalid_filter",
            "agent label is empty",
            serde_json::json!({}),
            "pass a nonempty label, or omit --agent for the endpoint-only inbox",
        ));
    }
    let endpoint = if agent.is_none() {
        Some(caller.ok_or_else(|| DbError::new("caller_outside_backend", "an implicit inbox requires a proven live endpoint; explicit --agent is label-wide"))?.endpoint())
    } else {
        None
    };
    let anchor = endpoint.map(|key| key.anchor_id());
    // Both predicates are fixed SQL. Neither a session nor a label can expand
    // the implicit endpoint match, and a NULL legacy anchor never matches.
    let predicate = if agent.is_some() {
        "tp.agent_label=?"
    } else {
        "EXISTS(SELECT 1 FROM v4_endpoint_anchors ea WHERE ea.id=? AND ea.id=tp.terminal_id AND ea.backend_host_id=(SELECT backend_host_id FROM v4_store_identity WHERE singleton=1))"
    };
    let sql = format!("{MESSAGE_SELECT} WHERE {STORE_SCOPE} AND {predicate} ORDER BY a.local_order DESC,m.created_at DESC,m.conversation_seq DESC,m.id DESC LIMIT ?");
    let messages = collect(
        conn,
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(agent.or(anchor.as_deref()))
            .bind(limit.clamp(1, 500) as i64),
        true,
    )
    .await?;
    let mut response = InboxResponse::ok(agent.unwrap_or("").into(), namespace.into(), messages);
    response.agent = agent.map(str::to_owned);
    response.scope = Some(
        if agent.is_some() {
            "agent_label"
        } else {
            "endpoint"
        }
        .into(),
    );
    response.endpoint = endpoint.map(|key| key.address());
    if agent.is_none() {
        response.caller_heading = caller
            .and_then(crate::authority::VerifiedSender::inbox_heading)
            .map(str::to_owned);
    }
    response.next = if agent.is_some() {
        "explicit label-wide history across endpoints; not the default inbox"
    } else {
        "messages addressed to this endpoint only; no label or session join"
    }
    .into();
    checked(response)
}

pub async fn trace(
    conn: &mut SqliteConnection,
    namespace: &str,
    raw_trace: &str,
) -> Result<TraceResponse, DbError> {
    let trace = match crate::core::message::validate_trace_id(raw_trace) {
        Ok(trace) => trace,
        Err((code, message)) => {
            return Ok(TraceResponse::invalid_trace(
                code,
                message,
                serde_json::json!({"trace":raw_trace}),
            ))
        }
    };
    let sql = format!("{MESSAGE_SELECT} WHERE {STORE_SCOPE} AND json_extract(m.meta_json,'$.trace_id')=? ORDER BY a.local_order ASC,m.created_at ASC,m.conversation_seq ASC,m.id ASC");
    let messages = collect(
        conn,
        sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&trace),
        false,
    )
    .await?;
    checked(TraceResponse::ok(trace, namespace.into(), messages))
}

async fn collect<'q>(
    conn: &mut SqliteConnection,
    query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
    include_targets: bool,
) -> Result<Vec<ThreadMessage>, DbError> {
    let mut rows = query.fetch(conn);
    let mut messages = Vec::new();
    let mut remaining = crate::core::MAX_REPLY_BYTES;
    while let Some(row) = std::future::poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
        let message = row_to_message(&row?, include_targets)?;
        let bytes = crate::core::frame::encode_json(&message, remaining).map_err(reply_error)?;
        remaining = remaining.checked_sub(bytes.len() + 1).ok_or_else(|| {
            DbError::new(
                "reply_too_large",
                "history exceeds the 8 MiB reply limit; request a narrower inbox",
            )
        })?;
        messages.push(message);
    }
    Ok(messages)
}

fn checked<T: serde::Serialize>(value: T) -> Result<T, DbError> {
    crate::core::frame::encode_json(&value, crate::core::MAX_REPLY_BYTES).map_err(reply_error)?;
    Ok(value)
}

fn reply_error(error: crate::core::frame::FrameError) -> DbError {
    DbError::new("reply_too_large", error.to_string())
}

#[cfg(test)]
mod contract_tests;

/// One transcript/inbox row (the honest, body-pure projection of a message).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ThreadMessage {
    pub message_id: String,
    pub conversation_id: String,
    pub conversation_seq: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived_parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_location: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub message_type: Option<String>,
    pub from: String,
    pub to: String,
    pub workspace_id: String,
    pub tab_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub created_at: String,
    pub body: String,
    /// Feature #107 (IM2): the per-message trace id (`meta_json.$.trace_id`), surfaced
    /// when present and omitted when the message carries no trace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// The honest latest delivery state (the most-recent `delivery_events` row), or
    /// `None` when no event has landed yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_override: Option<crate::adapters::ProgramStatus>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    targets: Option<ReplyTargets>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ReplyTargets {
    from_target: Option<ReplyTarget>,
    to_target: Option<ReplyTarget>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReplyTarget {
    pub(crate) block: String,
    short_id: String,
    pub(crate) label: Option<String>,
    #[serde(default)]
    pub(crate) address: String,
    #[serde(skip)]
    pub(crate) host: String,
}

impl ReplyTarget {
    fn from_pane(pane: Option<String>) -> Option<Self> {
        let pane = pane?;
        let (host, block) = pane.split_once("/rex/")?;
        if !valid_peer_host_id(host) || !is_uuid(block.strip_prefix("block:")?) {
            return None;
        }
        Some(Self {
            block: block.into(),
            short_id: short_id(block),
            label: None,
            host: host.into(),
            address: pane,
        })
    }

    fn display<'a>(agent: &'a str, target: Option<&Self>) -> Cow<'a, str> {
        match target {
            Some(target) if !target.address.is_empty() && target.address != target.block => {
                Cow::Owned(escape_metadata(&format_local_party(
                    agent,
                    &target.address,
                    target.label.as_deref(),
                )))
            }
            Some(target) => Cow::Owned(escape_metadata(&format_local_party(
                agent,
                &target.short_id,
                target.label.as_deref(),
            ))),
            None => Cow::Borrowed(agent),
        }
    }
}

impl ThreadMessage {
    pub(crate) fn targets_mut(&mut self) -> impl Iterator<Item = &mut ReplyTarget> {
        self.targets
            .iter_mut()
            .flat_map(|targets| [&mut targets.from_target, &mut targets.to_target])
            .filter_map(Option::as_mut)
    }

    fn display_parties(&self) -> (Cow<'_, str>, Cow<'_, str>) {
        let from = self
            .targets
            .as_ref()
            .and_then(|targets| targets.from_target.as_ref());
        let to = self
            .targets
            .as_ref()
            .and_then(|targets| targets.to_target.as_ref());
        (
            ReplyTarget::display(&self.from, from),
            ReplyTarget::display(&self.to, to),
        )
    }
}

pub(crate) fn present_peer_targets<'a>(
    messages: &mut [ThreadMessage],
    host: &str,
    name: &str,
    literal_labels: &std::collections::HashSet<&str>,
    hint: impl Fn(&str) -> Option<&'a PanePresentation>,
) {
    for target in messages
        .iter_mut()
        .flat_map(ThreadMessage::targets_mut)
        .filter(|target| target.host == host)
    {
        let pane = hint(&target.block).filter(|pane| pane.suffix.is_some());
        target.label = pane.and_then(|pane| pane.label.clone());
        let cached = pane.and_then(|pane| pane.suffix.as_deref());
        target.address = human_peer_token(name, &target.block, None, cached, |token| {
            !literal_labels.contains(token)
        })
        .unwrap_or_else(|| canonical(host, &target.block));
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReadStatus {
    Ok,
    Failed,
}

/// The F4-enveloped `thread` response.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ThreadResponse {
    pub result: ReadStatus,
    pub command: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub response_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<ThreadMessage>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
    pub next: String,
}

const THREAD_COMMAND: &str = "zynk thread";

const THREAD_RESPONSE_TYPE: &str = "zynk_thread_result";

/// The F4-enveloped `inbox` response.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InboxResponse {
    pub result: ReadStatus,
    pub command: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub response_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<ThreadMessage>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_verification: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller_heading: Option<String>,
    pub next: String,
}

const INBOX_COMMAND: &str = "zynk inbox";

const INBOX_RESPONSE_TYPE: &str = "zynk_inbox_result";

/// The F4-enveloped `trace` response (Feature #107 IM2). Mirrors `InboxResponse`
/// but keyed on a `trace` id: it lists every message carrying that trace id across
/// conversations in the active runtime scope, ordered oldest-first.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TraceResponse {
    pub result: ReadStatus,
    pub command: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub response_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<ThreadMessage>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
    pub next: String,
}

const TRACE_COMMAND: &str = "zynk trace";

const TRACE_RESPONSE_TYPE: &str = "zynk_trace_result";

/// Common SELECT projection for the body-pure transcript rows.
const MESSAGE_SELECT: &str = "\
SELECT \
  m.id AS id, \
  m.conversation_id AS conversation_id, \
  m.conversation_seq AS conversation_seq, \
  coalesce(m.derived_parent_id,(SELECT ep.parent_id FROM v4_external_parents ep WHERE ep.message_id=m.id)) AS derived_parent_id, \
  (SELECT 'origin_only' FROM v4_external_parents ep WHERE ep.message_id=m.id) AS parent_location, \
  m.type AS type, \
  m.created_at AS created_at, \
  m.workspace_id AS workspace_id, \
  m.tab_id AS tab_id, \
  m.branch AS branch, \
  m.cwd AS cwd, \
  m.body AS body, \
  fp.pane_id AS from_pane, \
  tp.pane_id AS to_pane, \
  fp.agent_label AS from_agent, \
  tp.agent_label AS to_agent, \
  json_extract(m.meta_json, '$.trace_id') AS trace_id, \
  json_extract(m.meta_json, '$.v4_force_status') AS force_status, \
  (SELECT de.event_type FROM delivery_events de WHERE de.message_id = m.id ORDER BY de.seq DESC LIMIT 1) AS delivery_status \
FROM messages m \
JOIN conversation_participants fp ON fp.id = m.from_participant_id \
JOIN conversation_participants tp ON tp.id = m.to_participant_id LEFT JOIN v4_attempts a ON a.message_id = m.id ";

fn row_to_message(
    row: &sqlx::sqlite::SqliteRow,
    include_targets: bool,
) -> Result<ThreadMessage, DbError> {
    Ok(ThreadMessage {
        message_id: row.try_get("id")?,
        conversation_id: row.try_get("conversation_id")?,
        conversation_seq: row.try_get("conversation_seq")?,
        derived_parent_id: row.try_get::<Option<String>, _>("derived_parent_id")?,
        parent_location: row.try_get::<Option<String>, _>("parent_location")?,
        message_type: row.try_get::<Option<String>, _>("type")?,
        from: row.try_get("from_agent")?,
        to: row.try_get("to_agent")?,
        workspace_id: row.try_get("workspace_id")?,
        tab_id: row.try_get("tab_id")?,
        branch: row.try_get::<Option<String>, _>("branch")?,
        cwd: row.try_get::<Option<String>, _>("cwd")?,
        created_at: row.try_get("created_at")?,
        body: row.try_get("body")?,
        trace_id: row.try_get::<Option<String>, _>("trace_id")?,
        delivery_status: row.try_get::<Option<String>, _>("delivery_status")?,
        status_override: super::force_audit::read(row)?,
        targets: if include_targets {
            Some(ReplyTargets {
                from_target: ReplyTarget::from_pane(row.try_get("from_pane")?),
                to_target: ReplyTarget::from_pane(row.try_get("to_pane")?),
            })
        } else {
            None
        },
    })
}

fn append_external_parent(out: &mut String, message: &ThreadMessage) {
    if message.parent_location.as_deref() == Some("origin_only") {
        if let Some(parent) = &message.derived_parent_id {
            out.push_str(&format!(
                "{}: parent {parent} (origin ledger; not local)\n",
                message.message_id
            ));
        }
    }
}

/// Resolve a `<conversation_id | message_id>` selector to a conversation id WITHIN the
/// active runtime scope. A conversation id matches directly; otherwise we look up a
/// message by id and take its conversation. Returns `None` when nothing matches the
/// runtime scope (so the caller emits `thread_not_found`).
async fn resolve_conversation_id(
    conn: &mut SqliteConnection,
    selector: &str,
) -> Result<Option<String>, DbError> {
    if let Some(row) =
        sqlx::query("SELECT id FROM conversations WHERE id=? AND runtime_session_id=(SELECT zynk_instance_id FROM v4_store_identity WHERE singleton=1) LIMIT 1")
            .bind(selector)
            .fetch_optional(&mut *conn)
            .await?
    {
        return Ok(Some(row.try_get::<String, _>("id")?));
    }
    if let Some(row) = sqlx::query(
        "SELECT conversation_id FROM messages WHERE id=? AND runtime_session_id=(SELECT zynk_instance_id FROM v4_store_identity WHERE singleton=1) LIMIT 1",
    )
    .bind(selector)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(Some(row.try_get::<String, _>("conversation_id")?));
    }
    Ok(None)
}

impl ThreadResponse {
    fn ok(conversation_id: String, socket_namespace: String, messages: Vec<ThreadMessage>) -> Self {
        let count = messages.len();
        let next = if count == 0 {
            "no messages in this conversation for the active runtime scope".to_string()
        } else {
            "ordered transcript (conversation_seq ascending; follow derived_parent_id)".to_string()
        };
        ThreadResponse {
            result: ReadStatus::Ok,
            command: THREAD_COMMAND.into(),
            response_type: Some(THREAD_RESPONSE_TYPE.into()),
            conversation_id: Some(conversation_id),
            socket_namespace: Some(socket_namespace),
            count: Some(count),
            messages: Some(messages),
            code: None,
            message: None,
            context: None,
            next,
        }
    }

    fn failed(
        code: &str,
        message: impl Into<String>,
        context: serde_json::Value,
        next: &str,
    ) -> Self {
        ThreadResponse {
            result: ReadStatus::Failed,
            command: THREAD_COMMAND.into(),
            response_type: None,
            conversation_id: None,
            socket_namespace: None,
            count: None,
            messages: None,
            code: Some(code.to_string()),
            message: Some(message.into()),
            context: Some(context),
            next: next.to_string(),
        }
    }

    /// A missing/empty selector (the conversation or message id).
    pub fn missing_selector() -> Self {
        Self::failed(
            "invalid_filter",
            "thread requires a <conversation_id> or <message_id>",
            serde_json::json!({}),
            "pass a conversation id or a message id",
        )
    }

    /// The selector did not resolve to any conversation in the active runtime scope.
    pub fn not_found(selector: &str) -> Self {
        Self::failed(
            "thread_not_found",
            format!("no conversation or message '{selector}' in the active runtime scope"),
            serde_json::json!({ "selector": selector }),
            "check the id, or that it belongs to this runtime (socket_namespace)",
        )
    }

    pub fn is_failed(&self) -> bool {
        matches!(self.result, ReadStatus::Failed)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"result\":\"failed\"}".to_string())
    }

    pub fn to_human(&self) -> String {
        if self.is_failed() {
            return format!(
                "thread failed [{}]: {}",
                self.code.as_deref().unwrap_or("error"),
                self.message.as_deref().unwrap_or(""),
            );
        }
        let msgs = self.messages.as_deref().unwrap_or(&[]);
        let mut out = String::new();
        out.push_str(&format!(
            "conversation {}\n",
            self.conversation_id.as_deref().unwrap_or("?")
        ));
        for m in msgs {
            let (from, to) = m.display_parties();
            out.push_str(&format!(
                "#{}  {}  {}→{}  [{}]  {}\n    {}\n",
                m.conversation_seq,
                m.message_id,
                from,
                to,
                m.delivery_status.as_deref().unwrap_or("?"),
                m.message_type.as_deref().unwrap_or("-"),
                m.body,
            ));
        }
        for message in msgs {
            append_external_parent(&mut out, message);
        }
        out.push_str(&format!("{} message(s)", msgs.len()));
        out
    }
}

impl InboxResponse {
    fn ok(agent: String, socket_namespace: String, messages: Vec<ThreadMessage>) -> Self {
        let count = messages.len();
        let next = if count == 0 {
            "no messages addressed to this agent in the active runtime scope".to_string()
        } else {
            "messages addressed to you (most recent first) with their honest delivery_status"
                .to_string()
        };
        InboxResponse {
            result: ReadStatus::Ok,
            command: INBOX_COMMAND.into(),
            response_type: Some(INBOX_RESPONSE_TYPE.into()),
            agent: Some(agent),
            socket_namespace: Some(socket_namespace),
            count: Some(count),
            messages: Some(messages),
            code: None,
            message: None,
            context: None,
            identity_verification: None,
            scope: None,
            endpoint: None,
            caller_heading: None,
            next,
        }
    }

    fn failed(
        code: &str,
        message: impl Into<String>,
        context: serde_json::Value,
        next: &str,
    ) -> Self {
        InboxResponse {
            result: ReadStatus::Failed,
            command: INBOX_COMMAND.into(),
            response_type: None,
            agent: None,
            socket_namespace: None,
            count: None,
            messages: None,
            code: Some(code.to_string()),
            message: Some(message.into()),
            context: Some(context),
            identity_verification: None,
            scope: None,
            endpoint: None,
            caller_heading: None,
            next: next.to_string(),
        }
    }

    pub fn is_failed(&self) -> bool {
        matches!(self.result, ReadStatus::Failed)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"result\":\"failed\"}".to_string())
    }

    pub fn to_human(&self) -> String {
        if self.is_failed() {
            return format!(
                "inbox failed [{}]: {}",
                self.code.as_deref().unwrap_or("error"),
                self.message.as_deref().unwrap_or(""),
            );
        }
        let msgs = self.messages.as_deref().unwrap_or(&[]);
        let mut out = String::new();
        let heading = match &self.caller_heading {
            Some(heading) => Cow::Owned(escape_metadata(heading)),
            None => Cow::Borrowed(
                self.agent
                    .as_deref()
                    .or(self.endpoint.as_deref())
                    .unwrap_or("?"),
            ),
        };
        out.push_str(&format!("inbox for {heading}\n"));
        if self.scope.as_deref() == Some("agent_label") {
            out.push_str("explicit label-wide history\n");
        }
        for m in msgs {
            let (from, to) = m.display_parties();
            out.push_str(&format!(
                "{}  {}→{}  [{}]  {}\n    {}\n",
                m.message_id,
                from,
                to,
                m.delivery_status.as_deref().unwrap_or("?"),
                m.message_type.as_deref().unwrap_or("-"),
                m.body,
            ));
        }
        for message in msgs {
            append_external_parent(&mut out, message);
        }
        out.push_str(&format!("{} message(s)", msgs.len()));
        out
    }
}

impl TraceResponse {
    fn ok(trace: String, socket_namespace: String, messages: Vec<ThreadMessage>) -> Self {
        let count = messages.len();
        let next = if count == 0 {
            "no messages with this trace id in the active runtime scope".to_string()
        } else {
            "messages sharing this trace id across conversations (local admission order)"
                .to_string()
        };
        TraceResponse {
            result: ReadStatus::Ok,
            command: TRACE_COMMAND.into(),
            response_type: Some(TRACE_RESPONSE_TYPE.into()),
            trace: Some(trace),
            socket_namespace: Some(socket_namespace),
            count: Some(count),
            messages: Some(messages),
            code: None,
            message: None,
            context: None,
            next,
        }
    }

    fn failed(
        code: &str,
        message: impl Into<String>,
        context: serde_json::Value,
        next: &str,
    ) -> Self {
        TraceResponse {
            result: ReadStatus::Failed,
            command: TRACE_COMMAND.into(),
            response_type: None,
            trace: None,
            socket_namespace: None,
            count: None,
            messages: None,
            code: Some(code.to_string()),
            message: Some(message.into()),
            context: Some(context),
            next: next.to_string(),
        }
    }

    /// A missing/empty/invalid trace id (rejected before any DB access). `code` lets the
    /// CLI surface the same `invalid_trace_id` the send path uses on a malformed id.
    pub fn invalid_trace(
        code: &str,
        message: impl Into<String>,
        context: serde_json::Value,
    ) -> Self {
        Self::failed(
            code,
            message,
            context,
            "pass a printable trace id (see `zynk send --trace`)",
        )
    }

    pub fn is_failed(&self) -> bool {
        matches!(self.result, ReadStatus::Failed)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"result\":\"failed\"}".to_string())
    }

    pub fn to_human(&self) -> String {
        if self.is_failed() {
            return format!(
                "trace failed [{}]: {}",
                self.code.as_deref().unwrap_or("error"),
                self.message.as_deref().unwrap_or(""),
            );
        }
        let msgs = self.messages.as_deref().unwrap_or(&[]);
        let mut out = String::new();
        out.push_str(&format!("trace {}\n", self.trace.as_deref().unwrap_or("?")));
        for m in msgs {
            out.push_str(&format!(
                "{}#{}  {}  {}→{}  [{}]  {}\n    {}\n",
                m.conversation_id,
                m.conversation_seq,
                m.message_id,
                m.from,
                m.to,
                m.delivery_status.as_deref().unwrap_or("?"),
                m.message_type.as_deref().unwrap_or("-"),
                m.body,
            ));
        }
        for message in msgs {
            append_external_parent(&mut out, message);
        }
        out.push_str(&format!("{} message(s)", msgs.len()));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projected_peer_history(name: &str, shadow: Option<&str>) -> (String, String) {
        let endpoint = "block:00000000-0000-0000-0000-000000afe7cc";
        let mut row: ThreadMessage = serde_json::from_value(serde_json::json!({
            "message_id":"msg_fixture", "conversation_id":"conv_fixture",
            "conversation_seq":1, "workspace_id":"", "tab_id":"",
            "from":"agy", "to":"pi", "created_at":"2026-12-16T00:00:00Z", "body":"owned body"
        }))
        .unwrap();
        row.targets = Some(ReplyTargets {
            from_target: ReplyTarget::from_pane(Some(format!("peer-host/rex/{endpoint}"))),
            to_target: None,
        });
        let pane = PanePresentation {
            block: endpoint.into(),
            label: Some("reviewer".into()),
            suffix: Some("0afe7cc".into()),
        };
        present_peer_targets(
            std::slice::from_mut(&mut row),
            "peer-host",
            name,
            &shadow.into_iter().collect(),
            |_| Some(&pane),
        );
        let thread = ThreadResponse::ok("conv_fixture".into(), "owned".into(), vec![row.clone()]);
        let inbox = InboxResponse::ok("pi".into(), "owned".into(), vec![row]);
        (thread.to_human(), inbox.to_human())
    }

    #[test]
    fn history_named_g3_shadowed_long_history_token_tries_short6() {
        let (thread, inbox) = projected_peer_history("macmini", Some("macmini::0afe7cc"));
        for output in [thread, inbox] {
            assert!(
                output.contains("agy reviewer (macmini::afe7cc)"),
                "{output}"
            );
        }
    }

    #[test]
    fn history_named_g3_long_name_history_token_has_no_header_width_limit() {
        let name = "m".repeat(100);
        let (thread, inbox) = projected_peer_history(&name, None);
        let expected = format!("agy reviewer ({name}::0afe7cc)");
        for output in [thread, inbox] {
            assert!(output.contains(&expected), "{output}");
        }
    }

    #[test]
    fn carrier_batch_history_text_keeps_the_routable_remote_party() {
        use crate::core::header::{remote_reply_address, uncontested_reply_name};

        let local = "block:00000000-0000-0000-0000-000000000321";
        let remote = "block:00000000-0000-0000-0000-000000000654";
        for peer_name in ["void", "macmini"] {
            for collision in [false, true] {
                let name = uncontested_reply_name(peer_name, remote, |_| !collision);
                let address = remote_reply_address("peer-host", remote, name);
                let mut local_target =
                    ReplyTarget::from_pane(Some(format!("local-host/rex/{local}"))).unwrap();
                local_target.label = Some("local editor".into());
                local_target.address = local.into();
                let mut peer_target =
                    ReplyTarget::from_pane(Some(format!("peer-host/rex/{remote}"))).unwrap();
                peer_target.address = address.clone();
                for incoming in [false, true] {
                    let (from, to, from_target, to_target) = if incoming {
                        ("agy", "pi", peer_target.clone(), local_target.clone())
                    } else {
                        ("pi", "agy", local_target.clone(), peer_target.clone())
                    };
                    let mut row: ThreadMessage = serde_json::from_value(serde_json::json!({
                        "message_id":"msg_fixture", "conversation_id":"conv_fixture",
                        "conversation_seq":1, "workspace_id":"", "tab_id":"",
                        "from":from, "to":to, "created_at":"2026-12-16T00:00:00Z", "body":"owned body"
                    })).unwrap();
                    row.targets = Some(ReplyTargets {
                        from_target: Some(from_target),
                        to_target: Some(to_target),
                    });
                    let thread = ThreadResponse::ok(
                        "conv_fixture".into(),
                        "/tmp/owned".into(),
                        vec![row.clone()],
                    );
                    let inbox = InboxResponse::ok("pi".into(), "/tmp/owned".into(), vec![row]);
                    for rendered in [thread.to_human(), inbox.to_human()] {
                        let local = "pi local editor (000321)";
                        let peer = format!("agy {address}");
                        let parties = if incoming {
                            format!("{peer}→{local}")
                        } else {
                            format!("{local}→{peer}")
                        };
                        assert!(rendered.contains(&parties), "{rendered}");
                    }
                }
            }
        }
    }
    #[test]
    fn thread_missing_selector_is_invalid_filter() {
        let resp = ThreadResponse::missing_selector();
        assert!(resp.is_failed());
        assert_eq!(resp.code.as_deref(), Some("invalid_filter"));
        // F4 envelope: command first, failures carry code/message/context.
        let v: serde_json::Value = serde_json::from_str(&resp.to_json()).unwrap();
        assert_eq!(v["result"], "failed");
        assert_eq!(v["command"], "zynk thread");
        assert!(v["context"].is_object());
    }

    #[test]
    fn thread_not_found_names_the_selector() {
        let resp = ThreadResponse::not_found("conv-xyz");
        assert!(resp.is_failed());
        assert_eq!(resp.code.as_deref(), Some("thread_not_found"));
        assert!(resp.message.as_deref().unwrap().contains("conv-xyz"));
    }

    #[test]
    fn inbox_envelope_ok_shape() {
        let resp = InboxResponse::ok("codex".into(), "/tmp/s.sock".into(), vec![]);
        let v: serde_json::Value = serde_json::from_str(&resp.to_json()).unwrap();
        assert_eq!(v["result"], "ok");
        assert_eq!(v["command"], "zynk inbox");
        assert_eq!(v["agent"], "codex");
        assert_eq!(v["count"], 0);
        assert!(v["next"].is_string());
    }
}
