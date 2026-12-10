use super::{
    route_read_error, uncertain, Blocks, CarrierIdentity, CarrierIds, Inventory, LinkRead,
    LinkReadback, LinkSide, PairPaths, RegisteredLabel, RexAdapter, ServerStamp,
};
use crate::{
    adapters::rex::cli::Cli,
    authority::native::{self, Snapshot},
    bridge::wire::rex_id,
    core::{
        config::{RexLinkConfig, RexLinkRole},
        message::{new_prefixed_id, SendError},
    },
    store::StoreIdentity,
};
use tokio::{
    process::Child,
    time::{timeout_at, Instant},
};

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
    blocks: Option<(String, String)>,
}

/// Only immutable scope needed for a fresh inspection outside the holder lock.
pub(crate) struct HolderReadback {
    label: String,
    session: String,
    paths: PairPaths,
    native: Snapshot,
}

impl HolderReadback {
    pub(crate) async fn inspect(
        &self,
        rex: &RexAdapter,
        deadline: Instant,
    ) -> Result<LinkReadback, SendError> {
        rex.inspect_link(
            LinkSide::Holder {
                label: &self.label,
                owned_session: &self.session,
            },
            &self.paths,
            deadline,
        )
        .await
    }
}

impl RexAdapter {
    pub async fn start_holder(
        &self,
        config: &RexLinkConfig,
        store: &StoreIdentity,
        deadline: Instant,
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
        let local = self.observe_server(deadline).await?;
        if local.record.epoch.host_id != store.backend_host_id
            || !crate::core::config::valid_instance(&store.zynk_instance_id)
        {
            return Err(uncertain("the configured holder does not match this store"));
        }
        let cli = self.cli(deadline).await?;
        let paths = PairPaths::from(config);
        let (registered, remote) =
            check_registered_scope(cli, label, Some(&paths), deadline).await?;
        if remote.host_id == local.record.epoch.host_id {
            return Err(uncertain("the holder cannot forward to its own Rex host"));
        }
        crate::authority::unix_path::require_absent_leaf(&paths.dial_listen, local.native.uid)
            .map_err(|_| uncertain("the local outbound Rex socket path is not free and private"))?;

        let display = format!(
            "zynk-v4-link-{}-{}-{}",
            store.zynk_instance_id.chars().take(40).collect::<String>(),
            label.chars().take(40).collect::<String>(),
            new_prefixed_id("owned"),
        );
        let created = cli
            .create_link_session(&registered, &display, deadline)
            .await
            .map_err(|error| SendError {
                code: "backend_host_unreachable".into(),
                message: format!(
                    "creation of owned Rex session {display} was not confirmed: {}",
                    error.message
                ),
                context: error.context,
            })?;
        let session = created["session_id"]
            .as_str()
            .filter(|id| rex_id(id, "session:"))
            .filter(|_| {
                created["initial_windows"].is_null()
                    || created["initial_windows"]
                        .as_array()
                        .is_some_and(Vec::is_empty)
            })
            .ok_or_else(|| uncertain("Rex returned no confirmed empty owned session"))?
            .to_owned();
        let child_and_pin = async {
            let child = cli
                .spawn_link(&registered, &session, &paths)
                .map_err(route_read_error)?;
            let pid = child
                .id()
                .ok_or_else(|| uncertain("Rex forward child stopped at launch"))?;
            let native = native::snapshot(pid)
                .filter(|row| row.uid == local.native.uid && row.parent == std::process::id())
                .ok_or_else(|| uncertain("could not prove the owned Rex forward child"))?;
            Ok::<_, SendError>((child, native))
        }
        .await;
        let (child, native) = match child_and_pin {
            Ok(owned) => owned,
            Err(error) => {
                cleanup_session(cli, &registered, &remote.host_id, &session, None, deadline)
                    .await?;
                return Err(error);
            }
        };
        Ok(HeldForward {
            label: label.into(),
            session,
            peer_host: remote.host_id,
            paths,
            child,
            native,
            blocks: None,
        })
    }
}

