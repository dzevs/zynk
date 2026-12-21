use super::{
    require_linked_capabilities, route_read_error, uncertain, Blocks, CandidatePair,
    CarrierIdentity, CarrierIds, Clients, Inventory, LinkRead, LinkReadback, LinkSide, PairPaths,
    RegisteredLabel, RexAdapter, ServerStamp, TunnelInfo,
};
use crate::{
    adapters::rex::{
        capabilities::{LocalProfile, HELP},
        catalog,
        cli::{read_context, Cli},
        scope::ScopeError,
        LiveServer,
    },
    authority::{
        native::{self, Snapshot},
        unix_path::{require_absent_leaf, CheckedPath},
    },
    bridge::wire::rex_id,
    core::{
        config::{RexLinkConfig, RexLinkRole},
        message::{new_prefixed_id, SendError},
    },
    store::StoreIdentity,
};
use std::sync::Arc;
use tokio::{
    process::Child,
    sync::watch,
    time::{timeout_at, Instant},
};

const CHILD_GRACE: std::time::Duration = std::time::Duration::from_millis(750);
mod recovery;
mod stale;

#[derive(Clone, Copy)]
enum CreationBudget {
    #[cfg(test)]
    Request(Instant),
    Background,
}
pub(crate) use stale::StaleSocket;

#[derive(Debug)]
pub(crate) enum Takeover {
    Reattached,
    SessionGone,
}

#[cfg(test)]
mod tests;

/// In-memory custody of the one dedicated session and child we actually
/// created. The display name is never used to adopt or delete a session.
pub struct HeldForward {
    label: String,
    session: String,
    peer_host: String,
    paths: PairPaths,
    child: Child,
    native: Snapshot,
    observed: Option<Arc<HolderPair>>,
    checked: Option<CheckedCustody>,
    takeover: Option<PendingTakeover>,
    creation: Option<Creation>,
}

struct Creation {
    display: String,
    peer: ServerStamp,
}

/// The peer and carrier from one verified holder readback. Routes share its
/// identity for as long as the holder continues to observe the same scope.
pub(super) struct HolderPair {
    pub(super) ids: CarrierIds,
    peer_rex_instance: String,
    local_rex: Snapshot,
}

struct CheckedCustody {
    pair: Arc<HolderPair>,
    outbound: Arc<CheckedPath>,
}

/// A read-only copy of checked custody for one Hello-only liveness check.
/// It cannot update custody or be turned into a newly checked route.
pub(crate) struct PulsePin {
    custody: CarrierIdentity,
    outbound: Arc<CheckedPath>,
}

impl PulsePin {
    pub(crate) async fn dial(&self, deadline: Instant) -> Result<super::CarrierSocket, SendError> {
        let (socket, outbound) = self
            .custody
            .dial_pinned(deadline)
            .await
            .map_err(|_| uncertain("cannot establish a pinned Rex liveness stream"))?;
        if !self.outbound.same_path(&outbound) {
            return Err(uncertain("the checked Rex liveness path changed"));
        }
        Ok(socket)
    }
}

struct PendingTakeover {
    previous_owners: PreviousOwners,
    peer_rex_instance: String,
}

struct PreviousOwners {
    checked: String,
    observed: Option<String>,
}

impl PreviousOwners {
    fn contains(&self, owner: &str) -> bool {
        self.checked == owner || self.observed.as_deref() == Some(owner)
    }
}

/// Only immutable scope needed for a fresh inspection outside the holder lock.
pub(crate) struct HolderReadback {
    label: String,
    session: String,
    paths: PairPaths,
    native: Snapshot,
    observed: Option<Arc<HolderPair>>,
}

struct CreatedCarrier<'a> {
    local: &'a LiveServer,
    remote: &'a ServerStamp,
    label: &'a RegisteredLabel,
    session: &'a str,
    paths: &'a PairPaths,
    stale: Option<&'a StaleSocket>,
}

impl CreatedCarrier<'_> {
    async fn current_cli(
        &self,
        rex: &RexAdapter,
        previous: &Cli,
        launched: bool,
        deadline: Instant,
    ) -> Result<Cli, ScopeError> {
        if previous.check_file().is_ok() {
            return Ok(previous.clone());
        }
        self.reprove(rex, launched, deadline).await
    }

    async fn reprove(
        &self,
        rex: &RexAdapter,
        launched: bool,
        deadline: Instant,
    ) -> Result<Cli, ScopeError> {
        // Discovery shares the local CLI cache. It retains its normal bound
        // even when this proof belongs to a longer background phase.
        let cli = rex
            .cli(deadline.min(RexAdapter::deadline()))
            .await?
            .for_link(None);
        let (local, registered) = tokio::join!(
            observe_holder_server(rex, &cli, deadline),
            check_registered_scope_expected(
                &cli,
                self.label.as_str(),
                None,
                Some(self.remote),
                deadline
            ),
        );
        let same_local = |live: &LiveServer| {
            live.native == self.local.native
                && live.record.epoch == self.local.record.epoch
                && live.record.socket == self.local.record.socket
        };
        if local.as_ref().is_ok_and(|live| !same_local(live))
            || registered
                .as_ref()
                .is_ok_and(|(_, stamp)| stamp != self.remote)
        {
            return Err(ScopeError::changed(uncertain(
                "Rex scope changed while replacing the carrier CLI",
            )));
        }
        // A successful changed identity is not erased by a failed sibling.
        if let Err(error) = &registered {
            if error.is_changed() {
                return Err(error.clone());
            }
        }
        if let Err(error) = &local {
            let typed = ScopeError::from(error.clone());
            if typed.is_changed() {
                return Err(typed);
            }
        }
        let (label, _) = registered?;
        local?;
        if launched {
            let facts = rex
                .inspect_link(
                    LinkSide::Holder {
                        label: label.as_str(),
                        owned_session: self.session,
                    },
                    self.paths,
                    deadline,
                    None,
                )
                .await?;
            if !same_local(&facts.local) || facts.tunnel_server != *self.remote {
                return Err(scope_changed("Rex carrier changed while replacing the CLI").into());
            }
        } else {
            stale::require_free_or_proved_stale(
                &self.paths.dial_listen,
                self.local.native.uid,
                self.stale,
            )?;
            let blocks: serde_json::Value = cli
                .read_link(Some(&label), LinkRead::Blocks(self.session), deadline)
                .await
                .map_err(route_read_error)?;
            let empty = match blocks.get("blocks") {
                Some(serde_json::Value::Null) => true,
                Some(serde_json::Value::Array(blocks)) => blocks.is_empty(),
                _ => {
                    return Err(uncertain(
                        "the confirmed carrier's block list is missing or malformed",
                    )
                    .into())
                }
            };
            let after: ServerStamp = cli
                .read_link(Some(&label), LinkRead::Status, deadline)
                .await
                .map_err(route_read_error)?;
            after.validate()?;
            if !empty || after != *self.remote {
                return Err(if after != *self.remote {
                    scope_changed("registered Rex scope changed during carrier re-proof")
                } else {
                    uncertain("the confirmed carrier is no longer empty in the same Rex scope")
                }
                .into());
            }
        }
        // Close the local bracket after the remote session proof as well.
        // A local restart must not move a confirmed receipt into a new scope.
        let closing = observe_holder_server(rex, &cli, deadline).await?;
        if !same_local(&closing) {
            return Err(scope_changed("local Rex scope changed during carrier re-proof").into());
        }
        cli.check_file()?;
        Ok(cli)
    }
}

