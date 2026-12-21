use super::{embedding::ModelExecutor, link, socket::BoundSocket, Engine};
use crate::{
    adapters::{rex::RexAdapter, LocalBackend},
    authority::{LocalIngress, RexIngress},
    bridge::addressing::{self, Address},
    core::{
        config::Config,
        frame::{encode_json, write_frame_async, FrameError, FrameReader},
        message::{Party, SendError, SendOutcome, TargetResolution},
        protocol::{Method, Request, Response, SubmitParams, MAJOR, PROTOCOL},
        request_id::RequestId,
        submission::{BoundSend, Submission},
        CALL_LIMIT, MAX_REPLY_BYTES, MAX_REQUEST_BYTES, TARGET_SLOT_LIMIT,
    },
    store::{
        db::DbError,
        writer::{RecordedRequest, StartupStore, UnresolvedAttempt, Writer, WriterTask},
        StoreIdentity,
    },
};
use sqlx::Connection;
use std::{
    future::Future,
    os::fd::AsFd,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UnixStream,
    sync::{watch, Semaphore},
    task::JoinSet,
    time::{timeout_at, Instant},
};

const MAX_CONNECTIONS: usize = 32;
const HISTORY_LABEL_LIMIT: Duration = Duration::from_millis(150);
const HISTORY_RESPONSE_RESERVE: Duration = Duration::from_millis(100);
const BACKUP_CALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(300);
mod presentation;

#[doc(hidden)]
pub fn init_foreground_diagnostics() {
    // A valid explicit filter is the operator's choice. Missing or invalid
    // input still exposes bounded Zynk warnings to the service's stderr sink.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("off,zynk=warn"));
    let _ = tracing::subscriber::set_global_default(diagnostic_subscriber(filter));
}

fn diagnostic_subscriber(
    filter: tracing_subscriber::EnvFilter,
) -> impl tracing::Subscriber + Send + Sync {
    use tracing_subscriber::{
        filter::{filter_fn, FilterExt},
        layer::SubscriberExt,
        Layer,
    };
    let no_dependency_payloads = filter_fn(|metadata| {
        *metadata.level() <= tracing::Level::WARN
            || metadata.target() == "zynk"
            || metadata.target().starts_with("zynk::")
    });
    tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .with_filter(filter.and(no_dependency_payloads)),
    )
}

#[cfg(target_os = "macos")]
mod darwin;

#[derive(Clone)]
pub struct ServiceOptions {
    pub socket: PathBuf,
    pub db: PathBuf,
    pub config: Config,
    pub identity: StoreIdentity,
}

pub struct Daemon<A, I> {
    socket: BoundSocket,
    service: Arc<Service<A, I>>,
    writer_task: WriterTask,
    #[cfg(target_os = "macos")]
    authority: Option<(
        crate::authority::darwin::Registration,
        crate::authority::darwin::MachInbox,
    )>,
}

struct Service<A, I> {
    options: ServiceOptions,
    backend: Arc<A>,
    ingress: Arc<I>,
    engine: Engine<A>,
    model: ModelExecutor,
    stop: watch::Sender<bool>,
    connections: Arc<Semaphore>,
    backup_gate: Arc<Semaphore>,
    link: Option<Arc<link::Runtime>>,
}

struct Failure {
    code: String,
    message: String,
    context: Option<serde_json::Value>,
    record_ids: Option<Box<RecordIds>>,
    effect: Option<&'static str>,
    target_resolution: TargetResolution,
}

struct RecordIds {
    message_id: Option<String>,
    attempt_id: String,
}

impl Failure {
    fn uncertain(mut self) -> Self {
        self.effect = Some("unknown");
        self
    }

    fn with_record(mut self, record: &RecordedRequest) -> Self {
        self.record_ids = Some(Box::new(RecordIds {
            message_id: record.message_id.clone(),
            attempt_id: record.id.clone(),
        }));
        self.effect = Some(record.effect());
        self
    }
}

#[derive(serde::Deserialize)]
struct Envelope {
    protocol: String,
    major: serde_json::Number,
    instance: String,
    namespace: String,
}

enum Ingress<'a> {
    Unix(&'a crate::authority::UnixCaller),
    #[cfg(target_os = "macos")]
    Mach(&'a mut crate::authority::darwin::MachCall),
}
impl Ingress<'_> {
    fn reborrow(&mut self) -> Ingress<'_> {
        match self {
            Self::Unix(peer) => Ingress::Unix(peer),
            #[cfg(target_os = "macos")]
            Self::Mach(call) => Ingress::Mach(call),
        }
    }

    fn refusal_account(&self) -> Option<crate::authority::RefusalAccount> {
        match self {
            Self::Unix(peer) => peer.refusal_account(),
            #[cfg(target_os = "macos")]
            Self::Mach(call) => call.refusal_account(),
        }
    }
}
impl From<DbError> for Failure {
    fn from(error: DbError) -> Self {
        Self {
            code: error.code.into(),
            message: error.message,
            context: None,
            record_ids: None,
            effect: None,
            target_resolution: TargetResolution::Unknown,
        }
    }
}
impl From<SendError> for Failure {
    fn from(error: SendError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            context: error.context,
            record_ids: None,
            effect: None,
            target_resolution: TargetResolution::Unknown,
        }
    }
}

impl<A: LocalBackend, I: LocalIngress> Daemon<A, I> {
    #[cfg(test)]
    pub(crate) fn fixture_writer(&self) -> Writer {
        self.service.engine.writer.clone()
    }
    #[cfg(test)]
    pub(crate) fn fixture_effect_polls(&self) -> super::PollControl {
        self.service.engine.fixture_effect_polls()
    }

    #[cfg(test)]
    pub(crate) async fn fixture_display_peer(&mut self, rex: Arc<RexAdapter>, host: &str) {
        self.fixture_rex_link(rex).await.fixture_display_peer(host);
    }

    #[cfg(test)]
    pub(super) async fn fixture_rex_link(&mut self, rex: Arc<RexAdapter>) -> Arc<link::Runtime> {
        self.attach_rex_link(rex).await.unwrap();
        self.service.link.as_ref().unwrap().clone()
    }

    #[cfg(test)]
    async fn attach_rex_link(&mut self, rex: Arc<RexAdapter>) -> Result<(), DbError> {
        let state = self.service.options.db.parent().unwrap().join("state");
        self.attach_rex_link_at(rex, &state).await
    }

    async fn attach_rex_link_at(
        &mut self,
        rex: Arc<RexAdapter>,
        state: &Path,
    ) -> Result<(), DbError> {
        let service = Arc::get_mut(&mut self.service).ok_or_else(|| {
            DbError::new(
                "daemon_unavailable",
                "cannot add a Rex link after daemon admission",
            )
        })?;
        let Some(config) = link::enabled(&service.options.config) else {
            return Ok(());
        };
        let runtime = link::Runtime::bind(
            config.clone(),
            service.options.identity.clone(),
            rex,
            &service.options.socket,
            &service.options.db,
            state,
        )
        .await?;
        let runtime = Arc::new(runtime);
        service.engine.set_reconciliation_peer(runtime.clone());
        service.link = Some(runtime);
        Ok(())
    }

