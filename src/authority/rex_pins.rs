//! Negative owner evidence. No value in this module can authorize a session.
use super::{
    native::Snapshot,
    placement::{checked_tree, unverified},
    principal::TreePlacement,
    rex_owner::{owner_pid, records, AgentKind, Classification, Owner},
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
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    sync::{Arc, Mutex, OnceLock, Weak},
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
    entries: VecDeque<Entry>,
    // A marker exists only while checks are in progress on this exact key.
    revisions: HashMap<EndpointKey, Weak<()>>,
    lost: HashSet<EndpointKey>,
    lost_unscoped: bool,
}

type PinAck = watch::Receiver<Option<Result<(), DbError>>>;

#[derive(Debug)]
struct Entry {
    key: EndpointKey,
    owner: OwnerPin,
    in_flight: Option<PinAck>,
    warned: bool,
}

impl Pending {
    fn find(&self, key: &EndpointKey, owner: OwnerPin) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.key == *key && entry.owner == owner)
    }

    fn remove(&mut self, index: usize) {
        if let Some(entry) = self.entries.remove(index) {
            self.revisions.remove(&entry.key);
        }
    }

    fn retain_entry(
        &mut self,
        key: &EndpointKey,
        owner: OwnerPin,
    ) -> Result<&mut Entry, SendError> {
        if let Some(index) = self.find(key, owner) {
            return self
                .entries
                .get_mut(index)
                .ok_or_else(|| pin_unavailable("pending owner custody changed"));
        }
        if self.entries.len() >= PENDING_LIMIT {
            if !self.lost_unscoped && !self.lost.contains(key) {
                if self.lost.len() >= PENDING_LIMIT {
                    self.lost_unscoped = true;
                    tracing::warn!("Rex owner pin loss tracking is full; Plain checks refuse for this daemon run");
                } else {
                    self.lost.insert(key.clone());
                    self.revisions.remove(key);
                    tracing::warn!(endpoint = %key.endpoint_id, "Rex owner pin capacity exhausted; Plain checks for this generation refuse");
                }
            }
            return Err(pin_limit());
        }
        self.revisions.remove(key);
        Ok(self.entries.push_back_mut(Entry {
            key: key.clone(),
            owner,
            in_flight: None,
            warned: false,
        }))
    }
}

impl Entry {
    fn note_failure(&mut self, code: &str) {
        if !self.warned {
            self.warned = true;
            tracing::warn!(endpoint = %self.key.endpoint_id, code, "Rex owner pin remains pending until acknowledged or the owner is proven dead; a shared write may still complete after a waiter times out");
        }
    }
}

pub(crate) struct PendingPin {
    pub(crate) key: EndpointKey,
    pub(crate) owner: OwnerPin,
    pending: Arc<Mutex<Pending>>,
    reply: Option<watch::Sender<Option<Result<(), DbError>>>>,
}

impl PendingPin {
    pub(crate) fn complete(mut self, result: Result<(), DbError>) {
        self.finish(result);
    }

    fn finish(&mut self, result: Result<(), DbError>) {
        if let Some(reply) = self.reply.take() {
            if let Ok(mut pending) = self.pending.lock() {
                if let Some(index) = pending.find(&self.key, self.owner) {
                    match &result {
                        Ok(()) => pending.remove(index),
                        Err(error) => {
                            if let Some(entry) = pending.entries.get_mut(index) {
                                entry.in_flight = None;
                                entry.note_failure(error.code);
                            }
                        }
                    }
                }
            }
            reply.send_replace(Some(result));
        }
    }
}

impl Drop for PendingPin {
    fn drop(&mut self) {
        if self.reply.is_some() {
            self.finish(Err(DbError::new(
                "owner_pin_unavailable",
                "writer dropped the pending owner pin",
            )));
        }
    }
}

/// Stages the exact observed tuple synchronously. An early return or
/// cancellation queues a non-retiring write; an admission can instead await
/// the durable result. Either way, failure leaves the negative evidence.
pub(crate) struct PinAttempt<'a> {
    storage: &'a PinStorage,
    owner: Option<(EndpointKey, OwnerPin)>,
    capacity_error: Option<SendError>,
}