impl HolderReadback {
    pub(crate) async fn inspect(
        &self,
        rex: &RexAdapter,
        deadline: Instant,
        probe: Option<tokio::sync::watch::Receiver<usize>>,
    ) -> Result<LinkReadback, SendError> {
        rex.inspect_link(
            LinkSide::Holder {
                label: &self.label,
                owned_session: &self.session,
            },
            &self.paths,
            deadline,
            probe,
        )
        .await
    }
}

impl RexAdapter {
    #[cfg(test)]
    pub(crate) async fn start_holder(
        &self,
        config: &RexLinkConfig,
        store: &StoreIdentity,
        expected_peer: Option<&str>,
        deadline: Instant,
        stop: &watch::Receiver<bool>,
        stale: Option<StaleSocket>,
    ) -> Result<HolderStart, SendError> {
        self.start_holder_with(
            config,
            store,
            expected_peer,
            CreationBudget::Request(deadline),
            stop,
            stale,
        )
        .await
    }

    pub(crate) async fn start_holder_background(
        &self,
        config: &RexLinkConfig,
        store: &StoreIdentity,
        expected_peer: Option<&str>,
        stop: &watch::Receiver<bool>,
        stale: Option<StaleSocket>,
    ) -> Result<HolderStart, SendError> {
        self.start_holder_with(
            config,
            store,
            expected_peer,
            CreationBudget::Background,
            stop,
            stale,
        )
        .await
    }

    async fn start_holder_with(
        &self,
        config: &RexLinkConfig,
        store: &StoreIdentity,
        expected_peer: Option<&str>,
        budget: CreationBudget,
        stop: &watch::Receiver<bool>,
        stale: Option<StaleSocket>,
    ) -> Result<HolderStart, SendError> {
        config.validate().map_err(|error| SendError {
            code: error.code.into(),
            message: error.message,
            context: None,
        })?;
        let label = config
            .label
            .as_deref()
            .filter(|_| config.role == RexLinkRole::Holder)
            .ok_or_else(|| uncertain("an attached daemon cannot create a Rex carrier"))?;
        let initial_deadline = match budget {
            #[cfg(test)]
            CreationBudget::Request(deadline) => deadline,
            CreationBudget::Background => RexAdapter::deadline(),
        };
        let cli = self.cli(initial_deadline).await?.for_link(None);
        let phase =
            matches!(budget, CreationBudget::Background).then(|| recovery::Phase::new("creation"));
        let deadline = phase
            .as_ref()
            .map_or(initial_deadline, recovery::Phase::deadline);
        let paths = PairPaths::from(config);
        let (local, registered) = tokio::join!(
            observe_holder_server(self, &cli, deadline),
            check_registered_scope(&cli, label, Some(&paths), deadline),
        );
        let local = local?;
        if local.record.epoch.host_id != store.backend_host_id
            || !crate::core::config::valid_instance(&store.zynk_instance_id)
        {
            return Err(uncertain("the configured holder does not match this store"));
        }
        let (registered, remote) = registered?;
        if expected_peer.is_some_and(|host| host != remote.host_id) {
            return Err(uncertain("Rex recovery changed the bound peer host"));
        }
        if remote.host_id == local.record.epoch.host_id {
            return Err(uncertain("the holder cannot forward to its own Rex host"));
        }
        stale::require_free_or_proved_stale(&paths.dial_listen, local.native.uid, stale.as_ref())?;

        let display = format!(
            "zynk-link-{}-{}-{}",
            store.zynk_instance_id.chars().take(40).collect::<String>(),
            label.chars().take(40).collect::<String>(),
            new_prefixed_id("owned"),
        );
        require_launch(stop)?;
        let created = create_owned_session(&cli, &registered, &display, deadline).await?;
        let session = created["session_id"]
            .as_str()
            .filter(|id| rex_id(id, "session:"))
            .filter(|_| {
                created["initial_windows"].is_null()
                    || created["initial_windows"]
                        .as_array()
                        .is_some_and(Vec::is_empty)
            })
            .ok_or_else(|| {
                unconfirmed_session(
                    uncertain("Rex returned no confirmed empty owned session"),
                    &display,
                    "creation was not confirmed",
                )
            })?
            .to_owned();
        let pending = Box::new(PendingCarrier {
            local,
            remote,
            registered,
            session,
            paths,
            cli,
            child: None,
            cleanup: None,
            display,
            stale,
        });
        if matches!(budget, CreationBudget::Background) {
            drop(phase);
            pending.resume_background(self, stop).await
        } else {
            pending.advance(self, deadline, stop, false).await
        }
    }
}

pub(crate) enum HolderStart {
    Held(Box<HeldForward>),
    Pending(Box<PendingCarrier>, SendError),
}

/// A confirmed receipt fenced to the original scopes. This state may retry
/// reads, but cannot issue session.create or adopt a session by its label.
pub(crate) struct PendingCarrier {
    local: LiveServer,
    remote: ServerStamp,
    registered: RegisteredLabel,
    session: String,
    paths: PairPaths,
    cli: Cli,
    child: Option<(Child, Snapshot)>,
    cleanup: Option<SendError>,
    display: String,
    stale: Option<StaleSocket>,
}

impl PendingCarrier {
    pub(crate) fn session(&self) -> &str {
        &self.session
    }