    pub async fn open(
        options: ServiceOptions,
        backend: Arc<A>,
        ingress: Arc<I>,
    ) -> Result<Self, DbError> {
        Self::open_scoped(
            options.socket,
            options.db,
            options.config,
            StartupStore::Live(options.identity),
            backend,
            ingress,
        )
        .await
    }

    async fn open_previously_bound(
        socket: PathBuf,
        db: PathBuf,
        config: Config,
        backend: Arc<A>,
        ingress: Arc<I>,
    ) -> Result<Self, DbError> {
        let startup = StartupStore::PreviouslyBound(config.instance.clone());
        Self::open_scoped(socket, db, config, startup, backend, ingress).await
    }

    async fn open_scoped(
        socket_path: PathBuf,
        db: PathBuf,
        config: Config,
        startup: StartupStore,
        backend: Arc<A>,
        ingress: Arc<I>,
    ) -> Result<Self, DbError> {
        let instance = match &startup {
            StartupStore::Live(identity) => &identity.zynk_instance_id,
            StartupStore::PreviouslyBound(instance) => instance,
        };
        config
            .assert_instance(Some(instance))
            .map_err(|error| DbError::new(error.code, error.message))?;
        if !db.is_absolute() || !socket_path.is_absolute() {
            return Err(DbError::new(
                "config_invalid",
                "v4 store and namespace paths must be absolute",
            ));
        }
        if let Some(link) = link::enabled(&config) {
            link::local_paths(link, &socket_path, &db)?;
        }
        if matches!(startup, StartupStore::PreviouslyBound(_)) {
            crate::store::db::require_bound_path(&db)?;
        }
        super::socket::private_parent(&db)?;
        let socket = BoundSocket::bind(&socket_path).await?;
        let namespace = socket_path
            .to_str()
            .ok_or_else(|| DbError::new("config_invalid", "namespace must be UTF-8"))?
            .to_owned();
        let (writer, writer_task, identity) =
            Writer::start_scoped(&db, startup, namespace, config.retrieval.embedding.into())
                .await?;
        let options = ServiceOptions {
            socket: socket_path,
            db,
            config,
            identity,
        };
        let (stop, _) = watch::channel(false);
        let service = Arc::new(Service {
            engine: Engine::new(writer, backend.clone(), options.config.header.clone())
                .with_peer_label(
                    link::enabled(&options.config).map(|link| link.peer_name().to_owned()),
                ),
            model: ModelExecutor::new(options.config.retrieval.clone()),
            options,
            backend,
            ingress,
            stop,
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            backup_gate: Arc::new(Semaphore::new(1)),
            link: None,
        });
        Ok(Self {
            socket,
            service,
            writer_task,
            #[cfg(target_os = "macos")]
            authority: None,
        })
    }

    pub async fn run(self) -> Result<(), DbError> {
        self.run_until(std::future::pending()).await
    }

    pub async fn run_until(self, stop: impl Future<Output = ()>) -> Result<(), DbError> {
        // One bounded IO task set owns connections. SQLx and the single model
        // call have separate workers; readers need not migrate between threads.
        tokio::task::LocalSet::new()
            .run_until(self.run_local(stop))
            .await
    }

    async fn run_local(self, external_stop: impl Future<Output = ()>) -> Result<(), DbError> {
        tokio::pin!(external_stop);
        let Self {
            socket,
            service,
            writer_task,
            #[cfg(target_os = "macos")]
            authority,
        } = self;
        let mut stop = service.stop.subscribe();
        let permits = service.connections.clone();
        let mut observation = tokio::task::spawn_local({
            let ingress = service.ingress.clone();
            let stop = service.stop.subscribe();
            async move { ingress.observe_until(stop).await }
        });
        let mut connections = JoinSet::new();
        let mut indexing = JoinSet::new();
        let mut maintenance = service.link.as_ref().map(|link| {
            let runtime = link.clone();
            let writer = service.engine.writer.clone();
            let stop = service.stop.subscribe();
            tokio::task::spawn_local(async move { runtime.maintain(writer, stop).await })
        });
        #[cfg(target_os = "macos")]
        let mut authority = authority
            .map(|(registry, inbox)| {
                darwin::Authority::start(&service.options, registry, inbox, permits.clone())
            })
            .transpose()?;
        #[cfg(target_os = "macos")]
        let mut native_reader_failed = false;
        if service.model.status().provider != "off" {
            let service = service.clone();
            let mut stopped = service.stop.subscribe();
            indexing.spawn_local(async move {
                let mut interval=tokio::time::interval(std::time::Duration::from_millis(250));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        biased;
                        _=stopped.changed()=>break,
                        _=interval.tick()=> { let _=service.model.index_once(&service.engine.writer).await; }
                    }
                }
            });
        }
        loop {
            tokio::select! {
                biased;
                _=stop.changed()=>break,
                _=&mut external_stop=>break,
                Some(_)=connections.join_next(),if !connections.is_empty()=>{},
                native=async {
                    #[cfg(target_os = "macos")]
                    if let Some(reader) = authority.as_mut() {
                        return reader.next().await;
                    }
                    std::future::pending().await
                } => {
                    #[cfg(target_os = "macos")]
                    {
                        let Some((call, permit)) = native else {
                            native_reader_failed = true;
                            break;
                        };
                        let service = service.clone();
                        connections.spawn_local(async move {
                            let _permit = permit;
                            service.mach_connection(call).await;
                        });
                    }
                    #[cfg(not(target_os = "macos"))]
                    let () = native;
                }
                incoming=async {
                    if let Some(link) = &service.link {
                        return link.accept().await;
                    }
                    std::future::pending().await
                } => {
                    let Ok((stream,_)) = incoming else {
                        tracing::error!("v4 Rex carrier accept failed");
                        break;
                    };
                    let Ok(permit) = permits.clone().try_acquire_owned() else {
                        // Unchecked carrier streams get zero protocol bytes.
                        continue;
                    };
                    let Some(link) = service.link.clone() else { continue };
                    let service = service.clone();
                    connections.spawn_local(async move {
                        let _permit = permit;
                        let mut stop = service.stop.subscribe();
                        if *stop.borrow() { return }
                        tokio::select! {
                            biased;
                            _=stop.changed()=>{},
                            _=async {
                                let deadline = RexAdapter::deadline();
                                if !matches!(timeout_at(deadline,service.engine.writer.ready()).await,Ok(Ok(()))) {
                                    return;
                                }
                                let observation = link.observe_presentation();
                                let Ok((context,socket)) = link.ingress(stream,deadline).await else { return };
                                let _ = service.engine.serve_peer_observed(
                                    socket,context,Instant::now()+CALL_LIMIT,
                                    |announcement| link.publish_inbound(observation, announcement),
                                ).await;
                            }=>{},
                        }
                    });
                }
                accepted=socket.listener.accept()=> {
                    let (mut stream,_)=match accepted {Ok(value)=>value,Err(error)=>{service.stop.send_replace(true);tracing::error!(%error,"v4 accept failed");break}};
                    let service=service.clone();
                    let permit=match permits.clone().try_acquire_owned() {
                        Ok(permit)=>permit,
                        Err(_)=>{
                            let data=read_failure("zynk protocol",Failure::from(DbError::new("overloaded","v4 connection limit reached; nothing was dispatched")));
                            tokio::select! {
                                biased;
                                _=stop.changed()=>break,
                                _=&mut external_stop=>break,
                                _=tokio::time::timeout(TARGET_SLOT_LIMIT,service.respond(&mut stream,data))=>{},
                            }
                            continue;
                        }
                    };
                    let peer = crate::authority::UnixCaller::capture(&stream);
                    connections.spawn_local(async move {
                        let _permit=permit;
                        let _=service.connection(stream, peer).await;
                    });
                }
            }
        }
        service.stop.send_replace(true);
        #[cfg(target_os = "macos")]
        if let Some(reader) = authority.as_mut() {
            reader.stop_admission();
        }
        indexing.abort_all();
        while indexing.join_next().await.is_some() {}
        let deadline = Instant::now() + TARGET_SLOT_LIMIT;
        service.engine.shutdown().await?;
        if timeout_at(deadline, &mut observation).await.is_err() {
            observation.abort();
            let _ = observation.await;
        }
        while !connections.is_empty() {
            if timeout_at(deadline, connections.join_next()).await.is_err() {
                connections.abort_all();
                break;
            }
        }
        while connections.join_next().await.is_some() {}
        let writer_budget = deadline.saturating_duration_since(Instant::now());
        let link = service.link.clone();
        let maintenance_stopped = if let Some(mut worker) = maintenance.take() {
            // A partially started holder still owns cleanup. Allow one bounded
            // read/creation and its own cleanup to publish custody before join.
            let lifecycle_deadline = RexAdapter::deadline() + std::time::Duration::from_secs(5);
            if timeout_at(lifecycle_deadline, &mut worker).await.is_err() {
                worker.abort();
                let _ = worker.await;
                false
            } else {
                true
            }
        } else {
            true
        };
        drop(service);
        // The link owns the adapter's pin writer as well as its listening socket.
        // Finish bounded carrier cleanup and drop that owner before joining SQL.
        let link_result = if let Some(link) = link {
            link.close(RexAdapter::deadline())
                .await
                .map_err(|error| DbError::new("backend_host_unreachable", error.message))
        } else {
            Ok(())
        };
        let result = writer_task.join_until(Instant::now() + writer_budget).await;
        #[cfg(target_os = "macos")]
        {
            if let Some(mut reader) = authority {
                reader.close()?;
            }
            if native_reader_failed {
                return Err(DbError::new(
                    "daemon_unavailable",
                    "Mach authority receive worker stopped",
                ));
            }
        }
        drop(socket);
        result.and(link_result).and(if maintenance_stopped {
            Ok(())
        } else {
            Err(DbError::new(
                "backend_host_unreachable",
                "Rex carrier setup did not finish before shutdown",
            ))
        })
    }
}

