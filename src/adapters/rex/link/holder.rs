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
}

impl CreatedCarrier<'_> {
    async fn current_cli(
        &self,
        rex: &RexAdapter,
        previous: &Cli,
        launched: bool,
        deadline: Instant,
    ) -> Result<Cli, SendError> {
        if previous.check_file().is_ok() {
            return Ok(previous.clone());
        }
        let cli = rex.cli(deadline).await?.for_link(None);
        let (local, registered) = tokio::join!(
            observe_holder_server(rex, &cli, deadline),
            check_registered_scope(&cli, self.label.as_str(), None, deadline),
        );
        let (label, stamp) = registered?;
        let same_local = |live: &LiveServer| {
            live.native == self.local.native
                && live.record.epoch == self.local.record.epoch
                && live.record.socket == self.local.record.socket
        };
        if &stamp != self.remote || !same_local(&local?) {
            return Err(uncertain(
                "Rex scope changed while replacing the carrier CLI",
            ));
        }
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
                return Err(uncertain("Rex carrier changed while replacing the CLI"));
            }
        } else {
            require_absent_leaf(&self.paths.dial_listen, self.local.native.uid).map_err(|_| {
                uncertain("the confirmed empty carrier's outbound path is occupied")
            })?;
            let blocks: Blocks = cli
                .read_link(Some(&label), LinkRead::Blocks(self.session), deadline)
                .await
                .map_err(route_read_error)?;
            let after: ServerStamp = cli
                .read_link(Some(&label), LinkRead::Status, deadline)
                .await
                .map_err(route_read_error)?;
            if !blocks.blocks.is_empty() || after != *self.remote {
                return Err(uncertain(
                    "the confirmed carrier is no longer empty in the same Rex scope",
                ));
            }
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
    pub async fn start_holder(
        &self,
        config: &RexLinkConfig,
        store: &StoreIdentity,
        expected_peer: Option<&str>,
        deadline: Instant,
        stop: &watch::Receiver<bool>,
    ) -> Result<HeldForward, SendError> {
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
        let mut cli = self.cli(deadline).await?.for_link(None);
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
        crate::authority::unix_path::require_absent_leaf(&paths.dial_listen, local.native.uid)
            .map_err(|_| uncertain("the local outbound Rex socket path is not free and private"))?;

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
        let created = CreatedCarrier {
            local: &local,
            remote: &remote,
            label: &registered,
            session: &session,
            paths: &paths,
        };
        cli = created
            .current_cli(self, &cli, false, deadline)
            .await
            .map_err(|error| {
                unconfirmed_session(
                    error,
                    &session,
                    "CLI replacement custody check failed; session preserved",
                )
            })?;
        let child_and_pin = match require_launch(stop) {
            Ok(()) => spawn_pinned(&cli, &registered, &session, &paths, local.native.uid).await,
            Err(error) => Err(error),
        };
        let (mut child, native) = match child_and_pin {
            Ok(owned) => owned,
            Err(error) => {
                if possible_child(&error) {
                    return Err(unconfirmed_session(
                        error,
                        &session,
                        "child shutdown was not confirmed; session preserved",
                    ));
                }
                let cleanup = async {
                    let deadline = RexAdapter::deadline();
                    let cli = created.current_cli(self, &cli, false, deadline).await?;
                    cleanup_session(&cli, &registered, &remote.host_id, &session, None, deadline)
                        .await
                }
                .await;
                if let Err(cleanup) = cleanup {
                    return Err(unconfirmed_session(
                        error,
                        &session,
                        &format!("cleanup failed: {}", cleanup.message),
                    ));
                }
                return Err(error);
            }
        };
        let confirmed = async {
            // A replaced executable must re-prove this exact receipt and
            // carrier before publication, without creating another session.
            cli = created.current_cli(self, &cli, true, deadline).await?;
            let first = cli
                .read_link::<ServerStamp>(Some(&registered), LinkRead::Status, deadline)
                .await;
            if cli.check_file().is_err() {
                cli = created.current_cli(self, &cli, true, deadline).await?;
                cli.read_link::<ServerStamp>(Some(&registered), LinkRead::Status, deadline)
                    .await
            } else {
                first
            }
        }
        .await
        .map_err(route_read_error)
        .and_then(|after| {
            if after == remote && expected_peer.is_none_or(|host| host == after.host_id) {
                Ok(())
            } else {
                Err(uncertain(
                    "registered Rex scope changed after carrier launch",
                ))
            }
        });
        if let Err(error) = confirmed {
            // The local child handle is ours. The session's remote custody is unproved.
            let stopped = stop_unconfirmed_child(&mut child).await;
            let cleanup = if stopped {
                "local forward child stopped and session preserved"
            } else {
                "child shutdown was not confirmed and session preserved"
            };
            let error = with_custody_context(
                error,
                serde_json::json!({
                    "outbound_path": paths.dial_listen,
                    "possible_owned_child": !stopped
                }),
            );
            return Err(unconfirmed_session(error, &session, cleanup));
        }
        Ok(HeldForward {
            label: label.into(),
            session,
            peer_host: remote.host_id,
            paths,
            child,
            native,
            observed: None,
            checked: None,
            takeover: None,
        })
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
    let registered = cli.registry(deadline).await?.exact(label)?;
    let (reachable, first) = tokio::join!(
        cli.check_label(&registered, deadline),
        cli.read_link::<ServerStamp>(Some(&registered), LinkRead::Status, deadline),
    );
    reachable.map_err(route_read_error)?.require(&registered)?;
    let first = first.map_err(route_read_error)?;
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
    let last = cli
        .read_link(Some(&registered), LinkRead::Status, deadline)
        .await
        .map_err(route_read_error)?;
    if first != last {
        return Err(uncertain(
            "registered Rex scope changed or could not be read",
        ));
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
                let (label, _) = check_registered_scope(&cli, &self.label, None, deadline).await?;
                cleanup_session(
                    &cli,
                    &label,
                    &self.peer_host,
                    &self.session,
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
    cli: &Cli,
    label: &RegisteredLabel,
    host: &str,
    session: &str,
    known: Option<&CarrierIds>,
    deadline: Instant,
) -> Result<(), SendError> {
    let now: ServerStamp = cli
        .read_link(Some(label), LinkRead::Status, deadline)
        .await
        .map_err(route_read_error)?;
    if now.host_id != host {
        return Err(uncertain("refusing cleanup on a different Rex host"));
    }
    let cleanup = cleanup_present_session(cli, label, session, known, deadline).await;
    if cleanup.is_err()
        && session_absent(cli, label, &now, session, deadline)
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
    cli: &Cli,
    label: &RegisteredLabel,
    session: &str,
    known: Option<&CarrierIds>,
    deadline: Instant,
) -> Result<(), SendError> {
    let blocks: Blocks = cli
        .read_link(Some(label), LinkRead::Blocks(session), deadline)
        .await
        .map_err(route_read_error)?;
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
    cli.close_link_blocks(label, session, &owned, deadline)
        .await
        .map_err(route_read_error)?;
    let left: Blocks = cli
        .read_link(Some(label), LinkRead::Blocks(session), deadline)
        .await
        .map_err(route_read_error)?;
    if !left.blocks.is_empty() {
        return Err(uncertain(
            "the dedicated Rex session is no longer empty; not removed",
        ));
    }
    cli.destroy_link_session(label, session, deadline)
        .await
        .map_err(route_read_error)
}
