use super::presentation_cache::{Checked, Observation, PresentationCache, View};
use super::socket::BoundSocket;
use crate::{
    adapters::{
        rex::{
            link::{
                CarrierIdentity, CarrierListenerPin, CarrierSocket, HeldForward, HolderStart,
                LinkSide, PairPaths, PendingCarrier, Takeover,
            },
            RexAdapter,
        },
        InputEffect,
    },
    authority::unix_path::{require_absent_leaf, CheckedPath},
    bridge::{
        addressing::{select_channel, Candidate, Qualifier},
        channel::{Announcement, Context, OriginExchange, ResolvedExchange},
        PeerClient, PeerFailure, PeerFuture, PeerMessage, PeerReconciliation, PeerReply,
    },
    core::{
        config::{Config, RexLinkConfig, RexLinkRole},
        message::SendError,
        presentation::Roster,
    },
    store::{
        db::DbError,
        writer::{FinalOutcome, Writer},
        StoreIdentity,
    },
};
use std::{
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    net::UnixStream,
    sync::{watch, Notify},
    time::{timeout_at, Instant},
};
use tracing::Instrument;

mod maintenance;
#[cfg(test)]
mod tests;

pub(super) fn enabled(config: &Config) -> Option<&RexLinkConfig> {
    config.backend.rex.as_ref()?.link.as_ref()
}

pub(super) fn local_paths(
    config: &RexLinkConfig,
    cli: &Path,
    db: &Path,
) -> Result<(PathBuf, PathBuf), DbError> {
    config
        .validate()
        .map_err(|error| DbError::new(error.code, error.message))?;
    let dir = match config.role {
        RexLinkRole::Holder => &config.holder_dir,
        RexLinkRole::Attached => &config.attached_dir,
    };
    let inbound = dir.join(RexLinkConfig::INBOUND);
    let outbound = dir.join(RexLinkConfig::OUTBOUND);
    if [inbound.as_path(), outbound.as_path()].contains(&cli)
        || [inbound.as_path(), outbound.as_path()].contains(&db)
    {
        return Err(DbError::new(
            "config_invalid",
            "Rex carrier cannot share the ordinary zynk socket or store path",
        ));
    }
    Ok((inbound, outbound))
}

pub(super) struct Runtime {
    config: RexLinkConfig,
    store: StoreIdentity,
    rex: Arc<RexAdapter>,
    socket: BoundSocket,
    pin: CarrierListenerPin,
    holder: tokio::sync::Mutex<Holder>,
    foreground: watch::Sender<usize>,
    announced: Mutex<Option<Announcement>>,
    display_peer_host: Mutex<Option<String>>,
    display: PresentationCache,
    presentation_wake: Notify,
    inspections: AtomicU64,
    custody: Option<crate::adapters::rex::link::custody::ReceiptFile>,
}

enum Holder {
    Away(Option<SendError>),
    Refreshing(Option<String>),
    Held(Box<HeldForward>, Option<SendError>),
    Pending(Box<PendingCarrier>, SendError),
    Preserved(SendError),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HolderReadiness {
    Unavailable,
    Ready,
    Started,
    RecoveryPending,
}

impl HolderReadiness {
    fn is_ready(self) -> bool {
        matches!(self, Self::Ready | Self::Started)
    }
}

impl Holder {
    fn session(&self) -> Option<&str> {
        match self {
            Self::Held(forward, _) => Some(forward.session()),
            Self::Pending(pending, _) => Some(pending.session()),
            Self::Refreshing(session) => session.as_deref(),
            Self::Away(Some(error)) | Self::Preserved(error) => {
                let context = error.context.as_ref()?;
                context["session_id"].as_str().or_else(|| {
                    context["possible_owned_session"]
                        .as_str()
                        .filter(|id| crate::bridge::wire::rex_id(id, "session:"))
                })
            }
            Self::Away(None) => None,
        }
    }

    fn state(&mut self) -> &'static str {
        match self {
            Self::Refreshing(Some(_)) | Self::Pending(_, _) => "takeover_pending",
            Self::Held(forward, _) => {
                if forward.exited() {
                    "orphaned"
                } else if forward.takeover_pending() {
                    "takeover_pending"
                } else {
                    "away"
                }
            }
            _ => "away",
        }
    }