/// CLI entry points call this in foreground and exit after it returns.
/// shutdown_timeout never waits indefinitely for an opt-in model's native call.
pub fn run_foreground<A: LocalBackend, I: LocalIngress>(
    options: ServiceOptions,
    backend: Arc<A>,
    ingress: Arc<I>,
) -> Result<(), DbError> {
    run_open_daemon(Daemon::open(options, backend, ingress))
}

pub(crate) fn run_rex_foreground(
    socket: PathBuf,
    db: PathBuf,
    config: Config,
    state: PathBuf,
) -> Result<(), DbError> {
    run_open_daemon(async {
        let backend = Arc::new(RexAdapter::new());
        let ingress = Arc::new(RexIngress::new(backend.as_ref().clone()));
        let mut daemon = match backend.startup().await {
            Ok(live) => {
                let identity = StoreIdentity {
                    backend_host_id: live.record.epoch.host_id,
                    zynk_instance_id: config.instance.clone(),
                };
                Daemon::open(
                    ServiceOptions {
                        socket,
                        db,
                        config,
                        identity,
                    },
                    backend.clone(),
                    ingress,
                )
                .await?
            }
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "backend_unavailable" | "backend_unsupported"
                ) =>
            {
                if let Err(db_error) = crate::store::db::require_bound_path(&db) {
                    return Err(if db_error.code == "backend_unavailable" {
                        let code = if error.code == "backend_unsupported" {
                            "backend_unsupported"
                        } else {
                            "backend_unavailable"
                        };
                        DbError::new(
                            code,
                            format!("{}; no previously bound v4 store to open", error.message),
                        )
                    } else {
                        db_error
                    });
                }
                Daemon::open_previously_bound(socket, db, config, backend.clone(), ingress).await?
            }
            Err(error) => {
                let code = match error.code.as_str() {
                    "overloaded" => "overloaded",
                    "backend_unsupported" => "backend_unsupported",
                    _ => "backend_unavailable",
                };
                return Err(DbError::new(code, error.message));
            }
        };
        backend
            .bind_host(daemon.service.options.identity.backend_host_id.clone())
            .map_err(|error| DbError::new("backend_unavailable", error.message))?;
        daemon
            .service
            .ingress
            .attach_writer(daemon.service.engine.writer.clone())?;
        daemon.attach_rex_link_at(backend, &state).await?;
        #[cfg(target_os = "macos")]
        let daemon = {
            let mut daemon = daemon;
            daemon.authority = Some(
                crate::authority::darwin::Registration::start(&daemon.service.options.socket)
                    .map_err(|error| {
                        DbError::new(
                            "daemon_unavailable",
                            format!("Mach authority registrar: {error}"),
                        )
                    })?,
            );
            daemon
        };
        Ok(daemon)
    })
}

pub(crate) fn runtime() -> Result<tokio::runtime::Runtime, DbError> {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(crate::adapters::rex::BLOCKING_THREADS)
        .enable_all()
        .build()
        .map_err(|error| DbError::new("daemon_unavailable", error.to_string()))
}

fn run_open_daemon<A: LocalBackend, I: LocalIngress>(
    open: impl Future<Output = Result<Daemon<A, I>, DbError>>,
) -> Result<(), DbError> {
    let runtime = runtime()?;
    let result = runtime.block_on(async {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .map_err(|error| DbError::new("daemon_unavailable", error.to_string()))?;
        open.await?
            .run_until(async move {
                tokio::select! { _=tokio::signal::ctrl_c()=>{},_=terminate.recv()=>{} }
            })
            .await
    });
    runtime.shutdown_timeout(TARGET_SLOT_LIMIT);
    result
}

