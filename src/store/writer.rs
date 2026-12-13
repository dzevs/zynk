use super::{
    db::DbError,
    owner_pins::{ConfirmedPins, OwnerPin, OwnerPins, Retirement},
    persistence::{
        append_delivery_event_in_transaction, begin_send_attempt_in_transaction,
        DeliveryEventInput, DeliveryEventType, PersistedSend, SendAttempt,
    },
    StoreIdentity,
};
use crate::authority::PendingPin;
use crate::core::{
    embedding::EmbeddingModel,
    endpoint::EndpointKey,
    message::{
        new_message_id, new_prefixed_id, now_rfc3339, SendError, SendOutcome, TargetResolution,
    },
    request_id::Epoch,
    submission::BoundSend,
};
use sqlx::{Connection, Row, SqliteConnection};
use std::{
    path::Path,
    sync::{Arc, OnceLock},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::Instant,
};

const QUEUE_CAPACITY: usize = 64;
const MAX_TRACKED_MODEL_CLAIMS: usize = 2;
mod admin;
mod origin;
mod outcome;
pub(crate) mod peer;
mod unresolved;
#[cfg(test)]
use super::Store;
pub use origin::{OriginAdmission, OriginDraft, PreparedOrigin};
pub(crate) use outcome::AttemptAudit;
pub use outcome::FinalOutcome;
pub(crate) use unresolved::UnresolvedAttempt;

pub(crate) enum StartupStore {
    Live(StoreIdentity),
    PreviouslyBound(String),
}

struct WriterContext {
    identity: StoreIdentity,
    namespace: String,
    epoch: Epoch,
    model: EmbeddingModel,
    #[cfg(test)]
    admission_barrier: AdmissionBarrier,
}

#[cfg(test)]
type AdmissionBarrier = Arc<std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>;

#[cfg(test)]
impl WriterContext {
    async fn fixture_before_commit(&self) {
        let barrier = self.admission_barrier.lock().unwrap().take();
        if let Some((entered, release)) = barrier {
            let _ = entered.send(());
            let _ = release.await;
        }
    }
}

#[derive(Debug)]
pub struct AttemptRecord {
    pub attempt_id: String,
    pub persisted: PersistedSend,
    pub recovery: serde_json::Value,
    pub(crate) peer: Option<Arc<crate::bridge::PeerMessage>>,
    custody: Option<Box<AdmissionCustody>>,
}

impl AttemptRecord {
    pub(crate) fn take_completion(&mut self) -> Result<CompletionSlot, DbError> {
        self.custody
            .as_mut()
            .and_then(|guard| guard.slot.take())
            .ok_or_else(|| {
                DbError::new(
                    "writer_unavailable",
                    "admitted attempt has no completion custody; no input started",
                )
            })
    }
}

#[derive(Debug)]
pub enum Admission {
    New(AttemptRecord),
    Existing(serde_json::Value),
}

struct AdmissionReply {
    reply: oneshot::Sender<Result<Admission, DbError>>,
    slot: Option<CompletionSlot>,
}

impl AdmissionReply {
    fn finish(self, mut result: Result<Admission, DbError>) {
        if let (Ok(Admission::New(record)), Some(slot)) = (&mut result, self.slot) {
            record.custody = Some(Box::new(AdmissionCustody {
                id: record.attempt_id.clone(),
                slot: Some(slot),
            }));
        }
        // If the channel already closed, its returned value drops the same
        // guard as an unread committed result still in the channel.
        let _ = self.reply.send(result);
    }

    #[cfg(test)]
    fn fixture(reply: oneshot::Sender<Result<Admission, DbError>>) -> Self {
        Self { reply, slot: None }
    }
}

enum OwnerPinCommand {
    Await(
        EndpointKey,
        OwnerPins,
        oneshot::Sender<Result<Vec<OwnerPin>, DbError>>,
    ),
    Observe(PendingPin),
}

impl OwnerPinCommand {
    fn scope_and_request(&self) -> Option<(&EndpointKey, OwnerPins)> {
        match self {
            Self::Await(scope, request, reply) if !reply.is_closed() => Some((scope, *request)),
            Self::Await(..) => None,
            Self::Observe(pin) => Some((&pin.key, OwnerPins::Remember(pin.owner))),
        }
    }
}

enum Write {
    Ready(oneshot::Sender<Result<(), DbError>>),
    Relocate(oneshot::Sender<Result<serde_json::Value, DbError>>),
    Status(oneshot::Sender<Result<serde_json::Value, DbError>>),
    OwnerPins(OwnerPinCommand, Retirement),
    OwnerPinRetirement(
        EndpointKey,
        oneshot::Sender<Result<super::owner_pins::Retirement, DbError>>,
    ),
    ForceAudit(
        String,
        crate::adapters::ProgramStatus,
        Arc<OnceLock<crate::adapters::ProgramStatus>>,
        oneshot::Sender<Result<(), DbError>>,
    ),
    ClaimEmbeddings(oneshot::Sender<Result<super::indexing::ModelBatch, DbError>>),
    BackfillEmbeddings(oneshot::Sender<Result<super::indexing::BackfillCounts, DbError>>),
    #[cfg(test)]
    FixtureSql(&'static str, oneshot::Sender<Result<(), DbError>>),
    #[cfg(test)]
    FixturePause(oneshot::Sender<()>, oneshot::Receiver<()>),
    #[cfg(test)]
    FixturePanic,
    Admit(Arc<BoundSend>, AdmissionReply),
    PrepareOrigin(
        Box<OriginDraft>,
        mpsc::Sender<Completion>,
        oneshot::Sender<Result<OriginAdmission, DbError>>,
    ),
    SealOrigin(
        Box<PreparedOrigin>,
        Box<crate::bridge::PeerDestination>,
        oneshot::Sender<Result<AttemptRecord, DbError>>,
    ),
    OfflineOrigin(
        Box<origin::OfflineDraft>,
        oneshot::Sender<Result<serde_json::Value, DbError>>,
    ),
    Import(
        Arc<crate::bridge::AdmittedPeer>,
        Option<Instant>,
        AdmissionReply,
    ),
    PeerResult(
        crate::bridge::PeerQuery,
        PeerLookup,
        oneshot::Sender<Result<Option<serde_json::Value>, DbError>>,
    ),
    Reconciliation(
        Box<crate::authority::VerifiedSender>,
        crate::core::request_id::RequestId,
        oneshot::Sender<Result<Reconciliation, DbError>>,
    ),
    RecordedRequest(
        crate::core::request_id::RequestId,
        oneshot::Sender<Result<Option<RecordedRequest>, DbError>>,
    ),
    Unresolved(
        Box<UnresolvedAttempt>,
        oneshot::Sender<Result<Option<serde_json::Value>, DbError>>,
    ),
}

type CompletionReply = oneshot::Receiver<Result<serde_json::Value, DbError>>;
struct Completion(
    CompletionWork,
    oneshot::Sender<Result<serde_json::Value, DbError>>,
);

enum CompletionWork {
    Attempt(String, FinalOutcome),
    Origin(String, TargetResolution, SendError),
}

struct EmbeddingCompletion(
    super::indexing::ModelBatch,
    Result<Vec<Vec<f32>>, String>,
    oneshot::Sender<Result<u64, DbError>>,
);

#[derive(Debug)]
pub(crate) struct CompletionSlot(mpsc::OwnedPermit<Completion>);

#[derive(Debug)]
struct AdmissionCustody {
    id: String,
    slot: Option<CompletionSlot>,
}

impl Drop for AdmissionCustody {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            let error = admission_cancelled();
            drop(slot.enqueue(
                std::mem::take(&mut self.id),
                FinalOutcome::engine_refused(SendError {
                    code: error.code.into(),
                    message: error.message,
                    context: None,
                }),
            ));
        }
    }
}

impl CompletionSlot {
    pub fn enqueue(self, id: String, outcome: FinalOutcome) -> CompletionReply {
        self.enqueue_work(CompletionWork::Attempt(id, outcome))
    }

    fn enqueue_origin(
        self,
        id: String,
        target: TargetResolution,
        error: SendError,
    ) -> CompletionReply {
        self.enqueue_work(CompletionWork::Origin(id, target, error))
    }

    fn enqueue_work(self, work: CompletionWork) -> CompletionReply {
        let (reply, receive) = oneshot::channel();
        self.0.send(Completion(work, reply));
        receive
    }
}

