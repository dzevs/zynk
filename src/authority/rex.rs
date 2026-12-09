use super::{
    codex::{self, Bindings},
    native::{self, Snapshot},
    placement::{select_root, unverified, Candidate},
    rex_owner::{classify, records, reported_session, AgentKind, Classification},
    LocalIngress, VerifiedSender,
};
#[cfg(target_os = "linux")]
use crate::core::protocol::CODEX_HOOK_LIMIT;
use crate::{
    adapters::rex::{endpoint_key, PinnedTerminal, RexAdapter, RexChange, RexChanges},
    core::{message::SendError, protocol::Method},
};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{net::UnixStream, sync::watch, time::Instant};

pub struct RexIngress {
    backend: RexAdapter,
    bindings: Bindings,
}

#[derive(Clone, Debug)]
pub(crate) struct RexSenderPin {
    pub terminal: PinnedTerminal,
    pub caller: Snapshot,
    pub codex: Option<codex::Witness>,
}

impl RexIngress {
    pub fn new(backend: RexAdapter) -> Self {
        Self {
            backend,
            bindings: Bindings::default(),
        }
    }

    async fn reconcile_bindings(&self, change: RexChange) {
        let block = match &change {
            RexChange::Inventory => None,
            RexChange::Block(id) => Some(id.as_str()),
        };
        let bindings = self.bindings.active(block);
        if bindings.is_empty() {
            return;
        }
        let deadline = RexAdapter::deadline();
        let Ok((server, catalog)) = self.backend.inventory(deadline).await else {
            for binding in bindings {
                binding.revoke();
            }
            return;
        };
        for binding in bindings {
            let retained = async {
                let route = catalog
                    .routes()
                    .iter()
                    .find(|route| route.block == binding.endpoint.endpoint_id)?;
                let root = self.backend.root(route, &server, deadline).await.ok()??;
                if endpoint_key(&server.record.epoch, route, root) != binding.endpoint {
                    return None;
                }
                let status = self.backend.program_status(route, deadline).await.ok()?;
                let owner =
                    classify(None, root, server.native.uid, &status, native::snapshot).ok()?;
                let Classification::Agent(owner) = owner else {
                    return None;
                };
                if owner.agent != AgentKind::Codex || owner.native != binding.owner {
                    return None;
                }
                let reports = self.backend.resume_records(route, deadline).await.ok()?;
                reported_session(owner.agent, owner.native.principal.pid, &reports).ok()?;
                Some(())
            }
            .await;
            if retained.is_none() {
                binding.revoke();
            }
        }
    }

    async fn open_changes(&self) -> Result<RexChanges, SendError> {
        let deadline = RexAdapter::deadline();
        let first = self.backend.observe_server(deadline).await?;
        let changes = self.backend.changes()?;
        if !matches!(self.backend.observe_server(deadline).await, Ok(current) if current == first) {
            changes.close().await?;
            return Err(unverified());
        }
        Ok(changes)
    }

