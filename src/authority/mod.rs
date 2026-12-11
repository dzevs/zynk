pub(crate) mod codex;
#[cfg(target_os = "macos")]
pub mod darwin;
pub(crate) mod hints;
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
}

impl VerifiedSender {
    // Completeness/provenance policy only. Native owner/tree evidence comes
    // from the sealed M2 producer and its pre-effect revalidation, not JSON.
    pub(crate) fn validate_policy(&self) -> Result<(), crate::core::message::SendError> {
        validate_party(&self.endpoint, &self.party)
    }
    pub(crate) fn constrain_hints(
        mut self,
        raw: &CallerHints,
    ) -> Result<Self, crate::core::message::SendError> {
        let map_error = |e: hints::CallerIdentityConflict| crate::core::message::SendError {
            code: e.code.into(),
            message: e.message,
            context: None,
        };
        let hints = hints::CodexSessionHints::from_values(raw.codex_session_hint.clone(), None)
            .map_err(map_error)?;
        let verification = hints
            .validate_agent_session(self.party.agent_session.as_ref())
            .map_err(map_error)?;
        self.party.identity_verification = hints.is_present().then_some(verification);
        Ok(self)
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
}

// Structural policy only, also checked on a peer assertion. Passing this does
// not create a VerifiedSender or establish a remote kernel principal.
pub(crate) fn validate_party(
    endpoint: &EndpointKey,
    party: &Party,
) -> Result<(), crate::core::message::SendError> {
    let fail = || {
        crate::core::message::SendError {
            code:"sender_identity_unverified".into(),
            message:"agent sends require a current reported session under their proven owner; intent cannot become live proof or downgrade to a non-agent".into(),
            context:None,
        }
    };
    endpoint.validate().map_err(|_| fail())?;
    endpoint
        .validate_party(party)
        .map_err(|message| crate::core::message::SendError {
            code: "sender_identity_unverified".into(),
            message: message.into(),
            context: None,
        })?;
    match party.agent.as_deref() {
        None if party.identity_tier.as_deref() == Some("endpoint_verified")
            && party.agent_session.is_none()
            && party.session_provenance.is_none() =>
        {
            Ok(())
        }
        Some(agent) => {
            let session = party.agent_session.as_ref().ok_or_else(fail)?;
            if agent.is_empty()
                || party.session_provenance.as_deref() != Some("reported_live")
                || session.get("agent").and_then(|v| v.as_str()) != Some(agent)
            {
                return Err(fail());
            }
            for name in ["source", "kind", "value"] {
                if !session
                    .get(name)
                    .and_then(|v| v.as_str())
                    .is_some_and(|value| {
                        !value.is_empty()
                            && value.len() <= 4096
                            && !value.chars().any(char::is_control)
                    })
                {
                    return Err(fail());
                }
            }
            let (tier, source) = if agent == "codex" {
                ("hook_session_verified", Some("zynk:codex"))
            } else {
                (
                    "backend_session_verified",
                    (endpoint.backend == "rex").then_some("rex:program_resume"),
                )
            };
            if party.identity_tier.as_deref() != Some(tier)
                || source.is_some_and(|source| session["source"] != source)
            {
                return Err(fail());
            }
            if endpoint.backend == "rex" {
                let kind = match agent {
                    "codex" | "claude" => "id",
                    "pi" if session["value"]
                        .as_str()
                        .is_some_and(|value| std::path::Path::new(value).is_absolute()) =>
                    {
                        "path"
                    }
                    "pi" => "id",
                    _ => return Err(fail()),
                };
                if session["kind"] != kind {
                    return Err(fail());
                }
            }
            Ok(())
        }
        _ => Err(fail()),
    }
}

pub(crate) fn validate_peer_target(
    endpoint: &EndpointKey,
    party: &Party,
) -> Result<(), &'static str> {
    endpoint.validate_party(party)?;
    if endpoint.backend == "rex" {
        // Resolve advertises a target label, not a sender session. If a
        // descriptor claims provenance or a tier, it must be coherent.
        if party.identity_tier.is_some()
            || party.agent_session.is_some()
            || party.session_provenance.is_some()
        {
            validate_party(endpoint, party).map_err(|_| "invalid Rex target identity profile")?;
        } else if party
            .agent
            .as_deref()
            .is_some_and(|agent| !matches!(agent, "codex" | "claude" | "pi"))
        {
            return Err("unrecognized Rex target agent label");
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallerHints {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_session_hint: Option<String>,
}

impl CallerHints {
    pub fn capture() -> Result<Self, crate::core::message::SendError> {
        let hint = hints::CodexSessionHints::from_process_env().map_err(|e| {
            crate::core::message::SendError {
                code: e.code.into(),
                message: e.message,
                context: None,
            }
        })?;
        Ok(Self {
            codex_session_hint: hint.value().map(str::to_owned),
        })
    }
}

#[cfg(test)]
pub(crate) fn fixture_sender(
    id: &str,
    agent: Option<&str>,
    session: Option<&str>,
) -> VerifiedSender {
    fixture_sender_from_key(crate::core::endpoint::fixture_key(id), agent, session)
}

#[cfg(test)]
pub(crate) fn fixture_sender_from_key(
    endpoint: EndpointKey,
    agent: Option<&str>,
    session: Option<&str>,
) -> VerifiedSender {
    let mut party = endpoint.party(agent.map(str::to_string));
    party.identity_tier = Some(
        match agent {
            Some("codex") => "hook_session_verified",
            Some(_) => "backend_session_verified",
            None => "endpoint_verified",
        }
        .into(),
    );
    if let (Some(agent), Some(session)) = (agent, session) {
        let source = if agent == "codex" {
            "zynk:codex"
        } else {
            "rex:program_resume"
        };
        party.agent_session =
            Some(serde_json::json!({"source":source,"agent":agent,"kind":"id","value":session}));
        party.session_provenance = Some("reported_live".into());
    }
    let identity = serde_json::json!({"endpoint":endpoint,"agent":party.agent,"session":party.agent_session,"tier":party.identity_tier,"provenance":party.session_provenance});
    VerifiedSender {
        rex: None,
        endpoint,
        party,
        identity,
    }
}

#[cfg(test)]
pub(crate) fn fixture_control_sender(
    endpoint: EndpointKey,
    agent_session: Option<(&str, &str)>,
    pin: RexSenderPin,
) -> VerifiedSender {
    let mut sender = fixture_sender_from_key(
        endpoint,
        agent_session.map(|(agent, _)| agent),
        agent_session.map(|(_, session)| session),
    );
    sender.rex = Some(pin);
    sender
}

#[cfg(test)]
pub(crate) fn fixture_owner_observation(
    endpoint: EndpointKey,
    agent: &str,
    session: Option<&str>,
    owner_generation: &str,
) -> VerifiedSender {
    let mut sender = fixture_sender_from_key(endpoint, Some(agent), session);
    if session.is_none() {
        sender.party.identity_tier = Some("backend_owner_verified_only".into());
        sender.identity["tier"] = "backend_owner_verified_only".into();
    }
    // Opaque stand-in for a native owner proof, not a birth field supplied by Rex.
    sender.identity["owner_generation"] = owner_generation.into();
    sender
}

#[cfg(test)]
pub(crate) fn fixture_intent_sender(id: &str) -> VerifiedSender {
    let mut sender = fixture_sender(id, Some("pi"), Some("saved-S"));
    sender.party.session_provenance = Some("restored_intent".into());
    sender.identity["provenance"] = serde_json::json!("restored_intent");
    sender
}

#[cfg(test)]
pub(crate) fn fixture_large_display_sender() -> VerifiedSender {
    let mut sender = fixture_sender("a", Some("pi"), Some("S"));
    sender.party.cwd = Some("x".repeat(crate::core::MAX_REPLY_BYTES));
    sender
}
