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
}

#[derive(Clone, Debug)]
pub(crate) struct Witness {
    table: Bindings,
    endpoint: EndpointKey,
    owner: Snapshot,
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
                    && row.session.as_deref() == Some(session)
                {
                    return Ok(());
                }
                // On a kernel clock tick tie there is no defensible ordering.
                // Never use the PID as a clock.
                if helper.start_time == row.high_water.start_time {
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
        let session = table.session(endpoint, owner).ok_or_else(unverified)?;
        Ok(Witness {
            table: self.clone(),
            endpoint: endpoint.clone(),
            owner,
            session: session.into(),
        })
    }
}

impl Table {
    fn epoch_matches(&self, endpoint: &EndpointKey) -> bool {
        self.epoch.as_ref().is_some_and(|(host, instance)| {
            *host == endpoint.backend_host_id && *instance == endpoint.backend_instance_id
        })
    }

    fn session(&self, endpoint: &EndpointKey, owner: Snapshot) -> Option<&str> {
        let row = self.entries.get(&endpoint.endpoint_id)?;
        if row.endpoint == *endpoint && row.owner == owner && self.epoch_matches(endpoint) {
            row.session.as_deref()
        } else {
            None
        }
    }
}

impl Witness {
    pub(crate) fn current(&self) -> bool {
        self.table.0.lock().is_ok_and(|table| {
            table.session(&self.endpoint, self.owner) == Some(self.session.as_str())
        })
    }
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
}
