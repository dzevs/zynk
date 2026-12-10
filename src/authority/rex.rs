use super::{
    codex::{self, Bindings},
    native::{self, Snapshot},
    placement::{checked_tree, excludes_unproven_root, select_root, unverified, Candidate},
    principal::TreePlacement,
    rex_owner::{classify, has_live_agent_report, reported_session, AgentKind, Classification},
    LocalIngress, VerifiedSender,
};
#[cfg(target_os = "linux")]
use crate::core::protocol::CODEX_HOOK_LIMIT;
use crate::{
    adapters::rex::{
        catalog::{Catalog, Route},
        endpoint_key, LiveServer, PinnedTerminal, RexAdapter, RexChange, RexChanges,
        RootObservation,
    },
    core::{
        endpoint::EndpointKey,
        message::{Party, SendError},
        protocol::Method,
    },
    store::{
        db::DbError,
        owner_pins::{OwnerPin, OwnerPins, Retirement},
        writer::Writer,
    },
};
use serde_json::{json, Value};
use std::{
    future::Future,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

pub struct RexIngress(IngressState<RexAdapter>);

struct IngressState<B> {
    backend: B,
    bindings: Bindings,
    pins: PinStorage,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PinStorage {
    writer: Arc<OnceLock<Writer>>,
    #[cfg(test)]
    without_writer: bool,
}

impl PinStorage {
    #[cfg(test)]
    pub(crate) fn fixture_without_writer() -> Self {
        Self {
            without_writer: true,
            ..Self::default()
        }
    }

    pub(crate) fn attach(&self, writer: Writer) -> Result<(), DbError> {
        self.writer.set(writer).map_err(|_| {
            DbError::new(
                "owner_pin_unavailable",
                "native owner custody writer already attached",
            )
        })
    }

    fn writer(&self) -> Result<Option<&Writer>, SendError> {
        if let Some(writer) = self.writer.get() {
            return Ok(Some(writer));
        }
        #[cfg(test)]
        if self.without_writer {
            return Ok(None);
        }
        Err(pin_error(DbError::new(
            "owner_pin_unavailable",
            "local owner pin writer is not attached",
        )))
    }

    async fn retirement(
        &self,
        key: &EndpointKey,
        deadline: Instant,
    ) -> Result<Retirement, SendError> {
        let Some(writer) = self.writer()? else {
            return Ok(Retirement::default());
        };
        pin_deadline(deadline, writer.owner_pin_retirement(key)).await
    }

    async fn request(
        &self,
        key: &EndpointKey,
        request: OwnerPins,
        retired: Retirement,
        deadline: Instant,
    ) -> Result<Vec<OwnerPin>, SendError> {
        let Some(writer) = self.writer()? else {
            return Ok(Vec::new());
        };
        pin_deadline(
            deadline,
            writer.owner_pins_with_retirement(key, request, retired),
        )
        .await
    }

    async fn remember(
        &self,
        key: &EndpointKey,
        owner: Snapshot,
        retired: Retirement,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let pin = OwnerPin::from_native(owner).map_err(pin_error)?;
        self.request(key, OwnerPins::Remember(pin), retired, deadline)
            .await?;
        Ok(())
    }

    pub(crate) async fn remember_on_refusal(
        &self,
        key: &EndpointKey,
        owner: Snapshot,
        deadline: Instant,
    ) {
        if let Err(error) = self
            .remember(key, owner, Retirement::default(), deadline)
            .await
        {
            tracing::warn!(code = %error.code, "could not record a refusal-only Rex owner pin");
        }
    }

    fn observe_replacement(&self, key: &EndpointKey, owner: Snapshot) {
        let record = || -> Result<(), SendError> {
            if let Some(writer) = self.writer()? {
                let pin = OwnerPin::from_native(owner).map_err(pin_error)?;
                writer.observe_owner_pin(key, pin).map_err(pin_error)?;
            }
            Ok(())
        };
        if let Err(error) = record() {
            tracing::warn!(code = %error.code, "could not queue a refusal-only Rex owner pin");
        }
    }
}

async fn pin_deadline<T>(
    deadline: Instant,
    task: impl Future<Output = Result<T, DbError>>,
) -> Result<T, SendError> {
    tokio::time::timeout_at(deadline, task)
        .await
        .map_err(|_| {
            pin_error(DbError::new(
                "owner_pin_unavailable",
                "native owner custody did not finish before the proof deadline",
            ))
        })?
        .map_err(pin_error)
}

enum BindingCheck {
    Current,
    Changed,
    StatusCleared,
}

trait ChangeStream: Send {
    fn next_change(&mut self) -> impl Future<Output = Result<RexChange, SendError>> + Send;
    fn close(self) -> impl Future<Output = Result<(), SendError>> + Send;
}

trait Observations: Send + Sync {
    type Changes: ChangeStream;
    fn changes(&self) -> Result<Self::Changes, SendError>;
    fn observe_server(
        &self,
        deadline: Instant,
    ) -> impl Future<Output = Result<LiveServer, SendError>> + Send;
    fn inventory(
        &self,
        deadline: Instant,
    ) -> impl Future<Output = Result<(LiveServer, Catalog), SendError>> + Send;
    fn root(
        &self,
        route: &Route,
        server: &LiveServer,
        deadline: Instant,
    ) -> impl Future<Output = Result<RootObservation, SendError>> + Send;
    fn program_status(
        &self,
        route: &Route,
        deadline: Instant,
    ) -> impl Future<Output = Result<Value, SendError>> + Send;
    fn resume_records(
        &self,
        route: &Route,
        deadline: Instant,
    ) -> impl Future<Output = Result<Value, SendError>> + Send;
    fn native(&self, pid: u32) -> Option<Snapshot>;
}

impl ChangeStream for RexChanges {
    async fn next_change(&mut self) -> Result<RexChange, SendError> {
        RexChanges::next_change(self).await
    }
    async fn close(self) -> Result<(), SendError> {
        RexChanges::close(self).await
    }
}

impl Observations for RexAdapter {
    type Changes = RexChanges;
    fn changes(&self) -> Result<Self::Changes, SendError> {
        RexAdapter::changes(self)
    }
    async fn observe_server(&self, deadline: Instant) -> Result<LiveServer, SendError> {
        RexAdapter::observe_server(self, deadline).await
    }
    async fn inventory(&self, deadline: Instant) -> Result<(LiveServer, Catalog), SendError> {
        RexAdapter::inventory(self, deadline).await
    }
    async fn root(
        &self,
        route: &Route,
        server: &LiveServer,
        deadline: Instant,
    ) -> Result<RootObservation, SendError> {
        RexAdapter::observe_root(self, route, server, deadline).await
    }
    async fn program_status(&self, route: &Route, deadline: Instant) -> Result<Value, SendError> {
        RexAdapter::program_status(self, route, deadline).await
    }
    async fn resume_records(&self, route: &Route, deadline: Instant) -> Result<Value, SendError> {
        RexAdapter::resume_records(self, route, deadline).await
    }
    fn native(&self, pid: u32) -> Option<Snapshot> {
        native::snapshot(pid)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RexSenderPin {
    pub terminal: PinnedTerminal,
    pub caller: Snapshot,
    pub codex: Option<codex::Witness>,
    pub(crate) refusal_store: PinStorage,
}

impl RexSenderPin {
    pub(crate) async fn check_plain_owner(&self, endpoint: &EndpointKey) -> Result<(), SendError> {
        if let Some(writer) = self.refusal_store.writer()? {
            let pins = writer
                .owner_pins(endpoint, OwnerPins::Lookup)
                .await
                .map_err(pin_error)?;
            refuse_pinned_ancestor(&pins, self.caller, self.terminal.root, native::snapshot)?;
        }
        Ok(())
    }
}

fn pin_error(error: DbError) -> SendError {
    let code = if error.code == "owner_pin_limit" {
        error.code
    } else {
        "owner_pin_unavailable"
    };
    SendError {
        code: code.into(),
        message: format!(
            "cannot confirm refusal-only Rex owner custody: {}",
            error.message
        ),
        context: None,
    }
}

fn refuse_pinned_ancestor(
    pins: &[OwnerPin],
    caller: Snapshot,
    root: Snapshot,
    mut inspect: impl FnMut(u32) -> Option<Snapshot>,
) -> Result<(), SendError> {
    let mut matched = false;
    let proof = checked_tree(caller, root, |pid| {
        let fact = inspect(pid);
        matched |= fact.is_some_and(|fact| pins.iter().any(|pin| pin.matches(fact)));
        fact
    })?;
    if proof != TreePlacement::Inside {
        return Err(unverified());
    }
    if matched {
        return Err(SendError {code:"sender_identity_unverified".into(),message:"the live Rex agent owner no longer has a current program status; the caller cannot send as a plain endpoint".into(),context:Some(json!({"reason":"live_agent_owner_without_current_status"}))});
    }
    Ok(())
}

impl RexIngress {
    pub fn new(backend: RexAdapter) -> Self {
        Self(IngressState {
            pins: backend.pins.clone(),
            backend,
            bindings: Bindings::default(),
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
        self.0.prove(caller, method, deadline).await
    }
}

async fn same_root(
    backend: &impl Observations,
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
    backend: &RexAdapter,
    route: &Route,
    server: &LiveServer,
    deadline: Instant,
) -> Result<PinnedTerminal, SendError> {
    observe_target(backend, &backend.pins, route, server, deadline).await
}

pub(crate) async fn observe_rex_topology(
    backend: &RexAdapter,
    routes: &[Route],
    server: &LiveServer,
    deadline: Instant,
) -> Result<Vec<Party>, SendError> {
    observe_topology(backend, &backend.pins, routes, server, deadline).await
}

async fn observe_topology(
    backend: &impl Observations,
    pins: &PinStorage,
    routes: &[Route],
    server: &LiveServer,
    deadline: Instant,
) -> Result<Vec<Party>, SendError> {
    let mut observed = Vec::with_capacity(routes.len());
    for route in routes {
        let terminal = read_terminal(backend, route, server, deadline).await?;
        if !same_root(backend, route, server, terminal.root, deadline).await? {
            return Err(target_unavailable());
        }
        observed.push(terminal);
    }
    if backend.observe_server(deadline).await? != *server {
        return Err(target_unavailable());
    }
    // Complete the fenced inventory before touching the writer. Slow pin
    // storage can hide an agent label, but cannot consume a sibling's Rex read.
    let mut rows = Vec::with_capacity(routes.len());
    for terminal in observed {
        let key = endpoint_key(&server.record.epoch, &terminal.route, terminal.root);
        let mut party = key.party(None);
        if let Classification::Agent(owner) = terminal.owner {
            if pins
                .remember(&key, owner.native, Retirement::default(), deadline)
                .await
                .is_ok()
            {
                party.agent = Some(owner.agent.label().into());
            } else {
                party.identity_tier = Some("unverified".into());
            }
        }
        rows.push(party);
    }
    Ok(rows)
}

fn target_unavailable() -> SendError {
    SendError {
        code: "backend_unavailable".into(),
        message: "Rex could not establish the selected terminal's current generation and owner"
            .into(),
        context: None,
    }
}

async fn read_terminal(
    backend: &impl Observations,
    route: &Route,
    server: &LiveServer,
    deadline: Instant,
) -> Result<PinnedTerminal, SendError> {
    let RootObservation::Proven(root) = backend.root(route, server, deadline).await? else {
        return Err(target_unavailable());
    };
    let status = backend.program_status(route, deadline).await?;
    let owner = classify(None, root, server.native.uid, &status, |pid| {
        backend.native(pid)
    })
    .map_err(|_| target_unavailable())?;
    Ok(PinnedTerminal {
        route: route.clone(),
        root,
        owner,
    })
}

async fn observe_target(
    backend: &impl Observations,
    pins: &PinStorage,
    route: &Route,
    server: &LiveServer,
    deadline: Instant,
) -> Result<PinnedTerminal, SendError> {
    let terminal = read_terminal(backend, route, server, deadline).await?;
    let key = endpoint_key(&server.record.epoch, route, terminal.root);
    let retired = if matches!(terminal.owner, Classification::Agent(_)) {
        pins.retirement(&key, deadline).await?
    } else {
        Retirement::default()
    };
    if !same_root(backend, route, server, terminal.root, deadline).await?
        || (!retired.is_empty() && backend.observe_server(deadline).await? != *server)
    {
        return Err(target_unavailable());
    }
    if let Classification::Agent(owner) = &terminal.owner {
        pins.remember(&key, owner.native, retired, deadline).await?;
    }
    Ok(terminal)
}

impl<B: Observations> IngressState<B> {
    async fn reconcile_bindings(&self, change: RexChange) {
        let block = match &change {
            RexChange::Inventory => None,
            RexChange::Block(id) => Some(id.as_str()),
        };
        let mut pending = self.bindings.active(block);
        const SWEEPS: usize = 3;
        for sweep in 0..SWEEPS {
            if pending.is_empty() {
                return;
            }
            if sweep != 0 {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            let deadline = RexAdapter::deadline();
            match self.backend.inventory(deadline).await {
                Ok((server, catalog)) => {
                    let mut retry = Vec::new();
                    for binding in pending {
                        match self
                            .compare_binding(&binding, &server, &catalog, deadline)
                            .await
                        {
                            Ok(BindingCheck::Current) => binding.confirm(),
                            Ok(BindingCheck::Changed) => binding.revoke(),
                            Ok(BindingCheck::StatusCleared) => binding.quarantine_status_clear(),
                            Err(_) => {
                                binding.suspend();
                                retry.push(binding);
                            }
                        }
                    }
                    pending = retry;
                }
                Err(_) => {
                    for binding in &pending {
                        binding.suspend();
                    }
                }
            }
        }
        for binding in pending {
            binding.revoke();
        }
    }

    async fn compare_binding(
        &self,
        binding: &codex::Witness,
        server: &LiveServer,
        catalog: &Catalog,
        deadline: Instant,
    ) -> Result<BindingCheck, SendError> {
        if binding.endpoint.backend_host_id != server.record.epoch.host_id
            || binding.endpoint.backend_instance_id != server.record.epoch.instance_id
        {
            return Ok(BindingCheck::Changed);
        }
        let Some(route) = catalog
            .routes()
            .iter()
            .find(|route| route.block == binding.endpoint.endpoint_id)
        else {
            return Ok(BindingCheck::Changed);
        };
        let root = match self.backend.root(route, server, deadline).await? {
            RootObservation::Proven(root) => root,
            RootObservation::NoChild => return Ok(BindingCheck::Changed),
            RootObservation::Unproven(_) => return Err(unverified()),
        };
        if endpoint_key(&server.record.epoch, route, root) != binding.endpoint {
            return Ok(BindingCheck::Changed);
        }
        let status = self.backend.program_status(route, deadline).await?;
        if self
            .backend
            .native(binding.owner.principal.pid)
            .is_some_and(|owner| owner != binding.owner)
        {
            return Ok(BindingCheck::Changed);
        }
        let Classification::Agent(owner) =
            classify(None, root, server.native.uid, &status, |pid| {
                self.backend.native(pid)
            })?
        else {
            return Ok(
                if self.backend.native(binding.owner.principal.pid) == Some(binding.owner) {
                    BindingCheck::StatusCleared
                } else {
                    BindingCheck::Changed
                },
            );
        };
        if owner.native != binding.owner {
            self.pins
                .observe_replacement(&binding.endpoint, owner.native);
            return Ok(BindingCheck::Changed);
        }
        if owner.agent != AgentKind::Codex {
            return Ok(BindingCheck::Changed);
        }
        let reports = self.backend.resume_records(route, deadline).await?;
        match reported_session(owner.agent, owner.native.principal.pid, &reports) {
            Err(error) if error.code == "backend_unsupported" => return Ok(BindingCheck::Changed),
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        let observed = self.backend.observe_server(deadline).await?;
        if observed != *server {
            return Ok(BindingCheck::Changed);
        }
        match self.backend.root(route, server, deadline).await? {
            RootObservation::Proven(current) if current == root => {}
            RootObservation::Unproven(_) => return Err(unverified()),
            _ => return Ok(BindingCheck::Changed),
        }
        if self.backend.native(owner.native.principal.pid) != Some(owner.native) {
            return Err(unverified());
        }
        Ok(BindingCheck::Current)
    }

    async fn open_changes(&self) -> Result<B::Changes, SendError> {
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
        let inspect = |pid| self.backend.native(pid);
        if caller.uid != uid || uid == 0 || inspect(caller.principal.pid) != Some(caller) {
            return Err(unverified());
        }
        let (server, catalog) = self.backend.inventory(deadline).await?;
        let mut roots = Vec::new();
        for (index, route) in catalog.routes().iter().enumerate() {
            match self.backend.root(route, &server, deadline).await? {
                RootObservation::Proven(root) => roots.push(Candidate { index, fact: root }),
                RootObservation::NoChild => {}
                RootObservation::Unproven(pid) if excludes_unproven_root(caller, pid, inspect) => {}
                RootObservation::Unproven(_) => return Err(unverified()),
            }
        }
        let index = select_root(caller, &roots, uid, inspect)?;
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
        let mut retired = Retirement::default();

        if !scope_only {
            // Capture retirement candidates before obtaining the fresh scope
            // proof. The writer only prunes these exact scopes; no Rex RPC
            // or proof for another block can hold an admission-wide lock.
            retired = self.pins.retirement(&endpoint, deadline).await?;
            let status = self.backend.program_status(route, deadline).await?;
            let class = match classify(Some(caller), root, uid, &status, inspect) {
                Ok(class) => class,
                Err(refusal) => {
                    if let Ok(Classification::Agent(owner)) =
                        classify(None, root, uid, &status, inspect)
                    {
                        self.pins
                            .remember_on_refusal(&endpoint, owner.native, deadline)
                            .await;
                    }
                    return Err(refusal);
                }
            };
            if let Classification::Agent(owner) = &class {
                if !retired.is_empty() {
                    let recheck = async {
                        if !same_root(&self.backend, route, &server, root, deadline).await?
                            || self.backend.observe_server(deadline).await? != server
                        {
                            return Err(unverified());
                        }
                        Ok(())
                    }
                    .await;
                    if let Err(error) = recheck {
                        self.pins
                            .remember_on_refusal(&endpoint, owner.native, deadline)
                            .await;
                        return Err(error);
                    }
                }
                // A missing resume record or hook binding must not erase the
                // negative fact that this owner was already seen as an agent.
                self.pins
                    .remember(
                        &endpoint,
                        owner.native,
                        std::mem::take(&mut retired),
                        deadline,
                    )
                    .await?;
            }
            let observed = match &class {
                Classification::Agent(owner) if owner.agent == AgentKind::Codex => {
                    Some(owner.native)
                }
                _ => None,
            };
            if class == Classification::Plain {
                self.bindings.status_cleared(&endpoint)?;
            } else {
                self.bindings.observe(&endpoint, observed)?;
            }
            let reports = self.backend.resume_records(route, deadline).await?;
            let mut codex = None;
            match &class {
                Classification::Plain => {
                    // Missing owner metadata cannot downgrade an endpoint that
                    // still has a backend-reported agent session.
                    if hook_session.is_some() || has_live_agent_report(&reports)? {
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
            let current_class = classify(None, root, uid, &current, inspect)?;
            let observed = match &current_class {
                Classification::Agent(owner) if owner.agent == AgentKind::Codex => {
                    Some(owner.native)
                }
                _ => None,
            };
            if current_class == Classification::Plain {
                self.bindings.status_cleared(&endpoint)?;
            } else {
                self.bindings.observe(&endpoint, observed)?;
            }
            if current_class != class {
                if let Classification::Agent(owner) = &current_class {
                    self.pins
                        .remember(&endpoint, owner.native, Retirement::default(), deadline)
                        .await?;
                }
                return Err(unverified());
            }
            let current = self.backend.resume_records(route, deadline).await?;
            if let Classification::Agent(owner) = &class {
                let still_live =
                    reported_session(owner.agent, owner.native.principal.pid, &current)?;
                if owner.agent != AgentKind::Codex
                    && !still_live.is_some_and(|session| {
                        same_backend_session(party.agent_session.as_ref(), &session)
                    })
                {
                    return Err(unverified());
                }
            } else if has_live_agent_report(&current)? {
                return Err(unverified());
            }
            pin = Some(RexSenderPin {
                terminal: PinnedTerminal {
                    route: route.clone(),
                    root,
                    owner: class,
                },
                caller,
                codex,
                refusal_store: self.pins.clone(),
            });
        }

        if !same_root(&self.backend, route, &server, root, deadline).await?
            || self.backend.observe_server(deadline).await? != server
            || inspect(caller.principal.pid) != Some(caller)
            || Instant::now() >= deadline
        {
            return Err(unverified());
        }
        if let Some(pin) = &pin {
            match &pin.terminal.owner {
                Classification::Plain => {
                    let pins = self
                        .pins
                        .request(&endpoint, OwnerPins::Refresh, retired, deadline)
                        .await?;
                    refuse_pinned_ancestor(&pins, caller, root, inspect)?;
                }
                Classification::Agent(owner)
                    if inspect(owner.native.principal.pid) != Some(owner.native) =>
                {
                    return Err(unverified())
                }
                Classification::Agent(_) => {}
            }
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
            if inspect(owner.principal.pid) != Some(owner) {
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
        self.0.watch(stop).await;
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
            let deadline = if matches!(method, Method::CodexSessionStart { .. }) {
                Instant::now() + CODEX_HOOK_LIMIT
            } else {
                RexAdapter::deadline()
            };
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