#[derive(Clone, Debug)]
pub struct Writer {
    tx: mpsc::Sender<Write>,
    completions: mpsc::Sender<Completion>,
    embedding_completion: mpsc::Sender<EmbeddingCompletion>,
    epoch: Epoch,
    confirmed_pins: Arc<ConfirmedPins>,
    #[cfg(test)]
    admission_barrier: AdmissionBarrier,
    #[cfg(test)]
    force_ack_barrier: AdmissionBarrier,
    #[cfg(test)]
    owner_pin_barrier: AdmissionBarrier,
}

pub struct WriterTask(JoinHandle<Result<(), DbError>>);

enum PeerLookup {
    Query,
    Submit,
}

pub(crate) struct Reconciliation {
    pub id: String,
    pub terminal: bool,
    pub value: serde_json::Value,
    pub peer: Option<crate::bridge::PeerReconciliation>,
}

pub(crate) struct RecordedRequest {
    pub id: String,
    pub message_id: Option<String>,
    pub fingerprint: String,
    pub value: serde_json::Value,
    pub unresolved: bool,
    intent_fingerprint: Option<String>,
    origin_target: Option<crate::core::endpoint::EndpointKey>,
    state: String,
    source: serde_json::Value,
    query: Option<crate::bridge::PeerQuery>,
}

impl RecordedRequest {
    pub(crate) fn is_origin_intent(&self) -> bool {
        self.intent_fingerprint.is_some()
    }

    pub fn is_from(&self, source: &crate::authority::VerifiedSender) -> bool {
        self.source.get("identity") == Some(source.identity())
    }

    pub(crate) fn is_offline_refusal(&self) -> bool {
        self.state == "failed"
            && self.query.is_none()
            && self.message_id.is_none()
            && self.source["refusal_only"] == "backend_unavailable"
            && self.value["error"]["code"] == "backend_unavailable"
    }

    pub fn effect(&self) -> &'static str {
        match self.state.as_str() {
            "submitted" => "submitted",
            "failed" => "not_submitted",
            _ => "unknown",
        }
    }
}

impl WriterTask {
    pub async fn join(self) -> Result<(), DbError> {
        self.0
            .await
            .map_err(|_| DbError::new("writer_panicked", "writer exited unexpectedly"))?
    }

    pub(crate) async fn join_until(self, deadline: tokio::time::Instant) -> Result<(), DbError> {
        let mut task = self.0;
        match tokio::time::timeout_at(deadline, &mut task).await {
            Ok(result) => {
                result.map_err(|_| DbError::new("writer_panicked", "writer exited unexpectedly"))?
            }
            Err(_) => {
                task.abort();
                // A started blocking actor cannot be forcibly aborted. The
                // foreground runtime has a bounded shutdown before process exit.
                Err(DbError::new("shutdown_timeout", "writer shutdown exceeded its bound; interrupted attempts remain recoverable as unknown"))
            }
        }
    }
}

