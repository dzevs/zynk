//! Bounded in-memory sequencing, separate from the five-second input attempt.
use super::*;
use std::{collections::HashMap, sync::Weak, time::Duration};
use tokio::sync::{watch, OwnedSemaphorePermit};

pub(super) const WAIT_LIMIT: Duration = Duration::from_secs(25);
const REPLY_MARGIN: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub(super) struct Budget {
    pub(super) wait: Instant,
    pub(super) finish: Instant,
}
impl Budget {
    pub(super) fn call(deadline: Instant) -> Self {
        let now = Instant::now();
        let finish = deadline.checked_sub(REPLY_MARGIN).unwrap_or(now);
        let wait = (now + WAIT_LIMIT).min(finish.checked_sub(TARGET_SLOT_LIMIT).unwrap_or(now));
        Self { wait, finish }
    }
    pub(super) fn peer(deadline: Instant) -> Self {
        Self {
            wait: (Instant::now() + WAIT_LIMIT).min(deadline),
            finish: deadline,
        }
    }
    pub(super) fn attempt(self) -> Instant {
        (Instant::now() + TARGET_SLOT_LIMIT).min(self.finish)
    }
}

#[derive(Default)]
pub(super) struct Queues(Mutex<HashMap<String, Weak<Semaphore>>>);
impl Queues {
    pub(super) fn target(&self, key: &str) -> Result<Arc<Semaphore>, DbError> {
        let mut queues = self.0.lock().map_err(|_| internal())?;
        queues.retain(|_, queue| queue.strong_count() > 0);
        if let Some(queue) = queues.get(key).and_then(Weak::upgrade) {
            return Ok(queue);
        }
        let queue = Arc::new(Semaphore::new(1));
        queues.insert(key.to_owned(), Arc::downgrade(&queue));
        Ok(queue)
    }
}

pub(super) enum Refusal {
    Expired,
    Stopped,
}

pub(super) async fn acquire(
    capacity: Arc<Semaphore>,
    stop: &mut watch::Receiver<bool>,
    deadline: Instant,
) -> Result<OwnedSemaphorePermit, Refusal> {
    if *stop.borrow() {
        return Err(Refusal::Stopped);
    }
    if Instant::now() >= deadline {
        return Err(Refusal::Expired);
    }
    let result = tokio::select! {
        biased;
        _=stop.wait_for(|stopped|*stopped)=>return Err(Refusal::Stopped),
        result=timeout_at(deadline,capacity.acquire_owned())=>result,
    };
    let permit = result
        .map_err(|_| Refusal::Expired)?
        .map_err(|_| Refusal::Stopped)?;
    // A ready permit can win timeout_at's inner-first poll at the tie.
    // Admission is still refused before any continuation can be spawned.
    if *stop.borrow() {
        return Err(Refusal::Stopped);
    }
    if Instant::now() >= deadline {
        return Err(Refusal::Expired);
    }
    Ok(permit)
}

#[cfg(test)]
pub(super) struct Waiting(watch::Sender<usize>);
#[cfg(test)]
impl Waiting {
    pub(super) fn enter(sender: &watch::Sender<usize>) -> Self {
        sender.send_modify(|n| *n += 1);
        Self(sender.clone())
    }
}
#[cfg(test)]
impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}
