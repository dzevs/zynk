use crate::{
    authority::native::{self, Snapshot},
    core::{endpoint::EndpointKey, message::now_rfc3339},
};
use sqlx::{Connection, SqliteConnection};
use std::{collections::VecDeque, sync::Mutex};

use super::db::DbError;

const PIN_LIMIT: i64 = 1024;

#[derive(Debug, Default)]
pub(super) struct ConfirmedPins(Mutex<VecDeque<(EndpointKey, OwnerPin)>>);

impl ConfirmedPins {
    pub(super) fn contains(&self, scope: &EndpointKey, pin: OwnerPin) -> bool {
        self.0.lock().is_ok_and(|memo| {
            memo.iter()
                .any(|(key, owner)| key == scope && *owner == pin)
        })
    }

    fn remember(&self, scope: EndpointKey, pin: OwnerPin) {
        if let Ok(mut memo) = self.0.lock() {
            if memo
                .iter()
                .any(|(key, owner)| *key == scope && *owner == pin)
            {
                return;
            }
            if memo.len() >= PIN_LIMIT as usize {
                memo.pop_front();
            }
            memo.push_back((scope, pin));
        }
    }

    fn forget(&self, mut remove: impl FnMut(&EndpointKey, OwnerPin) -> bool) {
        if let Ok(mut memo) = self.0.lock() {
            memo.retain(|(key, pin)| !remove(key, *pin));
        }
    }

