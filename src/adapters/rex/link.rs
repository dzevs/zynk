//! Pinned API31 tunnel observations, not native socket authority.
use super::{
    cli::LinkRead,
    wire::{self, pin_server_version},
    LiveServer, RexAdapter,
};
use crate::{
    authority::native,
    bridge::wire::{CarrierIds, Role},
    core::{config::RexLinkConfig, endpoint::valid_route_name, message::SendError},
};
use serde::Deserialize;
use std::path::PathBuf;
use tokio::time::Instant;

mod holder;
mod socket;
pub use holder::HeldForward;
#[cfg(test)]
pub(crate) use socket::fixture_pair;
pub use socket::{CarrierIdentity, CarrierListenerPin, CarrierSocket};

#[derive(Clone, Debug, PartialEq, Eq)]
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
}

#[derive(Debug)]
pub struct CandidatePair {
    ids: CarrierIds,
    paths: PairPaths,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct ServerStamp {
    host_id: String,
    instance_id: String,
    pid: u32,
    api_revision: u64,
}

fn confirm_unchanged(
    before: &ServerStamp,
    after: &ServerStamp,
    ids: CarrierIds,
    repeated_pair: &CandidatePair,
) -> Result<CarrierIds, SendError> {
    if before != after || &ids != repeated_pair.ids() {
        return Err(uncertain(
            "Rex scope or carrier changed during link readback",
        ));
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

impl RexAdapter {
    /// Call for a readiness check or after committing an origin reservation.
    /// No input, agent assertion, or user payload may cross during readback.
    pub async fn inspect_link(
        &self,
        side: LinkSide<'_>,
        paths: &PairPaths,
        deadline: Instant,
    ) -> Result<LinkReadback, SendError> {
        let local = self.observe_server(deadline).await.map_err(|error| {
            if error.code == "backend_unsupported" {
                route_read_error(error)
            } else {
                error
            }
        })?;
        let cli = self.cli(deadline).await?;
        let (label, owned_session) = match side {
            LinkSide::Holder {
                label,
                owned_session,
            } => {
                let registered = cli
                    .registry(deadline)
                    .await
                    .map_err(route_read_error)?
                    .exact(label)?;
                cli.check_label(&registered, deadline)
                    .await
                    .map_err(route_read_error)?
                    .require(&registered)?;
                (Some(registered), Some(owned_session))
            }
            LinkSide::Attached => (None, None),
        };
        let label = label.as_ref();
        let before: ServerStamp = cli
            .read_link(label, LinkRead::Status, deadline)
            .await
            .map_err(route_read_error)?;
        // Independent reads stay between the first Status and the final
        // pair/Status check. Interpret the version before using the inventory.
        let (version, inventory) = tokio::join!(
            cli.read_link(label, LinkRead::Version, deadline),
            cli.read_link::<Inventory>(label, LinkRead::Forwards, deadline),
        );
        pin_server_version(&version.map_err(route_read_error)?).map_err(route_read_error)?;
        if !wire::id(&before.host_id)
            || !wire::id(&before.instance_id)
            || before.pid == 0
            || before.api_revision != wire::API
        {
            return Err(route_read_error(wire::unsupported()));
        }
        let inventory = inventory.map_err(route_read_error)?;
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
        let (blocks, clients, dial, listen) = tokio::try_join!(
            cli.read_link(label, LinkRead::Blocks(&ids.session), deadline),
            cli.read_link(label, LinkRead::Clients, deadline),
            cli.read_link(label, LinkRead::Tunnel(&ids.session, &ids.dial), deadline),
            cli.read_link(label, LinkRead::Tunnel(&ids.session, &ids.listen), deadline),
        )
        .map_err(route_read_error)?;
        let ids = pair.confirm(&blocks, &clients, &dial, &listen)?;
        let repeated: Inventory = cli
            .read_link(label, LinkRead::Forwards, deadline)
            .await
            .map_err(route_read_error)?;
        let after = cli
            .read_link(label, LinkRead::Status, deadline)
            .await
            .map_err(route_read_error)?;
        let ids = confirm_unchanged(
            &before,
            &after,
            ids,
            &repeated.select(paths, owned_session)?,
        )?;
        if let Some(label) = label {
            cli.registry(deadline)
                .await
                .map_err(route_read_error)?
                .exact(label.as_str())?;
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
        let local_last = cli.read(super::Read::Status, deadline).await?;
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

impl Inventory {
    pub fn require_cold_pair(&self, paths: &PairPaths) -> Result<(), SendError> {
        if self.forwards.iter().any(|row| row.touches(paths)) {
            Err(uncertain(
                "an existing Rex forward occupies the configured carrier paths",
            ))
        } else {
            Ok(())
        }
    }

    pub fn select(
        &self,
        paths: &PairPaths,
        owned_session: Option<&str>,
    ) -> Result<CandidatePair, SendError> {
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
            if row.state != "active" || slot.replace(row).is_some() {
                return Err(uncertain("Rex forward is not active and unique"));
            }
        }
        let (Some(dial), Some(reverse)) = (dial, reverse) else {
            return Err(uncertain("Rex forward pair is incomplete"));
        };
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
        Ok(self.ids)
    }
}

#[cfg(test)]
mod tests;
