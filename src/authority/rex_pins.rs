//! Negative owner evidence. No value in this module can authorize a session.
use super::{
    native::Snapshot,
    placement::{checked_tree, unverified},
    principal::TreePlacement,
    rex_owner::{classify, Classification},
};
use crate::{
    core::{endpoint::EndpointKey, message::SendError},
    store::{
        db::DbError,
        owner_pins::{OwnerPin, OwnerPins, Retirement},
        writer::Writer,
    },
};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    future::Future,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

const PENDING_LIMIT: usize = 1024;
const RETRY_BATCH: usize = 4;

#[derive(Clone, Debug, Default)]
pub(crate) struct PinStorage {
    writer: Arc<OnceLock<Writer>>,
    pending: Arc<Mutex<Pending>>,
    #[cfg(test)]
    without_writer: bool,
}

#[derive(Debug, Default)]
struct Pending {
    entries: VecDeque<(EndpointKey, OwnerPin)>,
    revision: u64,
    // There may be an omitted live owner. Freed slots do not recover that fact.
    lost_at_capacity: bool,
}

pub(crate) struct PendingPin {
    pub(crate) key: EndpointKey,
    pub(crate) owner: OwnerPin,
    pending: Arc<Mutex<Pending>>,
}

impl PendingPin {
    // Only the writer's successful reply or a native death check may call this.
    pub(crate) fn confirmed_or_dead(self) {
        if let Ok(mut pending) = self.pending.lock() {
            if let Some(index) = pending
                .entries
                .iter()
                .position(|(key, owner)| *key == self.key && *owner == self.owner)
            {
                pending.entries.remove(index);
                pending.revision = pending.revision.wrapping_add(1);
            }
        }
    }
}

/// Stages the exact observed tuple synchronously. An early return or
/// cancellation queues a non-retiring write; an admission can instead await
/// the durable result. Either way, failure leaves the negative evidence.
pub(crate) struct PinAttempt<'a> {
    storage: &'a PinStorage,
    owner: Option<PendingPin>,
    capacity_error: Option<SendError>,
}

impl PinAttempt<'_> {
    pub(crate) fn check_capacity(&self) -> Result<(), SendError> {
        match &self.capacity_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    pub(crate) async fn persist(
        mut self,
        retired: Retirement,
        deadline: Instant,
    ) -> Result<(), SendError> {
        self.check_capacity()?;
        if let Some(pin) = self.owner.take() {
            self.storage
                .request(&pin.key, OwnerPins::Remember(pin.owner), retired, deadline)
                .await?;
            pin.confirmed_or_dead();
        }
        Ok(())
    }
}

impl Drop for PinAttempt<'_> {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            self.storage.queue_observation(owner);
        }
    }
}

#[derive(Default)]
struct PendingView {
    entries: Vec<OwnerPin>,
    revision: u64,
    lost_at_capacity: bool,
}

