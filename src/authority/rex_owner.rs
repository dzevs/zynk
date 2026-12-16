use super::{native::Snapshot, placement::unverified};
use crate::core::message::SendError;
use serde_json::Value;

const MAX_REPORTS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentKind {
    Claude,
    Codex,
    Pi,
    Agy,
}

impl AgentKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::Agy => "agy",
        }
    }
    pub(super) fn reported(value: &str) -> Option<Self> {
        match value {
            "claude-code" | "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
            "antigravity" => Some(Self::Agy),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Owner {
    pub agent: AgentKind,
    pub native: Snapshot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Classification {
    Plain,
    Agent(Owner),
}

pub(crate) fn records(value: &Value) -> Result<&[Value], SendError> {
    match value.get("records") {
        Some(Value::Array(list)) if list.len() <= MAX_REPORTS => Ok(list),
        _ => Err(unverified()),
    }
}

pub(super) fn reported_kind(status: &Value) -> Option<&'static str> {
    let mut kinds = records(status).ok()?.iter().map(|record| {
        record
            .get("effective_app")
            .or_else(|| record.get("app"))
            .and_then(Value::as_str)
            .and_then(AgentKind::reported)
    });
    let kind = kinds.next()??;
    kinds.all(|other| other == Some(kind)).then(|| kind.label())
}

pub(super) fn owner_pid(record: &Value) -> Option<u32> {
    u32::try_from(record.pointer("/owner/pid")?.as_u64()?)
        .ok()
        .filter(|pid| *pid > 0)
}
