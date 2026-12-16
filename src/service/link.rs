use super::socket::BoundSocket;
use crate::{
    adapters::{
        rex::{
            link::{
                CarrierIdentity, CarrierListenerPin, CarrierSocket, HeldForward, LinkSide,
                PairPaths,
            },
            RexAdapter,
        },
        InputEffect, LocalBackend,
    },
    authority::unix_path::{require_absent_leaf, CheckedPath},
    bridge::{
        addressing::{
            reject_literal_collision, select_channel, submission_qualifier, Candidate, Qualifier,
        },
        channel::{Announcement, Context, OriginExchange, ResolvedExchange},
        PeerClient, PeerFailure, PeerFuture, PeerMessage, PeerReconciliation, PeerReply,
    },
    core::{
        config::{Config, RexLinkConfig, RexLinkRole},
        message::SendError,
    },
    store::{
        db::DbError,
        writer::{FinalOutcome, Writer},
        StoreIdentity,
    },
};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    net::UnixStream,
    sync::watch,
    time::{timeout_at, Instant},
};
use tracing::Instrument;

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
    inspections: AtomicU64,
}

enum Holder {
    Away(Option<SendError>),
    Refreshing(Option<String>),
    Held(Box<HeldForward>, Option<SendError>),
    Preserved(SendError),
}