impl PinStorage {
    #[cfg(test)]
    pub(super) fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().entries.len()
    }

    #[cfg(test)]
    pub(crate) fn fixture_without_writer() -> Self {
        Self {
            without_writer: true,
            ..Self::default()
        }
    }

    pub(crate) fn attach(&self, writer: Writer) -> Result<(), DbError> {
        self.writer.set(writer).map_err(|_| {
            DbError::new(
                "owner_pin_unavailable",
                "native owner custody writer already attached",
            )
        })
    }

    fn writer(&self) -> Result<Option<&Writer>, SendError> {
        if let Some(writer) = self.writer.get() {
            return Ok(Some(writer));
        }
        #[cfg(test)]
        if self.without_writer {
            return Ok(None);
        }
        Err(pin_unavailable("local owner pin writer is not attached"))
    }

    pub(super) async fn retirement(
        &self,
        key: &EndpointKey,
        deadline: Instant,
    ) -> Result<Retirement, SendError> {
        let Some(writer) = self.writer()? else {
            return Ok(Retirement::default());
        };
        pin_deadline(deadline, writer.owner_pin_retirement(key)).await
    }

    async fn request(
        &self,
        key: &EndpointKey,
        request: OwnerPins,
        retired: Retirement,
        deadline: Instant,
    ) -> Result<Vec<OwnerPin>, SendError> {
        let Some(writer) = self.writer()? else {
            return Ok(Vec::new());
        };
        pin_deadline(
            deadline,
            writer.owner_pins_with_retirement(key, request, retired),
        )
        .await
    }

    fn stage(&self, key: &EndpointKey, native: Snapshot) -> PinAttempt<'_> {
        let mut attempt = PinAttempt {
            storage: self,
            owner: None,
            capacity_error: None,
        };
        #[cfg(test)]
        if self.without_writer && self.writer.get().is_none() {
            return attempt;
        }
        let mut staged = || -> Result<(), SendError> {
            key.validate().map_err(pin_unavailable)?;
            let owner = OwnerPin::from_native(native).map_err(pin_error)?;
            attempt.owner = Some(PendingPin {
                key: key.clone(),
                owner,
                pending: self.pending.clone(),
            });
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| pin_unavailable("pending owner custody is unavailable"))?;
            if !pending
                .entries
                .iter()
                .any(|(entry_key, entry_owner)| entry_key == key && *entry_owner == owner)
            {
                if pending.entries.len() == PENDING_LIMIT {
                    pending.lost_at_capacity = true;
                    return Err(pin_limit());
                }
                pending.entries.push_back((key.clone(), owner));
                pending.revision = pending.revision.wrapping_add(1);
            }
            Ok(())
        };
        attempt.capacity_error = staged().err();
        attempt
    }

    /// The single production entry to native program-status classification.
    /// A caller-free retry only records a negative fact, never a sender proof.
    pub(crate) fn observe(
        &self,
        key: &EndpointKey,
        root: Snapshot,
        caller: Option<Snapshot>,
        status: &Value,
        mut inspect: impl FnMut(u32) -> Option<Snapshot>,
    ) -> Result<(Classification, PinAttempt<'_>), SendError> {
        // SAFETY: geteuid takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        let class = match classify(caller, root, uid, status, &mut inspect) {
            Ok(class) => class,
            Err(refusal) => {
                if caller.is_some() {
                    if let Ok(Classification::Agent(owner)) =
                        classify(None, root, uid, status, inspect)
                    {
                        drop(self.stage(key, owner.native));
                    }
                }
                return Err(refusal);
            }
        };
        let attempt = match &class {
            Classification::Agent(owner) => self.stage(key, owner.native),
            Classification::Plain => PinAttempt {
                storage: self,
                owner: None,
                capacity_error: None,
            },
        };
        Ok((class, attempt))
    }

    fn pending_view(&self, key: &EndpointKey) -> Result<PendingView, SendError> {
        let pending = self
            .pending
            .lock()
            .map_err(|_| pin_unavailable("pending owner custody is unavailable"))?;
        Ok(PendingView {
            entries: pending
                .entries
                .iter()
                .filter(|(scope, _)| scope == key)
                .map(|(_, owner)| *owner)
                .collect(),
            revision: pending.revision,
            lost_at_capacity: pending.lost_at_capacity,
        })
    }

    pub(super) async fn check_plain(
        &self,
        key: &EndpointKey,
        mut retirement: Option<Retirement>,
        deadline: Instant,
        mut check: impl FnMut(&[OwnerPin]) -> Result<(), SendError>,
    ) -> Result<(), SendError> {
        for _ in 0..2 {
            let before = self.pending_view(key)?;
            if !before.entries.is_empty() {
                check(&before.entries)?;
            }
            if before.lost_at_capacity {
                return Err(pin_limit());
            }
            let (request, retired) = match retirement.take() {
                Some(retired) => (OwnerPins::Refresh, retired),
                None => (OwnerPins::Lookup, Retirement::default()),
            };
            let stored = self.request(key, request, retired, deadline).await;
            let after = self.pending_view(key)?;
            if !after.entries.is_empty() {
                check(&after.entries)?;
            }
            if after.lost_at_capacity {
                return Err(pin_limit());
            }
            check(&stored?)?;
            if before.revision == after.revision {
                return Ok(());
            }
            // A pin may have committed and left memory after the SQL read.
            // Re-read once, without retiring scopes, or refuse the raced view.
        }
        Err(pin_unavailable(
            "pending owner custody changed during the plain check",
        ))
    }

    pub(crate) async fn check_plain_terminal(
        &self,
        key: &EndpointKey,
        deadline: Instant,
    ) -> Result<(), SendError> {
        self.check_plain(key, None, deadline, |pins| {
            if pins.iter().any(|pin| !pin.dead()) {
                return Err(SendError {
                    code: "target_not_found".into(),
                    message: "the plain Rex terminal still has a pinned live agent owner".into(),
                    context: Some(json!({"reason":"live_agent_owner_without_current_status"})),
                });
            }
            Ok(())
        })
        .await
    }

    fn queue_observation(&self, pin: PendingPin) {
        let result = self.writer().and_then(|writer| match writer {
            Some(writer) => writer.observe_owner_pin(pin).map_err(pin_error),
            None => Ok(()),
        });
        if let Err(error) = result {
            tracing::debug!(code = %error.code, "refusal-only Rex owner pin remains pending");
        }
    }

    pub(super) fn retry_pending(&self) {
        let batch = {
            let Ok(mut pending) = self.pending.lock() else {
                return;
            };
            let mut batch = Vec::new();
            for _ in 0..pending.entries.len().min(RETRY_BATCH) {
                let Some((key, owner)) = pending.entries.pop_front() else {
                    break;
                };
                pending.entries.push_back((key.clone(), owner));
                batch.push(PendingPin {
                    key,
                    owner,
                    pending: self.pending.clone(),
                });
            }
            batch
        };
        for pin in batch {
            if pin.owner.dead() {
                pin.confirmed_or_dead();
            } else {
                self.queue_observation(pin);
            }
        }
    }

    pub(super) async fn retry_until(&self, mut stop: watch::Receiver<bool>) {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while !*stop.borrow() {
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                _ = tick.tick() => self.retry_pending(),
            }
        }
    }
}

