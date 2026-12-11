//! Message-engine peer values only. M3 supplies the backend-host channel.
use crate::core::{
    endpoint::{EndpointKey, ResolvedTarget},
    message::{Party, SendCommand},
};

pub mod addressing;
pub mod channel;
pub mod wire;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerMessage {
    pub(crate) origin_backend_host_id: String,
    pub(crate) origin_zynk_instance_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) destination_zynk_instance_id: Option<String>,
    pub(crate) request_id: String,
    pub(crate) message_id: String,
    pub(crate) command: SendCommand,
    pub(crate) source: EndpointKey,
    pub(crate) from: Party,
    pub(crate) source_identity: serde_json::Value,
    pub(crate) target: EndpointKey,
    pub(crate) to: Party,
    pub(crate) body: String,
    pub(crate) body_hash: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) trace_id: Option<String>,
    pub(crate) message_type: Option<String>,
    pub(crate) force: bool,
    pub(crate) created_at: String,
}

/// A destination's advertised address. This is not a local input capability.
#[derive(Clone, Debug)]
pub struct PeerDestination {
    key: EndpointKey,
    party: Party,
    peer_store: Option<String>,
    channel_audit: Option<serde_json::Value>,
}

impl PeerDestination {
    pub(crate) const DESCRIPTOR_BYTES: usize = 64 * 1024;

    pub fn checked(key: EndpointKey, party: Party) -> Result<Self, &'static str> {
        key.validate()?;
        crate::authority::validate_peer_target(&key, &party)?;
        let fields =
            serde_json::to_value(&party).map_err(|_| "cannot encode peer destination party")?;
        if !crate::core::peer_fields::valid_party_types(&fields)
            || fields
                .get("agent_session")
                .and_then(serde_json::Value::as_object)
                .is_some_and(|session| {
                    ["agent", "source", "kind", "value"]
                        .into_iter()
                        .any(|field| {
                            session
                                .get(field)
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|text| {
                                    text.len() > 4096 || text.chars().any(char::is_control)
                                })
                        })
                })
            || fields.as_object().is_some_and(|party| {
                party.iter().any(|(name, value)| {
                    let limit = if name == "pane" { 3 * 4096 + 2 } else { 4096 };
                    value.as_str().is_some_and(|value| {
                        value.len() > limit || value.chars().any(char::is_control)
                    })
                })
            })
            || crate::core::frame::encode_json(&(&key, &party), Self::DESCRIPTOR_BYTES).is_err()
        {
            return Err("peer destination party is outside its field or descriptor bounds");
        }
        Ok(Self {
            key,
            party,
            peer_store: None,
            channel_audit: None,
        })
    }
    pub fn key(&self) -> &EndpointKey {
        &self.key
    }
    pub fn party(&self) -> &Party {
        &self.party
    }

    pub fn with_peer_store(mut self, instance: String) -> Result<Self, &'static str> {
        if !crate::core::config::valid_instance(&instance) {
            return Err("invalid peer store instance");
        }
        self.peer_store = Some(instance);
        Ok(self)
    }

    pub(crate) fn peer_store(&self) -> Option<&str> {
        self.peer_store.as_deref()
    }

    pub(crate) fn with_channel_audit(mut self, value: serde_json::Value) -> Self {
        self.channel_audit = Some(value);
        self
    }

    pub(crate) fn channel_audit(&self) -> Option<&serde_json::Value> {
        self.channel_audit.as_ref()
    }
}

// Not a VerifiedSender and not Deserialize. The carrier's checked scope
// and locally resolved target are the only release producer.
#[derive(Clone, Debug)]
pub struct AdmittedPeer {
    pub(crate) message: PeerMessage,
    pub(crate) target: ResolvedTarget,
    pub(crate) peer_host_id: String,
    pub(crate) peer_zynk_instance_id: String,
    channel_audit: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerQuery {
    pub(crate) origin_backend_host_id: String,
    pub(crate) origin_zynk_instance_id: String,
    pub(crate) request_id: String,
    pub(crate) fingerprint: String,
    pub(crate) message_id: String,
    pub(crate) command: SendCommand,
    pub(crate) target_host_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) target_zynk_instance_id: Option<String>,
    pub(crate) body_hash: String,
}

pub(crate) struct ReceiptBinding {
    pub(crate) source: EndpointKey,
    pub(crate) target: EndpointKey,
}

impl From<&PeerMessage> for ReceiptBinding {
    fn from(copy: &PeerMessage) -> Self {
        Self {
            source: copy.source.clone(),
            target: copy.target.clone(),
        }
    }
}

