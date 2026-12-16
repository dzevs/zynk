//! In-memory display data from checked peer exchanges.
use crate::{
    bridge::wire::{CarrierIds, Scope},
    core::presentation::{PanePresentation, Roster, MAX_PANES},
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Duration,
};
use tokio::time::Instant;

const TTL: Duration = Duration::from_secs(300);
const DEMAND_WINDOW: Duration = Duration::from_secs(90);
const REFRESH_INTERVAL: Duration = Duration::from_secs(45);

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(crate) struct PresentationCache {
    next: AtomicU64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    latest: u64,
    active: Option<Binding>,
    host: Option<String>,
    live: bool,
    entries: HashMap<String, Entry>,
    demand_until: Option<Instant>,
    refresh_at: Option<Instant>,
}

struct Binding {
    peer: Scope,
    carrier: CarrierIds,
    generation: u64,
}

struct Entry {
    pane: PanePresentation,
    available: bool,
    kind: Option<String>,
    expires: Instant,
}

pub(crate) struct Observation<'a> {
    cache: &'a PresentationCache,
    order: u64,
}

pub(super) struct Checked<'a> {
    cache: &'a PresentationCache,
    generation: u64,
}

pub(crate) struct View<'a> {
    entries: &'a HashMap<String, Entry>,
    now: Instant,
}

impl PresentationCache {
    pub(crate) fn observe(&self) -> Observation<'_> {
        Observation {
            cache: self,
            order: self.next.fetch_add(1, Ordering::Relaxed) + 1,
        }
    }

    pub(super) fn retire(&self) {
        let observation = self.observe();
        if let Ok(mut state) = self.state.lock() {
            if observation.order >= state.latest {
                state.latest = observation.order;
                state.active = None;
                state.live = false;
                state.entries.clear();
            }
        }
    }

    pub(super) fn live_host(&self) -> Option<String> {
        let state = self.state.lock().ok()?;
        state.live.then(|| state.host.clone()).flatten()
    }

    pub(super) fn last_host(&self) -> Option<String> {
        self.state.lock().ok()?.host.clone()
    }

    pub(crate) fn view<T>(&self, host: &str, use_view: impl FnOnce(View<'_>) -> T) -> Option<T> {
        let state = self.state.lock().ok()?;
        if state.live && state.host.as_deref() == Some(host) {
            Some(use_view(View {
                entries: &state.entries,
                now: Instant::now(),
            }))
        } else {
            None
        }
    }

    pub(super) fn demand(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.demand_until = Some(Instant::now() + DEMAND_WINDOW);
        }
    }

    pub(super) fn refresh_due(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.refresh_due(Instant::now()))
    }

    #[cfg(test)]
    pub(super) fn fixture_host(&self, host: &str) {
        let mut state = self.state.lock().unwrap();
        state.host = Some(host.into());
        state.live = true;
    }
}

impl State {
    fn refresh_due(&self, now: Instant) -> bool {
        self.live
            && self.demand_until.is_some_and(|until| now < until)
            && self.refresh_at.is_none_or(|at| now >= at)
    }
}

impl<'a> Observation<'a> {
    pub(super) fn checked(self, peer: &Scope, carrier: &CarrierIds) -> Option<Checked<'a>> {
        let mut state = self.cache.state.lock().ok()?;
        let same = state
            .active
            .as_ref()
            .is_some_and(|binding| &binding.peer == peer && &binding.carrier == carrier);
        if self.order < state.latest && !(same && state.live) {
            return None;
        }
        if !same {
            state.entries.clear();
            state.active = Some(Binding {
                peer: peer.clone(),
                carrier: carrier.clone(),
                generation: self.order,
            });
            state.host = Some(peer.host_id.clone());
        }
        let generation = state.active.as_ref()?.generation;
        if self.order < generation {
            return None;
        }
        state.live = true;
        state.latest = state.latest.max(self.order);
        Some(Checked {
            cache: self.cache,
            generation,
        })
    }

    pub(super) fn failed(self) {
        if let Ok(mut state) = self.cache.state.lock() {
            if self.order >= state.latest {
                state.latest = self.order;
                state.live = false;
            }
        }
    }
}

impl Checked<'_> {
    fn update<T>(&self, update: impl FnOnce(&mut State, Instant) -> T) -> Option<T> {
        let mut state = self.cache.state.lock().ok()?;
        if state.live && state.active.as_ref()?.generation == self.generation {
            Some(update(&mut state, Instant::now()))
        } else {
            None
        }
    }

    pub(super) fn submit(&self, pane: &PanePresentation, kind: Option<&str>) {
        self.update(|state, now| {
            if state.entries.len() == MAX_PANES && !state.entries.contains_key(&pane.block) {
                if let Some((block, _)) =
                    state.entries.iter().min_by_key(|(_, entry)| entry.expires)
                {
                    let block = block.clone();
                    state.entries.remove(&block);
                }
            }
            state.entries.insert(
                pane.block.clone(),
                Entry {
                    pane: pane.clone(),
                    available: true,
                    kind: kind.map(str::to_owned),
                    expires: now + TTL,
                },
            );
        });
    }

    pub(super) fn roster(&self, roster: &Roster) {
        self.update(|state, now| {
            let mut old = std::mem::take(&mut state.entries);
            for row in &roster.panes {
                state.entries.insert(
                    row.pane.block.clone(),
                    Entry {
                        pane: row.pane.clone(),
                        available: true,
                        kind: Some(row.kind.clone()),
                        expires: now + TTL,
                    },
                );
            }
            for row in &roster.unavailable {
                if let Some(mut entry) = old
                    .remove(&row.endpoint)
                    .filter(|entry| now < entry.expires)
                {
                    entry.available = false;
                    entry.pane.label = None;
                    state.entries.insert(row.endpoint.clone(), entry);
                }
            }
            state.refresh_at = Some(now + REFRESH_INTERVAL);
        });
    }

    pub(super) fn reserve_refresh(&self) -> bool {
        self.update(|state, now| {
            if state.refresh_due(now) {
                state.refresh_at = Some(now + REFRESH_INTERVAL);
                true
            } else {
                false
            }
        })
        .unwrap_or(false)
    }
}

impl View<'_> {
    fn entry(&self, block: &str) -> Option<&Entry> {
        self.entries
            .get(block)
            .filter(|entry| self.now < entry.expires)
    }

    pub(crate) fn hint(&self, block: &str) -> Option<&PanePresentation> {
        let entry = self.entry(block)?;
        entry.available.then_some(&entry.pane)
    }

    pub(super) fn known_suffix(&self, block: &str) -> Option<&str> {
        self.entry(block)?.pane.suffix.as_deref()
    }

    pub(super) fn kind(&self, block: &str) -> Option<&str> {
        self.entry(block)?
            .kind
            .as_deref()
            .filter(|kind| matches!(*kind, "claude" | "codex" | "pi" | "agy"))
    }
}
