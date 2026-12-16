use crate::{
    adapters::{DeliveryBackend, InputEffect, InputPolicy, InputResult, ProgramStatus},
    core::{
        header::{
            display_home, escape_metadata, is_agent_target, prepend_header,
            render_message_header_with_labels, uncontested_reply_name, HeaderLabels,
        },
        header_config::HeaderConfig,
        message::{now_rfc3339, SendError},
        submission::BoundSend,
        CALL_LIMIT, TARGET_SLOT_LIMIT,
    },
    store::{
        db::DbError,
        writer::{Admission, AttemptAudit, AttemptRecord, CompletionSlot, FinalOutcome, Writer},
    },
};
use std::{
    collections::HashSet,
    future::{poll_fn, Future},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Arc, Mutex, OnceLock},
};
use tokio::{
    sync::{oneshot, Semaphore},
    task::JoinSet,
    time::{timeout_at, Instant},
};

pub mod daemon;
#[cfg(test)]
mod test_polling;
#[cfg(test)]
pub(crate) use test_polling::PollControl;
mod admission;
mod link;
mod peer_wire;
mod socket;

const MAX_ACTIVE: usize = 32;

struct Supervisor {
    accepting: bool,
    jobs: JoinSet<()>,
}

struct Slot {
    active: Arc<Mutex<HashSet<String>>>,
    key: String,
    _target: tokio::sync::OwnedSemaphorePermit,
}

#[derive(Default)]
struct Observation {
    effect: InputEffect,
    status_unavailable: bool,
    force_committed: Arc<OnceLock<ProgramStatus>>,
}

impl Observation {
    fn audit(&self) -> AttemptAudit {
        AttemptAudit {
            status_unavailable: self.status_unavailable,
            status_override: self.force_committed.get().cloned(),
        }
    }
}

struct PendingCompletion {
    slot: Option<CompletionSlot>,
    attempt_id: String,
    observed: Arc<Mutex<Observation>>,
}

impl PendingCompletion {
    async fn finish(
        mut self,
        recovery: serde_json::Value,
        outcome: FinalOutcome,
        deadline: Instant,
    ) -> serde_json::Value {
        let fallback = outcome.without_persistence(recovery);
        let Some(slot) = self.slot.take() else {
            return fallback;
        };
        let completion = slot.enqueue(std::mem::take(&mut self.attempt_id), outcome);
        match timeout_at(deadline, completion).await {
            Ok(Ok(Ok(value))) => value,
            _ => fallback,
        }
    }
}