    fn unavailable(&self) -> SendError {
        match self {
            Self::Away(Some(error))
            | Self::Preserved(error)
            | Self::Held(_, Some(error))
            | Self::Pending(_, error) => error.clone(),
            Self::Held(forward, None) => forward.retirement_conflict().unwrap_or_else(|| {
                unreachable_link("the owned Rex child exited; exact orphan custody is pending")
            }),
            Self::Refreshing(Some(session)) => {
                let mut error = unreachable_link("the owned Rex carrier takeover is pending");
                error.message = format!("{} for session {session}", error.message);
                error
            }
            _ => unreachable_link("the configured Rex carrier is away"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inspection {
    Probe,
    Status,
    Outbound,
    Inbound,
    Roster,
}

struct ForegroundRead<'a>(&'a watch::Sender<usize>);

// Hello and Resolve include a Rex tunnel round trip as well as the peer's
// own read budget. This margin never applies to Submit or to the receiver.
pub(super) const PEER_TRANSPORT_MARGIN: Duration = Duration::from_millis(500);
const READINESS_INTERVAL: Duration = Duration::from_secs(3);

struct CheckedRoute<'a> {
    context: Context,
    custody: CarrierIdentity,
    announcement: Option<Announcement>,
    observation: Observation<'a>,
}

async fn preflight<R>(
    call_deadline: Instant,
    selector: String,
    inspect: impl AsyncFnOnce(Instant) -> Result<R, SendError>,
    hello: impl AsyncFnOnce(R, Instant) -> Result<OriginExchange, SendError>,
) -> Result<ResolvedExchange, SendError> {
    let route = inspect(RexAdapter::deadline().min(call_deadline)).await?;
    let peer_deadline = || (RexAdapter::deadline() + PEER_TRANSPORT_MARGIN).min(call_deadline);
    let start = Instant::now();
    let opened = hello(route, peer_deadline()).await;
    tracing::debug!(target:"zynk::rex_link", phase="hello", elapsed_ms=start.elapsed().as_millis() as u64, ok=opened.is_ok(), "Rex peer preflight phase");
    let start = Instant::now();
    let resolved = opened?.resolve(selector, peer_deadline()).await;
    tracing::debug!(target:"zynk::rex_link", phase="resolve", elapsed_ms=start.elapsed().as_millis() as u64, ok=resolved.is_ok(), "Rex peer preflight phase");
    resolved
}

impl Drop for ForegroundRead<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

impl Runtime {
    pub(super) async fn bind(
        config: RexLinkConfig,
        store: StoreIdentity,
        rex: Arc<RexAdapter>,
        cli: &Path,
        db: &Path,
        state: &Path,
    ) -> Result<Self, DbError> {
        let (inbound, _) = local_paths(&config, cli, db)?;
        let socket = BoundSocket::bind(&inbound).await?;
        let pin = CarrierListenerPin::capture(&inbound).map_err(|_| {
            DbError::new(
                "namespace_custody_error",
                "cannot pin the dedicated Rex ingress socket",
            )
        })?;
        let foreground = rex.foreground.clone();
        let custody = (config.role == RexLinkRole::Holder)
            .then(|| crate::adapters::rex::link::custody::ReceiptFile::new(state));
        Ok(Self {
            config,
            store,
            rex,
            socket,
            pin,
            holder: tokio::sync::Mutex::new(Holder::Away(None)),
            foreground,
            announced: Mutex::new(None),
            display_peer_host: Mutex::new(None),
            display: PresentationCache::default(),
            presentation_wake: Notify::new(),
            inspections: AtomicU64::new(1),
            custody,
        })
    }

    pub(super) async fn accept(
        &self,
    ) -> std::io::Result<(UnixStream, tokio::net::unix::SocketAddr)> {
        self.socket.listener.accept().await
    }

    pub(super) async fn maintain(&self, writer: Writer, mut stop: watch::Receiver<bool>) {
        let holder = self.config.role == RexLinkRole::Holder;
        let mut readiness_failures = 0u32;
        loop {
            if *stop.borrow() {
                return;
            }
            let ready = tokio::select! {
                biased;
                _ = stop.changed() => return,
                result = writer.ready() => result.is_ok(),
            };
            if ready {
                break;
            }
            if holder {
                return;
            }
            // An explicit adopt can make a foreign store ready in this epoch.
            let delay = holder_retry_delay(readiness_failures);
            readiness_failures = readiness_failures.saturating_add(1);
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                _ = tokio::time::sleep(delay) => {}
            }
        }
        let (invalidated, changes) = watch::channel(());
        tokio::join!(
            self.maintain_ready(stop.clone(), changes),
            self.watch_carrier(stop, invalidated),
        );
    }

    fn attached_refresh_due(&self) -> bool {
        let announced = self.announced.lock().is_ok_and(|value| {
            value
                .as_ref()
                .is_some_and(|seen| self.display.refresh_due_for(seen.scope(), seen.carrier()))
        });
        announced && self.history_peer().is_some()
    }

    async fn probe_presentation(&self, holder: bool, invalidated: bool) -> Option<Context> {
        if *self.foreground.borrow() != 0 {
            return None;
        }
        if !holder {
            let needs_recheck =
                invalidated && self.announced.lock().is_ok_and(|seen| seen.is_some());
            if !needs_recheck && !self.attached_refresh_due() {
                return None;
            }
        }
        let deadline = RexAdapter::deadline();
        let (exchange, checked) = self
            .open_observed(None, deadline, Inspection::Probe)
            .await
            .ok()?;
        let checked = checked?;
        let context = exchange.context().clone();
        if *self.foreground.borrow() == 0 && Instant::now() < deadline && checked.reserve_refresh()
        {
            if let Ok((_, roster)) = exchange.roster(None, deadline).await {
                if Instant::now() < deadline {
                    checked.roster(&roster);
                }
            }
        }
        Some(context)
    }

    async fn refresh_holder(&self, stop: &watch::Receiver<bool>) -> HolderReadiness {
        let previous = {
            let mut guard = self.holder.lock().await;
            if *stop.borrow() {
                return HolderReadiness::Unavailable;
            }
            match &mut *guard {
                Holder::Held(held, _) => {
                    if !held.exited() {
                        return HolderReadiness::Ready;
                    }
                }
                Holder::Refreshing(_) => return HolderReadiness::Unavailable,
                Holder::Preserved(error) if !removed_with_preserved_path(error) => {
                    return HolderReadiness::Unavailable;
                }
                _ => {}
            }
            let session = guard.session().map(str::to_owned);
            self.display.retire();
            std::mem::replace(&mut *guard, Holder::Refreshing(session))
        };
        let next = match previous {
            Holder::Held(held, _) => self.refresh_owned(held, stop).await,
            Holder::Pending(pending, _) => holder_started(
                pending
                    .resume(&self.rex, RexAdapter::deadline(), stop)
                    .await,
            ),
            Holder::Preserved(error)
                if require_absent_leaf(&PairPaths::from(&self.config).dial_listen, unsafe {
                    libc::geteuid()
                })
                .is_err() =>
            {
                Holder::Preserved(error)
            }
            _ => holder_started(self.cold_start(None, stop).await),
        };
        let ready = matches!(next, Holder::Held(_, None));
        let retrying = matches!(&next, Holder::Away(Some(error)) if crate::adapters::rex::link::custody::retrying(error));
        *self.holder.lock().await = next;
        if ready {
            HolderReadiness::Started
        } else if retrying {
            HolderReadiness::RecoveryPending
        } else {
            HolderReadiness::Unavailable
        }
    }

    async fn cold_start(
        &self,
        expected_peer: Option<&str>,
        stop: &watch::Receiver<bool>,
    ) -> Result<HolderStart, SendError> {
        let started = Instant::now();
        let receipt = match &self.custody {
            Some(file) => file.load()?,
            None => None,
        };
        let stale = if let Some(receipt) = &receipt {
            receipt.validate(&self.config, &self.store)?;
            {
                let mut holder = self.holder.lock().await;
                if let Holder::Refreshing(session) = &mut *holder {
                    *session = Some(receipt.session().to_owned());
                }
            }
            self.rex
                .recover_recorded_holder(
                    &self.config,
                    &self.store,
                    receipt,
                    RexAdapter::deadline(),
                    stop,
                )
                .await?
        } else {
            None
        };
        let result = self
            .rex
            .start_holder(
                &self.config,
                &self.store,
                receipt.as_ref().map(|r| r.peer_host()).or(expected_peer),
                RexAdapter::deadline(),
                stop,
                stale,
            )
            .await;
        let result = result.map_err(|error| {
            if receipt.is_none()
                && error
                    .context
                    .as_ref()
                    .is_some_and(|c| c["carrier_paths_occupied"] == true)
            {
                crate::adapters::rex::link::custody::record_error(
                    "missing custody record for occupied carrier paths; preserved",
                    true,
                )
            } else {
                error
            }
        });
        tracing::debug!(target:"zynk::rex_link", ok=result.is_ok(),
            elapsed_ms=started.elapsed().as_millis() as u64, "Rex holder startup");
        result
    }

    async fn refresh_owned(
        &self,
        mut held: Box<HeldForward>,
        stop: &watch::Receiver<bool>,
    ) -> Holder {
        if let Some(mut conflict) = held.retirement_conflict() {
            return match held.close(&self.rex, RexAdapter::deadline()).await {
                Ok(()) => Holder::Away(Some(conflict)),
                Err(cleanup) => {
                    conflict.message = format!("{}; {}", conflict.message, cleanup.message);
                    conflict.context = cleanup.context;
                    Holder::Preserved(conflict)
                }
            };
        }
        let started = Instant::now();
        let result = held
            .take_over(&self.rex, &self.store, RexAdapter::deadline(), stop)
            .await;
        tracing::debug!(target:"zynk::rex_link", ok=result.is_ok(), outcome=?result.as_ref().ok(), elapsed_ms=started.elapsed().as_millis() as u64,
            reason=?result.as_ref().err().map(|error| &error.message), "Rex holder takeover");
        match result {
            Ok(Takeover::Reattached) => Holder::Held(held, None),
            Ok(Takeover::SessionGone) => {
                match self.cold_start(Some(held.peer_host()), stop).await {
                    Ok(started) => holder_started(Ok(started)),
                    Err(error) if possible_session(&error) => Holder::Preserved(error),
                    Err(error) => Holder::Held(held, Some(error)),
                }
            }
            Err(error) => match held.unconfirmed_takeover(&error) {
                Some(error) => Holder::Preserved(error),
                None => Holder::Held(held, Some(error)),
            },
        }
    }

    async fn context(
        &self,
        deadline: Instant,
        purpose: Inspection,
    ) -> Result<(Context, CarrierIdentity), SendError> {
        let _foreground = (purpose != Inspection::Probe).then(|| {
            self.foreground.send_modify(|n| *n += 1);
            ForegroundRead(&self.foreground)
        });
        let start = Instant::now();
        let mut holder_wait = Duration::ZERO;
        let id = self.inspections.fetch_add(1, Ordering::Relaxed);
        let span = tracing::debug_span!(target:"zynk::rex_link", "link_readback", id, ?purpose);
        let probe = (purpose == Inspection::Probe).then(|| self.foreground.subscribe());
        let result = self
            .inspect_context(deadline, &mut holder_wait, probe)
            .instrument(span)
            .await;
        tracing::debug!(target: "zynk::rex_link", ?purpose, role = ?self.config.role,
            inspection_ms = start.elapsed().saturating_sub(holder_wait).as_millis() as u64,
            holder_wait_us = holder_wait.as_micros() as u64,
            ok = result.is_ok(), id, "Rex link inspection");
        result
    }

    async fn lock_holder(
        &self,
        deadline: Instant,
        wait: &mut Duration,
    ) -> Result<tokio::sync::MutexGuard<'_, Holder>, SendError> {
        let start = Instant::now();
        let result = timeout_at(deadline, self.holder.lock()).await;
        *wait += start.elapsed();
        result.map_err(|_| SendError {
            code: "backend_host_unreachable".into(),
            message: "the Rex holder did not settle in time".into(),
            context: Some(serde_json::json!({"stage":"rex_holder_lock"})),
        })
    }