impl Writer {
    #[cfg(test)]
    pub(crate) fn fixture_hold_writes(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, observed) = oneshot::channel();
        let (release, held) = oneshot::channel();
        self.tx
            .try_send(Write::FixturePause(entered, held))
            .unwrap();
        (observed, release)
    }

    #[cfg(test)]
    pub(crate) fn fixture_queued_writes(&self) -> usize {
        self.tx.max_capacity() - self.tx.capacity()
    }

    #[cfg(test)]
    pub(crate) fn fixture_hold_force_ack(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (committed, observed) = oneshot::channel();
        let (release, held) = oneshot::channel();
        assert!(self
            .force_ack_barrier
            .lock()
            .unwrap()
            .replace((committed, held))
            .is_none());
        (observed, release)
    }

    #[cfg(test)]
    pub(crate) fn fixture_hold_owner_pin(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, observed) = oneshot::channel();
        let (release, held) = oneshot::channel();
        assert!(self
            .owner_pin_barrier
            .lock()
            .unwrap()
            .replace((entered, held))
            .is_none());
        (observed, release)
    }

    #[cfg(test)]
    pub(crate) async fn fixture_sql(&self, sql: &'static str) -> Result<(), DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::FixtureSql(sql, reply))
            .map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "fixture writer exited"))?
    }

    pub fn epoch(&self) -> &Epoch {
        &self.epoch
    }

    pub async fn start(
        path: &Path,
        identity: StoreIdentity,
        namespace: String,
    ) -> Result<(Self, WriterTask), DbError> {
        Self::start_with_model(path, identity, namespace, EmbeddingModel::Off).await
    }

    pub(crate) async fn start_with_model(
        path: &Path,
        identity: StoreIdentity,
        namespace: String,
        model: EmbeddingModel,
    ) -> Result<(Self, WriterTask), DbError> {
        Self::start_scoped(path, StartupStore::Live(identity), namespace, model)
            .await
            .map(|(writer, task, _)| (writer, task))
    }

    pub(crate) async fn start_scoped(
        path: &Path,
        startup: StartupStore,
        namespace: String,
        model: EmbeddingModel,
    ) -> Result<(Self, WriterTask, StoreIdentity), DbError> {
        let epoch = Epoch::random().map_err(|e| DbError::new("random_unavailable", e))?;
        let (mut store, identity) = match startup {
            StartupStore::Live(identity) => {
                let store = admin::ActorStore::open(path, &identity, &epoch).await?;
                (store, identity)
            }
            StartupStore::PreviouslyBound(instance) => {
                admin::ActorStore::open_bound(path, &instance, &epoch).await?
            }
        };
        let (tx, mut rx) = mpsc::channel(QUEUE_CAPACITY);
        let (completions, mut finish) = mpsc::channel(QUEUE_CAPACITY);
        // Dedicated to model claims; admissions and delivery
        // completions cannot take its capacity.
        let (embedding_completion, mut finish_embedding) = mpsc::channel(1);
        #[cfg(test)]
        let admission_barrier = AdmissionBarrier::default();
        #[cfg(test)]
        let force_ack_barrier = AdmissionBarrier::default();
        #[cfg(test)]
        let actor_force_ack_barrier = force_ack_barrier.clone();
        #[cfg(test)]
        let owner_pin_barrier = AdmissionBarrier::default();
        #[cfg(test)]
        let actor_owner_pin_barrier = owner_pin_barrier.clone();
        let confirmed_pins = Arc::new(ConfirmedPins::default());
        let actor_confirmed_pins = confirmed_pins.clone();
        let context = WriterContext {
            identity: identity.clone(),
            namespace,
            epoch: epoch.clone(),
            model,
            #[cfg(test)]
            admission_barrier: admission_barrier.clone(),
        };
        // The sole actor keeps the carried non-Send inspection callbacks local
        // to one runtime. No unsafe Send wrapper or second writer is needed.
        let task = tokio::task::spawn_blocking(move || {
            super::db::block_on(async move {
                let mut model_claims = Vec::<super::indexing::RunningClaim>::new();
                loop {
                    let command = tokio::select! {
                        biased;
                        Some(Completion(work, reply)) = finish.recv() => {
                            let result = async {
                                let conn = store.connection()?;
                                match work {
                                    CompletionWork::Attempt(id, outcome) => complete_attempt(conn, &id, outcome).await,
                                    CompletionWork::Origin(id, target, error) => origin::refuse(conn, &context.identity, &id, target, error).await,
                                }
                            }.await;
                            let _ = reply.send(result);
                            continue;
                        }
                        Some(EmbeddingCompletion(batch, result, reply)) = finish_embedding.recv() => {
                            let result = if let Some(index) = model_claims.iter().position(|claim| claim.owns(&batch)) {
                                let result = async { super::indexing::complete(store.connection()?, batch, result).await }.await;
                                if result.is_ok() {
                                    model_claims.remove(index);
                                } else {
                                    // Invalidate even if the caller retained a batch clone.
                                    // A subsequent claim/backfill repairs just these attempts.
                                    model_claims[index].abandon();
                                }
                                result
                            } else { Ok(0) };
                            let _ = reply.send(result);
                            continue;
                        }
                        Some(command) = rx.recv() => command,
                        else => break,
                    };
                    match command {
                        Write::Ready(reply) => {
                            let _ = reply.send(store.ready());
                        }
                        Write::Relocate(reply) => {
                            if !reply.is_closed() {
                                let result = store.relocate(&context).await;
                                let _ = reply.send(result);
                            }
                        }
                        Write::Status(reply) => {
                            let result = store.status().await;
                            let _ = reply.send(result);
                        }
                        Write::OwnerPins(command, retired) => {
                            #[cfg(test)]
                            if matches!(&command, OwnerPinCommand::Observe(_)) {
                                let held = actor_owner_pin_barrier.lock().unwrap().take();
                                if let Some((entered, release)) = held {
                                    let _ = entered.send(());
                                    let _ = release.await;
                                }
                            }
                            if let Some((scope, request)) = command.scope_and_request() {
                                let result = async {
                                    super::owner_pins::apply(
                                        store.connection()?,
                                        &actor_confirmed_pins,
                                        &context.identity.backend_host_id,
                                        scope,
                                        request,
                                        retired,
                                    )
                                    .await
                                }
                                .await;
                                match command {
                                    OwnerPinCommand::Await(_, _, wait) => {
                                        let _ = wait.send(result);
                                    }
                                    OwnerPinCommand::Observe(pin) => {
                                        pin.complete(result.map(|_| ()))
                                    }
                                }
                            }
                        }
                        Write::OwnerPinRetirement(scope, reply) => {
                            if !reply.is_closed() {
                                let result = async {
                                    super::owner_pins::retirement_candidates(
                                        store.connection()?,
                                        &context.identity.backend_host_id,
                                        &scope,
                                    )
                                    .await
                                }
                                .await;
                                let _ = reply.send(result);
                            }
                        }
                        Write::ForceAudit(id, status, committed, reply) => {
                            if !reply.is_closed() {
                                let result = async {
                                    super::force_audit::persist(
                                        store.connection()?,
                                        &id,
                                        &context.epoch.hex(),
                                        &status,
                                        || reply.is_closed() || committed.get().is_some(),
                                    )
                                    .await?;
                                    // Publish even if the attempt stops waiting for its ACK.
                                    let _ = committed.set(status);
                                    Ok(())
                                }
                                .await;
                                #[cfg(test)]
                                if result.is_ok() {
                                    let barrier = actor_force_ack_barrier.lock().unwrap().take();
                                    if let Some((committed, release)) = barrier {
                                        let _ = committed.send(());
                                        let _ = release.await;
                                    }
                                }
                                let _ = reply.send(result);
                            }
                        }
                        Write::ClaimEmbeddings(reply) => {
                            if !reply.is_closed() {
                                let result = async {
                                    let conn = store.connection()?;
                                    super::indexing::RunningClaim::recover(conn, &mut model_claims)
                                        .await?;
                                    if model_claims.len() >= MAX_TRACKED_MODEL_CLAIMS {
                                        return Ok(super::indexing::ModelBatch::empty());
                                    }
                                    let batch = super::indexing::claim(conn, context.model).await?;
                                    model_claims.extend(super::indexing::RunningClaim::of(&batch));
                                    Ok(batch)
                                }
                                .await;
                                let _ = reply.send(result);
                            }
                        }
                        Write::BackfillEmbeddings(reply) => {
                            if !reply.is_closed() {
                                let result = async {
                                    let conn = store.connection()?;
                                    super::indexing::RunningClaim::recover(conn, &mut model_claims)
                                        .await?;
                                    super::indexing::backfill(conn, context.model).await
                                }
                                .await;
                                let _ = reply.send(result);
                            }
                        }
                        #[cfg(test)]
                        Write::FixturePause(entered, release) => {
                            let _ = entered.send(());
                            let _ = release.await;
                        }
                        #[cfg(test)]
                        Write::FixturePanic => panic!("owned writer fixture panic"),
                        #[cfg(test)]
                        Write::FixtureSql(sql, reply) => {
                            let result = async {
                                sqlx::query(sql)
                                    .execute(store.connection()?)
                                    .await
                                    .map(|_| ())
                                    .map_err(DbError::from)
                            }
                            .await;
                            let _ = reply.send(result);
                        }
                        Write::Admit(send, reply) => {
                            if reply.reply.is_closed() {
                                continue;
                            }
                            let result = async {
                                admit_new(
                                    store.connection()?,
                                    &context,
                                    &send,
                                    &now_rfc3339(),
                                    || reply.reply.is_closed(),
                                )
                                .await
                            }
                            .await;
                            reply.finish(result);
                        }
                        Write::PrepareOrigin(draft, slots, reply) => {
                            if !reply.is_closed() {
                                let result = async {
                                    origin::reserve(
                                        store.connection()?,
                                        &context,
                                        *draft,
                                        slots,
                                        || reply.is_closed(),
                                    )
                                    .await
                                }
                                .await;
                                let _ = reply.send(result);
                            }
                        }
                        Write::SealOrigin(mut prepared, target, reply) => {
                            if !reply.is_closed() {
                                let mut result = async {
                                    origin::publish(
                                        store.connection()?,
                                        &context,
                                        &prepared,
                                        &target,
                                        || reply.is_closed(),
                                    )
                                    .await
                                }
                                .await;
                                match &mut result {
                                    Ok(record) => {
                                        record.custody = Some(Box::new(AdmissionCustody {
                                            id: record.attempt_id.clone(),
                                            slot: prepared.take_slot(),
                                        }));
                                    }
                                    Err(error) => prepared.publication_failed(error),
                                }
                                let _ = reply.send(result);
                            }
                        }
                        Write::OfflineOrigin(draft, reply) => {
                            if !reply.is_closed() {
                                let result = async {
                                    origin::record_offline(
                                        store.connection()?,
                                        &context,
                                        *draft,
                                        || reply.is_closed(),
                                    )
                                    .await
                                }
                                .await;
                                let _ = reply.send(result);
                            }
                        }
                        Write::Import(copy, deadline, reply) => {
                            if !reply.reply.is_closed() {
                                let expired = || deadline.is_some_and(|end| Instant::now() >= end);
                                let result = async {
                                    if expired() {
                                        return Err(peer::deadline_elapsed());
                                    }
                                    peer::admit(store.connection()?, &context, &copy, || {
                                        reply.reply.is_closed() || expired()
                                    })
                                    .await
                                    .map_err(|error| {
                                        if error.code == "request_cancelled" && expired() {
                                            peer::deadline_elapsed()
                                        } else {
                                            error
                                        }
                                    })
                                }
                                .await;
                                reply.finish(result);
                            }
                        }
                        Write::PeerResult(query, lookup, reply) => {
                            if !reply.is_closed() {
                                let result = async {
                                    let conn = store.connection()?;
                                    match lookup {
                                        PeerLookup::Query => peer::query_result(conn, &query).await,
                                        PeerLookup::Submit => {
                                            peer::submit_result(conn, &query).await
                                        }
                                    }
                                }
                                .await;
                                let _ = reply.send(result);
                            }
                        }
                        Write::Reconciliation(source, request_id, reply) => {
                            let result = async {
                                peer::reconciliation(
                                    store.connection()?,
                                    &context,
                                    &source,
                                    &request_id,
                                )
                                .await
                            }
                            .await;
                            let _ = reply.send(result);
                        }
                        Write::RecordedRequest(request_id, reply) => {
                            if !reply.is_closed() {
                                let result = async {
                                    peer::recorded_request(
                                        store.connection()?,
                                        &context,
                                        &request_id,
                                    )
                                    .await
                                }
                                .await;
                                let _ = reply.send(result);
                            }
                        }
                        Write::Unresolved(input, reply) => {
                            if !reply.is_closed() {
                                let result = async {
                                    unresolved::record(store.connection()?, &context, input, || {
                                        reply.is_closed()
                                    })
                                    .await
                                }
                                .await;
                                let _ = reply.send(result);
                            }
                        }
                    }
                }
                store.close().await
            })
        });
        Ok((
            Self {
                tx,
                completions,
                embedding_completion,
                epoch,
                confirmed_pins,
                #[cfg(test)]
                admission_barrier,
                #[cfg(test)]
                force_ack_barrier,
                #[cfg(test)]
                owner_pin_barrier,
            },
            WriterTask(task),
            identity,
        ))
    }

    pub async fn ready(&self) -> Result<(), DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx.try_send(Write::Ready(reply)).map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "writer readiness lost"))?
    }

    pub async fn relocate(&self) -> Result<serde_json::Value, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::Relocate(reply))
            .map_err(queue_error)?;
        receive.await.map_err(|_| {
            DbError::new(
                "writer_unavailable",
                "writer relocation outcome was lost; inspect the configured path before any retry",
            )
        })?
    }

    pub async fn admit(&self, send: Arc<BoundSend>) -> Result<Admission, DbError> {
        self.request_admission(Some(self.reserve_completion()?), |reply| {
            Write::Admit(send, reply)
        })
        .await
    }

    pub async fn prepare_origin(&self, draft: OriginDraft) -> Result<OriginAdmission, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::PrepareOrigin(
                Box::new(draft),
                self.completions.clone(),
                reply,
            ))
            .map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "origin reservation outcome lost"))?
    }

    pub async fn refuse_offline_origin(
        &self,
        account: crate::authority::RefusalAccount,
        selector: String,
        input: crate::core::submission::Submission,
    ) -> Result<serde_json::Value, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::OfflineOrigin(
                Box::new(origin::OfflineDraft {
                    account,
                    selector,
                    input,
                }),
                reply,
            ))
            .map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "offline refusal was not confirmed"))?
    }

    pub async fn seal_origin(
        &self,
        mut prepared: PreparedOrigin,
        target: crate::bridge::PeerDestination,
    ) -> Result<AttemptRecord, DbError> {
        let (reply, receive) = oneshot::channel();
        let permit = self.tx.try_reserve().map_err(|error| {
            let reason = queue_error(error);
            prepared.publication_failed(&reason);
            reason
        })?;
        permit.send(Write::SealOrigin(
            Box::new(prepared),
            Box::new(target),
            reply,
        ));
        receive.await.map_err(|_| {
            DbError::new(
                "writer_unavailable",
                "origin publication outcome lost; no request replayed",
            )
        })?
    }

    pub(crate) async fn persist_force_status(
        &self,
        attempt: &str,
        status: crate::adapters::ProgramStatus,
        committed: Arc<OnceLock<crate::adapters::ProgramStatus>>,
    ) -> Result<(), DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::ForceAudit(
                attempt.to_owned(),
                status,
                committed,
                reply,
            ))
            .map_err(queue_error)?;
        receive.await.map_err(|_| {
            DbError::new(
                "force_audit_unavailable",
                "writer did not confirm the force audit; nothing was typed",
            )
        })?
    }

    pub async fn import(
        &self,
        copy: Arc<crate::bridge::AdmittedPeer>,
    ) -> Result<Admission, DbError> {
        self.import_before(copy, None).await
    }

    pub(crate) async fn import_before(
        &self,
        copy: Arc<crate::bridge::AdmittedPeer>,
        deadline: Option<Instant>,
    ) -> Result<Admission, DbError> {
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(peer::deadline_elapsed());
        }
        self.request_admission(Some(self.reserve_completion()?), |reply| {
            Write::Import(copy, deadline, reply)
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_admit(&self, send: Arc<BoundSend>) -> Result<Admission, DbError> {
        self.request_admission(None, |reply| Write::Admit(send, reply))
            .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_import(
        &self,
        copy: Arc<crate::bridge::AdmittedPeer>,
    ) -> Result<Admission, DbError> {
        self.request_admission(None, |reply| Write::Import(copy, None, reply))
            .await
    }

    async fn request_admission(
        &self,
        slot: Option<CompletionSlot>,
        command: impl FnOnce(AdmissionReply) -> Write,
    ) -> Result<Admission, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(command(AdmissionReply { reply, slot }))
            .map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "admission outcome lost"))?
    }

    pub async fn peer_result(
        &self,
        query: crate::bridge::PeerQuery,
    ) -> Result<Option<serde_json::Value>, DbError> {
        self.lookup_peer(query, PeerLookup::Query).await
    }

    pub(crate) async fn peer_submit_result(
        &self,
        query: crate::bridge::PeerQuery,
    ) -> Result<Option<serde_json::Value>, DbError> {
        self.lookup_peer(query, PeerLookup::Submit).await
    }

    async fn lookup_peer(
        &self,
        query: crate::bridge::PeerQuery,
        lookup: PeerLookup,
    ) -> Result<Option<serde_json::Value>, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::PeerResult(query, lookup, reply))
            .map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "peer result cannot be established"))?
    }

    pub(crate) async fn reconciliation(
        &self,
        source: crate::authority::VerifiedSender,
        request_id: crate::core::request_id::RequestId,
    ) -> Result<Reconciliation, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::Reconciliation(Box::new(source), request_id, reply))
            .map_err(queue_error)?;
        receive.await.map_err(|_| {
            DbError::new(
                "writer_unavailable",
                "original result cannot be established",
            )
        })?
    }

    pub(crate) async fn recorded_request(
        &self,
        request_id: crate::core::request_id::RequestId,
    ) -> Result<Option<RecordedRequest>, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::RecordedRequest(request_id, reply))
            .map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "original request lookup was lost"))?
    }

    pub(crate) async fn record_unresolved(
        &self,
        attempt: UnresolvedAttempt,
    ) -> Result<Option<serde_json::Value>, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::Unresolved(Box::new(attempt), reply))
            .map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "resolution refusal outcome lost"))?
    }

    pub async fn status(&self) -> Result<serde_json::Value, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::Status(reply))
            .map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "writer status lost"))?
    }

    #[cfg(test)]
    pub(crate) async fn owner_pins(
        &self,
        scope: &EndpointKey,
        request: super::owner_pins::OwnerPins,
    ) -> Result<Vec<super::owner_pins::OwnerPin>, DbError> {
        self.owner_pins_with_retirement(scope, request, Default::default())
            .await
    }

    pub(crate) async fn owner_pins_with_retirement(
        &self,
        scope: &EndpointKey,
        request: super::owner_pins::OwnerPins,
        retired: super::owner_pins::Retirement,
    ) -> Result<Vec<super::owner_pins::OwnerPin>, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::OwnerPins(
                OwnerPinCommand::Await(scope.clone(), request, reply),
                retired,
            ))
            .map_err(queue_error)?;
        receive.await.map_err(|_| {
            DbError::new(
                "owner_pin_unavailable",
                "the writer did not confirm local owner pin custody",
            )
        })?
    }

    pub(crate) fn owner_pin_confirmed(&self, key: &EndpointKey, pin: OwnerPin) -> bool {
        self.confirmed_pins.contains(key, pin)
    }

    pub(crate) fn observe_owner_pin(
        &self,
        pin: PendingPin,
        retired: Retirement,
    ) -> Result<(), DbError> {
        // Observer writes cannot delay the check or change its verdict.
        self.tx
            .try_send(Write::OwnerPins(OwnerPinCommand::Observe(pin), retired))
            .map_err(queue_error)
    }

    pub(crate) async fn owner_pin_retirement(
        &self,
        scope: &EndpointKey,
    ) -> Result<super::owner_pins::Retirement, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::OwnerPinRetirement(scope.clone(), reply))
            .map_err(queue_error)?;
        receive.await.map_err(|_| {
            DbError::new(
                "owner_pin_unavailable",
                "the writer did not confirm owner pin retirement candidates",
            )
        })?
    }

    pub async fn claim_embeddings(&self) -> Result<super::indexing::ModelBatch, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::ClaimEmbeddings(reply))
            .map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "embedding claim lost"))?
    }

    pub async fn complete_embeddings(
        &self,
        batch: super::indexing::ModelBatch,
        result: Result<Vec<Vec<f32>>, String>,
    ) -> Result<u64, DbError> {
        let (reply, receive) = oneshot::channel();
        self.embedding_completion
            .send(EmbeddingCompletion(batch, result, reply))
            .await
            .map_err(|_| {
                DbError::new(
                    "writer_unavailable",
                    "writer stopped before embedding completion",
                )
            })?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "embedding completion lost"))?
    }

    pub async fn backfill_embeddings(&self) -> Result<super::indexing::BackfillCounts, DbError> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Write::BackfillEmbeddings(reply))
            .map_err(queue_error)?;
        receive
            .await
            .map_err(|_| DbError::new("writer_unavailable", "embedding backfill lost"))?
    }

    pub async fn complete(
        &self,
        id: String,
        outcome: FinalOutcome,
    ) -> Result<serde_json::Value, DbError> {
        let permit = self
            .completions
            .clone()
            .reserve_owned()
            .await
            .map_err(|_| DbError::new("writer_unavailable", "outcome writer has stopped"))?;
        CompletionSlot(permit)
            .enqueue(id, outcome)
            .await
            .map_err(|_| DbError::new("writer_unavailable", "outcome completion lost"))?
    }

    pub(crate) fn reserve_completion(&self) -> Result<CompletionSlot, DbError> {
        // A new attempt must secure its bounded completion capacity before
        // admission; the ordinary queue can never consume that reservation.
        self.completions
            .clone()
            .try_reserve_owned()
            .map(CompletionSlot)
            .map_err(queue_error)
    }
}