    fn proof(&self) -> CreatedCarrier<'_> {
        CreatedCarrier {
            local: &self.local,
            remote: &self.remote,
            label: &self.registered,
            session: &self.session,
            paths: &self.paths,
            stale: self.stale.as_ref(),
        }
    }

    fn pending(self: Box<Self>, error: SendError) -> HolderStart {
        let error = with_custody_context(
            error,
            serde_json::json!({
                "possible_owned_child":self.child.is_some(), "outbound_path":self.paths.dial_listen,
            }),
        );
        let error = unconfirmed_session(
            error,
            &self.session,
            if self.cleanup.is_some() {
                "cleanup custody re-proof pending; exact session preserved"
            } else {
                "custody re-proof pending; exact session preserved"
            },
        );
        HolderStart::Pending(self, error)
    }

    async fn failed(mut self: Box<Self>, error: ScopeError) -> Result<HolderStart, SendError> {
        if !error.is_changed() && !super::custody::terminal(&SendError::from(error.clone())) {
            return Ok(self.pending(error.into()));
        }
        let error: SendError = error.into();
        let stopped = match self.child.as_mut() {
            Some((child, _)) => stop_unconfirmed_child(child).await,
            None => true,
        };
        Err(unconfirmed_session(
            with_custody_context(
                error,
                serde_json::json!({
                    "possible_owned_child":!stopped,"outbound_path":self.paths.dial_listen,
                }),
            ),
            &self.session,
            "scope changed; exact session preserved without retry",
        ))
    }

    #[cfg(test)]
    pub(crate) async fn resume(
        self: Box<Self>,
        rex: &RexAdapter,
        deadline: Instant,
        stop: &watch::Receiver<bool>,
    ) -> Result<HolderStart, SendError> {
        self.advance(rex, deadline, stop, true).await
    }

    pub(crate) async fn resume_background(
        mut self: Box<Self>,
        rex: &RexAdapter,
        stop: &watch::Receiver<bool>,
    ) -> Result<HolderStart, SendError> {
        self.cli = match rex.cli(RexAdapter::deadline()).await {
            Ok(cli) => cli.for_link(None),
            Err(error) => return self.failed(error.into()).await,
        };
        let phase = recovery::Phase::new("launch");
        self.advance(rex, phase.deadline(), stop, true).await
    }

    async fn advance(
        mut self: Box<Self>,
        rex: &RexAdapter,
        deadline: Instant,
        stop: &watch::Receiver<bool>,
        retry: bool,
    ) -> Result<HolderStart, SendError> {
        if let Some((child, pin)) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) => {
                    return Err(unconfirmed_session(
                        with_custody_context(
                            uncertain(
                                "the pending carrier's owned child exited before publication",
                            ),
                            serde_json::json!({"possible_owned_child":false,"outbound_path":self.paths.dial_listen}),
                        ),
                        &self.session,
                        "session preserved; no checked custody for takeover",
                    ));
                }
                Err(_) => {
                    return Ok(
                        self.pending(uncertain("the pending carrier child status is unproved"))
                    )
                }
                Ok(None) => {}
            }
            if child.id() != Some(pin.principal.pid)
                || native::snapshot(pin.principal.pid) != Some(*pin)
            {
                return Ok(self.pending(uncertain(
                    "the pending carrier's pinned child is no longer live",
                )));
            }
        }
        let proof = self.proof();
        let current = if retry {
            proof.reprove(rex, self.child.is_some(), deadline).await
        } else {
            proof.current_cli(rex, &self.cli, false, deadline).await
        };
        self.cli = match current {
            Ok(cli) => cli,
            Err(error) => return self.failed(error).await,
        };
        if *stop.borrow() && self.child.is_none() && self.cleanup.is_none() {
            self.cleanup = Some(uncertain("daemon stopped before carrier launch"));
        }
        if let Some(cause) = self.cleanup.as_ref() {
            let cleanup = self.cleanup_empty(rex, &self.cli, deadline).await;
            return match cleanup {
                Ok(()) => Err(with_custody_context(
                    cause.clone(),
                    serde_json::json!({
                        "session_id":self.session,"outbound_path":self.paths.dial_listen,
                        "child_stopped":true,"possible_owned_child":false,"session_removed":true,
                    }),
                )),
                Err(error) => {
                    let mut cause = cause.clone();
                    cause.message = format!("{}; cleanup failed: {}", cause.message, error.message);
                    Err(self.close_error(
                        cause,
                        Some(true),
                        "exact session preserved after cleanup failure",
                    ))
                }
            };
        }
        if self.child.is_none() {
            if let Err(error) = require_launch(stop) {
                self.cleanup = Some(error.clone());
                return Ok(self.pending(error));
            }
            if Instant::now() >= deadline {
                return Ok(
                    self.pending(uncertain("carrier re-proof deadline elapsed before launch"))
                );
            }
            if let Err(error) = stale::require_free_or_proved_stale(
                &self.paths.dial_listen,
                self.local.native.uid,
                self.stale.as_ref(),
            ) {
                return self.failed(error.into()).await;
            }
            match spawn_pinned(
                &self.cli,
                &self.registered,
                &self.session,
                &self.paths,
                self.local.native.uid,
            )
            .await
            {
                Ok(owned) => self.child = Some(owned),
                Err(error) if possible_child(&error) => {
                    return Err(unconfirmed_session(
                        error,
                        &self.session,
                        "child shutdown was not confirmed; session preserved",
                    ));
                }
                Err(error) => {
                    // No child was left. The exact receipt stays pending until
                    // a read-only proof permits cleanup; creation is never replayed.
                    self.cleanup = Some(error.clone());
                    return Ok(self.pending(error));
                }
            }
        }
        let confirmation: Result<(), ScopeError> = async {
            let current = self
                .proof()
                .current_cli(rex, &self.cli, true, deadline)
                .await?;
            self.cli = current;
            let first = self
                .cli
                .read_link::<ServerStamp>(Some(&self.registered), LinkRead::Status, deadline)
                .await;
            let after = if self.cli.check_file().is_err() {
                self.cli = self.proof().reprove(rex, true, deadline).await?;
                self.cli
                    .read_link::<ServerStamp>(Some(&self.registered), LinkRead::Status, deadline)
                    .await
            } else {
                first
            }
            .map_err(route_read_error)?;
            after.validate()?;
            if after != self.remote {
                return Err(
                    scope_changed("registered Rex scope changed after carrier launch").into(),
                );
            }
            Ok(())
        }
        .await;
        if let Err(error) = confirmation {
            return self.failed(error).await;
        }
        let Some((child, native)) = self.child.take() else {
            return Err(unconfirmed_session(
                uncertain("carrier publication has no owned child"),
                &self.session,
                "exact session preserved",
            ));
        };
        Ok(HolderStart::Held(Box::new(HeldForward {
            label: self.registered.as_str().into(),
            session: self.session.clone(),
            peer_host: self.remote.host_id.clone(),
            paths: self.paths.clone(),
            child,
            native,
            observed: None,
            checked: None,
            takeover: None,
            creation: Some(Creation {
                display: self.display,
                peer: self.remote,
            }),
        })))
    }

    fn close_error(&self, mut error: SendError, stopped: Option<bool>, reason: &str) -> SendError {
        let mut fields = serde_json::json!({
            "session_id":self.session,"outbound_path":self.paths.dial_listen,
        });
        let context = error.context.get_or_insert_with(|| serde_json::json!({}));
        if let Some(context) = context.as_object_mut() {
            context.entry("session_removed").or_insert(false.into());
            if let Some(stopped) = stopped {
                fields["child_stopped"] = stopped.into();
                fields["possible_owned_child"] = (!stopped).into();
            } else {
                let stopped = context
                    .get("child_stopped")
                    .and_then(serde_json::Value::as_bool);
                fields["possible_owned_child"] = (!stopped.unwrap_or(false)).into();
            }
        }
        unconfirmed_session(with_custody_context(error, fields), &self.session, reason)
    }

    async fn cleanup_empty(
        &self,
        rex: &RexAdapter,
        cli: &Cli,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let before: ServerStamp = cli
            .read_link(Some(&self.registered), LinkRead::Status, deadline)
            .await
            .map_err(route_read_error)?;
        before.validate()?;
        if before != self.remote {
            return Err(scope_changed(
                "registered Rex scope changed before pending cleanup",
            ));
        }
        let cleanup = async {
            // No child was launched, so no block ID can become cleanup authority.
            // Both reads must positively prove an empty exact session.
            for _ in 0..2 {
                let page: serde_json::Value = cli
                    .read_link(
                        Some(&self.registered),
                        LinkRead::Blocks(&self.session),
                        deadline,
                    )
                    .await
                    .map_err(route_read_error)?;
                match page.get("blocks") {
                    Some(serde_json::Value::Null) => {}
                    Some(serde_json::Value::Array(blocks)) if blocks.is_empty() => {}
                    _ => return Err(uncertain(
                        "pending cleanup did not prove an empty exact session; session preserved",
                    )),
                }
            }
            close_identity_bracket(rex, cli, &self.registered, &self.local, &before, deadline)
                .await?;
            cli.destroy_link_session(&self.registered, &self.session, deadline)
                .await
                .map_err(route_read_error)
        }
        .await;
        if cleanup
            .as_ref()
            .err()
            .is_some_and(|error| ScopeError::from(error.clone()).is_changed())
        {
            return cleanup;
        }
        if cleanup.is_err()
            && session_absent(cli, &self.registered, &before, &self.session, deadline)
                .await
                .is_ok_and(|absent| absent)
        {
            // This is a separate complete absence proof, not empty authority
            // inferred from a missing, malformed or unavailable list.
            return Ok(());
        }
        cleanup
    }

    pub(crate) async fn close(
        mut self: Box<Self>,
        rex: &RexAdapter,
        deadline: Instant,
    ) -> Result<(), SendError> {
        if self.child.is_none() {
            let result = async {
                let cli = self
                    .proof()
                    .reprove(rex, false, deadline)
                    .await
                    .map_err(SendError::from)?;
                self.cleanup_empty(rex, &cli, deadline).await
            }
            .await;
            return result
                .map_err(|error| self.close_error(error, Some(true), "session preserved on stop"));
        }
        // Keep the owned handle until every failure branch has reaped it or
        // reported it. Unproved custody never authorizes remote removal.
        let proof: Result<LinkReadback, ScopeError> = async {
            self.proof().reprove(rex, true, deadline).await?;
            Ok(rex
                .inspect_link(
                    LinkSide::Holder {
                        label: self.registered.as_str(),
                        owned_session: &self.session,
                    },
                    &self.paths,
                    deadline,
                    None,
                )
                .await?)
        }
        .await;
        let Some((mut child, native)) = self.child.take() else {
            return Err(self.close_error(
                uncertain("pending cleanup has no confirmed child"),
                Some(false),
                "exact session and possible child preserved",
            ));
        };
        match proof {
            Ok(facts) => {
                let mut held = HeldForward {
                    label: self.registered.as_str().into(),
                    session: self.session.clone(),
                    peer_host: self.remote.host_id.clone(),
                    paths: self.paths.clone(),
                    child,
                    native,
                    observed: None,
                    checked: None,
                    takeover: None,
                    creation: None,
                };
                let readback = held.readback();
                #[cfg(test)]
                tests::pending_lifecycle::reject_confirmation_if_requested(&mut held);
                if let Err(error) = held.confirm_readback(&readback, &facts) {
                    let stopped = stop_unconfirmed_child(&mut held.child).await;
                    return Err(self.close_error(
                        error,
                        Some(stopped),
                        "final custody confirmation failed; remote session preserved",
                    ));
                }
                held.close(rex, deadline).await.map_err(|error| {
                    self.close_error(
                        error,
                        None,
                        "pending carrier cleanup was not fully confirmed",
                    )
                })
            }
            Err(error) => {
                let stopped = stop_unconfirmed_child(&mut child).await;
                Err(self.close_error(
                    error.into(),
                    Some(stopped),
                    "unproved session preserved on stop",
                ))
            }
        }
    }
}

