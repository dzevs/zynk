use super::{embedding::ModelExecutor, socket::BoundSocket, Engine};
use crate::{
    adapters::LocalBackend,
    authority::LocalIngress,
    core::{
        config::Config,
        frame::{encode_json, read_frame_async, write_frame_async, FrameError},
        message::{new_message_id, Party, SendError, SendOutcome, TargetResolution},
        protocol::{Method, Request, Response, MAJOR, PROTOCOL},
        request_id::RequestId,
        submission::{BoundSend, Submission},
        MAX_REPLY_BYTES, MAX_REQUEST_BYTES, TARGET_SLOT_LIMIT,
    },
    store::{
        db::DbError,
        writer::{Writer, WriterTask},
        StoreIdentity,
    },
};
use sqlx::{Connection, Row};
use std::{future::Future, path::PathBuf, sync::Arc};
use tokio::{
    net::UnixStream,
    sync::{watch, Semaphore},
    task::JoinSet,
    time::{timeout_at, Instant},
};

const MAX_CONNECTIONS: usize = 32;
const CALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(35);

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
}

struct Service<A, I> {
    options: ServiceOptions,
    backend: Arc<A>,
    ingress: Arc<I>,
    engine: Engine<A>,
    model: ModelExecutor,
    stop: watch::Sender<bool>,
    connections: Arc<Semaphore>,
}

struct Failure {
    code: String,
    message: String,
    context: Option<serde_json::Value>,
}
impl From<DbError> for Failure {
    fn from(error: DbError) -> Self {
        Self {
            code: error.code.into(),
            message: error.message,
            context: None,
        }
    }
}
impl From<SendError> for Failure {
    fn from(error: SendError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            context: error.context,
        }
    }
}

impl<A: LocalBackend, I: LocalIngress> Daemon<A, I> {
    pub async fn open(
        options: ServiceOptions,
        backend: Arc<A>,
        ingress: Arc<I>,
    ) -> Result<Self, DbError> {
        options
            .config
            .assert_instance(Some(&options.identity.zynk_instance_id))
            .map_err(|error| DbError::new(error.code, error.message))?;
        if !options.db.is_absolute() || !options.socket.is_absolute() {
            return Err(DbError::new(
                "config_invalid",
                "v4 store and namespace paths must be absolute",
            ));
        }
        super::socket::private_parent(&options.db)?;
        let socket = BoundSocket::bind(&options.socket).await?;
        let namespace = options
            .socket
            .to_str()
            .ok_or_else(|| DbError::new("config_invalid", "namespace must be UTF-8"))?
            .to_owned();
        let (writer, writer_task) = Writer::start_with_model(
            &options.db,
            options.identity.clone(),
            namespace,
            options.config.retrieval.embedding.into(),
        )
        .await?;
        let (stop, _) = watch::channel(false);
        let service = Arc::new(Service {
            engine: Engine::new(writer, backend.clone(), options.config.header.clone()),
            model: ModelExecutor::new(options.config.retrieval.clone()),
            options,
            backend,
            ingress,
            stop,
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        });
        Ok(Self {
            socket,
            service,
            writer_task,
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
        } = self;
        let mut stop = service.stop.subscribe();
        let permits = service.connections.clone();
        let mut connections = JoinSet::new();
        let mut indexing = JoinSet::new();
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
                    connections.spawn_local(async move {
                        let _permit=permit;
                        let _=service.connection(stream).await;
                    });
                }
            }
        }
        service.stop.send_replace(true);
        indexing.abort_all();
        while indexing.join_next().await.is_some() {}
        let deadline = Instant::now() + TARGET_SLOT_LIMIT;
        service.engine.shutdown().await?;
        while !connections.is_empty() {
            if timeout_at(deadline, connections.join_next()).await.is_err() {
                connections.abort_all();
                break;
            }
        }
        while connections.join_next().await.is_some() {}
        drop(service);
        let result = writer_task.join_until(deadline).await;
        drop(socket);
        result
    }
}

/// CLI entry points call this in foreground and exit after it returns.
/// shutdown_timeout never waits indefinitely for an opt-in model's native call.
pub fn run_foreground<A: LocalBackend, I: LocalIngress>(
    options: ServiceOptions,
    backend: Arc<A>,
    ingress: Arc<I>,
) -> Result<(), DbError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .map_err(|error| DbError::new("daemon_unavailable", error.to_string()))?;
    let result = runtime.block_on(async {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .map_err(|error| DbError::new("daemon_unavailable", error.to_string()))?;
        Daemon::open(options, backend, ingress)
            .await?
            .run_until(async move {
                tokio::select! { _=tokio::signal::ctrl_c()=>{},_=terminate.recv()=>{} }
            })
            .await
    });
    runtime.shutdown_timeout(TARGET_SLOT_LIMIT);
    result
}

impl<A: LocalBackend, I: LocalIngress> Service<A, I> {
    async fn respond(
        &self,
        stream: &mut UnixStream,
        data: serde_json::Value,
    ) -> Result<(), FrameError> {
        let response = Response {
            protocol: PROTOCOL.into(),
            major: MAJOR,
            instance: self.options.config.instance.clone(),
            namespace: self.options.socket.to_string_lossy().into_owned(),
            data,
        };
        let bytes = encode_json(&response, MAX_REPLY_BYTES)?;
        write_frame_async(stream, &bytes, MAX_REPLY_BYTES).await
    }