fn queue_error<T>(error: mpsc::error::TrySendError<T>) -> DbError {
    match error {
        mpsc::error::TrySendError::Full(_) => DbError::new("overloaded", "writer queue is full; command was not enqueued"),
        mpsc::error::TrySendError::Closed(_) => DbError::new("writer_unavailable", "writer stopped; command was not enqueued; restart the daemon and reconcile uncertain attempts"),
    }
}

async fn store_status(conn: &mut SqliteConnection) -> Result<serde_json::Value, DbError> {
    const ORIGIN_SEAL: &str = if cfg!(target_os = "macos") {
        "the origin seal commits with synchronous=FULL and fullfsync=ON before peer Submit; writable connections retain checkpoint_fullfsync=ON after fullfsync is restored to OFF"
    } else {
        "the origin seal commits with synchronous=FULL before peer Submit"
    };
    let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&mut *conn)
        .await?;
    let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
        .fetch_one(&mut *conn)
        .await?;
    let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&mut *conn)
        .await?;
    if journal != "wal" || synchronous != 1 || foreign_keys != 1 {
        return Err(DbError::new(
            "db_settings_mismatch",
            "writer no longer reads back WAL/NORMAL/foreign_keys",
        ));
    }
    let row = sqlx::query("SELECT format,format_version,backend_host_id,zynk_instance_id FROM v4_store_identity WHERE singleton=1").fetch_one(&mut *conn).await?;
    let (migration_version,migration_checksum):(i64,String)=sqlx::query_as("SELECT version,lower(hex(checksum)) FROM _sqlx_migrations WHERE success=1 ORDER BY version DESC LIMIT 1").fetch_one(&mut *conn).await?;
    Ok(
        serde_json::json!({"format":row.try_get::<String,_>("format")?,"format_version":row.try_get::<i64,_>("format_version")?,"migration_version":migration_version,"migration_checksum":migration_checksum,"backend_host_id":row.try_get::<String,_>("backend_host_id")?,"zynk_instance_id":row.try_get::<String,_>("zynk_instance_id")?,"journal_mode":journal,"synchronous":"NORMAL","foreign_keys":foreign_keys,"durability":format!("consistent across process crashes; ordinary acknowledged commits may be lost on power loss; {ORIGIN_SEAL}")}),
    )
}

