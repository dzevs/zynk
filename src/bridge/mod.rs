//! Message-engine peer values only. M3 supplies the backend-host channel.
use crate::core::{
    endpoint::{EndpointKey, ResolvedTarget},
    message::{Party, SendCommand},
};

#[derive(Clone, Debug, serde::Serialize)]
pub struct PeerMessage {
    pub(crate) origin_backend_host_id: String,
    pub(crate) origin_zynk_instance_id: String,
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

// Not a VerifiedSender and not Deserialize. No release producer in M1; M3
// admits this only after its separately proven channel/misrouting boundary.
#[derive(Clone, Debug)]
pub struct AdmittedPeer {
    pub(crate) message: PeerMessage,
    pub(crate) target: ResolvedTarget,
    pub(crate) peer_host_id: String,
    pub(crate) peer_zynk_instance_id: String,
}

impl PeerMessage {
    pub(crate) fn fingerprint(&self) -> Result<String, crate::store::db::DbError> {
        let bytes = crate::core::frame::encode_json(self, crate::core::MAX_REQUEST_BYTES)
            .map_err(|error| invalid(error.to_string()))?;
        Ok(crate::core::message::lowercase_hex_sha256(&bytes))
    }

    pub(crate) fn recovery(
        &self,
        record: &crate::store::persistence::PersistedSend,
        namespace: &str,
        external_parent: bool,
    ) -> Result<serde_json::Value, crate::store::db::DbError> {
        use crate::core::message::{SendError, SendOutcome, TargetResolution};
        let outcome = SendOutcome::failed(self.command, self.message_id.clone(), self.from.clone(), self.to.clone(), TargetResolution::Resolved, self.message_type.clone(), SendError {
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
    pub(crate) fn validate(
        &self,
        local: &crate::store::StoreIdentity,
    ) -> Result<String, crate::store::db::DbError> {
        use crate::core::message::body_hash;
        let m = &self.message;
        let fingerprint = m.fingerprint()?;
        for value in [
            &m.origin_backend_host_id,
            &m.origin_zynk_instance_id,
            &m.message_id,
            &m.created_at,
        ] {
            if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
                return Err(invalid("invalid peer identifier"));
            }
        }
        crate::core::request_id::RequestId::parse(&m.request_id).map_err(invalid)?;
        m.source.validate().map_err(invalid)?;
        m.target.validate().map_err(invalid)?;
        crate::authority::validate_party(&m.source, &m.from)
            .map_err(|error| invalid(error.message))?;
        let target_party = serde_json::to_value(self.target.party())
            .map_err(|error| invalid(error.to_string()))?;
        let claimed_target =
            serde_json::to_value(&m.to).map_err(|error| invalid(error.to_string()))?;
        if m.origin_backend_host_id != self.peer_host_id
            || m.origin_zynk_instance_id != self.peer_zynk_instance_id
            || m.source.backend_host_id != m.origin_backend_host_id
            || m.target.backend_host_id != local.backend_host_id
            || m.target != *self.target.key()
            || target_party != claimed_target
            || body_hash(&m.body) != m.body_hash
            || m.source_identity.get("endpoint")
                != Some(
                    &serde_json::to_value(&m.source).map_err(|error| invalid(error.to_string()))?,
                )
            || m.source_identity.get("agent") != Some(&serde_json::json!(m.from.agent))
            || m.source_identity.get("session") != Some(&serde_json::json!(m.from.agent_session))
            || m.source_identity.get("tier") != Some(&serde_json::json!(m.from.identity_tier))
            || m.source_identity.get("provenance")
                != Some(&serde_json::json!(m.from.session_provenance))
        {
            return Err(invalid(
                "peer copy scope, party, proof fields or body hash differ",
            ));
        }
        if let Some(id) = &m.parent_id {
            if id.is_empty()
                || id.len() > 4096
                || id == &m.message_id
                || id.chars().any(char::is_control)
            {
                return Err(invalid("invalid parent reference"));
            }
        }
        if let Some(id) = &m.trace_id {
            if crate::core::message::validate_trace_id(id)
                .map_err(|(_, message)| invalid(message))?
                != *id
            {
                return Err(invalid("trace must already be resolved/canonical"));
            }
        }
        Ok(fingerprint)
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
        }
    }
}