impl<A: LocalBackend, I: LocalIngress> Service<A, I> {
    fn response_bytes(&self, data: serde_json::Value) -> Result<Vec<u8>, FrameError> {
        let mut response = Response::for_exchange(
            &self.options.config.instance,
            &self.options.socket.to_string_lossy(),
            data,
        );
        match encode_json(&response, MAX_REPLY_BYTES) {
            Err(FrameError::TooLarge { .. }) => {
                if clear_history_labels(&mut response.data) {
                    match encode_json(&response, MAX_REPLY_BYTES) {
                        Err(FrameError::TooLarge { .. }) => {}
                        fits => return fits,
                    }
                }
                response.data = oversized_response(&response.data);
                encode_json(&response, MAX_REPLY_BYTES)
            }
            result => result,
        }
    }

    async fn respond(
        &self,
        stream: &mut UnixStream,
        data: serde_json::Value,
    ) -> Result<(), FrameError> {
        let bytes = self.response_bytes(data)?;
        write_frame_async(stream, &bytes, MAX_REPLY_BYTES).await
    }

    fn mismatch() -> Failure {
        DbError::new(
            "protocol_mismatch",
            "wrong protocol, instance, namespace or missing v4 handshake; no method was dispatched",
        )
        .into()
    }

    fn decode(&self, bytes: &[u8]) -> Result<Request, serde_json::Value> {
        match serde_json::from_slice::<Envelope>(bytes) {
            Ok(header)
                if header.protocol == PROTOCOL
                    && header.major.as_u64() == Some(u64::from(MAJOR))
                    && header.instance == self.options.config.instance
                    && header.namespace == self.options.socket.to_string_lossy() => {}
            Ok(_) => {
                // Known method formatting does not change the scope refusal.
                return Err(match serde_json::from_slice::<Request>(bytes) {
                    Ok(request) => failure(&request.method, Self::mismatch()),
                    Err(_) => read_failure("zynk protocol", Self::mismatch()),
                });
            }
            Err(error) => {
                return Err(read_failure(
                    "zynk protocol",
                    DbError::new("invalid_request", error.to_string()).into(),
                ))
            }
        }
        serde_json::from_slice::<Request>(bytes).map_err(|error| {
            read_failure(
                "zynk protocol",
                DbError::new("invalid_request", error.to_string()).into(),
            )
        })
    }

    #[cfg(target_os = "macos")]
    async fn mach_connection(&self, mut call: crate::authority::darwin::MachCall) {
        let deadline = Instant::now() + CALL_LIMIT;
        let data = match self.decode(call.bytes()) {
            Err(data) => data,
            Ok(request) if !request.method.caller_bound() => {
                failure(&request.method, Self::mismatch())
            }
            Ok(request) if *self.stop.borrow() => failure(
                &request.method,
                DbError::new(
                    "shutting_down",
                    "daemon stopped Mach admission before dispatch",
                )
                .into(),
            ),
            Ok(request) => {
                self.dispatch(&request.method, Ingress::Mach(&mut call), deadline)
                    .await
            }
        };
        if let Ok(bytes) = self.response_bytes(data) {
            darwin::reply(
                call,
                &bytes,
                deadline.saturating_duration_since(Instant::now()),
            );
        }
    }

