//! G05: live Codex session bindings; inaccessible to unauthenticated wire data.
use super::{
    native::{self, Snapshot},
    placement::unverified,
    principal::ProcessPrincipal,
};
use crate::core::{endpoint::EndpointKey, message::SendError};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

const MAX_BINDINGS: usize = 1024;

#[derive(Clone, Debug, Default)]
pub(super) struct Bindings(Arc<Mutex<Table>>);

#[derive(Debug, Default)]
struct Table {
    epoch: Option<(String, String)>,
    entries: HashMap<String, Entry>,
}

#[derive(Clone, Debug)]
struct Entry {
    endpoint: EndpointKey,
    owner: Snapshot,
    high_water: ProcessPrincipal,
    session: Option<String>,
    suspended: bool,
    status_cleared: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Witness {
    table: Bindings,
    pub(super) endpoint: EndpointKey,
    pub(super) owner: Snapshot,
    helper: ProcessPrincipal,
    pub(crate) session: String,
}

pub(crate) fn valid_session_id(id: &str) -> bool {
    let id = id.as_bytes();
    id.len() == 36
        && id.iter().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

impl Bindings {
    pub(super) fn status_cleared(&self, endpoint: &EndpointKey) -> Result<(), SendError> {
        let mut table = self.current_epoch(endpoint)?;
        if let Some(entry) = table
            .entries
            .get_mut(&endpoint.endpoint_id)
            .filter(|entry| entry.endpoint == *endpoint)
        {
            entry.status_cleared = true;
        }
        Ok(())
    }

    fn current_epoch(&self, endpoint: &EndpointKey) -> Result<MutexGuard<'_, Table>, SendError> {
        let mut table = self.0.lock().map_err(|_| unverified())?;
        if !table.epoch_matches(endpoint) {
            table.epoch = Some((
                endpoint.backend_host_id.clone(),
                endpoint.backend_instance_id.clone(),
            ));
            table.entries.clear();
        }
        Ok(table)
    }

    // Only pass an endpoint/owner just proved against the current backend.
    pub(super) fn observe(
        &self,
        endpoint: &EndpointKey,
        owner: Option<Snapshot>,
    ) -> Result<(), SendError> {
        let mut table = self.current_epoch(endpoint)?;
        if let Some(row) = table.entries.get_mut(&endpoint.endpoint_id) {
            if row.endpoint != *endpoint || Some(row.owner) != owner {
                // Preserve ordering across an observed clear. An older helper
                // cannot revive the binding even if the owner reports again.
                row.session = None;
            }
        }
        Ok(())
    }

    pub(super) fn record(
        &self,
        endpoint: &EndpointKey,
        owner: Snapshot,
        helper: ProcessPrincipal,
        session: &str,
    ) -> Result<(), SendError> {
        if !valid_session_id(session) {
            return Err(unverified());
        }
        let mut table = self.current_epoch(endpoint)?;
        if let Some(row) = table.entries.get_mut(&endpoint.endpoint_id) {
            if helper.start_time <= row.high_water.start_time {
                if row.endpoint == *endpoint
                    && row.owner == owner
                    && helper == row.high_water
                    && !row.status_cleared
                    && row.session.as_deref() == Some(session)
                {
                    return Ok(());
                }
                // On a kernel clock tick tie there is no defensible ordering.
                // Never use the PID as a clock.
                if helper.start_time == row.high_water.start_time && !row.status_cleared {
                    row.session = None;
                }
                return Err(unverified());
            }
        } else if table.entries.len() >= MAX_BINDINGS {
            table
                .entries
                .retain(|_, row| native::snapshot(row.owner.principal.pid) == Some(row.owner));
            if table.entries.len() >= MAX_BINDINGS {
                return Err(unverified());
            }
        }
        table.entries.insert(
            endpoint.endpoint_id.clone(),
            Entry {
                endpoint: endpoint.clone(),
                owner,
                high_water: helper,
                session: Some(session.into()),
                suspended: false,
                status_cleared: false,
            },
        );
        Ok(())
    }

    pub(super) fn lookup(
        &self,
        endpoint: &EndpointKey,
        owner: Snapshot,
    ) -> Result<Witness, SendError> {
        let table = self.0.lock().map_err(|_| unverified())?;
        let entry = table.entry(endpoint, owner).ok_or_else(unverified)?;
        if entry.suspended || entry.status_cleared {
            return Err(unverified());
        }
        self.witness(entry).ok_or_else(unverified)
    }

    fn witness(&self, entry: &Entry) -> Option<Witness> {
        if entry.status_cleared {
            return None;
        }
        Some(Witness {
            table: self.clone(),
            endpoint: entry.endpoint.clone(),
            owner: entry.owner,
            helper: entry.high_water,
            session: entry.session.clone()?,
        })
    }

    pub(super) fn active(&self, block: Option<&str>) -> Vec<Witness> {
        self.0.lock().map_or_else(
            |_| Vec::new(),
            |table| match block {
                Some(block) => table
                    .entries
                    .get(block)
                    .and_then(|e| self.witness(e))
                    .into_iter()
                    .collect(),
                None => table
                    .entries
                    .values()
                    .filter_map(|e| self.witness(e))
                    .collect(),
            },
        )
    }
}

impl Table {
    fn epoch_matches(&self, endpoint: &EndpointKey) -> bool {
        self.epoch.as_ref().is_some_and(|(host, instance)| {
            *host == endpoint.backend_host_id && *instance == endpoint.backend_instance_id
        })
    }