impl PinAttempt<'_> {
    pub(super) fn needs_write(&self) -> bool {
        self.owner.as_ref().is_some_and(|(key, owner)| {
            !self
                .storage
                .writer
                .get()
                .is_some_and(|writer| writer.owner_pin_confirmed(key, *owner))
        })
    }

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
        if let Some((key, owner)) = self.owner.take() {
            if let Some(mut ack) = self.storage.queue_observation(&key, owner, retired)? {
                let result = pin_deadline(deadline, async {
                    let result = ack
                        .wait_for(Option::is_some)
                        .await
                        .map_err(|_| pin_ack_lost())?;
                    result.as_ref().cloned().ok_or_else(pin_ack_lost)?
                })
                .await;
                if let Err(error) = &result {
                    self.storage.note_failure(&key, owner, &error.code);
                }
                result?;
            }
        }
        Ok(())
    }
}

impl Drop for PinAttempt<'_> {
    fn drop(&mut self) {
        if let Some((key, owner)) = self.owner.take() {
            let _ = self
                .storage
                .queue_observation(&key, owner, Retirement::default());
        }
    }
}

struct PendingView {
    entries: Vec<OwnerPin>,
    revision: Arc<()>,
    lost_at_capacity: bool,
}

impl PinStorage {
    #[cfg(test)]
    pub(super) fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().entries.len()
    }

    #[cfg(test)]
    pub(super) fn fixture_fill_pending(&self, mut key: EndpointKey, root: Snapshot) {
        for i in 0..PENDING_LIMIT {
            key.endpoint_id = format!("block:full:{i}");
            let mut staged = self.stage(&key, root);
            // Retain unconfirmed observations without filling the fixture writer's queue.
            staged.owner.take().unwrap();
            staged.check_capacity().unwrap();
        }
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

    pub(super) fn lost_retirement_candidates(&self, current: &EndpointKey) -> Vec<EndpointKey> {
        self.pending.lock().map_or_else(
            |_| Vec::new(),
            |pending| {
                pending
                    .lost
                    .iter()
                    .filter(|key| {
                        key.backend == current.backend
                            && key.backend_host_id == current.backend_host_id
                            && (key.backend_instance_id != current.backend_instance_id
                                || (key.endpoint_id == current.endpoint_id
                                    && key.generation != current.generation))
                    })
                    .cloned()
                    .collect()
            },
        )
    }

    pub(super) fn retire_losses(&self, proven: Vec<EndpointKey>) {
        if !proven.is_empty() {
            if let Ok(mut pending) = self.pending.lock() {
                for key in proven {
                    if pending.lost.remove(&key) {
                        pending.revisions.remove(&key);
                    }
                }
            }
        }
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
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| pin_unavailable("pending owner custody is unavailable"))?;
            if !self
                .writer
                .get()
                .is_some_and(|writer| writer.owner_pin_confirmed(key, owner))
            {
                pending.retain_entry(key, owner)?;
            }
            attempt.owner = Some((key.clone(), owner));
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
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| pin_unavailable("pending owner custody is unavailable"))?;
        let revision = match pending.revisions.get(key).and_then(Weak::upgrade) {
            Some(active) => active,
            None => {
                pending
                    .revisions
                    .retain(|_, revision| revision.strong_count() != 0);
                if pending.revisions.len() >= PENDING_LIMIT {
                    return Err(pin_unavailable("too many active owner custody checks"));
                }
                let active = Arc::new(());
                pending
                    .revisions
                    .insert(key.clone(), Arc::downgrade(&active));
                active
            }
        };
        Ok(PendingView {
            entries: pending
                .entries
                .iter()
                .filter(|entry| &entry.key == key)
                .map(|entry| entry.owner)
                .collect(),
            revision,
            lost_at_capacity: pending.lost_unscoped || pending.lost.contains(key),
        })
    }

    pub(super) async fn check_plain(
        &self,
        key: &EndpointKey,
        mut retirement: Option<Retirement>,
        deadline: Instant,
        check: impl FnMut(&[OwnerPin]) -> Result<(), SendError>,
    ) -> Result<(), SendError> {
        self.check_plain_with(
            key,
            || {
                let (request, retired) = match retirement.take() {
                    Some(retired) => (OwnerPins::Refresh, retired),
                    None => (OwnerPins::Lookup, Retirement::default()),
                };
                self.request(key, request, retired, deadline)
            },
            check,
        )
        .await
    }

    async fn check_plain_with<F>(
        &self,
        key: &EndpointKey,
        mut read: impl FnMut() -> F,
        mut check: impl FnMut(&[OwnerPin]) -> Result<(), SendError>,
    ) -> Result<(), SendError>
    where
        F: Future<Output = Result<Vec<OwnerPin>, SendError>>,
    {
        for _ in 0..2 {
            let before = self.pending_view(key)?;
            if !before.entries.is_empty() {
                check(&before.entries)?;
            }
            if before.lost_at_capacity {
                return Err(pin_limit());
            }
            let stored = read().await;
            let after = self.pending_view(key)?;
            if !after.entries.is_empty() {
                check(&after.entries)?;
            }
            if after.lost_at_capacity {
                return Err(pin_limit());
            }
            check(&stored?)?;
            if Arc::ptr_eq(&before.revision, &after.revision) {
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

    fn queue_observation(
        &self,
        key: &EndpointKey,
        owner: OwnerPin,
        retired: Retirement,
    ) -> Result<Option<PinAck>, SendError> {
        let (writer, reply, receive) = {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| pin_unavailable("pending owner custody is unavailable"))?;
            let writer = match self.writer() {
                Ok(Some(writer)) => writer,
                Ok(None) => return Ok(None),
                Err(error) => {
                    if let Some(entry) = pending
                        .find(key, owner)
                        .and_then(|index| pending.entries.get_mut(index))
                    {
                        entry.note_failure(&error.code);
                    }
                    return Err(error);
                }
            };
            if writer.owner_pin_confirmed(key, owner) {
                return Ok(None);
            }
            let entry = pending.retain_entry(key, owner)?;
            if let Some(receive) = &entry.in_flight {
                return Ok(Some(receive.clone()));
            }
            let (reply, receive) = watch::channel(None);
            entry.in_flight = Some(receive.clone());
            (writer, reply, receive)
        };
        // Failed enqueue drops the job, releasing in-flight custody without dropping the pin.
        writer
            .observe_owner_pin(
                PendingPin {
                    key: key.clone(),
                    owner,
                    pending: self.pending.clone(),
                    reply: Some(reply),
                },
                retired,
            )
            .map_err(pin_error)?;
        Ok(Some(receive))
    }

    fn note_failure(&self, key: &EndpointKey, owner: OwnerPin, code: &str) {
        if let Ok(mut pending) = self.pending.lock() {
            if let Some(entry) = pending
                .find(key, owner)
                .and_then(|index| pending.entries.get_mut(index))
            {
                entry.note_failure(code);
            }
        }
    }

    pub(super) fn retry_pending(&self) {
        let batch = {
            let Ok(mut pending) = self.pending.lock() else {
                return;
            };
            let mut batch = Vec::new();
            for _ in 0..pending.entries.len().min(RETRY_BATCH) {
                let Some(entry) = pending.entries.pop_front() else {
                    break;
                };
                if entry.in_flight.is_none() {
                    batch.push((entry.key.clone(), entry.owner));
                }
                pending.entries.push_back(entry);
            }
            batch
        };
        for (key, owner) in batch {
            if owner.dead() {
                if let Ok(mut pending) = self.pending.lock() {
                    if let Some(index) = pending.find(&key, owner) {
                        if pending.entries[index].in_flight.is_none() {
                            pending.remove(index);
                        }
                    }
                }
            } else {
                let _ = self.queue_observation(&key, owner, Retirement::default());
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

pub(super) fn classify(
    caller: Option<Snapshot>,
    root: Snapshot,
    uid: u32,
    status: &Value,
    mut inspect: impl FnMut(u32) -> Option<Snapshot>,
) -> Result<Classification, SendError> {
    if uid == 0 || inspect(root.principal.pid) != Some(root) {
        return Err(unverified());
    }
    if let Some(caller) = caller {
        if caller.uid != uid || inspect(caller.principal.pid) != Some(caller) {
            return Err(unverified());
        }
    }
    let mut selected = None;
    for record in records(status)? {
        let agent = record
            .get("effective_app")
            .or_else(|| record.get("app"))
            .and_then(Value::as_str)
            .and_then(AgentKind::reported)
            .ok_or_else(unverified)?;
        let pid = owner_pid(record).ok_or_else(unverified)?;
        let fact = inspect(pid)
            .filter(|fact| fact.uid == uid)
            .ok_or_else(unverified)?;
        let descends = match caller {
            Some(caller) => checked_tree(caller, fact, &mut inspect)? == TreePlacement::Inside,
            None => true,
        };
        if checked_tree(fact, root, &mut inspect)? != TreePlacement::Inside
            || !descends
            || inspect(pid) != Some(fact)
            || inspect(root.principal.pid) != Some(root)
            || caller.is_some_and(|caller| inspect(caller.principal.pid) != Some(caller))
        {
            return Err(unverified());
        }
        let owner = Owner {
            agent,
            native: fact,
        };
        if selected.as_ref().is_some_and(|old| old != &owner) {
            return Err(unverified());
        }
        selected = Some(owner);
    }
    Ok(selected.map_or(Classification::Plain, Classification::Agent))
}

#[cfg(test)]
pub(crate) fn fixture_classify(
    caller: Option<Snapshot>,
    root: Snapshot,
    uid: u32,
    status: &Value,
    inspect: impl FnMut(u32) -> Option<Snapshot>,
) -> Result<Classification, SendError> {
    classify(caller, root, uid, status, inspect)
}

fn pin_ack_lost() -> DbError {
    DbError::new(
        "owner_pin_unavailable",
        "the writer did not confirm local owner pin custody",
    )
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

    fn scope(endpoint: &str) -> EndpointKey {
        EndpointKey {
            backend_host_id: "owned-host".into(),
            backend_instance_id: "owned-instance".into(),
            backend: "rex".into(),
            endpoint_id: endpoint.into(),
            generation: "owned-root".into(),
        }
    }

    #[tokio::test]
    async fn g3g_g2_global_loss_refusal_requires_overflow_of_the_lost_key_set() {
        let storage = PinStorage::default();
        let root = native::snapshot(std::process::id()).unwrap();
        storage.fixture_fill_pending(scope("block:fixture"), root);
        for index in 0..PENDING_LIMIT {
            let key = scope(&format!("block:lost:{index}"));
            assert_eq!(
                storage.stage(&key, root).check_capacity().unwrap_err().code,
                "owner_pin_limit"
            );
        }
        let other = scope("block:unrelated");
        assert!(!storage.pending_view(&other).unwrap().lost_at_capacity);
        assert_eq!(
            storage
                .stage(&scope("block:overflow"), root)
                .check_capacity()
                .unwrap_err()
                .code,
            "owner_pin_limit"
        );
        assert!(storage.pending_view(&other).unwrap().lost_at_capacity);
        assert_eq!(storage.pending.lock().unwrap().lost.len(), PENDING_LIMIT);
    }

    #[tokio::test]
    async fn g3g_g3_one_pin_write_covers_inflight_and_confirmed_duplicates() {
        let temp = crate::test_support::TestTempDir::new();
        let (writer, actor) = Writer::start(
            &temp.path().join("owned.db"),
            crate::store::StoreIdentity {
                backend_host_id: "owned-host".into(),
                zynk_instance_id: "owned".into(),
            },
            "owned".into(),
        )
        .await
        .unwrap();
        let storage = PinStorage::default();
        storage.attach(writer.clone()).unwrap();
        let root = native::snapshot(std::process::id()).unwrap();
        let key = scope("block:agent");
        let deadline = Instant::now() + Duration::from_secs(3);
        let (entered, release) = writer.fixture_hold_writes();
        tokio::time::timeout_at(deadline, entered)
            .await
            .unwrap()
            .unwrap();
        for _ in 0..8 {
            drop(storage.stage(&key, root));
        }
        {
            let waiting = storage
                .stage(&key, root)
                .persist(Retirement::default(), deadline);
            tokio::pin!(waiting);
            let first =
                std::future::poll_fn(|cx| std::task::Poll::Ready(waiting.as_mut().poll(cx)));
            assert!(first.await.is_pending());
        }
        // Cancelling a waiter must leave the shared write and its pending fact intact.
        assert_eq!(storage.pending_count(), 1);
        assert_eq!(writer.fixture_queued_writes(), 1);
        {
            let strict = storage
                .stage(&key, root)
                .persist(Retirement::default(), deadline);
            tokio::pin!(strict);
            let first = std::future::poll_fn(|cx| std::task::Poll::Ready(strict.as_mut().poll(cx)));
            assert!(first.await.is_pending());
            assert_eq!(writer.fixture_queued_writes(), 1);
            release.send(()).unwrap();
            strict.await.unwrap();
        }
        assert_eq!(storage.pending_count(), 0);
        let (entered, release) = writer.fixture_hold_writes();
        tokio::time::timeout_at(deadline, entered)
            .await
            .unwrap()
            .unwrap();
        drop(storage.stage(&key, root));
        storage
            .stage(&key, root)
            .persist(Retirement::default(), deadline)
            .await
            .unwrap();
        assert_eq!(writer.fixture_queued_writes(), 0);
        release.send(()).unwrap();
        drop(storage);
        drop(writer);
        actor.join_until(deadline).await.unwrap();
    }

    #[tokio::test]
    async fn g3g_g1_plain_checks_ignore_other_keys_but_reread_a_raced_pin() {
        for same_key in [true, false] {
            let temp = crate::test_support::TestTempDir::new();
            let (writer, actor) = Writer::start(
                &temp.path().join("owned.db"),
                crate::store::StoreIdentity {
                    backend_host_id: "owned-host".into(),
                    zynk_instance_id: "owned".into(),
                },
                "owned".into(),
            )
            .await
            .unwrap();
            let storage = PinStorage::default();
            storage.attach(writer.clone()).unwrap();
            let root = native::snapshot(std::process::id()).unwrap();
            let key = scope("block:plain");
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut reads = 0;
            let result = storage
                .check_plain_with(
                    &key,
                    || {
                        reads += 1;
                        let lap = reads;
                        let other = if same_key {
                            key.clone()
                        } else {
                            scope(&format!("block:other:{lap}"))
                        };
                        let (writer, storage, key) = (&writer, &storage, &key);
                        async move {
                            let snapshot = writer.owner_pins(key, OwnerPins::Lookup).await.unwrap();
                            if !same_key || lap == 1 {
                                // Publish and confirm after the SQL snapshot: the next view has
                                // no pending entries, so only this scope's revision can catch it.
                                storage
                                    .stage(&other, root)
                                    .persist(Retirement::default(), deadline)
                                    .await
                                    .unwrap();
                            }
                            Ok(snapshot)
                        }
                    },
                    |pins| refuse_pinned_ancestor(pins, root, root, native::snapshot),
                )
                .await;
            if same_key {
                let error = result.unwrap_err();
                assert_eq!(error.code, "sender_identity_unverified");
                assert_eq!(
                    error.context.unwrap()["reason"],
                    "live_agent_owner_without_current_status"
                );
                assert_eq!(reads, 2);
            } else {
                assert!(
                    result.is_ok(),
                    "unrelated pins disturbed a Plain check: {result:?}"
                );
                assert_eq!(reads, 1);
            }
            drop(storage);
            drop(writer);
            actor.join_until(deadline).await.unwrap();
        }
    }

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