    async fn respond_admitted(
        &self,
        stream: &mut UnixStream,
        data: serde_json::Value,
        stop: &mut watch::Receiver<bool>,
        deadline: Instant,
    ) -> Result<(), FrameError> {
        // An admitted waiter has a definite no-input shutdown result. Give
        // that reply its bounded drain instead of turning it into EOF/unknown.
        if data["error"]["code"] == "shutting_down"
            && data["error"]["context"]["effect"] == "not_submitted"
        {
            return timeout_at(
                deadline.min(Instant::now() + TARGET_SLOT_LIMIT),
                self.respond(stream, data),
            )
            .await
            .map_err(|_| FrameError::Io(std::io::Error::from(std::io::ErrorKind::TimedOut)))?;
        }
        tokio::select! {
            biased;
            _=stop.wait_for(|stopped| *stopped) => Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into()),
            result=timeout_at(deadline, self.respond(stream, data)) => {
                result.map_err(|_| FrameError::Io(std::io::Error::from(std::io::ErrorKind::TimedOut)))?
            }
        }
    }

    async fn connection(
        &self,
        mut stream: UnixStream,
        peer: crate::authority::UnixCaller,
    ) -> Result<(), FrameError> {
        let mut handshake = false;
        let mut stop = self.stop.subscribe();
        loop {
            let deadline = Instant::now() + CALL_LIMIT;
            let mut frame = FrameReader::new(MAX_REQUEST_BYTES);
            let read = tokio::select! {
                biased;
                result=timeout_at(deadline,frame.receive(&mut stream))=>Some(result),
                _=stop.wait_for(|stopped| *stopped)=>None,
            };
            let bytes = match read {
                Some(result) => match result {
                    Ok(Ok(bytes)) => bytes,
                    Ok(Err(FrameError::Io(error)))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        return Ok(())
                    }
                    result => {
                        let code = if matches!(result, Ok(Err(FrameError::TooLarge { .. }))) {
                            "request_too_large"
                        } else {
                            "protocol_mismatch"
                        };
                        self.respond_admitted(&mut stream,read_failure("zynk protocol",DbError::new(code,"invalid, oversized or expired v4 frame; no method was dispatched").into()), &mut stop, deadline).await?;
                        return Ok(());
                    }
                },
                None => {
                    // Bytes may be queued before the reactor observes them.
                    // Resume the same cursor with one nonblocking drain.
                    let mut socket =
                        std::os::unix::net::UnixStream::from(stream.as_fd().try_clone_to_owned()?);
                    socket.set_nonblocking(true)?;
                    match frame.buffered(&mut socket) {
                        Ok(bytes) => bytes,
                        Err(_) => return Ok(()),
                    }
                }
            };
            let request = match self.decode(&bytes) {
                Ok(request) => request,
                Err(data) => {
                    self.respond_admitted(&mut stream, data, &mut stop, deadline)
                        .await?;
                    return Ok(());
                }
            };
            let method = &request.method;
            if !handshake && !matches!(method, Method::Hello) {
                self.respond_admitted(
                    &mut stream,
                    failure(method, Self::mismatch()),
                    &mut stop,
                    deadline,
                )
                .await?;
                return Ok(());
            }
            if *stop.borrow() {
                let _ = tokio::time::timeout(TARGET_SLOT_LIMIT, async {
                    let mut reason = Failure::from(DbError::new(
                        "shutting_down",
                        "daemon stopped admission before dispatch",
                    ));
                    if let Method::Submit(params) = method {
                        // No new dispatch took place, but a reused key could
                        // still name an earlier attempt. Do not prove that
                        // attempt or disclose its IDs on the shutdown path.
                        if let Some(id) = params
                            .request_id
                            .as_deref()
                            .and_then(|id| RequestId::parse(id).ok())
                        {
                            if !id.belongs_to(self.engine.writer.epoch())
                                || !matches!(
                                    self.engine.writer.recorded_request(id).await,
                                    Ok(None)
                                )
                            {
                                reason = reason.uncertain();
                            }
                        }
                    }
                    self.respond(&mut stream, failure(method, reason)).await
                })
                .await;
                return Ok(());
            }
            if matches!(method, Method::Hello) {
                handshake = true;
            }
            let call_deadline = if matches!(method, Method::Backup) {
                Instant::now() + BACKUP_CALL_LIMIT
            } else {
                deadline
            };
            let data = self
                .dispatch(method, Ingress::Unix(&peer), call_deadline)
                .await;
            self.respond_admitted(&mut stream, data, &mut stop, call_deadline)
                .await?;
            if matches!(method, Method::Stop) {
                self.stop.send_replace(true);
                return Ok(());
            }
        }
    }

    async fn dispatch(
        &self,
        method: &Method,
        origin: Ingress<'_>,
        deadline: Instant,
    ) -> serde_json::Value {
        match timeout_at(deadline, self.handle(method, origin, deadline)).await {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => failure(method, error),
            Err(_) => failure(
                method,
                DbError::new(
                    if matches!(method, Method::Submit(_)) {
                        "delivery_unknown"
                    } else {
                        "deadline_exceeded"
                    },
                    "v4 request deadline elapsed; never automatically resend input",
                )
                .into(),
            ),
        }
    }

    async fn authenticated(
        &self,
        origin: Ingress<'_>,
        method: &Method,
    ) -> Result<crate::authority::VerifiedSender, SendError> {
        match origin {
            Ingress::Unix(peer) => self.ingress.caller(peer, method).await,
            #[cfg(target_os = "macos")]
            Ingress::Mach(call) => self.ingress.mach_caller(call, method).await,
        }
    }

    async fn label_history(
        &self,
        messages: &mut [crate::store::history::ThreadMessage],
        human: bool,
        deadline: Instant,
    ) {
        let host = &self.options.identity.backend_host_id;
        let mut has_local = false;
        let mut has_remote = false;
        for target in messages
            .iter_mut()
            .flat_map(crate::store::history::ThreadMessage::targets_mut)
        {
            if &target.host == host {
                target.address.clone_from(&target.block);
                has_local = true;
            } else {
                has_remote = true;
            }
        }
        let now = Instant::now();
        let labels = if (has_local || human)
            && deadline.saturating_duration_since(now) > HISTORY_RESPONSE_RESERVE
        {
            let cutoff = (deadline - HISTORY_RESPONSE_RESERVE).min(now + HISTORY_LABEL_LIMIT);
            timeout_at(cutoff, self.backend.history_pane_labels(human, cutoff))
                .await
                .ok()
                .flatten()
                .filter(|_| Instant::now() < cutoff)
        } else {
            None
        };
        let literal_labels: std::collections::HashSet<&str> = if human {
            labels
                .iter()
                .flat_map(|labels| labels.shadows.iter())
                .map(String::as_str)
                .collect()
        } else {
            labels
                .iter()
                .flat_map(|labels| labels.by_block.values())
                .map(String::as_str)
                .collect()
        };
        if let Some(labels) = &labels {
            let peer = (!human)
                .then(|| self.link.as_ref().and_then(|link| link.display_peer()))
                .flatten();
            for target in messages
                .iter_mut()
                .flat_map(crate::store::history::ThreadMessage::targets_mut)
            {
                if &target.host == host {
                    target.label = labels.by_block.get(&target.block).cloned();
                } else if let Some((peer_host, name)) = &peer {
                    if &target.host == peer_host {
                        let name = crate::core::header::uncontested_reply_name(
                            name,
                            &target.block,
                            |address| !literal_labels.contains(address),
                        );
                        target.address = crate::core::header::remote_reply_address(
                            &target.host,
                            &target.block,
                            name,
                        );
                    }
                }
            }
        }
        if human && has_remote {
            self.present_history_peer(messages, &literal_labels);
            if let Some(link) = &self.link {
                link.demand_presentation();
            }
        }
    }

    async fn handle(
        &self,
        method: &Method,
        origin: Ingress<'_>,
        deadline: Instant,
    ) -> Result<serde_json::Value, Failure> {
        let namespace = self.options.socket.to_string_lossy();
        let query_error = match method {
            Method::Query {
                text,
                filters,
                mode,
            } if !text.trim().is_empty() => filters.validation_error(*mode),
            _ => None,
        };
        if let Some(error) = query_error {
            return Ok(serde_json::to_value(error.into_response()).map_err(json_error)?);
        }
        if !matches!(
            method,
            Method::Hello
                | Method::Status
                | Method::DbStatus
                | Method::Stop
                | Method::Adopt
                | Method::Backup
                | Method::Submit(_)
        ) {
            self.engine.writer.ready().await?;
        }
        match method {
            Method::Hello => Ok(serde_json::json!({"result":"ok","command":method.command()})),
            Method::IssueId => {
                let epoch = self.engine.writer.epoch();
                let id = epoch
                    .issue()
                    .map_err(|error| DbError::new("random_unavailable", error))?;
                Ok(
                    serde_json::json!({"result":"ok","command":method.command(),"type":"zynk_request_id_result","request_id":id.as_str(),"request_epoch":epoch.hex(),"next":"use this ID once; a daemon restart makes an absent ID unknown"}),
                )
            }
            Method::Status => {
                let db = self.engine.writer.status().await?;
                let store_ready = db["ready"] == true;
                let adapter = match self.backend.health().await {
                    Ok(value) => value,
                    Err(error) => {
                        let mut health = serde_json::json!({"available":false,"code":error.code,"message":error.message});
                        if let Some(state) = error
                            .context
                            .as_ref()
                            .and_then(|ctx| ctx.get("rex_capabilities"))
                        {
                            health["capabilities"] = state.clone();
                        }
                        health
                    }
                };
                let ready = store_ready && adapter["available"] != false;
                let next = if !store_ready {
                    db["next"].as_str().unwrap_or("store unavailable")
                } else if ready {
                    "submitted means backend input acceptance, not receipt or comprehension"
                } else {
                    "explicit local history remains available; inspect the Rex adapter before sending"
                };
                let mut status = serde_json::json!({"result":if ready {"ok"}else{"failed"},"command":method.command(),"running":true,"ready":ready,"instance":self.options.config.instance,"socket_namespace":namespace,"db_path":self.options.db,"next":next,"db":db,"request_epoch":self.engine.writer.epoch().hex(),"adapter":adapter,"model":self.model.status()});
                if store_ready {
                    if let Some(link) = &self.link {
                        status["rex_links"] = serde_json::json!([link.status().await]);
                    }
                }
                if !store_ready {
                    status["code"] = "store_unavailable".into();
                } else if !ready {
                    status["code"] = status["adapter"]["code"]
                        .as_str()
                        .unwrap_or("backend_unavailable")
                        .into();
                    status["message"] = status["adapter"]["message"].clone();
                }
                Ok(status)
            }
            Method::DbStatus => Ok(
                serde_json::json!({"result":"ok","command":method.command(),"path":self.options.db,"db":self.engine.writer.status().await?,"next":"v4 store only; no v3 discovery or content import"}),
            ),
            Method::Stop => Ok(
                serde_json::json!({"result":"ok","command":method.command(),"next":"v4 daemon stopping; backend terminals and v3 remain untouched"}),
            ),
            Method::Backfill => Ok(
                serde_json::json!({"result":"ok","command":method.command(),"counts":self.engine.writer.backfill_embeddings().await?,"next":"one bounded batch queued; run explicitly again for additional history"}),
            ),
            Method::Who => {
                let topology = self.backend.topology().await?;
                Ok(
                    serde_json::json!({"result":"ok","command":method.command(),"type":"zynk_who_result","socket_namespace":namespace,"participants":topology.participants,"unavailable":topology.unavailable,"next":"qualified endpoints belong only to this runtime"}),
                )
            }
            Method::WhoView { linked, human } => Ok(self
                .present_roster(&namespace, *linked, *human, deadline)
                .await?),
            Method::Whoami | Method::WhoamiView => {
                let source = self.authenticated(origin, method).await?;
                source.validate_policy()?;
                let mut value = serde_json::to_value(source.party()).map_err(json_error)?;
                value["result"] = "ok".into();
                value["command"] = method.command().into();
                value["type"] = "zynk_whoami_result".into();
                value["socket_namespace"] = namespace.as_ref().into();
                value["next"] =
                    "identity is the native pane and live Rex program_status kind".into();
                if matches!(method, Method::WhoamiView) {
                    let hint = source.presentation();
                    value["selector"] = hint
                        .and_then(|pane| pane.suffix.as_deref())
                        .or_else(|| source.party().pane.as_deref())
                        .into();
                    value["label"] = hint.and_then(|pane| pane.label.as_deref()).into();
                    value["instance"] = self.options.config.instance.clone().into();
                }
                Ok(value)
            }
            Method::Submit(params) => self.submit(params, method, origin, deadline).await,
            Method::Reconcile { request_id, .. } => {
                let request_id = RequestId::parse(request_id)
                    .map_err(|error| DbError::new("invalid_request_id", error))?;
                let source = self.authenticated(origin, method).await?;
                Ok(self.engine.reconcile(source, request_id).await?)
            }
            Method::Thread { selector } | Method::ThreadView { selector } => {
                let mut reader = crate::store::db::open_query_readonly_at(&self.options.db).await?;
                let mut response =
                    crate::store::history::thread(&mut reader, &namespace, selector).await?;
                reader.close().await?;
                if let Some(messages) = &mut response.messages {
                    self.label_history(
                        messages,
                        matches!(method, Method::ThreadView { .. }),
                        deadline,
                    )
                    .await;
                }
                Ok(serde_json::to_value(response).map_err(json_error)?)
            }
            Method::Inbox { agent, limit } | Method::InboxView { agent, limit } => {
                let caller = if agent.is_none() {
                    Some(self.authenticated(origin, method).await?)
                } else {
                    None
                };
                let mut reader = crate::store::db::open_query_readonly_at(&self.options.db).await?;
                let mut response = crate::store::history::inbox(
                    &mut reader,
                    &namespace,
                    agent.as_deref(),
                    caller.as_ref(),
                    *limit,
                )
                .await?;
                reader.close().await?;
                if let Some(messages) = &mut response.messages {
                    self.label_history(
                        messages,
                        matches!(method, Method::InboxView { .. }),
                        deadline,
                    )
                    .await;
                }
                Ok(serde_json::to_value(response).map_err(json_error)?)
            }
            Method::Trace { trace_id } => {
                let mut reader = crate::store::db::open_query_readonly_at(&self.options.db).await?;
                let response =
                    crate::store::history::trace(&mut reader, &namespace, trace_id).await?;
                reader.close().await?;
                Ok(serde_json::to_value(response).map_err(json_error)?)
            }
            Method::Query {
                text,
                filters,
                mode,
            } => {
                let vector = if self.options.config.retrieval.embedding
                    != crate::core::embedding::EmbeddingProvider::Off
                    && filters.uses_vector(*mode)
                {
                    self.model
                        .compute(vec![text.clone()])
                        .await
                        .ok()
                        .and_then(|vectors| vectors.into_iter().next())
                } else {
                    None
                };
                let mut reader = crate::store::db::open_query_readonly_at(&self.options.db).await?;
                let response = crate::store::retrieval::query(
                    &mut reader,
                    text,
                    *filters.clone(),
                    *mode,
                    self.options.config.retrieval.embedding,
                    vector.as_deref(),
                )
                .await;
                reader.close().await?;
                Ok(serde_json::to_value(response).map_err(json_error)?)
            }
            Method::Backup => {
                if let Err(error) = self.engine.writer.ready().await {
                    if error.code == "store_unavailable" {
                        let status = self.engine.writer.status().await.ok();
                        if status.as_ref().is_some_and(|s| s["state"] == "foreign") {
                            return Err(DbError::new(
                                "store_unavailable",
                                format!(
                                    "cannot back up foreign store at {}; zynk db backup snapshots only a native v4 store; archive the foreign bundle first or run zynk db adopt to move it aside and start an empty store",
                                    crate::store::db::printable_path(&self.options.db)
                                ),
                            )
                            .into());
                        }
                    }
                    return Err(error.into());
                }
                let permit = self.backup_gate.clone().try_acquire_owned().map_err(|_| {
                    DbError::new(
                        "backup_in_progress",
                        "another zynk db backup is already running; wait for it to finish",
                    )
                })?;
                let outcome =
                    crate::store::backup::backup_native_store(self.options.db.clone(), permit)
                        .await?;
                let mut value = serde_json::to_value(outcome).map_err(json_error)?;
                value["result"] = "ok".into();
                value["command"] = method.command().into();
                value["next"] = "online v4 snapshot verified with PRAGMA quick_check".into();
                Ok(value)
            }
            Method::Adopt => {
                let mut outcome = self.engine.writer.relocate().await?;
                outcome["command"] = method.command().into();
                Ok(outcome)
            }
        }
    }

    async fn submit(
        &self,
        params: &SubmitParams,
        method: &Method,
        mut origin: Ingress<'_>,
        deadline: Instant,
    ) -> Result<serde_json::Value, Failure> {
        let id = RequestId::parse(params.request_id.as_deref().unwrap_or(""))
            .map_err(|message| DbError::new("invalid_request_id", message))?;
        // Lookup before consulting the backend, but release no recorded data
        // without the same live source proof used for explicit reconciliation.
        let recorded = self
            .engine
            .writer
            .recorded_request(id.clone())
            .await
            .map_err(|e| {
                if e.code == "store_unavailable" {
                    e.into()
                } else {
                    Failure::from(e).uncertain()
                }
            })?;
        let current_epoch = id.belongs_to(self.engine.writer.epoch());
        let address = addressing::parse(&params.target, &self.options.identity.backend_host_id);
        let remote = matches!(address, Ok(Address::Remote { .. }));
        let input = Submission {
            command: params.command,
            request_id: id.clone(),
            body: params.body.clone(),
            message_type: params.message_type.clone(),
            trace: params.trace.clone(),
            force: params.force,
            retry_only: false,
        };
        if remote
            && recorded
                .as_ref()
                .is_some_and(RecordedRequest::is_offline_refusal)
        {
            if let Some(account) = origin.refusal_account() {
                return Ok(self
                    .engine
                    .writer
                    .refuse_offline_origin(account, params.target.clone(), input)
                    .await?);
            }
        }
        let proof_started = Instant::now();
        let source: Result<_, SendError> = async {
            let source = self.authenticated(origin.reborrow(), method).await?;
            source.validate_policy()?;
            Ok(source)
        }
        .await;
        tracing::debug!(target:"zynk::rex_phase", request_id=id.as_str(), phase="source_proof", elapsed_us=proof_started.elapsed().as_micros() as u64, ok=source.is_ok(), "Rex send phase");
        let source = match source {
            Ok(source) => source,
            Err(error) => {
                if remote
                    && current_epoch
                    && recorded.is_none()
                    && error.code == "backend_unavailable"
                {
                    if let Some(account) = origin.refusal_account() {
                        return Ok(self
                            .engine
                            .writer
                            .refuse_offline_origin(account, params.target.clone(), input)
                            .await?);
                    }
                }
                let reason = Failure::from(error);
                return Err(if recorded.is_some() || !current_epoch {
                    reason.uncertain()
                } else {
                    reason
                });
            }
        };
        if recorded
            .as_ref()
            .is_some_and(|record| !record.is_from(&source))
        {
            return Err(Failure::from(request_conflict()).uncertain());
        }
        if recorded.is_none() && !current_epoch {
            return Err(DbError::new(
                "delivery_unknown",
                "the issued ID is from a different run; input is never replayed",
            )
            .into());
        }
        if let Some(record) = recorded
            .as_ref()
            .filter(|row| row.is_origin_intent() && !remote)
        {
            return Err(Failure::from(request_conflict()).with_record(record));
        }

        let address = match address {
            Ok(address) => address,
            Err(invalid) => {
                let fail = match self.backend.literal_addresses(&params.target).await {
                    Ok(locals) => match addressing::reject_literal_collision(&locals) {
                        Ok(()) => Failure::from(invalid),
                        Err(collision) => {
                            let mut failure = Failure::from(collision);
                            failure.target_resolution = TargetResolution::Ambiguous;
                            failure
                        }
                    },
                    Err(error) => Failure::from(error),
                };
                return Err(if recorded.is_some() {
                    fail.uncertain()
                } else {
                    fail
                });
            }
        };
        if let Address::Remote {
            qualifier,
            selector,
        } = address
        {
            return self
                .submit_remote(source, input, &params.target, qualifier, selector, deadline)
                .await
                .map_err(|error| {
                    if recorded.is_some() {
                        error.uncertain()
                    } else {
                        error
                    }
                });
        }
        let result: Result<_, Failure> = async {
            if params.body.is_empty() {
                return Err(DbError::new("invalid_params", "a message body is required").into());
            }
            if let Some(crate::core::message::TraceSpec::Explicit(trace)) = &params.trace {
                crate::core::message::validate_trace_id(trace)
                    .map_err(|(code, message)| DbError::new(code, message))?;
            }
            if let Some(record) = recorded.as_ref().filter(|record| record.unresolved) {
                return replay_unresolved(&input, &source, &params.target, record);
            }
            let target = match self.backend.resolve(&params.target).await {
                Ok(target) => target,
                Err(error) => {
                    let resolution = match error.code.as_str() {
                        "target_not_found" => TargetResolution::NotFound,
                        "target_ambiguous" => TargetResolution::Ambiguous,
                        _ => TargetResolution::Unknown,
                    };
                    if recorded.is_none() && resolution != TargetResolution::Unknown {
                        if let Some(value) = self
                            .engine
                            .writer
                            .record_unresolved(UnresolvedAttempt {
                                source: source.clone(),
                                input: input.clone(),
                                selector: params.target.clone(),
                                resolution,
                                error: error.clone(),
                            })
                            .await?
                        {
                            return Ok(value);
                        }
                    }
                    let mut failure = Failure::from(error);
                    failure.target_resolution = resolution;
                    return Err(failure);
                }
            };
            let send = BoundSend {
                source: source.clone(),
                target,
                input: input.clone(),
            };
            if let Some(record) = &recorded {
                if record.fingerprint != send.fingerprint().map_err(json_error)? {
                    return Err(request_conflict().into());
                }
                return Ok(record.value.clone());
            }
            preview_submission_reply(&send.source, send.target.party(), id.as_str())?;
            Ok(self.engine.submit_with_deadline(send, deadline).await?)
        }
        .await;
        let Err(reason) = result else { return result };
        // Close the race with another admission of the same key while the
        // backend was resolving this call. The writer still compares keys
        // again before inserting even when this read found nothing.
        match self.engine.writer.recorded_request(id).await {
            Ok(Some(record)) if record.is_from(&source) && record.unresolved => {
                replay_unresolved(&input, &source, &params.target, &record)
            }
            Ok(Some(record)) if record.is_from(&source) => Err(reason.with_record(&record)),
            Ok(None) if recorded.is_none() => Err(reason),
            _ => match &recorded {
                Some(record) => Err(reason.with_record(record)),
                None => Err(reason.uncertain()),
            },
        }
    }

    async fn submit_remote(
        &self,
        source: crate::authority::VerifiedSender,
        input: Submission,
        raw: &str,
        qualifier: addressing::Qualifier<'_>,
        selector: &str,
        call_deadline: Instant,
    ) -> Result<serde_json::Value, Failure> {
        use crate::store::writer::{OriginAdmission, OriginDraft};
        let prepared = match self
            .engine
            .writer
            .prepare_origin(OriginDraft {
                source,
                input,
                selector: raw.into(),
            })
            .await?
        {
            OriginAdmission::New(owned) => owned,
            OriginAdmission::Existing(value) => return Ok(value),
        };
        let phase_started = Instant::now();
        let route = async {
            crate::bridge::wire::preview_submit(
                prepared.source(),
                prepared.input(),
                &self.options.identity.zynk_instance_id,
            )?;
            if matches!(
                qualifier,
                addressing::Qualifier::Name(_) | addressing::Qualifier::Peer
            ) {
                let local = self.backend.literal_addresses(raw).await?;
                addressing::check_literal_collision(
                    Address::Remote {
                        qualifier,
                        selector,
                    },
                    &local,
                )?;
            }
            let runtime = self.link.as_ref().ok_or_else(link::unregistered)?;
            let exchange = runtime
                .prepare_outbound(qualifier, selector.into(), call_deadline)
                .await?;
            preview_submission_reply(
                prepared.source(),
                exchange.destination().party(),
                prepared.input().request_id.as_str(),
            )?;
            Ok::<_, SendError>(exchange)
        }
        .await;
        tracing::debug!(target:"zynk::rex_phase", request_id=prepared.input().request_id.as_str(), phase="remote_preflight", elapsed_us=phase_started.elapsed().as_micros() as u64, ok=route.is_ok(), "Rex send phase");
        let exchange = match route {
            Ok(exchange) => exchange,
            Err(error) => {
                let resolution = match error.code.as_str() {
                    "target_not_found" => TargetResolution::NotFound,
                    "target_ambiguous" => TargetResolution::Ambiguous,
                    _ => TargetResolution::Unknown,
                };
                return Ok(prepared.refuse(resolution, error).await?);
            }
        };
        Ok(self
            .engine
            .submit_prepared_exchange_with_deadline(prepared, exchange, call_deadline)
            .await?)
    }
}

