//! Client-side `zynk pane` and `zynk wait` wrappers over the `rex` CLI.
//!
//! Plumbing only: invokes `rex` on `PATH` and translates flags, target IDs,
//! `program_status`, and `capture` output without touching the v4 daemon,
//! IPC protocol, or message-service authority.

use super::execution::Output;
use crate::core::header::escape_metadata;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    ffi::{CStr, CString},
    process::Command,
    time::{Duration, Instant},
};

const RUN_ENTER_DELAY: Duration = Duration::from_millis(50);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReadSource {
    Visible,
    Recent,
    RecentUnwrapped,
    Detection,
}

impl ReadSource {
    pub(super) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "visible" => Ok(Self::Visible),
            "recent" => Ok(Self::Recent),
            "recent-unwrapped" | "recent_unwrapped" => Ok(Self::RecentUnwrapped),
            "detection" => Ok(Self::Detection),
            _ => Err(format!(
                "invalid --source '{value}' (expected visible, recent, recent-unwrapped, or detection)"
            )),
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Recent => "recent",
            Self::RecentUnwrapped => "recent-unwrapped",
            Self::Detection => "detection",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadFormat {
    Text,
    Ansi,
}

impl ReadFormat {
    pub(super) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "text" => Ok(Self::Text),
            "ansi" => Ok(Self::Ansi),
            _ => Err(format!(
                "invalid --format '{value}' (expected text or ansi)"
            )),
        }
    }

    fn rex_format(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Ansi => "vt",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitDirection {
    Right,
    Down,
}

impl SplitDirection {
    pub(super) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "right" => Ok(Self::Right),
            "down" => Ok(Self::Down),
            _ => Err(format!(
                "invalid --direction '{value}' (expected right or down)"
            )),
        }
    }

    fn rex_split_arg(self) -> &'static str {
        match self {
            Self::Right => "right",
            Self::Down => "below",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Idle,
    Working,
    Blocked,
    Done,
    Unknown,
}

impl AgentStatus {
    pub(super) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "idle" => Ok(Self::Idle),
            "working" => Ok(Self::Working),
            "blocked" => Ok(Self::Blocked),
            "done" => Ok(Self::Done),
            "unknown" => Ok(Self::Unknown),
            _ => Err(format!(
                "invalid --status '{value}' (expected idle, working, blocked, done, or unknown)"
            )),
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum OutputMatch {
    Substring(String),
    Regex(String),
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "subcommand", rename_all = "snake_case")]
pub enum PaneCommand {
    List {
        json: bool,
        workspace: Option<String>,
    },
    Get {
        id: String,
        json: bool,
    },
    Read {
        id: String,
        source: ReadSource,
        lines: Option<usize>,
        format: ReadFormat,
    },
    Run {
        id: String,
        command: String,
    },
    Split {
        id: String,
        direction: SplitDirection,
        cwd: Option<String>,
        command: Vec<String>,
        json: bool,
    },
    SendText {
        id: String,
        text: String,
    },
    SendKeys {
        id: String,
        keys: Vec<String>,
    },
    Close {
        id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "subcommand", rename_all = "snake_case")]
pub enum WaitCommand {
    Output {
        id: String,
        matcher: OutputMatch,
        source: ReadSource,
        lines: Option<usize>,
        timeout_ms: Option<u64>,
    },
    AgentStatus {
        id: String,
        status: AgentStatus,
        timeout_ms: Option<u64>,
    },
}

#[derive(Debug, PartialEq, Eq)]
struct PaneError {
    code: &'static str,
    message: String,
    candidates: Vec<AmbiguousCandidate>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct AmbiguousCandidate {
    id: String,
    label: String,
    session_label: String,
}

impl PaneError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            candidates: Vec::new(),
        }
    }

    fn ambiguous(message: impl Into<String>, candidates: Vec<AmbiguousCandidate>) -> Self {
        Self {
            code: "pane_ambiguous",
            message: message.into(),
            candidates,
        }
    }

    fn to_json_value(&self, command: &str) -> Value {
        let mut error = json!({
            "code": self.code,
            "message": self.message,
        });
        let mut body = json!({
            "result": "failed",
            "command": command,
            "code": self.code,
            "message": self.message,
        });
        if !self.candidates.is_empty() {
            let list = json!(self.candidates);
            error["candidates"] = list.clone();
            body["candidates"] = list;
        }
        body["error"] = error;
        body
    }
}

#[derive(Clone, Debug, serde::Serialize)]
struct PaneInfo {
    id: String,
    pane_id: String,
    short_id: String,
    workspace_id: String,
    session_id: String,
    tab_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    window_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    focused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    foreground_cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    agent_status: AgentStatus,
}

#[derive(Debug, Deserialize)]
struct RexSessionsResponse {
    #[serde(default)]
    sessions: Option<Vec<RexSession>>,
}

#[derive(Clone, Debug, Deserialize)]
struct RexSession {
    session_id: String,
    #[serde(default)]
    label: String,
}

#[derive(Debug, Deserialize)]
struct RexBlocksResponse {
    #[serde(default)]
    blocks: Option<Vec<RexBlock>>,
}