async fn create_owned_session(
    cli: &Cli,
    label: &RegisteredLabel,
    display: &str,
    deadline: Instant,
) -> Result<serde_json::Value, SendError> {
    cli.create_link_session(label, display, deadline)
        .await
        .map_err(|failure| {
            let error = route_read_error(failure.error);
            if failure.started {
                unconfirmed_session(error, display, "creation was not confirmed")
            } else {
                error
            }
        })
}

fn require_launch(stop: &watch::Receiver<bool>) -> Result<(), SendError> {
    if *stop.borrow() {
        Err(uncertain(
            "daemon is stopping; no new Rex child was launched",
        ))
    } else {
        Ok(())
    }
}

async fn check_registered_scope(
    cli: &Cli,
    label: &str,
    cold_paths: Option<&PairPaths>,
    deadline: Instant,
) -> Result<(RegisteredLabel, ServerStamp), SendError> {
    check_registered_scope_expected(cli, label, cold_paths, None, deadline)
        .await
        .map_err(SendError::from)
}

async fn check_registered_scope_expected(
    cli: &Cli,
    label: &str,
    cold_paths: Option<&PairPaths>,
    expected: Option<&ServerStamp>,
    deadline: Instant,
) -> Result<(RegisteredLabel, ServerStamp), ScopeError> {
    let registered = cli.registry(deadline).await?.exact(label)?;
    let (reachable, first) = tokio::join!(
        cli.check_label(&registered, deadline),
        cli.read_link::<ServerStamp>(Some(&registered), LinkRead::Status, deadline),
    );
    let first = first.map_err(route_read_error)?;
    first.validate()?;
    if expected.is_some_and(|expected| expected != &first) {
        return Err(scope_changed("registered Rex scope changed during carrier re-proof").into());
    }
    reachable.map_err(route_read_error)?.require(&registered)?;
    let (capability, cold) = tokio::join!(
        require_linked_capabilities(cli, &registered, &first, deadline),
        async {
            if let Some(paths) = cold_paths {
                let inventory: Inventory = cli
                    .read_link(Some(&registered), LinkRead::Forwards, deadline)
                    .await
                    .map_err(route_read_error)?;
                inventory.require_cold_pair(paths)?;
            }
            Ok::<_, SendError>(())
        },
    );
    capability?;
    let last: ServerStamp = cli
        .read_link(Some(&registered), LinkRead::Status, deadline)
        .await
        .map_err(route_read_error)?;
    last.validate()?;
    if first != last {
        return Err(scope_changed("registered Rex scope changed or could not be read").into());
    }
    cold?;
    Ok((registered, first))
}

