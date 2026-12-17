use super::{mismatch, Context, Scope};
use crate::{
    adapters::{rex::link::CarrierSocket, InputEffect, ProgramStatus},
    bridge::{
        wire::{self, CarrierIds, PeerEffect, Phase, Request, Response},
        PeerDestination, PeerFailure, PeerMessage, PeerQuery, PeerReconciliation, ReceiptBinding,
    },
    core::{
        message::SendError,
        presentation::{PanePresentation, Roster},
        TARGET_SLOT_LIMIT,
    },
};
use tokio::time::Instant;

#[derive(Clone, Debug)]
pub struct Announcement {
    pub(super) local: Scope,
    pub(super) carrier: CarrierIds,
    pub(super) peer: Scope,
}

impl Announcement {
    pub fn scope(&self) -> &Scope {
        &self.peer
    }

    pub(crate) fn carrier(&self) -> &CarrierIds {
        &self.carrier
    }
}

pub struct OriginExchange {
    socket: CarrierSocket,
    context: Context,
    peer: Scope,
}

pub struct ResolvedExchange {
    link: OriginExchange,
    destination: PeerDestination,
    resolved_at: Instant,
    presentation: Option<PanePresentation>,
}

pub struct ReceivedEffect {
    pub(crate) disposition: PeerEffect,
    pub(crate) status_override: Option<ProgramStatus>,
    pub(crate) status_unavailable: bool,
    pub(crate) enter_withheld: bool,
}

impl OriginExchange {
    #[cfg(test)]
    pub(crate) fn fixture_read_wakes(&mut self) -> tokio::sync::watch::Receiver<usize> {
        self.socket.fixture_read_wakes()
    }

    pub fn peer(&self) -> &Scope {
        &self.peer
    }

    pub(crate) fn session(&self) -> &str {
        &self.context.carrier.session
    }

    pub(crate) fn carrier(&self) -> &CarrierIds {
        &self.context.carrier
    }

    pub(crate) fn context(&self) -> &Context {
        &self.context
    }

    pub async fn open(
        mut socket: CarrierSocket,
        context: Context,
        announcement: Option<&Announcement>,
        deadline: Instant,
    ) -> Result<Self, SendError> {
        let peer = if let Some((host, instance)) = &context.independently_observed_rex {
            Scope {
                host_id: host.clone(),
                rex_instance_id: instance.clone(),
                zynk_instance_id: context.peer_instance.clone(),
            }
        } else {
            announcement
                .filter(|seen| {
                    seen.local == context.local
                        && seen.carrier == context.carrier
                        && seen.peer.zynk_instance_id == context.peer_instance
                })
                .map(|seen| seen.peer.clone())
                .ok_or_else(|| SendError {
                    code: "backend_host_unreachable".into(),
                    message: "the attached Rex carrier has no current origin announcement".into(),
                    context: None,
                })?
        };
        if socket.carrier() != &context.carrier {
            return Err(mismatch());
        }
        socket
            .write_request(&Request::Hello(context.hello_to(peer.clone())), deadline)
            .await?;
        match socket.read_response(deadline).await? {
            Response::Hello(hello) => {
                if context.observe_hello(&socket, hello)?.peer() != &peer {
                    return Err(mismatch());
                }
            }
            Response::Refused(error) => return Err(pre_dispatch_refusal(error)),
            _ => return Err(mismatch()),
        }
        Ok(Self {
            socket,
            context,
            peer,
        })
    }