    async fn connection(&self, mut stream: UnixStream) -> Result<(), FrameError> {
        let mut handshake = false;
        let mut stop = self.stop.subscribe();
        loop {
            let bytes = tokio::select! {
                biased;
                _=stop.changed()=>return Ok(()),
                result=tokio::time::timeout(CALL_LIMIT,read_frame_async(&mut stream,MAX_REQUEST_BYTES))=>match result {
                    Ok(Ok(bytes))=>bytes,
                    Ok(Err(FrameError::Io(error))) if matches!(error.kind(),std::io::ErrorKind::UnexpectedEof|std::io::ErrorKind::ConnectionReset)=>return Ok(()),
                    result=>{
                        let code=if matches!(result,Ok(Err(FrameError::TooLarge{..}))) {"request_too_large"} else {"protocol_mismatch"};
                        self.respond(&mut stream,read_failure("zynk protocol",DbError::new(code,"invalid, oversized or expired v4 frame; no method was dispatched").into())).await?;
                        return Ok(());
                    }
                }
            };
            let request: Request = match serde_json::from_slice(&bytes) {
                Ok(request) => request,
                Err(error) => {
                    self.respond(
                        &mut stream,
                        read_failure(
                            "zynk protocol",
                            DbError::new("invalid_request", error.to_string()).into(),
                        ),
                    )
                    .await?;
                    return Ok(());
                }
            };
            let method = &request.method;
            if request.protocol != PROTOCOL
                || request.major != MAJOR
                || request.instance != self.options.config.instance
                || request.namespace != self.options.socket.to_string_lossy()
                || (!handshake && !matches!(method, Method::Hello))
            {
                self.respond(&mut stream,failure(method,DbError::new("protocol_mismatch","wrong protocol, instance, namespace or missing v4 handshake; no method was dispatched").into())).await?;
                return Ok(());
            }
            if matches!(method, Method::Hello) {
                handshake = true;
            }
            let result = tokio::time::timeout(CALL_LIMIT, self.handle(method, &stream)).await;
            let data = match result {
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
            };
            self.respond(&mut stream, data).await?;
            if matches!(method, Method::Stop) {
                self.stop.send_replace(true);
                return Ok(());
            }
        }
    }

