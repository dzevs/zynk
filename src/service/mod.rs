use crate::{
    adapters::{DeliveryBackend, InputResult, ProgramStatus},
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
        writer::{Admission, AttemptRecord, FinalOutcome, Writer},
    },
};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::{oneshot, Semaphore},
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
        let deadline = Instant::now() + TARGET_SLOT_LIMIT;
        let permit = self.workers.clone().try_acquire_owned();
        let key = send.target.key().anchor_id();
        let slot = {
            let mut active = self.active.lock().map_err(|_| internal())?;
            if permit.is_ok() && active.insert(key.clone()) {
                Some(Slot {
                    active: self.active.clone(),
                    key,
                })
            } else {
                None
            }
        };
        let Some(slot) = slot else {
            return finish(
                &self.writer,
                &record,
                FinalOutcome::Failed(SendError {
                    code: "overloaded".into(),
                    message: "target busy or adapter worker limit reached; retry explicitly".into(),
                    context: Some(serde_json::json!({"target_busy":true})),
                }),
                deadline,
            )
            .await;
        };
        let permit = permit.map_err(|_| internal())?;
        let adapter = self.adapter.clone();
        let writer = self.writer.clone();
        let text = if is_agent_target(send.target.party()) {
            let header = render_message_header(
                send.source.party(),
                send.target.party(),
                &record.persisted,
                send.input.message_type.as_deref(),
                &self.header,
                display_home().as_deref(),
            );
            prepend_header(&header, &send.input.body)
        } else {
            send.input.body.clone()
        };
        let (reply, receive) = oneshot::channel();
        let recovery = record.recovery.clone();
        let attempt_id = record.attempt_id.clone();
        let observed = Arc::new(Mutex::new(None));
        let worker_observation = observed.clone();
        let stopped = {
            let mut supervisor = self.supervisor.lock().map_err(|_| internal())?;
            if !supervisor.accepting {
                Some((writer, record, slot, permit))
            } else {
                while supervisor.jobs.try_join_next().is_some() {}
                supervisor.jobs.spawn(async move {
                    let observed = worker_observation;
                    let mut action = JoinSet::new();
                    let observation = observed.clone();
                    action.spawn(async move {
                        deliver(adapter, send, text, observation, deadline).await
                    });
                    let outcome = match timeout_at(deadline, action.join_next()).await {
                        Ok(Some(Ok(outcome))) => outcome,
                        _ => {
                            action.abort_all();
                            match observed.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                                Some(status) => FinalOutcome::UnknownWithOverride(status),
                                None => FinalOutcome::Unknown,
                            }
                        }
                    };
                    let result = finish(&writer, &record, outcome, deadline).await;
                    drop(slot);
                    drop(permit);
                    let _ = reply.send(result);
                });
                None
            }
        };
        if let Some((writer, record, slot, permit)) = stopped {
            drop(slot);
            drop(permit);
            return finish(
                &writer,
                &record,
                FinalOutcome::Failed(SendError {
                    code: "shutting_down".into(),
                    message: "daemon stopped admission before input".into(),
                    context: None,
                }),
                deadline,
            )
            .await;
        }
        match receive.await {
            Ok(result) => result,
            Err(_) => {
                let mut recovery = recovery;
                let status = observed.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let outcome = match status {
                    Some(status) => {
                        recovery["status_override"] = serde_json::to_value(&status)
                            .map_err(|e| DbError::new("json_encode_failed", e.to_string()))?;
                        FinalOutcome::UnknownWithOverride(status)
                    }
                    None => FinalOutcome::Unknown,
                };
                let _ = self.writer.enqueue_completion(attempt_id, outcome);
                Ok(recovery)
            }
        }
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
    send: Arc<BoundSend>,
    text: String,
    observed: Arc<Mutex<Option<ProgramStatus>>>,
    deadline: Instant,
) -> FinalOutcome {
    if Instant::now() >= deadline {
        return expired();
    }
    if let Err(error) = adapter.revalidate(&send.source, &send.target).await {
        return FinalOutcome::Failed(error);
    }
    let status = adapter.status(&send.target).await.ok().flatten();
    // A status read can yield while the owner/root changes. Check that proof
    // again rather than typing under the pre-read snapshot.
    if let Err(error) = adapter.revalidate(&send.source, &send.target).await {
        return FinalOutcome::Failed(error);
    }
    if Instant::now() >= deadline {
        return expired();
    }
    let blocked = status.filter(|status| status.state == "blocked");
    if let Some(status) = &blocked {
        if !send.input.force {
            return FinalOutcome::Failed(SendError {
                code: "agent_blocked".into(),
                message: format!(
                    "{} is blocked ({}): {}; retry once the user has answered",
                    send.target.key().address(),
                    escape_metadata(status.kind.as_deref().unwrap_or("unspecified")),
                    escape_metadata(status.msg.as_deref().unwrap_or("waiting for the user"))
                ),
                context: Some(
                    serde_json::json!({"target":send.target.key().address(),"kind":status.kind}),
                ),
            });
        }
        *observed.lock().unwrap_or_else(|e| e.into_inner()) = blocked.clone();
    }
    match adapter.input(&send, text).await {
        InputResult::Accepted(proof) => FinalOutcome::Submitted {
            proof,
            submitted_at: now_rfc3339(),
            status_override: blocked,
        },
        InputResult::Refused(error) if error.code != "delivery_unknown" => {
            FinalOutcome::Failed(error)
        }
        _ => match blocked {
            Some(status) => FinalOutcome::UnknownWithOverride(status),
            None => FinalOutcome::Unknown,
        },
    }
}

fn expired() -> FinalOutcome {
    FinalOutcome::Failed(SendError {
        code: "deadline_exceeded".into(),
        message: "attempt expired before input; nothing was typed".into(),
        context: None,
    })
}

async fn finish(
    writer: &Writer,
    record: &AttemptRecord,
    outcome: FinalOutcome,
    deadline: Instant,
) -> Result<serde_json::Value, DbError> {
    let mut unknown = record.recovery.clone();
    let overridden = match &outcome {
        FinalOutcome::Submitted {
            status_override, ..
        } => status_override.as_ref(),
        FinalOutcome::UnknownWithOverride(status) => Some(status),
        _ => None,
    };
    if let Some(status) = overridden {
        unknown["status_override"] = serde_json::to_value(status)
            .map_err(|e| DbError::new("json_encode_failed", e.to_string()))?;
    }
    // Enqueue independently of the waiting caller. A dropped receiver never
    // cancels outcome persistence or re-dispatches input.
    let completion = match writer.enqueue_completion(record.attempt_id.clone(), outcome) {
        Ok(completion) => completion,
        Err(_) => return Ok(unknown),
    };
    match timeout_at(deadline, completion).await {
        Ok(Ok(Ok(value))) => Ok(value),
        _ => Ok(unknown),
    }
}

pub mod embedding;
#[cfg(test)]
mod tests;