    pub async fn resolve(
        mut self,
        selector: String,
        deadline: Instant,
    ) -> Result<ResolvedExchange, SendError> {
        let request = Request::Resolve { selector };
        Phase::Ready.advance(&request)?;
        self.socket.write_request(&request, deadline).await?;
        let response = self.socket.read_response(deadline).await?;
        let resolved_at = Instant::now();
        let destination = match response {
            Response::Resolved { key, party }
                if key.backend == "rex"
                    && key.backend_host_id == self.peer.host_id
                    && key.backend_instance_id == self.peer.rex_instance_id =>
            {
                PeerDestination::checked(key, *party)
                    .and_then(|target| target.with_peer_store(self.peer.zynk_instance_id.clone()))
                    .map_err(invalid)?
            }
            Response::Refused(error) => return Err(pre_dispatch_refusal(error)),
            _ => return Err(mismatch()),
        };
        let destination = destination.with_channel_audit(serde_json::json!({
            "rex_carrier":self.context.carrier,
            "local_forwarder":self.socket.native_audit(),
            "local_rex":{
                "host_id":self.context.local.host_id,
                "instance_id":self.context.local.rex_instance_id
            },
            "destination_announced":self.peer,
            "destination_rex_independently_observed":self.context.independently_observed_rex.is_some()
        }));
        Ok(ResolvedExchange {
            link: self,
            destination,
            resolved_at,
            presentation: None,
        })
    }

    pub(crate) async fn roster(
        mut self,
        blocks: Option<Vec<String>>,
        deadline: Instant,
    ) -> Result<(String, Roster), SendError> {
        let request = Request::Roster { blocks };
        Phase::Ready.advance(&request)?;
        self.socket.write_request(&request, deadline).await?;
        match (self.socket.read_roster_response(deadline).await?, request) {
            (Response::Roster(roster), Request::Roster { blocks })
                if roster.valid_for(&self.peer.host_id, blocks.as_deref()) =>
            {
                Ok((self.peer.host_id, roster))
            }
            (Response::Refused(error), _) => Err(pre_dispatch_refusal(error)),
            _ => Err(mismatch()),
        }
    }

    pub async fn query(
        mut self,
        recorded: PeerReconciliation,
        deadline: Instant,
    ) -> Result<(PeerQuery, ReceivedEffect), PeerFailure> {
        let PeerReconciliation { key, binding } = recorded;
        wire::check_query(&key, &self.context.local, &self.peer)
            .map_err(PeerFailure::BeforeDispatch)?;
        self.socket
            .write_request(&Request::Query { key: key.clone() }, deadline)
            .await
            .map_err(|_| PeerFailure::Unknown)?;
        match self.socket.read_response(deadline).await {
            Ok(Response::Outcome(receipt)) => checked_outcome(key, &binding, receipt),
            _ => Err(PeerFailure::Unknown),
        }
    }
}

impl ResolvedExchange {
    pub(crate) fn with_presentation(mut self, hint: Option<PanePresentation>) -> Self {
        self.presentation = hint;
        self
    }

    #[cfg(test)]
    pub(crate) fn fixture_deadline(&self) -> Instant {
        self.resolved_at + TARGET_SLOT_LIMIT
    }
    #[cfg(test)]
    pub(crate) fn fixture_read_wakes(&mut self) -> tokio::sync::watch::Receiver<usize> {
        self.link.socket.fixture_read_wakes()
    }