/// Local reconciliation evidence. Only the key is sent on the wire.
pub struct PeerReconciliation {
    pub(crate) key: PeerQuery,
    pub(crate) binding: ReceiptBinding,
}

pub enum PeerFailure {
    BeforeDispatch(crate::core::message::SendError),
    // Only a definite refusal before peer admission may use this variant.
    Refused(crate::core::message::SendError),
    Unknown,
}

pub struct PeerReply {
    pub(crate) query: PeerQuery,
    pub(crate) outcome: crate::store::writer::FinalOutcome,
}

pub type PeerFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<PeerReply, PeerFailure>> + Send + 'a>,
>;

/// Engine boundary only. No transport implementation or release producer in M1.
pub trait PeerClient: Send + Sync + 'static {
    fn deliver(
        &self,
        copy: PeerMessage,
        deadline: tokio::time::Instant,
        effect: crate::adapters::InputEffect,
    ) -> PeerFuture<'_>;
    fn query(&self, recorded: PeerReconciliation) -> PeerFuture<'_>;
}

#[cfg(test)]
impl PeerReply {
    pub(crate) fn fixture(query: PeerQuery, value: &serde_json::Value) -> Self {
        use crate::store::writer::{AttemptAudit, FinalOutcome};
        assert_eq!(value["request_id"], query.request_id);
        let status_override =
            value
                .get("status_override")
                .map(|status| crate::adapters::ProgramStatus {
                    state: status["state"].as_str().unwrap().into(),
                    kind: status
                        .get("kind")
                        .and_then(|value| value.as_str())
                        .map(str::to_owned),
                    msg: status
                        .get("msg")
                        .and_then(|value| value.as_str())
                        .map(str::to_owned),
                });
        let outcome = if value["delivery_status"] == "submitted" {
            assert_eq!(value["proof"]["proof_source"], "fake.block.event+write");
            FinalOutcome::submitted(
                crate::adapters::InputProof::fake(),
                value["submitted_at"].as_str().unwrap().into(),
            )
        } else if value["error"]["code"] == "delivery_unknown" {
            FinalOutcome::unknown()
        } else {
            FinalOutcome::refused(crate::core::message::SendError {
                code: value["error"]["code"].as_str().unwrap().into(),
                message: value["error"]["message"].as_str().unwrap().into(),
                context: value["error"].get("context").cloned(),
            })
        }
        .with_audit(AttemptAudit {
            status_override,
            status_unavailable: value["context"]["status_unavailable"] == true,
        });
        Self { query, outcome }
    }
}

impl PeerMessage {
    pub(crate) fn query(&self) -> Result<PeerQuery, crate::store::db::DbError> {
        Ok(self.query_with_fingerprint(self.fingerprint()?))
    }

    pub(crate) fn query_with_fingerprint(&self, fingerprint: String) -> PeerQuery {
        PeerQuery {
            origin_backend_host_id: self.origin_backend_host_id.clone(),
            origin_zynk_instance_id: self.origin_zynk_instance_id.clone(),
            request_id: self.request_id.clone(),
            fingerprint,
            message_id: self.message_id.clone(),
            command: self.command,
            target_host_id: self.target.backend_host_id.clone(),
            target_zynk_instance_id: self.destination_zynk_instance_id.clone(),
            body_hash: self.body_hash.clone(),
        }
    }
    pub(crate) fn fingerprint(&self) -> Result<String, crate::store::db::DbError> {
        let bytes = crate::core::frame::encode_json(self, crate::core::MAX_REQUEST_BYTES)
            .map_err(|error| invalid(error.to_string()))?;
        Ok(crate::core::message::lowercase_hex_sha256(&bytes))
    }

