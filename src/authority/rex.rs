use super::{
    native::{self, Snapshot},
    placement::{excludes_unproven_root, select_root, unverified, Candidate},
    rex_owner::{reported_kind, Classification},
    rex_pins::{classify, refuse_pinned_ancestor, PinAttempt, PinStorage},
    LocalIngress, VerifiedSender,
};
use crate::{
    adapters::{
        rex::{
            catalog::{Catalog, Route},
            endpoint_key, missing_block, LiveServer, PinnedTerminal, RexAdapter, RootObservation,
        },
        Topology, UnavailableReason, UnavailableTerminal,
    },
    core::{
        endpoint::EndpointKey, header::format_local_party, message::SendError, protocol::Method,
        selector::short_id,
    },
    store::{db::DbError, owner_pins::Retirement, writer::Writer},
};
use serde_json::{json, Value};
use std::{future::Future, time::Duration};
use tokio::{
    sync::watch,
    time::{timeout_at, Instant},
};

const INBOX_KIND_LIMIT: Duration = Duration::from_millis(150);

pub struct RexIngress(IngressState<RexAdapter>);

#[cfg(test)]
pub(crate) async fn fixture_read_sender(
    backend: RexAdapter,
    caller: Snapshot,
) -> Result<VerifiedSender, SendError> {
    fixture_read_sender_for(backend, caller, &Method::WhoamiView).await
}

#[cfg(test)]
pub(crate) async fn fixture_read_sender_for(
    backend: RexAdapter,
    caller: Snapshot,
    method: &Method,
) -> Result<VerifiedSender, SendError> {
    RexIngress::new(backend)
        .prove(caller, method, RexAdapter::deadline())
        .await
}

struct IngressState<B> {
    backend: B,
    pins: PinStorage,
}

trait Observations: Send + Sync {
    fn observe_server(
        &mut self,
        deadline: Instant,
    ) -> impl Future<Output = Result<LiveServer, SendError>> + Send;
    fn inventory(
        &mut self,
        deadline: Instant,
    ) -> impl Future<Output = Result<(LiveServer, Catalog), SendError>> + Send;
    fn root(
        &mut self,
        route: &Route,
        server: &LiveServer,
        deadline: Instant,
    ) -> impl Future<Output = Result<RootObservation, SendError>> + Send;
    fn program_status(
        &mut self,
        route: &Route,
        deadline: Instant,
    ) -> impl Future<Output = Result<Value, SendError>> + Send;
    fn native(&self, pid: u32) -> Option<Snapshot>;
    fn cwd(&self, _route: &Route, _caller_pid: u32) -> Option<String> {
        None
    }
}