#[derive(Clone, Debug, Deserialize)]
struct RexBlock {
    block_id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    window_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RexWindowsResponse {
    #[serde(default)]
    active_window_id: Option<String>,
    #[serde(default)]
    windows: Option<Vec<RexWindow>>,
}

#[derive(Clone, Debug, Deserialize)]
struct RexWindow {
    window_id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    focused_block_id: Option<String>,
}

#[derive(Clone, Debug)]
struct ResolvedBlock {
    session: RexSession,
    block: RexBlock,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProgramStatusSummary {
    agent: Option<String>,
    agent_status: AgentStatus,
    rex_state: Option<String>,
}

pub(super) fn run_pane(command: PaneCommand) -> Output {
    match command {
        PaneCommand::List { json, workspace } => {
            let cmd = "zynk pane list";
            match list_panes(workspace.as_deref()) {
                Ok(panes) => {
                    if json {
                        ok_json(json!({
                            "result": "ok",
                            "command": cmd,
                            "panes": panes,
                        }))
                    } else {
                        Output {
                            code: 0,
                            stdout: format_pane_table(&panes),
                            stderr: String::new(),
                        }
                    }
                }
                Err(error) => err_json(cmd, &error),
            }
        }
        PaneCommand::Get { id, json: _ } => {
            let cmd = "zynk pane get";
            match get_pane(&id) {
                Ok(pane) => ok_json(json!({
                    "result": "ok",
                    "command": cmd,
                    "pane": pane,
                })),
                Err(error) => err_json(cmd, &error),
            }
        }
        PaneCommand::Read {
            id,
            source,
            lines,
            format,
        } => {
            let cmd = "zynk pane read";
            match resolve_block(&id)
                .and_then(|resolved| capture_block(&resolved.block.block_id, source, lines, format))
            {
                Ok(text) => Output {
                    code: 0,
                    stdout: text,
                    stderr: String::new(),
                },
                Err(error) => Output {
                    code: 1,
                    stdout: String::new(),
                    stderr: format!("{}\n", error.to_json_value(cmd)),
                },
            }
        }
        PaneCommand::Run { id, command } => {
            let cmd = "zynk pane run";
            match resolve_block(&id).and_then(|resolved| {
                let block_id = resolved.block.block_id;
                rex_send(&block_id, &command)?;
                std::thread::sleep(RUN_ENTER_DELAY);
                rex_send_keys(&block_id, &["enter".to_owned()])?;
                Ok(block_id)
            }) {
                Ok(pane_id) => ok_json(json!({
                    "result": "ok",
                    "command": cmd,
                    "pane_id": pane_id,
                })),
                Err(error) => err_json(cmd, &error),
            }
        }
        PaneCommand::Split {
            id,
            direction,
            cwd,
            command,
            json,
        } => {
            let cmd = "zynk pane split";
            match resolve_block(&id).and_then(|resolved| {
                rex_split(
                    &resolved.block.block_id,
                    direction,
                    cwd.as_deref(),
                    &command,
                )
            }) {
                Ok(new_id) => {
                    if json {
                        ok_json(json!({
                            "result": "ok",
                            "command": cmd,
                            "pane_id": new_id,
                            "id": new_id,
                            "short_id": short_id(&new_id),
                        }))
                    } else {
                        Output {
                            code: 0,
                            stdout: format!("{new_id}\n"),
                            stderr: String::new(),
                        }
                    }
                }
                Err(error) => err_json(cmd, &error),
            }
        }
        PaneCommand::SendText { id, text } => {
            let cmd = "zynk pane send-text";
            match resolve_block(&id).and_then(|resolved| {
                let block_id = resolved.block.block_id;
                rex_send(&block_id, &text)?;
                Ok(block_id)
            }) {
                Ok(pane_id) => ok_json(json!({
                    "result": "ok",
                    "command": cmd,
                    "pane_id": pane_id,
                })),
                Err(error) => err_json(cmd, &error),
            }
        }
        PaneCommand::SendKeys { id, keys } => {
            let cmd = "zynk pane send-keys";
            match normalize_and_validate_keys(&keys).and_then(|normalized| {
                let resolved = resolve_block(&id)?;
                let block_id = resolved.block.block_id;
                rex_send_keys(&block_id, &normalized)?;
                Ok(block_id)
            }) {
                Ok(pane_id) => ok_json(json!({
                    "result": "ok",
                    "command": cmd,
                    "pane_id": pane_id,
                })),
                Err(error) => err_json(cmd, &error),
            }
        }
        PaneCommand::Close { id } => {
            let cmd = "zynk pane close";
            match resolve_block(&id).and_then(|resolved| {
                let block_id = resolved.block.block_id;
                rex_close(&block_id)?;
                Ok(block_id)
            }) {
                Ok(pane_id) => ok_json(json!({
                    "result": "ok",
                    "command": cmd,
                    "pane_id": pane_id,
                })),
                Err(error) => err_json(cmd, &error),
            }
        }
    }
}

pub(super) fn run_wait(command: WaitCommand) -> Output {
    match command {
        WaitCommand::Output {
            id,
            matcher,
            source,
            lines,
            timeout_ms,
        } => {
            let cmd = "zynk wait output";
            match wait_for_output(&id, &matcher, source, lines, timeout_ms) {
                Ok((pane_id, matched_line)) => ok_json(json!({
                    "result": "ok",
                    "command": cmd,
                    "pane_id": pane_id,
                    "source": source.as_str(),
                    "matched_line": matched_line,
                })),
                Err(error) => err_json(cmd, &error),
            }
        }
        WaitCommand::AgentStatus {
            id,
            status,
            timeout_ms,
        } => {
            let cmd = "zynk wait agent-status";
            match wait_for_agent_status(&id, status, timeout_ms) {
                Ok((pane_id, summary)) => {
                    let mut body = json!({
                        "result": "ok",
                        "command": cmd,
                        "pane_id": pane_id,
                        "agent_status": summary.agent_status.as_str(),
                    });
                    if let Some(agent) = summary.agent {
                        body["agent"] = agent.into();
                    }
                    if let Some(rex_state) = summary.rex_state {
                        body["rex_state"] = rex_state.into();
                    }
                    ok_json(body)
                }
                Err(error) => err_json(cmd, &error),
            }
        }
    }
}

fn ok_json(value: Value) -> Output {
    Output {
        code: 0,
        stdout: format!("{value}\n"),
        stderr: String::new(),
    }
}

fn err_json(command: &str, error: &PaneError) -> Output {
    Output {
        code: 1,
        stdout: format!("{}\n", error.to_json_value(command)),
        stderr: String::new(),
    }
}

fn rex_raw(args: &[&str]) -> Result<Vec<u8>, PaneError> {
    let output = Command::new("rex").args(args).output().map_err(|error| {
        PaneError::new(
            "rex_unavailable",
            format!("failed to invoke `rex`: {error}"),
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("rex {} exited with {}", args.join(" "), output.status)
        };
        return Err(PaneError::new("rex_failed", detail));
    }
    Ok(output.stdout)
}

fn rex_json(args: &[&str]) -> Result<Value, PaneError> {
    let bytes = rex_raw(args)?;
    serde_json::from_slice(&bytes).map_err(|error| {
        PaneError::new(
            "rex_invalid_json",
            format!("invalid JSON from `rex {}`: {error}", args.join(" ")),
        )
    })
}

fn rex_sessions() -> Result<Vec<RexSession>, PaneError> {
    let value = rex_json(&["ls", "--json"])?;
    let parsed: RexSessionsResponse = serde_json::from_value(value).map_err(|error| {
        PaneError::new(
            "rex_invalid_json",
            format!("unexpected `rex ls --json` shape: {error}"),
        )
    })?;
    Ok(parsed.sessions.unwrap_or_default())
}

fn rex_blocks_for_session(session_id: &str) -> Result<Vec<RexBlock>, PaneError> {
    let value = rex_json(&["block", "ls", "-s", session_id, "--json"])?;
    let parsed: RexBlocksResponse = serde_json::from_value(value).map_err(|error| {
        PaneError::new(
            "rex_invalid_json",
            format!("unexpected `rex block ls --json` shape: {error}"),
        )
    })?;
    Ok(parsed.blocks.unwrap_or_default())
}

fn rex_windows_for_session(session_id: &str) -> Result<RexWindowsResponse, PaneError> {
    let value = rex_json(&["window", "ls", "-s", session_id, "--json"])?;
    serde_json::from_value(value).map_err(|error| {
        PaneError::new(
            "rex_invalid_json",
            format!("unexpected `rex window ls --json` shape: {error}"),
        )
    })
}

fn rex_block_call(block_id: &str, method: &str) -> Result<Value, PaneError> {
    rex_json(&[
        "block", "call", "-s", block_id, "-b", block_id, method, "{}",
    ])
}

fn rex_send(block_id: &str, text: &str) -> Result<(), PaneError> {
    rex_raw(&["send", "-s", block_id, "-b", block_id, "--", text]).map(|_| ())
}

fn rex_send_keys(block_id: &str, keys: &[String]) -> Result<(), PaneError> {
    let mut args = vec!["send-key", "-s", block_id, "-b", block_id, "--"];
    for key in keys {
        args.push(key.as_str());
    }
    rex_raw(&args).map(|_| ())
}

fn normalize_and_validate_keys(keys: &[String]) -> Result<Vec<String>, PaneError> {
    let mut out = Vec::with_capacity(keys.len());
    for raw in keys {
        let trimmed = raw.trim();
        let normalized = match trimmed {
            "C-c" | "c-c" => "ctrl+c",
            "+" => "+",
            other => other,
        };
        if !is_valid_rex_key(normalized) {
            return Err(PaneError::new(
                "invalid_key",
                format!("unknown key '{raw}'"),
            ));
        }
        out.push(normalized.to_owned());
    }
    Ok(out)
}

fn is_valid_rex_key(key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    if key == "+" {
        return true;
    }
    let (modifiers, key_part) = if let Some(prefix) = key.strip_suffix("++") {
        (prefix.split('+').collect::<Vec<_>>(), "+")
    } else {
        let mut parts: Vec<&str> = key.split('+').collect();
        let Some(last) = parts.pop() else {
            return false;
        };
        (parts, last)
    };
    if modifiers.iter().any(|m| !is_valid_rex_modifier(m)) {
        return false;
    }
    is_valid_rex_key_token(key_part)
}

fn is_valid_rex_modifier(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "ctrl"
            | "control"
            | "alt"
            | "opt"
            | "option"
            | "shift"
            | "super"
            | "cmd"
            | "command"
            | "meta"
            | "win"
    )
}

fn is_valid_rex_key_token(token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    if let Some(inner) = token.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_alphanumeric());
    }
    let mut chars = token.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return !ch.is_control();
    }
    let lower = token.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "enter"
            | "esc"
            | "escape"
            | "tab"
            | "backspace"
            | "delete"
            | "space"
            | "up"
            | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "page_up"
            | "page_down"
            | "insert"
            | "plus"
    ) {
        return true;
    }
    if let Some(digits) = lower.strip_prefix('f') {
        if let Ok(n) = digits.parse::<u8>() {
            return (1..=35).contains(&n);
        }
    }
    false
}