    fn entry(&self, endpoint: &EndpointKey, owner: Snapshot) -> Option<&Entry> {
        let row = self.entries.get(&endpoint.endpoint_id)?;
        (row.endpoint == *endpoint && row.owner == owner && self.epoch_matches(endpoint))
            .then_some(row)
    }
}

impl Witness {
    fn matches(&self, entry: &Entry) -> bool {
        entry.high_water == self.helper && entry.session.as_deref() == Some(self.session.as_str())
    }

    pub(crate) fn current(&self) -> bool {
        self.table.0.lock().is_ok_and(|table| {
            table
                .entry(&self.endpoint, self.owner)
                .is_some_and(|entry| {
                    !entry.suspended && !entry.status_cleared && self.matches(entry)
                })
        })
    }

    fn mutate(&self, action: impl FnOnce(&mut Entry)) {
        if let Ok(mut table) = self.table.0.lock() {
            if !table.epoch_matches(&self.endpoint) {
                return;
            }
            if let Some(entry) = table
                .entries
                .get_mut(&self.endpoint.endpoint_id)
                .filter(|entry| {
                    entry.endpoint == self.endpoint
                        && entry.owner == self.owner
                        && self.matches(entry)
                })
            {
                action(entry);
            }
        }
    }

    pub(super) fn suspend(&self) {
        self.mutate(|entry| entry.suspended = true)
    }

    pub(super) fn confirm(&self) {
        self.mutate(|entry| entry.suspended = false)
    }

    pub(super) fn revoke(&self) {
        self.mutate(|entry| entry.session = None)
    }