    async fn inspect_context(
        &self,
        deadline: Instant,
        wait: &mut Duration,
        probe: Option<watch::Receiver<usize>>,
    ) -> Result<(Context, CarrierIdentity), SendError> {
        let (facts, custody) = match self.config.role {
            RexLinkRole::Attached => {
                let facts = self
                    .rex
                    .inspect_link(
                        LinkSide::Attached,
                        &PairPaths::from(&self.config),
                        deadline,
                        probe,
                    )
                    .await?;
                let custody = facts.attached_custody()?;
                (facts, custody)
            }
            RexLinkRole::Holder => {
                let readback = {
                    let mut holder = self.lock_holder(deadline, wait).await?;
                    let Holder::Held(held, _) = &mut *holder else {
                        return Err(holder.unavailable());
                    };
                    if held.exited() {
                        return Err(holder.unavailable());
                    }
                    held.readback()
                };
                let facts = readback.inspect(&self.rex, deadline, probe).await?;
                let mut holder = self.lock_holder(deadline, wait).await?;
                let Holder::Held(held, _) = &mut *holder else {
                    return Err(holder.unavailable());
                };
                let custody = held.confirm_readback(&readback, &facts)?;
                if let Some(file) = &self.custody {
                    held.persist_receipt(file, &self.store, &facts)?;
                }
                (facts, custody)
            }
        };
        let context = Context::checked(&facts, &self.store, &self.config.peer_instance)?;
        Ok((context, custody))
    }