fn rex_close(block_id: &str) -> Result<(), PaneError> {
    rex_raw(&["block", "close", "-s", block_id, block_id]).map(|_| ())
}

fn rex_split(
    block_id: &str,
    direction: SplitDirection,
    cwd: Option<&str>,
    command: &[String],
) -> Result<String, PaneError> {
    let mut args = vec![
        "split",
        "-s",
        block_id,
        "-b",
        block_id,
        "--split",
        direction.rex_split_arg(),
    ];
    if let Some(dir) = cwd {
        args.push("--cwd");
        args.push(dir);
    }
    args.push("--json");
    if !command.is_empty() {
        args.push("--");
        for arg in command {
            args.push(arg.as_str());
        }
    }
    let value = rex_json(&args)?;
    let new_id = value
        .pointer("/block_ids/0")
        .and_then(Value::as_str)
        .or_else(|| value.get("block_id").and_then(Value::as_str))
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            PaneError::new(
                "rex_invalid_json",
                "`rex split --json` did not return a new block id",
            )
        })?;
    Ok(new_id.to_owned())
}

fn list_all_blocks(workspace_filter: Option<&str>) -> Result<Vec<ResolvedBlock>, PaneError> {
    let sessions = rex_sessions()?;
    let mut all = Vec::new();
    for session in sessions {
        if let Some(filter) = workspace_filter {
            if session.session_id != filter && session.label != filter {
                continue;
            }
        }
        let blocks = rex_blocks_for_session(&session.session_id)?;
        for block in blocks {
            all.push(ResolvedBlock {
                session: session.clone(),
                block,
            });
        }
    }
    Ok(all)
}

