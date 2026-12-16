#[cfg(target_os = "macos")]
pub mod darwin;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::rex_listener_peer;
pub(crate) mod native;
pub(crate) mod placement;
mod principal;
mod rex;
pub(crate) mod rex_owner;
mod rex_pins;
#[cfg(test)]
pub(crate) use rex::fixture_prove_cleared_owner;
pub use rex::RexIngress;
#[cfg(test)]
pub(crate) use rex::{fixture_read_sender, fixture_read_sender_for};
pub(crate) use rex::{observe_rex_target, observe_rex_topology, RexSenderPin};
#[cfg(test)]
pub(crate) use rex_pins::fixture_classify;
pub(crate) use rex_pins::{PendingPin, PinStorage};
pub(crate) mod rex_stream;
pub(crate) mod unix_path;

#[cfg(test)]
mod native_contract_tests;

/// Authority attached to an accepted Unix stream, never to its request bytes.
pub struct UnixCaller {
    #[cfg(target_os = "linux")]
    peer: Option<linux::PinnedPeer>,
}

/// Native local account custody, usable only to record a definite refusal.
/// It makes no placement, endpoint, or session assertion.
#[derive(Debug)]
pub struct RefusalAccount(u32);

impl RefusalAccount {
    fn from_native(snapshot: native::Snapshot) -> Option<Self> {
        let uid = unsafe { libc::geteuid() };
        (uid != 0 && snapshot.uid == uid).then_some(Self(uid))
    }

    pub(crate) fn uid(&self) -> u32 {
        self.0
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self(unsafe { libc::geteuid() })
    }
}

impl UnixCaller {
    pub fn refusal_account(&self) -> Option<RefusalAccount> {
        #[cfg(target_os = "linux")]
        {
            self.peer
                .as_ref()?
                .current()
                .and_then(RefusalAccount::from_native)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
    pub(crate) fn capture(stream: &tokio::net::UnixStream) -> Self {
        #[cfg(not(target_os = "linux"))]
        let _ = stream;
        Self {
            #[cfg(target_os = "linux")]
            peer: linux::PinnedPeer::capture(stream).ok(),
        }
    }
}

/// M1 supplies only a cfg(test) producer. M2 binds native per-request authority;
/// a Darwin Unix convenience connection cannot manufacture Mach agent proof.
pub trait LocalIngress: Send + Sync + 'static {
    fn caller(
        &self,
        peer: &UnixCaller,
        method: &crate::core::protocol::Method,
    ) -> impl std::future::Future<Output = Result<VerifiedSender, crate::core::message::SendError>> + Send;

    fn observe_until(
        &self,
        _stop: tokio::sync::watch::Receiver<bool>,
    ) -> impl std::future::Future<Output = ()> {
        async {}
    }

    #[cfg(target_os = "macos")]
    fn mach_caller(
        &self,
        _call: &mut darwin::MachCall,
        _method: &crate::core::protocol::Method,
    ) -> impl std::future::Future<Output = Result<VerifiedSender, crate::core::message::SendError>> + Send
    {
        async { Err(placement::unverified()) }
    }
}

use crate::core::{endpoint::EndpointKey, message::Party};

// Not Deserialize and no release constructor in M1. M2 supplies the real native
// ingress implementation. Backend metadata alone cannot construct this value.
#[derive(Clone, Debug)]
pub struct VerifiedSender {
    endpoint: EndpointKey,
    party: Party,
    identity: serde_json::Value,
    rex: Option<RexSenderPin>,
    presentation: Option<crate::core::presentation::PanePresentation>,
    inbox_heading: Option<String>,
}

impl VerifiedSender {
    // Completeness/provenance policy only. Native owner/tree evidence comes
    // from the sealed M2 producer and its pre-effect revalidation, not JSON.
    pub(crate) fn validate_policy(&self) -> Result<(), crate::core::message::SendError> {
        validate_party(&self.endpoint, &self.party)
    }
    pub fn endpoint(&self) -> &EndpointKey {
        &self.endpoint
    }
    pub fn party(&self) -> &Party {
        &self.party
    }
    pub fn identity(&self) -> &serde_json::Value {
        &self.identity
    }
    pub(crate) fn rex_pin(&self) -> Option<&RexSenderPin> {
        self.rex.as_ref()
    }
    pub(crate) fn presentation(&self) -> Option<&crate::core::presentation::PanePresentation> {
        self.presentation.as_ref()
    }
    pub(crate) fn inbox_heading(&self) -> Option<&str> {
        self.inbox_heading.as_deref()
    }
}

// Native placement is established by ingress. Peer profiles carry the same
// pane and kind contract, without agent conversation or resume metadata.
pub(crate) fn validate_party(
    endpoint: &EndpointKey,
    party: &Party,
) -> Result<(), crate::core::message::SendError> {
    let fail = |message: &str| crate::core::message::SendError {
        code: "sender_identity_unverified".into(),
        message: message.into(),
        context: None,
    };
    endpoint.validate().map_err(fail)?;
    endpoint.validate_party(party).map_err(fail)?;
    if party.agent_session.is_some()
        || party.identity_tier.is_some()
        || party.session_provenance.is_some()
        || party
            .agent
            .as_deref()
            .is_some_and(|agent| !matches!(agent, "claude" | "codex" | "pi" | "agy"))
    {
        return Err(fail(
            "live identity requires a pane and a supported agent kind without session metadata",
        ));
    }
    Ok(())
}

pub(crate) fn validate_peer_target(
    endpoint: &EndpointKey,
    party: &Party,
) -> Result<(), &'static str> {
    validate_party(endpoint, party).map_err(|_| "invalid target pane or agent kind")
}

#[cfg(test)]
pub(crate) fn fixture_sender(id: &str, agent: Option<&str>) -> VerifiedSender {
    fixture_sender_from_key(crate::core::endpoint::fixture_key(id), agent)
}

#[cfg(test)]
pub(crate) fn fixture_sender_from_key(
    endpoint: EndpointKey,
    agent: Option<&str>,
) -> VerifiedSender {
    let party = endpoint.party(agent.map(str::to_string));
    let identity = serde_json::json!({"endpoint":endpoint,"agent":party.agent});
    VerifiedSender {
        rex: None,
        presentation: None,
        inbox_heading: None,
        endpoint,
        party,
        identity,
    }
}

#[cfg(test)]
pub(crate) fn fixture_control_sender(
    endpoint: EndpointKey,
    agent: Option<&str>,
    pin: RexSenderPin,
) -> VerifiedSender {
    let mut sender = fixture_sender_from_key(endpoint, agent);
    sender.rex = Some(pin);
    sender
}

#[cfg(test)]
pub(crate) fn fixture_owner_observation(
    endpoint: EndpointKey,
    agent: &str,
    owner_generation: &str,
) -> VerifiedSender {
    let mut sender = fixture_sender_from_key(endpoint, Some(agent));
    // Opaque stand-in for a native owner proof, not a birth field supplied by Rex.
    sender.identity["owner_generation"] = owner_generation.into();
    sender
}

#[cfg(test)]
pub(crate) fn fixture_large_display_sender() -> VerifiedSender {
    let mut sender = fixture_sender("a", Some("pi"));
    sender.party.cwd = Some("x".repeat(crate::core::MAX_REPLY_BYTES));
    sender
}