async fn check_registered_scope(
    cli: &Cli,
    label: &str,
    cold_paths: Option<&PairPaths>,
    deadline: Instant,
) -> Result<(RegisteredLabel, ServerStamp), SendError> {
    let registered = cli
        .registry(deadline)
        .await
        .map_err(route_read_error)?
        .exact(label)?;
    cli.check_label(&registered, deadline)
        .await
        .map_err(route_read_error)?
        .require(&registered)?;
    let first: ServerStamp = cli
        .read_link(Some(&registered), LinkRead::Status, deadline)
        .await
        .map_err(route_read_error)?;
    let (version, cold) = tokio::join!(
        cli.read_link(Some(&registered), LinkRead::Version, deadline),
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
    super::pin_server_version(&version.map_err(route_read_error)?).map_err(route_read_error)?;
    let last = cli
        .read_link(Some(&registered), LinkRead::Status, deadline)
        .await
        .map_err(route_read_error)?;
    if first != last
        || first.pid == 0
        || first.api_revision != super::wire::API
        || !super::wire::id(&first.host_id)
        || !super::wire::id(&first.instance_id)
    {
        return Err(uncertain(
            "registered Rex scope changed or could not be read",
        ));
    }
    cold?;
    Ok((registered, first))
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
        }
    }

    pub(crate) fn confirm_readback(
        &mut self,
        readback: &HolderReadback,
        facts: &LinkReadback,
    ) -> Result<CarrierIdentity, SendError> {
        if self.native != readback.native {
            return Err(uncertain("Rex holder changed during inspection"));
        }
        let custody = self.custody(facts)?;
        let ids = facts.carrier();
        self.blocks = Some((ids.dial.clone(), ids.listen.clone()));
        Ok(custody)
    }

    pub fn custody(&self, facts: &LinkReadback) -> Result<CarrierIdentity, SendError> {
        let CarrierIds {
            session,
            dial,
            listen,
            ..
        } = &facts.ids;
        if session != &self.session
            || facts.paths != self.paths
            || facts.independently_observed_peer().map(|(host, _)| host) != Some(&self.peer_host)
            || self
                .blocks
                .as_ref()
                .is_some_and(|(a, b)| a != dial || b != listen)
            || native::snapshot(self.native.principal.pid) != Some(self.native)
        {
            return Err(uncertain("Rex carrier no longer belongs to this holder"));
        }
        Ok(CarrierIdentity::new(
            self.native,
            self.paths.reverse_target.clone(),
            self.paths.dial_listen.clone(),
            facts.ids.clone(),
        ))
    }

    /// Call only after stopping admission and dropping application streams.
    pub async fn close(mut self, rex: &RexAdapter, deadline: Instant) -> Result<(), SendError> {
        let running = self
            .child
            .try_wait()
            .map_err(|_| uncertain("could not inspect the owned Rex child; endpoint preserved"))?
            .is_none();
        if running {
            let pid = self.native.principal.pid;
            let signal = self.child.id() == Some(pid)
                && native::snapshot(pid) == Some(self.native)
                && i32::try_from(pid).is_ok_and(|pid| {
                    // SAFETY: the exact native child is still ours and unreaped.
                    unsafe { libc::kill(pid, libc::SIGTERM) == 0 }
                });
            if !signal && !self.child.try_wait().is_ok_and(|exit| exit.is_some()) {
                return Err(uncertain(
                    "could not stop the pinned Rex forward; endpoint preserved",
                ));
            }
            timeout_at(deadline, self.child.wait())
                .await
                .map_err(|_| {
                    uncertain(
                        "owned Rex forward did not stop within the deadline; endpoint preserved",
                    )
                })?
                .map_err(|_| {
                    uncertain("could not reap the owned Rex forward; endpoint preserved")
                })?;
        }
        let session = async {
            let cli = rex.cli(deadline).await?;
            let (label, _) = check_registered_scope(cli, &self.label, None, deadline).await?;
            cleanup_session(
                cli,
                &label,
                &self.peer_host,
                &self.session,
                self.blocks.as_ref(),
                deadline,
            )
            .await
        }
        .await;
        crate::authority::unix_path::require_absent_leaf(&self.paths.dial_listen, self.native.uid)
            .map_err(|_| {
                uncertain("the local Rex outbound endpoint is not confirmed absent; path preserved")
            })?;
        session
    }
}

async fn cleanup_session(
    cli: &Cli,
    label: &RegisteredLabel,
    host: &str,
    session: &str,
    known: Option<&(String, String)>,
    deadline: Instant,
) -> Result<(), SendError> {
    let now: ServerStamp = cli
        .read_link(Some(label), LinkRead::Status, deadline)
        .await
        .map_err(route_read_error)?;
    if now.host_id != host {
        return Err(uncertain("refusing cleanup on a different Rex host"));
    }
    let blocks: Blocks = cli
        .read_link(Some(label), LinkRead::Blocks(session), deadline)
        .await
        .map_err(route_read_error)?;
    let mut owned = Vec::new();
    for block in &blocks.blocks {
        if block.creator_name != "com.superlogical.tunnel"
            || !known.is_some_and(|(dial, listen)| {
                (dial == &block.block_id && block.flavor == "com.superlogical.tunnel.dial")
                    || (listen == &block.block_id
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
