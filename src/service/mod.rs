use crate::{
    adapters::{DeliveryBackend, InputEffect, InputPolicy, InputResult, ProgramStatus},
    core::{
        header::{
            display_home, escape_metadata, is_agent_target, prepend_header, render_message_header,
        },
        header_config::HeaderConfig,
        message::{now_rfc3339, SendError},
        submission::BoundSend,
        TARGET_SLOT_LIMIT,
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
    sync::{oneshot, Semaphore, TryAcquireError},
    task::JoinSet,
    time::{timeout_at, Instant},
};

pub mod daemon;
mod socket;

const MAX_ACTIVE: usize = 32;

struct Supervisor {
    accepting: bool,
    jobs: JoinSet<()>,
}

struct Slot {
    active: Arc<Mutex<HashSet<String>>>,
    key: String,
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
    pub writer: Writer,
    adapter: Arc<A>,
    header: HeaderConfig,
    active: Arc<Mutex<HashSet<String>>>,
    workers: Arc<Semaphore>,
    supervisor: Mutex<Supervisor>,
    peer: Option<Arc<dyn crate::bridge::PeerClient>>,
}

impl<A: DeliveryBackend> Engine<A> {
    pub fn new(writer: Writer, adapter: Arc<A>, header: HeaderConfig) -> Self {
        Self {
            writer,
            adapter,
            header,
            active: Arc::new(Mutex::new(HashSet::new())),
            workers: Arc::new(Semaphore::new(MAX_ACTIVE)),
            supervisor: Mutex::new(Supervisor {
                accepting: true,
                jobs: JoinSet::new(),
            }),
            peer: None,
        }
    }

    pub async fn submit(&self, send: BoundSend) -> Result<serde_json::Value, DbError> {
        let mut send = send;
        send.source
            .validate_policy()
            .map_err(|e| DbError::new("sender_identity_unverified", e.message))?;
        send.source = send
            .source
            .constrain_hints(&send.input.hints)
            .map_err(|e| DbError::new("caller_identity_conflict", e.message))?;
        if !self.supervisor.lock().map_err(|_| internal())?.accepting {
            return Err(DbError::new(
                "shutting_down",
                "daemon is not accepting new attempts",
            ));
        }
        let send = Arc::new(send);
        let record = match self.writer.admit(send.clone()).await? {
            Admission::Existing(value) => return Ok(value),
            Admission::New(record) => record,
        };
        let work = match record.peer.clone() {
            Some(copy) => peers::Work::Origin(send, copy),
            None => peers::Work::Local(send),
        };
        self.execute(work, record).await
    }

    async fn execute(
        &self,
        work: peers::Work,
        mut record: AttemptRecord,
    ) -> Result<serde_json::Value, DbError> {
        let send = Arc::new(work);
        let deadline = Instant::now() + TARGET_SLOT_LIMIT;
        let observed = Arc::new(Mutex::new(Observation::default()));
        let pending = PendingCompletion {
            slot: Some(record.take_completion()?),
            attempt_id: record.attempt_id.clone(),
            observed: observed.clone(),
        };
        let permit = match self.workers.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(TryAcquireError::Closed) => {
                return Ok(pending
                    .finish(record.recovery, shutting_down(), deadline)
                    .await);
            }
            Err(TryAcquireError::NoPermits) => {
                return Ok(pending.finish(record.recovery, busy(), deadline).await);
            }
        };
        let key = send.target().key().anchor_id();
        let slot = {
            let mut active = self.active.lock().map_err(|_| internal())?;
            if active.insert(key.clone()) {
                Some(Slot {
                    active: self.active.clone(),
                    key,
                })
            } else {
                None
            }
        };
        let Some(slot) = slot else {
            drop(permit);
            return Ok(pending.finish(record.recovery, busy(), deadline).await);
        };
        let adapter = self.adapter.clone();
        let text = if matches!(&*send, peers::Work::Origin(..)) {
            String::new()
        } else if is_agent_target(send.target().party()) {
            let header = render_message_header(
                send.from(),
                send.target().party(),
                &record.persisted,
                send.message_type(),
                &self.header,
                display_home().as_deref(),
            );
            prepend_header(&header, send.body())
        } else {
            send.body().to_owned()
        };
        let (reply, receive) = oneshot::channel();
        let recovery = record.recovery.clone();
        let worker_observation = observed.clone();
        let peer = self.peer.clone();
        let writer = self.writer.clone();
        let stopped = {
            let mut supervisor = self.supervisor.lock().map_err(|_| internal())?;
            if !supervisor.accepting {
                Some((pending, record, slot, permit))
            } else {
                while supervisor.jobs.try_join_next().is_some() {}
                supervisor.jobs.spawn(async move {
                    let observed = worker_observation;
                    // Timeout drops the effect future before inspecting its
                    // phase. A separate task could race the observation.
                    let outcome = match timeout_at(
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
                    )
                    .await
                    {
                        Ok(Ok(outcome)) => outcome,
                        Ok(Err(_)) => interrupted(&observed, unavailable_before_input()),
                        Err(_) => interrupted(&observed, expired()),
                    };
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
    if let Err(error) = send.revalidate(&*adapter).await {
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
        if !start_effect(observed, deadline) {
            return expired();
        }
        return peers::outcome(peer.deliver(copy).await, &query);
    }
    let outcome = match adapter
        .attempt(send.source(), send.target(), text, &policy, deadline)
        .await
    {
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
        if let Some(status) = status.filter(|status| status.state == "blocked") {
            const STATUS_AUDIT_BYTES: usize = 4096;
            const STATUS_KIND_BYTES: usize = 128;
            let kind = status
                .kind
                .as_deref()
                .map(escape_metadata)
                .filter(|kind| kind.len() <= STATUS_KIND_BYTES);
            if !send.force() {
                let detail = match status.msg.as_deref() {
                    Some(msg)
                        if crate::core::frame::encode_json(&msg, STATUS_AUDIT_BYTES).is_ok() =>
                    {
                        msg
                    }
                    Some(_) => "waiting for the user; status detail exceeded its budget",
                    None => "waiting for the user",
                };
                return Err(SendError {
                    code: "agent_blocked".into(),
                    message: format!(
                        "{} is blocked ({}): {}; retry once the user has answered",
                        send.target().key().address(),
                        kind.as_deref().unwrap_or("unspecified"),
                        escape_metadata(detail)
                    ),
                    context: Some(
                        serde_json::json!({"target":send.target().key().address(),"kind":kind}),
                    ),
                });
            }
            let safe = ProgramStatus {
                state: "blocked".into(),
                kind,
                msg: status.msg.as_deref().map(escape_metadata),
            };
            let bounded = crate::core::frame::encode_json(&safe, STATUS_AUDIT_BYTES).is_ok();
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
                        serde_json::json!({"status_metadata_exceeded":true,"status_limit_bytes":STATUS_AUDIT_BYTES}),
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
        Ok(observed.effect.clone())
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
        message: "target busy or adapter worker limit reached; retry explicitly".into(),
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
fn start_effect(observed: &Mutex<Observation>, deadline: Instant) -> bool {
    let observed = observed.lock().unwrap_or_else(|e| e.into_inner());
    if Instant::now() >= deadline {
        return false;
    }
    observed.effect.mark_written();
    true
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