pub(super) fn is_v3_pane_id(raw: &str) -> bool {
    let trimmed = raw.strip_prefix("pane:").unwrap_or(raw);
    let parts: Vec<&str> = trimmed.split(':').collect();
    let prefixed_digits = |part: &str, prefix: u8| {
        let bytes = part.as_bytes();
        bytes.len() >= 2
            && bytes[0].eq_ignore_ascii_case(&prefix)
            && bytes[1..].iter().all(u8::is_ascii_digit)
    };
    match parts.as_slice() {
        [w, p] => prefixed_digits(w, b'w') && prefixed_digits(p, b'p'),
        [w, t, p] => {
            prefixed_digits(w, b'w') && prefixed_digits(t, b't') && prefixed_digits(p, b'p')
        }
        _ => false,
    }
}

fn block_matches_selector(entry: &ResolvedBlock, target: &str) -> bool {
    let uuid = entry
        .block
        .block_id
        .strip_prefix("block:")
        .unwrap_or(&entry.block.block_id);
    let is_full_id = entry.block.block_id == target || uuid.eq_ignore_ascii_case(target);
    let is_label = !entry.block.label.is_empty() && entry.block.label == target;
    let is_short_suffix = target.len() >= 6
        && target.bytes().all(|b| b.is_ascii_hexdigit())
        && uuid
            .get(uuid.len().saturating_sub(target.len())..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(target));
    is_full_id || is_label || is_short_suffix
}

