use crate::core::message::SendError;
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub(super) const VERSION: &str = "1.0.1";
pub(super) const API: u64 = 31;
const COMMIT: &str = "fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0";

pub(super) fn unavailable(why: &str) -> SendError {
    SendError {
        code: "backend_unavailable".into(),
        message: why.into(),
        context: None,
    }
}

pub(super) fn unsupported() -> SendError {
    SendError {
        code: "backend_unsupported".into(),
        message: "the installed Rex CLI/server does not match the pinned Rex 1.0.1 API31 build"
            .into(),
        context: None,
    }
}

pub(in crate::adapters) fn pin_cli_version(output: &[u8]) -> Result<(), SendError> {
    let version = std::str::from_utf8(output).map_err(|_| unsupported())?;
    let mut lines = version.lines();
    if lines.next() != Some("rex 1.0.1")
        || lines.next().and_then(|line| line.strip_prefix("commit: ")) != Some(COMMIT)
        || !lines.any(|line| line == "api: revision 31 (supports 0 to 31)")
    {
        return Err(unsupported());
    }
    Ok(())
}

pub(super) fn pin_server_version(value: &Value) -> Result<(), SendError> {
    if value.get("rex_version").and_then(Value::as_str) != Some(VERSION)
        || value.get("commit").and_then(Value::as_str) != Some(COMMIT)
        || value.get("dirty").and_then(Value::as_bool) != Some(false)
        || value.get("api_revision").and_then(Value::as_u64) != Some(API)
    {
        return Err(unsupported());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct Epoch {
    pub host_id: String,
    pub instance_id: String,
}

impl Epoch {
    pub(super) fn matches(&self, value: &Value) -> bool {
        value.get("host_id").and_then(Value::as_str) == Some(self.host_id.as_str())
            && value.get("instance_id").and_then(Value::as_str) == Some(self.instance_id.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Server {
    pub epoch: Epoch,
    pub pid: u32,
    pub socket: PathBuf,
    pub session_count: usize,
}

#[derive(Deserialize)]
struct Status {
    host_id: String,
    instance_id: String,
    pid: u32,
    session_count: usize,
    api_revision: u64,
    listeners: Vec<Listener>,
}

#[derive(Deserialize)]
struct Listener {
    endpoint: String,
    transport: String,
    admission: String,
    addresses: Vec<String>,
    #[serde(default)]
    primary: bool,
}

pub(in crate::adapters) fn server(
    status: &Value,
    whoami: &Value,
    uid: u32,
) -> Result<Server, SendError> {
    let error = || unavailable("Rex did not prove a current same-user local Unix server");
    let who = whoami.get("principal").ok_or_else(error)?;
    if who.get("kind").and_then(Value::as_str) != Some("peer")
        || who.get("transport").and_then(Value::as_str) != Some("unix")
        || who.get("uid").and_then(Value::as_u64) != Some(u64::from(uid))
        || uid == 0
    {
        return Err(error());
    }
    control_status(status)
}

pub(super) fn control_status(status: &Value) -> Result<Server, SendError> {
    let error =
        || unavailable("Rex did not report a unique primary peer-authenticated Unix listener");
    let status = Status::deserialize(status).map_err(|_| error())?;
    let [listener]: [Listener; 1] = status
        .listeners
        .into_iter()
        .filter(|l| l.primary)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| error())?;
    let [address]: [String; 1] = listener.addresses.try_into().map_err(|_| error())?;
    if status.api_revision != API
        || status.pid == 0
        || !id(&status.host_id)
        || !id(&status.instance_id)
        || listener.transport != "unix"
        || listener.admission != "peer_credentials"
        || !Path::new(&address).is_absolute()
        || !text(&address, 4096)
        || !unix_endpoint_matches(&listener.endpoint, &address)
    {
        return Err(error());
    }
    Ok(Server {
        epoch: Epoch {
            host_id: status.host_id,
            instance_id: status.instance_id,
        },
        pid: status.pid,
        socket: address.into(),
        session_count: status.session_count,
    })
}

fn unix_endpoint_matches(endpoint: &str, address: &str) -> bool {
    let Some(path) = endpoint.strip_prefix("unix://") else {
        return false;
    };
    // Rex's Unix URI encodes spaces in the Mac Application Support path.
    let mut encoded = path.bytes();
    for byte in address.bytes() {
        let decoded = match encoded.next() {
            Some(b'%') => {
                let Some(hi) = encoded.next().and_then(|v| char::from(v).to_digit(16)) else {
                    return false;
                };
                let Some(lo) = encoded.next().and_then(|v| char::from(v).to_digit(16)) else {
                    return false;
                };
                (hi * 16 + lo) as u8
            }
            Some(value) => value,
            None => return false,
        };
        if decoded != byte {
            return false;
        }
    }
    encoded.next().is_none()
}

pub(super) fn id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

pub(super) fn text(value: &str, max: usize) -> bool {
    value.len() <= max && !value.chars().any(char::is_control)
}

pub(in crate::adapters) fn paste_mode(value: &Value) -> Result<bool, SendError> {
    let missing =
        || unavailable("Rex did not report one unambiguous terminal bracketed-paste mode");
    let modes = value
        .get("modes")
        .and_then(Value::as_array)
        .filter(|entries| entries.len() <= 1024)
        .ok_or_else(missing)?;
    let mut selected = None;
    for mode in modes {
        let named = mode.get("name").and_then(Value::as_str) == Some("bracketed_paste");
        let numbered = mode.get("number").and_then(Value::as_u64) == Some(2004);
        if named || numbered {
            if !named || !numbered || mode.get("ansi").is_some_and(|flag| flag != false) {
                return Err(missing());
            }
            let enabled = mode
                .get("set")
                .and_then(Value::as_bool)
                .ok_or_else(missing)?;
            if selected.replace(enabled).is_some() {
                return Err(missing());
            }
        }
    }
    selected.ok_or_else(missing)
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::adapters) enum Event {
    Ignore,
    Catalog,
    Block(String),
}

pub(in crate::adapters) fn event(value: &Value) -> Result<Event, SendError> {
    let invalid = || unavailable("Rex event stream lost a complete record");
    match value
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?
    {
        "session_event" => {
            let e = value.pointer("/payload/event").ok_or_else(invalid)?;
            let kind = e.get("type").and_then(Value::as_str).ok_or_else(invalid)?;
            match kind {
                "block_event" => {
                    let p = e.get("payload").ok_or_else(invalid)?;
                    let creator = p
                        .get("creator_name")
                        .and_then(Value::as_str)
                        .ok_or_else(invalid)?;
                    let name = p.get("name").and_then(Value::as_str).ok_or_else(invalid)?;
                    if creator != super::catalog::TERMINAL
                        || !matches!(
                            name,
                            "child_exited"
                                | "process_changed"
                                | "program_status_changed"
                                | "program_status_removed"
                                | "program_resume_changed"
                        )
                    {
                        return Ok(Event::Ignore);
                    }
                    let block = p
                        .get("block_id")
                        .and_then(Value::as_str)
                        .filter(|v| v.starts_with("block:") && id(v))
                        .ok_or_else(invalid)?;
                    Ok(Event::Block(block.into()))
                }
                "block_created"
                | "block_closed"
                | "session_view_changed"
                | "creator_changed"
                | "event_dropped" => Ok(Event::Catalog),
                _ => Ok(Event::Ignore),
            }
        }
        "session_created" | "session_destroyed" | "keymap_changed" | "event_dropped" => {
            Ok(Event::Catalog)
        }
        // Scope and presentation changes (including the reader's own client
        // lifetime) cannot start another reconciliation.
        _ => Ok(Event::Ignore),
    }
}