async fn observe_holder_server(
    rex: &RexAdapter,
    cli: &Cli,
    deadline: Instant,
) -> Result<LiveServer, SendError> {
    let live = rex.observe_server_with(cli, deadline).await?;
    #[cfg(test)]
    if cli.legacy_fixture {
        return Ok(live);
    }
    Box::pin(
        cli.capabilities
            .require_local(cli, &live, LocalProfile::Holder, deadline),
    )
    .await
    .map_err(|error| read_context(HELP, None, error))?;
    Ok(live)
}

fn scope_changed(message: &'static str) -> SendError {
    ScopeError::changed(uncertain(message)).into()
}

fn unconfirmed_session(mut cause: SendError, session: &str, cleanup: &str) -> SendError {
    cause.message = format!("{}; owned Rex session {session}: {cleanup}", cause.message);
    let child = possible_child(&cause);
    with_custody_context(
        cause,
        serde_json::json!({
            "possible_owned_session":session, "possible_owned_child":child, "cleanup":cleanup
        }),
    )
}

fn with_custody_context(mut cause: SendError, fields: serde_json::Value) -> SendError {
    if let (Some(serde_json::Value::Object(context)), serde_json::Value::Object(fields)) =
        (&mut cause.context, &fields)
    {
        context.extend(fields.clone());
    } else {
        cause.context = Some(fields);
    }
    cause
}

fn possible_child(error: &SendError) -> bool {
    error
        .context
        .as_ref()
        .is_some_and(|ctx| ctx["possible_owned_child"] == true)
}

async fn spawn_pinned(
    cli: &Cli,
    label: &RegisteredLabel,
    session: &str,
    paths: &PairPaths,
    uid: u32,
) -> Result<(Child, Snapshot), SendError> {
    #[cfg(test)]
    if cli.fixture_unconfirmed_kill() {
        let mut error = uncertain("could not prove the owned Rex forward child at launch");
        error.context = Some(serde_json::json!({"possible_owned_child":true}));
        return Err(error);
    }
    let mut child = cli
        .spawn_link(label, session, paths)
        .map_err(route_read_error)?;
    if let Some(pin) = child
        .id()
        .and_then(native::snapshot)
        .filter(|pin| pin.uid == uid && pin.parent == std::process::id())
    {
        return Ok((child, pin));
    }
    let stopped = stop_unconfirmed_child(&mut child).await;
    let mut error = uncertain("could not prove the owned Rex forward child at launch");
    if !stopped {
        error.context = Some(serde_json::json!({"possible_owned_child":true}));
    }
    Err(error)
}

async fn stop_unconfirmed_child(child: &mut Child) -> bool {
    timeout_at(Instant::now() + CHILD_GRACE, child.kill())
        .await
        .is_ok_and(|result| result.is_ok())
}

