//! Pinned API31 tunnel observations, not native socket authority.
use super::{
    capabilities::{LocalProfile, HELP},
    cli::{Cli, LinkRead},
    read::read_context,
    scope::ScopeError,
    wire::{self, ApiRange},
    LiveServer, ReadScope, RexAdapter,
};
use crate::{
    authority::native,
    bridge::wire::{CarrierIds, Role},
    core::{config::RexLinkConfig, endpoint::valid_route_name, message::SendError},
};
use serde::Deserialize;
use std::path::PathBuf;
use tokio::time::Instant;

pub(crate) mod custody;
pub(crate) mod events;
mod holder;
mod socket;
pub use holder::HeldForward;
pub(crate) use holder::{HolderStart, PendingCarrier, Takeover};
#[cfg(test)]
pub(crate) use socket::fixture_pair;
pub use socket::{CarrierIdentity, CarrierListenerPin, CarrierSocket};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
pub struct PairPaths {
    pub dial_listen: PathBuf,
    pub dial_target: PathBuf,
    pub reverse_listen: PathBuf,
    pub reverse_target: PathBuf,
}

impl From<&RexLinkConfig> for PairPaths {
    fn from(config: &RexLinkConfig) -> Self {
        Self {
            dial_listen: config.holder_dir.join(RexLinkConfig::OUTBOUND),
            dial_target: config.attached_dir.join(RexLinkConfig::INBOUND),
            reverse_listen: config.attached_dir.join(RexLinkConfig::OUTBOUND),
            reverse_target: config.holder_dir.join(RexLinkConfig::INBOUND),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Inventory {
    forwards: Vec<Forward>,
}

#[derive(Clone, Debug, Deserialize)]
struct Forward {
    session_id: String,
    block_id: String,
    direction: String,
    state: String,
    client: Option<String>,
    listen: PathBuf,
    connect: PathBuf,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Blocks {
    blocks: Vec<Block>,
}

#[derive(Clone, Debug, Deserialize)]
struct Block {
    block_id: String,
    creator_name: String,
    flavor: String,
    owner: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Clients {
    clients: Vec<Client>,
}

#[derive(Clone, Debug, Deserialize)]
struct Client {
    client_id: String,
    connection_state: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TunnelInfo {
    flavor: String,
    address: Option<PathBuf>,
    target: Option<PathBuf>,
    client_address: Option<PathBuf>,
    client_target: Option<PathBuf>,
    last_owner: Option<String>,
    connections: Option<u64>,
}

#[derive(Debug)]
pub struct CandidatePair {
    ids: CarrierIds,
    paths: PairPaths,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
pub(super) struct ServerStamp {
    pub(super) host_id: String,
    pub(super) instance_id: String,
    pid: u32,
    #[serde(flatten)]
    api: ApiRange,
}

impl ServerStamp {
    pub(super) fn validate(&self) -> Result<(), SendError> {
        self.api.require_api31()?;
        if self.pid == 0 || !wire::id(&self.host_id) || !wire::id(&self.instance_id) {
            return Err(uncertain("registered Rex server identity is incomplete"));
        }
        Ok(())
    }

    pub(super) fn confirm_version(&self, value: &serde_json::Value) -> Result<(), SendError> {
        if wire::server_range(value, "server.version")? != self.api {
            return Err(uncertain(
                "registered Rex API range changed during readback",
            ));
        }
        Ok(())
    }
}

async fn require_linked_capabilities(
    cli: &Cli,
    label: &RegisteredLabel,
    stamp: &ServerStamp,
    deadline: Instant,
) -> Result<(), ScopeError> {
    stamp.validate().map_err(route_read_error)?;
    #[cfg(test)]
    if cli.legacy_fixture {
        let version = cli
            .read_link(Some(label), LinkRead::Version, deadline)
            .await
            .map_err(route_read_error)?;
        return stamp
            .confirm_version(&version)
            .map_err(route_read_error)
            .map_err(ScopeError::from);
    }
    Box::pin(cli.capabilities.require_linked(cli, label, stamp, deadline))
        .await
        .map_err(|error| {
            error.map(|cause| route_read_error(read_context(HELP, Some(label), cause)))
        })
}

fn confirm_unchanged(
    before: &ServerStamp,
    after: &ServerStamp,
    ids: CarrierIds,
    repeated_pair: &CandidatePair,
) -> Result<CarrierIds, SendError> {
    before.validate()?;
    after.validate()?;
    if before != after || &ids != repeated_pair.ids() {
        return Err(ScopeError::changed(uncertain(
            "Rex scope or carrier changed during link readback",
        ))
        .into());
    }
    Ok(ids)
}

#[derive(Clone, Copy, Debug)]
pub enum LinkSide<'a> {
    Holder {
        label: &'a str,
        owned_session: &'a str,
    },
    Attached,
}

/// Correlated Rex readbacks, not native stream or application authority.
pub struct LinkReadback {
    local: LiveServer,
    tunnel_server: ServerStamp,
    verified_peer_rex: bool,
    ids: CarrierIds,
    paths: PairPaths,
}

impl LinkReadback {
    pub fn carrier(&self) -> &CarrierIds {
        &self.ids
    }

    pub fn local_rex(&self) -> (&str, &str) {
        (
            &self.local.record.epoch.host_id,
            &self.local.record.epoch.instance_id,
        )
    }

    pub fn role(&self) -> Role {
        if self.verified_peer_rex {
            Role::Holder
        } else {
            Role::Attached
        }
    }

    pub fn independently_observed_peer(&self) -> Option<(&str, &str)> {
        self.verified_peer_rex
            .then_some((&self.tunnel_server.host_id, &self.tunnel_server.instance_id))
    }

    pub fn attached_custody(&self) -> Result<CarrierIdentity, SendError> {
        if self.verified_peer_rex {
            return Err(uncertain("the holder needs the exact owned forward child"));
        }
        Ok(CarrierIdentity::new(
            self.local.native,
            self.paths.dial_target.clone(),
            self.paths.reverse_listen.clone(),
            self.ids.clone(),
        ))
    }
}

#[derive(Debug, Deserialize)]
pub struct Registry {
    hosts: Vec<RegistryRow>,
    warnings: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RegistryRow {
    host: RegistryHost,
    held: bool,
}

#[derive(Debug, Deserialize)]
struct RegistryHost {
    label: String,
}

#[derive(Debug, Deserialize)]
pub struct Reachability {
    hosts: Vec<ReachabilityRow>,
}

#[derive(Debug, Deserialize)]
struct ReachabilityRow {
    label: String,
    status: String,
    detail: Option<String>,
}

#[derive(Debug)]
pub struct RegisteredLabel(String);

impl RegisteredLabel {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Registry {
    pub fn exact(&self, label: &str) -> Result<RegisteredLabel, SendError> {
        fn unregistered() -> SendError {
            SendError {
                code: "backend_host_unregistered".into(),
                message: "no exact registered Rex label matches the selector".into(),
                context: None,
            }
        }
        if !valid_route_name(label) {
            return Err(unregistered());
        }
        if !self.warnings.is_empty() {
            return Err(uncertain("Rex did not report a complete host registry"));
        }
        let mut matches = self
            .hosts
            .iter()
            .filter(|row| row.host.label.eq_ignore_ascii_case(label));
        let row = matches.next().ok_or_else(unregistered)?;
        if matches.next().is_some() {
            return Err(uncertain("Rex reported an ambiguous host label"));
        }
        if row.host.label != label {
            return Err(unregistered());
        }
        if row.held {
            return Err(uncertain("the Rex host registration is held"));
        }
        Ok(RegisteredLabel(row.host.label.clone()))
    }
}

impl Reachability {
    pub fn require(&self, label: &RegisteredLabel) -> Result<(), SendError> {
        if matches!(self.hosts.as_slice(), [row]
            if row.label == label.as_str()
                && row.status == "reachable"
                && row.detail.as_ref().is_none_or(String::is_empty))
        {
            Ok(())
        } else {
            Err(uncertain("Rex did not confirm the exact registered host"))
        }
    }
}

fn uncertain(message: &'static str) -> SendError {
    SendError {
        code: "backend_host_unreachable".into(),
        message: message.into(),
        context: None,
    }
}

fn route_read_error(mut error: SendError) -> SendError {
    match error.code.as_str() {
        "backend_unsupported" => error.code = "backend_host_unsupported".into(),
        "backend_unavailable" => error.code = "backend_host_unreachable".into(),
        _ => {}
    }
    error
}

fn scoped_read_error(linked: bool, error: SendError) -> SendError {
    if linked {
        route_read_error(error)
    } else {
        error
    }
}

impl RexAdapter {
    /// Call for a readiness check or after committing an origin reservation.
    /// No input, agent assertion, or user payload may cross during readback.
    pub async fn inspect_link(
        &self,
        side: LinkSide<'_>,
        paths: &PairPaths,
        deadline: Instant,
        probe: Option<tokio::sync::watch::Receiver<usize>>,
    ) -> Result<LinkReadback, SendError> {
        Box::pin(self.inspect_link_phase(side, paths, deadline, probe)).await
    }

    async fn inspect_link_phase(
        &self,
        side: LinkSide<'_>,
        paths: &PairPaths,
        deadline: Instant,
        probe: Option<tokio::sync::watch::Receiver<usize>>,
    ) -> Result<LinkReadback, SendError> {
        let cli = self.cli(deadline).await?.for_link(probe);
        let local = async {
            let mut scope = self.read_scope_with(cli.clone(), deadline).await?;
            let live = scope.observe_server(deadline).await?;
            let profile = match side {
                LinkSide::Holder { .. } => LocalProfile::Holder,
                LinkSide::Attached => LocalProfile::Attached,
            };
            scope.require_capabilities(&live, profile).await?;
            Ok::<_, SendError>((scope, live))
        };
        let (mut reads, local, middle) = if matches!(side, LinkSide::Holder { .. }) {
            let (local, middle) = tokio::join!(
                local,
                inspect_pair_middle(&cli, None, side, paths, deadline),
            );
            if let Err(error) = &middle {
                if ScopeError::from(error.clone()).is_changed() {
                    return Err(error.clone());
                }
            }
            let (reads, live) = local?;
            (reads, live, middle?)
        } else {
            let (mut reads, live) = local.await?;
            let middle = inspect_pair_middle(&cli, Some(&mut reads), side, paths, deadline).await?;
            (reads, live, middle)
        };
        let label = middle.label.as_ref();
        let read_error = |error| scoped_read_error(label.is_some(), error);
        // Once the middle reads finish, pair, generation and registry are
        // independent final observations. None can authorize a carrier alone.
        let (repeated, after, local_last, registered) = if let Some(label) = label {
            tokio::join!(
                cli.read_link::<Inventory>(Some(label), LinkRead::Forwards, deadline),
                cli.read_link::<ServerStamp>(Some(label), LinkRead::Status, deadline),
                reads.read(super::Read::Status),
                async {
                    cli.registry(deadline).await?.exact(label.as_str())?;
                    Ok::<_, SendError>(())
                },
            )
        } else {
            let (repeated, (after, local_last)) = tokio::join!(
                cli.read_link::<Inventory>(None, LinkRead::Forwards, deadline),
                reads.link_final_status(),
            );
            (repeated, after, local_last, Ok(()))
        };
        reads.close().await;
        let owned_session = match side {
            LinkSide::Holder { owned_session, .. } => Some(owned_session),
            LinkSide::Attached => None,
        };
        let before = middle.before;
        // Retain every positive identity change before an unrelated sibling
        // error. Invalid or unavailable observations are not change proofs.
        if let Ok(after) = &after {
            if before.validate().is_ok() && after.validate().is_ok() && after != &before {
                return Err(ScopeError::changed(uncertain(
                    "Rex scope changed during link readback",
                ))
                .into());
            }
        }
        if let Ok(value) = &local_last {
            if let Ok(last) = serde_json::from_value::<ServerStamp>(value.clone()) {
                if last.validate().is_ok()
                    && (last.host_id != local.record.epoch.host_id
                        || last.instance_id != local.record.epoch.instance_id
                        || last.pid != local.record.pid)
                {
                    return Err(ScopeError::changed(uncertain(
                        "local Rex scope changed during link readback",
                    ))
                    .into());
                }
            }
        }
        let ids = confirm_unchanged(
            &before,
            &after.map_err(read_error)?,
            middle.ids,
            &repeated.map_err(read_error)?.select(paths, owned_session)?,
        )?;
        registered?;
        if label.is_some() {
            if before.host_id == local.record.epoch.host_id {
                return Err(uncertain(
                    "the registered Rex peer points back to this host",
                ));
            }
        } else if before.host_id != local.record.epoch.host_id
            || before.instance_id != local.record.epoch.instance_id
            || before.pid != local.record.pid
        {
            return Err(uncertain("the local tunnel server changed during readback"));
        }
        let local_last = local_last?;
        if !local.record.epoch.matches(&local_last)
            || local_last["pid"].as_u64() != Some(u64::from(local.record.pid))
            || native::snapshot(local.record.pid) != Some(local.native)
        {
            return Err(uncertain(
                "the local Rex principal changed during link readback",
            ));
        }
        Ok(LinkReadback {
            local,
            tunnel_server: before,
            verified_peer_rex: label.is_some(),
            ids,
            paths: paths.clone(),
        })
    }
}

struct InspectedPair {
    label: Option<RegisteredLabel>,
    before: ServerStamp,
    ids: CarrierIds,
}

async fn inspect_pair_middle(
    cli: &super::cli::Cli,
    mut local: Option<&mut ReadScope<'_>>,
    side: LinkSide<'_>,
    paths: &PairPaths,
    deadline: Instant,
) -> Result<InspectedPair, SendError> {
    let (registered, owned_session) = match side {
        LinkSide::Holder {
            label,
            owned_session,
        } => (
            Some(cli.registry(deadline).await?.exact(label)?),
            Some(owned_session),
        ),
        LinkSide::Attached => (None, None),
    };
    let label = registered.as_ref();
    let read_error = |error| scoped_read_error(label.is_some(), error);
    let (first_status, reachable) = if let Some(label) = label {
        tokio::join!(
            cli.read_link::<ServerStamp>(Some(label), LinkRead::Status, deadline),
            async {
                cli.check_label(label, deadline)
                    .await
                    .map_err(route_read_error)?
                    .require(label)
            },
        )
    } else {
        (
            local
                .as_deref_mut()
                .ok_or_else(|| uncertain("no local Rex read scope"))?
                .link_read::<ServerStamp>(LinkRead::Status)
                .await,
            Ok(()),
        )
    };
    reachable?;
    let before = first_status.map_err(read_error)?;
    // A new scope's capability check is independent of the forward read.
    let inventory = if let Some(label) = label {
        let (capability, inventory) = tokio::join!(
            require_linked_capabilities(cli, label, &before, deadline),
            cli.read_link::<Inventory>(Some(label), LinkRead::Forwards, deadline),
        );
        capability?;
        inventory
    } else {
        before.validate()?;
        cli.read_link::<Inventory>(None, LinkRead::Forwards, deadline)
            .await
    };
    let inventory = inventory.map_err(read_error)?;
    if owned_session.is_none() && !inventory.forwards.iter().any(|row| row.touches(paths)) {
        return Err(SendError {
            code: "backend_host_unregistered".into(),
            message: "the checked local Rex inventory has no carrier for this configured pair"
                .into(),
            context: None,
        });
    }
    let pair = inventory.select(paths, owned_session)?;
    let ids = pair.ids();
    let (blocks, clients, dial, listen) = if label.is_some() {
        tokio::join!(
            cli.read_link(label, LinkRead::Blocks(&ids.session), deadline),
            cli.read_link(label, LinkRead::Clients, deadline),
            cli.read_link(label, LinkRead::Tunnel(&ids.session, &ids.dial), deadline),
            cli.read_link(label, LinkRead::Tunnel(&ids.session, &ids.listen), deadline),
        )
    } else {
        local
            .ok_or_else(|| uncertain("no local Rex read scope"))?
            .link_details(&ids.session, &ids.dial, &ids.listen)
            .await
    };
    let ids = pair.confirm(
        &blocks.map_err(read_error)?,
        &clients.map_err(read_error)?,
        &dial.map_err(read_error)?,
        &listen.map_err(read_error)?,
    )?;
    Ok(InspectedPair {
        label: registered,
        before,
        ids,
    })
}

impl Inventory {
    pub fn require_cold_pair(&self, paths: &PairPaths) -> Result<(), SendError> {
        if self.forwards.iter().any(|row| row.touches(paths)) {
            let mut error =
                uncertain("an existing Rex forward occupies the configured carrier paths");
            error.context = Some(serde_json::json!({"carrier_paths_occupied":true}));
            Err(error)
        } else {
            Ok(())
        }
    }

    pub fn select(
        &self,
        paths: &PairPaths,
        owned_session: Option<&str>,
    ) -> Result<CandidatePair, SendError> {
        let (dial, reverse) = self.matching_pair(paths)?;
        if dial.state != "active" || reverse.state != "active" {
            return Err(uncertain("Rex forward is not active and unique"));
        }
        let Some(owner) = dial.client.as_ref().filter(|id| !id.is_empty()) else {
            return Err(uncertain("Rex forward has no current owner"));
        };
        if dial.session_id != reverse.session_id
            || dial.block_id == reverse.block_id
            || owned_session.is_some_and(|id| id != dial.session_id)
            || reverse.client.as_ref() != Some(owner)
        {
            return Err(uncertain(
                "Rex forward pair does not share the exact session and owner",
            ));
        }
        Ok(CandidatePair {
            ids: CarrierIds {
                session: dial.session_id.clone(),
                dial: dial.block_id.clone(),
                listen: reverse.block_id.clone(),
                owner: owner.clone(),
            },
            paths: paths.clone(),
        })
    }

    fn matching_pair(&self, paths: &PairPaths) -> Result<(&Forward, &Forward), SendError> {
        let mut dial = None;
        let mut reverse = None;
        for row in &self.forwards {
            if !row.touches(paths) {
                continue;
            }
            let slot = match row.direction.as_str() {
                "local" if row.listen == paths.dial_listen && row.connect == paths.dial_target => {
                    &mut dial
                }
                "remote"
                    if row.listen == paths.reverse_listen
                        && row.connect == paths.reverse_target =>
                {
                    &mut reverse
                }
                _ => {
                    return Err(uncertain(
                        "a conflicting Rex forward occupies the configured pair",
                    ))
                }
            };
            if slot.replace(row).is_some() {
                return Err(uncertain("Rex forward pair is not unique"));
            }
        }
        let (Some(dial), Some(reverse)) = (dial, reverse) else {
            return Err(uncertain("Rex forward pair is incomplete"));
        };
        Ok((dial, reverse))
    }

    fn require_orphan(&self, paths: &PairPaths, expected: &CarrierIds) -> Result<(), SendError> {
        let (dial, reverse) = self.matching_pair(paths)?;
        for (row, block) in [(dial, &expected.dial), (reverse, &expected.listen)] {
            if row.session_id != expected.session
                || &row.block_id != block
                || row.state != "orphaned"
                || row.client.as_ref().is_some_and(|owner| !owner.is_empty())
            {
                return Err(uncertain("the exact owned Rex pair is not orphaned"));
            }
        }
        Ok(())
    }
}

impl Forward {
    fn touches(&self, paths: &PairPaths) -> bool {
        self.listen == paths.dial_listen
            || self.listen == paths.reverse_listen
            || self.connect == paths.dial_target
            || self.connect == paths.reverse_target
    }
}

impl CandidatePair {
    pub fn ids(&self) -> &CarrierIds {
        &self.ids
    }

    pub fn confirm(
        self,
        blocks: &Blocks,
        clients: &Clients,
        dial: &TunnelInfo,
        listen: &TunnelInfo,
    ) -> Result<CarrierIds, SendError> {
        let mut owners = clients
            .clients
            .iter()
            .filter(|client| client.client_id == self.ids.owner);
        if !owners
            .next()
            .is_some_and(|client| client.connection_state.as_deref() == Some("connected"))
            || owners.next().is_some()
        {
            return Err(uncertain(
                "the Rex forward owner is no longer connected and unique",
            ));
        }
        for (id, flavor) in [
            (&self.ids.dial, "com.superlogical.tunnel.dial"),
            (&self.ids.listen, "com.superlogical.tunnel.listen"),
        ] {
            let mut found = blocks.blocks.iter().filter(|block| &block.block_id == id);
            if !found.next().is_some_and(|block| {
                block.creator_name == "com.superlogical.tunnel"
                    && block.flavor == flavor
                    && block.owner.as_ref() == Some(&self.ids.owner)
            }) || found.next().is_some()
            {
                return Err(uncertain(
                    "Rex block current owner or tunnel flavor differs",
                ));
            }
        }
        self.tunnels_match(dial, listen)?;
        Ok(self.ids)
    }

    fn tunnels_match(&self, dial: &TunnelInfo, listen: &TunnelInfo) -> Result<(), SendError> {
        if dial.flavor != "dial"
            || listen.flavor != "listen"
            || dial.target.as_ref() != Some(&self.paths.dial_target)
            || dial.client_address.as_ref() != Some(&self.paths.dial_listen)
            || listen.address.as_ref() != Some(&self.paths.reverse_listen)
            || listen.client_target.as_ref() != Some(&self.paths.reverse_target)
            || dial.last_owner.as_ref() != Some(&self.ids.owner)
            || listen.last_owner.as_ref() != Some(&self.ids.owner)
        {
            return Err(uncertain(
                "Rex tunnel.info readback disagrees with the paired forwards",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
