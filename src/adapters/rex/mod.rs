//! Local, read-only Rex API31 contract. No hidden fallback or generic RPC entrypoint.
mod capabilities;
pub(crate) mod catalog;
mod cli;
mod diagnostics;
mod scope;

// The daemon has one lifetime writer and one serialized model worker. Every
// native scan holds an admitted request slot, so those workers cannot consume
// the execution capacity reserved for the sixteen possible scans.
pub(crate) const BLOCKING_THREADS: usize = 2 + cli::MAX_REQUESTS;
mod fence;
pub mod link;
pub(crate) mod wire;
pub(super) use fence::RexSubmission;
mod control;
pub(crate) mod metadata;
mod read;
pub(crate) use read::ReadScope;
#[cfg(test)]
mod diagnostics_tests;
#[cfg(test)]
mod fence_tests;
#[cfg(test)]
pub(crate) mod read_tests;
#[cfg(test)]
mod test_readiness;

use self::{
    catalog::{Catalog, Route},
    cli::{Cli, Read},
    wire::{server, server_range, unavailable, Server},
};
use super::{
    DeliveryBackend, HistoryPaneLabels, InputPolicy, InputResult, LocalBackend, Topology,
    UnavailableReason,
};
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
    collections::HashSet,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{watch, Mutex as AsyncMutex},
    time::{timeout_at, Instant},
};

const READ_LIMIT: Duration = Duration::from_secs(4);
const SHADOW_LIMIT: Duration = Duration::from_millis(150);

pub(crate) fn missing_block(operation: &str, error: &SendError) -> bool {
    operation == "block.method"
        && error.code == "backend_unavailable"
        && error
            .context
            .as_ref()
            .is_some_and(|context| context["rex_api_code"] == "not_found")
}

#[cfg(test)]
pub(crate) type TimedRexRead =
    Arc<dyn Fn(&[&str], Option<&[u8]>) -> (Duration, serde_json::Value) + Send + Sync>;

#[derive(Clone)]
pub struct RexAdapter {
    cli: Arc<AsyncMutex<Option<Cli>>>,
    bound_host: Arc<OnceLock<String>>,
    pub(crate) pins: PinStorage,
    locator: Arc<Mutex<Option<LiveServer>>>,
    pub(crate) foreground: watch::Sender<usize>,
    #[cfg(test)]
    fixture_reads: bool,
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
            cli: Arc::new(AsyncMutex::new(None)),
            bound_host: Arc::new(OnceLock::new()),
            pins: PinStorage::default(),
            locator: Arc::new(Mutex::new(None)),
            foreground: watch::channel(0).0,
            #[cfg(test)]
            fixture_reads: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture_cli(path: std::path::PathBuf) -> Self {
        let mut adapter = Self::new();
        let mut cli = Cli::fixture_at(path);
        cli.legacy_fixture = true;
        adapter.cli = Arc::new(AsyncMutex::new(Some(cli)));
        adapter.fixture_reads = true;
        adapter
    }