impl HeldForward {
    pub(crate) fn persist_receipt(
        &mut self,
        file: &super::custody::ReceiptFile,
        store: &StoreIdentity,
        facts: &LinkReadback,
    ) -> Result<(), SendError> {
        let Some(creation) = &self.creation else {
            return Ok(());
        };
        if creation.peer != facts.tunnel_server {
            return Err(scope_changed(
                "registered Rex scope changed before recording carrier custody",
            ));
        }
        let receipt = super::custody::Receipt {
            format_version: 1,
            holder: super::custody::HolderIdentity {
                host_id: store.backend_host_id.clone(),
                zynk_instance_id: store.zynk_instance_id.clone(),
            },
            registered_label: self.label.clone(),
            peer_stamp: creation.peer.clone(),
            session_id: self.session.clone(),
            dial_block_id: facts.ids.dial.clone(),
            listen_block_id: facts.ids.listen.clone(),
            paths: self.paths.clone(),
            display_label: creation.display.clone(),
        };
        file.save(&receipt).map_err(|error| {
            with_custody_context(
                error,
                serde_json::json!({
                    "session_id":self.session,"outbound_path":self.paths.dial_listen,
                    "possible_owned_child":true,"session_removed":false,
                }),
            )
        })?;
        self.creation = None;
        Ok(())
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    pub(crate) fn readback(&self) -> HolderReadback {
        HolderReadback {
            label: self.label.clone(),
            session: self.session.clone(),
            paths: self.paths.clone(),
            native: self.native,
            observed: self.observed.clone(),
        }
    }

    pub(crate) fn exited(&mut self) -> bool {
        self.child.try_wait().is_ok_and(|status| status.is_some())
    }

    pub(crate) fn takeover_pending(&self) -> bool {
        self.takeover.is_some()
    }

    pub(crate) fn peer_host(&self) -> &str {
        &self.peer_host
    }

    pub(crate) fn retirement_conflict(&self) -> Option<SendError> {
        let message = if self.takeover_pending() {
            "replacement exited before checked Hello; its owner transition is not proved"
        } else if self.observed.is_none() {
            "owned Rex child exited before first proved readback"
        } else if self.checked.is_none() {
            "owned Rex child exited before first checked Hello; outbound inode is unproved"
        } else {
            return None;
        };
        let mut error = uncertain(message);
        error.context = Some(serde_json::json!({
            "session_id":self.session, "outbound_path":self.paths.dial_listen
        }));
        Some(error)
    }

    pub(crate) fn unconfirmed_takeover(&self, error: &SendError) -> Option<SendError> {
        possible_child(error).then(|| {
            unconfirmed_session(
                error.clone(),
                &self.session,
                "takeover child shutdown was not confirmed; session preserved",
            )
        })
    }

    pub(crate) async fn take_over(
        &mut self,
        rex: &RexAdapter,
        store: &StoreIdentity,
        deadline: Instant,
        stop: &watch::Receiver<bool>,
    ) -> Result<Takeover, SendError> {
        if let Some(conflict) = self.retirement_conflict() {
            return Err(conflict);
        }
        let checked = self
            .checked
            .as_ref()
            .ok_or_else(|| uncertain("no proved owned pair remains for Rex takeover"))?;
        let previous = &checked.pair.ids;
        // Preserve both pre-loss owners through confirmation, when readbacks
        // can already report a different owner for the replacement child.
        let previous_owners = PreviousOwners {
            checked: previous.owner.clone(),
            observed: self
                .observed
                .as_ref()
                .map(|pair| &pair.ids.owner)
                .filter(|owner| *owner != &previous.owner)
                .cloned(),
        };
        let cli = rex.cli(deadline).await?.for_link(None);
        let (local, registered) = tokio::join!(
            observe_holder_server(rex, &cli, deadline),
            check_registered_scope(&cli, &self.label, None, deadline),
        );
        let local = local?;
        let (label, before) = registered?;
        if local.record.epoch.host_id != store.backend_host_id || before.host_id != self.peer_host {
            return Err(uncertain("Rex takeover changed the bound host"));
        }
        let inventory: Inventory = cli
            .read_link(Some(&label), LinkRead::Forwards, deadline)
            .await
            .map_err(route_read_error)?;
        if inventory.require_cold_pair(&self.paths).is_ok()
            && !inventory
                .forwards
                .iter()
                .any(|row| row.session_id == self.session)
            && session_absent(&cli, &label, &before, &self.session, deadline).await?
        {
            if !self.exited() {
                return Err(uncertain("the old Rex forward child has not been reaped"));
            }
            require_absent_leaf(&self.paths.dial_listen, local.native.uid)
                .map_err(|_| uncertain("the retired Rex carrier's outbound path is occupied"))?;
            return Ok(Takeover::SessionGone);
        }
        inventory.require_orphan(&self.paths, previous)?;
        let (blocks, clients, dial, listen) = tokio::join!(
            cli.read_link::<Blocks>(Some(&label), LinkRead::Blocks(&self.session), deadline),
            cli.read_link::<Clients>(Some(&label), LinkRead::Clients, deadline),
            cli.read_link::<TunnelInfo>(
                Some(&label),
                LinkRead::Tunnel(&self.session, &previous.dial),
                deadline
            ),
            cli.read_link::<TunnelInfo>(
                Some(&label),
                LinkRead::Tunnel(&self.session, &previous.listen),
                deadline
            ),
        );
        let mut dial = dial.map_err(route_read_error)?;
        let mut listen = listen.map_err(route_read_error)?;
        // Rex API com.superlogical.tunnel.info: last_owner is "Left out if the
        // tunnel has had no owner since it was created or restored."
        // Only this orphan pre-check can substitute the expected owner for an
        // omission, after proving the same host is in a different instance
        // from the last checked Hello.
        if before.instance_id != checked.pair.peer_rex_instance {
            for tunnel in [&mut dial, &mut listen] {
                tunnel
                    .last_owner
                    .get_or_insert_with(|| previous.owner.clone());
            }
        }
        CandidatePair {
            ids: previous.clone(),
            paths: self.paths.clone(),
        }
        .tunnels_match(&dial, &listen)?;
        let blocks = blocks.map_err(route_read_error)?.blocks;
        if blocks.len() != 2
            || [
                (&previous.dial, "com.superlogical.tunnel.dial"),
                (&previous.listen, "com.superlogical.tunnel.listen"),
            ]
            .iter()
            .any(|(id, flavor)| {
                !blocks.iter().any(|block| {
                    &block.block_id == *id
                        && block.creator_name == "com.superlogical.tunnel"
                        && block.flavor == *flavor
                        && block
                            .owner
                            .as_ref()
                            .is_none_or(|owner| owner == &previous.owner)
                })
            })
            || clients
                .map_err(route_read_error)?
                .clients
                .iter()
                .any(|client| {
                    previous_owners.contains(&client.client_id)
                        && client.connection_state.as_deref() == Some("connected")
                })
        {
            return Err(uncertain(
                "the saved Rex orphan has an unproved block or current owner",
            ));
        }
        let (repeated, last, registry, local_last) = tokio::join!(
            cli.read_link::<Inventory>(Some(&label), LinkRead::Forwards, deadline),
            cli.read_link::<ServerStamp>(Some(&label), LinkRead::Status, deadline),
            cli.registry(deadline),
            cli.read(super::super::Read::Status, deadline),
        );
        repeated
            .map_err(route_read_error)?
            .require_orphan(&self.paths, previous)?;
        registry?.exact(label.as_str())?;
        let local_last = local_last?;
        if before != last.map_err(route_read_error)?
            || !local.record.epoch.matches(&local_last)
            || local_last["pid"].as_u64() != Some(u64::from(local.record.pid))
            || native::snapshot(local.record.pid) != Some(local.native)
            || !self.exited()
        {
            return Err(uncertain(
                "Rex scope or child changed during takeover readback",
            ));
        }
        let path = &self.paths.dial_listen;
        if require_absent_leaf(path, local.native.uid).is_err()
            && !self
                .checked
                .as_ref()
                .is_some_and(|checked| checked.outbound.verify(path, local.native.uid).is_ok())
        {
            return Err(uncertain(
                "Rex takeover found an unproved local outbound endpoint; path preserved",
            ));
        }
        let old_pid = self.native.principal.pid;
        require_launch(stop)?;
        let (child, native) =
            spawn_pinned(&cli, &label, &self.session, &self.paths, local.native.uid).await?;
        self.child = child;
        self.native = native;
        self.takeover = Some(PendingTakeover {
            previous_owners,
            peer_rex_instance: before.instance_id,
        });
        self.checked = None;
        tracing::debug!(target:"zynk::rex_link", old_pid, pid = native.principal.pid,
            birth = native.principal.start_time, uid = native.uid, session = %self.session, "Rex holder pinned takeover child");
        Ok(Takeover::Reattached)
    }

    pub(crate) fn confirm_readback(
        &mut self,
        readback: &HolderReadback,
        facts: &LinkReadback,
    ) -> Result<CarrierIdentity, SendError> {
        if self.native != readback.native {
            return Err(uncertain("Rex holder changed during inspection"));
        }
        self.check_custody(facts)?;
        let instance = &facts.tunnel_server.instance_id;
        let pair = match &self.observed {
            Some(current)
                if current.ids == facts.ids
                    && &current.peer_rex_instance == instance
                    && current.local_rex == facts.local.native =>
            {
                // Concurrent inspections of the same scope can all check Hello.
                Arc::clone(current)
            }
            Some(current)
                if readback
                    .observed
                    .as_ref()
                    .is_none_or(|start| !Arc::ptr_eq(start, current)) =>
            {
                // This inspection overlapped a scope change. Only a fresh
                // inspection may supersede the current scope.
                return Err(uncertain("Rex holder scope changed during inspection"));
            }
            _ => {
                let pair = Arc::new(HolderPair {
                    ids: facts.ids.clone(),
                    peer_rex_instance: instance.clone(),
                    local_rex: facts.local.native,
                });
                self.observed = Some(Arc::clone(&pair));
                pair
            }
        };
        Ok(CarrierIdentity::for_holder(
            self.native,
            self.paths.reverse_target.clone(),
            self.paths.dial_listen.clone(),
            pair,
        ))
    }

    pub(crate) fn remember_outbound(
        &mut self,
        custody: &CarrierIdentity,
        path_pin: CheckedPath,
    ) -> Result<(), SendError> {
        let Some(pair) = custody.holder_pair(self.native).filter(|pair| {
            self.observed
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(pair, current))
                && path_pin
                    .verify(&self.paths.dial_listen, self.native.uid)
                    .is_ok()
        }) else {
            return Err(uncertain(
                "Rex holder or outbound path changed before recording Hello",
            ));
        };
        self.checked = Some(CheckedCustody {
            pair: Arc::clone(pair),
            outbound: Arc::new(path_pin),
        });
        self.takeover = None;
        Ok(())
    }

