//! In-memory display data from checked peer exchanges.
use crate::{
    bridge::wire::{CarrierIds, Scope},
    core::presentation::{PanePresentation, Roster, RosterPane, MAX_PANES},
};
use std::{
    collections::{HashMap, HashSet},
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
    peer: Option<Scope>,
    live: bool,
    entries: HashMap<String, Entry>,
    roster_order: u64,
    demand_until: Option<Instant>,
    refresh_at: Option<Instant>,
}

struct Binding {
    carrier: CarrierIds,
    generation: u64,
    warmup_pending: bool,
}

struct Entry {
    presentation: RosterPane,
    confirmed: u64,
    generation: u64,
    expires: Instant,
}

pub(crate) struct Observation<'a> {
    cache: &'a PresentationCache,
    order: u64,
}

pub(crate) struct Checked<'a> {
    cache: &'a PresentationCache,
    generation: u64,
    order: u64,
}

pub(crate) struct View<'a> {
    entries: &'a HashMap<String, Entry>,
    now: Instant,
    live_generation: Option<u64>,
}

impl PresentationCache {
    pub(crate) fn observe(&self) -> Observation<'_> {
        Observation {
            cache: self,
            order: self.next.fetch_add(1, Ordering::Relaxed) + 1,
        }
    }

    pub(super) fn retire(&self) {
        self.observe().failed();
    }

    pub(super) fn live_host(&self) -> Option<String> {
        let state = self.state.lock().ok()?;
        state
            .live
            .then(|| state.peer.as_ref().map(|peer| peer.host_id.clone()))
            .flatten()
    }

    pub(super) fn last_host(&self) -> Option<String> {
        self.state
            .lock()
            .ok()?
            .peer
            .as_ref()
            .map(|peer| peer.host_id.clone())
    }

    pub(super) fn refresh_due(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.refresh_due(Instant::now()))
    }

    pub(crate) fn view<T>(&self, host: &str, use_view: impl FnOnce(View<'_>) -> T) -> Option<T> {
        let state = self.state.lock().ok()?;
        if state.peer.as_ref().is_some_and(|peer| peer.host_id == host) {
            Some(use_view(View {
                entries: &state.entries,
                now: Instant::now(),
                live_generation: state
                    .active
                    .as_ref()
                    .filter(|_| state.live)
                    .map(|binding| binding.generation),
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

    pub(super) fn refresh_due_for(&self, peer: &Scope, carrier: &CarrierIds) -> bool {
        self.state.lock().is_ok_and(|state| {
            state.binding(peer, carrier).is_some() && state.refresh_due(Instant::now())
        })
    }

    #[cfg(test)]
    pub(super) fn fixture_host(&self, host: &str) {
        let mut state = self.state.lock().unwrap();
        state.peer = Some(Scope {
            host_id: host.into(),
            rex_instance_id: "fixture-rex".into(),
            zynk_instance_id: "fixture-peer".into(),
        });
        state.live = true;
    }
}

impl State {
    fn binding(&self, peer: &Scope, carrier: &CarrierIds) -> Option<&Binding> {
        self.active
            .as_ref()
            .filter(|binding| self.peer.as_ref() == Some(peer) && &binding.carrier == carrier)
    }

    fn refresh_due(&self, now: Instant) -> bool {
        self.live
            && self.active.as_ref().is_some_and(|binding| {
                binding.warmup_pending
                    || (self.demand_until.is_some_and(|until| now < until)
                        && self.refresh_at.is_none_or(|at| now >= at))
            })
    }

    fn trim_entries(&mut self) {
        let excess = self.entries.len().saturating_sub(MAX_PANES);
        if excess > 0 {
            let mut by_confirmation: Vec<_> = self
                .entries
                .iter()
                .map(|(block, entry)| (entry.confirmed, block.clone()))
                .collect();
            by_confirmation.select_nth_unstable(excess);
            for (_, block) in by_confirmation.into_iter().take(excess) {
                self.entries.remove(&block);
            }
        }
    }
}

impl<'a> Observation<'a> {
    #[cfg(test)]
    pub(super) fn checked(self, peer: &Scope, carrier: &CarrierIds) -> Option<Checked<'a>> {
        self.checked_with(peer, carrier, |_| {})
    }

    pub(crate) fn checked_with(
        self,
        peer: &Scope,
        carrier: &CarrierIds,
        publish: impl FnOnce(bool),
    ) -> Option<Checked<'a>> {
        let mut state = self.cache.state.lock().ok()?;
        let same = state.binding(peer, carrier).is_some();
        if self.order < state.latest && !(same && state.live) {
            return None;
        }
        if state.peer.as_ref() != Some(peer) {
            if state.peer.as_ref().is_none_or(|previous| {
                previous.host_id != peer.host_id
                    || previous.zynk_instance_id != peer.zynk_instance_id
            }) {
                state.entries.clear();
                state.roster_order = 0;
            }
            state.peer = Some(peer.clone());
        }
        if !same {
            state.active = Some(Binding {
                carrier: carrier.clone(),
                generation: self.order,
                warmup_pending: true,
            });
        }
        let binding = state.active.as_ref()?;
        let generation = binding.generation;
        let warmup_pending = binding.warmup_pending;
        if self.order < generation {
            return None;
        }
        state.live = true;
        state.latest = state.latest.max(self.order);
        // Publish while the binding and its order are still current.
        if self.order == state.latest {
            publish(warmup_pending);
        }
        Some(Checked {
            cache: self.cache,
            generation,
            order: self.order,
        })
    }

    pub(super) fn failed(self) {
        if let Ok(mut state) = self.cache.state.lock() {
            if self.order >= state.latest {
                state.latest = self.order;
                state.live = false;
                state.active = None;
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
            if self.order > state.roster_order {
                self.confirm(state, pane, kind, now);
                state.trim_entries();
            }
        });
    }

    fn confirm(
        &self,
        state: &mut State,
        pane: &PanePresentation,
        kind: Option<&str>,
        now: Instant,
    ) {
        if state
            .entries
            .get(&pane.block)
            .is_none_or(|entry| entry.confirmed <= self.order)
        {
            state.entries.insert(
                pane.block.clone(),
                Entry {
                    presentation: RosterPane {
                        pane: pane.clone(),
                        kind: kind.unwrap_or("plain").into(),
                    },
                    confirmed: self.order,
                    generation: self.generation,
                    expires: now + TTL,
                },
            );
        }
    }

    pub(super) fn roster(&self, roster: &Roster) {
        self.update(|state, now| {
            if self.order > state.roster_order {
                let unavailable: HashSet<_> = roster
                    .unavailable
                    .iter()
                    .map(|row| row.endpoint.as_str())
                    .collect();
                // An unavailable row confirms presence without supplying a label or kind.
                // An older listing cannot remove a hint confirmed by a newer exchange.
                state.entries.retain(|block, entry| {
                    entry.confirmed > self.order || unavailable.contains(block.as_str())
                });
                for row in &roster.panes {
                    self.confirm(state, &row.pane, Some(&row.kind), now);
                }
                state.roster_order = self.order;
                state.trim_entries();
            }
            state.refresh_at = Some(now + REFRESH_INTERVAL);
        });
    }

    pub(super) fn reserve_refresh(&self) -> bool {
        self.update(|state, now| {
            let due = state.refresh_due(now);
            if let Some(binding) = state.active.as_mut().filter(|_| due) {
                binding.warmup_pending = false;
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
        self.entries.get(block)
    }

    pub(crate) fn hint(&self, block: &str) -> Option<&PanePresentation> {
        self.entry(block).map(|entry| &entry.presentation.pane)
    }

    pub(crate) fn known_suffix(&self, block: &str) -> Option<&str> {
        let entry = self.entry(block)?;
        if self.live_generation == Some(entry.generation) && self.now < entry.expires {
            entry.presentation.pane.suffix.as_deref()
        } else {
            None
        }
    }

    #[cfg(test)]
    fn kind(&self, block: &str) -> Option<&str> {
        let kind = self.entry(block)?.presentation.kind.as_str();
        matches!(kind, "claude" | "codex" | "pi" | "agy").then_some(kind)
    }
}