    async fn watch(&self, mut stop: watch::Receiver<bool>) {
        while !*stop.borrow() {
            let changes = tokio::select! {
                biased;
                _ = stop.changed() => return,
                changes = self.open_changes() => changes,
            };
            if let Ok(mut changes) = changes {
                loop {
                    let change = tokio::select! {
                        biased;
                        _ = stop.changed() => break,
                        change = changes.next_change() => change,
                    };
                    let Ok(change) = change else {
                        break;
                    };
                    tokio::select! {
                        biased;
                        _ = stop.changed() => break,
                        _ = self.reconcile_bindings(change) => (),
                    }
                }
                // A continuity loss never preserves stale hook evidence. Only
                // the exact still-current witnesses can be invalidated.
                for binding in self.bindings.active(None) {
                    binding.revoke();
                }
                if let Err(error) = changes.close().await {
                    tracing::warn!(code = %error.code, "could not close Rex event subscription");
                }
            } else {
                for binding in self.bindings.active(None) {
                    binding.revoke();
                }
            }
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                _ = tokio::time::sleep(Duration::from_millis(250)) => (),
            }
        }
    }

    pub(super) async fn prove(
        &self,
        caller: Snapshot,
        method: &Method,
        deadline: Instant,
    ) -> Result<VerifiedSender, SendError> {
        let scope_only = match method {
            Method::Whoami | Method::Inbox { agent: None, .. } => true,
            Method::Submit(_) | Method::Reconcile { .. } | Method::CodexSessionStart { .. } => {
                false
            }
            _ => return Err(unverified()),
        };
        let hook_session = match method {
            Method::CodexSessionStart { session_id } if codex::valid_session_id(session_id) => {
                Some(session_id.as_str())
            }
            Method::CodexSessionStart { .. } => return Err(unverified()),
            _ => None,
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
        let mut new_binding = None;

        if !scope_only {
            let status = self.backend.program_status(route, deadline).await?;
            let class = classify(Some(caller), root, uid, &status, native::snapshot)?;
            let observed = match &class {
                Classification::Agent(owner) if owner.agent == AgentKind::Codex => {
                    Some(owner.native)
                }
                _ => None,
            };
            self.bindings.observe(&endpoint, observed)?;
            let reports = self.backend.resume_records(route, deadline).await?;
            let mut codex = None;
            match &class {
                Classification::Plain => {
                    // Missing owner metadata cannot downgrade an endpoint that
                    // still has a backend-reported agent session.
                    if hook_session.is_some()
                        || records(&reports)?.iter().any(|r| r.get("source").is_none())
                    {
                        return Err(unverified());
                    }
                }
                Classification::Agent(owner) => {
                    let seen = reported_session(owner.agent, owner.native.principal.pid, &reports)?;
                    let (tier, source, kind, value) = if owner.agent == AgentKind::Codex {
                        let id = if let Some(id) = hook_session {
                            new_binding = Some((owner.native, id));
                            id.to_owned()
                        } else {
                            let current = self.bindings.lookup(&endpoint, owner.native)?;
                            let id = current.session.clone();
                            codex = Some(current);
                            id
                        };
                        ("hook_session_verified", "zynk:codex", "id", id)
                    } else {
                        if hook_session.is_some() {
                            return Err(unverified());
                        }
                        let session = seen.ok_or_else(unverified)?;
                        (
                            "backend_session_verified",
                            "rex:program_resume",
                            session.kind,
                            session.value,
                        )
                    };
                    let agent = owner.agent.label();
                    owner_birth = Some(owner.native.principal.start_time);
                    party.agent = Some(agent.into());
                    party.identity_tier = Some(tier.into());
                    party.session_provenance = Some("reported_live".into());
                    party.agent_session =
                        Some(json!({"agent":agent,"source":source,"kind":kind,"value":value}));
                }
            }
            let current = self.backend.program_status(route, deadline).await?;
            let current_class = classify(None, root, uid, &current, native::snapshot)?;
            let observed = match &current_class {
                Classification::Agent(owner) if owner.agent == AgentKind::Codex => {
                    Some(owner.native)
                }
                _ => None,
            };
            self.bindings.observe(&endpoint, observed)?;
            if current_class != class {
                return Err(unverified());
            }
            if let Classification::Agent(owner) = &class {
                let current = self.backend.resume_records(route, deadline).await?;
                let still_live =
                    reported_session(owner.agent, owner.native.principal.pid, &current)?;
                if owner.agent != AgentKind::Codex
                    && !still_live.is_some_and(|session| {
                        same_backend_session(party.agent_session.as_ref(), &session)
                    })
                {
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
                codex,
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
        if let Some((owner, id)) = new_binding {
            if native::snapshot(owner.principal.pid) != Some(owner) {
                return Err(unverified());
            }
            self.bindings
                .record(sender.endpoint(), owner, caller.principal, id)?;
        }
        if sender
            .rex_pin()
            .and_then(|pin| pin.codex.as_ref())
            .is_some_and(|codex| !codex.current())
        {
            return Err(unverified());
        }
        Ok(sender)
    }
}

fn same_backend_session(value: Option<&Value>, session: &super::rex_owner::Session) -> bool {
    value.is_some_and(|value| value["kind"] == session.kind && value["value"] == session.value)
}

impl LocalIngress for RexIngress {
    async fn observe_until(&self, stop: watch::Receiver<bool>) {
        self.watch(stop).await;
    }

    async fn caller(
        &self,
        stream: &UnixStream,
        method: &Method,
    ) -> Result<VerifiedSender, SendError> {
        #[cfg(target_os = "linux")]
        {
            let capture = super::linux::kernel_peer(stream).map_err(|_| unverified())?;
            let deadline = if matches!(method, Method::CodexSessionStart { .. }) {
                Instant::now() + CODEX_HOOK_LIMIT
            } else {
                RexAdapter::deadline()
            };
            self.prove(capture, method, deadline).await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (stream, method);
            self.backend.observe_server(RexAdapter::deadline()).await?;
            Err(unverified())
        }
    }

    #[cfg(target_os = "macos")]
    async fn mach_caller(
        &self,
        call: &mut super::darwin::MachCall,
        method: &Method,
    ) -> Result<VerifiedSender, SendError> {
        call.caller(self, method).await
    }
}
