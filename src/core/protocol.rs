use super::message::{SendCommand, TraceSpec};
use crate::store::retrieval::{QueryFilters, QueryMode};
use serde::{Deserialize, Serialize};

pub const PROTOCOL: &str = "zynk.message";
pub const MAJOR: u16 = 4;
pub(crate) const CODEX_HOOK_LIMIT: std::time::Duration = std::time::Duration::from_millis(750);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub protocol: String,
    pub major: u16,
    pub instance: String,
    pub namespace: String,
    pub method: Method,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub protocol: String,
    pub major: u16,
    pub instance: String,
    pub namespace: String,
    pub data: serde_json::Value,
}

impl Response {
    pub(crate) fn for_exchange(instance: &str, namespace: &str, data: serde_json::Value) -> Self {
        Self {
            protocol: PROTOCOL.into(),
            major: MAJOR,
            instance: instance.into(),
            namespace: namespace.into(),
            data,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitParams {
    pub command: SendCommand,
    pub target: String,
    pub body: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub message_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<TraceSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub hints: crate::authority::CallerHints,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", deny_unknown_fields)]
pub enum Method {
    #[serde(rename = "protocol.hello")]
    Hello,
    #[serde(rename = "message.submit")]
    Submit(SubmitParams),
    #[serde(rename = "message.reconcile")]
    Reconcile {
        command: SendCommand,
        request_id: String,
    },
    #[serde(rename = "history.thread")]
    Thread { selector: String },
    #[serde(rename = "history.inbox")]
    Inbox { agent: Option<String>, limit: usize },
    #[serde(rename = "history.query")]
    Query {
        text: String,
        filters: Box<QueryFilters>,
        mode: QueryMode,
    },
    #[serde(rename = "history.trace")]
    Trace { trace_id: String },
    #[serde(rename = "identity.whoami")]
    Whoami,
    #[serde(rename = "identity.who")]
    Who,
    #[serde(rename = "identity.codex_session_start")]
    CodexSessionStart { session_id: String },
    #[serde(rename = "server.status")]
    Status,
    #[serde(rename = "server.stop")]
    Stop,
    #[serde(rename = "request.issue")]
    IssueId,
    #[serde(rename = "db.status")]
    DbStatus,
    #[serde(rename = "db.backfill_embeddings")]
    Backfill,
    #[serde(rename = "db.backup")]
    Backup,
    #[serde(rename = "db.adopt")]
    Adopt,
    #[serde(rename = "db.import")]
    Import,
}

impl Method {
    #[cfg(target_os = "macos")]
    pub(crate) fn caller_bound(&self) -> bool {
        matches!(
            self,
            Self::Submit(_)
                | Self::Reconcile { .. }
                | Self::Whoami
                | Self::Inbox { agent: None, .. }
                | Self::CodexSessionStart { .. }
        )
    }

    pub fn command(&self) -> &'static str {
        match self {
            Self::Hello => "zynk protocol",
            Self::Submit(params) => params.command.as_str(),
            Self::Reconcile { command, .. } => command.as_str(),
            Self::Thread { .. } => "zynk thread",
            Self::Inbox { .. } => "zynk inbox",
            Self::Query { .. } => "zynk query",
            Self::Trace { .. } => "zynk trace",
            Self::Whoami => "zynk whoami",
            Self::Who => "zynk who",
            Self::CodexSessionStart { .. } => "zynk __internal codex-session-start",
            Self::Status => "zynk status",
            Self::Stop => "zynk server stop",
            Self::IssueId => "zynk request-id",
            Self::DbStatus => "zynk db status",
            Self::Backfill => "zynk db backfill-embeddings",
            Self::Backup => "zynk db backup",
            Self::Adopt => "zynk db adopt",
            Self::Import => "zynk db import",
        }
    }
}
