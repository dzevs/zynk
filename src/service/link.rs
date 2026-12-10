use super::socket::BoundSocket;
use crate::{
    adapters::rex::{
        link::{
            CarrierIdentity, CarrierListenerPin, CarrierSocket, HeldForward, LinkSide, PairPaths,
        },
        RexAdapter,
    },
    adapters::InputEffect,
    bridge::{
        addressing::{select_channel, Candidate, Qualifier},
        channel::{Announcement, Context, OriginExchange},
        PeerClient, PeerFailure, PeerFuture, PeerMessage, PeerQuery, PeerReply,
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
    holder: tokio::sync::Mutex<Option<Result<HeldForward, SendError>>>,
    foreground: watch::Sender<usize>,
    announced: Mutex<Option<Announcement>>,
    inspections: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inspection {
    Probe,
    Status,
    Outbound,
    Inbound,
}

struct ForegroundRead<'a>(&'a watch::Sender<usize>);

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
        Ok(Self {
            config,
            store,
            rex,
            socket,
            pin,
            holder: tokio::sync::Mutex::new(None),
            foreground: watch::channel(0).0,
            announced: Mutex::new(None),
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
        while !*stop.borrow() {
            // The bounded lifecycle action owns any created session until it
            // can publish the new child or a refusal. Do not cancel midway.
            if self.refresh_holder().await && !*stop.borrow() && *self.foreground.borrow() == 0 {
                let _ = self
                    .open(None, RexAdapter::deadline(), Inspection::Probe)
                    .await;
            }
            tokio::select! {
                biased;
                _=stop.changed()=>break,
                _=tokio::time::sleep(Duration::from_secs(3))=>{}
            }
        }
    }

    async fn refresh_holder(&self) -> bool {
        let previous = {
            let mut guard = self.holder.lock().await;
            match guard.as_mut() {
                Some(Ok(held)) => {
                    if !held.exited() {
                        return true;
                    }
                }
                Some(Err(error)) if possible_session(error) => return false,
                _ => {}
            }
            guard.take()
        };
        let started = Instant::now();
        let ready = match previous {
            Some(Ok(mut held)) => {
                let result = held
                    .take_over(&self.rex, &self.store, RexAdapter::deadline())
                    .await;
                tracing::debug!(target:"zynk::rex_link", ok=result.is_ok(), elapsed_ms=started.elapsed().as_millis() as u64,
                    reason=?result.as_ref().err().map(|error| &error.message), "Rex holder takeover");
                *self.holder.lock().await = Some(Ok(held));
                result.is_ok()
            }
            _ => {
                let result = self
                    .rex
                    .start_holder(&self.config, &self.store, RexAdapter::deadline())
                    .await;
                let ready = result.is_ok();
                tracing::debug!(target:"zynk::rex_link", ok=ready, elapsed_ms=started.elapsed().as_millis() as u64, "Rex holder startup");
                *self.holder.lock().await = Some(result);
                ready
            }
        };
        ready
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
    ) -> Result<tokio::sync::MutexGuard<'_, Option<Result<HeldForward, SendError>>>, SendError>
    {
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
                    let holder = self.lock_holder(deadline, wait).await?;
                    holder
                        .as_ref()
                        .ok_or_else(|| unreachable_link("the Rex holder has not started"))?
                        .as_ref()
                        .map_err(Clone::clone)?
                        .readback()
                };
                let facts = readback.inspect(&self.rex, deadline, probe).await?;
                let mut holder = self.lock_holder(deadline, wait).await?;
                let acquired = holder
                    .as_mut()
                    .ok_or_else(|| unreachable_link("the Rex holder stopped during inspection"))?;
                let held = acquired.as_mut().map_err(|error| error.clone())?;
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

    async fn open(
        &self,
        qualifier: Option<Qualifier<'_>>,
        deadline: Instant,
        purpose: Inspection,
    ) -> Result<OriginExchange, SendError> {
        let holder = self.config.role == RexLinkRole::Holder;
        if qualifier.is_some_and(|name| match name {
            Qualifier::Peer => holder,
            Qualifier::Name(name) => {
                self.config.label.as_deref() != Some(name) && !crate::bridge::wire::rex_id(name, "")
            }
            Qualifier::CanonicalHost(_) => false,
        }) {
            return Err(unregistered());
        }
        let (context, custody) = self.context(deadline, purpose).await?;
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
                    value: (),
                })
                .collect();
            let known = candidates.is_empty()
                || matches!(qualifier, Qualifier::Peer)
                || matches!(qualifier, Qualifier::Name(name) if self.config.label.as_deref() == Some(name));
            select_channel(qualifier, holder, known, &candidates)?;
        }
        let (socket, path_pin) = custody
            .dial_pinned(deadline)
            .await
            .map_err(|_| unreachable_link("cannot establish the native checked Rex stream"))?;
        let exchange =
            OriginExchange::open(socket, context, announcement.as_ref(), deadline).await?;
        if holder {
            if let Some(Ok(held)) = self.holder.lock().await.as_mut() {
                held.remember_outbound(&custody, path_pin);
            }
        }
        Ok(exchange)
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
        if let Ok(mut value) = self.announced.lock() {
            *value = Some(observation);
        }
    }

    pub(super) async fn status(&self) -> serde_json::Value {
        let role = match self.config.role {
            RexLinkRole::Holder => "holder",
            RexLinkRole::Attached => "attached",
        };
        match self
            .open(None, RexAdapter::deadline(), Inspection::Status)
            .await
        {
            Ok(exchange) => serde_json::json!({
                "role":role,"registered_label":self.config.label,"available":true,
                "peer":exchange.peer(),"peer_rex_independently_observed":self.config.role == RexLinkRole::Holder,
            }),
            Err(error) => serde_json::json!({
                "role":role,"registered_label":self.config.label,
                "available":false,"code":error.code,"message":error.message
            }),
        }
    }

    pub(super) async fn close(&self, deadline: Instant) -> Result<(), SendError> {
        let owned = self.holder.lock().await.take();
        match owned {
            Some(Ok(held)) => held.close(&self.rex, deadline).await,
            Some(Err(error)) if possible_session(&error) => Err(error),
            _ => Ok(()),
        }
    }
}

fn possible_session(error: &SendError) -> bool {
    error
        .context
        .as_ref()
        .is_some_and(|context| context["possible_owned_session"].is_string())
}

impl PeerClient for Runtime {
    fn deliver(&self, _: PeerMessage, _: Instant, _: InputEffect) -> PeerFuture<'_> {
        Box::pin(async {
            Err(PeerFailure::BeforeDispatch(unreachable_link(
                "a new delivery needs its own resolved Rex exchange",
            )))
        })
    }

    fn query(&self, key: PeerQuery) -> PeerFuture<'_> {
        Box::pin(async move {
            let deadline = RexAdapter::deadline();
            let route = self
                .outbound_to(Qualifier::CanonicalHost(&key.target_host_id), deadline)
                .await
                .map_err(PeerFailure::BeforeDispatch)?;
            let (query, result) = route.query(key, deadline).await?;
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