    pub(super) fn quarantine_status_clear(&self) {
        self.mutate(|entry| entry.status_cleared = true)
    }
}

#[cfg(test)]
pub(crate) fn fixture_control_binding(
    endpoint: &EndpointKey,
    owner: Snapshot,
    session: &str,
) -> (Witness, impl Fn(bool)) {
    let bindings = Bindings::default();
    bindings
        .record(endpoint, owner, owner.principal, session)
        .unwrap();
    let witness = bindings.lookup(endpoint, owner).unwrap();
    let fault = witness.clone();
    (witness, move |suspend| {
        if suspend {
            fault.suspend()
        } else {
            fault.revoke()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "01a2566f-33d4-73d2-a7c2-0a616eec603f";
    const SECOND: &str = "01a2566f-33d4-73d2-a7c2-0a616eec6040";

    fn principal(pid: u32, start_time: u64) -> ProcessPrincipal {
        ProcessPrincipal { pid, start_time }
    }

    #[test]
    fn m2_codex_hook_rejects_old_reports_and_never_reuses_rotated_binding() {
        let bindings = Bindings::default();
        let root = crate::core::endpoint::fixture_key("a");
        let owner = Snapshot {
            principal: principal(2, 5),
            parent: 1,
            uid: 1000,
        };
        assert!(bindings.lookup(&root, owner).is_err());
        bindings
            .record(&root, owner, principal(4, 7), FIRST)
            .unwrap();
        let old = bindings.lookup(&root, owner).unwrap();
        bindings
            .record(&root, owner, principal(9, 9), SECOND)
            .unwrap();
        assert!(!old.current());
        assert!(bindings
            .record(&root, owner, principal(5, 8), FIRST)
            .is_err());
        assert_eq!(bindings.lookup(&root, owner).unwrap().session, SECOND);
        bindings.observe(&root, None).unwrap();
        bindings.observe(&root, Some(owner)).unwrap();
        assert!(bindings
            .record(&root, owner, principal(9, 9), SECOND)
            .is_err());
        assert!(bindings.lookup(&root, owner).is_err());
        bindings
            .record(&root, owner, principal(10, 10), SECOND)
            .unwrap();
        let mut rotated = root.clone();
        rotated.backend_instance_id.push_str("-next");
        bindings.observe(&rotated, Some(owner)).unwrap();
        assert!(bindings.lookup(&root, owner).is_err());
        assert!(bindings.lookup(&rotated, owner).is_err());
    }

    #[test]
    fn m2_revoked_witness_stays_revoked_after_same_session_rebind() {
        let bindings = Bindings::default();
        let endpoint = crate::core::endpoint::fixture_key("same-session");
        let owner = Snapshot {
            principal: principal(2, 5),
            parent: 1,
            uid: 1000,
        };
        bindings
            .record(&endpoint, owner, principal(4, 7), FIRST)
            .unwrap();
        let old = bindings.lookup(&endpoint, owner).unwrap();
        bindings.observe(&endpoint, None).unwrap();
        assert!(!old.current());
        bindings
            .record(&endpoint, owner, principal(5, 8), FIRST)
            .unwrap();
        assert!(
            !old.current(),
            "revoked witness became current after rebinding the same session"
        );
        assert!(bindings.lookup(&endpoint, owner).unwrap().current());
    }

    #[test]
    fn m2_late_invalidation_is_scoped_to_the_observed_helper_and_block() {
        let bindings = Bindings::default();
        let endpoint = crate::core::endpoint::fixture_key("watch-a");
        let other = crate::core::endpoint::fixture_key("watch-b");
        let owner = Snapshot {
            principal: principal(2, 5),
            parent: 1,
            uid: 1000,
        };
        bindings
            .record(&endpoint, owner, principal(4, 7), FIRST)
            .unwrap();
        bindings
            .record(&other, owner, principal(5, 8), FIRST)
            .unwrap();
        let stale = bindings.active(Some(&endpoint.endpoint_id));
        assert_eq!(stale.len(), 1);
        assert_eq!(bindings.active(None).len(), 2);
        bindings
            .record(&endpoint, owner, principal(6, 9), FIRST)
            .unwrap();
        stale[0].revoke();
        let current = bindings.lookup(&endpoint, owner).unwrap();
        assert!(current.current());
        current.revoke();
        assert!(bindings.lookup(&endpoint, owner).is_err());
        assert!(bindings.lookup(&other, owner).unwrap().current());
        assert!(bindings
            .record(&endpoint, owner, principal(6, 9), FIRST)
            .is_err());
    }

    #[test]
    fn m2_changed_authoritative_generation_revokes_the_old_codex_witness() {
        let key = crate::core::endpoint::fixture_key("same-block");
        let owner = Snapshot {
            principal: principal(2, 5),
            parent: 1,
            uid: 1000,
        };
        let mut root = key.clone();
        root.generation.push_str("-new");
        let mut server = key.clone();
        server.backend_instance_id.push_str("-new");
        let mut host = key.clone();
        host.backend_host_id.push_str("-new");

        let cases = [
            ("owner missing", &key, None),
            (
                "new owner pid",
                &key,
                Some(Snapshot {
                    principal: principal(3, 5),
                    ..owner
                }),
            ),
            (
                "reused owner pid",
                &key,
                Some(Snapshot {
                    principal: principal(2, 6),
                    ..owner
                }),
            ),
            (
                "reparented owner",
                &key,
                Some(Snapshot { parent: 9, ..owner }),
            ),
            (
                "different owner uid",
                &key,
                Some(Snapshot { uid: 1001, ..owner }),
            ),
            ("changed root", &root, Some(owner)),
            ("new Rex instance", &server, Some(owner)),
            ("other host", &host, Some(owner)),
        ];
        for (label, next_key, next_owner) in cases {
            let bindings = Bindings::default();
            bindings
                .record(&key, owner, principal(4, 7), FIRST)
                .unwrap();
            let old = bindings.lookup(&key, owner).unwrap();
            bindings.observe(&key, Some(owner)).unwrap();
            assert!(old.current(), "{label}: unchanged control lost its witness");

            bindings.observe(next_key, next_owner).unwrap();
            assert!(!old.current(), "{label}: previous witness survived");
            assert!(bindings.lookup(&key, owner).is_err(), "{label}");
            if let Some(next_owner) = next_owner {
                assert!(bindings.lookup(next_key, next_owner).is_err(), "{label}");
            }
        }
    }
}