fn select_block(blocks: Vec<ResolvedBlock>, target: &str) -> Result<ResolvedBlock, PaneError> {
    if target.is_empty() {
        return Err(PaneError::new("invalid_pane_id", "pane id cannot be empty"));
    }
    if is_v3_pane_id(target) {
        return Err(PaneError::new(
            "v3_pane_id_unsupported",
            format!(
                "v3 pane ids no longer exist; use `zynk pane list` for Rex block ids or labels (got '{target}')"
            ),
        ));
    }
    let matches: Vec<ResolvedBlock> = blocks
        .into_iter()
        .filter(|entry| block_matches_selector(entry, target))
        .collect();
    match matches.len() {
        0 => Err(PaneError::new(
            "pane_not_found",
            format!("pane '{target}' not found; use `zynk pane list` for Rex block ids or labels"),
        )),
        1 => match matches.into_iter().next() {
            Some(entry) => Ok(entry),
            None => Err(PaneError::new("pane_not_found", "pane not found")),
        },
        _ => {
            let candidates: Vec<AmbiguousCandidate> = matches
                .iter()
                .map(|entry| AmbiguousCandidate {
                    id: entry.block.block_id.clone(),
                    label: entry.block.label.clone(),
                    session_label: if entry.session.label.is_empty() {
                        entry.session.session_id.clone()
                    } else {
                        entry.session.label.clone()
                    },
                })
                .collect();
            let summary = candidates
                .iter()
                .map(|c| {
                    format!(
                        "{{id: {}, label: {}, session: {}}}",
                        c.id,
                        if c.label.is_empty() { "-" } else { &c.label },
                        c.session_label
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(PaneError::ambiguous(
                format!("pane selector '{target}' is ambiguous; candidates: {summary}"),
                candidates,
            ))
        }
    }
}

fn resolve_block(target: &str) -> Result<ResolvedBlock, PaneError> {
    if target.is_empty() || is_v3_pane_id(target) {
        return select_block(Vec::new(), target);
    }
    let blocks = list_all_blocks(None)?;
    select_block(blocks, target)
}

fn short_id(block_id: &str) -> String {
    let raw = block_id.strip_prefix("block:").unwrap_or(block_id);
    if raw.len() >= 6 {
        raw[raw.len() - 6..].to_owned()
    } else {
        raw.to_owned()
    }
}

fn build_pane_info(resolved: &ResolvedBlock, windows: Option<&RexWindowsResponse>) -> PaneInfo {
    let block_id = &resolved.block.block_id;
    let workspace_id = if resolved.session.label.is_empty() {
        resolved.session.session_id.clone()
    } else {
        resolved.session.label.clone()
    };

    let (tab_id, focused) = match (&resolved.block.window_id, windows) {
        (Some(window_id), Some(win_resp)) => {
            let matched = win_resp
                .windows
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .find(|w| w.window_id == *window_id);
            let tab = matched
                .filter(|w| !w.label.is_empty())
                .map(|w| w.label.clone())
                .unwrap_or_else(|| window_id.clone());
            let is_active_window = win_resp.active_window_id.as_deref() == Some(window_id.as_str());
            let is_focused_block =
                matched.and_then(|w| w.focused_block_id.as_deref()) == Some(block_id.as_str());
            (tab, is_active_window && is_focused_block)
        }
        (Some(window_id), None) => (window_id.clone(), false),
        (None, _) => (String::new(), false),
    };

    let (cwd, foreground_cwd) = match rex_block_call(block_id, "process") {
        Ok(process) => extract_cwds(&process),
        Err(_) => (None, None),
    };

    let status = match rex_block_call(block_id, "program_status") {
        Ok(value) => summarize_program_status(&value),
        Err(_) => ProgramStatusSummary {
            agent: None,
            agent_status: AgentStatus::Unknown,
            rex_state: None,
        },
    };

    let label = (!resolved.block.label.is_empty()).then(|| resolved.block.label.clone());

    PaneInfo {
        id: block_id.clone(),
        pane_id: block_id.clone(),
        short_id: short_id(block_id),
        workspace_id,
        session_id: resolved.session.session_id.clone(),
        tab_id,
        window_id: resolved.block.window_id.clone(),
        label,
        focused,
        cwd,
        foreground_cwd,
        agent: status.agent,
        agent_status: status.agent_status,
    }
}

fn list_panes(workspace_filter: Option<&str>) -> Result<Vec<PaneInfo>, PaneError> {
    let resolved_blocks = list_all_blocks(workspace_filter)?;
    let mut windows_by_session: HashMap<String, Option<RexWindowsResponse>> = HashMap::new();
    let mut panes = Vec::with_capacity(resolved_blocks.len());
    for entry in &resolved_blocks {
        let windows = windows_by_session
            .entry(entry.session.session_id.clone())
            .or_insert_with(|| rex_windows_for_session(&entry.session.session_id).ok());
        panes.push(build_pane_info(entry, windows.as_ref()));
    }
    Ok(panes)
}

fn get_pane(target: &str) -> Result<PaneInfo, PaneError> {
    let resolved = resolve_block(target)?;
    let windows = rex_windows_for_session(&resolved.session.session_id).ok();
    Ok(build_pane_info(&resolved, windows.as_ref()))
}

fn extract_cwds(process: &Value) -> (Option<String>, Option<String>) {
    let child = process
        .pointer("/child/cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let foreground = process
        .pointer("/foreground/cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let cwd = child.or_else(|| foreground.clone());
    (cwd, foreground)
}

fn map_agent_app(app: &str) -> Option<&'static str> {
    match app {
        "claude-code" | "claude" => Some("claude"),
        "codex" => Some("codex"),
        "pi" => Some("pi"),
        "antigravity" => Some("agy"),
        _ => None,
    }
}

/// Maps Rex `program_status` state strings to the v3 `agent_status` vocabulary.
///
/// Mapping:
/// - `"idle"` -> `idle`
/// - `"working"` -> `working`
/// - `"blocked"` -> `blocked`
/// - `"done"` -> `done`
/// - `"error"` -> `done` (terminal failure; v3 has no `error` variant)
/// - missing / empty / unknown -> `unknown`
fn map_rex_state(state: &str) -> AgentStatus {
    match state {
        "idle" => AgentStatus::Idle,
        "working" => AgentStatus::Working,
        "blocked" => AgentStatus::Blocked,
        "done" | "error" => AgentStatus::Done,
        _ => AgentStatus::Unknown,
    }
}

fn summarize_program_status(value: &Value) -> ProgramStatusSummary {
    let records = value
        .get("records")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if records.is_empty() {
        return ProgramStatusSummary {
            agent: None,
            agent_status: AgentStatus::Unknown,
            rex_state: None,
        };
    }

    // Blocked on any record takes precedence so waiters/callers notice dialogs.
    // Otherwise prefer the root record (no `id`), falling back to the first record.
    let selected = records
        .iter()
        .find(|record| record.get("state").and_then(Value::as_str) == Some("blocked"))
        .or_else(|| {
            records.iter().find(|record| {
                record
                    .get("id")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            })
        })
        .unwrap_or(&records[0]);

    let record_agent = |record: &Value| {
        record
            .get("effective_app")
            .or_else(|| record.get("app"))
            .and_then(Value::as_str)
            .and_then(map_agent_app)
            .map(str::to_owned)
    };
    let agent = record_agent(selected).or_else(|| records.iter().find_map(record_agent));
    let rex_state = selected
        .get("state")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let agent_status = rex_state
        .as_deref()
        .map(map_rex_state)
        .unwrap_or(AgentStatus::Unknown);

    ProgramStatusSummary {
        agent,
        agent_status,
        rex_state,
    }
}

fn format_pane_table(panes: &[PaneInfo]) -> String {
    if panes.is_empty() {
        return "No panes.\n".to_owned();
    }
    let headers = [
        "SHORT",
        "WORKSPACE",
        "TAB",
        "LABEL",
        "AGENT",
        "STATUS",
        "CWD",
        "ID",
    ];
    let rows: Vec<[String; 8]> = panes
        .iter()
        .map(|p| {
            let cwd = p
                .foreground_cwd
                .as_deref()
                .or(p.cwd.as_deref())
                .unwrap_or("-");
            [
                escape_metadata(&p.short_id),
                escape_metadata(&p.workspace_id),
                if p.tab_id.is_empty() {
                    "-".to_owned()
                } else {
                    escape_metadata(&p.tab_id)
                },
                p.label
                    .as_deref()
                    .map(escape_metadata)
                    .unwrap_or_else(|| "-".to_owned()),
                p.agent
                    .as_deref()
                    .map(escape_metadata)
                    .unwrap_or_else(|| "-".to_owned()),
                p.agent_status.as_str().to_owned(),
                escape_metadata(cwd),
                escape_metadata(&p.id),
            ]
        })
        .collect();

    let mut widths = [0usize; 8];
    for (idx, header) in headers.iter().enumerate() {
        widths[idx] = header.len();
    }
    for row in &rows {
        for (idx, cell) in row.iter().enumerate() {
            widths[idx] = widths[idx].max(cell.len());
        }
    }

    let mut out = String::new();
    for (idx, header) in headers.iter().enumerate() {
        if idx > 0 {
            out.push_str("  ");
        }
        if idx + 1 < headers.len() {
            out.push_str(&format!("{header:<width$}", width = widths[idx]));
        } else {
            out.push_str(header);
        }
    }
    out.push('\n');
    for row in &rows {
        for (idx, cell) in row.iter().enumerate() {
            if idx > 0 {
                out.push_str("  ");
            }
            if idx + 1 < row.len() {
                out.push_str(&format!("{cell:<width$}", width = widths[idx]));
            } else {
                out.push_str(cell);
            }
        }
        out.push('\n');
    }
    out
}

fn capture_block(
    block_id: &str,
    source: ReadSource,
    lines: Option<usize>,
    format: ReadFormat,
) -> Result<String, PaneError> {
    let mut args = vec![
        "capture",
        "-s",
        block_id,
        "-b",
        block_id,
        "--format",
        format.rex_format(),
    ];
    if source == ReadSource::RecentUnwrapped {
        args.push("--unwrap");
    }
    let bytes = rex_raw(&args)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();

    if matches!(source, ReadSource::Visible | ReadSource::Detection) {
        if let Ok(size) = rex_block_call(block_id, "size") {
            if let Some(rows) = size
                .get("rows")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n > 0)
            {
                text = tail_lines(&text, rows);
            }
        }
    }

    if let Some(limit) = lines {
        text = tail_lines(&text, limit);
    }

    Ok(text)
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    if max_lines == 0 || text.is_empty() {
        return String::new();
    }
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(max_lines);
    let mut out = all[start..].join("\n");
    if !out.is_empty() && text.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn wait_for_output(
    target: &str,
    matcher: &OutputMatch,
    source: ReadSource,
    lines: Option<usize>,
    timeout_ms: Option<u64>,
) -> Result<(String, String), PaneError> {
    let compiled = match matcher {
        OutputMatch::Substring(_) => None,
        OutputMatch::Regex(pattern) => Some(PosixRegex::compile(pattern)?),
    };
    let block_id = resolve_block(target)?.block.block_id;
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));

    loop {
        let text = capture_block(&block_id, source, lines, ReadFormat::Text)?;
        let matched = match (matcher, &compiled) {
            (OutputMatch::Substring(needle), _) => text
                .lines()
                .find(|line| line.contains(needle.as_str()))
                .map(str::to_owned),
            (OutputMatch::Regex(_), Some(regex)) => text
                .lines()
                .find(|line| regex.is_match(line))
                .map(str::to_owned),
            (OutputMatch::Regex(_), None) => None,
        };
        if let Some(line) = matched {
            return Ok((block_id, line));
        }
        if let Some(limit) = deadline {
            let now = Instant::now();
            if now >= limit {
                return Err(PaneError::new(
                    "timeout",
                    "timed out waiting for output match",
                ));
            }
            std::thread::sleep(WAIT_POLL_INTERVAL.min(limit - now));
        } else {
            std::thread::sleep(WAIT_POLL_INTERVAL);
        }
    }
}

fn wait_for_agent_status(
    target: &str,
    desired: AgentStatus,
    timeout_ms: Option<u64>,
) -> Result<(String, ProgramStatusSummary), PaneError> {
    let block_id = resolve_block(target)?.block.block_id;
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));

    loop {
        let raw = rex_block_call(&block_id, "program_status")?;
        let summary = summarize_program_status(&raw);
        if summary.agent_status == desired {
            return Ok((block_id, summary));
        }
        if let Some(limit) = deadline {
            let now = Instant::now();
            if now >= limit {
                return Err(PaneError::new(
                    "timeout",
                    format!(
                        "timed out waiting for agent status '{}' (last observed: '{}')",
                        desired.as_str(),
                        summary.agent_status.as_str()
                    ),
                ));
            }
            std::thread::sleep(WAIT_POLL_INTERVAL.min(limit - now));
        } else {
            std::thread::sleep(WAIT_POLL_INTERVAL);
        }
    }
}

