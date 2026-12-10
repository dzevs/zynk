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
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::UnixStream,
    sync::watch,
    time::{timeout_at, Instant},
};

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
    announced: Mutex<Option<Announcement>>,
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
            announced: Mutex::new(None),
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
        // Do not cancel a session creation half way through. The Rex
        // operation itself inherits the bounded local read deadline.
        *self.holder.lock().await = Some(
            self.rex
                .start_holder(&self.config, &self.store, RexAdapter::deadline())
                .await,
        );
        let mut next = tokio::time::interval(Duration::from_secs(3));
        next.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _=stop.changed()=>break,
                _=next.tick()=> {}
            }
            // A readiness Hello carries neither an intent nor a message.
            // A new backend generation still requires a new checked fd.
            tokio::select! {
                biased;
                _=stop.changed()=>break,
                _=self.outbound(RexAdapter::deadline())=>{}
            }
        }
    }

    async fn context(&self, deadline: Instant) -> Result<(Context, CarrierIdentity), SendError> {
        let (facts, custody) = match self.config.role {
            RexLinkRole::Attached => {
                let facts = self
                    .rex
                    .inspect_link(LinkSide::Attached, &PairPaths::from(&self.config), deadline)
                    .await?;
                let custody = facts.attached_custody()?;
                (facts, custody)
            }
            RexLinkRole::Holder => {
                let mut holder = timeout_at(deadline, self.holder.lock())
                    .await
                    .map_err(|_| unreachable_link("the Rex holder did not settle in time"))?;
                let acquired = holder
                    .as_mut()
                    .ok_or_else(|| unreachable_link("the Rex holder has not started"))?;
                let held = acquired.as_mut().map_err(|error| error.clone())?;
                let facts = held.observe(&self.rex, deadline).await?;
                let custody = held.custody(&facts)?;
                (facts, custody)
            }
        };
        let context = Context::checked(&facts, &self.store, &self.config.peer_instance)?;
        Ok((context, custody))
    }

    pub(super) async fn outbound(&self, deadline: Instant) -> Result<OriginExchange, SendError> {
        self.open(None, deadline).await
    }

    pub(super) async fn outbound_to(
        &self,
        qualifier: Qualifier<'_>,
        deadline: Instant,
    ) -> Result<OriginExchange, SendError> {
        self.open(Some(qualifier), deadline).await
    }

    async fn open(
        &self,
        qualifier: Option<Qualifier<'_>>,
        deadline: Instant,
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
        let (context, custody) = self.context(deadline).await?;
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
        let socket = custody
            .dial(deadline)
            .await
            .map_err(|_| unreachable_link("cannot establish the native checked Rex stream"))?;
        OriginExchange::open(socket, context, announcement.as_ref(), deadline).await
    }

    pub(super) async fn ingress(
        &self,
        stream: UnixStream,
        deadline: Instant,
    ) -> Result<(Context, CarrierSocket), SendError> {
        let (context, custody) = self.context(deadline).await?;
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
        match self.outbound(RexAdapter::deadline()).await {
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
        if let Some(Ok(held)) = owned {
            held.close(&self.rex, deadline).await?;
        }
        Ok(())
    }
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