fn preview_submission_reply(
    source: &crate::authority::VerifiedSender,
    target: &Party,
    request_id: &str,
) -> Result<(), SendError> {
    #[derive(serde::Serialize)]
    struct Preview<'a> {
        from: &'a Party,
        to: &'a Party,
        identity: &'a serde_json::Value,
        request_id: &'a str,
    }
    encode_json(
        &Preview {
            from: source.party(),
            to: target,
            identity: source.identity(),
            request_id,
        },
        MAX_REPLY_BYTES / 2,
    )
    .map(|_| ())
    .map_err(|error| SendError {
        code: "reply_too_large".into(),
        message: format!("reply metadata exceeds its pre-effect budget: {error}"),
        context: None,
    })
}

fn replay_unresolved(
    input: &Submission,
    source: &crate::authority::VerifiedSender,
    selector: &str,
    record: &RecordedRequest,
) -> Result<serde_json::Value, Failure> {
    if input
        .unresolved_fingerprint(source, selector)
        .map_err(json_error)?
        != record.fingerprint
    {
        return Err(Failure::from(request_conflict()).with_record(record));
    }
    Ok(record.value.clone())
}

fn request_conflict() -> DbError {
    DbError::new(
        "request_conflict",
        "request ID is already bound to different immutable intent",
    )
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        DbError::from(error).into()
    }
}

