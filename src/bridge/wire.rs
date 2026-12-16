//! Bounded peer frame data. A correct frame is not carrier or caller proof.
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::time::Duration;
use tokio::time::Instant;

use super::{PeerMessage, PeerQuery, ReceiptBinding};
use crate::core::{
    endpoint::EndpointKey,
    message::SendError,
    presentation::{valid_filter, PanePresentation, Roster},
    MAX_REPLY_BYTES, MAX_REQUEST_BYTES, TARGET_SLOT_LIMIT,
};

pub const APP: &str = "zynk.v4";
pub const PROTOCOL: &str = "zynk.v4.peer";
pub const REVISION: u32 = 3;
const FRAME_HEADER_BYTES: usize = 8;
pub const REQUEST_LIMIT: usize = MAX_REQUEST_BYTES - FRAME_HEADER_BYTES;
pub const REPLY_LIMIT: usize = MAX_REPLY_BYTES - FRAME_HEADER_BYTES;
pub(crate) const ROSTER_REPLY_LIMIT: usize = REQUEST_LIMIT;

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
    peer: Scope,
    peer_rex_scope_verified: bool,
}

impl CheckedHello {
    pub(crate) fn peer(&self) -> &Scope {
        &self.peer
    }

    pub(crate) fn peer_rex_scope_verified(&self) -> bool {
        self.peer_rex_scope_verified
    }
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        presentation: Option<PanePresentation>,
    },
    Query {
        key: PeerQuery,
    },
    Roster {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocks: Option<Vec<String>>,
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
    Roster(Roster),
}

pub(crate) trait PeerFrame: DeserializeOwned {
    fn recognizes(method: &str) -> bool;
}

impl PeerFrame for Request {
    fn recognizes(method: &str) -> bool {
        matches!(method, "hello" | "resolve" | "submit" | "query" | "roster")
    }
}

impl PeerFrame for Response {
    fn recognizes(method: &str) -> bool {
        matches!(
            method,
            "hello" | "resolved" | "outcome" | "not_recorded" | "refused" | "roster"
        )
    }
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
            (Self::Ready, Request::Roster { blocks }) => {
                if !valid_filter(blocks.as_deref()) {
                    return Err(invalid("peer roster filter is outside its bounds"));
                }
                Ok(Self::Finished)
            }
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
pub(crate) fn check_receipt(
    expected: &PeerQuery,
    binding: &ReceiptBinding,
    receipt: Receipt,
) -> Result<PeerEffect, SendError> {
    use crate::core::peer_fields::{object_strings, valid_submission_time};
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
        || binding.source.backend_host_id != expected.origin_backend_host_id
        || binding.target.backend_host_id != expected.target_host_id
        || !receipt_party(&value["from"], &binding.source)
        || !receipt_party(&value["to"], &binding.target)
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

fn receipt_party(value: &serde_json::Value, endpoint: &EndpointKey) -> bool {
    crate::core::peer_fields::valid_party_types(value)
        && value["host"] == endpoint.backend_host_id
        && value["backend"] == endpoint.backend
        && value["endpoint"] == endpoint.endpoint_id
        && value["generation"] == endpoint.generation
        && value
            .get("pane")
            .is_none_or(|pane| pane == &endpoint.address())
        && value
            .get("terminal_id")
            .is_none_or(|id| id == &endpoint.anchor_id())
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
        || !valid_message_id(&copy.message_id)
        || copy.body.is_empty()
        || copy.validate_record().is_err()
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
    app: Option<String>,
    protocol: Option<String>,
    revision: Option<u32>,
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

pub(crate) fn encode_dispatch(mut request: Request, limit: usize) -> Result<Vec<u8>, SendError> {
    let encoded = encode(&request, limit);
    if encoded.is_err() {
        if let Request::Submit { presentation, .. } = &mut request {
            if presentation.take().is_some() {
                // Fit of the real Submit is independent of its optional display.
                // No socket has been written at this point.
                return encode(&request, limit);
            }
        }
    }
    encoded
}

pub(crate) fn decode<T: PeerFrame>(bytes: &[u8], limit: usize) -> Result<T, SendError> {
    if bytes.len() > limit.min(REPLY_LIMIT) {
        return Err(invalid("peer envelope exceeds its frame budget"));
    }
    let foreign = || mismatch("peer application, protocol or revision differs");
    let header: Header = serde_json::from_slice(bytes).map_err(|_| foreign())?;
    if header.app.as_deref() != Some(APP)
        || header.protocol.as_deref() != Some(PROTOCOL)
        || header.revision != Some(REVISION)
    {
        return Err(foreign());
    }
    #[derive(Deserialize)]
    struct MethodProbe {
        data: ProbeData,
    }
    #[derive(Deserialize)]
    struct ProbeData {
        method: String,
    }
    serde_json::from_slice::<Envelope<T>>(bytes)
        .map(|frame| frame.data)
        .map_err(|_| {
            if serde_json::from_slice::<MethodProbe>(bytes)
                .is_ok_and(|probe| T::recognizes(&probe.data.method))
            {
                invalid("bad peer payload")
            } else {
                mismatch("unknown peer frame kind")
            }
        })
}

pub(crate) fn preview_submit(
    source: &crate::authority::VerifiedSender,
    input: &crate::core::submission::Submission,
    store: &str,
) -> Result<(), SendError> {
    // Resolve has not run yet. Reserve the entire maximum checked destination
    // descriptor, and a worst-case encoded historical parent and trace.
    let copy = PeerMessage {
        origin_backend_host_id: source.endpoint().backend_host_id.clone(),
        origin_zynk_instance_id: store.into(),
        destination_zynk_instance_id: Some("x".repeat(128)),
        request_id: input.request_id.as_str().into(),
        message_id: "msg_0000000000000000".into(),
        command: input.command,
        source: source.endpoint().clone(),
        from: source.party().clone(),
        source_identity: source.identity().clone(),
        target: source.endpoint().clone(),
        to: Default::default(),
        body: input.body.clone(),
        body_hash: "0".repeat(64),
        parent_id: Some("\\".repeat(4096)),
        trace_id: Some("\\".repeat(crate::core::message::MAX_TRACE_ID_LEN)),
        message_type: input.message_type.clone(),
        force: input.force,
        created_at: "9999-12-31T23:59:59Z".into(),
    };
    encode(
        &Request::Submit {
            remaining_ms: 5000,
            fingerprint: "0".repeat(64),
            copy: Box::new(copy),
            presentation: None,
        },
        REQUEST_LIMIT - super::PeerDestination::DESCRIPTOR_BYTES,
    )
    .map(|_| ())
    .map_err(|_| SendError {
        code: "request_too_large".into(),
        message: "the complete peer Submit envelope cannot be budgeted before contacting Rex"
            .into(),
        context: None,
    })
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