async fn anchor(
    conn: &mut SqliteConnection,
    endpoint: &EndpointKey,
    at: &str,
) -> Result<String, DbError> {
    let id = endpoint.anchor_id();
    sqlx::query("INSERT INTO v4_endpoint_anchors (id,backend_host_id,backend_instance_id,backend,endpoint_id,generation,created_at) VALUES (?,?,?,?,?,?,?) ON CONFLICT(backend_host_id,backend_instance_id,backend,endpoint_id,generation) DO NOTHING")
        .bind(&id).bind(&endpoint.backend_host_id).bind(&endpoint.backend_instance_id).bind(&endpoint.backend).bind(&endpoint.endpoint_id).bind(&endpoint.generation).bind(at)
        .execute(&mut *conn).await?;
    Ok(id)
}

fn json_error(e: serde_json::Error) -> DbError {
    DbError::new("json_encode_failed", e.to_string())
}

struct Outbound<'a> {
    source: &'a crate::authority::VerifiedSender,
    key: &'a EndpointKey,
    party: &'a crate::core::message::Party,
    input: &'a crate::core::submission::Submission,
    peer_store: Option<&'a str>,
    peer_channel: Option<&'a serde_json::Value>,
}

impl<'a> From<&'a BoundSend> for Outbound<'a> {
    fn from(send: &'a BoundSend) -> Self {
        Self {
            source: &send.source,
            key: send.target.key(),
            party: send.target.party(),
            input: &send.input,
            peer_store: None,
            peer_channel: None,
        }
    }
}

fn unknown_outcome(
    send: &Outbound<'_>,
    record: Option<&PersistedSend>,
    namespace: &str,
) -> Result<serde_json::Value, DbError> {
    let mut outcome = SendOutcome::failed(
        send.input.command,
        record.map(|r| r.message_id.clone()),
        send.source.party().clone(),
        send.party.clone(),
        TargetResolution::Resolved,
        send.input.message_type.clone(),
        SendError {
            code: "delivery_unknown".into(),
            message: "the original delivery state cannot be established; input is never replayed"
                .into(),
            context: Some(
                serde_json::json!({"effect":"unknown","request_id":send.input.request_id.as_str()}),
            ),
        },
    );
    if let Some(record) = record {
        outcome = super::persistence::attach_to_outcome(outcome, record);
    }
    outcome.socket_namespace = Some(namespace.into());
    outcome.request_id = Some(send.input.request_id.as_str().into());
    outcome.force = Some(send.input.force);
    outcome.next="reconcile with --retry-request and the same request ID; a deliberate new ID accepts possible duplication".into();
    serde_json::to_value(outcome).map_err(json_error)
}

async fn admit_new(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    send: &BoundSend,
    at: &str,
    cancelled: impl Fn() -> bool,
) -> Result<Admission, DbError> {
    send.target
        .validate()
        .map_err(|message| DbError::new("target_identity_unverified", message))?;
    let WriterContext {
        identity,
        namespace,
        epoch,
        ..
    } = context;
    let fingerprint = send.fingerprint().map_err(json_error)?;
    if send.source.endpoint().backend_host_id != identity.backend_host_id {
        return Err(DbError::new(
            "sender_identity_unverified",
            "local admission cannot assert a sender from another host",
        ));
    }
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    origin::ensure_free(
        &mut tx,
        &identity.backend_host_id,
        &identity.zynk_instance_id,
        send.input.request_id.as_str(),
    )
    .await?;
    let recorded = sqlx::query("SELECT fingerprint,result_json,target_json,(SELECT json_extract(meta_json,'$.v4_force_status') FROM messages WHERE id=message_id) AS force_status FROM v4_attempts WHERE origin_backend_host_id=? AND origin_zynk_instance_id=? AND request_id=?")
        .bind(&identity.backend_host_id).bind(&identity.zynk_instance_id).bind(send.input.request_id.as_str()).fetch_optional(&mut *tx).await?;
    let matches = recorded
        .as_ref()
        .map(|row| {
            row.try_get::<String, _>("fingerprint")
                .map(|stored| stored == fingerprint)
        })
        .transpose()?;
    use crate::core::request_id::{replay_decision, ReplayDecision};
    match replay_decision(
        matches,
        send.input.request_id.belongs_to(epoch),
        send.input.retry_only,
    ) {
        ReplayDecision::Conflict => {
            return Err(DbError::new(
                "request_conflict",
                "request ID is already bound to different immutable intent",
            ))
        }
        ReplayDecision::Recorded => {
            let row =
                recorded.ok_or_else(|| DbError::new("db_error", "recorded request disappeared"))?;
            let value = match row.try_get::<Option<String>, _>("result_json")? {
                Some(result) => serde_json::from_str(&result).map_err(json_error)?,
                None => serde_json::from_str::<serde_json::Value>(
                    &row.try_get::<String, _>("target_json")?,
                )
                .map_err(json_error)?
                .get("recovery")
                .cloned()
                .ok_or_else(|| DbError::new("db_error", "attempt has no recovery envelope"))?,
            };
            return Ok(Admission::Existing(super::force_audit::project(
                &row, value,
            )?));
        }
        ReplayDecision::Unknown => {
            return Ok(Admission::Existing(unknown_outcome(
                &send.into(),
                None,
                namespace,
            )?))
        }
        ReplayDecision::New => {}
    }
    let record = publish_message(&mut tx, context, &send.into(), at, None).await?;
    #[cfg(test)]
    context.fixture_before_commit().await;
    commit_admission(tx, cancelled).await?;
    Ok(Admission::New(record))
}