    #[cfg(test)]
    pub(super) fn fixture_empty(&self) {
        self.forget(|_, _| true);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OwnerPin(i64, i64, i64);

impl OwnerPin {
    pub(crate) fn from_native(fact: Snapshot) -> Result<Self, DbError> {
        let pid = i32::try_from(fact.principal.pid).map_err(|_| unavailable())?;
        let birth = i64::try_from(fact.principal.start_time).map_err(|_| unavailable())?;
        if pid <= 0 || birth <= 0 || fact.uid == 0 {
            return Err(unavailable());
        }
        Ok(Self(pid.into(), birth, fact.uid.into()))
    }

    pub(crate) fn matches(self, fact: Snapshot) -> bool {
        Self::from_native(fact).ok() == Some(self)
    }

    pub(crate) fn dead(self) -> bool {
        if let Ok(pid) = i32::try_from(self.0) {
            if pid <= 0 {
                return false;
            }
            if let Some(current) = native::snapshot(pid as u32) {
                return !self.matches(current);
            }
            // None can mean inaccessible, not absent. Signal zero only asks
            // whether this numeric PID exists and never signals a process.
            let result = unsafe { libc::kill(pid, 0) };
            return result < 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        false
    }
}

#[derive(Clone, Copy)]
pub(crate) enum OwnerPins {
    Lookup,
    Refresh,
    Remember(OwnerPin),
}

#[derive(Default)]
pub(crate) struct Retirement(Vec<(String, String, String)>);

impl Retirement {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

fn unavailable() -> DbError {
    DbError::new(
        "owner_pin_unavailable",
        "cannot confirm the local refusal-only owner pin",
    )
}

async fn read_scope(
    conn: &mut SqliteConnection,
    scope: &EndpointKey,
) -> Result<Vec<OwnerPin>, DbError> {
    let rows=sqlx::query_as::<_,(i64,i64,i64)>("SELECT owner_pid,owner_birth,owner_uid FROM v4_rex_owner_pins WHERE backend_host_id=? AND backend_instance_id=? AND endpoint_id=? AND root_generation=? LIMIT ?")
        .bind(&scope.backend_host_id).bind(&scope.backend_instance_id).bind(&scope.endpoint_id).bind(&scope.generation).bind(PIN_LIMIT+1)
        .fetch_all(&mut *conn).await?;
    if rows.len() as i64 > PIN_LIMIT {
        return Err(unavailable());
    }
    Ok(rows
        .into_iter()
        .map(|(pid, birth, uid)| OwnerPin(pid, birth, uid))
        .collect())
}

async fn remove(
    conn: &mut SqliteConnection,
    memo: &ConfirmedPins,
    scope: &EndpointKey,
    pin: OwnerPin,
) -> Result<(), DbError> {
    memo.forget(|key, owner| key == scope && owner == pin);
    sqlx::query("DELETE FROM v4_rex_owner_pins WHERE backend_host_id=? AND backend_instance_id=? AND endpoint_id=? AND root_generation=? AND owner_pid=? AND owner_birth=? AND owner_uid=?")
        .bind(&scope.backend_host_id).bind(&scope.backend_instance_id).bind(&scope.endpoint_id).bind(&scope.generation)
        .bind(pin.0).bind(pin.1).bind(pin.2).execute(conn).await?;
    Ok(())
}

pub(super) async fn retirement_candidates(
    conn: &mut SqliteConnection,
    host: &str,
    scope: &EndpointKey,
) -> Result<Retirement, DbError> {
    check_scope(host, scope)?;
    let rows = sqlx::query_as("SELECT DISTINCT backend_instance_id,endpoint_id,root_generation FROM v4_rex_owner_pins WHERE backend_host_id=? AND (backend_instance_id!=? OR (endpoint_id=? AND root_generation!=?)) LIMIT ?")
        .bind(host).bind(&scope.backend_instance_id).bind(&scope.endpoint_id).bind(&scope.generation)
        .bind(PIN_LIMIT+1).fetch_all(&mut *conn).await?;
    if rows.len() as i64 > PIN_LIMIT {
        return Err(unavailable());
    }
    Ok(Retirement(rows))
}

fn check_scope(host: &str, scope: &EndpointKey) -> Result<(), DbError> {
    if scope.backend_host_id != host || scope.backend != "rex" || scope.validate().is_err() {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) async fn apply(
    conn: &mut SqliteConnection,
    memo: &ConfirmedPins,
    host: &str,
    scope: &EndpointKey,
    request: OwnerPins,
    retired: Retirement,
) -> Result<Vec<OwnerPin>, DbError> {
    check_scope(host, scope)?;
    if matches!(request, OwnerPins::Lookup) {
        return read_scope(conn, scope).await;
    }
    if let OwnerPins::Remember(pin) = request {
        // Exact re-observation never writes, including when old scopes
        // were found before rechecking this owner's generation.
        if read_scope(conn, scope).await?.contains(&pin) {
            memo.remember(scope.clone(), pin);
            return Ok(Vec::new());
        }
    }
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    // Entries were captured before the fresh Rex recheck. Never delete an
    // instance or generation which first appeared after that observation.
    for (instance, endpoint, generation) in retired.0 {
        if instance == scope.backend_instance_id
            && (endpoint != scope.endpoint_id || generation == scope.generation)
        {
            return Err(unavailable());
        }
        // Invalidate before DELETE can commit; rollback may lose a cache hit, not a pin.
        memo.forget(|key, _| {
            key.backend_host_id == host
                && key.backend_instance_id == instance
                && key.endpoint_id == endpoint
                && key.generation == generation
        });
        sqlx::query("DELETE FROM v4_rex_owner_pins WHERE backend_host_id=? AND backend_instance_id=? AND endpoint_id=? AND root_generation=?")
            .bind(host).bind(instance).bind(endpoint).bind(generation)
            .execute(&mut *tx).await?;
    }
    let mut observed = Vec::new();
    match request {
        OwnerPins::Lookup => return Err(unavailable()),
        OwnerPins::Refresh => {
            for pin in read_scope(&mut tx, scope).await? {
                if pin.dead() {
                    remove(&mut tx, memo, scope, pin).await?;
                } else {
                    observed.push(pin);
                }
            }
        }
        OwnerPins::Remember(pin) => {
            let mut count: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_rex_owner_pins")
                .fetch_one(&mut *tx)
                .await?;
            if count >= PIN_LIMIT {
                let rows=sqlx::query_as::<_,(String,String,String,i64,i64,i64)>("SELECT backend_instance_id,endpoint_id,root_generation,owner_pid,owner_birth,owner_uid FROM v4_rex_owner_pins WHERE backend_host_id=? LIMIT ?")
                    .bind(&scope.backend_host_id).bind(PIN_LIMIT).fetch_all(&mut *tx).await?;
                for (instance, endpoint, generation, pid, birth, uid) in rows {
                    let previous = OwnerPin(pid, birth, uid);
                    if previous.dead() {
                        let mut prior = scope.clone();
                        prior.backend_instance_id = instance;
                        prior.endpoint_id = endpoint;
                        prior.generation = generation;
                        remove(&mut tx, memo, &prior, previous).await?;
                        count -= 1;
                    }
                }
                if count >= PIN_LIMIT {
                    return Err(DbError::new(
                        "owner_pin_limit",
                        "the local refusal-only owner pin bound is full; no live pin was evicted",
                    ));
                }
            }
            sqlx::query("INSERT INTO v4_rex_owner_pins (backend_host_id,backend_instance_id,endpoint_id,root_generation,owner_pid,owner_birth,owner_uid,created_at) VALUES (?,?,?,?,?,?,?,?)")
                .bind(&scope.backend_host_id).bind(&scope.backend_instance_id).bind(&scope.endpoint_id).bind(&scope.generation)
                .bind(pin.0).bind(pin.1).bind(pin.2).bind(now_rfc3339()).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    if let OwnerPins::Remember(pin) = request {
        memo.remember(scope.clone(), pin);
    }
    Ok(observed)
}