    pub(super) async fn outbound_to(
        &self,
        qualifier: Qualifier<'_>,
        deadline: Instant,
    ) -> Result<OriginExchange, SendError> {
        self.open(Some(qualifier), deadline, Inspection::Outbound)
            .await
    }

    pub(super) async fn prepare_outbound(
        &self,
        qualifier: Qualifier<'_>,
        selector: String,
        call_deadline: Instant,
    ) -> Result<ResolvedExchange, SendError> {
        preflight(
            call_deadline,
            selector,
            async |deadline| {
                self.inspect_route(Some(qualifier), deadline, Inspection::Outbound)
                    .await
            },
            async |route, deadline| Ok(self.hello_on_route(route, deadline).await?.0),
        )
        .await
        .map_err(|mut error| {
            if error.code == "target_not_found"
                && error.message == crate::core::selector::LOCAL_REX_TERMINAL_NOT_FOUND
            {
                error.message = format!("no matching Rex terminal on {}", self.peer_name());
            }
            error
        })
    }

    async fn open(
        &self,
        qualifier: Option<Qualifier<'_>>,
        deadline: Instant,
        purpose: Inspection,
    ) -> Result<OriginExchange, SendError> {
        Ok(self.open_observed(qualifier, deadline, purpose).await?.0)
    }