impl Drop for PendingCompletion {
    fn drop(&mut self) {
        // Cancellation still hands the observation to the sole writer,
        // without relying on a surviving client or ordinary queue capacity.
        if let Some(slot) = self.slot.take() {
            let outcome = interrupted(&self.observed, unavailable_before_input());
            drop(slot.enqueue(std::mem::take(&mut self.attempt_id), outcome));
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // Even poisoning must not retain a target forever.
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

pub struct Engine<A> {
    #[cfg(test)]
    effect_polls: test_polling::Pacer,
    #[cfg(test)]
    admission_waiting: tokio::sync::watch::Sender<usize>,
    pub writer: Writer,
    adapter: Arc<A>,
    header: HeaderConfig,
    peer_label: Option<String>,
    active: Arc<Mutex<HashSet<String>>>,
    workers: Arc<Semaphore>,
    queues: admission::Queues,
    admission_stop: tokio::sync::watch::Sender<bool>,
    supervisor: Mutex<Supervisor>,
    peer: Option<Arc<dyn crate::bridge::PeerClient>>,
}

impl<A: DeliveryBackend> Engine<A> {
    #[cfg(test)]
    pub(crate) fn fixture_effect_polls(&self) -> PollControl {
        PollControl {
            held: self.effect_polls.held.clone(),
            deadline: self.effect_polls.deadline.subscribe(),
            completed: self.effect_polls.completed.subscribe(),
            active: self.active.clone(),
        }
    }

    pub fn new(writer: Writer, adapter: Arc<A>, header: HeaderConfig) -> Self {
        Self {
            #[cfg(test)]
            effect_polls: test_polling::Pacer::default(),
            #[cfg(test)]
            admission_waiting: tokio::sync::watch::channel(0).0,
            writer,
            adapter,
            header,
            peer_label: None,
            active: Arc::new(Mutex::new(HashSet::new())),
            workers: Arc::new(Semaphore::new(MAX_ACTIVE)),
            queues: admission::Queues::default(),
            admission_stop: tokio::sync::watch::channel(false).0,
            supervisor: Mutex::new(Supervisor {
                accepting: true,
                jobs: JoinSet::new(),
            }),
            peer: None,
        }
    }

    #[cfg(test)]
    fn fixture_admission_waiting(&self) -> tokio::sync::watch::Receiver<usize> {
        self.admission_waiting.subscribe()
    }
    #[cfg(test)]
    async fn fixture_submit_before(
        &self,
        send: BoundSend,
        deadline: Instant,
    ) -> Result<serde_json::Value, DbError> {
        self.submit_with_deadline(send, deadline).await
    }

    pub(crate) fn with_peer_label(mut self, label: Option<String>) -> Self {
        self.peer_label = label;
        self
    }

    pub async fn submit(&self, send: BoundSend) -> Result<serde_json::Value, DbError> {
        self.submit_with_deadline(send, Instant::now() + CALL_LIMIT)
            .await
    }

    pub(crate) async fn submit_with_deadline(
        &self,
        send: BoundSend,
        call_deadline: Instant,
    ) -> Result<serde_json::Value, DbError> {
        let budget = admission::Budget::call(call_deadline);
        send.source
            .validate_policy()
            .map_err(|e| DbError::new("sender_identity_unverified", e.message))?;
        if !self.supervisor.lock().map_err(|_| internal())?.accepting {
            return Err(DbError::new(
                "shutting_down",
                "daemon is not accepting new attempts",
            ));
        }
        if send.source.endpoint().backend_host_id != send.target.key().backend_host_id {
            use crate::{
                bridge::PeerDestination,
                store::writer::{OriginAdmission, OriginDraft},
            };
            let target =
                PeerDestination::checked(send.target.key().clone(), send.target.party().clone())
                    .map_err(|message| DbError::new("target_identity_unverified", message))?;
            let selector = target.key().address();
            let draft = OriginDraft {
                source: send.source,
                selector,
                input: send.input,
            };
            return match self.writer.prepare_origin(draft).await? {
                OriginAdmission::Existing(value) => Ok(value),
                OriginAdmission::New(prepared) => {
                    self.submit_origin(prepared, target, budget).await
                }
            };
        }
        let send = Arc::new(send);
        let record = match self.writer.admit(send.clone()).await? {
            Admission::Existing(value) => return Ok(value),
            Admission::New(record) => record,
        };
        self.execute(peers::Work::Local(send), record, budget).await
    }

    #[cfg(test)]
    pub(crate) async fn submit_prepared(
        &self,
        prepared: crate::store::writer::PreparedOrigin,
        target: crate::bridge::PeerDestination,
    ) -> Result<serde_json::Value, DbError> {
        self.submit_origin(
            prepared,
            target,
            admission::Budget::call(Instant::now() + CALL_LIMIT),
        )
        .await
    }

    async fn submit_origin(
        &self,
        prepared: crate::store::writer::PreparedOrigin,
        target: crate::bridge::PeerDestination,
        budget: admission::Budget,
    ) -> Result<serde_json::Value, DbError> {
        let source = Arc::new(prepared.source().clone());
        let record = self.writer.seal_origin(prepared, target).await?;
        let copy = record.peer.clone().ok_or_else(internal)?;
        self.execute(peers::Work::Origin(source, copy), record, budget)
            .await
    }

    pub async fn submit_prepared_exchange(
        &self,
        prepared: crate::store::writer::PreparedOrigin,
        exchange: crate::bridge::channel::ResolvedExchange,
    ) -> Result<serde_json::Value, DbError> {
        self.submit_prepared_exchange_with_deadline(prepared, exchange, Instant::now() + CALL_LIMIT)
            .await
    }

    pub(crate) async fn submit_prepared_exchange_with_deadline(
        &self,
        prepared: crate::store::writer::PreparedOrigin,
        exchange: crate::bridge::channel::ResolvedExchange,
        call_deadline: Instant,
    ) -> Result<serde_json::Value, DbError> {
        let source = Arc::new(prepared.source().clone());
        let record = self
            .writer
            .seal_origin(prepared, exchange.destination().clone())
            .await?;
        let copy = record.peer.clone().ok_or_else(internal)?;
        self.execute_until(
            peers::Work::Origin(source, copy),
            record,
            admission::Budget::peer(
                (Instant::now() + TARGET_SLOT_LIMIT)
                    .min(admission::Budget::call(call_deadline).finish),
            ),
            Some(Arc::new(peers::PreparedClient::new(exchange))),
        )
        .await
    }

    async fn execute(
        &self,
        work: peers::Work,
        record: AttemptRecord,
        budget: admission::Budget,
    ) -> Result<serde_json::Value, DbError> {
        self.execute_until(work, record, budget, self.peer.clone())
            .await
    }

    async fn execute_until(
        &self,
        work: peers::Work,
        mut record: AttemptRecord,
        budget: admission::Budget,
        peer: Option<Arc<dyn crate::bridge::PeerClient>>,
    ) -> Result<serde_json::Value, DbError> {
        let send = Arc::new(work);
        let observed = Arc::new(Mutex::new(Observation::default()));
        let pending = PendingCompletion {
            slot: Some(record.take_completion()?),
            attempt_id: record.attempt_id.clone(),
            observed: observed.clone(),
        };
        let key = send.target_slot_key();
        let wait_started = Instant::now();
        tracing::debug!(target:"zynk::admission", request_id=send.request_id(), role=send.role(), phase="waiting", "send admission");
        let mut stop = self.admission_stop.subscribe();
        #[cfg(test)]
        let waiting = admission::Waiting::enter(&self.admission_waiting);
        let target = self.queues.target(&key)?;
        let admitted = async {
            let target = admission::acquire(target, &mut stop, budget.wait).await?;
            let worker = admission::acquire(self.workers.clone(), &mut stop, budget.wait).await?;
            Ok::<_, admission::Refusal>((target, worker))
        }
        .await;
        #[cfg(test)]
        drop(waiting);
        let (target, permit) = match admitted {
            Ok(leases) => leases,
            Err(reason) => {
                let outcome = match reason {
                    admission::Refusal::Expired => busy(),
                    admission::Refusal::Stopped => shutting_down(),
                };
                return Ok(pending
                    .finish(record.recovery, outcome, budget.finish)
                    .await);
            }
        };
        tracing::debug!(target:"zynk::admission", request_id=send.request_id(), role=send.role(), phase="admitted", waited_us=wait_started.elapsed().as_micros() as u64, "send admission");
        let deadline = budget.attempt();
        let slot = {
            let mut active = self.active.lock().map_err(|_| internal())?;
            if !active.insert(key.clone()) {
                return Err(internal());
            }
            Slot {
                active: self.active.clone(),
                key,
                _target: target,
            }
        };
        let adapter = self.adapter.clone();
        let text = if matches!(&*send, peers::Work::Origin(..)) {
            String::new()
        } else if is_agent_target(send.target_party()) {
            let remote = self.peer_label.as_deref().and_then(|name| {
                let target = send.local_target()?;
                let block = send.from().endpoint.as_deref()?;
                uncontested_reply_name(name, &target.key().backend_host_id, block, |address| {
                    target.catalog_address_is_free(address)
                })
            });
            let header = render_message_header_with_labels(
                send.from(),
                send.target_party(),
                &record.persisted,
                send.message_type(),
                &self.header,
                display_home().as_deref(),
                HeaderLabels {
                    remote,
                    from: send.sender_label(),
                    to: send.target_label(),
                },
            );
            prepend_header(&header, send.body())
        } else {
            send.body().to_owned()
        };
        let (reply, receive) = oneshot::channel();
        let recovery = record.recovery.clone();
        let worker_observation = observed.clone();
        let writer = self.writer.clone();
        let stopped = {
            let mut supervisor = self.supervisor.lock().map_err(|_| internal())?;
            if !supervisor.accepting {
                Some((pending, record, slot, permit))
            } else {
                while supervisor.jobs.try_join_next().is_some() {}
                #[cfg(test)]
                let effect_polls = self.effect_polls.clone();
                supervisor.jobs.spawn(async move {
                    let observed = worker_observation;
                    // Timeout drops the effect future before inspecting its
                    // phase. A separate task could race the observation.
                    let action = timeout_at(
                        deadline,
                        catch_action(deliver(
                            adapter,
                            text,
                            EffectGate {
                                send: &send,
                                record: &record,
                                observed: &observed,
                                deadline,
                                writer: &writer,
                            },
                            peer,
                        )),
                    );
                    #[cfg(test)]
                    let action = effect_polls.wait(action, deadline);
                    let outcome = match action.await {
                        Ok(Ok(outcome)) => outcome,
                        Ok(Err(_)) => interrupted(&observed, unavailable_before_input()),
                        Err(_) => interrupted(&observed, expired()),
                    };
                    #[cfg(test)]
                    effect_polls
                        .completed
                        .send_replace(Some(outcome.fixture_state()));
                    let result = pending.finish(record.recovery, outcome, deadline).await;
                    drop(slot);
                    drop(permit);
                    let _ = reply.send(result);
                });
                None
            }
        };
        if let Some((pending, record, slot, permit)) = stopped {
            drop(slot);
            drop(permit);
            return Ok(pending
                .finish(record.recovery, shutting_down(), deadline)
                .await);
        }
        Ok(receive.await.unwrap_or_else(|_| {
            interrupted(&observed, unavailable_before_input()).without_persistence(recovery)
        }))
    }

    pub async fn shutdown(&self) -> Result<(), DbError> {
        let mut jobs = {
            let mut supervisor = self.supervisor.lock().map_err(|_| internal())?;
            supervisor.accepting = false;
            self.admission_stop.send_replace(true);
            self.workers.close();
            std::mem::take(&mut supervisor.jobs)
        };
        let deadline = Instant::now() + TARGET_SLOT_LIMIT;
        while !jobs.is_empty() {
            if timeout_at(deadline, jobs.join_next()).await.is_err() {
                jobs.abort_all();
                break;
            }
        }
        Ok(())
    }
}

fn internal() -> DbError {
    DbError::new(
        "engine_unavailable",
        "attempt supervisor is unavailable; reconcile the original request",
    )
}

async fn deliver<A: DeliveryBackend>(
    adapter: Arc<A>,
    text: String,
    policy: EffectGate<'_>,
    peer: Option<Arc<dyn crate::bridge::PeerClient>>,
) -> FinalOutcome {
    let EffectGate {
        send,
        observed,
        deadline,
        ..
    } = &policy;
    let (send, observed, deadline) = (*send, *observed, *deadline);
    if Instant::now() >= deadline {
        return expired();
    }
    let started = Instant::now();
    let checked = send.revalidate(&*adapter).await;
    tracing::debug!(target:"zynk::rex_phase", request_id=send.request_id(), role=send.role(), phase="revalidate", elapsed_us=started.elapsed().as_micros() as u64, ok=checked.is_ok(), "Rex send phase");
    if let Err(error) = checked {
        return FinalOutcome::engine_refused(error);
    }
    if let peers::Work::Origin(_, copy) = send {
        let Some(peer) = peer else {
            return FinalOutcome::engine_refused(SendError {
                code: "backend_host_unsupported".into(),
                message: "no backend-host peer capability is configured".into(),
                context: None,
            });
        };
        let query = match copy.query() {
            Ok(query) => query,
            Err(error) => {
                return FinalOutcome::engine_refused(SendError {
                    code: error.code.into(),
                    message: error.message,
                    context: None,
                })
            }
        };
        let copy = (**copy).clone();
        let effect = observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .effect
            .clone();
        let started = Instant::now();
        let delivered = peer.deliver(copy, deadline, effect).await;
        tracing::debug!(target:"zynk::rex_phase", request_id=send.request_id(), role=send.role(), phase="peer_delivery", elapsed_us=started.elapsed().as_micros() as u64, ok=delivered.is_ok(), "Rex send phase");
        return peers::outcome(delivered, &query);
    }
    let Some(target) = send.local_target() else {
        return unavailable_before_input();
    };
    let started = Instant::now();
    let attempted = adapter
        .attempt(send.source(), target, text, &policy, deadline)
        .await;
    tracing::debug!(target:"zynk::rex_phase", request_id=send.request_id(), role=send.role(), phase="input", elapsed_us=started.elapsed().as_micros() as u64, accepted=matches!(&attempted, InputResult::Accepted(_)), "Rex send phase");
    let outcome = match attempted {
        InputResult::Accepted(proof) => FinalOutcome::submitted(proof, now_rfc3339()),
        InputResult::BeforeInput(error) => FinalOutcome::engine_refused(error),
        InputResult::Refused(error) if error.code != "delivery_unknown" => {
            FinalOutcome::refused(error)
        }
        InputResult::UnsubmittedText => FinalOutcome::unsubmitted_text(),
        _ => FinalOutcome::unknown(),
    };
    outcome.with_audit(audit(observed))
}

struct EffectGate<'a> {
    send: &'a peers::Work,
    record: &'a AttemptRecord,
    observed: &'a Mutex<Observation>,
    deadline: Instant,
    writer: &'a Writer,
}

impl InputPolicy for EffectGate<'_> {
    fn status_unavailable(&self) {
        self.observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status_unavailable = true;
    }

    async fn before_paste(&self, status: Option<ProgramStatus>) -> Result<InputEffect, SendError> {
        let send = self.send;
        let record = self.record;
        if Instant::now() >= self.deadline {
            return Err(deadline_error());
        }
        if let Some(status) = status.filter(|status| send.force() && status.state == "blocked") {
            let kind = status.bounded_kind();
            let safe = ProgramStatus {
                state: "blocked".into(),
                kind: kind.clone().flatten(),
                msg: status.msg.as_deref().map(escape_metadata),
            };
            let bounded = kind.is_some()
                && crate::core::frame::encode_json(&safe, ProgramStatus::AUDIT_BYTES).is_ok();
            let audit = AttemptAudit {
                status_override: bounded.then(|| safe.clone()),
                ..audit(self.observed)
            };
            if !bounded
                || !audit.fits_forced_reply(
                    &record.recovery,
                    &record.persisted.runtime_session_id,
                    &record.persisted.socket_namespace,
                )
            {
                return Err(SendError {
                    code: "reply_too_large".into(),
                    message:
                        "blocked status audit cannot fit the submission reply; nothing was typed"
                            .into(),
                    context: Some(
                        serde_json::json!({"status_metadata_exceeded":true,"status_limit_bytes":ProgramStatus::AUDIT_BYTES}),
                    ),
                });
            }
            let committed = self
                .observed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .force_committed
                .clone();
            self.writer
                .persist_force_status(&record.attempt_id, safe, committed)
                .await
                .map_err(|error| SendError {
                    code: error.code.into(),
                    message: error.message,
                    context: None,
                })?;
        }
        let observed = self.observed.lock().unwrap_or_else(|e| e.into_inner());
        if Instant::now() >= self.deadline {
            return Err(deadline_error());
        }
        Ok(observed
            .effect
            .clone()
            .with_committed_override(observed.force_committed.get().cloned()))
    }
}

fn deadline_error() -> SendError {
    SendError {
        code: "deadline_exceeded".into(),
        message: "attempt expired before input; nothing was typed".into(),
        context: None,
    }
}

fn expired() -> FinalOutcome {
    FinalOutcome::engine_refused(deadline_error())
}

fn busy() -> FinalOutcome {
    FinalOutcome::engine_refused(SendError {
        code: "overloaded".into(),
        message: "target or adapter capacity did not become available within the bounded wait; nothing was typed".into(),
        context: Some(serde_json::json!({"target_busy":true})),
    })
}
fn shutting_down() -> FinalOutcome {
    FinalOutcome::engine_refused(SendError {
        code: "shutting_down".into(),
        message: "daemon stopped admission before input".into(),
        context: None,
    })
}
fn unavailable_before_input() -> FinalOutcome {
    FinalOutcome::engine_refused(SendError {
        code: "engine_unavailable".into(),
        message: "attempt was interrupted before input; nothing was typed".into(),
        context: None,
    })
}
fn interrupted(observed: &Mutex<Observation>, before_input: FinalOutcome) -> FinalOutcome {
    let observed = observed.lock().unwrap_or_else(|e| e.into_inner());
    let outcome = if observed.effect.has_written() {
        FinalOutcome::engine_unknown()
    } else {
        before_input
    };
    outcome.with_audit(observed.audit())
}
fn audit(observed: &Mutex<Observation>) -> AttemptAudit {
    observed.lock().unwrap_or_else(|e| e.into_inner()).audit()
}
async fn catch_action<T>(action: impl Future<Output = T>) -> std::thread::Result<T> {
    tokio::pin!(action);
    poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| action.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Ok),
            Err(error) => std::task::Poll::Ready(Err(error)),
        },
    )
    .await
}

pub mod embedding;
mod peers;
#[cfg(test)]
mod tests;