    pub(crate) fn validate_record(&self) -> Result<(), crate::store::db::DbError> {
        for value in [
            &self.origin_backend_host_id,
            &self.origin_zynk_instance_id,
            &self.message_id,
        ] {
            if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
                return Err(invalid("invalid peer identifier"));
            }
        }
        if !crate::core::peer_fields::valid_submission_time(&self.created_at) {
            return Err(invalid("peer creation time is not canonical UTC"));
        }
        crate::core::request_id::RequestId::parse(&self.request_id).map_err(invalid)?;
        crate::authority::validate_party(&self.source, &self.from)
            .map_err(|error| invalid(error.message))?;
        self.target.validate().map_err(invalid)?;
        crate::authority::validate_peer_target(&self.target, &self.to).map_err(invalid)?;
        if crate::core::message::body_hash(&self.body) != self.body_hash
            || self.source_identity.get("endpoint")
                != Some(
                    &serde_json::to_value(&self.source)
                        .map_err(|error| invalid(error.to_string()))?,
                )
            || self.source_identity.get("agent") != Some(&serde_json::json!(self.from.agent))
            || self.source_identity.get("session")
                != Some(&serde_json::json!(self.from.agent_session))
            || self.source_identity.get("tier") != Some(&serde_json::json!(self.from.identity_tier))
            || self.source_identity.get("provenance")
                != Some(&serde_json::json!(self.from.session_provenance))
        {
            return Err(invalid("peer copy proof fields or body hash differ"));
        }
        if let Some(id) = &self.parent_id {
            if id.is_empty()
                || id.len() > 4096
                || id == &self.message_id
                || id.chars().any(char::is_control)
            {
                return Err(invalid("invalid parent reference"));
            }
        }
        if let Some(id) = &self.trace_id {
            if crate::core::message::validate_trace_id(id)
                .map_err(|(_, message)| invalid(message))?
                != *id
            {
                return Err(invalid("trace must already be resolved/canonical"));
            }
        }
        Ok(())
    }

    pub(crate) fn recovery(
        &self,
        record: &crate::store::persistence::PersistedSend,
        namespace: &str,
        external_parent: bool,
    ) -> Result<serde_json::Value, crate::store::db::DbError> {
        use crate::core::message::{SendError, SendOutcome, TargetResolution};
        let outcome = SendOutcome::failed(self.command, Some(self.message_id.clone()), self.from.clone(), self.to.clone(), TargetResolution::Resolved, self.message_type.clone(), SendError {
            code: "delivery_unknown".into(), message: "the original peer delivery state cannot be established; input is never replayed".into(),
            context: Some(serde_json::json!({"effect":"unknown","request_id":self.request_id})),
        });
        let mut outcome = crate::store::persistence::attach_to_outcome(outcome, record);
        outcome.request_id = Some(self.request_id.clone());
        outcome.socket_namespace = Some(namespace.into());
        outcome.force = Some(self.force);
        outcome.next = "reconcile the original request by ID without retyping; a deliberate new ID accepts possible duplication".into();
        let mut value =
            serde_json::to_value(outcome).map_err(|error| invalid(error.to_string()))?;
        if let Some(id) = &self.parent_id {
            value["derived_parent_id"] = id.clone().into();
        }
        if external_parent {
            value["parent_location"] = "origin_only".into();
        }
        crate::core::frame::encode_json(&value, crate::core::MAX_REPLY_BYTES)
            .map_err(|error| invalid(error.to_string()))?;
        Ok(value)
    }
}

impl AdmittedPeer {
    pub(crate) fn channel_audit(&self) -> Option<&serde_json::Value> {
        self.channel_audit.as_ref()
    }

    pub(crate) fn validate(
        &self,
        local: &crate::store::StoreIdentity,
    ) -> Result<String, crate::store::db::DbError> {
        let m = &self.message;
        m.validate_record()?;
        self.target.validate().map_err(invalid)?;
        let target_party = serde_json::to_value(self.target.party())
            .map_err(|error| invalid(error.to_string()))?;
        let claimed_target =
            serde_json::to_value(&m.to).map_err(|error| invalid(error.to_string()))?;
        if m.origin_backend_host_id != self.peer_host_id
            || m.origin_zynk_instance_id != self.peer_zynk_instance_id
            || m.source.backend_host_id != m.origin_backend_host_id
            || m.target.backend_host_id != local.backend_host_id
            || m.destination_zynk_instance_id
                .as_ref()
                .is_some_and(|instance| instance != &local.zynk_instance_id)
            || m.target != *self.target.key()
            || target_party != claimed_target
        {
            return Err(invalid("peer copy scope or resolved party differs"));
        }
        m.fingerprint()
    }
}

fn invalid(message: impl Into<String>) -> crate::store::db::DbError {
    crate::store::db::DbError::new("peer_record_invalid", message)
}

#[cfg(test)]
impl AdmittedPeer {
    pub(crate) fn fixture(message: PeerMessage) -> Self {
        Self {
            target: ResolvedTarget::from_backend(message.target.clone(), message.to.clone())
                .unwrap(),
            peer_host_id: message.origin_backend_host_id.clone(),
            peer_zynk_instance_id: message.origin_zynk_instance_id.clone(),
            message,
            channel_audit: None,
        }
    }
}