async fn publish_message(
    conn: &mut SqliteConnection,
    context: &WriterContext,
    send: &Outbound<'_>,
    at: &str,
    reservation: Option<(&str, &str)>,
) -> Result<AttemptRecord, DbError> {
    let WriterContext {
        identity,
        namespace,
        epoch,
        model,
        ..
    } = context;
    let remote = send.key.backend_host_id != identity.backend_host_id;
    if remote != reservation.is_some() {
        return Err(DbError::new(
            "backend_host_unsupported",
            "remote submission requires its committed origin reservation",
        ));
    }
    let fingerprint = send
        .input
        .fingerprint(send.source, serde_json::json!(send.key))
        .map_err(json_error)?;
    let message_id = new_message_id();
    let persisted = begin_send_attempt_in_transaction(
        conn,
        SendAttempt {
            command: send.input.command,
            message_id: &message_id,
            target_arg: &send.key.address(),
            from: send.source.party(),
            to: send.party,
            message_type: send.input.message_type.as_deref(),
            body: &send.input.body,
            created_at: at,
            trace: send.input.trace.as_ref(),
            model_id: model.id(),
        },
        identity.zynk_instance_id.clone(),
        namespace.into(),
    )
    .await?;
    let peer = peer::prepare_origin(conn, identity, send, &persisted, at).await?;
    let mut recovery = unknown_outcome(send, Some(&persisted), namespace)?;
    if let Some(parent) = peer.as_ref().and_then(|copy| copy.parent_id.as_ref()) {
        recovery["derived_parent_id"] = parent.clone().into();
    }
    let peer_query = peer.as_ref().map(|copy| copy.query()).transpose()?;
    let attempt_id = reservation
        .map(|(id, _)| id.to_owned())
        .unwrap_or_else(|| new_prefixed_id("attempt"));
    recovery["attempt_id"] = attempt_id.clone().into();
    let source_anchor = anchor(conn, send.source.endpoint(), at).await?;
    let target_anchor = anchor(conn, send.key, at).await?;
    let source = serde_json::json!({"party":send.source.party(),"identity":send.source.identity()});
    let mut target = serde_json::json!({"party":send.party,"endpoint":send.key,"recovery":recovery,"peer_query":peer_query});
    if let Some(channel) = send.peer_channel {
        target["peer_channel"] = channel.clone();
    }
    if let Some((_, digest)) = reservation {
        target["origin_intent_fingerprint"] = digest.into();
    }
    sqlx::query("INSERT INTO v4_attempts (id,origin_backend_host_id,origin_zynk_instance_id,request_id,request_epoch,fingerprint,message_id,role,source_anchor_id,target_anchor_id,source_json,target_json,force,state,created_epoch,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,'in_flight',?,?,?)")
        .bind(&attempt_id).bind(&identity.backend_host_id).bind(&identity.zynk_instance_id).bind(send.input.request_id.as_str()).bind(send.input.request_id.epoch_hex()).bind(&fingerprint).bind(&message_id)
        .bind(if peer.is_some(){"origin"}else{"local"})
        .bind(source_anchor).bind(target_anchor).bind(source.to_string()).bind(target.to_string()).bind(send.input.force).bind(epoch.hex()).bind(at).bind(at)
        .execute(conn).await.map_err(origin::key_insert_error)?;
    Ok(AttemptRecord {
        attempt_id,
        persisted,
        recovery,
        peer,
        custody: None,
    })
}

fn admission_cancelled() -> DbError {
    DbError::new(
        "request_cancelled",
        "admission was abandoned before input; nothing was typed",
    )
}

async fn commit_admission(
    tx: sqlx::Transaction<'_, sqlx::Sqlite>,
    cancelled: impl Fn() -> bool,
) -> Result<(), DbError> {
    if cancelled() {
        tx.rollback().await?;
        return Err(admission_cancelled());
    }
    tx.commit().await?;
    Ok(())
}

async fn complete_attempt(
    conn: &mut SqliteConnection,
    id: &str,
    mut outcome: FinalOutcome,
) -> Result<serde_json::Value, DbError> {
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let row =
        sqlx::query("SELECT role,state,result_json,target_json,message_id,(SELECT json_extract(meta_json,'$.v4_force_status') FROM messages WHERE id=message_id) AS force_status FROM v4_attempts WHERE id=?")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    let current: String = row.try_get("state")?;
    let origin = row.try_get::<String, _>("role")? == "origin";
    if !origin {
        outcome.audit.status_override = super::force_audit::read(&row)?;
    }
    let prior = row
        .try_get::<Option<String>, _>("result_json")?
        .map(|stored| serde_json::from_str::<serde_json::Value>(&stored))
        .transpose()
        .map_err(json_error)?;
    let state = outcome.state();
    if current == "submitted" || current == "failed" || (current == "unknown" && state == "unknown")
    {
        let mut value =
            prior.ok_or_else(|| DbError::new("db_error", "completed attempt has no result"))?;
        // Fill a missing original observation without replacing an audit or
        // inventing a second delivery event while the effect stays unknown.
        if current == "unknown" && outcome.audit.apply(&mut value) {
            sqlx::query("UPDATE v4_attempts SET result_json=?,updated_at=? WHERE id=?")
                .bind(encode_outcome(&value)?)
                .bind(now_rfc3339())
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        return Ok(value);
    }
    let target: serde_json::Value =
        serde_json::from_str(&row.try_get::<String, _>("target_json")?).map_err(json_error)?;
    let mut value = target
        .get("recovery")
        .cloned()
        .ok_or_else(|| DbError::new("db_error", "attempt recovery envelope missing"))?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| DbError::new("db_error", "attempt recovery envelope is not an object"))?;
    object.entry("attempt_id").or_insert_with(|| id.into());
    if let Some(previous) = prior.as_ref().and_then(|prior| prior.get("context")) {
        object.insert("context".into(), previous.clone());
    }
    // An origin result retains the receiver's audit from the existing peer
    // contract. It is not a local pre-input decision or audit.
    if origin {
        if let Some(previous) = prior
            .as_ref()
            .and_then(|prior| prior.get("status_override"))
        {
            object.insert("status_override".into(), previous.clone());
        }
    }
    let code = outcome.error_code();
    if state == "failed" && code == Some("delivery_unknown") {
        return Err(DbError::new(
            "invalid_delivery_transition",
            "unknown is not a definite failure",
        ));
    }
    let (event, proof_source) = outcome.event();
    outcome.render(&mut value);
    let encoded = encode_outcome(&value)?;
    let at = now_rfc3339();
    if let Some(message_id) = row.try_get::<Option<String>, _>("message_id")? {
        let mut payload = serde_json::Map::new();
        for field in [
            "request_id",
            "error",
            "force",
            "context",
            "status_override",
            "proof",
        ] {
            if let Some(observed) = value.get(field) {
                payload.insert(field.into(), observed.clone());
            }
        }
        append_delivery_event_in_transaction(
            &mut tx,
            DeliveryEventInput {
                message_id: &message_id,
                event_type: event,
                proof_source,
                timestamp: &at,
                payload: serde_json::Value::Object(payload),
            },
        )
        .await?;
    }
    sqlx::query(
        "UPDATE v4_attempts SET state=?,error_code=?,result_json=?,updated_at=? WHERE id=?",
    )
    .bind(state)
    .bind(code)
    .bind(encoded)
    .bind(at)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(value)
}

fn encode_outcome(value: &serde_json::Value) -> Result<String, DbError> {
    let bytes = crate::core::frame::encode_json(value, crate::core::MAX_REPLY_BYTES)
        .map_err(|error| DbError::new("reply_too_large", error.to_string()))?;
    String::from_utf8(bytes).map_err(|error| DbError::new("json_encode_failed", error.to_string()))
}

