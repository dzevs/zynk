//! Bounded peer frame data. A correct frame is not carrier or caller proof.
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::time::Duration;
use tokio::time::Instant;

use super::{PeerMessage, PeerQuery};
use crate::core::{message::SendError, MAX_REPLY_BYTES, MAX_REQUEST_BYTES, TARGET_SLOT_LIMIT};

pub const APP: &str = "zynk.v4";
pub const PROTOCOL: &str = "zynk.v4.peer";
pub const REVISION: u32 = 1;
const FRAME_HEADER_BYTES: usize = 8;
pub const REQUEST_LIMIT: usize = MAX_REQUEST_BYTES - FRAME_HEADER_BYTES;
pub const REPLY_LIMIT: usize = MAX_REPLY_BYTES - FRAME_HEADER_BYTES;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub host_id: String,
    pub rex_instance_id: String,
    pub zynk_instance_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Holder,
    Attached,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CarrierIds {
    pub session: String,
    pub dial: String,
    pub listen: String,
    pub owner: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub from: Scope,
    pub to: Scope,
    pub role: Role,
    pub carrier: CarrierIds,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CheckedHello {
    pub peer: Scope,
    pub peer_rex_scope_verified: bool,
}

#[derive(Clone, Copy)]
pub struct ExpectedHello<'a> {
    pub local: &'a Scope,
    pub peer_instance: &'a str,
    pub independently_observed_rex: Option<(&'a str, &'a str)>,
    pub carrier: &'a CarrierIds,
    pub role: Role,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(
    tag = "method",
    content = "params",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Request {
    Hello(Hello),
    Resolve {
        selector: String,
    },
    Submit {
        remaining_ms: u32,
        fingerprint: String,
        copy: Box<PeerMessage>,
    },
    Query {
        key: PeerQuery,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(
    tag = "method",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Response {
    Hello(Hello),
    Resolved {
        key: crate::core::endpoint::EndpointKey,
        party: Box<crate::core::message::Party>,
    },
    Outcome(Receipt),
    NotRecorded {
        key: PeerQuery,
    },
    Refused(SendError),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub key: PeerQuery,
    pub result: serde_json::Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    First,
    Ready,
    Resolved,
    Finished,
}

impl Phase {
    pub fn advance(self, request: &Request) -> Result<Self, SendError> {
        match (self, request) {
            (Self::First, Request::Hello(_)) => Ok(Self::Ready),
            (Self::Ready, Request::Resolve { selector }) => {
                if selector.is_empty()
                    || selector.len() > 4096
                    || selector.chars().any(char::is_control)
                {
                    return Err(invalid("peer selector is outside its bounds"));
                }
                Ok(Self::Resolved)
            }
            (Self::Ready, Request::Query { .. })
            | (Self::Ready | Self::Resolved, Request::Submit { .. }) => Ok(Self::Finished),
            _ => Err(mismatch(
                "peer frame is not permitted in this exchange phase",
            )),
        }
    }
}

#[derive(Debug)]
pub enum PeerEffect {
    Submitted { at: String },
    Refused(SendError),
    Unknown,
}

/// Decoding this record is not an authority producer. A caller must bind it
/// to a verified Rex carrier and exchange before it can complete a ledger.
pub fn check_receipt(expected: &PeerQuery, receipt: Receipt) -> Result<PeerEffect, SendError> {
    use crate::core::peer_fields::{object_strings, valid_party_types, valid_submission_time};
    let value = receipt.result;
    let invalid_receipt = || invalid("peer outcome does not establish the recorded attempt");
    if &receipt.key != expected
        || expected.target_zynk_instance_id.is_none()
        || !valid_message_id(&expected.message_id)
        || crate::core::request_id::RequestId::parse(&expected.request_id).is_err()
        || !sha256(&expected.fingerprint)
        || !sha256(&expected.body_hash)
        || value["command"] != expected.command.as_str()
        || value["message_id"] != expected.message_id
        || value["request_id"] != expected.request_id
        || value["body_hash"] != expected.body_hash
        || value["from"]["host"] != expected.origin_backend_host_id
        || value["to"]["host"] != expected.target_host_id
        || !valid_party_types(&value["from"])
        || !valid_party_types(&value["to"])
        || value["target_resolution"] != "resolved"
        || !value["next"].as_str().is_some_and(|s| !s.trim().is_empty())
        || value.get("status_override").is_some_and(|status| {
            !object_strings(status, &["state", "kind", "msg"])
                || status["state"] != "blocked"
                || crate::core::frame::encode_json(
                    status,
                    crate::adapters::ProgramStatus::AUDIT_BYTES,
                )
                .is_err()
        })
    {
        return Err(invalid_receipt());
    }
    if value["result"] == "ok" {
        let at = value["submitted_at"]
            .as_str()
            .filter(|at| valid_submission_time(at))
            .ok_or_else(invalid_receipt)?;
        if value["delivery_status"] != "submitted"
            || value.get("error").is_some()
            || value["proof"]["proof_source"] != crate::adapters::InputProof::REX_SUBMISSION
        {
            return Err(invalid_receipt());
        }
        return Ok(PeerEffect::Submitted { at: at.to_owned() });
    }
    if value["result"] != "failed"
        || ["delivery_status", "proof", "submitted_at"]
            .iter()
            .any(|field| value.get(field).is_some())
    {
        return Err(invalid_receipt());
    }
    let error: SendError =
        serde_json::from_value(value["error"].clone()).map_err(|_| invalid_receipt())?;
    if error.code.is_empty()
        || error.code.len() > 64
        || error
            .code
            .bytes()
            .any(|b| !b.is_ascii_lowercase() && !b.is_ascii_digit() && b != b'_')
        || error.message.is_empty()
        || error.message.len() > 16 * 1024
    {
        return Err(invalid_receipt());
    }
    match (
        error.code.as_str(),
        error
            .context
            .as_ref()
            .and_then(|data| data["effect"].as_str()),
    ) {
        ("delivery_unknown", Some("unknown")) => Ok(PeerEffect::Unknown),
        ("delivery_unknown", _) => Err(invalid_receipt()),
        (_, Some("not_submitted")) => Ok(PeerEffect::Refused(error)),
        _ => Err(invalid_receipt()),
    }
}

pub fn check_copy_scope(
    copy: &PeerMessage,
    origin: &Scope,
    target: &Scope,
) -> Result<(), SendError> {
    if copy.origin_backend_host_id != origin.host_id
        || copy.origin_zynk_instance_id != origin.zynk_instance_id
        || copy.source.backend_host_id != origin.host_id
        || copy.source.backend_instance_id != origin.rex_instance_id
        || copy.target.backend_host_id != target.host_id
        || copy.target.backend_instance_id != target.rex_instance_id
        || copy.destination_zynk_instance_id.as_deref() != Some(&target.zynk_instance_id)
        || copy.source.backend != "rex"
        || copy.target.backend != "rex"
        || copy.source.validate().is_err()
        || copy.target.validate().is_err()
        || copy.target.validate_party(&copy.to).is_err()
        || crate::authority::validate_party(&copy.source, &copy.from).is_err()
        || !valid_message_id(&copy.message_id)
        || crate::core::request_id::RequestId::parse(&copy.request_id).is_err()
        || copy.body.is_empty()
        || crate::core::message::body_hash(&copy.body) != copy.body_hash
    {
        return Err(invalid(
            "peer copy fields differ from its frame scope, canonical identity or body hash",
        ));
    }
    Ok(())
}

pub fn check_submit(
    copy: &PeerMessage,
    fingerprint: &str,
    origin: &Scope,
    target: &Scope,
) -> Result<PeerQuery, SendError> {
    check_copy_scope(copy, origin, target)?;
    let key = copy
        .query()
        .map_err(|_| invalid("peer fingerprint unavailable"))?;
    if key.fingerprint != fingerprint {
        return Err(invalid("peer copy differs from its immutable fingerprint"));
    }
    Ok(key)
}

pub fn check_query(key: &PeerQuery, origin: &Scope, target: &Scope) -> Result<(), SendError> {
    if key.origin_backend_host_id != origin.host_id
        || key.origin_zynk_instance_id != origin.zynk_instance_id
        || key.target_host_id != target.host_id
        || key.target_zynk_instance_id.as_deref() != Some(&target.zynk_instance_id)
        || crate::core::request_id::RequestId::parse(&key.request_id).is_err()
        || !valid_message_id(&key.message_id)
        || !sha256(&key.fingerprint)
        || !sha256(&key.body_hash)
    {
        return Err(invalid(
            "peer query does not match the established store scope",
        ));
    }
    Ok(())
}

fn sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(lower_hex)
}

fn lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn valid_message_id(value: &str) -> bool {
    value
        .strip_prefix("msg_")
        .is_some_and(|id| id.len() == 16 && id.bytes().all(lower_hex))
}

#[derive(Deserialize)]
struct Header {
    app: String,
    protocol: String,
    revision: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    app: String,
    protocol: String,
    revision: u32,
    data: T,
}

fn mismatch(message: &'static str) -> SendError {
    SendError {
        code: "protocol_mismatch".into(),
        message: message.into(),
        context: None,
    }
}

fn invalid(message: &'static str) -> SendError {
    SendError {
        code: "peer_record_invalid".into(),
        message: message.into(),
        context: None,
    }
}

pub fn encode<T: Serialize>(data: &T, limit: usize) -> Result<Vec<u8>, SendError> {
    crate::core::frame::encode_json(
        &Envelope {
            app: APP.into(),
            protocol: PROTOCOL.into(),
            revision: REVISION,
            data,
        },
        limit.min(REPLY_LIMIT),
    )
    .map_err(|_| invalid("peer envelope exceeds its frame budget"))
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8], limit: usize) -> Result<T, SendError> {
    if bytes.len() > limit.min(REPLY_LIMIT) {
        return Err(invalid("peer envelope exceeds its frame budget"));
    }
    let header: Header = serde_json::from_slice(bytes).map_err(|_| invalid("bad peer header"))?;
    if header.app != APP || header.protocol != PROTOCOL || header.revision != REVISION {
        return Err(mismatch("peer application, protocol or revision differs"));
    }
    serde_json::from_slice::<Envelope<T>>(bytes)
        .map(|frame| frame.data)
        .map_err(|_| invalid("bad peer payload"))
}

pub fn check_hello(hello: Hello, expected: ExpectedHello<'_>) -> Result<CheckedHello, SendError> {
    if &hello.to != expected.local
        || hello.from.host_id == hello.to.host_id
        || hello.from.zynk_instance_id != expected.peer_instance
        || hello.role != expected.role
        || &hello.carrier != expected.carrier
        || hello.carrier.dial == hello.carrier.listen
        || !valid_scope(&hello.from)
        || !valid_scope(&hello.to)
        || !rex_id(&hello.carrier.session, "session:")
        || !rex_id(&hello.carrier.dial, "block:")
        || !rex_id(&hello.carrier.listen, "block:")
        || !rex_id(&hello.carrier.owner, "client:")
        || expected
            .independently_observed_rex
            .is_some_and(|(host, instance)| {
                host != hello.from.host_id || instance != hello.from.rex_instance_id
            })
    {
        return Err(mismatch(
            "peer Hello does not match the checked route and instance",
        ));
    }
    Ok(CheckedHello {
        peer: hello.from,
        peer_rex_scope_verified: expected.independently_observed_rex.is_some(),
    })
}

fn valid_scope(scope: &Scope) -> bool {
    [
        &scope.host_id,
        &scope.rex_instance_id,
        &scope.zynk_instance_id,
    ]
    .into_iter()
    .all(|field| {
        !field.is_empty()
            && field.len() <= 128
            && field
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    })
}

pub(crate) fn rex_id(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|id| {
        id.len() == 36
            && id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                }
            })
    })
}

pub fn destination_deadline(
    anchor: Instant,
    received: Instant,
    remaining: Duration,
) -> Option<Instant> {
    if anchor > received || remaining.is_zero() {
        return None;
    }
    let deadline = anchor.checked_add(remaining.min(TARGET_SLOT_LIMIT))?;
    (deadline > received).then_some(deadline)
}

#[cfg(test)]
mod tests;