    pub(crate) fn pulse_pin(
        &mut self,
        ids: &CarrierIds,
        peer_rex_instance: &str,
    ) -> Option<PulsePin> {
        let checked = self.checked.as_ref()?;
        if &checked.pair.ids != ids || checked.pair.peer_rex_instance != peer_rex_instance {
            return None;
        }
        let pin = PulsePin {
            custody: CarrierIdentity::for_holder(
                self.native,
                self.paths.reverse_target.clone(),
                self.paths.dial_listen.clone(),
                Arc::clone(&checked.pair),
            ),
            outbound: Arc::clone(&checked.outbound),
        };
        self.pulse_is_current(&pin).then_some(pin)
    }

    pub(crate) fn pulse_is_current(&mut self, pin: &PulsePin) -> bool {
        !self.exited()
            && self.takeover.is_none()
            && pin.custody.holder_pair(self.native).is_some_and(|pair| {
                self.observed
                    .as_ref()
                    .is_some_and(|observed| Arc::ptr_eq(observed, pair))
                    && self.checked.as_ref().is_some_and(|checked| {
                        Arc::ptr_eq(&checked.pair, pair)
                            && checked.outbound.same_path(&pin.outbound)
                    })
                    && native::snapshot(pair.local_rex.principal.pid) == Some(pair.local_rex)
                    && pin
                        .outbound
                        .verify(&self.paths.dial_listen, self.native.uid)
                        .is_ok()
            })
    }

    pub(crate) fn observed_carrier(&self) -> Option<&CarrierIds> {
        self.observed.as_ref().map(|pair| &pair.ids)
    }

    fn check_custody(&self, facts: &LinkReadback) -> Result<(), SendError> {
        let CarrierIds {
            session,
            dial,
            listen,
            ..
        } = &facts.ids;
        if session != &self.session
            || facts.paths != self.paths
            || facts.independently_observed_peer().map(|(host, _)| host) != Some(&self.peer_host)
            || native::snapshot(self.native.principal.pid) != Some(self.native)
        {
            return Err(uncertain("Rex carrier no longer belongs to this holder"));
        }
        if self
            .observed
            .as_ref()
            .is_some_and(|pair| &pair.ids.dial != dial || &pair.ids.listen != listen)
        {
            return Err(uncertain("Rex takeover landed on different block IDs"));
        }
        if let Some(takeover) = &self.takeover {
            if takeover.previous_owners.contains(&facts.ids.owner) {
                return Err(uncertain("Rex takeover did not acquire a new Rex owner"));
            }
            // Do not promote a preflight instance from a different restore
            // than the one that actually proved the replacement.
            if takeover.peer_rex_instance != facts.tunnel_server.instance_id {
                return Err(uncertain(
                    "Rex instance changed before takeover confirmation",
                ));
            }
        }
        Ok(())
    }

    /// Call only after stopping admission and dropping application streams.
    pub async fn close(mut self, rex: &RexAdapter, deadline: Instant) -> Result<(), SendError> {
        let stopped = self.stop_child(deadline).await;
        let cleanup = if stopped.is_ok() {
            async {
                let deadline = RexAdapter::deadline();
                let cli = rex.cli(deadline).await?.for_link(None);
                let (local, registered) = tokio::join!(
                    observe_holder_server(rex, &cli, deadline),
                    check_registered_scope(&cli, &self.label, None, deadline),
                );
                let local = local?;
                let (label, remote) = registered?;
                if remote.host_id != self.peer_host {
                    return Err(scope_changed("refusing cleanup on a different Rex host"));
                }
                let scope = CreatedCarrier {
                    local: &local,
                    remote: &remote,
                    label: &label,
                    session: &self.session,
                    paths: &self.paths,
                    stale: None,
                };
                cleanup_session(
                    rex,
                    &cli,
                    &scope,
                    self.observed.as_ref().map(|pair| &pair.ids),
                    deadline,
                )
                .await
            }
            .await
        } else {
            Err(uncertain(
                "session not removed because child shutdown was unconfirmed",
            ))
        };
        let path_left = require_absent_leaf(&self.paths.dial_listen, self.native.uid).is_err();
        if stopped.is_ok() && cleanup.is_ok() && !path_left {
            return Ok(());
        }
        let child_stopped = stopped.is_ok();
        let session_removed = cleanup.is_ok();
        let context = cleanup
            .as_ref()
            .err()
            .and_then(|error| error.context.clone())
            .or_else(|| {
                stopped
                    .as_ref()
                    .err()
                    .and_then(|error| error.context.clone())
            });
        let mut reasons = [stopped.err(), cleanup.err()]
            .into_iter()
            .flatten()
            .map(|error| error.message)
            .collect::<Vec<_>>();
        if path_left {
            reasons.push("local outbound endpoint not confirmed absent; path preserved".into());
        }
        let mut error = uncertain("owned Rex session cleanup was not fully confirmed");
        error.context = context;
        let removal = if session_removed { " removed" } else { "" };
        error.message = format!(
            "owned Rex session {}{removal}, path {}: {}",
            self.session,
            self.paths.dial_listen.display(),
            reasons.join("; ")
        );
        Err(with_custody_context(
            error,
            serde_json::json!({
                "session_id":self.session, "outbound_path":self.paths.dial_listen,
                "child_stopped":child_stopped,"session_removed":session_removed,"path_preserved":path_left
            }),
        ))
    }