impl Observations for crate::adapters::rex::ReadScope<'_> {
    async fn observe_server(&mut self, deadline: Instant) -> Result<LiveServer, SendError> {
        crate::adapters::rex::ReadScope::observe_server(self, deadline).await
    }
    async fn inventory(&mut self, deadline: Instant) -> Result<(LiveServer, Catalog), SendError> {
        crate::adapters::rex::ReadScope::inventory(self, deadline).await
    }
    async fn root(
        &mut self,
        route: &Route,
        server: &LiveServer,
        deadline: Instant,
    ) -> Result<RootObservation, SendError> {
        crate::adapters::rex::ReadScope::observe_root(self, route, server, deadline).await
    }
    async fn program_status(
        &mut self,
        route: &Route,
        deadline: Instant,
    ) -> Result<Value, SendError> {
        crate::adapters::rex::ReadScope::program_status(self, route, deadline).await
    }
    fn native(&self, pid: u32) -> Option<Snapshot> {
        native::snapshot(pid)
    }
    fn cwd(&self, route: &Route, caller_pid: u32) -> Option<String> {
        crate::adapters::rex::ReadScope::cwd(self, route, Some(caller_pid))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RexSenderPin {
    pub terminal: PinnedTerminal,
    pub caller: Snapshot,
    pub(crate) refusal_store: PinStorage,
}

impl RexSenderPin {
    pub(crate) async fn check_plain_owner(
        &self,
        endpoint: &EndpointKey,
        deadline: Instant,
    ) -> Result<(), SendError> {
        self.refusal_store
            .check_plain(endpoint, None, deadline, |pins| {
                refuse_pinned_ancestor(pins, self.caller, self.terminal.root, native::snapshot)
            })
            .await
    }
}

impl RexIngress {
    pub fn new(backend: RexAdapter) -> Self {
        Self(IngressState {
            pins: backend.pins.clone(),
            backend,
        })
    }

    pub(crate) fn attach_writer(&self, writer: Writer) -> Result<(), DbError> {
        self.0.pins.attach(writer)
    }

    pub(super) async fn prove(
        &self,
        caller: Snapshot,
        method: &Method,
        deadline: Instant,
    ) -> Result<VerifiedSender, SendError> {
        let mut scope = self.0.backend.read_scope(deadline).await?;
        let result = prove(&mut scope, &self.0.pins, caller, method, deadline).await;
        scope.close().await;
        result
    }
}

async fn same_root(
    backend: &mut impl Observations,
    route: &Route,
    server: &LiveServer,
    root: Snapshot,
    deadline: Instant,
) -> Result<bool, SendError> {
    Ok(
        matches!(backend.root(route, server, deadline).await?, RootObservation::Proven(now) if now == root),
    )
}

pub(crate) async fn observe_rex_target(
    backend: &mut crate::adapters::rex::ReadScope<'_>,
    route: &Route,
    server: &LiveServer,
    deadline: Instant,
) -> Result<PinnedTerminal, SendError> {
    let pins = backend.pins().clone();
    observe_target(backend, &pins, route, server, deadline).await
}

pub(crate) async fn observe_rex_topology(
    backend: &mut crate::adapters::rex::ReadScope<'_>,
    routes: &[Route],
    server: &LiveServer,
    deadline: Instant,
) -> Result<Topology, SendError> {
    let pins = backend.pins().clone();
    observe_topology(backend, &pins, routes, server, deadline).await
}

async fn observe_topology(
    backend: &mut impl Observations,
    pins: &PinStorage,
    routes: &[Route],
    server: &LiveServer,
    deadline: Instant,
) -> Result<Topology, SendError> {
    let mut observed = Vec::with_capacity(routes.len());
    let mut unavailable = Vec::new();
    let mut unavailable_kinds = std::collections::HashMap::new();
    for route in routes {
        let omitted = |reason| UnavailableTerminal {
            endpoint: route.block.clone(),
            pane: format!("{}/rex/{}", server.record.epoch.host_id, route.block),
            reason,
        };
        let Some(root) = roster_read(backend.root(route, server, deadline).await)? else {
            unavailable.push(omitted(UnavailableReason::Closed));
            continue;
        };
        let root = match root {
            RootObservation::Proven(root) => root,
            RootObservation::NoChild => {
                unavailable.push(omitted(UnavailableReason::NoLiveProcess));
                continue;
            }
            RootObservation::Unproven(_) => {
                unavailable.push(omitted(UnavailableReason::RootUnproven));
                continue;
            }
        };
        let Some(status) = roster_read(backend.program_status(route, deadline).await)? else {
            unavailable.push(omitted(UnavailableReason::Closed));
            continue;
        };
        let key = endpoint_key(&server.record.epoch, route, root);
        let (owner, pin) = match pins.observe(&key, root, None, &status, |pid| backend.native(pid))
        {
            Ok(observation) => observation,
            Err(_) => {
                if let Some(kind) = reported_kind(&status) {
                    unavailable_kinds.insert(route.block.clone(), kind);
                }
                unavailable.push(omitted(UnavailableReason::OwnerUnverified));
                continue;
            }
        };
        let terminal = PinnedTerminal {
            route: route.clone(),
            root,
            owner,
        };
        let Some(unchanged) =
            roster_read(same_root(backend, route, server, terminal.root, deadline).await)?
        else {
            if let Classification::Agent(owner) = &terminal.owner {
                unavailable_kinds.insert(route.block.clone(), owner.agent.label());
            }
            unavailable.push(omitted(UnavailableReason::Closed));
            continue;
        };
        if !unchanged {
            if let Classification::Agent(owner) = &terminal.owner {
                unavailable_kinds.insert(route.block.clone(), owner.agent.label());
            }
            unavailable.push(omitted(UnavailableReason::RootChanged));
            continue;
        }
        observed.push((terminal, pin));
    }
    if backend.observe_server(deadline).await? != *server {
        return Err(target_unavailable());
    }
    // A global abort drops staged pins and queues verified negative evidence.
    // Omitted routes do not prevent surviving owners from reaching storage;
    // their agent labels still wait for durable acknowledgment.
    let mut rows = Vec::with_capacity(routes.len());
    for (terminal, pin) in observed {
        let key = endpoint_key(&server.record.epoch, &terminal.route, terminal.root);
        let mut party = key.party(None);
        if let Classification::Agent(owner) = terminal.owner {
            if pin.persist(Retirement::default(), deadline).await.is_ok() {
                party.agent = Some(owner.agent.label().into());
            } else {
                party.identity_verification = Some("unverified".into());
            }
        } else if pins.check_plain_terminal(&key, deadline).await.is_err() {
            party.identity_verification = Some("unverified".into());
        }
        rows.push(party);
    }
    if Instant::now() >= deadline {
        return Err(target_unavailable());
    }
    Ok(Topology {
        participants: rows,
        unavailable,
        unavailable_kinds,
    })
}

fn roster_read<T>(result: Result<T, SendError>) -> Result<Option<T>, SendError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if missing_block(
                error
                    .context
                    .as_ref()
                    .and_then(|context| context["rex_operation"].as_str())
                    .unwrap_or(""),
                &error,
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn target_unavailable() -> SendError {
    SendError {
        code: "backend_unavailable".into(),
        message: "Rex could not establish the selected terminal's current generation and owner"
            .into(),
        context: None,
    }
}

async fn read_terminal<'a>(
    backend: &mut impl Observations,
    pins: &'a PinStorage,
    route: &Route,
    server: &LiveServer,
    deadline: Instant,
) -> Result<(PinnedTerminal, PinAttempt<'a>), SendError> {
    let RootObservation::Proven(root) = backend.root(route, server, deadline).await? else {
        return Err(target_unavailable());
    };
    let status = backend.program_status(route, deadline).await?;
    let key = endpoint_key(&server.record.epoch, route, root);
    let (owner, pin) = pins
        .observe(&key, root, None, &status, |pid| backend.native(pid))
        .map_err(|_| target_unavailable())?;
    Ok((
        PinnedTerminal {
            route: route.clone(),
            root,
            owner,
        },
        pin,
    ))
}

async fn observe_target(
    backend: &mut impl Observations,
    pins: &PinStorage,
    route: &Route,
    server: &LiveServer,
    deadline: Instant,
) -> Result<PinnedTerminal, SendError> {
    let (terminal, pin) = read_terminal(backend, pins, route, server, deadline).await?;
    let key = endpoint_key(&server.record.epoch, route, terminal.root);
    let lost = pins.lost_retirement_candidates(&key);
    let retired = if pin.needs_write() {
        pins.retirement(&key, deadline).await.unwrap_or_default()
    } else {
        Retirement::default()
    };
    if !same_root(backend, route, server, terminal.root, deadline).await?
        || ((!retired.is_empty() || !lost.is_empty())
            && backend.observe_server(deadline).await? != *server)
    {
        return Err(target_unavailable());
    }
    pins.retire_losses(lost);
    if terminal.owner == Classification::Plain {
        pins.check_plain_terminal(&key, deadline).await?;
    }
    pin.persist(retired, deadline).await?;
    Ok(terminal)
}

async fn prove(
    backend: &mut impl Observations,
    pins: &PinStorage,
    caller: Snapshot,
    method: &Method,
    deadline: Instant,
) -> Result<VerifiedSender, SendError> {
    let scope_only = match method {
        Method::Inbox { agent: None, .. } | Method::InboxView { agent: None, .. } => true,
        Method::Submit(_) | Method::Reconcile { .. } | Method::Whoami | Method::WhoamiView => false,
        _ => return Err(unverified()),
    };
    let uid = unsafe { libc::geteuid() };
    if caller.uid != uid || uid == 0 || backend.native(caller.principal.pid) != Some(caller) {
        return Err(unverified());
    }
    let (server, catalog) = backend.inventory(deadline).await?;
    let mut roots = Vec::new();
    for (index, route) in catalog.routes().iter().enumerate() {
        match backend.root(route, &server, deadline).await? {
            RootObservation::Proven(root) => roots.push(Candidate { index, fact: root }),
            RootObservation::NoChild => {}
            RootObservation::Unproven(pid)
                if excludes_unproven_root(caller, pid, |pid| backend.native(pid)) => {}
            RootObservation::Unproven(_) => return Err(unverified()),
        }
    }
    let index = select_root(caller, &roots, uid, |pid| backend.native(pid))?;
    let root = roots
        .iter()
        .find(|entry| entry.index == index)
        .ok_or_else(unverified)?
        .fact;
    let route = catalog.routes().get(index).ok_or_else(unverified)?;
    let endpoint = endpoint_key(&server.record.epoch, route, root);
    let mut party = endpoint.party(None);
    let mut owner_birth = None;
    let mut pin = None;
    let mut plain_retirement = None;
    let mut plain_losses = Vec::new();

    if !scope_only {
        let status = backend.program_status(route, deadline).await?;
        let (class, observed_pin) =
            pins.observe(&endpoint, root, Some(caller), &status, |pid| {
                backend.native(pid)
            })?;
        // Optional retirement never gates an exact pin. Its candidates
        // still precede the fresh recheck used to retire any scope.
        let losses = pins.lost_retirement_candidates(&endpoint);
        if matches!(class, Classification::Agent(_)) {
            let retired = if observed_pin.needs_write() {
                pins.retirement(&endpoint, deadline)
                    .await
                    .unwrap_or_default()
            } else {
                Retirement::default()
            };
            if (!retired.is_empty() || !losses.is_empty())
                && (!same_root(backend, route, &server, root, deadline).await?
                    || backend.observe_server(deadline).await? != server)
            {
                return Err(unverified());
            }
            pins.retire_losses(losses);
            // Preserve an observed agent owner for the existing plain-pane
            // refusal checks if status subsequently clears.
            observed_pin.persist(retired, deadline).await?;
        } else {
            plain_retirement = pins.retirement(&endpoint, deadline).await.ok();
            plain_losses = losses;
        }
        if let Classification::Agent(owner) = &class {
            owner_birth = Some(owner.native.principal.start_time);
            party.agent = Some(owner.agent.label().into());
        }
        let current = backend.program_status(route, deadline).await?;
        let (current_class, current_pin) =
            pins.observe(&endpoint, root, None, &current, |pid| backend.native(pid))?;
        current_pin.check_capacity()?;
        drop(current_pin);
        if current_class != class {
            return Err(unverified());
        }
        pin = Some(RexSenderPin {
            terminal: PinnedTerminal {
                route: route.clone(),
                root,
                owner: class,
            },
            caller,
            refusal_store: pins.clone(),
        });
    }

    if !same_root(backend, route, &server, root, deadline).await?
        || backend.observe_server(deadline).await? != server
        || backend.native(caller.principal.pid) != Some(caller)
        || Instant::now() >= deadline
    {
        return Err(unverified());
    }
    if let Some(pin) = &pin {
        match &pin.terminal.owner {
            Classification::Plain => {
                pins.retire_losses(plain_losses);
                pins.check_plain(&endpoint, plain_retirement, deadline, |pins| {
                    refuse_pinned_ancestor(pins, caller, root, |pid| backend.native(pid))
                })
                .await?;
            }
            Classification::Agent(owner)
                if backend.native(owner.native.principal.pid) != Some(owner.native) =>
            {
                return Err(unverified())
            }
            Classification::Agent(_) => {}
        }
    }
    party.cwd = backend.cwd(route, caller.principal.pid);
    crate::adapters::rex::metadata::git(&mut party, deadline).await;
    let presentation = matches!(method, Method::Submit(_) | Method::WhoamiView)
        .then(|| catalog.presentation(route));
    if Instant::now() >= deadline {
        return Err(unverified());
    }
    let inbox_heading = if matches!(method, Method::InboxView { agent: None, .. }) {
        // The inbox scope is already proved. A local kind read only decorates
        // the heading and never observes or persists an owner pin.
        let cutoff = deadline.min(Instant::now() + INBOX_KIND_LIMIT);
        let class = match timeout_at(cutoff, backend.program_status(route, cutoff)).await {
            Ok(Ok(status)) if Instant::now() < cutoff => {
                classify(Some(caller), root, uid, &status, |pid| backend.native(pid)).ok()
            }
            _ => None,
        };
        let kind = match class {
            Some(Classification::Agent(owner)) => owner.agent.label(),
            Some(Classification::Plain) => "plain",
            None => "unverified",
        };
        let selector = catalog
            .suffix(&route.block)
            .unwrap_or_else(|| short_id(&route.block));
        Some(format_local_party(kind, &selector, Some(&route.label)))
    } else {
        None
    };
    let identity = json!({"endpoint":endpoint,"agent":party.agent,"owner_generation":owner_birth});
    let sender = VerifiedSender {
        rex: pin,
        endpoint,
        party,
        identity,
        presentation,
        inbox_heading,
    };
    sender.validate_policy()?;
    Ok(sender)
}

#[cfg(test)]
impl<B: Observations + Clone> IngressState<B> {
    async fn prove(
        &self,
        caller: Snapshot,
        method: &Method,
        deadline: Instant,
    ) -> Result<VerifiedSender, SendError> {
        prove(
            &mut self.backend.clone(),
            &self.pins,
            caller,
            method,
            deadline,
        )
        .await
    }
}

impl LocalIngress for RexIngress {
    async fn observe_until(&self, stop: watch::Receiver<bool>) {
        self.0.pins.retry_until(stop).await;
    }

    async fn caller(
        &self,
        peer: &super::UnixCaller,
        method: &Method,
    ) -> Result<VerifiedSender, SendError> {
        #[cfg(target_os = "linux")]
        {
            let current = || {
                peer.peer
                    .as_ref()
                    .and_then(super::linux::PinnedPeer::current)
            };
            let capture = current().ok_or_else(unverified)?;
            let deadline = RexAdapter::deadline();
            let sender = self.prove(capture, method, deadline).await?;
            if current() != Some(capture) {
                return Err(unverified());
            }
            Ok(sender)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (peer, method);
            self.0
                .backend
                .observe_server(RexAdapter::deadline())
                .await?;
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

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::fixture_prove_cleared_owner;