    #[cfg(test)]
    pub(crate) fn fixture_timed_reads(read: TimedRexRead) -> Self {
        let mut adapter = Self::new();
        let mut cli = Cli::fixture_timed_reads(read);
        cli.legacy_fixture = true;
        adapter.cli = Arc::new(AsyncMutex::new(Some(cli)));
        adapter.fixture_reads = true;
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

    async fn cli(&self, deadline: Instant) -> Result<Cli, SendError> {
        timeout_at(deadline, async {
            let mut cached = self.cli.lock().await;
            if Instant::now() >= deadline {
                return Err(unavailable("local Rex CLI discovery deadline elapsed"));
            }
            #[cfg(test)]
            if let Some(cli) = cached.as_ref().filter(|cli| cli.fixture_file()) {
                return Ok(cli.clone());
            }
            let (path, identity) = Cli::locate()?;
            if let Some(cli) = cached
                .as_ref()
                .filter(|cli| cli.matches_file(&path, &identity))
            {
                cli.require_version()?;
                return Ok(cli.clone());
            }
            let cli = Cli::discover(path, identity, cached.as_ref(), deadline).await?;
            *cached = Some(cli.clone());
            cli.require_version()?;
            Ok(cli)
        })
        .await
        .unwrap_or_else(|_| Err(unavailable("local Rex CLI discovery deadline elapsed")))
        .map_err(|error| read::read_context("control.open", None, error))
    }

    pub(crate) fn deadline() -> Instant {
        Instant::now() + READ_LIMIT
    }

    pub(crate) async fn startup(&self) -> Result<LiveServer, SendError> {
        let deadline = Self::deadline();
        let live = self.observe_server(deadline).await?;
        control::Control::open(&self.cli(deadline).await?, live.clone(), deadline)
            .await?
            .close()
            .await;
        Ok(live)
    }

    pub(crate) async fn observe_server(&self, deadline: Instant) -> Result<LiveServer, SendError> {
        let mut scope = self.read_scope(deadline).await?;
        let result = scope.observe_server(deadline).await;
        scope.close().await;
        result
    }

    async fn observe_server_with(
        &self,
        cli: &Cli,
        deadline: Instant,
    ) -> Result<LiveServer, SendError> {
        let first = cli.read(Read::Status, deadline).await?;
        let who = cli.read(Read::Whoami, deadline).await?;
        let range = server_range(&first, "server.status")?;
        if range != server_range(&cli.read(Read::Version, deadline).await?, "server.version")? {
            return Err(unavailable(
                "Rex server API range changed during local authentication",
            ));
        }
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
            || server_range(&last, "server.status")? != range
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
        let mut scope = self.read_scope(deadline).await?;
        let result = scope.inventory(deadline).await;
        scope.close().await;
        result
    }

    pub async fn health(&self) -> Result<Value, SendError> {
        let deadline = Self::deadline();
        let cli = self.cli(deadline).await?;
        let result: Result<Value, SendError> = async {
            let mut scope = self.read_scope_with(cli.clone(), deadline).await?;
            let result: Result<Value, SendError> = async {
                let live = scope.observe_server(deadline).await?;
                let version = scope.read(Read::Version).await?;
                Ok(serde_json::json!({"name":"rex", "version":version["rex_version"].as_str(), "api_revision":version["api_revision"],
                "host_id":live.record.epoch.host_id, "instance_id":live.record.epoch.instance_id,
                "available":true}))
            }.await;
            scope.close().await;
            result
        }.await;
        let capabilities = cli.capabilities.status();
        match result {
            Ok(mut health) => {
                health["capabilities"] = capabilities;
                Ok(health)
            }
            Err(mut error) => {
                let context = error.context.get_or_insert_with(|| serde_json::json!({}));
                if let Some(context) = context.as_object_mut() {
                    context.insert("rex_capabilities".into(), capabilities);
                }
                Err(error)
            }
        }
    }

    pub async fn local_terminal_count(&self) -> Result<usize, SendError> {
        Ok(self.inventory(Self::deadline()).await?.1.routes().len())
    }

    pub async fn resolve_local(&self, selector: &str) -> Result<ResolvedTarget, SendError> {
        let deadline = Self::deadline();
        let mut scope = self.read_scope(deadline).await?;
        let result = async {
            let (live, inventory) = scope.inventory(deadline).await?;
            let route = resolve(&inventory, selector)?;
            let target = self.target_at(&mut scope, route, &live, deadline).await?;
            if scope.observe_server(deadline).await? != live {
                return Err(unavailable("the selected Rex terminal generation changed"));
            }
            let cutoff = deadline.min(Instant::now() + SHADOW_LIMIT);
            let labels = Box::pin(live_literal_labels(&mut scope, &live, &inventory, cutoff)).await;
            Ok(target.with_catalog_address_labels(labels.into_iter().collect()))
        }
        .await;
        scope.close().await;
        result
    }

    async fn target_at(
        &self,
        scope: &mut ReadScope<'_>,
        result: &Route,
        live: &LiveServer,
        deadline: Instant,
    ) -> Result<ResolvedTarget, SendError> {
        let terminal = observe_rex_target(scope, result, live, deadline).await?;
        let key = endpoint_key(&live.record.epoch, result, terminal.root);
        let label = match &terminal.owner {
            Classification::Plain => None,
            Classification::Agent(owner) => Some(owner.agent.label().into()),
        };
        let mut party = key.party(label);
        party.cwd = scope.cwd(result, None);
        metadata::git(&mut party, deadline).await;
        ResolvedTarget::from_rex(RexTargetProof {
            key,
            party,
            terminal,
        })
        .map_err(unavailable)
    }

    pub async fn bracketed_paste(&self, target: &ResolvedTarget) -> Result<bool, SendError> {
        let deadline = Self::deadline();
        let mut scope = self.read_scope(deadline).await?;
        let result = async {
            let (live, inventory) = scope.inventory(deadline).await?;
            let route = resolve(&inventory, &target.key().address())?;
            let root = scope.root(route, &live, deadline).await?.ok_or_else(|| {
                unavailable("the selected Rex terminal has no current process root")
            })?;
            if endpoint_key(&live.record.epoch, route, root) != *target.key() {
                return Err(unavailable("the selected Rex terminal generation changed"));
            }
            let modes = scope.read(Read::Modes(route)).await?;
            if scope.root(route, &live, deadline).await? != Some(root)
                || scope.observe_server(deadline).await? != live
            {
                return Err(unavailable("the selected Rex terminal generation changed"));
            }
            wire::paste_mode(&modes)
        }
        .await;
        scope.close().await;
        result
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
        let _foreground = read::ForegroundRead::enter(&self.foreground);
        let deadline = Self::deadline();
        let live = self.observe_server(deadline).await?;
        control::Control::prove_source(&self.cli(deadline).await?, live, source, deadline).await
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
        let _foreground = read::ForegroundRead::enter(&self.foreground);
        let preflight = async {
            let live = self.observe_server(deadline).await?;
            match source {
                Some(source) => {
                    control::Attempt::prepare(
                        &self.cli(deadline).await?,
                        live,
                        source,
                        target,
                        deadline,
                        policy,
                    )
                    .await
                }
                // None is the already checked destination Work, not a caller proof.
                None => {
                    control::Attempt::prepare_destination(
                        &self.cli(deadline).await?,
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
            Ok(effect) => fence::complete(deadline, &mut attempt, text, &effect).await,
            Err(error) => InputResult::BeforeInput(error),
        };
        // The proof is already decided inside the slot. Drop its completed
        // connection without an await that could turn slow cleanup into unknown.
        if !matches!(&outcome, InputResult::Accepted(_)) {
            attempt.close().await;
        }
        outcome
    }
}

impl LocalBackend for RexAdapter {
    async fn resolve(&self, selector: &str) -> Result<ResolvedTarget, SendError> {
        self.resolve_local(selector).await
    }

    async fn topology(&self) -> Result<Topology, SendError> {
        let deadline = Self::deadline();
        let mut scope = self.read_scope(deadline).await?;
        let result = async {
            let (live, catalog) = scope.inventory(deadline).await?;
            observe_rex_topology(&mut scope, catalog.routes(), &live, deadline).await
        }
        .await;
        scope.close().await;
        result
    }

    async fn presentation_roster(
        &self,
        blocks: Option<&[String]>,
        peer_local: Option<&crate::bridge::wire::Scope>,
        include_unavailable: bool,
        deadline: Instant,
    ) -> Result<crate::core::presentation::LocalRoster, SendError> {
        use crate::core::presentation::{LocalRoster, Roster};
        let cli = self.cli(deadline).await?;
        let cli = if peer_local.is_some() {
            cli.for_link(None)
        } else {
            cli.clone()
        };
        let mut scope = self.read_scope_with(cli, deadline).await?;
        let result = async {
            let (server, catalog) = scope.inventory(deadline).await?;
            if peer_local.is_some_and(|local| {
                local.host_id != server.record.epoch.host_id
                    || local.rex_instance_id != server.record.epoch.instance_id
            }) {
                return Err(unavailable(
                    "the local Rex scope changed before the roster read",
                ));
            }
            let selected;
            let routes = if let Some(blocks) = blocks {
                selected = catalog
                    .routes()
                    .iter()
                    .filter(|route| blocks.contains(&route.block))
                    .cloned()
                    .collect::<Vec<_>>();
                &selected
            } else {
                catalog.routes()
            };
            let topology = observe_rex_topology(&mut scope, routes, &server, deadline).await?;
            let mut roster = Roster::from_topology(topology);
            for row in &mut roster.panes {
                if Instant::now() >= deadline {
                    return Err(unavailable("Rex roster deadline elapsed"));
                }
                let route = routes
                    .iter()
                    .find(|route| route.block == row.pane.block)
                    .ok_or_else(|| unavailable("a roster pane is absent from its Rex catalog"))?;
                row.pane = catalog.presentation(route);
            }
            let mut live_shadows = HashSet::new();
            let catalog_literals = peer_local.is_none().then(|| {
                let absent = include_unavailable.then(|| {
                    roster
                        .unavailable
                        .iter()
                        .filter(|row| {
                            matches!(
                                row.reason,
                                UnavailableReason::Closed | UnavailableReason::NoLiveProcess
                            )
                        })
                        .map(|row| row.endpoint.as_str())
                        .collect::<HashSet<_>>()
                });
                let mut literals = HashSet::new();
                for route in catalog
                    .routes()
                    .iter()
                    .filter(|route| route.label.contains("::"))
                {
                    literals.insert(route.label.clone());
                    if absent
                        .as_ref()
                        .is_some_and(|blocks| !blocks.contains(route.block.as_str()))
                    {
                        live_shadows.insert(route.label.clone());
                    }
                }
                literals
            });
            let mut unavailable_suffixes = std::collections::HashMap::new();
            if include_unavailable {
                for row in &roster.unavailable {
                    if Instant::now() >= deadline {
                        return Err(unavailable("Rex roster deadline elapsed"));
                    }
                    if let Some(suffix) = catalog.suffix(&row.endpoint) {
                        unavailable_suffixes.insert(row.endpoint.clone(), suffix);
                    }
                }
            }
            Ok(LocalRoster {
                roster,
                catalog_literals,
                live_shadows,
                unavailable_suffixes,
            })
        }
        .await;
        scope.close().await;
        result
    }

    async fn literal_addresses(&self, label: &str) -> Result<Vec<String>, SendError> {
        let deadline = Self::deadline();
        let mut scope = self.read_scope(deadline).await?;
        let result = async {
            let (server, catalog) = scope.inventory(deadline).await?;
            let mut addresses = Vec::new();
            for route in catalog.routes().iter().filter(|route| route.label == label) {
                if let Some(root) = scope.root(route, &server, deadline).await? {
                    addresses.push(endpoint_key(&server.record.epoch, route, root).address());
                    if addresses.len() == 32 {
                        break;
                    }
                }
            }
            Ok(addresses)
        }
        .await;
        scope.close().await;
        result
    }

    async fn history_pane_labels(
        &self,
        include_shadows: bool,
        deadline: Instant,
    ) -> Option<HistoryPaneLabels> {
        let mut scope = self.read_scope(deadline).await.ok()?;
        let result = async {
            let live = scope.observe_server(deadline).await?;
            // Display metadata needs a single listing, without the repeat used for proof.
            let catalog = scope.read_catalog(&live.record).await?;
            // The JSON view uses the catalog alone and avoids live-root RPCs.
            let shadows = if include_shadows {
                Box::pin(live_literal_labels(&mut scope, &live, &catalog, deadline)).await
            } else {
                HashSet::new()
            };
            Ok::<_, SendError>(HistoryPaneLabels {
                by_block: catalog
                    .routes()
                    .iter()
                    .filter(|route| !route.label.is_empty())
                    .map(|route| (route.block.clone(), route.label.clone()))
                    .collect(),
                shadows,
            })
        }
        .await;
        scope.close().await;
        result.ok()
    }

    async fn health(&self) -> Result<Value, SendError> {
        RexAdapter::health(self).await
    }
}

async fn live_literal_labels(
    scope: &mut ReadScope<'_>,
    server: &LiveServer,
    inventory: &Catalog,
    deadline: Instant,
) -> HashSet<String> {
    let mut labels = HashSet::new();
    for route in inventory
        .routes()
        .iter()
        .filter(|route| route.label.contains("::"))
    {
        let absent = Instant::now() < deadline
            && matches!(
                timeout_at(deadline, scope.root(route, server, deadline)).await,
                Ok(Ok(None))
            )
            && Instant::now() < deadline;
        // An incomplete observation keeps the literal collision fallback.
        if !absent {
            labels.insert(route.label.clone());
        }
    }
    labels
}

fn resolve<'a>(inventory: &'a Catalog, selector: &str) -> Result<&'a Route, SendError> {
    use crate::core::selector::{
        build_ambiguous_send_error, is_v3_pane_id, matches_local_block, AmbiguousCandidate,
        LOCAL_REX_TERMINAL_NOT_FOUND, UNRESOLVED_ERROR_BUDGET_BYTES, V3_PANE_ID_ERROR_MESSAGE,
    };

    let local_prefix = format!("{}/rex/", inventory.server.epoch.host_id);
    if let Some(block) = selector.strip_prefix(&local_prefix) {
        return inventory
            .routes()
            .iter()
            .find(|route| route.block == block)
            .ok_or_else(|| SendError {
                code: "target_not_found".into(),
                message: LOCAL_REX_TERMINAL_NOT_FOUND.into(),
                context: None,
            });
    }
    if is_v3_pane_id(selector) {
        return Err(SendError {
            code: "target_not_found".into(),
            message: V3_PANE_ID_ERROR_MESSAGE.into(),
            context: None,
        });
    }
    let matches: Vec<&Route> = inventory
        .routes()
        .iter()
        .filter(|route| matches_local_block(&route.block, &route.label, selector))
        .collect();
    match matches.as_slice() {
        [] => Err(SendError {
            code: "target_not_found".into(),
            message: LOCAL_REX_TERMINAL_NOT_FOUND.into(),
            context: None,
        }),
        [only] => Ok(only),
        many => {
            let candidates: Vec<AmbiguousCandidate> = many
                .iter()
                .map(|route| AmbiguousCandidate {
                    id: route.block.clone(),
                    label: route.label.clone(),
                    session: inventory.session_label(&route.session).to_owned(),
                })
                .collect();
            Err(build_ambiguous_send_error(
                "target_ambiguous",
                "selector matched multiple local Rex terminals: ",
                "; use a full block id",
                &candidates,
                UNRESOLVED_ERROR_BUDGET_BYTES,
            ))
        }
    }
}