struct PosixRegex {
    inner: libc::regex_t,
}

impl PosixRegex {
    fn compile(pattern: &str) -> Result<Self, PaneError> {
        let translated = translate_ere_shorthands(pattern);
        let c_pattern = CString::new(translated)
            .map_err(|_| PaneError::new("invalid_regex", "regex pattern contains a NUL byte"))?;
        let mut inner = std::mem::MaybeUninit::<libc::regex_t>::zeroed();
        let rc = unsafe {
            libc::regcomp(
                inner.as_mut_ptr(),
                c_pattern.as_ptr(),
                libc::REG_EXTENDED | libc::REG_NOSUB,
            )
        };
        if rc != 0 {
            let mut buf = [0u8; 256];
            unsafe {
                libc::regerror(
                    rc,
                    inner.as_ptr(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                );
            }
            let msg = CStr::from_bytes_until_nul(&buf)
                .ok()
                .and_then(|s| s.to_str().ok())
                .unwrap_or("invalid regular expression")
                .to_owned();
            return Err(PaneError::new("invalid_regex", msg));
        }
        Ok(Self {
            inner: unsafe { inner.assume_init() },
        })
    }

    fn is_match(&self, text: &str) -> bool {
        let owned;
        let c_text = match CString::new(text) {
            Ok(c) => c,
            Err(_) => {
                owned = text.replace('\0', " ");
                match CString::new(owned) {
                    Ok(c) => c,
                    Err(_) => return false,
                }
            }
        };
        unsafe { libc::regexec(&self.inner, c_text.as_ptr(), 0, std::ptr::null_mut(), 0) == 0 }
    }
}

impl Drop for PosixRegex {
    fn drop(&mut self) {
        unsafe {
            libc::regfree(&mut self.inner);
        }
    }
}

/// Expands common `\d`, `\w`, and `\s` shorthands outside `[...]` character
/// classes so POSIX ERE behaves consistently on both Linux and macOS.
fn translate_ere_shorthands(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    let mut in_bracket = false;
    while let Some(ch) = chars.next() {
        if !in_bracket && ch == '\\' {
            match chars.peek().copied() {
                Some('d') => {
                    chars.next();
                    out.push_str("[0-9]");
                }
                Some('w') => {
                    chars.next();
                    out.push_str("[[:alnum:]_]");
                }
                Some('s') => {
                    chars.next();
                    out.push_str("[[:space:]]");
                }
                Some(next) => {
                    chars.next();
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            }
        } else {
            if ch == '[' && !in_bracket {
                in_bracket = true;
            } else if ch == ']' && in_bracket {
                in_bracket = false;
            }
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v3_pane_id_detection_matches_v3_and_ignores_rex_ids() {
        for id in ["w4:p10", "w1:p1", "W2:P3", "w1:t2:p3", "pane:w4:p10"] {
            assert!(is_v3_pane_id(id), "{id}");
        }
        for id in [
            "301fae",
            "block:01a27a24-f2b7-7010-a98c-f23916301fae",
            "abcdef",
            "w1",
            "p10",
            "w1:p",
        ] {
            assert!(!is_v3_pane_id(id), "{id}");
        }
    }

    #[test]
    fn program_status_mapping_prefers_blocked_then_root_and_maps_error_to_done() {
        let root_done_child_working = json!({
            "records": [
                {"state": "done", "app": "claude-code", "effective_app": "claude-code"},
                {"id": "bg", "state": "working", "app": "claude-code", "effective_app": "claude-code"}
            ]
        });
        assert_eq!(
            summarize_program_status(&root_done_child_working),
            ProgramStatusSummary {
                agent: Some("claude".into()),
                agent_status: AgentStatus::Done,
                rex_state: Some("done".into()),
            }
        );

        let child_blocked = json!({
            "records": [
                {"state": "idle", "app": "antigravity"},
                {"id": "perm", "state": "blocked", "effective_app": "antigravity"}
            ]
        });
        assert_eq!(
            summarize_program_status(&child_blocked),
            ProgramStatusSummary {
                agent: Some("agy".into()),
                agent_status: AgentStatus::Blocked,
                rex_state: Some("blocked".into()),
            }
        );

        let rex_error = json!({
            "records": [{"state": "error", "app": "codex"}]
        });
        assert_eq!(
            summarize_program_status(&rex_error).agent_status,
            AgentStatus::Done
        );

        let unknown_app = json!({
            "records": [{"state": "working", "app": "cargo"}]
        });
        let summary = summarize_program_status(&unknown_app);
        assert_eq!(summary.agent, None);
        assert_eq!(summary.agent_status, AgentStatus::Working);

        let empty = json!({"records": []});
        assert_eq!(
            summarize_program_status(&empty),
            ProgramStatusSummary {
                agent: None,
                agent_status: AgentStatus::Unknown,
                rex_state: None,
            }
        );
    }

    #[test]
    fn posix_regex_supports_ere_and_shorthands_and_rejects_invalid_patterns() {
        let re = PosixRegex::compile(r"token-\d+").unwrap();
        assert!(re.is_match("ready: token-42"));
        assert!(!re.is_match("ready: token-abc"));

        let alt = PosixRegex::compile(r"^(ok|done):\s+\w+$").unwrap();
        assert!(alt.is_match("done: step_1"));
        assert!(!alt.is_match("fail: step_1"));

        assert_eq!(
            PosixRegex::compile("[unclosed").err().unwrap().code,
            "invalid_regex"
        );
    }

    #[test]
    fn tail_lines_preserves_trailing_newline_and_handles_zero() {
        assert_eq!(tail_lines("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(tail_lines("a\nb\nc", 2), "b\nc");
        assert_eq!(tail_lines("a\nb\n", 10), "a\nb\n");
        assert_eq!(tail_lines("a\nb\n", 0), "");
        assert_eq!(tail_lines("", 5), "");
    }

    #[test]
    fn target_selector_rule_handles_ids_labels_suffixes_ambiguity_and_sessions() {
        let mk =
            |session_id: &str, session_label: &str, block_id: &str, label: &str| ResolvedBlock {
                session: RexSession {
                    session_id: session_id.into(),
                    label: session_label.into(),
                },
                block: RexBlock {
                    block_id: block_id.into(),
                    label: label.into(),
                    window_id: None,
                },
            };
        let blocks = vec![
            mk(
                "session:s1",
                "alpha",
                "block:01a27a24-f2b7-7010-a98c-f23916301fae",
                "sysadmin",
            ),
            mk(
                "session:s2",
                "beta",
                "block:01a27a25-5f0e-7e51-8c95-1a333297a588",
                "97a588",
            ),
            mk(
                "session:s2",
                "beta",
                "block:01a27a25-5f0e-7e51-8c95-1a3332aa1111",
                "301fae",
            ),
            mk(
                "session:s1",
                "alpha",
                "block:01a27a25-5f0e-7e51-8c95-1a3332bb2222",
                "shell",
            ),
            mk(
                "session:s2",
                "beta",
                "block:01a27a25-5f0e-7e51-8c95-1a3332cc3333",
                "shell",
            ),
        ];

        assert_eq!(
            select_block(blocks.clone(), "block:01a27a24-f2b7-7010-a98c-f23916301fae")
                .unwrap()
                .block
                .block_id,
            "block:01a27a24-f2b7-7010-a98c-f23916301fae"
        );
        assert_eq!(
            select_block(blocks.clone(), "01A27A24-F2B7-7010-A98C-F23916301FAE")
                .unwrap()
                .block
                .block_id,
            "block:01a27a24-f2b7-7010-a98c-f23916301fae"
        );
        assert_eq!(
            select_block(blocks.clone(), "sysadmin")
                .unwrap()
                .block
                .block_id,
            "block:01a27a24-f2b7-7010-a98c-f23916301fae"
        );
        assert_eq!(
            select_block(blocks.clone(), "97A588")
                .unwrap()
                .block
                .block_id,
            "block:01a27a25-5f0e-7e51-8c95-1a333297a588"
        );
        assert_eq!(
            select_block(blocks.clone(), "7a588").unwrap_err().code,
            "pane_not_found"
        );
        assert_eq!(
            select_block(blocks.clone(), "alpha").unwrap_err().code,
            "pane_not_found"
        );
        let cross = select_block(blocks.clone(), "301fae").unwrap_err();
        assert_eq!(cross.code, "pane_ambiguous");
        assert_eq!(cross.candidates.len(), 2);
        assert_eq!(cross.candidates[0].session_label, "alpha");
        assert_eq!(cross.candidates[1].label, "301fae");
        assert_eq!(cross.candidates[1].session_label, "beta");

        let dup = select_block(blocks.clone(), "shell").unwrap_err();
        assert_eq!(dup.code, "pane_ambiguous");
        assert_eq!(dup.candidates.len(), 2);

        let v3 = select_block(blocks, "w4:p10").unwrap_err();
        assert_eq!(v3.code, "v3_pane_id_unsupported");
        assert!(v3.message.contains("v3 pane ids no longer exist"));
        assert!(v3.message.contains("Rex block ids or labels"));
    }

    #[test]
    fn send_keys_aliases_v3_keys_and_validates_all_keys_before_sending() {
        let to_vec = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            normalize_and_validate_keys(&to_vec(&[
                "C-c",
                "c-c",
                "+",
                "plus",
                "Enter",
                "Escape",
                "esc",
                "Down",
                "Tab",
                "backspace",
                "ctrl++",
                "shift+tab",
                "[Slash]",
                "f12",
                "a",
            ]))
            .unwrap(),
            to_vec(&[
                "ctrl+c",
                "ctrl+c",
                "+",
                "plus",
                "Enter",
                "Escape",
                "esc",
                "Down",
                "Tab",
                "backspace",
                "ctrl++",
                "shift+tab",
                "[Slash]",
                "f12",
                "a",
            ])
        );

        for bad in [
            "boguskey",
            "ctrl+bogus",
            "C-d",
            "return",
            "",
            "   ",
            "+a",
            "ctrl+",
            "[]",
            "[bad key]",
            "f0",
        ] {
            let err = normalize_and_validate_keys(&to_vec(&["enter", bad])).unwrap_err();
            assert_eq!(err.code, "invalid_key", "bad={bad:?}");
            assert!(
                err.message.contains(bad),
                "bad={bad:?}, msg={}",
                err.message
            );
        }
    }
}