fn clear_history_labels(data: &mut serde_json::Value) -> bool {
    if !matches!(data["command"].as_str(), Some("zynk thread" | "zynk inbox")) {
        return false;
    }
    let mut cleared = false;
    if let Some(messages) = data
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
    {
        for message in messages {
            for field in ["from_target", "to_target"] {
                if let Some(label) = message
                    .get_mut(field)
                    .and_then(|target| target.get_mut("label"))
                {
                    cleared |= !label.is_null();
                    *label = serde_json::Value::Null;
                }
            }
        }
    }
    cleared
}

fn json_error(error: serde_json::Error) -> DbError {
    DbError::new("json_encode_failed", error.to_string())
}
fn read_failure(command: &str, error: Failure) -> serde_json::Value {
    if error.code == "reply_too_large" {
        return read_limit(command);
    }
    serde_json::json!({"result":"failed","command":command,"code":error.code,"message":error.message,"context":error.context.unwrap_or_else(||serde_json::json!({})),"next":"inspect the explicit error; nothing is queued for later delivery"})
}
fn read_limit(command: &str) -> serde_json::Value {
    serde_json::json!({
        "result":"failed","command":command,"code":"reply_too_large",
        "message":"encoded reply exceeds the 8 MiB limit",
        "context":{"max_reply_bytes":MAX_REPLY_BYTES},
        "next":match command {
            "zynk inbox" | "zynk query" => "retry with a smaller --limit or narrower filters",
            "zynk thread" | "zynk trace" => "inspect the relevant message with a narrower inbox or query",
            _ => "narrow the requested result",
        },
    })
}
fn oversized_response(data: &serde_json::Value) -> serde_json::Value {
    let command = data["command"].as_str().unwrap_or("zynk protocol");
    if matches!(command, "zynk send" | "zynk reply") {
        let no_input =
            data["result"] == "failed" && data["error"]["context"]["effect"] == "not_submitted";
        let code = if no_input {
            data["error"]["code"]
                .as_str()
                .filter(|code| !code.is_empty() && code.len() <= 128)
                .unwrap_or("reply_too_large")
        } else {
            "delivery_unknown"
        };
        let mut value = serde_json::json!({"result":"failed","command":command,
            "error":{"code":code,"message":"delivery reply exceeds the 8 MiB limit",
                "context":{"effect":if no_input {"not_submitted"}else{"unknown"},"max_reply_bytes":MAX_REPLY_BYTES}},
            "from":{},"to":{},"target_resolution":"unknown",
            "next":if no_input {"resolve the refusal before making an explicit new attempt"}
                else {"reconcile the original request ID without retyping"}});
        if no_input
            && matches!(
                data["target_resolution"].as_str(),
                Some("resolved" | "not_found" | "ambiguous")
            )
        {
            value["target_resolution"] = data["target_resolution"].clone();
        }
        for field in ["request_id", "message_id", "attempt_id"] {
            if let Some(id) = data[field]
                .as_str()
                .filter(|id| id.len() <= 256 && !id.is_empty())
            {
                value[field] = id.into();
            }
        }
        return value;
    }
    read_limit(command)
}
fn failure(method: &Method, error: Failure) -> serde_json::Value {
    let (command, message_type, request_id) = match method {
        Method::Submit(params) => (
            params.command,
            params.message_type.clone(),
            params.request_id.clone(),
        ),
        Method::Reconcile {
            command,
            request_id,
        } => (*command, None, Some(request_id.clone())),
        _ => return read_failure(method.command(), error),
    };
    let unknown = error.code == "delivery_unknown" || matches!(method, Method::Reconcile { .. });
    let mut context = error.context.unwrap_or_else(|| serde_json::json!({}));
    if !context.is_object() {
        context = serde_json::json!({});
    }
    context["effect"] = error
        .effect
        .unwrap_or(if unknown { "unknown" } else { "not_submitted" })
        .into();
    let (message_id, attempt_id) = error
        .record_ids
        .map(|ids| (ids.message_id, Some(ids.attempt_id)))
        .unwrap_or_default();
    let mut outcome = SendOutcome::failed(
        command,
        message_id,
        Party::default(),
        Party::default(),
        error.target_resolution,
        message_type,
        SendError {
            code: error.code,
            message: error.message,
            context: Some(context),
        },
    );
    outcome.request_id = request_id;
    outcome.attempt_id = attempt_id;
    serde_json::to_value(outcome).unwrap_or_else(|_|serde_json::json!({"result":"failed","command":command.as_str(),"error":{"code":"delivery_unknown","message":"response serialization failed","context":{"effect":"unknown"}},"from":{},"to":{},"target_resolution":"unknown","next":"reconcile without retyping"}))
}

#[cfg(test)]
mod tests;
