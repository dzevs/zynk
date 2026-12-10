//! Local, read-only Rex API31 contract. No hidden fallback or generic RPC entrypoint.
pub(crate) mod catalog;
mod cli;
mod fence;
pub mod link;
pub(crate) mod wire;
pub(super) use fence::RexSubmission;
mod control;
#[cfg(test)]
mod fence_tests;

use self::{
    catalog::{blocks, sessions, Catalog, Route},
    cli::{Cli, Read},
    wire::{pin_server_version, server, unavailable, Server},
};
use super::{DeliveryBackend, InputPolicy, InputResult, LocalBackend};
use crate::{
    authority::{
        native::{self, Snapshot},
        observe_rex_target, observe_rex_topology,
        placement::{self, ReportedRoot},
        rex_owner::Classification,
        PinStorage, VerifiedSender,
    },
    core::{
        endpoint::{EndpointKey, ResolvedTarget},
        message::{Party, SendError},
    },
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, ChildStdout},
    sync::{OnceCell, OwnedSemaphorePermit},
    time::{timeout_at, Instant},
};

const READ_LIMIT: Duration = Duration::from_secs(4);

#[cfg(test)]
pub(crate) type TimedRexRead =
    Arc<dyn Fn(&[&str], Option<&[u8]>) -> (Duration, serde_json::Value) + Send + Sync>;
const EVENT_LIMIT: u64 = 1024 * 1024;

