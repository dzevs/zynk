use super::{
    native::Snapshot,
    placement::{checked_tree, unverified},
    principal::TreePlacement,
};
use crate::core::message::SendError;
use serde_json::Value;

const MAX_REPORTS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentKind {
    Claude,
    Codex,
    Pi,
}

impl AgentKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }
    fn reported(value: &str) -> Option<Self> {
        match value {
            "claude-code" | "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Session {
    pub kind: &'static str,
    pub value: String,
}

pub(crate) fn records(value: &Value) -> Result<&[Value], SendError> {
    match value.get("records") {
        Some(Value::Null) => Ok(&[]),
        Some(Value::Array(list)) if list.len() <= MAX_REPORTS => Ok(list),
        _ => Err(unverified()),
    }
}

pub(super) fn classify(
    caller: Option<Snapshot>,
    root: Snapshot,
    uid: u32,
    status: &Value,
    mut inspect: impl FnMut(u32) -> Option<Snapshot>,
) -> Result<Classification, SendError> {
    if uid == 0 || inspect(root.principal.pid) != Some(root) {
        return Err(unverified());
    }
    if let Some(caller) = caller {
        if caller.uid != uid || inspect(caller.principal.pid) != Some(caller) {
            return Err(unverified());
        }
    }
    let mut selected = None;
    for record in records(status)? {
        let agent = record
            .get("effective_app")
            .or_else(|| record.get("app"))
            .and_then(Value::as_str)
            .and_then(AgentKind::reported)
            .ok_or_else(unverified)?;
        let pid = owner_pid(record).ok_or_else(unverified)?;
        let fact = inspect(pid)
            .filter(|fact| fact.uid == uid)
            .ok_or_else(unverified)?;
        let descends = match caller {
            Some(caller) => checked_tree(caller, fact, &mut inspect)? == TreePlacement::Inside,
            None => true,
        };
        if checked_tree(fact, root, &mut inspect)? != TreePlacement::Inside
            || !descends
            || inspect(pid) != Some(fact)
            || inspect(root.principal.pid) != Some(root)
            || caller.is_some_and(|caller| inspect(caller.principal.pid) != Some(caller))
        {
            return Err(unverified());
        }
        let owner = Owner {
            agent,
            native: fact,
        };
        if selected.as_ref().is_some_and(|old| old != &owner) {
            return Err(unverified());
        }
        selected = Some(owner);
    }
    Ok(selected.map_or(Classification::Plain, Classification::Agent))
}

#[cfg(test)]
pub(crate) fn fixture_classify(
    caller: Option<Snapshot>,
    root: Snapshot,
    uid: u32,
    status: &Value,
    inspect: impl FnMut(u32) -> Option<Snapshot>,
) -> Result<Classification, SendError> {
    classify(caller, root, uid, status, inspect)
}

fn owner_pid(record: &Value) -> Option<u32> {
    u32::try_from(record.pointer("/owner/pid")?.as_u64()?)
        .ok()
        .filter(|pid| *pid > 0)
}

pub(crate) fn has_live_agent_report(reports: &Value) -> Result<bool, SendError> {
    Ok(records(reports)?.iter().any(|record| {
        record.get("source").is_none()
            && record
                .get("program")
                .and_then(Value::as_str)
                .and_then(AgentKind::reported)
                .is_some()
    }))
}

pub(crate) fn reported_session(
    agent: AgentKind,
    expected_owner: u32,
    reports: &Value,
) -> Result<Option<Session>, SendError> {
    let mut selected = None;
    for record in records(reports)? {
        if record.get("source").is_some()
            || record.get("program").and_then(Value::as_str) != Some(agent.label())
            || owner_pid(record) != Some(expected_owner)
        {
            continue;
        }
        if agent == AgentKind::Codex {
            // A native Codex report would change the pinned gap in G05.
            return Err(SendError { code: "backend_unsupported".into(), message: "Rex now reports a Codex resume record; the approved Codex hook boundary must be re-verified".into(), context: None });
        }
        let command = record
            .get("command")
            .and_then(Value::as_array)
            .filter(|items| items.len() <= 256)
            .ok_or_else(unverified)?;
        // This is the value encoded by the backend's reported resume record,
        // not native argv and not an executable to run.
        let mut value = None;
        for pair in command.windows(2) {
            let flagged = match agent {
                AgentKind::Claude => matches!(pair[0].as_str(), Some("--resume" | "-r")),
                AgentKind::Pi => pair[0].as_str() == Some("--session"),
                AgentKind::Codex => false,
            };
            if flagged
                && value
                    .replace(pair[1].as_str().ok_or_else(unverified)?)
                    .is_some()
            {
                return Err(unverified());
            }
        }
        let value = value
            .filter(|v| !v.is_empty() && v.len() <= 4096 && !v.chars().any(char::is_control))
            .ok_or_else(unverified)?;
        let kind = if agent == AgentKind::Pi && std::path::Path::new(value).is_absolute() {
            "path"
        } else {
            "id"
        };
        let session = Session {
            kind,
            value: value.to_owned(),
        };
        if selected.as_ref().is_some_and(|old| old != &session) {
            return Err(unverified());
        }
        selected = Some(session);
    }
    Ok(selected)
}