async fn pin_deadline<T>(
    deadline: Instant,
    task: impl Future<Output = Result<T, DbError>>,
) -> Result<T, SendError> {
    tokio::time::timeout_at(deadline, task)
        .await
        .map_err(|_| {
            pin_unavailable("native owner custody did not finish before the proof deadline")
        })?
        .map_err(pin_error)
}

fn pin_error(error: DbError) -> SendError {
    SendError {
        code: if error.code == "owner_pin_limit" {
            error.code
        } else {
            "owner_pin_unavailable"
        }
        .into(),
        message: format!(
            "cannot confirm refusal-only Rex owner custody: {}",
            error.message
        ),
        context: None,
    }
}

fn pin_unavailable(message: &str) -> SendError {
    pin_error(DbError::new("owner_pin_unavailable", message))
}

fn pin_limit() -> SendError {
    pin_error(DbError::new(
        "owner_pin_limit",
        "pending owner pin bound was exhausted; no live pin was evicted",
    ))
}

pub(super) fn refuse_pinned_ancestor(
    pins: &[OwnerPin],
    caller: Snapshot,
    root: Snapshot,
    mut inspect: impl FnMut(u32) -> Option<Snapshot>,
) -> Result<(), SendError> {
    let mut matched = false;
    let proof = checked_tree(caller, root, |pid| {
        let fact = inspect(pid);
        matched |= fact.is_some_and(|fact| pins.iter().any(|pin| pin.matches(fact)));
        fact
    })?;
    if proof != TreePlacement::Inside {
        return Err(unverified());
    }
    if matched {
        return Err(SendError {
            code: "sender_identity_unverified".into(),
            message: "the live Rex agent owner no longer has a current program status; the caller cannot send as a plain endpoint".into(),
            context: Some(json!({"reason":"live_agent_owner_without_current_status"})),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::native;

    #[tokio::test]
    async fn g3f_f1_pending_capacity_refuses_and_never_evicts_live_facts() {
        let storage = PinStorage::default();
        let root = native::snapshot(std::process::id()).unwrap();
        let mut key = EndpointKey {
            backend_host_id: "owned-host".into(),
            backend_instance_id: "owned-instance".into(),
            backend: "rex".into(),
            endpoint_id: "block:first".into(),
            generation: "owned-root".into(),
        };
        let first = key.clone();
        let deadline = Instant::now() + Duration::from_secs(2);
        for index in 0..PENDING_LIMIT {
            if index != 0 {
                key.endpoint_id = format!("block:{index}");
            }
            let error = storage
                .stage(&key, root)
                .persist(Retirement::default(), deadline)
                .await
                .unwrap_err();
            assert_eq!(error.code, "owner_pin_unavailable");
        }
        key.endpoint_id = "block:overflow".into();
        assert_eq!(
            storage
                .stage(&key, root)
                .persist(Retirement::default(), deadline)
                .await
                .unwrap_err()
                .code,
            "owner_pin_limit"
        );
        storage.retry_pending();
        assert_eq!(storage.pending_count(), PENDING_LIMIT);
        assert_eq!(
            storage.pending_view(&first).unwrap().entries,
            [OwnerPin::from_native(root).unwrap()]
        );
        assert_eq!(
            storage
                .check_plain(&key, None, deadline, |_| Ok(()))
                .await
                .unwrap_err()
                .code,
            "owner_pin_limit"
        );
    }
}