async fn recover_interrupted(conn: &mut SqliteConnection) -> Result<(), DbError> {
    loop {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM v4_attempts WHERE state='in_flight' ORDER BY local_order LIMIT 64",
        )
        .fetch_all(&mut *conn)
        .await?;
        if ids.is_empty() {
            return Ok(());
        }
        for id in ids {
            complete_attempt(conn, &id, FinalOutcome::recovery()).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    mod concurrent;
    mod queue;

    #[tokio::test]
    async fn writer_shutdown_deadline_releases_waiter_without_stealing_a_still_held_lease() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "namespace".into())
            .await
            .unwrap();
        writer.ready().await.unwrap();
        let result = tokio::time::timeout(
            crate::core::TARGET_SLOT_LIMIT,
            task.join_until(tokio::time::Instant::now() + std::time::Duration::from_millis(20)),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().code, "shutdown_timeout");
        assert!(matches!(
            Writer::start(&path, identity(), "other".into()).await,
            Err(DbError {
                code: "db_writer_busy",
                ..
            })
        ));
        drop(writer);
    }
    use crate::test_support::TestTempDir;
    use crate::{
        authority::fixture_sender,
        core::{
            endpoint::fixture_target,
            message::{body_hash, SendCommand, TraceSpec},
            submission::Submission,
        },
    };
    use sqlx::{Connection, Row};

    pub(super) fn temp() -> TestTempDir {
        TestTempDir::new()
    }
    pub(super) fn identity() -> StoreIdentity {
        StoreIdentity {
            backend_host_id: "host".into(),
            zynk_instance_id: "instance".into(),
        }
    }
    fn bound(writer: &Writer) -> BoundSend {
        BoundSend {
            source: fixture_sender("a", Some("pi")),
            target: fixture_target("b"),
            input: Submission {
                command: SendCommand::ZynkSend,
                request_id: writer.epoch().issue().unwrap(),
                body: "pure body café\nline two".into(),
                message_type: Some("review".into()),
                trace: Some(TraceSpec::Explicit("trace-A".into())),
                force: false,
                retry_only: false,
            },
        }
    }

    #[tokio::test]
    async fn one_transaction_records_body_hash_trace_fts_and_attempt_before_io() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start_with_model(
            &path,
            identity(),
            "test-namespace".into(),
            EmbeddingModel::Fake,
        )
        .await
        .unwrap();
        let send = bound(&writer);
        let result = writer
            .fixture_admit(Arc::new(send.clone()))
            .await
            .expect("persisted admission must precede any adapter I/O");
        let Admission::New(record) = result else {
            panic!("first current-epoch request must own a new attempt")
        };
        let mut reader = super::super::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let row =
            sqlx::query("SELECT body,body_hash,meta_json,protocol_json FROM messages WHERE id=?")
                .bind(&record.persisted.message_id)
                .fetch_one(&mut reader)
                .await
                .unwrap();
        assert_eq!(row.get::<String, _>("body"), send.input.body);
        assert_eq!(
            row.get::<String, _>("body_hash"),
            body_hash(&send.input.body)
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&row.get::<String, _>("meta_json")).unwrap(),
            serde_json::json!({"trace_id":"trace-A"})
        );
        assert!(!row.get::<String, _>("protocol_json").contains("trace-A"));
        let fts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'pure'")
                .fetch_one(&mut reader)
                .await
                .unwrap();
        assert_eq!(fts, 1);
        let attempt: i64 =
            sqlx::query_scalar("SELECT count(*) FROM v4_attempts WHERE state='in_flight'")
                .fetch_one(&mut reader)
                .await
                .unwrap();
        assert_eq!(attempt, 1);
        let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM embedding_jobs")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        assert_eq!(jobs, 1);
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_events")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        assert_eq!(events, 0);
        reader.close().await.unwrap();
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn same_request_never_gets_a_second_owner_and_changed_intent_conflicts() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let send = bound(&writer);
        assert!(matches!(
            writer.fixture_admit(Arc::new(send.clone())).await.unwrap(),
            Admission::New(_)
        ));
        assert!(matches!(
            writer.fixture_admit(Arc::new(send.clone())).await.unwrap(),
            Admission::Existing(_)
        ));
        let mut changed = send.clone();
        changed.input.force = true;
        assert_eq!(
            writer
                .fixture_admit(Arc::new(changed))
                .await
                .unwrap_err()
                .code,
            "request_conflict"
        );
        let mut changed = send.clone();
        changed.input.body.push('!');
        assert_eq!(
            writer
                .fixture_admit(Arc::new(changed))
                .await
                .unwrap_err()
                .code,
            "request_conflict"
        );
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn an_absent_old_epoch_id_is_unknown_and_creates_no_message() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let mut send = bound(&writer);
        send.input.request_id = Epoch::random().unwrap().issue().unwrap();
        let Admission::Existing(value) = writer
            .fixture_admit(Arc::new(send))
            .await
            .expect("old absent ID must be unknown, not a new insert")
        else {
            panic!("old epoch obtained a new effect owner")
        };
        assert_eq!(value["error"]["code"], "delivery_unknown");
        let mut reader = super::super::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        assert_eq!(count, 0);
        reader.close().await.unwrap();
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn an_absent_current_epoch_retry_is_unknown_without_an_attempt() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let mut send = bound(&writer);
        send.input.retry_only = true;
        let Admission::Existing(value) = writer.fixture_admit(Arc::new(send)).await.unwrap() else {
            panic!("absent --retry-request obtained a new effect owner")
        };
        assert_eq!(value["error"]["code"], "delivery_unknown");
        let mut reader = super::super::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_attempts")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        assert_eq!(count, 0);
        reader.close().await.unwrap();
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn recorded_request_is_looked_up_before_a_new_run_epoch() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let send = bound(&writer);
        assert!(matches!(
            writer.fixture_admit(Arc::new(send.clone())).await.unwrap(),
            Admission::New(_)
        ));
        let old_epoch = writer.epoch().clone();
        drop(writer);
        task.join().await.unwrap();
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        assert_ne!(writer.epoch(), &old_epoch);
        let Admission::Existing(value) = writer.fixture_admit(Arc::new(send)).await.unwrap() else {
            panic!("recorded request was re-admitted after restart")
        };
        assert_eq!(value["error"]["code"], "delivery_unknown");
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn submitted_completion_is_atomic_terminal_and_idempotently_readable() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let send = bound(&writer);
        let Admission::New(record) = writer.fixture_admit(Arc::new(send.clone())).await.unwrap()
        else {
            panic!("new request")
        };
        let result = writer
            .complete(
                record.attempt_id.clone(),
                FinalOutcome::submitted(
                    crate::adapters::InputProof::fake(),
                    "2026-12-09T01:00:00Z".into(),
                ),
            )
            .await
            .expect("accepted input must commit its truthful outcome");
        assert_eq!(result["result"], "ok");
        assert_eq!(result["delivery_status"], "submitted");
        assert_eq!(result["proof"]["proof_source"], "fake.block.event+write");
        assert!(result.get("error").is_none());
        let Admission::Existing(replayed) = writer.fixture_admit(Arc::new(send)).await.unwrap()
        else {
            panic!("retyped completed request")
        };
        assert_eq!(replayed, result);
        let unchanged = writer
            .complete(record.attempt_id, FinalOutcome::unknown())
            .await
            .unwrap();
        assert_eq!(unchanged, result);
        let mut reader = super::super::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let events: i64 =
            sqlx::query_scalar("SELECT count(*) FROM delivery_events WHERE event_type='submitted'")
                .fetch_one(&mut reader)
                .await
                .unwrap();
        assert_eq!(events, 1);
        reader.close().await.unwrap();
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn m2_withheld_enter_remains_unknown_in_the_stored_and_reconciled_result() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let send = Arc::new(bound(&writer));
        let Admission::New(record) = writer.fixture_admit(send.clone()).await.unwrap() else {
            panic!("new request");
        };
        let result = writer
            .complete(record.attempt_id, FinalOutcome::unsubmitted_text())
            .await
            .unwrap();
        assert_eq!(result["error"]["code"], "delivery_unknown");
        assert_eq!(result["error"]["context"]["effect"], "unknown");
        assert_eq!(result["error"]["context"]["enter_withheld"], true);
        assert!(result.get("submitted_at").is_none());
        assert!(result.get("proof").is_none());
        assert_eq!(
            writer
                .reconciliation(send.source.clone(), send.input.request_id.clone())
                .await
                .unwrap()
                .value,
            result
        );
        let mut read = super::super::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let state: (String, String) =
            sqlx::query_as("SELECT state,error_code FROM v4_attempts WHERE request_id=?")
                .bind(send.input.request_id.as_str())
                .fetch_one(&mut read)
                .await
                .unwrap();
        assert_eq!(state, ("unknown".into(), "delivery_unknown".into()));
        read.close().await.unwrap();
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn g2_m7_write_once_force_audit_survives_recovery_and_preserves_body_and_index() {
        use crate::adapters::ProgramStatus;
        use crate::core::embedding::EmbeddingProvider;
        use crate::store::retrieval::{query, QueryFilters, QueryMode};
        let tmp = temp();
        let path = tmp.path().join("force-audit.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let status = ProgramStatus {
            state: "blocked".into(),
            kind: Some("permission".into()),
            msg: Some("owned dialog".into()),
        };
        let mut ordinary = bound(&writer);
        ordinary.input.trace = Some(TraceSpec::Explicit("other-trace".into()));
        let Admission::New(other) = writer.fixture_admit(Arc::new(ordinary)).await.unwrap() else {
            panic!()
        };
        assert!(writer
            .persist_force_status(&other.attempt_id, status.clone(), Default::default())
            .await
            .is_err());
        let mut forced = bound(&writer);
        forced.input.force = true;
        let original = forced.clone();
        let Admission::New(record) = writer.fixture_admit(Arc::new(forced)).await.unwrap() else {
            panic!()
        };
        writer.fixture_sql("UPDATE messages SET meta_json=json_set(meta_json,'$.additive',json('{ \"retain\": [7, true] }')) WHERE id=(SELECT message_id FROM v4_attempts WHERE force=1)").await.unwrap();
        let mut read = crate::store::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let query_data="SELECT body,body_hash,protocol_json,json_extract(meta_json,'$.trace_id'),json_extract(meta_json,'$.additive') FROM messages WHERE id=?";
        let before: (String, String, String, String, String) = sqlx::query_as(query_data)
            .bind(&record.persisted.message_id)
            .fetch_one(&mut read)
            .await
            .unwrap();
        writer
            .persist_force_status(&record.attempt_id, status.clone(), Default::default())
            .await
            .unwrap();
        assert!(writer
            .persist_force_status(
                &record.attempt_id,
                ProgramStatus {
                    msg: Some("changed".into()),
                    ..status.clone()
                },
                Default::default(),
            )
            .await
            .is_err());
        let after: (String, String, String, String, String) = sqlx::query_as(query_data)
            .bind(&record.persisted.message_id)
            .fetch_one(&mut read)
            .await
            .unwrap();
        assert_eq!(before, after);
        let projected = serde_json::to_value(&status).unwrap();
        let Admission::Existing(pending) = writer
            .fixture_admit(Arc::new(original.clone()))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(pending["status_override"], projected);
        let thread = crate::store::history::thread(&mut read, "ns", &record.persisted.message_id)
            .await
            .unwrap();
        assert_eq!(
            thread
                .messages
                .unwrap()
                .iter()
                .find(|entry| entry.message_id == record.persisted.message_id)
                .unwrap()
                .status_override
                .as_ref(),
            Some(&status)
        );
        let found = query(
            &mut read,
            "pure",
            QueryFilters {
                trace_id: Some("trace-A".into()),
                ..Default::default()
            },
            QueryMode::Fts,
            EmbeddingProvider::Off,
            None,
        )
        .await
        .results
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].message_id, record.persisted.message_id);
        assert_eq!(found[0].status_override.as_ref(), Some(&status));
        read.close().await.unwrap();
        // Deliberately never complete the attempt. The normal open path
        // records an unknown transition from the durable pre-input audit.
        drop(writer);
        task.join().await.unwrap();
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let retry = writer
            .reconciliation(original.source, original.input.request_id)
            .await
            .unwrap();
        assert_eq!(retry.value["error"]["code"], "delivery_unknown");
        assert_eq!(retry.value["status_override"], projected);
        assert!(writer
            .persist_force_status(&record.attempt_id, status, Default::default())
            .await
            .is_err());
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn recovery_marks_interrupted_attempts_unknown_without_input_replay() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let send = bound(&writer);
        let request_id = send.input.request_id.as_str().to_string();
        assert!(matches!(
            writer.fixture_admit(Arc::new(send)).await.unwrap(),
            Admission::New(_)
        ));
        drop(writer);
        task.join().await.unwrap();
        let mut reader = super::super::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM v4_attempts WHERE request_id=?")
            .bind(&request_id)
            .fetch_one(&mut reader)
            .await
            .unwrap();
        assert_eq!(state, "in_flight");
        reader.close().await.unwrap();
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let mut reader = super::super::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM v4_attempts WHERE request_id=?")
            .bind(&request_id)
            .fetch_one(&mut reader)
            .await
            .unwrap();
        assert_eq!(
            state, "unknown",
            "interrupted attempts are never inferred failed from age"
        );
        let events: i64 =
            sqlx::query_scalar("SELECT count(*) FROM delivery_events WHERE event_type='unknown'")
                .fetch_one(&mut reader)
                .await
                .unwrap();
        assert_eq!(events, 1);
        reader.close().await.unwrap();
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn recovery_never_turns_recent_or_old_attempts_into_definite_failure() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let first = bound(&writer);
        let second = bound(&writer);
        let epoch = writer.epoch().clone();
        drop(writer);
        task.join().await.unwrap();
        let mut store = Store::open(&path, &identity()).await.unwrap();
        let context = WriterContext {
            identity: identity(),
            namespace: "ns".into(),
            epoch,
            model: EmbeddingModel::Off,
            admission_barrier: Default::default(),
        };
        for (send, at) in [
            (&first, "2000-01-01T00:00:00Z"),
            (&second, "2099-01-01T00:00:00Z"),
        ] {
            assert!(matches!(
                admit_new(&mut store.connection, &context, send, at, || false)
                    .await
                    .unwrap(),
                Admission::New(_)
            ));
        }
        store.close().await.unwrap();
        for _ in 0..2 {
            let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
            let mut reader = super::super::db::open_query_readonly_at(&path)
                .await
                .unwrap();
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM v4_attempts WHERE state='unknown'"
                )
                .fetch_one(&mut reader)
                .await
                .unwrap(),
                2
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM delivery_events WHERE event_type='unknown'"
                )
                .fetch_one(&mut reader)
                .await
                .unwrap(),
                2
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM delivery_events WHERE event_type='failed'"
                )
                .fetch_one(&mut reader)
                .await
                .unwrap(),
                0
            );
            assert!(
                matches!(writer.fixture_admit(Arc::new(first.clone())).await.unwrap(),Admission::Existing(value) if value["error"]["code"]=="delivery_unknown")
            );
            reader.close().await.unwrap();
            drop(writer);
            task.join().await.unwrap();
        }
    }

    #[tokio::test]
    async fn endpoint_pair_selects_the_reply_parent_and_inherited_trace() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let first = bound(&writer);
        let Admission::New(first_record) = writer.fixture_admit(Arc::new(first)).await.unwrap()
        else {
            panic!("first request")
        };
        let mut unrelated = bound(&writer);
        unrelated.source = fixture_sender("c", Some("pi"));
        unrelated.input.trace = Some(TraceSpec::Explicit("trace-C".into()));
        let Admission::New(unrelated_record) =
            writer.fixture_admit(Arc::new(unrelated)).await.unwrap()
        else {
            panic!("unrelated request")
        };
        let mut reply = bound(&writer);
        reply.source = fixture_sender("b", Some("pi"));
        reply.target = fixture_target("a");
        reply.input.command = SendCommand::ZynkReply;
        reply.input.trace = Some(TraceSpec::Inherit);
        let Admission::New(reply_record) = writer.fixture_admit(Arc::new(reply)).await.unwrap()
        else {
            panic!("reply request")
        };
        let mut reader = super::super::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let parent: Option<String> =
            sqlx::query_scalar("SELECT derived_parent_id FROM messages WHERE id=?")
                .bind(&reply_record.persisted.message_id)
                .fetch_one(&mut reader)
                .await
                .unwrap();
        assert_eq!(
            parent.as_deref(),
            Some(first_record.persisted.message_id.as_str()),
            "same-label helper C must never become the parent of B's reply to A"
        );
        assert_eq!(reply_record.persisted.trace_id.as_deref(), Some("trace-A"));
        assert_eq!(
            reply_record.persisted.conversation_id,
            first_record.persisted.conversation_id
        );
        assert_ne!(
            reply_record.persisted.conversation_id,
            unrelated_record.persisted.conversation_id
        );
        let mut next = bound(&writer);
        next.input.trace = Some(TraceSpec::Inherit);
        let Admission::New(next_record) = writer.fixture_admit(Arc::new(next)).await.unwrap()
        else {
            panic!("next request")
        };
        let parent: Option<String> =
            sqlx::query_scalar("SELECT derived_parent_id FROM messages WHERE id=?")
                .bind(&next_record.persisted.message_id)
                .fetch_one(&mut reader)
                .await
                .unwrap();
        assert_eq!(
            parent.as_deref(),
            Some(reply_record.persisted.message_id.as_str())
        );
        assert_eq!(next_record.persisted.trace_id.as_deref(), Some("trace-A"));
        reader.close().await.unwrap();
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn an_endpoint_without_a_counterparty_message_inherits_no_trace() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let first = bound(&writer);
        writer.fixture_admit(Arc::new(first)).await.unwrap();
        let mut other = bound(&writer);
        other.source = fixture_sender("c", Some("pi"));
        other.target = fixture_target("d");
        other.input.trace = Some(TraceSpec::Inherit);
        let Admission::New(record) = writer.fixture_admit(Arc::new(other)).await.unwrap() else {
            panic!("unrelated request")
        };
        let mut reader = super::super::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let parent: Option<String> =
            sqlx::query_scalar("SELECT derived_parent_id FROM messages WHERE id=?")
                .bind(&record.persisted.message_id)
                .fetch_one(&mut reader)
                .await
                .unwrap();
        assert!(
            parent.is_none(),
            "a same-label message from another pair is not a parent"
        );
        assert!(record.persisted.trace_id.is_none());
        reader.close().await.unwrap();
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn default_embedding_off_creates_no_jobs_or_lazy_vec_table() {
        let temp = temp();
        let path = temp.path().join("messages.db");
        let (writer, task) = Writer::start(&path, identity(), "ns".into()).await.unwrap();
        let send = bound(&writer);
        assert!(matches!(
            writer.fixture_admit(Arc::new(send)).await.unwrap(),
            Admission::New(_)
        ));
        let mut reader = super::super::db::open_query_readonly_at(&path)
            .await
            .unwrap();
        let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM embedding_jobs")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        assert_eq!(jobs, 0, "off must never enqueue hash/random embeddings");
        let vec_tables: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND sql LIKE '%USING vec0%'",
        )
        .fetch_one(&mut reader)
        .await
        .unwrap();
        assert_eq!(vec_tables, 0);
        reader.close().await.unwrap();
        drop(writer);
        task.join().await.unwrap();
    }
}
