use crate::core::message::SendError;
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub(super) const API: u64 = 31;
#[cfg(test)]
pub(super) const VERSION: &str = "1.0.1";
pub(super) const SERVER_RANGE: &str = "Rex server API range does not include required revision 31";

pub(super) fn unavailable(why: &str) -> SendError {
    SendError {
        code: "backend_unavailable".into(),
        message: why.into(),
        context: None,
    }
}

pub(super) fn unsupported(why: &str) -> SendError {
    SendError {
        code: "backend_unsupported".into(),
        message: why.into(),
        context: None,
    }
}

pub(in crate::adapters) fn cli_version(output: &[u8]) -> Result<(), SendError> {
    let bad = || unsupported("Rex CLI version --json lacks integer field api_revision");
    let version: Value = serde_json::from_slice(output).map_err(|_| bad())?;
    let api = version["api_revision"].as_u64().ok_or_else(bad)?;
    if api < API {
        return Err(unsupported(
            "Rex CLI API revision is below required revision 31",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
pub(super) struct ApiRange {
    pub(super) api_revision: u64,
    #[serde(default)]
    pub(super) api_min_revision: u64,
}

impl ApiRange {
    pub(super) fn require_api31(self) -> Result<Self, SendError> {
        if self.api_min_revision <= API && self.api_revision >= API {
            Ok(self)
        } else {
            Err(unsupported(SERVER_RANGE))
        }
    }
}

pub(super) fn server_range(value: &Value, method: &'static str) -> Result<ApiRange, SendError> {
    let api_revision = value["api_revision"].as_u64().ok_or_else(|| {
        unsupported(&format!(
            "Rex method {method} lacks integer output field api_revision"
        ))
    })?;
    let api_min_revision = value.get("api_min_revision").map(|value| {
        value.as_u64().ok_or_else(|| {
            unsupported(&format!("Rex method {method} has incompatible output field api_min_revision; expected integer"))
        })
    }).transpose()?.unwrap_or_default();
    ApiRange {
        api_revision,
        api_min_revision,
    }
    .require_api31()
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
    server_range(status, "server.status")?;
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
    if status.pid == 0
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
