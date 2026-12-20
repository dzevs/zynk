//! Single-flight outcomes belong to one attempt, including its failures.
use super::super::wire::unavailable;
use crate::core::message::SendError;
use std::sync::{Arc, Mutex};
use tokio::{
    sync::watch,
    time::{timeout_at, Instant},
};

type Outcome<V> = Result<V, SendError>;

pub(super) struct Attempts<K, V>(Mutex<State<K, V>>);
struct State<K, V> {
    cached: Option<(K, V)>,
    flight: Option<(K, Arc<Flight<V>>)>,
    // Presentation only. A failed result here never grants admission.
    last: Option<(K, Outcome<V>)>,
}
struct Flight<V>(watch::Sender<Option<Outcome<V>>>);

impl<K, V> Default for Attempts<K, V> {
    fn default() -> Self {
        Self(Mutex::new(State {
            cached: None,
            flight: None,
            last: None,
        }))
    }
}

pub(super) enum Access<'a, K: Clone + Eq, V: Clone> {
    Known(V),
    Waiting(watch::Receiver<Option<Outcome<V>>>),
    Leading(Leader<'a, K, V>),
}

pub(super) struct Leader<'a, K: Clone + Eq, V: Clone> {
    owner: &'a Attempts<K, V>,
    key: K,
    flight: Arc<Flight<V>>,
}

impl<K: Clone + Eq, V: Clone> Attempts<K, V> {
    pub(super) fn enter(&self, key: K) -> Result<Access<'_, K, V>, SendError> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| unavailable("Rex capability state lock failed"))?;
        let known = state
            .cached
            .as_ref()
            .filter(|(previous, _)| previous == &key)
            .map(|(_, value)| value.clone());
        if let Some(value) = known {
            state.last = Some((key, Ok(value.clone())));
            return Ok(Access::Known(value));
        }
        if let Some((previous, flight)) = &state.flight {
            if previous != &key {
                return Err(unavailable(
                    "Rex capability scope changed during a shared check",
                ));
            }
            return Ok(Access::Waiting(flight.0.subscribe()));
        }
        if state
            .last
            .as_ref()
            .is_some_and(|(previous, _)| previous != &key)
        {
            state.last = None;
        }
        let flight = Arc::new(Flight(watch::channel(None).0));
        state.flight = Some((key.clone(), Arc::clone(&flight)));
        Ok(Access::Leading(Leader {
            owner: self,
            key,
            flight,
        }))
    }

    pub(super) fn last(&self) -> Option<(K, Outcome<V>)> {
        self.0.lock().ok()?.last.clone()
    }
}

impl<K: Clone + Eq, V: Clone> Leader<'_, K, V> {
    pub(super) fn finish(self, result: Outcome<V>, cache: bool) -> Outcome<V> {
        let mut state = self
            .owner
            .0
            .lock()
            .map_err(|_| unavailable("Rex capability state lock failed"))?;
        state.last = Some((self.key.clone(), result.clone()));
        if let (true, Ok(value)) = (cache, &result) {
            state.cached = Some((self.key.clone(), value.clone()));
        }
        // Publish before detaching the attempt. Existing waiters retain this
        // exact outcome, while a later request can independently retry failure.
        self.flight.0.send_replace(Some(result.clone()));
        state.flight = None;
        result
    }
}

impl<K: Clone + Eq, V: Clone> Drop for Leader<'_, K, V> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.owner.0.lock() {
            if state
                .flight
                .as_ref()
                .is_some_and(|(_, flight)| Arc::ptr_eq(flight, &self.flight))
            {
                self.flight.0.send_replace(Some(Err(unavailable(
                    "Rex capability attempt was interrupted",
                ))));
                state.flight = None;
            }
        }
    }
}

pub(super) async fn wait<V: Clone>(
    mut flight: watch::Receiver<Option<Outcome<V>>>,
    deadline: Instant,
) -> Outcome<V> {
    timeout_at(deadline, async {
        loop {
            if let Some(result) = flight.borrow().clone() {
                return result;
            }
            flight
                .changed()
                .await
                .map_err(|_| unavailable("Rex capability attempt was interrupted"))?;
        }
    })
    .await
    .map_err(|_| unavailable("Rex capability check deadline elapsed"))?
}