    async fn handle(
        &self,
        method: &Method,
        stream: &UnixStream,
    ) -> Result<serde_json::Value, Failure> {
        let namespace = self.options.socket.to_string_lossy();
        if !matches!(
            method,
            Method::Hello
                | Method::Status
                | Method::DbStatus
                | Method::Stop
                | Method::Adopt
                | Method::Backup
                | Method::Import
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
                    serde_json::json!({"result":"ok","command":method.command(),"request_id":id.as_str(),"request_epoch":epoch.hex(),"next":"use this ID once; a daemon restart makes an absent ID unknown"}),
                )
            }
            Method::Status => {
                let db = self.engine.writer.status().await?;
                let ready = db["ready"] == true;
                let adapter = match self.backend.health().await {
                    Ok(value) => value,
                    Err(error) => {
                        serde_json::json!({"available":false,"code":error.code,"message":error.message})
                    }
                };
                Ok(
                    serde_json::json!({"result":if ready {"ok"}else{"failed"},"code":if ready {None}else{Some("store_unavailable")},"command":method.command(),"running":true,"ready":ready,"instance":self.options.config.instance,"socket_namespace":namespace,"db_path":self.options.db,"next":if ready {"submitted means backend input acceptance, not receipt or comprehension"}else{db["next"].as_str().unwrap_or("store unavailable")},"db":db,"request_epoch":self.engine.writer.epoch().hex(),"adapter":adapter,"model":self.model.status()}),
                )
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
            Method::Who => Ok(
                serde_json::json!({"result":"ok","command":method.command(),"type":"zynk_who_result","socket_namespace":namespace,"participants":self.backend.topology().await?,"next":"qualified endpoints belong only to this runtime"}),
            ),
            Method::Whoami => {
                let source = self.ingress.caller(stream, method).await?;
                source.validate_policy()?;
                let mut value = serde_json::to_value(source.party()).map_err(json_error)?;
                value["result"] = "ok".into();
                value["command"] = method.command().into();
                value["type"] = "zynk_whoami_result".into();
                value["socket_namespace"] = namespace.as_ref().into();
                value["next"] = "identity is live; environment hints cannot grant authority".into();
                Ok(value)
            }
            Method::Submit(params) => {
                let request_id = RequestId::parse(params.request_id.as_deref().unwrap_or(""))
                    .map_err(|message| DbError::new("invalid_request_id", message))?;
                if params.body.is_empty() {
                    return Err(DbError::new("invalid_params", "a message body is required").into());
                }
                if let Some(crate::core::message::TraceSpec::Explicit(trace)) = &params.trace {
                    crate::core::message::validate_trace_id(trace)
                        .map_err(|(code, message)| DbError::new(code, message))?;
                }
                let source = self.ingress.caller(stream, method).await?;
                source.validate_policy()?;
                let source = source.constrain_hints(&params.hints)?;
                let target = self.backend.resolve(&params.target).await?;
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
                        to: target.party(),
                        identity: source.identity(),
                        request_id: request_id.as_str(),
                    },
                    MAX_REPLY_BYTES / 2,
                )
                .map_err(|error| {
                    DbError::new(
                        "reply_too_large",
                        format!("reply metadata exceeds its pre-effect budget: {error}"),
                    )
                })?;
                Ok(self
                    .engine
                    .submit(BoundSend {
                        source,
                        target,
                        input: Submission {
                            command: params.command,
                            request_id,
                            body: params.body.clone(),
                            message_type: params.message_type.clone(),
                            trace: params.trace.clone(),
                            force: params.force,
                            retry_only: false,
                            hints: params.hints.clone(),
                        },
                    })
                    .await?)
            }
            Method::Reconcile { request_id, .. } => {
                RequestId::parse(request_id)
                    .map_err(|error| DbError::new("invalid_request_id", error))?;
                let source = self.ingress.caller(stream, method).await?;
                source.validate_policy()?;
                let mut reader = crate::store::db::open_query_readonly_at(&self.options.db).await?;
                let row=sqlx::query("SELECT source_json,result_json,target_json FROM v4_attempts WHERE origin_backend_host_id=? AND origin_zynk_instance_id=? AND request_id=?")
                    .bind(&self.options.identity.backend_host_id).bind(&self.options.identity.zynk_instance_id).bind(request_id).fetch_optional(&mut reader).await?;
                reader.close().await?;
                let row = row.ok_or_else(|| {
                    DbError::new(
                        "delivery_unknown",
                        "the original request is absent; input was not replayed",
                    )
                })?;
                let recorded: serde_json::Value =
                    serde_json::from_str(&row.try_get::<String, _>("source_json")?)
                        .map_err(json_error)?;
                if recorded.get("identity") != Some(source.identity()) {
                    return Err(DbError::new(
                        "request_conflict",
                        "request belongs to a different original identity; input was not replayed",
                    )
                    .into());
                }
                match row.try_get::<Option<String>, _>("result_json")? {
                    Some(result) => Ok(serde_json::from_str(&result).map_err(json_error)?),
                    None => {
                        let target: serde_json::Value =
                            serde_json::from_str(&row.try_get::<String, _>("target_json")?)
                                .map_err(json_error)?;
                        target.get("recovery").cloned().ok_or_else(|| {
                            DbError::new("db_error", "missing request recovery envelope").into()
                        })
                    }
                }
            }
            Method::Thread { selector } => {
                let mut reader = crate::store::db::open_query_readonly_at(&self.options.db).await?;
                let response =
                    crate::store::history::thread(&mut reader, &namespace, selector).await?;
                reader.close().await?;
                Ok(serde_json::to_value(response).map_err(json_error)?)
            }
            Method::Inbox { agent, limit } => {
                let caller = if agent.is_none() {
                    Some(self.ingress.caller(stream, method).await?)
                } else {
                    None
                };
                let mut reader = crate::store::db::open_query_readonly_at(&self.options.db).await?;
                let response = crate::store::history::inbox(
                    &mut reader,
                    &namespace,
                    agent.as_deref(),
                    caller.as_ref(),
                    *limit,
                )
                .await?;
                reader.close().await?;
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
                    && !matches!(mode, crate::store::retrieval::QueryMode::Fts)
                {
                    Some(self.model.compute(vec![text.clone()]).await?.remove(0))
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
            Method::Backup | Method::Adopt | Method::Import => {
                let mut outcome = self.engine.writer.relocate().await?;
                outcome["command"] = method.command().into();
                Ok(outcome)
            }
        }
    }
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        DbError::from(error).into()
    }
}

fn json_error(error: serde_json::Error) -> DbError {
    DbError::new("json_encode_failed", error.to_string())
}
fn read_failure(command: &str, error: Failure) -> serde_json::Value {
    serde_json::json!({"result":"failed","command":command,"code":error.code,"message":error.message,"context":error.context.unwrap_or_else(||serde_json::json!({})),"next":"inspect the explicit error; nothing is queued for later delivery"})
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
    context["effect"] = if unknown { "unknown" } else { "not_submitted" }.into();
    let mut outcome = SendOutcome::failed(
        command,
        new_message_id(),
        Party::default(),
        Party::default(),
        TargetResolution::Unknown,
        message_type,
        SendError {
            code: error.code,
            message: error.message,
            context: Some(context),
        },
    );
    outcome.request_id = request_id;
    serde_json::to_value(outcome).unwrap_or_else(|_|serde_json::json!({"result":"failed","command":command.as_str(),"error":{"code":"delivery_unknown","message":"response serialization failed","context":{"effect":"unknown"}},"from":{},"to":{},"target_resolution":"unknown","next":"reconcile without retyping"}))
}

#[cfg(test)]
mod tests;