impl Holder {
    fn session(&self) -> Option<&str> {
        match self {
            Self::Held(forward, _) => Some(forward.session()),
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
            Self::Refreshing(Some(_)) => "takeover_pending",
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
            Self::Away(Some(error)) | Self::Preserved(error) | Self::Held(_, Some(error)) => {
                error.clone()
            }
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
}

struct ForegroundRead<'a>(&'a watch::Sender<usize>);

// Hello and Resolve include a Rex tunnel round trip as well as the peer's
// own read budget. This margin never applies to Submit or to the receiver.
const PEER_TRANSPORT_MARGIN: Duration = Duration::from_millis(500);

struct CheckedRoute {
    context: Context,
    custody: CarrierIdentity,
    announcement: Option<Announcement>,
    path_alias: bool,
}

async fn preflight<R>(
    call_deadline: Instant,
    inspect: impl AsyncFnOnce(Instant) -> Result<(R, String), SendError>,
    hello: impl AsyncFnOnce(R, Instant) -> Result<OriginExchange, SendError>,
) -> Result<ResolvedExchange, SendError> {
    let (route, selector) = inspect(RexAdapter::deadline().min(call_deadline)).await?;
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
            inspections: AtomicU64::new(1),
        })
    }

    pub(super) async fn accept(
        &self,
    ) -> std::io::Result<(UnixStream, tokio::net::unix::SocketAddr)> {
        self.socket.listener.accept().await
    }

    pub(super) async fn maintain(&self, writer: Writer, mut stop: watch::Receiver<bool>) {
        if self.config.role != RexLinkRole::Holder || *stop.borrow() {
            return;
        }
        if writer.ready().await.is_err() || *stop.borrow() {
            return;
        }
        let mut failures = 0u32;
        while !*stop.borrow() {
            // The bounded lifecycle action owns any created session until it
            // can publish the new child or a refusal. Do not cancel midway.
            let ready = self.refresh_holder(&stop).await;
            if ready && !*stop.borrow() && *self.foreground.borrow() == 0 {
                let _ = self
                    .open(None, RexAdapter::deadline(), Inspection::Probe)
                    .await;
            }
            let delay = if ready {
                failures = 0;
                Duration::from_secs(3)
            } else {
                let delay = holder_retry_delay(failures);
                failures = failures.saturating_add(1);
                delay
            };
            tokio::select! {
                biased;
                _=stop.changed()=>break,
                _=tokio::time::sleep(delay)=>{}
            }
        }
    }

    async fn refresh_holder(&self, stop: &watch::Receiver<bool>) -> bool {
        let previous = {
            let mut guard = self.holder.lock().await;
            if *stop.borrow() {
                return false;
            }
            match &mut *guard {
                Holder::Held(held, _) => {
                    if !held.exited() {
                        return true;
                    }
                }
                Holder::Refreshing(_) => return false,
                Holder::Preserved(error) if !removed_with_preserved_path(error) => return false,
                _ => {}
            }
            let session = match &*guard {
                Holder::Held(held, _) => Some(held.session().into()),
                _ => None,
            };
            std::mem::replace(&mut *guard, Holder::Refreshing(session))
        };
        let started = Instant::now();
        let next = match previous {
            Holder::Held(held, _) => self.refresh_owned(held, stop).await,
            Holder::Preserved(error)
                if require_absent_leaf(&PairPaths::from(&self.config).dial_listen, unsafe {
                    libc::geteuid()
                })
                .is_err() =>
            {
                Holder::Preserved(error)
            }
            _ => {
                let result = self
                    .rex
                    .start_holder(&self.config, &self.store, RexAdapter::deadline(), stop)
                    .await;
                tracing::debug!(target:"zynk::rex_link", ok=result.is_ok(), elapsed_ms=started.elapsed().as_millis() as u64, "Rex holder startup");
                match result {
                    Ok(held) => Holder::Held(Box::new(held), None),
                    Err(error) if possible_session(&error) => Holder::Preserved(error),
                    Err(error) => Holder::Away(Some(error)),
                }
            }
        };
        let ready = matches!(next, Holder::Held(_, None));
        *self.holder.lock().await = next;
        ready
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
        tracing::debug!(target:"zynk::rex_link", ok=result.is_ok(), elapsed_ms=started.elapsed().as_millis() as u64,
            reason=?result.as_ref().err().map(|error| &error.message), "Rex holder takeover");
        match result {
            Ok(()) => Holder::Held(held, None),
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
            async |deadline| {
                let route = self
                    .inspect_route(Some(qualifier), deadline, Inspection::Outbound, true)
                    .await?;
                let selector = if route.path_alias {
                    let locals = timeout_at(call_deadline, self.rex.literal_addresses(&selector))
                        .await
                        .map_err(|_| {
                            unreachable_link("local Rex label check exceeded the call deadline")
                        })??;
                    reject_literal_collision(&locals)?;
                    let (_, endpoint) = selector.split_once("/rex/").ok_or_else(unregistered)?;
                    endpoint.to_owned()
                } else {
                    selector
                };
                Ok((route, selector))
            },
            async |route, deadline| self.hello_on_route(route, deadline).await,
        )
        .await
    }

    async fn open(
        &self,
        qualifier: Option<Qualifier<'_>>,
        deadline: Instant,
        purpose: Inspection,
    ) -> Result<OriginExchange, SendError> {
        let route = self
            .inspect_route(qualifier, deadline, purpose, false)
            .await?;
        self.hello_on_route(route, deadline).await
    }

    async fn inspect_route(
        &self,
        qualifier: Option<Qualifier<'_>>,
        deadline: Instant,
        purpose: Inspection,
        allow_path_alias: bool,
    ) -> Result<CheckedRoute, SendError> {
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
        let (context, custody) = self.context(deadline, purpose).await?;
        let announcement = self.announced.lock().ok().and_then(|stored| stored.clone());
        let mut path_alias = false;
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
            let selected = if allow_path_alias {
                submission_qualifier(qualifier, holder, &candidates)
            } else {
                qualifier
            };
            path_alias = selected != qualifier;
            let known = candidates.is_empty()
                || matches!(qualifier, Qualifier::Peer)
                || matches!(selected, Qualifier::Name(name) if self.config.matches_peer_name(name));
            select_channel(selected, holder, known, &candidates)?;
        }
        Ok(CheckedRoute {
            context,
            custody,
            announcement,
            path_alias,
        })
    }

    async fn hello_on_route(
        &self,
        route: CheckedRoute,
        deadline: Instant,
    ) -> Result<OriginExchange, SendError> {
        let CheckedRoute {
            context,
            custody,
            announcement,
            ..
        } = route;
        let (socket, path_pin) = custody
            .dial_pinned(deadline)
            .await
            .map_err(|_| unreachable_link("cannot establish the native checked Rex stream"))?;
        let exchange =
            OriginExchange::open(socket, context, announcement.as_ref(), deadline).await?;
        if self.config.role == RexLinkRole::Holder {
            self.remember_hello(&custody, path_pin, deadline).await?;
        }
        self.remember_display_peer(&exchange.peer().host_id);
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

    pub(super) fn remember(&self, observation: Announcement) {
        self.remember_display_peer(&observation.scope().host_id);
        if let Ok(mut value) = self.announced.lock() {
            *value = Some(observation);
        }
    }

    fn remember_display_peer(&self, host: &str) {
        if let Ok(mut stored) = self.display_peer_host.lock() {
            if stored.as_deref() != Some(host) {
                *stored = Some(host.to_owned());
            }
        }
    }

    #[cfg(test)]
    pub(super) fn fixture_display_peer(&self, host: &str) {
        self.remember_display_peer(host);
    }

    pub(super) fn display_peer(&self) -> Option<(String, &str)> {
        let host = self.display_peer_host.lock().ok()?.clone()?;
        Some((host, self.config.peer_name()))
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
        let owned = {
            let mut holder = self.holder.lock().await;
            if matches!(*holder, Holder::Refreshing(_)) {
                return Err(holder.unavailable());
            }
            std::mem::replace(&mut *holder, Holder::Away(None))
        };
        match owned {
            Holder::Held(held, _) => held.close(&self.rex, deadline).await,
            Holder::Preserved(error) => Err(error),
            _ => Ok(()),
        }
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