#[derive(Clone)]
pub struct RexAdapter {
    cli: Arc<OnceCell<Cli>>,
    bound_host: Arc<OnceLock<String>>,
    pub(crate) pins: PinStorage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveServer {
    pub record: Server,
    pub native: Snapshot,
}

pub(crate) struct RexTargetProof {
    key: EndpointKey,
    party: Party,
    terminal: PinnedTerminal,
}

impl RexTargetProof {
    pub(crate) fn into_parts(self) -> (EndpointKey, Party, PinnedTerminal) {
        (self.key, self.party, self.terminal)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PinnedTerminal {
    pub route: Route,
    pub root: Snapshot,
    pub owner: Classification,
}

pub(crate) enum RootObservation {
    Proven(Snapshot),
    NoChild,
    Unproven(u32),
}

pub(crate) fn endpoint_key(epoch: &wire::Epoch, route: &Route, root: Snapshot) -> EndpointKey {
    EndpointKey {
        backend_host_id: epoch.host_id.clone(),
        backend_instance_id: epoch.instance_id.clone(),
        backend: "rex".into(),
        endpoint_id: route.block.clone(),
        generation: format!("{}:{}", root.principal.pid, root.principal.start_time),
    }
}

impl RexAdapter {
    pub(crate) fn new() -> Self {
        Self {
            cli: Arc::new(OnceCell::new()),
            bound_host: Arc::new(OnceLock::new()),
            pins: PinStorage::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture_cli(path: std::path::PathBuf) -> Self {
        let mut adapter = Self::new();
        adapter.cli = Arc::new(OnceCell::new_with(Some(Cli::fixture_at(path))));
        adapter
    }

    #[cfg(test)]
    pub(crate) fn fixture_timed_reads(read: TimedRexRead) -> Self {
        let mut adapter = Self::new();
        adapter.cli = Arc::new(OnceCell::new_with(Some(Cli::fixture_timed_reads(read))));
        adapter
    }

    pub async fn local() -> Result<Self, SendError> {
        let adapter = Self::new();
        let server = adapter.observe_server(Self::deadline()).await?;
        adapter.bind_host(server.record.epoch.host_id)?;
        Ok(adapter)
    }

    pub(crate) fn bind_host(&self, host: String) -> Result<(), SendError> {
        self.bound_host
            .set(host)
            .map_err(|_| unavailable("Rex host is already bound"))
    }

    async fn cli(&self, deadline: Instant) -> Result<&Cli, SendError> {
        timeout_at(
            deadline,
            self.cli.get_or_try_init(|| Cli::discover(deadline)),
        )
        .await
        .map_err(|_| unavailable("local Rex CLI discovery deadline elapsed"))?
    }

    pub(crate) fn deadline() -> Instant {
        Instant::now() + READ_LIMIT
    }

    pub(crate) async fn startup(&self) -> Result<LiveServer, SendError> {
        let deadline = Self::deadline();
        let live = self.observe_server(deadline).await?;
        control::Control::open(live.clone(), deadline)
            .await?
            .close()
            .await;
        Ok(live)
    }

    pub(crate) async fn observe_server(&self, deadline: Instant) -> Result<LiveServer, SendError> {
        let cli = self.cli(deadline).await?;
        self.observe_server_with(cli, deadline).await
    }

    async fn observe_server_with(
        &self,
        cli: &Cli,
        deadline: Instant,
    ) -> Result<LiveServer, SendError> {
        let first = cli.read(Read::Status, deadline).await?;
        let who = cli.read(Read::Whoami, deadline).await?;
        pin_server_version(&cli.read(Read::Version, deadline).await?)?;
        let uid = unsafe { libc::geteuid() };
        let record = server(&first, &who, uid)?;
        if self
            .bound_host
            .get()
            .is_some_and(|host| *host != record.epoch.host_id)
        {
            return Err(unavailable(
                "live Rex host does not match the host bound to this zynk store",
            ));
        }
        let native = native::snapshot(record.pid)
            .filter(|row| row.uid == uid)
            .ok_or_else(|| unavailable("could not pin the native Rex server process"))?;
        let last = cli.read(Read::Status, deadline).await?;
        if !record.epoch.matches(&last)
            || server(&last, &who, uid)? != record
            || native::snapshot(record.pid) != Some(native)
        {
            return Err(unavailable(
                "the Rex server changed during local authentication",
            ));
        }
        Ok(LiveServer { record, native })
    }

    pub(crate) async fn inventory(
        &self,
        deadline: Instant,
    ) -> Result<(LiveServer, Catalog), SendError> {
        let first = self.observe_server(deadline).await?;
        let catalog = self.read_catalog(&first.record, deadline).await?;
        // Session list order is not a generation. Compare two complete normalized
        // reads, and never publish a partial set or one from a rotated server.
        let repeated = self.read_catalog(&first.record, deadline).await?;
        let last = self.observe_server(deadline).await?;
        if first != last || catalog != repeated {
            return Err(unavailable("Rex inventory changed during the local read"));
        }
        Ok((last, catalog))
    }

    async fn read_catalog(&self, server: &Server, deadline: Instant) -> Result<Catalog, SendError> {
        let cli = self.cli(deadline).await?;
        let selected = sessions(&cli.read(Read::Sessions, deadline).await?)?;
        let mut pages = BTreeMap::new();
        for session in selected.keys() {
            let rows = cli.read(Read::Blocks(session), deadline).await?;
            pages.insert(
                session.clone(),
                blocks(&rows, session, &server.epoch.host_id)?,
            );
        }
        Catalog::complete(server.clone(), selected, pages)
    }

    pub(crate) async fn root(
        &self,
        route: &Route,
        server: &LiveServer,
        deadline: Instant,
    ) -> Result<Option<Snapshot>, SendError> {
        let read = self
            .cli(deadline)
            .await?
            .read(Read::Process(route), deadline)
            .await?;
        pin_root(&read, server)
    }

    pub(crate) async fn observe_root(
        &self,
        route: &Route,
        server: &LiveServer,
        deadline: Instant,
    ) -> Result<RootObservation, SendError> {
        let read = self
            .cli(deadline)
            .await?
            .read(Read::Process(route), deadline)
            .await?;
        let Some(root) = reported_root(&read)? else {
            return Ok(RootObservation::NoChild);
        };
        let pid = root.pid;
        Ok(match pin_reported_root(root, server) {
            Ok(fact) => RootObservation::Proven(fact),
            Err(_) => RootObservation::Unproven(pid),
        })
    }

    pub(crate) async fn program_status(
        &self,
        route: &Route,
        deadline: Instant,
    ) -> Result<Value, SendError> {
        self.cli(deadline)
            .await?
            .read(Read::ProgramStatus(route), deadline)
            .await
    }

    pub(crate) async fn resume_records(
        &self,
        route: &Route,
        deadline: Instant,
    ) -> Result<Value, SendError> {
        self.cli(deadline)
            .await?
            .read(Read::ResumeRecords(route), deadline)
            .await
    }

    pub async fn health(&self) -> Result<Value, SendError> {
        let live = self.startup().await?;
        Ok(
            serde_json::json!({"name":"rex", "version":wire::VERSION, "api_revision":wire::API,
            "host_id":live.record.epoch.host_id, "instance_id":live.record.epoch.instance_id,
            "available":true}),
        )
    }

    pub async fn local_terminal_count(&self) -> Result<usize, SendError> {
        Ok(self.inventory(Self::deadline()).await?.1.routes().len())
    }

    pub async fn resolve_local(&self, selector: &str) -> Result<ResolvedTarget, SendError> {
        let deadline = Self::deadline();
        let (live, inventory) = self.inventory(deadline).await?;
        let result = resolve(&inventory, selector)?;
        let target = self.target_at(result, &live, deadline).await?;
        if self.observe_server(deadline).await? != live {
            return Err(unavailable("the selected Rex terminal generation changed"));
        }
        Ok(target)
    }

    async fn target_at(
        &self,
        result: &Route,
        live: &LiveServer,
        deadline: Instant,
    ) -> Result<ResolvedTarget, SendError> {
        let terminal = observe_rex_target(self, result, live, deadline).await?;
        let key = endpoint_key(&live.record.epoch, result, terminal.root);
        let label = match &terminal.owner {
            Classification::Plain => None,
            Classification::Agent(owner) => Some(owner.agent.label().into()),
        };
        let party = key.party(label);
        ResolvedTarget::from_rex(RexTargetProof {
            key,
            party,
            terminal,
        })
        .map_err(unavailable)
    }

    pub async fn bracketed_paste(&self, target: &ResolvedTarget) -> Result<bool, SendError> {
        let deadline = Self::deadline();
        let (live, inventory) = self.inventory(deadline).await?;
        let route = resolve(&inventory, &target.key().address())?;
        let root = self
            .root(route, &live, deadline)
            .await?
            .ok_or_else(|| unavailable("the selected Rex terminal has no current process root"))?;
        if endpoint_key(&live.record.epoch, route, root) != *target.key() {
            return Err(unavailable("the selected Rex terminal generation changed"));
        }
        let modes = self
            .cli(deadline)
            .await?
            .read(Read::Modes(route), deadline)
            .await?;
        if self.root(route, &live, deadline).await? != Some(root)
            || self.observe_server(deadline).await? != live
        {
            return Err(unavailable("the selected Rex terminal generation changed"));
        }
        wire::paste_mode(&modes)
    }

    pub fn changes(&self) -> Result<RexChanges, SendError> {
        let cli = self
            .cli
            .get()
            .ok_or_else(|| unavailable("local Rex has not been discovered"))?;
        let (mut child, slot) = cli.subscribe()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| unavailable("Rex event stream pipe unavailable"))?;
        Ok(RexChanges {
            child,
            stdout: BufReader::new(stdout),
            _slot: slot,
        })
    }
}

fn reported_root(read: &Value) -> Result<Option<ReportedRoot>, SendError> {
    if !read.is_object() {
        return Err(unavailable("invalid Rex process response"));
    }
    let Some(value) = read.get("child").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    ReportedRoot::deserialize(value)
        .map(Some)
        .map_err(|_| unavailable("incomplete Rex terminal root"))
}

fn pin_root(read: &Value, server: &LiveServer) -> Result<Option<Snapshot>, SendError> {
    reported_root(read)?
        .map(|root| pin_reported_root(root, server))
        .transpose()
}

fn pin_reported_root(root: ReportedRoot, server: &LiveServer) -> Result<Snapshot, SendError> {
    #[cfg(target_os = "macos")]
    let image = native::image;
    #[cfg(not(target_os = "macos"))]
    let image = |_| None;
    placement::pin_root(
        &root,
        server.native,
        server.native.uid,
        cfg!(target_os = "macos"),
        native::snapshot,
        image,
    )
}

impl DeliveryBackend for RexAdapter {
    async fn revalidate(
        &self,
        source: &VerifiedSender,
        target: &ResolvedTarget,
    ) -> Result<(), SendError> {
        if source.rex_pin().is_none()
            || target.rex_pin().is_none()
            || source.endpoint().backend_host_id != target.key().backend_host_id
            || source.endpoint().backend_instance_id != target.key().backend_instance_id
        {
            return Err(unavailable(
                "the sender and target need current proofs on the same Rex instance",
            ));
        }
        Ok(())
    }

    async fn revalidate_source(&self, source: &VerifiedSender) -> Result<(), SendError> {
        let deadline = Self::deadline();
        let live = self.observe_server(deadline).await?;
        control::Control::prove_source(live, source, deadline).await
    }

    async fn revalidate_target(&self, target: &ResolvedTarget) -> Result<(), SendError> {
        // The peer path supplies a locally resolved proof. Recheck it on the
        // same pinned Control connection that will carry the input attempt.
        if target.rex_pin().is_none() {
            return Err(unavailable("no pinned Rex target"));
        }
        Ok(())
    }

    async fn attempt(
        &self,
        source: Option<&VerifiedSender>,
        target: &ResolvedTarget,
        text: String,
        policy: &impl InputPolicy,
        deadline: Instant,
    ) -> InputResult {
        let preflight = async {
            let live = self.observe_server(deadline).await?;
            match source {
                Some(source) => {
                    control::Attempt::prepare(live, source, target, deadline, policy).await
                }
                // None is the already checked destination Work, not a caller proof.
                None => {
                    control::Attempt::prepare_destination(
                        live,
                        target,
                        self.pins.clone(),
                        deadline,
                        policy,
                    )
                    .await
                }
            }
        }
        .await;
        let (mut attempt, status) = match preflight {
            Ok(prepared) => prepared,
            Err(error) => return InputResult::BeforeInput(error),
        };
        let outcome = match policy.before_paste(status).await {
            Ok(effect) => fence::complete(&mut attempt, text, &effect).await,
            Err(error) => InputResult::BeforeInput(error),
        };
        attempt.close().await;
        outcome
    }
}

impl LocalBackend for RexAdapter {
    async fn resolve(&self, selector: &str) -> Result<ResolvedTarget, SendError> {
        self.resolve_local(selector).await
    }

    async fn topology(&self) -> Result<Vec<Party>, SendError> {
        let deadline = Self::deadline();
        let (live, catalog) = self.inventory(deadline).await?;
        observe_rex_topology(self, catalog.routes(), &live, deadline).await
    }

    async fn literal_addresses(&self, label: &str) -> Result<Vec<String>, SendError> {
        let deadline = Self::deadline();
        let (server, catalog) = self.inventory(deadline).await?;
        let mut addresses = Vec::new();
        for route in catalog.routes().iter().filter(|route| route.label == label) {
            if let Some(root) = self.root(route, &server, deadline).await? {
                addresses.push(endpoint_key(&server.record.epoch, route, root).address());
                if addresses.len() == 32 {
                    break;
                }
            }
        }
        Ok(addresses)
    }

    async fn health(&self) -> Result<Value, SendError> {
        RexAdapter::health(self).await
    }
}

fn resolve<'a>(inventory: &'a Catalog, selector: &str) -> Result<&'a Route, SendError> {
    let local_prefix = format!("{}/rex/", inventory.server.epoch.host_id);
    let matches = |route: &&Route| {
        if selector.contains('/') {
            selector.strip_prefix(&local_prefix) == Some(route.block.as_str())
        } else if selector.starts_with("block:") {
            selector == route.block
        } else {
            selector == route.label
        }
    };
    let mut entries = inventory.routes().iter().filter(matches);
    let first = entries.next().ok_or_else(|| SendError {
        code: "target_not_found".into(),
        message: "there is no matching local Rex terminal".into(),
        context: None,
    })?;
    if entries.next().is_some() {
        return Err(SendError {
            code: "target_ambiguous".into(),
            message: "more than one local Rex terminal has this label; use its qualified address"
                .into(),
            context: None,
        });
    }
    Ok(first)
}

/// Announced change, not an inventory patch or an authority assertion.
#[derive(Debug, PartialEq, Eq)]
pub enum RexChange {
    Inventory,
    Block(String),
}

pub struct RexChanges {
    child: Child,
    stdout: BufReader<ChildStdout>,
    _slot: OwnedSemaphorePermit,
}

impl RexChanges {
    pub async fn next_change(&mut self) -> Result<RexChange, SendError> {
        loop {
            let mut line = Vec::new();
            let size = (&mut self.stdout)
                .take(EVENT_LIMIT + 1)
                .read_until(b'\n', &mut line)
                .await
                .map_err(|_| unavailable("Rex event subscription was interrupted"))?;
            if size == 0 || size as u64 > EVENT_LIMIT || line.last() != Some(&b'\n') {
                return Err(unavailable(
                    "Rex event subscription disconnected or exceeded its record budget",
                ));
            }
            let data =
                serde_json::from_slice(&line).map_err(|_| unavailable("invalid Rex event JSON"))?;
            match wire::event(&data)? {
                wire::Event::Ignore => (),
                wire::Event::Catalog => return Ok(RexChange::Inventory),
                wire::Event::Block(id) => return Ok(RexChange::Block(id)),
            }
        }
    }

    pub async fn close(mut self) -> Result<(), SendError> {
        let stop = async { self.child.kill().await };
        timeout_at(RexAdapter::deadline(), stop)
            .await
            .map_err(|_| unavailable("Rex event subscriber did not stop by its deadline"))?
            .map_err(|_| unavailable("could not reap the Rex event subscriber"))
    }
}
