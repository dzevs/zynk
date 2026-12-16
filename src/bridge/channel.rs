//! Scope of an authenticated Rex carrier, separate from forwarded content.
mod outbound;
use super::{
    wire::{CarrierIds, CheckedHello, ExpectedHello, Hello, Role, Scope},
    AdmittedPeer, PeerMessage,
};
use crate::{
    adapters::rex::link::{CarrierSocket, LinkReadback},
    core::{config::valid_instance, endpoint::ResolvedTarget, message::SendError},
    store::StoreIdentity,
};
pub use outbound::{Announcement, OriginExchange, ReceivedEffect, ResolvedExchange};

#[derive(Clone, Debug)]
pub struct Context {
    pub(crate) local: Scope,
    pub(crate) peer_instance: String,
    pub(crate) role: Role,
    pub(crate) carrier: CarrierIds,
    pub(crate) independently_observed_rex: Option<(String, String)>,
}

impl Context {
    pub fn checked(
        facts: &LinkReadback,
        store: &StoreIdentity,
        peer_instance: &str,
    ) -> Result<Self, SendError> {
        let (local_host, local_instance) = facts.local_rex();
        if store.backend_host_id != local_host
            || !valid_instance(&store.zynk_instance_id)
            || !valid_instance(peer_instance)
        {
            return Err(mismatch());
        }
        Ok(Self {
            local: Scope {
                host_id: local_host.into(),
                rex_instance_id: local_instance.into(),
                zynk_instance_id: store.zynk_instance_id.clone(),
            },
            peer_instance: peer_instance.into(),
            role: facts.role(),
            carrier: facts.carrier().clone(),
            independently_observed_rex: facts
                .independently_observed_peer()
                .map(|(host, instance)| (host.into(), instance.into())),
        })
    }

    pub(crate) fn observe_hello(
        &self,
        socket: &CarrierSocket,
        hello: Hello,
    ) -> Result<CheckedHello, SendError> {
        if socket.carrier() != &self.carrier {
            return Err(mismatch());
        }
        super::wire::check_hello(
            hello,
            ExpectedHello {
                local: &self.local,
                peer_instance: &self.peer_instance,
                independently_observed_rex: self
                    .independently_observed_rex
                    .as_ref()
                    .map(|(host, instance)| (host.as_str(), instance.as_str())),
                carrier: &self.carrier,
                role: match self.role {
                    Role::Holder => Role::Attached,
                    Role::Attached => Role::Holder,
                },
            },
        )
    }

    pub(crate) fn hello_to(&self, to: Scope) -> Hello {
        Hello {
            from: self.local.clone(),
            to,
            role: self.role,
            carrier: self.carrier.clone(),
        }
    }

    pub(crate) fn announcement(&self, hello: &CheckedHello) -> Announcement {
        Announcement {
            local: self.local.clone(),
            carrier: self.carrier.clone(),
            peer: hello.peer().clone(),
        }
    }

    pub(crate) fn admit_copy(
        &self,
        socket: &CarrierSocket,
        origin: &CheckedHello,
        target: ResolvedTarget,
        message: PeerMessage,
    ) -> AdmittedPeer {
        AdmittedPeer {
            message,
            target,
            peer_host_id: origin.peer().host_id.clone(),
            peer_zynk_instance_id: origin.peer().zynk_instance_id.clone(),
            presentation: None,
            channel_audit: Some(serde_json::json!({
                "rex_carrier":self.carrier,
                "local_forwarder":socket.native_audit(),
                "local_rex":{
                    "host_id":self.local.host_id,
                    "instance_id":self.local.rex_instance_id
                },
                "origin_announced":origin.peer(),
                "origin_rex_independently_observed":origin.peer_rex_scope_verified()
            })),
        }
    }
}

pub(crate) fn mismatch() -> SendError {
    SendError {
        code: "protocol_mismatch".into(),
        message: "Rex carrier, store or Hello scope does not match".into(),
        context: None,
    }
}

#[cfg(test)]
impl Context {
    pub(crate) fn fixture(local: Scope, origin: &Scope, carrier: CarrierIds) -> Self {
        Self {
            local,
            peer_instance: origin.zynk_instance_id.clone(),
            role: Role::Attached,
            carrier,
            independently_observed_rex: None,
        }
    }
}