    async fn open_observed(
        &self,
        qualifier: Option<Qualifier<'_>>,
        deadline: Instant,
        purpose: Inspection,
    ) -> Result<(OriginExchange, Option<Checked<'_>>), SendError> {
        let route = self.inspect_route(qualifier, deadline, purpose).await?;
        self.hello_on_route(route, deadline).await
    }

    async fn inspect_route(
        &self,
        qualifier: Option<Qualifier<'_>>,
        deadline: Instant,
        purpose: Inspection,
    ) -> Result<CheckedRoute<'_>, SendError> {
        let holder = self.config.role == RexLinkRole::Holder;
        if qualifier.is_some_and(|name| match name {
            Qualifier::Peer => holder,
            Qualifier::Name(name) => {
                !self.config.matches_peer_name(name) && !crate::bridge::wire::rex_id(name, "")
            }
            Qualifier::CanonicalHost(_) => false,
        }) {
            return Err(unregistered());
        }
        let observation = self.display.observe();
        let (context, custody) = match self.context(deadline, purpose).await {
            Ok(inspected) => inspected,
            Err(error) => {
                // A background probe can yield to a foreground read on a live link.
                if purpose != Inspection::Probe || *self.foreground.borrow() == 0 {
                    observation.failed();
                }
                return Err(error);
            }
        };
        let announcement = self.announced.lock().ok().and_then(|stored| stored.clone());
        if let Some(qualifier) = qualifier {
            let candidates: Vec<_> = context
                .independently_observed_rex
                .as_ref()
                .map(|(host, _)| host.as_str())
                .or_else(|| {
                    announcement
                        .as_ref()
                        .map(|seen| seen.scope().host_id.as_str())
                })
                .into_iter()
                .map(|host| Candidate {
                    host_id: host.to_owned(),
                    registered_label: self.config.label.clone(),
                    peer_instance: self.config.peer_instance.clone(),
                    value: (),
                })
                .collect();
            let known = candidates.is_empty()
                || matches!(qualifier, Qualifier::Peer)
                || matches!(qualifier, Qualifier::Name(name) if self.config.matches_peer_name(name));
            select_channel(qualifier, holder, known, &candidates)?;
        }
        Ok(CheckedRoute {
            context,
            custody,
            announcement,
            observation,
        })
    }

    async fn hello_on_route<'a>(
        &self,
        route: CheckedRoute<'a>,
        deadline: Instant,
    ) -> Result<(OriginExchange, Option<Checked<'a>>), SendError> {
        let CheckedRoute {
            context,
            custody,
            announcement,
            observation,
        } = route;
        match self
            .checked_hello(context, custody, announcement, deadline)
            .await
        {
            Ok(exchange) => {
                let checked = observation.checked_with(exchange.peer(), exchange.carrier(), |_| {
                    self.remember_display_peer(&exchange.peer().host_id);
                });
                Ok((exchange, checked))
            }
            Err(error) => {
                observation.failed();
                Err(error)
            }
        }
    }

    async fn checked_hello(
        &self,
        context: Context,
        custody: CarrierIdentity,
        announcement: Option<Announcement>,
        deadline: Instant,
    ) -> Result<OriginExchange, SendError> {
        let (socket, path_pin) = custody
            .dial_pinned(deadline)
            .await
            .map_err(|_| unreachable_link("cannot establish the native checked Rex stream"))?;
        let exchange =
            OriginExchange::open(socket, context, announcement.as_ref(), deadline).await?;
        if self.config.role == RexLinkRole::Holder {
            self.remember_hello(&custody, path_pin, deadline).await?;
        }
        Ok(exchange)
    }

    async fn remember_hello(
        &self,
        custody: &CarrierIdentity,
        path_pin: CheckedPath,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let mut holder = timeout_at(deadline, self.holder.lock())
            .await
            .map_err(|_| unreachable_link("the checked Rex holder did not settle after Hello"))?;
        let Holder::Held(held, _) = &mut *holder else {
            return Err(holder.unavailable());
        };
        held.remember_outbound(custody, path_pin)?;
        if Instant::now() >= deadline {
            return Err(unreachable_link(
                "the checked Rex holder did not settle after Hello",
            ));
        }
        Ok(())
    }

    pub(super) async fn ingress(
        &self,
        stream: UnixStream,
        deadline: Instant,
    ) -> Result<(Context, CarrierSocket), SendError> {
        let (context, custody) = self.context(deadline, Inspection::Inbound).await?;
        let socket = custody.accept(&self.pin, stream).map_err(|_| {
            unreachable_link("incoming Unix stream is not from the checked Rex carrier")
        })?;
        Ok((context, socket))
    }

    pub(super) fn publish_inbound<'a>(
        &self,
        observation: Observation<'a>,
        announcement: &Announcement,
    ) -> Option<Checked<'a>> {
        let mut value = self.announced.lock().ok()?;
        observation.checked_with(
            announcement.scope(),
            announcement.carrier(),
            |warmup_pending| {
                self.remember_display_peer(&announcement.scope().host_id);
                *value = Some(announcement.clone());
                if self.config.role == RexLinkRole::Attached && warmup_pending {
                    self.presentation_wake.notify_one();
                }
            },
        )
    }

    fn remember_display_peer(&self, host: &str) {
        if let Ok(mut stored) = self.display_peer_host.lock() {
            if stored.as_deref() != Some(host) {
                *stored = Some(host.to_owned());
            }
        }
    }

    pub(super) fn observe_presentation(&self) -> Observation<'_> {
        self.display.observe()
    }

    pub(super) fn demand_presentation(&self) {
        self.display.demand();
    }

    pub(super) fn presentation<T>(
        &self,
        host: &str,
        view: impl FnOnce(View<'_>) -> T,
    ) -> Option<T> {
        self.display.view(host, view)
    }

    #[cfg(test)]
    pub(super) fn fixture_display_peer(&self, host: &str) {
        self.remember_display_peer(host);
        self.display.fixture_host(host);
    }

    pub(super) fn display_peer(&self) -> Option<(String, &str)> {
        let host = self.display_peer_host.lock().ok()?.clone()?;
        Some((host, self.config.peer_name()))
    }

    pub(super) fn peer_name(&self) -> &str {
        self.config.peer_name()
    }

    pub(super) fn last_presentation_peer(&self) -> Option<(String, &str)> {
        Some((self.display.last_host()?, self.config.peer_name()))
    }

    pub(super) fn history_peer(&self) -> Option<(String, &str)> {
        // Use the checked live path for fresh selectors and background refresh.
        // A background roster still checks Hello.
        let host = self.display.live_host()?;
        let paths = PairPaths::from(&self.config);
        let outbound = if self.config.role == RexLinkRole::Holder {
            let mut guard = self.holder.try_lock().ok()?;
            let Holder::Held(child, None) = &mut *guard else {
                return None;
            };
            if child.exited() || child.takeover_pending() {
                return None;
            }
            paths.dial_listen
        } else {
            paths.reverse_listen
        };
        let metadata = std::fs::symlink_metadata(outbound).ok()?;
        if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        Some((host, self.config.peer_name()))
    }

    pub(super) async fn roster(&self, deadline: Instant) -> Result<(String, Roster), SendError> {
        self.display.demand();
        let result = timeout_at(
            deadline,
            Box::pin(async {
                let (exchange, checked) = self
                    .open_observed(None, deadline, Inspection::Roster)
                    .await?;
                let answer = exchange.roster(None, deadline).await?;
                if let Some(checked) = checked.filter(|_| Instant::now() < deadline) {
                    checked.roster(&answer.1);
                }
                Ok(answer)
            }),
        )
        .await;
        if Instant::now() >= deadline {
            return Err(unreachable_link(
                "the Rex peer pane roster deadline elapsed",
            ));
        }
        result.map_err(|_| unreachable_link("the Rex peer pane roster deadline elapsed"))?
    }

    pub(super) async fn status(&self) -> serde_json::Value {
        let role = match self.config.role {
            RexLinkRole::Holder => "holder",
            RexLinkRole::Attached => "attached",
        };
        let paths = PairPaths::from(&self.config);
        let outbound = if self.config.role == RexLinkRole::Holder {
            paths.dial_listen
        } else {
            paths.reverse_listen
        };
        let result = self
            .open(None, RexAdapter::deadline(), Inspection::Status)
            .await;
        match result {
            Ok(exchange) => serde_json::json!({
                "role":role,"registered_label":self.config.label,"available":true,
                "state":"live","session_id":exchange.session(),"outbound_path":outbound,
                "peer":exchange.peer(),"peer_rex_independently_observed":self.config.role == RexLinkRole::Holder,
            }),
            Err(error) => {
                let mut holder = self.holder.lock().await;
                serde_json::json!({
                    "role":role,"registered_label":self.config.label,
                    "available":false,"state":holder.state(),"session_id":holder.session(),"outbound_path":outbound,
                    "code":error.code,"message":error.message
                })
            }
        }
    }

    pub(super) async fn close(&self, deadline: Instant) -> Result<(), SendError> {
        self.display.retire();
        let owned = {
            let mut holder = self.holder.lock().await;
            if matches!(*holder, Holder::Refreshing(_)) {
                return Err(holder.unavailable());
            }
            std::mem::replace(&mut *holder, Holder::Away(None))
        };
        let session = owned.session().map(str::to_owned);
        let result = match owned {
            Holder::Held(held, _) => held.close(&self.rex, deadline).await,
            Holder::Pending(pending, _) => pending.close(&self.rex, deadline).await,
            Holder::Preserved(error) => Err(error),
            Holder::Away(cause) => {
                // Recovery has no live cleanup authority on stop. Keep its
                // receipt for the next start; do not perform remote work.
                let receipt = self
                    .custody
                    .as_ref()
                    .map(|file| file.load())
                    .transpose()?
                    .flatten();
                if let Some(receipt) = receipt {
                    let mut error = cause.unwrap_or_else(|| {
                        unreachable_link(
                            "recorded Rex carrier cleanup is unconfirmed on stop; preserved",
                        )
                    });
                    let context = error.context.get_or_insert_with(|| serde_json::json!({}));
                    if !context.is_object() {
                        *context = serde_json::json!({});
                    }
                    context["session_id"] = receipt.session().into();
                    context["custody_record_preserved"] = true.into();
                    context["session_removed"] = false.into();
                    return Err(error);
                }
                return match cause {
                    None => Ok(()),
                    Some(error) => {
                        let context = error.context.as_ref();
                        let removed = session.is_some()
                            && context.is_some_and(|c| {
                                c["session_removed"] == true && c["child_stopped"] == true
                            });
                        let possible_resources = session.is_some()
                            || possible_session(&error)
                            || context.is_some_and(|c| c["possible_owned_child"] == true);
                        // No receipt is cleared here. A stop before creation,
                        // or after positively completed cleanup, is already done.
                        if removed || !possible_resources {
                            Ok(())
                        } else {
                            Err(error)
                        }
                    }
                };
            }
            state @ Holder::Refreshing(_) => return Err(state.unavailable()),
        };
        result?;
        if let (Some(file), Some(session)) = (&self.custody, session) {
            file.clear(&session).map_err(|mut error| {
                error.context = Some(serde_json::json!({"session_id":session,"session_removed":true,"child_stopped":true,"custody_record_cleanup_unconfirmed":true}));
                error
            })?;
        }
        Ok(())
    }
}