    pub async fn submit(
        mut self,
        copy: PeerMessage,
        effect: InputEffect,
        deadline: Instant,
    ) -> Result<(PeerQuery, ReceivedEffect), PeerFailure> {
        let deadline = deadline.min(self.resolved_at + TARGET_SLOT_LIMIT);
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(TARGET_SLOT_LIMIT);
        let remaining_ms = u32::try_from(remaining.as_millis()).unwrap_or(0);
        if remaining_ms == 0 {
            return Err(PeerFailure::BeforeDispatch(SendError {
                code: "deadline_exceeded".into(),
                message: "origin slot expired before Submit; no peer input was attempted".into(),
                context: None,
            }));
        }
        let party_matches = matches!(
            (serde_json::to_value(&copy.to), serde_json::to_value(self.destination.party())),
            (Ok(copy), Ok(expected)) if copy == expected
        );
        if &copy.target != self.destination.key() || !party_matches {
            return Err(PeerFailure::BeforeDispatch(invalid(
                "copy target does not match this Resolve",
            )));
        }
        wire::check_copy_scope(&copy, &self.link.context.local, &self.link.peer)
            .map_err(PeerFailure::BeforeDispatch)?;
        let key = copy.query().map_err(|_| {
            PeerFailure::BeforeDispatch(invalid("cannot encode the declared peer copy"))
        })?;
        let binding = ReceiptBinding::from(&copy);
        let presentation = self
            .presentation
            .take()
            .filter(|hint| hint.valid_for(&copy.source.endpoint_id));
        let request = Request::Submit {
            remaining_ms,
            fingerprint: key.fingerprint.clone(),
            copy: Box::new(copy),
            presentation,
        };
        if let Err(error) = self
            .link
            .socket
            .write_dispatch(request, deadline, &effect)
            .await
        {
            return Err(if effect.has_written() {
                PeerFailure::Unknown
            } else {
                PeerFailure::BeforeDispatch(error)
            });
        }
        match self.link.socket.read_response(deadline).await {
            Ok(Response::Outcome(receipt)) => checked_outcome(key, &binding, receipt),
            Ok(Response::Refused(error)) if known_refusal(&error) => {
                Err(PeerFailure::Refused(project_peer_refusal(error)))
            }
            _ => Err(PeerFailure::Unknown),
        }
    }

    pub fn destination(&self) -> &PeerDestination {
        &self.destination
    }
}

fn checked_outcome(
    key: PeerQuery,
    binding: &ReceiptBinding,
    receipt: wire::Receipt,
) -> Result<(PeerQuery, ReceivedEffect), PeerFailure> {
    let status_override = receipt
        .result
        .get("status_override")
        .map(|status| serde_json::from_value(status.clone()))
        .transpose()
        .map_err(|_| PeerFailure::Unknown)?;
    let status_unavailable = receipt.result["context"]["status_unavailable"] == true;
    let enter_withheld = receipt.result["error"]["context"]["enter_withheld"] == true;
    let disposition =
        match wire::check_receipt(&key, binding, receipt).map_err(|_| PeerFailure::Unknown)? {
            PeerEffect::Refused(error) => PeerEffect::Refused(project_peer_refusal(error)),
            effect => effect,
        };
    Ok((
        key,
        ReceivedEffect {
            disposition,
            status_override,
            status_unavailable,
            enter_withheld,
        },
    ))
}

fn invalid(message: &str) -> SendError {
    SendError {
        code: "peer_record_invalid".into(),
        message: message.into(),
        context: None,
    }
}

fn usable_error(error: &SendError) -> bool {
    !error.code.is_empty()
        && error.code.len() <= 64
        && error
            .code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !error.message.is_empty()
        && error.message.len() <= 16 * 1024
        && error.code != "delivery_unknown"
}

fn known_refusal(error: &SendError) -> bool {
    usable_error(error)
        && error
            .context
            .as_ref()
            .is_some_and(|ctx| ctx["effect"] == "not_submitted")
}

fn pre_dispatch_refusal(error: SendError) -> SendError {
    if usable_error(&error) {
        project_peer_refusal(error)
    } else {
        mismatch()
    }
}

fn project_peer_refusal(mut error: SendError) -> SendError {
    let mut context = match error.context.take() {
        Some(serde_json::Value::Object(fields)) => fields,
        _ => Default::default(),
    };
    let translated = match error.code.as_str() {
        "backend_unavailable" => Some("backend_host_unreachable"),
        "backend_unsupported" => Some("backend_host_unsupported"),
        _ => None,
    };
    // Only the origin can assign the scope of a destination backend refusal.
    context.remove("peer_code");
    if let Some(code) = translated {
        context.insert(
            "peer_code".into(),
            std::mem::replace(&mut error.code, code.into()).into(),
        );
    }
    error.context = (!context.is_empty()).then(|| {
        crate::core::peer_fields::bound_refusal_context(serde_json::Value::Object(context))
    });
    error
}

#[cfg(test)]
mod tests;