    async fn stop_child(&mut self, deadline: Instant) -> Result<(), SendError> {
        if self.exited() {
            return Ok(());
        }
        if !self.signal_child(libc::SIGTERM) && !self.exited() {
            return Err(uncertain("could not signal the pinned Rex child"));
        }
        if timeout_at(deadline, self.child.wait())
            .await
            .is_ok_and(|wait| wait.is_ok())
        {
            return Ok(());
        }
        if !self.exited() {
            if self.signal_child(libc::SIGKILL) {
                tracing::warn!(target:"zynk::rex_link", pid = self.native.principal.pid, "owned Rex child exceeded TERM grace; sent KILL");
            } else if !self.exited() {
                return Err(uncertain("could not stop the pinned Rex child after TERM"));
            }
        }
        timeout_at(Instant::now() + CHILD_GRACE, self.child.wait())
            .await
            .map_err(|_| uncertain("could not reap the pinned Rex child after KILL"))?
            .map_err(|_| uncertain("could not reap the owned Rex child"))?;
        Ok(())
    }

    fn signal_child(&self, signal: libc::c_int) -> bool {
        let pid = self.native.principal.pid;
        self.child.id() == Some(pid)
            && native::snapshot(pid) == Some(self.native)
            && libc::pid_t::try_from(pid).is_ok_and(|pid| {
                // SAFETY: this is the exact native child, held and unreaped.
                unsafe { libc::kill(pid, signal) == 0 }
            })
    }
}

async fn cleanup_session(
    rex: &RexAdapter,
    cli: &Cli,
    scope: &CreatedCarrier<'_>,
    known: Option<&CarrierIds>,
    deadline: Instant,
) -> Result<(), SendError> {
    let now: ServerStamp = cli
        .read_link(Some(scope.label), LinkRead::Status, deadline)
        .await
        .map_err(route_read_error)?;
    now.validate()?;
    if now != *scope.remote {
        return Err(scope_changed("registered Rex scope changed before cleanup"));
    }
    let cleanup = cleanup_present_session(rex, cli, scope, known, deadline).await;
    if cleanup
        .as_ref()
        .err()
        .is_some_and(|error| ScopeError::from(error.clone()).is_changed())
    {
        return cleanup;
    }
    if cleanup.is_err()
        && session_absent(cli, scope.label, &now, scope.session, deadline)
            .await
            .is_ok_and(|absent| absent)
    {
        return Ok(());
    }
    cleanup
}

async fn session_absent(
    cli: &Cli,
    label: &RegisteredLabel,
    before: &ServerStamp,
    session: &str,
    deadline: Instant,
) -> Result<bool, SendError> {
    let page = cli
        .read_link(Some(label), LinkRead::Sessions, deadline)
        .await
        .map_err(route_read_error)?;
    let after: ServerStamp = cli
        .read_link(Some(label), LinkRead::Status, deadline)
        .await
        .map_err(route_read_error)?;
    if *before != after {
        return Err(uncertain(
            "registered Rex scope changed during session readback",
        ));
    }
    // API31 session IDs are never reused. Unrelated sessions opening or
    // closing do not invalidate a successful readback of the exact ID.
    let sessions = catalog::sessions(&page)
        .map_err(|error| route_read_error(read_context("session.list", Some(label), error)))?;
    Ok(!sessions.contains_key(session))
}

async fn cleanup_present_session(
    rex: &RexAdapter,
    cli: &Cli,
    scope: &CreatedCarrier<'_>,
    known: Option<&CarrierIds>,
    deadline: Instant,
) -> Result<(), SendError> {
    let blocks: serde_json::Value = cli
        .read_link(Some(scope.label), LinkRead::Blocks(scope.session), deadline)
        .await
        .map_err(route_read_error)?;
    let blocks = recovery::blocks(blocks)?;
    let mut owned = Vec::new();
    for block in &blocks.blocks {
        if block.creator_name != "com.superlogical.tunnel"
            || !known.is_some_and(|ids| {
                (ids.dial == block.block_id && block.flavor == "com.superlogical.tunnel.dial")
                    || (ids.listen == block.block_id
                        && block.flavor == "com.superlogical.tunnel.listen")
            })
        {
            return Err(uncertain(
                "the dedicated Rex session contains an untracked block; not removed",
            ));
        }
        owned.push(block.block_id.as_str());
    }
    close_identity_bracket(rex, cli, scope.label, scope.local, scope.remote, deadline).await?;
    cli.close_link_blocks(scope.label, scope.session, &owned, deadline)
        .await
        .map_err(route_read_error)?;
    let left: serde_json::Value = cli
        .read_link(Some(scope.label), LinkRead::Blocks(scope.session), deadline)
        .await
        .map_err(route_read_error)?;
    if !recovery::blocks(left)?.blocks.is_empty() {
        return Err(uncertain(
            "the dedicated Rex session is no longer empty; not removed",
        ));
    }
    close_identity_bracket(rex, cli, scope.label, scope.local, scope.remote, deadline).await?;
    cli.destroy_link_session(scope.label, scope.session, deadline)
        .await
        .map_err(route_read_error)
}

async fn close_identity_bracket(
    _rex: &RexAdapter,
    cli: &Cli,
    label: &RegisteredLabel,
    local: &LiveServer,
    peer: &ServerStamp,
    deadline: Instant,
) -> Result<(), SendError> {
    let (registry, last, local_last) = tokio::join!(
        cli.registry(deadline),
        cli.read_link::<ServerStamp>(Some(label), LinkRead::Status, deadline),
        cli.read(super::super::Read::Status, deadline),
    );
    // Compare every valid identity before allowing sibling errors to hide it.
    if last
        .as_ref()
        .is_ok_and(|last| last.validate().is_ok() && last != peer)
    {
        return Err(scope_changed(
            "registered Rex scope changed before exact carrier cleanup",
        ));
    }
    if let Ok(value) = &local_last {
        if let Ok(current) = super::super::wire::control_status(value) {
            if current.epoch != local.record.epoch
                || current.pid != local.record.pid
                || current.socket != local.record.socket
            {
                return Err(scope_changed(
                    "local Rex scope changed before exact carrier cleanup",
                ));
            }
        }
    }
    registry?.exact(label.as_str())?;
    let last = last.map_err(route_read_error)?;
    last.validate()?;
    let closing = super::super::wire::control_status(&local_last?)?;
    #[cfg(all(test, target_os = "linux"))]
    let _pressure = crate::test_support::fd_pressure::Pressure::if_armed(&local.record.socket);
    let sampled = native::snapshot(local.record.pid).ok_or_else(|| {
        uncertain("local Rex identity is unavailable before exact carrier cleanup")
    })?;
    if closing.epoch != local.record.epoch
        || closing.pid != local.record.pid
        || sampled != local.native
    {
        return Err(scope_changed(
            "local Rex identity changed before exact carrier cleanup",
        ));
    }
    cli.check_file()?;
    if Instant::now() >= deadline {
        return Err(uncertain("carrier cleanup identity proof expired"));
    }
    Ok(())
}