fn holder_started(result: Result<HolderStart, SendError>) -> Holder {
    match result {
        Ok(HolderStart::Held(held)) => Holder::Held(held, None),
        Ok(HolderStart::Pending(pending, error)) => Holder::Pending(pending, error),
        Err(error) if crate::adapters::rex::link::custody::retrying(&error) => {
            Holder::Away(Some(error))
        }
        Err(error) if crate::adapters::rex::link::custody::terminal(&error) => {
            Holder::Preserved(error)
        }
        Err(error) if possible_session(&error) => Holder::Preserved(error),
        Err(error) => Holder::Away(Some(error)),
    }
}

fn holder_retry_delay(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.min(3))
}

fn possible_session(error: &SendError) -> bool {
    error
        .context
        .as_ref()
        .is_some_and(|context| context["possible_owned_session"].is_string())
}

fn removed_with_preserved_path(error: &SendError) -> bool {
    error.context.as_ref().is_some_and(|context| {
        context["child_stopped"] == true
            && context["session_removed"] == true
            && context["path_preserved"] == true
    })
}

impl PeerClient for Runtime {
    fn deliver(&self, _: PeerMessage, _: Instant, _: InputEffect) -> PeerFuture<'_> {
        Box::pin(async {
            Err(PeerFailure::BeforeDispatch(unreachable_link(
                "a new delivery needs its own resolved Rex exchange",
            )))
        })
    }

    fn query(&self, recorded: PeerReconciliation) -> PeerFuture<'_> {
        Box::pin(async move {
            let deadline = RexAdapter::deadline();
            let route = self
                .outbound_to(
                    Qualifier::CanonicalHost(&recorded.key.target_host_id),
                    deadline,
                )
                .await
                .map_err(PeerFailure::BeforeDispatch)?;
            let (query, result) = route.query(recorded, deadline).await?;
            Ok(PeerReply {
                query,
                outcome: FinalOutcome::peer_receipt(result),
            })
        })
    }
}

pub(super) fn unregistered() -> SendError {
    SendError {
        code: "backend_host_unregistered".into(),
        message: "no admitted Rex host link matches the requested selector".into(),
        context: None,
    }
}

fn unreachable_link(message: &'static str) -> SendError {
    SendError {
        code: "backend_host_unreachable".into(),
        message: message.into(),
        context: None,
    }
}
