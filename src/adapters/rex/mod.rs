//! Local, read-only Rex API31 contract. No hidden fallback or generic RPC entrypoint.
pub(crate) mod catalog;
mod cli;
mod diagnostics;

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
mod read_tests;
#[cfg(test)]
mod test_readiness;

use self::{
    catalog::{Catalog, Route},
    cli::{Cli, Read},
    wire::{pin_server_version, server, unavailable, Server},
};
use super::{DeliveryBackend, InputPolicy, InputResult, LocalBackend, Topology};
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
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{watch, OnceCell},
    time::{timeout_at, Instant},
};

const READ_LIMIT: Duration = Duration::from_secs(4);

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
    cli: Arc<OnceCell<Cli>>,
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
            cli: Arc::new(OnceCell::new()),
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
        adapter.cli = Arc::new(OnceCell::new_with(Some(Cli::fixture_at(path))));
        adapter.fixture_reads = true;
        adapter
    }

    #[cfg(test)]
    pub(crate) fn fixture_timed_reads(read: TimedRexRead) -> Self {
        let mut adapter = Self::new();
        adapter.cli = Arc::new(OnceCell::new_with(Some(Cli::fixture_timed_reads(read))));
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

    async fn cli(&self, deadline: Instant) -> Result<&Cli, SendError> {
        timeout_at(
            deadline,
            self.cli.get_or_try_init(|| Cli::discover(deadline)),
        )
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
        control::Control::open(self.cli(deadline).await?, live.clone(), deadline)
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
        let mut scope = self.read_scope(deadline).await?;
        let result = scope.inventory(deadline).await;
        scope.close().await;
        result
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
        let mut scope = self.read_scope(deadline).await?;
        let result = async {
            let (live, inventory) = scope.inventory(deadline).await?;
            let route = resolve(&inventory, selector)?;
            let target = self.target_at(&mut scope, route, &live, deadline).await?;
            if scope.observe_server(deadline).await? != live {
                return Err(unavailable("the selected Rex terminal generation changed"));
            }
            Ok(target)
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
        party.cwd = scope.cwd(result);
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
        control::Control::prove_source(self.cli(deadline).await?, live, source, deadline).await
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
                        self.cli(deadline).await?,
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
                        self.cli(deadline).await?,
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

    async fn health(&self) -> Result<Value, SendError> {
        RexAdapter::health(self).await
    }
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
}

fn is_short_hex_id(selector: &str) -> bool {
    selector.len() >= 6 && selector.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_v3_pane_id(selector: &str) -> bool {
    let Some(rest) = selector.strip_prefix('w') else {
        return false;
    };
    let Some((workspace, pane)) = rest.split_once(":p") else {
        return false;
    };
    !workspace.is_empty()
        && workspace.bytes().all(|b| b.is_ascii_digit())
        && !pane.is_empty()
        && pane.bytes().all(|b| b.is_ascii_digit())
}

fn block_uuid_hex(block: &str) -> Option<String> {
    let rest = block.strip_prefix("block:")?;
    if !rest.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return None;
    }
    let hex: String = rest
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (hex.len() >= 6).then_some(hex)
}

fn matches_local_selector(route: &Route, selector: &str) -> bool {
    if selector.is_empty() {
        return false;
    }
    let block_id = route.block.strip_prefix("block:");
    let full_id_match = selector == route.block
        || selector.strip_prefix("block:").is_some_and(|rest| {
            is_uuid(rest) && block_id.is_some_and(|u| rest.eq_ignore_ascii_case(u))
        })
        || (is_uuid(selector) && block_id.is_some_and(|u| selector.eq_ignore_ascii_case(u)));
    let label_match = !route.label.is_empty() && selector == route.label;
    let suffix_match = is_short_hex_id(selector)
        && block_uuid_hex(&route.block).is_some_and(|hex| {
            hex.len() >= selector.len()
                && hex[hex.len() - selector.len()..].eq_ignore_ascii_case(selector)
        });
    full_id_match || label_match || suffix_match
}

fn resolve<'a>(inventory: &'a Catalog, selector: &str) -> Result<&'a Route, SendError> {
    let local_prefix = format!("{}/rex/", inventory.server.epoch.host_id);
    if let Some(block) = selector.strip_prefix(&local_prefix) {
        return inventory
            .routes()
            .iter()
            .find(|route| route.block == block)
            .ok_or_else(|| SendError {
                code: "target_not_found".into(),
                message: "there is no matching local Rex terminal".into(),
                context: None,
            });
    }
    let matches: Vec<&Route> = inventory
        .routes()
        .iter()
        .filter(|route| matches_local_selector(route, selector))
        .collect();
    match matches.as_slice() {
        [] => Err(SendError {
            code: "target_not_found".into(),
            message: if is_v3_pane_id(selector) {
                "v3 pane ids no longer exist; use `zynk pane list` for Rex block ids or labels"
                    .into()
            } else {
                "there is no matching local Rex terminal".into()
            },
            context: None,
        }),
        [only] => Ok(only),
        many => {
            let shown = many.len().min(32);
            let candidates: Vec<Value> = many[..shown]
                .iter()
                .map(|route| {
                    serde_json::json!({
                        "id": route.block,
                        "label": route.label,
                        "session": inventory.session_label(&route.session),
                    })
                })
                .collect();
            let summary = many[..shown]
                .iter()
                .map(|route| {
                    format!(
                        "{{id: {}, label: {}, session: {}}}",
                        crate::core::header::escape_metadata(&route.block),
                        crate::core::header::escape_metadata(&route.label),
                        crate::core::header::escape_metadata(
                            inventory.session_label(&route.session)
                        ),
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let suffix = if many.len() > shown {
                format!(" (+{} more)", many.len() - shown)
            } else {
                String::new()
            };
            let mut context = serde_json::json!({"candidates": candidates});
            if many.len() > shown {
                context["truncated"] = true.into();
                context["total"] = many.len().into();
            }
            Err(SendError {
                code: "target_ambiguous".into(),
                message: format!(
                    "selector matched multiple local Rex terminals: {summary}{suffix}; use a full block id"
                ),
                context: Some(context),
            })
        }
    }
}
