use super::{
    native::{self, Snapshot},
    placement::{select_root, unverified, Candidate},
    rex_owner::{classify, records, reported_session, AgentKind, Classification},
    LocalIngress, VerifiedSender,
};
use crate::{
    adapters::rex::{endpoint_key, PinnedTerminal, RexAdapter},
    core::{message::SendError, protocol::Method},
};
use serde_json::{json, Value};
use tokio::{net::UnixStream, time::Instant};

pub struct RexIngress {
    backend: RexAdapter,
}

#[derive(Clone, Debug)]
pub(crate) struct RexSenderPin {
    pub terminal: PinnedTerminal,
    pub caller: Snapshot,
}

impl RexIngress {
    pub fn new(backend: RexAdapter) -> Self {
        Self { backend }
    }

    pub(super) async fn prove(
        &self,
        caller: Snapshot,
        method: &Method,
        deadline: Instant,
    ) -> Result<VerifiedSender, SendError> {
        let scope_only = match method {
            Method::Whoami | Method::Inbox { agent: None, .. } => true,
            Method::Submit(_) | Method::Reconcile { .. } => false,
            _ => return Err(unverified()),
        };
        let uid = unsafe { libc::geteuid() };
        if caller.uid != uid || uid == 0 || native::snapshot(caller.principal.pid) != Some(caller) {
            return Err(unverified());
        }
        let (server, catalog) = self.backend.inventory(deadline).await?;
        let mut roots = Vec::new();
        let mut missing = false;
        for (index, route) in catalog.routes().iter().enumerate() {
            match self.backend.root(route, &server, deadline).await? {
                Some(root) => roots.push(Candidate { index, fact: root }),
                None => missing = true,
            }
        }
        let index = select_root(caller, &roots, uid, native::snapshot).map_err(|e| {
            if missing {
                unverified()
            } else {
                e
            }
        })?;
        let root = roots
            .iter()
            .find(|entry| entry.index == index)
            .ok_or_else(unverified)?
            .fact;
        let route = catalog.routes().get(index).ok_or_else(unverified)?;
        let endpoint = endpoint_key(&server.record.epoch, route, root);
        let mut party = endpoint.party(None);
        party.identity_tier = Some("endpoint_verified".into());
        let mut owner_birth = None;
        let mut pin = None;

        if !scope_only {
            let status = self.backend.program_status(route, deadline).await?;
            let class = classify(Some(caller), root, uid, &status, native::snapshot)?;
            let reports = self.backend.resume_records(route, deadline).await?;
            match &class {
                Classification::Plain => {
                    // Missing owner metadata cannot downgrade an endpoint that
                    // still has a backend-reported agent session.
                    if records(&reports)?.iter().any(|r| r.get("source").is_none()) {
                        return Err(unverified());
                    }
                }
                Classification::Agent(owner) => {
                    let seen = reported_session(owner.agent, owner.native.principal.pid, &reports)?;
                    if owner.agent == AgentKind::Codex {
                        // The later managed SessionStart entry is the only G05
                        // producer; a bare Codex owner never becomes a sender.
                        return Err(unverified());
                    }
                    let session = seen.ok_or_else(unverified)?;
                    let agent = owner.agent.label();
                    owner_birth = Some(owner.native.principal.start_time);
                    party.agent = Some(agent.into());
                    party.identity_tier = Some("backend_session_verified".into());
                    party.session_provenance = Some("reported_live".into());
                    party.agent_session = Some(
                        json!({"agent":agent,"source":"rex:program_resume","kind":session.kind,"value":session.value}),
                    );
                }
            }
            let current = self.backend.program_status(route, deadline).await?;
            let current_class = classify(Some(caller), root, uid, &current, native::snapshot)?;
            if current_class != class {
                return Err(unverified());
            }
            if let Classification::Agent(owner) = &class {
                let current = self.backend.resume_records(route, deadline).await?;
                let still_live =
                    reported_session(owner.agent, owner.native.principal.pid, &current)?;
                if !still_live.is_some_and(|session| {
                    same_backend_session(party.agent_session.as_ref(), &session)
                }) {
                    return Err(unverified());
                }
            }
            pin = Some(RexSenderPin {
                terminal: PinnedTerminal {
                    route: route.clone(),
                    root,
                    owner: class,
                },
                caller,
            });
        }

        if self.backend.root(route, &server, deadline).await? != Some(root)
            || self.backend.observe_server(deadline).await? != server
            || native::snapshot(caller.principal.pid) != Some(caller)
            || Instant::now() >= deadline
        {
            return Err(unverified());
        }
        let identity = json!({"endpoint":endpoint,"agent":party.agent,"session":party.agent_session,
            "tier":party.identity_tier,"provenance":party.session_provenance,"owner_generation":owner_birth});
        let sender = VerifiedSender {
            rex: pin,
            endpoint,
            party,
            identity,
        };
        sender.validate_policy()?;
        Ok(sender)
    }
}

fn same_backend_session(value: Option<&Value>, session: &super::rex_owner::Session) -> bool {
    value.is_some_and(|value| value["kind"] == session.kind && value["value"] == session.value)
}

impl LocalIngress for RexIngress {
    async fn caller(
        &self,
        stream: &UnixStream,
        method: &Method,
    ) -> Result<VerifiedSender, SendError> {
        #[cfg(target_os = "linux")]
        {
            let capture = super::linux::kernel_peer(stream).map_err(|_| unverified())?;
            self.prove(capture, method, RexAdapter::deadline()).await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (stream, method);
            self.backend.observe_server(RexAdapter::deadline()).await?;
            Err(unverified())
        }
    }
}
